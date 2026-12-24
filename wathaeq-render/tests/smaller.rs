// SPDX-License-Identifier: MPL-2.0
//! Photos of a smaller copy, as they are drawn.
use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref};
use std::sync::atomic::AtomicBool;
use wathaeq_core::{Document, EditSession, Limits};
use wathaeq_render::{render_checked, RenderOptions};

/// One page with a photo of 1200 x 900 pixels, five inches wide.
fn page_with_photo(gray: bool) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let [catalog, pages, page, content, photo] = [1, 2, 3, 4, 5].map(Ref::new);
    pdf.catalog(catalog).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    let mut p = pdf.page(page);
    p.media_box(Rect::new(0.0, 0.0, 400.0, 300.0));
    p.parent(pages);
    p.contents(content);
    p.resources().x_objects().pair(Name(b"P"), photo);
    p.finish();
    let mut c = Content::new();
    c.transform([360.0, 0.0, 0.0, 270.0, 20.0, 15.0]);
    c.x_object(Name(b"P"));
    pdf.stream(content, &c.finish());

    let mut noise = 7u32;
    let mut pixels = Vec::new();
    for y in 0..900u32 {
        for x in 0..1200u32 {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let add = noise >> 29;
            pixels.push((x / 6 + add) as u8);
            if !gray {
                pixels.push((y / 4 + add) as u8);
                pixels.push(((x + y) / 9 + add) as u8);
            }
        }
    }
    let mut image = pdf.image_xobject(photo, &pixels);
    image.width(1200).height(900).bits_per_component(8);
    if gray {
        image.color_space().device_gray();
    } else {
        image.color_space().device_rgb();
    }
    image.finish();
    pdf.finish()
}

#[test]
fn photos_with_less_detail_look_the_same() {
    let go = AtomicBool::new(false);
    let drawn = |bytes: Vec<u8>| {
        let doc = Document::open(bytes, Limits::standalone()).unwrap();
        render_checked(&doc, 0, 1.0, RenderOptions::default(), &go).unwrap()
    };
    for (gray, colours) in [
        (true, b"/DeviceGray".as_slice()),
        (false, b"/DeviceRGB".as_slice()),
    ] {
        let before = page_with_photo(gray);
        let edit = EditSession::open(before.clone(), Limits::standalone()).unwrap();
        let new = edit.smaller(false, &go, &mut |_| {}).unwrap();
        assert_eq!(new.pictures, 1);
        // Gray stays gray.
        assert!(new.bytes.windows(colours.len()).any(|w| w == colours));
        let (old, new) = (drawn(before), drawn(new.bytes));
        assert_eq!((old.width, old.height), (new.width, new.height));
        assert!(!new.partial);
        let apart: u64 = old
            .rgba
            .iter()
            .zip(new.rgba.iter())
            .map(|(a, b)| u64::from(a.abs_diff(*b)))
            .sum();
        let mean = apart as f64 / old.rgba.len() as f64;
        assert!(mean < 2.0, "gray {gray}: {mean}");
    }
}
