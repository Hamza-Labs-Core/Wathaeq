// SPDX-License-Identifier: MPL-2.0
//! Several files in one window: each keeps its own changes, and none is lost when closing.
mod common;

use common::{click, find, on_ui_thread, picture, sample_book, sample_form, settle, wait_until};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle, Model, SharedString,
};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use wathaeq_core::{EditSession, Limits};
use wathaeq_slint::{
    after_update, drives::silence, file_window_closed, save_target, update::saved_as,
    window_with_tabs_and_update_backend, CloseAnswer, CloseQuestion, DriveAnswer, ExportQuestion,
    ExportTarget, Forms, Markup, PartsWriter, Protecting, Signing, Splitting, TabItem, TabSet,
    Tabs, ViewerWindow, Waiting,
};

struct Folder(PathBuf);
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Folder {
    fn new(name: &str) -> Self {
        let folder =
            std::env::temp_dir().join(format!("wathaeq-tabs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn form(&self, name: &str) -> PathBuf {
        self.file(name, &sample_form::bytes(false, 0))
    }

    fn book(&self, name: &str) -> PathBuf {
        self.file(name, &sample_book::bytes(false, 6, ""))
    }
}

fn items(ui: &ViewerWindow) -> Vec<TabItem> {
    ui.global::<Tabs>().get_items().iter().collect()
}

fn titles(ui: &ViewerWindow) -> Vec<String> {
    items(ui).iter().map(|t| t.title.to_string()).collect()
}

/// Write a name in the form that is showing.
fn fill(ui: &ViewerWindow, text: &str) {
    let forms = ui.global::<Forms>();
    let label = sample_form::words(false).name;
    let boxes = forms.invoke_boxes(0, forms.get_version());
    let place = boxes.iter().find(|b| b.label == label).unwrap().place;
    forms.invoke_focus(place);
    settle(ui.window());
    common::type_text(ui.window(), text);
}

fn filled(ui: &ViewerWindow) -> String {
    let forms = ui.global::<Forms>();
    let label = sample_form::words(false).name;
    let boxes = forms.invoke_boxes(0, forms.get_version());
    let text = boxes.iter().find(|b| b.label == label).unwrap().text;
    text.into()
}

fn name_in(bytes: &[u8]) -> String {
    let label = sample_form::words(false).name;
    let form = EditSession::open(bytes.to_vec(), Limits::standalone())
        .unwrap()
        .form();
    let field = form.fields.iter().find(|f| f.label == label);
    field.unwrap().text.clone()
}

fn answer(ui: &ViewerWindow, answer: CloseAnswer) {
    let question = ui.global::<CloseQuestion>();
    assert!(question.get_open());
    question.invoke_answer(answer);
    settle(ui.window());
}

#[test]
fn both_opening_preferences_are_commands_in_an_empty_window_in_either_language() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _tabs, _, _) = common::tabbed(rtl);
            let changes = Rc::new(RefCell::new(Vec::new()));
            let seen = Rc::clone(&changes);
            ui.global::<Tabs>()
                .on_set_external_tabs(move |on| seen.borrow_mut().push(on));
            for name in ["external-windows", "external-tabs"] {
                let item = wathaeq_slint::palette_items()
                    .into_iter()
                    .find(|item| wathaeq_slint::command_name(item.id) == Some(name))
                    .unwrap();
                let label = if rtl { item.ar } else { item.en };
                assert!(!label.is_empty());
                ui.invoke_command(item.id);
            }
            assert_eq!(*changes.borrow(), [false, true]);
            let _ = ui.hide();
        }
    });
}

#[test]
fn external_opens_select_existing_tabs_without_losing_edits() {
    on_ui_thread(|| {
        let folder = Folder::new("external");
        let (ui, tabs, _, _) = common::tabbed(false);
        let first = folder.form("first.pdf");
        tabs.open_external(first.clone());
        settle(ui.window());
        fill(&ui, "Sara");
        tabs.open_external(folder.book("second.pdf"));
        settle(ui.window());
        assert_eq!(ui.get_pages(), 6);
        assert_eq!(titles(&ui).len(), 2);
        tabs.open_external(first.clone());
        settle(ui.window());
        assert_eq!(tabs.path(), Some(first));
        assert_eq!(titles(&ui).len(), 2);
        assert_eq!(filled(&ui), "Sara");
        assert!(ui.get_dirty());
    });
}

#[test]
fn every_tab_keeps_its_own_changes_and_place() {
    on_ui_thread(|| {
        let folder = Folder::new("own");
        let (ui, tabs, _, _) = common::tabbed(false);
        tabs.open(folder.form("form.pdf"));
        settle(ui.window());
        assert_eq!((ui.get_pages(), titles(&ui).len()), (1, 1));
        fill(&ui, "Sara");

        // What is being typed goes with its file.
        tabs.open(folder.book("book.pdf"));
        settle(ui.window());
        assert_eq!(ui.get_pages(), 6);
        assert!(!ui.get_dirty() && !ui.get_can_undo());
        assert!(!ui.global::<Forms>().get_available());
        assert!(items(&ui)[0].unsaved && !items(&ui)[1].unsaved);
        // Page numbers typed for one file say nothing about another.
        let splitting = ui.global::<Splitting>();
        splitting.set_pages("2-3".into());
        splitting.set_lists("1; 2-3".into());
        ui.invoke_jump(3, 0.);
        ui.set_zoom(0.5);
        settle(ui.window());

        click(ui.window(), "form.pdf, unsaved changes");
        settle(ui.window());
        assert_eq!(
            (ui.get_doc_title().as_str(), ui.get_zoom()),
            ("form.pdf", 0.)
        );
        assert_eq!(filled(&ui), "Sara");
        assert!(splitting.get_pages().is_empty() && splitting.get_lists().is_empty());
        assert!(ui.get_dirty());
        ui.invoke_organize_undo();
        assert_eq!(filled(&ui), "");
        assert!(!items(&ui)[0].unsaved);

        click(ui.window(), "book.pdf");
        settle(ui.window());
        assert_eq!((ui.get_current_page(), ui.get_zoom()), (4, 0.5));
        assert_eq!(splitting.get_pages(), "2-3");
        assert_eq!(splitting.get_lists(), "1; 2-3");

        // The same file is never open twice.
        tabs.open(folder.0.join("form.pdf"));
        settle(ui.window());
        assert_eq!(titles(&ui), ["form.pdf", "book.pdf"]);
        assert_eq!(ui.get_doc_title(), "form.pdf");
        let _ = ui.hide();
    });
}

#[test]
fn the_question_about_images_goes_with_its_tab() {
    on_ui_thread(|| {
        let folder = Folder::new("images");
        let (ui, tabs, _, _) = common::tabbed(false);
        let (form, book) = (folder.form("form.pdf"), folder.book("book.pdf"));
        tabs.open(form.clone());
        tabs.open(book.clone());
        settle(ui.window());
        assert_eq!(tabs.path(), Some(book));
        let question = ui.global::<ExportQuestion>();
        question.on_taken(|pages, _| pages.row_count() as i32);
        ui.invoke_organize_export_images(0, 72, false, false);
        assert!(question.get_open());

        tabs.select(0);
        settle(ui.window());
        assert!(!question.get_open());
        assert_eq!(tabs.path(), Some(form));
        // Not answered, so nothing was exported.
        assert_eq!(ui.get_status(), "");
        let _ = ui.hide();
    });
}

#[test]
fn closing_the_window_asks_about_every_changed_file() {
    on_ui_thread(|| {
        let folder = Folder::new("close");
        let (ui, tabs, saved, kept) = common::tabbed(false);
        tabs.set_reopen(true);
        for (name, text) in [("a.pdf", "Amal"), ("b.pdf", "Basma")] {
            tabs.open(folder.form(name));
            settle(ui.window());
            fill(&ui, text);
        }
        tabs.open(folder.book("c.pdf"));
        settle(ui.window());
        let all = kept.borrow().clone();
        assert_eq!(all.as_ref().unwrap().0.len(), 3);

        // Staying keeps everything.
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        assert_eq!(ui.get_doc_title(), "a.pdf");
        let question = ui.global::<CloseQuestion>();
        assert_eq!((question.get_number(), question.get_total()), (1, 2));
        assert!(find(ui.window(), "1 of 2").is_some());
        answer(&ui, CloseAnswer::Cancel);
        assert!(ui.window().is_visible());
        assert_eq!((filled(&ui).as_str(), titles(&ui).len()), ("Amal", 3));

        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        answer(&ui, CloseAnswer::Save);
        wait_until("second question", || {
            ui.global::<CloseQuestion>().get_open()
        });
        assert!(ui.window().is_visible());
        assert_eq!(ui.get_doc_title(), "b.pdf");
        settle(ui.window());
        assert!(find(ui.window(), "2 of 2").is_some());
        answer(&ui, CloseAnswer::Discard);
        wait_until("closed window", || !ui.window().is_visible());
        let saved = saved.borrow();
        assert_eq!(saved.len(), 1);
        assert_eq!(
            (saved[0].0.as_str(), name_in(&saved[0].1).as_str()),
            ("a.pdf", "Amal")
        );
        // A file closed on the way out still comes back the next time.
        assert_eq!(kept.borrow().as_ref().unwrap().0, all.unwrap().0);
    });
}

