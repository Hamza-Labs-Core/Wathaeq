// SPDX-License-Identifier: MPL-2.0
//! Typing text straight onto a page through the real window.
mod common;

use common::{click, find, key, on_ui_thread, picture, settle, tap, type_text};
use i_slint_core::input::{InternalKeyEvent, KeyEventType};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle,
};
use std::path::{Path, PathBuf};
use wathaeq_core::{EditSession, Limits, Mark};
use wathaeq_slint::{Markup, PartsWriter, Redacting, Signing, ViewerWindow, Writing};

fn agreement(rtl: bool) -> Vec<u8> {
    let lang = if rtl { "ar" } else { "en" };
    std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../docs/samples/agreement-{lang}.pdf")),
    )
    .unwrap()
}

fn open(rtl: bool) -> (ViewerWindow, common::Saved) {
    let title = if rtl { "عقد.pdf" } else { "Agreement.pdf" };
    let (ui, saved) = common::window(agreement(rtl), title, rtl);
    ui.global::<Markup>().set_open(true);
    ui.invoke_focus_viewer();
    settle(ui.window());
    (ui, saved)
}

fn typed(bytes: &[u8]) -> Vec<Mark> {
    let edit = EditSession::open(bytes.to_vec(), Limits::standalone()).unwrap();
    let mut marks = edit.marks().0;
    marks.retain(|m| m.size.is_some());
    marks
}

/// Blacking out is offered where a new file can be written. None is written here.
struct Nowhere;
impl PartsWriter for Nowhere {
    fn extracted(&self, _: &Path, _: &[u8]) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn redacted(&self, _: &Path, _: &[u8]) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn smaller(&self, _: &Path, _: &[u8]) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn folder(&self, _: &Path) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn part(&self, _: &Path, _: &str, _: &[u8]) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn abandon(&self, _: &Path, _: &[String]) {}
}

const FIELD: &str = "Text on the page";
const FRAME: &str =
    "Text on the page. Enter edits it, arrow keys move it, plus and minus resize it, Delete removes it.";

#[test]
fn text_is_typed_where_the_page_is_clicked_and_changed_with_keys() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        let (typing, frame) = (ui.global::<Writing>(), ui.global::<Signing>());
        click(ui.window(), "Type text");
        assert_eq!(ui.global::<Markup>().get_tool(), 6);
        // Screen readers hear more of the page once its text was read.
        let (x, y) = find(ui.window(), "Page 1")
            .or_else(|| find(ui.window(), "Page 1, its text is still being read"))
            .unwrap();
        tap(ui.window(), (x - 80., y));
        settle(ui.window());
        assert!(typing.get_open() && ui.global::<Markup>().get_tool() == 0);
        assert!(find(ui.window(), FIELD).is_some());
        type_text(ui.window(), "Paid");
        click(ui.window(), "Blue");
        click(ui.window(), "Larger text");
        type_text(ui.window(), " now");
        assert_eq!(typing.get_draft(), "Paid now");
        assert!(!ui.get_dirty(), "nothing is on the page yet");
        key(ui.window(), Key::Escape);
        settle(ui.window());
        assert!(!typing.get_open() && ui.get_dirty() && frame.get_placed());

        // The frame around it has the keyboard.
        assert!(find(ui.window(), FRAME).is_some());
        let start = frame.get_box();
        key(ui.window(), Key::RightArrow);
        settle(ui.window());
        assert!((frame.get_box().x - start.x - 6.).abs() < 0.2);
        for _ in 0..3 {
            key(ui.window(), "+");
        }
        settle(ui.window());
        assert!(frame.get_box().w > start.w * 1.15 && typing.get_size() > 17.);
        ui.invoke_organize_undo();
        ui.invoke_organize_undo();
        ui.invoke_organize_undo();
        settle(ui.window());
        assert!((typing.get_size() - 15.).abs() < 0.01);

        // Return changes the words, and Ctrl+Return is done with them.
        frame.set_grab(true);
        settle(ui.window());
        key(ui.window(), Key::Return);
        settle(ui.window());
        assert!(typing.get_open() && typing.get_draft() == "Paid now");
        // The words go on at their end.
        type_text(ui.window(), "!");
        let control = slint::SharedString::from(Key::Control);
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: control.clone(),
        });
        key(ui.window(), Key::Return);
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: control });
        settle(ui.window());
        assert!(!typing.get_open());

        ui.invoke_organize_save(false, false);
        let file = saved.borrow()[0].clone();
        assert!(file.starts_with(&agreement(false)));
        let marks = typed(&file);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].text, "Paid now!");
        assert_eq!(marks[0].size, Some(15.));
        assert_eq!(marks[0].color, Some([31, 63, 168]));

        frame.set_grab(true);
        settle(ui.window());
        key(ui.window(), Key::Delete);
        settle(ui.window());
        assert!(!frame.get_placed());
    });
}

