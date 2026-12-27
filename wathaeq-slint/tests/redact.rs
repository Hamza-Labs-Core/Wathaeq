// SPDX-License-Identifier: MPL-2.0
//! Blacking out through the real window: marking, the new file, and what stays as it was.
mod common;

use common::{
    cropped, hold, key, let_go, line_at, move_to, on_ui_thread, pages, picture, sample_form,
    settle, tap, text_starting, wait_until, wheel,
};
use slint::{
    platform::{Key, PointerEventButton, WindowEvent},
    ComponentHandle, LogicalPosition, Model,
};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use wathaeq_core::{Allowed, Document, EditSession, Limits, Protection, SaveMode};
use wathaeq_slint::drives::silence;
use wathaeq_slint::{
    Bookmarks, CloseAnswer, CloseQuestion, Forms, Markup, Numbering, PartsWriter, PrintState,
    Redacting, TabSet, Tabs, ViewerWindow,
};

/// Writes the copy beside the file, as the app does.
struct Beside;

impl PartsWriter for Beside {
    fn extracted(&self, _: &Path, _: &[u8]) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn redacted(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
        let path = source.with_file_name("new.pdf");
        std::fs::write(&path, bytes)?;
        Ok(path)
    }
    fn smaller(&self, source: &Path, _: &[u8]) -> std::io::Result<PathBuf> {
        Ok(source.into())
    }
    fn folder(&self, _: &Path) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn part(&self, _: &Path, _: &str, _: &[u8]) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn abandon(&self, _: &Path, _: &[String]) {}
}

struct Folder(PathBuf);
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sample(rtl: bool) -> Vec<u8> {
    let lang = if rtl { "ar" } else { "en" };
    let path = format!("../docs/samples/agreement-{lang}.pdf");
    std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap()
}

fn window(name: &str, rtl: bool, bytes: &[u8]) -> (ViewerWindow, Rc<TabSet>, Folder) {
    let folder = std::env::temp_dir().join(format!("wathaeq-black-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let title = if rtl { "عقد.pdf" } else { "agreement.pdf" };
    let file = folder.join(title);
    std::fs::write(&file, bytes).unwrap();
    let (ui, tabs, _, _) = common::tabbed(rtl);
    tabs.set_parts_writer(Arc::new(Beside));
    tabs.open(file);
    settle(ui.window());
    (ui, tabs, Folder(folder))
}

fn open(bytes: Vec<u8>) -> Document {
    Document::open(bytes, Limits::standalone()).unwrap()
}

fn text(doc: &Document) -> String {
    doc.page_text(0).unwrap().text.clone()
}

/// Select the `nth` place where `word` is.
fn select(ui: &ViewerWindow, bytes: &[u8], word: &str, nth: usize) {
    let doc = open(bytes.to_vec());
    let page = doc.page_text(0).unwrap();
    let (start, _) = page.text.match_indices(word).nth(nth).unwrap();
    let glyphs: Vec<_> = page
        .glyphs
        .iter()
        .filter(|g| g.byte_start >= start && g.byte_end <= start + word.len())
        .collect();
    let (a, b) = (glyphs[0].rect, glyphs[glyphs.len() - 1].rect);
    let y = a.y + a.h / 2.;
    let (from, to) = if a.x < b.x {
        (a.x + 0.1, b.x + b.w - 0.1)
    } else {
        (a.x + a.w - 0.1, b.x + 0.1)
    };
    ui.invoke_select(0, from, y, false);
    ui.invoke_select(0, to, y, true);
}

fn search(ui: &ViewerWindow, word: &str) {
    ui.invoke_find(word.into(), false);
    wait_until("search results", || {
        !ui.get_status().is_empty() && !ui.get_status().contains('…')
    });
    settle(ui.window());
}

fn finish(ui: &ViewerWindow) {
    wait_until("the new file", || !ui.global::<Redacting>().get_busy());
    settle(ui.window());
}

/// No password.
fn none() -> String {
    String::new()
}

#[test]
fn marked_words_are_gone_from_the_copy_and_the_file_stays() {
    on_ui_thread(|| {
        for (rtl, word) in [(false, "equipment"), (true, "توريد")] {
            let bytes = sample(rtl);
            let before = text(&open(bytes.clone()));
            let times = before.matches(word).count();
            assert!(times > 1, "{before}");
            let (ui, tabs, folder) = window("words", rtl, &bytes);
            let red = ui.global::<Redacting>();
            assert!(red.get_available());
            select(&ui, &bytes, word, 0);
            ui.invoke_run_command("redact".into());
            settle(ui.window());
            assert!(red.get_open());
            assert_eq!(red.get_count(), 1, "the selection is marked at once");
            assert_eq!(red.invoke_boxes(0, 0).row_count(), 1);
            red.invoke_apply();
            assert!(red.get_busy());
            finish(&ui);

            let new = std::fs::read(folder.0.join("new.pdf")).unwrap();
            let after = text(&open(new));
            assert_eq!(after.matches(word).count(), times - 1, "{after}");
            assert_eq!(tabs.path(), Some(folder.0.join("new.pdf")));
            let report = red.get_report();
            assert!(report.contains("new.pdf"), "{report}");
            // The spaces beside a word can touch its area. No other letter does.
            let seen = |text: &str| text.chars().filter(|c| !c.is_whitespace()).count();
            let count = word.chars().count();
            assert_eq!(seen(&before) - seen(&after), count, "{after}");
            let letters = if rtl { "الحروف: " } else { "letters: " };
            let said = |n| report.contains(&format!("{letters}{n}"));
            assert!((count..=count + 2).any(said), "{report}");
            assert!(!red.get_open());
            assert_eq!(red.get_count(), 0);
            // The file that was open is as it was, without a change waiting to be saved.
            let file = std::fs::read_dir(&folder.0)
                .unwrap()
                .map(|f| f.unwrap().path())
                .find(|p| !p.ends_with("new.pdf"))
                .unwrap();
            assert_eq!(std::fs::read(file).unwrap(), bytes);
            tabs.select(0);
            settle(ui.window());
            assert!(!ui.get_dirty());
            assert_eq!(red.get_report(), "", "it was about the other file");
            let _ = ui.hide();
        }
    });
}

#[test]
fn search_results_are_marked_together_and_taken_back_together() {
    on_ui_thread(|| {
        let bytes = sample(false);
        let (ui, _tabs, folder) = window("found", false, &bytes);
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        red.invoke_mark_found();
        assert!(ui.get_status().contains("Search"), "{}", ui.get_status());
        red.invoke_add_area(0, 10., 10., 60., 40.);
        red.invoke_add_area(0, 10., 10., 11., 11.);
        assert_eq!(red.get_count(), 1, "a slip of the hand marks nothing");

        search(&ui, "Studio");
        red.invoke_mark_found();
        let all = red.get_count();
        assert!(all > 2, "{all}");
        red.invoke_mark_found();
        assert_eq!(red.get_count(), all, "nothing is marked twice");
        ui.invoke_focus_viewer();
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Control.into(),
        });
        key(ui.window(), "z");
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::Control.into(),
        });
        assert_eq!(red.get_count(), 1);

        // Closing keeps the marks for the next time.
        key(ui.window(), Key::Escape);
        assert!(!red.get_open());
        assert_eq!(ui.global::<Markup>().get_tool(), 0);
        ui.invoke_run_command("redact".into());
        red.invoke_mark_found();
        assert_eq!(red.get_count(), all);
        red.invoke_apply();
        finish(&ui);
        let after = text(&open(std::fs::read(folder.0.join("new.pdf")).unwrap()));
        assert!(!after.to_lowercase().contains("studio"), "{after}");
    });
}

#[test]
fn marks_stay_when_something_is_added_and_leave_with_their_page() {
    on_ui_thread(|| {
        let bytes = sample(false);
        let (ui, _tabs, folder) = window("pages", false, &bytes);
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        red.invoke_add_area(0, 10., 10., 60., 40.);
        // A comment moves nothing.
        let marks = ui.global::<Markup>();
        marks.invoke_place_note(0, 520., 300.);
        assert_eq!(red.get_count(), 1);
        // Nor does a title, and the bar says that titles are left out.
        let titles = ui.global::<Bookmarks>();
        titles.invoke_add(0, 0.0);
        titles.set_draft("A title".into());
        titles.invoke_settle(true);
        assert_eq!((red.get_count(), red.get_has_outline()), (1, true));
        ui.invoke_organize_insert_blank();
        settle(ui.window());
        assert_eq!((red.get_count(), red.get_lost()), (1, 0));
        ui.invoke_organize_rotate_page(0, 90);
        settle(ui.window());
        assert_eq!((red.get_count(), red.get_lost()), (0, 1));
        red.invoke_apply();
        assert!(!red.get_busy());
        assert!(
            ui.get_error_text().contains("Mark"),
            "{}",
            ui.get_error_text()
        );
        assert!(!folder.0.join("new.pdf").exists());
    });
}

