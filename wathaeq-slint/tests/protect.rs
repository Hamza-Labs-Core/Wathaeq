// SPDX-License-Identifier: MPL-2.0
//! A password for saved files through the real window: typing it, the limits, saving, removing.
mod common;

use common::{click, find, key, on_ui_thread, picture, settle, tick, type_text};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle, LogicalSize,
};
use std::path::PathBuf;
use wathaeq_core::{Allowed, Document, EditSession, Error, Limits, Protection, SaveMode};
use wathaeq_slint::{Protecting, Session, ViewerWindow};

fn sample(rtl: bool) -> Vec<u8> {
    let lang = if rtl { "ar" } else { "en" };
    std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../docs/samples/agreement-{lang}.pdf")),
    )
    .unwrap()
}

/// No password.
fn none() -> String {
    String::new()
}

/// Something to type, different for each `n`.
fn word(n: u8) -> String {
    (0..8).map(|i| char::from(b'a' + (n + i) % 26)).collect()
}

fn open(rtl: bool) -> (ViewerWindow, common::Saved) {
    let title = if rtl { "عقد.pdf" } else { "Agreement.pdf" };
    let (ui, saved) = common::window(sample(rtl), title, rtl);
    ui.invoke_focus_viewer();
    settle(ui.window());
    (ui, saved)
}

fn opened(bytes: &[u8], word: Option<&str>) -> Result<Document, Error> {
    Document::open_with(bytes.to_vec(), word, Limits::attachment())
}

fn fill(ui: &ViewerWindow, field: &str, word: &str) {
    click(ui.window(), field);
    type_text(ui.window(), word);
}

const NOTE: &str = "Wathaeq doesn't keep the password. If you forget it, the file can't be opened.";

#[test]
fn a_password_is_typed_twice_and_locks_every_later_save() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        ui.invoke_run_command("security".into());
        settle(ui.window());
        click(ui.window(), "File password");
        settle(ui.window());
        let panel = ui.global::<Protecting>();
        assert!(panel.get_open() && find(ui.window(), "Document Protection").is_none());
        assert!(find(ui.window(), NOTE).is_some());
        assert!(find(ui.window(), "Remove the password").is_none());

        // Nothing typed, then a repeat that differs: said, and nothing is saved.
        click(ui.window(), "Save with a password");
        assert_eq!(panel.get_problem(), "Type a password.");
        fill(&ui, "Password to open the file", &word(1));
        assert_eq!(panel.get_problem(), "");
        fill(&ui, "Password to open the file, again", &word(2));
        click(ui.window(), "Save with a password");
        assert_eq!(panel.get_problem(), "The password and its repeat differ.");
        assert!(saved.borrow().is_empty() && !ui.get_dirty());

        panel.set_password_again("".into());
        fill(&ui, "Password to open the file, again", &word(1));
        key(ui.window(), Key::Return);
        settle(ui.window());
        assert!(!panel.get_open() && !ui.get_dirty());
        // Nothing of it stays in the window.
        assert_eq!(panel.get_password(), "");
        assert_eq!(panel.get_password_again(), "");
        assert_eq!(saved.borrow().len(), 1);
        assert!(matches!(
            opened(&saved.borrow()[0], None),
            Err(Error::PasswordRequired)
        ));
        assert!(opened(&saved.borrow()[0], Some(&word(1))).is_ok());

        // A plain save after a change is locked as well, and the pages still show.
        ui.invoke_run_command("organize".into());
        ui.invoke_organize_insert_blank();
        settle(ui.window());
        assert!(ui.get_dirty());
        ui.invoke_run_command("save".into());
        settle(ui.window());
        assert_eq!(saved.borrow().len(), 2);
        assert!(opened(&saved.borrow()[1], None).is_err());
        assert!(opened(&saved.borrow()[1], Some(&word(1))).is_ok());

        // Taken away again: the next one is open.
        ui.invoke_run_command("password".into());
        settle(ui.window());
        click(ui.window(), "Remove the password");
        settle(ui.window());
        assert!(!panel.get_open() && !panel.get_on() && ui.get_dirty());
        assert_eq!(ui.get_status(), "The next file you save has no password.");
        ui.invoke_run_command("save".into());
        settle(ui.window());
        assert!(opened(&saved.borrow()[2], None).is_ok());
    });
}

