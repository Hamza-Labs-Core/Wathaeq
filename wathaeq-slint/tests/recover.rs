// SPDX-License-Identifier: MPL-2.0
//! Unsaved changes come back after the app stopped, and nothing is kept once they are saved or
//! not wanted.
mod common;

use common::{
    click, find, key, on_ui_thread, picture, sample_form, settle, tabbed, type_text, wait_until,
};
use maktab_kit::files::{self, Answer};
use maktab_kit::print::{
    session::{Config, Printers},
    system::{JobOptions, Printer},
    Cancel, Printout, Result as PrintResult, Setup, Source, Tell,
};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Model};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use wathaeq_core::{Allowed, EditSession, Error, Limits, Protection, SaveMode};
use wathaeq_slint::{
    is_closing, print::Paper, print_window, CloseAnswer, CloseQuestion, CloseWaits, Forms, Markup,
    PrintState, Protecting, Recover, RecoverAnswer, Redacting, TabSet, Tabs, ViewerWindow,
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
            std::env::temp_dir().join(format!("wathaeq-recover-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn form(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, sample_form::bytes(false, 0)).unwrap();
        path
    }

    fn unsaved(&self) -> PathBuf {
        self.0.join("unsaved")
    }

    /// The copies that are kept now.
    fn copies(&self) -> Vec<PathBuf> {
        let list = |dir: &Path| -> Vec<PathBuf> {
            let all = std::fs::read_dir(dir).into_iter().flatten().flatten();
            all.map(|f| f.path()).collect()
        };
        let all = list(&self.unsaved()).into_iter();
        let files = all.filter(|p| p.is_dir()).flat_map(|p| list(&p));
        files
            .filter(|p| p.extension().is_some_and(|e| e == "unsaved"))
            .collect()
    }

    fn is_empty(&self) -> bool {
        std::fs::read_dir(self.unsaved()).unwrap().next().is_none()
    }

    /// A window that keeps its unsaved changes here.
    fn window(&self, rtl: bool, open: &[&Path]) -> (ViewerWindow, Rc<TabSet>, common::SavedFiles) {
        let (ui, tabs, saved, _) = tabbed(rtl);
        for path in open {
            tabs.open(path.to_path_buf());
        }
        tabs.keep_unsaved(&self.unsaved());
        settle(ui.window());
        (ui, tabs, saved)
    }

    /// A window that stops with this text in the form and not saved.
    fn stopped(&self, path: &Path, text: &str) {
        self.all_stopped(&[path], text);
    }

    fn all_stopped(&self, paths: &[&Path], text: &str) {
        let (ui, tabs, _) = self.window(false, paths);
        for i in 0..paths.len() {
            tabs.select(i);
            settle(ui.window());
            fill(&ui, text);
        }
        tabs.keep_now();
        tabs.stop_at_once();
        ui.hide().unwrap();
    }
}

fn place(ui: &ViewerWindow) -> (i32, String) {
    let forms = ui.global::<Forms>();
    let label = sample_form::words(false).name;
    let boxes = forms.invoke_boxes(0, forms.get_version());
    let found = boxes.iter().find(|b| b.label == label).unwrap();
    (found.place, found.text.into())
}

/// Write a name in the form that is showing.
fn fill(ui: &ViewerWindow, text: &str) {
    ui.global::<Forms>().invoke_focus(place(ui).0);
    settle(ui.window());
    type_text(ui.window(), text);
    ui.invoke_finish_typing();
    settle(ui.window());
    assert!(ui.get_dirty());
}

/// No password.
fn none() -> String {
    String::new()
}

/// Another one each time.
fn password() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    format!("{}-{}", std::process::id(), now.as_nanos())
}

fn asked(ui: &ViewerWindow) -> bool {
    ui.global::<Recover>().get_open()
}

fn count(ui: &ViewerWindow) -> usize {
    ui.global::<Tabs>().get_items().row_count()
}

#[test]
fn unsaved_changes_come_back_in_place_of_the_same_file() {
    on_ui_thread(|| {
        for (rtl, back) in [(false, "Get them back"), (true, "استعادة")] {
            let folder = Folder::new(if rtl { "back-ar" } else { "back-en" });
            let path = folder.form("عقد.pdf");
            let before = std::fs::read(&path).unwrap();
            folder.stopped(&path, "Mona");
            assert_eq!(folder.copies().len(), 1);
            assert_eq!(std::fs::read(&path).unwrap(), before);

            let (ui, tabs, saved) = folder.window(rtl, &[&path]);
            assert!(asked(&ui));
            let text = ui.global::<Recover>().get_text();
            assert!(text.contains("عقد.pdf"), "{text}");
            let parent = folder.0.to_str().unwrap();
            assert!(text.contains(if rtl { "المجلد: " } else { "Folder: " }) && text.contains(parent));
            click(ui.window(), back);
            settle(ui.window());
            assert!(!asked(&ui));
            assert_eq!((count(&ui), tabs.path()), (1, Some(path.clone())));
            assert_eq!(place(&ui).1, "Mona");
            assert!(ui.get_dirty());
            // The copy belongs to this window now, so another one does not ask.
            assert_eq!(folder.copies().len(), 1);
            let (other, others, _) = folder.window(rtl, &[]);
            assert!(!asked(&other));
            others.finish();
            other.hide().unwrap();

            assert!(ui.invoke_save_answered(false, false));
            settle(ui.window());
            assert!(!ui.get_dirty());
            assert_eq!(saved.borrow().len(), 1);
            wait_until("end of the copy", || folder.copies().is_empty());
            tabs.finish();
            assert!(folder.is_empty());
            ui.hide().unwrap();
        }
    });
}

#[test]
fn the_end_of_the_session_keeps_what_is_typed_now() {
    on_ui_thread(|| {
        let long = std::time::Duration::from_secs(60);
        let folder = Folder::new("session");
        let (a, b) = (folder.form("a.pdf"), folder.form("b.pdf"));
        let before = std::fs::read(&a).unwrap();
        let (ui, tabs, _) = folder.window(false, &[&a, &b]);
        // Nothing is unsaved.
        assert!(tabs.keep_for_shutdown(long));
        assert!(folder.copies().is_empty());
        // Two files, and nobody left the field in the second one. Nothing waits here for a copy.
        tabs.select(0);
        settle(ui.window());
        fill(&ui, "Mona");
        tabs.select(1);
        settle(ui.window());
        ui.global::<Forms>().invoke_focus(place(&ui).0);
        settle(ui.window());
        type_text(ui.window(), "Sa");
        assert!(tabs.keep_for_shutdown(long));
        assert_eq!(folder.copies().len(), 2);
        assert!(!ui.get_unsaved_open());
        assert_eq!(std::fs::read(&a).unwrap(), before);
        // The shutdown was called off, and the person goes on.
        fill(&ui, "Sami");
        assert!(tabs.keep_for_shutdown(long));
        assert_eq!(folder.copies().len(), 2);
        tabs.stop_at_once();
        ui.hide().unwrap();

        let (ui, tabs, _) = folder.window(false, &[]);
        assert_eq!(ui.global::<Recover>().get_count(), 2);
        click(ui.window(), "Get them back");
        settle(ui.window());
        let mut names: Vec<_> = (0..2)
            .map(|i| {
                tabs.select(i);
                settle(ui.window());
                place(&ui).1
            })
            .collect();
        names.sort();
        assert_eq!(names[0], "Mona");
        assert!(names[1].contains("Sami"), "{}", names[1]);
        tabs.finish();
        ui.hide().unwrap();
    });
}

