// SPDX-License-Identifier: MPL-2.0
//! A word is found where other text lies over it, and such a page is known.

use std::f32::consts::FRAC_1_SQRT_2;
use wathaeq_core::{find_matches, Document, Limits, PageText, Rect};

/// One page of 400 by 300 points with this content. Letters of `/F1` and `/F2` are 0.6 of the size
/// wide, and `/F2` writes the Arabic letters of [`ARABIC`] with the codes from `0` on. The last one
/// is a sign that only the font knows.
fn page(content: &str) -> PageText {
    let letters: String = ARABIC
        .chars()
        .enumerate()
        .map(|(i, c)| format!("<{:02X}> <{:04X}>\n", 0x30 + i, c as u32))
        .collect();
    let map = format!(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
         /CMapName /Letters def\n/CMapType 2 def\n\
         1 begincodespacerange\n<00> <FF>\nendcodespacerange\n\
         {} beginbfchar\n{letters}endbfchar\nendcmap\nend\nend\n",
        ARABIC.chars().count()
    );
    let stream = |data: &str| format!("<< /Length {} >>\nstream\n{data}\nendstream", data.len());
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R /F2 6 0 R >> >> >>"
            .into(),
        stream(content),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier /ToUnicode 7 0 R >>".into(),
        stream(&map),
    ];
    let mut out = "%PDF-1.7\n".to_string();
    let mut places = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        places.push(out.len());
        out.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
    }
    let table = out.len();
    out.push_str(&format!(
        "xref\n0 {}\n0000000000 65535 f \n",
        objects.len() + 1
    ));
    for place in places {
        out.push_str(&format!("{place:010} 00000 n \n"));
    }
    out.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF",
        objects.len() + 1
    ));
    let doc = Document::open(out.into_bytes(), Limits::standalone()).unwrap();
    let text = doc.page_text(0).unwrap().clone();
    // Whatever is on a page, each letter has one box, and they are in the order of the text.
    let mut reading = Some(&text);
    while let Some(text) = reading {
        let mut last = 0;
        for glyph in &text.glyphs {
            assert!(glyph.byte_start >= last && glyph.byte_end <= text.text.len());
            last = glyph.byte_end;
        }
        reading = text.apart.as_deref();
    }
    text
}

const ARABIC: &str = "سميرعقدلتوبانه\u{E001}";

fn put(font: &str, size: f32, x: f32, y: f32, codes: &str) -> String {
    format!("BT /{font} {size} Tf {x} {y} Td ({codes}) Tj ET\n")
}

/// The codes that draw `words` from the left edge, as most programs do.
fn drawn(words: &str) -> String {
    let code = |c: char| match ARABIC.chars().position(|a| a == c) {
        Some(at) => char::from(b'0' + at as u8),
        None => c,
    };
    words.chars().rev().map(code).collect()
}

/// Everywhere the word is: in the text of the page, and in the strings that lie over others.
fn places(text: &PageText, word: &str) -> Vec<Rect> {
    let mut all: Vec<Rect> = find_matches(0, &text.text, word)
        .iter()
        .flat_map(|m| text.selection_rects(m.start..m.end))
        .collect();
    all.extend(text.found_apart(word, &all));
    all
}

fn is_at(r: &Rect, x: f32, w: f32) -> bool {
    (r.x - x).abs() < 0.5 && (r.w - w).abs() < 1.0
}

#[test]
fn letters_that_only_the_font_knows_cannot_be_read() {
    let own = |codes: &str| page(&put("F2", 10.0, 40.0, 200.0, codes)).unread;
    assert!(own(">>") && own("0>"));
    assert!(
        !own(">") && !own("01"),
        "a bullet, and letters that are known"
    );
}

