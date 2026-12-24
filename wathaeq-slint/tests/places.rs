// SPDX-License-Identifier: MPL-2.0
//! Go to a page by its number or label, and back to where the reader was.
mod common;

use common::{click, key, on_ui_thread, picture, sample_book, settle, type_text};
use i_slint_core::window::WindowInner;
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle, SharedString,
};
use std::path::PathBuf;
use wathaeq_slint::{Places, ViewerWindow};

/// Pages i and ii, then 1 to 4.
const LABELS: &str = "/PageLabels << /Nums [0 << /S /r >> 2 << /S /D >>] >>";

fn open(asks: &str, rtl: bool) -> ViewerWindow {
    let (ui, _) = common::window(sample_book::bytes(rtl, 6, asks), "Book.pdf", rtl);
    settle(ui.window());
    ui
}

fn run(ui: &ViewerWindow, command: &str) {
    ui.invoke_run_command(command.into());
    settle(ui.window());
}

fn press(ui: &ViewerWindow, with: Key, text: impl Into<SharedString>) {
    let with = SharedString::from(with);
    let window = ui.window();
    window.dispatch_event(WindowEvent::KeyPressed { text: with.clone() });
    key(window, text);
    window.dispatch_event(WindowEvent::KeyReleased { text: with });
    settle(window);
}

/// What has the keyboard, for the message of a test that fails.
fn keyboard(ui: &ViewerWindow) -> String {
    let window = WindowInner::from_pub(ui.window());
    let holder = window.focus_item.borrow().upgrade();
    format!(
        "with {:?}, a text field has it: {}, window active: {}, popups: {}, page typed: {}",
        holder.map(|item| item.accessible_role()),
        window.text_input_focused(),
        window.active(),
        window.active_popups().len(),
        ui.global::<Places>().get_typing(),
    )
}

/// Type a page into the toolbar. True when the pages went there.
fn go(ui: &ViewerWindow, text: &str) -> bool {
    type_text(ui.window(), text);
    key(ui.window(), Key::Return);
    settle(ui.window());
    !ui.global::<Places>().get_typing()
}

#[test]
fn a_page_is_found_by_its_label_and_by_its_number() {
    on_ui_thread(|| {
        let ui = open(LABELS, false);
        let label = |page| ui.global::<Places>().invoke_label(page, 0).to_string();
        assert_eq!((label(1), label(2)), ("ii".into(), "1".into()));
        for (text, page) in [("ii", 2), ("3", 5), ("٤", 6), ("6", 6), ("i", 1)] {
            press(&ui, Key::Control, "g");
            assert!(ui.global::<Places>().get_typing());
            assert!(go(&ui, text), "{text}");
            assert_eq!(ui.get_current_page(), page, "{text}");
        }
        // The keyboard is back at the pages.
        key(ui.window(), Key::End);
        settle(ui.window());
        assert_eq!(ui.get_current_page(), 6);
        ui.hide().unwrap();
    });
}

#[test]
fn a_page_that_is_not_there_can_be_corrected() {
    on_ui_thread(|| {
        let ui = open("", false);
        assert_eq!(ui.global::<Places>().invoke_label(3, 0), "");
        click(ui.window(), "Go to page");
        settle(ui.window());
        for text in ["9", "0", "last"] {
            assert!(!go(&ui, text), "{text}");
            assert_eq!(ui.get_current_page(), 1);
        }
        // The wrong text is selected, so the next one takes its place.
        assert!(go(&ui, "4"));
        assert_eq!(ui.get_current_page(), 4);
        run(&ui, "go-to-page");
        type_text(ui.window(), "2");
        key(ui.window(), Key::Escape);
        settle(ui.window());
        assert!(!ui.global::<Places>().get_typing());
        assert_eq!(ui.get_current_page(), 4);
        ui.hide().unwrap();
    });
}

#[test]
fn the_pages_have_the_keyboard_when_the_field_closes_by_itself() {
    on_ui_thread(|| {
        let ui = open("", false);
        run(&ui, "go-to-page");
        type_text(ui.window(), "3");
        for active in [false, true] {
            ui.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(active));
            settle(ui.window());
        }
        let state = keyboard(&ui);
        assert!(!ui.global::<Places>().get_typing(), "{state}");
        key(ui.window(), Key::End);
        settle(ui.window());
        assert_eq!(ui.get_current_page(), 6, "{state}");
        // Something else took the keyboard, and keeps it.
        run(&ui, "go-to-page");
        run(&ui, "find");
        let state = keyboard(&ui);
        assert!(!ui.global::<Places>().get_typing(), "{state}");
        // Home and End say nothing here: on macOS they go through the pages from a field too.
        assert!(
            WindowInner::from_pub(ui.window()).text_input_focused(),
            "{state}"
        );
        // The pages would go to the one before.
        key(ui.window(), Key::PageUp);
        settle(ui.window());
        assert_eq!(ui.get_current_page(), 6, "{state}");
        ui.hide().unwrap();
    });
}

