// SPDX-License-Identifier: MPL-2.0
//! Unit and adversarial security tests for `wathaeq-core` using synthetic in-memory PDFs.

use pdf_writer::{Content, Finish, Name, Pdf, Rect as WriterRect, Ref, Str};
use wathaeq_core::{
    classify_link, decode_pdf_string, find_matches, BlockedActionKind, Document, Error, Limits,
    LinkClass, LinkTarget,
};

fn build_simple_pdf(pages: &[&str], title: Option<&str>) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let catalog_id = Ref::new(1);
    let pages_id = Ref::new(2);
    let font_id = Ref::new(3);
    let mut next_id = 4i32;

    let mut page_ids = Vec::new();
    let mut content_ids = Vec::new();
    for _ in pages {
        page_ids.push(Ref::new(next_id));
        next_id += 1;
        content_ids.push(Ref::new(next_id));
        next_id += 1;
    }

    pdf.catalog(catalog_id).pages(pages_id);
    pdf.pages(pages_id)
        .kids(page_ids.iter().copied())
        .count(page_ids.len() as i32);
    pdf.type1_font(font_id).base_font(Name(b"Helvetica"));

    for (idx, text) in pages.iter().enumerate() {
        let mut page = pdf.page(page_ids[idx]);
        page.media_box(WriterRect::new(0.0, 0.0, 612.0, 792.0));
        page.parent(pages_id);
        page.contents(content_ids[idx]);
        page.resources().fonts().pair(Name(b"F1"), font_id);
        page.finish();

        let mut content = Content::new();
        content.begin_text();
        content.set_font(Name(b"F1"), 14.0);
        content.next_line(72.0, 720.0);
        content.show(Str(text.as_bytes()));
        content.end_text();
        pdf.stream(content_ids[idx], &content.finish());
    }

    if let Some(t) = title {
        let info_id = Ref::new(next_id);
        pdf.document_info(info_id)
            .title(pdf_writer::TextStr(t))
            .author(pdf_writer::TextStr("Wathaeq Test"));
    }

    pdf.finish()
}

#[test]
fn open_simple_multipage_pdf_extracts_metadata_text_and_search() {
    let bytes = build_simple_pdf(
        &["Hello Wathaeq World", "Second page invoice 12345"],
        Some("Quarterly Report"),
    );
    let doc = Document::open(bytes, Limits::attachment()).expect("valid PDF should open");

    assert_eq!(doc.page_count(), 2);
    assert_eq!(doc.metadata().title.as_deref(), Some("Quarterly Report"));
    assert_eq!(doc.metadata().author.as_deref(), Some("Wathaeq Test"));
    assert!(!doc.security_report().has_neutralized_active_content());

    let p0 = doc.page_text(0).expect("page 0 text");
    assert!(p0.text.contains("Hello"), "got: {:?}", p0.text);
    assert!(p0.text.contains("Wathaeq"), "got: {:?}", p0.text);
    assert!(!p0.glyphs.is_empty());

    let matches = doc.search("invoice");
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].page, 1);

    let p1 = doc.page_text(1).expect("page 1 text");
    let rects = p1.selection_rects(matches[0].start..matches[0].end);
    assert!(!rects.is_empty());
    assert_eq!(p1.slice(matches[0].start..matches[0].end), "invoice");
}

#[test]
fn arabic_search_folds_tashkeel_tatweel_hamza_and_eastern_digits() {
    let haystack = "تَقريرُ الإِدَارَةِ المَـالِيَّة لسنة ٢٠٢٦ — أَحمد";
    let m1 = find_matches(0, haystack, "تقرير الادارة الماليه");
    assert_eq!(m1.len(), 1, "should fold tashkeel, tatweel, hamza, and taa-marbuta");
    let matched_slice = &haystack[m1[0].start..m1[0].end];
    assert!(matched_slice.contains("تَقريرُ"));

    let m2 = find_matches(0, haystack, "2026");
    assert_eq!(m2.len(), 1, "Western digits should match Eastern Arabic digits");
    assert_eq!(&haystack[m2[0].start..m2[0].end], "٢٠٢٦");

    let m3 = find_matches(0, haystack, "احمد");
    assert_eq!(m3.len(), 1);
}