/// Press on the first page, let the drive answer, and let go.
#[test]
fn what_the_pointer_began_ends_on_its_own_page() {
    on_ui_thread(|| {
        for tool in [5, 1, 4] {
            let (ui, tabs, folder) = window("held", false, &sample_form::after(false, 0, 1));
            let marks = ui.global::<Markup>();
            let red = ui.global::<Redacting>();
            let far = folder.0.join("far");
            std::fs::create_dir(&far).unwrap();
            let other = far.join("other.pdf");
            std::fs::write(&other, sample(false)).unwrap();
            let more = open(sample(false)).page_count() as i32;
            if tool == 5 {
                ui.invoke_run_command("redact".into());
            } else {
                marks.set_open(true);
                marks.set_tool(tool);
            }
            settle(ui.window());

            let gone = silence(&far);
            tabs.add_files(vec![other], "", Some(0));
            // The first page is empty and higher than the window.
            let button = PointerEventButton::Left;
            let at = |x, y| LogicalPosition::new(x, y);
            let send = |event| ui.window().dispatch_event(event);
            let position = at(700., 500.);
            send(WindowEvent::PointerMoved { position });
            send(WindowEvent::PointerPressed { position, button });
            send(WindowEvent::PointerMoved {
                position: at(760., 540.),
            });
            drop(gone);
            let start = std::time::Instant::now();
            wait_until("a while", || start.elapsed().as_millis() > 600);
            assert_eq!(ui.get_pages(), 2, "{tool}");
            assert_eq!(ui.get_error_text(), "", "{tool}");
            let position = at(800., 580.);
            send(WindowEvent::PointerMoved { position });
            send(WindowEvent::PointerReleased { position, button });
            if tool == 5 {
                assert_eq!(red.get_count(), 1);
                assert_eq!(red.invoke_boxes(0, 0).row_count(), 1);
                wait_until("line", || {
                    ui.get_error_text().contains("marked to black out")
                });
                assert_eq!((red.get_count(), ui.get_pages()), (1, 2));
                assert_eq!(red.invoke_boxes(0, 0).row_count(), 1);
            } else {
                settle(ui.window());
                let pages = || -> Vec<i32> { marks.get_cards().iter().map(|c| c.page).collect() };
                assert_eq!(pages(), [0], "{tool}");
                assert_eq!(ui.get_pages(), 2, "{tool}");
                if tool == 1 {
                    // The pen is put down.
                    marks.set_tool(0);
                    wait_until("pages", || ui.get_pages() == 2 + more);
                    settle(ui.window());
                    // The new page brings two comments of its own.
                    assert_eq!(pages(), [0, 0, more]);
                }
            }
            let _ = ui.hide();
        }
    });
}

#[test]
fn a_picture_in_front_of_a_mark_pushes_it_on() {
    on_ui_thread(|| {
        let (ui, tabs, folder) = marked("picture", false);
        let red = ui.global::<Redacting>();
        let picture = folder.0.join("a.jpg");
        std::fs::write(&picture, include_bytes!("library.jpg")).unwrap();
        tabs.add_files(vec![picture], "", Some(1));
        settle(ui.window());
        assert_eq!((ui.get_pages(), red.get_count(), red.get_lost()), (3, 3, 0));
        let on = [0, 1, 2].map(|page| red.invoke_boxes(page, 0).row_count());
        assert_eq!(on, [1, 0, 2]);
        // Later changes that move nothing leave them there.
        ui.global::<Markup>().invoke_place_note(0, 120., 100.);
        settle(ui.window());
        let on = [0, 1, 2].map(|page| red.invoke_boxes(page, 0).row_count());
        assert_eq!((on, red.get_lost()), ([1, 0, 2], 0));
    });
}

/// Marks that were made while a drive is waited for are not lost when it answers.
#[test]
fn marks_stay_when_pages_come_from_other_files() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let bytes = sample(rtl);
            let name = if rtl { "marks-ar" } else { "marks" };
            let (ui, tabs, folder) = window(name, rtl, &bytes);
            let pages = ui.get_pages();
            let red = ui.global::<Redacting>();
            let far = folder.0.join("far");
            std::fs::create_dir(&far).unwrap();
            let other = far.join("other.pdf");
            std::fs::write(&other, &bytes).unwrap();

            let gone = silence(&far);
            tabs.add_files(vec![other.clone()], "", Some(0));
            ui.invoke_run_command("redact".into());
            red.invoke_add_area(0, 10., 10., 60., 40.);
            assert_eq!(red.get_count(), 1);
            drop(gone);
            wait_until("line", || {
                let said = if rtl {
                    "محددة للحجب"
                } else {
                    "marked to black out"
                };
                ui.get_error_text().contains(said)
            });
            assert_eq!((red.get_count(), ui.get_pages()), (1, pages));

            // Files that come at once push the marks on with their page.
            tabs.add_files(vec![other.clone(), other.clone()], "", Some(0));
            settle(ui.window());
            assert_eq!(ui.get_error_text(), "");
            assert_eq!(ui.get_pages(), 3 * pages);
            assert_eq!(red.get_count(), 1);
            assert_eq!(red.invoke_boxes(0, 0).row_count(), 0);
            assert_eq!(red.invoke_boxes(2 * pages, 0).row_count(), 1);
            // And so does the merge list, whose pages come at the end.
            tabs.add_files(vec![other], "", None);
            ui.invoke_organize_merge_apply();
            settle(ui.window());
            assert_eq!(ui.get_pages(), 4 * pages);
            assert_eq!(red.invoke_boxes(2 * pages, 0).row_count(), 1);
            // Undo takes them away, and the mark stays on its page.
            for left in [3 * pages, pages] {
                ui.invoke_organize_undo();
                settle(ui.window());
                assert_eq!(ui.get_pages(), left);
                assert_eq!((red.get_count(), red.get_lost()), (1, 0));
                assert_eq!(red.invoke_boxes(left - pages, 0).row_count(), 1);
            }
            let _ = ui.hide();
        }
    });
}

/// Where the window is while the pages change.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Bar {
    Open,
    Closed,
    OtherTab,
}

const LOST: [&str; 2] = ["Marks removed after", "تحديدات أُزيلت بعد"];

/// An empty page and a form behind it, with a mark on the first and two on the second.
fn marked(name: &str, rtl: bool) -> (ViewerWindow, Rc<TabSet>, Folder) {
    let bytes = sample_form::after(rtl, 0, 1);
    let (ui, tabs, folder) = window(name, rtl, &bytes);
    let red = ui.global::<Redacting>();
    ui.invoke_run_command("redact".into());
    settle(ui.window());
    red.invoke_add_area(0, 10., 10., 60., 40.);
    red.invoke_add_area(1, 10., 10., 60., 40.);
    red.invoke_add_area(1, 10., 60., 60., 90.);
    assert_eq!((red.get_count(), red.get_lost()), (3, 0));
    (ui, tabs, folder)
}

/// With the bar closed nothing on the page shows the marks, so the print window tells of them.
#[test]
fn marks_behind_a_closed_bar_are_told_before_printing() {
    on_ui_thread(|| {
        for (rtl, words) in [(false, "not blacked out yet"), (true, "لم تُحجب بعد")] {
            let (ui, _tabs, _folder) = marked("print", rtl);
            let print = ui.global::<PrintState>();
            ui.invoke_print();
            assert!(!print.get_open(), "the bar is open");
            ui.global::<Redacting>().invoke_close();
            settle(ui.window());
            ui.invoke_print();
            assert!(print.get_open());
            wait_until("the pages", || {
                print.invoke_refresh();
                !print.get_notes().is_empty()
            });
            assert!(print.get_notes().contains(words), "{}", print.get_notes());
            assert!(!print.get_can_save() && !print.get_why_not_saved().is_empty());
            print.invoke_close();
            let _ = ui.hide();
        }
    });
}

#[test]
fn marks_that_are_not_used_are_asked_about() {
    on_ui_thread(|| {
        let (ui, tabs, folder) = marked("unused", false);
        let question = ui.global::<CloseQuestion>();
        let close = || {
            ui.window().dispatch_event(WindowEvent::CloseRequested);
            settle(ui.window());
        };
        let bar = "What you marked to black out is not blacked out yet. Close anyway?";
        // Also when another file shows.
        let other = folder.0.join("other.pdf");
        std::fs::write(&other, sample(false)).unwrap();
        tabs.open(other);
        settle(ui.window());
        close();
        assert!(question.get_open() && question.get_unapplied());
        assert_eq!(ui.get_close_question(), bar);
        assert!(common::find(ui.window(), bar).is_some());
        question.invoke_answer(CloseAnswer::Cancel);
        settle(ui.window());
        assert!(ui.window().is_visible());
        assert_eq!(ui.global::<Redacting>().get_count(), 3);

        // Saving leaves them out, so the bar follows.
        ui.invoke_organize_insert_blank();
        let at = ui.global::<Tabs>().get_current() as usize;
        tabs.close(at);
        assert!(question.get_open() && !question.get_unapplied());
        question.invoke_answer(CloseAnswer::Save);
        settle(ui.window());
        assert!(!ui.get_dirty() && question.get_open() && question.get_unapplied());
        assert_eq!(ui.global::<Tabs>().get_items().row_count(), 2);
        question.invoke_answer(CloseAnswer::Discard);
        settle(ui.window());
        assert_eq!(ui.global::<Tabs>().get_items().row_count(), 1);
        close();
        assert!(!ui.window().is_visible());
    });
}

