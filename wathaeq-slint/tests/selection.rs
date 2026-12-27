// SPDX-License-Identifier: MPL-2.0
//! Text selected over several pages: dragging on, the whole document, copying and marking it.
mod common;

use common::{
    cropped, hold, let_go, line_at, move_to, on_ui_thread, pages, settle, wait_until, wheel,
};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle, LogicalPosition, Model,
};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use wathaeq_core::{Document, EditSession, Limits, SaveMode};
use wathaeq_slint::{Markup, PageLayout, ReadAloud, ViewerWindow};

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
        assert!(ui.get_status().contains('2'), "{}", ui.get_status());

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
        wait_until("all seven pages", || shown(&ui) == [1; 7]);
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
        wait_until("the two pages with text", || shown(&ui) == [0, 1, 1]);
        ui.invoke_select_all(0);
        wait_until("the two pages with text", || shown(&ui) == [0, 1, 1]);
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
        wait_until("both highlights", || marks.get_cards().row_count() == 2);
        assert_eq!(shown(&ui), [0, 0]);
        ui.invoke_organize_undo();
        assert_eq!(marks.get_cards().row_count(), 0);
        ui.invoke_organize_redo();
        assert_eq!(marks.get_cards().row_count(), 2);
    });
}

const LINES: [&str; 12] = [
    "line a", "line b", "line c", "line d", "line e", "line f", "line g", "line h", "line i",
    "line j", "line k", "line l",
];

/// Twelve pages at their own size, about two and a half of them in view.
fn twelve() -> (ViewerWindow, Rc<RefCell<String>>) {
    let (ui, copied) = window(&LINES);
    ui.set_zoom(1.);
    settle(ui.window());
    (ui, copied)
}

#[test]
fn the_wheel_scrolls_while_text_is_dragged_over() {
    on_ui_thread(|| {
        let (ui, copied) = twelve();
        let (x, y) = line_at(&ui, LINES[0]);
        let start = (x - 60., y);
        hold(&ui, start);
        move_to(&ui, (x + 100., y + 10.));
        assert_eq!(shown(&ui)[..2], [1, 0]);

        // The page it began on is long gone from the list, and the drag goes on.
        wheel(&ui, (x + 100., y + 10.), -200., 10);
        assert!(
            (ui.get_scroll_y() + 2000.).abs() < 1.,
            "{}",
            ui.get_scroll_y()
        );
        assert_eq!(shown(&ui), [1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0]);
        // It follows the mouse there too, and back up.
        move_to(&ui, (x + 100., y + 328.));
        assert_eq!(shown(&ui), [1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0]);
        move_to(&ui, (x + 100., y + 10.));
        wheel(&ui, (x + 100., y + 10.), 200., 8);
        assert_eq!(shown(&ui), [1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let_go(&ui, (x + 100., y + 10.));

        // Now it is over: the mouse and the wheel change nothing that is selected.
        move_to(&ui, (x + 100., y + 400.));
        let before = ui.get_scroll_y();
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(x, y),
            delta_x: 0.,
            delta_y: -300.,
        });
        wait_until("the pages to scroll", || {
            settle(ui.window());
            ui.get_scroll_y() < before - 200.
        });
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "line a\nline b");

        // It ends at the last page and at the first.
        let at = (x + 100., y + 100.);
        hold(&ui, at);
        wheel(&ui, at, -700., 12);
        let end = ui.get_scroll_y();
        assert!(end < -2800. && end > -3816., "{end}");
        wheel(&ui, at, -700., 2);
        assert!((ui.get_scroll_y() - end).abs() < 1.);
        wheel(&ui, at, 700., 12);
        assert!(ui.get_scroll_y().abs() < 0.5);
        let_go(&ui, at);
        // Pages can be pressed again.
        hold(&ui, start);
        move_to(&ui, (x + 100., y));
        let_go(&ui, (x + 100., y));
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "line a");
    });
}

#[test]
fn a_drag_beyond_the_edge_scrolls_until_it_comes_back_or_ends() {
    on_ui_thread(|| {
        let (ui, _) = twelve();
        let (x, y) = line_at(&ui, LINES[0]);
        let still = |what: &str| {
            settle(ui.window());
            let before = ui.get_scroll_y();
            let start = std::time::Instant::now();
            while start.elapsed() < std::time::Duration::from_millis(150) {
                settle(ui.window());
            }
            assert_eq!(ui.get_scroll_y(), before, "{what}");
        };
        // Holding still at the edge is no drag.
        hold(&ui, (x - 60., y));
        still("a press");
        move_to(&ui, (x, 1100.));
        wait_until("page six", || {
            settle(ui.window());
            shown(&ui)[5] == 1
        });
        assert_eq!(shown(&ui)[..6], [1; 6]);
        move_to(&ui, (x, y + 100.));
        still("back on the pages");
        assert!(ui.get_scroll_y() < -300.);

        move_to(&ui, (x, -300.));
        wait_until("the first page", || {
            settle(ui.window());
            ui.get_scroll_y().abs() < 0.5
        });
        assert_eq!(shown(&ui)[1..], [0; 11]);

        move_to(&ui, (x, 1100.));
        wait_until("scrolling", || {
            settle(ui.window());
            ui.get_scroll_y() < -100.
        });
        let_go(&ui, (x, 1100.));
        still("let go");
    });
}

