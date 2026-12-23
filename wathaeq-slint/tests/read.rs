// SPDX-License-Identifier: MPL-2.0
//! What a screen reader finds on the pages, through the real window.
mod common;

use common::{on_ui_thread, settle, wait_until};
use i_slint_core::{
    accessibility::{accessible_descendents, AccessibleStringProperty},
    items::{AccessibleRole, ItemRc},
    window::WindowInner,
};
use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str, TextStr};
use slint::{ComponentHandle, Model};
use wathaeq_slint::{ReadAloud, ViewerWindow};

/// Pages of lines from top to bottom. Text that is not English is written as `/ActualText`.
fn pdf(pages: &[&[&str]]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let (catalog, tree, font) = (Ref::new(1), Ref::new(2), Ref::new(3));
    let page = |i: usize| Ref::new(4 + 2 * i as i32);
    pdf.catalog(catalog).pages(tree);
    pdf.pages(tree)
        .kids((0..pages.len()).map(page))
        .count(pages.len() as i32);
    pdf.type1_font(font).base_font(Name(b"Helvetica"));
    for (i, lines) in pages.iter().enumerate() {
        let content = Ref::new(5 + 2 * i as i32);
        let mut p = pdf.page(page(i));
        p.media_box(Rect::new(0.0, 0.0, 400.0, 500.0));
        p.parent(tree);
        p.contents(content);
        p.resources().fonts().pair(Name(b"F1"), font);
        p.finish();
        let mut c = Content::new();
        for (n, line) in lines.iter().enumerate() {
            c.begin_text();
            c.set_font(Name(b"F1"), 14.0);
            c.next_line(30.0, 450.0 - 30.0 * n as f32);
            if line.is_ascii() {
                c.show(Str(line.as_bytes()));
            } else {
                let mut mark = c.begin_marked_content_with_properties(Name(b"Span"));
                mark.properties().pair(Name(b"ActualText"), TextStr(line));
                mark.finish();
                c.show(Str(b"arabic"));
                c.end_marked_content();
            }
            c.end_text();
        }
        pdf.stream(content, &c.finish());
    }
    pdf.finish()
}

/// Every text and picture in the order a screen reader goes through them.
fn heard(ui: &ViewerWindow) -> Vec<(bool, String, f32)> {
    fn walk(item: &ItemRc, out: &mut Vec<(bool, String, f32)>) {
        for child in accessible_descendents(item) {
            let role = child.accessible_role();
            if matches!(role, AccessibleRole::Text | AccessibleRole::Image) && child.is_visible() {
                let name = child
                    .accessible_string_property(AccessibleStringProperty::Label)
                    .unwrap_or_default();
                let y = child.map_to_native_window(child.geometry().origin).y;
                out.push((role == AccessibleRole::Text, name.to_string(), y));
            }
            walk(&child, out);
        }
    }
    let mut out = Vec::new();
    let window = WindowInner::from_pub(ui.window());
    // Slint does this as well before it tells a screen reader what is in the window.
    window.ensure_tree_instantiated();
    let root = ItemRc::new_root(window.component());
    walk(&root, &mut out);
    out
}

/// From the first page's name on, once `last` can be read.
fn pages(ui: &ViewerWindow, first: &str, last: &str) -> Vec<(bool, String, f32)> {
    let mut all = Vec::new();
    wait_until(last, || {
        all = heard(ui);
        all.iter().any(|(_, name, _)| name == last)
    });
    let at = all.iter().position(|(_, name, _)| name == first).unwrap();
    all.split_off(at)
}

fn names(all: &[(bool, String, f32)]) -> Vec<&str> {
    all.iter().map(|(_, name, _)| name.as_str()).collect()
}

