// SPDX-License-Identifier: MPL-2.0
//! Two files side by side in the real window.
mod common;

use common::{click, find, key, on_ui_thread, picture, picture_at, settle, wait_until};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Model};
use std::path::PathBuf;
use std::rc::Rc;
use wathaeq_core::{
    measure_text, Allowed, Document, EditSession, Limits, PageSize, Protection, Rect, SaveMode,
};
use wathaeq_slint::{CompareRow, Comparing, TabSet, ViewerWindow};

struct Folder(PathBuf);
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn session(rtl: bool) -> EditSession {
    let lang = if rtl { "ar" } else { "en" };
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../docs/samples/agreement-{lang}.pdf"));
    EditSession::open(std::fs::read(path).unwrap(), Limits::attachment()).unwrap()
}

/// Write `text` on the first page, with its top at `y`.
fn write(edit: &mut EditSession, rtl: bool, y: f32, text: &str) {
    let doc = edit.base_document();
    let page = doc.page_info(0).unwrap();
    let (w, h) = measure_text(text, 11.0, None).unwrap();
    let x = if rtl { page.width - 48.0 - w } else { 48.0 };
    let quad = doc.display_quad(0, Rect { x, y, w, h }).unwrap();
    let date = "D:20261224101500Z";
    edit.add_text(0, quad, text, 11.0, [31, 63, 168], "", date)
        .unwrap();
}

impl Folder {
    fn new(name: &str) -> Self {
        let folder =
            std::env::temp_dir().join(format!("wathaeq-compare-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn put(&self, name: &str, bytes: Vec<u8>) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// The agreement with a line of its own, and a second page that is empty or a photo.
    fn versions(&self, rtl: bool) -> [PathBuf; 2] {
        let (names, lines) = if rtl {
            (
                ["العقد - قديم.pdf", "العقد - جديد.pdf"],
                [
                    "يُدفع الباقي خلال 30 يومًا من الاستلام.",
                    "يُدفع الباقي خلال 45 يومًا من الاستلام. التوصيل مجاني.",
                ],
            )
        } else {
            (
                ["Agreement - old.pdf", "Agreement - new.pdf"],
                [
                    "The rest is due within 30 days of delivery.",
                    "The rest is due within 45 days of delivery. Transport is free.",
                ],
            )
        };
        let mut old = session(rtl);
        write(&mut old, rtl, 14.0, lines[0]);
        old.insert_blank_pages(1, 1, PageSize::A4).unwrap();
        let mut new = session(rtl);
        write(&mut new, rtl, 14.0, lines[1]);
        let photo = include_bytes!("library.jpg");
        new.insert_image_page(1, photo, PageSize::A4, 40.0).unwrap();
        [
            self.put(names[0], old.save_bytes(SaveMode::Compact).unwrap()),
            self.put(names[1], new.save_bytes(SaveMode::Compact).unwrap()),
        ]
    }
}

fn rows(ui: &ViewerWindow) -> Vec<CompareRow> {
    ui.global::<Comparing>().get_rows().iter().collect()
}

/// Open `new` and compare it with `old`.
fn compared(rtl: bool, old: PathBuf, new: PathBuf) -> (ViewerWindow, Rc<TabSet>) {
    let (ui, tabs, _, _) = common::tabbed(rtl);
    tabs.open(new);
    settle(ui.window());
    tabs.compare(old);
    done(&ui);
    (ui, tabs)
}

fn done(ui: &ViewerWindow) {
    let comparing = ui.global::<Comparing>();
    assert!(comparing.get_open());
    wait_until("comparison", || !comparing.get_busy());
    settle(ui.window());
}

#[test]
fn changes_are_listed_marked_and_visited_with_keys() {
    on_ui_thread(|| {
        let folder = Folder::new("list");
        let [old, new] = folder.versions(false);
        let (ui, _tabs) = compared(false, old, new);
        let comparing = ui.global::<Comparing>();
        assert_eq!(comparing.get_problem(), "");
        assert!(!comparing.get_incomplete());
        assert_eq!(comparing.get_pictures(), 2);
        let found = rows(&ui);
        let words: Vec<(i32, &str, &str)> = found
            .iter()
            .map(|r| (r.kind, r.old.as_str(), r.new.as_str()))
            .collect();
        assert_eq!(
            words,
            [(2, "30", "45"), (0, "", "Transport is free."), (2, "", "")]
        );
        assert!(found[2].picture && found[2].new_page == 2);

        // Both pages have a mark for the first one, and only the new one for the second.
        let marks = |side: i32, page: i32, row: i32| {
            let boxes = comparing.invoke_boxes(side, page, comparing.get_rows());
            boxes.iter().filter(|b| b.row == row).count()
        };
        assert_eq!((marks(0, 0, 0), marks(1, 0, 0)), (1, 1));
        assert_eq!((marks(0, 0, 1), marks(1, 0, 1)), (0, 1));
        assert!(marks(0, 1, 2) > 0 && marks(1, 1, 2) > 0);

        assert!(find(ui.window(), "Old, page 1").is_some());
        assert_eq!(comparing.get_current(), 0);
        key(ui.window(), Key::DownArrow);
        assert_eq!(comparing.get_current(), 1);
        key(ui.window(), Key::UpArrow);
        key(ui.window(), Key::UpArrow);
        assert_eq!(comparing.get_current(), 2, "around the ends");
        click(ui.window(), "Next change");
        assert_eq!(comparing.get_current(), 0);
        click(
            ui.window(),
            "Added, Page 1: \u{2068}Transport is free.\u{2069}",
        );
        assert_eq!(comparing.get_current(), 1);

        click(ui.window(), "Swap old and new");
        settle(ui.window());
        let swapped = rows(&ui);
        assert_eq!(
            (swapped[0].old.as_str(), swapped[0].new.as_str()),
            ("45", "30")
        );
        assert_eq!(swapped[1].kind, 1);
        assert_eq!(comparing.get_old().name, "Agreement - new.pdf");

        key(ui.window(), Key::Escape);
        settle(ui.window());
        assert!(!comparing.get_open() && rows(&ui).is_empty());
        assert!(!ui.get_dirty(), "the file is as it was");
        // The keys are the page's again.
        key(ui.window(), Key::End);
        assert_eq!(ui.get_current_page(), 2);
    });
}

/// A page with these drawing commands, and a small grey picture `/Im1` in these four shades.
fn drawn(content: &str, shades: [u8; 4]) -> Vec<u8> {
    made(content, "Helvetica", (2, 2, &shades))
}

/// The same with this font, and a grey picture of this width and height.
fn made(content: &str, font: &str, (wide, high, shades): (usize, usize, &[u8])) -> Vec<u8> {
    let hex: String = shades.iter().map(|s| format!("{s:02X}")).collect();
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> /XObject << /Im1 6 0 R >> >> >>"
            .to_string(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
        format!("<< /Type /Font /Subtype /Type1 /BaseFont /{font} >>"),
        format!(
            "<< /Type /XObject /Subtype /Image /Width {wide} /Height {high} /ColorSpace /DeviceGray \
             /BitsPerComponent 8 /Filter /ASCIIHexDecode /Length {} >>\nstream\n{hex}>\nendstream",
            hex.len() + 1
        ),
    ];
    file(&objects)
}

/// Pages with these drawing commands.
fn paged(contents: &[String]) -> Vec<u8> {
    let count = contents.len();
    let kids: String = (0..count).map(|i| format!("{} 0 R ", 4 + 2 * i)).collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {count} >>"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    for (i, content) in contents.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents {} 0 R \
             /Resources << /Font << /F1 3 0 R >> >> >>",
            5 + 2 * i
        ));
        let long = content.len();
        objects.push(format!(
            "<< /Length {long} >>\nstream\n{content}\nendstream"
        ));
    }
    file(&objects)
}

