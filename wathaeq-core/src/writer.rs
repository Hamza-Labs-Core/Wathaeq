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
//! - Native atomic write-to-sibling-temp + `sync_all()` + `rename()` (`write_atomic`).

use crate::error::{Error, Result};
use crate::image_io::{DecodedImage, ImageColor};
use crate::layers::Layer;
use crate::limits::Limits;
use crate::needs::{Names, Needs, TABLES};
use crate::security::{inspect_base_xref, BaseXrefInfo};
use hayro_syntax::object::{
    Array as HArray, Dict as HDict, MaybeRef, Name as HName, Object as HObject, ObjectIdentifier,
    Stream as HStream, String as HString,
};
use hayro_syntax::page::Rotation;
use hayro_syntax::xref::XRef;
use hayro_syntax::Pdf;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
#[cfg(not(target_arch = "wasm32"))]
use crate::unfinished::{Name, Work};
#[cfg(not(target_arch = "wasm32"))]
use std::{
    fs::File,
    io::Write,
    path::Path,
};

/// Serialization strategy when saving a modified PDF.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SaveMode {
    /// Append modified/new objects + incremental xref/trailer, keeping original bytes verbatim.
    /// Safe for signed PDFs (original byte prefix is untouched) and the default for edits.
    #[default]
    Incremental,
    /// Full rewrite with reachability garbage-collection from `/Catalog`, compressed `/ObjStm`
    /// object streams, and a compressed `/Type /XRef` stream, dropping deleted unreachable objects.
    Compact,
}

