// SPDX-License-Identifier: MPL-2.0
//! A smaller copy of a document. Everything is written anew without what is no longer used, data
//! is packed tighter, equal pictures and fonts are kept once, and photos get no finer than a page
//! needs. Text and drawings stay as they are, and the copy counts only when it shows the same.

mod photo;

use crate::document::Document;
use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::pages::EditSession;
use crate::preflight::{expansion_limit, preflight_page, PreflightReport};
use crate::redact::calls::alike_on;
use crate::writer::{PdfBuilder, PdfVal, SaveMode, SaveOptions};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

/// A copy made by [`EditSession::smaller`].
#[derive(Debug, Clone)]
pub struct Smaller {
    /// The new file.
    pub bytes: Vec<u8>,
    /// How many bytes the open file has, or would have if it was saved with the changes made
    /// since. The new one can have more.
    pub before: usize,
    /// How many pictures are kept in less detail.
    pub pictures: usize,
    /// Something could not be read to its end, so the copy may hold content of deleted pages.
    pub unclear: bool,
}

/// Bytes that hold less than this are not packed again.
const LEAST: usize = 64;
/// Slower than what files are usually written with, and tighter.
const TIGHT: u8 = 9;

impl EditSession {
    /// The document as it is now in as few bytes as this can do, with the password it is given.
    /// `show` hears how much is done, from 0 to 1. A signature does not survive this: its picture
    /// stays, and the copy does not claim to be signed.
    pub fn smaller(
        &self,
        allow_decrypt: bool,
        cancel: &AtomicBool,
        show: &mut dyn FnMut(f32),
    ) -> Result<Smaller> {
        let options = SaveOptions {
            mode: SaveMode::Compact,
            allow_decrypt,
        };
        // Without less detail in photos if anything would look different with it.
        for photos in [true, false] {
            let mut pictures = 0;
            let mut differs = false;
            let mut unclear = false;
            let made = self.save_changed(options, self.protection(), &mut |builder| {
                let work = Work {
                    limits: self.limits,
                    cancel,
                };
                unclear = builder.is_unclear();
                let old = work.start(builder)?;
                pictures = work.shrink(builder, &old, photos, show)?;
                differs = !work.shows_the_same(&old, builder, show)?;
                if differs {
                    return Err(Error::InvalidPdf(
                        "a smaller copy would not show the same".into(),
                    ));
                }
                Ok(())
            });
            match made {
                Err(_) if differs && photos => {}
                made => {
                    let bytes = made?;
                    let mut before = self.base_bytes.len();
                    if self.is_dirty() {
                        let saved =
                            self.save_changed(options, self.protection(), &mut |_| Ok(()))?;
                        before = before.max(saved.len());
                    }
                    return Ok(Smaller {
                        bytes,
                        before,
                        pictures,
                        unclear,
                    });
                }
            }
        }
        unreachable!("the second time always returns")
    }
}

struct Work<'a> {
    limits: Limits,
    cancel: &'a AtomicBool,
}

impl Work<'_> {
    fn go_on(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        Ok(())
    }

    /// The document before anything is made smaller, with what is there twice only once.
    fn start(&self, builder: &mut PdfBuilder) -> Result<Document> {
        self.go_on()?;
        unsign(builder);
        // Pictures that differ only in which copy of a mask they use are equal after the first
        // time.
        keep_once(builder);
        keep_once(builder);
        let doc = Document::open(builder.finish_compact(self.limits)?, self.limits)?;
        if doc.has_unexposed_pages() {
            return Err(Error::BudgetExceeded("too many pages to copy".into()));
        }
        Ok(doc)
    }

    fn shrink(
        &self,
        builder: &mut PdfBuilder,
        old: &Document,
        photos: bool,
        show: &mut dyn FnMut(f32),
    ) -> Result<usize> {
        let mut pictures = 0;
        if photos {
            let hidden = photo::show_hidden(builder);
            let shown;
            let doc = if hidden.is_empty() {
                old
            } else {
                shown = Document::open(builder.finish_compact(self.limits)?, self.limits)?;
                &shown
            };
            // Writing gives everything new numbers.
            let (_, new) = builder.surviving(self.limits.clamped())?;
            let numbers: HashMap<u32, u32> = new.into_iter().map(|(old, new)| (new, old)).collect();
            let file = photo::File {
                doc,
                builder,
                numbers: &numbers,
            };
            let photos = photo::smaller(&file, self.cancel, &mut |part| show(part * 0.6))?;
            pictures = photos.len();
            for (id, val) in hidden {
                if let Some(changed) = builder.get_object_mut(id) {
                    *changed = val;
                }
            }
            for (id, photo) in photos {
                if let Some(old) = builder.get_object_mut(numbers[&id]) {
                    *old = photo;
                }
            }
        }
        let ids: Vec<u32> = builder.objects().keys().copied().collect();
        let count = ids.len();
        for (i, id) in ids.into_iter().enumerate() {
            self.go_on()?;
            if let Some(val) = builder.get_object_mut(id) {
                pack(val, self.limits);
            }
            if i % 64 == 0 {
                show(0.6 + 0.2 * i as f32 / count as f32);
            }
        }
        Ok(pictures)
    }

    /// Whether every page of the copy shows what it did.
    fn shows_the_same(
        &self,
        old: &Document,
        builder: &PdfBuilder,
        show: &mut dyn FnMut(f32),
    ) -> Result<bool> {
        let new = Document::open(builder.finish_compact(self.limits)?, self.limits)?;
        let count = old.page_count();
        if new.page_count() != count || new.has_unexposed_pages() {
            return Ok(false);
        }
        for page in 0..count {
            self.go_on()?;
            // One that is too heavy to show is not drawn here either.
            if let Some(report) = looked_at(old, page, self.cancel)? {
                if !alike_on(old, &new, page, report.has_render_violation()) {
                    return Ok(false);
                }
            }
            show(0.8 + 0.2 * (page + 1) as f32 / count as f32);
        }
        Ok(true)
    }
}

