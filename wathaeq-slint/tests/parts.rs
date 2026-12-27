// SPDX-License-Identifier: MPL-2.0
//! New files out of some of the pages, and page numbers from the panel.
mod common;

use common::{click, on_ui_thread, picture, sample_book, sample_form, settle, wait_until};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle,
};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use wathaeq_core::{Document, Limits};
use wathaeq_slint::{
    CloseAnswer, CloseQuestion, Forms, Numbering, PartsWriter, Splitting, TabSet, ViewerWindow,
};

/// Keeps new files in memory. The disk fails after `room` parts.
#[derive(Default)]
struct Shelf {
    files: Mutex<Vec<(String, Vec<u8>)>>,
    room: Option<usize>,
    abandoned: Mutex<bool>,
    /// A part is written once this is free.
    slow: Mutex<()>,
}

impl PartsWriter for Shelf {
    fn extracted(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
        if self.room == Some(0) {
            return Err(std::io::ErrorKind::StorageFull.into());
        }
        let name = source.file_stem().unwrap().to_string_lossy().into_owned() + "-pages.pdf";
        self.files
            .lock()
            .unwrap()
            .push((name.clone(), bytes.into()));
        Ok(source.with_file_name(name))
    }
    fn redacted(&self, source: &Path, _: &[u8]) -> std::io::Result<PathBuf> {
        Ok(source.into())
    }
    fn smaller(&self, source: &Path, _: &[u8]) -> std::io::Result<PathBuf> {
        Ok(source.into())
    }
    fn text(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
        self.part(source, "book-text.txt", bytes)?;
        Ok(source.with_file_name("book-text.txt"))
    }

    fn folder(&self, source: &Path) -> std::io::Result<PathBuf> {
        Ok(source.with_file_name("new files"))
    }
    fn part(&self, _: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        drop(self.slow.lock().unwrap());
        let mut files = self.files.lock().unwrap();
        if self.room == Some(files.len()) {
            return Err(std::io::ErrorKind::StorageFull.into());
        }
        files.push((name.into(), bytes.into()));
        Ok(())
    }
    fn abandon(&self, _: &Path, names: &[String]) {
        *self.abandoned.lock().unwrap() = true;
        let mut files = self.files.lock().unwrap();
        files.retain(|(name, _)| !names.contains(name));
    }
}

impl Shelf {
    /// Names and page counts, taken off the shelf.
    fn take(&self) -> Vec<(String, usize)> {
        let files = std::mem::take(&mut *self.files.lock().unwrap());
        files
            .into_iter()
            .map(|(name, bytes)| (name, open(bytes).page_count()))
            .collect()
    }
}

fn open(bytes: Vec<u8>) -> Document {
    Document::open(bytes, Limits::standalone()).unwrap()
}

struct Folder(PathBuf);
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The sample book adds the chapters themselves after its six pages.
const TWO_CHAPTERS: &str = "/Outlines << /First 19 0 R >>";