/// Options controlling how an edited PDF is materialized to bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SaveOptions {
    /// Incremental (default) or Compact/GC rewrite.
    pub mode: SaveMode,
    /// Explicitly allow writing unencrypted PDF output when any source document was encrypted.
    /// Defaults to `false` so password-opened PDFs are never silently saved decrypted.
    pub allow_decrypt: bool,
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
    pub(crate) fn collect_refs(&self, out: &mut Vec<u32>) {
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
    pub(crate) fn remap_refs(&mut self, map: &HashMap<u32, u32>) {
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

/// A new file, and whether all of it is known.
#[derive(Debug, Clone)]
pub struct Written {
    /// The file.
    pub bytes: Vec<u8>,
    /// Something in it could not be read to its end. Its pictures, fonts and drawings were all
    /// kept, so some of them can be from other pages, deleted ones too.
    pub unclear: bool,
}

/// In-memory PDF object builder supporting lossless imports, GC compaction, and incremental updates.
pub struct PdfBuilder {
    objects: BTreeMap<u32, PdfVal>,
    generations: HashMap<u32, u16>,
    next_id: u32,
    exhausted: bool,
    catalog_id: u32,
    info_id: Option<u32>,
    version: (u8, u8),
    unclear: bool,
    /// Layers that were copied, by their new numbers.
    layers: BTreeMap<u32, Layer>,
}

impl Default for PdfBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// The colours of a picture without a profile.
fn device_space(color: ImageColor) -> &'static [u8] {
    match color {
        ImageColor::Gray => b"DeviceGray",
        ImageColor::Rgb => b"DeviceRGB",
        ImageColor::Cmyk => b"DeviceCMYK",
    }
}

impl PdfBuilder {
    /// Highest object ID that can be allocated while leaving room for a trailing XRef stream
    /// object and `/Size <= u32::MAX`.
    const MAX_ALLOCATABLE_ID: u32 = u32::MAX - 2;

    /// Create a fresh builder starting at object ID 1.
    pub fn new() -> Self {
        Self {
            objects: BTreeMap::new(),
            generations: HashMap::new(),
            next_id: 1,
            exhausted: false,
            catalog_id: 0,
            info_id: None,
            version: (1, 7),
            unclear: false,
            layers: BTreeMap::new(),
        }
    }

    /// Create a builder whose newly allocated IDs start strictly above `max_existing_id`
    /// (used for incremental updates on top of an existing PDF), returning `Err(Error::BudgetExceeded)`
    /// if the 32-bit PDF object identifier space is exhausted.
    pub fn try_with_start_after(max_existing_id: u32) -> Result<Self> {
        let next = max_existing_id
            .checked_add(1)
            .filter(|&n| n <= Self::MAX_ALLOCATABLE_ID)
            .ok_or_else(|| {
                Error::BudgetExceeded(
                    "PDF object identifier space exhausted; cannot allocate incremental object IDs"
                        .to_string(),
                )
            })?;
        Ok(Self {
            objects: BTreeMap::new(),
            generations: HashMap::new(),
            next_id: next.max(1),
            exhausted: false,
            catalog_id: 0,
            info_id: None,
            version: (1, 7),
            unclear: false,
            layers: BTreeMap::new(),
        })
    }

    /// Create a builder whose newly allocated IDs start at `min_next_id` (marking the allocator
    /// exhausted if `min_next_id` exceeds the safe allocation ceiling).
    pub fn with_start_id(min_next_id: u32) -> Self {
        let exhausted = min_next_id > Self::MAX_ALLOCATABLE_ID;
        Self {
            objects: BTreeMap::new(),
            generations: HashMap::new(),
            next_id: min_next_id.max(1),
            exhausted,
            catalog_id: 0,
            info_id: None,
            version: (1, 7),
            unclear: false,
            layers: BTreeMap::new(),
        }
    }

    /// See [`Written::unclear`].
    pub(crate) fn is_unclear(&self) -> bool {
        self.unclear
    }

    pub(crate) fn layers(&self) -> &BTreeMap<u32, Layer> {
        &self.layers
    }

    pub(crate) fn version(&self) -> (u8, u8) {
        self.version
    }

    /// Set the PDF header version (default `(1, 7)`).
    pub fn set_version(&mut self, major: u8, minor: u8) {
        self.version = (major, minor);
    }

    /// Allocate a fresh indirect object ID, failing closed if the 32-bit object ID space is exhausted.
    pub fn try_alloc_id(&mut self) -> Result<u32> {
        if self.exhausted || self.next_id == 0 || self.next_id > Self::MAX_ALLOCATABLE_ID {
            self.exhausted = true;
            return Err(Error::BudgetExceeded(
                "PDF object identifier space exhausted".to_string(),
            ));
        }
        let id = self.next_id;
        if id == Self::MAX_ALLOCATABLE_ID {
            self.exhausted = true;
            self.next_id = u32::MAX;
        } else {
            self.next_id = id + 1;
        }
        Ok(id)
    }

    /// Allocate a fresh indirect object ID (for infallible fresh builders with small object counts).
    pub fn alloc_id(&mut self) -> u32 {
        self.try_alloc_id()
            .expect("PdfBuilder object identifier space exhausted")
    }

    /// Append a temporary print layout to a builder containing only prepared forms.
    pub(crate) fn with_layout<T>(
        &mut self,
        write: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let start = self.next_id;
        let result = write(self);
        drop(self.objects.split_off(&start));
        self.next_id = start;
        self.exhausted = false;
        self.catalog_id = 0;
        self.info_id = None;
        result
    }

    /// Highest allocated object ID + 1.
    pub fn next_id(&self) -> u32 {
        self.next_id
    }

    /// Insert or replace an indirect object at `id` (generation 0 unless previously set).
    pub fn set_object(&mut self, id: u32, val: PdfVal) {
        if id >= self.next_id {
            match id.checked_add(1) {
                Some(n) if n <= Self::MAX_ALLOCATABLE_ID => self.next_id = n,
                _ => {
                    self.next_id = u32::MAX;
                    self.exhausted = true;
                }
            }
        }
        self.objects.insert(id, val);
    }

    /// Insert or replace an indirect object at `(id, gen)`, preserving nonzero generations for
    /// incremental updates.
    pub fn set_object_with_gen(&mut self, id: u32, gen: u16, val: PdfVal) {
        if gen != 0 {
            self.generations.insert(id, gen);
        } else {
            self.generations.remove(&id);
        }
        self.set_object(id, val);
    }

    /// Recorded generation number for `id` (defaults to `0`).
    pub fn object_gen(&self, id: u32) -> u16 {
        self.generations.get(&id).copied().unwrap_or(0)
    }

    /// Map of all nonzero generation numbers recorded in this builder.
    pub fn generations(&self) -> &HashMap<u32, u16> {
        &self.generations
    }

    /// Allocate a new ID and store `val`, returning its ID or `Err(Error::BudgetExceeded)` on overflow.
    pub fn try_add_object(&mut self, val: PdfVal) -> Result<u32> {
        let id = self.try_alloc_id()?;
        self.objects.insert(id, val);
        Ok(id)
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

    /// Snapshot live IDs before a compact rewrite. The writer recomputes reachability
    /// after the caller has removed links.
    pub(crate) fn live_ids(&self, limits: Limits) -> Result<Vec<u32>> {
        Ok(self.surviving(limits)?.0)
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
    pub fn try_embed_image_xobject(&mut self, img: &DecodedImage) -> Result<u32> {
        // The strictest limits a file is opened with.
        self.embed_image_with_limits(img, Limits::attachment())
    }

    /// A JPEG file as it is. It is taken over, since a print job can have very many of them.
    pub(crate) fn embed_jpeg(
        &mut self,
        (width, height): (u32, u32),
        color: ImageColor,
        jpeg: Vec<u8>,
    ) -> Result<u32> {
        let mut dict = vec![
            (b"Type".to_vec(), PdfVal::name(b"XObject")),
            (b"Subtype".to_vec(), PdfVal::name(b"Image")),
            (b"Width".to_vec(), PdfVal::Int(i64::from(width))),
            (b"Height".to_vec(), PdfVal::Int(i64::from(height))),
            (b"ColorSpace".to_vec(), PdfVal::name(device_space(color))),
            (b"BitsPerComponent".to_vec(), PdfVal::Int(8)),
            (b"Filter".to_vec(), PdfVal::name(b"DCTDecode")),
        ];
        if color == ImageColor::Cmyk && crate::image_io::adobe_jpeg(&jpeg) {
            // Adobe CMYK and YCCK use inverted samples. Plain CMYK does not.
            let inverted = [1, 0, 1, 0, 1, 0, 1, 0].map(PdfVal::Int);
            dict.push((b"Decode".to_vec(), PdfVal::Array(inverted.to_vec())));
        }
        self.try_add_object(PdfVal::Stream { dict, data: jpeg })
    }

    /// Our own readers, with these `limits`, never refuse the picture.
    pub(crate) fn embed_image_with_limits(
        &mut self,
        img: &DecodedImage,
        limits: Limits,
    ) -> Result<u32> {
        if let Some(jpeg) = &img.raw_jpeg {
            return self.embed_jpeg((img.width, img.height), img.color, jpeg.clone());
        }
        let cs = device_space(img.color);

        let mut plane = |pixels: &[u8], color: &[u8], mask: Option<u32>| {
            let mut dict = vec![
                (b"Type".to_vec(), PdfVal::name(b"XObject")),
                (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                (b"Width".to_vec(), PdfVal::Int(i64::from(img.width))),
                (b"Height".to_vec(), PdfVal::Int(i64::from(img.height))),
                (b"ColorSpace".to_vec(), PdfVal::name(color)),
                (b"BitsPerComponent".to_vec(), PdfVal::Int(8)),
            ];
            if let Some(id) = mask {
                dict.push((b"SMask".to_vec(), PdfVal::obj_ref(id)));
            }
            dict.push((b"Filter".to_vec(), PdfVal::name(b"FlateDecode")));
            let data = compress_within(pixels, limits);
            self.try_add_object(PdfVal::Stream { dict, data })
        };
        let mask = img
            .alpha
            .as_deref()
            .map(|alpha| plane(alpha, b"DeviceGray", None))
            .transpose()?;
        plane(&img.pixels, cs, mask)
    }

    /// Embed a `DecodedImage` as a PDF Image XObject (convenience wrapper over `try_embed_image_xobject`).
    pub fn embed_image_xobject(&mut self, img: &DecodedImage) -> u32 {
        self.try_embed_image_xobject(img)
            .expect("PdfBuilder object identifier space exhausted")
    }

    /// Garbage-collect unreachable objects via BFS from `/Catalog` (and `/Info`), renumber
    /// surviving objects `1..=N`, pack non-stream objects into compressed PDF 1.5+ `/ObjStm`
    /// streams, and serialize with a Flate-compressed `/Type /XRef` stream.
    #[tracing::instrument(level = "debug", skip(self), fields(objects = self.objects.len()))]
    pub fn finish_compact(&self, limits: Limits) -> Result<Vec<u8>> {
        self.finish_with_id(limits, None)
    }

    pub(crate) fn finish_with_id(&self, limits: Limits, id: Option<[u8; 16]>) -> Result<Vec<u8>> {
        let (reachable, remap) = self.surviving(limits.clamped())?;
        let new_catalog = remap[&self.catalog_id];
        let new_info = self.info_id.and_then(|i| remap.get(&i).copied());

        let mut out = Vec::with_capacity(8192);
        let (maj, min) = if self.version < (1, 5) {
            (1, 5)
        } else {
            self.version
        };
        // Write 4 high-bit binary comment bytes per PDF 1.7 §7.5.2.
        out.extend_from_slice(format!("%PDF-{maj}.{min}\n%").as_bytes());
        out.extend_from_slice(&[0xE2, 0xE3, 0xCF, 0xD3, b'\n']);

        // XRef entry table indexed by object number: `(type, field2, field3)`.
        // - type 0: free `(0, 0, 65535)`
        // - type 1: uncompressed in-use `(1, byte_offset, 0)`
        // - type 2: compressed in `/ObjStm` `(2, objstm_obj_num, index_in_objstm)`
        let mut xref_entries: BTreeMap<u32, (u8, u32, u16)> = BTreeMap::new();
        xref_entries.insert(0, (0, 0, 65535));

        let mut next_extra_id = (reachable.len() as u32)
            .checked_add(1)
            .ok_or_else(|| Error::BudgetExceeded("PDF object ID space exhausted".to_string()))?;

        // Pack non-stream objects into bounded `/ObjStm` batches (<= 100 objects and <= 256 KiB
        // uncompressed each) while emitting `PdfVal::Stream` objects directly.
        const MAX_OBJSTM_OBJECTS: usize = 100;
        const MAX_OBJSTM_BYTES: usize = 256 * 1024;
        // The copy is opened with any of the limits, not only with those it was made under.
        let strictest = Limits::attachment().max_stream_expansion_ratio;
        let readers = Limits {
            max_stream_expansion_ratio: limits.max_stream_expansion_ratio.min(strictest),
            ..limits
        };

        let mut objstm_header = Vec::<u8>::new();
        let mut objstm_body = Vec::<u8>::new();
        let mut objstm_members = Vec::<u32>::new();

        let flush_objstm = |out: &mut Vec<u8>,
                            xref_entries: &mut BTreeMap<u32, (u8, u32, u16)>,
                            next_extra_id: &mut u32,
                            header: &mut Vec<u8>,
                            body: &mut Vec<u8>,
                            members: &mut Vec<u32>|
         -> Result<()> {
            if members.is_empty() {
                return Ok(());
            }
            let objstm_id = *next_extra_id;
            *next_extra_id = objstm_id.checked_add(1).ok_or_else(|| {
                Error::BudgetExceeded("PDF object ID space exhausted".to_string())
            })?;

            let first = header.len();
            let mut raw = Vec::with_capacity(first + body.len());
            raw.extend_from_slice(header);
            raw.extend_from_slice(body);
            let compressed = compress_within(&raw, readers);

            let offset = u32::try_from(out.len()).map_err(|_| {
                Error::BudgetExceeded("compact PDF output exceeds 4 GiB".to_string())
            })?;
            let objstm_val = PdfVal::Stream {
                dict: vec![
                    (b"Type".to_vec(), PdfVal::name(b"ObjStm")),
                    (b"N".to_vec(), PdfVal::Int(members.len() as i64)),
                    (b"First".to_vec(), PdfVal::Int(first as i64)),
                    (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
                ],
                data: compressed,
            };
            write_indirect_object(out, objstm_id, 0, &objstm_val, RealFormat::Compact);
            xref_entries.insert(objstm_id, (1, offset, 0));
            for (idx, &member_id) in members.iter().enumerate() {
                xref_entries.insert(member_id, (2, objstm_id, idx as u16));
            }
            header.clear();
            body.clear();
            members.clear();
            Ok(())
        };

        let mut serialized_scratch = Vec::<u8>::new();
        for &old_id in &reachable {
            let new_id = remap[&old_id];
            let mut val = self.objects[&old_id].clone();
            val.remap_refs(&remap);

            if matches!(val, PdfVal::Stream { .. }) {
                let offset = u32::try_from(out.len()).map_err(|_| {
                    Error::BudgetExceeded("compact PDF output exceeds 4 GiB".to_string())
                })?;
                write_indirect_object(&mut out, new_id, 0, &val, RealFormat::Compact);
                xref_entries.insert(new_id, (1, offset, 0));
            } else {
                serialized_scratch.clear();
                write_val(&mut serialized_scratch, &val, RealFormat::Compact);
                if serialized_scratch.len() > MAX_OBJSTM_BYTES {
                    // Very large non-stream object: emit directly as a normal indirect object.
                    let offset = u32::try_from(out.len()).map_err(|_| {
                        Error::BudgetExceeded("compact PDF output exceeds 4 GiB".to_string())
                    })?;
                    write_indirect_object(&mut out, new_id, 0, &val, RealFormat::Compact);
                    xref_entries.insert(new_id, (1, offset, 0));
                    continue;
                }
                if !objstm_members.is_empty()
                    && (objstm_members.len() >= MAX_OBJSTM_OBJECTS
                        || objstm_header.len() + objstm_body.len() + serialized_scratch.len() + 32
                            > MAX_OBJSTM_BYTES)
                {
                    flush_objstm(
                        &mut out,
                        &mut xref_entries,
                        &mut next_extra_id,
                        &mut objstm_header,
                        &mut objstm_body,
                        &mut objstm_members,
                    )?;
                }
                let rel_offset = objstm_body.len();
                objstm_header.extend_from_slice(format!("{new_id} {rel_offset} ").as_bytes());
                objstm_body.extend_from_slice(&serialized_scratch);
                objstm_body.push(b'\n');
                objstm_members.push(new_id);
            }
        }
        flush_objstm(
            &mut out,
            &mut xref_entries,
            &mut next_extra_id,
            &mut objstm_header,
            &mut objstm_body,
            &mut objstm_members,
        )?;

        let xref_stream_id = next_extra_id;
        let size = xref_stream_id
            .checked_add(1)
            .ok_or_else(|| Error::BudgetExceeded("PDF object ID space exhausted".to_string()))?;
        let xref_offset = out.len();
        let xref_offset_u32 = u32::try_from(xref_offset)
            .map_err(|_| Error::BudgetExceeded("compact PDF output exceeds 4 GiB".to_string()))?;
        xref_entries.insert(xref_stream_id, (1, xref_offset_u32, 0));

        // Build contiguous `[1, 4, 2]` binary XRef stream covering `0..size`.
        let mut xref_raw = Vec::with_capacity((size as usize) * 7);
        for id in 0..size {
            let (ty, f2, f3) = xref_entries.get(&id).copied().unwrap_or((0, 0, 65535));
            xref_raw.push(ty);
            xref_raw.extend_from_slice(&f2.to_be_bytes());
            xref_raw.extend_from_slice(&f3.to_be_bytes());
        }
        let xref_compressed = miniz_oxide::deflate::compress_to_vec_zlib(&xref_raw, 6);

        let mut xref_dict = vec![
            (b"Type".to_vec(), PdfVal::name(b"XRef")),
            (b"Size".to_vec(), PdfVal::Int(i64::from(size))),
            (b"Root".to_vec(), PdfVal::obj_ref(new_catalog)),
            (
                b"W".to_vec(),
                PdfVal::Array(vec![PdfVal::Int(1), PdfVal::Int(4), PdfVal::Int(2)]),
            ),
            (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
        ];
        if let Some(id) = id {
            let id = PdfVal::Str(id.to_vec());
            xref_dict.push((b"ID".to_vec(), PdfVal::Array(vec![id.clone(), id])));
        }
        if let Some(info) = new_info {
            xref_dict.push((b"Info".to_vec(), PdfVal::obj_ref(info)));
        }
        let xref_obj = PdfVal::Stream {
            dict: xref_dict,
            data: xref_compressed,
        };
        write_indirect_object(&mut out, xref_stream_id, 0, &xref_obj, RealFormat::Compact);
        out.extend_from_slice(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
        Ok(out)
    }

    /// The objects reachable from the catalog, in order, and the number each one gets.
    pub(crate) fn surviving(&self, limits: Limits) -> Result<(Vec<u32>, HashMap<u32, u32>)> {
        if self.catalog_id == 0 || !self.objects.contains_key(&self.catalog_id) {
            return Err(Error::InvalidPdf(
                "PDF builder has no /Catalog object".to_string(),
            ));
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
        Ok((reachable, remap))
    }
}

/// Source references belonging to one print builder, without borrowing the document.
pub(crate) struct PrintImports {
    map: HashMap<ObjectIdentifier, u32>,
    pruned: HashSet<ObjectIdentifier>,
    copied_count: usize,
}

/// Lossless, cycle-safe, depth-bounded copier importing objects from a source `hayro_syntax::Pdf`
/// into a destination `PdfBuilder`.
pub struct PdfCopier<'a> {
    pdf: &'a Pdf,
    limits: Limits,
    map: HashMap<ObjectIdentifier, u32>,
    pruned: HashSet<ObjectIdentifier>,
    duplicated_annots: Vec<(u32, u32)>,
    copied_count: usize,
    /// How many more bytes of streams may be copied.
    room: usize,
    no_layers: bool,
    for_paper: bool,
    needs: Needs,
    /// Some pages are left out, so nothing that stands for the whole document may come along.
    partial: bool,
    /// The structure for screen readers stays behind.
    no_structure: bool,
    /// The form fields that come along, once that is known.
    fields: Option<HashSet<ObjectIdentifier>>,
    /// The fonts that the text of form fields names, once somebody asked.
    typed_with: Option<HashSet<Vec<u8>>>,
    /// The layers of the document, once something was copied.
    layers: Option<HashMap<ObjectIdentifier, Layer>>,
}

/// A page, a part of the page tree, or the catalog, which leads to everything. Those that are taken
/// along have their numbers before anything names them, so any other one was deleted earlier or is
/// left out now.
fn is_left_behind(obj: &HObject<'_>) -> bool {
    let HObject::Dict(dict) = obj else {
        return false;
    };
    match dict.get::<HName<'_>>(b"Type").as_deref() {
        Some(kind) => matches!(kind, b"Page" | b"Pages" | b"Catalog"),
        None => {
            dict.contains_key(b"Contents")
                && dict.contains_key(b"Parent")
                && (dict.contains_key(b"MediaBox") || dict.contains_key(b"Resources"))
        }
    }
}

/// Whether anything written inside `obj` itself is a dictionary that `is` says yes to.
fn inside(obj: &HObject<'_>, depth: usize, is: &mut dyn FnMut(&HDict<'_>) -> bool) -> bool {
    let mut each = |item: MaybeRef<HObject<'_>>| match item {
        MaybeRef::NotRef(item) if depth < 16 => inside(&item, depth + 1, is),
        _ => false,
    };
    match obj {
        HObject::Array(items) => items.raw_iter().any(each),
        HObject::Dict(dict) => dict.entries().any(|(_, item)| each(item)) || is(dict),
        _ => false,
    }
}

impl<'a> PdfCopier<'a> {
    /// Create a copier bound to `pdf` enforcing `limits`.
    pub fn new(pdf: &'a Pdf, limits: Limits) -> Self {
        Self {
            pdf,
            limits: limits.clamped(),
            map: HashMap::new(),
            pruned: HashSet::new(),
            duplicated_annots: Vec::new(),
            copied_count: 0,
            room: usize::MAX,
            no_layers: false,
            for_paper: false,
            needs: Needs::new(limits.clamped()),
            partial: false,
            no_structure: false,
            fields: None,
            typed_with: None,
            layers: None,
        }
    }

    pub(crate) fn resume_print(&mut self, imports: Option<PrintImports>) {
        self.drop_layers();
        if let Some(saved) = imports {
            self.map = saved.map;
            self.pruned = saved.pruned;
            self.copied_count = saved.copied_count;
        } else {
            self.mark_source_pages_tree_pruned();
        }
    }

    pub(crate) fn print_imports(self) -> PrintImports {
        PrintImports {
            map: self.map,
            pruned: self.pruned,
            copied_count: self.copied_count,
        }
    }

    /// Refuse to copy more than this many bytes of streams.
    pub(crate) fn keep_within(&mut self, bytes: usize) {
        self.room = bytes;
    }

    /// Copy what is on layers as if it was on none. The new file then shows all of it, and does
    /// not have the names of the layers.
    pub(crate) fn drop_layers(&mut self) {
        self.no_layers = true;
    }

    /// Copy drawings for paper: without what other apps keep in them for themselves, and not at
    /// all when nobody can say what they use. Such a page is left out and named.
    pub(crate) fn for_paper(&mut self) {
        self.for_paper = true;
    }

    /// Some pages of the document are left out.
    pub(crate) fn is_partial(&self) -> bool {
        self.partial
    }

    /// Pages were deleted in an earlier save that kept them in the file: a form field that is on no
    /// other page, or a part of the document for one recipient, still names one that the file does
    /// not show. A page that was only replaced has its fields on the new one too.
    pub(crate) fn look_for_lost(&mut self) {
        let xref = self.pdf.xref();
        let catalog = xref.get::<HDict<'_>>(xref.root_id());
        let asks = [b"AcroForm".as_slice(), b"DPartRoot"];
        if self.partial || !catalog.is_some_and(|c| asks.iter().any(|key| c.contains_key(key))) {
            return;
        }
        let shown: HashSet<ObjectIdentifier> =
            self.pdf.pages().iter().filter_map(|page| page.raw().obj_id()).collect();
        let is_field = |d: &HDict<'_>| {
            d.get::<HName<'_>>(b"Subtype").as_deref() == Some(b"Widget".as_slice())
        };
        let is_page = |d: &HDict<'_>| {
            d.get::<HName<'_>>(b"Type").as_deref() == Some(b"Page".as_slice())
        };
        let name = |field: &HDict<'_>| {
            let mut out: Vec<Vec<u8>> = Vec::new();
            let mut at = Some(field.clone());
            for _ in 0..32 {
                let Some(part) = at else { break };
                out.extend(part.get::<HString<'_>>(b"T").map(|t| t.as_bytes().to_vec()));
                at = part.get::<HDict<'_>>(b"Parent");
            }
            out
        };
        let mut placed: HashSet<Vec<Vec<u8>>> = HashSet::new();
        for page in self.pdf.pages().iter() {
            let annots = page.raw().get::<HArray<'_>>(b"Annots");
            let annots = annots.iter().flat_map(|a| a.filter_iter::<HDict<'_>>());
            placed.extend(annots.filter(|annot| is_field(annot)).map(|field| name(&field)));
        }
        let is_lost_field = |d: &HDict<'_>| {
            is_field(d) && {
                let name = name(d);
                !name.is_empty() && !placed.contains(&name)
            }
        };
        let names_lost = |d: &HDict<'_>, key: &[u8]| {
            let id = d.get_ref(key).map(ObjectIdentifier::from);
            id.is_some_and(|id| {
                !shown.contains(&id) && xref.get::<HDict<'_>>(id).is_some_and(|d| is_page(&d))
            })
        };
        self.partial = self.pdf.objects().into_iter().any(|object| {
            let HObject::Dict(dict) = &object else {
                return false;
            };
            if is_page(dict) && dict.obj_id().is_some_and(|id| !shown.contains(&id)) {
                let annots = dict.get::<HArray<'_>>(b"Annots");
                return annots
                    .iter()
                    .flat_map(|a| a.filter_iter::<HDict<'_>>())
                    .any(|annot| is_lost_field(&annot));
            }
            names_lost(dict, b"P") && is_lost_field(dict)
                || names_lost(dict, b"Start")
                || names_lost(dict, b"End")
        });
    }

    /// Leave out all pages but `pages`, all annotations but `annots`, and what belongs only to
    /// them: form fields without a place on a page that stays, and the values of the whole form
    /// that some forms keep a second time. The pages that stay must have their numbers already.
    pub(crate) fn leave_rest(
        &mut self,
        pages: &HashSet<usize>,
        annots: &HashMap<ObjectIdentifier, u32>,
        structure: bool,
    ) {
        self.no_structure = !structure;
        let mut taken = HashSet::new();
        for (index, page) in self.pdf.pages().iter().enumerate() {
            let id = page.raw().obj_id();
            if pages.contains(&index) {
                taken.extend(id);
            } else {
                self.partial = true;
                if let Some(id) = id {
                    self.mark_pruned(id);
                }
            }
            let list = page.raw().get::<HArray<'_>>(b"Annots");
            for annot in list.iter().flat_map(HArray::raw_iter) {
                let id = annot.as_obj_ref().map(ObjectIdentifier::from);
                if let Some(id) = id.filter(|id| !annots.contains_key(id)) {
                    self.partial = true;
                    self.mark_pruned(id);
                }
            }
        }
        self.look_for_lost();
        let xref = self.pdf.xref();
        let form = xref
            .get::<HDict<'_>>(xref.root_id())
            .and_then(|root| root.get::<HDict<'_>>(b"AcroForm"));
        let Some(list) = form.and_then(|form| form.get::<HArray<'_>>(b"Fields")) else {
            return;
        };
        let mut seen = HashSet::new();
        for field in list.raw_iter().filter_map(|f| f.as_obj_ref()) {
            self.field_stays(field.into(), annots, &taken, &mut seen, 0);
        }
        seen.retain(|id| !self.pruned.contains(id));
        self.fields = Some(seen);
    }

    fn field_stays(
        &mut self,
        id: ObjectIdentifier,
        annots: &HashMap<ObjectIdentifier, u32>,
        pages: &HashSet<ObjectIdentifier>,
        seen: &mut HashSet<ObjectIdentifier>,
        depth: usize,
    ) -> bool {
        if depth > self.limits.max_depth || !seen.insert(id) {
            return true;
        }
        let Some(field) = self.pdf.xref().get::<HDict<'_>>(id) else {
            return false;
        };
        let page = field.get_ref(b"P").map(ObjectIdentifier::from);
        let mut stays = annots.contains_key(&id)
            || !self.is_pruned(id) && page.is_some_and(|page| pages.contains(&page));
        let kids = field.get::<HArray<'_>>(b"Kids");
        for kid in kids.iter().flat_map(HArray::raw_iter) {
            if let Some(kid) = kid.as_obj_ref() {
                stays |= self.field_stays(kid.into(), annots, pages, seen, depth + 1);
            }
        }
        if !stays && self.partial {
            self.mark_pruned(id);
        }
        stays
    }

    /// `list` without what is not among `names`, or `None` when it can be copied as it is.
    /// Without `names` nobody knows what is used, so all of it stays.
    fn only_used(
        &mut self,
        list: &HDict<'_>,
        names: Option<Names>,
        dst: &mut PdfBuilder,
        depth: usize,
    ) -> Result<Option<PdfVal>> {
        let table_of = |key: &[u8]| TABLES.into_iter().find(|table| *table == key);
        let Some(names) = names else {
            dst.unclear |= list.keys().any(|key| {
                table_of(&key).is_some()
                    && list.get::<HDict<'_>>(&key).is_some_and(|d| !d.is_empty())
            });
            return Ok(None);
        };
        let keeps = |table: &'static [u8], name: &[u8]| {
            // These stand for the plain colours without being named.
            let plain = table == b"ColorSpace" && name.starts_with(b"Default");
            plain || names.contains(&(table, name.to_vec()))
        };
        let whole = list.keys().all(|key| match table_of(&key) {
            Some(table) => list
                .get::<HDict<'_>>(table)
                .is_none_or(|entries| entries.keys().all(|name| keeps(table, &name))),
            None => key.as_ref() == b"ProcSet",
        });
        if whole {
            return Ok(None);
        }
        let mut out = Vec::new();
        for (key, val) in list.entries() {
            let Some(table) = table_of(&key) else {
                if key.as_ref() == b"ProcSet" {
                    let val = self.convert_maybe_ref(val, dst, depth + 1)?;
                    out.push((key.as_ref().to_vec(), val));
                }
                continue;
            };
            let Some(entries) = list.get::<HDict<'_>>(table) else {
                continue;
            };
            let mut kept = Vec::new();
            for (name, val) in entries.entries().filter(|(name, _)| keeps(table, name)) {
                let val = self.convert_maybe_ref(val, dst, depth + 1)?;
                kept.push((name.as_ref().to_vec(), val));
            }
            if !kept.is_empty() {
                out.push((table.to_vec(), PdfVal::Dict(kept)));
            }
        }
        Ok(Some(PdfVal::Dict(out)))
    }

    /// The list of a page, its own or the one it inherits, with only what the page uses. `annots`
    /// says whether what lies on top of the page comes along.
    pub(crate) fn page_list(
        &mut self,
        page: &HDict<'_>,
        annots: bool,
        dst: &mut PdfBuilder,
    ) -> Result<PdfVal> {
        let xref = self.pdf.xref();
        let own = page.get::<HDict<'_>>(b"Resources");
        let raw = match own {
            Some(_) => page.get_raw::<HObject<'_>>(b"Resources"),
            None => find_inherited_entry(xref, page, b"Resources", self.limits.max_depth),
        };
        let list = own.or_else(|| match &raw {
            Some(MaybeRef::Ref(r)) => xref.get::<HDict<'_>>((*r).into()),
            Some(MaybeRef::NotRef(HObject::Dict(d))) => Some(d.clone()),
            _ => None,
        });
        let (Some(list), Some(raw)) = (list, raw) else {
            return Ok(PdfVal::Dict(Vec::new()));
        };
        let names = self.needs.page(page, &list, annots);
        match self.only_used(&list, names, dst, 1)? {
            Some(list) => Ok(list),
            None => self.convert_maybe_ref(raw, dst, 1),
        }
    }

    /// The list that the text of form fields uses. Text needs its fonts and colours only. When
    /// pages share it, it has their fonts too.
    fn form_list(
        &mut self,
        list: &HDict<'_>,
        dst: &mut PdfBuilder,
        depth: usize,
    ) -> Result<PdfVal> {
        let fonts = list.get::<HDict<'_>>(b"Font");
        let ids = [list.obj_id(), fonts.as_ref().and_then(HDict::obj_id)];
        let shared = self.pdf.pages().iter().any(|page| {
            let xref = self.pdf.xref();
            let theirs = page.raw().get_ref(b"Resources").or_else(|| {
                find_inherited_entry(xref, page.raw(), b"Resources", self.limits.max_depth)
                    .and_then(|r| r.as_obj_ref())
            });
            let theirs = theirs.map(ObjectIdentifier::from);
            let same = |a: Option<ObjectIdentifier>, b: Option<ObjectIdentifier>| {
                a.is_some() && a == b
            };
            same(ids[0], theirs) || same(ids[1], page.resources().fonts.obj_id())
        });
        let mut out = Vec::new();
        for (key, val) in list.entries() {
            let key = key.as_ref();
            if TABLES.contains(&key) && !matches!(key, b"Font" | b"ColorSpace") {
                continue;
            }
            let val = match &fonts {
                Some(fonts) if shared && key == b"Font" => {
                    let named = self.typed_with().clone();
                    let mut kept = Vec::new();
                    for (name, font) in fonts.entries().filter(|(n, _)| named.contains(n.as_ref()))
                    {
                        let font = self.convert_maybe_ref(font, dst, depth + 1)?;
                        kept.push((name.as_ref().to_vec(), font));
                    }
                    PdfVal::Dict(kept)
                }
                _ => self.convert_maybe_ref(val, dst, depth + 1)?,
            };
            out.push((key.to_vec(), val));
        }
        Ok(PdfVal::Dict(out))
    }

    fn typed_with(&mut self) -> &HashSet<Vec<u8>> {
        let pdf = self.pdf;
        self.typed_with.get_or_insert_with(|| {
            // What forms use for text and for ticks when nothing else is said.
            let mut fonts: HashSet<Vec<u8>> = [b"Helv".to_vec(), b"ZaDb".to_vec()].into();
            for object in pdf.objects() {
                // Fields and the form itself can be written inside a page or the catalog.
                inside(&object, 0, &mut |dict| {
                    if let Some(look) = dict.get::<HString<'_>>(b"DA") {
                        // `/Name size Tf`
                        let parts = look.as_bytes().split(|b| *b == b'/').skip(1);
                        let names = parts.filter_map(|part| {
                            let end = |b: &u8| b.is_ascii_whitespace() || b"/[]()<>".contains(b);
                            let name = part.split(end).next()?;
                            Some(HName::new_escaped(name)?.to_vec())
                        });
                        fonts.extend(names);
                    }
                    false
                });
            }
            fonts
        })
    }

    /// Drain `(canonical_annot_id, duplicate_annot_id)` pairs created when a source page
    /// containing indirect annotations/widgets was imported more than once.
    pub(crate) fn take_duplicated_annots(&mut self) -> Vec<(u32, u32)> {
        std::mem::take(&mut self.duplicated_annots)
    }

    /// Pre-seed an explicit mapping (e.g., mapping source page IDs to target page IDs so
    /// `/Outlines`, `/AcroForm`, and `/Annots` point directly to the newly written pages/widgets).
    pub fn seed_mapping(&mut self, src_id: ObjectIdentifier, dst_id: u32) {
        self.pruned.remove(&src_id);
        self.map.insert(src_id, dst_id);
    }

    /// Mark a source indirect object as pruned (e.g., deleted pages, old `/Pages` tree nodes,
    /// or annotations belonging solely to deleted pages) so references to it become `null` instead
    /// of dragging deleted subgraphs back into a compacted PDF.
    pub fn mark_pruned(&mut self, src_id: ObjectIdentifier) {
        if !self.map.contains_key(&src_id) {
            self.pruned.insert(src_id);
        }
    }

    /// True if `src_id` was marked pruned.
    pub fn is_pruned(&self, src_id: ObjectIdentifier) -> bool {
        self.pruned.contains(&src_id)
    }

    /// Mark the source catalog, which a signature can name, and every `/Pages` tree node reachable
    /// from it or from page `/Parent` chains as pruned so importing catalog entries (`/AcroForm`,
    /// `/Dests`, `/Names`) or links can never drag the original page tree back into the compacted graph.
    pub fn mark_source_pages_tree_pruned(&mut self) {
        let xref = self.pdf.xref();
        self.mark_pruned(xref.root_id());
        if let Some(cat) = xref.get::<HDict<'_>>(xref.root_id()) {
            if let Some(pages_ref) = cat.get_ref(b"Pages") {
                self.mark_pruned(pages_ref.into());
            }
        }
        for page in self.pdf.pages().iter() {
            let mut visited = HashSet::new();
            let mut cur = page.raw().get_ref(b"Parent");
            for _ in 0..self.limits.max_depth {
                let Some(parent_ref) = cur else {
                    break;
                };
                let pid: ObjectIdentifier = parent_ref.into();
                if !visited.insert(pid) {
                    break;
                }
                self.mark_pruned(pid);
                cur = xref
                    .get::<HDict<'_>>(pid)
                    .and_then(|d| d.get_ref(b"Parent"));
            }
        }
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
        let new_id = dst.try_alloc_id()?;
        self.map.insert(src_id, new_id);

        let xref = self.pdf.xref();
        let layers = self.layers.get_or_insert_with(|| crate::layers::read(xref));
        if let Some(layer) = layers.get(&src_id) {
            dst.layers.insert(new_id, layer.clone());
        }
        let val = match xref.get::<HObject<'_>>(src_id) {
            Some(obj) if !is_left_behind(&obj) => self.convert_object(&obj, dst, depth + 1)?,
            _ => PdfVal::Null,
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
                if self.pruned.contains(&id) {
                    return Ok(PdfVal::Null);
                }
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
            return Err(Error::BudgetExceeded(
                "array nesting exceeded max_depth".to_string(),
            ));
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
            return Err(Error::BudgetExceeded(
                "dict nesting exceeded max_depth".to_string(),
            ));
        }
        if self.no_layers && crate::redact::layers::is_layer(dict) {
            return Ok(PdfVal::Dict(Vec::new()));
        }
        // An attached file is on no page, whatever leads to it.
        if self.for_paper && dict.get::<HDict<'_>>(b"EF").is_some() {
            return Ok(PdfVal::Dict(Vec::new()));
        }
        let mut entries = Vec::new();
        let mut lists = None;
        if self.for_paper && dict.contains_key(b"CharProcs") {
            let limits = self.limits;
            lists = crate::redact::needed::of_font(dict, self, limits, dst, depth + 1)?;
        }
        for (key, val) in dict.entries() {
            let k = key.as_ref();
            // A letter or a colour can have this name too.
            let files = self.for_paper && k == b"AF" && is_list_of_files(dict);
            if files || skip_keys.contains(&k) || lists.is_some() && k == b"Resources" {
                continue;
            }
            let list = match k {
                b"XFA" if self.partial && dict.contains_key(b"Fields") => continue,
                b"SD" if self.no_structure => continue,
                b"CO" if self.fields.is_some() && dict.contains_key(b"Fields") => {
                    // The order of calculations names fields too, also some that are gone.
                    let order = dict.get::<HArray<'_>>(k);
                    let mut kept = Vec::new();
                    for field in order.iter().flat_map(HArray::raw_iter) {
                        let id = field.as_obj_ref().map(ObjectIdentifier::from);
                        let known = |id| self.fields.as_ref().is_some_and(|f| f.contains(&id));
                        if id.is_some_and(known) {
                            kept.push(self.convert_maybe_ref(field, dst, depth + 1)?);
                        }
                    }
                    Some(PdfVal::Array(kept))
                }
                b"DR" => match dict.get::<HDict<'_>>(k) {
                    Some(list) => Some(self.form_list(&list, dst, depth + 1)?),
                    None => None,
                },
                b"Resources" => match dict.get::<HDict<'_>>(k) {
                    Some(list) if dict.contains_key(b"CharProcs") => {
                        let names = self.needs.letters(dict, &list);
                        self.only_used(&list, names, dst, depth + 1)?
                    }
                    // A page that is kept as a template.
                    Some(list) if dict.contains_key(b"Contents") => {
                        let names = self.needs.page(dict, &list, true);
                        self.only_used(&list, names, dst, depth + 1)?
                    }
                    _ => None,
                },
                _ => None,
            };
            let converted = match list {
                Some(list) => list,
                None => self.convert_maybe_ref(val, dst, depth + 1)?,
            };
            entries.push((k.to_vec(), converted));
        }
        if let Some(lists) = lists {
            entries.push((b"Resources".to_vec(), lists));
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
        let list = match stream.dict().get::<HDict<'_>>(b"Resources") {
            Some(_) if self.for_paper => {
                let limits = self.limits;
                crate::redact::needed::of_stream(stream, self, limits, dst, depth + 1)?
            }
            Some(list) => {
                let names = self.needs.drawing(stream, &list);
                self.only_used(&list, names, dst, depth + 1)?
            }
            None => None,
        };
        let skip: &[&[u8]] = match list {
            _ if self.for_paper => &[
                b"Length",
                b"Resources",
                b"PieceInfo",
                b"Metadata",
                b"AF",
                b"Alternates",
                b"OPI",
                b"Ref",
            ],
            Some(_) => &[b"Length", b"Resources"],
            None => &[b"Length"],
        };
        let mut dict_val = self.convert_dict(stream.dict(), dst, depth + 1, skip)?;
        if let Some(list) = list {
            dict_val.dict_set(b"Resources", list);
        }
        let PdfVal::Dict(dict) = dict_val else {
            unreachable!()
        };
        let raw = stream.raw_data();
        self.room = self
            .room
            .checked_sub(raw.len())
            .ok_or_else(|| Error::BudgetExceeded("the copy would be too large".into()))?;
        Ok(PdfVal::Stream {
            dict,
            data: raw.into_owned(),
        })
    }

    /// Losslessly import a single page `page_idx` from `self.pdf` into `dst` under `new_parent_id`.
    ///
    /// Materializes inherited `/MediaBox`, `/CropBox`, `/Rotate`, and what the page uses from
    /// `/Resources` onto the copied page dictionary so the page is 100% self-contained in its new parent tree, and
    /// omits `/Parent` (setting `/Parent new_parent_id`) so unrelated pages from the source tree
    /// are never dragged in.
    pub fn import_page(
        &mut self,
        page_idx: usize,
        new_parent_id: u32,
        dst: &mut PdfBuilder,
    ) -> Result<u32> {
        let page_id = dst.try_alloc_id()?;
        self.import_page_into(page_idx, page_id, new_parent_id, None, true, dst)
    }

    /// Losslessly import a single page `page_idx` into a caller-preallocated `page_id`, optionally
    /// reusing pre-seeded annotation IDs from `preallocated_annots` (so `/AcroForm /Fields` and
    /// internal links stay connected without duplicating widgets or dragging deleted pages).
    pub fn import_page_into(
        &mut self,
        page_idx: usize,
        page_id: u32,
        new_parent_id: u32,
        preallocated_annots: Option<&HashMap<ObjectIdentifier, u32>>,
        copy_annots: bool,
        dst: &mut PdfBuilder,
    ) -> Result<u32> {
        let pages = self.pdf.pages();
        let page = pages.get(page_idx).ok_or(Error::PageOutOfBounds {
            page: page_idx,
            count: pages.len(),
        })?;
        let raw_dict = page.raw();
        if let Some(src_page_id) = raw_dict.obj_id() {
            // First target copy owns the canonical mapping for links/AcroForm `/P`.
            if !self.map.contains_key(&src_page_id) {
                self.seed_mapping(src_page_id, page_id);
            }
        }

        // Copy all page dictionary keys except `/Parent` and `/Annots`.
        // `/Annots` is handled explicitly so `/P` back-pointers point to `page_id` and
        // preallocated widget IDs stay shared with `/AcroForm /Fields`.
        // `/Resources` gets only what this page uses: many files have one list for all pages.
        let mut skip: Vec<&[u8]> = vec![b"Parent", b"Annots", b"Resources"];
        if self.partial || self.no_structure {
            // It leads to what the file notes about each recipient.
            skip.push(b"DPart");
        }
        let mut page_val = self.convert_dict(raw_dict, dst, 0, &skip)?;
        let list = self.page_list(raw_dict, copy_annots, dst)?;
        page_val.dict_set(b"Resources", list);
        page_val.dict_set(b"Type", PdfVal::name(b"Page"));
        page_val.dict_set(b"Parent", PdfVal::obj_ref(new_parent_id));

        // Materialize inherited `/MediaBox` if absent directly on the page dict.
        if page_val.dict_get(b"MediaBox").is_none() {
            let mb = page.media_box();
            page_val.dict_set(b"MediaBox", PdfVal::rect(mb.x0, mb.y0, mb.x1, mb.y1));
        }

        // Materialize inherited `/CropBox` if explicitly different from MediaBox and absent on page dict.
        if page_val.dict_get(b"CropBox").is_none() {
            if let Some(inherited_cb) =
                find_inherited_entry(self.pdf.xref(), raw_dict, b"CropBox", self.limits.max_depth)
            {
                let cb_val = self.convert_maybe_ref(inherited_cb, dst, 1)?;
                page_val.dict_set(b"CropBox", cb_val);
            } else {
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

        // Copy `/Annots`, rewriting `/P` to `page_id` and reusing preallocated widget IDs.
        if copy_annots {
            if let Some(annots_arr) = raw_dict.get::<HArray<'_>>(b"Annots") {
                let mut new_annots = Vec::new();
                for elem in annots_arr.raw_iter() {
                    let (src_annot_id, maybe_dict) = match elem {
                        MaybeRef::Ref(r) => {
                            let id: ObjectIdentifier = r.into();
                            (Some(id), self.pdf.xref().get::<HDict<'_>>(id))
                        }
                        MaybeRef::NotRef(HObject::Dict(d)) => (None, Some(d)),
                        _ => (None, None),
                    };
                    if let Some(annot_dict) = maybe_dict {
                        let annot_id = if let Some(sid) = src_annot_id {
                            if let Some(&pre) = preallocated_annots.and_then(|m| m.get(&sid)) {
                                if dst.get_object(pre).is_some() {
                                    // Already populated on an earlier occurrence (duplicated page):
                                    // allocate a distinct annotation object for this page occurrence
                                    // and record its canonical counterpart so `/AcroForm` stays synced.
                                    let fresh = dst.try_alloc_id()?;
                                    self.duplicated_annots.push((pre, fresh));
                                    fresh
                                } else {
                                    self.seed_mapping(sid, pre);
                                    pre
                                }
                            } else if let Some(mapped) = self.mapped_id(sid) {
                                // Already mapped to another page (duplicated page): allocate fresh copy.
                                if dst.get_object(mapped).is_some() {
                                    let fresh = dst.try_alloc_id()?;
                                    self.duplicated_annots.push((mapped, fresh));
                                    fresh
                                } else {
                                    mapped
                                }
                            } else {
                                let fresh = dst.try_alloc_id()?;
                                self.seed_mapping(sid, fresh);
                                fresh
                            }
                        } else {
                            dst.try_alloc_id()?
                        };
                        let mut converted = self.convert_dict(&annot_dict, dst, 1, &[b"P"])?;
                        converted.dict_set(b"P", PdfVal::obj_ref(page_id));
                        dst.set_object(annot_id, converted);
                        new_annots.push(PdfVal::obj_ref(annot_id));
                    }
                }
                if !new_annots.is_empty() {
                    page_val.dict_set(b"Annots", PdfVal::Array(new_annots));
                }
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
    convert_dict_preserving_refs_inner(
        dict,
        0,
        max_depth,
        skip_keys,
        &mut MaterializationBudget(usize::MAX),
    )
}

/// Shared by all physical definitions in a historical index. Charge vector
/// capacity before growth, including slack, and byte payloads before copying.
pub(crate) struct MaterializationBudget(pub(crate) usize);

impl MaterializationBudget {
    pub(crate) fn charge(&mut self, bytes: usize) -> Result<()> {
        if self.0 == usize::MAX {
            return Ok(());
        }
        self.0 = self
            .0
            .checked_sub(bytes)
            .ok_or_else(|| Error::BudgetExceeded("PDF value materialization limit".into()))?;
        Ok(())
    }

    pub(crate) fn reserve_slot<T>(&mut self, items: &mut Vec<T>) -> Result<()> {
        if self.0 != usize::MAX && items.len() == items.capacity() {
            let additional = items.len().max(4);
            self.charge(additional.saturating_mul(std::mem::size_of::<T>()))?;
            items
                .try_reserve_exact(additional)
                .map_err(|_| Error::BudgetExceeded("PDF value allocation failed".into()))?;
        }
        Ok(())
    }

    fn copy(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
        self.charge(bytes.len())?;
        Ok(bytes.to_vec())
    }
}

fn convert_dict_preserving_refs_inner(
    dict: &HDict<'_>,
    depth: usize,
    max_depth: usize,
    skip_keys: &[&[u8]],
    budget: &mut MaterializationBudget,
) -> Result<PdfVal> {
    if depth > max_depth {
        return Err(Error::BudgetExceeded(
            "dict nesting exceeded max_depth".to_string(),
        ));
    }
    let mut entries = Vec::new();
    for (key, val) in dict.entries() {
        let k = key.as_ref();
        if skip_keys.contains(&k) {
            continue;
        }
        budget.reserve_slot(&mut entries)?;
        let key = budget.copy(k)?;
        let converted = convert_bounded(val, depth + 1, max_depth, budget)?;
        entries.push((key, converted));
    }
    Ok(PdfVal::Dict(entries))
}

/// Whether `/AF` leads to files, as it does in anything that can have attached files.
fn is_list_of_files(dict: &HDict<'_>) -> bool {
    match dict.get::<HObject<'_>>(b"AF") {
        Some(HObject::Dict(_)) => true,
        Some(HObject::Array(files)) => files
            .iter::<HObject<'_>>()
            .all(|file| matches!(file, HObject::Dict(_))),
        _ => false,
    }
}

/// Fallibly convert a PDF object generation number (`i32`) into a valid `u16` (`0..=65535`),
/// returning `Error::InvalidPdf` instead of silently substituting `0`.
pub(crate) fn checked_pdf_gen(gen: i32) -> Result<u16> {
    u16::try_from(gen).map_err(|_| {
        Error::InvalidPdf(format!(
            "PDF object generation number ({gen}) is outside valid u16 range 0..=65535"
        ))
    })
}

pub(crate) fn convert_maybe_ref_preserving(
    item: MaybeRef<HObject<'_>>,
    depth: usize,
    max_depth: usize,
) -> Result<PdfVal> {
    convert_bounded(
        item,
        depth,
        max_depth,
        &mut MaterializationBudget(usize::MAX),
    )
}

pub(crate) fn convert_bounded(
    item: MaybeRef<HObject<'_>>,
    depth: usize,
    max_depth: usize,
    budget: &mut MaterializationBudget,
) -> Result<PdfVal> {
    if depth > max_depth {
        return Err(Error::BudgetExceeded(
            "object nesting exceeded max_depth".to_string(),
        ));
    }
    match item {
        MaybeRef::Ref(r) => {
            let gen = checked_pdf_gen(r.gen_number)?;
            Ok(PdfVal::Ref(r.obj_number, gen))
        }
        MaybeRef::NotRef(obj) => convert_object_preserving(&obj, depth + 1, max_depth, budget),
    }
}

fn convert_object_preserving(
    obj: &HObject<'_>,
    depth: usize,
    max_depth: usize,
    budget: &mut MaterializationBudget,
) -> Result<PdfVal> {
    if depth > max_depth {
        return Err(Error::BudgetExceeded(
            "object nesting exceeded max_depth".to_string(),
        ));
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
        HObject::String(s) => Ok(PdfVal::Str(budget.copy(s.as_bytes())?)),
        HObject::Name(n) => Ok(PdfVal::Name(budget.copy(n.as_ref())?)),
        HObject::Array(arr) => {
            let mut items = Vec::new();
            for elem in arr.raw_iter() {
                budget.reserve_slot(&mut items)?;
                items.push(convert_bounded(elem, depth + 1, max_depth, budget)?);
            }
            Ok(PdfVal::Array(items))
        }
        HObject::Dict(d) => {
            convert_dict_preserving_refs_inner(d, depth + 1, max_depth, &[], budget)
        }
        HObject::Stream(s) => {
            let PdfVal::Dict(dict) = convert_dict_preserving_refs_inner(
                s.dict(),
                depth + 1,
                max_depth,
                &[b"Length"],
                budget,
            )?
            else {
                unreachable!()
            };
            let data = s.raw_data();
            budget.charge(data.len())?;
            Ok(PdfVal::Stream {
                dict,
                data: data.into_owned(),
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
///
/// Preserves exact nonzero generation numbers for every updated object, `/Root`, and `/Info`, and
/// fails closed with `Error::BudgetExceeded` if object IDs would overflow 32-bit PDF limits.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(level = "debug", skip(base_bytes, updates, obj_gens), fields(base_bytes = base_bytes.len(), updated = updates.len()))]
pub fn write_incremental_update(
    base_bytes: &[u8],
    is_encrypted: bool,
    updates: &BTreeMap<u32, PdfVal>,
    obj_gens: &HashMap<u32, u16>,
    root_ref: (u32, u16),
    info_ref: Option<(u32, u16)>,
    prev_max_id: u32,
    prev_xref_offset: usize,
    base_uses_xref_stream: bool,
) -> Result<Vec<u8>> {
    if is_encrypted {
        return Err(Error::EncryptionUnsupported(
            "incremental save is not supported on encrypted PDFs; use compact save with allow_decrypt"
                .to_string(),
        ));
    }
    let ctx = hayro_syntax::reader::ReaderContext::dummy();
    let ids = crate::security::read_trailer_dict_at(base_bytes, prev_xref_offset, &ctx)
        .and_then(|dict| crate::security::trailer_ids(&dict));
    IncrementalWriter {
        base_bytes,
        obj_gens,
        root_ref,
        info_ref,
        prev_max_id,
        prev_xref_offset,
        base_uses_xref_stream,
        ids: ids.as_ref(),
    }
    .write(updates, None)
}

/// Offsets are measured from the beginning of the complete PDF. Only the designated
/// new signature dictionary participates, even if other objects contain identical text.
pub(crate) struct SignatureSlots {
    pub object: u32,
    pub hex_bytes: usize,
    pub decimals: [usize; 3],
    pub gap: std::ops::Range<usize>,
}

impl SignatureSlots {
    fn emit(&mut self, out: &mut Vec<u8>, value: &PdfVal) -> Result<()> {
        let PdfVal::Dict(entries) = value else {
            return Err(Error::InvalidPdf("expected a signature dictionary".into()));
        };
        out.extend_from_slice(format!("{} 0 obj\n<<", self.object).as_bytes());
        for (key, val) in entries {
            out.push(b' ');
            write_name(out, key);
            out.push(b' ');
            write_val(out, val, RealFormat::Exact);
        }
        out.extend_from_slice(b" /ByteRange [0");
        for decimal in &mut self.decimals {
            out.push(b' ');
            *decimal = out.len();
            out.extend_from_slice(b"                    ");
        }
        out.extend_from_slice(b"] /Contents ");
        self.gap.start = out.len();
        out.push(b'<');
        let end = out
            .len()
            .checked_add(self.hex_bytes)
            .ok_or_else(|| Error::BudgetExceeded("signature slot overflow".into()))?;
        out.resize(end, b'0');
        out.push(b'>');
        self.gap.end = out.len();
        out.extend_from_slice(b" >>\nendobj\n");
        Ok(())
    }
}

pub(crate) struct IncrementalWriter<'a> {
    pub base_bytes: &'a [u8],
    pub obj_gens: &'a HashMap<u32, u16>,
    pub root_ref: (u32, u16),
    pub info_ref: Option<(u32, u16)>,
    pub prev_max_id: u32,
    pub prev_xref_offset: usize,
    pub base_uses_xref_stream: bool,
    pub ids: Option<&'a crate::security::TrailerIds>,
}

impl IncrementalWriter<'_> {
    pub(crate) fn write(
        self,
        updates: &BTreeMap<u32, PdfVal>,
        slots: Option<&mut SignatureSlots>,
    ) -> Result<Vec<u8>> {
        let reals = if slots.is_some() {
            RealFormat::Exact
        } else {
            RealFormat::Compact
        };
        self.write_with(updates, slots, reals)
    }

    /// Like [`Self::write`], keeping every digit of the numbers copied from the file.
    pub(crate) fn write_exact(self, updates: &BTreeMap<u32, PdfVal>) -> Result<Vec<u8>> {
        self.write_with(updates, None, RealFormat::Exact)
    }

    fn write_with(
        self,
        updates: &BTreeMap<u32, PdfVal>,
        mut slots: Option<&mut SignatureSlots>,
        reals: RealFormat,
    ) -> Result<Vec<u8>> {
        let Self {
            base_bytes,
            obj_gens,
            root_ref,
            info_ref,
            prev_max_id,
            prev_xref_offset,
            base_uses_xref_stream,
            ids,
        } = self;
        if prev_xref_offset >= base_bytes.len() {
            return Err(Error::InvalidPdf(
                "base PDF startxref offset is out of bounds for incremental save".into(),
            ));
        }
        let mut out = base_bytes.to_vec();
        if !matches!(out.last(), Some(b'\n' | b'\r')) {
            out.push(b'\n');
        }
        let mut offsets: BTreeMap<u32, (usize, u16)> = BTreeMap::new();
        let mut max_id = prev_max_id.max(root_ref.0);
        if let Some((info_num, _)) = info_ref {
            max_id = max_id.max(info_num);
        }
        for (&id, val) in updates {
            let gen = match obj_gens.get(&id).copied() {
                Some(g) => g,
                None if id > prev_max_id => 0,
                None => {
                    return Err(Error::InvalidPdf(format!(
                        "incremental update is missing generation number for existing object {id}"
                    )));
                }
            };
            max_id = max_id.max(id);
            offsets.insert(id, (out.len(), gen));
            if let Some(slot) = slots.as_deref_mut().filter(|slot| slot.object == id) {
                if id <= prev_max_id || gen != 0 {
                    return Err(Error::InvalidPdf(
                        "signature must use a fresh object".into(),
                    ));
                }
                slot.emit(&mut out, val)?;
            } else {
                write_indirect_object(&mut out, id, gen, val, reals);
            }
        }

        if base_uses_xref_stream {
            // ISO 32000-1 §7.5.8.1: incremental update to an XRef-stream PDF must also use an XRef stream.
            let xref_stream_id = max_id.checked_add(1).ok_or_else(|| {
                Error::BudgetExceeded(
                    "PDF object identifier space exhausted for XRef stream".to_string(),
                )
            })?;
            let new_size = xref_stream_id.checked_add(1).ok_or_else(|| {
                Error::BudgetExceeded(
                    "PDF /Size exceeds u32::MAX for incremental XRef stream".to_string(),
                )
            })?;
            let xref_offset = out.len();
            offsets.insert(xref_stream_id, (xref_offset, 0));

            // Build contiguous subsections for `/Index` and binary `[1, 4, 2]` entries preserving generations.
            let subsections = build_xref_subsections(&offsets);
            let mut index_arr = Vec::with_capacity(subsections.len() * 2);
            let mut stream_data = Vec::with_capacity(offsets.len() * 7);
            for (start, entries) in &subsections {
                index_arr.push(PdfVal::Int(i64::from(*start)));
                index_arr.push(PdfVal::Int(entries.len() as i64));
                for &(off, gen) in entries {
                    let off_u32 = u32::try_from(off).map_err(|_| {
                        Error::BudgetExceeded("incremental update offset exceeds 4 GiB".to_string())
                    })?;
                    stream_data.push(1u8); // type 1 = uncompressed in-use object
                    stream_data.extend_from_slice(&off_u32.to_be_bytes());
                    stream_data.extend_from_slice(&gen.to_be_bytes());
                }
            }
            let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&stream_data, 6);
            let mut dict = vec![
                (b"Type".to_vec(), PdfVal::name(b"XRef")),
                (b"Size".to_vec(), PdfVal::Int(i64::from(new_size))),
                (b"Root".to_vec(), PdfVal::Ref(root_ref.0, root_ref.1)),
                (b"Prev".to_vec(), PdfVal::Int(prev_xref_offset as i64)),
                (b"Index".to_vec(), PdfVal::Array(index_arr)),
                (
                    b"W".to_vec(),
                    PdfVal::Array(vec![PdfVal::Int(1), PdfVal::Int(4), PdfVal::Int(2)]),
                ),
                (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
            ];
            if let Some((info_num, info_gen)) = info_ref {
                dict.push((b"Info".to_vec(), PdfVal::Ref(info_num, info_gen)));
            }
            out.extend_from_slice(format!("{xref_stream_id} 0 obj\n").as_bytes());
            write_dict_start(&mut out, &dict, ids, reals);
            write_stream_body(&mut out, &compressed);
            out.extend_from_slice(b"\nendobj\n");
            out.extend_from_slice(format!("startxref\n{xref_offset}\n%%EOF\n").as_bytes());
        } else {
            let new_size = max_id.checked_add(1).ok_or_else(|| {
                Error::BudgetExceeded(
                    "PDF /Size exceeds u32::MAX for incremental xref table".to_string(),
                )
            })?;
            let xref_offset = out.len();
            out.extend_from_slice(b"xref\n");
            let subsections = build_xref_subsections(&offsets);
            for (start, entries) in &subsections {
                out.extend_from_slice(format!("{start} {}\n", entries.len()).as_bytes());
                for &(off, gen) in entries {
                    out.extend_from_slice(format!("{off:010} {gen:05} n \n").as_bytes());
                }
            }
            out.extend_from_slice(b"trailer\n");
            let mut trailer = vec![
                (b"Size".to_vec(), PdfVal::Int(i64::from(new_size))),
                (b"Root".to_vec(), PdfVal::Ref(root_ref.0, root_ref.1)),
                (b"Prev".to_vec(), PdfVal::Int(prev_xref_offset as i64)),
            ];
            if let Some((info_num, info_gen)) = info_ref {
                trailer.push((b"Info".to_vec(), PdfVal::Ref(info_num, info_gen)));
            }
            write_dict_start(&mut out, &trailer, ids, reals);
            out.extend_from_slice(b" >>");
            out.extend_from_slice(format!("\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
        }

        Ok(out)
    }
}

fn build_xref_subsections(offsets: &BTreeMap<u32, (usize, u16)>) -> Vec<(u32, Vec<(usize, u16)>)> {
    let mut subsections: Vec<(u32, Vec<(usize, u16)>)> = Vec::new();
    for (&id, &entry) in offsets {
        if let Some((start, entries)) = subsections.last_mut() {
            if *start + entries.len() as u32 == id {
                entries.push(entry);
                continue;
            }
        }
        subsections.push((id, vec![entry]));
    }
    subsections
}

/// Structurally inspect `pdf`'s cross-reference & trailer chain (walking `/XRefStm` and `/Prev`)
/// and reconcile with `pdf.xref().root_id()` and parsed page IDs for safe incremental saving.
pub(crate) fn inspect_pdf_base_xref(pdf: &Pdf, limits: Limits) -> Result<BaseXrefInfo> {
    let mut info = inspect_base_xref(pdf.data().as_ref(), limits)?;
    if !info.complete {
        return Err(Error::InvalidPdf(
            "cannot apply incremental update onto a PDF with an incomplete or malformed xref chain"
                .to_string(),
        ));
    }
    if let Some(t_root) = info.root_ref {
        let gen = u16::try_from(t_root.gen_number).map_err(|_| {
            Error::InvalidPdf("base trailer /Root generation out of range".to_string())
        })?;
        info.max_obj_id = info.max_obj_id.max(t_root.obj_number);
        info.obj_gens.entry(t_root.obj_number).or_insert(gen);
    }
    let root = pdf.xref().root_id();
    let root_gen = u16::try_from(root.gen_number)
        .map_err(|_| Error::InvalidPdf("base /Root generation out of range".to_string()))?;
    info.max_obj_id = info.max_obj_id.max(root.obj_number);
    info.obj_gens.entry(root.obj_number).or_insert(root_gen);
    for page in pdf.pages().iter() {
        if let Some(id) = page.raw().obj_id() {
            let page_gen = u16::try_from(id.gen_number)
                .map_err(|_| Error::InvalidPdf("base page generation out of range".to_string()))?;
            info.max_obj_id = info.max_obj_id.max(id.obj_number);
            info.obj_gens.entry(id.obj_number).or_insert(page_gen);
        }
    }
    if let Ok(cnt) = u32::try_from(pdf.len()) {
        if cnt > 0 {
            info.max_obj_id = info.max_obj_id.max(cnt - 1);
        }
    }
    Ok(info)
}

// ============================================================================
// Pure-Rust PDF Object Serializer
// ============================================================================

#[derive(Clone, Copy)]
pub(crate) enum RealFormat {
    Compact,
    Exact,
}

pub(crate) fn write_indirect_object(
    out: &mut Vec<u8>,
    id: u32,
    gen: u16,
    val: &PdfVal,
    reals: RealFormat,
) {
    out.extend_from_slice(format!("{id} {gen} obj\n").as_bytes());
    write_val(out, val, reals);
    out.extend_from_slice(b"\nendobj\n");
}

fn write_name(out: &mut Vec<u8>, name: &[u8]) {
    out.push(b'/');
    for &b in name {
        let needs_escape = !(0x21..=0x7E).contains(&b)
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
    if bytes
        .iter()
        .all(|&b| matches!(b, 0x09 | 0x0A | 0x0D | 0x20..=0x7E))
    {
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

fn write_real(out: &mut Vec<u8>, val: f64, reals: RealFormat) {
    if !val.is_finite() {
        out.push(b'0');
        return;
    }
    if matches!(reals, RealFormat::Exact) {
        // Signing must preserve existing widget numbers. Display uses a
        // round-trippable decimal without exponents. Above 2^53 its digits
        // may denote a different integer, so keep a real token there.
        out.extend_from_slice(val.to_string().as_bytes());
        if val.abs() >= 9_007_199_254_740_992.0 {
            out.extend_from_slice(b".0");
        }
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

pub(crate) fn write_val(out: &mut Vec<u8>, val: &PdfVal, reals: RealFormat) {
    match val {
        PdfVal::Null => out.extend_from_slice(b"null"),
        PdfVal::Bool(true) => out.extend_from_slice(b"true"),
        PdfVal::Bool(false) => out.extend_from_slice(b"false"),
        PdfVal::Int(i) => out.extend_from_slice(format!("{i}").as_bytes()),
        PdfVal::Real(r) => write_real(out, *r, reals),
        PdfVal::Str(bytes) => write_str(out, bytes),
        PdfVal::Name(name) => write_name(out, name),
        PdfVal::Ref(n, g) => out.extend_from_slice(format!("{n} {g} R").as_bytes()),
        PdfVal::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                write_val(out, item, reals);
            }
            out.push(b']');
        }
        PdfVal::Dict(entries) => {
            // Compact rounding can turn a metres-per-point conversion into zero.
            // Preserve the original precision even when an indirect format is copied.
            let reals = if matches!(reals, RealFormat::Compact)
                && entries.iter().any(|(key, value)| {
                    key == b"Type" && matches!(value, PdfVal::Name(name) if name == b"NumberFormat")
                }) {
                RealFormat::Exact
            } else {
                reals
            };
            write_dict_start(out, entries, None, reals);
            out.extend_from_slice(b" >>");
        }
        PdfVal::Stream { dict, data } => {
            write_dict_start(
                out,
                dict.iter().filter(|(k, _)| k.as_slice() != b"Length"),
                None,
                reals,
            );
            write_stream_body(out, data);
        }
    }
}

fn write_dict_start<'a>(
    out: &mut Vec<u8>,
    entries: impl IntoIterator<Item = &'a (Vec<u8>, PdfVal)>,
    ids: Option<&crate::security::TrailerIds>,
    reals: RealFormat,
) {
    out.extend_from_slice(b"<<");
    for (k, v) in entries {
        out.push(b' ');
        write_name(out, k);
        out.push(b' ');
        write_val(out, v, reals);
    }
    if let Some(ids) = ids {
        let [first, second] = ids.tokens();
        out.extend_from_slice(b" /ID [");
        out.extend_from_slice(first);
        out.push(b' ');
        out.extend_from_slice(second);
        out.push(b']');
    }
}

fn write_stream_body(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(format!(" /Length {} >>\nstream\n", data.len()).as_bytes());
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
}

/// Compress `raw` so that our own readers, with these `limits`, never refuse it.
fn compress_within(raw: &[u8], limits: Limits) -> Vec<u8> {
    let mut data = miniz_oxide::deflate::compress_to_vec_zlib(raw, 6);
    if raw.len() > crate::preflight::expansion_limit(data.len(), limits) {
        // Large plain areas and text that repeats itself compress so well that they look like an
        // attack. Empty stored blocks after the two header bytes make up for it.
        let wanted = raw.len().div_ceil(limits.max_stream_expansion_ratio.max(1));
        let blocks = wanted.saturating_sub(data.len()).div_ceil(5);
        data.splice(2..2, [0, 0, 0, 0xFF, 0xFF].repeat(blocks));
    }
    data
}

// ============================================================================
// Atomic Disk Save (temp sibling + sync_all + rename)
// ============================================================================

/// Atomically stream bytes to `out_path` via an exclusively created (`create_new(true)`) sibling
/// temporary file + `sync_all()` + `rename()`, cleaning up the temporary file on any error.
#[cfg(not(target_arch = "wasm32"))]
pub fn write_atomic_stream<T, E, F>(out_path: &Path, write_fn: F) -> std::result::Result<T, E>
where
    E: From<std::io::Error>,
    F: FnOnce(&mut std::io::BufWriter<File>) -> std::result::Result<T, E>,
{
    write_atomic_stream_with(out_path, write_fn, |_| {})
}

#[cfg(not(target_arch = "wasm32"))]
fn write_atomic_stream_with<T, E, F, R>(
    out_path: &Path,
    write_fn: F,
    ready: R,
) -> std::result::Result<T, E>
where
    E: From<std::io::Error>,
    F: FnOnce(&mut std::io::BufWriter<File>) -> std::result::Result<T, E>,
    R: FnOnce(&Path),
{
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

    let mut created: Option<(Work, File)> = None;
    for attempt in 0u32..64 {
        let candidate = parent.join(format!(".{stem}.wathaeq-tmp-{pid}-{nanos}-{attempt}"));
        match Work::make(candidate) {
            Ok(made) => {
                created = Some(made);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    let (work, tmp_file) = created.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate unique temporary file",
        )
    })?;
    let tmp_path = work.to_path_buf();

    let mut writer = std::io::BufWriter::new(tmp_file);
    let res = match write_fn(&mut writer) {
        Ok(val) => val,
        Err(err) => {
            drop(writer);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
    };
    let file = match writer.into_inner() {
        Ok(f) => f,
        Err(into_err) => {
            let err = into_err.into_error();
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err.into());
        }
    };
    if let Err(err) = file.sync_all() {
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    drop(file);
    ready(&tmp_path);

    if let Err(err) = std::fs::rename(&tmp_path, out_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(res)
}

/// Atomically write `bytes` to `out_path` via a unique sibling temporary file + `sync_all()` +
/// `rename()`, so an existing file is never truncated or half-written if a write fails.
#[cfg(not(target_arch = "wasm32"))]
pub fn write_atomic(out_path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_stream(out_path, |w| w.write_all(bytes))
}

/// [`write_atomic`], with `ready` called for the finished file before it gets its name.
#[cfg(not(target_arch = "wasm32"))]
pub fn write_atomic_with(
    out_path: &Path,
    bytes: &[u8],
    ready: impl FnOnce(&Path),
) -> std::io::Result<()> {
    write_atomic_stream_with(out_path, |w| w.write_all(bytes), ready)
}

/// Atomically publish `bytes` to a brand-new `out_path` WITHOUT replacing any existing file.
///
/// Writes to an exclusively created (`create_new(true)`) sibling temporary file, calls
/// `sync_all()`, and publishes atomically via `std::fs::hard_link` (strictly no-replace on both
/// Unix and Windows, returning `ErrorKind::AlreadyExists` if `out_path` already exists) before
/// unlinking the temp file. If atomic publication fails for any reason (including `AlreadyExists`
/// or a filesystem that does not support hard links), the temp file is removed and the error is
/// returned — never falling back to a non-atomic direct write to `out_path`.
#[cfg(not(target_arch = "wasm32"))]
pub fn write_atomic_create_new(out_path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_create_new_by(out_path, bytes, |src, dst| std::fs::hard_link(src, dst))
}

/// [`write_atomic_create_new`], with `ready` called for the finished file before it gets its name.
#[cfg(not(target_arch = "wasm32"))]
pub fn write_atomic_create_new_with(
    out_path: &Path,
    bytes: &[u8],
    ready: impl FnOnce(&Path),
) -> std::io::Result<()> {
    write_atomic_create_new_by(out_path, bytes, |src, dst| {
        ready(src);
        std::fs::hard_link(src, dst)
    })
}

/// Write a file that must not exist yet on a drive without hard links: its name is taken with an
/// empty file first. `ready` is called for the finished file before it gets its name.
#[cfg(not(target_arch = "wasm32"))]
pub fn write_by_taking_name(
    out_path: &Path,
    bytes: &[u8],
    ready: impl FnOnce(&Path),
) -> std::io::Result<()> {
    let name = Name::take(out_path)?;
    write_atomic_with(out_path, bytes, ready).inspect_err(|_| name.give_back())
}

#[cfg(not(target_arch = "wasm32"))]
fn write_atomic_create_new_by<F>(
    out_path: &Path,
    bytes: &[u8],
    publish: F,
) -> std::io::Result<()>
where
    F: FnOnce(&Path, &Path) -> std::io::Result<()>,
{
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("wathaeq");
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);

    let mut created: Option<(Work, File)> = None;
    for attempt in 0u32..64 {
        let candidate =
            parent.join(format!(".{stem}.wathaeq-new-{pid}-{seq}-{nanos}-{attempt}"));
        match Work::make(candidate) {
            Ok(made) => {
                created = Some(made);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let (work, mut tmp_file) = created.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate unique temporary file",
        )
    })?;
    let tmp_path = work.to_path_buf();

    if let Err(err) = tmp_file.write_all(bytes).and_then(|()| tmp_file.sync_all()) {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(tmp_file);

    match publish(&tmp_path, out_path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp_path);
            Ok(())
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use pdf_writer::{Content, Filter, Name, Pdf as WPdf, Rect as WRect, Ref as WRef};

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
        let p2_id = copier
            .import_page(1, pages_id, &mut builder)
            .expect("import page 2");
        let _orphan = builder.add_object(PdfVal::Str(b"UNREACHABLE_GARBAGE".to_vec()));

        builder.set_object(
            pages_id,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (
                    b"Kids".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(p2_id)]),
                ),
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
        assert!(reopened
            .page_text(0)
            .unwrap()
            .text
            .contains("Page Two World"));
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

        let info = inspect_pdf_base_xref(doc.raw_pdf(), Limits::standalone()).unwrap();
        let root_id = doc.raw_pdf().xref().root_id();
        let inc = write_incremental_update(
            &raw,
            false,
            &updates,
            &info.obj_gens,
            (root_id.obj_number, root_id.gen_number as u16),
            None,
            info.max_obj_id,
            info.startxref_offset,
            info.uses_xref_stream,
        )
        .expect("incremental save");

        assert!(
            inc.starts_with(&raw),
            "incremental update MUST preserve every original byte verbatim"
        );
        let reopened = Document::open(inc, Limits::standalone()).expect("reopen incremental PDF");
        assert_eq!(reopened.page_count(), 2);
        assert_eq!(reopened.page_info(0).unwrap().rotation, 90);
        assert_eq!(reopened.page_info(1).unwrap().rotation, 0);
        assert!(reopened
            .page_text(0)
            .unwrap()
            .text
            .contains("Page One Hello"));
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
        let info = inspect_pdf_base_xref(doc.raw_pdf(), Limits::standalone()).unwrap();
        let inc = write_incremental_update(
            &raw,
            false,
            &updates,
            &info.obj_gens,
            (1, 0),
            None,
            info.max_obj_id,
            info.startxref_offset,
            info.uses_xref_stream,
        )
        .expect("incremental xref-stream save");

        assert!(inc.starts_with(&raw));
        let reopened = Document::open(inc, Limits::standalone()).expect("reopen");
        assert_eq!(reopened.page_info(0).unwrap().rotation, 180);
    }

    #[test]
    fn compact_save_emits_objstm_and_compressed_xref_stream_and_supports_followup_incremental() {
        let raw = make_two_page_compressed_pdf();
        let doc = Document::open(raw, Limits::standalone()).expect("open");
        let mut builder = PdfBuilder::new();
        let cat = builder.try_alloc_id().unwrap();
        let pages = builder.try_alloc_id().unwrap();
        let mut copier = PdfCopier::new(doc.raw_pdf(), Limits::standalone());
        let p0 = copier.import_page(0, pages, &mut builder).unwrap();
        builder.set_object(
            pages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(p0)])),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        builder.set_object(
            cat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(pages)),
            ]),
        );
        builder.set_catalog_id(cat);

        let compact = builder.finish_compact(Limits::standalone()).unwrap();
        assert!(
            compact.windows(b"/ObjStm".len()).any(|w| w == b"/ObjStm"),
            "compact output must pack non-stream objects into /ObjStm"
        );
        assert!(
            compact.windows(b"/XRef".len()).any(|w| w == b"/XRef"),
            "compact output must emit compressed /Type /XRef stream"
        );
        let reopened = Document::open(compact.clone(), Limits::standalone()).unwrap();
        assert_eq!(reopened.page_count(), 1);
        assert!(reopened
            .page_text(0)
            .unwrap()
            .text
            .contains("Page One Hello"));

        // Follow-up incremental save on top of the compacted XRef-stream PDF must preserve prefix!
        let info = inspect_pdf_base_xref(reopened.raw_pdf(), Limits::standalone()).unwrap();
        assert!(info.uses_xref_stream);
        let p0_id = reopened.raw_pdf().pages()[0].raw().obj_id().unwrap();
        let mut p0_dict = convert_dict_preserving_refs(
            reopened.raw_pdf().pages()[0].raw(),
            Limits::standalone().max_depth,
            &[],
        )
        .unwrap();
        p0_dict.dict_set(b"Rotate", PdfVal::Int(270));
        let mut updates = BTreeMap::new();
        updates.insert(p0_id.obj_number, p0_dict);
        let root_id = reopened.raw_pdf().xref().root_id();
        let inc = write_incremental_update(
            &compact,
            false,
            &updates,
            &info.obj_gens,
            (root_id.obj_number, root_id.gen_number as u16),
            info.info_ref.map(|r| (r.obj_number, r.gen_number as u16)),
            info.max_obj_id,
            info.startxref_offset,
            info.uses_xref_stream,
        )
        .unwrap();
        assert!(inc.starts_with(&compact));
        let reopened2 = Document::open(inc, Limits::standalone()).unwrap();
        assert_eq!(reopened2.page_info(0).unwrap().rotation, 270);
        assert!(reopened2
            .page_text(0)
            .unwrap()
            .text
            .contains("Page One Hello"));
    }

    #[test]
    fn incremental_save_preserves_nonzero_generations_and_rejects_id_exhaustion() {
        // Construct a minimal valid PDF where Catalog is 1 2 obj, Pages is 2 1 obj, Page is 3 3 obj,
        // and Info is 4 5 obj, plus a decoy literal containing `/Size 999 /Info 99 0 R`.
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(b"1 2 obj\n<< /Type /Catalog /Pages 2 1 R >>\nendobj\n");
        let off2 = raw.len();
        raw.extend_from_slice(b"2 1 obj\n<< /Type /Pages /Kids [3 3 R] /Count 1 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(
            b"3 3 obj\n<< /Type /Page /Parent 2 1 R /MediaBox [0 0 612 792] /Resources << >> >>\nendobj\n",
        );
        let off4 = raw.len();
        raw.extend_from_slice(b"4 5 obj\n<< /Title (Decoy /Size 999 /Info 99 0 R) >>\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 5\n");
        raw.extend_from_slice(b"0000000000 65535 f \n");
        raw.extend_from_slice(format!("{off1:010} 00002 n \n").as_bytes());
        raw.extend_from_slice(format!("{off2:010} 00001 n \n").as_bytes());
        raw.extend_from_slice(format!("{off3:010} 00003 n \n").as_bytes());
        raw.extend_from_slice(format!("{off4:010} 00005 n \n").as_bytes());
        raw.extend_from_slice(b"trailer\n<< /Size 5 /Root 1 2 R /Info 4 5 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        let doc = Document::open(raw.clone(), Limits::standalone()).expect("open nonzero-gen PDF");
        let info = inspect_pdf_base_xref(doc.raw_pdf(), Limits::standalone()).expect("inspect");
        assert_eq!(
            info.max_obj_id, 4,
            "must ignore decoy /Size 999 in stream/string"
        );
        assert_eq!(info.info_ref, Some(ObjectIdentifier::new(4, 5)));
        assert_eq!(info.obj_gens.get(&3), Some(&3));

        let mut p_dict = convert_dict_preserving_refs(
            doc.raw_pdf().pages()[0].raw(),
            Limits::standalone().max_depth,
            &[],
        )
        .unwrap();
        p_dict.dict_set(b"Rotate", PdfVal::Int(90));
        let mut updates = BTreeMap::new();
        updates.insert(3, p_dict);
        let inc = write_incremental_update(
            &raw,
            false,
            &updates,
            &info.obj_gens,
            (1, 2),
            Some((4, 5)),
            info.max_obj_id,
            info.startxref_offset,
            info.uses_xref_stream,
        )
        .expect("incremental update with nonzero gens");

        assert!(inc.starts_with(&raw));
        let tail = std::str::from_utf8(&inc[raw.len()..]).unwrap();
        assert!(tail.contains("3 3 obj"), "updated object must keep gen 3");
        assert!(tail.contains("00003 n "), "xref entry must keep gen 3");
        assert!(tail.contains("/Root 1 2 R"), "trailer must keep Root gen 2");
        assert!(tail.contains("/Info 4 5 R"), "trailer must keep Info gen 5");

        let reopened = Document::open(inc, Limits::standalone()).expect("reopen nonzero-gen inc");
        assert_eq!(reopened.page_info(0).unwrap().rotation, 90);
        assert_eq!(
            reopened.metadata().title.as_deref(),
            Some("Decoy /Size 999 /Info 99 0 R")
        );

        // Exhausted object ID space must return Err(BudgetExceeded), never silently reuse IDs.
        let mut near_max = PdfBuilder::try_with_start_after(u32::MAX - 4).unwrap();
        assert!(near_max.try_alloc_id().is_ok());
        assert!(near_max.try_alloc_id().is_ok());
        assert!(matches!(
            near_max.try_alloc_id(),
            Err(Error::BudgetExceeded(_))
        ));
        assert!(matches!(
            PdfBuilder::try_with_start_after(u32::MAX),
            Err(Error::BudgetExceeded(_))
        ));
    }

    #[test]
    fn round5_incremental_rejects_missing_existing_gen() {
        let mut b = PdfBuilder::new();
        let cat = b.alloc_id();
        let pages = b.alloc_id();
        let page = b.alloc_id();
        b.set_object(
            page,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
            ]),
        );
        b.set_object(
            pages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(page)])),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        b.set_object(
            cat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(pages)),
            ]),
        );
        b.set_catalog_id(cat);
        let raw = b.finish_compact(Limits::standalone()).unwrap();
        let doc = Document::open(raw.clone(), Limits::standalone()).unwrap();
        let info = inspect_pdf_base_xref(doc.raw_pdf(), Limits::standalone()).unwrap();

        // Missing generation for an existing object (`id <= prev_max_id`) must fail closed.
        let mut bad_gens = info.obj_gens.clone();
        bad_gens.remove(&page);
        let mut updates = BTreeMap::new();
        updates.insert(
            page,
            PdfVal::Dict(vec![(b"Type".to_vec(), PdfVal::name(b"Page"))]),
        );
        let err = write_incremental_update(
            &raw,
            false,
            &updates,
            &bad_gens,
            (cat, 0),
            None,
            info.max_obj_id,
            info.startxref_offset,
            info.uses_xref_stream,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::InvalidPdf(_)),
            "expected InvalidPdf, got {err:?}"
        );

        // Newly allocated object (`id > prev_max_id`) may omit `obj_gens` and defaults to gen 0.
        let new_id = info.max_obj_id + 1;
        let mut new_updates = BTreeMap::new();
        new_updates.insert(new_id, PdfVal::Int(42));
        let ok = write_incremental_update(
            &raw,
            false,
            &new_updates,
            &info.obj_gens,
            (cat, 0),
            None,
            info.max_obj_id,
            info.startxref_offset,
            info.uses_xref_stream,
        )
        .expect("new object id > prev_max_id must succeed with gen 0");
        assert!(String::from_utf8_lossy(&ok[raw.len()..]).contains(&format!("{new_id} 0 obj")));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn write_atomic_create_new_publishes_retries_collisions_and_fails_closed() {
        let dir = std::env::temp_dir().join(format!(
            "wathaeq-atomic-create-new-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let target = dir.join("export.pdf");
        write_atomic_create_new(&target, b"%PDF-1.7\nfirst").expect("initial atomic publish");
        assert_eq!(std::fs::read(&target).unwrap(), b"%PDF-1.7\nfirst");

        // Existing destination MUST return AlreadyExists without clobbering or leaking temps.
        let collision = write_atomic_create_new(&target, b"%PDF-1.7\nsecond")
            .expect_err("existing destination must fail with AlreadyExists");
        assert_eq!(collision.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&target).unwrap(), b"%PDF-1.7\nfirst");

        // Non-AlreadyExists hard_link failure MUST fail closed (NO non-atomic direct write to
        // destination and NO leftover temporary file).
        let unlinked_target = dir.join("unsupported-fs.pdf");
        let err = write_atomic_create_new_by(&unlinked_target, b"%PDF-1.7\natomic", |_s, _d| {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "hard links unsupported on target filesystem",
            ))
        })
        .expect_err("non-AlreadyExists publish failure must fail closed");
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        assert!(
            !unlinked_target.exists(),
            "must NEVER fall back to non-atomic direct write to destination"
        );

        let entries: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            entries,
            vec!["export.pdf".to_string()],
            "no temporary sibling files may remain after success, collision, or publish failure"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
