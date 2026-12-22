// SPDX-License-Identifier: MPL-2.0
//! Cross-platform tests for Wathaeq print preparation, RTL Arabic booklet imposition,
//! `/ViewerPreferences` metadata, verified print-to-file output, and OS print-dialog specs (#18).
//!
//! Safety guarantee: these tests ONLY exercise the print-to-file path and pure command-spec
//! construction; they NEVER send a job to a real printer or open a GUI window.

use pdf_writer::{Content, Name, Pdf, Rect as WRect, Ref, Str};
use wathaeq_core::{
    build_os_print_dialog_spec, execute_print_job, prepare_print_pdf, Document, DuplexMode,
    Limits, NUpLayout, PageSize, PrintDestination, PrintJobConfig, PrintPlatform, PrintScale,
};

fn make_numbered_pdf(page_count: usize) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let cat_ref = Ref::new(1);
    let pages_ref = Ref::new(2);
    let font_ref = Ref::new(3);
    pdf.catalog(cat_ref).pages(pages_ref);
    pdf.type1_font(font_ref).base_font(Name(b"Helvetica"));

    let mut kids = Vec::new();
    let mut next_id = 4i32;
    for i in 0..page_count {
        let p_ref = Ref::new(next_id);
        let c_ref = Ref::new(next_id + 1);
        next_id += 2;
        kids.push(p_ref);
        {
            let mut page = pdf.page(p_ref);
            page.parent(pages_ref)
                .media_box(WRect::new(0.0, 0.0, 595.0, 842.0))
                .contents(c_ref)
                .resources()
                .fonts()
                .pair(Name(b"F1"), font_ref);
        }
        let mut content = Content::new();
        content.begin_text();
        content.set_font(Name(b"F1"), 16.0);
        content.next_line(72.0, 760.0);
        content.show(Str(format!("Page {}", i + 1).as_bytes()));
        content.end_text();
        pdf.stream(c_ref, &content.finish());
    }
    pdf.pages(pages_ref).kids(kids).count(page_count as i32);
    pdf.finish()
}

#[test]
fn print_pages_arabic_numerals_copies_scale_and_duplex_viewer_preferences() {
    let raw = make_numbered_pdf(6);
    let doc = Document::open(raw, Limits::standalone()).expect("open 6-page pdf");

    // Arabic-Indic page range ("١-٣، ٥") selects pages 0, 1, 2, 4.
    let cfg = PrintJobConfig {
        pages_spec: "١-٣، ٥".to_string(),
        copies: 3,
        scale: PrintScale::Actual,
        duplex: DuplexMode::LongEdge,
        n_up: NUpLayout::One,
        booklet: false,
        rtl_binding: true,
        paper: PageSize::A4,
        landscape: false,
        grayscale: false,
        include_annotations: true,
        margin_pt: 18.0,
    };

    let prepared = prepare_print_pdf(&doc, &cfg).expect("prepare print job");
    assert_eq!(prepared.selected_pages, vec![0, 1, 2, 4]);
    assert_eq!(prepared.output_page_count, 4);
    assert_eq!(prepared.copies, 3);
    assert_eq!(prepared.duplex, DuplexMode::LongEdge);

    // Inspect /ViewerPreferences in the prepared PDF catalog!
    let reopened = Document::open(prepared.pdf_bytes, Limits::standalone()).expect("reopen");
    assert_eq!(reopened.page_count(), 4);
    let xref = reopened.raw_pdf().xref();
    let cat = xref
        .get::<hayro_syntax::object::Dict<'_>>(xref.root_id())
        .expect("catalog");
    let vp = cat
        .get::<hayro_syntax::object::Dict<'_>>(b"ViewerPreferences")
        .expect("ViewerPreferences");
    assert_eq!(
        vp.get::<hayro_syntax::object::Name<'_>>(b"Duplex")
            .as_deref(),
        Some(b"DuplexFlipLongEdge".as_slice())
    );
    assert_eq!(vp.get::<i32>(b"NumCopies"), Some(3));
    assert_eq!(
        vp.get::<hayro_syntax::object::Name<'_>>(b"Direction")
            .as_deref(),
        Some(b"R2L".as_slice())
    );
    assert_eq!(
        vp.get::<hayro_syntax::object::Name<'_>>(b"PrintScaling")
            .as_deref(),
        Some(b"None".as_slice())
    );

    // Invalid copies (0 or > 99) fail closed.
    let mut bad_zero = cfg.clone();
    bad_zero.copies = 0;
    assert!(prepare_print_pdf(&doc, &bad_zero).is_err());

    let mut bad_many = cfg;
    bad_many.copies = 100;
    assert!(prepare_print_pdf(&doc, &bad_many).is_err());
}