/// The rules are the kit's, and tested there.
#[test]
fn the_arrows_home_and_end_follow_arabic_text() {
    on_ui_thread(|| {
        let (ui, _) = open(true);
        ui.invoke_run_command("text".into());
        settle(ui.window());
        type_text(ui.window(), "بحر");
        key(ui.window(), Key::Home);
        type_text(ui.window(), "م");
        // Over one letter, to the left.
        key(ui.window(), Key::LeftArrow);
        type_text(ui.window(), "و");
        key(ui.window(), Key::End);
        type_text(ui.window(), "ة");
        assert_eq!(ui.global::<Writing>().get_draft(), "مبوحرة");
        let _ = ui.hide();
    });
}

#[test]
fn a_save_takes_what_is_being_typed_and_waits_for_a_letter_the_font_lacks() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        let typing = ui.global::<Writing>();
        ui.invoke_run_command("text".into());
        settle(ui.window());
        assert!(typing.get_open());
        type_text(ui.window(), "ok 漢");
        ui.invoke_organize_save(false, false);
        assert!(typing.get_open() && saved.borrow().is_empty());
        assert_eq!(
            ui.get_error_text(),
            "The font for typed text doesn't have “漢”. Take it out or write something else."
        );
        assert!(ui.invoke_finish_typing(), "the file cannot be left either");
        assert_eq!(typing.get_draft(), "ok 漢");

        typing.set_draft("ok".into());
        ui.invoke_organize_save(false, false);
        assert!(!typing.get_open() && ui.get_error_text().is_empty());
        assert_eq!(typed(&saved.borrow()[0])[0].text, "ok");
    });
}

#[test]
fn words_that_cannot_go_onto_the_page_stay_in_the_field() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        let typing = ui.global::<Writing>();
        typing.invoke_begin(0, 100., 100.);
        // The file refuses it: letters without a size.
        typing.set_draft("Kept words".into());
        typing.set_size(f32::NAN);
        ui.invoke_organize_save(false, false);
        assert!(typing.get_open() && typing.get_draft() == "Kept words");
        assert!(saved.borrow().is_empty() && !ui.get_dirty());
        let said = ui.get_error_text();
        assert!(
            said.starts_with("The text couldn't be put on the page"),
            "{said}"
        );
        assert!(ui.invoke_finish_typing(), "the file cannot be left either");
        typing.set_size(f32::NAN);
        assert!(!typing.get_unwritten());
        typing.invoke_finish(true);
        assert!(typing.get_open() && typing.get_unwritten());
        let said = ui.get_error_text();
        assert!(
            said.starts_with("The text couldn't be put on the page")
                && said.ends_with(" Press Esc again to leave without it."),
            "{said}"
        );
        typing.set_size(14.);

        // More lines than the page has room for.
        let lines = "line\n".repeat(60);
        typing.set_draft(lines.as_str().into());
        ui.invoke_organize_save(false, false);
        assert!(typing.get_open() && saved.borrow().is_empty());
        assert_eq!(typing.get_draft(), lines.as_str());
        assert_eq!(
            ui.get_error_text(),
            "The text is taller than the page. Make it smaller or shorten it."
        );
        // More letters than one text can have.
        typing.set_draft("a ".repeat(16_001).into());
        ui.invoke_organize_save(false, false);
        assert!(typing.get_open() && saved.borrow().is_empty());
        assert_eq!(typing.get_draft().len(), 32_002);
        assert!(ui.get_error_text().contains("32002"));

        typing.set_draft("Kept words".into());
        ui.invoke_organize_save(false, false);
        assert!(!typing.get_open() && ui.get_error_text().is_empty());
        assert_eq!(typed(&saved.borrow()[0])[0].text, "Kept words");

        // The same when text on the page is changed.
        assert!(ui.global::<Signing>().get_placed());
        typing.invoke_edit();
        typing.set_draft(lines.as_str().into());
        typing.invoke_finish(true);
        assert!(typing.get_open());
        typing.set_draft("Short".into());
        typing.invoke_finish(true);
        assert!(!typing.get_open());
    });
}

