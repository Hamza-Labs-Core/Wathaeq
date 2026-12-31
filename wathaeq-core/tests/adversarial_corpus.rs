// SPDX-License-Identifier: MPL-2.0
//! Files as other programs make them, with everything shared and nested, taken through the work
//! that rewrites a file: joining, splitting, removing for good, and saving on top of an update.

use hayro_syntax::object::Object;
use wathaeq_core::redact::PagePicture;
use wathaeq_core::{
    extract_pages, merge_sources, split_by_bookmarks, split_by_ranges, split_every_n, Document,
    EditSession, Limits, MergeInput, Rect, RedactArea, RedactOptions, Redacted, SaveMode,
};

/// The bodies of objects 1.. as a file with a classic table.
fn pdf(objects: &[String]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for (i, body) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let start = out.len();
    out.extend_from_slice(table.as_bytes());
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn stream(entries: &str, data: &str) -> String {
    format!(
        "<< {entries} /Length {} >>\nstream\n{data}\nendstream",
        data.len()
    )
}

fn open(bytes: &[u8]) -> Document {
    Document::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

fn text(doc: &Document, page: usize) -> String {
    doc.page_text(page).unwrap().text.clone()
}

/// The file as it is, and after it what every dictionary and stream in it holds.
fn inside(bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    for object in open(bytes).raw_pdf().objects() {
        match object {
            Object::Stream(s) => {
                out.extend_from_slice(s.dict().data());
                out.push(b'\n');
                out.extend_from_slice(&s.decoded_data().unwrap_or_default());
            }
            Object::Dict(d) => out.extend_from_slice(d.data()),
            _ => {}
        }
        out.push(b'\n');
    }
    out
}

fn holds(all: &[u8], needle: &str) -> bool {
    all.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// How many streams of the file draw this.
fn drawings_with(bytes: &[u8], needle: &str) -> usize {
    open(bytes)
        .raw_pdf()
        .objects()
        .into_iter()
        .filter(|object| {
            matches!(object, Object::Stream(s)
                if s.decoded_data().is_ok_and(|data| holds(&data, needle)))
        })
        .count()
}

/// Three pages with one list of resources for all of them, and titles three levels deep. The
/// names in the list are the same in every book, and what they stand for is not.
fn book(tag: &str) -> Vec<u8> {
    let page = |content: usize| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {content} 0 R \
             /Resources 9 0 R >>"
        )
    };
    let content = |n: usize| {
        stream(
            "",
            &format!("BT /F1 10 Tf 40 200 Td ({tag} leaf {n}) Tj ET /X1 Do"),
        )
    };
    let title = |name: &str, parent: usize, page: usize, more: &str| {
        format!("<< /Title ({tag} {name}) /Parent {parent} 0 R /Dest [{page} 0 R /Fit] {more} >>")
    };
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /Outlines 12 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".into(),
        page(6),
        page(7),
        page(8),
        content(1),
        content(2),
        content(3),
        "<< /Font << /F1 10 0 R >> /XObject << /X1 11 0 R >> >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into(),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 400 300] /Resources 9 0 R",
            &format!("BT /F1 10 Tf 40 100 Td ({tag} letterhead) Tj ET"),
        ),
        "<< /Type /Outlines /First 13 0 R /Last 16 0 R /Count 4 >>".into(),
        title(
            "part one",
            12,
            3,
            "/Next 16 0 R /First 14 0 R /Last 14 0 R /Count 2",
        ),
        title("chapter", 13, 4, "/First 15 0 R /Last 15 0 R /Count 1"),
        title("section", 14, 5, ""),
        title("part two", 12, 5, "/Prev 13 0 R"),
    ])
}

fn titles(doc: &Document) -> Vec<(String, usize, Option<usize>)> {
    doc.outline()
        .iter()
        .map(|item| (item.title.clone(), item.depth, item.page))
        .collect()
}

fn entry(title: &str, depth: usize, page: usize) -> (String, usize, Option<usize>) {
    (title.into(), depth, Some(page))
}

