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
    let mut names = String::new();
    let mut objects: Vec<Vec<u8>> = Vec::new();
    for (i, (strip, place)) in strips.iter().enumerate() {
        let r = frame(strip, *place);
        let (w, h) = size(strip);
        names += &format!("/Im{i} {} 0 R ", 6 + i);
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
    let paper = if turned {
        "/MediaBox [0 0 600 800] /Rotate 90"
    } else {
        "/MediaBox [0 0 800 600]"
    };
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
        assert!(text.text.contains("Quarterly summary"));
        // The page is no scan, and yet there is something to read on it.
        assert!(!scanned(text));
        assert!(needs_ocr(text));

        let new = read(&bytes)?.expect("the picture has words");
        let after = open(&new);
        for word in ["PDF", "2026", "١٢٣", "عربية", "وثائق"] {
            once(&after, word, frame(MIXED, (100.0, 200.0)));
        }
        for word in ["Quarterly", "summary", "results"] {
            assert_eq!(after.search(word).len(), 1, "{turned}: {word} came twice");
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