#[test]
fn a_drag_with_a_highlight_tool_scrolls_and_an_area_stays_on_its_page() {
    on_ui_thread(|| {
        let (ui, _) = twelve();
        let marks = ui.global::<Markup>();
        marks.invoke_press(1);
        assert_eq!(marks.get_tool(), 1);
        let (x, y) = line_at(&ui, LINES[0]);
        let at = (x + 100., y + 10.);
        hold(&ui, (x - 10., y));
        move_to(&ui, at);
        wheel(&ui, at, -200., 5);
        let_go(&ui, at);
        wait_until("four highlights", || marks.get_cards().row_count() == 4);
        let cards = marks.get_cards();
        assert_eq!(cards.row_count(), 4);
        assert_eq!(cards.row_data(3).unwrap().page, 3);

        // On an empty part of the page.
        ui.set_zoom(4.);
        settle(ui.window());
        ui.invoke_jump(0, 0.);
        let (x, y) = line_at(&ui, LINES[0]);
        assert_eq!(marks.get_tool(), 1);
        let from = (x, y + 200.);
        hold(&ui, from);
        move_to(&ui, (x + 80., y + 220.));
        wheel(&ui, (x + 80., y + 220.), -300., 8);
        let down = -ui.get_scroll_y();
        assert!(down > 100. && down < 1218. - 500., "{down}");
        let_go(&ui, (x + 80., y + 220.));
        let cards = marks.get_cards();
        assert_eq!(cards.row_count(), 5);
        let on_first = (0..5).filter(|i| cards.row_data(*i).unwrap().page == 0);
        assert_eq!(on_first.count(), 2);
    });
}

#[test]
fn one_page_at_a_time_scrolls_only_the_page_that_is_shown() {
    on_ui_thread(|| {
        let (ui, _) = twelve();
        ui.set_single_page_mode(true);
        ui.set_zoom(4.);
        let (x, y) = line_at(&ui, LINES[0]);
        hold(&ui, (x - 250., y));
        move_to(&ui, (x + 100., y + 50.));
        wheel(&ui, (x + 100., y + 50.), -400., 12);
        let down = -ui.get_scroll_y();
        assert!(down > 100. && down < 1218. - 500., "{down}");
        move_to(&ui, (x + 100., 1100.));
        for _ in 0..20 {
            settle(ui.window());
        }
        assert_eq!(ui.get_current_page(), 1);
        assert_eq!(shown(&ui)[..2], [1, 0]);
        let_go(&ui, (x + 100., 1100.));
        assert!((ui.get_scroll_y() + down).abs() < 1.);
    });
}

/// A click with Shift asks the page that is really there, so both ways must select the same.
#[test]
fn a_scrolled_drag_ends_where_a_click_with_shift_would() {
    on_ui_thread(|| {
        // Every third page is three times as tall.
        let mut bytes = String::from_utf8(pages(&LINES)).unwrap();
        let mut from = 0;
        for i in 0..LINES.len() {
            let at = from + bytes[from..].find("400 300]").unwrap();
            if i % 3 == 1 {
                bytes.replace_range(at..at + 8, "400 900]");
            }
            from = at + 8;
        }
        for (two, rtl, turn, zoom) in [
            (false, false, 0, 1.),
            (false, true, 0, 1.75),
            (true, false, 0, 1.),
            (true, true, 0, 0.8),
            (true, true, 90, 1.),
            (false, false, 270, 1.25),
        ] {
            let what = format!("two {two}, rtl {rtl}, turned {turn}, zoom {zoom}");
            let (ui, _) = common::window(bytes.clone().into_bytes(), "Pages.pdf", rtl);
            let copied = Rc::new(RefCell::new(String::new()));
            let log = Rc::clone(&copied);
            ui.on_copy_text(move |text| *log.borrow_mut() = text.into());
            let layout = ui.global::<PageLayout>();
            layout.set_two(two);
            layout.set_from_right(rtl);
            layout.invoke_changed_layout();
            ui.set_rotation(turn);
            ui.invoke_rotate_changed(turn);
            ui.set_zoom(zoom);
            let start = line_at(&ui, LINES[0]);
            hold(&ui, start);
            for step in 1..=6 {
                wheel(&ui, start, -170., 3);
                move_to(&ui, (start.0 + 5. * step as f32, start.1 + 60.));
            }
            let end = (start.0 + 30., start.1 + 60.);
            let_go(&ui, end);
            settle(ui.window());
            ui.invoke_copy();
            wait_until("the copied text", || !copied.borrow().is_empty());
            let dragged = copied.take();
            assert!(dragged.contains("line c"), "{what}: {dragged}");

            let text: slint::SharedString = Key::Shift.into();
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            hold(&ui, end);
            let_go(&ui, end);
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            ui.invoke_copy();
            wait_until("the copied text", || !copied.borrow().is_empty());
            assert_eq!(copied.take(), dragged, "{what}");
            let _ = ui.hide();
        }
    });
}