fn window(
    name: &str,
    rtl: bool,
    bytes: &[u8],
    room: Option<usize>,
) -> (ViewerWindow, Rc<TabSet>, Arc<Shelf>, Folder) {
    let folder = std::env::temp_dir().join(format!("wathaeq-cut-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("book.pdf");
    std::fs::write(&file, bytes).unwrap();
    let (ui, tabs, _, _) = common::tabbed(rtl);
    let shelf = Arc::new(Shelf {
        room,
        ..Shelf::default()
    });
    tabs.set_parts_writer(Arc::clone(&shelf) as Arc<dyn PartsWriter>);
    tabs.open(file);
    settle(ui.window());
    ui.invoke_run_command("split".into());
    settle(ui.window());
    (ui, tabs, shelf, Folder(folder))
}

fn finish(ui: &ViewerWindow) {
    wait_until("new files", || !ui.global::<Splitting>().get_busy());
    settle(ui.window());
}

#[test]
fn pages_come_out_as_they_are_now_and_the_file_stays() {
    on_ui_thread(|| {
        let bytes = sample_book::bytes(false, 6, "");
        let (ui, _tabs, shelf, folder) = window("extract", false, &bytes, None);
        // The command shows the panel and starts at its first field.
        common::type_text(ui.window(), "5-6, 1");
        assert_eq!(ui.global::<Splitting>().get_pages(), "5-6, 1");
        click(ui.window(), "Extract to a New File");
        finish(&ui);
        assert_eq!(shelf.take(), [("book-pages.pdf".to_string(), 3)]);
        assert!(
            ui.get_status().contains("book-pages.pdf"),
            "{}",
            ui.get_status()
        );

        // Without a list the selected pages come out, with changes that are not saved yet.
        ui.global::<Splitting>().set_pages("".into());
        ui.invoke_select_range("2".into());
        ui.invoke_organize_delete();
        ui.invoke_select_range("1-4".into());
        ui.global::<Splitting>().invoke_extract();
        finish(&ui);
        assert_eq!(shelf.take()[0].1, 4);
        assert_eq!((ui.get_pages(), ui.get_dirty()), (5, true));
        assert_eq!(std::fs::read(folder.0.join("book.pdf")).unwrap(), bytes);

        // A mistake is explained and makes nothing.
        ui.global::<Splitting>().set_pages("9".into());
        ui.global::<Splitting>().invoke_extract();
        assert!(
            ui.get_error_text().contains("1 to 5"),
            "{}",
            ui.get_error_text()
        );
        ui.global::<Splitting>().set_pages("".into());
        ui.invoke_select_range("".into());
        ui.global::<Splitting>().invoke_extract();
        assert!(ui.get_error_text().starts_with("Select the pages first"));
        assert!(shelf.take().is_empty() && !ui.global::<Splitting>().get_busy());
        let _ = ui.hide();
    });
}

#[test]
fn a_file_splits_in_every_way() {
    on_ui_thread(|| {
        let bytes = sample_book::bytes(false, 6, TWO_CHAPTERS);
        let (ui, _tabs, shelf, _folder) = window("ways", false, &bytes, None);
        let cut = ui.global::<Splitting>();
        cut.set_every("٤".into());
        click(ui.window(), "Split into New Files");
        assert!(cut.get_busy());
        finish(&ui);
        let part = |name: &str, pages| (name.to_string(), pages);
        assert_eq!(
            shelf.take(),
            [part("book-01.pdf", 4), part("book-02.pdf", 2)]
        );
        assert!(
            ui.get_status().starts_with("Saved 2 files"),
            "{}",
            ui.get_status()
        );

        cut.set_way(1);
        cut.invoke_split();
        finish(&ui);
        assert_eq!(
            shelf.take(),
            [
                part("book-01.pdf", 1),
                part("02-Pen- and ink.pdf", 3),
                part("03-Composing.pdf", 2)
            ]
        );
        cut.set_way(3);
        cut.set_lists("6؛ 1-2, 4".into());
        cut.invoke_split();
        finish(&ui);
        assert_eq!(
            shelf.take(),
            [part("book-01.pdf", 1), part("book-02.pdf", 3)]
        );

        // One file that holds everything is no split.
        cut.set_way(0);
        cut.set_every("6".into());
        cut.invoke_split();
        assert!(ui.get_error_text().contains("one file"));
        cut.set_way(2);
        cut.set_size("50".into());
        cut.invoke_split();
        finish(&ui);
        assert!(ui.get_error_text().contains("already fits"));
        cut.set_size("a lot".into());
        cut.invoke_split();
        assert!(ui.get_error_text().contains("megabytes"));
        assert!(shelf.take().is_empty());
        let _ = ui.hide();
    });
}

#[test]
fn a_split_that_cannot_finish_leaves_nothing_behind() {
    on_ui_thread(|| {
        let bytes = sample_book::bytes(false, 6, "");
        let (ui, _tabs, shelf, _folder) = window("full", false, &bytes, Some(3));
        let cut = ui.global::<Splitting>();
        cut.set_every("1".into());
        cut.invoke_split();
        finish(&ui);
        assert!(*shelf.abandoned.lock().unwrap() && shelf.take().is_empty());
        assert!(ui.get_error_text().contains("couldn't be saved"));
        assert!(!ui.get_dirty());
        let _ = ui.hide();
    });
}

/// Page lists are done with once their files are there. A job that failed or was stopped leaves
/// them waiting, and closing asks.
#[test]
fn page_lists_are_asked_about_until_their_files_are_made() {
    on_ui_thread(|| {
        let bytes = sample_book::bytes(false, 6, "");
        for (lists, room, stops) in [
            (false, None, false),
            (false, Some(0), false),
            (true, None, false),
            (true, Some(1), false),
            (true, None, true),
        ] {
            let (ui, _tabs, shelf, _folder) = window("waits", false, &bytes, room);
            let cut = ui.global::<Splitting>();
            let slow = shelf.slow.lock().unwrap();
            if lists {
                cut.set_way(3);
                cut.set_lists("1-3; 4-6".into());
                cut.invoke_split();
            } else {
                // The field has the keyboard.
                common::type_text(ui.window(), "1-3");
                assert_eq!(cut.get_pages(), "1-3");
                cut.invoke_extract();
            }
            if stops {
                cut.invoke_cancel();
            }
            drop(slow);
            finish(&ui);
            let asks = stops || room.is_some();
            assert_eq!(cut.get_waits(), asks, "{lists} {room:?} {stops}");
            if stops {
                assert!(ui.get_status().contains("Stopped"));
            }
            ui.window().dispatch_event(WindowEvent::CloseRequested);
            settle(ui.window());
            let question = ui.global::<CloseQuestion>();
            assert_eq!(question.get_open() && question.get_unapplied(), asks);
            assert_eq!(ui.window().is_visible(), asks);
            if asks {
                question.invoke_answer(CloseAnswer::Cancel);
                settle(ui.window());
                assert!(cut.get_waits() && ui.window().is_visible());
            }
            let _ = ui.hide();
        }
    });
}

/// Page numbers count for their own file: those that files were made of in one tab still wait in
/// another, and a job that ends while another tab shows is known when its tab comes back.
#[test]
fn page_lists_and_their_jobs_belong_to_one_tab() {
    on_ui_thread(|| {
        let bytes = sample_book::bytes(false, 6, "");
        let (ui, tabs, shelf, folder) = window("tabs", false, &bytes, None);
        let cut = ui.global::<Splitting>();
        common::type_text(ui.window(), "1-3");
        cut.invoke_extract();
        finish(&ui);
        assert!(!cut.get_waits());
        let other = folder.0.join("other.pdf");
        std::fs::write(&other, &bytes).unwrap();
        tabs.open(other);
        settle(ui.window());
        cut.set_pages("1-3".into());
        assert!(cut.get_waits());
        tabs.select(0);
        settle(ui.window());
        assert!(cut.get_pages() == "1-3" && !cut.get_waits());

        let slow = shelf.slow.lock().unwrap();
        cut.set_way(3);
        cut.set_lists("1-3; 4-6".into());
        cut.invoke_split();
        assert!(cut.get_busy() && !cut.get_waits());
        // Typed while files are made of something else.
        cut.set_pages("2".into());
        assert!(cut.get_waits());
        let question = ui.global::<CloseQuestion>();
        tabs.close(0);
        settle(ui.window());
        assert!(question.get_open() && question.get_unapplied());
        question.invoke_answer(CloseAnswer::Cancel);
        settle(ui.window());
        cut.set_pages("1-3".into());
        assert!(!cut.get_waits());
        tabs.select(1);
        settle(ui.window());
        assert!(cut.get_busy() && cut.get_waits() && cut.get_lists().is_empty());
        drop(slow);
        finish(&ui);
        assert!(cut.get_applied_lists().is_empty());
        tabs.select(0);
        settle(ui.window());
        assert_eq!(cut.get_lists(), "1-3; 4-6");
        assert_eq!(cut.get_applied_lists(), "1-3; 4-6");
        assert!(!cut.get_waits());
        let _ = ui.hide();
    });
}

/// The place and the look are choices too, also without any text.
#[test]
fn a_place_that_was_chosen_for_the_page_number_waits_until_it_is_applied() {
    on_ui_thread(|| {
        let bytes = sample_book::bytes(false, 6, "");
        let (ui, _tabs, _, _folder) = window("place", false, &bytes, None);
        ui.invoke_run_command("page-numbers".into());
        settle(ui.window());
        let numbers = ui.global::<Numbering>();
        let place = numbers.get_place();
        assert!(!numbers.get_waits());
        // The first choice has the keyboard.
        common::key(ui.window(), Key::UpArrow);
        assert!(numbers.get_place() != place && numbers.get_waits());
        common::key(ui.window(), Key::DownArrow);
        assert!(!numbers.get_waits());
        common::key(ui.window(), Key::UpArrow);
        let question = ui.global::<CloseQuestion>();
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        settle(ui.window());
        assert!(question.get_open() && question.get_unapplied());
        question.invoke_answer(CloseAnswer::Cancel);
        settle(ui.window());
        numbers.invoke_apply();
        assert!(ui.get_dirty() && !numbers.get_waits());
        let _ = ui.hide();
    });
}

#[test]
fn page_numbers_are_added_replaced_and_undone() {
    on_ui_thread(|| {
        let bytes = sample_book::bytes(true, 6, "");
        let (ui, _tabs, shelf, _folder) = window("numbers", true, &bytes, None);
        ui.invoke_run_command("page-numbers".into());
        settle(ui.window());
        let numbers = ui.global::<Numbering>();
        let text = |page: usize| {
            ui.global::<Splitting>().set_pages("1-6".into());
            ui.global::<Splitting>().invoke_extract();
            finish(&ui);
            let file = shelf.files.lock().unwrap().pop().unwrap().1;
            open(file).page_text(page).unwrap().text.clone()
        };
        // The choice of a look answers to the keyboard.
        assert_eq!(numbers.get_look(), 0);
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::UpArrow.into(),
        });
        assert_eq!(numbers.get_place(), 4, "the first choice has the keyboard");
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::DownArrow.into(),
        });
        click(ui.window(), "شكل رقم الصفحة");
        settle(ui.window());
        for key in [Key::End, Key::Return] {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
            settle(ui.window());
        }
        assert_eq!(numbers.get_look(), 2);
        numbers.set_header("فن الخط".into());
        click(ui.window(), "تطبيق على الصفحات");
        assert!(ui.get_dirty() && ui.get_error_text().is_empty());
        let page = text(2);
        assert!(
            page.contains("صفحة") && page.contains('6') && page.contains("الخط"),
            "{page}"
        );

        // Again with other settings: not one number over the other.
        numbers.set_look(1);
        numbers.set_header("".into());
        numbers.set_first("١٠١".into());
        numbers.invoke_apply();
        let page = text(2);
        assert!(page.contains("103") && !page.contains("صفحة"), "{page}");

        numbers.set_first("one".into());
        numbers.invoke_apply();
        assert!(!ui.get_error_text().is_empty());
        numbers.set_first("1".into());
        numbers.set_header("ᚠ".into());
        numbers.invoke_apply();
        assert!(ui.get_error_text().contains("حرف"));
        assert!(text(2).contains("103"));

        click(ui.window(), "إزالة أرقام الصفحات والترويسات");
        assert!(!text(2).contains("103"));
        for _ in 0..3 {
            ui.invoke_organize_undo();
        }
        assert!(!ui.get_dirty());
        let _ = ui.hide();
    });
}

