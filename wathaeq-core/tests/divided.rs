// SPDX-License-Identifier: MPL-2.0
//! A name that is divided between lines, cells, columns or pages is marked, or its page is named.

use pdf_writer::{Content, Finish, Name, Pdf, Rect as Area, Ref, Str};
use wathaeq_core::{find_divided, find_matches, Document, GlyphBox, Limits, PageText, Rect};

type Line<'a> = (f32, f32, &'a str);

/// Pages of 400 by 300 points with these strings in Courier 10, whose letters are 6 points wide,
/// and with a picture over the whole page or none.
fn document(pages: &[&[Line]], picture: bool) -> Document {
    let mut pdf = Pdf::new();
    let [root, tree, font, image] = [1, 2, 3, 4].map(Ref::new);
    let page = |i: usize| Ref::new(10 + 2 * i as i32);
    let content = |i: usize| Ref::new(11 + 2 * i as i32);
    pdf.catalog(root).pages(tree);
    pdf.pages(tree)
        .kids((0..pages.len()).map(page))
        .count(pages.len() as i32);
    pdf.type1_font(font).base_font(Name(b"Courier"));
    let mut gray = pdf.image_xobject(image, &[128]);
    gray.width(1).height(1).bits_per_component(8);
    gray.color_space().device_gray();
    gray.finish();
    for (i, lines) in pages.iter().enumerate() {
        let mut one = pdf.page(page(i));
        one.parent(tree)
            .media_box(Area::new(0., 0., 400., 300.))
            .contents(content(i));
        let mut resources = one.resources();
        resources.fonts().pair(Name(b"F"), font);
        resources.x_objects().pair(Name(b"P"), image);
        resources.finish();
        one.finish();
        let mut art = Content::new();
        if picture {
            art.save_state()
                .transform([400., 0., 0., 300., 0., 0.])
                .x_object(Name(b"P"))
                .restore_state();
        }
        for &(x, y, words) in *lines {
            art.begin_text()
                .set_font(Name(b"F"), 10.)
                .next_line(x, y)
                .show(Str(words.as_bytes()))
                .end_text();
        }
        pdf.stream(content(i), &art.finish());
    }
    Document::open(pdf.finish(), Limits::standalone()).unwrap()
}

/// The marks by page, from the left edge and as wide as they are, and the pages to look at.
fn look(pages: &[&[Line]], name: &str) -> (Vec<(usize, i32, i32)>, Vec<usize>) {
    let doc = document(pages, false);
    let texts = (0..doc.page_count()).map(|page| doc.page_text(page).ok());
    let found = find_divided(texts, name, || false);
    let place = |(page, r): &(usize, Rect)| (*page, r.x.round() as i32, r.w.round() as i32);
    (found.marks.iter().map(place).collect(), found.unsure)
}

#[test]
fn a_name_on_two_lines_of_a_cell_is_marked() {
    let table: &[Line] = &[
        (40., 200., "Jane"),
        (200., 200., "Total"),
        (40., 188., "Smith"),
        (200., 188., "250"),
    ];
    assert!(document(&[table], false).search("Jane Smith").is_empty());
    let found = look(&[table], "Jane  Smith");
    assert_eq!(found, (vec![(0, 40, 24), (0, 40, 30)], vec![]));
    for other in ["Jane Miller", "Owen", "Jane", ""] {
        assert_eq!(look(&[table], other), (vec![], vec![]), "{other}");
    }
    // Over three lines.
    let table: &[Line] = &[
        (40., 200., "Anna"),
        (200., 200., "Total"),
        (40., 188., "Jane"),
        (200., 188., "250"),
        (40., 176., "Smith"),
        (200., 176., "Paid"),
    ];
    let found = look(&[table], "Anna Jane Smith");
    let marks = vec![(0, 40, 24), (0, 40, 24), (0, 40, 30)];
    assert_eq!(found, (marks, vec![]));
}

#[test]
fn a_name_between_numbered_lines_is_marked_or_named() {
    let lines: &[Line] = &[
        (20., 200., "1"),
        (50., 200., "signed by Jane"),
        (20., 188., "2"),
        (50., 188., "Smith agreed"),
    ];
    let found = look(&[lines], "Jane Smith");
    assert_eq!(found, (vec![(0, 110, 24), (0, 50, 30)], vec![]));
    let lines: &[Line] = &[
        (40., 200., "1 signed by Jane"),
        (40., 188., "2 Smith agreed"),
    ];
    assert_eq!(look(&[lines], "Jane Smith"), (vec![], vec![0]));
}

#[test]
fn a_name_that_goes_on_in_the_next_column_is_found_in_reading_order() {
    let page: &[Line] = &[
        (40., 200., "It was signed"),
        (250., 200., "Smith agreed"),
        (40., 188., "today by Jane"),
        (250., 188., "to pay"),
    ];
    assert_eq!(document(&[page], false).search("Jane Smith").len(), 1);
    assert_eq!(look(&[page], "Jane Smith"), (vec![], vec![]));
    assert_eq!(look(&[page], "Jane Miller"), (vec![], vec![]));
    // The search finds this one, so there is nothing to add.
    let page: &[Line] = &[(40., 200., "signed by Jane"), (40., 188., "Smith today")];
    assert_eq!(look(&[page], "Jane Smith"), (vec![], vec![]));
}