/// The first change to a signed file waits for an answer that nobody gives any more.
#[test]
fn the_end_of_the_session_keeps_what_waits_for_an_answer() {
    on_ui_thread(|| {
        let long = std::time::Duration::from_secs(60);
        let folder = Folder::new("waiting");
        let path = folder.0.join("a.pdf");
        std::fs::write(&path, sample_form::bytes(false, 1)).unwrap();
        let (ui, tabs, _) = folder.window(false, &[&path]);
        let half_typed = |text: &str| {
            ui.global::<Forms>().invoke_focus(place(&ui).0);
            settle(ui.window());
            type_text(ui.window(), text);
            assert!(tabs.keep_for_shutdown(long));
            settle(ui.window());
            // The question and the document stay as they are.
            assert!(!ui.global::<Markup>().get_question().is_empty());
            assert!(!ui.get_dirty() && !ui.get_can_undo());
            assert_eq!(folder.copies().len(), 1);
            // Quit from the Dock waits for the answer.
            assert!(is_closing(&ui));
        };
        // The shutdown was called off, and the person does not want the change.
        half_typed("Mona");
        ui.global::<Markup>().invoke_answer(0);
        settle(ui.window());
        assert_eq!(place(&ui).1, "");
        wait_until("end of the copy", || folder.copies().is_empty());

        half_typed("Sami");
        tabs.stop_at_once();
        ui.hide().unwrap();
        let (ui, tabs, _) = folder.window(false, &[]);
        click(ui.window(), "Get them back");
        settle(ui.window());
        assert_eq!(place(&ui).1, "Sami");
        assert!(ui.get_dirty());
        tabs.finish();
        ui.hide().unwrap();
    });
}

/// At the end of the session the window asks when something would be lost, in any of its tabs, or
/// cut off. The copy comes first, as there.
#[test]
fn the_end_of_the_session_hears_what_would_be_lost() {
    const NOTHING: (bool, bool) = (false, false);
    const CHANGES: (bool, bool) = (true, false);
    const RUNS: (bool, bool) = (false, true);
    on_ui_thread(|| {
        let folder = Folder::new("hears");
        let (a, b) = (folder.form("a.pdf"), folder.form("b.pdf"));
        let (ui, tabs, _) = folder.window(false, &[&a, &b]);
        let heard = || {
            tabs.keep_for_shutdown(Duration::from_secs(60));
            settle(ui.window());
            (tabs.would_lose(), is_closing(&ui))
        };
        let show = |tab: usize| {
            tabs.select(tab);
            settle(ui.window());
        };
        let question = ui.global::<CloseQuestion>();
        assert_eq!(heard(), (NOTHING, false));
        // Typed and not applied, here and in the tab behind.
        let first = ui.get_watermark_text();
        ui.set_watermark_text("Draft 7".into());
        assert_eq!(heard(), (CHANGES, false));
        ui.set_watermark_text(first);
        assert_eq!(heard(), (NOTHING, false));
        show(0);
        ui.global::<Protecting>().invoke_start();
        assert_eq!(heard(), (NOTHING, false));
        ui.global::<Protecting>().set_password("abc".into());
        assert_eq!(heard(), (CHANGES, false));
        show(1);
        assert_eq!(heard(), (CHANGES, false));
        show(0);
        ui.global::<Protecting>().set_password("".into());
        show(1);
        assert_eq!(heard(), (NOTHING, false));
        // A window of the system that only opens a file holds nothing up. One that saves does,
        // and so does a save that waits for its drive.
        question.set_asks_file(1);
        assert_eq!(heard(), (NOTHING, false));
        question.set_asks_place(1);
        assert_eq!(heard(), (RUNS, true));
        question.set_asks_place(0);
        ui.global::<Tabs>().set_saves_waiting(1);
        assert_eq!(heard(), (RUNS, true));
        ui.global::<Tabs>().set_saves_waiting(0);
        // Changes in the tab behind.
        show(0);
        fill(&ui, "Mona");
        show(1);
        assert_eq!(heard(), ((true, true), true));
        question.set_asks_file(0);
        assert_eq!(heard(), (CHANGES, false));
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        assert!(question.get_open());
        assert_eq!(heard(), (CHANGES, true));
        question.invoke_answer(CloseAnswer::Cancel);
        settle(ui.window());
        assert_eq!(heard(), (CHANGES, false));
        // The question is over once the window agreed to an update.
        ui.set_update_installing(true);
        assert_eq!(tabs.would_lose(), NOTHING);
        ui.set_update_installing(false);
        tabs.finish();
        ui.hide().unwrap();
    });
}

/// Letters where a date belongs stay in their field, and count.
#[test]
fn the_end_of_the_session_hears_of_a_value_that_cannot_be_used() {
    on_ui_thread(|| {
        let folder = Folder::new("stuck");
        let path = folder.form("a.pdf");
        let (ui, tabs, _) = folder.window(false, &[&path]);
        let forms = ui.global::<Forms>();
        let label = sample_form::words(false).birth;
        let boxes = forms.invoke_boxes(0, forms.get_version());
        forms.invoke_focus(boxes.iter().find(|b| b.label == label).unwrap().place);
        settle(ui.window());
        type_text(ui.window(), "soon");
        let question = ui.global::<CloseQuestion>();
        // The copy comes first and the request to close after it, each time.
        for _ in 0..2 {
            assert!(!tabs.keep_for_shutdown(Duration::from_secs(60)));
            assert_eq!(tabs.would_lose(), (true, false));
            assert_eq!(forms.get_draft(), "soon");
            ui.window().dispatch_event(WindowEvent::CloseRequested);
            settle(ui.window());
            assert!(ui.window().is_visible() && is_closing(&ui));
            assert!(question.get_open());
            assert_eq!(forms.get_draft(), "soon");
            question.invoke_answer(CloseAnswer::Cancel);
            settle(ui.window());
            assert!(ui.window().is_visible() && !question.get_open());
        }
        tabs.finish();
        ui.hide().unwrap();
    });
}

/// A print job without any change: one that runs is cut off, one that was held back is lost.
#[test]
fn the_end_of_the_session_hears_of_a_print_job() {
    on_ui_thread(|| {
        for held in [false, true] {
            let folder = Folder::new(if held { "hears-held" } else { "hears-job" });
            let path = folder.form("a.pdf");
            let (ui, tabs, _) = folder.window(false, &[&path]);
            let may_end = print(&ui, held);
            assert!(tabs.keep_for_shutdown(Duration::from_secs(60)));
            assert_eq!(tabs.would_lose(), (held, !held));
            assert_eq!(is_closing(&ui), !held);
            may_end.store(true, Ordering::SeqCst);
            let state = ui.global::<PrintState>();
            if held {
                state.invoke_close();
            }
            wait_until("closed print window", || {
                state.invoke_refresh();
                !state.get_open()
            });
            settle(ui.window());
            assert_eq!(tabs.would_lose(), (false, false));
            tabs.finish();
            ui.hide().unwrap();
        }
    });
}

/// Nobody said yes to losing something, so the copy has not lost it.
#[test]
fn what_would_delete_something_is_in_no_copy_before_the_answer() {
    on_ui_thread(|| {
        let long = std::time::Duration::from_secs(60);
        let folder = Folder::new("not-agreed");
        let path = folder.0.join("a.pdf");
        std::fs::write(&path, sample_form::bytes(false, 1)).unwrap();
        // A signed file with a name in the form, and a comment.
        let (ui, tabs, saved) = folder.window(false, &[&path]);
        let marks = ui.global::<Markup>();
        marks.invoke_free(0, 1, 20., 20., 90., 40.);
        marks.invoke_answer(1);
        settle(ui.window());
        fill(&ui, "Mona");
        assert!(ui.invoke_save_answered(false, false));
        settle(ui.window());
        std::fs::write(&path, &saved.borrow().last().unwrap().1).unwrap();
        tabs.finish();
        ui.hide().unwrap();

        let (ui, tabs, _) = folder.window(false, &[&path]);
        let marks = ui.global::<Markup>();
        for clear in [true, false] {
            if clear {
                ui.global::<Forms>().invoke_clear();
            } else {
                marks.invoke_select(0);
                marks.invoke_remove(0);
            }
            settle(ui.window());
            assert!(!marks.get_question().is_empty(), "clear: {clear}");
            // It is missing, and there is nothing else to offer.
            assert!(!tabs.keep_for_shutdown(long));
            assert!(folder.copies().is_empty(), "clear: {clear}");
            assert_eq!((tabs.would_lose(), is_closing(&ui)), ((true, false), true));
            marks.invoke_answer(0);
            settle(ui.window());
            assert!(tabs.keep_for_shutdown(long));
            assert_eq!(tabs.would_lose(), (false, false));
            assert!(!is_closing(&ui));
        }

        // With words that wait too, there is a copy, and it says that something is missing.
        ui.global::<Forms>().invoke_focus(place(&ui).0);
        settle(ui.window());
        type_text(ui.window(), "Sami");
        ui.invoke_finish_typing();
        ui.global::<Forms>().invoke_clear();
        settle(ui.window());
        assert!(!tabs.keep_for_shutdown(long));
        assert_eq!(folder.copies().len(), 1);
        tabs.stop_at_once();
        ui.hide().unwrap();
        let (ui, tabs, _) = folder.window(false, &[]);
        assert!(ui.global::<Recover>().get_late());
        click(ui.window(), "Get them back");
        settle(ui.window());
        assert!(place(&ui).1.contains("Sami"), "{}", place(&ui).1);
        assert_eq!(ui.global::<Markup>().get_cards().row_count(), 1);
        tabs.finish();
        ui.hide().unwrap();
    });
}

