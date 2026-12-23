// SPDX-License-Identifier: MPL-2.0
//! Splitting a document into files, and page numbers that can be set again.
use std::fmt::Write;
use std::ops::ControlFlow;
use wathaeq_core::{
    plan_parts, split_document, Document, EditSession, Error, HeaderFooterConfig, Limits, Part,
    SaveMode, SplitBy,
};

/// Pages that say `Leaf 1`, `Leaf 2` and so on. `heavy` ones carry 40 kB that do not compress.
fn book(pages: usize, heavy: &[usize], asks: &str) -> Vec<u8> {
    book_and(pages, heavy, asks, &[])
}

/// The same with more objects, numbered from `4 + 2 * pages`.
fn book_and(pages: usize, heavy: &[usize], asks: &str, more: &[String]) -> Vec<u8> {
    let kids: String = (0..pages).map(|i| format!("{} 0 R ", 4 + 2 * i)).collect();
    let mut objects = vec![
        format!("<< /Type /Catalog /Pages 2 0 R {asks} >>"),
        format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".into(),
    ];
    let mut seed = 7u32;
    for i in 0..pages {
        let mut content = format!("BT /F1 20 Tf 40 100 Td (Leaf {}) Tj ET\n% ", i + 1);
        if heavy.contains(&i) {
            for _ in 0..40_000 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                content.push(char::from(b'0' + (seed >> 26) as u8));
            }
        }
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents {} 0 R \
             /Resources << /Font << /F1 3 0 R >> >> >>",
            5 + 2 * i
        ));
        objects.push(format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ));
    }
    objects.extend_from_slice(more);
    let mut out = String::from("%PDF-1.7\n");
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in objects.iter().enumerate() {
        writeln!(table, "{:010} 00000 n ", out.len()).unwrap();
        write!(out, "{} 0 obj\n{body}\nendobj\n", i + 1).unwrap();
    }
    let (count, start) = (objects.len() + 1, out.len());
    write!(
        out,
        "xref\n0 {count}\n{table}trailer\n<< /Size {count} /Root 1 0 R >>\n\
         startxref\n{start}\n%%EOF\n"
    )
    .unwrap();
    out.into_bytes()
}

fn open(bytes: Vec<u8>) -> Document {
    Document::open(bytes, Limits::standalone()).unwrap()
}

/// The numbers after `Leaf` of every page, which tell where it came from.
fn leaves(bytes: Vec<u8>) -> Vec<usize> {
    let doc = open(bytes);
    (0..doc.page_count())
        .map(|p| {
            let text = &doc.page_text(p).unwrap().text;
            let at = text.find("Leaf ").unwrap() + 5;
            let digits = text[at..].chars().take_while(char::is_ascii_digit);
            digits.collect::<String>().parse().unwrap()
        })
        .collect()
}

fn split(doc: &Document, by: &SplitBy) -> Vec<(Part, Vec<u8>)> {
    let mut out = Vec::new();
    let mut last = 0.0;
    let count = split_document(doc, by, |part, bytes, done| {
        assert!(done > last && done <= 1.0);
        last = done;
        out.push((part.clone(), bytes));
        ControlFlow::Continue(())
    })
    .unwrap();
    assert_eq!((count, last), (out.len(), 1.0));
    out
}

/// A bookmark, with the object numbers of its first child and the one after it, 0 for none.
fn bookmark(title: &str, page: usize, kids: usize, next: usize) -> String {
    let link = |name: &str, id: usize| match id {
        0 => String::new(),
        _ => format!("/{name} {id} 0 R "),
    };
    format!(
        "<< /Title ({title}) /Dest [{} 0 R /Fit] {}{}>>",
        4 + 2 * page,
        link("First", kids),
        link("Next", next)
    )
}