#[test]
fn security_gate_rejects_oversized_input_and_truncates_excess_pages() {
    let bytes = build_simple_pdf(&["Page 1", "Page 2", "Page 3"], None);
    let mut tiny_limit = Limits::attachment();
    tiny_limit.max_input_bytes = 64;
    let err = Document::open(bytes.clone(), tiny_limit).expect_err("oversized PDF must fail");
    assert!(matches!(err, Error::InputTooLarge { .. }));

    let mut two_page_limit = Limits::attachment();
    two_page_limit.max_pages = 2;
    let doc = Document::open(bytes, two_page_limit).expect("truncates cleanly");
    assert_eq!(doc.page_count(), 2);
    assert!(doc.truncated());
    assert!(doc.security_report().truncated);
}

#[test]
fn security_scan_neutralizes_and_reports_javascript_xfa_and_launch() {
    let mut pdf = Pdf::new();
    let catalog_id = Ref::new(1);
    let pages_id = Ref::new(2);
    let page_id = Ref::new(3);
    let content_id = Ref::new(4);
    let js_action_id = Ref::new(5);
    let launch_annot_id = Ref::new(6);
    let uri_annot_id = Ref::new(7);
    let acro_id = Ref::new(8);

    {
        let mut cat = pdf.catalog(catalog_id);
        cat.pages(pages_id);
        cat.pair(Name(b"OpenAction"), js_action_id);
        cat.pair(Name(b"AcroForm"), acro_id);
    }

    pdf.pages(pages_id).kids([page_id]).count(1);
    {
        let mut p = pdf.page(page_id);
        p.media_box(WriterRect::new(0.0, 0.0, 612.0, 792.0));
        p.parent(pages_id);
        p.contents(content_id);
        p.annotations([launch_annot_id, uri_annot_id]);
    }
    pdf.stream(content_id, b"");

    {
        let mut js = pdf.indirect(js_action_id).dict();
        js.pair(Name(b"S"), Name(b"JavaScript"));
        js.pair(Name(b"JS"), Str(b"app.alert('pwned');"));
    }
    {
        let mut acro = pdf.indirect(acro_id).dict();
        acro.pair(Name(b"XFA"), Str(b"<xdp/>"));
    }
    {
        let mut annot = pdf.indirect(launch_annot_id).dict();
        annot.pair(Name(b"Subtype"), Name(b"Link"));
        annot.insert(Name(b"Rect")).array().items([10.0, 700.0, 100.0, 720.0]);
        let mut a = annot.insert(Name(b"A")).dict();
        a.pair(Name(b"S"), Name(b"Launch"));
        a.pair(Name(b"F"), Str(b"cmd.exe"));
    }
    {
        let mut annot = pdf.indirect(uri_annot_id).dict();
        annot.pair(Name(b"Subtype"), Name(b"Link"));
        annot.insert(Name(b"Rect")).array().items([10.0, 650.0, 150.0, 670.0]);
        let mut a = annot.insert(Name(b"A")).dict();
        a.pair(Name(b"S"), Name(b"URI"));
        a.pair(Name(b"URI"), Str(b"https://hamzalabs.dev/bareed"));
    }

    let doc = Document::open(pdf.finish(), Limits::attachment()).expect("opens safely");
    let report = doc.security_report();
    assert!(report.has_neutralized_active_content());
    assert!(report.javascript_count >= 1);
    assert!(report.has_xfa);
    assert!(report.blocked_actions.contains(&BlockedActionKind::JavaScript));
    assert!(report.blocked_actions.contains(&BlockedActionKind::Xfa));
    assert!(report.blocked_actions.contains(&BlockedActionKind::Launch));
    assert_eq!(report.external_links, 1);

    let links = doc.page_links(0).expect("page links");
    assert_eq!(links.len(), 2);
    assert!(links
        .iter()
        .any(|l| l.target == LinkTarget::Blocked(BlockedActionKind::Launch)));
    assert!(links.iter().any(|l| {
        l.target == LinkTarget::ExternalUri("https://hamzalabs.dev/bareed".to_string())
    }));
}