#[test]
fn joined_books_keep_their_own_resources_under_the_same_names() {
    let (first, second) = (open(&book("Alpha")), open(&book("Beta")));
    let part = |doc, title: &str| MergeInput::Pdf {
        doc,
        pages: None,
        bookmark_title: title.into(),
    };
    let merged = merge_sources(
        &[
            part(&first, "One"),
            part(&second, "Two"),
            part(&first, "Again"),
        ],
        Limits::standalone(),
    )
    .unwrap();
    let doc = open(&merged);
    assert_eq!(doc.page_count(), 9);
    for page in 0..9 {
        let (own, other) = if page / 3 == 1 {
            ("Beta", "Alpha")
        } else {
            ("Alpha", "Beta")
        };
        let text = text(&doc, page);
        assert!(
            text.contains(&format!("{own} leaf {}", page % 3 + 1)),
            "{page}: {text}"
        );
        assert!(text.contains(&format!("{own} letterhead")), "{page}");
        assert!(!text.contains(other), "{page}: {text}");
    }
    // What three pages share is there once for each book that came in, not once for each page.
    assert_eq!(drawings_with(&merged, "Beta letterhead"), 1);
    assert_eq!(drawings_with(&merged, "Alpha letterhead"), 2);

    let mut expected = Vec::new();
    for (i, (title, tag)) in [("One", "Alpha"), ("Two", "Beta"), ("Again", "Alpha")]
        .into_iter()
        .enumerate()
    {
        let page = 3 * i;
        expected.push(entry(title, 0, page));
        expected.push(entry(&format!("{tag} part one"), 1, page));
        expected.push(entry(&format!("{tag} chapter"), 2, page + 1));
        expected.push(entry(&format!("{tag} section"), 3, page + 2));
        expected.push(entry(&format!("{tag} part two"), 1, page + 2));
    }
    assert_eq!(titles(&doc), expected);
}

#[test]
fn every_part_of_a_split_book_draws_its_page_and_keeps_its_titles() {
    let doc = open(&book("Alpha"));
    let parts = split_every_n(&doc, 1).unwrap();
    let ranges = split_by_ranges(&doc, &["1", "2", "3"]).unwrap();
    assert_eq!((parts.len(), ranges.len()), (3, 3));
    for (n, part) in parts.iter().zip(&ranges).enumerate() {
        for bytes in [part.0, part.1] {
            let doc = open(bytes);
            assert_eq!(doc.page_count(), 1);
            let text = text(&doc, 0);
            assert!(text.contains(&format!("Alpha leaf {}", n + 1)), "{text}");
            assert!(text.contains("Alpha letterhead"), "{text}");
            // The words of the other pages are not in the part, seen or unseen.
            let all = inside(bytes);
            for other in (1..=3).filter(|other| *other != n + 1) {
                assert!(!holds(&all, &format!("Alpha leaf {other}")), "{n}: {other}");
            }
            // No title leads to a page that is not there.
            assert!(titles(&doc)
                .iter()
                .all(|(_, _, page)| page.is_none_or(|page| page == 0)));
        }
    }
    let sections = split_by_bookmarks(&doc).unwrap();
    let names: Vec<_> = sections.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["Alpha part one", "Alpha part two"]);
    let first = open(&sections[0].1);
    assert_eq!(first.page_count(), 2);
    assert!(titles(&first).contains(&entry("Alpha chapter", 1, 1)));
    assert_eq!(open(&sections[1].1).page_count(), 1);

    // Joined again, the parts are the book.
    let parts: Vec<_> = parts.iter().map(|part| open(part)).collect();
    let inputs: Vec<_> = parts
        .iter()
        .map(|doc| MergeInput::Pdf {
            doc,
            pages: None,
            bookmark_title: String::new(),
        })
        .collect();
    let again = open(&merge_sources(&inputs, Limits::standalone()).unwrap());
    assert_eq!(again.page_count(), 3);
    for page in 0..3 {
        assert_eq!(text(&again, page), text(&doc, page));
    }
}

/// Every page as empty paper.
fn white(doc: &Document, page: usize, scale: f64) -> Option<PagePicture> {
    let info = doc.page_info(page).ok()?;
    let side = |v: f32| (f64::from(v) * scale).ceil() as u32;
    let (width, height) = (side(info.width), side(info.height));
    Some(PagePicture {
        width,
        height,
        rgba: vec![255; width as usize * height as usize * 4],
    })
}

fn redact(bytes: &[u8], areas: &[(usize, [f32; 4])]) -> Redacted {
    let areas: Vec<_> = areas
        .iter()
        .map(|&(page, [x, y, w, h])| RedactArea {
            page,
            rect: Rect { x, y, w, h },
        })
        .collect();
    EditSession::open(bytes.to_vec(), Limits::standalone())
        .unwrap()
        .redact(&areas, &RedactOptions::default(), Some(&white))
        .unwrap()
}