#[test]
fn every_page_lands_in_exactly_one_part() {
    let doc = open(book(7, &[], ""));
    let parts: Vec<_> = split(&doc, &SplitBy::Pages(3))
        .into_iter()
        .map(|(_, bytes)| leaves(bytes))
        .collect();
    assert_eq!(parts, [vec![1, 2, 3], vec![4, 5, 6], vec![7]]);
    assert_eq!(split(&doc, &SplitBy::Pages(usize::MAX)).len(), 1);
    assert!(plan_parts(&doc, &SplitBy::Pages(0)).is_err());

    let lists = SplitBy::Lists(vec!["6-7, 1".into(), "٢".into()]);
    let parts: Vec<_> = split(&doc, &lists)
        .into_iter()
        .map(|(_, bytes)| leaves(bytes))
        .collect();
    assert_eq!(parts, [vec![6, 7, 1], vec![2]]);
    assert!(plan_parts(&doc, &SplitBy::Lists(vec!["1".into(), "9".into()])).is_err());
}

#[test]
fn bookmarks_cut_where_the_chapters_start() {
    // The bookmarks are objects 16 and up; the first one leads.
    let titles = |marks: &[String]| {
        let asks = match marks {
            [] => "",
            _ => "/Outlines << /First 16 0 R >>",
        };
        let doc = open(book_and(6, &[], asks, marks));
        let parts = plan_parts(&doc, &SplitBy::Bookmarks).unwrap().unwrap();
        parts
            .into_iter()
            .map(|p| (p.title.unwrap_or_default(), p.pages))
            .collect::<Vec<_>>()
    };
    let flat = [bookmark("One", 1, 0, 17), bookmark("Two", 3, 0, 0)];
    assert_eq!(
        titles(&flat),
        [
            (String::new(), vec![0]),
            ("One".into(), vec![1, 2]),
            ("Two".into(), vec![3, 4, 5]),
        ]
    );
    // One bookmark for the whole book: its chapters count instead.
    let nested = [
        bookmark("Book", 0, 17, 0),
        bookmark("One", 0, 0, 18),
        bookmark("Two", 3, 0, 0),
    ];
    assert_eq!(
        titles(&nested),
        [("One".into(), vec![0, 1, 2]), ("Two".into(), vec![3, 4, 5])]
    );
    assert_eq!(titles(&[]).len(), 1);
}

#[test]
fn parts_by_size_are_as_full_as_they_can_be() {
    let doc = open(book(12, &[5, 9], ""));
    let light = wathaeq_core::extract_pages(&doc, &[0, 1, 2]).unwrap().len();
    let parts = split(&doc, &SplitBy::Size(light));
    let mut next = 0;
    for (i, (part, bytes)) in parts.iter().enumerate() {
        assert_eq!(part.pages[0], next);
        next = part.pages.last().unwrap() + 1;
        assert!(bytes.len() <= light || part.pages.len() == 1);
        // One page more would not have fitted.
        if i + 1 < parts.len() && bytes.len() <= light {
            let more: Vec<usize> = (part.pages[0]..=next).collect();
            let more = wathaeq_core::extract_pages(&doc, &more).unwrap();
            assert!(more.len() > light);
        }
    }
    assert_eq!(next, 12);
    assert!(parts.iter().any(|(p, _)| p.pages == [5]));
    assert_eq!(split(&doc, &SplitBy::Size(usize::MAX)).len(), 1);
}