#[test]
fn a_changed_tab_asks_before_it_closes() {
    on_ui_thread(|| {
        let folder = Folder::new("tab");
        let (ui, tabs, saved, _) = common::tabbed(false);
        tabs.open(folder.form("a.pdf"));
        settle(ui.window());
        fill(&ui, "Amal");
        tabs.open(folder.book("b.pdf"));
        settle(ui.window());

        click(ui.window(), "Close a.pdf");
        settle(ui.window());
        assert_eq!(ui.get_doc_title(), "a.pdf");
        let asked = ui.get_close_question();
        assert!(asked.contains("before closing the tab?"), "{asked}");
        answer(&ui, CloseAnswer::Cancel);
        assert_eq!(titles(&ui), ["a.pdf", "b.pdf"]);
        tabs.close(0);
        settle(ui.window());
        answer(&ui, CloseAnswer::Save);
        assert_eq!(titles(&ui), ["b.pdf"]);
        assert_eq!(name_in(&saved.borrow()[0].1), "Amal");
        assert_eq!((ui.get_doc_title().as_str(), ui.get_pages()), ("b.pdf", 6));

        // The last one leaves an empty window that can open files again.
        tabs.close(0);
        settle(ui.window());
        assert!(ui.window().is_visible());
        assert_eq!((ui.get_pages(), ui.get_doc_title().as_str()), (0, ""));
        assert!(!ui.get_can_save() && !ui.get_dirty());
        ui.invoke_organize_save(false, false);
        assert_eq!(saved.borrow().len(), 1);
        ui.invoke_open_document(folder.0.join("b.pdf").to_str().unwrap().into());
        settle(ui.window());
        assert_eq!(ui.get_pages(), 6);
        assert_eq!(ui.global::<Markup>().get_question(), "");
        let _ = ui.hide();
    });
}

/// Asked while closing, a save that could not read all of the file keeps the window or the tab
/// open once, with the line that says so.
#[test]
fn what_a_save_could_not_read_is_said_before_the_file_closes() {
    // The text in the content of each page never ends.
    let bytes = || common::cropped(&["line a", "line b", "line c"], "", "(never closed");
    let change = |ui: &ViewerWindow| {
        ui.invoke_organize_delete_page(1);
        settle(ui.window());
        assert!(ui.get_dirty());
    };
    let save = |ui: &ViewerWindow| {
        ui.set_save_compact(true);
        answer(ui, CloseAnswer::Save);
        // A window that closes does so a moment later.
        std::thread::sleep(std::time::Duration::from_millis(100));
        settle(ui.window());
        assert!(ui.window().is_visible() && !ui.get_dirty());
        assert!(!ui.global::<CloseQuestion>().get_open());
        assert_eq!(ui.get_error_text(), "");
        let said = ui.get_status();
        assert!(said.contains("Part of it couldn't be read"), "{said}");
    };
    let close = |ui: &ViewerWindow| {
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
    };
    on_ui_thread(move || {
        let (ui, saved) = common::window(bytes(), "a.pdf", false);
        change(&ui);
        close(&ui);
        save(&ui);
        assert_eq!(saved.borrow().len(), 1);
        close(&ui);
        assert!(!ui.window().is_visible());

        let folder = Folder::new("unread");
        let (ui, tabs, saved, _) = common::tabbed(false);
        for name in ["a.pdf", "b.pdf", "c.pdf"] {
            tabs.open(folder.file(name, &bytes()));
            settle(ui.window());
            change(&ui);
        }
        // One tab of several.
        tabs.close(2);
        settle(ui.window());
        save(&ui);
        assert_eq!(titles(&ui), ["a.pdf", "b.pdf", "c.pdf"]);
        // Another tab may come before the line is read. It is there again on the way back, until
        // the file changes.
        let said = ui.get_status();
        let and_back = || {
            tabs.select(0);
            settle(ui.window());
            assert!(!ui.get_status().contains("couldn't be read"));
            tabs.select(2);
            settle(ui.window());
        };
        and_back();
        assert_eq!(ui.get_status(), said);
        change(&ui);
        and_back();
        assert!(!ui.get_status().contains("couldn't be read"));
        ui.invoke_organize_undo();
        settle(ui.window());
        assert!(!ui.get_dirty());
        tabs.close(2);
        settle(ui.window());
        assert!(!ui.global::<CloseQuestion>().get_open());
        assert_eq!(titles(&ui), ["a.pdf", "b.pdf"]);
        // The whole window says it about each file.
        for _ in 0..2 {
            close(&ui);
            save(&ui);
        }
        assert_eq!(saved.borrow().len(), 3);
        close(&ui);
        assert!(!ui.window().is_visible());
    });
}

#[test]
fn a_tab_on_a_missing_drive_waits_for_it() {
    on_ui_thread(|| {
        let folder = Folder::new("drive");
        let book = folder.book("book.pdf");
        let drive = if cfg!(windows) {
            let mut letters = ('D'..='Z').rev().map(|c| PathBuf::from(format!("{c}:\\")));
            letters.find(|root| root.metadata().is_err()).unwrap()
        } else {
            PathBuf::from("/media/wathaeq-no-such-drive")
        };
        let away = drive.join("away.pdf");
        let (ui, tabs, _, kept) = common::tabbed(false);
        tabs.restore(vec![away.clone(), book.clone()], 0);
        settle(ui.window());
        // The other file shows, and the window says what is wrong with this one.
        assert_eq!(titles(&ui), ["away.pdf", "book.pdf"]);
        assert_eq!(ui.global::<Tabs>().get_current(), 1);
        assert!(ui.get_error_text().contains("away.pdf"));
        ui.global::<Tabs>().invoke_set_reopen(true);
        assert_eq!(*kept.borrow(), Some((vec![away, book], 1)));
        tabs.select(0);
        assert_eq!(titles(&ui), ["away.pdf", "book.pdf"]);
        assert_eq!(ui.global::<Tabs>().get_current(), 1);
        let _ = ui.hide();

        // Every file is tried before the window stays empty.
        let (away, book) = (drive.join("away.pdf"), folder.0.join("book.pdf"));
        let (ui, tabs, _, _) = common::tabbed(false);
        tabs.restore(vec![book, away, folder.0.join("deleted.pdf")], 1);
        settle(ui.window());
        assert_eq!(titles(&ui), ["book.pdf", "away.pdf"]);
        assert_eq!(ui.global::<Tabs>().get_current(), 0);
        let _ = ui.hide();
    });
}

#[test]
fn a_failed_update_keeps_the_files_for_the_next_time() {
    on_ui_thread(|| {
        let folder = Folder::new("failed-update");
        let (book, form) = (folder.book("book.pdf"), folder.form("form.pdf"));
        let more = folder.book("more.pdf");
        let files = vec![book.clone(), form.clone()];
        let lost = "Some documents could not be reopened after the update.";

        // Nothing came back from the update.
        let (ui, tabs, _, kept) = common::tabbed(false);
        tabs.set_reopen(true);
        after_update(&ui, &tabs, None, true, Some((files.clone(), 1)));
        settle(ui.window());
        assert_eq!(titles(&ui), ["book.pdf", "form.pdf"]);
        assert_eq!(ui.global::<Tabs>().get_current(), 1);
        assert_eq!(ui.get_error_text(), lost);
        tabs.open(more.clone());
        let all = vec![book.clone(), form.clone(), more];
        assert_eq!(*kept.borrow(), Some((all, 2)));
        let _ = ui.hide();

        // One file came back without the others.
        let (ui, tabs, _, kept) = common::tabbed(false);
        let back = (form.clone(), " tabs-lost next-time".to_string());
        after_update(&ui, &tabs, Some(back), false, Some((files.clone(), 0)));
        settle(ui.window());
        assert_eq!(titles(&ui), ["form.pdf", "book.pdf"]);
        assert_eq!(ui.global::<Tabs>().get_current(), 0);
        assert_eq!(*kept.borrow(), Some((vec![form.clone(), book], 0)));
        let _ = ui.hide();

        // The list of another window stays its own.
        let (ui, tabs, _, kept) = common::tabbed(false);
        let back = (form, " tabs-lost".to_string());
        after_update(&ui, &tabs, Some(back), false, Some((files, 0)));
        settle(ui.window());
        assert_eq!(titles(&ui), ["form.pdf"]);
        assert!(kept.borrow().is_none());
        let _ = ui.hide();
    });
}

/// The line about the files whose drive has not answered.
fn waiting(ui: &ViewerWindow) -> SharedString {
    ui.global::<Waiting>().get_text()
}

/// Drives that answer, except for the file `slow` as long as the flag is not set.
fn drives(tabs: &TabSet, slow: PathBuf) -> (Arc<AtomicBool>, Arc<Mutex<Vec<PathBuf>>>) {
    let (awake, asked) = (
        Arc::<AtomicBool>::default(),
        Arc::<Mutex<Vec<_>>>::default(),
    );
    let (flag, list) = (Arc::clone(&awake), Arc::clone(&asked));
    tabs.set_drives(move |path| {
        list.lock().unwrap().push(path.to_path_buf());
        while path == slow && !flag.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        DriveAnswer {
            real: path.canonicalize().ok(),
            ..DriveAnswer::default()
        }
    });
    (awake, asked)
}

