// SPDX-License-Identifier: MPL-2.0
//! Reopen the saved bytes so the tests include object renumbering, content
//! stream decoding, outline remapping and annotation hit testing.
use hayro_syntax::object::{Array, Dict, Name as PdfName, Object, Stream, String as PdfString};
use pdf_writer::{Name, Pdf, Rect, Ref};
use wathaeq_core::{create, EditSession, Limits, PageSize};

fn text_pdf() -> Vec<u8> {
    let mut pdf = Pdf::new();
    let id = Ref::new;
    pdf.catalog(id(1)).pages(id(2));
    pdf.pages(id(2)).kids([id(3)]).count(1);
    pdf.type1_font(id(4)).base_font(Name(b"Helvetica"));
    pdf.type1_font(id(5)).base_font(Name(b"Helvetica-Bold"));
    pdf.page(id(3))
        .parent(id(2))
        .media_box(Rect::new(0., 0., 612., 792.))
        .contents(id(6))
        .resources()
        .fonts()
        .pair(Name(b"F"), id(4))
        .pair(Name(b"B"), id(5));
    pdf.stream(id(6),b"BT /F 24 Tf 48 710 Td (Chapter) Tj /B 12 Tf 0 -50 Td (Section) Tj /F 12 Tf 0 -40 Td (Body) Tj ET");
    pdf.finish()
}

fn assert_xmp(edit: &EditSession, title: &str, expected_part: Option<&str>) {
    let xref = edit.base_document().raw_pdf().xref();
    let catalog = xref.get::<Dict<'_>>(xref.root_id()).unwrap();
    let metadata = catalog.get::<Stream<'_>>(b"Metadata").unwrap();
    let bytes = metadata.decoded().unwrap();
    let xml = roxmltree::Document::parse(std::str::from_utf8(&bytes).unwrap()).unwrap();
    let mut parts = xml
        .descendants()
        .filter(|n| n.has_tag_name(("http://www.aiim.org/pdfua/ns/id/", "part")));
    assert_eq!(parts.next().map(|n| n.text().unwrap()), expected_part);
    assert!(parts.next().is_none());
    let dc_title = xml
        .descendants()
        .find(|n| n.has_tag_name(("http://purl.org/dc/elements/1.1/", "title")))
        .unwrap();
    assert!(dc_title
        .descendants()
        .any(|n| n.is_text() && n.text() == Some(title)));
}

#[test]
fn size_and_weight_then_tagged_order_override_size() {
    let limits = Limits::attachment();
    let mut edit = EditSession::open(text_pdf(), limits).unwrap();
    assert_eq!(edit.bookmarks_from_headings().unwrap(), 2);
    let view = edit.live_document().unwrap();
    assert_eq!(view.outline()[0].title, "Chapter");
    assert_eq!(view.outline()[1].title, "Section");
    assert_eq!(view.outline()[1].depth, 1);
    assert!(edit.undo());
    assert!(edit.live_document().unwrap().outline().is_empty());
    let mut review = edit.accessibility().unwrap();
    assert_eq!(review.items().len(), 3);
    review.edit(0, "P", "").unwrap();
    review.edit(1, "H1", "").unwrap();
    review.edit(2, "H2", "").unwrap();
    assert!(review.edit(2, "H7", "").is_err());
    let bytes = review.repair("Guide", "en-GB", true).unwrap();
    let mut tagged = EditSession::open(bytes, limits).unwrap();
    // The two Helvetica fonts in this input are not embedded.
    assert_xmp(&tagged, "Guide", None);
    assert_eq!(tagged.bookmarks_from_headings().unwrap(), 2);
    let view = tagged.live_document().unwrap();
    assert_eq!(view.outline()[0].title, "Section");
    assert_eq!(view.outline()[1].title, "Body");
    assert_eq!(view.outline()[1].depth, 1);
}

#[test]
#[cfg(feature = "write-text")]
fn contents_follow_destinations_after_reopen_in_both_save_modes() {
    use wathaeq_core::{Document, LinkTarget, SaveMode};
    let limits = Limits::attachment();
    let mut edit =
        EditSession::open(create::blank(2, PageSize::A4, limits).unwrap(), limits).unwrap();
    assert!(edit.contents_copy(false).is_err());
    for i in 0..30 {
        edit.add_bookmark(None, &format!("Topic {i}"), i % 2, None)
            .unwrap();
    }
    let bytes = edit.contents_copy(false).unwrap();
    assert_eq!(edit.page_count(), 2);
    let doc = Document::open(bytes.clone(), limits).unwrap();
    assert_eq!(doc.page_count(), 4);
    assert_eq!(doc.page_links(0).unwrap().len(), 29);
    assert_eq!(
        doc.page_links(1).unwrap()[0].target,
        LinkTarget::InternalPage(3)
    );
    assert_eq!(doc.outline()[0].page, Some(2));
    let code = |doc: &Document| {
        String::from_utf8(doc.raw_pdf().pages()[1].page_stream().unwrap().to_vec()).unwrap()
    };
    // The number font has one code for each digit, starting with 1 for zero.
    assert!(code(&doc).contains("<0005> Tj"));
    for mode in [SaveMode::Compact, SaveMode::Incremental] {
        let mut copy = EditSession::open(bytes.clone(), limits).unwrap();
        copy.reorder_pages(&[0, 1, 3, 2]).unwrap();
        let moved = Document::open(copy.save_bytes(mode).unwrap(), limits).unwrap();
        assert_eq!(
            moved.page_links(1).unwrap()[0].target,
            LinkTarget::InternalPage(2)
        );
        assert_eq!(moved.outline()[29].page, Some(2));
        assert!(code(&moved).contains("<0004> Tj"));
        assert!(!code(&moved).contains("<0005> Tj"));
    }
}