fn file(objects: &[String]) -> Vec<u8> {
    let mut out = String::from("%PDF-1.7\n");
    let mut places = Vec::new();
    for (n, object) in objects.iter().enumerate() {
        places.push(out.len());
        out.push_str(&format!("{} 0 obj\n{object}\nendobj\n", n + 1));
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
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF\n",
        objects.len() + 1
    ));
    out.into_bytes()
}

/// Lines of text, the first one at this height.
fn lines(y: i32, lines: &[&str]) -> String {
    let shown: String = lines.iter().map(|l| format!("({l}) Tj T* ")).collect();
    format!("BT /F1 12 Tf 16 TL 72 {y} Td {shown}ET ")
}

const PHOTO: &str = "q 200 0 0 200 72 400 cm /Im1 Do Q ";
const SHADES: [u8; 4] = [40, 90, 140, 190];

/// The changes between two files, and what is said about them.
fn said(old: Vec<u8>, new: Vec<u8>) -> (Vec<CompareRow>, String) {
    let (found, status, _) = told(old, new);
    (found, status)
}

/// The same, with the pages that have something uncertain.
fn told(old: Vec<u8>, new: Vec<u8>) -> (Vec<CompareRow>, String, i32) {
    let folder = Folder::new("drawn");
    let (old, new) = (folder.put("old.pdf", old), folder.put("new.pdf", new));
    let (ui, _tabs) = compared(false, old, new);
    assert_eq!(ui.global::<Comparing>().get_problem(), "");
    let starts = [
        "No differences",
        "No visible",
        "The words are the same.",
        "Only page numbers are different.",
        "Not everything ",
        "Changes: ",
        "Change ",
    ];
    let status = starts
        .iter()
        .find_map(|start| common::text_starting(ui.window(), start));
    let (found, unsure) = (rows(&ui), ui.global::<Comparing>().get_unsure());
    let _ = ui.hide();
    (found, status.expect("a status"), unsure)
}