#[test]
fn turning_the_view_puts_the_words_on_the_page_or_keeps_the_field_in_its_place() {
    on_ui_thread(|| {
        let (ui, _) = open(false);
        let (typing, frame) = (ui.global::<Writing>(), ui.global::<Signing>());
        // The same words, put on the page before and by turning.
        let mut boxes = Vec::new();
        for by_turning in [false, true] {
            typing.invoke_begin(0, 100., 200.);
            typing.set_draft("Turned".into());
            if !by_turning {
                typing.invoke_finish(true);
            }
            ui.set_rotation(90);
            ui.invoke_rotate_changed(90);
            settle(ui.window());
            assert!(!typing.get_open() && frame.get_placed());
            boxes.push(frame.get_box());
            ui.set_rotation(0);
            ui.invoke_rotate_changed(0);
            settle(ui.window());
        }
        assert!((boxes[0].x - boxes[1].x).abs() < 0.5 && (boxes[0].y - boxes[1].y).abs() < 0.5);

        // A letter that the font lacks: the field goes along with its place on the paper.
        typing.invoke_begin(0, 100., 200.);
        let (left, top) = (typing.get_left(), typing.get_top());
        typing.set_draft("Turned 漢".into());
        for turn in [90, 180, 270, 0] {
            ui.set_rotation(turn);
            ui.invoke_rotate_changed(turn);
            settle(ui.window());
            assert!(typing.get_open() && typing.get_draft() == "Turned 漢");
            if turn == 180 {
                assert!(typing.get_left() > 300. && typing.get_top() > 400.);
            }
        }
        assert!((typing.get_left() - left).abs() < 0.5 && (typing.get_top() - top).abs() < 0.5);
    });
}

#[test]
fn a_page_with_words_that_cannot_be_typed_yet_is_not_taken_away() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        ui.invoke_organize_insert_blank();
        settle(ui.window());
        let pages = ui.get_pages();
        let typing = ui.global::<Writing>();
        typing.invoke_begin(pages - 1, 100., 100.);
        typing.set_draft("Kept 漢".into());
        ui.invoke_organize_delete_page(pages - 1);
        settle(ui.window());
        assert_eq!(ui.get_pages(), pages);
        assert!(typing.get_open() && typing.get_page() < ui.get_pages());
        ui.invoke_organize_delete_page(0);
        assert_eq!(ui.get_pages(), pages);
        typing.set_draft("Kept".into());
        ui.invoke_organize_save(false, false);
        assert!(!typing.get_open() && saved.borrow().len() == 1);
    });
}