#[test]
fn classify_link_blocks_dangerous_schemes_and_flags_punycode() {
    assert!(matches!(
        classify_link("https://bareed.hamzalabs.dev"),
        LinkClass::Allowed {
            ref scheme,
            ref host,
            punycode_host: false,
            has_userinfo: false,
            is_ip_literal: false,
        } if scheme == "https" && host == "bareed.hamzalabs.dev"
    ));
    assert!(matches!(
        classify_link("https://xn--pple-43d.com/login"),
        LinkClass::Allowed {
            punycode_host: true,
            ..
        }
    ));
    assert!(matches!(
        classify_link("https://bank.com@evil.example/login"),
        LinkClass::Allowed {
            has_userinfo: true,
            ..
        }
    ));
    assert!(matches!(
        classify_link("http://192.168.1.10/admin"),
        LinkClass::Allowed {
            is_ip_literal: true,
            ..
        }
    ));
    assert!(matches!(
        classify_link("mailto:support@hamzalabs.dev"),
        LinkClass::Allowed { ref scheme, .. } if scheme == "mailto"
    ));

    for bad in [
        "javascript:alert(1)",
        "file:///etc/passwd",
        "smb://attacker.example/share",
        "\\\\attacker\\share",
        "data:text/html,<script>alert(1)</script>",
        "ms-msdt:/id",
        "",
        "https://bad.example/foo\nbar",
    ] {
        assert!(
            matches!(classify_link(bad), LinkClass::Blocked { .. }),
            "expected blocked for {bad:?}"
        );
    }
}

#[test]
fn decode_pdf_string_handles_utf16be_arabic_and_utf8() {
    // UTF-16BE BOM + "وثائق"
    let mut bytes = vec![0xFE, 0xFF];
    for unit in "وثائق".encode_utf16() {
        bytes.extend_from_slice(&unit.to_be_bytes());
    }
    assert_eq!(decode_pdf_string(&bytes), "وثائق");

    // UTF-8 BOM
    let mut utf8_bytes = vec![0xEF, 0xBB, 0xBF];
    utf8_bytes.extend_from_slice("مرحبا".as_bytes());
    assert_eq!(decode_pdf_string(&utf8_bytes), "مرحبا");
}

#[test]
fn outline_tree_handles_cycles_safely() {
    let mut pdf = Pdf::new();
    let catalog_id = Ref::new(1);
    let pages_id = Ref::new(2);
    let page_id = Ref::new(3);
    let content_id = Ref::new(4);
    let outlines_id = Ref::new(5);
    let item_a = Ref::new(6);
    let item_b = Ref::new(7);

    pdf.catalog(catalog_id).pages(pages_id).outlines(outlines_id);
    pdf.pages(pages_id).kids([page_id]).count(1);
    {
        let mut p = pdf.page(page_id);
        p.media_box(WriterRect::new(0.0, 0.0, 612.0, 792.0));
        p.parent(pages_id);
        p.contents(content_id);
    }
    pdf.stream(content_id, b"");

    {
        let mut ol = pdf.indirect(outlines_id).dict();
        ol.pair(Name(b"First"), item_a);
        ol.pair(Name(b"Last"), item_b);
    }
    {
        let mut a = pdf.indirect(item_a).dict();
        a.pair(Name(b"Title"), Str(b"Chapter 1"));
        a.pair(Name(b"Next"), item_b);
        a.insert(Name(b"Dest")).array().item(page_id).item(Name(b"Fit"));
    }
    {
        // Malicious cycle back to item_a!
        let mut b = pdf.indirect(item_b).dict();
        b.pair(Name(b"Title"), Str(b"Chapter 2"));
        b.pair(Name(b"Next"), item_a);
        b.insert(Name(b"Dest")).array().item(page_id).item(Name(b"Fit"));
    }

    let doc = Document::open(pdf.finish(), Limits::attachment()).expect("cyclic outline must not hang");
    assert_eq!(doc.outline().len(), 2);
    assert_eq!(doc.outline()[0].title, "Chapter 1");
    assert_eq!(doc.outline()[0].page, Some(0));
    assert_eq!(doc.outline()[1].title, "Chapter 2");
}