#[test]
fn another_photo_or_drawing_beside_the_same_words_is_a_change() {
    on_ui_thread(|| {
        let words = ["The tenant pays for all of the water", "every month."];
        let whole = ["The tenant pays for all of the water every month."];
        // Another photo, and a line that is broken elsewhere.
        let old = drawn(&(PHOTO.to_string() + &lines(700, &words)), SHADES);
        let new = drawn(
            &(PHOTO.to_string() + &lines(700, &whole)),
            [190, 140, 90, 40],
        );
        let (found, _) = said(old.clone(), new);
        assert_eq!(found.len(), 1);
        assert!(found[0].picture);

        // A longer bar in a chart.
        let bar = |wide: i32| format!("0.2 0.4 0.8 rg 72 600 {wide} 12 re f 0 g ");
        let chart = |wide: i32| drawn(&(bar(wide) + &lines(700, &whole)), SHADES);
        let (found, _) = said(chart(40), chart(90));
        assert_eq!(found.len(), 1);
        assert!(found[0].picture);

        // The same words in a color that is hardly another one, also when they moved.
        for new in [&whole[..], &words[..]] {
            let grey = "0.12 g ".to_string() + &lines(700, new);
            let (found, _) = said(drawn(&lines(700, &whole), SHADES), drawn(&grey, SHADES));
            assert_eq!(found.len(), 1);
            assert!(found[0].picture);
        }

        assert_eq!(
            said(old.clone(), old),
            (
                Vec::new(),
                "No visible differences found. Small changes in pictures can be missed."
                    .to_string()
            )
        );
    });
}

/// Something is listed, or the window does not say that the files are the same.
fn is_told(old: Vec<u8>, new: Vec<u8>, what: &str) {
    for (old, new) in [(old.clone(), new.clone()), (new, old)] {
        let (found, status) = said(old, new);
        assert!(
            !found.is_empty() || !status.starts_with("No "),
            "{what}: {status}"
        );
    }
}

/// A number as on a pocket calculator, with its bars as (x, y, w, h). A digit is 4 points wide
/// and 8 high, and a bar is 0.8 thick.
fn bars(number: &str) -> Vec<[f32; 4]> {
    // Top, both upper sides, middle, both lower sides, bottom.
    let all = [
        [0.0, 7.2, 4.0, 0.8],
        [0.0, 4.0, 0.8, 4.0],
        [3.2, 4.0, 0.8, 4.0],
        [0.0, 3.6, 4.0, 0.8],
        [0.0, 0.0, 0.8, 4.0],
        [3.2, 0.0, 0.8, 4.0],
        [0.0, 0.0, 4.0, 0.8],
    ];
    let mut out = Vec::new();
    for (n, digit) in number.chars().enumerate() {
        let on = match digit {
            '0' => "1110111",
            '1' => "0010010",
            '2' => "1011101",
            '3' => "1011011",
            '5' => "1101011",
            '6' => "1101111",
            '8' => "1111111",
            _ => panic!("no bars for {digit}"),
        };
        let lit = all.iter().zip(on.chars()).filter(|(_, on)| *on == '1');
        out.extend(lit.map(|(b, _)| [b[0] + 6.0 * n as f32, b[1], b[2], b[3]]));
    }
    out
}

#[test]
fn a_small_change_never_ends_in_no_differences() {
    on_ui_thread(|| {
        // Another font with letters of the same width.
        let text = "BT /F1 10 Tf 72 700 Td (The tenant pays for all of the water) Tj ET ";
        for (font, other) in [
            ("Helvetica", "Helvetica-Oblique"),
            ("Courier", "Courier-Oblique"),
        ] {
            let page = |font: &str| made(text, font, (2, 2, &SHADES));
            is_told(page(font), page(other), other);
            let (found, status) = said(page(font), page(font));
            assert_eq!((found.len(), status.as_str()), (0, "No differences found."));
        }

        // Digits that are no text: drawn as shapes, or dots of a picture on a third of the page.
        let shapes = |number: &str| {
            let bars = bars(number).into_iter();
            let bars: String = bars
                .map(|[x, y, w, h]| format!("{} {} {w} {h} re f ", 72.0 + x, 500.0 + y))
                .collect();
            made(&(bars + text), "Helvetica", (2, 2, &SHADES))
        };
        let dots = |number: &str| {
            // Two dots to the point.
            let (wide, high) = (400, 200);
            let mut shades = vec![255u8; wide * high];
            for [x, y, w, h] in bars(number) {
                for row in (y * 2.0) as usize..((y + h) * 2.0).ceil() as usize {
                    for at in (x * 2.0) as usize..((x + w) * 2.0).ceil() as usize {
                        shades[(150 - row) * wide + 40 + at] = 30;
                    }
                }
            }
            let place = "q 500 0 0 250 48 300 cm /Im1 Do Q ";
            made(
                &(place.to_string() + text),
                "Helvetica",
                (wide, high, &shades),
            )
        };
        for (a, b) in [
            ("1260", "1280"),
            ("1350", "1850"),
            ("1250", "1260"),
            ("1300", "1380"),
        ] {
            is_told(shapes(a), shapes(b), "shapes");
            is_told(dots(a), dots(b), "dots");
        }

        // A thin and pale line.
        let line = "0.9 G 0.5 w 72 400 m 400 400 l S ".to_string() + text;
        let page = |content: &str| made(content, "Helvetica", (2, 2, &SHADES));
        is_told(page(text), page(&line), "a pale line");

        // The lines are broken elsewhere, and a picture changed under one of them.
        let under = |shades: [u8; 4], words: &[&str]| {
            drawn(
                &("q 60 0 0 12 72 698 cm /Im1 Do Q ".to_string() + &lines(700, words)),
                shades,
            )
        };
        let whole = under(SHADES, &["The tenant pays for all of the water"]);
        let broken = under(
            [190, 140, 90, 40],
            &["The tenant pays", "for all of the water"],
        );
        let (found, status) = said(whole, broken);
        assert!(
            !found.is_empty() || status.contains("unmarked differences or uncertain parts: 1."),
            "{status}"
        );
    });
}