#[test]
fn a_box_finds_its_words_on_a_turned_and_cropped_page() {
    // The crop leaves 300 by 260 points, from (50, 20) on. Courier letters are 6 points wide, so
    // the word stands on (100, 150) and ends at 136. The boxes are worked out by hand here: a
    // box that came from the page text would be wrong in the same way as the text.
    let boxes = [
        (0, [50.0, 120.0, 36.0, 13.0]),
        (90, [127.0, 50.0, 13.0, 36.0]),
        (180, [214.0, 127.0, 36.0, 13.0]),
        (270, [120.0, 214.0, 13.0, 36.0]),
    ];
    for (turn, area) in boxes {
        for inherited in [false, true] {
            let place = format!("/MediaBox [0 0 400 300] /CropBox [50 20 350 280] /Rotate {turn}");
            let (tree, page) = if inherited {
                (place.as_str(), "")
            } else {
                ("", place.as_str())
            };
            let bytes = pdf(&[
                "<< /Type /Catalog /Pages 2 0 R >>".into(),
                format!("<< /Type /Pages /Kids [3 0 R] /Count 1 {tree} >>"),
                format!(
                    "<< /Type /Page /Parent 2 0 R {page} /Contents 4 0 R \
                     /Resources << /Font << /F1 5 0 R >> >> >>"
                ),
                stream(
                    "",
                    "BT /F1 10 Tf 70 150 Td (KEEP SECRET STAY) Tj 0 40 Td (OVER) Tj \
                     0 -80 Td (UNDER) Tj ET",
                ),
                "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into(),
            ]);
            assert!(text(&open(&bytes), 0).contains("SECRET"));
            let new = redact(&bytes, &[(0, area)]);
            assert!(!new.unclear);
            assert!(
                !holds(&inside(&new.bytes), "SECRET"),
                "{turn} {inherited}: still in the file"
            );
            let left = text(&open(&new.bytes), 0);
            for word in ["KEEP", "STAY", "OVER", "UNDER"] {
                assert!(
                    left.contains(word),
                    "{turn} {inherited}: {word} went: {left}"
                );
            }
        }
    }
}

/// Two pages that draw one form, which draws another at half the size. The word is in the inner
/// one, in pieces.
fn nested() -> Vec<u8> {
    let page = |content: usize| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {content} 0 R \
             /Resources 7 0 R >>"
        )
    };
    let form = "/Type /XObject /Subtype /Form /BBox [0 0 800 600] /Resources 7 0 R";
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        page(5),
        page(6),
        stream("", "BT /F1 10 Tf 40 250 Td (first page) Tj ET /Outer Do"),
        stream("", "BT /F1 10 Tf 40 250 Td (second page) Tj ET /Outer Do"),
        "<< /Font << /F1 8 0 R >> /XObject << /Outer 9 0 R /Inner 10 0 R >> >>".into(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into(),
        stream(
            form,
            "BT /F1 10 Tf 40 200 Td (outer words) Tj ET q 0.5 0 0 0.5 20 0 cm /Inner Do Q",
        ),
        // At half the size, 20 points are 10, and the line stands on (40, 100).
        stream(
            form,
            "BT /F1 20 Tf 40 200 Td [(HUSH) 0 <48555348>] TJ 144 0 Td (public) Tj ET",
        ),
    ])
}

#[test]
fn a_word_inside_nested_forms_leaves_every_stream_when_all_its_places_are_marked() {
    let bytes = nested();
    assert!(text(&open(&bytes), 0).contains("HUSHHUSH"));
    // The word: eight letters of 6 points from (40, 100) on.
    let area = [40.0, 191.0, 48.0, 12.0];

    let one = redact(&bytes, &[(0, area)]);
    let doc = open(&one.bytes);
    assert!(!text(&doc, 0).contains("HUSH"));
    assert!(text(&doc, 1).contains("HUSHHUSH"), "page two is not marked");

    let both = redact(&bytes, &[(0, area), (1, area)]);
    let all = inside(&both.bytes);
    for word in ["HUSH", "48555348"] {
        assert!(!holds(&all, word), "{word} is still in a stream");
    }
    for doc in [&doc, &open(&both.bytes)] {
        for (page, own) in ["first page", "second page"].into_iter().enumerate() {
            let text = text(doc, page);
            for word in [own, "outer words", "public"] {
                assert!(text.contains(word), "{page}: {word} went: {text}");
            }
        }
    }
}