#[test]
fn what_is_being_typed_in_a_form_comes_along() {
    on_ui_thread(|| {
        let (ui, _tabs, shelf, _folder) =
            window("form", false, &sample_form::bytes(false, 0), None);
        ui.set_organize_mode(false);
        settle(ui.window());
        ui.global::<Forms>().invoke_focus(0);
        settle(ui.window());
        common::type_text(ui.window(), "Sara");
        ui.global::<Splitting>().set_pages("1".into());
        ui.global::<Splitting>().invoke_extract();
        finish(&ui);
        let file = shelf.files.lock().unwrap().pop().unwrap().1;
        let form = wathaeq_core::EditSession::open(file, Limits::standalone())
            .unwrap()
            .form();
        assert!(form.fields.iter().any(|f| f.text == "Sara"));
        let _ = ui.hide();
    });
}

/// `retina-{ar,en}-parts-{dark,light}.png`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let bytes = sample_book::bytes(rtl, 6, "");
            let (ui, _tabs, _, _folder) = window("shots", rtl, &bytes, None);
            let numbers = ui.global::<Numbering>();
            numbers.set_look(2);
            numbers.set_header(
                if rtl {
                    "فن الخط العربي"
                } else {
                    "The Art of Calligraphy"
                }
                .into(),
            );
            numbers.invoke_apply();
            ui.invoke_run_command("page-numbers".into());
            settle(ui.window());
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                paper.set_choice(if dark { 1 } else { -1 });
                picture(&ui, &dir.join(format!("retina-{lang}-parts-{theme}.png")));
            }
            let _ = ui.hide();
        }
    });
}