/// Four pages with text, and a last line that `footer` gives for each page from 1 on.
fn numbered(footer: impl Fn(usize) -> String) -> Vec<String> {
    let words = ["water", "garden", "roof", "kitchen"];
    let pages = words.iter().enumerate();
    pages
        .map(|(i, word)| {
            let body = [
                format!("The tenant pays for the {word}"),
                format!("every month and keeps the {word} clean."),
                format!("The owner repairs the {word}"),
                format!("within a week when the {word} is damaged."),
                "Both of them keep a copy.".to_string(),
            ];
            let body: Vec<&str> = body.iter().map(String::as_str).collect();
            lines(700, &body) + &lines(60, &[&footer(i + 1)])
        })
        .collect()
}

#[test]
fn another_page_number_leaves_nothing_uncertain() {
    on_ui_thread(|| {
        let old = numbered(|n| format!("Page {n} of 4"));
        // An empty page after the others, or before them.
        let mut after = numbered(|n| format!("Page {n} of 5"));
        after.push(String::new());
        let mut before = numbered(|n| format!("Page {} of 5", n + 1));
        before.insert(0, String::new());
        for new in [after, before] {
            for (a, b) in [(&old, &new), (&new, &old)] {
                let (found, status, unsure) = told(paged(a), paged(b));
                assert_eq!(unsure, 0, "{status}");
                assert!(found.len() <= 1, "nothing but the empty page");
                assert!(!status.contains("Not everything"), "{status}");
            }
        }
        // As many pages, with their numbers written in another way.
        let new = numbered(|n| format!("Page 0{n} of 4"));
        let (found, status, unsure) = told(paged(&old), paged(&new));
        assert_eq!((found.len(), unsure), (0, 0), "{status}");
        assert_eq!(status, "Only page numbers are different.");
        // Beside a change that is listed, it is said too.
        let mut new = numbered(|n| format!("Page {n} of 5"));
        new[0] = new[0].replace("water", "power");
        new.push(String::new());
        let (found, status, _) = told(paged(&old), paged(&new));
        assert!(!found.is_empty());
        assert!(
            status.contains("Some page numbers are different."),
            "{status}"
        );
    });
}

/// Only the letters of a page number are left out, and not the line that it is in.
#[test]
fn a_change_beside_a_page_number_is_told() {
    on_ui_thread(|| {
        let told = |old: &[String], new: &[String]| {
            for (a, b) in [(old, new), (new, old)] {
                let (found, status, unsure) = told(paged(a), paged(b));
                assert!(!found.is_empty() || unsure > 0, "{status}");
                assert!(!status.contains("No differences"), "{status}");
            }
        };
        // A header without a number, and one with a number that is written in another way too.
        let headed = |header: &str| -> Vec<String> {
            let pages = numbered(|_| "Acme".to_string()).into_iter().enumerate();
            pages
                .map(|(i, page)| page + &lines(800, &[&header.replace('#', &(i + 1).to_string())]))
                .collect()
        };
        told(&headed("Lease  contract"), &headed("Lease    contract"));
        for new in ["#", "0#"] {
            for (a, b) in [("  ", "    "), ("    ", "  ")] {
                let old = headed(&format!("Lease{a}contract, page #"));
                told(&old, &headed(&format!("Lease{b}contract, page {new}")));
            }
        }

        // A box between the name and the number, on another place of the same line.
        let footer = |all: usize, color: &str| -> Vec<String> {
            let pages = numbered(|_| "Acme".to_string()).into_iter().enumerate();
            let mut pages: Vec<String> = pages
                .map(|(i, page)| {
                    let number = format!("BT /F1 12 Tf 450 60 Td (Page {} of {all}) Tj ET ", i + 1);
                    format!("{color} rg 250 60 10 10 re f 0 g {page}{number}")
                })
                .collect();
            pages.resize(all, String::new());
            pages
        };
        let old = footer(4, "0.8 0.2 0.2");
        let new = footer(5, "0.2 0.2 0.8");
        told(&old, &new);
        // On each page, and the empty page.
        let (found, status) = said(paged(&old), paged(&new));
        assert_eq!(found.iter().filter(|r| r.picture).count(), 5, "{status}");
    });
}