/// The question about it was open when the app stopped.
#[test]
fn a_form_that_comes_back_says_that_the_adobe_copy_goes() {
    on_ui_thread(|| {
        let long = std::time::Duration::from_secs(60);
        let folder = Folder::new("adobe");
        let path = folder.0.join("a.pdf");
        // The fields have their own text style, so the shared one makes room for the copy.
        let (old, new) = (b"/DA (/F1 12 Tf 0 g) ", b"/XFA (old)          ");
        let mut form = sample_form::bytes(false, 0);
        let at = form.windows(old.len()).position(|part| part == old).unwrap();
        form[at..at + old.len()].copy_from_slice(new);
        std::fs::write(&path, form).unwrap();
        let (ui, tabs, _) = folder.window(false, &[&path]);
        ui.global::<Forms>().invoke_focus(place(&ui).0);
        settle(ui.window());
        type_text(ui.window(), "Mona");
        assert!(tabs.keep_for_shutdown(long));
        assert!(ui.global::<Markup>().get_question().contains("XFA"));
        tabs.stop_at_once();
        ui.hide().unwrap();

        let (ui, tabs, _) = folder.window(false, &[]);
        click(ui.window(), "Get them back");
        settle(ui.window());
        assert_eq!(place(&ui).1, "Mona");
        assert!(ui.get_error_text().contains("XFA"), "{}", ui.get_error_text());
        // There is nothing left to ask about.
        fill(&ui, "Sami");
        assert_eq!(ui.global::<Markup>().get_question(), "");
        tabs.finish();
        ui.hide().unwrap();
    });
}

#[test]
fn the_end_of_the_session_says_when_a_copy_is_missing() {
    on_ui_thread(|| {
        let long = std::time::Duration::from_secs(60);
        let folder = Folder::new("missing");
        let path = folder.form("a.pdf");
        let (ui, tabs, _) = folder.window(false, &[&path]);
        fill(&ui, "Mona");
        // The time is over. The copy is made all the same, if the app lives long enough.
        assert!(!tabs.keep_for_shutdown(std::time::Duration::ZERO));
        wait_until("a copy", || folder.copies().len() == 1);
        assert!(tabs.keep_for_shutdown(long));

        // The copy cannot be written.
        let own = std::fs::read_dir(folder.unsaved()).unwrap().flatten();
        let own = own.map(|f| f.path()).find(|p| p.is_dir()).unwrap();
        std::fs::remove_dir_all(&own).unwrap();
        fill(&ui, "Sami");
        assert!(!tabs.keep_for_shutdown(long));
        std::fs::create_dir(&own).unwrap();
        assert!(tabs.keep_for_shutdown(long));
        assert_eq!(folder.copies().len(), 1);
        ui.invoke_organize_undo();
        tabs.finish();
        ui.hide().unwrap();
    });
}

#[test]
fn the_end_of_the_session_keeps_a_locked_file_locked() {
    on_ui_thread(|| {
        let long = std::time::Duration::from_secs(60);
        let folder = Folder::new("locked-end");
        let path = folder.0.join("a.pdf");
        let word = password();
        let mut edit = EditSession::open(sample_form::bytes(false, 0), Limits::attachment()).unwrap();
        let lock = Protection::new(&word, &none(), Allowed::default()).unwrap();
        edit.protect(Some(lock)).unwrap();
        std::fs::write(&path, edit.save_bytes(SaveMode::Compact).unwrap()).unwrap();
        let (ui, tabs, _) = folder.window(false, &[&path]);
        // Nothing can be unsaved before it is open.
        assert!(tabs.keep_for_shutdown(long));
        ui.invoke_unlock_password(word.as_str().into());
        settle(ui.window());
        ui.invoke_organize_rotate(90);
        settle(ui.window());
        assert!(tabs.keep_for_shutdown(long));
        tabs.stop_at_once();
        ui.hide().unwrap();
        let copy = std::fs::read(&folder.copies()[0]).unwrap();
        let opened = EditSession::from_recovery(&copy, None, Limits::attachment());
        assert!(matches!(opened, Err(Error::PasswordRequired)));
        assert!(EditSession::from_recovery(&copy, Some(&word), Limits::attachment()).is_ok());
    });
}