#[test]
fn text_from_keyboard_all_selected_and_typed_pages() {
    on_ui_thread(|| {
        let bytes = common::pages(&["First", "Second", "Third"]);
        let (ui, _tabs, shelf, _folder) = window("text", false, &bytes, None);
        let panel = ui.global::<Splitting>();
        // The split command focuses the range. Tab past PDF extraction to Save text.
        assert!(common::find(ui.window(), "Save text…").is_some());
        for key in [Key::Tab, Key::Tab, Key::Return] {
            common::key(ui.window(), key);
        }
        finish(&ui);
        let read = || String::from_utf8(shelf.files.lock().unwrap().remove(0).1).unwrap();
        assert_eq!(read(), "First\n\nSecond\n\nThird");
        assert!(ui.get_status().contains("Pages: 3"));
        assert_eq!(panel.get_result_text(), ui.get_status());
        assert!(common::find(ui.window(), &ui.get_status()).is_some());
        ui.invoke_select_range("2".into());
        panel.invoke_save_content(false);
        finish(&ui);
        assert_eq!(read(), "Second");
        panel.set_pages("2-3".into());
        panel.invoke_save_content(false);
        finish(&ui);
        assert_eq!(read(), "Second\n\nThird");
        panel.invoke_save_content(true);
        finish(&ui);
        assert_eq!(ui.get_status(), "No embedded pictures found.");
        panel.set_pages("4".into());
        panel.invoke_save_content(false);
        assert!(!ui.get_error_text().is_empty());
        assert_eq!(panel.get_result_text(), ui.get_error_text());
        assert!(shelf.files.lock().unwrap().is_empty());
    });
}