#[test]
fn positions_that_were_rounded_again_leave_nothing_uncertain() {
    on_ui_thread(|| {
        // Words at all kinds of places between two pixels.
        let page = |by: f64| {
            let words = (0..40i32).flat_map(|line| (0..5i32).map(move |word| (line, word)));
            let words: String = words
                .map(|(line, word)| {
                    let x = 60.0 + 95.0 * f64::from(word) + 0.13 * f64::from(line) + by;
                    let y = 790.0 - 18.07 * f64::from(line) + by;
                    format!("1 0 0 1 {x:.2} {y:.2} Tm (water {line} {word}) Tj ")
                })
                .collect();
            format!("BT /F1 10 Tf {words}ET ")
        };
        for by in [0.01, -0.01] {
            // Without a picture, and with one, which is drawn finer.
            let (found, status, unsure) = told(paged(&[page(0.0)]), paged(&[page(by)]));
            assert_eq!((found.len(), unsure), (0, 0), "{status}");
            assert_eq!(status, "No differences found.");
            let pictured = |by: f64| drawn(&(PHOTO.to_string() + &page(by)), SHADES);
            let (found, status, unsure) = told(pictured(0.0), pictured(by));
            assert_eq!((found.len(), unsure), (0, 0), "{status}");
        }
    });
}

#[test]
fn a_page_can_have_a_change_and_something_uncertain() {
    on_ui_thread(|| {
        let text = lines(700, &["The tenant pays for all of the water"]);
        let bar = |wide: i32| format!("0.2 0.4 0.8 rg 72 600 {wide} 12 re f 0 g ");
        let page = |content: String| drawn(&(content + &text), SHADES);
        let (found, status, unsure) = told(page(bar(40)), page(bar(90)));
        assert_eq!((found.len(), unsure), (1, 0), "{status}");
        let pale = "0.9 G 0.5 w 72 300 m 400 300 l S ";
        let (found, status, unsure) = told(page(bar(40)), page(bar(90) + pale));
        assert_eq!((found.len(), unsure), (1, 1), "{status}");
        assert!(status.contains("Not everything could be compared."));
        // A line that can hardly be seen.
        let paler = pale.replace("0.9 G", "0.97 G");
        let (found, status, unsure) = told(page(bar(40)), page(bar(90) + &paler));
        assert_eq!((found.len(), unsure), (1, 1), "{status}");

        // Two boxes, one drawn before the other.
        let boxes = ["72 600 40 12 re f ", "72 500 40 12 re f "];
        let new = [boxes[1], boxes[0]].concat();
        let (found, status, unsure) = told(page(boxes.concat()), page(new));
        assert_eq!((found.len(), unsure), (0, 0), "{status}");
    });
}

#[test]
fn a_scan_is_the_same_or_it_was_not_compared() {
    on_ui_thread(|| {
        // A picture on the whole page, as a scanner makes it.
        let sheet = "q 595 0 0 842 0 0 cm /Im1 Do Q ";
        let typed = lines(700, &["The tenant pays for all of the water every month."]);
        // Alone, and with its words behind it.
        for content in [sheet.to_string(), format!("3 Tr {typed}{sheet}")] {
            let old = drawn(&content, SHADES);
            // Another scan of the same sheet, or of another one: nobody can tell.
            let (found, status) = said(old.clone(), drawn(&content, [40, 90, 140, 191]));
            assert_eq!(found, []);
            assert!(status.ends_with("were not compared: 1."), "{status}");
            let (found, status) = said(old.clone(), old);
            assert_eq!(found, []);
            assert!(
                status.starts_with("No visible differences found."),
                "{status}"
            );
        }
        // On an empty page every picture is new.
        let (found, _) = said(drawn("", SHADES), drawn(sheet, SHADES));
        assert_eq!(found.len(), 1);
        assert!(found[0].picture);
    });
}

#[test]
fn only_what_was_compared_is_called_the_same() {
    on_ui_thread(|| {
        let whole = ["The tenant pays for all of the water every month."];
        let words = ["The tenant pays for all of the water", "every month."];
        let page = |content: String| drawn(&content, SHADES);
        assert_eq!(
            said(page(lines(700, &whole)), page(lines(700, &whole))).1,
            "No differences found."
        );
        // The same words at another place.
        let (found, status) = said(page(lines(700, &whole)), page(lines(700, &words)));
        assert_eq!(found, []);
        assert!(status.starts_with("The words are the same."), "{status}");

        // The words stand elsewhere, and so does a drawing: that was not compared.
        let folder = Folder::new("both");
        let bar = |wide: i32| format!("0.2 0.4 0.8 rg 72 600 {wide} 12 re f 0 g ");
        let old = page(bar(40) + &lines(700, &whole));
        let new = page(bar(90) + &lines(700, &words));
        let (old, new) = (folder.put("old.pdf", old), folder.put("new.pdf", new));
        let (ui, _tabs) = compared(false, old, new);
        let comparing = ui.global::<Comparing>();
        assert_eq!(rows(&ui).len(), 0);
        assert_eq!(comparing.get_uncompared(), 1);
        // Something can't be read, says the headline also beside the changes.
        comparing.set_incomplete(true);
        comparing.set_rows(Default::default());
        settle(ui.window());
        assert!(find(
            ui.window(),
            "Not everything could be compared. Some text or pictures can't be read, so changes may be missing. Pages whose pictures and drawings were not compared: 1. On some pages, the place and look of the words were not compared."
        )
        .is_some());
    });
}