#[test]
fn a_new_file_opens_while_the_drive_of_an_open_one_is_gone() {
    on_ui_thread(|| {
        let folder = Folder::new("gone-drive");
        let (book, form) = (folder.book("book.pdf"), folder.form("form.pdf"));
        let (ui, tabs, _, _) = common::tabbed(false);
        tabs.open(book.clone());
        let (_, asked) = drives(&tabs, book.clone());
        tabs.open(form.clone());
        settle(ui.window());
        assert_eq!(titles(&ui), ["book.pdf", "form.pdf"]);
        assert_eq!(ui.global::<Tabs>().get_current(), 1);
        // The tab that is open already shows, and so does the other one.
        tabs.open(book);
        assert_eq!(ui.global::<Tabs>().get_current(), 0);
        std::fs::create_dir(folder.0.join("inside")).unwrap();
        tabs.open(folder.0.join("inside").join("..").join("form.pdf"));
        assert_eq!(ui.global::<Tabs>().get_current(), 1);
        assert_eq!(titles(&ui).len(), 2);
        let asked = asked.lock().unwrap();
        assert!(
            asked.iter().all(|path| path.ends_with("form.pdf")),
            "{asked:?}"
        );
        let _ = ui.hide();
    });
}

#[test]
fn a_drive_that_is_slow_does_not_hold_up_the_window() {
    on_ui_thread(|| {
        let folder = Folder::new("slow-drive");
        let (book, form) = (folder.book("book.pdf"), folder.form("form.pdf"));
        for rtl in [false, true] {
            let (ui, tabs, _, _) = common::tabbed(rtl);
            let current = || ui.global::<Tabs>().get_current();
            let (awake, _) = drives(&tabs, book.clone());
            tabs.restore(vec![book.clone(), form.clone()], 0);
            settle(ui.window());
            assert_eq!(titles(&ui), ["book.pdf", "form.pdf"]);
            assert_eq!(current(), 1);
            assert!(ui.get_error_text().contains("book.pdf"));

            // Who chooses another file meanwhile stays there.
            tabs.select(0);
            assert!(waiting(&ui).contains("book.pdf"));
            assert_eq!(current(), 1);
            tabs.select(1);
            assert_eq!(waiting(&ui), "");
            tabs.select(0);
            awake.store(true, Ordering::SeqCst);
            wait_until("answer of the drive", || current() == 0);
            assert_eq!(
                (ui.get_status(), ui.get_error_text()),
                ("".into(), "".into())
            );
            assert!(ui.get_pages() > 0);
            let _ = ui.hide();

            // Of files that are chosen together none is lost, and the last one shows.
            let (ui, tabs, _, _) = common::tabbed(rtl);
            let (awake, _) = drives(&tabs, book.clone());
            tabs.open(book.clone());
            assert!(waiting(&ui).contains("book.pdf"));
            tabs.open(form.clone());
            assert_eq!(titles(&ui), ["form.pdf"]);
            awake.store(true, Ordering::SeqCst);
            wait_until("tab", || items(&ui).len() == 2);
            assert_eq!(ui.global::<Tabs>().get_current(), 0);
            tabs.select(1);
            assert_eq!(ui.global::<Tabs>().get_current(), 1);
            assert!(ui.get_error_text().is_empty() && ui.get_pages() > 0);
            let _ = ui.hide();

            // Alone in the window, it shows as soon as the drive answers.
            let (ui, tabs, _, _) = common::tabbed(rtl);
            let (awake, _) = drives(&tabs, book.clone());
            tabs.restore(vec![book.clone()], 0);
            assert_eq!(ui.global::<Tabs>().get_current(), -1);
            assert!(waiting(&ui).contains("book.pdf"));
            awake.store(true, Ordering::SeqCst);
            wait_until("file", || ui.global::<Tabs>().get_current() == 0);
            assert_eq!(ui.get_error_text(), "");
            let _ = ui.hide();
        }
    });
}

#[test]
fn changes_of_a_file_on_a_lost_drive_can_be_saved_elsewhere() {
    on_ui_thread(|| {
        let folder = Folder::new("lost-drive");
        let (ui, tabs, kept_out) = saving(Limits::attachment());
        let (lost, other) = (folder.form("far/a.pdf"), folder.book("b.pdf"));
        tabs.open(other.clone());
        tabs.open(lost.clone());
        settle(ui.window());
        let _gone = silence(&folder.0.join("far"));
        fill(&ui, "Amal");
        let start = std::time::Instant::now();
        let safe = folder.0.join("safe.pdf");
        tabs.save_as(&lost, safe.clone());
        settle(ui.window());
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(ui.get_error_text(), "");
        assert_eq!(name_in(&std::fs::read(&safe).unwrap()), "Amal");
        assert_eq!(*kept_out.borrow(), [other]);
        assert_eq!(titles(&ui), ["b.pdf", "safe.pdf"]);
        let _ = ui.hide();
    });
}

/// The window of the system lies over this one and belongs to it. Asked to close, this one stays
/// without a question under it, and asks or closes once the other one is gone.
#[test]
fn the_window_stays_while_the_system_asks_for_a_place_or_a_file() {
    on_ui_thread(|| {
        let folder = Folder::new("asks");
        let path = folder.form("a.pdf");
        // Whether it asks where to save, whether there are changes, and whether a place is chosen.
        for (saves, changes, chosen) in [
            (true, false, false),
            (true, false, true),
            (true, true, false),
            (true, true, true),
            (false, false, false),
            (false, true, false),
        ] {
            let case = format!("saves {saves}, changes {changes}, chosen {chosen}");
            let (ui, tabs, _) = saving(Limits::attachment());
            tabs.open(path.clone());
            settle(ui.window());
            if changes {
                fill(&ui, "Amal");
                ui.invoke_finish_typing();
                settle(ui.window());
            }
            assert_eq!(ui.get_dirty(), changes, "{case}");
            let question = ui.global::<CloseQuestion>();
            let asks = |count| {
                if saves {
                    question.set_asks_place(count);
                } else {
                    question.set_asks_file(count);
                }
            };
            let close = || {
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                settle(ui.window());
            };
            asks(1);
            for (rtl, line) in [
                (false, "Finish in the file window first."),
                (true, "أكمل في نافذة الملفات أولًا."),
            ] {
                ui.set_rtl(rtl);
                close();
                assert!(ui.window().is_visible() && !question.get_open(), "{case}");
                // It says what it waits for.
                assert_eq!(ui.get_error_text(), line, "{case}");
                assert!(find(ui.window(), line).is_some(), "{case}");
            }
            ui.set_rtl(false);
            asks(0);
            file_window_closed(&ui);
            assert_eq!(ui.get_error_text(), "", "{case}");
            if chosen {
                let to = folder.0.join(format!("saved-{changes}.pdf"));
                tabs.save_as(&path, to.clone());
                settle(ui.window());
                assert_eq!(ui.get_error_text(), "", "{case}");
                assert!(to.exists() && !ui.get_dirty(), "{case}");
            }
            close();
            let is_asked = changes && !chosen;
            assert_eq!(question.get_open(), is_asked, "{case}");
            assert_eq!(ui.window().is_visible(), is_asked, "{case}");
            if is_asked {
                answer(&ui, CloseAnswer::Discard);
                wait_until("end of the window", || !ui.window().is_visible());
            }
        }
    });
}

/// The window goes on while a save waits, and saves once the drive answers or is given up.
#[test]
fn a_save_waits_for_its_drive_beside_the_window() {
    on_ui_thread(|| {
        let folder = Folder::new("slow-save");
        let (ui, tabs, _) = saving(Limits::attachment());
        let (slow, other) = (folder.form("far/a.pdf"), folder.book("b.pdf"));
        tabs.open(other);
        tabs.open(slow.clone());
        settle(ui.window());
        let soon = std::time::Duration::from_millis(900);

        // A plain save, on a drive that wakes up.
        let gone = silence(&folder.0.join("far"));
        fill(&ui, "Amal");
        let start = std::time::Instant::now();
        ui.invoke_organize_save(false, false);
        assert!(start.elapsed() < soon);
        let made = folder.0.join("far").join("a.edited.pdf");
        assert!(ui.get_status().contains("has not answered yet"));
        assert!(ui.get_dirty() && !made.exists());
        drop(gone);
        wait_until("saved file", || !ui.get_dirty());
        assert_eq!(name_in(&std::fs::read(&made).unwrap()), "Amal");
        assert_eq!(ui.get_error_text(), "");

        // Save As, to a drive that wakes up.
        let gone = silence(&folder.0.join("far"));
        let chosen = folder.0.join("far").join("c.pdf");
        let start = std::time::Instant::now();
        tabs.save_as(&slow, chosen.clone());
        assert!(start.elapsed() < soon && !chosen.exists());
        drop(gone);
        wait_until("chosen file", || chosen.exists());
        assert_eq!(titles(&ui), ["b.pdf", "c.pdf"]);

        // Another file shows for a while.
        std::fs::remove_file(&chosen).unwrap();
        let gone = silence(&folder.0.join("far"));
        ui.invoke_organize_save(false, false);
        tabs.select(0);
        tabs.select(1);
        drop(gone);
        wait_until("file after coming back", || chosen.exists());
        assert_eq!(ui.get_error_text(), "");

        // It still shows when the drive answers. Neither of the two is saved.
        std::fs::remove_file(&chosen).unwrap();
        let gone = silence(&folder.0.join("far"));
        ui.invoke_organize_save(false, false);
        tabs.select(0);
        drop(gone);
        wait_until("line", || ui.get_error_text().contains("Nothing was saved"));
        assert!(!chosen.exists() && !folder.0.join("b.edited.pdf").exists());

        // Closing does not wait either: the window stays, and says why.
        tabs.select(1);
        settle(ui.window());
        let gone = silence(&folder.0.join("far"));
        let start = std::time::Instant::now();
        assert!(!ui.invoke_save_answered(false, false));
        assert!(start.elapsed() < soon);
        assert!(ui.get_error_text().contains("has not answered yet"));
        drop(gone);
        wait_until("save", || ui.invoke_save_answered(false, false));
        assert!(chosen.exists());
        let _ = ui.hide();
    });
}