/// One part of a file whose tables are streams. `objects` are written as they are, `packed` go
/// into the object stream `pack`, and the table itself is object `table`.
fn part(
    out: &mut Vec<u8>,
    objects: &[(u32, String)],
    pack: u32,
    packed: &[(u32, String)],
    table: u32,
    more: &str,
) -> usize {
    let mut rows: Vec<(u32, [u8; 7])> = Vec::new();
    let row = |kind: u8, place: usize, rest: u16| {
        let place = u32::try_from(place).unwrap().to_be_bytes();
        let rest = rest.to_be_bytes();
        [
            kind, place[0], place[1], place[2], place[3], rest[0], rest[1],
        ]
    };
    let mut write = |out: &mut Vec<u8>, id: u32, body: &str| {
        rows.push((id, row(1, out.len(), 0)));
        out.extend_from_slice(format!("{id} 0 obj\n{body}\nendobj\n").as_bytes());
    };
    for (id, body) in objects {
        write(out, *id, body);
    }
    if !packed.is_empty() {
        let (mut index, mut data) = (String::new(), String::new());
        for (id, body) in packed {
            index += &format!("{id} {} ", data.len());
            data += body;
            data.push('\n');
        }
        let entries = format!("/Type /ObjStm /N {} /First {}", packed.len(), index.len());
        write(out, pack, &stream(&entries, &(index + &data)));
        for (i, (id, _)) in packed.iter().enumerate() {
            rows.push((*id, row(2, pack as usize, u16::try_from(i).unwrap())));
        }
    }
    let start = out.len();
    rows.push((table, row(1, start, 0)));
    rows.sort_by_key(|(id, _)| *id);
    let index: String = rows.iter().map(|(id, _)| format!("{id} 1 ")).collect();
    out.extend_from_slice(
        format!(
            "{table} 0 obj\n<< /Type /XRef /Size 20 /W [1 4 2] /Index [{index}] /Root 1 0 R \
             /Length {} {more} >>\nstream\n",
            rows.len() * 7
        )
        .as_bytes(),
    );
    for (_, row) in rows {
        out.extend_from_slice(&row);
    }
    out.extend_from_slice(format!("\nendstream\nendobj\nstartxref\n{start}\n%%EOF\n").as_bytes());
    start
}

/// A file with streams for tables, and one update on top of it that replaces the words of the
/// first page and turns the second.
fn updated() -> Vec<u8> {
    let page = |content: u32, more: &str| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {content} 0 R \
             /Resources << /Font << /F1 7 0 R >> >> {more} >>"
        )
    };
    let words = |words: &str| stream("", &format!("BT /F1 10 Tf 40 200 Td ({words}) Tj ET"));
    let mut out = b"%PDF-1.7\n".to_vec();
    let base = part(
        &mut out,
        &[(5, words("OLDNAME gone")), (6, words("Second leaf"))],
        8,
        &[
            (1, "<< /Type /Catalog /Pages 2 0 R >>".into()),
            (2, "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into()),
            (3, page(5, "")),
            (4, page(6, "")),
            (
                7,
                "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into(),
            ),
        ],
        9,
        "",
    );
    part(
        &mut out,
        &[(5, words("NEWNAME stays"))],
        10,
        &[(4, page(6, "/Rotate 90"))],
        11,
        &format!("/Prev {base}"),
    );
    out
}

#[test]
fn an_update_with_its_own_table_stream_is_the_file_that_is_worked_on() {
    let bytes = updated();
    let doc = open(&bytes);
    assert_eq!(doc.page_count(), 2);
    assert!(text(&doc, 0).contains("NEWNAME stays"));
    assert!(!text(&doc, 0).contains("OLDNAME"));
    assert_eq!(doc.page_info(1).unwrap().rotation, 90);

    // An addition leaves every byte before it alone, and is read together with both of them.
    let mut edit = EditSession::open(bytes.clone(), Limits::standalone()).unwrap();
    edit.rotate_pages(&[0], 180).unwrap();
    let longer = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert!(longer.starts_with(&bytes));
    let doc = open(&longer);
    assert_eq!(doc.page_info(0).unwrap().rotation, 180);
    assert_eq!(doc.page_info(1).unwrap().rotation, 90);
    assert!(text(&doc, 0).contains("NEWNAME stays"));
    assert!(text(&doc, 1).contains("Second leaf"));

    // What the update replaced does not come along into a file that is written anew.
    let compact = EditSession::open(longer, Limits::standalone())
        .unwrap()
        .save_bytes(SaveMode::Compact)
        .unwrap();
    let first = extract_pages(&open(&bytes), &[0]).unwrap();
    for new in [&compact, &first] {
        let all = inside(new);
        assert!(holds(&all, "NEWNAME stays"));
        assert!(!holds(&all, "OLDNAME"), "the replaced words came along");
    }
}