/// A page to print. Its job waits for `asked`, and then something is found out about it if it
/// `tells`.
struct Page {
    pdf: Vec<u8>,
    asked: Option<Arc<AtomicBool>>,
    tells: bool,
}
impl Source for Page {
    fn build(&self, _: &Setup, _: &Cancel) -> PrintResult<Printout> {
        Ok(Printout {
            pdf: self.pdf.clone(),
            sheets: vec![(595., 842.)],
            partial: false,
            notes: vec![],
            paper_only: None,
            sides: None,
        })
    }
    fn look(&self, _: &Setup, _: usize, cancel: &Cancel, tell: &Tell<'_>) -> PrintResult<()> {
        let Some(asked) = &self.asked else {
            return Ok(());
        };
        while !asked.load(Ordering::SeqCst) {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.tells {
            tell(vec![("Something is missing.".into(), "ينقص شيء.".into())]);
        }
        Ok(())
    }
}

/// Has done its job when the test says so. Nothing reaches a real printer.
struct Office {
    may_end: Arc<AtomicBool>,
}
impl Printers for Office {
    fn list(&self) -> PrintResult<Vec<Printer>> {
        Ok(vec![Printer {
            name: "Office".into(),
            title: "Office".into(),
            default: true,
            duplex: true,
            color: true,
        }])
    }
    fn print(&self, _: &Printout, _: &JobOptions, cancel: &Cancel) -> PrintResult<()> {
        while !self.may_end.load(Ordering::SeqCst) {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
}

/// Opens the print window and prints. The job runs until the test lets it end, or it is held back.
fn print(ui: &ViewerWindow, held: bool) -> Arc<AtomicBool> {
    let may_end = Arc::new(AtomicBool::new(false));
    let asked = held.then(|| Arc::new(AtomicBool::new(false)));
    let page = Page {
        pdf: sample_form::bytes(false, 0),
        asked: asked.clone(),
        tells: true,
    };
    let hooks = print_window::Hooks {
        printers: Arc::new(Office {
            may_end: Arc::clone(&may_end),
        }),
        ..Default::default()
    };
    print_window::open(ui, Config::new(false, "a"), Arc::new(page), hooks);
    let state = ui.global::<PrintState>();
    wait_until("printer", || {
        state.invoke_refresh();
        state.get_can_print()
    });
    state.invoke_print();
    assert!(state.get_printing());
    if let Some(asked) = asked {
        asked.store(true, Ordering::SeqCst);
        wait_until("held job", || {
            state.invoke_refresh();
            !state.get_why_not_printed().is_empty()
        });
        assert!(!state.get_printing());
    }
    settle(ui.window());
    may_end
}

/// The end of the session copies what is not saved and leaves the print window alone. Quit from
/// the Dock goes the way of the close button: a job that runs is asked about first, and one that
/// was held back is named once before it makes room for the question about the changes.
#[test]
fn the_end_of_the_session_and_quit_while_something_is_printed() {
    on_ui_thread(|| {
        for held in [false, true] {
            let folder = Folder::new(if held { "print-held" } else { "print" });
            let path = folder.form("a.pdf");
            let (ui, tabs, _) = folder.window(false, &[&path]);
            fill(&ui, "Mona");
            assert!(!is_closing(&ui));
            let may_end = print(&ui, held);
            let state = ui.global::<PrintState>();
            let question = ui.global::<CloseQuestion>();
            assert_eq!(is_closing(&ui), !held);

            assert!(tabs.keep_for_shutdown(Duration::from_secs(60)));
            assert_eq!(folder.copies().len(), 1);
            settle(ui.window());
            // The shutdown was called off. The window is as it was, and asks nothing.
            assert!(!question.get_asks());
            assert!(state.get_open() && !state.get_asking() && !question.get_open());
            assert_eq!(state.get_printing(), !held);
            assert_eq!(state.get_why_not_printed().is_empty(), !held);

            let close = || {
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                settle(ui.window());
            };
            close();
            assert!(ui.window().is_visible() && is_closing(&ui));
            if !held {
                assert!(state.get_asking() && !question.get_open());
                may_end.store(true, Ordering::SeqCst);
                wait_until("end of the job", || {
                    state.invoke_refresh();
                    !state.get_open()
                });
                // Nobody asks any more, and the window stays.
                assert!(ui.window().is_visible() && !is_closing(&ui));
            } else {
                let asks = || {
                    let is_open = question.get_waits() == CloseWaits::Print;
                    let title = find(ui.window(), "Nothing was printed yet");
                    assert_eq!(title.is_some(), is_open);
                    is_open && state.get_open() && !question.get_open()
                };
                assert!(asks());
                // The second click of a double-click drops nothing, and neither does closing
                // again later.
                close();
                assert!(asks());
                std::thread::sleep(Duration::from_millis(1300));
                close();
                assert!(asks());
                // The Enter that goes back does not print, and the job is still held.
                key(ui.window(), Key::Return);
                settle(ui.window());
                assert!(!asks() && !is_closing(&ui) && state.get_open());
                assert!(!state.get_printing() && !state.get_why_not_printed().is_empty());
                close();
                assert!(asks());
                key(ui.window(), Key::Tab);
                key(ui.window(), Key::Return);
                settle(ui.window());
            }
            if !held {
                close();
            }
            assert!(!state.get_open() && question.get_open() && is_closing(&ui));
            question.invoke_answer(CloseAnswer::Cancel);
            settle(ui.window());
            assert!(!is_closing(&ui));
            if held {
                // The window stays, and so does the job that waits.
                wait_until("held job again", || state.get_open());
                settle(ui.window());
                assert!(!state.get_why_not_printed().is_empty() && !state.get_printing());
                close();
                assert!(question.get_waits() == CloseWaits::Print && !question.get_open());
                question.invoke_cut_off(false);
                state.invoke_close();
                settle(ui.window());
                assert!(!state.get_open());
            }
            tabs.stop_at_once();
            ui.hide().unwrap();

            let (ui, tabs, _) = folder.window(false, &[]);
            click(ui.window(), "Get them back");
            settle(ui.window());
            assert_eq!(place(&ui).1, "Mona");
            tabs.finish();
            ui.hide().unwrap();
        }
    });
}

/// A key that is still down after the question does nothing to the job, and a job that was given up
/// is gone when the window closes.
#[test]
fn a_held_escape_does_not_drop_the_held_job() {
    on_ui_thread(|| {
        let folder = Folder::new("print-key");
        let path = folder.form("a.pdf");
        let (ui, tabs, _) = folder.window(false, &[&path]);
        fill(&ui, "Mona");
        print(&ui, true);
        let state = ui.global::<PrintState>();
        let question = ui.global::<CloseQuestion>();
        let window = ui.window();
        for key in [Key::Escape, Key::Return] {
            window.dispatch_event(WindowEvent::CloseRequested);
            settle(window);
            assert!(question.get_waits() == CloseWaits::Print);
            let text = slint::SharedString::from(key);
            // One that is down since before the question is no answer, also when it is let go.
            window.dispatch_event(WindowEvent::KeyPressRepeated { text: text.clone() });
            window.dispatch_event(WindowEvent::KeyReleased { text: text.clone() });
            settle(window);
            assert!(question.get_waits() == CloseWaits::Print);
            window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            for _ in 0..3 {
                window.dispatch_event(WindowEvent::KeyPressRepeated { text: text.clone() });
                settle(window);
            }
            assert!(question.get_waits() == CloseWaits::Print && state.get_open());
            window.dispatch_event(WindowEvent::KeyReleased { text: text.clone() });
            settle(window);
            assert!(question.get_waits() == CloseWaits::None && state.get_open());
            assert!(!state.get_printing() && !state.get_why_not_printed().is_empty());
        }
        let text = slint::SharedString::from(Key::Escape);
        window.dispatch_event(WindowEvent::KeyPressRepeated { text });
        settle(window);
        assert!(state.get_open() && !state.get_why_not_printed().is_empty());

        window.dispatch_event(WindowEvent::CloseRequested);
        settle(window);
        question.invoke_cut_off(true);
        settle(window);
        assert!(question.get_open() && !state.get_open());
        question.invoke_answer(CloseAnswer::Discard);
        wait_until("closed window", || !window.is_visible());
        assert!(!state.get_open() && !question.get_keeps_print());
        tabs.finish();
    });
}

/// The print window comes back over the line that says why nothing was saved, so it says it too.
#[test]
fn a_save_that_failed_is_named_above_the_print_window() {
    on_ui_thread(|| {
        for fails in [true, false] {
            let folder = Folder::new("print-full");
            let full = Rc::new(Cell::new(fails));
            let (ui, tabs, saved, _) = common::tabbed_on(false, Rc::clone(&full));
            tabs.open(folder.form("a.pdf"));
            settle(ui.window());
            fill(&ui, "Mona");
            print(&ui, true);
            let state = ui.global::<PrintState>();
            let question = ui.global::<CloseQuestion>();
            let close = || {
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                settle(ui.window());
            };
            close();
            question.invoke_cut_off(true);
            settle(ui.window());
            assert!(question.get_open() && !state.get_open());
            question.invoke_answer(if fails {
                CloseAnswer::Save
            } else {
                CloseAnswer::Cancel
            });
            wait_until("held job again", || state.get_open());
            settle(ui.window());
            assert!(ui.window().is_visible() && ui.get_dirty() && saved.borrow().is_empty());
            assert_eq!(ui.get_print_notice() == common::DISK_FULL, fails);
            let shown = common::text_starting(ui.window(), common::DISK_FULL);
            assert_eq!(shown.is_some(), fails);

            // It is about that save only.
            state.invoke_close();
            settle(ui.window());
            assert_ne!(ui.get_print_notice(), common::DISK_FULL);
            full.set(false);
            close();
            question.invoke_answer(CloseAnswer::Save);
            wait_until("closed window", || !ui.window().is_visible());
            assert_eq!(saved.borrow().len(), 1);
        }
    });
}

/// A save can stop without a line of its own. An older one says nothing about it.
#[test]
fn an_older_error_is_not_named_as_the_reason() {
    on_ui_thread(|| {
        let folder = Folder::new("print-old");
        let path = folder.form("a.pdf");
        let (ui, tabs, _) = folder.window(false, &[&path]);
        fill(&ui, "Mona");
        print(&ui, true);
        let state = ui.global::<PrintState>();
        let question = ui.global::<CloseQuestion>();
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        question.invoke_cut_off(true);
        settle(ui.window());
        assert!(question.get_open());
        ui.set_error_text("Something else went wrong.".into());
        ui.on_save_answered(|_, _| false);
        question.invoke_answer(CloseAnswer::Save);
        wait_until("held job again", || state.get_open());
        settle(ui.window());
        assert_eq!(ui.get_print_notice(), "Nothing was saved yet.");
        state.invoke_close();
        tabs.finish();
        let _ = ui.hide();
    });
}

/// The print job of a file that was closed without saving does not come back over another file.
#[test]
fn a_held_job_goes_with_its_file() {
    on_ui_thread(|| {
        for (first, comes_back) in [(CloseAnswer::Discard, false), (CloseAnswer::Save, true)] {
            let folder = Folder::new("print-file");
            let (a, b) = (folder.form("a.pdf"), folder.form("b.pdf"));
            let (ui, tabs, _) = folder.window(false, &[&a, &b]);
            fill(&ui, "Mona");
            tabs.select(0);
            settle(ui.window());
            fill(&ui, "Sara");
            print(&ui, true);
            let state = ui.global::<PrintState>();
            let question = ui.global::<CloseQuestion>();
            ui.window().dispatch_event(WindowEvent::CloseRequested);
            settle(ui.window());
            question.invoke_cut_off(true);
            settle(ui.window());
            assert!(question.get_open() && tabs.path() == Some(a.clone()));
            question.invoke_answer(first);
            settle(ui.window());
            assert!(question.get_open() && tabs.path() == Some(b.clone()));
            assert_eq!(question.get_keeps_print(), comes_back);
            question.invoke_answer(CloseAnswer::Cancel);
            wait_until("end of the question", || !question.get_settling());
            settle(ui.window());
            assert_eq!(state.get_open(), comes_back);
            assert_eq!(count(&ui), if comes_back { 2 } else { 1 });
            state.invoke_close();
            tabs.finish();
            let _ = ui.hide();
        }
    });
}

/// A password that was typed and not applied waits in memory with its tab. No file has it.
#[test]
fn a_typed_password_is_in_no_copy() {
    fn holds(dir: &Path, word: &[u8]) -> bool {
        std::fs::read_dir(dir).unwrap().flatten().any(|file| {
            let path = file.path();
            if path.is_dir() {
                return holds(&path, word);
            }
            // A lock file cannot be read everywhere.
            let bytes = std::fs::read(&path).unwrap_or_default();
            bytes.windows(word.len()).any(|part| part == word)
        })
    }
    on_ui_thread(|| {
        let folder = Folder::new("secret");
        let (a, b) = (folder.form("a.pdf"), folder.form("b.pdf"));
        let (ui, tabs, _) = folder.window(false, &[&b, &a]);
        fill(&ui, "Mona");
        ui.invoke_run_command("password".into());
        settle(ui.window());
        let word = password();
        type_text(ui.window(), &word);
        let panel = ui.global::<Protecting>();
        assert_eq!(panel.get_password(), word.as_str());
        for i in [1, 0] {
            tabs.select(i);
            settle(ui.window());
            assert_eq!(panel.get_password().is_empty(), i == 0);
            tabs.keep_now();
            assert!(tabs.keep_for_shutdown(Duration::from_secs(60)));
            assert_eq!(folder.copies().len(), 1);
            assert!(!holds(&folder.unsaved(), word.as_bytes()));
        }
        tabs.select(1);
        settle(ui.window());
        assert_eq!(panel.get_password(), word.as_str());
        tabs.stop_at_once();
        ui.hide().unwrap();
    });
}

/// Quit asks whether to stop the job. Stopped, it takes only the print window with it, and the next
/// Quit closes the window.
#[test]
fn stopping_the_job_at_quit_leaves_the_window_open() {
    on_ui_thread(|| {
        let folder = Folder::new("print-stop");
        let path = folder.form("a.pdf");
        let (ui, tabs, _) = folder.window(false, &[&path]);
        print(&ui, false);
        let state = ui.global::<PrintState>();
        for answer in ["Keep printing", "Stop printing"] {
            ui.window().dispatch_event(WindowEvent::CloseRequested);
            settle(ui.window());
            assert!(state.get_asking() && is_closing(&ui));
            click(ui.window(), answer);
            settle(ui.window());
            assert!(!state.get_asking() && ui.window().is_visible());
            assert_eq!(state.get_printing(), answer == "Keep printing");
        }
        assert!(!state.get_open() && !is_closing(&ui));
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        assert!(!ui.window().is_visible());
        tabs.finish();
    });
}

/// A PDF on its way to its file is not cut off: the end of the session leaves it alone, and Quit
/// asks. Once it is saved or stopped, Quit asks about the changes.
#[test]
fn the_end_of_the_session_and_quit_while_a_pdf_is_saved() {
    on_ui_thread(|| {
        for stops in [false, true] {
            let folder = Folder::new(if stops { "pdf-stopped" } else { "pdf" });
            let path = folder.form("a.pdf");
            let (ui, tabs, _) = folder.window(false, &[&path]);
            fill(&ui, "Mona");
            let file = folder.0.join("a (print).pdf");
            let place = file.clone();
            files::stand_in_save(move |_| Answer::Files(vec![place.clone()]));
            let may_end = Arc::new(AtomicBool::new(false));
            let page = Page {
                pdf: sample_form::bytes(false, 0),
                asked: Some(Arc::clone(&may_end)),
                tells: false,
            };
            let hooks = print_window::Hooks {
                printers: Arc::new(Office {
                    may_end: Arc::clone(&may_end),
                }),
                ..Default::default()
            };
            print_window::open(&ui, Config::new(false, "a"), Arc::new(page), hooks);
            let state = ui.global::<PrintState>();
            let question = ui.global::<CloseQuestion>();
            wait_until("pages", || {
                state.invoke_refresh();
                state.get_can_save()
            });
            state.invoke_save();
            wait_until("job", || state.get_saving());

            assert!(tabs.keep_for_shutdown(Duration::from_secs(60)));
            assert_eq!(folder.copies().len(), 1);
            settle(ui.window());
            assert!(state.get_saving() && !state.get_asking() && !question.get_open());

            let close = || {
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                settle(ui.window());
            };
            close();
            assert!(ui.window().is_visible() && is_closing(&ui));
            assert!(state.get_asking() && !question.get_open());
            assert!(!file.exists());
            if stops {
                click(ui.window(), "Stop saving");
            } else {
                may_end.store(true, Ordering::SeqCst);
            }
            wait_until("end of the job", || {
                state.invoke_refresh();
                !state.get_open()
            });
            settle(ui.window());
            assert_eq!(file.exists(), !stops);
            assert!(ui.window().is_visible() && !is_closing(&ui));
            close();
            assert!(question.get_open() && is_closing(&ui));
            question.invoke_answer(CloseAnswer::Cancel);
            settle(ui.window());
            tabs.finish();
            ui.hide().unwrap();
        }
    });
}

/// The bar that offers the copies is under the print window, and is there again after it.
#[test]
fn the_offer_waits_behind_the_print_window() {
    on_ui_thread(|| {
        let folder = Folder::new("print-offer");
        let (a, b) = (folder.form("a.pdf"), folder.form("b.pdf"));
        folder.stopped(&a, "Mona");
        let (ui, tabs, _) = folder.window(false, &[&b]);
        assert!(find(ui.window(), "Get them back").is_some());
        print(&ui, true);
        assert!(asked(&ui) && find(ui.window(), "Get them back").is_none());
        // Nothing is changed in this window, and the offered copy stays.
        assert!(tabs.keep_for_shutdown(Duration::from_secs(60)));
        assert_eq!(folder.copies().len(), 1);
        ui.global::<PrintState>().invoke_close();
        settle(ui.window());
        click(ui.window(), "Get them back");
        settle(ui.window());
        assert_eq!(place(&ui).1, "Mona");
        tabs.finish();
        ui.hide().unwrap();
    });
}

/// A file that comes back is printed with its changes, and only as its author allows, whether or
/// not it needs a password to open.
#[test]
fn what_comes_back_is_printed_as_its_author_allows() {
    on_ui_thread(|| {
        let first_sheet = |tabs: &Rc<TabSet>| {
            let session = tabs.session().unwrap();
            let paper = Paper::new(&session.borrow(), 0);
            let job = paper.build(&Setup::default(), &Cancel::default()).unwrap();
            (paper.allowed(), job.paper_only, job.sheets[0])
        };
        for (print, copy, word) in [
            (false, true, none()),
            (true, false, none()),
            (false, true, password()),
            (true, false, password()),
        ] {
            let unlock = |ui: &ViewerWindow| {
                assert_eq!(ui.get_password_required(), !word.is_empty());
                if !word.is_empty() {
                    ui.invoke_unlock_password(word.as_str().into());
                    settle(ui.window());
                    assert!(!ui.get_password_required());
                }
            };
            let folder = Folder::new("print-rights");
            let path = folder.0.join("a.pdf");
            let allowed = Allowed {
                print,
                copy,
                ..Allowed::default()
            };
            let bytes = sample_form::bytes(false, 0);
            let mut edit = EditSession::open(bytes, Limits::attachment()).unwrap();
            let owner = format!("{}-owner", password());
            let lock = Protection::new(&word, &owner, allowed).unwrap();
            edit.protect(Some(lock)).unwrap();
            std::fs::write(&path, edit.save_bytes(SaveMode::Compact).unwrap()).unwrap();

            let (ui, tabs, _) = folder.window(false, &[&path]);
            unlock(&ui);
            let (_, _, (w, h)) = first_sheet(&tabs);
            ui.invoke_organize_rotate(90);
            settle(ui.window());
            assert!(ui.get_dirty());
            assert!(tabs.keep_for_shutdown(Duration::from_secs(60)));
            tabs.stop_at_once();
            ui.hide().unwrap();

            let (ui, tabs, _) = folder.window(false, &[]);
            click(ui.window(), "Get them back");
            settle(ui.window());
            unlock(&ui);
            let (may_print, paper_only, sheet) = first_sheet(&tabs);
            assert_eq!(may_print, print);
            let why = paper_only.unwrap().0;
            assert_eq!(why.contains("author"), !copy, "{why}");
            assert_eq!(sheet, (h, w));
            tabs.finish();
            ui.hide().unwrap();
        }
    });
}

#[test]
fn files_with_one_name_are_told_apart_by_their_folders() {
    on_ui_thread(|| {
        let folder = Folder::new("one-name");
        let files = ["one", "two"].map(|name| {
            std::fs::create_dir(folder.0.join(name)).unwrap();
            folder.form(&format!("{name}/a.pdf"))
        });
        folder.all_stopped(&[&files[0], &files[1]], "Mona");
        let (ui, tabs, _) = folder.window(false, &[]);
        click(ui.window(), "Don't keep them");
        settle(ui.window());
        let text = ui.global::<Recover>().get_text();
        for name in ["one", "two"] {
            assert!(text.contains(folder.0.join(name).to_str().unwrap()), "{text}");
        }
        tabs.finish();
        ui.hide().unwrap();
    });
}

#[test]
fn a_file_with_changes_of_its_own_stays_beside_the_copy() {
    on_ui_thread(|| {
        let folder = Folder::new("beside");
        let path = folder.form("a.pdf");
        folder.stopped(&path, "Mona");
        let (ui, tabs, _) = folder.window(false, &[&path]);
        fill(&ui, "Sami");
        click(ui.window(), "Get them back");
        settle(ui.window());
        assert_eq!(count(&ui), 2);
        assert_eq!(place(&ui).1, "Mona");
        tabs.select(0);
        settle(ui.window());
        assert_eq!(place(&ui).1, "Sami");
        // The window ends without a question, as when the person signs out.
        tabs.finish();
        assert_eq!(folder.copies().len(), 2);
        ui.hide().unwrap();
        let (ui, tabs, _) = folder.window(false, &[]);
        assert_eq!(ui.global::<Recover>().get_count(), 2);
        tabs.finish();
        ui.hide().unwrap();
    });
}

/// Mark two places on the first page, one after the other.
fn mark_places(ui: &ViewerWindow) {
    let red = ui.global::<Redacting>();
    let before = red.get_count();
    red.invoke_add_area(0, 10., 10., 60., 40.);
    red.invoke_add_area(0, 10., 60., 60., 90.);
    settle(ui.window());
    assert_eq!(red.get_count(), before + 2);
}

/// Marking can take long, and none of it is in the document before the new file is made.
#[test]
fn marks_to_black_out_come_back() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let folder = Folder::new("marks");
            let path = folder.form("a.pdf");
            let (ui, tabs, _) = folder.window(rtl, &[&path]);
            mark_places(&ui);
            assert!(!ui.get_dirty(), "nothing is blacked out yet");
            assert!(tabs.keep_for_shutdown(Duration::from_secs(20)));
            assert_eq!(folder.copies().len(), 1);
            tabs.stop_at_once();
            ui.hide().unwrap();

            let (ui, tabs, _) = folder.window(rtl, &[]);
            assert!(asked(&ui));
            ui.global::<Recover>().invoke_answer(RecoverAnswer::GetBack);
            settle(ui.window());
            let red = ui.global::<Redacting>();
            assert_eq!((count(&ui), red.get_count()), (1, 2));
            // There is nothing to save.
            assert!(!ui.get_dirty());
            let said = if rtl {
                "عادت المواضع المحددة للحجب. لم يُحجب شيء بعد."
            } else {
                "The marks to black out are back. Nothing is blacked out yet."
            };
            assert_eq!(ui.get_status(), said);
            assert_eq!(folder.copies().len(), 1, "it is not used yet");
            // Each press is one step still. Without a mark there is nothing to keep.
            red.invoke_undo();
            settle(ui.window());
            assert_eq!(red.get_count(), 1);
            red.invoke_undo();
            settle(ui.window());
            assert_eq!(red.get_count(), 0);
            wait_until("end of the copy", || folder.copies().is_empty());
            tabs.finish();
            assert!(folder.is_empty());
            ui.hide().unwrap();
        }
    });
}

