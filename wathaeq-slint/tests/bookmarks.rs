// SPDX-License-Identifier: MPL-2.0
//! The outline beside the pages: titles are added, named, moved and deleted through the window.
mod common;

use common::{click, find, key, on_ui_thread, picture, sample_book, settle, type_text};
use slint::{platform::Key, ComponentHandle, Model};
use std::path::PathBuf;
use wathaeq_core::{Allowed, Document, EditSession, Limits, Protection, SaveMode};
use wathaeq_slint::{BookmarkStep, Bookmarks, Session, ViewerWindow};

/// The sample book adds the chapters themselves after its six pages.
const TWO_CHAPTERS: &str = "/Outlines << /First 19 0 R >>";

fn open(asks: &str, rtl: bool) -> (ViewerWindow, common::Saved) {
    let bytes = sample_book::bytes(rtl, 6, asks);
    let (ui, saved) = common::window(bytes, "Book.pdf", rtl);
    settle(ui.window());
    ui.invoke_run_command("outline".into());
    settle(ui.window());
    (ui, saved)
}

/// The titles that show, two spaces for a level, with the page they lead to.
fn shown(ui: &ViewerWindow) -> Vec<String> {
    let line = |o: wathaeq_slint::OutlineEntry| {
        format!(
            "{}{} {}",
            "  ".repeat(o.depth as usize),
            o.title,
            o.page + 1
        )
    };
    ui.get_outline().iter().map(line).collect()
}

fn press(ui: &ViewerWindow, what: Key) {
    key(ui.window(), what);
    settle(ui.window());
}

fn tool(ui: &ViewerWindow, name: &str) {
    click(ui.window(), name);
    settle(ui.window());
}

fn chosen(ui: &ViewerWindow) -> i32 {
    ui.global::<Bookmarks>().get_chosen()
}

fn naming(ui: &ViewerWindow) -> bool {
    ui.global::<Bookmarks>().get_editing() >= 0
}

#[test]
fn a_title_is_added_named_and_saved_from_the_panel() {
    on_ui_thread(|| {
        let (ui, saved) = open(TWO_CHAPTERS, false);
        assert_eq!(shown(&ui), ["Pen: and ink 2", "Composing 5"]);
        // Without a chosen title there is nothing to rename or delete.
        tool(&ui, "Delete the title");
        assert_eq!(shown(&ui).len(), 2);

        tool(&ui, "Pen: and ink");
        assert_eq!((ui.get_current_page(), chosen(&ui)), (2, 0));
        tool(&ui, "Add a title");
        assert!(naming(&ui) && ui.get_dirty());
        assert_eq!(chosen(&ui), 1);
        type_text(ui.window(), "Ink");
        press(&ui, Key::Return);
        assert!(!naming(&ui));
        assert_eq!(shown(&ui), ["Pen: and ink 2", "Ink 2", "Composing 5"]);

        // Escape leaves the name as it was, and a save takes the one being written.
        press(&ui, Key::F2);
        assert!(naming(&ui));
        type_text(ui.window(), "Wrong");
        press(&ui, Key::Escape);
        assert_eq!(shown(&ui)[1], "Ink 2");
        press(&ui, Key::F2);
        type_text(ui.window(), "Black ink");
        ui.invoke_organize_save(false, false);
        settle(ui.window());
        let doc = Document::open(saved.borrow()[0].clone(), Limits::attachment()).unwrap();
        let titles: Vec<&str> = doc.outline().iter().map(|o| o.title.as_str()).collect();
        assert_eq!(titles, ["Pen: and ink", "Black ink", "Composing"]);
        assert_eq!(doc.outline()[1].page, Some(1));
        assert!(!ui.get_dirty());

        // An empty name is no name.
        press(&ui, Key::F2);
        ui.global::<Bookmarks>().set_draft("  ".into());
        press(&ui, Key::Return);
        assert_eq!(shown(&ui)[1], "Black ink 2");

        while ui.get_can_undo() {
            ui.invoke_organize_undo();
            settle(ui.window());
        }
        assert_eq!(shown(&ui), ["Pen: and ink 2", "Composing 5"]);
        ui.hide().unwrap();
    });
}