/// Two pages of which the words are not the same: how many changes of words and of pictures are
/// listed, how many pages are uncertain, and how many were not compared.
fn edited(old: Vec<u8>, new: Vec<u8>) -> (usize, usize, i32, i32) {
    let folder = Folder::new("edited");
    let (old, new) = (folder.put("old.pdf", old), folder.put("new.pdf", new));
    let (ui, _tabs) = compared(false, old, new);
    let comparing = ui.global::<Comparing>();
    assert_eq!(comparing.get_problem(), "");
    let found = rows(&ui);
    let pictures = found.iter().filter(|row| row.picture).count();
    let counts = (
        found.len() - pictures,
        pictures,
        comparing.get_unsure() + comparing.get_scans(),
        comparing.get_uncompared(),
    );
    let _ = ui.hide();
    counts
}

#[test]
fn pictures_on_a_page_with_other_words_are_compared_too() {
    on_ui_thread(|| {
        let water = ["The tenant pays for all of the water every month."];
        let gas = ["The tenant pays for all of the gas every month."];
        let longer = [
            "The tenant pays for all of the gas",
            "every month, and never later than that.",
        ];
        let photo = |words: &[&str], shades| {
            let text = lines(700, words);
            drawn(&(PHOTO.to_string() + &text), shades)
        };
        let (light, dark) = (SHADES, [190, 140, 90, 40]);

        // The same photo, also when the words take another line.
        for new in [&gas[..], &longer[..]] {
            let (words, pictures, unsure, uncompared) =
                edited(photo(&water, light), photo(new, light));
            assert!(words > 0);
            assert_eq!((pictures, unsure, uncompared), (0, 0, 0));
        }
        // Another photo beside the other word.
        for (old, new) in [(light, dark), (dark, light)] {
            let found = edited(photo(&water, old), photo(&gas, new));
            assert_eq!(found, (1, 1, 0, 0));
        }

        // A longer bar in a chart, and a chart that is only on one of the pages.
        let chart = |words: &[&str], wide: i32| {
            let bar = format!("0.2 0.4 0.8 rg 72 600 {wide} 12 re f 0 g ");
            drawn(&(bar + &lines(700, words)), SHADES)
        };
        assert_eq!(edited(chart(&water, 40), chart(&gas, 90)), (1, 1, 0, 0));
        assert_eq!(edited(chart(&water, 40), chart(&gas, 40)), (1, 0, 0, 0));
        let plain = drawn(&lines(700, &water), SHADES);
        assert_eq!(edited(plain, chart(&gas, 90)), (1, 1, 0, 0));
    });
}

#[test]
fn what_other_words_hide_on_a_picture_is_not_called_the_same() {
    on_ui_thread(|| {
        let water = ["The tenant pays for all of the water every month."];
        let gas = ["The tenant pays for all of the gas every month."];
        // The words stand on the photo. What is under them can't be told.
        let on_photo = |words: &[&str]| drawn(&(PHOTO.to_string() + &lines(450, words)), SHADES);
        let found = edited(on_photo(&water), on_photo(&gas));
        assert_eq!(found, (1, 0, 1, 0));

        // A scan with its words behind it: the words are compared, and the scan as scans are.
        let scan = |words: &[&str], shades| {
            let sheet = "q 595 0 0 842 0 0 cm /Im1 Do Q ";
            drawn(&format!("3 Tr {}{sheet}", lines(700, words)), shades)
        };
        let same = edited(scan(&water, SHADES), scan(&gas, SHADES));
        assert_eq!(same, (1, 0, 0, 0));
        let other = edited(scan(&water, SHADES), scan(&gas, [40, 90, 140, 191]));
        assert_eq!(other, (1, 0, 1, 0));
    });
}

