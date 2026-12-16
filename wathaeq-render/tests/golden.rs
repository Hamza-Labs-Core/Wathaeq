// SPDX-License-Identifier: MPL-2.0
//! Pixel-accuracy, determinism, and PNG round-trip verification at 2 px/pt.

use pdf_writer::{Content, Name, Pdf, Rect as WriterRect, Ref, Str};
use std::sync::atomic::AtomicBool;
use wathaeq_core::{Document, Limits};
use wathaeq_render::{render_checked, RenderOptions};

fn build_branded_test_pdf() -> Vec<u8> {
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
        p.media_box(WriterRect::new(0.0, 0.0, 300.0, 200.0));
        p.parent(pages);
        p.contents(content);
        p.resources().fonts().pair(Name(b"F1"), font);
    }

    let mut c = Content::new();
    // Top blue band (#1676b6 -> RGB 22, 118, 182) in PDF coords y=140..190 (rendered top y=10..60)
    c.set_fill_rgb(22.0 / 255.0, 118.0 / 255.0, 182.0 / 255.0);
    c.rect(20.0, 140.0, 260.0, 50.0);
    c.fill_nonzero();

    // Teal-green badge (#16a38d -> RGB 22, 163, 141) in PDF coords y=80..120 (rendered top y=80..120)
    c.set_fill_rgb(22.0 / 255.0, 163.0 / 255.0, 141.0 / 255.0);
    c.rect(20.0, 80.0, 100.0, 40.0);
    c.fill_nonzero();

    // Black ink text in lower half
    c.set_fill_rgb(0.0, 0.0, 0.0);
    c.begin_text();
    c.set_font(Name(b"F1"), 16.0);
    c.next_line(24.0, 40.0);
    c.show(Str(b"Wathaeq Deterministic Render"));
    c.end_text();

    pdf.stream(content, &c.finish());
    pdf.finish()
}

fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let idx = ((y * width + x) * 4) as usize;
    [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
}

#[test]
fn golden_render_is_deterministic_color_accurate_and_png_roundtrips() {
    let doc = Document::open(build_branded_test_pdf(), Limits::attachment()).unwrap();
    let cancel = AtomicBool::new(false);

    let r1 = render_checked(&doc, 0, 2.0, RenderOptions::default(), &cancel).unwrap();
    let r2 = render_checked(&doc, 0, 2.0, RenderOptions::default(), &cancel).unwrap();

    assert_eq!(r1.width, 600);
    assert_eq!(r1.height, 400);
    assert!(!r1.partial);

    // Exact determinism across repeated renders (max channel delta == 0)
    let max_delta = r1
        .rgba
        .iter()
        .zip(r2.rgba.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert_eq!(max_delta, 0, "repeated renders must be bit-identical");

    // Sample corner margin -> crisp opaque white (255, 255, 255, 255)
    assert_eq!(pixel_at(&r1.rgba, r1.width, 4, 4), [255, 255, 255, 255]);

    // Sample interior of blue band at 2x scale: x=100, y=60 (PDF x=50, y=170)
    let blue = pixel_at(&r1.rgba, r1.width, 100, 60);
    assert!(
        blue[0].abs_diff(22) <= 4 && blue[1].abs_diff(118) <= 4 && blue[2].abs_diff(182) <= 4,
        "blue band color mismatch: {blue:?}"
    );

    // Sample interior of teal-green badge at 2x scale: x=100, y=200 (PDF x=50, y=100)
    let green = pixel_at(&r1.rgba, r1.width, 100, 200);
    assert!(
        green[0].abs_diff(22) <= 4 && green[1].abs_diff(163) <= 4 && green[2].abs_diff(141) <= 4,
        "teal badge color mismatch: {green:?}"
    );

    // Full PNG round-trip decode check via `image` crate
    let png_bytes = r1.to_png().expect("PNG encode");
    let decoded = image::load_from_memory(&png_bytes)
        .expect("PNG decode")
        .to_rgba8();
    assert_eq!(decoded.width(), r1.width);
    assert_eq!(decoded.height(), r1.height);
    assert_eq!(decoded.as_raw().as_slice(), r1.rgba.as_slice());
}