fn pump_for(ms: u64) {
    let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    while std::time::Instant::now() < end {
        common::pump();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn a_double_click_on_close_anyway_answers_for_one_file_only() {
    on_ui_thread(|| {
        let (ui, tabs, folder) = marked("double", false);
        let question = ui.global::<CloseQuestion>();
        let files = || ui.global::<Tabs>().get_items().row_count();
        let other = folder.0.join("other.pdf");
        std::fs::write(&other, sample(false)).unwrap();
        tabs.open(other);
        settle(ui.window());
        ui.global::<Redacting>()
            .invoke_add_area(0, 10., 10., 60., 40.);
        assert_eq!(ui.global::<Redacting>().get_count(), 1);
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        assert!(question.get_open() && question.get_unapplied());
        pump_for(700);
        common::click(ui.window(), "Close anyway");
        wait_until("the question about the next file", || {
            files() == 1 && question.get_open()
        });
        common::click(ui.window(), "Close anyway");
        settle(ui.window());
        assert!(question.get_open() && ui.window().is_visible() && files() == 1);
        // The keyboard starts at the answer that changes nothing.
        common::key(ui.window(), slint::platform::Key::Return);
        settle(ui.window());
        assert!(!question.get_open() && ui.window().is_visible());
        assert_eq!(ui.global::<Redacting>().get_count(), 3);
        let _ = ui.hide();
    });
}

/// The bar says what is still left out once the new file is there. With nothing left it goes
/// away, and the new file shows.
#[test]
fn the_bar_about_closing_follows_the_new_file() {
    on_ui_thread(|| {
        for typed in [true, false] {
            let (ui, _tabs, _folder) = marked("follows", false);
            let question = ui.global::<CloseQuestion>();
            let files = || ui.global::<Tabs>().get_items().row_count();
            if typed {
                ui.set_watermark_text("Draft 7".into());
            }
            ui.window().dispatch_event(WindowEvent::CloseRequested);
            settle(ui.window());
            assert!(question.get_open() && question.get_unapplied());
            assert!(ui.get_close_question().contains("not blacked out"));
            ui.global::<Redacting>().invoke_apply();
            if typed {
                wait_until("the shorter question", || {
                    ui.get_close_question()
                        == "Something you entered or chose is not in the document yet. Close anyway?"
                });
                assert!(question.get_open() && files() == 1);
                question.invoke_answer(CloseAnswer::Cancel);
            }
            wait_until("the tab of the new file", || files() == 2);
            assert!(!question.get_open() && ui.window().is_visible());
            let _ = ui.hide();
        }
    });
}

/// The question is about the file that shows, so the new file waits.
#[test]
fn the_new_file_does_not_come_behind_the_question_about_closing() {
    on_ui_thread(|| {
        let (ui, _tabs, folder) = marked("behind", false);
        let question = ui.global::<CloseQuestion>();
        let files = || ui.global::<Tabs>().get_items().row_count();
        ui.invoke_organize_insert_blank();
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        assert!(question.get_open());
        ui.global::<Redacting>().invoke_apply();
        wait_until("the new file", || folder.0.join("new.pdf").exists());
        for _ in 0..60 {
            common::pump();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(question.get_open() && files() == 1);
        question.invoke_answer(CloseAnswer::Cancel);
        wait_until("the tab of the new file", || files() == 2);
        assert!(!question.get_open() && !ui.global::<Redacting>().get_busy());
    });
}

#[test]
fn marks_stay_on_the_same_content_and_removed_ones_are_counted() {
    type Change = fn(&ViewerWindow);
    let watermark: Change = |ui| {
        ui.invoke_organize_apply_watermark("Draft".into(), 0.4, 45, false, false);
    };
    let bates: Change = |ui| ui.invoke_organize_apply_bates("A".into(), 1);
    // What is done, how many marks are left on both pages, and how many were removed.
    let changes: [(&str, Change, [usize; 2], i32); 16] = [
        (
            "numbers",
            |ui| ui.global::<Numbering>().invoke_apply(),
            [1, 2],
            0,
        ),
        ("watermark", watermark, [1, 2], 0),
        ("bates", bates, [1, 2], 0),
        (
            "strip",
            |ui| {
                ui.invoke_organize_apply_bates("A".into(), 1);
                ui.invoke_organize_strip_overlays();
            },
            [1, 2],
            0,
        ),
        (
            "comment",
            |ui| ui.global::<Markup>().invoke_place_note(0, 120., 100.),
            [1, 2],
            0,
        ),
        (
            "entry",
            |ui| {
                let forms = ui.global::<Forms>();
                let boxes = forms.invoke_boxes(1, forms.get_version());
                let day = boxes.iter().find(|b| b.label == "Tuesday").unwrap();
                forms.invoke_toggle(day.place);
                assert!(ui.get_dirty());
            },
            [1, 2],
            0,
        ),
        (
            "undo",
            |ui| {
                ui.invoke_organize_apply_watermark("Draft".into(), 0.4, 45, false, false);
                ui.invoke_organize_undo();
            },
            [1, 2],
            0,
        ),
        (
            "undo and redo",
            |ui| {
                ui.invoke_organize_apply_watermark("Draft".into(), 0.4, 45, false, false);
                ui.invoke_organize_undo();
                ui.invoke_organize_redo();
            },
            [1, 2],
            0,
        ),
        // The marks of the page behind it go along. What was on the page is gone with it.
        ("delete", |ui| ui.invoke_organize_delete_page(0), [2, 0], 0),
        (
            "delete, undo and redo",
            |ui| {
                ui.invoke_organize_delete_page(0);
                ui.invoke_organize_undo();
                ui.invoke_organize_redo();
            },
            [2, 0],
            0,
        ),
        (
            "rotate, then delete",
            |ui| {
                ui.invoke_organize_rotate_page(0, 90);
                ui.invoke_organize_delete_page(0);
            },
            [2, 0],
            0,
        ),
        (
            "delete and undo",
            |ui| {
                ui.invoke_organize_delete_page(0);
                ui.invoke_organize_undo();
            },
            [0, 2],
            1,
        ),
        ("move", |ui| ui.invoke_organize_drag_move(0, 1), [2, 1], 0),
        (
            "rotate",
            |ui| ui.invoke_organize_rotate_page(1, 90),
            [1, 0],
            2,
        ),
        // Another message comes after it.
        (
            "rotate, then numbers",
            |ui| {
                ui.invoke_organize_rotate_page(0, 90);
                ui.global::<Numbering>().invoke_apply();
            },
            [0, 2],
            1,
        ),
        // The page that was turned back is the one that was marked, but nobody marked it again.
        (
            "rotate and undo",
            |ui| {
                ui.invoke_organize_rotate_page(0, 90);
                ui.invoke_organize_undo();
            },
            [0, 2],
            1,
        ),
    ];
    on_ui_thread(move || {
        for (name, change, left, lost) in changes {
            for bar in [Bar::Open, Bar::Closed, Bar::OtherTab] {
                let case = format!("{name}, {bar:?}");
                let (ui, tabs, folder) = marked("same", false);
                let red = ui.global::<Redacting>();
                if bar == Bar::Closed {
                    red.invoke_close();
                }
                change(&ui);
                settle(ui.window());
                assert!(ui.get_error_text().is_empty(), "{case}");
                if bar == Bar::OtherTab {
                    let other = folder.0.join("other.pdf");
                    std::fs::write(&other, sample(false)).unwrap();
                    tabs.open(other);
                    settle(ui.window());
                    assert_eq!((red.get_count(), red.get_lost()), (0, 0), "{case}");
                    ui.global::<Tabs>().invoke_select(0);
                    settle(ui.window());
                }
                if bar != Bar::Open {
                    assert!(!red.get_open(), "{case}");
                    ui.invoke_run_command("redact".into());
                }
                ui.set_organize_mode(false);
                settle(ui.window());
                assert!(red.get_open(), "{case}");
                let on = [0, 1].map(|page| red.invoke_boxes(page, 0).row_count());
                assert_eq!(on, left, "{case}");
                assert_eq!(red.get_count() as usize, left[0] + left[1], "{case}");
                assert_eq!(red.get_lost(), lost, "{case}");
                let said = text_starting(ui.window(), LOST[0]);
                assert_eq!(said.is_some(), lost > 0, "{case}: {said:?}");
                if let Some(said) = said {
                    assert!(said.contains(&format!(": {lost}.")), "{case}: {said}");
                }
                let _ = ui.hide();
            }
        }
    });
}

#[test]
fn removed_marks_are_said_once_more_before_the_file_is_made() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let say = |en: &'static str, ar: &'static str| if rtl { ar } else { en };
            let (ui, _tabs, folder) = marked("lost", rtl);
            let red = ui.global::<Redacting>();
            let new = folder.0.join("new.pdf");
            ui.invoke_organize_rotate_page(0, 90);
            ui.set_organize_mode(false);
            settle(ui.window());
            // Nobody knows whether this is the same place, so the line fits both.
            red.invoke_add_area(0, 100., 10., 160., 40.);
            assert_eq!((red.get_count(), red.get_lost()), (3, 1));

            red.invoke_apply();
            settle(ui.window());
            assert!(red.get_asks_lost() && !red.get_busy() && !new.exists());
            // The key that asked is still held down, and that is no yes.
            key(ui.window(), Key::Return);
            settle(ui.window());
            assert!(!red.get_asks_lost() && !red.get_busy() && !new.exists());
            assert_eq!((red.get_count(), red.get_lost()), (3, 1));
            let line = text_starting(ui.window(), LOST[usize::from(rtl)]);
            assert!(line.is_some(), "it stays after a no");

            red.invoke_apply();
            settle(ui.window());
            named(&ui, say("Save the Copy", "حفظ النسخة"))
                .unwrap()
                .invoke_accessible_default_action();
            finish(&ui);
            assert!(new.exists(), "{}", ui.get_error_text());
            // The next file starts afresh.
            ui.global::<Tabs>().invoke_select(0);
            settle(ui.window());
            assert_eq!((red.get_count(), red.get_lost()), (0, 0));
            let _ = ui.hide();
        }
    });
}