#[test]
fn the_eye_is_reached_and_pressed_with_the_keyboard() {
    on_ui_thread(|| {
        let (ui, _) = open(false);
        let panel = ui.global::<Protecting>();
        ui.invoke_run_command("password".into());
        settle(ui.window());
        // With nothing to show, there is no eye, and Tab goes to the second field.
        assert!(find(ui.window(), "Show the password").is_none());
        key(ui.window(), Key::Tab);
        type_text(ui.window(), &word(2));
        assert_eq!(panel.get_password_again(), word(2).as_str());
        panel.set_password_again("".into());
        key(ui.window(), Key::Backtab);

        type_text(ui.window(), &word(1));
        settle(ui.window());
        key(ui.window(), Key::Tab);
        for now in [
            "Hide the password",
            "Show the password",
            "Hide the password",
        ] {
            key(ui.window(), Key::Space);
            settle(ui.window());
            assert!(find(ui.window(), now).is_some(), "{now}");
        }
        // Left alone, it is hidden again.
        key(ui.window(), Key::Tab);
        settle(ui.window());
        assert!(find(ui.window(), "Hide the password").is_none());
        type_text(ui.window(), &word(1));
        assert_eq!(panel.get_password_again(), word(1).as_str());
        assert_eq!(panel.get_password(), word(1).as_str());
    });
}

#[test]
fn limits_need_their_own_password_and_escape_forgets_what_was_typed() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        let panel = ui.global::<Protecting>();
        ui.invoke_run_command("password".into());
        settle(ui.window());
        // The first field has the keyboard.
        type_text(ui.window(), &word(3));
        assert_eq!(panel.get_password(), word(3).as_str());
        key(ui.window(), Key::Escape);
        settle(ui.window());
        assert!(!panel.get_open());
        assert_eq!(panel.get_password(), "");

        ui.invoke_run_command("password".into());
        settle(ui.window());
        assert!(find(ui.window(), "Password to lift the limits").is_none());
        tick(ui.window(), "Print");
        settle(ui.window());
        assert!(panel.get_limits() && !panel.get_print());
        click(ui.window(), "Save with a password");
        assert_eq!(
            panel.get_problem(),
            "Type the password that lifts the limits."
        );
        fill(&ui, "Password to lift the limits", &word(4));
        fill(&ui, "Password to lift the limits, again", &word(4));
        click(ui.window(), "Save with a password");
        settle(ui.window());
        let doc = opened(&saved.borrow()[0], None).unwrap();
        let p = doc.security_report().encryption.permissions.unwrap();
        assert_eq!((p & 4, p & 16), (0, 16));

        // The panel shows what the file has now.
        ui.invoke_run_command("password".into());
        settle(ui.window());
        assert!(panel.get_on() && !panel.get_print() && panel.get_copy());
        assert!(find(ui.window(), "Remove the password").is_some());
        // The signature panel takes its place.
        ui.global::<wathaeq_slint::Signing>().invoke_start();
        settle(ui.window());
        assert!(!panel.get_open());
    });
}

fn all_locked(saved: &common::Saved) -> bool {
    let refused = |bytes: &Vec<u8>| matches!(opened(bytes, None), Err(Error::PasswordRequired));
    saved.borrow().iter().all(refused)
}

