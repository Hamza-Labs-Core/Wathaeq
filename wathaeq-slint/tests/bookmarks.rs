// SPDX-License-Identifier: MPL-2.0
//! The outline beside the pages: titles are added, named, moved and deleted through the window.
mod common;

use common::{click, find, key, on_ui_thread, picture, sample_book, settle, type_text};
use slint::{platform::Key, ComponentHandle, Model};
use std::path::PathBuf;
use wathaeq_core::{Allowed, Document, EditSession, Limits, Protection, SaveMode};
use wathaeq_slint::{BookmarkStep, Bookmarks, Markup, Session, ViewerWindow};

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

fn saved_titles(saved: &common::Saved) -> Vec<String> {
    let bytes = saved.borrow().last().unwrap().clone();
    let doc = Document::open(bytes, Limits::attachment()).unwrap();
    doc.outline().iter().map(|o| o.title.clone()).collect()
}

/// A name is remembered by where its title is, and deleting a page moves the titles.
#[test]
fn a_name_being_written_never_goes_to_another_title() {
    on_ui_thread(|| {
        let (ui, saved) = open(TWO_CHAPTERS, false);
        tool(&ui, "Pen: and ink");
        let titles = ui.global::<Bookmarks>();
        titles.invoke_add(3, 0.0);
        titles.set_draft("Ink".into());
        ui.invoke_run_command("organize".into());
        ui.invoke_organize_delete_page(1);
        ui.invoke_organize_save(false, false);
        settle(ui.window());
        assert_eq!(saved_titles(&saved), ["Ink", "Composing"]);

        // The same without the command, and when the page goes at once.
        ui.invoke_organize_undo();
        ui.set_organize_mode(false);
        settle(ui.window());
        titles.set_chosen(1);
        titles.invoke_edit();
        titles.set_draft("Black ink".into());
        ui.invoke_organize_delete_page(1);
        assert!(!naming(&ui));
        ui.invoke_organize_save(false, false);
        settle(ui.window());
        assert_eq!(saved_titles(&saved), ["Black ink", "Composing"]);
        ui.hide().unwrap();
    });
}

#[test]
fn a_name_that_stays_the_same_changes_nothing() {
    on_ui_thread(|| {
        // More spaces than a new name could have.
        let bytes = sample_book::bytes(false, 6, TWO_CHAPTERS);
        let bytes = replace(bytes, "(Composing)", "(A   title)");
        let (ui, _) = common::window(bytes, "Book.pdf", false);
        settle(ui.window());
        ui.invoke_run_command("outline".into());
        settle(ui.window());
        for title in ["Pen: and ink", "A   title"] {
            tool(&ui, title);
            press(&ui, Key::F2);
            assert!(naming(&ui));
            press(&ui, Key::Return);
            assert!(!naming(&ui) && !ui.get_dirty() && !ui.get_can_undo());
        }
        ui.hide().unwrap();
    });
}

/// Put `new` in the place of `old`, with spaces after it so that nothing moves in the file.
fn replace(mut bytes: Vec<u8>, old: &str, new: &str) -> Vec<u8> {
    let at = bytes.windows(old.len()).position(|w| w == old.as_bytes());
    let new = format!("{new:<0$}", old.len());
    assert_eq!(new.len(), old.len());
    bytes[at.unwrap()..][..old.len()].copy_from_slice(new.as_bytes());
    bytes
}

/// Some programs write a place far below the page for "this page".
#[test]
fn a_place_that_is_not_on_the_page_leads_to_the_page() {
    on_ui_thread(|| {
        let bytes = sample_book::bytes(false, 6, TWO_CHAPTERS);
        let old = "<< /Title (Composing) /Dest [15 0 R /Fit] >>";
        let bytes = replace(bytes, old, "<</Title(Far)/Dest[15 0 R/FitH -32768]>>");
        let (ui, _) = common::window(bytes, "Book.pdf", false);
        settle(ui.window());
        ui.invoke_run_command("outline".into());
        settle(ui.window());
        tool(&ui, "Far");
        assert_eq!(ui.get_current_page(), 5);
        assert_eq!(ui.global::<Bookmarks>().invoke_offset(1), 0.0);
        ui.hide().unwrap();
    });
}

#[test]
fn the_keyboard_works_on_after_the_name_field_went_away() {
    on_ui_thread(|| {
        let (ui, _) = open("", false);
        let titles = ui.global::<Bookmarks>();
        for i in 0..60 {
            titles.invoke_add(i % 6, 0.0);
            titles.set_draft(format!("Title {i}").into());
            titles.invoke_settle(true);
        }
        titles.set_chosen(1);
        titles.invoke_move(BookmarkStep::Inward);
        settle(ui.window());

        // Its title is under one that closes.
        titles.set_chosen(1);
        settle(ui.window());
        tool(&ui, "Rename the title");
        assert!(naming(&ui));
        type_text(ui.window(), "Under");
        tool(&ui, "Collapse");
        assert!(!naming(&ui));
        assert_eq!((chosen(&ui), shown(&ui).len()), (0, 59));
        press(&ui, Key::DownArrow);
        assert_eq!(chosen(&ui), 2);
        press(&ui, Key::UpArrow);
        tool(&ui, "Expand");
        assert_eq!(shown(&ui)[1], "  Under 2");

        // Its row is scrolled away.
        press(&ui, Key::F2);
        type_text(ui.window(), "First");
        let (x, y) = find(ui.window(), "Title 5").unwrap();
        ui.window()
            .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(x, y),
                delta_x: 0.0,
                delta_y: -900.0,
            });
        common::wait_until("the name to be taken", || !naming(&ui));
        assert_eq!(shown(&ui)[0], "First 1");
        press(&ui, Key::DownArrow);
        assert_eq!(chosen(&ui), 1);
        press(&ui, Key::Delete);
        assert_eq!(shown(&ui)[1], "Title 2 3");
        ui.hide().unwrap();
    });
}