#[test]
fn nothing_closes_while_a_save_waits_for_its_drive() {
    on_ui_thread(|| {
        let folder = Folder::new("close-save");
        let (ui, tabs, _) = saving(Limits::attachment());
        let near = folder.form("a.pdf");
        std::fs::create_dir(folder.0.join("far")).unwrap();
        tabs.open(near.clone());
        settle(ui.window());

        // Nothing was changed, so closing would ask nothing.
        let gone = silence(&folder.0.join("far"));
        let chosen = folder.0.join("far").join("c.pdf");
        tabs.save_as(&near, chosen.clone());
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        assert!(ui.window().is_visible());
        assert!(ui.get_error_text().contains("nothing was closed"));
        ui.set_error_text("".into());
        tabs.close(0);
        assert_eq!(titles(&ui).len(), 1);
        assert!(ui.get_error_text().contains("nothing was closed"));
        drop(gone);
        wait_until("chosen file", || chosen.exists());
        assert_eq!(ui.get_error_text(), "");
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        wait_until("closed window", || !ui.window().is_visible());
    });
}

#[test]
fn typing_goes_on_when_the_drive_answers() {
    on_ui_thread(|| {
        let folder = Folder::new("type-save");
        let (ui, tabs, _) = saving(Limits::attachment());
        tabs.open(folder.form("far/a.pdf"));
        settle(ui.window());
        fill(&ui, "Amal");
        let gone = silence(&folder.0.join("far"));
        ui.invoke_organize_save(false, false);
        fill(&ui, "Basma");
        let draft = ui.global::<Forms>().get_draft();
        assert!(draft.contains("Basma"));
        drop(gone);
        let made = folder.0.join("far").join("a.edited.pdf");
        wait_until("saved file", || made.exists());
        // What was typed at the time of the save is in the file, and the rest is still there.
        assert_eq!(name_in(&std::fs::read(&made).unwrap()), "Amal");
        assert_eq!(ui.global::<Forms>().get_draft(), draft);
        assert!(!ui.get_dirty());
        assert!(!ui.invoke_finish_typing());
        assert!(ui.get_dirty());
        assert_eq!(filled(&ui), draft.as_str());

        // A change that was finished before the drive answered is in the file.
        let gone = silence(&folder.0.join("far"));
        ui.invoke_organize_save(false, false);
        fill(&ui, "Dana");
        assert!(!ui.invoke_finish_typing());
        let now = filled(&ui);
        drop(gone);
        wait_until("second save", || !ui.get_dirty());
        assert_eq!(name_in(&std::fs::read(&made).unwrap()), now);
        let _ = ui.hide();
    });
}

#[test]
fn a_chosen_file_that_waits_is_neither_replaced_nor_saved_twice() {
    on_ui_thread(|| {
        let folder = Folder::new("twice");
        let (ui, tabs, _) = saving(Limits::attachment());
        let (a, b) = (folder.form("a.pdf"), folder.book("b.pdf"));
        let far = folder.0.join("far");
        std::fs::create_dir(&far).unwrap();
        tabs.open(b.clone());
        tabs.open(a.clone());
        settle(ui.window());

        // A file that came during the wait.
        let gone = silence(&far);
        let there = far.join("there.pdf");
        tabs.save_as(&a, there.clone());
        std::fs::write(&there, b"keep").unwrap();
        drop(gone);
        wait_until("line", || ui.get_error_text().contains("not replaced"));
        assert_eq!(std::fs::read(&there).unwrap(), b"keep");
        ui.set_error_text("".into());

        // Two files to the same name: the second one hears why not.
        let gone = silence(&far);
        let same = far.join("same.pdf");
        tabs.save_as(&a, same.clone());
        tabs.select(0);
        tabs.save_as(&b, same.clone());
        assert!(ui.get_error_text().contains("Choose another name"));
        ui.set_error_text("".into());
        tabs.select(1);

        // Another name chosen for the first one: only that is made.
        let other = folder.0.join("other.pdf");
        tabs.save_as(&a, other.clone());
        assert!(other.exists());
        assert_eq!(titles(&ui), ["b.pdf", "other.pdf"]);
        assert_eq!(ui.global::<Tabs>().get_saves_waiting(), 0);
        drop(gone);
        let start = std::time::Instant::now();
        wait_until("end of the wait", || start.elapsed().as_millis() > 300);
        assert!(!same.exists());
        assert_eq!(ui.get_error_text(), "");

        // A second choice that fails leaves the first one waiting.
        let gone = silence(&far);
        let first = far.join("first.pdf");
        tabs.save_as(&other, first.clone());
        tabs.save_as(&other, folder.0.join("none").join("c.pdf"));
        assert_eq!(ui.get_error_text(), "Save failed");
        assert_eq!(ui.global::<Tabs>().get_saves_waiting(), 1);
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        assert!(ui.window().is_visible());
        drop(gone);
        wait_until("first choice", || first.exists());
        assert_eq!(titles(&ui), ["b.pdf", "first.pdf"]);

        // Of two that wait, the tab is the last one.
        let gone = silence(&far);
        let last = far.join("last.pdf");
        tabs.save_as(&first, far.join("before.pdf"));
        tabs.save_as(&first, last.clone());
        drop(gone);
        wait_until("both", || ui.global::<Tabs>().get_saves_waiting() == 0);
        assert!(last.exists());
        assert_eq!(titles(&ui), ["b.pdf", "last.pdf"]);
        let _ = ui.hide();
    });
}

#[test]
fn a_file_of_the_last_time_that_is_open_by_another_name_shows_once() {
    on_ui_thread(|| {
        let folder = Folder::new("two-names");
        let (book, form) = (folder.book("book.pdf"), folder.form("form.pdf"));
        std::fs::create_dir(folder.0.join("inside")).unwrap();
        let other = folder.0.join("inside").join("..").join("book.pdf");
        let (ui, tabs, _, _) = common::tabbed(false);
        tabs.restore(vec![book, form, other], 0);
        settle(ui.window());
        tabs.select(1);
        tabs.select(2);
        assert_eq!(titles(&ui), ["book.pdf", "form.pdf"]);
        assert_eq!(ui.global::<Tabs>().get_current(), 0);
        let _ = ui.hide();
    });
}

#[test]
fn the_last_files_come_back_without_the_ones_that_are_gone() {
    on_ui_thread(|| {
        let folder = Folder::new("back");
        let (book, form) = (folder.book("book.pdf"), folder.form("form.pdf"));
        let gone = folder.0.join("gone.pdf");
        let (ui, tabs, _, kept) = common::tabbed(false);
        tabs.restore(vec![book.clone(), gone, form.clone()], 1);
        settle(ui.window());
        assert_eq!(titles(&ui), ["book.pdf", "form.pdf"]);
        assert_eq!(ui.get_doc_title(), "form.pdf");
        assert!(ui.get_error_text().contains("gone.pdf"));

        // Kept only while the person wants it.
        assert!(kept.borrow().is_none());
        ui.global::<Tabs>().invoke_set_reopen(true);
        assert_eq!(*kept.borrow(), Some((vec![book, form], 1)));
        ui.global::<Tabs>().invoke_set_reopen(false);
        assert!(kept.borrow().is_none());
        let _ = ui.hide();
    });
}

#[test]
fn tabs_start_on_the_right_in_arabic_and_twins_say_their_folder() {
    on_ui_thread(|| {
        let folder = Folder::new("sides");
        for rtl in [true, false] {
            let (ui, tabs, _, _) = common::tabbed(rtl);
            tabs.open(folder.book("one.pdf"));
            tabs.open(folder.book("two.pdf"));
            settle(ui.window());
            let x = |label| find(ui.window(), label).unwrap().0;
            assert_eq!(x("one.pdf") > x("two.pdf"), rtl);
            tabs.open(folder.book("old/one.pdf"));
            settle(ui.window());
            let names = titles(&ui);
            assert!(names[2].contains("old") && names[0] != names[2]);
            assert_eq!(names[1], "two.pdf");
            let _ = ui.hide();
        }
    });
}

