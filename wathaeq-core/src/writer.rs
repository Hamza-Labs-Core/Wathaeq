// SPDX-License-Identifier: MPL-2.0
//! Lossless pure-Rust PDF writer foundation for Wathaeq Phase 2.
//!
//! Provides:
//! - Owned PDF object AST (`PdfVal`) and copy-on-write object store (`PdfBuilder`).
//! - Lossless, cycle-safe, budget-bounded deep cloning from `hayro_syntax::Pdf` preserving
//!   untouched compressed stream bytes (`/Filter` + `/DecodeParms`) verbatim.
//! - **`SaveMode::Incremental`**: appends only modified/new indirect objects and an incremental
//!   cross-reference table or stream (`/Prev`), preserving every byte of the original PDF
//!   verbatim (required for signed PDFs).
//! - **`SaveMode::Compact`**: BFS reachability garbage-collection from `/Catalog` (and `/Info`),
//!   cleanly renumbering surviving objects `1..=N` and dropping deleted unreachable objects.
//! - Atomic write-to-sibling-temp + `sync_all()` + `rename()` (`write_atomic`).

use crate::error::{Error, Result};
use crate::image_io::{DecodedImage, ImageColor};
use crate::limits::Limits;
use crate::security::find_last_startxref_offset;
use hayro_syntax::object::{
    Array as HArray, Dict as HDict, MaybeRef, Object as HObject, ObjectIdentifier,
    Stream as HStream,
};
use hayro_syntax::page::Rotation;
use hayro_syntax::xref::XRef;
use hayro_syntax::Pdf;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Serialization strategy when saving a modified PDF.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SaveMode {
    /// Append modified/new objects + incremental xref/trailer, keeping original bytes verbatim.
    /// Safe for signed PDFs (original byte prefix is untouched).
    Incremental,
    /// Full rewrite with reachability garbage-collection from `/Catalog`, renumbering `1..=N`
    /// and dropping deleted unreachable objects.
    #[default]
    Compact,
}

/// Owned PDF object representation used by the lossless writer.
#[derive(Debug, Clone, PartialEq)]
pub enum PdfVal {
    /// `null`
    Null,
    /// `true` / `false`
    Bool(bool),
    /// Integer number.
    Int(i64),
    /// Real (floating-point) number.
    Real(f64),
    /// Raw byte string (serialized as literal or hex).
    Str(Vec<u8>),
    /// PDF name without leading `/`.
    Name(Vec<u8>),
    /// PDF array.
    Array(Vec<PdfVal>),
    /// PDF dictionary preserving deterministic insertion order.
    Dict(Vec<(Vec<u8>, PdfVal)>),
    /// Indirect stream (dictionary without `/Length` + raw stream bytes).
    Stream {
        /// Stream dictionary entries (`/Length` is written automatically on serialization).
        dict: Vec<(Vec<u8>, PdfVal)>,
        /// Raw stream payload (compressed if `/Filter` is set).
        data: Vec<u8>,
    },
    /// Indirect object reference (`obj_num gen_num R`).
    Ref(u32, u16),
}

impl PdfVal {
    /// Create a generation-0 indirect reference.
    pub const fn obj_ref(obj_num: u32) -> Self {
        Self::Ref(obj_num, 0)
    }

    /// Create a PDF Name from ASCII/UTF-8 bytes.
    pub fn name(bytes: &[u8]) -> Self {
        Self::Name(bytes.to_vec())
    }

    /// Create a PDF text string (ASCII if printable 32..=126, otherwise UTF-16BE with BOM).
    pub fn text_str(s: &str) -> Self {
        if s.bytes().all(|b| matches!(b, 32..=126)) {
            Self::Str(s.as_bytes().to_vec())
        } else {
            let mut out = Vec::with_capacity(2 + s.len() * 2);
            out.push(0xFE);
            out.push(0xFF);
            for unit in s.encode_utf16() {
                out.extend_from_slice(&unit.to_be_bytes());
            }
            Self::Str(out)
        }
    }

    /// Create a 4-element rectangle array `[x0 y0 x1 y1]`.
    pub fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        Self::Array(vec![
            Self::Real(x0),
            Self::Real(y0),
            Self::Real(x1),
            Self::Real(y1),
        ])
    }

    /// Borrow dictionary entries if this is a `Dict` or `Stream`.
    pub fn dict_entries(&self) -> Option<&[(Vec<u8>, PdfVal)]> {
        match self {
            Self::Dict(d) | Self::Stream { dict: d, .. } => Some(d),
            _ => None,
        }
    }

    /// Mutably borrow dictionary entries if this is a `Dict` or `Stream`.
    pub fn dict_entries_mut(&mut self) -> Option<&mut Vec<(Vec<u8>, PdfVal)>> {
        match self {
            Self::Dict(d) | Self::Stream { dict: d, .. } => Some(d),
            _ => None,
        }
    }

    /// Look up a dictionary entry by key.
    pub fn dict_get(&self, key: &[u8]) -> Option<&PdfVal> {
        self.dict_entries()?
            .iter()
            .find(|(k, _)| k.as_slice() == key)
            .map(|(_, v)| v)
    }

    /// Insert or replace a dictionary entry.
    pub fn dict_set(&mut self, key: &[u8], val: PdfVal) {
        if let Some(entries) = self.dict_entries_mut() {
            if let Some((_, existing)) = entries.iter_mut().find(|(k, _)| k.as_slice() == key) {
                *existing = val;
            } else {
                entries.push((key.to_vec(), val));
            }
        }
    }

    /// Remove a dictionary entry by key.
    pub fn dict_remove(&mut self, key: &[u8]) -> Option<PdfVal> {
        let entries = self.dict_entries_mut()?;
        let pos = entries.iter().position(|(k, _)| k.as_slice() == key)?;
        Some(entries.remove(pos).1)
    }

    /// Return object number if this is a `Ref`.
    pub const fn as_ref_num(&self) -> Option<u32> {
        match self {
            Self::Ref(n, _) => Some(*n),
            _ => None,
        }
    }

    /// Return integer value if numeric.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            Self::Real(r) if r.is_finite() => Some(*r as i64),
            _ => None,
        }
    }

    /// Return float value if numeric.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(i) => Some(*i as f64),
            Self::Real(r) if r.is_finite() => Some(*r),
            _ => None,
        }
    }

    /// Collect all indirect reference object numbers directly or transitively contained in this value.
    fn collect_refs(&self, out: &mut Vec<u32>) {
        match self {
            Self::Ref(n, _) => out.push(*n),
            Self::Array(items) => {
                for item in items {
                    item.collect_refs(out);
                }
            }
            Self::Dict(entries) | Self::Stream { dict: entries, .. } => {
                for (_, v) in entries {
                    v.collect_refs(out);
                }
            }
            _ => {}
        }
    }

    /// Remap all indirect references according to `map` (unmapped refs become `Null`).
    fn remap_refs(&mut self, map: &HashMap<u32, u32>) {
        match self {
            Self::Ref(n, gen) => {
                if let Some(&new_id) = map.get(n) {
                    *n = new_id;
                    *gen = 0;
                } else {
                    *self = Self::Null;
                }
            }
            Self::Array(items) => {
                for item in items {
                    item.remap_refs(map);
                }
            }
            Self::Dict(entries) | Self::Stream { dict: entries, .. } => {
                for (_, v) in entries {
                    v.remap_refs(map);
                }
            }
            _ => {}
        }
    }
}