/// What is known about a page before it is drawn, or `None` when not even its pictures can be left
/// out to draw the rest within the limits.
fn looked_at(doc: &Document, page: usize, cancel: &AtomicBool) -> Result<Option<PreflightReport>> {
    let pages = doc.raw_pdf().pages();
    let Some(page) = pages.get(page) else {
        return Ok(None);
    };
    let report = preflight_page(page, doc.limits(), Some(cancel))?;
    Ok((!report.has_text_violation()).then_some(report))
}

/// Take out signatures, which cover bytes that the copy does not have. What they look like stays.
pub(crate) fn unsign(builder: &mut PdfBuilder) {
    let signs = |val: &PdfVal| val.dict_get(b"ByteRange").is_some();
    let signatures: HashSet<u32> = builder
        .objects()
        .iter()
        .filter(|(_, val)| signs(val))
        .map(|(id, _)| *id)
        .collect();
    let mut found = !signatures.is_empty();
    let ids: Vec<u32> = builder.objects().keys().copied().collect();
    for id in &ids {
        let Some(val) = builder.get_object_mut(*id) else {
            continue;
        };
        let signed = val
            .dict_get(b"V")
            .is_some_and(|v| signs(v) || v.as_ref_num().is_some_and(|id| signatures.contains(&id)));
        if signed {
            found = true;
            val.dict_remove(b"V");
            // What it allowed to change after signing.
            val.dict_remove(b"Lock");
        }
    }
    if !found {
        return;
    }
    let catalog = builder.catalog_id();
    let Some(val) = builder.get_object_mut(catalog) else {
        return;
    };
    val.dict_remove(b"Perms");
    val.dict_remove(b"DSS");
    let form = match val.dict_get(b"AcroForm") {
        Some(PdfVal::Ref(id, _)) => *id,
        _ => catalog,
    };
    let Some(form) = builder.get_object_mut(form) else {
        return;
    };
    form.dict_remove(b"SigFlags");
    // Written in the catalog itself.
    let entries = form.dict_entries_mut().into_iter().flatten();
    for (key, val) in entries {
        if key == b"AcroForm" {
            val.dict_remove(b"SigFlags");
        }
    }
}

/// Whether the same bytes can stand in for this wherever it is used.
fn shareable(val: &PdfVal) -> bool {
    let PdfVal::Stream { dict, data } = val else {
        return false;
    };
    let has = |name: &[u8]| dict.iter().any(|(key, _)| key == name);
    let is = |name: &[u8], kinds: &[&[u8]]| {
        dict.iter().any(|(key, val)| {
            key == name && matches!(val, PdfVal::Name(kind) if kinds.contains(&kind.as_slice()))
        })
    };
    let picture = is(b"Subtype", &[b"Image"]);
    let font = has(b"Length1") || is(b"Subtype", &[b"Type1C", b"CIDFontType0C", b"OpenType"]);
    let colours = has(b"N") && !has(b"Type");
    // Read aloud, each picture has its own place in the text.
    data.len() >= LEAST && (picture || font || colours) && !has(b"StructParent")
}

/// Keep one of the pictures, fonts and colour profiles that are there more than once.
fn keep_once(builder: &mut PdfBuilder) {
    let mut kept: HashMap<Vec<u8>, Vec<u32>> = HashMap::new();
    let mut same: HashMap<u32, u32> = HashMap::new();
    for (id, val) in builder.objects() {
        let mut keep = *id;
        if let (true, PdfVal::Stream { data, .. }) = (shareable(val), val) {
            let ids = kept.entry(digest(data)).or_default();
            match ids.iter().find(|id| builder.get_object(**id) == Some(val)) {
                Some(first) => keep = *first,
                None => ids.push(*id),
            }
        }
        same.insert(*id, keep);
    }
    if same.iter().all(|(id, keep)| id == keep) {
        return;
    }
    let ids: Vec<u32> = same.keys().copied().collect();
    for id in ids {
        if let Some(val) = builder.get_object_mut(id) {
            val.remap_refs(&same);
        }
    }
}

