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
            ..Default::default()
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
            ..Default::default()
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

    // 2. Page DRAWING an Image XObject declaring 10,000x10,000 pixels triggers ImageTooLarge,
    //    while an UNUSED oversized image in shared /Resources must NOT blank a page that never draws it.
    let mut pdf = Pdf::new();
    pdf.catalog(Ref::new(1)).pages(Ref::new(2));
    pdf.pages(Ref::new(2))
        .kids([Ref::new(3), Ref::new(6)])
        .count(2);
    {
        let mut p = pdf.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 200.0, 200.0));
        p.parent(Ref::new(2));
        p.contents(Ref::new(4));
        p.resources().x_objects().pair(Name(b"Im1"), Ref::new(5));
    }
    pdf.stream(Ref::new(4), b"/Im1 Do");
    {
        // Page 2 shares the same oversized image in /Resources, but never draws it!
        let mut p2 = pdf.page(Ref::new(6));
        p2.media_box(WriterRect::new(0.0, 0.0, 200.0, 200.0));
        p2.parent(Ref::new(2));
        p2.contents(Ref::new(7));
        p2.resources().x_objects().pair(Name(b"Im1"), Ref::new(5));
    }
    pdf.stream(Ref::new(7), b"0 0 0 rg 10 10 40 40 re f");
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

    let r_unused = render_checked(&doc_img, 1, 1.0, RenderOptions::default(), &active).unwrap();
    assert!(
        !r_unused.partial,
        "unused oversized image in shared /Resources must NOT blank page 2"
    );
}

