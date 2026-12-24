// SPDX-License-Identifier: MPL-2.0
//! A name that is divided between lines, cells, columns or pages is marked, or its page is named.

use pdf_writer::{Content, Finish, Name, Pdf, Rect as Area, Ref, Str};
use wathaeq_core::{find_divided, find_matches, Document, Limits, Rect};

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
    let found = find_divided(texts, name);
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
fn a_name_that_goes_on_in_the_next_column_names_its_page() {
    let page: &[Line] = &[
        (40., 200., "It was signed"),
        (250., 200., "Smith agreed"),
        (40., 188., "today by Jane"),
        (250., 188., "to pay"),
    ];
    assert_eq!(look(&[page], "Jane Smith"), (vec![], vec![0]));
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
    let full: &[Line] = &[(40., 200., words)];
    assert!(is_picture(&[], true));
    assert!(is_picture(stamp, true), "a page number says nothing of it");
    assert!(!is_picture(full, true));
    assert!(!is_picture(&[], false), "an empty page");
    assert!(!is_picture(stamp, false));
}
