// SPDX-License-Identifier: MPL-2.0
//! Text selected over several pages: dragging on, the whole document, copying and marking it.
mod common;

use common::{on_ui_thread, settle, wait_until};
use slint::{ComponentHandle, Model};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use wathaeq_core::{Document, EditSession, Limits, SaveMode};
use wathaeq_slint::{Markup, ReadAloud, ViewerWindow};

/// Pages of 400 by 300 points with one line each, 40 points from the top. An empty string gives
/// a page without text.
fn pages(lines: &[&str]) -> Vec<u8> {
    cropped(lines, "", "")
}

/// The same with `extra` for every page and `more` drawn on it.
fn cropped(lines: &[&str], extra: &str, more: &str) -> Vec<u8> {
    let kids: String = (0..lines.len())
        .map(|i| format!("{} 0 R ", 4 + 2 * i))
        .collect();
    let mut bodies = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", lines.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
    ];
    for (i, line) in lines.iter().enumerate() {
        bodies.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] {extra} /Contents {} 0 R \
             /Resources << /Font << /F1 3 0 R >> >> >>",
            5 + 2 * i
        ));
        let data = if line.is_empty() {
            more.to_string()
        } else {
            format!("BT /F1 20 Tf 40 250 Td ({line}) Tj ET {more}")
        };
        bodies.push(format!(
            "<< /Length {} >>\nstream\n{data}\nendstream",
            data.len()
        ));
    }
    let mut out = String::from("%PDF-1.7\n");
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in bodies.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out += &format!("{} 0 obj\n{body}\nendobj\n", i + 1);
    }
    let start = out.len();
    let size = bodies.len() + 1;
    out += &format!(
        "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
    );
    out.into_bytes()
}

fn window(lines: &[&str]) -> (ViewerWindow, Rc<RefCell<String>>) {
    window_of(pages(lines))
}

fn window_of(bytes: Vec<u8>) -> (ViewerWindow, Rc<RefCell<String>>) {
    let (ui, _saved) = common::window(bytes, "Pages.pdf", false);
    let copied = Rc::new(RefCell::new(String::new()));
    let log = Rc::clone(&copied);
    ui.on_copy_text(move |text| *log.borrow_mut() = text.into());
    settle(ui.window());
    (ui, copied)
}

/// How many boxes each page shows for the selection.
fn shown(ui: &ViewerWindow) -> Vec<usize> {
    (0..ui.get_pages())
        .map(|p| ui.invoke_highlights(p, 0).row_count())
        .collect()
}

const GAP: f32 = 18.0;

#[test]
fn a_drag_goes_on_over_the_next_pages_and_back() {
    on_ui_thread(|| {
        let (ui, copied) = window(&["first page", "", "third page", "fourth"]);
        ui.invoke_select(0, 0., 45., false);
        // The scale is 2 here: page 2 begins after two pages and two gaps.
        let third = 2. * (600. + GAP);
        ui.invoke_select_far(0, 799., third + 90., 2., GAP);
        assert_eq!(shown(&ui), [1, 0, 1, 0]);
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "first page\nthird page");
        assert!(ui.get_status().contains('3'), "{}", ui.get_status());

        // Coming back, the later pages are let go.
        ui.invoke_select(0, 399., 45., true);
        assert_eq!(shown(&ui), [1, 0, 0, 0]);
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "first page");

        // Upwards, and further than there are pages.
        ui.invoke_select(2, 399., 45., false);
        ui.invoke_select_far(2, 0., -90_000., 1., GAP);
        assert_eq!(shown(&ui), [1, 0, 1, 0]);
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "first page\nthird page");

        // One page at a time shows nothing to drag to.
        ui.set_single_page_mode(true);
        ui.invoke_select(0, 0., 45., false);
        ui.invoke_select_far(0, 399., 5_000., 1., GAP);
        assert_eq!(shown(&ui), [1, 0, 0, 0]);
    });
}