fn digest(data: &[u8]) -> Vec<u8> {
    use sha2::Digest as _;
    sha2::Sha256::digest(data).to_vec()
}

/// Pack the bytes of a stream tighter. They unpack to exactly the same.
fn pack(val: &mut PdfVal, limits: Limits) {
    let flate = PdfVal::name(b"FlateDecode");
    let short = PdfVal::name(b"Fl");
    let packed = match val.dict_get(b"Filter") {
        None | Some(PdfVal::Null) => false,
        Some(PdfVal::Array(all)) if all.is_empty() => false,
        Some(PdfVal::Array(all)) if all.len() == 1 && (all[0] == flate || all[0] == short) => true,
        Some(one) if *one == flate || *one == short => true,
        Some(_) => return,
    };
    let get = |name: &[u8]| val.dict_get(name).is_some_and(|v| *v != PdfVal::Null);
    // Kept in another file, or meant to be found by searching the bytes of this one.
    let elsewhere = get(b"F") || val.dict_get(b"Type") == Some(&PdfVal::name(b"Metadata"));
    // Settings for a filter that is not there.
    if elsewhere || !packed && get(b"DecodeParms") {
        return;
    }
    let PdfVal::Stream { data, .. } = &*val else {
        return;
    };
    if data.len() < LEAST {
        return;
    }
    let new = if packed {
        let most = expansion_limit(data.len(), limits).min(limits.max_stream_bytes);
        // One that is damaged stays as it is.
        let Ok(plain) = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, most) else {
            return;
        };
        (
            miniz_oxide::deflate::compress_to_vec_zlib(&plain, TIGHT),
            plain.len(),
        )
    } else {
        (
            miniz_oxide::deflate::compress_to_vec_zlib(data, TIGHT),
            data.len(),
        )
    };
    let (new, plain) = new;
    // Something that unpacks to very much more is taken for an attack.
    if new.len() >= data.len() || plain > expansion_limit(new.len(), limits) {
        return;
    }
    if !packed {
        val.dict_remove(b"DecodeParms");
        val.dict_set(b"Filter", flate);
    }
    if let PdfVal::Stream { data, .. } = val {
        *data = new;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(entries: &[(&[u8], PdfVal)], data: Vec<u8>) -> PdfVal {
        PdfVal::Stream {
            dict: entries
                .iter()
                .map(|(k, v)| (k.to_vec(), v.clone()))
                .collect(),
            data,
        }
    }

    fn data(val: &PdfVal) -> &[u8] {
        match val {
            PdfVal::Stream { data, .. } => data,
            _ => panic!("no stream"),
        }
    }

    #[test]
    fn packed_bytes_unpack_to_the_same() {
        let limits = Limits::standalone();
        let plain: Vec<u8> = (0..40_000u32).map(|i| (i / 7 % 251) as u8).collect();
        let unpack = |val: &PdfVal| miniz_oxide::inflate::decompress_to_vec_zlib(data(val));

        let mut raw = stream(&[], plain.clone());
        pack(&mut raw, limits);
        assert_eq!(raw.dict_get(b"Filter"), Some(&PdfVal::name(b"FlateDecode")));
        assert_eq!(unpack(&raw).unwrap(), plain);

        let loose = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 1);
        let flate = PdfVal::Array(vec![PdfVal::name(b"FlateDecode")]);
        let rows = PdfVal::Dict(vec![(b"Predictor".to_vec(), PdfVal::Int(12))]);
        let mut val = stream(
            &[(b"Filter", flate.clone()), (b"DecodeParms", rows.clone())],
            loose.clone(),
        );
        pack(&mut val, limits);
        assert!(data(&val).len() < loose.len());
        assert_eq!(unpack(&val).unwrap(), plain);
        assert_eq!(val.dict_get(b"DecodeParms"), Some(&rows));
        assert_eq!(val.dict_get(b"Filter"), Some(&flate));
    }

    #[test]
    fn what_is_damaged_or_kept_elsewhere_stays() {
        let limits = Limits::standalone();
        let plain = vec![b'a'; 4_000];
        let flate = PdfVal::name(b"FlateDecode");
        let mut broken = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 1);
        broken.extend([0; 200]);
        broken.drain(4..9);
        for val in [
            stream(&[(b"Filter", flate.clone())], broken),
            stream(&[(b"Filter", PdfVal::name(b"LZWDecode"))], plain.clone()),
            stream(&[(b"F", PdfVal::Str(b"other".to_vec()))], plain.clone()),
            stream(&[(b"Type", PdfVal::name(b"Metadata"))], plain.clone()),
            stream(&[], vec![b'a'; 20]),
        ] {
            let mut new = val.clone();
            pack(&mut new, limits);
            assert_eq!(new, val);
        }
    }

    #[test]
    fn nothing_is_packed_so_tight_that_it_would_be_refused() {
        let limits = Limits::standalone();
        let blank = vec![0u8; 30 << 20];
        let mut val = stream(&[], blank.clone());
        pack(&mut val, limits);
        assert!(blank.len() <= expansion_limit(data(&val).len(), limits));
    }
}