#[test]
fn removing_for_good_also_removes_what_an_update_had_replaced() {
    // Seven letters of 6 points from (40, 200) on.
    let new = redact(&updated(), &[(0, [40.0, 91.0, 42.0, 12.0])]);
    let all = inside(&new.bytes);
    for word in ["NEWNAME", "OLDNAME"] {
        assert!(!holds(&all, word), "{word} is still in the file");
    }
    let doc = open(&new.bytes);
    assert!(text(&doc, 0).contains("stays"));
    assert!(text(&doc, 1).contains("Second leaf"));
    assert_eq!(doc.page_info(1).unwrap().rotation, 90);
}

/// Three pages with a word on each, and these titles as objects 11 and on. The first is 11.
fn titled(items: &[String]) -> Vec<u8> {
    let page = |content: usize| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {content} 0 R \
             /Resources << /Font << /F1 9 0 R >> >> >>"
        )
    };
    let content = |n: usize| stream("", &format!("BT /F1 10 Tf 40 200 Td (leaf {n}) Tj ET"));
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /Outlines 10 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".into(),
        page(6),
        page(7),
        page(8),
        content(1),
        content(2),
        content(3),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into(),
        "<< /Type /Outlines /First 11 0 R /Last 11 0 R /Count 1 >>".into(),
    ];
    objects.extend_from_slice(items);
    pdf(&objects)
}

/// The file joined with itself, without titles of its own for the two.
fn twice(doc: &Document) -> Document {
    let part = || MergeInput::Pdf {
        doc,
        pages: None,
        bookmark_title: String::new(),
    };
    let joined = open(&merge_sources(&[part(), part()], Limits::standalone()).unwrap());
    assert_eq!(joined.page_count(), 6);
    for page in 0..6 {
        let text = text(&joined, page);
        assert!(text.contains(&format!("leaf {}", page % 3 + 1)), "{text}");
    }
    joined
}

/// Each title inside the one before it.
fn nested_titles(levels: usize) -> Vec<u8> {
    let items: Vec<String> = (0..levels)
        .map(|n| {
            let inside = if n + 1 < levels {
                format!("/First {0} 0 R /Last {0} 0 R /Count 1", 12 + n)
            } else {
                String::new()
            };
            let (parent, page) = (10 + n, 3 + n % 3);
            format!(
                "<< /Title (level {n}) /Parent {parent} 0 R /Dest [{page} 0 R /Fit] {inside} >>"
            )
        })
        .collect();
    titled(&items)
}

#[test]
fn deeply_nested_titles_stay_with_their_pages() {
    const LEVELS: usize = 60;
    let doc = open(&nested_titles(LEVELS));
    let expected: Vec<_> = (0..LEVELS)
        .map(|n| entry(&format!("level {n}"), n, n % 3))
        .collect();
    assert_eq!(titles(&doc), expected);

    let mut both = expected.clone();
    both.extend((0..LEVELS).map(|n| entry(&format!("level {n}"), n, 3 + n % 3)));
    assert_eq!(titles(&twice(&doc)), both);

    // A part has the titles of its page, and they move up where those around them are gone.
    let parts = split_every_n(&doc, 1).unwrap();
    assert_eq!(parts.len(), 3);
    for (page, part) in parts.iter().enumerate() {
        let own: Vec<_> = (page..LEVELS)
            .step_by(3)
            .enumerate()
            .map(|(depth, n)| entry(&format!("level {n}"), depth, 0))
            .collect();
        assert_eq!(titles(&open(part)), own);
    }
    let sections = split_by_bookmarks(&doc).unwrap();
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].0, "level 0");
}