#[test]
fn only_letters_that_changed_hide_a_drawing() {
    on_ui_thread(|| {
        // A label that stays, and a line with another word above it.
        let page = |under: &str, word: &str| {
            let words = lines(700, &["The tenant pays for all of the", word]);
            drawn(
                &format!("{under} 0 g {words}{}", lines(600, &["Width"])),
                SHADES,
            )
        };
        let band = "0.3 0.6 0.9 rg 70 596 38 15 re f";
        // A band behind the label comes, goes, or gets another color.
        for (old, new) in [
            ("", band),
            (band, ""),
            (band, "0.9 0.3 0.3 rg 70 596 38 15 re f"),
        ] {
            let (words, pictures, _, uncompared) = edited(page(old, "water"), page(new, "gas"));
            assert_eq!((words, pictures, uncompared), (1, 1, 0), "{old} to {new}");
        }
        assert_eq!(edited(page(band, "water"), page(band, "gas")), (1, 0, 0, 0));

        // Under the word that is another one: nobody can say what is there.
        let small = "0.6 g 74 686 14 5 re f";
        let (words, _, unsure, uncompared) =
            edited(page(small, "water"), page("0.2 g 74 686 14 5 re f", "gas"));
        assert_eq!((words, unsure, uncompared), (1, 1, 0));
        // The same drawing there is no question.
        assert_eq!(
            edited(page(small, "water"), page(small, "gas")),
            (1, 0, 0, 0)
        );

        // Another picture behind the label that stays.
        let photo = |shades: [u8; 4], word: &str| {
            let words = lines(700, &["The tenant pays for all of the", word]);
            let photo = "q 40 0 0 15 70 596 cm /Im1 Do Q ";
            drawn(&format!("{photo}{words}{}", lines(600, &["Width"])), shades)
        };
        let (words, pictures, ..) =
            edited(photo(SHADES, "water"), photo([190, 140, 90, 40], "gas"));
        assert_eq!((words, pictures), (1, 1));
    });
}

#[test]
fn a_line_just_below_a_word_that_changed_is_not_called_the_same() {
    on_ui_thread(|| {
        let words = |word: &str| lines(700, &["The tenant pays for all of the", word]);
        // The lowest place that the letters of the other word take, from the top of the page.
        let bottom = ["water", "gas"].map(|word| {
            let doc = Document::open(drawn(&words(word), SHADES), Limits::attachment()).unwrap();
            let text = doc.page_text(0).unwrap();
            let ends = text.glyphs.iter().map(|g| g.rect.y + g.rect.h);
            ends.fold(0.0, f32::max)
        });
        // Two points further down begins a line, which is one point thick.
        let y = 842.0 - bottom[0].max(bottom[1]) - 3.0;
        let page = |wide: i32, word: &str| {
            let line = format!("0.2 g 74 {y} {wide} 1 re f 0 g ");
            drawn(&(line + &words(word)), SHADES)
        };
        let (words, pictures, unsure, uncompared) = edited(page(6, "water"), page(14, "gas"));
        assert_eq!((words, uncompared), (1, 0));
        assert!(pictures > 0 || unsure > 0, "the other line is not told");
        // The same line leaves nothing open.
        let same = edited(page(14, "water"), page(14, "gas"));
        assert_eq!(same, (1, 0, 0, 0));
    });
}

#[test]
fn a_diagram_that_is_gone_or_a_photo_that_moved_is_told() {
    on_ui_thread(|| {
        let shapes = "0.3 0.6 0.9 rg 72 500 80 30 re f 200 500 80 30 re f 152 513 48 4 re f 0 g ";
        let labels = "BT /F1 12 Tf 84 510 Td (Start) Tj 128 0 Td (End) Tj ET ";
        let page = |diagram: &str, word: &str| {
            let words = lines(700, &["The tenant pays for all of the", word]);
            drawn(&(diagram.to_string() + &words), SHADES)
        };
        let whole = format!("{shapes}{labels}");
        // The labels stay without their boxes.
        let (_, pictures, _, uncompared) = edited(page(&whole, "water"), page(labels, "gas"));
        assert!(pictures > 0);
        assert_eq!(uncompared, 0);
        // All of it is gone.
        let (words, pictures, unsure, _) = edited(page(&whole, "water"), page("", "gas"));
        assert!(words > 0);
        assert!(pictures > 0 || unsure > 0);

        // One more line above it moves the photo down.
        let photo = |y: i32| format!("q 200 0 0 200 72 {y} cm /Im1 Do Q ");
        let old = lines(700, &["The tenant pays for the water", "every month."]);
        let new = lines(
            700,
            &[
                "The tenant pays for the water",
                "and for the gas",
                "every month.",
            ],
        );
        let (words, pictures, unsure, uncompared) = edited(
            drawn(&(photo(440) + &old), SHADES),
            drawn(&(photo(424) + &new), SHADES),
        );
        assert!(words > 0);
        assert!(pictures > 0 || unsure > 0);
        assert_eq!(uncompared, 0);
    });
}