/// A header moves aside when a page number takes its place, and the mark for it would stay behind.
#[test]
fn marks_on_a_header_go_when_the_header_moves() {
    on_ui_thread(|| {
        // Nothing is printed in the corner that the header moves to. Letters on top of others are
        // read mixed up, and then no search finds the header.
        let bytes = sample_form::after(false, 0, 1);
        let (ui, _tabs, folder) = window("header", false, &bytes);
        let red = ui.global::<Redacting>();
        let numbers = ui.global::<Numbering>();
        let find_all = || {
            ui.set_status("".into());
            search(&ui, "Smith");
            assert!(ui.get_status().contains('2'), "{}", ui.get_status());
            red.invoke_mark_found();
            settle(ui.window());
        };
        numbers.set_place(0);
        numbers.set_header("Client Smith".into());
        numbers.invoke_apply();
        settle(ui.window());
        assert_eq!(ui.get_error_text(), "");
        ui.invoke_run_command("redact".into());
        find_all();
        let marks = red.get_count();
        assert!(marks > 0);
        // The same header again moves nothing.
        numbers.invoke_apply();
        settle(ui.window());
        assert_eq!((red.get_count(), red.get_lost()), (marks, 0));

        numbers.set_place(2);
        numbers.invoke_apply();
        settle(ui.window());
        assert_eq!((red.get_count(), red.get_lost()), (0, marks));
        find_all();
        assert_eq!((red.get_count(), red.get_lost()), (marks, marks));
        red.invoke_apply();
        assert!(red.get_asks_lost() && !red.get_busy());
        red.invoke_answer_lost(true);
        finish(&ui);
        let new = open(std::fs::read(folder.0.join("new.pdf")).unwrap());
        for page in [0, 1] {
            let text = &new.page_text(page).unwrap().text;
            assert!(text.contains("Client") && !text.contains("Smith"), "{text}");
        }
        let _ = ui.hide();
    });
}

/// The marked letters stay where they are, and new ones stand right behind them.
#[test]
fn marks_go_when_the_words_under_them_grow() {
    on_ui_thread(|| {
        for case in ["Smith", "Page 1 of 1", "سمير"] {
            let rtl = case == "سمير";
            let bytes = sample_form::after(rtl, 0, 0);
            let (ui, tabs, folder) = window("grow", rtl, &bytes);
            assert_eq!(ui.get_pages(), 1);
            let red = ui.global::<Redacting>();
            let numbers = ui.global::<Numbering>();
            let (before, after) = match case {
                "Smith" => ("Client Smith", "Client Smithson"),
                "سمير" => ("العميل سمير", "العميل سميرة"),
                _ => ("", ""),
            };
            // The number is in the middle and the header at the side, or the number is alone.
            numbers.set_place(if before.is_empty() { 1 } else { 2 });
            numbers.set_look(if before.is_empty() { 2 } else { 0 });
            numbers.set_header(before.into());
            numbers.invoke_apply();
            settle(ui.window());
            ui.invoke_run_command("redact".into());
            ui.set_status("".into());
            search(&ui, case);
            red.invoke_mark_found();
            settle(ui.window());
            let marks = red.get_count();
            assert!(marks > 0, "{case}");
            if before.is_empty() {
                let more = folder.0.join("more.pdf");
                std::fs::write(&more, sample_form::after(false, 0, 8)).unwrap();
                tabs.add_files(vec![more], "", Some(1));
                settle(ui.window());
                assert_eq!(ui.get_pages(), 10);
            } else {
                numbers.set_header(after.into());
                numbers.invoke_apply();
                settle(ui.window());
            }
            assert_eq!(ui.get_error_text(), "", "{case}");
            assert_eq!((red.get_count(), red.get_lost()), (0, marks), "{case}");
            let _ = ui.hide();
        }
    });
}

/// The text of every marked page is read again on the thread of the window.
#[test]
#[ignore = "a measurement, made on CI"]
fn time_to_change_a_header_over_marks() {
    on_ui_thread(|| {
        let pages = 500;
        let bytes = common::sample_book::bytes(false, pages, "");
        let (ui, _tabs, _folder) = window("time", false, &bytes);
        let red = ui.global::<Redacting>();
        let numbers = ui.global::<Numbering>();
        let change = |name: String| {
            numbers.set_header(name.into());
            let start = std::time::Instant::now();
            numbers.invoke_apply();
            start.elapsed().as_millis()
        };
        numbers.set_place(2);
        change("Name".into());
        let without: Vec<_> = (0..5).map(|i| change(format!("Name {i}"))).collect();
        ui.invoke_run_command("redact".into());
        for page in 0..pages as i32 {
            red.invoke_add_area(page, 40., 200., 400., 500.);
        }
        assert_eq!(red.get_count(), pages as i32);
        let with: Vec<_> = (5..10).map(|i| change(format!("Name {i}"))).collect();
        assert_eq!(red.get_lost(), 0);
        assert_eq!(red.get_count(), pages as i32);
        eprintln!("HEADER_CHANGE marked={pages} ms={with:?} without_marks_ms={without:?}");
        let _ = ui.hide();
    });
}

#[test]
fn a_mark_covers_a_bates_number_that_comes_later() {
    on_ui_thread(|| {
        let bytes = sample_form::after(false, 0, 1);
        let (ui, _tabs, folder) = window("bates", false, &bytes);
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        let info = open(bytes).page_info(0).unwrap();
        let (w, h) = (info.width, info.height);
        red.invoke_add_area(0, w - 250., h - 80., w, h);
        ui.invoke_organize_apply_bates("CASE".into(), 1);
        settle(ui.window());
        assert_eq!((red.get_count(), red.get_lost()), (1, 0));
        red.invoke_apply();
        finish(&ui);
        let new = open(std::fs::read(folder.0.join("new.pdf")).unwrap());
        let has = |page| new.page_text(page).unwrap().text.contains("CASE");
        assert_eq!([has(0), has(1)], [false, true]);

        // Without the number nobody knows what the mark was for.
        ui.global::<Tabs>().invoke_select(0);
        settle(ui.window());
        ui.invoke_run_command("redact".into());
        red.invoke_add_area(0, w - 250., h - 80., w, h);
        ui.invoke_organize_strip_overlays();
        settle(ui.window());
        assert_eq!((red.get_count(), red.get_lost()), (0, 1));
        let _ = ui.hide();
    });
}