#[test]
fn a_header_over_a_heading_hides_no_name() {
    let heading = put("F1", 20.0, 40.0, 200.0, "Quarterly report");
    let header = put("F1", 10.0, 45.0, 205.0, "Jane Smith");
    for content in [format!("{heading}{header}"), format!("{header}{heading}")] {
        let text = page(&content);
        assert!(
            !text.text.contains("Smith"),
            "nothing to test: {}",
            text.text
        );
        assert!(text.over);
        let found = places(&text, "smith");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(is_at(&found[0], 75.0, 30.0), "{found:?}");
        assert_eq!(places(&text, "Quarterly report").len(), 1);
        assert_eq!(places(&text, "Miller").len(), 0);
    }
}

#[test]
fn a_name_drawn_in_parts_over_a_heading_is_found() {
    let text = page(&format!(
        "{}{}{}{}",
        put("F1", 20.0, 40.0, 200.0, "Quarterly report"),
        put("F1", 10.0, 45.0, 205.0, "Jane Smi"),
        put("F1", 10.0, 93.0, 205.0, "th"),
        put("F1", 10.0, 40.0, 100.0, "Another line"),
    ));
    let found = places(&text, "Smith");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(is_at(&found[0], 75.0, 30.0), "{found:?}");
}

#[test]
fn words_printed_twice_to_look_bold_are_found_once() {
    let words = "Jane Smith and Jane Miller";
    for shift in [0.0, 0.3, 1.5] {
        let line = |x: f32| put("F1", 10.0, x, 200.0, words);
        let by_line = format!("{}{}", line(40.0), line(40.0 + shift));
        let each = |parts: Vec<(usize, String)>| -> String {
            let twice = |(at, part): &(usize, String)| {
                let x = 40.0 + 6.0 * *at as f32;
                let one = |x: f32| put("F1", 10.0, x, 200.0, part);
                format!("{}{}", one(x), one(x + shift))
            };
            parts.iter().map(twice).collect()
        };
        let mut at = 0;
        let split = words.split_inclusive(' ').map(|word| {
            at += word.len();
            (at - word.len(), word.to_string())
        });
        let by_word = each(split.collect());
        let single = words.chars().enumerate().map(|(i, c)| (i, c.to_string()));
        let by_letter = each(single.collect());
        for (how, content) in [("line", by_line), ("word", by_word), ("letter", by_letter)] {
            let text = page(&content);
            assert!(!text.over, "{how} {shift}: {}", text.text);
            for (word, times) in [("Smith", 1), ("Jane", 2)] {
                let found = places(&text, word);
                assert_eq!(found.len(), times, "{how} {shift} {word}: {found:?}");
            }
        }
    }
}

#[test]
fn arabic_lines_over_each_other_hide_no_name() {
    let heading = put("F2", 20.0, 40.0, 200.0, &drawn("عقد توريد"));
    let header = put("F2", 10.0, 45.0, 205.0, &drawn("العميل سمير"));
    for content in [format!("{heading}{header}"), format!("{header}{heading}")] {
        let text = page(&content);
        assert!(
            !text.text.contains("سمير"),
            "nothing to test: {}",
            text.text
        );
        assert!(text.over);
        let found = places(&text, "سمير");
        assert_eq!(found.len(), 1, "{found:?}");
        // The last word of the line is on its left.
        assert!(is_at(&found[0], 45.0, 24.0), "{found:?}");
    }
    let twice = [40.0, 40.4].map(|x| put("F2", 10.0, x, 200.0, &drawn("العميل سمير")));
    let text = page(&twice.concat());
    assert!(!text.over);
    assert_eq!(places(&text, "سمير").len(), 1);
}