#[test]
fn the_command_shows_the_new_title_when_the_side_pane_was_closed() {
    on_ui_thread(|| {
        let (ui, _) = open("", false);
        let titles = ui.global::<Bookmarks>();
        for i in 0..60 {
            titles.invoke_add(i % 6, 0.0);
            titles.set_draft(format!("Title {i}").into());
            titles.invoke_settle(true);
        }
        titles.set_chosen(-1);
        ui.invoke_run_command("sidebar".into());
        settle(ui.window());
        ui.invoke_run_command("add-title".into());
        common::wait_until("the field for the name", || {
            settle(ui.window());
            find(ui.window(), "Name of the title").is_some()
        });
        type_text(ui.window(), "Last");
        press(&ui, Key::Return);
        assert!(shown(&ui)[60].starts_with("Last"), "{}", shown(&ui)[60]);
        ui.hide().unwrap();
    });
}

/// Measure the window callback separately from saving the changed PDF.
#[test]
#[ignore = "a measurement, made on CI"]
fn time_to_change_a_title_of_a_large_file() {
    let pages = 1_000;
    let titles = format!("/Outlines << /First {} 0 R >>", 7 + 2 * pages);
    let bytes = sample_book::bytes(false, pages, &titles);
    let size = bytes.len();
    on_ui_thread(move || {
        let (ui, _) = common::window(bytes, "Book.pdf", false);
        settle(ui.window());
        let titles = ui.global::<Bookmarks>();
        let mut times = Vec::new();
        for i in 0..5 {
            titles.set_chosen(0);
            titles.invoke_edit();
            titles.set_draft(format!("Name {i}").into());
            let start = std::time::Instant::now();
            titles.invoke_settle(true);
            times.push(start.elapsed().as_millis());
            assert!(shown(&ui)[0].starts_with(&format!("Name {i}")));
        }
        eprintln!("OUTLINE_CHANGE pages={pages} bytes={size} ms={times:?}");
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

#[test]
fn a_search_that_a_new_title_stops_does_not_go_on_in_the_status() {
    on_ui_thread(|| {
        let (ui, _) = open(TWO_CHAPTERS, false);
        ui.invoke_find("ink".into(), false);
        assert_eq!(ui.get_status(), "Searching…");
        ui.global::<Bookmarks>().invoke_add(0, 0.0);
        assert_eq!(shown(&ui).len(), 3);
        assert_eq!(ui.get_status(), "");
        ui.hide().unwrap();
    });
}

/// Only the titles with others under them have an arrow, but all leave its place free.
#[test]
fn what_is_under_a_title_begins_further_in() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = open(TWO_CHAPTERS, rtl);
            let titles = ui.global::<Bookmarks>();
            titles.set_chosen(1);
            titles.invoke_move(BookmarkStep::Inward);
            settle(ui.window());
            assert!(shown(&ui)[1].starts_with("  "));
            let mut begins = Vec::new();
            for i in [0, 1] {
                titles.set_chosen(i);
                titles.invoke_edit();
                settle(ui.window());
                let name = if rtl {
                    "اسم العنوان"
                } else {
                    "Name of the title"
                };
                // The field ends at the same edge in every row, so its middle moves half as far.
                let middle = find(ui.window(), name).unwrap().0;
                begins.push(if rtl { -middle } else { middle });
                titles.invoke_settle(false);
                settle(ui.window());
            }
            assert!(begins[1] >= begins[0] + 5.0, "{begins:?}");
            ui.hide().unwrap();
        }
    });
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

#[test]
fn a_highlight_keeps_the_name_being_written() {
    on_ui_thread(|| {
        // The letters of the sample book have no Unicode values, so its text can't be marked.
        let path = "../docs/samples/agreement-en.pdf";
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
        let bytes = std::fs::read(path).unwrap();
        let (ui, _) = common::window(bytes, "agreement.pdf", false);
        settle(ui.window());
        let titles = ui.global::<Bookmarks>();
        let cards = || ui.global::<Markup>().get_cards().row_count();
        let before = cards();
        titles.set_chosen(0);
        ui.invoke_select_all(0);
        titles.invoke_edit();
        titles.set_draft("Ink".into());
        ui.global::<Markup>().invoke_press(1);
        settle(ui.window());
        assert_eq!(cards(), before + 1);
        assert!(shown(&ui)[0].starts_with("Ink"), "{}", shown(&ui)[0]);
        ui.hide().unwrap();
    });
}

/// A name goes to its title and a comment to its card, whichever is written first.
#[test]
fn a_new_note_takes_the_keyboard_from_a_name() {
    on_ui_thread(|| {
        let (ui, _) = open(TWO_CHAPTERS, false);
        tool(&ui, "Pen: and ink");
        press(&ui, Key::F2);
        type_text(ui.window(), "Ink");
        ui.invoke_run_command("note".into());
        settle(ui.window());
        assert!(shown(&ui)[0].starts_with("Ink"), "{}", shown(&ui)[0]);
        let marks = ui.global::<Markup>();
        assert_eq!(marks.get_cards().row_count(), 1);
        type_text(ui.window(), "Hello");
        assert_eq!(marks.get_draft(), "Hello");

        ui.global::<Bookmarks>().invoke_edit();
        settle(ui.window());
        assert!(naming(&ui), "keeping the comment does not close the name");
        assert_eq!(marks.get_cards().row_data(0).unwrap().text, "Hello");
        ui.hide().unwrap();
    });
}
