// SPDX-License-Identifier: MPL-2.0
//! Adversarial security, DoS-resistance, named-destination, Arabic BiDi extraction,
//! and redaction tests for `wathaeq-core`.

use pdf_writer::{Content, Finish, Name, Pdf, Rect as WriterRect, Ref, Str};
use std::sync::atomic::AtomicBool;
use wathaeq_core::{decode_pdf_string, find_matches, BlockedActionKind, Document, Limits};

#[test]
fn cyclic_and_diamond_kids_in_name_tree_and_acroform_terminate_fast() {
    let mut pdf = Pdf::new();
    let catalog = Ref::new(1);
    let pages = Ref::new(2);
    let page = Ref::new(3);
    let content = Ref::new(4);
    let names = Ref::new(5);
    let ef_root = Ref::new(6);
    let acro = Ref::new(7);
    let field_loop = Ref::new(8);

    {
        let mut cat = pdf.catalog(catalog);
        cat.pages(pages);
        cat.pair(Name(b"Names"), names);
        cat.pair(Name(b"AcroForm"), acro);
    }
    pdf.pages(pages).kids([page]).count(1);
    {
        let mut p = pdf.page(page);
        p.media_box(WriterRect::new(0.0, 0.0, 612.0, 792.0));
        p.parent(pages);
        p.contents(content);
    }
    pdf.stream(content, b"");

    {
        let mut n = pdf.indirect(names).dict();
        n.pair(Name(b"EmbeddedFiles"), ef_root);
    }
    {
        // Self-referencing binary fanout: would take 2^64 calls without visited tracking!
        let mut ef = pdf.indirect(ef_root).dict();
        ef.insert(Name(b"Kids")).array().items([ef_root, ef_root]);
    }
    {
        let mut a = pdf.indirect(acro).dict();
        a.insert(Name(b"Fields")).array().items([field_loop, field_loop]);
    }
    {
        let mut f = pdf.indirect(field_loop).dict();
        f.insert(Name(b"Kids")).array().items([field_loop, field_loop]);
    }

    let doc = Document::open(pdf.finish(), Limits::attachment())
        .expect("self-referencing /Kids trees must terminate immediately");
    assert_eq!(doc.page_count(), 1);
    assert!(doc.embedded_files().is_empty());
}

#[test]
fn named_destinations_and_out_of_bounds_outline_destinations_are_validated() {
    let mut pdf = Pdf::new();
    let catalog = Ref::new(1);
    let pages = Ref::new(2);
    let p0 = Ref::new(3);
    let p1 = Ref::new(4);
    let c0 = Ref::new(5);
    let c1 = Ref::new(6);
    let names = Ref::new(7);
    let dests = Ref::new(8);
    let outlines = Ref::new(9);
    let ol1 = Ref::new(10);
    let ol2 = Ref::new(11);

    {
        let mut cat = pdf.catalog(catalog);
        cat.pages(pages);
        cat.outlines(outlines);
        cat.pair(Name(b"Names"), names);
    }
    pdf.pages(pages).kids([p0, p1]).count(2);
    for (p, c) in [(p0, c0), (p1, c1)] {
        let mut page = pdf.page(p);
        page.media_box(WriterRect::new(0.0, 0.0, 612.0, 792.0));
        page.parent(pages);
        page.contents(c);
        page.finish();
        pdf.stream(c, b"");
    }

    {
        let mut n = pdf.indirect(names).dict();
        n.pair(Name(b"Dests"), dests);
    }
    {
        let mut d = pdf.indirect(dests).dict();
        let mut arr = d.insert(Name(b"Names")).array();
        arr.item(Str(b"sec.two"));
        arr.push().array().item(p1).item(Name(b"Fit"));
    }
    {
        let mut o = pdf.indirect(outlines).dict();
        o.pair(Name(b"First"), ol1);
        o.pair(Name(b"Last"), ol2);
    }
    {
        let mut item = pdf.indirect(ol1).dict();
        item.pair(Name(b"Title"), Str(b"Named Dest Section 2"));
        item.pair(Name(b"Dest"), Str(b"sec.two"));
        item.pair(Name(b"Next"), ol2);
    }
    {
        // Numeric destination out of bounds (page 999) must resolve to None.
        let mut item = pdf.indirect(ol2).dict();
        item.pair(Name(b"Title"), Str(b"Invalid Page"));
        item.insert(Name(b"Dest")).array().item(999i32).item(Name(b"Fit"));
    }

    let doc = Document::open(pdf.finish(), Limits::attachment()).expect("opens cleanly");
    assert_eq!(doc.outline().len(), 2);
    assert_eq!(doc.outline()[0].page, Some(1));
    assert_eq!(doc.outline()[1].page, None);
}

