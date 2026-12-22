// SPDX-License-Identifier: MPL-2.0
//! Session tests for `wathaeq-slint` (raster cache, rotated coordinates, boundary scroll,
//! truncation & unverified signature displays, search, selection, and link classification).

use pdf_writer::{Content, Finish, Name, Pdf, Rect as WriterRect, Ref, Str};
use wathaeq_core::Limits;
use wathaeq_slint::{compute_visible_pages, ActivatedTarget, PageMetrics, Session};

fn sample_pdf_with_link() -> Vec<u8> {
    let mut pdf = Pdf::new();
    let catalog = Ref::new(1);
    let pages = Ref::new(2);
    let page = Ref::new(3);
    let content = Ref::new(4);
    let font = Ref::new(5);
    let uri_annot = Ref::new(6);
    let bad_annot = Ref::new(7);

    pdf.catalog(catalog).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    pdf.type1_font(font).base_font(Name(b"Helvetica"));
    {
        let mut p = pdf.page(page);
        p.media_box(WriterRect::new(0.0, 0.0, 400.0, 300.0));
        p.parent(pages);
        p.contents(content);
        p.annotations([uri_annot, bad_annot]);
        p.resources().fonts().pair(Name(b"F1"), font);
    }

    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 14.0);
    c.next_line(30.0, 250.0);
    c.show(Str(b"Wathaeq Viewer Specification"));
    c.end_text();
    pdf.stream(content, &c.finish());

    {
        // PDF Rect [20, 200, 180, 230] on 400x300 page -> unrotated top-left (20..180, 70..100).
        let mut a = pdf.indirect(uri_annot).dict();
        a.pair(Name(b"Subtype"), Name(b"Link"));
        a.insert(Name(b"Rect")).array().items([20.0, 200.0, 180.0, 230.0]);
        let mut act = a.insert(Name(b"A")).dict();
        act.pair(Name(b"S"), Name(b"URI"));
        act.pair(Name(b"URI"), Str(b"https://hamzalabs.dev/wathaeq"));
    }
    {
        let mut a = pdf.indirect(bad_annot).dict();
        a.pair(Name(b"Subtype"), Name(b"Link"));
        a.insert(Name(b"Rect")).array().items([20.0, 100.0, 180.0, 130.0]);
        let mut act = a.insert(Name(b"A")).dict();
        act.pair(Name(b"S"), Name(b"URI"));
        act.pair(Name(b"URI"), Str(b"javascript:alert(1)"));
    }

    pdf.finish()
}

#[test]
fn session_search_highlights_rotated_links_and_link_safety() {
    let mut session = Session::open_with_limits(
        sample_pdf_with_link(),
        Limits::attachment(),
        "spec.pdf".to_string(),
    )
    .expect("session opens");

    assert_eq!(session.title(), "spec.pdf");
    assert_eq!(session.page_metrics().len(), 1);
    assert_eq!(session.page_metrics()[0].w, 400.0);
    assert_eq!(session.page_metrics()[0].h, 300.0);

    // Search
    let (page, _y, status) = session.find("specification", false, false);
    assert_eq!(page, 0);
    assert_eq!(status, "Match 1 of 1");
    let boxes_0 = session.highlights_for_page(0);
    assert!(!boxes_0.is_empty());
    assert!(boxes_0.iter().any(|b| b.active));

    // Safe link activates at 0 deg; javascript: link is blocked silently
    // Unrotated top-left (x=50, y=85) is inside (20..180, 70..100).
    let expected = Some(ActivatedTarget::ExternalUri(
        "https://hamzalabs.dev/wathaeq".to_string(),
    ));
    assert_eq!(session.activate(0, 50.0, 85.0), expected);
    assert_eq!(session.activate(0, 50.0, 185.0), None);

    // Rotation 90 deg CW: view_w=300, view_h=400.
    // Unrotated (50, 85) -> rotated (300 - 85 = 215, 50).
    session.set_rotation(90);
    assert_eq!(session.page_metrics()[0].w, 300.0);
    assert_eq!(session.page_metrics()[0].h, 400.0);
    assert_eq!(session.activate(0, 215.0, 50.0), expected);
    assert_eq!(session.activate(0, 50.0, 85.0), None, "unrotated click must miss at 90 deg");

    let boxes_90 = session.highlights_for_page(0);
    assert!(!boxes_90.is_empty());
    // At 90 deg, highlight width/height swap relative to 0 deg.
    assert!((boxes_90[0].w - boxes_0[0].h).abs() < 1.0);

    // Rotation 180 deg: (50, 85) -> (400 - 50 = 350, 300 - 85 = 215).
    session.set_rotation(180);
    assert_eq!(session.activate(0, 350.0, 215.0), expected);

    // Rotation 270 deg: (50, 85) -> (85, 400 - 50 = 350).
    session.set_rotation(270);
    assert_eq!(session.activate(0, 85.0, 350.0), expected);

    // Security cue reflects clean document
    let (alert, label, _summary) = session.security_display(false);
    assert!(!alert);
    assert!(label.contains("Protected"));
}

