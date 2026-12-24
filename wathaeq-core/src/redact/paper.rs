// SPDX-License-Identifier: MPL-2.0
//! A document as it goes on paper. What is on a layer that is off for printing is taken out by the
//! rules of black-out, so that it is neither drawn nor somewhere in the file.

use super::content::packed;
use super::layers::{clear, Layers};
use super::{
    checked_pdf_gen, convert_dict_preserving_refs, drawn, needed, Change, Outcome, RedactError,
};
use crate::document::Document;
use crate::pages::EditSession;
use crate::preflight::{decode_stream_bounded, preflight_paper};
use crate::writer::{PdfVal, SaveMode, SaveOptions};
use crate::{Error, Result};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object};
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

/// A document without what its layers hide from paper.
pub(crate) struct OnPaper {
    pub(crate) doc: Arc<Document>,
    layers: Option<Layers>,
    /// Pages, from 0, on which it cannot be said what is hidden.
    unclear: BTreeSet<usize>,
    /// The document with its layers.
    source: Arc<Document>,
}

impl OnPaper {
    /// Whether it is known what belongs on this page. Taking out what is hidden can lose the trace
    /// of a missing part, so the document from before that is asked.
    pub(crate) fn is_clear(&self, page: usize) -> bool {
        if self.unclear.contains(&page) || !needed::is_whole(&self.source, page) {
            return false;
        }
        // What was too much for the limits is empty now, so the page can look fine.
        let pages = self.source.raw_pdf().pages();
        Arc::ptr_eq(&self.doc, &self.source)
            || pages.get(page).is_some_and(|raw| {
                let report = preflight_paper(raw, self.source.limits());
                report.is_ok_and(|report| !report.has_render_violation())
            })
    }

    /// A comment or a field, or what it looks like, is on a layer that is off.
    pub(crate) fn hides(&self, annot: &Dict<'_>) -> bool {
        let layers = self.layers.as_ref();
        layers.is_some_and(|l| l.over(annot).is_some() || l.hides_annotation(annot))
    }
}

/// The document for paper. One without layers stays as it is.
pub(crate) fn on_paper(doc: &Arc<Document>) -> Result<OnPaper> {
    without_hidden(doc).map_err(|error| match error {
        RedactError::Other(error) => error,
        error => Error::InvalidPdf(error.to_string()),
    })
}

fn without_hidden(doc: &Arc<Document>) -> Outcome<OnPaper> {
    let limits = doc.limits();
    if Layers::read(doc).is_none() {
        return Ok(OnPaper {
            doc: Arc::clone(doc),
            layers: None,
            unclear: BTreeSet::new(),
            source: Arc::clone(doc),
        });
    }
    // Only ever in memory, so the password of the file can go.
    let open = SaveOptions {
        mode: SaveMode::Compact,
        allow_decrypt: true,
    };
    let base = EditSession::try_from_document(Arc::clone(doc), Vec::new())?.save_open(open)?;
    let whole = Document::open(base.clone(), limits)?;
    let base = without_heavy(&whole, base)?;
    let whole = Document::open(base.clone(), limits)?;
    // First the state on paper becomes that of the file. All that follows, and the part that draws
    // the pages, knows only that one.
    let bytes = printed_state(&whole, &base)?;
    let paper = Document::open(bytes.clone(), limits)?;
    let (cleared, unclear) = match clear(&paper, &bytes, &BTreeSet::new())? {
        None => (paper, BTreeSet::new()),
        Some(cleared) => {
            let tidy = drawn::tidy(&cleared.doc, &cleared.bytes, &cleared.gone, &cleared.prints)?;
            let tidied = match tidy {
                Some(bytes) => Document::open(bytes, limits)?,
                None => cleared.doc,
            };
            (tidied, cleared.bad)
        }
    };
    if cleared.page_count() != whole.page_count() {
        return Err(RedactError::Unsure(0));
    }
    Ok(OnPaper {
        layers: Layers::read(&cleared),
        doc: Arc::new(cleared),
        unclear,
        source: Arc::clone(doc),
    })
}