/// In-memory PDF object builder supporting lossless imports, GC compaction, and incremental updates.
pub struct PdfBuilder {
    objects: BTreeMap<u32, PdfVal>,
    next_id: u32,
    catalog_id: u32,
    info_id: Option<u32>,
    version: (u8, u8),
}

impl Default for PdfBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl PdfBuilder {
    /// Create a fresh builder starting at object ID 1.
    pub fn new() -> Self {
        Self {
            objects: BTreeMap::new(),
            next_id: 1,
            catalog_id: 0,
            info_id: None,
            version: (1, 7),
        }
    }

    /// Create a builder whose newly allocated IDs start strictly above `min_next_id`
    /// (used for incremental updates on top of an existing PDF).
    pub fn with_start_id(min_next_id: u32) -> Self {
        Self {
            objects: BTreeMap::new(),
            next_id: min_next_id.max(1),
            catalog_id: 0,
            info_id: None,
            version: (1, 7),
        }
    }

    /// Set the PDF header version (default `(1, 7)`).
    pub fn set_version(&mut self, major: u8, minor: u8) {
        self.version = (major, minor);
    }

    /// Allocate a fresh indirect object ID.
    pub fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    /// Highest allocated object ID + 1.
    pub fn next_id(&self) -> u32 {
        self.next_id
    }

    /// Insert or replace an indirect object at `id`.
    pub fn set_object(&mut self, id: u32, val: PdfVal) {
        if id >= self.next_id {
            self.next_id = id.saturating_add(1);
        }
        self.objects.insert(id, val);
    }

    /// Allocate a new ID and store `val`, returning its ID.
    pub fn add_object(&mut self, val: PdfVal) -> u32 {
        let id = self.alloc_id();
        self.objects.insert(id, val);
        id
    }

    /// Borrow an object stored in this builder.
    pub fn get_object(&self, id: u32) -> Option<&PdfVal> {
        self.objects.get(&id)
    }

    /// Mutably borrow an object stored in this builder.
    pub fn get_object_mut(&mut self, id: u32) -> Option<&mut PdfVal> {
        self.objects.get_mut(&id)
    }

    /// Access all stored objects.
    pub fn objects(&self) -> &BTreeMap<u32, PdfVal> {
        &self.objects
    }

    /// Set the root `/Catalog` object ID.
    pub fn set_catalog_id(&mut self, id: u32) {
        self.catalog_id = id;
    }

    /// Current `/Catalog` object ID.
    pub fn catalog_id(&self) -> u32 {
        self.catalog_id
    }

    /// Set the optional trailer `/Info` object ID.
    pub fn set_info_id(&mut self, id: Option<u32>) {
        self.info_id = id;
    }

    /// Optional trailer `/Info` object ID.
    pub fn info_id(&self) -> Option<u32> {
        self.info_id
    }

