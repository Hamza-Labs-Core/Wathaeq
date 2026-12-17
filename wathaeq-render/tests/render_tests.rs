// SPDX-License-Identifier: MPL-2.0
//! Rasterization, cancellation, hard pixel-budget, rotation, and night-paper tests for `wathaeq-render`.

use pdf_writer::{Content, Name, Pdf, Rect as WriterRect, Ref, Str};
use std::sync::atomic::AtomicBool;
use wathaeq_core::{Document, Error, Limits};
use wathaeq_render::{render_checked, PartialReason, RenderOptions, Rendered};

fn sample_pdf() -> Vec<u8> {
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
        p.media_box(WriterRect::new(0.0, 0.0, 400.0, 200.0));
        p.parent(pages);
        p.contents(content);
        p.resources().fonts().pair(Name(b"F1"), font);
    }

    let mut c = Content::new();
    // Draw a crisp blue banner rectangle, a solid pure black square, and text.
    c.set_fill_rgb(0.08, 0.46, 0.71);
    c.rect(20.0, 130.0, 360.0, 50.0);
    c.fill_nonzero();
    c.set_fill_rgb(0.0, 0.0, 0.0);
    c.rect(20.0, 20.0, 30.0, 30.0);
    c.fill_nonzero();
    c.begin_text();
    c.set_font(Name(b"F1"), 20.0);
    c.next_line(60.0, 80.0);
    c.show(Str(b"Wathaeq Pure-Rust PDF Viewer"));
    c.end_text();
    pdf.stream(content, &c.finish());

    pdf.finish()
}

#[test]
fn render_checked_draws_non_blank_page_and_encodes_png() {
    let doc = Document::open(sample_pdf(), Limits::attachment()).unwrap();
    let cancel = AtomicBool::new(false);
    let rendered = render_checked(&doc, 0, 2.0, RenderOptions::default(), &cancel).unwrap();

    assert_eq!(rendered.width, 800);
    assert_eq!(rendered.height, 400);
    assert!(!rendered.partial);
    assert!(!rendered.resolution_clamped);
    assert_eq!(rendered.rgba.len(), 800 * 400 * 4);

    // Must contain non-white pixels (the blue banner, black box, and black text).
    let non_white = rendered
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[0] < 240 || px[1] < 240 || px[2] < 240)
        .count();
    assert!(
        non_white > 10_000,
        "expected drawn banner and text, got {non_white} pixels"
    );

    let png = rendered.to_png().expect("valid PNG bytes");
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

    // Guard: corrupted RGBA buffer length must return Err instead of panicking.
    let bad = Rendered {
        width: 10,
        height: 10,
        rgba: vec![0; 12],
        partial: false,
        resolution_clamped: false,
        reasons: Vec::new(),
    };
    assert!(bad.to_png().is_err());
}

#[test]
fn render_checked_supports_rotation_and_exact_night_paper_endpoints() {
    let doc = Document::open(sample_pdf(), Limits::attachment()).unwrap();
    let cancel = AtomicBool::new(false);

    let rotated = render_checked(
        &doc,
        0,
        1.0,
        RenderOptions {
            rotation: 90,
            invert_paper: false,
        },
        &cancel,
    )
    .unwrap();
    assert_eq!(rotated.width, 200);
    assert_eq!(rotated.height, 400);

    let night = render_checked(
        &doc,
        0,
        1.0,
        RenderOptions {
            rotation: 0,
            invert_paper: true,
        },
        &cancel,
    )
    .unwrap();
    // Pure white corner background pixel must map to exact warm charcoal (28, 30, 29).
    assert_eq!(&night.rgba[0..4], &[28, 30, 29, 255]);

    // Pure black square at PDF (20..50, 20..50) -> top-left y=150..180, x=20..50 (sample 35, 165)
    // must map to exact soft off-white (232, 231, 227).
    let black_idx = (165 * night.width as usize + 35) * 4;
    assert_eq!(&night.rgba[black_idx..black_idx + 4], &[232, 231, 227, 255]);
}