#[test]
#[cfg(feature = "write-text")]
fn arabic_titles_put_page_numbers_on_the_left() {
    use wathaeq_core::Document;
    let limits = Limits::attachment();
    let mut edit =
        EditSession::open(create::blank(1, PageSize::A4, limits).unwrap(), limits).unwrap();
    edit.add_bookmark(None, "الفصل الأول", 0, None).unwrap();
    let doc = Document::open(edit.contents_copy(false).unwrap(), limits).unwrap();
    let code = std::str::from_utf8(doc.raw_pdf().pages()[0].page_stream().unwrap()).unwrap();
    assert!(code.contains("44 738 Tm <0003> Tj"));
    assert_eq!(doc.outline()[0].title, "الفصل الأول");
    assert_eq!(doc.page_links(0).unwrap().len(), 1);
}

#[test]
fn repaired_picture_has_alt_parent_tree_title_and_language() {
    let limits = Limits::attachment();
    let image = wathaeq_core::encode_png(2, 1, &[0, 0, 255, 255, 255, 0, 0, 255]).unwrap();
    let source = create::pictures([Ok(image)], Some((PageSize::A4, 32.)), limits).unwrap();
    let edit = EditSession::open(source, limits).unwrap();
    let mut check = edit.accessibility().unwrap();
    assert!(check.proposed);
    assert_eq!(check.items()[0].role, "Figure");
    assert!(check.findings.iter().all(|f| !f.message(false).is_empty()
        && f.message(true).contains(|c: char| matches!(c, 'ء'..='ي'))));
    assert!(check.findings.iter().any(|f| f.item == Some(1)));
    assert!(check.repair("صورة", "ar", true).is_err());
    let description = "مربع أزرق بجوار مربع أحمر";
    check.edit(0, "Figure", description).unwrap();
    assert!(check.repair("صورة", "ar", false).is_err());
    assert!(check.repair("صورة", "?", true).is_err());
    let bytes = check.repair("صورة", "ar", true).unwrap();
    if let Some(path) = std::env::var_os("WATHAEQ_UA_FIXTURE") {
        std::fs::write(path, &bytes).unwrap();
    }
    let reopened = EditSession::open(bytes, limits).unwrap();
    assert_xmp(&reopened, "صورة", Some("1"));

    // A PDF/UA identifier is independent of the PDF/A profile in the same XMP packet.
    #[cfg(not(target_arch = "wasm32"))]
    {
        use wathaeq_core::archive::{self, Check};
        let stop = std::sync::atomic::AtomicBool::default();
        assert!(matches!(
            archive::check(reopened.base_document(), &stop),
            Check::Violations(rules) if rules.iter().any(|rule| rule.contains("pdfaid"))
        ));
    }

    // Resolve the Figure through the document tree and back through the page's MCID.
    let pdf = reopened.base_document().raw_pdf();
    let page = pdf.pages()[0].raw();
    let key = page.get::<i32>(b"StructParents").unwrap();
    let xref = pdf.xref();
    let catalog = xref.get::<Dict<'_>>(xref.root_id()).unwrap();
    let prefs = catalog.get::<Dict<'_>>(b"ViewerPreferences").unwrap();
    assert_eq!(prefs.get::<bool>(b"DisplayDocTitle"), Some(true));
    let info = catalog.get::<Dict<'_>>(b"MarkInfo").unwrap();
    assert_eq!(info.get::<bool>(b"Marked"), Some(true));
    let root = catalog.get::<Dict<'_>>(b"StructTreeRoot").unwrap();
    let document = root.get::<Dict<'_>>(b"K").unwrap();
    assert_eq!(
        document.get::<PdfName<'_>>(b"S").unwrap().as_str(),
        "Document"
    );
    let children = document.get::<Array<'_>>(b"K").unwrap();
    let figure = children.iter::<Dict<'_>>().next().unwrap();
    assert_eq!(figure.get::<PdfName<'_>>(b"S").unwrap().as_str(), "Figure");
    let alt = figure.get::<PdfString<'_>>(b"Alt").unwrap();
    assert_eq!(wathaeq_core::decode_pdf_string(alt.as_bytes()), description);
    let mcid = figure.get::<usize>(b"K").unwrap();
    let tree = root.get::<Dict<'_>>(b"ParentTree").unwrap();
    let nums = tree.get::<Array<'_>>(b"Nums").unwrap();
    let mut entries = nums.iter::<Object<'_>>();
    assert_eq!(entries.next().unwrap().into_i32(), Some(key));
    let Some(Object::Array(parents)) = entries.next() else {
        panic!("Missing parent array for the picture page");
    };
    let owner = parents.iter::<Dict<'_>>().nth(mcid).unwrap();
    assert_eq!(owner.obj_id(), Some(figure.obj_id().unwrap()));

    // Re-scan the actual marked content to check the MCID and reading order.
    let mut second = reopened.accessibility().unwrap();
    assert!(
        second.findings.is_empty(),
        "{}",
        second
            .findings
            .iter()
            .map(|f| f.en)
            .collect::<Vec<_>>()
            .join(", ")
    );
    assert_eq!(second.title(), "صورة");
    assert_eq!(second.language, "ar");
    assert_eq!(second.items()[0].description, description);
    second.edit(0, "Figure", "Blue and red squares").unwrap();
    let next = second.repair("Two colours", "en", true).unwrap();
    let repaired = EditSession::open(next, limits).unwrap();
    assert_xmp(&repaired, "Two colours", Some("1"));
    let check = repaired.accessibility().unwrap();
    assert_eq!(check.items()[0].description, "Blue and red squares");
    assert!(!edit.is_dirty());
}

#[test]
fn long_document_needs_bookmarks() {
    let limits = Limits::attachment();
    let mut edit =
        EditSession::open(create::blank(21, PageSize::Letter, limits).unwrap(), limits).unwrap();
    let missing = |e: &EditSession| {
        e.accessibility()
            .unwrap()
            .findings
            .iter()
            .any(|f| f.en.contains("without bookmarks"))
    };
    assert!(missing(&edit));
    edit.add_bookmark(None, "Start", 0, None).unwrap();
    assert!(!missing(&edit));
}

#[cfg(not(target_arch = "wasm32"))]
mod batch {
    use super::*;
    use std::fs;
    use wathaeq_core::{batch::Workflow, Document};

    #[test]
    fn saved_steps_keep_originals_collisions_and_continue_after_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let a = dir.join("a.pdf");
        let bad = dir.join("b.pdf");
        let c = dir.join("c.PDF");
        let pdf = text_pdf();
        for path in [&a, &c] {
            fs::write(path, &pdf).unwrap()
        }
        fs::write(&bad, b"broken").unwrap();
        let flow = Workflow::parse("rotate 90\nflatten").unwrap();
        let saved = dir.join("steps.txt");
        flow.save_new(&saved).unwrap();
        assert!(flow.save_new(&a).is_err());
        let loaded = Workflow::parse(&Workflow::load(&saved).unwrap()).unwrap();
        let out = dir.join("copies");
        fs::create_dir(&out).unwrap();
        fs::hard_link(&a, out.join("a-copy.pdf")).unwrap();
        let empty = String::new();
        let results = loaded.run(&[dir.to_owned()], &out, &empty, false);
        assert_eq!(results.len(), 3);
        assert_eq!(results[1].input, bad);
        assert!(!results[1].result.as_ref().unwrap_err().is_empty());
        assert_eq!(
            results[0].result.as_ref().unwrap(),
            &out.join("a-copy-2.pdf")
        );
        for i in [0, 2] {
            let doc = Document::open(
                fs::read(results[i].result.as_ref().unwrap()).unwrap(),
                Limits::attachment(),
            )
            .unwrap();
            assert_eq!(doc.page_info(0).unwrap().rotation, 90);
        }
        assert_eq!(fs::read(&a).unwrap(), pdf);
        assert_eq!(fs::read(&c).unwrap(), pdf);
        assert_eq!(fs::read(&bad).unwrap(), b"broken");
        let exported =
            Workflow::parse("تصدير نص")
                .unwrap()
                .run(std::slice::from_ref(&a), dir, &empty, true);
        assert!(fs::read_to_string(exported[0].result.as_ref().unwrap())
            .unwrap()
            .contains("Chapter"));
        assert_eq!(fs::read(a).unwrap(), pdf);
    }

    #[test]
    fn workflow_rejects_secret_arguments_and_misplaced_final_steps() {
        for s in [
            "",
            "protect secret",
            "protect; number",
            "export text; rotate 90",
            "rotate 42",
            "run program",
        ] {
            assert!(Workflow::parse(s).is_err())
        }
        assert!(Workflow::parse("علامة سري؛ ترقيم؛ حماية")
            .unwrap()
            .needs_password());
    }

    #[test]
    #[cfg(feature = "write-text")]
    fn protection_uses_a_runtime_secret_and_independent_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.pdf");
        fs::write(&file, text_pdf()).unwrap();
        let flow =
            Workflow::parse("watermark Draft; header Proof; number; optimize; protect").unwrap();
        let secret = tmp
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let result = flow.run(&[file.clone(), file], tmp.path(), &secret, false);
        let first = fs::read(result[0].result.as_ref().unwrap()).unwrap();
        let second = fs::read(result[1].result.as_ref().unwrap()).unwrap();
        assert_ne!(first, second);
        assert!(Document::open(first.clone(), Limits::attachment()).is_err());
        assert!(Document::open_with_password(first, &secret, Limits::attachment()).is_ok());
    }
}