#[test]
fn marks_come_back_with_the_changes_and_go_when_they_are_not_wanted() {
    on_ui_thread(|| {
        let folder = Folder::new("marks-changes");
        let path = folder.form("a.pdf");
        let (ui, tabs, _) = folder.window(false, &[&path]);
        fill(&ui, "Mona");
        tabs.keep_now();
        wait_until("a copy", || folder.copies().len() == 1);
        // Marks alone make the copy one that is behind.
        mark_places(&ui);
        assert!(tabs.keep_for_shutdown(Duration::from_secs(20)));
        tabs.stop_at_once();
        ui.hide().unwrap();

        let (ui, tabs, _) = folder.window(false, &[]);
        click(ui.window(), "Get them back");
        settle(ui.window());
        assert!(ui.get_dirty() && place(&ui).1 == "Mona");
        assert_eq!(ui.global::<Redacting>().get_count(), 2);
        assert_eq!(
            ui.get_status(),
            "The changes and the marks to black out are back. Save the file to keep the changes."
        );
        // They go with the file that is closed over them, and nobody is asked again.
        let question = ui.global::<CloseQuestion>();
        tabs.close(0);
        assert!(question.get_open());
        question.invoke_answer(CloseAnswer::Discard);
        settle(ui.window());
        assert_eq!(count(&ui), 0);
        tabs.finish();
        assert!(folder.is_empty());
        ui.hide().unwrap();
    });
}