#[test]
fn select_all_takes_the_page_and_then_the_document() {
    on_ui_thread(|| {
        let lines = ["one", "two", "three", "four", "five", "six", "seven"];
        let (ui, copied) = window(&lines);
        ui.invoke_select_all(1);
        assert_eq!(shown(&ui), [0, 1, 0, 0, 0, 0, 0]);
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "two");
        ui.invoke_select_all(1);
        assert_eq!(shown(&ui), [1; 7]);
        // So many pages are read beside the window.
        ui.invoke_copy();
        wait_until("the copied text", || copied.borrow().contains("seven"));
        assert_eq!(*copied.borrow(), lines.join("\n"));

        // A later copy counts, also while the earlier one is still being read.
        ui.invoke_copy();
        ui.invoke_select_all(2);
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "three");
        for _ in 0..20 {
            settle(ui.window());
        }
        assert_eq!(*copied.borrow(), "three");
    });
}

#[test]
fn letters_that_a_cropped_page_hides_are_left_out() {
    on_ui_thread(|| {
        let more = "BT /F1 8 Tf 40 290 Td (HIDDEN) Tj ET";
        let lines = ["one", "two", "three"];
        let (ui, copied) = window_of(cropped(&lines, "/CropBox [0 0 400 280]", more));
        ui.invoke_select(0, 0., 0., false);
        ui.invoke_select_far(0, 399., 2. * (280. + GAP) + 279., 1., GAP);
        assert_eq!(shown(&ui), [1, 1, 1]);
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "one\ntwo\nthree");
        ui.invoke_select_all(1);
        assert_eq!(shown(&ui), [0, 1, 0]);
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "two");
        // A highlight marks and quotes only what is seen.
        let marks = ui.global::<Markup>();
        marks.invoke_press(1);
        let card = marks.get_cards().row_data(0).unwrap();
        assert_eq!(card.excerpt, "two");

        // The same on pages that are turned, whichever edge they end up at.
        for turn in [90, 180, 270] {
            let extra = format!("/CropBox [0 0 400 280] /Rotate {turn}");
            let (ui, copied) = window_of(cropped(&lines, &extra, more));
            ui.invoke_select_document();
            ui.invoke_copy();
            assert_eq!(*copied.borrow(), "one\ntwo\nthree", "{turn}");
        }
    });
}

#[test]
fn what_a_cropped_page_hides_is_not_read_aloud() {
    on_ui_thread(|| {
        // On the line that is seen, but beside the page. The unknown letters are there too.
        let more = "BT /F1 20 Tf 250 250 Td (HIDDEN) Tj 0 -40 Td <010203> Tj ET";
        let (ui, _) = window_of(cropped(&["one"], "/CropBox [0 0 200 300]", more));
        let read = ui.global::<ReadAloud>();
        read.invoke_name(0, false, false, 0);
        wait_until("lines", || read.invoke_lines(0, false, 0).row_count() > 0);
        let lines = read.invoke_lines(0, false, 0);
        assert_eq!(lines.row_count(), 1);
        let line = lines.row_data(0).unwrap();
        assert_eq!(line.text, "one");
        assert!(line.x + line.w < 200.);
        assert_eq!(read.invoke_name(0, false, false, 0), "Page 1");
    });
}

#[test]
fn a_link_over_the_edge_of_a_cropped_page_is_named_after_what_is_seen() {
    on_ui_thread(|| {
        let extra = "/CropBox [0 0 200 300] /Annots [<< /Type /Annot /Subtype /Link \
                     /Rect [30 240 390 280] /A << /S /URI /URI (https://example.com/) >> >>]";
        let more = "BT /F1 20 Tf 250 250 Td (HIDDEN) Tj ET";
        let (ui, _) = window_of(cropped(&["one"], extra, more));
        let read = ui.global::<ReadAloud>();
        let name = || read.invoke_link_name(0, 0, false, 0);
        wait_until("words of the link", || name() != "Link: example.com");
        assert_eq!(name(), "Link: one, example.com");
    });
}

#[test]
fn a_short_copy_clears_the_message_of_a_long_one() {
    on_ui_thread(|| {
        let (ui, copied) = window(&["one", "two", "three", "four", "five", "six"]);
        ui.invoke_select_document();
        ui.invoke_copy();
        assert!(ui.get_status().contains("Copying"));
        ui.invoke_select_all(2);
        ui.set_status("Copying the text…".into());
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "three");
        assert!(!ui.get_status().contains("Copying"), "{}", ui.get_status());
    });
}