#[test]
fn a_word_with_a_hyphen_at_the_end_of_a_line_is_marked() {
    let page: &[Line] = &[(40., 200., "signed by Jane Smi-"), (40., 188., "th in May")];
    let found = look(&[page], "Smith");
    assert_eq!(found, (vec![(0, 130, 18), (0, 40, 12)], vec![]));
    let found = look(&[page], "Jane Smith");
    assert_eq!(found, (vec![(0, 100, 48), (0, 40, 12)], vec![]));
    let page: &[Line] = &[(40., 200., "signed by Anne-"), (40., 188., "Marie in May")];
    let found = look(&[page], "Anne-Marie");
    assert_eq!(found, (vec![(0, 100, 30), (0, 40, 30)], vec![]));
    // Without a hyphen nobody can be sure.
    let page: &[Line] = &[(40., 200., "signed by Smi"), (40., 188., "th in May")];
    assert_eq!(look(&[page], "Smith"), (vec![], vec![0]));
}

#[test]
fn a_name_that_goes_on_on_the_next_page_is_marked_or_named() {
    let first: Line = (40., 40., "signed by Jane");
    let second: Line = (40., 250., "Smith agreed");
    let found = look(&[&[first], &[second]], "Jane Smith");
    assert_eq!(found, (vec![(0, 100, 24), (1, 40, 30)], vec![]));
    let found = look(
        &[
            &[first, (190., 20., "1")],
            &[(190., 280., "Contract"), second],
        ],
        "Jane Smith",
    );
    assert_eq!(found, (vec![], vec![0, 1]));
    let found = look(&[&[first], &[(40., 250., "Brown agreed")]], "Jane Smith");
    assert_eq!(found, (vec![], vec![]));
}

#[test]
fn text_between_two_pages_leaves_no_name_out() {
    let note = |y| (40., y, "See the contract");
    let first: Line = (40., 100., "signed by Jane");
    let second: Line = (40., 250., "Smith agreed");
    let notes = [first, note(76.), note(64.), note(52.), note(40.), note(28.)];
    let found = look(&[&notes, &[second]], "Jane Smith");
    assert_eq!(found, (vec![], vec![0, 1]));
    let letter = |y| (40., y, "Law office");
    let [a, b, c, d, e] = [290., 278., 266., 254., 242.].map(letter);
    let below = [a, b, c, d, e, (40., 230., "Smith agreed")];
    let found = look(&[&[first], &below], "Jane Smith");
    assert_eq!(found, (vec![], vec![0, 1]));
    // A page without words is no end.
    let found = look(&[&[first], &[], &[second]], "Jane Smith");
    assert_eq!(found, (vec![(0, 100, 24), (2, 40, 30)], vec![]));
    // The name begins inside a word.
    let found = look(&[&[(40., 40., "for MacJane")], &[second]], "Jane Smith");
    assert_eq!(found, (vec![], vec![0, 1]));
}

/// Pages of lines, each at `x` with letters `step` apart: one box for each, or one for them all.
fn made(lines: &[(f32, f32, bool, &str)]) -> PageText {
    let mut page = PageText::default();
    for (i, &(x, step, together, words)) in lines.iter().enumerate() {
        if i > 0 {
            page.text.push('\n');
        }
        let ends = words.char_indices().map(|(at, c)| at + c.len_utf8());
        let ends: Vec<usize> = ends
            .filter(|end| !together || *end == words.len())
            .collect();
        let mut from = 0;
        for (n, end) in ends.into_iter().enumerate() {
            let byte_start = page.text.len();
            page.text.push_str(&words[from..end]);
            from = end;
            page.glyphs.push(GlyphBox {
                byte_start,
                byte_end: page.text.len(),
                rect: Rect {
                    x: x + n as f32 * step,
                    y: 100. + i as f32 * 12.,
                    w: step.abs(),
                    h: 11.5,
                },
            });
        }
    }
    page
}

#[test]
fn a_name_behind_a_short_arabic_word_names_its_pages() {
    let second = made(&[(300., -6., false, "حداد وقع")]);
    for short in ["", "و", "ل", "ب", "ف"] {
        let first = made(&[(300., -6., false, &format!("محمد {short}سمير"))]);
        let found = find_divided([Some(&first), Some(&second)], "سمير حداد", || false);
        if short.is_empty() {
            assert!(found.unsure.is_empty() && !found.marks.is_empty());
        } else {
            assert_eq!(
                (found.unsure, found.marks.len()),
                (vec![0, 1], 0),
                "{short}"
            );
        }
    }
}