#[test]
fn render_preflight_catches_inherited_resources_form_amplification_depth_revisit_inline_image_and_rot90_alignment(
) {
    let active = AtomicBool::new(false);

    // 1. Inherited /Resources from parent /Pages node: leaf page has NO /Resources of its own,
    //    yet drawing /ImBig Do must still catch ImageTooLarge!
    let mut inh = Pdf::new();
    inh.catalog(Ref::new(1)).pages(Ref::new(2));
    {
        let mut pages = inh.pages(Ref::new(2));
        pages.kids([Ref::new(3)]).count(1);
        pages
            .insert(Name(b"Resources"))
            .dict()
            .insert(Name(b"XObject"))
            .dict()
            .pair(Name(b"ImBig"), Ref::new(5));
    }
    {
        let mut p = inh.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 200.0, 200.0));
        p.parent(Ref::new(2));
        p.contents(Ref::new(4));
    }
    inh.stream(Ref::new(4), b"/ImBig Do");
    {
        let mut img = inh.stream(Ref::new(5), &[0u8; 4]);
        img.pair(Name(b"Type"), Name(b"XObject"));
        img.pair(Name(b"Subtype"), Name(b"Image"));
        img.pair(Name(b"Width"), 10_000i32);
        img.pair(Name(b"Height"), 10_000i32);
        img.pair(Name(b"ColorSpace"), Name(b"DeviceGray"));
        img.pair(Name(b"BitsPerComponent"), 8i32);
    }
    let doc_inh = Document::open(inh.finish(), Limits::attachment()).unwrap();
    let r_inh = render_checked(&doc_inh, 0, 1.0, RenderOptions::default(), &active).unwrap();
    assert!(r_inh.partial);
    assert!(
        r_inh.reasons.contains(&PartialReason::ImageTooLarge),
        "inherited /Resources oversized image must be caught: {:?}",
        r_inh.reasons
    );

    // 2. Form XObject op multiplication: Form F1 has 10 ops, invoked 25 times -> 250+ ops > limit 100.
    let mut amp = Pdf::new();
    amp.catalog(Ref::new(1)).pages(Ref::new(2));
    amp.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    {
        let mut p = amp.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 200.0, 200.0));
        p.parent(Ref::new(2));
        p.contents(Ref::new(4));
        p.resources().x_objects().pair(Name(b"F1"), Ref::new(5));
    }
    let mut calls = String::new();
    for _ in 0..25 {
        calls.push_str("/F1 Do\n");
    }
    amp.stream(Ref::new(4), calls.as_bytes());
    {
        let mut f1 = amp.stream(
            Ref::new(5),
            b"0 0 m 1 1 l 2 2 l 3 3 l 4 4 l 5 5 l 6 6 l 7 7 l 8 8 l S",
        );
        f1.pair(Name(b"Type"), Name(b"XObject"));
        f1.pair(Name(b"Subtype"), Name(b"Form"));
        f1.insert(Name(b"BBox")).array().items([0i32, 0, 10, 10]);
        f1.insert(Name(b"Resources")).dict();
    }
    let mut amp_lim = Limits::attachment();
    amp_lim.max_ops_per_page = 100;
    let doc_amp = Document::open(amp.finish(), amp_lim).unwrap();
    let r_amp = render_checked(&doc_amp, 0, 1.0, RenderOptions::default(), &active).unwrap();
    assert!(r_amp.partial);
    assert!(
        r_amp.reasons.contains(&PartialReason::OpBudget),
        "Form XObject Do amplification must trigger OpBudget: {:?}",
        r_amp.reasons
    );

    // 3. Form XObject deeper-revisit depth check:
    //    `max_xobject_depth = 3`.
    //    Page calls `/Sub Do` (depth 1 -> `/Leaf` depth 2 -> ok), THEN calls `/D1 Do` (1) ->
    //    `/D2 Do` (2) -> `/Sub Do` (3) -> `/Leaf` (4 > 3 -> MUST flag XObjectDepth!).
    let mut rev = Pdf::new();
    rev.catalog(Ref::new(1)).pages(Ref::new(2));
    rev.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    {
        let mut p = rev.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 200.0, 200.0));
        p.parent(Ref::new(2));
        p.contents(Ref::new(4));
        let mut res = p.resources();
        let mut x = res.x_objects();
        x.pair(Name(b"Sub"), Ref::new(5));
        x.pair(Name(b"D1"), Ref::new(7));
    }
    rev.stream(Ref::new(4), b"/Sub Do /D1 Do");
    {
        let mut sub = rev.stream(Ref::new(5), b"/Leaf Do");
        sub.pair(Name(b"Type"), Name(b"XObject"));
        sub.pair(Name(b"Subtype"), Name(b"Form"));
        sub.insert(Name(b"BBox")).array().items([0i32, 0, 10, 10]);
        sub.insert(Name(b"Resources"))
            .dict()
            .insert(Name(b"XObject"))
            .dict()
            .pair(Name(b"Leaf"), Ref::new(6));
    }
    {
        let mut leaf = rev.stream(Ref::new(6), b"q Q");
        leaf.pair(Name(b"Type"), Name(b"XObject"));
        leaf.pair(Name(b"Subtype"), Name(b"Form"));
        leaf.insert(Name(b"BBox")).array().items([0i32, 0, 10, 10]);
        leaf.insert(Name(b"Resources")).dict();
    }
    {
        let mut d1 = rev.stream(Ref::new(7), b"/D2 Do");
        d1.pair(Name(b"Type"), Name(b"XObject"));
        d1.pair(Name(b"Subtype"), Name(b"Form"));
        d1.insert(Name(b"BBox")).array().items([0i32, 0, 10, 10]);
        d1.insert(Name(b"Resources"))
            .dict()
            .insert(Name(b"XObject"))
            .dict()
            .pair(Name(b"D2"), Ref::new(8));
    }
    {
        let mut d2 = rev.stream(Ref::new(8), b"/Sub Do");
        d2.pair(Name(b"Type"), Name(b"XObject"));
        d2.pair(Name(b"Subtype"), Name(b"Form"));
        d2.insert(Name(b"BBox")).array().items([0i32, 0, 10, 10]);
        d2.insert(Name(b"Resources"))
            .dict()
            .insert(Name(b"XObject"))
            .dict()
            .pair(Name(b"Sub"), Ref::new(5));
    }
    let mut depth_lim = Limits::attachment();
    depth_lim.max_xobject_depth = 3;
    let doc_rev = Document::open(rev.finish(), depth_lim).unwrap();
    let r_rev = render_checked(&doc_rev, 0, 1.0, RenderOptions::default(), &active).unwrap();
    assert!(r_rev.partial);
    assert!(
        r_rev.reasons.contains(&PartialReason::XObjectDepth),
        "deeper revisit of memoized Form XObject must trigger XObjectDepth: {:?}",
        r_rev.reasons
    );

    // 4. Inline image (BI/ID) exceeding max_image_pixels triggers ImageTooLarge.
    let mut inl = Pdf::new();
    inl.catalog(Ref::new(1)).pages(Ref::new(2));
    inl.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    {
        let mut p = inl.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 200.0, 200.0));
        p.parent(Ref::new(2));
        p.contents(Ref::new(4));
    }
    inl.stream(
        Ref::new(4),
        b"BI /W 10000 /H 10000 /CS /G /BPC 8 ID \x00\x00\x00\x00 EI",
    );
    let doc_inl = Document::open(inl.finish(), Limits::attachment()).unwrap();
    let r_inl = render_checked(&doc_inl, 0, 1.0, RenderOptions::default(), &active).unwrap();
    assert!(r_inl.partial);
    assert!(r_inl.reasons.contains(&PartialReason::ImageTooLarge));

    // 5. Built-in /Rotate 90 glyph boxes align directly with rendered dark pixels!
    let mut rot_pdf = Pdf::new();
    rot_pdf.catalog(Ref::new(1)).pages(Ref::new(2));
    rot_pdf.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    rot_pdf
        .type1_font(Ref::new(5))
        .base_font(Name(b"Helvetica"));
    {
        let mut p = rot_pdf.page(Ref::new(3));
        p.media_box(WriterRect::new(0.0, 0.0, 400.0, 300.0));
        p.rotate(90);
        p.parent(Ref::new(2));
        p.contents(Ref::new(4));
        p.resources().fonts().pair(Name(b"F1"), Ref::new(5));
    }
    let mut rc = Content::new();
    rc.begin_text();
    rc.set_font(Name(b"F1"), 24.0);
    rc.next_line(60.0, 200.0);
    rc.show(Str(b"MMMM"));
    rc.end_text();
    rot_pdf.stream(Ref::new(4), &rc.finish());

    let doc_rot = Document::open(rot_pdf.finish(), Limits::attachment()).unwrap();
    let pt = doc_rot.page_text(0).unwrap();
    let rendered = render_checked(&doc_rot, 0, 1.0, RenderOptions::default(), &active).unwrap();
    assert_eq!(rendered.width, 300);
    assert_eq!(rendered.height, 400);
    let rects = pt.selection_rects(0..pt.text.len());
    assert_eq!(rects.len(), 1);
    let r = rects[0];
    let x0 = (r.x.floor().max(0.0) as usize).min(rendered.width as usize - 1);
    let y0 = (r.y.floor().max(0.0) as usize).min(rendered.height as usize - 1);
    let x1 = ((r.x + r.w).ceil() as usize).min(rendered.width as usize);
    let y1 = ((r.y + r.h).ceil() as usize).min(rendered.height as usize);
    let mut dark_pixels = 0usize;
    for y in y0..y1 {
        for x in x0..x1 {
            let idx = (y * rendered.width as usize + x) * 4;
            if rendered.rgba[idx] < 200 {
                dark_pixels += 1;
            }
        }
    }
    assert!(
        dark_pixels > 50,
        "rotated glyph selection rect {r:?} must align with rendered ink pixels (got {dark_pixels})"
    );
}

