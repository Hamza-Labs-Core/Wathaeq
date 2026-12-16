// SPDX-License-Identifier: MPL-2.0
//! Rasterization, cancellation, pixel-budget, rotation, and night-paper tests for `wathaeq-render`.

use pdf_writer::{Content, Name, Pdf, Rect as WriterRect, Ref, Str};
use std::sync::atomic::AtomicBool;
use wathaeq_core::{Document, Error, Limits};
use wathaeq_render::{render_checked, PartialReason, RenderOptions};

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
    // Draw a crisp dark banner rectangle and text.
    c.set_fill_rgb(0.08, 0.46, 0.71);
    c.rect(20.0, 130.0, 360.0, 50.0);
    c.fill_nonzero();
    c.set_fill_rgb(0.0, 0.0, 0.0);
    c.begin_text();
    c.set_font(Name(b"F1"), 20.0);
    c.next_line(24.0, 80.0);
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
    assert_eq!(rendered.rgba.len(), 800 * 400 * 4);

    // Must contain non-white pixels (the blue banner and black text).
    let non_white = rendered
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[0] < 240 || px[1] < 240 || px[2] < 240)
        .count();
    assert!(non_white > 10_000, "expected drawn banner and text, got {non_white} pixels");

    let png = rendered.to_png().expect("valid PNG bytes");
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
}

#[test]
fn render_checked_supports_rotation_and_night_paper_inversion() {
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
    // Corner background pixel (was white 255) should now be dark charcoal (~28).
    assert!(night.rgba[0] < 50 && night.rgba[1] < 50 && night.rgba[2] < 50);
}

#[test]
fn render_checked_respects_cancellation_and_pixel_budget() {
    let mut limits = Limits::attachment();
    limits.max_render_pixels = 20_000;
    let doc = Document::open(sample_pdf(), limits).unwrap();

    let cancelled = AtomicBool::new(true);
    let err = render_checked(&doc, 0, 1.0, RenderOptions::default(), &cancelled).unwrap_err();
    assert_eq!(err, Error::Cancelled);

    let active = AtomicBool::new(false);
    let clamped = render_checked(&doc, 0, 4.0, RenderOptions::default(), &active).unwrap();
    assert!(clamped.partial);
    assert!(clamped.reasons.contains(&PartialReason::PixelBudgetClamped));
    assert!((clamped.width as usize) * (clamped.height as usize) <= 21_000);
}