#[test]
fn a_replaced_text_on_a_turned_line_is_covered_where_it_is_drawn() {
    // What is drawn is not what the file says it reads, so nobody knows where a word in it is.
    let line = |turn: &str, x: f32, y: f32| {
        format!(
            "/Span << /ActualText (Jane Smith) >> BDC \
             BT /F1 10 Tf {turn} {x} {y} Tm (abcdefghij) Tj ET EMC\n"
        )
    };
    // Up the page from 50 to 110 from below, with the letters to the left of the line.
    let text = page(&line("0 1 -1 0", 100.0, 50.0));
    let found = places(&text, "Smith");
    assert_eq!(found.len(), 1, "{found:?}");
    let r = found[0];
    assert!(
        (r.y - 190.0).abs() < 0.5 && (r.h - 60.0).abs() < 1.0,
        "{r:?}"
    );
    assert!((r.x - 93.0).abs() < 0.5 && (r.w - 7.0).abs() < 1.0, "{r:?}");
    // Upside down, from 300 to the left.
    let found = places(&page(&line("-1 0 0 -1", 300.0, 200.0)), "Smith");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(is_at(&found[0], 240.0, 60.0), "{found:?}");
    // From corner to corner: all of the line, and nothing far from it.
    let found = places(
        &page(&line("0.7071 0.7071 -0.7071 0.7071", 100.0, 100.0)),
        "Smith",
    );
    assert!(found.len() > 1, "{found:?}");
    for i in 0..10 {
        // The middle of each letter.
        let (along, up) = (6.0 * i as f32 + 3.0, 3.5);
        let x = 100.0 + (along - up) * FRAC_1_SQRT_2;
        let y = 200.0 - (along + up) * FRAC_1_SQRT_2;
        assert!(found.iter().any(|r| r.contains(x, y)), "{i}: {found:?}");
    }
    for r in &found {
        let (x, y) = (r.x + r.w / 2.0 - 100.0, 200.0 - r.y - r.h / 2.0);
        assert!(
            (x - y).abs() < 10.0 && r.w < 20.0 && r.h < 20.0,
            "{found:?}"
        );
    }
}

#[test]
fn a_replaced_text_on_two_lines_or_beside_other_text_leaves_no_letter_out() {
    let text = page(
        "/Span << /ActualText (Jane Smith) >> BDC BT /F1 10 Tf 0 1 -1 0 100 100 Tm \
         (xxxxxxxxxx) Tj ET EMC\n",
    );
    let found = places(&text, "Smith");
    for i in 0..10 {
        let y = 197.0 - 6.0 * i as f32;
        assert!(found.iter().any(|r| r.contains(96.5, y)), "{i}: {found:?}");
    }

    // The word is divided between the end of a line and the start of the next one.
    let text = page(&format!(
        "{}/Span << /ActualText (Smithson) >> BDC {}{}EMC\n{}",
        put("F1", 10.0, 40.0, 200.0, "Signed by"),
        put("F1", 10.0, 300.0, 200.0, "Smith-"),
        put("F1", 10.0, 40.0, 188.0, "son"),
        put("F1", 10.0, 64.0, 188.0, "in May"),
    ));
    let found = places(&text, "Smithson");
    let is_marked = |x: f32, y: f32| found.iter().any(|r| r.contains(x, y));
    assert!(
        is_marked(303.0, 97.0) && is_marked(333.0, 97.0),
        "{found:?}"
    );
    assert!(
        is_marked(43.0, 109.0) && is_marked(55.0, 109.0),
        "{found:?}"
    );
    assert!(
        !is_marked(60.0, 97.0) && !is_marked(80.0, 109.0),
        "{found:?}"
    );
}

#[test]
fn a_name_that_goes_on_in_the_next_line_is_found() {
    let text = page(&format!(
        "{}{}",
        put("F1", 10.0, 40.0, 200.0, "It was signed by Jane"),
        put("F1", 10.0, 40.0, 188.0, "Smith on Monday"),
    ));
    let found = places(&text, "Jane  Smith");
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(is_at(&found[0], 142.0, 24.0), "{found:?}");
    assert!(is_at(&found[1], 40.0, 30.0), "{found:?}");
    assert!(places(&text, "JaneSmith").is_empty());
    let up = |x: f32, words: &str| format!("BT /F1 10 Tf 0 1 -1 0 {x} 50 Tm ({words}) Tj ET\n");
    let text = page(&format!(
        "{}{}",
        up(100.0, "signed by Jane"),
        up(112.0, "Smith today")
    ));
    assert!(!text.over);
    let found = places(&text, "Jane Smith");
    assert_eq!(found.len(), 2, "one for each word: {found:?}");
}