#[test]
fn export_pages_to_png_jpeg_webp_with_transparent_bg_and_grayscale() {
    use wathaeq_core::{decode_image, ImageFormat, MergeInput, PageSize};
    use wathaeq_render::{export_pages_to_images, ImageExportOptions};

    let doc = Document::open(sample_pdf(), Limits::standalone()).unwrap();
    let cancel = AtomicBool::new(false);

    // 1. Transparent PNG at 72 DPI
    let pngs = export_pages_to_images(
        &doc,
        Some(&[0]),
        ImageExportOptions {
            format: ImageFormat::Png,
            dpi: 72,
            transparent_bg: true,
            ..Default::default()
        },
        &cancel,
    )
    .expect("export transparent PNG");
    assert_eq!(pngs.len(), 1);
    let dec_png = decode_image(&pngs[0].bytes, Limits::standalone()).expect("decode exported PNG");
    assert_eq!(dec_png.width, 400);
    assert_eq!(dec_png.height, 200);
    let alpha = dec_png
        .alpha
        .as_ref()
        .expect("transparent background must carry alpha channel");
    assert_eq!(alpha[0], 0, "corner pixel must be fully transparent");

    // 2. JPEG export -> re-embed into a PDF via merge_sources and render via hayro (verifies full JFIF / zune-jpeg compliance!)
    let jpgs = export_pages_to_images(
        &doc,
        Some(&[0]),
        ImageExportOptions {
            format: ImageFormat::Jpeg,
            dpi: 72,
            jpeg_quality: 90,
            ..Default::default()
        },
        &cancel,
    )
    .expect("export JPEG");
    assert_eq!(jpgs[0].format, ImageFormat::Jpeg);
    let merged_jpg_pdf = wathaeq_core::merge_sources(
        &[MergeInput::Image {
            bytes: &jpgs[0].bytes,
            page_size: PageSize::Custom(400.0, 200.0),
            margin_pt: 0.0,
            bookmark_title: "JPEG Roundtrip".to_string(),
        }],
        Limits::standalone(),
    )
    .expect("embed exported JPEG in PDF");
    let jpg_doc = Document::open(merged_jpg_pdf, Limits::standalone()).expect("open JPEG PDF");
    let rendered_jpg = render_checked(&jpg_doc, 0, 1.0, RenderOptions::default(), &cancel)
        .expect("hayro/zune-jpeg must decode our pure-Rust JPEG cleanly");
    assert!(
        !rendered_jpg.partial,
        "pure-Rust JPEG must decode with zero warnings"
    );

    // 3. Lossless WebP + Grayscale export
    let webps = export_pages_to_images(
        &doc,
        Some(&[0]),
        ImageExportOptions {
            format: ImageFormat::WebP,
            dpi: 72,
            grayscale: true,
            ..Default::default()
        },
        &cancel,
    )
    .expect("export WebP");
    let dec_webp =
        decode_image(&webps[0].bytes, Limits::standalone()).expect("decode exported WebP");
    assert_eq!(dec_webp.width, 400);
    assert_eq!(dec_webp.height, 200);
    // Every pixel must be grayscale (R == G == B)
    for rgb in dec_webp.pixels.as_chunks::<3>().0 {
        assert_eq!(rgb[0], rgb[1]);
        assert_eq!(rgb[1], rgb[2]);
    }
}