/// The bar about the copy is open while the person already marks something in the same file.
#[test]
fn a_file_with_marks_of_its_own_stays_beside_the_copy() {
    on_ui_thread(|| {
        let folder = Folder::new("marks-beside");
        let path = folder.form("a.pdf");
        folder.stopped(&path, "Mona");
        let (ui, tabs, _) = folder.window(false, &[&path]);
        mark_places(&ui);
        ui.global::<Recover>().invoke_answer(RecoverAnswer::GetBack);
        settle(ui.window());
        assert_eq!(count(&ui), 2);
        assert_eq!(ui.global::<Redacting>().get_count(), 0);
        tabs.select(0);
        settle(ui.window());
        assert_eq!(ui.global::<Redacting>().get_count(), 2);
        tabs.finish();
        ui.hide().unwrap();
    });
}

#[test]
fn later_asks_again_and_not_keeping_deletes_the_copies() {
    on_ui_thread(|| {
        let folder = Folder::new("later");
        let path = folder.form("a.pdf");
        folder.stopped(&path, "Mona");
        for answer in ["Later", "Delete them"] {
            let (ui, tabs, _) = folder.window(false, &[]);
            assert!(asked(&ui), "{answer}");
            let ask = ui.global::<Recover>();
            assert!(ask.get_text().contains(ask.get_when().as_str()) && !ask.get_late());
            // One click deletes nothing: the files are named first.
            for back in ["Back", "\u{1b}"] {
                click(ui.window(), "Don't keep them");
                settle(ui.window());
                let text = ask.get_text();
                assert!(text.contains("Delete") && text.contains("a.pdf"), "{text}");
                if back.len() > 1 {
                    click(ui.window(), back);
                } else {
                    key(ui.window(), back);
                }
                settle(ui.window());
                assert!(asked(&ui) && !ask.get_sure());
            }
            // Escape in the document is not an answer.
            ui.invoke_focus_viewer();
            settle(ui.window());
            key(ui.window(), Key::Escape);
            settle(ui.window());
            assert!(asked(&ui));
            if answer == "Delete them" {
                click(ui.window(), "Don't keep them");
                settle(ui.window());
            }
            click(ui.window(), answer);
            settle(ui.window());
            assert!(!asked(&ui) && count(&ui) == 0);
            tabs.finish();
            ui.hide().unwrap();
        }
        assert!(folder.is_empty());
    });
}