    /// Embed a `DecodedImage` as a PDF Image XObject (lossless `/DCTDecode` passthrough for JPEG,
    /// Flate-compressed pixels + optional `/SMask` for PNG/WebP/TIFF). Returns the Image XObject ID.
    pub fn embed_image_xobject(&mut self, img: &DecodedImage) -> u32 {
        let cs = match img.color {
            ImageColor::Gray => b"DeviceGray".as_slice(),
            ImageColor::Rgb => b"DeviceRGB".as_slice(),
            ImageColor::Cmyk => b"DeviceCMYK".as_slice(),
        };

        if let Some(jpeg) = &img.raw_jpeg {
            let mut dict = vec![
                (b"Type".to_vec(), PdfVal::name(b"XObject")),
                (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                (b"Width".to_vec(), PdfVal::Int(i64::from(img.width))),
                (b"Height".to_vec(), PdfVal::Int(i64::from(img.height))),
                (b"ColorSpace".to_vec(), PdfVal::name(cs)),
                (b"BitsPerComponent".to_vec(), PdfVal::Int(8)),
                (b"Filter".to_vec(), PdfVal::name(b"DCTDecode")),
            ];
            if img.color == ImageColor::Cmyk {
                // Adobe CMYK JPEGs commonly invert channels; keep standard default decode.
                dict.push((
                    b"Decode".to_vec(),
                    PdfVal::Array(vec![
                        PdfVal::Int(1),
                        PdfVal::Int(0),
                        PdfVal::Int(1),
                        PdfVal::Int(0),
                        PdfVal::Int(1),
                        PdfVal::Int(0),
                        PdfVal::Int(1),
                        PdfVal::Int(0),
                    ]),
                ));
            }
            return self.add_object(PdfVal::Stream {
                dict,
                data: jpeg.clone(),
            });
        }

        let smask_id = img.alpha.as_ref().map(|alpha| {
            let compressed = miniz_oxide::deflate::compress_to_vec_zlib(alpha, 6);
            self.add_object(PdfVal::Stream {
                dict: vec![
                    (b"Type".to_vec(), PdfVal::name(b"XObject")),
                    (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                    (b"Width".to_vec(), PdfVal::Int(i64::from(img.width))),
                    (b"Height".to_vec(), PdfVal::Int(i64::from(img.height))),
                    (b"ColorSpace".to_vec(), PdfVal::name(b"DeviceGray")),
                    (b"BitsPerComponent".to_vec(), PdfVal::Int(8)),
                    (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
                ],
                data: compressed,
            })
        });

        let compressed_pixels = miniz_oxide::deflate::compress_to_vec_zlib(&img.pixels, 6);
        let mut dict = vec![
            (b"Type".to_vec(), PdfVal::name(b"XObject")),
            (b"Subtype".to_vec(), PdfVal::name(b"Image")),
            (b"Width".to_vec(), PdfVal::Int(i64::from(img.width))),
            (b"Height".to_vec(), PdfVal::Int(i64::from(img.height))),
            (b"ColorSpace".to_vec(), PdfVal::name(cs)),
            (b"BitsPerComponent".to_vec(), PdfVal::Int(8)),
            (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
        ];
        if let Some(smask) = smask_id {
            dict.push((b"SMask".to_vec(), PdfVal::obj_ref(smask)));
        }
        self.add_object(PdfVal::Stream {
            dict,
            data: compressed_pixels,
        })
    }

    /// Garbage-collect unreachable objects via BFS from `/Catalog` (and `/Info`), renumber
    /// surviving objects `1..=N`, and serialize a clean, compact PDF 1.7 file.
    #[tracing::instrument(level = "debug", skip(self), fields(objects = self.objects.len()))]
    pub fn finish_compact(&self, limits: Limits) -> Result<Vec<u8>> {
        let limits = limits.clamped();
        if self.catalog_id == 0 || !self.objects.contains_key(&self.catalog_id) {
            return Err(Error::InvalidPdf("PDF builder has no /Catalog object".to_string()));
        }

        // BFS reachability from catalog + info.
        let mut queue = VecDeque::new();
        let mut reachable = Vec::new();
        let mut seen = HashSet::new();

        queue.push_back(self.catalog_id);
        seen.insert(self.catalog_id);
        if let Some(info) = self.info_id {
            if self.objects.contains_key(&info) && seen.insert(info) {
                queue.push_back(info);
            }
        }

        let mut refs_scratch = Vec::new();
        while let Some(id) = queue.pop_front() {
            if reachable.len() >= limits.max_objects {
                return Err(Error::BudgetExceeded(format!(
                    "output PDF exceeds max_objects ({})",
                    limits.max_objects
                )));
            }
            reachable.push(id);
            if let Some(obj) = self.objects.get(&id) {
                refs_scratch.clear();
                obj.collect_refs(&mut refs_scratch);
                for r in &refs_scratch {
                    if self.objects.contains_key(r) && seen.insert(*r) {
                        queue.push_back(*r);
                    }
                }
            }
        }

        // Renumber deterministically 1..=N
        let mut remap: HashMap<u32, u32> = HashMap::with_capacity(reachable.len());
        for (idx, &old_id) in reachable.iter().enumerate() {
            remap.insert(old_id, (idx + 1) as u32);
        }

        let new_catalog = remap[&self.catalog_id];
        let new_info = self.info_id.and_then(|i| remap.get(&i).copied());

        let mut out = Vec::with_capacity(8192);
        let (maj, min) = self.version;
        // Write 4 high-bit binary comment bytes per PDF 1.7 §7.5.2.
        out.extend_from_slice(format!("%PDF-{maj}.{min}\n%").as_bytes());
        out.extend_from_slice(&[0xE2, 0xE3, 0xCF, 0xD3, b'\n']);

        let mut offsets: Vec<usize> = Vec::with_capacity(reachable.len());
        for &old_id in &reachable {
            let new_id = remap[&old_id];
            let mut val = self.objects[&old_id].clone();
            val.remap_refs(&remap);
            offsets.push(out.len());
            write_indirect_object(&mut out, new_id, 0, &val);
        }

        let xref_offset = out.len();
        let size = reachable.len() + 1;
        out.extend_from_slice(format!("xref\n0 {size}\n").as_bytes());
        out.extend_from_slice(b"0000000000 65535 f \n");
        for off in &offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }

        out.extend_from_slice(b"trailer\n");
        let mut trailer = vec![
            (b"Size".to_vec(), PdfVal::Int(size as i64)),
            (b"Root".to_vec(), PdfVal::obj_ref(new_catalog)),
        ];
        if let Some(info) = new_info {
            trailer.push((b"Info".to_vec(), PdfVal::obj_ref(info)));
        }
        write_val(&mut out, &PdfVal::Dict(trailer));
        out.extend_from_slice(format!("\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
        Ok(out)
    }
}

/// Lossless, cycle-safe, depth-bounded copier importing objects from a source `hayro_syntax::Pdf`
/// into a destination `PdfBuilder`.
pub struct PdfCopier<'a> {
    pdf: &'a Pdf,
    limits: Limits,
    map: HashMap<ObjectIdentifier, u32>,
    copied_count: usize,
}

impl<'a> PdfCopier<'a> {
    /// Create a copier bound to `pdf` enforcing `limits`.
    pub fn new(pdf: &'a Pdf, limits: Limits) -> Self {
        Self {
            pdf,
            limits: limits.clamped(),
            map: HashMap::new(),
            copied_count: 0,
        }
    }

    /// Pre-seed an explicit mapping (e.g., mapping source page IDs to target page IDs so
    /// `/Outlines` and `/Annots` destinations point directly to the newly written pages).
    pub fn seed_mapping(&mut self, src_id: ObjectIdentifier, dst_id: u32) {
        self.map.insert(src_id, dst_id);
    }

    /// Look up whether `src_id` has already been mapped.
    pub fn mapped_id(&self, src_id: ObjectIdentifier) -> Option<u32> {
        self.map.get(&src_id).copied()
    }

    /// Deep-copy an indirect object by `ObjectIdentifier`, returning its allocated target object ID.
    pub fn copy_indirect(
        &mut self,
        src_id: ObjectIdentifier,
        dst: &mut PdfBuilder,
        depth: usize,
    ) -> Result<u32> {
        if let Some(&existing) = self.map.get(&src_id) {
            return Ok(existing);
        }
        if depth > self.limits.max_depth {
            return Err(Error::BudgetExceeded(format!(
                "object graph nesting exceeded max_depth ({})",
                self.limits.max_depth
            )));
        }
        if self.copied_count >= self.limits.max_objects {
            return Err(Error::BudgetExceeded(format!(
                "copied object count exceeded max_objects ({})",
                self.limits.max_objects
            )));
        }
        self.copied_count += 1;

        // Pre-allocate and record BEFORE recursing so reference cycles terminate cleanly.
        let new_id = dst.alloc_id();
        self.map.insert(src_id, new_id);

        let xref = self.pdf.xref();
        let val = match xref.get::<HObject<'_>>(src_id) {
            Some(obj) => self.convert_object(&obj, dst, depth + 1)?,
            None => PdfVal::Null,
        };
        dst.set_object(new_id, val);
        Ok(new_id)
    }

    /// Convert a `MaybeRef<HObject>` into a `PdfVal` inside `dst`.
    pub fn convert_maybe_ref(
        &mut self,
        item: MaybeRef<HObject<'_>>,
        dst: &mut PdfBuilder,
        depth: usize,
    ) -> Result<PdfVal> {
        match item {
            MaybeRef::Ref(r) => {
                let id: ObjectIdentifier = r.into();
                let mapped = self.copy_indirect(id, dst, depth + 1)?;
                Ok(PdfVal::obj_ref(mapped))
            }
            MaybeRef::NotRef(obj) => self.convert_object(&obj, dst, depth + 1),
        }
    }

    /// Convert a direct `HObject` into a `PdfVal`, recursively copying referenced indirect objects.
    pub fn convert_object(
        &mut self,
        obj: &HObject<'_>,
        dst: &mut PdfBuilder,
        depth: usize,
    ) -> Result<PdfVal> {
        if depth > self.limits.max_depth {
            return Err(Error::BudgetExceeded(format!(
                "PDF object nesting exceeded max_depth ({})",
                self.limits.max_depth
            )));
        }
        match obj {
            HObject::Null(_) => Ok(PdfVal::Null),
            HObject::Boolean(b) => Ok(PdfVal::Bool(*b)),
            HObject::Number(n) => {
                let f = n.as_f64();
                let i = n.as_i64();
                if f.is_finite() && (i as f64) == f && !format!("{n}").contains('.') {
                    Ok(PdfVal::Int(i))
                } else if f.is_finite() {
                    Ok(PdfVal::Real(f))
                } else {
                    Ok(PdfVal::Int(0))
                }
            }
            HObject::String(s) => Ok(PdfVal::Str(s.as_bytes().to_vec())),
            HObject::Name(n) => Ok(PdfVal::Name(n.as_ref().to_vec())),
            HObject::Array(arr) => self.convert_array(arr, dst, depth + 1),
            HObject::Dict(dict) => self.convert_dict(dict, dst, depth + 1, &[]),
            HObject::Stream(stream) => self.convert_stream(stream, dst, depth + 1),
        }
    }

    /// Convert a `hayro_syntax::object::Array`.
    pub fn convert_array(
        &mut self,
        arr: &HArray<'_>,
        dst: &mut PdfBuilder,
        depth: usize,
    ) -> Result<PdfVal> {
        if depth > self.limits.max_depth {
            return Err(Error::BudgetExceeded("array nesting exceeded max_depth".to_string()));
        }
        let mut items = Vec::new();
        for elem in arr.raw_iter() {
            items.push(self.convert_maybe_ref(elem, dst, depth + 1)?);
        }
        Ok(PdfVal::Array(items))
    }

    /// Convert a `hayro_syntax::object::Dict`, omitting any keys listed in `skip_keys`.
    pub fn convert_dict(
        &mut self,
        dict: &HDict<'_>,
        dst: &mut PdfBuilder,
        depth: usize,
        skip_keys: &[&[u8]],
    ) -> Result<PdfVal> {
        if depth > self.limits.max_depth {
            return Err(Error::BudgetExceeded("dict nesting exceeded max_depth".to_string()));
        }
        let mut entries = Vec::new();
        for (key, val) in dict.entries() {
            let k = key.as_ref();
            if skip_keys.iter().any(|&sk| sk == k) {
                continue;
            }
            let converted = self.convert_maybe_ref(val, dst, depth + 1)?;
            entries.push((k.to_vec(), converted));
        }
        Ok(PdfVal::Dict(entries))
    }

    /// Convert a `hayro_syntax::object::Stream` losslessly (keeping compressed `raw_data()` intact
    /// and stripping `/Length` since serialization writes the exact byte length).
    pub fn convert_stream(
        &mut self,
        stream: &HStream<'_>,
        dst: &mut PdfBuilder,
        depth: usize,
    ) -> Result<PdfVal> {
        let dict_val = self.convert_dict(stream.dict(), dst, depth + 1, &[b"Length"])?;
        let PdfVal::Dict(dict) = dict_val else {
            unreachable!()
        };
        let raw = stream.raw_data();
        Ok(PdfVal::Stream {
            dict,
            data: raw.into_owned(),
        })
    }

    /// Losslessly import a single page `page_idx` from `self.pdf` into `dst` under `new_parent_id`.
    ///
    /// Materializes inherited `/MediaBox`, `/CropBox`, `/Rotate`, and `/Resources` onto the
    /// copied page dictionary so the page is 100% self-contained in its new parent tree, and
    /// omits `/Parent` (setting `/Parent new_parent_id`) so unrelated pages from the source tree
    /// are never dragged in.
    pub fn import_page(
        &mut self,
        page_idx: usize,
        new_parent_id: u32,
        dst: &mut PdfBuilder,
    ) -> Result<u32> {
        let pages = self.pdf.pages();
        let page = pages.get(page_idx).ok_or(Error::PageOutOfBounds {
            page: page_idx,
            count: pages.len(),
        })?;
        let page_id = dst.alloc_id();
        let raw_dict = page.raw();

        // Copy all page dictionary keys except `/Parent` and `/StructParents` (or keep clean).
        // We handle `/Annots` separately so `/P` back-pointers on annotations point to `page_id`
        // rather than dragging the old page dictionary into the graph.
        let mut page_val = self.convert_dict(raw_dict, dst, 0, &[b"Parent", b"Annots"])?;
        page_val.dict_set(b"Type", PdfVal::name(b"Page"));
        page_val.dict_set(b"Parent", PdfVal::obj_ref(new_parent_id));

        // Materialize inherited `/MediaBox` if absent directly on the page dict.
        if page_val.dict_get(b"MediaBox").is_none() {
            let mb = page.media_box();
            page_val.dict_set(b"MediaBox", PdfVal::rect(mb.x0, mb.y0, mb.x1, mb.y1));
        }

        // Materialize inherited `/CropBox` if explicitly different from MediaBox and absent on page dict.
        if page_val.dict_get(b"CropBox").is_none() {
            let mb = page.media_box();
            let cb = page.crop_box();
            if (cb.x0 - mb.x0).abs() > 1e-3
                || (cb.y0 - mb.y0).abs() > 1e-3
                || (cb.x1 - mb.x1).abs() > 1e-3
                || (cb.y1 - mb.y1).abs() > 1e-3
            {
                page_val.dict_set(b"CropBox", PdfVal::rect(cb.x0, cb.y0, cb.x1, cb.y1));
            }
        }

        // Materialize inherited `/Rotate` if non-zero and absent on page dict.
        if page_val.dict_get(b"Rotate").is_none() {
            let rot = match page.rotation() {
                Rotation::None => 0i64,
                Rotation::Horizontal => 90,
                Rotation::Flipped => 180,
                Rotation::FlippedHorizontal => 270,
            };
            if rot != 0 {
                page_val.dict_set(b"Rotate", PdfVal::Int(rot));
            }
        }

        // Materialize inherited `/Resources` by walking `/Parent` if not present directly on page dict.
        if page_val.dict_get(b"Resources").is_none() {
            if let Some(inherited_res) = find_inherited_entry(self.pdf.xref(), raw_dict, b"Resources", self.limits.max_depth) {
                let res_val = self.convert_maybe_ref(inherited_res, dst, 1)?;
                page_val.dict_set(b"Resources", res_val);
            } else {
                page_val.dict_set(b"Resources", PdfVal::Dict(Vec::new()));
            }
        }

        // Copy `/Annots`, rewriting `/P` to `page_id` so annotations stay attached to this page.
        if let Some(annots_arr) = raw_dict.get::<HArray<'_>>(b"Annots") {
            let mut new_annots = Vec::new();
            for elem in annots_arr.raw_iter() {
                let maybe_dict = match elem {
                    MaybeRef::Ref(r) => self.pdf.xref().get::<HDict<'_>>(r.into()),
                    MaybeRef::NotRef(HObject::Dict(d)) => Some(d),
                    _ => None,
                };
                if let Some(annot_dict) = maybe_dict {
                    let mut converted = self.convert_dict(&annot_dict, dst, 1, &[b"P"])?;
                    converted.dict_set(b"P", PdfVal::obj_ref(page_id));
                    let annot_id = dst.add_object(converted);
                    new_annots.push(PdfVal::obj_ref(annot_id));
                }
            }
            if !new_annots.is_empty() {
                page_val.dict_set(b"Annots", PdfVal::Array(new_annots));
            }
        }

        dst.set_object(page_id, page_val);
        Ok(page_id)
    }
}

/// Convert a `hayro_syntax::object::Dict` into a `PdfVal::Dict` while preserving all indirect
/// references verbatim (for minimal incremental updates without touching referenced objects).
pub fn convert_dict_preserving_refs(
    dict: &HDict<'_>,
    max_depth: usize,
    skip_keys: &[&[u8]],
) -> Result<PdfVal> {
    convert_dict_preserving_refs_inner(dict, 0, max_depth, skip_keys)
}

fn convert_dict_preserving_refs_inner(
    dict: &HDict<'_>,
    depth: usize,
    max_depth: usize,
    skip_keys: &[&[u8]],
) -> Result<PdfVal> {
    if depth > max_depth {
        return Err(Error::BudgetExceeded("dict nesting exceeded max_depth".to_string()));
    }
    let mut entries = Vec::new();
    for (key, val) in dict.entries() {
        let k = key.as_ref();
        if skip_keys.iter().any(|&sk| sk == k) {
            continue;
        }
        let converted = convert_maybe_ref_preserving(val, depth + 1, max_depth)?;
        entries.push((k.to_vec(), converted));
    }
    Ok(PdfVal::Dict(entries))
}

fn convert_maybe_ref_preserving(
    item: MaybeRef<HObject<'_>>,
    depth: usize,
    max_depth: usize,
) -> Result<PdfVal> {
    if depth > max_depth {
        return Err(Error::BudgetExceeded("object nesting exceeded max_depth".to_string()));
    }
    match item {
        MaybeRef::Ref(r) => {
            let gen = u16::try_from(r.gen_number).unwrap_or(0);
            Ok(PdfVal::Ref(r.obj_number, gen))
        }
        MaybeRef::NotRef(obj) => convert_object_preserving(&obj, depth + 1, max_depth),
    }
}

fn convert_object_preserving(obj: &HObject<'_>, depth: usize, max_depth: usize) -> Result<PdfVal> {
    if depth > max_depth {
        return Err(Error::BudgetExceeded("object nesting exceeded max_depth".to_string()));
    }
    match obj {
        HObject::Null(_) => Ok(PdfVal::Null),
        HObject::Boolean(b) => Ok(PdfVal::Bool(*b)),
        HObject::Number(n) => {
            let f = n.as_f64();
            let i = n.as_i64();
            if f.is_finite() && (i as f64) == f && !format!("{n}").contains('.') {
                Ok(PdfVal::Int(i))
            } else if f.is_finite() {
                Ok(PdfVal::Real(f))
            } else {
                Ok(PdfVal::Int(0))
            }
        }
        HObject::String(s) => Ok(PdfVal::Str(s.as_bytes().to_vec())),
        HObject::Name(n) => Ok(PdfVal::Name(n.as_ref().to_vec())),
        HObject::Array(arr) => {
            let mut items = Vec::new();
            for elem in arr.raw_iter() {
                items.push(convert_maybe_ref_preserving(elem, depth + 1, max_depth)?);
            }
            Ok(PdfVal::Array(items))
        }
        HObject::Dict(d) => convert_dict_preserving_refs_inner(d, depth + 1, max_depth, &[]),
        HObject::Stream(s) => {
            let PdfVal::Dict(dict) =
                convert_dict_preserving_refs_inner(s.dict(), depth + 1, max_depth, &[b"Length"])?
            else {
                unreachable!()
            };
            Ok(PdfVal::Stream {
                dict,
                data: s.raw_data().into_owned(),
            })
        }
    }
}

/// Walk ancestor `/Parent` dictionaries to locate an inherited attribute (such as `/Resources`).
pub(crate) fn find_inherited_entry<'a>(
    xref: &'a XRef,
    start: &HDict<'a>,
    key: &[u8],
    max_depth: usize,
) -> Option<MaybeRef<HObject<'a>>> {
    let mut visited = HashSet::new();
    let mut cur = start.get_ref(b"Parent");
    for _ in 0..max_depth {
        let Some(parent_ref) = cur else {
            break;
        };
        let parent_id: ObjectIdentifier = parent_ref.into();
        if !visited.insert(parent_id) {
            break;
        }
        let parent_dict = xref.get::<HDict<'a>>(parent_id)?;
        if let Some(val) = parent_dict.get_raw::<HObject<'a>>(key) {
            return Some(val);
        }
        cur = parent_dict.get_ref(b"Parent");
    }
    None
}

