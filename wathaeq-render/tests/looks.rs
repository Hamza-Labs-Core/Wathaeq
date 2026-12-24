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

/// A file with so many full pages of text.
fn long(count: usize) -> Document {
    let mut pdf = Pdf::new();
    let [catalog, pages, font] = [1, 2, 3].map(Ref::new);
    let kids: Vec<Ref> = (0..count).map(|i| Ref::new(4 + 2 * i as i32)).collect();
    pdf.catalog(catalog).pages(pages);
    pdf.pages(pages)
        .kids(kids.iter().copied())
        .count(count as i32);
    pdf.type1_font(font).base_font(Name(b"Helvetica"));
    for (n, kid) in kids.iter().enumerate() {
        let stream = Ref::new(kid.get() + 1);
        let mut p = pdf.page(*kid);
        p.media_box(Rect::new(0.0, 0.0, 595.0, 842.0))
            .parent(pages)
            .contents(stream);
        p.resources().fonts().pair(Name(b"F1"), font);
        p.finish();
        let mut c = Content::new();
        c.begin_text();
        c.set_font(Name(b"F1"), 10.0);
        c.set_leading(15.0);
        c.next_line(60.0, 780.0);
        for line in 0..46 {
            let text = format!(
                "{n}.{line} The tenant pays the rent for the house and the garden before the end \
                 of the month {line}"
            );
            c.show(Str(text.as_bytes()));
            c.next_line_using_leading();
        }
        c.end_text();
        pdf.stream(stream, &c.finish());
    }
    Document::open(pdf.finish(), Limits::standalone()).unwrap()
}

/// How long the look of a long file takes, with letters drawn exactly where they stand, and with
/// letters that are kept for the next time.
#[test]
#[ignore = "prints times"]
fn time_to_compare_a_long_file() {
    let never = AtomicBool::new(false);
    let all = |_: f32, _: f32| true;
    let count = 100;
    let (old, new) = (long(count), long(count));
    for scale in [QUICK, FINE] {
        for exact in [false, true, false, true] {
            let start = std::time::Instant::now();
            // As the app does it: what was drawn is kept for sixteen pages.
            for from in (0..count).step_by(16) {
                let caches = [RenderCache::new(), RenderCache::new()];
                for page in from..(from + 16).min(count) {
                    let mut a = Sheet::drawn(&old, page, scale, &never, &caches[0], exact).unwrap();
                    let mut b = Sheet::drawn(&new, page, scale, &never, &caches[1], exact).unwrap();
                    let found = differences(&mut a, &mut b, all, all, &never).unwrap();
                    assert_eq!(found, Difference::default());
                }
            }
            println!(
                "{count} pages, {:.0} pixels to the inch, letters {}: {:.2} s",
                scale * 72.0,
                if exact { "exact" } else { "kept" },
                start.elapsed().as_secs_f32()
            );
        }
    }
}