#[test]
fn stopping_ends_the_work_at_once() {
    let doc = open(book(5, &[], ""));
    let mut seen = 0;
    let end = split_document(&doc, &SplitBy::Pages(1), |_, _, _| {
        seen += 1;
        if seen == 2 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    assert_eq!((end, seen), (Err(Error::Cancelled), 2));
}

fn footer(text: &str, pages: Option<Vec<usize>>) -> HeaderFooterConfig {
    HeaderFooterConfig {
        footer_center: text.into(),
        pages,
        ..Default::default()
    }
}

/// What every page says besides its own text.
fn added(edit: &EditSession) -> Vec<String> {
    let doc = open(edit.save_bytes(SaveMode::Compact).unwrap());
    (0..doc.page_count())
        .map(|p| {
            let text = &doc.page_text(p).unwrap().text;
            let own = format!("Leaf {}", p + 1);
            text.replacen(&own, "", 1).trim().to_string()
        })
        .collect()
}

#[test]
fn setting_page_numbers_again_replaces_them() {
    let mut edit = EditSession::open(book(4, &[], ""), Limits::standalone()).unwrap();
    assert!(!edit.set_header_footer(footer("", None)).unwrap() && !edit.is_dirty());
    assert!(edit
        .set_header_footer(footer("- <<Page>> -", None))
        .unwrap());
    assert_eq!(added(&edit), ["- 1 -", "- 2 -", "- 3 -", "- 4 -"]);

    // Other numbers for some of the pages, counting from the first of those.
    let mut some = footer("A<<Page>>", Some(vec![1, 2]));
    some.start_page_num = 1usize.wrapping_sub(1);
    assert!(edit.set_header_footer(some).unwrap());
    assert_eq!(added(&edit), ["- 1 -", "A1", "A2", "- 4 -"]);

    // Text that cannot be written changes nothing, and the file still opens.
    assert!(edit.set_header_footer(footer("\u{16A0}", None)).is_err());
    assert_eq!(added(&edit), ["- 1 -", "A1", "A2", "- 4 -"]);

    assert!(edit
        .set_header_footer(footer("", Some(vec![0, 1])))
        .unwrap());
    assert_eq!(added(&edit), ["", "", "A2", "- 4 -"]);
    for before in [
        ["- 1 -", "A1", "A2", "- 4 -"],
        ["- 1 -", "- 2 -", "- 3 -", "- 4 -"],
        [""; 4],
    ] {
        assert!(edit.undo());
        assert_eq!(added(&edit), before);
    }
    assert!(!edit.is_dirty());
}

#[test]
fn page_numbers_keep_the_original_file_and_use_western_digits() {
    let base = book(2, &[], "");
    let mut edit = EditSession::open(base.clone(), Limits::standalone()).unwrap();
    let mut cfg = footer("صفحة <<Page>> من <<TotalPages>>", None);
    cfg.header_center = "تقرير Q3".into();
    cfg.font_bytes =
        Some(include_bytes!("../../wathaeq-slint/assets/fonts/Alexandria-UI.ttf").to_vec());
    assert!(edit.set_header_footer(cfg).unwrap());
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert!(saved.starts_with(&base));
    let doc = open(saved);
    let text = &doc.page_text(1).unwrap().text;
    for word in ["صفحة", "من", "تقرير", "Q3", "2"] {
        assert!(text.contains(word), "{word} in {text}");
    }
    assert!(!text.contains('٢'));
}

/// The first number belongs to the first page that has one, also after pages before it go.
#[test]
fn numbers_stay_right_when_the_pages_before_them_are_deleted() {
    let numbers = |edit: &EditSession| -> Vec<String> {
        let doc = open(edit.save_bytes(SaveMode::Compact).unwrap());
        (0..doc.page_count())
            .map(|p| {
                let text = &doc.page_text(p).unwrap().text;
                text.split_once("No. ").map_or(String::new(), |(_, n)| {
                    n.chars().take_while(char::is_ascii_digit).collect()
                })
            })
            .collect()
    };
    let mut edit = EditSession::open(book(5, &[], ""), Limits::standalone()).unwrap();
    // What the panel sends for "First number" 1 with pages 4 and 5 selected.
    let mut cfg = footer("No. <<Page>>", Some(vec![3, 4]));
    cfg.start_page_num = 1usize.wrapping_sub(3);
    assert!(edit.set_header_footer(cfg).unwrap());
    assert_eq!(numbers(&edit), ["", "", "", "1", "2"]);

    edit.delete_pages(&[0, 1, 2]).unwrap();
    // Now 18446744073709551614 and 18446744073709551615.
    assert_eq!(numbers(&edit), ["1", "2"]);
    assert!(edit.undo());
    assert_eq!(numbers(&edit), ["", "", "", "1", "2"]);

    // Leaving only the cover out must not start at 0 either.
    let mut edit = EditSession::open(book(3, &[], ""), Limits::standalone()).unwrap();
    let mut cfg = footer("No. <<Page>>", Some(vec![1, 2]));
    cfg.start_page_num = 0;
    assert!(edit.set_header_footer(cfg).unwrap());
    edit.delete_pages(&[0]).unwrap();
    assert_eq!(numbers(&edit), ["1", "2"]);
}