/// Write a PDF incremental update on top of `base_bytes`, preserving every byte of `base_bytes`
/// verbatim and appending only the modified/new indirect objects in `updates` plus an incremental
/// cross-reference section (classic `xref` table or `/Type /XRef` stream matching the base PDF).
#[tracing::instrument(level = "debug", skip(base_bytes, updates), fields(base_bytes = base_bytes.len(), updated = updates.len()))]
pub fn write_incremental_update(
    base_bytes: &[u8],
    is_encrypted: bool,
    updates: &BTreeMap<u32, PdfVal>,
    root_id: u32,
    info_id: Option<u32>,
    prev_size: u32,
) -> Result<Vec<u8>> {
    if is_encrypted {
        return Err(Error::EncryptionUnsupported(
            "incremental save is not supported on encrypted PDFs; use compact save".to_string(),
        ));
    }
    let prev_xref_offset = find_last_startxref_offset(base_bytes)
        .ok_or_else(|| Error::InvalidPdf("base PDF missing startxref for incremental save".to_string()))?;

    let base_uses_xref_stream = is_xref_stream_at(base_bytes, prev_xref_offset);

    let mut out = Vec::with_capacity(base_bytes.len() + updates.len() * 128 + 256);
    // Preserve original file bytes byte-for-byte!
    out.extend_from_slice(base_bytes);
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }

    let mut offsets: BTreeMap<u32, usize> = BTreeMap::new();
    let mut max_id = prev_size.saturating_sub(1);
    for (&id, val) in updates {
        max_id = max_id.max(id);
        offsets.insert(id, out.len());
        write_indirect_object(&mut out, id, 0, val);
    }

    if base_uses_xref_stream {
        // ISO 32000-1 §7.5.8.1: incremental update to an XRef-stream PDF must also use an XRef stream.
        let xref_stream_id = max_id.saturating_add(1);
        let new_size = xref_stream_id.saturating_add(1);
        let xref_offset = out.len();
        offsets.insert(xref_stream_id, xref_offset);

        // Build contiguous subsections for `/Index` and binary `[1, 4, 2]` entries.
        let subsections = build_xref_subsections(&offsets);
        let mut index_arr = Vec::with_capacity(subsections.len() * 2);
        let mut stream_data = Vec::with_capacity(offsets.len() * 7);
        for (start, entries) in &subsections {
            index_arr.push(PdfVal::Int(i64::from(*start)));
            index_arr.push(PdfVal::Int(entries.len() as i64));
            for &off in entries {
                let off_u32 = u32::try_from(off).map_err(|_| {
                    Error::BudgetExceeded("incremental update offset exceeds 4 GiB".to_string())
                })?;
                stream_data.push(1u8); // type 1 = uncompressed in-use object
                stream_data.extend_from_slice(&off_u32.to_be_bytes());
                stream_data.extend_from_slice(&0u16.to_be_bytes()); // gen 0
            }
        }
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&stream_data, 6);
        let mut dict = vec![
            (b"Type".to_vec(), PdfVal::name(b"XRef")),
            (b"Size".to_vec(), PdfVal::Int(i64::from(new_size))),
            (b"Root".to_vec(), PdfVal::obj_ref(root_id)),
            (b"Prev".to_vec(), PdfVal::Int(prev_xref_offset as i64)),
            (b"Index".to_vec(), PdfVal::Array(index_arr)),
            (
                b"W".to_vec(),
                PdfVal::Array(vec![PdfVal::Int(1), PdfVal::Int(4), PdfVal::Int(2)]),
            ),
            (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
        ];
        if let Some(info) = info_id {
            dict.push((b"Info".to_vec(), PdfVal::obj_ref(info)));
        }
        let xref_obj = PdfVal::Stream {
            dict,
            data: compressed,
        };
        write_indirect_object(&mut out, xref_stream_id, 0, &xref_obj);
        out.extend_from_slice(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
    } else {
        let new_size = max_id.saturating_add(1);
        let xref_offset = out.len();
        out.extend_from_slice(b"xref\n");
        let subsections = build_xref_subsections(&offsets);
        for (start, entries) in &subsections {
            out.extend_from_slice(format!("{start} {}\n", entries.len()).as_bytes());
            for &off in entries {
                out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
            }
        }
        out.extend_from_slice(b"trailer\n");
        let mut trailer = vec![
            (b"Size".to_vec(), PdfVal::Int(i64::from(new_size))),
            (b"Root".to_vec(), PdfVal::obj_ref(root_id)),
            (b"Prev".to_vec(), PdfVal::Int(prev_xref_offset as i64)),
        ];
        if let Some(info) = info_id {
            trailer.push((b"Info".to_vec(), PdfVal::obj_ref(info)));
        }
        write_val(&mut out, &PdfVal::Dict(trailer));
        out.extend_from_slice(format!("\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
    }

    Ok(out)
}

fn is_xref_stream_at(bytes: &[u8], offset: usize) -> bool {
    let Some(slice) = bytes.get(offset..) else {
        return false;
    };
    let trimmed = slice
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .map(|i| &slice[i..])
        .unwrap_or(&[]);
    !trimmed.starts_with(b"xref")
}

fn build_xref_subsections(offsets: &BTreeMap<u32, usize>) -> Vec<(u32, Vec<usize>)> {
    let mut subsections: Vec<(u32, Vec<usize>)> = Vec::new();
    for (&id, &off) in offsets {
        if let Some((start, entries)) = subsections.last_mut() {
            if *start + entries.len() as u32 == id {
                entries.push(off);
                continue;
            }
        }
        subsections.push((id, vec![off]));
    }
    subsections
}

/// Find the highest object number + 1 declared or present in `pdf` (for safe incremental allocation).
pub fn estimate_prev_xref_size(pdf: &Pdf) -> u32 {
    let mut max_id = pdf.xref().root_id().obj_number;
    // Scan pages and objects count so newly allocated IDs never collide with existing objects.
    for page in pdf.pages().iter() {
        if let Some(id) = page.raw().obj_id() {
            max_id = max_id.max(id.obj_number);
        }
    }
    // Also scan trailer `/Size` from the raw file if available, and fall back to `pdf.len()`.
    let raw = pdf.data().as_ref();
    if let Some(trailer_size) = find_trailer_size(raw) {
        max_id = max_id.max(trailer_size.saturating_sub(1));
    }
    max_id = max_id.max(u32::try_from(pdf.len()).unwrap_or(u32::MAX - 1));
    max_id.saturating_add(1)
}

/// Extract trailer `/Info` indirect reference object number from raw PDF bytes, if present.
pub fn find_trailer_info_id(raw: &[u8]) -> Option<u32> {
    let xref_off = find_last_startxref_offset(raw)?;
    let tail = raw.get(xref_off..)?;
    let needle = b"/Info";
    let pos = tail.windows(needle.len()).rposition(|w| w == needle)?;
    parse_obj_ref_after(&tail[pos + needle.len()..])
}

fn find_trailer_size(raw: &[u8]) -> Option<u32> {
    let xref_off = find_last_startxref_offset(raw)?;
    let tail = raw.get(xref_off..)?;
    let needle = b"/Size";
    let pos = tail.windows(needle.len()).rposition(|w| w == needle)?;
    parse_u32_after(&tail[pos + needle.len()..])
}

fn parse_u32_after(slice: &[u8]) -> Option<u32> {
    let start = slice
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))?;
    let rest = &slice[start..];
    let end = rest
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    std::str::from_utf8(&rest[..end]).ok()?.parse::<u32>().ok()
}