#[test]
fn unicode_casefold_expansion_does_not_duplicate_matches_and_nfc_matches() {
    // Searching for "s" in German "Straße" (`ß` -> `ss`) must emit at most ONE hit for `ß`.
    let hits = find_matches(0, "Straße", "s");
    assert_eq!(hits.len(), 2, "expected S and ß (not duplicate hits on ß): {hits:?}");
    assert_eq!(&"Straße"[hits[0].start..hits[0].end], "S");
    assert_eq!(&"Straße"[hits[1].start..hits[1].end], "ß");

    // Precomposed vs decomposed Latin (`é` vs `e\u{0301}`).
    let decomposed = "Cafe\u{0301} report";
    let cafe_hits = find_matches(0, decomposed, "café");
    assert_eq!(cafe_hits.len(), 1);
    assert_eq!(&decomposed[cafe_hits[0].start..cafe_hits[0].end], "Cafe\u{0301}");
}

#[test]
fn actual_text_arabic_multi_run_and_visual_order_extraction_produce_logical_text() {
    let mut pdf = Pdf::new();
    let catalog = Ref::new(1);
    let pages = Ref::new(2);
    let page = Ref::new(3);
    let content = Ref::new(4);
    let font = Ref::new(5);

    pdf.catalog(catalog).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    pdf.type1_font(font).base_font(Name(b"Helvetica"));
    {
        let mut p = pdf.page(page);
        p.media_box(WriterRect::new(0.0, 0.0, 612.0, 792.0));
        p.parent(pages);
        p.contents(content);
        p.resources().fonts().pair(Name(b"F1"), font);
    }

    // Emit two separate runs inside one /Span << /ActualText (تقرير) >> marked-content frame
    // plus an LTR run "2026" to its left (visual RTL line order: "2026" on left, "تقرير" on right).
    let mut ar_utf16 = vec![0xFEu8, 0xFFu8];
    for u in "تقرير".encode_utf16() {
        ar_utf16.extend_from_slice(&u.to_be_bytes());
    }

    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 14.0);
    // Left side: "2026" at x=120
    c.next_line(120.0, 700.0);
    c.show(Str(b"2026"));
    // Right side: two runs inside one ActualText frame at x=200..260
    let mut props = c.begin_marked_content_with_properties(Name(b"Span"));
    props.properties().pair(Name(b"ActualText"), Str(&ar_utf16));
    props.finish();
    c.next_line(80.0, 0.0);
    c.show(Str(b"aa"));
    c.next_line(30.0, 0.0);
    c.show(Str(b"bb"));
    c.end_marked_content();
    c.end_text();
    pdf.stream(content, &c.finish());

    let doc = Document::open(pdf.finish(), Limits::attachment()).expect("opens cleanly");
    let pt = doc.page_text(0).expect("extracts text");
    // Logical reading order of RTL line ("تقرير" on right, "2026" on left) is "تقرير 2026".
    assert!(
        pt.text.contains("تقرير") && pt.text.contains("2026"),
        "got {:?}",
        pt.text
    );
    let ar_pos = pt.text.find("تقرير").unwrap();
    let num_pos = pt.text.find("2026").unwrap();
    assert!(
        ar_pos < num_pos,
        "expected logical RTL order 'تقرير ... 2026', got {:?}",
        pt.text
    );

    // Multi-run ActualText highlight rectangle must cover both runs (width > 30pt).
    let rects = pt.selection_rects(ar_pos..ar_pos + "تقرير".len());
    assert_eq!(rects.len(), 1);
    assert!(
        rects[0].w > 30.0,
        "ActualText rect should span both inner runs, got {:?}",
        rects[0]
    );

    // Privacy check: Debug output of PageText and Metadata must NEVER contain extracted document text.
    let dbg = format!("{pt:?} {:?}", doc.metadata());
    assert!(!dbg.contains("تقرير"));
    assert!(!dbg.contains("2026"));

    // Cooperative cancellation check.
    let cancelled = AtomicBool::new(true);
    let mut pdf2 = Pdf::new();
    pdf2.catalog(Ref::new(1)).pages(Ref::new(2));
    pdf2.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    {
        let mut p = pdf2.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 200.0, 200.0));
        p.parent(Ref::new(2));
    }
    let doc2 = Document::open(pdf2.finish(), Limits::attachment()).unwrap();
    assert!(doc2.page_text_cancellable(0, &cancelled).is_err());
}