#[test]
fn render_checked_enforces_exact_pixel_ceiling_cancellation_and_rejects_bad_scale() {
    let mut limits = Limits::attachment();
    limits.max_render_pixels = 20_000;
    let doc = Document::open(sample_pdf(), limits).unwrap();

    let cancelled = AtomicBool::new(true);
    let err = render_checked(&doc, 0, 1.0, RenderOptions::default(), &cancelled).unwrap_err();
    assert_eq!(err, Error::Cancelled);

    let active = AtomicBool::new(false);
    // Reject NaN, infinite, and non-positive scales cleanly.
    for bad_scale in [f32::NAN, f32::INFINITY, 0.0, -1.5] {
        assert!(
            render_checked(&doc, 0, bad_scale, RenderOptions::default(), &active).is_err(),
            "expected error for scale {bad_scale}"
        );
    }

    // Hard pixel cap: width * height MUST NOT exceed configured 20,000 pixels,
    // and resolution clamping alone must NOT raise content-missing `partial`.
    let clamped = render_checked(&doc, 0, 4.0, RenderOptions::default(), &active).unwrap();
    assert!(clamped.resolution_clamped);
    assert!(!clamped.partial);
    assert!(clamped.reasons.contains(&PartialReason::PixelBudgetClamped));
    assert!(
        (clamped.width as usize) * (clamped.height as usize) <= 20_000,
        "exceeded exact ceiling: {}x{} = {}",
        clamped.width,
        clamped.height,
        (clamped.width as usize) * (clamped.height as usize)
    );

    // Even a tiny pixel budget (500 px) on a 400x200 page must NOT be overridden by a 0.1 scale floor.
    let mut tiny = Limits::attachment();
    tiny.max_render_pixels = 500;
    let doc_tiny = Document::open(sample_pdf(), tiny).unwrap();
    let tiny_r = render_checked(&doc_tiny, 0, 1.0, RenderOptions::default(), &active).unwrap();
    assert!(
        (tiny_r.width as usize) * (tiny_r.height as usize) <= 500,
        "0.1 floor must not override pixel budget: {}x{}",
        tiny_r.width,
        tiny_r.height
    );
}

#[test]
fn render_checked_enforces_op_budget_and_image_pixel_budget() {
    let active = AtomicBool::new(false);

    // 1. Page exceeding max_ops_per_page triggers PartialReason::OpBudget cleanly.
    let mut op_lim = Limits::attachment();
    op_lim.max_ops_per_page = 3;
    let doc_ops = Document::open(sample_pdf(), op_lim).unwrap();
    let r_ops = render_checked(&doc_ops, 0, 1.0, RenderOptions::default(), &active).unwrap();
    assert!(r_ops.partial);
    assert!(r_ops.reasons.contains(&PartialReason::OpBudget));

    // 2. Page referencing an Image XObject declaring 10,000x10,000 pixels triggers ImageTooLarge.
    let mut pdf = Pdf::new();
    pdf.catalog(Ref::new(1)).pages(Ref::new(2));
    pdf.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    {
        let mut p = pdf.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 200.0, 200.0));
        p.parent(Ref::new(2));
        p.contents(Ref::new(4));
        p.resources().x_objects().pair(Name(b"Im1"), Ref::new(5));
    }
    pdf.stream(Ref::new(4), b"");
    {
        let mut img = pdf.stream(Ref::new(5), &[0u8; 4]);
        img.pair(Name(b"Type"), Name(b"XObject"));
        img.pair(Name(b"Subtype"), Name(b"Image"));
        img.pair(Name(b"Width"), 10_000i32);
        img.pair(Name(b"Height"), 10_000i32);
        img.pair(Name(b"ColorSpace"), Name(b"DeviceGray"));
        img.pair(Name(b"BitsPerComponent"), 8i32);
    }
    let doc_img = Document::open(pdf.finish(), Limits::attachment()).unwrap();
    let r_img = render_checked(&doc_img, 0, 1.0, RenderOptions::default(), &active).unwrap();
    assert!(r_img.partial);
    assert!(r_img.reasons.contains(&PartialReason::ImageTooLarge));
}