fn parse_obj_ref_after(slice: &[u8]) -> Option<u32> {
    let start = slice
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))?;
    let rest = &slice[start..];
    let end = rest
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    let obj_num = std::str::from_utf8(&rest[..end]).ok()?.parse::<u32>().ok()?;
    let after_num = &rest[end..];
    let g_start = after_num
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))?;
    let after_ws = &after_num[g_start..];
    let g_end = after_ws
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(after_ws.len());
    if g_end == 0 {
        return None;
    }
    let after_gen = &after_ws[g_end..];
    let r_start = after_gen
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))?;
    if after_gen.get(r_start) == Some(&b'R') {
        Some(obj_num)
    } else {
        None
    }
}

// ============================================================================
// Pure-Rust PDF Object Serializer
// ============================================================================

fn write_indirect_object(out: &mut Vec<u8>, id: u32, gen: u16, val: &PdfVal) {
    out.extend_from_slice(format!("{id} {gen} obj\n").as_bytes());
    write_val(out, val);
    out.extend_from_slice(b"\nendobj\n");
}

fn write_name(out: &mut Vec<u8>, name: &[u8]) {
    out.push(b'/');
    for &b in name {
        let needs_escape = b < 0x21
            || b > 0x7E
            || matches!(
                b,
                b'#' | b'/' | b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'%'
            );
        if needs_escape {
            out.extend_from_slice(format!("#{b:02X}").as_bytes());
        } else {
            out.push(b);
        }
    }
}