#[test]
fn a_screen_reader_gets_the_lines_of_a_page_in_reading_order() {
    on_ui_thread(|| {
        let text: &[&str] = &["Annual report", "المجموع النهائي", "Signed in Riyadh"];
        for (rtl, page) in [(false, "Page 1"), (true, "صفحة 1")] {
            let (ui, _) = common::window(pdf(&[text]), "Report.pdf", rtl);
            settle(ui.window());
            let all = pages(&ui, page, text[2]);
            assert_eq!(names(&all[..4]), [page, text[0], text[1], text[2]]);
            assert!(!all[0].0 && all[1..4].iter().all(|line| line.0));
            // Each line is where it is on the page.
            assert!(all[0].2 < all[1].2 && all[1].2 < all[2].2 && all[2].2 < all[3].2);
        }
    });
}

#[test]
fn a_page_without_text_says_so() {
    on_ui_thread(|| {
        for (rtl, says) in [(false, "Page 1, no text"), (true, "صفحة 1، لا نص فيها")] {
            let (ui, _) = common::window(pdf(&[&[]]), "Scan.pdf", rtl);
            settle(ui.window());
            pages(&ui, says, says);
        }
    });
}

#[test]
fn only_the_pages_in_view_are_read_and_only_for_a_screen_reader() {
    on_ui_thread(|| {
        let lines: Vec<[String; 2]> = (1..=300)
            .map(|n| [format!("Heading {n}"), format!("Body {n}")])
            .collect();
        let lines: Vec<[&str; 2]> = lines.iter().map(|l| [&*l[0], &*l[1]]).collect();
        let all: Vec<&[&str]> = lines.iter().map(|l| &l[..]).collect();
        let (ui, _) = common::window(pdf(&all), "Long.pdf", false);

        // Selecting reads the page, but nobody has asked for its lines.
        ui.invoke_select_all(0);
        let read = |page| ui.global::<ReadAloud>().invoke_lines(page, 0).row_count();
        assert_eq!(read(0), 0);

        settle(ui.window());
        pages(&ui, "Page 1", "Body 1");
        assert_eq!(read(0), 2);
        assert_eq!(read(200), 0);

        ui.invoke_jump(200, 0.0);
        settle(ui.window());
        let there = pages(&ui, "Page 201", "Body 201");
        assert_eq!(names(&there[..3]), ["Page 201", "Heading 201", "Body 201"]);
        let headings = heard(&ui)
            .iter()
            .filter(|(_, name, _)| name.starts_with("Heading "))
            .count();
        assert!(headings < 10, "{headings} pages were read");
        assert_eq!(read(100), 0);
    });
}

#[test]
fn lines_scrolled_out_of_view_can_be_read_too() {
    on_ui_thread(|| {
        let lines: Vec<String> = (1..=14).map(|n| format!("Line {n} of the page")).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let (ui, _) = common::window(pdf(&[&lines]), "Large.pdf", false);
        ui.set_zoom(4.);
        settle(ui.window());
        // At the start of the page, and then further down.
        for down in [0., 250.] {
            ui.invoke_jump(0, down);
            settle(ui.window());
            let all = pages(&ui, "Page 1", lines[13]);
            assert_eq!(names(&all[1..15]), lines);
            assert!(all[1].2 < all[14].2);
            assert!(all[14].2 < 900., "{all:?}");
        }
    });
}

#[test]
fn turning_the_page_keeps_its_text() {
    on_ui_thread(|| {
        let (ui, _) = common::window(pdf(&[&["First", "Second"]]), "Turn.pdf", false);
        // The whole page fits, so every line is at its own place.
        ui.set_zoom(-1.);
        settle(ui.window());
        let before = pages(&ui, "Page 1", "Second");
        ui.set_rotation(180);
        ui.invoke_rotate_changed(180);
        settle(ui.window());
        let after = pages(&ui, "Page 1", "Second");
        assert_eq!(names(&after[..3]), ["Page 1", "First", "Second"]);
        assert!(before[1].2 < before[2].2 && after[1].2 > after[2].2);
    });
}
