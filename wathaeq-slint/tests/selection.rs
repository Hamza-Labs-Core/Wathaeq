// SPDX-License-Identifier: MPL-2.0
//! Text selected over several pages: dragging on, the whole document, copying and marking it.
mod common;

use common::{on_ui_thread, settle, wait_until};
use slint::{ComponentHandle, Model};
use std::cell::RefCell;
use std::rc::Rc;
use wathaeq_slint::{Markup, ViewerWindow};

/// Pages of 400 by 300 points with one line each, 40 points from the top. An empty string gives
/// a page without text.
fn pages(lines: &[&str]) -> Vec<u8> {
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
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {} 0 R \
             /Resources << /Font << /F1 3 0 R >> >> >>",
            5 + 2 * i
        ));
        let data = if line.is_empty() {
            String::new()
        } else {
            format!("BT /F1 20 Tf 40 250 Td ({line}) Tj ET")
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
    let (ui, _saved) = common::window(pages(lines), "Pages.pdf", false);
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