#[test]
fn page_down_during_a_drag_selects_on_to_the_pointer() {
    on_ui_thread(|| {
        let (ui, _) = twelve();
        let (x, y) = line_at(&ui, LINES[0]);
        let at = (x + 100., y + 10.);
        hold(&ui, (x - 60., y));
        move_to(&ui, at);
        for page in 1..=6 {
            common::key(ui.window(), Key::PageDown);
            assert_eq!(shown(&ui)[page - 1..page + 2], [1, 1, 0], "page {page}");
            settle(ui.window());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        settle(ui.window());
        assert_eq!(shown(&ui)[5..8], [1, 1, 0]);
        let_go(&ui, at);
    });
}

/// Far out the pages move 2.5 pixels in a millisecond, and never for more than 50 of them.
#[test]
fn the_edge_scrolls_by_the_time_that_went_by() {
    on_ui_thread(|| {
        let (ui, _) = twelve();
        let (x, y) = line_at(&ui, LINES[0]);
        let sleep = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));
        hold(&ui, (x - 60., y));
        move_to(&ui, (x, 5000.));
        wait_until("scrolling", || ui.get_scroll_y() < -1.);
        // One step comes after each wait. A second one could begin while it is drawn.
        for (wait, least) in [(30, 74.), (300, 124.), (30, 74.), (300, 124.)] {
            let before = ui.get_scroll_y();
            sleep(wait);
            common::pump();
            let step = before - ui.get_scroll_y();
            assert!((least..=170.).contains(&step), "{step} after {wait} ms");
        }
        let_go(&ui, (x, 5000.));
    });
}

#[test]
fn only_pages_with_copied_letters_count() {
    on_ui_thread(|| {
        let (ui, copied) = window(&["", "one", ""]);
        ui.invoke_select_document();
        ui.invoke_copy();
        assert_eq!(*copied.borrow(), "one");
        assert_eq!(ui.get_status(), "Copied the text of 1 page.");
    });
}

#[test]
fn a_hundred_pages_are_prepared_after_returning_to_the_window() {
    on_ui_thread(|| {
        // The rendering sample uses Identity-H glyph IDs without a ToUnicode map.
        // Give every page selectable Helvetica text, including the first page.
        let lines = "(Each line of this page contributes to the selected text.) Tj T* ".repeat(20);
        let body = format!("BT /F1 10 Tf 30 225 Td 11 TL {lines} ET");
        let (ui, _) = window_of(cropped(&["Selected words"; 100], "", &body));
        assert_eq!(ui.get_pages(), 100);
        ui.invoke_select_document();
        let marks = ui.global::<Markup>();
        let start = std::time::Instant::now();
        marks.invoke_press(1);
        eprintln!(
            "SELECTION_CHANGE pages=100 dispatch_us={}",
            start.elapsed().as_micros()
        );
        assert_eq!(marks.get_cards().row_count(), 0);
        // A batch is published in one step. Report errors or missing pages directly.
        wait_until("the highlight batch", || {
            marks.get_cards().row_count() != 0 || !ui.get_error_text().is_empty()
        });
        assert_eq!(ui.get_error_text(), "");
        let cards = marks.get_cards();
        assert_eq!(cards.row_count(), 100);
        for (page, card) in cards.iter().enumerate() {
            assert_eq!(card.page, page as i32);
            assert!(card.excerpt.contains("Each line"), "page {page}");
        }
        ui.invoke_organize_undo();
        assert_eq!(marks.get_cards().row_count(), 0);
    });
}

#[test]
fn select_all_loads_a_distant_page_progressively() {
    on_ui_thread(|| {
        let (ui, _) = window(&["selected words"; 100]);
        ui.invoke_select_document();
        assert_eq!(ui.invoke_highlights(90, 0).row_count(), 0);
        wait_until("visible selection", || {
            ui.invoke_highlights(90, 0).row_count() == 1
        });
    });
}