#[test]
fn a_ligature_with_parts_at_different_heights_is_one_piece() {
    let text = page(
        "/Span << /ActualText <FEFF0644064A> >> BDC BT /F2 14 Tf 40 200 Td (7) Tj \
         8.4 3 Td (2) Tj ET EMC\n",
    );
    assert_eq!((text.glyphs.len(), text.parts.len()), (1, 0));
    let found = places(&text, "لي");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(is_at(&found[0], 40.0, 16.8), "{found:?}");
    assert!(text.apart.is_none(), "it reads as it is drawn");
}

#[test]
fn letters_that_the_file_says_read_otherwise_are_found_as_they_are_drawn() {
    for said in ["", " ", "Client 7"] {
        let text = page(&format!(
            "{}/Span << /ActualText ({said}) >> BDC {}EMC\n",
            put("F1", 10.0, 40.0, 200.0, "Signed by Jane"),
            put("F1", 10.0, 130.0, 200.0, "Smith"),
        ));
        assert!(!text.text.contains("Smith"), "{}", text.text);
        let found = places(&text, "Jane Smith");
        assert_eq!(found.len(), 1, "{said:?}: {found:?}");
        assert!(is_at(&found[0], 100.0, 60.0), "{found:?}");
        assert!(!text.over);
    }
}

#[test]
fn a_letter_of_any_size_is_no_trouble() {
    let text = page("BT /F1 240 Tf 4000 Tz 0 100 Td (J) Tj ET\n");
    assert!(text.over, "it is too large to compare with the others");
}

#[test]
fn words_that_step_up_along_a_line_hide_no_name() {
    let words = |step: f32| -> String {
        let word = |i: usize| match i {
            5 => "Jane",
            6 => "Owen",
            _ => "word",
        };
        (0..14)
            .map(|i| {
                put(
                    "F1",
                    8.0,
                    20.0 + 24.0 * i as f32,
                    100.0 + step * i as f32,
                    word(i),
                )
            })
            .collect()
    };
    for step in [1.0, -1.0, 2.0] {
        let text = page(&words(step));
        assert!(
            !places(&text, "Jane Owen").is_empty(),
            "{step}: {}",
            text.text
        );
    }
    // A step that no line has: nobody knows, so the page is named.
    assert!(page(&words(4.5)).over);
}

#[test]
fn plain_pages_are_not_named() {
    // A form with a string for every letter.
    let letters: String = (0..3200)
        .map(|i| {
            put(
                "F1",
                9.0,
                5.0 + 5.5 * (i % 70) as f32,
                290.0 - 6.2 * (i / 70) as f32,
                "a",
            )
        })
        .collect();
    let text = page(&letters);
    assert!(!text.over, "{} letters", text.text.len());

    // The cells of a table are not all at the same height.
    let rows: String = (0..10)
        .map(|i| {
            let y = 250.0 - 20.0 * i as f32;
            let cell = |x: f32, up: f32, words: &str| put("F1", 10.0, x, y + up, words);
            let row = format!("BT /F1 10 Tf 40 {y} Td [(Name) -20000 (Total)] TJ ET\n");
            format!(
                "{row}{}{}",
                cell(120.0, 4.0, "Jane Smith"),
                cell(320.0, 2.0, "250")
            )
        })
        .collect();
    let text = page(&rows);
    assert!(!text.over, "{}", text.text);

    // A page that lies on its side, and the same with a name over a heading.
    let up = |size: f32, x: f32, y: f32, words: &str| {
        format!("BT /F1 {size} Tf 0 1 -1 0 {x} {y} Tm ({words}) Tj ET\n")
    };
    let lines: String = (0..10)
        .map(|i| {
            up(
                10.0,
                60.0 + 14.0 * i as f32,
                40.0,
                "Signed by Jane Smith today",
            )
        })
        .collect();
    let text = page(&lines);
    assert!(!text.over, "{}", text.text);
    for word in ["Jane", "Smith"] {
        let found = places(&text, word);
        for i in 0..10 {
            let (x, y) = (
                56.5 + 14.0 * i as f32,
                if word == "Jane" { 186.0 } else { 155.0 },
            );
            assert!(
                found.iter().any(|r| r.contains(x, y)),
                "{word} {i}: {found:?}"
            );
        }
    }
    let over = page(&format!(
        "{lines}{}",
        up(20.0, 70.0, 40.0, "Quarterly report")
    ));
    assert!(over.over);
    for word in ["Quarterly report", "Jane Smith"] {
        assert!(!places(&over, word).is_empty(), "{word}");
    }
}