#[test]
fn no_command_changes_the_pages_under_words_that_cannot_be_typed_yet() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        let before = ui.get_pages();
        ui.invoke_organize_insert_blank();
        settle(ui.window());
        let pages = ui.get_pages();
        let typing = ui.global::<Writing>();
        typing.invoke_begin(0, 100., 100.);
        typing.set_draft("Kept 漢".into());
        type Command = (&'static str, fn(&ViewerWindow));
        let commands: [Command; 15] = [
            ("rotate", |ui| ui.invoke_organize_rotate(90)),
            ("rotate one", |ui| ui.invoke_organize_rotate_page(0, 90)),
            ("move", |ui| ui.invoke_organize_move(1)),
            ("move back", |ui| ui.invoke_organize_move(-1)),
            ("drag", |ui| ui.invoke_organize_drag_move(0, 1)),
            ("delete", |ui| ui.invoke_organize_delete()),
            ("delete one", |ui| ui.invoke_organize_delete_page(0)),
            ("insert", |ui| ui.invoke_organize_insert_blank()),
            ("insert a file", |ui| {
                let sample = concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../docs/samples/agreement-en.pdf"
                );
                ui.invoke_organize_insert_from_file(sample.into(), "".into(), 0);
            }),
            ("merge", |ui| ui.invoke_organize_merge_apply()),
            ("crop", |ui| ui.invoke_organize_crop_margins(10.)),
            ("crop to a box", |ui| {
                ui.invoke_organize_crop_rect(10., 10., 10., 10.)
            }),
            ("undo", |ui| ui.invoke_organize_undo()),
            ("redo", |ui| ui.invoke_organize_redo()),
            ("organize", |ui| ui.invoke_run_command("organize".into())),
        ];
        for (name, command) in commands {
            ui.set_error_text("".into());
            command(&ui);
            settle(ui.window());
            assert!(ui.get_error_text().contains("漢"), "{name}");
            assert_eq!(ui.get_pages(), pages, "{name}");
            assert!(typing.get_open() && typing.get_page() == 0, "{name}");
            assert_eq!(typing.get_draft(), "Kept 漢", "{name}");
            assert!(find(ui.window(), FIELD).is_some(), "{name}");
        }

        // The first Escape says why, the second one leaves the words out.
        ui.set_error_text("".into());
        key(ui.window(), Key::Escape);
        assert!(typing.get_open());
        assert!(ui
            .get_error_text()
            .ends_with("Press Esc again to leave without it."));
        // Other words are tried again.
        type_text(ui.window(), "漢");
        key(ui.window(), Key::Escape);
        assert!(typing.get_open());
        key(ui.window(), Key::Escape);
        settle(ui.window());
        assert!(!typing.get_open() && ui.get_error_text().is_empty());

        // None of the commands did anything: the blank page is the only change.
        ui.invoke_organize_undo();
        settle(ui.window());
        assert_eq!(ui.get_pages(), before);
        assert!(!ui.get_dirty() && saved.borrow().is_empty());
    });
}

#[test]
fn escape_after_making_the_text_smaller_puts_it_on_the_page() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        let typing = ui.global::<Writing>();
        typing.invoke_begin(0, 100., 100.);
        settle(ui.window());
        typing.set_size(40.);
        typing.set_draft("line\n".repeat(30).into());
        key(ui.window(), Key::Escape);
        assert!(typing.get_open());
        typing.set_size(8.);
        key(ui.window(), Key::Escape);
        settle(ui.window());
        assert!(!typing.get_open());
        ui.invoke_organize_save(false, false);
        assert_eq!(typed(&saved.borrow()[0]).len(), 1);
    });
}