/// `retina-{ar,en}-tabs{,-list}-{dark,light}.png`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        let samples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/samples");
        let folder = Folder::new("shots");
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let names = if rtl {
                ["استمارة.pdf", "فن الخط.pdf", "عقد.pdf"]
            } else {
                ["Registration.pdf", "Calligraphy.pdf", "Agreement.pdf"]
            };
            let agreement = samples.join(format!("agreement-{lang}.pdf"));
            let agreement = std::fs::read(agreement).unwrap();
            let (ui, tabs, _, _) = common::tabbed(rtl);
            tabs.open(folder.file(names[0], &sample_form::bytes(rtl, 0)));
            settle(ui.window());
            let forms = ui.global::<Forms>();
            forms.invoke_focus(0);
            settle(ui.window());
            common::type_text(ui.window(), if rtl { "سارة" } else { "Sara" });
            tabs.open(folder.file(names[1], &sample_book::bytes(rtl, 6, "")));
            tabs.open(folder.file(names[2], &agreement));
            settle(ui.window());
            ui.global::<Tabs>().set_can_save_as(true);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            for part in ["", "-list"] {
                for (theme, dark) in [("dark", true), ("light", false)] {
                    ui.set_dark(dark);
                    paper.set_choice(if dark { 1 } else { -1 });
                    let name = format!("retina-{lang}-tabs{part}-{theme}.png");
                    picture(&ui, &dir.join(name));
                }
                if part.is_empty() {
                    let all = if rtl {
                        "كل الملفات المفتوحة"
                    } else {
                        "All open files"
                    };
                    click(ui.window(), all);
                }
            }
            let _ = ui.hide();
        }
    });
}

/// The question is about one file. It must never be answered for another one.
#[test]
fn the_close_question_never_answers_for_another_tab() {
    on_ui_thread(|| {
        let folder = Folder::new("question");
        let (ui, tabs, saved, _) = common::tabbed(false);
        for (name, text) in [("a.pdf", "Amal"), ("b.pdf", "Basma")] {
            tabs.open(folder.form(name));
            settle(ui.window());
            fill(&ui, text);
        }
        // Ask about b.pdf, then go to a.pdf while the question is there.
        tabs.close(1);
        settle(ui.window());
        let question = ui.global::<CloseQuestion>();
        assert!(question.get_open());
        assert_eq!(ui.get_doc_title(), "b.pdf");
        tabs.select(0);
        settle(ui.window());

        // Either the question went away, or its own file is still the one that shows.
        assert!(
            !question.get_open() || ui.get_doc_title() == "b.pdf",
            "the question about b.pdf is shown over {}",
            ui.get_doc_title()
        );
        if question.get_open() {
            answer(&ui, CloseAnswer::Discard);
        }
        // Whatever was answered, a.pdf and what was typed in it are still there.
        let a = items(&ui).into_iter().find(|t| t.title == "a.pdf");
        assert!(a.is_some_and(|t| t.unsaved), "a.pdf lost its changes");
        assert!(saved.borrow().is_empty());
        let _ = ui.hide();
    });
}

/// Closes the first tab, whose changes are not saved, and looks at the question.
fn ask_about(ui: &ViewerWindow, tabs: &Rc<TabSet>, asked: &str) {
    tabs.close(0);
    settle(ui.window());
    assert!(ui.get_unsaved_open());
    assert!(find(ui.window(), asked).is_some(), "no question {asked:?}");
}

/// Keep editing goes back to what was typed in, also when the value there is refused.
#[test]
fn the_question_names_the_file_and_gives_the_keys_back() {
    on_ui_thread(|| {
        let folder = Folder::new("names");
        let long = format!("{}2026.pdf", "a very long name of a contract ".repeat(3));
        for name in [long.as_str(), "عقد 2026 (final).pdf"] {
            let (ui, tabs, saved, _) = common::tabbed(false);
            tabs.open(folder.form(name));
            settle(ui.window());
            fill(&ui, "Ama");
            settle(ui.window());
            let short = maktab_kit::names::short(name);
            assert!(short.ends_with(".pdf"));
            let asked =
                format!("Save changes to “\u{2068}{short}\u{2069}” before closing the tab?");
            ask_about(&ui, &tabs, &asked);
            common::key(ui.window(), Key::Escape);
            settle(ui.window());
            assert!(!ui.get_unsaved_open() && titles(&ui).len() == 1);
            common::type_text(ui.window(), "l");
            ask_about(&ui, &tabs, &asked);
            common::key(ui.window(), Key::Return);
            settle(ui.window());
            assert!(titles(&ui).is_empty());
            assert_eq!(name_in(&saved.borrow()[0].1), "Amal");
            let _ = ui.hide();
        }
    });
}

/// The place of the tab changes while its question is open. The answer is still about its file.
#[test]
fn an_answer_reaches_its_own_file_after_a_tab_before_it_went() {
    on_ui_thread(|| {
        let folder = Folder::new("moved");
        let (ui, tabs, _, _) = common::tabbed(false);
        tabs.open(folder.book("a.pdf"));
        for (name, text) in [("b.pdf", "Basma"), ("c.pdf", "Celine")] {
            tabs.open(folder.form(name));
            settle(ui.window());
            fill(&ui, text);
        }
        tabs.close(1);
        settle(ui.window());
        let question = ui.global::<CloseQuestion>();
        assert!(ui.get_close_question().contains("b.pdf"));
        // One tab is asked about alone.
        assert_eq!(question.get_total(), 0);
        tabs.close(0);
        settle(ui.window());
        assert!(question.get_open() && ui.get_close_question().contains("b.pdf"));
        answer(&ui, CloseAnswer::Discard);
        assert_eq!(titles(&ui), ["c.pdf"]);
        assert!(items(&ui)[0].unsaved);
        let _ = ui.hide();
    });
}

#[test]
fn a_file_closed_without_saving_still_comes_back() {
    on_ui_thread(|| {
        let folder = Folder::new("discard");
        let (ui, tabs, _, kept) = common::tabbed(false);
        tabs.set_reopen(true);
        let (book, form) = (folder.book("book.pdf"), folder.form("form.pdf"));
        tabs.open(book.clone());
        tabs.open(form.clone());
        settle(ui.window());
        // The changed file is the one that is showing.
        fill(&ui, "Amal");
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        answer(&ui, CloseAnswer::Discard);
        wait_until("closed window", || !ui.window().is_visible());
        assert_eq!(kept.borrow().as_ref().unwrap().0, [book, form]);
    });
}

/// Files in the merge queue are not in the document yet, and saving leaves them out.
#[test]
fn a_merge_queue_is_asked_about_before_it_goes() {
    on_ui_thread(|| {
        let folder = Folder::new("queue");
        let (ui, tabs, saved, _) = common::tabbed(false);
        let more = folder.book("more.pdf");
        tabs.open(folder.book("a.pdf"));
        settle(ui.window());
        tabs.add_files(vec![more], "", None);
        assert_eq!(ui.get_merge_sources().row_count(), 1);
        tabs.open(folder.book("b.pdf"));
        settle(ui.window());
        let question = ui.global::<CloseQuestion>();

        // The tab alone, and then the window.
        for tab in [true, false] {
            if tab {
                tabs.close(0);
            } else {
                tabs.select(1);
                ui.window().dispatch_event(WindowEvent::CloseRequested);
            }
            settle(ui.window());
            assert_eq!(ui.get_doc_title(), "a.pdf");
            assert!(question.get_open() && question.get_unapplied());
            assert_eq!(
                ui.get_close_question(),
                "Something you entered or chose is not in the document yet. Close anyway?"
            );
            answer(&ui, CloseAnswer::Cancel);
            assert_eq!(titles(&ui), ["a.pdf", "b.pdf"]);
            assert_eq!(ui.get_merge_sources().row_count(), 1);
        }
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        answer(&ui, CloseAnswer::Discard);
        wait_until("closed window", || !ui.window().is_visible());
        assert!(saved.borrow().is_empty());
    });
}

/// `open_session` is how a window starts with a file that was double-clicked in its folder.
#[test]
fn a_window_for_one_file_leaves_the_remembered_files_alone() {
    on_ui_thread(|| {
        let folder = Folder::new("own-window");
        let (ui, tabs, _, kept) = common::tabbed(false);
        tabs.set_reopen(true);
        let path = folder.book("clicked.pdf");
        let session = wathaeq_slint::Session::open_with_limits(
            std::fs::read(&path).unwrap(),
            Limits::attachment(),
            "clicked.pdf".into(),
        )
        .unwrap();
        // The list on disk belongs to the window with the other files. `None` here means that
        // this window never wrote over it.
        tabs.open_session(path, session);
        settle(ui.window());
        assert!(kept.borrow().is_none(), "{:?}", kept.borrow());
        let _ = ui.hide();
    });
}