#[test]
fn a_copy_says_when_some_letters_are_not_known() {
    on_ui_thread(|| {
        let more = "BT /F1 8 Tf 40 200 Td <010203> Tj ET";
        let (ui, copied) = window_of(cropped(&["one", "two"], "", more));
        ui.invoke_select_all(0);
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "one");
        assert_eq!(ui.get_status(), "Some text on this page could not be read.");
        ui.invoke_select_document();
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "one\ntwo");
        assert_eq!(
            ui.get_status(),
            "Copied the text of 2 pages. Some of their text could not be read."
        );
        // Nothing to say about a page that was read whole.
        let (ui, _) = window(&["one"]);
        ui.set_status("Some text on this page could not be read.".into());
        ui.invoke_select_all(0);
        ui.invoke_copy();
        assert_eq!(ui.get_status(), "");
    });
}

#[test]
fn select_all_on_a_page_without_text_takes_the_document() {
    on_ui_thread(|| {
        let (ui, _) = window(&["", "two", "three"]);
        ui.invoke_select_all(0);
        assert_eq!(shown(&ui), [0, 1, 1]);
        ui.invoke_select_all(0);
        assert_eq!(shown(&ui), [0, 1, 1]);
    });
}

#[test]
fn a_long_copy_arrives_after_changing_to_another_file() {
    on_ui_thread(|| {
        let folder = std::env::temp_dir().join(format!("wathaeq-copy-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = |name: &str, lines: &[&str]| {
            let path = folder.join(name);
            std::fs::write(&path, pages(lines)).unwrap();
            path
        };
        let (ui, tabs, _, _) = common::tabbed(false);
        let copied = Rc::new(RefCell::new(Vec::<String>::new()));
        let log = Rc::clone(&copied);
        ui.on_copy_text(move |text| log.borrow_mut().push(text.into()));
        tabs.open(file("short.pdf", &["short"]));
        let lines = ["one", "two", "three", "four", "five", "six"];
        tabs.open(file("long.pdf", &lines));
        settle(ui.window());
        ui.invoke_select_document();
        ui.invoke_copy();
        tabs.select(0);
        wait_until("the copied text", || !copied.borrow().is_empty());
        assert_eq!(copied.borrow()[0], lines.join("\n"));

        // A newer copy counts, whichever file it is from.
        tabs.select(1);
        copied.borrow_mut().clear();
        ui.invoke_select_document();
        ui.invoke_copy();
        tabs.select(0);
        ui.invoke_select_all(0);
        ui.invoke_copy();
        for _ in 0..20 {
            settle(ui.window());
        }
        assert_eq!(*copied.borrow(), ["short"]);
        let _ = std::fs::remove_dir_all(&folder);
    });
}

/// `retina-{ar,en}-select-{dark,light}.png`: text selected from one page into the next.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(std::path::PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let path = format!("../docs/samples/agreement-{lang}.pdf");
            let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path);
            let doc = Document::open(std::fs::read(path).unwrap(), Limits::standalone()).unwrap();
            let doc = Arc::new(doc);
            let mut edit = EditSession::try_from_document(Arc::clone(&doc), Vec::new()).unwrap();
            edit.insert_from_document(1, doc, None).unwrap();
            let bytes = edit.save_bytes(SaveMode::Compact).unwrap();
            let title = if rtl { "عقد.pdf" } else { "agreement.pdf" };
            let (ui, _) = common::window(bytes, title, rtl);
            settle(ui.window());
            ui.set_zoom(0.9);
            ui.invoke_jump(0, 280.);
            ui.invoke_select(0, 380., 430., false);
            ui.invoke_select(1, 380., 170., true);
            assert!(shown(&ui)[0] > 0 && shown(&ui)[1] > 0);
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                common::picture(&ui, &dir.join(format!("retina-{lang}-select-{theme}.png")));
            }
            let _ = ui.hide();
        }
    });
}

#[test]
fn a_highlight_over_two_pages_is_one_step_to_undo() {
    on_ui_thread(|| {
        let (ui, _) = window(&["first page", "second page"]);
        ui.invoke_select(0, 0., 45., false);
        ui.invoke_select_far(0, 399., 300. + GAP + 45., 1., GAP);
        let marks = ui.global::<Markup>();
        marks.invoke_press(1);
        assert_eq!(marks.get_cards().row_count(), 2);
        assert_eq!(shown(&ui), [0, 0]);
        ui.invoke_organize_undo();
        assert_eq!(marks.get_cards().row_count(), 0);
        ui.invoke_organize_redo();
        assert_eq!(marks.get_cards().row_count(), 2);
    });
}