#[test]
fn a_mark_stays_on_one_of_two_equal_pages() {
    on_ui_thread(|| {
        let bytes = sample(false);
        let (ui, tabs, folder) = window("twice", false, &bytes);
        let red = ui.global::<Redacting>();
        let pages = ui.get_pages();
        let copy = folder.0.join("copy.pdf");
        std::fs::write(&copy, &bytes).unwrap();
        tabs.add_files(vec![copy.clone(), copy], "", Some(0));
        settle(ui.window());
        ui.set_organize_mode(false);
        assert_eq!(ui.get_pages(), 3 * pages);
        select(&ui, &bytes, "equipment", 0);
        ui.invoke_run_command("redact".into());
        settle(ui.window());
        let on = |page: i32| red.invoke_boxes(page * pages, 0).row_count();
        assert_eq!([on(0), on(1), on(2)], [1, 0, 0]);
        red.invoke_apply();
        finish(&ui);
        let new = open(std::fs::read(folder.0.join("new.pdf")).unwrap());
        let times = |page: i32| {
            let text = &new.page_text((page * pages) as usize).unwrap().text;
            text.matches("equipment").count()
        };
        let all = text(&open(bytes.clone())).matches("equipment").count();
        assert_eq!([times(0), times(1), times(2)], [all - 1, all, all]);

        // The other one is deleted, and the mark stays where it is.
        ui.global::<Tabs>().invoke_select(0);
        settle(ui.window());
        select(&ui, &bytes, "equipment", 0);
        ui.invoke_run_command("redact".into());
        ui.invoke_organize_delete_page(pages);
        settle(ui.window());
        assert_eq!((red.invoke_boxes(0, 0).row_count(), red.get_lost()), (1, 0));
        ui.invoke_organize_undo();
        ui.invoke_organize_delete_page(0);
        settle(ui.window());
        assert_eq!((red.get_count(), red.get_lost()), (0, 0));
        let _ = ui.hide();
    });
}

#[test]
fn a_locked_file_needs_a_choice_first() {
    on_ui_thread(|| {
        let word: String = (0..9u8).map(|i| char::from(b'c' + i)).collect();
        let mut edit = EditSession::open(sample(false), Limits::standalone()).unwrap();
        let lock = Protection::new(&word, &none(), Allowed::default()).unwrap();
        edit.protect(Some(lock)).unwrap();
        let bytes = edit.save_bytes(SaveMode::Compact).unwrap();
        let (ui, _tabs, folder) = window("locked", false, &bytes);
        ui.invoke_unlock_password(word.as_str().into());
        settle(ui.window());
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        red.invoke_add_area(0, 10., 10., 200., 100.);
        red.invoke_apply();
        assert!(!red.get_busy());
        let said = ui.get_error_text();
        assert!(said.contains("encrypted"), "{said}");
        assert_eq!(red.get_count(), 1);
        ui.set_allow_decrypt_save(true);
        red.invoke_apply();
        finish(&ui);
        open(std::fs::read(folder.0.join("new.pdf")).unwrap());
    });
}

/// `retina-{ar,en}-black-out-{dark,light}.png` and `…-blacked-out-…`, made on CI.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl, words) in [
            ("ar", true, ["توريد", "التوريد"]),
            ("en", false, ["Studio", "deposit"]),
        ] {
            let bytes = sample(rtl);
            let (ui, _tabs, _folder) = window("shots", rtl, &bytes);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            let red = ui.global::<Redacting>();
            ui.invoke_run_command("redact".into());
            for word in words {
                select(&ui, &bytes, word, 0);
                red.invoke_mark();
            }
            // The prices of two rows, as somebody would drag over the cells.
            let cells = if rtl {
                ["3,200", "19,200", "4,600", "9,200"]
            } else {
                ["740", "2,960", "1,250", "2,500"]
            };
            let doc = open(bytes.clone());
            let page = doc.page_text(0).unwrap();
            let places = cells.iter().flat_map(|cell| {
                let start = page.text.find(cell).unwrap();
                page.selection_rects(start..start + cell.len())
            });
            let far = (f32::MAX, f32::MAX, 0f32, 0f32);
            let (x0, y0, x1, y1) = places.fold(far, |a, r| {
                (
                    a.0.min(r.x),
                    a.1.min(r.y),
                    a.2.max(r.x + r.w),
                    a.3.max(r.y + r.h),
                )
            });
            assert!(x1 - x0 < 500. && y1 - y0 < 90.);
            red.invoke_add_area(0, x0 - 5., y0 - 3., x1 + 5., y1 + 3.);
            assert_eq!(red.get_count(), 3);
            for step in ["black-out", "blacked-out"] {
                for (theme, dark) in [("dark", true), ("light", false)] {
                    ui.set_dark(dark);
                    paper.set_choice(if dark { 1 } else { -1 });
                    picture(&ui, &dir.join(format!("retina-{lang}-{step}-{theme}.png")));
                }
                if red.get_open() {
                    red.invoke_apply();
                    finish(&ui);
                }
            }
            let _ = ui.hide();

            // The question about a page that cannot be read well enough.
            let (ui, _tabs, _folder) = window("shots-unclear", rtl, &unclear(FRAME));
            let red = ui.global::<Redacting>();
            ui.invoke_run_command("redact".into());
            red.invoke_add_area(0, 35., 85., 80., 110.);
            for step in ["choices", "picture"] {
                for (theme, dark) in [("dark", true), ("light", false)] {
                    ui.set_dark(dark);
                    picture(
                        &ui,
                        &dir.join(format!("retina-{lang}-black-out-{step}-{theme}.png")),
                    );
                }
                if step == "choices" {
                    red.invoke_apply();
                    finish(&ui);
                }
            }
            let _ = ui.hide();
        }
    });
}

/// Text that is the frame of a surface, so no letter can go alone. All of it can be drawn.
const FRAME: &str = "0 0 1 rg BT /F1 20 Tf 7 Tr 40 200 Td (SECRET kept) Tj ET 0 0 400 300 re f";

/// A page with such content, an outline, and an attached file. Nobody can read font F2.
fn unclear(content: &str) -> Vec<u8> {
    unclear_with(content, "", &[])
}

/// The same with more in the page, and more objects from number 10 on.
fn unclear_with(content: &str, page: &str, more: &[String]) -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R \
         /Names << /EmbeddedFiles << /Names [(a) 7 0 R] >> >> /AcroForm << /Fields [9 0 R] >> >>"
            .to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Resources \
             << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Courier >> \
             /F2 << /Type /Font /Subtype /Type0 /BaseFont /None >> >> >> {page} >>"
        ),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
        "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>".into(),
        "<< /Title (HEADING) /Parent 5 0 R /Dest [3 0 R /Fit] >>".into(),
        "<< /Type /Filespec /F (name.txt) /EF << /F 8 0 R >> >>".into(),
        "<< /Type /EmbeddedFile /Length 6 >>\nstream\nSECRET\nendstream".into(),
        "<< /FT /Tx /T (none) /V (SECRET) >>".into(),
    ];
    objects.extend_from_slice(more);
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out.extend(format!("{} 0 obj\n{body}\nendobj\n", i + 1).bytes());
    }
    let at = out.len();
    let size = objects.len() + 1;
    out.extend(
        format!("xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{at}\n%%EOF\n")
            .bytes(),
    );
    out
}

/// Something on the screen by what a screen reader calls it.
fn named(ui: &ViewerWindow, label: &str) -> Option<i_slint_backend_testing::ElementHandle> {
    i_slint_backend_testing::ElementHandle::find_by_accessible_label(ui, label).next()
}

#[test]
fn what_is_left_out_is_said_before_and_a_picture_needs_a_yes() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let say = |en: &'static str, ar: &'static str| if rtl { ar } else { en };
            let (ui, _tabs, folder) = window("unclear", rtl, &unclear(FRAME));
            let red = ui.global::<Redacting>();
            let new = folder.0.join("new.pdf");
            ui.invoke_run_command("redact".into());
            settle(ui.window());
            let outline = say("Keep the outline", "إبقاء الفهرس");
            let attached = say("Keep the attached files", "إبقاء الملفات المرفقة");
            let hidden = say(
                "Keep hidden layers, form fields and comments",
                "إبقاء الطبقات والحقول والتعليقات المخفية",
            );
            assert!(named(&ui, outline).is_none(), "nothing is marked yet");
            red.invoke_add_area(0, 35., 85., 80., 110.);
            settle(ui.window());
            for label in [outline, attached, hidden] {
                let tick = named(&ui, label).unwrap();
                assert_eq!(tick.accessible_checked(), Some(false), "{label}");
            }
            named(&ui, outline)
                .unwrap()
                .invoke_accessible_default_action();
            assert!(red.get_keep_outline() && !red.get_keep_attachments());

            // The page cannot be read, so the bar asks, and no file is made.
            red.invoke_apply();
            finish(&ui);
            assert_eq!(red.get_question(), "1");
            assert!(!new.exists() && ui.get_error_text().is_empty());
            let yes = say("Save This Page as a Picture", "حفظ هذه الصفحة كصورة");
            assert!(named(&ui, yes).is_some());
            named(&ui, say("Cancel", "إلغاء"))
                .unwrap()
                .invoke_accessible_default_action();
            settle(ui.window());
            assert_eq!(red.get_question(), "");
            assert!(!new.exists() && red.get_count() == 1);

            // Another mark takes the question away, since it was about other marks.
            red.invoke_apply();
            finish(&ui);
            red.invoke_add_area(0, 200., 85., 280., 110.);
            assert_eq!(red.get_question(), "");
            red.invoke_apply();
            finish(&ui);
            settle(ui.window());
            // It has the keyboard.
            key(ui.window(), Key::Return);
            finish(&ui);
            let doc = open(std::fs::read(&new).unwrap());
            assert_eq!(text(&doc), "");
            let kept = wathaeq_core::redact::extras(&doc);
            assert!(kept.outline && !kept.attachments && !kept.hidden);
            let report = red.get_report();
            for part in [
                say("Pages that are pictures now: 1", "صارت صورًا: 1"),
                say("outline was kept", "أُبقي فهرسه"),
                say("attached files: 1", "الملفات المرفقة: 1"),
                say("removed or emptied: 1", "حُذفت أو أُفرغت: 1"),
            ] {
                assert!(report.contains(part), "{report}");
            }
            let _ = ui.hide();
        }
    });
}