/// The file with nothing in the drawings that cannot be read within the limits: all that follows
/// reads them whole. The pages that show one are left out, see [`OnPaper::is_clear`].
fn without_heavy(doc: &Document, base: Vec<u8>) -> Outcome<Vec<u8>> {
    let limits = doc.limits();
    let mut change = Change::new(doc, &base)?;
    let mut drawn: HashSet<u32> = HashSet::new();
    for page in doc.raw_pdf().pages().iter() {
        drawn.extend(page.raw().get_ref(b"Contents").map(|id| id.obj_number));
        let parts = page.raw().get::<Array<'_>>(b"Contents");
        for part in parts.iter().flat_map(Array::raw_iter) {
            if let MaybeRef::Ref(id) = part {
                drawn.insert(id.obj_number);
            }
        }
    }
    let objects = doc.raw_pdf().objects();
    let objects: Vec<Object<'_>> = objects.into_iter().collect();
    for object in &objects {
        let Object::Dict(font) = object else { continue };
        if let Some(letters) = font.get::<Dict<'_>>(b"CharProcs") {
            let ids = letters.keys().filter_map(|name| letters.get_ref(&name));
            drawn.extend(ids.map(|id| id.obj_number));
        }
    }
    let mut changed = false;
    for object in &objects {
        let Object::Stream(s) = object else { continue };
        let (dict, id) = (s.dict(), s.obj_id());
        // The parts of the file itself were read when it was opened.
        if matches!(
            dict.get::<Name<'_>>(b"Type").as_deref(),
            Some(b"XRef" | b"ObjStm")
        ) {
            continue;
        }
        let is_picture = dict.get::<Name<'_>>(b"Subtype").as_deref() == Some(b"Image".as_slice())
            && !drawn.contains(&id.obj_number)
            && ![b"BBox".as_slice(), b"Resources", b"PatternType"]
                .iter()
                .any(|key| dict.contains_key(*key));
        let most = limits.max_total_decompressed_bytes;
        if is_picture || decode_stream_bounded(s, limits, most, None, false, None).is_ok() {
            continue;
        }
        let packing: &[&[u8]] = &[b"Length", b"Filter", b"DecodeParms", b"DP", b"DL"];
        let dict = convert_dict_preserving_refs(dict, limits.max_depth, packing)?;
        let gen = checked_pdf_gen(id.gen_number)?;
        change.put(id.obj_number, gen, packed(dict, Vec::new(), limits));
        changed = true;
    }
    if changed {
        return change.write();
    }
    drop(change);
    Ok(base)
}

/// The file with the layers that are off for printing off everywhere.
fn printed_state(doc: &Document, base: &[u8]) -> Outcome<Vec<u8>> {
    let Some(layers) = Layers::on_paper(doc) else {
        return Ok(base.to_vec());
    };
    let mut change = Change::new(doc, base)?;
    let root = change.xref().root_id();
    let gen = checked_pdf_gen(root.gen_number)?;
    let Some(mut catalog) = change.dict(root.obj_number, gen)? else {
        return Ok(base.to_vec());
    };
    let Some(mut all) = change.resolved(catalog.dict_get(b"OCProperties"))? else {
        return Ok(base.to_vec());
    };
    let mut off = Vec::new();
    for id in layers.numbers_off() {
        off.push(PdfVal::Ref(id.obj_number, checked_pdf_gen(id.gen_number)?));
    }
    let state = vec![(b"OFF".to_vec(), PdfVal::Array(off))];
    all.dict_set(b"D", PdfVal::Dict(state));
    catalog.dict_set(b"OCProperties", all);
    change.put(root.obj_number, gen, catalog);
    change.write()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preflight::drawing_data;
    use crate::Limits;

    fn file(objects: &[String]) -> Arc<Document> {
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut table = String::from("0000000000 65535 f \n");
        for (i, body) in objects.iter().enumerate() {
            table += &format!("{:010} 00000 n \n", out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let (at, size) = (out.len(), objects.len() + 1);
        let end = format!(
            "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{at}\n%%EOF\n"
        );
        out.extend_from_slice(end.as_bytes());
        Arc::new(Document::open(out, Limits::standalone()).unwrap())
    }

    /// A few kilobytes that become two megabytes.
    fn bomb(dict: &str) -> String {
        let small = miniz_oxide::deflate::compress_to_vec_zlib(&vec![b' '; 2 << 20], 9);
        let hex: String = small.iter().map(|b| format!("{b:02x}")).collect::<String>() + ">";
        format!(
            "<< {dict} /Filter [/ASCIIHexDecode /FlateDecode] /Length {} >>\nstream\n{hex}\nendstream",
            hex.len()
        )
    }

    #[test]
    fn drawings_that_grow_too_large_are_not_read() {
        let page = |contents: usize| {
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {contents} 0 R \
                 /Resources << /XObject << /Big 7 0 R >> >> >>"
            )
        };
        let content = |data: &str| {
            let size = data.len();
            format!("<< /Length {size} >>\nstream\n{data}\nendstream")
        };
        let doc = file(&[
            "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [8 0 R] \
             /D << /OFF [8 0 R] >> >> >>"
                .into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R 9 0 R] /Count 3 >>".into(),
            page(5),
            page(6),
            content("0 0 5 5 re f"),
            content("/Big Do"),
            bomb("/Type /XObject /Subtype /Form /BBox [0 0 9 9] /OC 8 0 R"),
            "<< /Type /OCG /Name (Off) >>".into(),
            page(10),
            bomb(""),
        ]);
        assert!(needed::is_whole(&doc, 0) && !needed::is_whole(&doc, 2));
        let paper = on_paper(&doc).unwrap();
        for object in paper.doc.raw_pdf().objects() {
            if let Object::Stream(s) = object {
                assert!(drawing_data(&s, doc.limits()).is_some(), "{:?}", s.obj_id());
            }
        }
        let clear = [0, 1, 2].map(|page| paper.is_clear(page));
        assert_eq!(clear, [true, false, false]);
    }
}