#[test]
fn return_without_a_change_stays_on_the_page() {
    // Pages 1, 2, 1, 2, then two whose labels say nothing.
    let labels = "/PageLabels << /Nums [0 << /S /D >> 2 << /S /D >> 4 << >>] >>";
    on_ui_thread(move || {
        let ui = open(labels, false);
        let mut at = 1;
        // The next page with the same label, and round to the first one.
        for (text, page) in [("2", 2), ("1", 3), ("2", 4), ("1", 1), ("6", 6)] {
            press(&ui, Key::Control, "g");
            key(ui.window(), Key::Return);
            settle(ui.window());
            assert!(!ui.global::<Places>().get_typing());
            assert_eq!(ui.get_current_page(), at);
            press(&ui, Key::Control, "g");
            assert!(go(&ui, text), "{text}");
            assert_eq!(ui.get_current_page(), page, "{text}");
            at = page;
        }
        press(&ui, Key::Control, "g");
        key(ui.window(), Key::Return);
        settle(ui.window());
        assert_eq!(ui.get_current_page(), 6);
        ui.hide().unwrap();
    });
}

#[test]
fn a_long_label_does_not_push_the_other_buttons_away() {
    let label = "long ".repeat(24);
    let labels = format!("/PageLabels << /Nums [0 << /P ({label}) >>] >>");
    on_ui_thread(move || {
        let ui = open(&labels, false);
        let at = |name| common::find(ui.window(), name).expect(name).0;
        for _ in 0..2 {
            let wide = at("Next page") - at("Previous page");
            assert!((100.0..280.0).contains(&wide), "{wide}");
            run(&ui, "go-to-page");
        }
        ui.hide().unwrap();
    });
}

#[test]
fn back_follows_a_page_that_was_moved() {
    on_ui_thread(|| {
        let ui = open("", false);
        ui.invoke_travel(4, 0.0, false);
        settle(ui.window());
        // The first page is the third one now.
        ui.invoke_organize_drag_move(0, 2);
        settle(ui.window());
        run(&ui, "go-back");
        assert_eq!(ui.get_current_page(), 3);
        ui.hide().unwrap();
    });
}

#[test]
fn back_returns_to_the_same_place_on_the_page() {
    on_ui_thread(|| {
        let ui = open("", false);
        ui.invoke_travel(1, 400.0, false);
        settle(ui.window());
        let place = (ui.get_current_page(), ui.get_scroll_y());
        ui.invoke_travel(4, 0.0, false);
        settle(ui.window());
        let next = (ui.get_current_page(), ui.get_scroll_y());
        assert_ne!(place, next);
        let near = |to: (i32, f32)| {
            let y = ui.get_scroll_y();
            assert_eq!(ui.get_current_page(), to.0);
            assert!((y - to.1).abs() < 1.5, "{y} {}", to.1);
        };
        press(&ui, Key::Alt, Key::LeftArrow);
        near(place);
        press(&ui, Key::Alt, Key::RightArrow);
        near(next);
        // There is nothing after it.
        press(&ui, Key::Alt, Key::RightArrow);
        near(next);
        run(&ui, "go-back");
        near(place);
        run(&ui, "go-forward");
        near(next);
        ui.hide().unwrap();
    });
}

#[test]
fn each_open_file_has_its_own_way_back() {
    let folder = std::env::temp_dir().join(format!("wathaeq-places-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let files = ["one.pdf", "two.pdf"].map(|name| folder.join(name));
    for file in &files {
        std::fs::write(file, sample_book::bytes(false, 6, "")).unwrap();
    }
    on_ui_thread(move || {
        let (ui, tabs, _, _) = common::tabbed(false);
        for file in files {
            tabs.open(file);
            settle(ui.window());
        }
        run(&ui, "last-page");
        // The field closes with the file, and the pages of the other one have the keyboard.
        run(&ui, "go-to-page");
        run(&ui, "previous-tab");
        assert!(!ui.global::<Places>().get_typing());
        // The other file has not moved.
        run(&ui, "go-back");
        assert_eq!(ui.get_current_page(), 1);
        key(ui.window(), Key::End);
        settle(ui.window());
        assert_eq!(ui.get_current_page(), 6);
        run(&ui, "go-back");
        assert_eq!(ui.get_current_page(), 1);
        run(&ui, "next-tab");
        assert_eq!(ui.get_current_page(), 6);
        run(&ui, "go-back");
        assert_eq!(ui.get_current_page(), 1);
        ui.hide().unwrap();
    });
    let _ = std::fs::remove_dir_all(folder);
}

/// `retina-{ar,en}-go-to-page{,-typing}-{dark,light}.png`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let ui = open(LABELS, rtl);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            ui.invoke_travel(1, 0.0, false);
            settle(ui.window());
            for part in ["", "-typing"] {
                if !part.is_empty() {
                    run(&ui, "go-to-page");
                }
                for (theme, dark) in [("dark", true), ("light", false)] {
                    ui.set_dark(dark);
                    paper.set_choice(if dark { 1 } else { -1 });
                    let name = format!("retina-{lang}-go-to-page{part}-{theme}.png");
                    picture(&ui, &dir.join(name));
                }
            }
            ui.hide().unwrap();
        }
    });
}