#[test]
fn a_file_compared_with_what_is_saved_of_it() {
    on_ui_thread(|| {
        let folder = Folder::new("saved");
        let [old, _] = folder.versions(false);
        let (ui, tabs) = compared(false, old.clone(), old.clone());
        let comparing = ui.global::<Comparing>();
        assert_eq!(rows(&ui).len(), 0);
        assert!(find(
            ui.window(),
            "No visible differences found. Small changes in pictures can be missed."
        )
        .is_some());

        // A command for the page closes the comparison first.
        ui.invoke_run_command("text".into());
        settle(ui.window());
        assert!(!comparing.get_open());
        let typing = ui.global::<wathaeq_slint::Writing>();
        typing.invoke_finish(true);
        // Below everything on the page, because letters over each other are read as one word.
        let page = session(false);
        let text = page.base_document().page_text(0).unwrap().glyphs.clone();
        let last = text.iter().map(|g| g.rect.y + g.rect.h).fold(0., f32::max);
        typing.invoke_begin(0, 48., last + 12.);
        typing.set_draft("Unsaved".into());
        typing.invoke_finish(true);
        settle(ui.window());
        assert!(ui.get_dirty());
        tabs.compare(old);
        done(&ui);
        let found = rows(&ui);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].kind, found[0].new.as_str()), (0, "Unsaved"));
    });
}

#[test]
fn a_locked_a_damaged_and_a_missing_file() {
    on_ui_thread(|| {
        let folder = Folder::new("locked");
        let [old, new] = folder.versions(false);
        let secret = format!("key-{}", std::process::id());
        let mut edit =
            EditSession::open(std::fs::read(&old).unwrap(), Limits::attachment()).unwrap();
        // No second password.
        let none = String::new();
        let lock = Protection::new(&secret, &none, Allowed::default()).unwrap();
        edit.protect(Some(lock)).unwrap();
        let locked = folder.put("locked.pdf", edit.save_bytes(SaveMode::Compact).unwrap());
        let (ui, tabs) = compared(false, locked, new);
        let comparing = ui.global::<Comparing>();
        assert!(comparing.get_locked() && !comparing.get_wrong());
        assert!(find(ui.window(), "Password of the other file").is_some());
        comparing.invoke_unlock(format!("{secret}x").into());
        done(&ui);
        assert!(comparing.get_locked() && comparing.get_wrong());
        comparing.invoke_unlock(secret.as_str().into());
        done(&ui);
        assert!(!comparing.get_locked());
        assert_eq!(rows(&ui).len(), 3);

        for path in [
            folder.put("damaged.pdf", b"no PDF".to_vec()),
            folder.0.join("gone.pdf"),
        ] {
            tabs.compare(path);
            done(&ui);
            assert_eq!(comparing.get_problem(), "The other file can't be opened.");
            assert_eq!(rows(&ui).len(), 0);
        }

        // Another tab closes it, also while it is still at work.
        tabs.compare(old.clone());
        tabs.open(old);
        settle(ui.window());
        assert!(!comparing.get_open());
    });
}

#[test]
#[ignore = "writes headless website PNGs to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let folder = Folder::new("shots");
            let [old, new] = folder.versions(rtl);
            let (ui, _tabs) = compared(rtl, old, new);
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                picture(&ui, &dir.join(format!("retina-{lang}-compare-{theme}.png")));
            }
            // The note is there in full in a narrow window too.
            let comparing = ui.global::<Comparing>();
            comparing.set_incomplete(true);
            comparing.set_uncompared(12);
            let size = slint::LogicalSize::new(640., 480.);
            ui.window().set_size(size.to_physical(2.));
            ui.window().dispatch_event(WindowEvent::Resized { size });
            settle(ui.window());
            let shot = ui.window().take_snapshot().unwrap();
            let png = wathaeq_core::encode_png(shot.width(), shot.height(), shot.as_bytes());
            let file = dir.join(format!("detail-{lang}-compare-narrow.png"));
            std::fs::write(file, png.unwrap()).unwrap();
            let _ = ui.hide();
        }
    });
}

/// The picture for the website: a contract in two versions.
#[test]
#[ignore = "writes website pictures"]
fn contract_screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl, names, added) in [
            (
                "ar",
                true,
                ["عقد الصيانة - قديم.pdf", "عقد الصيانة - جديد.pdf"],
                "ويحق لأي طرف إنهاؤه",
            ),
            (
                "en",
                false,
                [
                    "Maintenance agreement - old.pdf",
                    "Maintenance agreement - new.pdf",
                ],
                "Either side can end it",
            ),
        ] {
            let folder = Folder::new("contract");
            let [old, new] = ["old", "new"].map(|version| {
                let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join(format!("../docs/samples/contract-{lang}-{version}.pdf"));
                let name = names[usize::from(version == "new")];
                folder.put(name, std::fs::read(path).unwrap())
            });
            let (ui, _tabs) = compared(rtl, old, new);
            let found = rows(&ui);
            let said: Vec<(&str, &str)> = found
                .iter()
                .map(|r| (r.old.as_str(), r.new.as_str()))
                .collect();
            assert!(said.contains(&("72", "24")), "{said:?}");
            assert!(said.iter().any(|(_, new)| new.contains(added)), "{said:?}");
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                let file = dir.join(format!("retina-{lang}-compare-contract-{theme}.png"));
                picture_at(&ui, &file, slint::LogicalSize::new(1152., 720.), 2.5);
            }
            let _ = ui.hide();
        }
    });
}