#[test]
fn a_watermark_across_the_text_hides_no_name() {
    let lines: String = (0..14)
        .map(|n| {
            put(
                "F1",
                10.0,
                40.0,
                260.0 - 14.0 * n as f32,
                "Jane Smith signed for the client",
            )
        })
        .collect();
    let mark = "BT /F1 60 Tf 0.7071 0.7071 -0.7071 0.7071 90 70 Tm (DRAFT) Tj ET\n";
    for content in [format!("{lines}{mark}"), format!("{mark}{lines}")] {
        let text = page(&content);
        assert!(text.over);
        let found = places(&text, "Smith signed for the client");
        assert_eq!(found.len(), 14, "{found:?}");
        // And so is the watermark, letter by letter.
        assert!(!places(&text, "draft").is_empty());
    }
}

#[test]
fn a_large_first_letter_hides_no_name() {
    let text = page(&format!(
        "{}{}{}{}",
        put("F1", 40.0, 40.0, 200.0, "T"),
        put("F1", 10.0, 66.0, 224.0, "his was agreed with"),
        put("F1", 10.0, 66.0, 212.0, "Jane Smith and signed"),
        put("F1", 10.0, 66.0, 200.0, "by both sides in May"),
    ));
    // The letter can belong to the first line or to the last.
    assert!(text.over);
    assert_eq!(places(&text, "Jane Smith").len(), 1, "{}", text.text);

    // The rest of the name is drawn last.
    let text = page(&format!(
        "{}{}{}{}{}",
        put("F1", 40.0, 40.0, 200.0, "T"),
        put("F1", 10.0, 66.0, 224.0, "his was agreed with"),
        put("F1", 10.0, 66.0, 212.0, "Jane       and signed"),
        put("F1", 10.0, 66.0, 200.0, "by both sides in May"),
        put("F1", 10.0, 96.0, 212.0, "Smith"),
    ));
    assert!(text.over);
    assert_eq!(places(&text, "Jane Smith").len(), 1, "{}", text.text);

    // Two lines that are not mixed: the name is still in two parts.
    let text = page(&format!(
        "{}{}{}",
        put("F1", 24.0, 40.0, 200.0, "S"),
        put("F1", 10.0, 55.0, 214.0, "mith was there"),
        put("F1", 10.0, 55.0, 200.0, "with the others"),
    ));
    assert!(text.over);
    // On one line it is one word.
    let text = page(&format!(
        "{}{}",
        put("F1", 24.0, 40.0, 200.0, "S"),
        put("F1", 10.0, 55.0, 200.0, "mith was there"),
    ));
    assert_eq!(places(&text, "Smith").len(), 1, "{}", text.text);
}