fn write_str(out: &mut Vec<u8>, bytes: &[u8]) {
    if bytes.iter().all(|&b| matches!(b, 0x09 | 0x0A | 0x0D | 0x20..=0x7E)) {
        out.push(b'(');
        for &b in bytes {
            match b {
                b'(' | b')' | b'\\' => {
                    out.push(b'\\');
                    out.push(b);
                }
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\t' => out.extend_from_slice(b"\\t"),
                _ => out.push(b),
            }
        }
        out.push(b')');
    } else {
        out.push(b'<');
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        for &b in bytes {
            out.push(HEX[(b >> 4) as usize]);
            out.push(HEX[(b & 0x0F) as usize]);
        }
        out.push(b'>');
    }
}

fn write_real(out: &mut Vec<u8>, val: f64) {
    if !val.is_finite() {
        out.push(b'0');
        return;
    }
    let rounded = val.round();
    if (val - rounded).abs() < 1e-6 && rounded.abs() < (i64::MAX as f64) {
        out.extend_from_slice(format!("{}", rounded as i64).as_bytes());
        return;
    }
    // Fixed-point without scientific notation (PDF syntax forbids `1e-5`).
    let s = format!("{val:.6}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" || trimmed.is_empty() {
        out.push(b'0');
    } else {
        out.extend_from_slice(trimmed.as_bytes());
    }
}

fn write_val(out: &mut Vec<u8>, val: &PdfVal) {
    match val {
        PdfVal::Null => out.extend_from_slice(b"null"),
        PdfVal::Bool(true) => out.extend_from_slice(b"true"),
        PdfVal::Bool(false) => out.extend_from_slice(b"false"),
        PdfVal::Int(i) => out.extend_from_slice(format!("{i}").as_bytes()),
        PdfVal::Real(r) => write_real(out, *r),
        PdfVal::Str(bytes) => write_str(out, bytes),
        PdfVal::Name(name) => write_name(out, name),
        PdfVal::Ref(n, g) => out.extend_from_slice(format!("{n} {g} R").as_bytes()),
        PdfVal::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                write_val(out, item);
            }
            out.push(b']');
        }
        PdfVal::Dict(entries) => {
            out.extend_from_slice(b"<<");
            for (k, v) in entries {
                out.push(b' ');
                write_name(out, k);
                out.push(b' ');
                write_val(out, v);
            }
            out.extend_from_slice(b" >>");
        }
        PdfVal::Stream { dict, data } => {
            out.extend_from_slice(b"<<");
            for (k, v) in dict {
                if k.as_slice() == b"Length" {
                    continue;
                }
                out.push(b' ');
                write_name(out, k);
                out.push(b' ');
                write_val(out, v);
            }
            out.extend_from_slice(format!(" /Length {} >>\nstream\n", data.len()).as_bytes());
            out.extend_from_slice(data);
            out.extend_from_slice(b"\nendstream");
        }
    }
}