/// What was typed, ticked or drawn for a file goes with its tab, also with the last one. A text
/// that stays in the window for the next file is asked about with the last tab only.
#[test]
fn what_is_not_applied_is_asked_about_before_its_tab_closes() {
    on_ui_thread(|| {
        let kinds = [
            "nothing",
            "panel",
            "password",
            "limits",
            "pages",
            "signature",
            "watermark",
        ];
        for (kind, several) in kinds.into_iter().flat_map(|k| [(k, true), (k, false)]) {
            let folder = Folder::new("values");
            let (ui, tabs, _, _) = common::tabbed(false);
            tabs.set_parts_writer(Arc::new(NoFiles));
            if several {
                tabs.open(folder.form("other.pdf"));
            }
            tabs.open(folder.book("book.pdf"));
            settle(ui.window());
            let mine = usize::from(several);
            let panel = ui.global::<Protecting>();
            let pad = ui.global::<Signing>();
            match kind {
                "panel" | "password" | "limits" => ui.invoke_run_command("password".into()),
                "pages" => ui.invoke_run_command("split".into()),
                "signature" => pad.invoke_start(),
                "watermark" => ui.set_watermark_text("Draft 7".into()),
                _ => {}
            }
            settle(ui.window());
            match kind {
                // The first field has the keyboard.
                "password" => {
                    common::type_text(ui.window(), "abc");
                    assert_eq!(panel.get_password(), "abc");
                }
                "limits" => panel.set_copy(false),
                "pages" => {
                    common::type_text(ui.window(), "2-3");
                    assert_eq!(ui.global::<Splitting>().get_pages(), "2-3");
                }
                "signature" => {
                    for (step, x) in [(0, 10.), (1, 40.), (2, 90.)] {
                        pad.invoke_pen(step, x, 20.);
                    }
                }
                _ => {}
            }
            let asks = match kind {
                "nothing" | "panel" => false,
                "watermark" => !several,
                _ => true,
            };
            let question = ui.global::<CloseQuestion>();
            tabs.close(mine);
            settle(ui.window());
            assert_eq!(question.get_open(), asks, "{kind} {several}");
            assert_eq!(titles(&ui).len(), mine + usize::from(asks));
            if asks {
                assert!(question.get_unapplied());
                assert_eq!(
                    ui.get_close_question(),
                    "Something you entered or chose is not in the document yet. Close anyway?"
                );
                answer(&ui, CloseAnswer::Cancel);
                assert_eq!(titles(&ui).len(), mine + 1);
                match kind {
                    "password" => assert_eq!(panel.get_password(), "abc"),
                    "limits" => assert!(panel.get_open() && !panel.get_copy()),
                    "pages" => assert_eq!(ui.global::<Splitting>().get_pages(), "2-3"),
                    "signature" => assert!(pad.get_open() && !pad.get_strokes().is_empty()),
                    _ => assert_eq!(ui.get_watermark_text(), "Draft 7"),
                }
                tabs.close(mine);
                settle(ui.window());
                answer(&ui, CloseAnswer::Discard);
            }
            assert_eq!(titles(&ui).len(), mine);
            assert!(!question.get_open() && !ui.global::<Tabs>().get_closing_tab());
            assert!(!panel.get_open() && panel.get_password().is_empty());
            if kind == "watermark" {
                assert_eq!(ui.get_watermark_text(), "Draft 7");
            } else if several {
                // Nothing of it is asked about with the other file.
                tabs.close(0);
                settle(ui.window());
                assert!(titles(&ui).is_empty() && !question.get_open());
            }
            let _ = ui.hide();
        }
    });
}

/// The window shows the fields for page lists only where new files can be written. No test here
/// writes any.
struct NoFiles;
impl PartsWriter for NoFiles {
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

fn choose_picture(ui: &ViewerWindow, folder: &Folder) {
    let dots = [[20, 30, 90, 255], [0, 0, 0, 0]].concat().repeat(60);
    let png = wathaeq_core::encode_png(12, 10, &dots).unwrap();
    let path = folder.file("sign.png", &png);
    let path = path.to_str().unwrap();
    ui.global::<Signing>().invoke_picture_chosen(path.into());
}

/// The name typed as a signature in one file is not offered in the next one, whether it was placed
/// or dropped.
#[test]
fn a_typed_signature_does_not_show_in_another_file() {
    on_ui_thread(|| {
        for placed in [true, false] {
            let folder = Folder::new("name");
            let (ui, tabs, _, _) = common::tabbed(false);
            tabs.open(folder.form("other.pdf"));
            tabs.open(folder.book("book.pdf"));
            settle(ui.window());
            let pad = ui.global::<Signing>();
            pad.invoke_start();
            pad.set_mode(1);
            pad.set_typed("Sara".into());
            pad.set_touched(true);
            if placed {
                pad.invoke_add(0, 100.);
                assert!(pad.get_placed() && ui.get_dirty());
                tabs.select(0);
                settle(ui.window());
            } else {
                tabs.close(1);
                settle(ui.window());
                answer(&ui, CloseAnswer::Discard);
            }
            assert!(tabs.path().unwrap().ends_with("other.pdf"));
            pad.invoke_start();
            settle(ui.window());
            assert!(pad.get_open() && pad.get_typed().is_empty(), "{placed}");
            let _ = ui.hide();
        }
    });
}

/// Each of three files keeps its own, and closing the window goes through all of them.
#[test]
fn three_tabs_each_keep_what_waits_in_them() {
    on_ui_thread(|| {
        let folder = Folder::new("three");
        let (ui, tabs, _, _) = common::tabbed(false);
        let panel = ui.global::<Protecting>();
        let pad = ui.global::<Signing>();
        let cut = ui.global::<Splitting>();
        let show = |i: usize| {
            tabs.select(i);
            settle(ui.window());
        };
        tabs.open(folder.book("a.pdf"));
        settle(ui.window());
        ui.invoke_run_command("password".into());
        settle(ui.window());
        common::type_text(ui.window(), "abc");
        tabs.open(folder.book("b.pdf"));
        settle(ui.window());
        pad.invoke_start();
        choose_picture(&ui, &folder);
        tabs.open(folder.book("c.pdf"));
        settle(ui.window());
        cut.set_pages("2-3".into());

        show(0);
        assert!(panel.get_password() == "abc" && !pad.get_open());
        assert!(cut.get_pages().is_empty());
        show(1);
        assert!(!panel.get_open() && pad.get_has_picture() && pad.get_waits());
        // It is still the picture itself, not only what the panel shows.
        pad.invoke_add(0, 100.);
        assert!(pad.get_placed() && ui.get_dirty());
        show(2);
        assert!(!panel.get_open() && !pad.get_open() && cut.get_pages() == "2-3");

        let question = ui.global::<CloseQuestion>();
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        for (name, unapplied, left) in [("c.pdf", true, 3), ("a.pdf", true, 2), ("b.pdf", false, 1)]
        {
            assert!(tabs.path().unwrap().ends_with(name), "{name}");
            assert_eq!(question.get_unapplied(), unapplied, "{name}");
            assert_eq!((question.get_total(), question.get_left()), (3, left));
            answer(&ui, CloseAnswer::Discard);
        }
        wait_until("closed window", || !ui.window().is_visible());
    });
}

/// What was typed, ticked or drawn for a file is there again when its tab shows again, and is asked
/// about when that tab or the window closes from another one.
#[test]
fn what_is_not_applied_stays_with_its_tab() {
    on_ui_thread(|| {
        let kinds = [
            "panel", "password", "owner", "limits", "pages", "lists", "drawn", "typed", "picture",
        ];
        for kind in kinds {
            let folder = Folder::new("aside");
            let (ui, tabs, _, _) = common::tabbed(false);
            tabs.set_parts_writer(Arc::new(NoFiles));
            tabs.open(folder.form("other.pdf"));
            tabs.open(folder.book("book.pdf"));
            settle(ui.window());
            let panel = ui.global::<Protecting>();
            let pad = ui.global::<Signing>();
            let cut = ui.global::<Splitting>();
            match kind {
                "panel" | "password" | "owner" | "limits" => {
                    ui.invoke_run_command("password".into())
                }
                "pages" | "lists" => ui.invoke_run_command("split".into()),
                _ => pad.invoke_start(),
            }
            settle(ui.window());
            match kind {
                "password" => common::type_text(ui.window(), "abc"),
                "limits" => panel.set_copy(false),
                "owner" => {
                    panel.set_print(false);
                    panel.set_owner("own".into());
                    panel.set_owner_again("ow".into());
                }
                "pages" => common::type_text(ui.window(), "2-3"),
                "lists" => {
                    cut.set_way(3);
                    cut.set_lists("1-2; 3".into());
                }
                "drawn" => {
                    for (step, x) in [(0, 10.), (1, 40.), (2, 90.)] {
                        pad.invoke_pen(step, x, 20.);
                    }
                }
                "typed" => {
                    pad.set_mode(1);
                    pad.set_typed("Sara".into());
                    pad.set_touched(true);
                }
                "picture" => choose_picture(&ui, &folder),
                _ => {}
            }
            let drawn = pad.get_strokes();
            let asks = kind != "panel";
            let there = || {
                assert!(tabs.path().unwrap().ends_with("book.pdf"), "{kind}");
                assert_eq!(ui.get_file_values_wait(), asks, "{kind}");
                match kind {
                    "panel" => assert!(!panel.get_open()),
                    "password" => assert_eq!(panel.get_password(), "abc"),
                    "limits" => assert!(!panel.get_copy() && panel.get_print()),
                    "owner" => {
                        assert!(!panel.get_print() && panel.get_copy());
                        assert_eq!(panel.get_owner(), "own");
                        assert_eq!(panel.get_owner_again(), "ow");
                    }
                    "pages" => assert_eq!(cut.get_pages(), "2-3"),
                    "lists" => assert!(cut.get_lists() == "1-2; 3" && cut.get_way() == 3),
                    "drawn" => assert!(!drawn.is_empty() && pad.get_strokes() == drawn),
                    "picture" => assert!(pad.get_has_picture() && pad.get_mode() == 2),
                    _ => assert!(pad.get_typed() == "Sara" && pad.get_mode() == 1),
                }
            };
            let away = || {
                tabs.select(0);
                settle(ui.window());
                assert!(tabs.path().unwrap().ends_with("other.pdf"));
                assert!(!ui.get_file_values_wait(), "{kind}");
                assert!(!panel.get_open() && !pad.get_open());
                assert!(panel.get_password().is_empty() && cut.get_pages().is_empty());
                assert!(cut.get_lists().is_empty() && pad.get_typed().is_empty());
                assert!(pad.get_strokes().is_empty() && !pad.get_has_picture());
                assert!(panel.get_owner().is_empty() && panel.get_owner_again().is_empty());
            };
            away();
            tabs.select(1);
            settle(ui.window());
            there();

            let question = ui.global::<CloseQuestion>();
            away();
            if asks {
                tabs.close(1);
                settle(ui.window());
                assert!(question.get_open() && question.get_unapplied(), "{kind}");
                there();
                answer(&ui, CloseAnswer::Cancel);
                there();
                away();
            }
            ui.window().dispatch_event(WindowEvent::CloseRequested);
            settle(ui.window());
            assert_eq!(question.get_open() && question.get_unapplied(), asks);
            assert_eq!(ui.window().is_visible(), asks);
            if asks {
                there();
                answer(&ui, CloseAnswer::Discard);
                wait_until("closed window", || !ui.window().is_visible());
            }
            let _ = ui.hide();
        }
    });
}

/// Another tab that has to be asked about comes to the front, and takes nothing with it.
#[test]
fn closing_another_tab_keeps_what_was_typed_in_this_one() {
    on_ui_thread(|| {
        let folder = Folder::new("aside-other");
        let (ui, tabs, _, _) = common::tabbed(false);
        tabs.open(folder.form("other.pdf"));
        settle(ui.window());
        fill(&ui, "Sara");
        tabs.open(folder.book("book.pdf"));
        settle(ui.window());
        ui.invoke_run_command("password".into());
        settle(ui.window());
        common::type_text(ui.window(), "abc");
        ui.global::<Splitting>().set_pages("2-3".into());
        tabs.close(0);
        settle(ui.window());
        assert!(tabs.path().unwrap().ends_with("other.pdf"));
        assert!(!ui.global::<CloseQuestion>().get_unapplied());
        answer(&ui, CloseAnswer::Discard);
        assert_eq!(titles(&ui), ["book.pdf"]);
        assert_eq!(ui.global::<Protecting>().get_password(), "abc");
        assert_eq!(ui.global::<Splitting>().get_pages(), "2-3");
        let _ = ui.hide();
    });
}

/// Closing the window while one tab still asks: the answer is then about the window.
#[test]
fn closing_the_window_takes_over_the_question_of_a_tab() {
    on_ui_thread(|| {
        let folder = Folder::new("both");
        let (ui, tabs, saved, _) = common::tabbed(false);
        tabs.open(folder.book("book.pdf"));
        tabs.open(folder.form("form.pdf"));
        settle(ui.window());
        fill(&ui, "Amal");
        tabs.close(1);
        settle(ui.window());
        let question = ui.global::<CloseQuestion>();
        assert!(question.get_open() && ui.global::<Tabs>().get_closing_tab());
        let asked = ui.get_close_question();
        assert!(asked.contains("form.pdf"), "{asked}");

        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        assert!(question.get_open() && !ui.global::<Tabs>().get_closing_tab());
        answer(&ui, CloseAnswer::Save);
        wait_until("closed window", || !ui.window().is_visible());
        assert_eq!(name_in(&saved.borrow()[0].1), "Amal");
    });
}

/// A copy saved from one tab and then opened in another belongs to that other tab.
#[test]
fn saving_never_writes_over_a_file_open_in_another_tab() {
    on_ui_thread(|| {
        let folder = Folder::new("beside");
        let kept_out = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&kept_out);
        let (ui, tabs) = window_with_tabs_and_update_backend(
            false,
            Limits::attachment(),
            move |_, _| {
                let seen = Rc::clone(&seen);
                (
                    move |_: Vec<u8>, _: bool, inputs: &[PathBuf]| {
                        *seen.borrow_mut() = inputs.to_vec();
                        Ok("Saved".to_string())
                    },
                    |_, _: &ExportTarget| Ok(String::new()),
                )
            },
            |_| {},
            common::update_config(),
            false,
            Arc::new(common::NoUpdates),
        )
        .unwrap();
        ui.show().unwrap();
        let copy = folder.form("a-edited.pdf");
        tabs.open(copy.clone());
        tabs.open(folder.form("a.pdf"));
        settle(ui.window());
        fill(&ui, "Amal");
        ui.invoke_organize_save(false, false);
        settle(ui.window());
        assert!(!ui.get_dirty());
        assert_eq!(*kept_out.borrow(), [copy]);
        let _ = ui.hide();
    });
}