#[test]
fn the_bar_shows_the_text_on_the_page_again_after_its_change_is_given_up() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        let typing = ui.global::<Writing>();
        typing.invoke_begin(0, 100., 100.);
        typing.set_draft("Paid".into());
        typing.invoke_finish(true);
        settle(ui.window());
        assert!(!typing.get_open() && ui.global::<Signing>().get_placed());
        typing.invoke_edit();
        settle(ui.window());
        typing.set_draft("Paid 漢".into());
        typing.set_size(30.);
        typing.set_ink(2);
        key(ui.window(), Key::Escape);
        assert!(typing.get_open());
        key(ui.window(), Key::Escape);
        settle(ui.window());
        assert!(!typing.get_open());
        assert_eq!((typing.get_size(), typing.get_ink()), (14., 0));
        ui.invoke_organize_save(false, false);
        assert_eq!(typed(&saved.borrow()[0])[0].text, "Paid");
    });
}

#[test]
fn blacking_out_begins_after_the_typed_words_are_on_the_page() {
    on_ui_thread(|| {
        let folder = std::env::temp_dir().join(format!("wathaeq-type-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("agreement.pdf");
        std::fs::write(&file, agreement(false)).unwrap();
        let (ui, tabs, _, _) = common::tabbed(false);
        tabs.set_parts_writer(std::sync::Arc::new(Nowhere));
        tabs.open(file);
        ui.global::<Markup>().set_open(true);
        settle(ui.window());
        let _ = std::fs::remove_dir_all(&folder);
        let (typing, black_out) = (ui.global::<Writing>(), ui.global::<Redacting>());
        typing.invoke_begin(0, 100., 100.);
        settle(ui.window());
        type_text(ui.window(), "Paid \u{4e2d}");
        click(ui.window(), "Black out for good");
        settle(ui.window());
        // The font has no such letter: the words stay in the field.
        assert!(typing.get_open() && !black_out.get_open());

        typing.set_draft("Paid".into());
        click(ui.window(), "Black out for good");
        settle(ui.window());
        assert!(!typing.get_open() && ui.get_dirty() && black_out.get_open());
        assert_eq!(ui.global::<Markup>().get_tool(), 5);
    });
}

#[test]
fn nothing_typed_leaves_nothing_and_empty_text_goes() {
    on_ui_thread(|| {
        let (ui, _) = open(false);
        let typing = ui.global::<Writing>();
        typing.invoke_begin(0, 100., 100.);
        settle(ui.window());
        type_text(ui.window(), "  ");
        key(ui.window(), Key::Escape);
        settle(ui.window());
        assert!(!typing.get_open() && !ui.get_dirty());

        typing.invoke_begin(0, 100., 100.);
        typing.set_draft("word".into());
        typing.invoke_finish(true);
        assert!(ui.global::<Signing>().get_placed());
        typing.invoke_edit();
        typing.set_draft("".into());
        typing.invoke_finish(true);
        settle(ui.window());
        assert!(!ui.global::<Signing>().get_placed());
        ui.invoke_organize_undo();
        ui.invoke_organize_undo();
        assert!(!ui.get_dirty());
    });
}

#[test]
fn arabic_grows_to_the_left_and_text_stays_on_the_page() {
    on_ui_thread(|| {
        let (ui, saved) = open(true);
        let (typing, frame) = (ui.global::<Writing>(), ui.global::<Signing>());
        typing.invoke_begin(0, 300., 100.);
        typing.set_draft("دُفع".into());
        typing.invoke_finish(true);
        let short = frame.get_box();
        assert!((short.x + short.w - 300.).abs() < 0.5);
        typing.invoke_edit();
        typing.set_draft("دُفع المبلغ كاملًا".into());
        typing.invoke_finish(true);
        let long = frame.get_box();
        assert!(long.w > short.w * 2.);
        assert!((long.x + long.w - 300.).abs() < 0.5);

        // At the foot of the page, more lines go up.
        typing.invoke_begin(0, 300., 5000.);
        typing.set_draft("1\n2\n3\n4\n5".into());
        typing.invoke_finish(true);
        let foot = frame.get_box();
        assert!(foot.y + foot.h <= 640.5, "{} {}", foot.y, foot.h);
        // Without letters it goes the way of the window.
        assert!((foot.x + foot.w - 300.).abs() < 0.5);

        // Turned, it is typed upright and lies where it was put.
        ui.set_rotation(90);
        ui.invoke_rotate_changed(90);
        settle(ui.window());
        typing.invoke_begin(0, 200., 150.);
        typing.set_draft("Turned".into());
        typing.invoke_finish(true);
        let turned = frame.get_box();
        assert!((turned.x - 200.).abs() < 0.5 && turned.w > turned.h);
        ui.invoke_organize_save(false, false);
        assert_eq!(typed(&saved.borrow()[0]).len(), 3);
    });
}

/// `retina-{ar,en}-text{,-placed}-{dark,light}.png`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let (ui, _) = open(rtl);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            let typing = ui.global::<Writing>();
            typing.set_size(20.);
            typing.set_ink(1);
            typing.invoke_begin(0, if rtl { 710. } else { 50. }, 565.);
            typing.set_draft(
                if rtl {
                    "دُفع كاملًا في 24 ديسمبر"
                } else {
                    "Paid in full, 24 December"
                }
                .into(),
            );
            for part in ["", "-placed"] {
                for (theme, dark) in [("dark", true), ("light", false)] {
                    ui.set_dark(dark);
                    paper.set_choice(if dark { 1 } else { -1 });
                    let name = format!("retina-{lang}-text{part}-{theme}.png");
                    picture(&ui, &dir.join(name));
                }
                typing.invoke_finish(true);
            }
            let _ = ui.hide();
        }
    });
}