#[test]
fn a_page_that_cannot_be_shown_whole_does_not_become_a_picture() {
    on_ui_thread(|| {
        let bytes = unclear("BT /F2 10 Tf 40 200 Td <8182> Tj ET");
        let (ui, _tabs, folder) = window("undrawn", false, &bytes);
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        red.invoke_add_area(0, 35., 85., 80., 110.);
        red.invoke_apply();
        finish(&ui);
        assert_eq!(red.get_question(), "1");
        red.invoke_answer(true);
        finish(&ui);
        let said = ui.get_error_text();
        assert!(said.contains("can't be shown"), "{said}");
        assert!(!folder.0.join("new.pdf").exists());
        assert_eq!(red.get_count(), 1, "the marks stay");
    });
}

/// The page itself looks fine, so only the message can say why there is no new file.
#[test]
fn a_file_with_something_too_large_is_refused_with_a_reason() {
    on_ui_thread(|| {
        let small = miniz_oxide::deflate::compress_to_vec_zlib(&vec![b' '; 2 << 20], 9);
        let hex: String = small.iter().map(|b| format!("{b:02x}")).collect();
        let large = format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 9 9] \
             /Filter [/ASCIIHexDecode /FlateDecode] /Length {} >>\nstream\n{hex}>\nendstream",
            hex.len() + 1
        );
        let look = "/Annots [<< /Type /Annot /Subtype /Stamp /Rect [300 20 350 60] \
                    /AP << /D 10 0 R >> >>]";
        let bytes = unclear_with("BT /F1 20 Tf 40 200 Td (SECRET kept) Tj ET", look, &[large]);
        for (rtl, reason) in [(false, "can read safely"), (true, "قراءته بأمان")] {
            let (ui, _tabs, folder) = window("too-large", rtl, &bytes);
            let red = ui.global::<Redacting>();
            ui.invoke_run_command("redact".into());
            red.invoke_add_area(0, 35., 85., 80., 110.);
            red.invoke_apply();
            finish(&ui);
            let said = ui.get_error_text();
            assert!(said.contains(reason), "{said}");
            assert_eq!(red.get_question(), "", "a picture would not help");
            assert!(!folder.0.join("new.pdf").exists());
            assert_eq!(red.get_count(), 1, "the marks stay");
            let _ = ui.hide();
        }
    });
}

const LINES: [&str; 6] = ["line a", "line b", "line c", "line d", "line e", "line f"];

/// Six pages at their own size, with the tool for black marks in hand. Where the first line is.
fn dragging(name: &str, bytes: &[u8]) -> (ViewerWindow, Rc<TabSet>, Folder, (f32, f32)) {
    let (ui, tabs, folder) = window(name, false, bytes);
    ui.set_zoom(1.);
    ui.invoke_run_command("redact".into());
    settle(ui.window());
    assert_eq!(ui.global::<Markup>().get_tool(), 5);
    let at = line_at(&ui, LINES[0]);
    (ui, tabs, folder, at)
}

fn other(ui: &ViewerWindow, button: PointerEventButton, (x, y): (f32, f32), down: bool) {
    let position = LogicalPosition::new(x, y);
    ui.window().dispatch_event(if down {
        WindowEvent::PointerPressed { position, button }
    } else {
        WindowEvent::PointerReleased { position, button }
    });
}

/// How many places each page shows as selected.
fn chosen(ui: &ViewerWindow) -> Vec<usize> {
    (0..ui.get_pages())
        .map(|p| ui.invoke_highlights(p, 0).row_count())
        .collect()
}

#[test]
fn a_left_press_while_the_right_button_is_down_starts_nothing() {
    on_ui_thread(|| {
        let extra = "/Annots [<< /Type /Annot /Subtype /Link /Rect [20 60 390 200] \
                     /A << /S /URI /URI (https://example.com/) >> >>]";
        let bytes = cropped(&LINES, extra, "");
        let (ui, _tabs, _folder, (x, y)) = dragging("buttons", &bytes);
        let black = ui.global::<Redacting>();
        let marks = ui.global::<Markup>();
        for tool in [5, 0] {
            marks.set_tool(tool);
            settle(ui.window());
            // On an empty place of the page.
            let at = (x + 100., y + 40.);
            move_to(&ui, at);
            other(&ui, PointerEventButton::Right, at, true);
            hold(&ui, at);
            move_to(&ui, (x + 200., 1100.));
            let_go(&ui, (x + 200., 1100.));
            other(&ui, PointerEventButton::Right, (x + 200., 1100.), false);
            settle(ui.window());
            assert_eq!(black.get_count(), 0);
        }
        assert_eq!(ui.get_pending_link_url(), "");
        tap(ui.window(), (x + 50., y + 137.));
        assert_eq!(ui.get_pending_link_url(), "https://example.com/");
    });
}

#[test]
fn another_button_during_a_drag_lets_go_of_the_mark_and_the_selection() {
    on_ui_thread(|| {
        let (ui, _tabs, _folder, (x, y)) = dragging("right", &pages(&LINES));
        let black = ui.global::<Redacting>();
        let (start, end) = ((x - 10., y), (x + 100., y + 318.));
        for button in [PointerEventButton::Right, PointerEventButton::Middle] {
            for left_first in [false, true] {
                hold(&ui, start);
                move_to(&ui, end);
                assert_eq!(chosen(&ui)[..3], [1, 1, 0]);
                other(&ui, button, end, true);
                if left_first {
                    let_go(&ui, end);
                    other(&ui, button, end, false);
                } else {
                    other(&ui, button, end, false);
                    let_go(&ui, end);
                }
                assert_eq!((chosen(&ui), black.get_count()), (vec![0; 6], 0));
            }
        }

        // The release never came: the next press ends the old drag and starts nothing.
        hold(&ui, start);
        move_to(&ui, end);
        hold(&ui, (x - 10., y + 318.));
        let_go(&ui, end);
        assert_eq!((chosen(&ui), black.get_count()), (vec![0; 6], 0));

        // The next drag marks as always.
        hold(&ui, start);
        move_to(&ui, end);
        let_go(&ui, end);
        wait_until("the dragged marks", || black.get_count() > 0);
    });
}

#[test]
fn a_drag_is_dropped_when_its_page_goes_away_under_the_button() {
    for (what, on_text) in [
        ("tab", false),
        ("turn", false),
        ("page", false),
        ("window", false),
        ("tab", true),
        ("turn", true),
        ("page", true),
        ("window", true),
    ] {
        on_ui_thread(move || {
            let bytes = pages(&LINES);
            let (ui, tabs, folder, _) = dragging(&format!("away-{what}-{on_text}"), &bytes);
            let black = ui.global::<Redacting>();
            if what == "tab" {
                let file = folder.0.join("other.pdf");
                std::fs::write(&file, &bytes).unwrap();
                tabs.open(file);
                settle(ui.window());
                tabs.select(0);
                settle(ui.window());
                ui.set_zoom(1.);
                ui.invoke_run_command("redact".into());
            }
            ui.set_single_page_mode(what == "page");
            settle(ui.window());
            assert_eq!(ui.global::<Markup>().get_tool(), 5, "{what}");
            let (x, y) = line_at(&ui, LINES[0]);
            let (from, to) = if on_text {
                ((x - 10., y), (x + 100., y + 5.))
            } else {
                ((x + 50., y + 60.), (x + 150., y + 160.))
            };
            ui.window()
                .dispatch_event(WindowEvent::WindowActiveChanged(true));
            hold(&ui, from);
            move_to(&ui, to);
            assert_eq!(chosen(&ui)[0], usize::from(on_text), "{what}");
            match what {
                "tab" => tabs.select(1),
                "turn" => ui.set_rotation(90),
                "page" => key(ui.window(), Key::PageDown),
                _ => ui
                    .window()
                    .dispatch_event(WindowEvent::WindowActiveChanged(false)),
            }
            let_go(&ui, to);
            settle(ui.window());
            let none = (vec![0; 6], 0);
            assert_eq!((chosen(&ui), black.get_count()), none, "{what} {on_text}");
            if what == "tab" {
                tabs.select(0);
                settle(ui.window());
                assert_eq!((chosen(&ui), black.get_count()), none, "the first file");
            }
            let _ = ui.hide();
        });
    }
}