#[test]
fn a_name_put_into_the_spaces_of_another_string_is_found() {
    let text = page(&format!(
        "{}{}",
        put("F1", 10.0, 40.0, 200.0, "Signed by             today"),
        put("F1", 10.0, 101.0, 200.0, "Jane Smith"),
    ));
    let found = places(&text, "Jane Smith");
    assert_eq!(found.len(), 1, "{}", text.text);
    assert!(is_at(&found[0], 101.0, 60.0), "{found:?}");
}

#[test]
fn turned_text_hides_no_name() {
    let turned = |turn: &str, font: &str, x: f32, y: f32, codes: &str| {
        format!("BT /{font} 10 Tf {turn} {x} {y} Tm ({codes}) Tj ET\n")
    };
    let text = page(&turned("-1 0 0 -1", "F1", 300.0, 200.0, "Jane Smith"));
    assert!(!text.over, "all of it is turned the same way");
    let found = places(&text, "Smith");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(is_at(&found[0], 240.0, 30.0), "{found:?}");

    // Hardly to be seen, but the line leaves its height before it ends.
    let words = "Smith".repeat(20);
    let slant = "BT /F1 6 Tf 0.99939 0.0349 -0.0349 0.99939 20 100 Tm";
    let text = page(&format!("{slant} ({words}) Tj ET\n"));
    assert!(text.over);
    assert_eq!(places(&text, "Smith").len(), 20);

    // Up the page.
    let up = |font: &str, y: f32, codes: &str| turned("0 1 -1 0", font, 100.0, y, codes);
    let text = page(&format!(
        "{}{}",
        up("F2", 130.0, &drawn("العميل")),
        up("F2", 100.0, &drawn("سمير"))
    ));
    let found = places(&text, "العميل سمير");
    assert!(!found.is_empty());
    let found = places(&text, "سمير");
    assert!(!found.is_empty());
    // At y 100 to 124 from below, and the letters stand to the left of their line.
    assert!(
        found
            .iter()
            .all(|r| r.y > 175.0 && r.y + r.h < 201.0 && r.x > 92.0 && r.x + r.w < 101.0),
        "{found:?}"
    );
    let mixed = format!("Smith {}", drawn("العميل"));
    let text = page(&up("F2", 100.0, &mixed));
    assert!(!places(&text, "Smith").is_empty());
    assert!(!places(&text, "العميل").is_empty());
    let text = page(&up("F1", 100.0, "Jane Smith"));
    assert!(!places(&text, "Jane Smith").is_empty());
}

#[test]
fn pages_without_text_over_text_are_left_alone() {
    // Close lines, a raised number, columns, and a bold word that is drawn last.
    let text = page(&format!(
        "{}{}{}{}{}{}{}{}",
        put("F1", 10.0, 40.0, 200.0, "The client"),
        put("F1", 10.0, 130.0, 200.0, "agreed to 10 m"),
        put("F1", 6.0, 214.0, 204.0, "2"),
        put("F1", 10.0, 220.0, 200.0, "each"),
        put("F1", 10.0, 40.0, 191.0, "every page of this document"),
        put("F1", 10.0, 290.0, 200.0, "Second column"),
        put("F1", 10.0, 40.0, 182.0, "_____ - ....."),
        put("F1", 10.0, 103.0, 200.0, "Jane"),
    ));
    assert!(!text.over && text.apart.is_none(), "{}", text.text);
    assert_eq!(places(&text, "Jane").len(), 1);
    for name in [
        "agreement-en",
        "agreement-ar",
        "contract-en-old",
        "contract-en-new",
        "contract-ar-old",
        "contract-ar-new",
    ] {
        let path = format!("{}/../docs/samples/{name}.pdf", env!("CARGO_MANIFEST_DIR"));
        let doc = Document::open(std::fs::read(path).unwrap(), Limits::standalone()).unwrap();
        for page in 0..doc.page_count() {
            let text = doc.page_text(page).unwrap();
            assert!(!text.over, "{name} {page}: {}", text.text);
        }
    }
}