#[test]
fn spaces_at_the_ends_of_a_replaced_text_hide_no_name() {
    for (first, second) in [
        ("Jane ", "Smith"),
        ("Jane", " Smith"),
        (" Jane ", " Smith "),
    ] {
        // The text of another cell is between them.
        let mut page = made(&[
            (40., 30., true, first),
            (200., 6., false, "Total"),
            (40., 30., true, second),
        ]);
        for glyph in &mut page.glyphs {
            glyph.rect.y = if glyph.byte_start < first.len() + 6 {
                100.
            } else {
                112.
            };
        }
        assert!(find_matches(0, &page.text, "Jane Smith").is_empty());
        let found = find_divided([Some(&page)], "Jane Smith", || false);
        assert_eq!(
            (found.marks.len(), found.unsure),
            (2, vec![]),
            "{first}{second}"
        );
    }
}

#[test]
fn a_word_or_an_address_that_is_cut_anywhere_names_its_page() {
    // Whether it is looked for on the next page as well.
    let all: [(&[&str], &str, bool); 9] = [
        (&["signed by S", "mith in May"], "Smith", false),
        (&["signed by Smit", "h in May"], "Smith", false),
        (&["signed by Smi", "ths agreed"], "Smith", false),
        (&["call +96655", "1234567 now"], "551234567", false),
        (&["signed by Al", "i in May"], "Ali", false),
        (&["S", "mi", "th"], "Smith", false),
        (
            &["write to jane.smith@", "company.com"],
            "jane.smith@company.com",
            true,
        ),
        (
            &["write to jane", ".smith@company.com"],
            "jane.smith@company.com",
            true,
        ),
        (
            &["write to janesmith@", "company.com"],
            "smith@company.com",
            true,
        ),
    ];
    for (lines, name, far) in all {
        let rows = lines.iter().enumerate();
        let one: Vec<Line> = rows
            .map(|(i, words)| (40., 200. - 12. * i as f32, *words))
            .collect();
        assert_eq!(look(&[&one], name), (vec![], vec![0]), "{lines:?}");
        let (last, before) = one.split_last().unwrap();
        let found = look(&[before, &[*last]], name);
        let pages = if far { vec![0, 1] } else { vec![] };
        assert_eq!(found, (vec![], pages), "{lines:?}");
    }
    // Other words are no part of it.
    let page: &[Line] = &[(40., 200., "signed by Al"), (40., 188., "its owner")];
    assert_eq!(look(&[page], "Ali"), (vec![], vec![]));
    let page: &[Line] = &[
        (40., 200., "it was an"),
        (250., 200., "and then"),
        (40., 188., "old house"),
        (40., 176., "and a yard"),
    ];
    let next: &[Line] = &[(40., 250., "and more")];
    assert_eq!(look(&[page, next], "Anand"), (vec![], vec![]));
}

#[test]
fn pages_that_there_was_no_time_for_are_named() {
    let doc = document(&[&[(40., 40., "Jane")], &[(40., 250., "Smith")]], false);
    let texts = || (0..2).map(|page| doc.page_text(page).ok());
    let found = find_divided(texts(), "Jane Smith", || true);
    assert_eq!((found.marks.len(), found.unchecked), (0, vec![0, 1]));
    // Nobody knows how the first page goes on.
    let asked = std::cell::Cell::new(0);
    let found = find_divided(texts(), "Jane Smith", || {
        asked.replace(asked.get() + 1) == 1
    });
    assert_eq!((found.marks.len(), found.unchecked), (0, vec![0, 1]));
    let found = find_divided(texts(), "Jane Smith", || false);
    assert_eq!((found.marks.len(), found.unchecked), (2, vec![]));
}

#[test]
fn signs_that_look_the_same_are_the_same() {
    for (text, name) in [
        ("O\u{2019}Brien", "O'Brien"),
        ("O'Brien", "O\u{02BC}Brien"),
        ("O\u{2018}Brien", "O\u{2019}Brien"),
        ("Anne\u{2010}Marie", "Anne-Marie"),
        ("Anne-Marie", "Anne\u{2011}Marie"),
        ("Smi\u{AD}th", "Smith"),
        ("Smith", "Smi\u{AD}th"),
        ("Gri\u{FB03}th", "Griffith"),
    ] {
        let found = find_matches(0, text, name);
        assert_eq!(found.len(), 1, "{text} {name}");
        assert_eq!((found[0].start, found[0].end), (0, text.len()));
    }
}

#[test]
fn a_page_that_is_a_picture_is_known() {
    let is_picture = |lines: &[Line], picture: bool| {
        let doc = document(&[lines], picture);
        let text = doc.page_text(0).unwrap();
        text.picture
    };
    let words = "It was signed by both sides and by the client";
    let stamp: &[Line] = &[(40., 20., "Page 4")];
    let full = [200., 188., 176., 164., 152., 140.].map(|y| (40., y, words));
    let full: &[Line] = &full;
    let two: &[Line] = &[
        (40., 32., "CONFIDENTIAL - SUBJECT TO PROTECTIVE ORDER"),
        (40., 20., "ABC0001234"),
    ];
    assert!(is_picture(&[], true));
    assert!(is_picture(stamp, true), "a page number says nothing of it");
    assert!(is_picture(two, true), "a stamp of two lines on a scan");
    assert!(!is_picture(two, false));
    assert!(!is_picture(full, true));
    assert!(!is_picture(&[], false), "an empty page");
    assert!(!is_picture(stamp, false));
}