#[test]
fn nothing_is_kept_after_undo_or_when_the_changes_are_not_wanted() {
    on_ui_thread(|| {
        let folder = Folder::new("dropped");
        let path = folder.form("a.pdf");
        let (ui, tabs, _) = folder.window(false, &[&path]);
        fill(&ui, "Mona");
        tabs.keep_now();
        wait_until("a copy", || folder.copies().len() == 1);
        while ui.get_can_undo() {
            ui.invoke_organize_undo();
            settle(ui.window());
        }
        assert!(!ui.get_dirty());
        wait_until("end of the copy", || folder.copies().is_empty());

        fill(&ui, "Sami");
        tabs.keep_now();
        wait_until("another copy", || folder.copies().len() == 1);
        tabs.close(0);
        let question = ui.global::<CloseQuestion>();
        assert!(question.get_open());
        question.invoke_answer(CloseAnswer::Discard);
        settle(ui.window());
        assert_eq!(count(&ui), 0);
        tabs.finish();
        assert!(folder.is_empty());
        ui.hide().unwrap();
    });
}

#[test]
fn the_copy_of_a_locked_file_asks_for_its_password() {
    on_ui_thread(|| {
        let folder = Folder::new("locked");
        let path = folder.0.join("a.pdf");
        let word = password();
        let bytes = sample_form::bytes(false, 0);
        let mut edit = EditSession::open(bytes, Limits::attachment()).unwrap();
        let lock = Protection::new(&word, &none(), Allowed::default()).unwrap();
        edit.protect(Some(lock)).unwrap();
        std::fs::write(&path, edit.save_bytes(SaveMode::Compact).unwrap()).unwrap();

        let (ui, tabs, _) = folder.window(false, &[&path]);
        ui.invoke_unlock_password(word.as_str().into());
        settle(ui.window());
        // Comments and forms of a locked file stay as they are, but its pages can be turned.
        ui.invoke_organize_rotate(90);
        settle(ui.window());
        assert!(ui.get_dirty());
        tabs.keep_now();
        tabs.stop_at_once();
        ui.hide().unwrap();
        let copy = std::fs::read(&folder.copies()[0]).unwrap();
        let opened = EditSession::from_recovery(&copy, None, Limits::attachment());
        assert!(matches!(opened, Err(Error::PasswordRequired)));

        // Closed without the password, it is still there the next time.
        for unlock in [false, true] {
            let (ui, tabs, _) = folder.window(false, &[]);
            assert!(asked(&ui));
            click(ui.window(), "Get them back");
            settle(ui.window());
            assert!(ui.get_password_required());
            if unlock {
                ui.invoke_unlock_password(word.as_str().into());
                settle(ui.window());
                assert!(ui.get_dirty());
                let card = ui.get_organizer_cards().row_data(0).unwrap();
                assert_eq!(card.rotation, 90);
            }
            tabs.close(0);
            settle(ui.window());
            if unlock {
                let question = ui.global::<CloseQuestion>();
                assert!(question.get_open());
                question.invoke_answer(CloseAnswer::Discard);
                settle(ui.window());
            }
            tabs.finish();
            assert_eq!(folder.copies().len(), usize::from(!unlock));
            ui.hide().unwrap();
        }
        assert!(folder.is_empty());
    });
}

#[test]
fn a_saved_or_undone_file_has_no_copy_from_that_moment() {
    on_ui_thread(|| {
        for undo in [false, true] {
            let folder = Folder::new(if undo { "at-once-undo" } else { "at-once-save" });
            let path = folder.form("a.pdf");
            let (ui, tabs, _) = folder.window(false, &[&path]);
            fill(&ui, "Mona");
            tabs.keep_now();
            wait_until("a copy", || folder.copies().len() == 1);
            if undo {
                while ui.get_can_undo() {
                    ui.invoke_organize_undo();
                }
            } else {
                assert!(ui.invoke_save_answered(false, false));
            }
            settle(ui.window());
            assert!(!ui.get_dirty());
            // The app stops now, and there was no time to wait for.
            tabs.stop_at_once();
            assert!(folder.copies().is_empty(), "undo: {undo}");
            ui.hide().unwrap();
        }
    });
}

#[test]
fn a_copy_that_failed_is_made_later_and_the_person_hears_of_it() {
    on_ui_thread(|| {
        let folder = Folder::new("failed");
        let path = folder.form("a.pdf");
        let (ui, tabs, _) = folder.window(false, &[&path]);
        let own = std::fs::read_dir(folder.unsaved()).unwrap().flatten();
        let own = own.map(|f| f.path()).find(|p| p.is_dir()).unwrap();
        std::fs::remove_dir(&own).unwrap();
        fill(&ui, "Mona");
        wait_until("a word about it", || {
            tabs.keep_now();
            ui.get_error_text().contains("can't keep a copy")
        });
        assert!(ui.get_error_text().contains("a.pdf"));
        std::fs::create_dir(&own).unwrap();
        // The same changes again, without another edit.
        wait_until("a copy", || {
            tabs.keep_now();
            folder.copies().len() == 1
        });
        let rest = std::fs::read_dir(&own).unwrap().flatten();
        assert!(rest
            .into_iter()
            .all(|f| f.path().extension().is_some_and(|e| e != "part")));
        ui.invoke_organize_undo();
        tabs.finish();
        ui.hide().unwrap();
    });
}

#[test]
fn a_failed_copy_is_tried_again_by_itself() {
    on_ui_thread(|| {
        let folder = Folder::new("by-itself");
        let path = folder.form("a.pdf");
        let (ui, tabs, _) = folder.window(false, &[&path]);
        let own = std::fs::read_dir(folder.unsaved()).unwrap().flatten();
        let own = own.map(|f| f.path()).find(|p| p.is_dir()).unwrap();
        std::fs::remove_dir(&own).unwrap();
        fill(&ui, "Mona");
        tabs.keep_now();
        // Let the writer fail and the window hear of it.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        wait_until("the failure", || std::time::Instant::now() > until);
        std::fs::create_dir(&own).unwrap();
        // Nobody calls keep_now from here on.
        wait_until("a copy", || folder.copies().len() == 1);
        ui.invoke_organize_undo();
        tabs.finish();
        ui.hide().unwrap();
    });
}

#[test]
fn a_file_that_fails_does_not_hold_up_the_others() {
    on_ui_thread(|| {
        let folder = Folder::new("others");
        let (one, two) = (folder.form("a.pdf"), folder.form("b.pdf"));
        let (ui, tabs, _) = folder.window(false, &[&one, &two]);
        let own = std::fs::read_dir(folder.unsaved()).unwrap().flatten();
        let own = own.map(|f| f.path()).find(|p| p.is_dir()).unwrap();
        // The first copy cannot take its place, whatever is tried.
        std::fs::create_dir(own.join("1.unsaved")).unwrap();
        tabs.select(0);
        settle(ui.window());
        fill(&ui, "Mona");
        wait_until("a word about it", || {
            tabs.keep_now();
            ui.get_error_text().contains("can't keep a copy")
        });
        // The next try for the first file is far away by now.
        tabs.select(1);
        settle(ui.window());
        fill(&ui, "Sami");
        wait_until("the copy of the other file", || {
            own.join("2.unsaved").is_file()
        });
        tabs.stop_at_once();
        ui.hide().unwrap();
    });
}

#[test]
fn a_copy_without_the_latest_changes_says_so() {
    on_ui_thread(|| {
        let folder = Folder::new("late");
        let path = folder.form("a.pdf");
        let (ui, tabs, _) = folder.window(false, &[&path]);
        fill(&ui, "Mona");
        tabs.keep_now();
        wait_until("a copy", || folder.copies().len() == 1);

        // Pages of a file with a password come in, and nobody may keep them unlocked.
        let word = password();
        let mut other =
            EditSession::open(sample_form::bytes(false, 0), Limits::attachment()).unwrap();
        let lock = Protection::new(&word, &none(), Allowed::default()).unwrap();
        other.protect(Some(lock)).unwrap();
        let other = other.save_bytes(SaveMode::Compact).unwrap();
        let session = tabs.session().unwrap();
        let added = session
            .borrow_mut()
            .organize_insert_pdf_bytes(other, Some(&word), None, 1);
        assert!(added.unwrap() > 0);
        tabs.keep_now();
        wait_until("a word about it", || {
            ui.get_error_text().contains("another file with a password")
        });
        let late = folder.copies()[0].with_extension("late");
        assert!(late.exists());
        // Without those pages the copy lacks nothing, until they are there again.
        ui.invoke_organize_undo();
        settle(ui.window());
        tabs.keep_now();
        wait_until("a whole copy", || !late.exists());
        ui.invoke_organize_redo();
        settle(ui.window());
        wait_until("a copy that lacks something", || {
            tabs.keep_now();
            late.exists()
        });
        tabs.stop_at_once();
        ui.hide().unwrap();
        assert_eq!(folder.copies().len(), 1);

        let (ui, tabs, _) = folder.window(false, &[]);
        let ask = ui.global::<Recover>();
        assert!(ask.get_late());
        let text = ask.get_text();
        assert!(text.contains("without the later ones"), "{text}");
        click(ui.window(), "Get them back");
        settle(ui.window());
        assert_eq!(place(&ui).1, "Mona");
        let status = ui.get_status();
        assert!(status.contains("not the latest"), "{status}");
        tabs.finish();
        ui.hide().unwrap();
    });
}