#[test]
fn new_limits_do_not_drop_the_password_for_opening() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, saved) = open(rtl);
            let panel = ui.global::<Protecting>();
            ui.invoke_run_command("password".into());
            settle(ui.window());
            panel.set_password(word(1).into());
            panel.set_password_again(word(1).into());
            panel.invoke_apply();
            settle(ui.window());
            assert_eq!(saved.borrow().len(), 1);

            ui.invoke_run_command("password".into());
            settle(ui.window());
            tick(ui.window(), if rtl { "الطباعة" } else { "Print" });
            settle(ui.window());
            panel.set_owner(word(4).into());
            panel.set_owner_again(word(4).into());
            panel.invoke_apply();
            settle(ui.window());
            let problem = panel.get_problem();
            if rtl {
                assert!(problem.contains("أزل كلمة المرور أولًا"), "{problem}");
            } else {
                assert_eq!(
                    problem,
                    "Type the password for opening again, or remove the password first."
                );
            }
            ui.invoke_run_command("save".into());
            assert!(panel.get_open() && all_locked(&saved));

            // With both it is saved, and still asks.
            panel.set_password(word(1).into());
            panel.set_password_again(word(1).into());
            panel.invoke_apply();
            settle(ui.window());
            assert!(!panel.get_open() && all_locked(&saved));
            let doc = opened(saved.borrow().last().unwrap(), Some(&word(1))).unwrap();
            let p = doc.security_report().encryption.permissions.unwrap();
            assert_eq!(p & 4, 0);
        }
    });
}

#[test]
fn limits_alone_do_not_open_a_file_that_had_a_password() {
    on_ui_thread(|| {
        let mut edit = EditSession::open(sample(false), Limits::attachment()).unwrap();
        let lock = Protection::new(&word(1), &none(), Allowed::default()).unwrap();
        edit.protect(Some(lock)).unwrap();
        let locked = edit.save_bytes(SaveMode::Compact).unwrap();
        let limits = Limits::attachment();
        let session = Session::open_with(locked, Some(&word(1)), limits, "a.pdf".into());
        let (ui, saved) = common::window_of(session.unwrap(), false);
        ui.invoke_focus_viewer();
        let panel = ui.global::<Protecting>();
        ui.invoke_run_command("password".into());
        settle(ui.window());
        panel.set_print(false);
        panel.set_owner(word(4).into());
        panel.set_owner_again(word(4).into());
        panel.invoke_apply();
        assert!(panel
            .get_problem()
            .contains("Type one to open the new file too"));
        assert!(saved.borrow().is_empty());
        // Agreed to: an open copy, with limits.
        ui.set_allow_decrypt_save(true);
        panel.invoke_apply();
        settle(ui.window());
        assert!(opened(&saved.borrow()[0], None).is_ok());
    });
}

#[test]
fn a_password_other_apps_may_refuse_is_said_and_still_works() {
    const NOTE: &str = "Some other apps may not open the file with this password. To be safe, use only Arabic letters, or only Latin letters and digits.";
    const NOTE_AR: &str = "قد لا تفتح بعض التطبيقات الأخرى الملف بكلمة المرور هذه. لتجنب ذلك، استخدم حروفًا عربية فقط، أو حروفًا لاتينية وأرقامًا فقط.";
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, saved) = open(rtl);
            let panel = ui.global::<Protecting>();
            let note = if rtl { NOTE_AR } else { NOTE };
            let arabic: String = ('س'..='ل').collect();
            let mixed = format!("{arabic}2026");
            ui.invoke_run_command("password".into());
            settle(ui.window());
            assert!(find(ui.window(), note).is_none());
            type_text(ui.window(), &arabic);
            settle(ui.window());
            assert!(find(ui.window(), note).is_none());
            type_text(ui.window(), "2026");
            settle(ui.window());
            assert!(find(ui.window(), note).is_some());
            panel.set_password_again(mixed.clone().into());
            panel.invoke_apply();
            settle(ui.window());
            assert!(!panel.get_open() && all_locked(&saved));
            assert!(opened(&saved.borrow()[0], Some(&mixed)).is_ok());
        }
    });
}