/// A word as an input method shows it before it is finished.
fn compose(ui: &ViewerWindow, word: &str) {
    let event = InternalKeyEvent {
        event_type: KeyEventType::UpdateComposition,
        preedit_text: word.into(),
        ..Default::default()
    };
    ui.window().dispatch_event(WindowEvent::internal(event));
    settle(ui.window());
}

#[test]
fn a_word_that_is_still_composed_is_asked_about() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        let typing = ui.global::<Writing>();
        ui.invoke_run_command("text".into());
        settle(ui.window());
        assert!(typing.get_open());
        compose(&ui, "وثائق");
        assert!(typing.get_draft().is_empty() && !ui.get_dirty());
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        assert!(ui.window().is_visible() && ui.get_unsaved_open());
        assert!(ui.get_dirty());
        key(ui.window(), Key::Escape);
        settle(ui.window());
        assert!(!ui.get_unsaved_open());
        ui.invoke_organize_save(false, false);
        let marks = typed(&saved.borrow()[0]);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].text, "وثائق");
        let _ = ui.hide();
    });
}

#[test]
fn a_text_field_that_is_only_open_is_not_asked_about() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        ui.invoke_run_command("text".into());
        settle(ui.window());
        assert!(ui.global::<Writing>().get_open());
        // The input method was called off.
        compose(&ui, "وثائق");
        compose(&ui, "");
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        assert!(!ui.get_unsaved_open() && !ui.window().is_visible());
        assert!(saved.borrow().is_empty());
    });
}

#[test]
fn review_tools_place_and_move_marks_in_both_languages() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, saved) = open(rtl);
            let tools = ui.global::<Markup>();
            let frame = ui.global::<Signing>();
            tools.invoke_apply(9);
            tools.invoke_center_mark();
            settle(ui.window());
            assert!(frame.get_placed());
            let x = frame.get_box().x;
            key(ui.window(), Key::RightArrow);
            settle(ui.window());
            assert!(frame.get_box().x > x);
            tools.invoke_apply(13);
            tools.invoke_center_mark();
            settle(ui.window());
            ui.invoke_organize_save(false, false);
            let marks = typed(&saved.borrow()[0]);
            assert_eq!(marks[0].kind, wathaeq_core::MarkKind::Stamp);
            assert_eq!(marks[0].text, if rtl { "معتمد" } else { "Approved" });
        }
    });
}