#[test]
fn a_copy_that_cannot_be_read_is_offered_once_and_stays() {
    on_ui_thread(|| {
        let folder = Folder::new("unreadable");
        let path = folder.form("a.pdf");
        folder.stopped(&path, "Mona");
        let copy = folder.copies().remove(0);
        std::fs::write(&copy, b"wathaeq-unsaved from another time").unwrap();
        let (ui, tabs, _) = folder.window(false, &[]);
        assert!(asked(&ui));
        click(ui.window(), "Get them back");
        settle(ui.window());
        let text = ui.get_error_text();
        assert!(
            text.contains("a.pdf") && text.contains("not deleted"),
            "{text}"
        );
        tabs.finish();
        ui.hide().unwrap();

        let (ui, tabs, _) = folder.window(false, &[]);
        assert!(!asked(&ui));
        tabs.finish();
        ui.hide().unwrap();
        assert!(copy.with_extension("unreadable").exists());
    });
}

/// The copy that 0.1.36 kept, and one that this version can't read yet.
#[test]
fn copies_of_other_versions_are_not_lost() {
    on_ui_thread(|| {
        let folder = Folder::new("versions");
        let (one, two) = (folder.form("a.pdf"), folder.form("b.pdf"));
        folder.all_stopped(&[&one, &two], "Mona");
        let of = |name: &str| {
            let mut copies = folder.copies().into_iter();
            let is = |copy: &PathBuf| {
                let file = std::fs::read_to_string(copy.with_extension("txt")).unwrap();
                file.ends_with(name)
            };
            copies.find(is).unwrap()
        };
        let copies = [of("a.pdf"), of("b.pdf")];
        let old = include_bytes!("../../wathaeq-core/tests/data/recovery-1.unsaved");
        std::fs::write(&copies[0], old).unwrap();
        let mut newer = std::fs::read(&copies[1]).unwrap();
        newer[16..20].copy_from_slice(&50u32.to_le_bytes());
        std::fs::write(&copies[1], &newer).unwrap();

        let (ui, tabs, _) = folder.window(false, &[]);
        // Only the older one is offered, and the other one is named.
        assert_eq!(ui.global::<Recover>().get_count(), 1);
        let said = "There are unsaved changes to \u{2068}b.pdf\u{2069} from a newer version of \
                    Wathaeq. Update Wathaeq to get them back.";
        assert_eq!(ui.get_error_text(), said);
        click(ui.window(), "Get them back");
        settle(ui.window());
        assert_eq!((ui.get_doc_title().as_str(), ui.get_pages()), ("a.pdf", 3));
        assert!(ui.get_dirty());
        // The file that shows now does not take the line about the other one away.
        assert!(ui.get_error_text().contains(said));
        tabs.finish();
        ui.hide().unwrap();

        // Whatever is answered about others, it stays as it was.
        let (ui, tabs, _) = folder.window(true, &[]);
        assert!(ui.get_error_text().contains("إصدار أحدث"));
        if asked(&ui) {
            ui.global::<Recover>().invoke_answer(RecoverAnswer::Drop);
            settle(ui.window());
        }
        tabs.finish();
        ui.hide().unwrap();
        assert_eq!(std::fs::read(&copies[1]).unwrap(), newer);
        assert!(copies[1].with_extension("txt").exists());
    });
}

#[test]
fn what_cannot_be_read_stays_when_the_rest_comes_back() {
    on_ui_thread(|| {
        let folder = Folder::new("rest");
        let (one, two) = (folder.form("a.pdf"), folder.form("b.pdf"));
        folder.all_stopped(&[&one, &two], "Mona");
        let mut copies = folder.copies();
        copies.sort();
        assert_eq!(copies.len(), 2);
        let good = std::fs::read(&copies[0]).unwrap();
        std::fs::write(&copies[1], b"wathaeq-unsaved from another time").unwrap();
        // The first one cannot be opened for another reason.
        std::fs::remove_file(&copies[0]).unwrap();
        std::fs::create_dir(&copies[0]).unwrap();

        let (ui, tabs, _) = folder.window(false, &[]);
        click(ui.window(), "Get them back");
        settle(ui.window());
        let text = ui.get_error_text();
        assert!(
            text.contains("won't offer it again") && text.contains("offers it again"),
            "{text}"
        );
        tabs.finish();
        ui.hide().unwrap();
        std::fs::remove_dir(&copies[0]).unwrap();
        std::fs::write(&copies[0], good).unwrap();

        let (ui, tabs, _) = folder.window(false, &[]);
        assert_eq!(ui.global::<Recover>().get_count(), 1);
        click(ui.window(), "Get them back");
        settle(ui.window());
        assert_eq!(place(&ui).1, "Mona");
        tabs.finish();
        ui.hide().unwrap();
        assert!(copies[1].with_extension("unreadable").exists());
    });
}

/// `retina-{ar,en}-recover-{dark,light}.png` and `-recover-three-`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let folder = Folder::new(&format!("shot-{lang}"));
            let path = folder.form(if rtl { "عقد.pdf" } else { "Agreement.pdf" });
            folder.stopped(&path, "Mona");
            let (ui, tabs, _) = folder.window(rtl, &[&path]);
            assert!(find(ui.window(), if rtl { "لاحقًا" } else { "Later" }).is_some());
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                paper.set_choice(if dark { 1 } else { -1 });
                picture(&ui, &dir.join(format!("retina-{lang}-recover-{theme}.png")));
            }
            tabs.finish();

            // Closing over a print job that was held back.
            let folder = Folder::new(&format!("shot-held-{lang}"));
            let path = folder.form("a.pdf");
            let (ui, tabs, _) = folder.window(rtl, &[&path]);
            print(&ui, true);
            ui.window().dispatch_event(WindowEvent::CloseRequested);
            settle(ui.window());
            let question = ui.global::<CloseQuestion>();
            assert!(question.get_waits() == CloseWaits::Print);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                paper.set_choice(if dark { 1 } else { -1 });
                let name = format!("retina-{lang}-close-held-{theme}.png");
                picture(&ui, &dir.join(name));
            }
            ui.global::<PrintState>().invoke_close();
            tabs.finish();
            ui.hide().unwrap();

            // Names that need more than one line.
            let folder = Folder::new(&format!("shot-three-{lang}"));
            let names = if rtl {
                [
                    "عقد إيجار مكتب الشركة في برج الخليج الطابق الثاني عشر 2026.pdf",
                    "محضر اجتماع مجلس الإدارة مع ملاحظات الأعضاء.pdf",
                    "طلب تجديد رخصة النشاط التجاري والمرفقات.pdf",
                ]
            } else {
                [
                    "Office lease agreement, Gulf Tower, twelfth floor, 2026.pdf",
                    "Minutes of the board meeting with the members' notes.pdf",
                    "Application to renew the trade licence, with attachments.pdf",
                ]
            };
            let paths = names.map(|name| folder.form(name));
            let all: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
            folder.all_stopped(&all, "Mona");
            let (ui, tabs, _) = folder.window(rtl, &all[..1]);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            let drop = if rtl {
                "عدم الاحتفاظ بها"
            } else {
                "Don't keep them"
            };
            click(ui.window(), drop);
            settle(ui.window());
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                paper.set_choice(if dark { 1 } else { -1 });
                let name = format!("retina-{lang}-recover-three-{theme}.png");
                picture(&ui, &dir.join(name));
            }
            tabs.finish();
        }
    });
}