#[test]
fn the_button_and_every_field_are_reached_in_a_small_window() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        let size = LogicalSize::new(900., 420.);
        ui.window().set_size(size);
        ui.window().dispatch_event(WindowEvent::Resized { size });
        let panel = ui.global::<Protecting>();
        ui.invoke_run_command("password".into());
        panel.set_print(false);
        settle(ui.window());
        let save = find(ui.window(), "Save with a password").unwrap();
        assert!(save.1 < 410., "{save:?}");
        let tab = |times: usize| {
            for _ in 0..times {
                settle(ui.window());
                key(ui.window(), Key::Tab);
            }
        };
        // Password, its repeat, four ticks, then the password that lifts the limits. After a
        // field with something in it comes its eye.
        type_text(ui.window(), &word(1));
        tab(2);
        type_text(ui.window(), &word(1));
        tab(6);
        settle(ui.window());
        type_text(ui.window(), &word(4));
        assert_eq!(panel.get_owner(), word(4).as_str());
        let field = find(ui.window(), "Password to lift the limits").unwrap();
        assert!(field.1 < save.1 && field.1 > 60., "{field:?} {save:?}");
        tab(2);
        type_text(ui.window(), &word(4));
        click(ui.window(), "Save with a password");
        settle(ui.window());
        assert_eq!(panel.get_problem(), "");
        assert!(!panel.get_open() && saved.borrow().len() == 1 && all_locked(&saved));
    });
}

#[test]
fn only_the_owner_can_change_reopened_limits() {
    on_ui_thread(|| {
        let mut edit = EditSession::open(sample(true), Limits::attachment()).unwrap();
        let allowed = Allowed {
            change: false,
            ..Allowed::default()
        };
        edit.protect(Some(Protection::new(&none(), &word(5), allowed).unwrap()))
            .unwrap();
        let locked = edit.save_bytes(SaveMode::Compact).unwrap();
        assert!(
            Session::open_with_limits(locked.clone(), Limits::attachment(), "a".into()).is_ok()
        );
        let (ui, _) = common::window(locked, "عقد.pdf", true);
        ui.invoke_run_command("password".into());
        settle(ui.window());
        let panel = ui.global::<Protecting>();
        assert!(panel.get_verifying());
        fill(&ui, "كلمة المرور لرفع القيود", &word(2));
        key(ui.window(), Key::Return);
        settle(ui.window());
        assert!(panel.get_verifying() && panel.get_owner().is_empty());
        fill(&ui, "كلمة المرور لرفع القيود", &word(5));
        key(ui.window(), Key::Return);
        settle(ui.window());
        assert!(!panel.get_verifying() && panel.get_owner().is_empty());
        assert!(panel.get_on() && !panel.get_change());
    });
}

/// `retina-{ar,en}-password-{dark,light}.png`, made on CI beside the other pictures.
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
            let panel = ui.global::<Protecting>();
            panel.invoke_start();
            panel.set_password(word(1).into());
            panel.set_password_again(word(1).into());
            panel.set_print(false);
            settle(ui.window());
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                paper.set_choice(if dark { 1 } else { -1 });
                picture(
                    &ui,
                    &dir.join(format!("retina-{lang}-password-{theme}.png")),
                );
            }
        }
    });
}

#[test]
fn clicking_an_eye_from_another_field_hides_again_on_tab() {
    on_ui_thread(|| {
        let (ui, _) = open(false);
        ui.invoke_run_command("password".into());
        settle(ui.window());
        type_text(ui.window(), &word(1));
        key(ui.window(), Key::Tab);
        key(ui.window(), Key::Tab);
        settle(ui.window());
        click(ui.window(), "Show the password");
        settle(ui.window());
        assert!(find(ui.window(), "Hide the password").is_some());
        key(ui.window(), Key::Tab);
        settle(ui.window());
        assert!(find(ui.window(), "Hide the password").is_none());
    });
}