#[test]
fn titles_deeper_than_anybody_reads_end_somewhere() {
    let doc = open(&nested_titles(3000));
    let found = titles(&doc);
    assert!(!found.is_empty() && found.len() < 3000);
    assert_eq!(found[0], entry("level 0", 0, 0));
    // Refused or done: it comes back, and what it makes is a file with the same pages.
    let input = MergeInput::Pdf {
        doc: &doc,
        pages: None,
        bookmark_title: "Deep".into(),
    };
    if let Ok(joined) = merge_sources(&[input], Limits::standalone()) {
        assert_eq!(open(&joined).page_count(), 3);
    }
    if let Ok(parts) = split_every_n(&doc, 1) {
        assert!(parts.iter().all(|part| open(part).page_count() == 1));
    }
}

#[test]
fn titles_that_lead_back_to_themselves_come_once() {
    let doc = open(&titled(&[
        "<< /Title (one) /Parent 10 0 R /Dest [3 0 R /Fit] /Next 12 0 R >>".into(),
        // Its own child, and after it one that holds the first and comes before it again.
        "<< /Title (two) /Parent 10 0 R /Dest [4 0 R /Fit] /First 12 0 R /Next 13 0 R >>".into(),
        "<< /Title (three) /Parent 13 0 R /Dest [5 0 R /Fit] /First 11 0 R /Next 11 0 R >>".into(),
    ]));
    let own = [entry("one", 0, 0), entry("two", 0, 1), entry("three", 0, 2)];
    assert_eq!(titles(&doc), own);
    let joined = titles(&twice(&doc));
    let again = own.iter().map(|(title, _, page)| {
        let page = page.unwrap() + 3;
        entry(title, 0, page)
    });
    let both: Vec<_> = own.iter().cloned().chain(again).collect();
    assert_eq!(joined, both);

    let sections = split_by_bookmarks(&doc).unwrap();
    let names: Vec<_> = sections.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["one", "two", "three"]);
    for ((name, bytes), leaf) in sections.iter().zip(1..) {
        let part = open(bytes);
        assert_eq!(titles(&part), [entry(name, 0, 0)]);
        assert!(text(&part, 0).contains(&format!("leaf {leaf}")));
    }
}

#[test]
fn titles_that_lead_nowhere_never_get_a_page() {
    let doc = open(&titled(&[
        "<< /Title (whole) /Parent 10 0 R /Dest [3 0 R /Fit] /Next 12 0 R >>".into(),
        // A page that is not in the file, one that is a font, and one after the last.
        "<< /Title (gone) /Parent 10 0 R /Dest [99 0 R /Fit] /Next 13 0 R >>".into(),
        "<< /Title (font) /Parent 10 0 R /Dest [9 0 R /Fit] /First 97 0 R /Next 14 0 R >>".into(),
        "<< /Title (after) /Parent 10 0 R /Dest [77 /Fit] /Next 15 0 R >>".into(),
        // A name that nobody gave, and an action without a place.
        "<< /Title (name) /Parent 10 0 R /Dest (nowhere) /Next 16 0 R >>".into(),
        "<< /Title (action) /Parent 10 0 R /A << /S /GoTo >> /Next 17 0 R >>".into(),
        // The last one that can be read: the next is not there.
        "<< /Title (last) /Parent 10 0 R /Dest [5 0 R /Fit] /Next 98 0 R >>".into(),
    ]));
    let placed = |doc: &Document| -> Vec<_> {
        let all = titles(doc).into_iter();
        all.filter(|(_, _, page)| page.is_some()).collect()
    };
    let own = [entry("whole", 0, 0), entry("last", 0, 2)];
    assert_eq!(placed(&doc), own);
    let both = [
        entry("whole", 0, 0),
        entry("last", 0, 2),
        entry("whole", 0, 3),
        entry("last", 0, 5),
    ];
    assert_eq!(placed(&twice(&doc)), both);

    let sections = split_by_bookmarks(&doc).unwrap();
    let pages: Vec<_> = sections
        .iter()
        .map(|(name, bytes)| (name.as_str(), open(bytes).page_count()))
        .collect();
    assert_eq!(pages, [("whole", 2), ("last", 1)]);

    // A title that is none ends the list, and the pages are all there.
    let doc = open(&titled(&[
        "<< /Title (whole) /Parent 10 0 R /Dest [3 0 R /Fit] /Next 12 0 R >>".into(),
        "[1 2 3]".into(),
    ]));
    assert_eq!(titles(&doc), [entry("whole", 0, 0)]);
    assert_eq!(placed(&twice(&doc)).len(), 2);
}