/// A window whose saves go where Save As says, or beside the file.
fn saving(limits: Limits) -> (ViewerWindow, Rc<TabSet>, Rc<RefCell<Vec<PathBuf>>>) {
    saving_and_keeping(limits, common::Kept::default())
}

/// The same, with the list of files for the next start.
fn saving_and_keeping(
    limits: Limits,
    kept: common::Kept,
) -> (ViewerWindow, Rc<TabSet>, Rc<RefCell<Vec<PathBuf>>>) {
    let kept_out = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&kept_out);
    let (ui, tabs) = window_with_tabs_and_update_backend(
        false,
        limits,
        move |path: PathBuf, _| {
            let seen = Rc::clone(&seen);
            let base = RefCell::new(path.with_extension("edited.pdf"));
            (
                move |bytes: Vec<u8>, _: bool, inputs: &[PathBuf]| {
                    *seen.borrow_mut() = inputs.to_vec();
                    if let Some(target) = save_target() {
                        if target.new && target.path.exists() {
                            return Err("Taken".into());
                        }
                        base.replace(target.path);
                    } else if base.borrow().with_extension("changed").exists() {
                        // Another program changed the file, so this save takes another name.
                        let next = base.borrow().with_extension("next.pdf");
                        base.replace(next);
                    }
                    let out = base.borrow();
                    std::fs::write(&*out, bytes).map_err(|_| "Save failed".to_string())?;
                    saved_as(&out);
                    Ok("Saved".to_string())
                },
                |_, _: &ExportTarget| Ok(String::new()),
            )
        },
        move |files| *kept.borrow_mut() = files.map(|(paths, i)| (paths.to_vec(), i)),
        common::update_config(),
        false,
        Arc::new(common::NoUpdates),
    )
    .unwrap();
    ui.show().unwrap();
    ui.window().set_size(slint::LogicalSize::new(1440., 900.));
    settle(ui.window());
    (ui, tabs, kept_out)
}

#[test]
fn save_as_moves_the_tab_to_the_chosen_file() {
    on_ui_thread(|| {
        let folder = Folder::new("save-as");
        let (ui, tabs, kept_out) = saving(Limits::attachment());
        let original = folder.form("a.pdf");
        let before = std::fs::read(&original).unwrap();
        let other = folder.book("b.pdf");
        assert!(tabs.name_to_save().is_none());
        tabs.open(other.clone());
        tabs.open(original.clone());
        settle(ui.window());
        let offered = folder.0.join("a-edited.pdf");
        assert_eq!(tabs.name_to_save(), Some((original.clone(), offered)));

        fill(&ui, "سارة");
        let chosen = folder.0.join("عقد جديد.pdf");
        tabs.save_as(&original, chosen.clone());
        settle(ui.window());
        assert_eq!(ui.get_error_text(), "");
        assert_eq!(*kept_out.borrow(), std::slice::from_ref(&other));
        assert_eq!(name_in(&std::fs::read(&chosen).unwrap()), "سارة");
        assert_eq!(std::fs::read(&original).unwrap(), before);
        assert_eq!(titles(&ui), ["b.pdf", "عقد جديد.pdf"]);
        assert_eq!(ui.get_doc_title(), "عقد جديد.pdf");
        assert!(!ui.get_dirty() && !items(&ui)[1].unsaved);
        assert_eq!(tabs.path(), Some(chosen.clone()));
        let own = Some((chosen.clone(), chosen.clone()));
        assert_eq!(tabs.name_to_save(), own);

        // The next save updates the same file, and undo still reaches back.
        ui.invoke_organize_undo();
        ui.invoke_organize_save(false, false);
        settle(ui.window());
        assert_eq!(name_in(&std::fs::read(&chosen).unwrap()), "");

        // The dialog was open for a file that no longer shows.
        let late = folder.0.join("late.pdf");
        tabs.select(0);
        tabs.save_as(&chosen, late.clone());
        settle(ui.window());
        assert!(!late.exists());
        assert_eq!(ui.get_error_text(), "Nothing was saved, because another file is showing now. Go back to the file and save it again.");
        ui.set_rtl(true);
        tabs.save_as(&chosen, late.clone());
        assert!(ui.get_error_text().contains("لم يُحفظ شيء"));
        ui.set_rtl(false);
        // The other tab keeps its hands off the file, and a save that fails changes no name.
        tabs.save_as(&other, folder.0.join("none").join("c.pdf"));
        settle(ui.window());
        assert_eq!(ui.get_error_text(), "Save failed");
        assert!(kept_out.borrow().contains(&chosen));
        assert_eq!(titles(&ui), ["b.pdf", "عقد جديد.pdf"]);

        // The chosen file is open already, the original is not.
        tabs.open(chosen.clone());
        assert_eq!(items(&ui).len(), 2);
        tabs.open(original);
        settle(ui.window());
        assert_eq!(titles(&ui), ["b.pdf", "عقد جديد.pdf", "a.pdf"]);
        let _ = ui.hide();
    });
}