#[test]
fn pictures_follow_range_and_roll_back_on_error() {
    on_ui_thread(|| {
        let bytes = common::page_fixture(&["", "", ""], "", "/Photo Do", true);
        let (ui, _tabs, shelf, _folder) = window("pictures", true, &bytes, None);
        let panel = ui.global::<Splitting>();
        common::press_button(ui.window(), "حفظ الصور…");
        finish(&ui);
        let files = std::mem::take(&mut *shelf.files.lock().unwrap());
        assert_eq!(files.len(), 3);
        assert!(files.iter().all(|(_, bytes)| bytes.starts_with(b"\x89PNG")));
        assert!(ui.get_status().contains("عدد الصور: 3"));
        panel.set_pages("٢-٣".into());
        panel.invoke_save_content(true);
        finish(&ui);
        let files = shelf.files.lock().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].0, "page-0002-0001.png");
        assert_eq!(files[1].0, "page-0003-0002.png");
        drop(files);
        let (other, _tabs2, full, _folder2) = window("full-pictures", false, &bytes, Some(1));
        other.global::<Splitting>().invoke_save_content(true);
        finish(&other);
        assert!(*full.abandoned.lock().unwrap());
        assert!(full.files.lock().unwrap().is_empty());
        assert!(!other.get_error_text().is_empty());
    });
}