#[test]
fn compute_visible_pages_does_not_stick_at_page_boundary() {
    let metrics = vec![
        PageMetrics {
            w: 612.0,
            h: 792.0,
            offset: 0.0,
        },
        PageMetrics {
            w: 612.0,
            h: 792.0,
            offset: 792.0,
        },
        PageMetrics {
            w: 612.0,
            h: 792.0,
            offset: 1584.0,
        },
    ];
    let scale = 1.0;
    let gap = 18.0;
    // Jump directly to top of page 1: y = 792 + 18 = 810.
    let (visible, dominant) = compute_visible_pages(&metrics, 810.0, 700.0, scale, gap);
    assert_eq!(dominant, Some(1), "jumping to page 2 must not stick on page 1");
    assert_eq!(visible, vec![1]);
}

#[test]
fn truncation_notice_and_unverified_signature_labels_are_honest_in_en_and_ar() {
    let mut pdf = Pdf::new();
    let catalog = Ref::new(1);
    let pages = Ref::new(2);
    let p0 = Ref::new(3);
    let p1 = Ref::new(4);
    let p2 = Ref::new(5);
    let acro = Ref::new(6);
    let field = Ref::new(7);
    let sig = Ref::new(8);

    {
        let mut cat = pdf.catalog(catalog);
        cat.pages(pages);
        cat.pair(Name(b"AcroForm"), acro);
    }
    pdf.pages(pages).kids([p0, p1, p2]).count(3);
    for p in [p0, p1, p2] {
        let mut page = pdf.page(p);
        page.media_box(WriterRect::new(0.0, 0.0, 400.0, 400.0));
        page.parent(pages);
        page.finish();
    }
    {
        let mut a = pdf.indirect(acro).dict();
        a.insert(Name(b"Fields")).array().item(field);
    }
    {
        let mut f = pdf.indirect(field).dict();
        f.pair(Name(b"FT"), Name(b"Sig"));
        f.pair(Name(b"T"), Str(b"Sig1"));
        f.pair(Name(b"V"), sig);
    }
    {
        let mut s = pdf.indirect(sig).dict();
        s.pair(Name(b"Type"), Name(b"Sig"));
        s.pair(Name(b"Name"), Str(b"Claimed Signer"));
        s.pair(Name(b"Contents"), Str(b"abcd"));
        s.insert(Name(b"ByteRange")).array().items([0i32, 10, 20, 10]);
    }

    let mut limits = Limits::attachment();
    limits.max_pages = 2;
    let session = Session::open_with_limits(pdf.finish(), limits, "signed.pdf".to_string())
        .expect("opens truncated");

    let trunc_en = session.truncation_notice(false);
    let trunc_ar = session.truncation_notice(true);
    assert!(trunc_en.contains("2 of 3"), "got {trunc_en}");
    assert!(trunc_ar.contains("2") && trunc_ar.contains("3"), "got {trunc_ar}");

    let (alert, label_en, summary_en) = session.security_display(false);
    let (_, label_ar, _) = session.security_display(true);
    assert!(alert, "partial ByteRange signature must raise alert");
    assert_eq!(session.security_state(), 2);
    assert!(
        label_en.contains("Unverified") || summary_en.contains("Unverified"),
        "must clearly mark Phase 1 signatures as unverified: {label_en} / {summary_en}"
    );
    assert!(
        label_ar.contains("غير متحققة"),
        "Arabic label must explicitly say unverified: {label_ar}"
    );

    // Moving selection between pages updates `selection_page()` cleanly.
    let mut pdf2 = Pdf::new();
    pdf2.catalog(Ref::new(1)).pages(Ref::new(2));
    pdf2.pages(Ref::new(2)).kids([Ref::new(3), Ref::new(4)]).count(2);
    pdf2.type1_font(Ref::new(7)).base_font(Name(b"Helvetica"));
    for (p_ref, c_ref, txt) in [
        (Ref::new(3), Ref::new(5), b"Alpha Page One".as_slice()),
        (Ref::new(4), Ref::new(6), b"Beta Page Two".as_slice()),
    ] {
        let mut p = pdf2.page(p_ref);
        p.media_box(WriterRect::new(0.0, 0.0, 400.0, 300.0));
        p.parent(Ref::new(2));
        p.contents(c_ref);
        p.resources().fonts().pair(Name(b"F1"), Ref::new(7));
        p.finish();
        let mut c = Content::new();
        c.begin_text();
        c.set_font(Name(b"F1"), 14.0);
        c.next_line(30.0, 250.0);
        c.show(Str(txt));
        c.end_text();
        pdf2.stream(c_ref, &c.finish());
    }
    let mut s2 = Session::open(pdf2.finish()).unwrap();
    assert_eq!(s2.security_state(), 0, "clean unsigned doc has green state 0");
    s2.select_all(0);
    assert_eq!(s2.selection_page(), Some(0));
    assert!(!s2.highlights_for_page(0).is_empty());
    s2.select_all(1);
    assert_eq!(s2.selection_page(), Some(1));
    assert!(s2.highlights_for_page(0).is_empty(), "old page highlights must clear");
    assert!(!s2.highlights_for_page(1).is_empty());

    // Clicking on a textless page MUST clear prior selection and clipboard text!
    let mut pdf3 = Pdf::new();
    pdf3.catalog(Ref::new(1)).pages(Ref::new(2));
    pdf3.pages(Ref::new(2))
        .kids([Ref::new(3), Ref::new(4)])
        .count(2);
    pdf3.type1_font(Ref::new(6)).base_font(Name(b"Helvetica"));
    {
        let mut p = pdf3.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 400.0, 300.0));
        p.parent(Ref::new(2));
        p.contents(Ref::new(5));
        p.resources().fonts().pair(Name(b"F1"), Ref::new(6));
    }
    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 14.0);
    c.next_line(30.0, 250.0);
    c.show(Str(b"Selectable Text"));
    c.end_text();
    pdf3.stream(Ref::new(5), &c.finish());
    {
        // Page 2 has NO text at all!
        let mut p = pdf3.page(Ref::new(4));
        p.media_box(WriterRect::new(0.0, 0.0, 400.0, 300.0));
        p.parent(Ref::new(2));
        p.contents(Ref::new(7));
    }
    pdf3.stream(Ref::new(7), b"");

    let mut s3 = Session::open(pdf3.finish()).unwrap();
    s3.select_all(0);
    assert_eq!(s3.selected_text().as_deref(), Some("Selectable Text"));
    s3.select(1, 50.0, 50.0, false);
    assert!(s3.selected_text().is_none(), "clicking textless page must clear stale selection");
    assert!(s3.selection_page().is_none());
    assert!(s3.highlights_for_page(0).is_empty());

    // Truncated unsigned document must NEVER display green state 0 ("Protected · No scripts");
    // it must display amber state 1 ("Scan incomplete" / "فحص غير مكتمل").
    let mut pdf_trunc = Pdf::new();
    pdf_trunc.catalog(Ref::new(1)).pages(Ref::new(2));
    pdf_trunc
        .pages(Ref::new(2))
        .kids([Ref::new(3), Ref::new(4)])
        .count(2);
    for p_ref in [Ref::new(3), Ref::new(4)] {
        let mut p = pdf_trunc.page(p_ref);
        p.media_box(WriterRect::new(0.0, 0.0, 200.0, 200.0));
        p.parent(Ref::new(2));
    }
    let mut lim_trunc = Limits::attachment();
    lim_trunc.max_pages = 1;
    let s_trunc =
        Session::open_with_limits(pdf_trunc.finish(), lim_trunc, "trunc.pdf".to_string()).unwrap();
    assert_eq!(s_trunc.security_state(), 1, "truncated scan must be amber state 1, never green 0");
    let (alert_t, label_en_t, _) = s_trunc.security_display(false);
    let (_, label_ar_t, _) = s_trunc.security_display(true);
    assert!(!alert_t);
    assert_eq!(label_en_t, "Scan incomplete");
    assert_eq!(label_ar_t, "فحص غير مكتمل");
}

