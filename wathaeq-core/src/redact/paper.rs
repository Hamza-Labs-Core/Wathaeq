// SPDX-License-Identifier: MPL-2.0
//! A document as it goes on paper. What is on a layer that is off for printing is taken out by the
//! rules of black-out, so that it is neither drawn nor somewhere in the file.

use super::content::{lists_of, packed};
use super::layers::{clear, Layers};
use super::needed::read_content;
use super::{
    checked_pdf_gen, convert_dict_preserving_refs, drawn, needed, Change, Outcome, RedactError,
};
use crate::document::Document;
use crate::pages::EditSession;
use crate::preflight::{declared_size, decode_stream_bounded, preflight_paper};
use crate::writer::{PdfVal, SaveMode, SaveOptions};
use crate::{Error, Result};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, Stream};
use hayro_syntax::page::Resources;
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

    /// Whether the page shows a picture with more pixels than the limits allow.
    pub(crate) fn has_too_large_picture(&self, page: usize) -> bool {
        let (pdf, limits) = (self.source.raw_pdf(), self.source.limits());
        let Some(raw) = pdf.pages().get(page) else {
            return false;
        };
        let is_over = |picture: Stream<'_>| {
            let (width, height) = declared_size(picture.dict());
            width.saturating_mul(height) > limits.max_image_pixels as u64
        };
        preflight_paper(raw, limits).is_ok_and(|report| {
            let mut refused = report.refused_images.iter();
            refused.any(|id| pdf.xref().get::<Stream<'_>>(*id).is_some_and(is_over))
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
    let (base, emptied) = without_heavy(&whole, base)?;
    let whole = Document::open(base.clone(), limits)?;
    // First the state on paper becomes that of the file. All that follows, and the part that draws
    // the pages, knows only that one.
    let bytes = printed_state(&whole, &base)?;
    let paper = Document::open(bytes.clone(), limits)?;
    let (cleared, mut unclear) = match clear(&paper, &bytes, &BTreeSet::new())? {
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
    unclear.extend(emptied);
    Ok(OnPaper {
        layers: Layers::read(&cleared),
        doc: Arc::new(cleared),
        unclear,
        source: Arc::clone(doc),
    })
}

/// The streams that are read as drawings by what points to them, whatever they call themselves.
fn read_as_drawings(doc: &Document) -> HashSet<u32> {
    let mut drawn: HashSet<u32> = HashSet::new();
    let mut lists = lists_of(doc);
    let mut fonts: Vec<Dict<'_>> = Vec::new();
    for page in doc.raw_pdf().pages().iter() {
        lists.push(page.resources().clone());
        let page = page.raw();
        drawn.extend(page.get_ref(b"Contents").map(|id| id.obj_number));
        let parts = page.get::<Array<'_>>(b"Contents");
        for part in parts.iter().flat_map(Array::raw_iter) {
            if let MaybeRef::Ref(id) = part {
                drawn.insert(id.obj_number);
            }
        }
        let Some(annots) = page.get::<Array<'_>>(b"Annots") else {
            continue;
        };
        let looks = annots.iter::<Dict<'_>>();
        for looks in looks.filter_map(|annot| annot.get::<Dict<'_>>(b"AP")) {
            for key in [b"N".as_slice(), b"R", b"D"] {
                match looks.get::<Object<'_>>(key) {
                    Some(Object::Stream(look)) => {
                        drawn.insert(look.obj_id().obj_number);
                    }
                    Some(Object::Dict(states)) => drawn.extend(streams_in(&states)),
                    _ => {}
                }
            }
        }
    }
    let xref = doc.raw_pdf().xref();
    let root = xref.get::<Dict<'_>>(xref.root_id());
    let form = root.and_then(|root| root.get::<Dict<'_>>(b"AcroForm"));
    let list = form.and_then(|form| form.get::<Dict<'_>>(b"DR"));
    lists.extend(list.map(Resources::new));
    for object in doc.raw_pdf().objects() {
        if let Object::Dict(font) = object {
            if font.contains_key(b"CharProcs") {
                fonts.push(font);
            }
        }
    }
    // A font has lists, and they have fonts. Each is looked at once.
    let mut seen: HashSet<(usize, usize)> = HashSet::new();
    let mut is_new = |dict: &Dict<'_>| {
        let data = dict.data();
        seen.insert((data.as_ptr() as usize, data.len()))
    };
    loop {
        if let Some(font) = fonts.pop() {
            if is_new(&font) {
                let letters = font.get::<Dict<'_>>(b"CharProcs");
                drawn.extend(letters.iter().flat_map(streams_in));
                let own = font.get::<Dict<'_>>(b"Resources");
                lists.extend(own.map(Resources::new));
            }
            continue;
        }
        let Some(list) = lists.pop() else { break };
        if is_new(&list.fonts) {
            let named = list.fonts.keys();
            fonts.extend(named.filter_map(|name| list.fonts.get::<Dict<'_>>(&name)));
        }
        if is_new(&list.patterns) {
            drawn.extend(streams_in(&list.patterns));
        }
        if !is_new(&list.ext_g_states) {
            continue;
        }
        for name in list.ext_g_states.keys() {
            let Some(state) = list.ext_g_states.get::<Dict<'_>>(&name) else {
                continue;
            };
            let mask = state.get::<Dict<'_>>(b"SMask");
            let group = mask.and_then(|mask| mask.get::<Stream<'_>>(b"G"));
            drawn.extend(group.map(|group| group.obj_id().obj_number));
            let font = state.get::<Array<'_>>(b"Font");
            if let Some(Object::Dict(font)) = font.and_then(|font| font.iter::<Object<'_>>().next())
            {
                fonts.push(font);
            }
        }
    }
    drawn
}

/// The numbers of the streams that this list names.
fn streams_in(list: &Dict<'_>) -> Vec<u32> {
    let named = list.keys().filter_map(|name| list.get_ref(&name));
    named.map(|id| id.obj_number).collect()
}

/// The file with nothing in the drawings that cannot be read within the limits: all that follows
/// reads them whole. The pages that show one are left out, see [`OnPaper::is_clear`]. A page can
/// also join many parts, and many pages can share a large one: those without their content are
/// named, since nothing else is wrong with them.
fn without_heavy(doc: &Document, base: Vec<u8>) -> Outcome<(Vec<u8>, BTreeSet<usize>)> {
    let limits = doc.limits();
    let mut change = Change::new(doc, &base)?;
    let drawn = read_as_drawings(doc);
    let mut emptied = BTreeSet::new();
    // An assumption, not a rule of PDF: drawing commands seldom pack to less than a tenth of their
    // size. With twice that and the total for a page, long documents should not get here. Pages
    // after the limit are left out and named.
    let most = base.len().saturating_mul(20);
    let most = most.saturating_add(limits.max_total_decompressed_bytes);
    let mut read = 0;
    for (index, page) in doc.raw_pdf().pages().iter().enumerate() {
        let is_whole = read <= most && read_content(page, limits, &mut read).is_some();
        if is_whole && read <= most {
            continue;
        }
        emptied.insert(index);
        let (_, (id, gen)) = change.page(index)?;
        if let Some(mut dict) = change.dict(id, gen)? {
            dict.dict_set(b"Contents", PdfVal::Array(Vec::new()));
            change.put(id, gen, dict);
        }
    }
    let mut changed = !emptied.is_empty();
    let objects = doc.raw_pdf().objects();
    let objects: Vec<Object<'_>> = objects.into_iter().collect();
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
        return Ok((change.write()?, emptied));
    }
    drop(change);
    Ok((base, emptied))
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
        file_with(objects, Limits::standalone())
    }

    fn file_with(objects: &[String], limits: Limits) -> Arc<Document> {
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
        Arc::new(Document::open(out, limits).unwrap())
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
        all_can_be_read(&paper);
        let clear = [0, 1, 2].map(|page| paper.is_clear(page));
        assert_eq!(clear, [true, false, false]);
    }

    fn content(data: &str) -> String {
        let size = data.len();
        format!("<< /Length {size} >>\nstream\n{data}\nendstream")
    }

    /// Every stream as a drawing, whatever it calls itself.
    fn all_can_be_read(paper: &OnPaper) {
        for object in paper.doc.raw_pdf().objects() {
            if let Object::Stream(s) = object {
                let data = drawing_data(&s, paper.doc.limits());
                assert!(data.is_some(), "{:?}", s.obj_id());
            }
        }
    }

    const LAYERED: &str = "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [3 0 R] \
                           /D << /OFF [3 0 R] >> >> >>";
    const LAYER: &str = "<< /Type /OCG /Name (Off) >>";

    /// Pages with these contents, on paper. Objects 4 and 5 have a small drawing and one of
    /// 60 kilobytes, of which `limits` takes nine on one page and twenty in all. It packs so little
    /// that the limit for how far contents may grow is not the one that is reached.
    fn with_contents(pages: &[String]) -> OnPaper {
        let limits = Limits {
            max_stream_bytes: 600_000,
            max_total_decompressed_bytes: 1_200_000,
            ..Limits::standalone()
        };
        let mut part = String::new();
        for i in 0..60 {
            let line = format!("0 {} m n", i * 7919);
            part += &format!("{line:>999}\n");
        }
        assert_eq!(part.len(), 60_000);
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(part.as_bytes(), 9);
        let hex: String = packed
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            + ">";
        assert!(part.len() < hex.len() * limits.max_stream_expansion_ratio / 2);
        let kids: String = (0..pages.len())
            .map(|i| format!("{} 0 R ", i + 6))
            .collect();
        let mut objects = vec![
            LAYERED.into(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", pages.len()),
            LAYER.into(),
            content("0 0 5 5 re f"),
            format!(
                "<< /Filter [/ASCIIHexDecode /FlateDecode] /Length {} >>\nstream\n{hex}\nendstream",
                hex.len()
            ),
        ];
        objects.extend(pages.iter().map(|contents| {
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {contents} >>")
        }));
        on_paper(&file_with(&objects, limits)).unwrap()
    }

    /// What all pages of the document unpack to.
    fn total(paper: &OnPaper) -> usize {
        let pages = paper.doc.raw_pdf().pages();
        let sizes = pages
            .iter()
            .map(|page| page.page_stream().map_or(0, <[u8]>::len));
        sizes.sum()
    }

    #[test]
    fn a_part_that_is_repeated_too_often_is_not_joined() {
        let times = |n: usize| format!("[4 0 R {}]", "5 0 R ".repeat(n));
        let paper = with_contents(&["4 0 R".into(), times(1000), times(9), "4 0 R".into()]);
        let clear = [0, 1, 2, 3].map(|page| paper.is_clear(page));
        assert_eq!(clear, [true, false, true, true]);
        assert!(total(&paper) < 600_000, "{}", total(&paper));
    }

    #[test]
    fn pages_that_share_a_large_part_have_a_limit_together() {
        let same = |contents: &str, count: usize| with_contents(&vec![contents.to_string(); count]);
        let shared = "[5 0 R 5 0 R 5 0 R 5 0 R 5 0 R]";
        let paper = same(shared, 40);
        let clear: Vec<bool> = (0..40).map(|page| paper.is_clear(page)).collect();
        let kept = clear.iter().filter(|is_clear| **is_clear).count();
        // Nothing is wrong with any of them alone.
        for (index, page) in paper.source.raw_pdf().pages().iter().enumerate() {
            assert!(needed::is_whole(&paper.source, index));
            let report = preflight_paper(page, paper.source.limits()).unwrap();
            assert!(!report.has_render_violation(), "{report:?}");
        }
        // Those at the front are printed, and the rest is named, not printed empty.
        assert!((4..20).contains(&kept), "{kept}");
        assert!(clear[..kept].iter().all(|is_clear| *is_clear));
        assert!(total(&paper) < 40 * 300_000 / 2, "{}", total(&paper));
        // Few of them are fine, and so are many small ones.
        let few = same(shared, 3);
        assert!((0..3).all(|page| few.is_clear(page)));
        let small = same("4 0 R", 200);
        assert!((0..200).all(|page| small.is_clear(page)));
    }

    /// A stream is read as what points to it says, not as what it says itself.
    #[test]
    fn drawings_that_call_themselves_pictures_have_the_limits_too() {
        let bomb = || bomb("/Type /XObject /Subtype /Image /Width 1 /Height 1");
        let doc = file(&[
            LAYERED.into(),
            "<< /Type /Pages /Kids [4 0 R] /Count 1 >>".into(),
            LAYER.into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 5 0 R /Annots [\
             << /Type /Annot /Subtype /Stamp /F 4 /Rect [9 9 50 50] /AP << /N 6 0 R \
             /D << /On 7 0 R >> >> >>] /Resources << \
             /ExtGState << /G1 << /SMask << /S /Alpha /G 8 0 R >> >> >> \
             /Font << /F1 << /Type /Font /Subtype /Type3 /FontBBox [0 0 9 9] \
             /FontMatrix [0.1 0 0 0.1 0 0] /FirstChar 65 /LastChar 65 /Widths [9] \
             /Encoding << /Differences [65 /a] >> /CharProcs << /a 9 0 R >> \
             /Resources << /Pattern << /P1 10 0 R >> >> >> >> >> >>"
                .into(),
            content("/G1 gs BT /F1 9 Tf (A) Tj ET"),
            bomb(),
            bomb(),
            bomb(),
            bomb(),
            bomb(),
        ]);
        let found = read_as_drawings(&doc);
        assert!((5..=10).all(|id| found.contains(&id)), "{found:?}");
        let paper = on_paper(&doc).unwrap();
        all_can_be_read(&paper);
        assert!(!paper.is_clear(0));
    }
}