/// Only the refused picture is missing, not the page around it.
#[test]
fn a_refused_picture_is_a_grey_box_on_a_readable_page() {
    let build = |own_image: bool, content: &[u8]| {
        let mut pdf = Pdf::new();
        pdf.catalog(Ref::new(1)).pages(Ref::new(2));
        pdf.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
        {
            let mut p = pdf.page(Ref::new(3));
            p.media_box(WriterRect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(Ref::new(2));
            p.contents(Ref::new(4));
            if own_image {
                p.resources().x_objects().pair(Name(b"Im1"), Ref::new(5));
            }
        }
        pdf.stream(Ref::new(4), content);
        if own_image {
            // Far more pixels than any page may hold.
            let mut img = pdf.stream(Ref::new(5), b"\0");
            img.pair(Name(b"Type"), Name(b"XObject"));
            img.pair(Name(b"Subtype"), Name(b"Image"));
            img.pair(Name(b"Width"), 60_000i32);
            img.pair(Name(b"Height"), 60_000i32);
            img.pair(Name(b"ColorSpace"), Name(b"DeviceGray"));
            img.pair(Name(b"BitsPerComponent"), 8i32);
        }
        Document::open(pdf.finish(), Limits::attachment()).unwrap()
    };
    let doc = build(
        true,
        b"0 0 0 rg 10 10 40 40 re f q 100 0 0 100 100 100 cm /Im1 Do Q",
    );
    let active = AtomicBool::new(false);
    for rotation in [0, 180] {
        let options = RenderOptions {
            rotation,
            ..RenderOptions::default()
        };
        // The second time comes from the copy made before.
        for _ in 0..2 {
            let shown = render_checked(&doc, 0, 1.0, options, &active).unwrap();
            assert!(shown.partial);
            let at = |x: usize, y: usize| {
                let (x, y) = if rotation == 0 {
                    (x, y)
                } else {
                    (199 - x, 199 - y)
                };
                shown.rgba[(y * shown.width as usize + x) * 4]
            };
            assert!(at(30, 170) < 10, "the black square is drawn");
            assert!(
                (200..230).contains(&at(150, 50)),
                "a grey box: {}",
                at(150, 50)
            );
            assert_eq!(at(100, 150), 255);
        }
    }
}

#[test]
fn view_overrides_change_pixels_without_leaking_into_export() {
    use wathaeq_core::LayerIntent;
    use wathaeq_render::{export_pages_to_images, ImageExportOptions};
    let drawing = "/OC /Plan BDC 0 0 0 rg 0 0 40 40 re f EMC";
    let mut bytes = String::from("%PDF-1.7\n");
    let mut xref = String::from("0000000000 65535 f \n");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [5 0 R] /D << /ON [5 0 R] >> >> >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 40 40] /Contents 4 0 R /Resources << /Properties << /Plan 5 0 R >> >> >>".into(),
        format!("<< /Length {} >>\nstream\n{drawing}\nendstream",drawing.len()),
        "<< /Type /OCG /Name (Plan) /Usage << /View << /ViewState /ON >> /Export << /ExportState /OFF >> >> >>".into(),
    ];
    for (i, obj) in objects.iter().enumerate() {
        xref += &format!("{:010} 00000 n \n", bytes.len());
        bytes += &format!("{} 0 obj\n{obj}\nendobj\n", i + 1);
    }
    bytes += &format!(
        "xref\n0 6\n{xref}trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        bytes.len()
    );
    let doc = Document::open(bytes.into_bytes(), Limits::standalone()).unwrap();
    let stop = AtomicBool::new(false);
    let render = |d: &Document| render_checked(d, 0, 1., RenderOptions::default(), &stop).unwrap();
    let off = doc
        .layer_snapshot(LayerIntent::View, &[(0, false)])
        .unwrap()
        .unwrap();
    let (dark, blank) = (render(&doc), render(&off));
    assert!(dark.rgba.as_chunks::<4>().0.iter().any(|p| p[0] < 20));
    assert!(blank.rgba.as_chunks::<4>().0.iter().all(|p| p[0] > 240));
    let opts = ImageExportOptions {
        dpi: 72,
        ..Default::default()
    };
    let exported = export_pages_to_images(&doc, None, opts, &stop).unwrap();
    assert_eq!(exported[0].bytes, blank.to_png().unwrap());
    assert_eq!(render(&doc).rgba, dark.rgba);
}
