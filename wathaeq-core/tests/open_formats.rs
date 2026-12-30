// SPDX-License-Identifier: MPL-2.0
#![cfg(feature = "write-text")]
use std::io::{Cursor, Read, Write};
use wathaeq_core::{
    cbz, create, encode_png, encode_webp_lossless, epub, markdown, marks::exchange, Document,
    EditSession, Limits, MarkKind, PageSize,
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

fn package(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for &(name, data) in parts {
        let compression = if name == "mimetype" {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        zip.start_file(
            name,
            SimpleFileOptions::default().compression_method(compression),
        )
        .unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}
fn book(version: u8, chapter: &str) -> Vec<u8> {
    let (nav, toc) = if version == 3 {
        (
            r#"<item id="n" href="nav" properties="nav" media-type="application/xhtml+xml"/>"#,
            r#"<html xmlns:epub="http://www.idpf.org/2007/ops"><body><nav epub:type="toc"><ol><li><a href="text/one.xhtml#start">First stop</a></li><li><a href="two.xhtml">Last stop</a></li></ol></nav></body></html>"#,
        )
    } else {
        (
            r#"<item id="n" href="nav" media-type="application/x-dtbncx+xml"/>"#,
            r#"<ncx><navMap><navPoint><navLabel><text>First stop</text></navLabel><content src="text/one.xhtml#start"/></navPoint><navPoint><navLabel><text>Last stop</text></navLabel><content src="two.xhtml"/></navPoint></navMap></ncx>"#,
        )
    };
    let opf = format!(
        r#"<package version="{version}.0" xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata><dc:title>Book &amp; Co</dc:title><dc:creator>Writer</dc:creator><dc:language>ar</dc:language></metadata>
 <manifest>{nav}<item id="b" href="two.xhtml" media-type="application/xhtml+xml"/><item id="a" href="text/one.xhtml" media-type="application/xhtml+xml"/><item id="pic" href="red%20square.png" media-type="image/png"/></manifest>
 <spine toc="n" page-progression-direction="rtl"><itemref idref="a"/><itemref idref="b"/></spine></package>"#
    );
    package(&[
 ("mimetype", b"application/epub+zip"),
 ("META-INF/container.xml",br#"<container><rootfiles><rootfile full-path="OPS/book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#),
 ("OPS/book.opf",opf.as_bytes()),("OPS/nav",toc.as_bytes()),
 ("OPS/text/one.xhtml",chapter.as_bytes()),
 ("OPS/two.xhtml",b"<html><body><p>Second chapter</p></body></html>"),
 ("OPS/red square.png",&encode_png(4,4,&[255;64]).unwrap())])
}

#[test]
fn spine_order_images_metadata_ncx_and_nav_become_searchable_pages() {
    let limits = Limits::attachment();
    for version in [2, 3] {
        let source = book(
            version,
            r#"<!DOCTYPE html><html><body dir="rtl"><h1 id="start">مرحبا</h1><p>First <strong>bold</strong> <em>italic</em></p><blockquote>quoted</blockquote><ul><li>fruit</li></ul><table><tr><td>cell</td></tr></table><pre>code</pre><img src="../red%20square.png"/><img src="https://example.invalid/x.png"/><script>ignoreMe</script></body></html>"#,
        );
        let pdf = epub::open_to_pdf(&source, limits).unwrap();
        let doc = Document::open(pdf, limits).unwrap();
        assert_eq!(doc.metadata().title.as_deref(), Some("Book & Co"));
        assert_eq!(doc.metadata().author.as_deref(), Some("Writer"));
        assert_eq!(doc.page_count(), 2);
        assert_eq!(
            doc.outline()
                .iter()
                .map(|b| (b.title.as_str(), b.page))
                .collect::<Vec<_>>(),
            [("First stop", Some(0)), ("Last stop", Some(1))]
        );
        for word in ["مرحبا", "bold", "italic", "quoted", "fruit", "cell", "code"] {
            assert!(!doc.search(word).is_empty(), "{word}");
        }
        assert!(doc.search("ignoreMe").is_empty());
        assert!(doc.page_text(1).unwrap().text.contains("Second"));
        assert_eq!(
            wathaeq_core::extract_embedded_images(&doc, None)
                .unwrap()
                .len(),
            1
        );
    }
}
#[test]
fn markdown_paginates_and_round_trips_through_a_stored_first_mimetype() {
    let md=format!("# Road & River\n\nمرحبا بالعالم\n\n- Apples\n\n| A | B |\n|---|---|\n| Tea | Cup |\n\n~~~\ncode\n~~~\n\n{}## End\n\nTail", "A long paragraph.\n\n".repeat(90));
    let limits = Limits::attachment();
    let pdf = markdown::open_to_pdf(md.as_bytes(), limits).unwrap();
    let doc = Document::open(pdf, limits).unwrap();
    assert!(doc.page_count() > 1);
    assert_eq!(doc.outline()[0].title, "Road & River");
    assert!(doc.outline()[1].page.unwrap() > 0);
    for word in ["Apples", "Tea", "code", "مرحبا"] {
        assert!(!doc.search(word).is_empty(), "{word}");
    }
    let bytes = epub::export_epub(&doc).unwrap();
    assert_eq!(&bytes[28..30], &[0, 0]);
    let mut zip = ZipArchive::new(Cursor::new(&bytes)).unwrap();
    let mut mime = String::new();
    {
        let mut first = zip.by_index(0).unwrap();
        assert_eq!(first.name_raw(), b"mimetype");
        assert_eq!(first.compression(), CompressionMethod::Stored);
        first.read_to_string(&mut mime).unwrap();
    }
    assert_eq!(mime, "application/epub+zip");
    let mut rtl = false;
    for i in 1..zip.len() {
        let mut file = zip.by_index(i).unwrap();
        if file.name_raw().ends_with(b".png") || file.name_raw().ends_with(b".jpg") {
            continue;
        }
        let mut xml = String::new();
        file.read_to_string(&mut xml).unwrap();
        let tree = roxmltree::Document::parse(&xml).unwrap();
        rtl |= tree
            .descendants()
            .any(|n| n.attribute("dir") == Some("rtl"));
    }
    assert!(rtl);
    let again = Document::open(epub::open_to_pdf(&bytes, limits).unwrap(), limits).unwrap();
    assert!(!again.search("Tail").is_empty());
    assert_eq!(again.outline()[0].title, "Road & River");
    assert!(markdown::open_to_pdf(
        md.as_bytes(),
        Limits {
            max_pages: 1,
            ..limits
        }
    )
    .is_err());
}

#[test]
fn comics_use_natural_page_order_and_refuse_unsafe_or_over_budget_entries() {
    let limits = Limits::attachment();
    let png = encode_png(10, 2, &[255; 80]).unwrap();
    let webp = encode_webp_lossless(2, 2, &[255; 16]).unwrap();
    let source = package(&[
        ("p10.png", &png),
        ("p2.WEBP", &webp),
        ("ComicInfo.xml", b"unused"),
    ]);
    let doc = Document::open(cbz::open_to_pdf(&source, limits).unwrap(), limits).unwrap();
    assert_eq!(
        doc.pages()
            .iter()
            .map(|p| p.width as usize)
            .collect::<Vec<_>>(),
        [2, 10]
    );
    for name in [
        "../x",
        "/absolute",
        "C:/drive",
        "folder\\bad",
        "a/../../outside",
    ] {
        assert!(cbz::open_to_pdf(&package(&[("p.png", &png), (name, b"x")]), limits).is_err());
    }
    assert!(cbz::open_to_pdf(
        &source,
        Limits {
            max_total_decompressed_bytes: png.len(),
            ..limits
        }
    )
    .is_err());
    assert!(cbz::open_to_pdf(
        &source,
        Limits {
            max_stream_bytes: 10,
            ..limits
        }
    )
    .is_err());
    assert!(epub::open_to_pdf(
        &book(
            3,
            r#"<!DOCTYPE html [<!ENTITY x "value">]><html><body>&x;</body></html>"#
        ),
        limits
    )
    .is_err());
}
#[test]
fn annotation_page_and_xfdf_share_geometry_deduplication_and_undo() {
    let limits = Limits::attachment();
    let blank = create::blank(2, PageSize::Letter, limits).unwrap();
    let mut source = EditSession::open(blank.clone(), limits).unwrap();
    let xfdf=br##"<xfdf><annots><text page="0" rect="11,20,31,40" title="Reader"><contents>one &amp; two</contents></text><highlight page="1" rect="10,10,80,50" coords="10,50,80,50,10,40,80,40,10,20,50,20,10,10,50,10" color="#ff8811"/></annots></xfdf>"##;
    assert_eq!(exchange::import(&mut source, xfdf).unwrap(), 2);
    let data = exchange::export_web(&source, &source.marks().0)
        .unwrap()
        .bytes;
    let text = std::str::from_utf8(&data).unwrap();
    for part in [
        "http://www.w3.org/ns/anno.jsonld",
        "AnnotationPage",
        "TextualBody",
        "commenting",
        "highlighting",
        "#page=2&xywh=",
    ] {
        assert!(text.contains(part));
    }
    let mut dest = EditSession::open(blank, limits).unwrap();
    assert_eq!(exchange::import(&mut dest, &data).unwrap(), 2);
    assert_eq!(exchange::import(&mut dest, xfdf).unwrap(), 0);
    let rows = dest.marks().0;
    assert_eq!(rows[0].text, "one & two");
    assert_eq!(rows[1].kind, MarkKind::Highlight);
    assert_eq!(rows[1].quads.len(), 2);
    assert_eq!(rows[1].color, Some([255, 136, 17]));
    assert!(dest.undo());
    assert!(dest.marks().0.is_empty());
    assert!(exchange::import(&mut dest, text.replace("#page=2", "#page=9").as_bytes()).is_err());
    assert!(dest.marks().0.is_empty());
    let standalone=br##"{"type":"Annotation","motivation":"commenting","body":{"type":"TextualBody","value":"hello"},"target":"urn:document#page=1&xywh=10,15,20,20"}"##;
    assert_eq!(exchange::import(&mut dest, standalone).unwrap(), 1);
    assert_eq!(dest.marks().0[0].quads[0][1], 777.);
}

#[test]
fn chapters_resolve_fragments_after_pagination_and_reject_escaping_references() {
    let limits = Limits::attachment();
    let chapter = format!(
        r#"<html><body>{}<h2 id="start">Start here</h2></body></html>"#,
        "<p>Another paragraph</p>".repeat(90)
    );
    let doc = Document::open(
        epub::open_to_pdf(&book(3, &chapter), limits).unwrap(),
        limits,
    )
    .unwrap();
    assert!(doc.reads_from_right());
    assert!(doc.outline()[0].page.unwrap() > 0);
    assert_eq!(doc.outline()[1].page, Some(doc.page_count() - 1));
    let escape = r#"<html><body><p>content</p><img src="%2e%2e/../../outside.png"/></body></html>"#;
    assert!(epub::open_to_pdf(&book(3, escape), limits).is_err());
}

#[test]
fn an_empty_pdf_page_survives_an_epub_round_trip() {
    let limits = Limits::attachment();
    let blank = create::blank(2, PageSize::Letter, limits).unwrap();
    let doc = Document::open(blank, limits).unwrap();
    let book = epub::export_epub(&doc).unwrap();
    let bytes = epub::open_to_pdf(&book, limits).unwrap();
    assert_eq!(Document::open(bytes, limits).unwrap().page_count(), 2);
}

#[test]
fn web_annotations_use_display_points_on_rotated_pages() {
    let limits = Limits::attachment();
    let blank = create::blank(1, PageSize::Letter, limits).unwrap();
    let mut edit = EditSession::open(blank, limits).unwrap();
    edit.rotate_pages(&[0], 90).unwrap();
    let json=br##"{"type":"Annotation","motivation":"highlighting","target":{"type":"SpecificResource","source":"urn:example:doc","selector":{"type":"FragmentSelector","value":"page=1&xywh=30,40,60,20"}}}"##;
    assert_eq!(exchange::import(&mut edit, json).unwrap(), 1);
    let doc = edit.live_document().unwrap();
    let rect = doc.quad_display(0, &edit.marks().0[0].quads[0]).unwrap();
    assert_eq!((rect.x, rect.y, rect.w, rect.h), (30., 40., 60., 20.));
    let data = exchange::export_web(&edit, &edit.marks().0).unwrap().bytes;
    let value: serde_json::Value = serde_json::from_slice(&data).unwrap();
    assert!(value["items"][0]["id"].is_string());
    assert_eq!(
        value["items"][0]["target"]["selector"]["value"],
        "#page=1&xywh=30,40,60,20"
    );
}

#[test]
fn xfdf_form_and_comment_readers_reject_excess_namespaces_before_editing() {
    use std::fmt::Write as _;
    use std::sync::Arc;
    use wathaeq_core::{forms, ARABIC_FONT};

    let limits = Limits::attachment();
    let blank = create::blank(1, PageSize::Letter, limits).unwrap();
    let mut edit = EditSession::open(blank, limits).unwrap();
    let font = Arc::<[u8]>::from(ARABIC_FONT);
    let mut attrs = String::new();
    for i in 0..65 {
        write!(attrs, " xmlns:p{i}='urn:example:{i}'").unwrap();
    }
    let xfdf = |attrs: &str| {
        format!(
        "<xfdf{attrs}><fields><field name='x'><value>yes</value></field></fields>\
         <annots><text page='0' rect='10,10,30,30'><contents>Note</contents></text></annots></xfdf>"
    )
    };
    let oversized = xfdf(&attrs);
    assert!(forms::exchange::import(&mut edit, oversized.as_bytes(), &font).is_err());
    assert!(exchange::import(&mut edit, oversized.as_bytes()).is_err());
    assert!(edit.marks().0.is_empty());

    let normal = xfdf("");
    forms::exchange::import(&mut edit, normal.as_bytes(), &font).unwrap();
    assert_eq!(exchange::import(&mut edit, normal.as_bytes()).unwrap(), 1);
}
