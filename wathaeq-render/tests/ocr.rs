// SPDX-License-Identifier: MPL-2.0
//! Text recognition on pages that have both letters and pictures of letters. A word is on the
//! page once: as the file has it, or as it was read from the picture.
#![cfg(feature = "write-text")]

use std::sync::atomic::AtomicBool;
use wathaeq_core::{Document, EditSession, Limits, Rect, Result};
use wathaeq_render::ocr::{needs_ocr, scanned, searchable};
use wathaeq_render::{render_checked, RenderOptions};

/// "PDF 2026 ١٢٣ عربية وثائق" and "عربي سلام النص في البحث كتاب", as they come from a scanner.
const MIXED: &[u8] = include_bytes!("../src/ocr/mixed.bin");
const BOOK: &[u8] = include_bytes!("../src/ocr/book.bin");

/// The page is 800 by 600 points as it is seen, so it is read at 3 dots for a point.
const DOTS: f32 = 3.0;

fn size(strip: &[u8]) -> (usize, usize) {
    let width = usize::from(u16::from_le_bytes([strip[0], strip[1]]));
    (width, (strip.len() - 2) / width)
}

/// Where a strip is with its top left corner on this place.
fn frame(strip: &[u8], (x, y): (f32, f32)) -> Rect {
    let (w, h) = size(strip);
    Rect {
        x,
        y,
        w: w as f32 / DOTS,
        h: h as f32 / DOTS,
    }
}

/// One page with a font F1 and the strips on their places. With `turned`, the page is stored on
/// its side and looks the same.
fn page(content: &str, strips: &[(&[u8], (f32, f32))], turned: bool) -> Vec<u8> {
    let mut drawing = content.to_string();
    for (i, (strip, place)) in strips.iter().enumerate() {
        let r = frame(strip, *place);
        drawing += &if turned {
            format!(
                "\nq 0 {} {} 0 {} {} cm /Im{i} Do Q",
                r.w,
                -r.h,
                r.y + r.h,
                r.x
            )
        } else {
            format!(
                "\nq {} 0 0 {} {} {} cm /Im{i} Do Q",
                r.w,
                r.h,
                r.x,
                600.0 - r.y - r.h
            )
        };
    }
    let paper = if turned {
        "/MediaBox [0 0 600 800] /Rotate 90"
    } else {
        "/MediaBox [0 0 800 600]"
    };
    let strips: Vec<&[u8]> = strips.iter().map(|s| s.0).collect();
    sheet(paper, &drawing, &strips)
}

/// One page of this paper with this drawing, the font F1 and the strips as Im0 and on.
fn sheet(paper: &str, drawing: &str, strips: &[&[u8]]) -> Vec<u8> {
    let mut names = String::new();
    let mut objects: Vec<Vec<u8>> = Vec::new();
    for (i, strip) in strips.iter().enumerate() {
        let (w, h) = size(strip);
        names += &format!("/Im{i} {} 0 R ", 6 + i);
        let mut object = format!(
            "<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceGray \
             /BitsPerComponent 8 /Length {} >>\nstream\n",
            w * h
        )
        .into_bytes();
        object.extend(strip[2..].iter().map(|dot| 255 * (1 - dot)));
        object.extend_from_slice(b"\nendstream");
        objects.push(object);
    }
    let mut all: Vec<Vec<u8>> = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!(
            "<< /Type /Page /Parent 2 0 R {paper} /Contents 4 0 R \
             /Resources << /Font << /F1 5 0 R >> /XObject << {names} >> >> >>"
        )
        .into(),
        format!(
            "<< /Length {} >>\nstream\n{drawing}\nendstream",
            drawing.len()
        )
        .into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
    ];
    all.extend(objects);

    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = format!("xref\n0 {}\n0000000000 65535 f \n", all.len() + 1);
    for (i, body) in all.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let start = out.len();
    out.extend_from_slice(table.as_bytes());
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n",
            all.len() + 1
        )
        .as_bytes(),
    );
    out
}

/// The page after its pictures were read, or nothing when no word was new.
fn read(bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    let edit = EditSession::open(bytes.to_vec(), Limits::standalone())?;
    let found = searchable(&edit, &[0], false, &AtomicBool::default(), &mut |_| {})?;
    Ok(found.map(|(copy, count)| {
        assert_eq!(count, 1);
        copy.bytes
    }))
}