#[test]
fn a_search_result_that_comes_during_a_drag_marks_nothing() {
    on_ui_thread(|| {
        let (ui, _tabs, _folder, (x, y)) = dragging("late", &pages(&LINES));
        let black = ui.global::<Redacting>();
        ui.invoke_find("line e".into(), false);
        hold(&ui, (x - 10., y));
        move_to(&ui, (x + 100., y + 5.));
        assert_eq!(chosen(&ui)[0], 1);
        assert_eq!(ui.get_scroll_y(), 0., "the result is not here yet");
        wait_until("the result", || {
            settle(ui.window());
            ui.get_scroll_y() < -900.
        });
        // Only the result shows, on page five.
        assert_eq!(chosen(&ui), [0, 0, 0, 0, 1, 0]);
        move_to(&ui, (x + 100., y + 8.));
        let_go(&ui, (x + 100., y + 8.));
        settle(ui.window());
        assert_eq!(black.get_count(), 0);
        assert_eq!(chosen(&ui), [0, 0, 0, 0, 1, 0]);
    });
}

#[test]
fn page_down_takes_the_tool_along_to_the_pointer() {
    on_ui_thread(|| {
        let (ui, _tabs, _folder, (x, y)) = dragging("keys", &pages(&LINES));
        let at = (x + 100., y + 10.);
        hold(&ui, (x - 10., y));
        move_to(&ui, at);
        for _ in 0..2 {
            key(ui.window(), Key::PageDown);
            settle(ui.window());
        }
        assert_eq!(chosen(&ui), [1, 1, 1, 0, 0, 0]);
        let_go(&ui, at);
        let black = ui.global::<Redacting>();
        wait_until("three marked pages", || black.get_count() == 3);
        let marked: Vec<_> = (0..6)
            .map(|p| black.invoke_boxes(p, 0).row_count())
            .collect();
        assert_eq!(marked, [1, 1, 1, 0, 0, 0]);
    });
}

#[test]
fn a_question_that_comes_during_a_drag_ends_it() {
    on_ui_thread(|| {
        let (ui, _tabs, _folder, _) = dragging("asked", &pages(&LINES));
        let titles = ui.global::<Bookmarks>();
        titles.invoke_add(0, 0.);
        titles.invoke_settle(true);
        assert!(ui.get_dirty());
        let (x, y) = line_at(&ui, LINES[0]);
        let black = ui.global::<Redacting>();
        let question = ui.global::<CloseQuestion>();
        // Over text, and beyond the edge, where the pages scroll by themselves.
        for (from, to) in [((x - 10., y), 1100.), ((x + 50., y + 60.), y + 160.)] {
            hold(&ui, from);
            move_to(&ui, (x + 150., to));
            ui.window().dispatch_event(WindowEvent::CloseRequested);
            assert!(question.get_open());
            assert_eq!(chosen(&ui), [0; 6]);
            let before = ui.get_scroll_y();
            std::thread::sleep(std::time::Duration::from_millis(60));
            settle(ui.window());
            assert_eq!(ui.get_scroll_y(), before);
            let_go(&ui, (x + 150., to));
            question.invoke_answer(CloseAnswer::Cancel);
            settle(ui.window());
            assert_eq!((chosen(&ui), black.get_count()), (vec![0; 6], 0));
        }
        // And the next one marks again.
        hold(&ui, (x - 10., y));
        move_to(&ui, (x + 100., y + 5.));
        let_go(&ui, (x + 100., y + 5.));
        assert_eq!(black.get_count(), 1);
    });
}

/// Undo takes back a highlight, or a title, which leaves the pages as they are.
#[test]
fn undo_during_a_drag_drops_it() {
    for title in [false, true] {
        on_ui_thread(move || {
            let (ui, _tabs, _folder) = window(&format!("undo-{title}"), false, &pages(&LINES));
            ui.set_zoom(1.);
            let marks = ui.global::<Markup>();
            if title {
                let titles = ui.global::<Bookmarks>();
                // It keeps the name it comes with. Another name would be a second step to undo.
                titles.invoke_add(0, 0.);
                titles.invoke_settle(true);
            }
            marks.invoke_press(1);
            let (x, y) = line_at(&ui, LINES[0]);
            let end = (x + 100., y + 5.);
            if !title {
                hold(&ui, (x - 10., y));
                move_to(&ui, end);
                let_go(&ui, end);
                assert_eq!(marks.get_cards().row_count(), 1);
            }
            assert_eq!(marks.get_tool(), 1);
            assert!(ui.get_dirty());
            hold(&ui, (x - 10., y));
            move_to(&ui, end);
            assert_eq!(chosen(&ui)[0], 1);
            let text: slint::SharedString = Key::Control.into();
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            key(ui.window(), 'z');
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            assert!(!ui.get_dirty(), "not undone, title {title}");
            assert_eq!(chosen(&ui), [0; 6]);
            let_go(&ui, end);
            assert_eq!(marks.get_cards().row_count(), 0);
            let _ = ui.hide();
        });
    }
}

#[test]
fn a_scrolled_drag_blacks_out_the_lines_it_shows() {
    on_ui_thread(|| {
        let (ui, _tabs, _folder, (x, y)) = dragging("scrolled", &pages(&LINES));
        let black = ui.global::<Redacting>();
        let at = (x + 100., y + 10.);
        hold(&ui, (x - 10., y));
        move_to(&ui, at);
        wheel(&ui, at, -212., 3);
        assert_eq!(chosen(&ui), [1, 1, 1, 0, 0, 0]);
        let shown: Vec<_> = (0..6).map(|p| ui.invoke_highlights(p, 0)).collect();
        let_go(&ui, at);
        settle(ui.window());
        wait_until("the scrolled marks", || black.get_count() == 3);
        for (page, shown) in shown.iter().enumerate() {
            let boxes = black.invoke_boxes(page as i32, 0);
            assert_eq!(boxes.row_count(), shown.row_count(), "page {page}");
            for (a, b) in boxes.iter().zip(shown.iter()) {
                let middle = (a.y + a.h / 2., b.y + b.h / 2.);
                assert!((middle.0 - middle.1).abs() < 6., "page {page}: {middle:?}");
                assert!(
                    (a.x - b.x).abs() < 6. && (a.w - b.w).abs() < 12.,
                    "page {page}"
                );
            }
        }
    });
}

/// Pages with these lines: the size of the letters, the place from the lower left, and the words.
fn lines(pages: &[&[(f32, f32, f32, &str)]]) -> Vec<u8> {
    use pdf_writer::{Content, Name, Pdf, Rect, Ref, Str};
    let mut pdf = Pdf::new();
    let [root, tree, font] = [1, 2, 3].map(Ref::new);
    let page = |i: usize| Ref::new(10 + 2 * i as i32);
    let content = |i: usize| Ref::new(11 + 2 * i as i32);
    pdf.catalog(root).pages(tree);
    pdf.pages(tree)
        .kids((0..pages.len()).map(page))
        .count(pages.len() as i32);
    pdf.type1_font(font).base_font(Name(b"Courier"));
    for (i, lines) in pages.iter().enumerate() {
        pdf.page(page(i))
            .parent(tree)
            .media_box(Rect::new(0., 0., 400., 300.))
            .contents(content(i))
            .resources()
            .fonts()
            .pair(Name(b"F"), font);
        let mut art = Content::new();
        for &(size, x, y, words) in *lines {
            art.begin_text()
                .set_font(Name(b"F"), size)
                .next_line(x, y)
                .show(Str(words.as_bytes()))
                .end_text();
        }
        pdf.stream(content(i), &art.finish());
    }
    pdf.finish()
}