#[test]
fn the_keyboard_walks_moves_and_deletes_titles() {
    on_ui_thread(|| {
        let (ui, _) = open(TWO_CHAPTERS, false);
        tool(&ui, "Pen: and ink");
        press(&ui, Key::DownArrow);
        assert_eq!((ui.get_current_page(), chosen(&ui)), (5, 1));
        press(&ui, Key::DownArrow);
        assert_eq!(chosen(&ui), 1);

        tool(&ui, "Put it under the title above");
        assert_eq!(shown(&ui), ["Pen: and ink 2", "  Composing 5"]);
        // The title above it is closed: walking stays there.
        press(&ui, Key::UpArrow);
        tool(&ui, "Collapse");
        assert_eq!(shown(&ui), ["Pen: and ink 2"]);
        press(&ui, Key::DownArrow);
        assert_eq!(chosen(&ui), 0);
        tool(&ui, "Expand");
        press(&ui, Key::DownArrow);
        tool(&ui, "Take it out one level");
        assert_eq!(shown(&ui), ["Pen: and ink 2", "Composing 5"]);
        tool(&ui, "Move the title up");
        assert_eq!(shown(&ui), ["Composing 5", "Pen: and ink 2"]);
        assert_eq!(chosen(&ui), 0);
        tool(&ui, "Move the title down");
        assert_eq!(chosen(&ui), 1);
        press(&ui, Key::Delete);
        assert_eq!(shown(&ui), ["Pen: and ink 2"]);
        press(&ui, Key::Delete);
        assert!(shown(&ui).is_empty());
        assert_eq!(chosen(&ui), -1);
        assert!(find(ui.window(), "This file has no titles.").is_some());
        ui.hide().unwrap();
    });
}

#[test]
fn a_new_title_far_down_comes_into_view_to_be_named() {
    on_ui_thread(|| {
        let (ui, _) = open("", true);
        let titles = ui.global::<Bookmarks>();
        for i in 0..60 {
            titles.invoke_add(i % 6, 0.0);
            titles.set_draft(format!("عنوان {i}").into());
            titles.invoke_settle(true);
        }
        titles.set_chosen(2);
        settle(ui.window());
        ui.invoke_focus_viewer();
        titles.set_chosen(-1);
        settle(ui.window());
        tool(&ui, "إضافة عنوان");
        assert!(naming(&ui));
        type_text(ui.window(), "الأخير");
        press(&ui, Key::Return);
        let all = shown(&ui);
        assert_eq!(all.len(), 61);
        assert!(all[60].starts_with("الأخير"), "{}", all[60]);
        ui.hide().unwrap();
    });
}

#[test]
fn a_locked_file_says_why_its_titles_stay() {
    on_ui_thread(|| {
        let word: String = (0..8u8).map(|i| char::from(b'a' + i)).collect();
        let plain = sample_book::bytes(false, 6, TWO_CHAPTERS);
        let mut edit = EditSession::open(plain, Limits::attachment()).unwrap();
        let allowed = Allowed {
            change: false,
            ..Allowed::default()
        };
        let lock = Protection::new(&word, &word.to_uppercase(), allowed).unwrap();
        edit.protect(Some(lock)).unwrap();
        let bytes = edit.save_bytes(SaveMode::Compact).unwrap();
        let limits = Limits::attachment();
        let session = Session::open_with(bytes, Some(&word), limits, "Book.pdf".into());
        let (ui, _) = common::window_of(session.unwrap(), false);
        ui.invoke_run_command("outline".into());
        settle(ui.window());
        tool(&ui, "Composing");
        tool(&ui, "Delete the title");
        assert_eq!(shown(&ui).len(), 2);
        assert!(!ui.get_dirty());
        assert_eq!(
            ui.get_error_text(),
            "The author of this file does not allow its titles to be changed."
        );
        ui.hide().unwrap();
    });
}

#[test]
fn the_command_is_there_only_where_the_file_can_be_saved() {
    let listed = |can_save| {
        let rows = wathaeq_slint::palette_commands("Add a title", false, can_save);
        rows.iter().any(|r| r.en == "Add a title")
    };
    assert!(listed(true) && !listed(false));
}

/// `retina-{ar,en}-outline-{dark,light}.png`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    const TITLES: [(&str, &str); 5] = [
        ("القلم والحبر", "Pen and ink"),
        ("ميزان الحروف", "The measure of letters"),
        ("خط النسخ", "The Naskh hand"),
        ("خط الثلث", "The Thuluth hand"),
        ("تركيب السطر", "Composing a line"),
    ];
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let (ui, _) = open("", rtl);
            let titles = ui.global::<Bookmarks>();
            for (page, title) in (1..).zip(TITLES) {
                titles.invoke_add(page, 0.0);
                titles.set_draft(if rtl { title.0 } else { title.1 }.into());
                titles.invoke_settle(true);
            }
            for i in [2, 3] {
                titles.set_chosen(i);
                titles.invoke_move(BookmarkStep::Inward);
            }
            settle(ui.window());
            tool(
                &ui,
                if rtl {
                    "خط الثلث"
                } else {
                    "The Thuluth hand"
                },
            );
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                paper.set_choice(if dark { 1 } else { -1 });
                picture(&ui, &dir.join(format!("retina-{lang}-outline-{theme}.png")));
            }
            ui.hide().unwrap();
        }
    });
}
