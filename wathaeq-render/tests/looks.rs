// SPDX-License-Identifier: MPL-2.0
//! A small change is seen on a page with letters, and only the same scan is the same.

use pdf_writer::{Content, Filter, Finish, Name, Pdf, Rect, Ref, Str};
use std::sync::atomic::AtomicBool;
use wathaeq_core::{encode_jpeg, Document, Limits};
use wathaeq_render::looks::{differences, same, Difference, Sheet, FINE, QUICK};
use wathaeq_render::{render_checked, RenderCache, RenderOptions};

const WIDE: f32 = 300.0;
const HIGH: f32 = 220.0;

/// A page with `content`. `image` is a JPEG with its width and height.
fn page(content: Vec<u8>, image: Option<(Vec<u8>, i32, i32)>) -> Document {
    let mut pdf = Pdf::new();
    let [catalog, pages, page, stream, font, picture] = [1, 2, 3, 4, 5, 6].map(Ref::new);
    pdf.catalog(catalog).pages(pages);
    pdf.pages(pages).kids([page]).count(1);
    pdf.type1_font(font).base_font(Name(b"Helvetica"));
    let mut p = pdf.page(page);
    p.media_box(Rect::new(0.0, 0.0, WIDE, HIGH))
        .parent(pages)
        .contents(stream);
    let mut resources = p.resources();
    resources.fonts().pair(Name(b"F1"), font);
    if image.is_some() {
        resources.x_objects().pair(Name(b"Im1"), picture);
    }
    resources.finish();
    p.finish();
    if let Some((bytes, w, h)) = image {
        let mut x = pdf.image_xobject(picture, &bytes);
        x.filter(Filter::DctDecode);
        x.width(w).height(h);
        x.color_space().device_rgb();
        x.bits_per_component(8);
    }
    pdf.stream(stream, &content);
    Document::open(pdf.finish(), Limits::standalone()).unwrap()
}

/// A scan of a bill with this total, and with nothing else on the page than the picture.
fn scan(total: &str, quality: u8) -> Document {
    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 8.0);
    c.set_leading(12.0);
    c.next_line(30.0, HIGH - 30.0);
    for line in ["Bill for the work in March and April", total, "Thank you"] {
        c.show(Str(line.as_bytes()));
        c.next_line_using_leading();
    }
    c.end_text();
    let never = AtomicBool::new(false);
    let typed = page(c.finish().to_vec(), None);
    let drawn = render_checked(&typed, 0, FINE, RenderOptions::default(), &never).unwrap();
    let bytes = encode_jpeg(drawn.width, drawn.height, &drawn.rgba, quality).unwrap();
    let mut c = Content::new();
    c.transform([WIDE, 0.0, 0.0, HIGH, 0.0, 0.0]);
    c.x_object(Name(b"Im1"));
    let image = (bytes, drawn.width as i32, drawn.height as i32);
    page(c.finish().to_vec(), Some(image))
}

#[test]
fn a_scan_is_the_same_only_when_every_dot_is() {
    let never = AtomicBool::new(false);
    let is_same = |old: &Document, new: &Document| {
        let caches = [RenderCache::new(), RenderCache::new()];
        let mut old = Sheet::of(old, 0, FINE, &never, &caches[0]).unwrap();
        let mut new = Sheet::of(new, 0, FINE, &never, &caches[1]).unwrap();
        let is = same(&mut old, &mut new, |_, _| true, &never).unwrap();
        assert!(!old.is_partial() && !new.is_partial());
        is
    };
    let old = scan("Total 1350", 85);
    assert!(is_same(&old, &old) && is_same(&old, &scan("Total 1350", 85)));
    // A digit, and the same scan saved again with less quality.
    for other in [scan("Total 1360", 85), scan("Total 1350", 60)] {
        assert!(!is_same(&old, &other) && !is_same(&other, &old));
    }
}

/// A bill with this total, as text.
fn typed(size: f32, total: &str) -> Document {
    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), size);
    c.set_leading(size * 1.5);
    c.next_line(30.0, HIGH - 30.0);
    for line in [
        "Bill for the work in March",
        total,
        "Please pay within 30 days",
    ] {
        c.show(Str(line.as_bytes()));
        c.next_line_using_leading();
    }
    c.end_text();
    page(c.finish().to_vec(), None)
}

#[test]
fn a_changed_digit_is_always_noted() {
    let never = AtomicBool::new(false);
    let all = |_: f32, _: f32| true;
    let totals = [
        ("Total 1350", "Total 1850"),
        ("Total 1250", "Total 1260"),
        ("Total 1260", "Total 1280"),
        ("Total 1300", "Total 1380"),
    ];
    for size in [8.0, 10.0, 12.0] {
        for scale in [QUICK, FINE] {
            for (a, b) in totals {
                let pages = [typed(size, a), typed(size, b)];
                let found = |i: usize, j: usize| {
                    let caches = [RenderCache::new(), RenderCache::new()];
                    let mut old = Sheet::of(&pages[i], 0, scale, &never, &caches[0]).unwrap();
                    let mut new = Sheet::of(&pages[j], 0, scale, &never, &caches[1]).unwrap();
                    differences(&mut old, &mut new, all, all, &never).unwrap()
                };
                for (i, j) in [(0, 1), (1, 0)] {
                    let found = found(i, j);
                    let told = found.more || !found.places.is_empty();
                    assert!(told, "{size} {scale} {a} {b}");
                    // On the line with the total, when it is listed.
                    let line = 30.0 + size * 1.5;
                    for place in &found.places {
                        let (top, end) = (place.y * HIGH, (place.y + place.h) * HIGH);
                        assert!(top < line && end > line - size && end - top < size * 2.0);
                    }
                }
                assert_eq!(found(0, 0), Difference::default());
            }
        }
    }
}
