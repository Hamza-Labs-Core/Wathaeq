// SPDX-License-Identifier: MPL-2.0
//! Two scans of a page: a changed digit is found, and the same scan is the same.

use pdf_writer::{Content, Filter, Finish, Name, Pdf, Rect, Ref, Str};
use std::sync::atomic::AtomicBool;
use wathaeq_core::{encode_jpeg, Document, Limits};
use wathaeq_render::looks::{differences, Place, Sheet, FINE};
use wathaeq_render::{render_checked, RenderCache, RenderOptions, Rendered};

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

/// How a page is scanned.
#[derive(Clone, Copy)]
struct Scan {
    dpi: f32,
    /// Moved by so many points.
    by: (f32, f32),
    quality: u8,
    /// A pale field beside the total.
    pale: bool,
    /// Saved again with half as many dots.
    half: bool,
}

const PLAIN: Scan = Scan {
    dpi: 200.0,
    by: (0.0, 0.0),
    quality: 85,
    pale: false,
    half: false,
};

/// The same picture, half as wide and high.
fn halved(drawn: Rendered) -> Rendered {
    let (w, h) = (drawn.width as usize / 2, drawn.height as usize / 2);
    let line = drawn.width as usize * 4;
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            for c in 0..4 {
                let at = y * 2 * line + x * 8 + c;
                let four = [at, at + 4, at + line, at + line + 4];
                let sum: u32 = four.iter().map(|i| u32::from(drawn.rgba[*i])).sum();
                rgba.push((sum / 4) as u8);
            }
        }
    }
    Rendered {
        width: w as u32,
        height: h as u32,
        rgba,
        ..drawn
    }
}

/// A scan of a bill with this total, and with nothing else on the page than the picture.
fn scan(size: f32, total: &str, how: Scan) -> Document {
    let mut c = Content::new();
    if how.pale {
        c.set_fill_gray(0.93);
        c.rect(180.0, 80.0, 60.0, 14.0);
        c.fill_nonzero();
        c.set_fill_gray(0.0);
    }
    c.begin_text();
    c.set_font(Name(b"F1"), size);
    c.set_leading(size * 1.5);
    c.next_line(30.0 + how.by.0, HIGH - 30.0 + how.by.1);
    let lines = [
        "Bill for the work in March and April",
        "Doors and windows, 12 pieces",
        "Paint for 4 rooms, white and blue",
        total,
        "Please pay within 30 days",
    ];
    for line in lines {
        c.show(Str(line.as_bytes()));
        c.next_line_using_leading();
    }
    c.end_text();
    let never = AtomicBool::new(false);
    let options = RenderOptions::default();
    let typed = page(c.finish().to_vec(), None);
    let drawn = render_checked(&typed, 0, how.dpi / 72.0, options, &never).unwrap();
    let drawn = if how.half { halved(drawn) } else { drawn };
    let bytes = encode_jpeg(drawn.width, drawn.height, &drawn.rgba, how.quality).unwrap();
    let mut c = Content::new();
    c.transform([WIDE, 0.0, 0.0, HIGH, 0.0, 0.0]);
    c.x_object(Name(b"Im1"));
    let image = (bytes, drawn.width as i32, drawn.height as i32);
    page(c.finish().to_vec(), Some(image))
}

fn found(old: &Document, new: &Document) -> Vec<Place> {
    let never = AtomicBool::new(false);
    let caches = [RenderCache::new(), RenderCache::new()];
    let mut old = Sheet::of(old, 0, FINE, &never, &caches[0]).unwrap();
    let mut new = Sheet::of(new, 0, FINE, &never, &caches[1]).unwrap();
    let places = differences(&mut old, &mut new, &never).unwrap();
    assert!(!old.is_partial() && !new.is_partial());
    places
}

#[test]
fn a_changed_digit_on_a_scan_is_found() {
    let totals = [
        ("Total 1350", "Total 1850"),
        ("Total 1250", "Total 1260"),
        ("Total 1260", "Total 1280"),
        ("Total 1300", "Total 1380"),
    ];
    let ways = [
        PLAIN,
        Scan {
            by: (0.7, -1.3),
            quality: 60,
            ..PLAIN
        },
    ];
    for size in [8.0, 10.0, 12.0] {
        for (a, b) in totals {
            let old = scan(size, a, PLAIN);
            for how in ways {
                let places = found(&old, &scan(size, b, how));
                assert_eq!(places.len(), 1, "{a} {b} {size} {:?}", how.by);
                // On the line with the total, the fourth one.
                let line = 30.0 + 3.0 * size * 1.5;
                let (top, end) = (places[0].y * HIGH, (places[0].y + places[0].h) * HIGH);
                assert!(top < line && end > line - size && end - top < size * 2.0);
                assert!(places[0].w * WIDE < size * 3.0);
            }
        }
    }
}

#[test]
fn the_same_scan_moved_or_saved_again_is_the_same() {
    for size in [8.0, 10.0, 12.0] {
        let old = scan(size, "Total 1350", PLAIN);
        for by in [(0.0, 0.0), (0.2, 0.1), (0.7, -1.3), (-3.1, 2.4)] {
            for quality in [85, 60] {
                let how = Scan {
                    by,
                    quality,
                    ..PLAIN
                };
                let places = found(&old, &scan(size, "Total 1350", how));
                assert_eq!(places, [], "{size} {by:?} {quality}");
            }
        }
    }
}

#[test]
fn scans_with_fewer_dots_are_compared_as_well() {
    let coarse = Scan {
        dpi: 150.0,
        ..PLAIN
    };
    let moved = Scan {
        by: (0.7, -1.3),
        ..coarse
    };
    let fine = Scan {
        dpi: 300.0,
        ..PLAIN
    };
    let again = Scan {
        half: true,
        quality: 75,
        ..fine
    };
    for size in [8.0, 10.0, 12.0] {
        for (one, other) in [(coarse, moved), (fine, again)] {
            let old = scan(size, "Total 1350", one);
            let same = found(&old, &scan(size, "Total 1350", other));
            assert_eq!(same, [], "{size} {}", one.dpi);
            let new = found(&old, &scan(size, "Total 1850", other));
            assert_eq!(new.len(), 1, "{size} {}", one.dpi);
        }
    }
}

#[test]
fn a_pale_field_on_a_scan_is_found() {
    let pale = Scan {
        pale: true,
        ..PLAIN
    };
    let (old, new) = (
        scan(10.0, "Total 1350", PLAIN),
        scan(10.0, "Total 1350", pale),
    );
    assert_eq!(found(&old, &new).len(), 1);
    assert_eq!(found(&new, &old).len(), 1);
}