fn open(bytes: &[u8]) -> Document {
    Document::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

/// The word is there once, inside this part of the page.
fn once(doc: &Document, word: &str, part: Rect) {
    let hits = doc.search(word);
    assert_eq!(hits.len(), 1, "{word}");
    let text = doc.page_text(0).unwrap();
    let rects = text.selection_rects(hits[0].start..hits[0].end);
    assert!(!rects.is_empty(), "{word} has no place");
    for r in rects {
        let (x, y) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
        assert!(
            (part.x..part.x + part.w).contains(&x) && (part.y..part.y + part.h).contains(&y),
            "{word} is not where the picture shows it"
        );
    }
}

/// The letters above this height, in the order of the alphabet. On a page that is turned, the
/// letters of the file are all there, but they do not always follow each other as words.
fn above(doc: &Document, height: f32) -> String {
    let text = doc.page_text(0).unwrap();
    let there = text
        .glyphs
        .iter()
        .filter(|g| g.rect.y + g.rect.h / 2.0 < height);
    let letters = there.filter_map(|g| text.text.get(g.byte_start..g.byte_end));
    sorted(&letters.collect::<String>())
}

fn sorted(text: &str) -> String {
    let mut letters: Vec<char> = text.chars().filter(|c| !c.is_whitespace()).collect();
    letters.sort_unstable();
    letters.into_iter().collect()
}

fn pixels(doc: &Document) -> Vec<u8> {
    render_checked(
        doc,
        0,
        1.0,
        RenderOptions::default(),
        &AtomicBool::default(),
    )
    .unwrap()
    .rgba
}

#[test]
fn a_picture_on_a_page_with_text_becomes_searchable() -> Result<()> {
    for turned in [false, true] {
        let place = if turned {
            "0 1 -1 0 60 100"
        } else {
            "1 0 0 1 100 540"
        };
        let content = format!("BT /F1 18 Tf {place} Tm (Quarterly summary of results) Tj ET");
        let bytes = page(&content, &[(MIXED, (100.0, 200.0))], turned);
        let before = open(&bytes);
        let text = before.page_text(0)?;
        let typed = sorted("Quarterly summary of results");
        assert_eq!(above(&before, 150.0), typed, "{turned}");
        // The page is no scan, and yet there is something to read on it.
        assert!(!scanned(text));
        assert!(needs_ocr(text));

        let new = read(&bytes)?.expect("the picture has words");
        let after = open(&new);
        for word in ["PDF", "2026", "١٢٣", "عربية", "وثائق"] {
            once(&after, word, frame(MIXED, (100.0, 200.0)));
        }
        assert_eq!(above(&after, 150.0), typed, "{turned}: a letter twice");
        if !turned {
            for word in ["Quarterly", "summary", "results"] {
                assert_eq!(after.search(word).len(), 1, "{word} came twice");
            }
        }
        assert_eq!(pixels(&before), pixels(&after), "the page looks the same");
        assert!(read(&new)?.is_none(), "a second time finds nothing new");
    }
    Ok(())
}

#[test]
fn a_word_that_the_file_already_has_is_not_written_again() -> Result<()> {
    // Letters that cannot be seen, on the second word of the picture: 40 points wide, from dot
    // 133 on, with their feet on row 65. Someone made only this word searchable before.
    let content = "BT /F1 18 Tf 3 Tr 1 0 0 1 144.3 378.3 Tm (2026) Tj ET \
                   BT /F1 18 Tf 0 Tr 1 0 0 1 100 540 Tm (Annual report) Tj ET";
    let strip = (MIXED, (100.0, 200.0));
    let bytes = page(content, &[strip], false);
    let picture = frame(MIXED, strip.1);
    once(&open(&bytes), "2026", picture);

    let new = read(&bytes)?.expect("the other words are new");
    let doc = open(&new);
    for word in ["PDF", "2026", "١٢٣", "عربية", "وثائق"] {
        once(&doc, word, picture);
    }
    Ok(())
}

#[test]
fn pictures_beside_each_other_are_read_one_by_one() -> Result<()> {
    // Their lines do not stand on one height, so together they would be no lines at all.
    let strips = [(MIXED, (60.0, 200.0)), (BOOK, (500.0, 212.0))];
    let bytes = page(
        "BT /F1 18 Tf 1 0 0 1 100 540 Tm (Two clippings) Tj ET",
        &strips,
        false,
    );
    let doc = open(&read(&bytes)?.expect("both pictures have words"));
    once(&doc, "2026", frame(MIXED, strips[0].1));
    once(&doc, "عربية", frame(MIXED, strips[0].1));
    once(&doc, "سلام", frame(BOOK, strips[1].1));
    once(&doc, "كتاب", frame(BOOK, strips[1].1));
    Ok(())
}

#[test]
fn a_page_without_pictures_is_left_alone() -> Result<()> {
    let content = "0.8 g 80 380 300 120 re f 0 g \
                   BT /F1 18 Tf 1 0 0 1 100 540 Tm (Only letters and a box) Tj ET";
    let bytes = page(content, &[], false);
    let doc = open(&bytes);
    let text = doc.page_text(0)?;
    assert!(!scanned(text) && !needs_ocr(text));
    assert!(read(&bytes)?.is_none());
    Ok(())
}

const TYPED: &str = "BT /F1 18 Tf 1 0 0 1 100 540 Tm (Annual report) Tj ET ";

#[test]
fn a_page_that_begins_elsewhere_has_its_words_in_the_right_place() -> Result<()> {
    let (w, h) = size(MIXED);
    let (w, h) = (w as f32 / DOTS, h as f32 / DOTS);
    // The strip is seen 100 points from the left and 200 from the top of what is shown.
    for (what, paper, left, top, turn) in [
        ("the paper", "/MediaBox [50 70 850 670]", 50.0, 670.0, 0),
        (
            "a part of it",
            "/MediaBox [-20 -30 900 700] /CropBox [30 40 830 640]",
            30.0,
            640.0,
            0,
        ),
        (
            "upside down",
            "/MediaBox [50 70 850 670] /Rotate 180",
            850.0,
            70.0,
            180,
        ),
        (
            "on its side",
            "/MediaBox [50 70 650 870] /Rotate 270",
            650.0,
            870.0,
            270,
        ),
    ] {
        // From a place as it is seen to one on the paper.
        let put = |x: f32, y: f32| match turn {
            0 => (left + x, top - y),
            180 => (left - x, top + y),
            _ => (left - y, top - x),
        };
        let along: (f32, f32) = match turn {
            0 => (1.0, 0.0),
            180 => (-1.0, 0.0),
            _ => (0.0, -1.0),
        };
        // Up is a quarter to the left of along.
        let up = (-along.1, along.0);
        let (x, y) = put(100.0, 200.0 + h);
        let (tx, ty) = put(100.0, 60.0);
        let drawing = format!(
            "BT /F1 18 Tf {} {} {} {} {tx} {ty} Tm (Annual report) Tj ET \
             q {} {} {} {} {x} {y} cm /Im0 Do Q",
            along.0,
            along.1,
            up.0,
            up.1,
            w * along.0,
            w * along.1,
            h * up.0,
            h * up.1,
        );
        let bytes = sheet(paper, &drawing, &[MIXED]);
        let before = open(&bytes);
        let info = before.page_info(0)?;
        assert_eq!((info.width, info.height), (800.0, 600.0), "{what}");
        let new = read(&bytes)?.unwrap_or_else(|| panic!("{what}: no words"));
        let after = open(&new);
        for word in ["PDF", "2026", "١٢٣", "عربية", "وثائق"] {
            once(&after, word, frame(MIXED, (100.0, 200.0)));
        }
        for doc in [&before, &after] {
            assert_eq!(above(doc, 150.0), sorted("Annual report"), "{what}");
        }
        if turn == 0 {
            assert_eq!(after.search("Annual").len(), 1, "{what}");
        }
        assert_eq!(pixels(&before), pixels(&after), "{what}");
    }
    Ok(())
}

#[test]
fn a_picture_at_a_size_between_the_dots_is_read() -> Result<()> {
    let (w, h) = size(MIXED);
    // A little larger than the page is drawn, and not beginning on a dot.
    let by = 1.07 / DOTS;
    let (w, h) = (w as f32 * by, h as f32 * by);
    let (x, y) = (101.37, 203.61);
    let drawing = format!("{TYPED} q {w} 0 0 {h} {x} {} cm /Im0 Do Q", 600.0 - y - h);
    let bytes = sheet("/MediaBox [0 0 800 600]", &drawing, &[MIXED]);
    let doc = open(&read(&bytes)?.expect("the picture has words"));
    once(&doc, "2026", Rect { x, y, w, h });
    Ok(())
}

#[test]
fn only_what_is_seen_of_a_picture_is_read() -> Result<()> {
    let r = frame(MIXED, (100.0, 200.0));
    let draw = format!(
        "{} 0 0 {} {} {} cm /Im0 Do",
        r.w,
        r.h,
        r.x,
        600.0 - r.y - r.h
    );
    let page = |clip: &str| {
        let drawing = format!("{TYPED} q {clip} {draw} Q");
        sheet("/MediaBox [0 0 800 600]", &drawing, &[MIXED])
    };
    // Nothing of it, and so nothing to read.
    let hidden = page("700 20 50 50 re W n");
    let doc = open(&hidden);
    assert!(!needs_ocr(doc.page_text(0)?));
    assert!(read(&hidden)?.is_none());
    // The left side with the first words. Two frames leave what is in both.
    let half = Rect { w: 88.0, ..r };
    let clip = format!(
        "0 0 {} 600 re W n {} 0 400 600 re W n",
        half.x + half.w,
        r.x - 10.0
    );
    let bytes = page(&clip);
    let doc = open(&read(&bytes)?.expect("some of the words are seen"));
    once(&doc, "2026", half);
    for word in ["عربية", "وثائق"] {
        assert_eq!(doc.search(word).len(), 0, "{word} is not seen");
    }
    Ok(())
}

#[test]
fn signs_and_drawings_between_pictures_are_not_read() -> Result<()> {
    let r = frame(MIXED, (100.0, 200.0));
    let strip = format!(
        "q {} 0 0 {} {} {} cm /Im0 Do Q ",
        r.w,
        r.h,
        r.x,
        600.0 - r.y - r.h
    );
    // A hundred small signs all over the page say nothing of where the words are.
    let dots: String = (0..100)
        .map(|n| {
            let (x, y) = (20 + 75 * (n % 10), 20 + 58 * (n / 10));
            format!("q 3 0 0 3 {x} {y} cm /Im1 Do Q ")
        })
        .collect();
    let sign: &[u8] = &[1, 0, 1];
    let bytes = sheet(
        "/MediaBox [0 0 800 600]",
        &format!("{TYPED} {dots} {strip}"),
        &[MIXED, sign],
    );
    let doc = open(&read(&bytes)?.expect("the picture has words"));
    for word in ["PDF", "2026", "عربية"] {
        once(&doc, word, r);
    }
    assert_eq!(doc.search("Annual").len(), 1);

    // More pictures than are read one by one: 70 small ones, and the page between them has the
    // letters of the file, a drawing and nothing else.
    let boxes: String = (0..70)
        .map(|n| {
            let (x, y) = (20 + 54 * (n % 14), 20 + 25 * (n / 14));
            format!("q 9 0 0 9 {x} {y} cm /Im1 Do Q ")
        })
        .collect();
    let lines = "0 g 300 460 4 30 re f 320 460 4 30 re f 340 460 20 4 re f 340 486 20 4 re f ";
    let bytes = sheet(
        "/MediaBox [0 0 800 600]",
        &format!("{TYPED} {lines} {boxes} {strip}"),
        &[MIXED, sign],
    );
    let doc = open(&read(&bytes)?.expect("the picture has words"));
    once(&doc, "2026", r);
    let text = doc.page_text(0)?;
    let pictures: Vec<Rect> = text
        .paints
        .iter()
        .filter(|p| matches!(p.1, wathaeq_core::text::SourcePaint::Image))
        .map(|p| p.0)
        .collect();
    assert_eq!(pictures.len(), 71);
    for glyph in &text.glyphs {
        let g = glyph.rect;
        let (x, y) = (g.x + g.w / 2.0, g.y + g.h / 2.0);
        let typed = (95.0..300.0).contains(&x) && (40.0..70.0).contains(&y);
        // The box of a letter can be a little larger than its word.
        let on_one = pictures.iter().any(|p| {
            (p.x - 6.0..p.x + p.w + 6.0).contains(&x) && (p.y - 6.0..p.y + p.h + 6.0).contains(&y)
        });
        assert!(typed || on_one, "a letter at {x}, {y} is on no picture");
    }
    Ok(())
}