#[test]
fn session_phase2_organizer_selection_rotate_insert_delete_overlays_undo_and_save() {
    use wathaeq_core::{Document, ImageFormat, SaveMode};

    let mut pdf = Pdf::new();
    pdf.catalog(Ref::new(1)).pages(Ref::new(2));
    pdf.pages(Ref::new(2))
        .kids([Ref::new(3), Ref::new(4), Ref::new(5)])
        .count(3);
    for p_ref in [Ref::new(3), Ref::new(4), Ref::new(5)] {
        let mut p = pdf.page(p_ref);
        p.media_box(WriterRect::new(0.0, 0.0, 300.0, 400.0));
        p.parent(Ref::new(2));
    }
    let raw = pdf.finish();

    let mut session = Session::open_with_limits(raw.clone(), Limits::standalone(), "org.pdf".to_string())
        .expect("open organizer session");
    assert_eq!(session.organizer_cards().len(), 3);
    assert!(!session.edit_session().is_dirty());

    // Select range using Arabic-Indic numerals ("١، ٣") -> pages 0 and 2
    assert_eq!(session.select_organizer_range("١، ٣").unwrap(), 2);
    assert_eq!(session.selected_organizer_pages(), vec![0, 2]);

    // Rotate selected pages 90 CW, insert blank page, apply watermark & Bates
    session.organize_rotate(90).unwrap();
    assert!(session.edit_session().is_dirty());
    assert_eq!(session.organizer_cards()[0].rotation, 90);
    assert_eq!(session.organizer_cards()[1].rotation, 0);
    assert_eq!(session.organizer_cards()[2].rotation, 90);

    session.organize_insert_blank().unwrap();
    assert_eq!(session.organizer_cards().len(), 4);

    session
        .organize_apply_watermark("CONFIDENTIAL".to_string(), 0.25, 45, false, false)
        .unwrap();
    session.organize_apply_bates("WTH-".to_string(), 1).unwrap();

    let display_bottom_text = |doc: &Document, page: usize| -> String {
        let pt = doc.page_text(page).unwrap();
        let mut bottom: Vec<_> = pt
            .glyphs
            .iter()
            .filter(|g| g.rect.y > 230.0)
            .collect();
        bottom.sort_by(|a, b| a.rect.x.total_cmp(&b.rect.x));
        bottom
            .into_iter()
            .map(|g| pt.slice(g.byte_start..g.byte_end))
            .collect()
    };

    // Compact save produces a 4-page PDF with rotated pages & overlays,
    // and keeps `is_dirty() == true` until durable persistence calls `mark_saved()`.
    let saved = session.save_edited_bytes(SaveMode::Compact).unwrap();
    assert!(
        session.edit_session().is_dirty(),
        "save_edited_bytes must not clear dirty before host persistence confirms"
    );
    session.mark_saved();
    assert!(!session.edit_session().is_dirty());
    let reopened = Document::open(saved, Limits::standalone()).unwrap();
    assert_eq!(reopened.page_count(), 4);
    assert_eq!(reopened.page_info(0).unwrap().rotation, 90);
    assert!(
        display_bottom_text(&reopened, 0).contains("WTH-000001"),
        "Bates stamp must render upright in display bottom margin on 90°-rotated page: {}",
        display_bottom_text(&reopened, 0)
    );

    // Export images from Session synchronizes live edits before exporting!
    let exported = session.export_images(ImageFormat::Png, 72, false, false).unwrap();
    assert!(!exported.is_empty());
    assert!(exported[0].bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(session.document().page_count(), 4, "live document synced to 4 pages");
    assert_eq!(session.document().page_info(0).unwrap().rotation, 90);
    assert!(display_bottom_text(session.document(), 0).contains("WTH-000001"));

    // Undo + sync_live_document restores previous live snapshot cleanly
    assert!(session.organize_undo());
    assert!(session.sync_live_document().unwrap());
    assert!(!display_bottom_text(session.document(), 0).contains("WTH-000001"));
    assert!(session.organize_redo());
    assert!(session.sync_live_document().unwrap());
    assert!(display_bottom_text(session.document(), 0).contains("WTH-000001"));
}

#[test]
fn session_organizer_shift_range_single_delete_index_shift_drag_crop_and_labels() {
    let mut pdf = Pdf::new();
    pdf.catalog(Ref::new(1)).pages(Ref::new(2));
    pdf.pages(Ref::new(2))
        .kids([Ref::new(3), Ref::new(4), Ref::new(5), Ref::new(6)])
        .count(4);
    for (p_ref, w) in [
        (Ref::new(3), 200.0),
        (Ref::new(4), 300.0),
        (Ref::new(5), 400.0),
        (Ref::new(6), 500.0),
    ] {
        let mut p = pdf.page(p_ref);
        p.media_box(WriterRect::new(0.0, 0.0, w, 400.0));
        p.parent(Ref::new(2));
    }

    let mut session =
        Session::open_with_limits(pdf.finish(), Limits::standalone(), "grid.pdf".to_string())
            .expect("open 4-page pdf");

    // Shift-click range selection: click page 0, Shift-click page 2 -> {0, 1, 2}
    session.toggle_organizer_page(0, false, false);
    session.toggle_organizer_page(2, false, true);
    assert_eq!(session.selected_organizer_pages(), vec![0, 1, 2]);

    // Ctrl-toggle off page 1 -> {0, 2}; then delete single page 0 -> remaining selected page 2 shifts to 1!
    session.toggle_organizer_page(1, true, false);
    assert_eq!(session.selected_organizer_pages(), vec![0, 2]);
    session.organize_delete_single(0).unwrap();
    assert_eq!(session.edit_session().page_count(), 3);
    assert_eq!(
        session.selected_organizer_pages(),
        vec![1],
        "deleting page 0 must shift selected page 2 down to index 1"
    );

    // Drag-reorder page 2 (width 500) to index 0
    session.organize_drag_move(2, 0).unwrap();
    assert!(session.sync_live_document().unwrap());
    assert_eq!(session.document().page_count(), 3);
    assert!((session.document().page_info(0).unwrap().width - 500.0).abs() < 1.0);

    // Crop margins & set page labels directly from Session
    session.toggle_organizer_page(0, false, false);
    session.organize_crop_margins(20.0).unwrap();
    session.organize_set_labels(1, "pre-".to_string()).unwrap(); // LowerRoman
    assert!(session.sync_live_document().unwrap());
    assert!((session.document().page_info(0).unwrap().width - 460.0).abs() < 1.0);
    assert_eq!(session.organizer_cards()[0].label.as_str(), "pre-i");
}

#[test]
fn round3_visual_crop_rect_page_label_preserve_merge_queue_and_streaming_export() {
    use std::sync::atomic::AtomicBool;
    use wathaeq_core::ImageFormat;
    use wathaeq_slint::MergeQueueItem;

    let make_pdf = |widths: &[f32]| -> Vec<u8> {
        let mut pdf = Pdf::new();
        pdf.catalog(Ref::new(1)).pages(Ref::new(2));
        let kids: Vec<Ref> = (0..widths.len()).map(|i| Ref::new(3 + i as i32)).collect();
        pdf.pages(Ref::new(2))
            .kids(kids.iter().copied())
            .count(kids.len() as i32);
        for (i, &w) in widths.iter().enumerate() {
            let mut p = pdf.page(kids[i]);
            p.media_box(WriterRect::new(0.0, 0.0, w, 400.0));
            p.parent(Ref::new(2));
        }
        pdf.finish()
    };

    let mut session = Session::open_with_limits(
        make_pdf(&[200.0, 300.0, 400.0]),
        Limits::standalone(),
        "r3.pdf".to_string(),
    )
    .unwrap();

    // 1. Visual 4-edge crop on page 0 (unrotated 200x400): crop left 25% -> width becomes 150!
    session.toggle_organizer_page(0, false, false);
    session.organize_crop_rect(0.25, 0.0, 1.0, 1.0).unwrap();
    assert!(session.sync_live_document().unwrap());
    assert!(
        (session.document().page_info(0).unwrap().width - 150.0).abs() < 1.0,
        "visual left-25% crop on 200pt page must yield 150pt width, got {}",
        session.document().page_info(0).unwrap().width
    );
    assert!((session.document().page_info(0).unwrap().height - 400.0).abs() < 1.0);

    // 2. Setting page labels starting at page 2 (index 2) MUST preserve a page-0 decimal range!
    session.toggle_organizer_page(2, false, false);
    session.organize_set_labels(1, "app-".to_string()).unwrap(); // LowerRoman at page 3
    let labels = session.edit_session().page_labels();
    assert_eq!(labels[0].start_page, 0, "page-0 range must be synthesized/preserved");
    assert_eq!(session.organizer_cards()[0].label.as_str(), "1");
    assert_eq!(session.organizer_cards()[2].label.as_str(), "app-i");

    // 3. Cross-document merge queue: enqueue two PDFs, reorder them, and apply!
    session
        .merge_queue_add(MergeQueueItem {
            label: "A.pdf".to_string(),
            bytes: std::sync::Arc::from(make_pdf(&[510.0])),
            password: String::new(),
            pages: None,
            source_path: None,
        })
        .unwrap();
    session
        .merge_queue_add(MergeQueueItem {
            label: "B.pdf".to_string(),
            bytes: std::sync::Arc::from(make_pdf(&[620.0])),
            password: String::new(),
            pages: None,
            source_path: None,
        })
        .unwrap();
    assert!(session.merge_queue_move(1, -1)); // Move B ahead of A
    assert_eq!(session.merge_queue()[0].label, "B.pdf");
    let added = session.merge_queue_apply(session.edit_session().page_count()).unwrap();
    assert_eq!(added, 2);
    assert!(session.merge_queue().is_empty());
    assert!(session.sync_live_document().unwrap());
    assert_eq!(session.document().page_count(), 5);
    assert!((session.document().page_info(3).unwrap().width - 620.0).abs() < 1.0);
    assert!((session.document().page_info(4).unwrap().width - 510.0).abs() < 1.0);

    // 4. Streaming per-page export delivers each page individually without buffering!
    session.select_organizer_range("").unwrap(); // all pages
    let cancel = AtomicBool::new(false);
    let mut delivered = Vec::new();
    let summary = session
        .export_images_with(ImageFormat::Png, 72, false, false, &cancel, |img| {
            delivered.push(img.page);
            Ok(())
        })
        .unwrap();
    assert_eq!(summary.exported_pages, 5);
    assert_eq!(delivered, vec![0, 1, 2, 3, 4]);
}

#[test]
fn round4_cropbox_view_rotation_atomic_merge_bookmarks_queue_cap_and_truncated_overlay_guard() {
    use std::sync::Arc;
    use wathaeq_core::{Error, SaveMode};
    use wathaeq_slint::MergeQueueItem;

    // 1. Visual crop MUST honor existing CropBox [100 100 500 700] inside MediaBox [0 0 600 800]
    //    AND view-only rotation (`set_rotation(90)`).
    let mut pdf = Pdf::new();
    pdf.catalog(Ref::new(1)).pages(Ref::new(2));
    pdf.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    {
        let mut p = pdf.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 600.0, 800.0));
        p.crop_box(WriterRect::new(100.0, 100.0, 500.0, 700.0));
        p.parent(Ref::new(2));
    }
    let mut sess = Session::open_with_limits(pdf.finish(), Limits::standalone(), "cb.pdf".to_string()).unwrap();
    // Crop left 25% of visible 400x600 region -> new CropBox x0 = 200, width = 300!
    sess.organize_crop_rect(0.25, 0.0, 1.0, 1.0).unwrap();
    assert!(sess.sync_live_document().unwrap());
    let info1 = sess.document().page_info(0).unwrap();
    assert!(
        (info1.width - 300.0).abs() < 1.0 && (info1.height - 600.0).abs() < 1.0,
        "left 25% crop of [100..500] must yield width 300 (x0=200), got {}x{}",
        info1.width,
        info1.height
    );
    // Now rotate view 90° CW: displayed size is 600x300 (height=300, width=600).
    // Cropping left 50% of displayed 90°-rotated view trims 300pt along PDF Y -> PDF height 600 -> 300!
    sess.set_rotation(90);
    sess.organize_crop_rect(0.5, 0.0, 1.0, 1.0).unwrap();
    assert!(sess.sync_live_document().unwrap());
    let info2 = sess.document().page_info(0).unwrap();
    assert!(
        (info2.width - 300.0).abs() < 1.0 && (info2.height - 300.0).abs() < 1.0,
        "50% left crop under 90° view rotation must crop PDF Y from 600 to 300, got {}x{}",
        info2.width,
        info2.height
    );
    sess.set_rotation(0);

    // 2. Atomic merge rollback: valid PDF followed by corrupt image bytes -> ZERO pages inserted
    //    and both items remain intact in `merge_queue`!
    let make_multi = |widths: &[f32]| -> Vec<u8> {
        let mut p = Pdf::new();
        p.catalog(Ref::new(1)).pages(Ref::new(2));
        let kids: Vec<Ref> = (0..widths.len()).map(|i| Ref::new(3 + i as i32)).collect();
        p.pages(Ref::new(2)).kids(kids.iter().copied()).count(kids.len() as i32);
        for (i, &w) in widths.iter().enumerate() {
            let mut pg = p.page(kids[i]);
            pg.media_box(WriterRect::new(0.0, 0.0, w, 400.0));
            pg.parent(Ref::new(2));
        }
        p.finish()
    };
    let five_pager = make_multi(&[110.0, 220.0, 330.0, 440.0, 550.0]);
    sess.merge_queue_add(MergeQueueItem {
        label: "Subset.pdf".to_string(),
        bytes: Arc::from(five_pager.clone()),
        password: String::new(),
        pages: Some(vec![1, 2]),
        source_path: None,
    })
    .unwrap();
    sess.merge_queue_add(MergeQueueItem {
        label: "Broken.png".to_string(),
        bytes: Arc::from(b"NOT_A_VALID_IMAGE".to_vec()),
        password: String::new(),
        pages: None,
        source_path: None,
    })
    .unwrap();
    let before_count = sess.edit_session().page_count();
    let before_rev = sess.edit_session().revision();
    assert!(sess.merge_queue_apply(before_count).is_err());
    assert_eq!(sess.edit_session().page_count(), before_count, "failed merge must not partially mutate document");
    assert_eq!(sess.edit_session().revision(), before_rev, "failed merge must not bump revision");
    assert_eq!(sess.merge_queue().len(), 2, "failed merge must restore entire queue without loss");

    // Remove the broken item, then apply -> inserts ONLY selected pages [1, 2] (widths 220 & 330)
    // AND emits an automatic top-level bookmark `"Subset.pdf"`!
    assert!(sess.merge_queue_remove(1));
    assert_eq!(sess.merge_queue_apply(before_count).unwrap(), 2);
    let saved = sess.save_edited_bytes(SaveMode::Compact).unwrap();
    let reopened = wathaeq_core::Document::open(saved, Limits::standalone()).unwrap();
    assert_eq!(reopened.page_count(), 3);
    assert!((reopened.page_info(1).unwrap().width - 220.0).abs() < 1.0);
    assert!((reopened.page_info(2).unwrap().width - 330.0).abs() < 1.0);
    assert!(
        reopened.outline().iter().any(|o| o.title == "Subset.pdf" && o.page == Some(1)),
        "ordered merge must emit automatic top-level bookmark pointing at merged start page: {:?}",
        reopened.outline()
    );

    // 3. Aggregate merge queue memory cap (`4 * max_input_bytes`) rejects over-budget enqueue!
    let mut small_lim = Limits::standalone();
    small_lim.max_input_bytes = 2048;
    let base_small = make_multi(&[200.0]);
    let mut cap_sess = Session::open_with_limits(base_small, small_lim, "cap.pdf".to_string()).unwrap();
    let chunk = Arc::<[u8]>::from(vec![0u8; 2000]);
    for i in 0..4 {
        cap_sess
            .merge_queue_add(MergeQueueItem {
                label: format!("f{i}.bin"),
                bytes: Arc::clone(&chunk),
                password: String::new(),
                pages: None,
                source_path: None,
            })
            .unwrap();
    }
    let over = cap_sess.merge_queue_add(MergeQueueItem {
        label: "overflow.bin".to_string(),
        bytes: chunk,
        password: String::new(),
        pages: None,
        source_path: None,
    });
    assert!(
        matches!(over, Err(Error::BudgetExceeded(_))),
        "5th 2000-byte item exceeds 4*2048 aggregate queue cap, got {over:?}"
    );

    // 4. Truncated document MUST reject overlay mutations before mutating revision/dirty!
    let mut trunc_lim = Limits::standalone();
    trunc_lim.max_pages = 1;
    let mut trunc_sess =
        Session::open_with_limits(five_pager, trunc_lim, "trunc.pdf".to_string()).unwrap();
    let rev0 = trunc_sess.edit_session().revision();
    assert!(matches!(
        trunc_sess.organize_apply_watermark("NOPE".to_string(), 0.3, 0, false, false),
        Err(Error::BudgetExceeded(_))
    ));
    assert!(matches!(
        trunc_sess.organize_apply_bates("NO-".to_string(), 1),
        Err(Error::BudgetExceeded(_))
    ));
    assert_eq!(trunc_sess.edit_session().revision(), rev0);
    assert!(!trunc_sess.edit_session().is_dirty());

    // 5. Round 6 (P2-13): Queue admission enforces cumulative page-count cap AND counts retained
    //    selection vectors in `merge_queue_bytes()`.
    let mut page_lim = Limits::standalone();
    page_lim.max_pages = 4;
    let mut p_sess =
        Session::open_with_limits(make_multi(&[200.0]), page_lim, "p.pdf".to_string()).unwrap();
    // Base has 1 page. Adding 2 pages brings total to 3 <= 4 (accepted).
    p_sess
        .merge_queue_add(MergeQueueItem {
            label: "a.pdf".to_string(),
            bytes: Arc::from(vec![1u8; 16]),
            password: String::new(),
            pages: Some(vec![0, 1]),
            source_path: None,
        })
        .unwrap();
    assert_eq!(
        p_sess.merge_queue_bytes(),
        16 + 2 * std::mem::size_of::<usize>(),
        "merge_queue_bytes must include retained selection-vector memory"
    );
    // Adding another 2 pages brings cumulative total to 1 + 2 + 2 = 5 > 4 -> rejected AT ADMISSION!
    let over_pages = p_sess.merge_queue_add(MergeQueueItem {
        label: "b.pdf".to_string(),
        bytes: Arc::from(vec![2u8; 16]),
        password: String::new(),
        pages: Some(vec![0, 1]),
        source_path: None,
    });
    assert!(
        matches!(over_pages, Err(Error::BudgetExceeded(_))),
        "cumulative queued pages > max_pages must reject at admission, got {over_pages:?}"
    );
    assert_eq!(p_sess.merge_queue().len(), 1);
}