#[test]
fn the_tab_goes_along_when_a_later_save_takes_another_name() {
    on_ui_thread(|| {
        let folder = Folder::new("save-as-moved");
        let kept = Rc::new(RefCell::new(None));
        let (ui, tabs, _) = saving_and_keeping(Limits::attachment(), Rc::clone(&kept));
        let original = folder.form("a.pdf");
        tabs.open(original.clone());
        tabs.set_reopen(true);
        settle(ui.window());
        fill(&ui, "Sara");
        // A plain save leaves the tab with the file that was opened.
        ui.invoke_organize_save(false, false);
        settle(ui.window());
        assert_eq!(
            (titles(&ui), tabs.path()),
            (vec!["a.pdf".to_string()], Some(original.clone()))
        );

        let chosen = folder.0.join("y.pdf");
        tabs.save_as(&original, chosen.clone());
        settle(ui.window());
        assert_eq!(titles(&ui), ["y.pdf"]);
        assert_eq!(*kept.borrow(), Some((vec![chosen.clone()], 0)));
        std::fs::write(chosen.with_extension("changed"), "").unwrap();
        let next = folder.0.join("y.next.pdf");
        ui.invoke_organize_save(false, false);
        settle(ui.window());
        assert_eq!(name_in(&std::fs::read(&next).unwrap()), "Sara");
        assert_eq!(titles(&ui), ["y.next.pdf"]);
        assert_eq!(ui.get_doc_title(), "y.next.pdf");
        assert_eq!(tabs.path(), Some(next.clone()));
        assert_eq!(*kept.borrow(), Some((vec![next.clone()], 0)));
        let _ = ui.hide();

        // The next start opens that file, with what was saved.
        let (ui, tabs, _) = saving(Limits::attachment());
        let (paths, current) = kept.borrow().clone().unwrap();
        tabs.restore(paths, current);
        settle(ui.window());
        assert_eq!(titles(&ui), ["y.next.pdf"]);
        assert_eq!(tabs.path(), Some(next));
        assert!(!ui.get_dirty() && ui.get_error_text().is_empty());
        let _ = ui.hide();
    });
}

#[test]
fn a_name_taken_while_the_question_is_open_is_not_replaced() {
    on_ui_thread(|| {
        let folder = Folder::new("save-as-taken");
        let (ui, tabs, _) = saving(Limits::attachment());
        let file = folder.file("a.pdf", &sample_form::bytes(false, 2));
        tabs.open(file.clone());
        settle(ui.window());
        fill(&ui, "Sara");
        ui.invoke_finish_typing();
        ui.set_save_compact(true);
        let marks = ui.global::<Markup>();
        let chosen = folder.0.join("b.pdf");
        tabs.save_as(&file, chosen.clone());
        settle(ui.window());
        assert!(!marks.get_question().is_empty());
        std::fs::write(&chosen, "another program").unwrap();
        marks.invoke_answer(1);
        settle(ui.window());
        assert_eq!(std::fs::read(&chosen).unwrap(), b"another program");
        assert_eq!(ui.get_error_text(), "Taken");
        assert!(ui.get_dirty());
        assert_eq!(titles(&ui), ["a.pdf"]);
        let _ = ui.hide();
    });
}

#[test]
fn save_as_asks_about_a_certified_file_before_anything_is_written() {
    on_ui_thread(|| {
        let folder = Folder::new("save-as-certified");
        let (ui, tabs, _) = saving(Limits::attachment());
        let file = folder.file("a.pdf", &sample_form::bytes(false, 2));
        tabs.open(file.clone());
        settle(ui.window());
        fill(&ui, "Sara");
        ui.invoke_finish_typing();
        ui.set_save_compact(true);
        let marks = ui.global::<Markup>();
        let chosen = folder.0.join("b.pdf");
        for answer in [0, 1] {
            tabs.save_as(&file, chosen.clone());
            settle(ui.window());
            assert!(!marks.get_question().is_empty() && !chosen.exists());
            marks.invoke_answer(answer);
            settle(ui.window());
            assert_eq!(chosen.exists(), answer == 1);
        }
        assert_eq!(titles(&ui), ["b.pdf"]);

        // The answer "no" also forgot the name: a plain save is not sent there.
        let (ui, tabs, _) = saving(Limits::attachment());
        tabs.open(file.clone());
        settle(ui.window());
        fill(&ui, "Sara");
        ui.invoke_finish_typing();
        ui.set_save_compact(true);
        let never = folder.0.join("never.pdf");
        tabs.save_as(&file, never.clone());
        ui.global::<Markup>().invoke_answer(0);
        ui.set_save_compact(false);
        ui.invoke_organize_save(false, false);
        if !ui.global::<Markup>().get_question().is_empty() {
            ui.global::<Markup>().invoke_answer(1);
        }
        settle(ui.window());
        assert!(!never.exists() && folder.0.join("a.edited.pdf").exists());
        assert_eq!(titles(&ui), ["a.pdf"]);
        let _ = ui.hide();
    });
}

#[test]
fn the_dialog_opens_from_the_button_the_keys_and_the_command() {
    on_ui_thread(|| {
        let folder = Folder::new("save-as-ways");
        let (ui, tabs, _) = saving(Limits::attachment());
        let asked = Rc::new(std::cell::Cell::new(0));
        let count = Rc::clone(&asked);
        let row = ui.global::<Tabs>();
        row.on_save_as(move || count.set(count.get() + 1));
        tabs.open(folder.form("a.pdf"));
        settle(ui.window());
        // Without a dialog there is no button.
        assert!(find(ui.window(), "Save As").is_none());
        row.set_can_save_as(true);
        settle(ui.window());
        click(ui.window(), "Save As");
        assert_eq!(asked.get(), 1);
        ui.invoke_run_command("save-as".into());
        assert_eq!(asked.get(), 2);
        ui.invoke_focus_viewer();
        for (i, letter) in ["S", "س"].into_iter().enumerate() {
            let held = [slint::platform::Key::Control, slint::platform::Key::Shift];
            for key in held {
                let text = key.into();
                ui.window().dispatch_event(WindowEvent::KeyPressed { text });
            }
            common::key(ui.window(), letter);
            for key in held {
                let text = key.into();
                ui.window()
                    .dispatch_event(WindowEvent::KeyReleased { text });
            }
            assert_eq!(asked.get(), 3 + i);
        }
        ui.set_rtl(true);
        settle(ui.window());
        click(ui.window(), "حفظ باسم");
        assert_eq!(asked.get(), 5);
        let _ = ui.hide();
    });
}

/// The note editor is one for the window, but its words belong to a note of one file.
#[test]
fn a_note_never_gets_the_words_typed_in_another_file() {
    on_ui_thread(|| {
        let folder = Folder::new("notes");
        let (ui, tabs, _, _) = common::tabbed(false);
        let marks = ui.global::<Markup>();
        for (name, words) in [("a.pdf", "First"), ("b.pdf", "Second")] {
            tabs.open(folder.book(name));
            settle(ui.window());
            marks.invoke_place_note(0, 120., 120.);
            settle(ui.window());
            marks.set_draft(words.into());
        }
        for (tab, words) in [(0, "First"), (1, "Second"), (0, "First")] {
            tabs.select(tab);
            settle(ui.window());
            assert_eq!(marks.get_draft(), words);
            ui.invoke_finish_typing();
            let texts: Vec<_> = marks.get_cards().iter().map(|m| m.text).collect();
            assert_eq!(texts, [words]);
        }
        let _ = ui.hide();
    });
}

#[test]
fn markdown_opens_in_a_normal_tab_and_suggests_a_separate_pdf() {
    on_ui_thread(|| {
        let folder = Folder::new("markdown");
        let (ui, tabs, _, _) = common::tabbed(true);
        let path = folder.file("book.MD", b"# Book\n\nSome text");
        tabs.open(path.clone());
        settle(ui.window());
        assert_eq!(ui.get_pages(), 1);
        assert_eq!(tabs.path(), Some(path.clone()));
        assert_eq!(
            tabs.name_to_save().unwrap().1,
            path.with_file_name("book-edited.pdf")
        );
        assert_eq!(std::fs::read(path).unwrap(), b"# Book\n\nSome text");
    });
}