#[test]
fn signatures_deduplicate_by_object_id_and_mark_unverified_and_pdfdoc_encoding_maps_euro() {
    // PDFDocEncoding 0xA0 is Euro (€), 0x84 is Em-dash (—).
    assert_eq!(decode_pdf_string(&[0xA0, 0x84]), "€—");

    let mut pdf = Pdf::new();
    let catalog = Ref::new(1);
    let pages = Ref::new(2);
    let page = Ref::new(3);
    let content = Ref::new(4);
    let acro = Ref::new(5);
    let f1 = Ref::new(6);
    let f2 = Ref::new(7);
    let s1 = Ref::new(8);
    let s2 = Ref::new(9);

    {
        let mut cat = pdf.catalog(catalog);
        cat.pages(pages);
        cat.pair(Name(b"AcroForm"), acro);
    }
    pdf.pages(pages).kids([page]).count(1);
    {
        let mut p = pdf.page(page);
        p.media_box(WriterRect::new(0.0, 0.0, 400.0, 400.0));
        p.parent(pages);
        p.contents(content);
    }
    pdf.stream(content, b"");

    {
        let mut a = pdf.indirect(acro).dict();
        a.insert(Name(b"Fields")).array().items([f1, f2]);
    }
    for (field_ref, sig_ref, name) in [(f1, s1, b"Sig1"), (f2, s2, b"Sig2")] {
        let mut f = pdf.indirect(field_ref).dict();
        f.pair(Name(b"FT"), Name(b"Sig"));
        f.pair(Name(b"T"), Str(name));
        f.pair(Name(b"V"), sig_ref);
    }
    // Two DISTINCT signature dicts with identical /Contents length and no /M timestamp:
    // must BOTH be preserved (not wrongly merged).
    for sig_ref in [s1, s2] {
        let mut s = pdf.indirect(sig_ref).dict();
        s.pair(Name(b"Type"), Name(b"Sig"));
        s.pair(Name(b"Name"), Str(b"Signer"));
        s.pair(Name(b"Contents"), Str(b"0000"));
        s.insert(Name(b"ByteRange")).array().items([0i32, 10, 20, 10]);
    }

    let doc = Document::open(pdf.finish(), Limits::attachment()).unwrap();
    let sigs = &doc.security_report().signatures;
    assert_eq!(sigs.len(), 2, "distinct signature objects must not collapse");
    assert!(sigs.iter().all(|s| !s.verified), "Phase 1 signatures must never claim verified");

    // Verify ResetForm and OPI classification.
    let mut pdf3 = Pdf::new();
    pdf3.catalog(Ref::new(1))
        .pages(Ref::new(2))
        .pair(Name(b"OpenAction"), Ref::new(5));
    pdf3.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    {
        let mut p = pdf3.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 200.0, 200.0));
        p.parent(Ref::new(2));
        p.contents(Ref::new(4));
    }
    pdf3.stream(Ref::new(4), b"");
    {
        let mut act = pdf3.indirect(Ref::new(5)).dict();
        act.pair(Name(b"S"), Name(b"ResetForm"));
    }
    let doc3 = Document::open(pdf3.finish(), Limits::attachment()).unwrap();
    assert!(doc3
        .security_report()
        .blocked_actions
        .contains(&BlockedActionKind::ResetForm));
}

#[test]
fn hundred_uncompressed_outline_items_with_prev_links_open_cleanly() {
    let mut pdf = Pdf::new();
    let catalog = Ref::new(1);
    let pages = Ref::new(2);
    let page = Ref::new(3);
    let content = Ref::new(4);
    let outlines = Ref::new(5);

    pdf.catalog(catalog).pages(pages).outlines(outlines);
    pdf.pages(pages).kids([page]).count(1);
    {
        let mut p = pdf.page(page);
        p.media_box(WriterRect::new(0.0, 0.0, 612.0, 792.0));
        p.parent(pages);
        p.contents(content);
    }
    pdf.stream(content, b"");

    let count = 100i32;
    let first_id = Ref::new(10);
    let last_id = Ref::new(10 + count - 1);
    {
        let mut o = pdf.indirect(outlines).dict();
        o.pair(Name(b"First"), first_id);
        o.pair(Name(b"Last"), last_id);
    }
    for i in 0..count {
        let id = Ref::new(10 + i);
        let mut item = pdf.indirect(id).dict();
        item.pair(Name(b"Title"), Str(format!("Heading {i}").as_bytes()));
        item.pair(Name(b"Parent"), outlines);
        if i > 0 {
            item.pair(Name(b"Prev"), Ref::new(10 + i - 1));
        }
        if i + 1 < count {
            item.pair(Name(b"Next"), Ref::new(10 + i + 1));
        }
        item.insert(Name(b"Dest")).array().item(page).item(Name(b"Fit"));
    }

    let doc = Document::open(pdf.finish(), Limits::attachment())
        .expect("100 uncompressed outline /Prev keys must NOT trigger xref /Prev rejection");
    assert_eq!(doc.outline().len(), 100);
}