#[test]
fn session_annotations_highlight_notes_replies_filter_undo_and_export() {
    use wathaeq_core::{read_annotations, AnnotationKind, Document, SaveMode};

    let mut pdf = Pdf::new();
    pdf.catalog(Ref::new(1)).pages(Ref::new(2));
    pdf.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    {
        let mut p = pdf.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 400.0, 300.0));
        p.parent(Ref::new(2));
        p.contents(Ref::new(4));
        p.resources().fonts().pair(Name(b"F1"), Ref::new(5));
    }
    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 14.0);
    c.next_line(30.0, 250.0);
    c.show(Str(b"Important Clause"));
    c.end_text();
    pdf.stream(Ref::new(4), &c.finish());
    pdf.type1_font(Ref::new(5)).base_font(Name(b"Helvetica"));

    let mut sess = Session::open_with_limits(pdf.finish(), Limits::standalone(), "ann.pdf".to_string())
        .expect("open");
    sess.select_all(0);
    let hl_id = sess
        .markup_selection(AnnotationKind::Highlight, 0, "ملاحظة مهمة")
        .expect("highlight selection");
    let note_id = sess
        .add_note_or_reply(0, 200.0, 80.0, "ملاحظة لاصقة عربية", "", "كاتب")
        .expect("add note");
    let _reply_id = sess
        .add_note_or_reply(0, 0.0, 0.0, "رد على الملاحظة", &note_id, "مراجع")
        .expect("add reply");

    assert_eq!(sess.comment_entries().len(), 3);

    // Filter comments by Arabic substring (thread keeps matching parent + its replies)
    sess.set_comment_filter("لاصقة".to_string());
    assert_eq!(sess.comment_entries().len(), 2);
    sess.set_comment_filter("مهمة".to_string());
    assert_eq!(sess.comment_entries().len(), 1);
    sess.set_comment_filter(String::new());
    assert_eq!(sess.comment_entries().len(), 3);

    // Export Markdown summary in Arabic
    let md = sess.export_comments_summary(true);
    assert!(md.contains("ملاحظة لاصقة عربية"));
    assert!(md.contains("رد على الملاحظة"));

    // Incremental save round-trips all 3 annotations
    let saved = sess.save_edited_bytes(SaveMode::Incremental).expect("save inc");
    let reopened = Document::open(saved, Limits::standalone()).expect("reopen");
    assert_eq!(read_annotations(&reopened).len(), 3);

    // Undo / redo removes and restores reply 1 step at a time
    assert!(sess.organize_undo());
    assert_eq!(sess.comment_entries().len(), 2);
    assert!(sess.organize_redo());
    assert_eq!(sess.comment_entries().len(), 3);

    // Delete highlight
    assert!(sess.delete_comment(&hl_id).unwrap());
    assert_eq!(sess.comment_entries().len(), 2);
}