// ============================================================================
// Atomic Disk Save (temp sibling + sync_all + rename)
// ============================================================================

/// Write `bytes` safely via an exclusively created (`create_new(true)`) sibling temporary file,
/// `sync_all()`, and atomic `rename()`. Never touches the target file until the full payload is
/// flushed to disk, and cleans up the temporary file on any error.
pub fn write_atomic(out_path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("wathaeq");
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);

    let mut created: Option<(PathBuf, File)> = None;
    for attempt in 0u32..64 {
        let candidate = parent.join(format!(".{stem}.wathaeq-tmp-{pid}-{nanos}-{attempt}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                created = Some((candidate, f));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let (tmp_path, mut tmp_file) = created.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate unique temporary file",
        )
    })?;

    if let Err(err) = tmp_file.write_all(bytes).and_then(|_| tmp_file.sync_all()) {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(tmp_file);

    if let Err(err) = std::fs::rename(&tmp_path, out_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use pdf_writer::{Content, Filter, Finish, Name, Pdf as WPdf, Rect as WRect, Ref as WRef};

    fn make_two_page_compressed_pdf() -> Vec<u8> {
        let mut pdf = WPdf::new();
        pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        pdf.pages(WRef::new(2))
            .kids([WRef::new(3), WRef::new(5)])
            .count(2);

        let mut c1 = Content::new();
        c1.begin_text();
        c1.set_font(Name(b"F1"), 14.0);
        c1.next_line(72.0, 720.0);
        c1.show(pdf_writer::Str(b"Page One Hello"));
        c1.end_text();
        let z1 = miniz_oxide::deflate::compress_to_vec_zlib(&c1.finish(), 6);

        pdf.page(WRef::new(3))
            .parent(WRef::new(2))
            .media_box(WRect::new(0.0, 0.0, 612.0, 792.0))
            .contents(WRef::new(4))
            .resources()
            .fonts()
            .pair(Name(b"F1"), WRef::new(7));
        pdf.stream(WRef::new(4), &z1).filter(Filter::FlateDecode);

        let mut c2 = Content::new();
        c2.begin_text();
        c2.set_font(Name(b"F1"), 14.0);
        c2.next_line(72.0, 720.0);
        c2.show(pdf_writer::Str(b"Page Two World"));
        c2.end_text();
        let z2 = miniz_oxide::deflate::compress_to_vec_zlib(&c2.finish(), 6);

        pdf.page(WRef::new(5))
            .parent(WRef::new(2))
            .media_box(WRect::new(0.0, 0.0, 612.0, 792.0))
            .contents(WRef::new(6))
            .resources()
            .fonts()
            .pair(Name(b"F1"), WRef::new(7));
        pdf.stream(WRef::new(6), &z2).filter(Filter::FlateDecode);

        pdf.type1_font(WRef::new(7)).base_font(Name(b"Helvetica"));
        pdf.finish()
    }

    #[test]
    fn compact_save_gcs_unreachable_objects_and_preserves_compressed_streams() {
        let raw = make_two_page_compressed_pdf();
        let doc = Document::open(raw, Limits::standalone()).expect("open source");

        let mut builder = PdfBuilder::new();
        let catalog_id = builder.alloc_id();
        let pages_id = builder.alloc_id();
        let mut copier = PdfCopier::new(doc.raw_pdf(), Limits::standalone());
        // Import only page 2 (index 1) and add an unreachable garbage object.
        let p2_id = copier.import_page(1, pages_id, &mut builder).expect("import page 2");
        let _orphan = builder.add_object(PdfVal::Str(b"UNREACHABLE_GARBAGE".to_vec()));

        builder.set_object(
            pages_id,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(p2_id)])),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        builder.set_object(
            catalog_id,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(pages_id)),
            ]),
        );
        builder.set_catalog_id(catalog_id);

        let out = builder
            .finish_compact(Limits::standalone())
            .expect("compact save");
        assert!(
            !out.windows(b"UNREACHABLE_GARBAGE".len())
                .any(|w| w == b"UNREACHABLE_GARBAGE"),
            "GC must drop unreachable objects"
        );
        assert!(
            out.windows(b"/FlateDecode".len())
                .any(|w| w == b"/FlateDecode"),
            "untouched compressed stream filter must be preserved"
        );

        let reopened = Document::open(out, Limits::standalone()).expect("reopen compacted PDF");
        assert_eq!(reopened.page_count(), 1);
        assert!(reopened.page_text(0).unwrap().text.contains("Page Two World"));
    }

    #[test]
    fn incremental_save_preserves_original_bytes_verbatim_and_updates_rotation() {
        let raw = make_two_page_compressed_pdf();
        let doc = Document::open(raw.clone(), Limits::standalone()).expect("open source");
        let p0 = &doc.raw_pdf().pages()[0];
        let p0_id = p0.raw().obj_id().expect("page 0 obj id").obj_number;

        // Convert page 0 dict directly and add /Rotate 90 without touching any other object.
        let mut updates = BTreeMap::new();
        let mut page_dict = Vec::new();
        for (k, v) in p0.raw().entries() {
            let val = match v {
                MaybeRef::Ref(r) => PdfVal::Ref(r.obj_number, r.gen_number as u16),
                MaybeRef::NotRef(HObject::Name(n)) => PdfVal::Name(n.as_ref().to_vec()),
                MaybeRef::NotRef(HObject::Array(a)) => {
                    let mut arr = Vec::new();
                    for it in a.raw_iter() {
                        if let MaybeRef::NotRef(HObject::Number(n)) = it {
                            arr.push(PdfVal::Real(n.as_f64()));
                        }
                    }
                    PdfVal::Array(arr)
                }
                MaybeRef::NotRef(HObject::Dict(d)) => {
                    let mut sub = PdfBuilder::new();
                    let mut copier = PdfCopier::new(doc.raw_pdf(), Limits::standalone());
                    // Direct simple dict conversion preserving original refs
                    let _ = (&mut sub, &mut copier);
                    let mut entries = Vec::new();
                    for (dk, dv) in d.entries() {
                        if let MaybeRef::NotRef(HObject::Dict(fd)) = dv {
                            let mut f_entries = Vec::new();
                            for (fk, fv) in fd.entries() {
                                if let MaybeRef::Ref(r) = fv {
                                    f_entries.push((
                                        fk.as_ref().to_vec(),
                                        PdfVal::Ref(r.obj_number, r.gen_number as u16),
                                    ));
                                }
                            }
                            entries.push((dk.as_ref().to_vec(), PdfVal::Dict(f_entries)));
                        }
                    }
                    PdfVal::Dict(entries)
                }
                _ => continue,
            };
            page_dict.push((k.as_ref().to_vec(), val));
        }
        let mut p0_val = PdfVal::Dict(page_dict);
        p0_val.dict_set(b"Rotate", PdfVal::Int(90));
        updates.insert(p0_id, p0_val);

        let prev_size = estimate_prev_xref_size(doc.raw_pdf());
        let root_id = doc.raw_pdf().xref().root_id().obj_number;
        let inc = write_incremental_update(&raw, false, &updates, root_id, None, prev_size)
            .expect("incremental save");

        assert!(
            inc.starts_with(&raw),
            "incremental update MUST preserve every original byte verbatim"
        );
        let reopened = Document::open(inc, Limits::standalone()).expect("reopen incremental PDF");
        assert_eq!(reopened.page_count(), 2);
        assert_eq!(reopened.page_info(0).unwrap().rotation, 90);
        assert_eq!(reopened.page_info(1).unwrap().rotation, 0);
        assert!(reopened.page_text(0).unwrap().text.contains("Page One Hello"));
    }

    #[test]
    fn incremental_save_works_on_xref_stream_pdfs() {
        let mut pdf = WPdf::new();
        pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        pdf.page(WRef::new(3))
            .parent(WRef::new(2))
            .media_box(WRect::new(0.0, 0.0, 612.0, 792.0));
        let raw = pdf.finish_with_xref_stream(WRef::new(4));

        let doc = Document::open(raw.clone(), Limits::standalone()).expect("open xref-stream PDF");
        let mut updates = BTreeMap::new();
        updates.insert(
            3,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(2)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Rotate".to_vec(), PdfVal::Int(180)),
            ]),
        );
        let prev_size = estimate_prev_xref_size(doc.raw_pdf());
        let inc = write_incremental_update(&raw, false, &updates, 1, None, prev_size)
            .expect("incremental xref-stream save");

        assert!(inc.starts_with(&raw));
        let reopened = Document::open(inc, Limits::standalone()).expect("reopen");
        assert_eq!(reopened.page_info(0).unwrap().rotation, 180);
    }
}