#[test]
fn a_name_printed_over_other_text_is_marked_and_its_page_is_named() {
    let heading = (20., 40., 200., "Quarterly report");
    let header = (10., 45., 205., "Jane Smith");
    let below = (10., 40., 100., "Signed by Jane Smith");
    on_ui_thread(move || {
        // The search alone finds nothing here.
        let bytes = lines(&[&[heading, header]]);
        assert!(!text(&open(bytes.clone())).contains("Smith"));
        let (ui, _tabs, folder) = window("over", false, &bytes);
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        search(&ui, "Miller");
        let said = "No matches · a word can be missed on page 1";
        assert_eq!(ui.get_status(), said);
        red.invoke_mark_found();
        assert_eq!(red.get_count(), 0);
        assert_eq!(ui.get_status(), said);
        let over = red.get_over();
        assert_eq!(over.count, 1, "nothing found is no clean result either");
        search(&ui, "Smith");
        red.invoke_mark_found();
        assert_eq!(red.get_count(), 1);
        assert_eq!(ui.get_status(), "", "there is a mark now");
        red.invoke_mark_found();
        assert_eq!(red.get_count(), 1, "nothing is marked twice");
        assert_eq!((red.get_over().pages.as_str(), over.all), ("1", false));
        settle(ui.window());
        let said = text_starting(ui.window(), "On page 1 text lies over other text");
        assert!(said.is_some());
        red.invoke_apply();
        finish(&ui);
        let new = open(std::fs::read(folder.0.join("new.pdf")).unwrap());
        let page = new.page_text(0).unwrap();
        assert!(page.found_apart("Smith", &[]).is_empty());
        assert!(page.found_apart("Jane", &[]).len() == 1 || page.text.contains("Jane"));
        assert_eq!(red.get_over().count, 0, "it was about the other file");
        let _ = ui.hide();

        // Together with what the search does find, and with the pages that need a look.
        let bytes = lines(&[
            &[below],
            &[heading, header, below],
            &[below],
            &[header, heading],
        ]);
        let (ui, _tabs, _folder) = window("over-more", false, &bytes);
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        search(&ui, "Smith");
        red.invoke_mark_found();
        assert_eq!(red.get_count(), 5);
        red.invoke_undo();
        assert_eq!(red.get_count(), 0, "one press takes them all back");
        red.invoke_mark_found();
        assert_eq!(red.get_count(), 5);
        assert_eq!(red.get_over().pages, "2; 4");
        // The pages are looked at again when they change.
        ui.invoke_organize_apply_watermark("Draft".into(), 0.4, 45, false, false);
        assert!(red.get_checking());
        settle(ui.window());
        wait_until("all pages", || red.get_over().pages == "1–4");
        wait_until("the end of the check", || !red.get_checking());
        assert!(red.get_over().all && red.get_over().count == 4);
        settle(ui.window());
        let said = text_starting(ui.window(), "On all pages text lies over other text");
        assert!(said.is_some());
        search(&ui, "Miller");
        let said = "No matches · a word can be missed on 4 pages";
        assert_eq!(ui.get_status(), said);
        search(&ui, "Smith");
        ui.invoke_organize_undo();
        wait_until("two pages", || red.get_over().pages == "2; 4");
        // The watermark lay over the names in the lower line, so their marks could be for it. They
        // went with it, and the bar says so.
        assert_eq!((red.get_count(), red.get_lost()), (2, 3));
        settle(ui.window());
        let said = "Marks removed after a change to the pages: 3";
        assert!(text_starting(ui.window(), said).is_some());
        search(&ui, "Smith");
        red.invoke_mark_found();
        for (page, names) in [1, 2, 1, 1].into_iter().enumerate() {
            let marks = red.invoke_boxes(page as i32, 0).row_count();
            assert!(marks >= names, "page {page}: {marks}");
        }
        let _ = ui.hide();

        let first = (10., 40., 200., "It was signed by Jane");
        let second = (10., 40., 188., "Smith on Monday");
        let (ui, _tabs, _folder) = window("two-lines", false, &lines(&[&[first, second]]));
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        search(&ui, "Jane Smith");
        assert_eq!(ui.get_status(), "Match 1 of 1");
        red.invoke_mark_found();
        assert_eq!((red.get_count(), red.get_over().count), (2, 0));
        assert_eq!(red.get_divided().count, 0);
        let _ = ui.hide();

        let bytes = lines(&[&[below]]);
        let (ui, _tabs, _folder) = window("over-none", false, &bytes);
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        search(&ui, "Smith");
        red.invoke_mark_found();
        assert_eq!((red.get_count(), red.get_over().count), (1, 0));
        let _ = ui.hide();
    });
}

/// Pages with a picture all over them, and these words on it.
fn on_pictures(pages: &[&str]) -> Vec<u8> {
    use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str};
    let mut pdf = Pdf::new();
    let [root, tree, font, image] = [1, 2, 3, 4].map(Ref::new);
    let page = |i: usize| Ref::new(10 + 2 * i as i32);
    let content = |i: usize| Ref::new(11 + 2 * i as i32);
    pdf.catalog(root).pages(tree);
    pdf.pages(tree)
        .kids((0..pages.len()).map(page))
        .count(pages.len() as i32);
    pdf.type1_font(font).base_font(Name(b"Courier"));
    let mut gray = pdf.image_xobject(image, &[200]);
    gray.width(1).height(1).bits_per_component(8);
    gray.color_space().device_gray();
    gray.finish();
    for (i, words) in pages.iter().enumerate() {
        let mut one = pdf.page(page(i));
        one.parent(tree)
            .media_box(Rect::new(0., 0., 400., 300.))
            .contents(content(i));
        let mut resources = one.resources();
        resources.fonts().pair(Name(b"F"), font);
        resources.x_objects().pair(Name(b"P"), image);
        resources.finish();
        one.finish();
        let mut art = Content::new();
        art.save_state()
            .transform([400., 0., 0., 300., 0., 0.])
            .x_object(Name(b"P"))
            .restore_state();
        art.begin_text()
            .set_font(Name(b"F"), 10.)
            .next_line(40., 20.)
            .show(Str(words.as_bytes()))
            .end_text();
        pdf.stream(content(i), &art.finish());
    }
    pdf.finish()
}

#[test]
fn pages_with_a_big_picture_are_named_as_what_they_are() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let name = if rtl { "pictures-ar" } else { "pictures" };
            let bytes = on_pictures(&["", "Our plan", "Our team"]);
            let (ui, _tabs, _folder) = window(name, rtl, &bytes);
            let red = ui.global::<Redacting>();
            ui.invoke_run_command("redact".into());
            search(&ui, "Smith");
            red.invoke_mark_found();
            assert_eq!(red.get_pictures().pages, "1");
            assert_eq!(red.get_mostly_pictures().pages, "2–3");
            settle(ui.window());
            let said = if rtl {
                ["الصفحة 1 صورة", "الصفحات 2–3 معظمها صور"]
            } else {
                ["Page 1 is a picture", "Pages 2–3 are mostly pictures"]
            };
            for line in said {
                assert!(text_starting(ui.window(), line).is_some(), "{line}");
            }
            let _ = ui.hide();
        }
    });
}

#[test]
fn a_name_that_is_divided_is_marked_or_its_page_is_named() {
    let table: &[_] = &[
        (10., 40., 200., "Jane"),
        (10., 200., 200., "Total"),
        (10., 40., 188., "Smith"),
        (10., 200., 188., "250"),
    ];
    // The line numbers interrupt the name, so page 2 still needs a look.
    let numbered: &[_] = &[
        (10., 40., 200., "1 signed by Jane"),
        (10., 40., 188., "2 Smith agreed"),
    ];
    on_ui_thread(move || {
        let (ui, _tabs, _folder) = window("divided", false, &lines(&[table, numbered]));
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        search(&ui, "Jane Smith");
        assert_eq!(ui.get_status(), "No matches");
        red.invoke_mark_found();
        assert_eq!(red.get_count(), 2);
        assert_eq!(ui.get_status(), "", "there are marks now");
        assert_eq!(red.get_divided().pages, "2");
        settle(ui.window());
        let said = text_starting(ui.window(), "On page 2 a name you searched for may be");
        assert!(said.is_some());
        // Another name does not take the first one's warning away.
        search(&ui, "Total");
        red.invoke_mark_found();
        assert_eq!(red.get_count(), 3);
        assert_eq!(red.get_divided().pages, "2");
        assert_eq!(red.get_unread().count + red.get_pictures().count, 0);
        red.invoke_clear();
        let _ = ui.hide();
    });
}

#[test]
fn a_name_across_columns_is_found_and_both_parts_are_blacked_out() {
    let columns: &[_] = &[
        (10., 40., 200., "It was signed"),
        (10., 250., 200., "Smith agreed"),
        (10., 40., 188., "today by Jane"),
        (10., 250., 188., "to pay"),
    ];
    on_ui_thread(move || {
        let (ui, _tabs, folder) = window("columns", false, &lines(&[columns]));
        let red = ui.global::<Redacting>();
        ui.invoke_run_command("redact".into());
        search(&ui, "Jane Smith");
        assert_eq!(ui.get_status(), "Match 1 of 1");
        red.invoke_mark_found();
        assert_eq!(red.get_count(), 2);
        assert_eq!(red.get_divided().count, 0);
        assert_eq!(red.get_over().count, 0);

        red.invoke_apply();
        finish(&ui);
        let copy = open(std::fs::read(folder.0.join("new.pdf")).unwrap());
        let after = text(&copy);
        assert!(
            !after.contains("Jane") && !after.contains("Smith"),
            "{after}"
        );
        assert!(
            after.contains("today by") && after.contains("agreed"),
            "{after}"
        );
        let _ = ui.hide();
    });
}