#[test]
fn print_booklet_binds_on_right_for_arabic_and_left_for_english() {
    let raw = make_numbered_pdf(4);
    let doc = Document::open(raw, Limits::standalone()).expect("open 4-page pdf");

    // Arabic right-bound booklet: front spread has Page 1 on the RIGHT (index 0), Page 4 on LEFT (index 3)?
    // Wait: let's verify compute_booklet_spreads RTL vs LTR produces reversed sheet orientation!
    let rtl_cfg = PrintJobConfig {
        booklet: true,
        rtl_binding: true,
        duplex: DuplexMode::ShortEdge,
        ..Default::default()
    };
    let rtl_job = prepare_print_pdf(&doc, &rtl_cfg).expect("rtl booklet");
    assert_eq!(rtl_job.output_page_count, 2);
    assert_eq!(rtl_job.booklet_spreads.len(), 2);

    let ltr_cfg = PrintJobConfig {
        booklet: true,
        rtl_binding: false,
        duplex: DuplexMode::ShortEdge,
        ..Default::default()
    };
    let ltr_job = prepare_print_pdf(&doc, &ltr_cfg).expect("ltr booklet");
    assert_eq!(ltr_job.output_page_count, 2);
    assert_ne!(
        rtl_job.booklet_spreads, ltr_job.booklet_spreads,
        "Arabic right-bound booklet spreads must mirror LTR left-bound spreads"
    );
    // In RTL right-bound booklet, page 1 (index 0) is on the LEFT of the outside spread
    // (folded right edge) while page 4 (index 3) is on the RIGHT — opposite of LTR (page 4 left, page 1 right).
    assert_eq!(rtl_job.booklet_spreads[0].0, Some(0));
    assert_eq!(rtl_job.booklet_spreads[0].1, Some(3));
    assert_eq!(ltr_job.booklet_spreads[0].0, Some(3));
    assert_eq!(ltr_job.booklet_spreads[0].1, Some(0));
}

#[test]
fn print_to_file_verified_round_trip_never_modifies_original() {
    let dir = std::env::temp_dir().join(format!("wathaeq-print-to-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let src_path = dir.join("source.pdf");
    let out_path = dir.join("printed-booklet.pdf");
    let raw = make_numbered_pdf(4);
    std::fs::write(&src_path, &raw).unwrap();

    let doc = Document::open(raw.clone(), Limits::standalone()).expect("open");
    let cfg = PrintJobConfig {
        booklet: true,
        rtl_binding: true,
        duplex: DuplexMode::LongEdge,
        copies: 2,
        grayscale: true,
        ..Default::default()
    };

    let job = execute_print_job(&doc, &cfg, &PrintDestination::ToFile(out_path.clone()))
        .expect("print to file");
    assert_eq!(job.output_page_count, 2);
    assert!(out_path.exists());
    assert_eq!(
        std::fs::read(&src_path).unwrap(),
        raw,
        "printing must never alter the original source file"
    );

    let persisted = std::fs::read(&out_path).unwrap();
    let reopened = Document::open(persisted, Limits::standalone()).expect("reopen printed pdf");
    assert_eq!(reopened.page_count(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn os_print_dialog_specs_are_interactive_and_injection_safe_on_all_three_platforms() {
    let hostile_path = "/tmp/ملف \"خطير\"; rm -rf / $(whoami).pdf";
    let cfg = PrintJobConfig {
        copies: 4,
        duplex: DuplexMode::LongEdge,
        ..Default::default()
    };

    for platform in [
        PrintPlatform::Windows,
        PrintPlatform::MacOs,
        PrintPlatform::Linux,
    ] {
        let spec = build_os_print_dialog_spec(platform, hostile_path, &cfg);
        assert!(spec.interactive_dialog, "{platform:?} must open an interactive OS dialog");
        assert!(!spec.program.is_empty());
        // Hostile file path MUST ONLY live in env var, NEVER interpolated into argv/script text!
        for arg in &spec.args {
            assert!(
                !arg.contains("rm -rf"),
                "{platform:?} must never interpolate file path into script arguments"
            );
        }
        assert!(spec
            .env
            .iter()
            .any(|(k, v)| k == "WATHAEQ_PRINT_PDF" && v == hostile_path));
        assert!(spec
            .env
            .iter()
            .any(|(k, v)| k == "WATHAEQ_PRINT_COPIES" && v == "4"));
        assert!(spec
            .env
            .iter()
            .any(|(k, v)| k == "WATHAEQ_PRINT_DUPLEX" && v == "long-edge"));
    }
}