#[test]
fn embedded_files_and_partial_signature_byte_range_are_reported() {
    let mut pdf = Pdf::new();
    let catalog_id = Ref::new(1);
    let pages_id = Ref::new(2);
    let page_id = Ref::new(3);
    let content_id = Ref::new(4);
    let names_id = Ref::new(5);
    let ef_tree_id = Ref::new(6);
    let fs_safe_id = Ref::new(7);
    let fs_exe_id = Ref::new(8);
    let acro_id = Ref::new(9);
    let sig_field_id = Ref::new(10);
    let sig_val_id = Ref::new(11);

    {
        let mut cat = pdf.catalog(catalog_id);
        cat.pages(pages_id);
        cat.pair(Name(b"Names"), names_id);
        cat.pair(Name(b"AcroForm"), acro_id);
    }
    pdf.pages(pages_id).kids([page_id]).count(1);
    {
        let mut p = pdf.page(page_id);
        p.media_box(WriterRect::new(0.0, 0.0, 612.0, 792.0));
        p.parent(pages_id);
        p.contents(content_id);
    }
    pdf.stream(content_id, b"");

    {
        let mut names = pdf.indirect(names_id).dict();
        names.pair(Name(b"EmbeddedFiles"), ef_tree_id);
    }
    {
        let mut ef = pdf.indirect(ef_tree_id).dict();
        ef.insert(Name(b"Names"))
            .array()
            .item(Str(b"report.csv"))
            .item(fs_safe_id)
            .item(Str(b"payload.exe"))
            .item(fs_exe_id);
    }
    {
        let mut fs = pdf.indirect(fs_safe_id).dict();
        fs.pair(Name(b"Type"), Name(b"Filespec"));
        fs.pair(Name(b"UF"), Str(b"report.csv"));
        fs.pair(Name(b"Desc"), Str(b"Quarterly ledger"));
    }
    {
        let mut fs = pdf.indirect(fs_exe_id).dict();
        fs.pair(Name(b"Type"), Name(b"Filespec"));
        fs.pair(Name(b"UF"), Str(b"invoice_viewer.exe"));
    }
    {
        let mut acro = pdf.indirect(acro_id).dict();
        acro.insert(Name(b"Fields")).array().item(sig_field_id);
    }
    {
        let mut field = pdf.indirect(sig_field_id).dict();
        field.pair(Name(b"FT"), Name(b"Sig"));
        field.pair(Name(b"T"), Str(b"Signature1"));
        field.pair(Name(b"V"), sig_val_id);
    }
    {
        let mut sig = pdf.indirect(sig_val_id).dict();
        sig.pair(Name(b"Type"), Name(b"Sig"));
        sig.pair(Name(b"Name"), Str(b"Alice Finance"));
        sig.pair(Name(b"SubFilter"), Name(b"adbe.pkcs7.detached"));
        sig.pair(Name(b"Contents"), Str(b"deadbeef"));
        // Partial ByteRange (does not cover entire file -> potential incremental shadow update)
        sig.insert(Name(b"ByteRange")).array().items([0i32, 100, 120, 50]);
    }

    let doc = Document::open(pdf.finish(), Limits::attachment()).expect("opens cleanly");
    assert_eq!(doc.embedded_files().len(), 2);
    assert_eq!(doc.embedded_files()[0].name, "report.csv");
    assert!(!doc.embedded_files()[0].potentially_executable);
    assert_eq!(doc.embedded_files()[1].name, "invoice_viewer.exe");
    assert!(doc.embedded_files()[1].potentially_executable);

    let sigs = &doc.security_report().signatures;
    assert_eq!(sigs.len(), 1);
    assert_eq!(sigs[0].field_name, "Signature1");
    assert_eq!(sigs[0].signer_name.as_deref(), Some("Alice Finance"));
    assert!(!sigs[0].covers_whole_document);
}

#[test]
fn malformed_and_corrupt_inputs_fail_cleanly_without_panicking() {
    for bad in [
        Vec::new(),
        b"not a pdf at all".to_vec(),
        b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\n".to_vec(),
        b"%PDF-2.0\n%%EOF".to_vec(),
        vec![0u8; 512],
    ] {
        let err = Document::open(bad, Limits::attachment()).expect_err("corrupt input must error");
        assert!(matches!(err, Error::InvalidPdf(_)), "unexpected error: {err:?}");
    }
}