#[test]
fn truncated_text_preserves_prefix_rotated_page_extracts_line_and_search_s_eszett_works() {
    // 1. Search edge case: "sßss" -> "sssss"; match 0 is "sß" (0..3), overlapping match at norm 2..4
    //    is rejected without skipping past the valid trailing "ss" (3..5).
    let hits = find_matches(0, "sßss", "ss");
    assert_eq!(hits.len(), 2, "expected sß and trailing ss: {hits:?}");
    assert_eq!(&"sßss"[hits[0].start..hits[0].end], "sß");
    assert_eq!(&"sßss"[hits[1].start..hits[1].end], "ss");

    // 2. PDFDocEncoding 0x18 maps to BREVE (\u{02D8}), not ASCII control 0x18.
    assert_eq!(decode_pdf_string(&[0x18]), "\u{02D8}");

    // 3. Truncated extraction must preserve collected prefix rather than dropping all text.
    let mut pdf = Pdf::new();
    pdf.catalog(Ref::new(1)).pages(Ref::new(2));
    pdf.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    pdf.type1_font(Ref::new(5)).base_font(Name(b"Helvetica"));
    {
        let mut p = pdf.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 612.0, 792.0));
        p.parent(Ref::new(2));
        p.contents(Ref::new(4));
        p.resources().fonts().pair(Name(b"F1"), Ref::new(5));
    }
    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 14.0);
    c.next_line(72.0, 720.0);
    c.show(Str(b"ABCDEFGHIJKLMNO"));
    c.end_text();
    pdf.stream(Ref::new(4), &c.finish());

    let mut tiny_glyphs = Limits::attachment();
    tiny_glyphs.max_page_glyphs = 5;
    let doc = Document::open(pdf.finish(), tiny_glyphs).unwrap();
    let pt = doc.page_text(0).unwrap();
    assert!(pt.truncated, "should mark truncated");
    assert_eq!(pt.text, "ABCDE", "must preserve collected prefix on truncation");

    // 4. Built-in /Rotate 90 page must extract horizontal text cleanly on one line.
    let mut rpdf = Pdf::new();
    rpdf.catalog(Ref::new(1)).pages(Ref::new(2));
    rpdf.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    rpdf.type1_font(Ref::new(5)).base_font(Name(b"Helvetica"));
    {
        let mut p = rpdf.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 612.0, 792.0));
        p.rotate(90);
        p.parent(Ref::new(2));
        p.contents(Ref::new(4));
        p.resources().fonts().pair(Name(b"F1"), Ref::new(5));
    }
    let mut rc = Content::new();
    rc.begin_text();
    rc.set_font(Name(b"F1"), 14.0);
    rc.next_line(72.0, 720.0);
    rc.show(Str(b"Rotated Landscape Title"));
    rc.end_text();
    rpdf.stream(Ref::new(4), &rc.finish());

    let rdoc = Document::open(rpdf.finish(), Limits::attachment()).unwrap();
    let rpt = rdoc.page_text(0).unwrap();
    assert!(
        rpt.text.contains("Rotated") && rpt.text.contains("Landscape"),
        "expected intact rotated line, got {:?}",
        rpt.text
    );
    assert!(!rpt.text.contains('\n'), "single rotated line must not split per glyph: {:?}", rpt.text);
    assert_eq!(rdoc.search("landscape").len(), 1);

    // 5. Oversized page dimensions must be rejected cleanly rather than silently cropped.
    let mut big = Pdf::new();
    big.catalog(Ref::new(1)).pages(Ref::new(2));
    big.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    {
        let mut p = big.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 20_000.0, 792.0));
        p.parent(Ref::new(2));
    }
    assert!(Document::open(big.finish(), Limits::attachment()).is_err());
}
