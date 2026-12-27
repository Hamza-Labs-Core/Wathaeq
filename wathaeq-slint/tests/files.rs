// SPDX-License-Identifier: MPL-2.0
//! Files chosen in the dialog of the system or dropped on the window.
mod common;

use common::{click, find, key, on_ui_thread, sample_form, settle, tap, type_text, wait_until};
use maktab_kit::drops::Drag;
use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle, LogicalPosition, LogicalSize, Model, SharedString,
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use std::{cell::RefCell, path::PathBuf, rc::Rc};
use wathaeq_core::{EditSession, Limits};
use wathaeq_slint::drives::{silence, stick};
use wathaeq_slint::{
    Attached, Bookmarks, CloseAnswer, CloseQuestion, Comparing, DriveAnswer, Dropping, Forms,
    Markup, PrintState, Protecting, RecentFiles, TabSet, Tabs, Typing, ViewerWindow, Waiting,
    Writing,
};

struct Folder(PathBuf);
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Folder {
    fn new(name: &str) -> Self {
        let name = format!("wathaeq-files-{name}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// A PDF with one of these words on each page.
    fn pdf(&self, name: &str, words: &[&str]) -> PathBuf {
        let mut pdf = Pdf::new();
        let (catalog, tree, font) = (Ref::new(1), Ref::new(2), Ref::new(3));
        let page = |i: usize| Ref::new(4 + 2 * i as i32);
        pdf.catalog(catalog).pages(tree);
        pdf.pages(tree)
            .kids((0..words.len()).map(page))
            .count(words.len() as i32);
        pdf.type1_font(font).base_font(Name(b"Helvetica"));
        for (i, word) in words.iter().enumerate() {
            let content = Ref::new(5 + 2 * i as i32);
            let mut p = pdf.page(page(i));
            p.media_box(Rect::new(0.0, 0.0, 200.0, 300.0));
            p.parent(tree);
            p.contents(content);
            p.resources().fonts().pair(Name(b"F1"), font);
            p.finish();
            let mut c = Content::new();
            c.begin_text();
            c.set_font(Name(b"F1"), 14.0);
            c.next_line(30.0, 250.0);
            c.show(Str(word.as_bytes()));
            c.end_text();
            pdf.stream(content, &c.finish());
        }
        self.file(name, &pdf.finish())
    }
}

/// The word on every page.
fn words(ui: &ViewerWindow) -> Vec<String> {
    let copied = Rc::new(RefCell::new(String::new()));
    let log = Rc::clone(&copied);
    ui.on_copy_text(move |text| *log.borrow_mut() = text.into());
    let read = |page| {
        copied.borrow_mut().clear();
        ui.invoke_select_all(page);
        ui.invoke_copy();
        copied.borrow().trim().to_string()
    };
    (0..ui.get_pages()).map(read).collect()
}

/// A document in the page grid.
fn grid(folder: &Folder, rtl: bool, words: &[&str]) -> (ViewerWindow, Rc<TabSet>) {
    let (ui, tabs, _, _) = common::tabbed(rtl);
    tabs.open(folder.pdf("Book.pdf", words));
    ui.set_organize_mode(true);
    settle(ui.window());
    (ui, tabs)
}

/// The gap in front of a page in the grid.
fn before(ui: &ViewerWindow, page: usize) -> LogicalPosition {
    let rtl = ui.get_rtl();
    let label = if rtl {
        format!("تحديد الصفحة {page}")
    } else {
        format!("Select page {page}")
    };
    let (x, y) = find(ui.window(), &label).unwrap();
    LogicalPosition::new(if rtl { x + 24. } else { x - 24. }, y)
}

fn titles(ui: &ViewerWindow) -> Vec<String> {
    let items = ui.global::<Tabs>().get_items();
    items.iter().map(|tab| tab.title.to_string()).collect()
}

#[test]
fn dropped_files_go_between_the_pages_as_one_change() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let folder = Folder::new(if rtl { "between-ar" } else { "between" });
            let (ui, tabs) = grid(&folder, rtl, &["one", "two", "three"]);
            // Not in the order of their names.
            let files = vec![
                folder.pdf("z.pdf", &["first", "second"]),
                folder.file("a.jpg", include_bytes!("library.jpg")),
                folder.pdf("b.pdf", &["third"]),
            ];
            let note = if rtl {
                "أفلت الملفات لإدراجها قبل الصفحة 2"
            } else {
                "Drop the files to insert them before page 2"
            };
            let there = Some(before(&ui, 2));
            tabs.drag(Drag::Over(there));
            settle(ui.window());
            assert!(find(ui.window(), note).is_some());
            tabs.drag(Drag::Dropped(files, there));
            settle(ui.window());
            assert!(!ui.global::<Dropping>().get_over());
            assert!(find(ui.window(), note).is_none());
            assert_eq!(ui.get_error_text(), "");
            let all = ["one", "first", "second", "", "third", "two", "three"];
            assert_eq!(words(&ui), all);
            assert_eq!(titles(&ui), ["Book.pdf"]);

            ui.invoke_organize_undo();
            assert_eq!(words(&ui), ["one", "two", "three"]);
        }
    });
}

#[test]
fn dropped_files_can_go_to_the_start_and_the_end() {
    on_ui_thread(|| {
        let folder = Folder::new("ends");
        let (ui, tabs) = grid(&folder, false, &["one", "two"]);
        let new = folder.pdf("new.pdf", &["new"]);
        tabs.drag(Drag::Dropped(vec![new.clone()], Some(before(&ui, 1))));
        assert_eq!(words(&ui), ["new", "one", "two"]);
        ui.invoke_organize_undo();
        settle(ui.window());

        // Where a third page would be.
        let (first, second) = (before(&ui, 1), before(&ui, 2));
        let end = LogicalPosition::new(2. * second.x - first.x + 60., second.y);
        tabs.drag(Drag::Over(Some(end)));
        settle(ui.window());
        assert!(find(ui.window(), "Drop the files to insert them at the end").is_some());
        tabs.drag(Drag::Dropped(vec![new], Some(end)));
        assert_eq!(words(&ui), ["one", "two", "new"]);
    });
}

#[test]
fn files_over_the_edge_of_the_grid_scroll_it() {
    on_ui_thread(|| {
        let folder = Folder::new("scroll");
        let (ui, tabs) = grid(&folder, false, &["page"; 24]);
        let dropping = ui.global::<Dropping>();
        let first = before(&ui, 1);
        let below = LogicalPosition::new(first.x, 860.);
        tabs.drag(Drag::Over(Some(below)));
        settle(ui.window());
        let seen = dropping.get_page();
        assert!(seen < 20, "{seen}");
        for _ in 0..150 {
            tabs.drag(Drag::Over(Some(below)));
            settle(ui.window());
        }
        assert_eq!(dropping.get_page(), 20);
        // And back to the first page.
        let above = LogicalPosition::new(first.x, first.y - 30.);
        for _ in 0..150 {
            tabs.drag(Drag::Over(Some(above)));
            settle(ui.window());
        }
        assert_eq!(dropping.get_page(), 0);
        tabs.drag(Drag::Left);
        settle(ui.window());
        assert!(!dropping.get_over());
    });
}

#[test]
fn files_dropped_in_the_reader_open_as_tabs() {
    on_ui_thread(|| {
        let folder = Folder::new("tabs");
        let (ui, tabs, _, _) = common::tabbed(false);
        let here = Some(LogicalPosition::new(700., 500.));
        tabs.drag(Drag::Over(here));
        settle(ui.window());
        assert!(find(ui.window(), "Drop the files to open them").is_some());
        let files = vec![
            folder.pdf("One.pdf", &["one"]),
            folder.file("Broken.pdf", b"not a document"),
            folder.pdf("Two.pdf", &["two"]),
        ];
        tabs.drag(Drag::Dropped(files, here));
        settle(ui.window());
        assert!(find(ui.window(), "Drop the files to open them").is_none());
        assert_eq!(titles(&ui), ["One.pdf", "Two.pdf"]);
        assert_eq!(words(&ui), ["two"]);
        let said = ui.get_error_text();
        assert!(said.contains("Broken.pdf") && !said.contains("One.pdf"), "{said}");
    });
}

#[test]
fn files_dropped_behind_a_question_are_left_alone() {
    on_ui_thread(|| {
        let folder = Folder::new("question");
        let (ui, tabs) = grid(&folder, false, &["one", "two"]);
        let new = folder.pdf("new.pdf", &["new"]);
        let there = Some(before(&ui, 2));
        let link = |text: &str| ui.set_pending_link_url(text.into());
        let close = |open| ui.global::<CloseQuestion>().set_open(open);
        link("https://example.com/");
        tabs.drag(Drag::Over(there));
        assert!(!ui.global::<Dropping>().get_over());
        tabs.drag(Drag::Dropped(vec![new.clone()], there));
        link("");
        close(true);
        tabs.drag(Drag::Dropped(vec![new.clone()], there));
        close(false);
        ui.global::<Markup>().set_question("Really?".into());
        tabs.drag(Drag::Dropped(vec![new.clone()], there));
        ui.global::<Markup>().set_question("".into());
        ui.global::<Protecting>().set_open(true);
        tabs.drag(Drag::Dropped(vec![new.clone()], there));
        ui.global::<Protecting>().set_open(false);
        ui.global::<PrintState>().set_open(true);
        tabs.drag(Drag::Dropped(vec![new.clone()], there));
        ui.global::<PrintState>().set_open(false);
        ui.global::<RecentFiles>().set_missing("Gone.pdf".into());
        tabs.drag(Drag::Dropped(vec![new.clone()], there));
        ui.global::<RecentFiles>().set_missing("".into());
        ui.global::<Attached>().set_title("setup.exe".into());
        tabs.drag(Drag::Dropped(vec![new.clone()], there));
        ui.global::<Attached>().set_title("".into());
        // The other file of a comparison needs its password.
        ui.global::<Comparing>().set_open(true);
        ui.global::<Comparing>().set_locked(true);
        tabs.drag(Drag::Dropped(vec![new.clone()], there));
        assert!(ui.global::<Comparing>().get_open());
        ui.global::<Comparing>().set_locked(false);
        ui.global::<Comparing>().set_open(false);
        assert_eq!(words(&ui), ["one", "two"]);
        assert_eq!(titles(&ui), ["Book.pdf"]);
        // A path that nobody used is still not used after a drop.
        ui.set_insert_source_path("typed.pdf".into());
        tabs.drag(Drag::Dropped(vec![new], there));
        assert_eq!(words(&ui), ["one", "new", "two"]);
        assert!(ui.get_inline_edit_dirty());
    });
}

#[test]
fn files_dropped_on_a_comparison_end_it_and_open_as_tabs() {
    on_ui_thread(|| {
        let folder = Folder::new("comparison");
        let (ui, tabs) = grid(&folder, false, &["one", "two"]);
        let new = folder.pdf("new.pdf", &["new"]);
        let there = Some(before(&ui, 2));
        let comparing = ui.global::<Comparing>();
        comparing.set_open(true);
        settle(ui.window());
        // The pages behind it take no files.
        for at in [there, None] {
            tabs.drag(Drag::Over(at));
            settle(ui.window());
            assert_eq!(ui.global::<Dropping>().get_page(), -1);
            assert!(find(ui.window(), "Drop the files to open them").is_some());
        }
        tabs.drag(Drag::Dropped(vec![new], there));
        assert!(!comparing.get_open());
        assert_eq!(titles(&ui), ["Book.pdf", "new.pdf"]);
        assert_eq!(words(&ui), ["new"]);
        // What is wrong with a file can be seen, and so can the file that shows already.
        comparing.set_open(true);
        tabs.drag(Drag::Dropped(vec![folder.file("Bad.pdf", b"nothing")], there));
        assert!(!comparing.get_open() && !ui.get_error_text().is_empty());
        comparing.set_open(true);
        tabs.drag(Drag::Dropped(vec![folder.0.join("new.pdf")], there));
        assert!(!comparing.get_open());
        assert_eq!(titles(&ui).len(), 2);
    });
}

/// The line about files whose drive has not answered.
fn waiting(ui: &ViewerWindow) -> String {
    ui.global::<Waiting>().get_text().into()
}

/// Let the window go on for a while in which nothing may happen.
fn pass(time: u64) {
    let start = Instant::now();
    wait_until("time", || start.elapsed() > Duration::from_millis(time));
}

/// Files whose names begin with "Slow" are on a drive that answers once this is set.
fn slow_drive(tabs: &TabSet) -> Arc<AtomicBool> {
    let awake = Arc::<AtomicBool>::default();
    let flag = Arc::clone(&awake);
    tabs.set_drives(move |path| {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        while name.starts_with("Slow") && !flag.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        DriveAnswer {
            real: path.canonicalize().ok(),
            ..DriveAnswer::default()
        }
    });
    awake
}

#[test]
fn several_files_of_a_slow_drive_hold_up_the_window_once() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let folder = Folder::new(if rtl { "slow-ar" } else { "slow" });
            let (ui, tabs, _, _) = common::tabbed(rtl);
            let awake = slow_drive(&tabs);
            let slow: Vec<_> = (0..8)
                .map(|i| folder.pdf(&format!("Slow{i}.pdf"), &["slow"]))
                .collect();
            let mut files = vec![
                folder.pdf("Near.pdf", &["near"]),
                folder.file("Broken.pdf", b"not a document"),
            ];
            files.extend(slow);
            let start = Instant::now();
            tabs.drag(Drag::Dropped(files, None));
            // One after the other they would take two seconds.
            assert!(start.elapsed() < Duration::from_millis(1500));
            assert_eq!(titles(&ui), ["Near.pdf"]);
            assert!(ui.get_error_text().contains("Broken.pdf"));
            assert!(waiting(&ui).contains('8'), "{}", waiting(&ui));

            awake.store(true, Ordering::SeqCst);
            wait_until("tabs", || titles(&ui).len() == 9);
            wait_until("last file", || words(&ui) == ["slow"]);
            let current = ui.global::<Tabs>().get_current() as usize;
            assert_eq!(titles(&ui)[current], "Slow7.pdf");
            // The broken one is still named.
            assert!(ui.get_error_text().contains("Broken.pdf"));
            assert_eq!(waiting(&ui), "");
        }
    });
}

#[test]
fn a_slow_file_does_not_show_over_a_question_that_was_asked_meanwhile() {
    on_ui_thread(|| {
        let folder = Folder::new("meanwhile");
        let slow = [
            folder.pdf("Slow1.pdf", &["slow"]),
            folder.pdf("Slow2.pdf", &["slow"]),
        ];
        let ask = |ui: &ViewerWindow, which: usize, on: bool| match which {
            0 => ui.global::<Comparing>().set_open(on),
            1 => ui.global::<CloseQuestion>().set_open(on),
            _ => {
                let title = if on { "setup.exe" } else { "" };
                ui.global::<Attached>().set_title(title.into());
            }
        };
        let asks = |ui: &ViewerWindow, which: usize| match which {
            0 => ui.global::<Comparing>().get_open(),
            1 => ui.global::<CloseQuestion>().get_open(),
            _ => !ui.global::<Attached>().get_title().is_empty(),
        };
        for which in 0..3 {
            // Chosen alone, and with others.
            for count in 1..=2 {
                let (ui, tabs, _, _) = common::tabbed(false);
                tabs.open(folder.pdf("Near.pdf", &["near"]));
                let awake = slow_drive(&tabs);
                tabs.open_all(slow[..count].to_vec());
                ask(&ui, which, true);
                awake.store(true, Ordering::SeqCst);
                wait_until("tabs", || titles(&ui).len() == 1 + count);
                assert!(asks(&ui, which), "{which}");
                assert_eq!(ui.global::<Tabs>().get_current(), 0);
                assert_eq!(waiting(&ui), "");
                ask(&ui, which, false);
                assert_eq!(words(&ui), ["near"]);
                tabs.select(1);
                wait_until("file", || words(&ui) == ["slow"]);
                assert_eq!(ui.get_error_text(), "");
            }
        }
    });
}

#[test]
fn a_slow_file_does_not_take_a_password_that_is_being_typed() {
    on_ui_thread(|| {
        let folder = Folder::new("slow-password");
        let (ui, tabs, _, _) = common::tabbed(false);
        let awake = slow_drive(&tabs);
        tabs.open(folder.pdf("Slow.pdf", &["slow"]));
        ui.set_password_required(true);
        settle(ui.window());
        click(ui.window(), "Password");
        type_text(ui.window(), "ab");
        settle(ui.window());
        awake.store(true, Ordering::SeqCst);
        wait_until("tab", || titles(&ui) == ["Slow.pdf"]);
        assert!(ui.get_password_started());
        assert_eq!(ui.global::<Tabs>().get_current(), -1);
    });
}

#[test]
fn files_of_a_slow_drive_go_between_the_pages_once_it_answers() {
    on_ui_thread(|| {
        let folder = Folder::new("slow-pages");
        let far = folder.0.join("far");
        std::fs::create_dir(&far).unwrap();
        let slow = [
            folder.pdf("far/a.pdf", &["first"]),
            folder.pdf("far/b.pdf", &["second"]),
        ];
        let near = folder.pdf("near.pdf", &["near"]);
        let (ui, tabs) = grid(&folder, false, &["one", "two"]);
        let there = Some(before(&ui, 2));
        let drop_slow = || {
            settle(ui.window());
            let start = Instant::now();
            tabs.drag(Drag::Dropped(slow.to_vec(), there));
            assert!(start.elapsed() < Duration::from_millis(1500));
            assert!(waiting(&ui).contains("2 files"), "{}", waiting(&ui));
        };
        let undo = || {
            ui.invoke_organize_undo();
            settle(ui.window());
            assert_eq!(words(&ui), ["one", "two"]);
        };
        let all = ["one", "first", "second", "two"];

        let gone = silence(&far);
        drop_slow();
        assert_eq!(ui.get_pages(), 2);
        drop(gone);
        wait_until("pages", || ui.get_pages() == 4);
        assert_eq!(words(&ui), all);
        assert_eq!(ui.get_error_text(), "");
        assert_eq!(waiting(&ui), "");
        undo();

        // A question has to be answered first.
        let gone = silence(&far);
        drop_slow();
        ui.global::<CloseQuestion>().set_open(true);
        drop(gone);
        pass(600);
        assert_eq!(ui.get_pages(), 2);
        assert!(waiting(&ui).contains("ready"));
        ui.global::<CloseQuestion>().set_open(false);
        wait_until("pages after the question", || ui.get_pages() == 4);
        undo();

        // Behind a comparison they wait too.
        let gone = silence(&far);
        drop_slow();
        ui.global::<Comparing>().set_open(true);
        drop(gone);
        pass(600);
        assert_eq!(ui.get_pages(), 2);
        ui.global::<Comparing>().set_open(false);
        wait_until("pages after the comparison", || ui.get_pages() == 4);
        undo();

        // Others come first, and the place moves along with its page.
        let gone = silence(&far);
        drop_slow();
        tabs.add_files(vec![near.clone()], "", Some(0));
        assert_eq!(ui.get_pages(), 3);
        // The same place: what was chosen first stays first.
        tabs.add_files(vec![near.clone()], "", Some(2));
        // The same files again count once.
        tabs.add_files(slow.to_vec(), "", Some(2));
        assert!(waiting(&ui).contains("2 files"), "{}", waiting(&ui));
        drop(gone);
        wait_until("both", || ui.get_pages() == 6);
        pass(300);
        let both = ["near", "one", "first", "second", "near", "two"];
        assert_eq!(words(&ui), both);
        ui.invoke_organize_undo();
        ui.invoke_organize_undo();
        undo();

        // The pages are others by now, so nobody knows where these would go.
        let gone = silence(&far);
        drop_slow();
        tabs.add_files(vec![near.clone()], "", Some(0));
        ui.invoke_organize_undo();
        assert_eq!(ui.get_pages(), 2);
        drop(gone);
        wait_until("line", || {
            ui.get_error_text().contains("the document changed")
        });
        assert_eq!(words(&ui), ["one", "two"]);

        // The merge list takes them all the same.
        let gone = silence(&far);
        tabs.add_files(slow.to_vec(), "", None);
        tabs.add_files(vec![near.clone()], "", Some(0));
        drop(gone);
        wait_until("list", || ui.get_merge_sources().row_count() == 2);
        assert_eq!(ui.get_error_text(), "");
        undo();

        // The same document shows again.
        tabs.open(near);
        tabs.select(0);
        let gone = silence(&far);
        drop_slow();
        tabs.select(1);
        // The line stays, whatever shows.
        ui.set_status("Something else".into());
        assert!(waiting(&ui).contains("2 files"));
        tabs.select(0);
        assert!(waiting(&ui).contains("2 files"));
        drop(gone);
        wait_until("pages after coming back", || ui.get_pages() == 4);
        undo();

        // Another one shows.
        let gone = silence(&far);
        drop_slow();
        tabs.select(1);
        drop(gone);
        wait_until("line about the other file", || {
            ui.get_error_text().contains("no longer showing")
        });
        assert_eq!(words(&ui), ["near"]);
        tabs.select(0);
        assert_eq!(words(&ui), ["one", "two"]);
    });
}

#[test]
fn a_wait_can_be_cancelled_and_comes_to_an_end() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let folder = Folder::new(if rtl { "end-ar" } else { "end" });
            let far = folder.0.join("far");
            std::fs::create_dir(&far).unwrap();
            let slow = folder.pdf("far/a.pdf", &["slow"]);
            let (ui, tabs) = grid(&folder, rtl, &["one", "two"]);

            let gone = silence(&far);
            tabs.add_files(vec![slow.clone()], "", Some(1));
            settle(ui.window());
            assert!(waiting(&ui).contains("a.pdf"));
            click(ui.window(), if rtl { "إلغاء" } else { "Cancel" });
            assert_eq!(waiting(&ui), "");
            drop(gone);
            pass(500);
            assert_eq!((ui.get_pages(), ui.get_error_text()), (2, "".into()));

            // The drive never answers. What it says later is not wanted any more.
            let gone = silence(&far);
            tabs.add_files(vec![slow.clone()], "", Some(1));
            tabs.add_files(vec![slow.clone()], "", None);
            wait_until("end of the wait", || waiting(&ui).is_empty());
            let said = ui.get_error_text();
            assert!(said.contains(if rtl { "لا يستجيب" } else { "does not answer" }), "{said}");
            drop(gone);
            pass(500);
            assert_eq!(ui.get_pages(), 2);
            assert_eq!(ui.get_merge_sources().row_count(), 0);
            ui.set_error_text("".into());

            // The same for a file that opens.
            let awake = slow_drive(&tabs);
            let file = folder.pdf("Slow.pdf", &["slow"]);
            tabs.open(file.clone());
            assert!(waiting(&ui).contains("Slow.pdf"));
            ui.global::<Waiting>().invoke_cancel();
            assert_eq!(waiting(&ui), "");
            tabs.open(file);
            wait_until("end of the second wait", || waiting(&ui).is_empty());
            assert!(ui.get_error_text().contains("Slow.pdf"));
            awake.store(true, Ordering::SeqCst);
            pass(500);
            assert_eq!(titles(&ui), ["Book.pdf"]);

            // A document that is closed misses nothing.
            ui.set_error_text("".into());
            let gone = silence(&far);
            tabs.add_files(vec![slow], "", Some(1));
            tabs.close(0);
            wait_until("closed document", || waiting(&ui).is_empty());
            drop(gone);
            pass(300);
            assert_eq!(ui.get_error_text(), "");
        }
    });
}

#[test]
fn pages_come_after_what_is_being_written() {
    on_ui_thread(|| {
        let folder = Folder::new("written");
        let far = folder.0.join("far");
        std::fs::create_dir(&far).unwrap();
        let slow = folder.pdf("far/a.pdf", &["slow"]);
        let (ui, tabs, _, _) = common::tabbed(false);
        tabs.open(folder.pdf("Book.pdf", &["one", "two"]));
        ui.global::<Markup>().set_open(true);
        settle(ui.window());

        // Words on the page.
        let gone = silence(&far);
        tabs.add_files(vec![slow.clone()], "", Some(1));
        let typing = ui.global::<Writing>();
        typing.invoke_begin(0, 50., 100.);
        typing.set_draft("Hal".into());
        drop(gone);
        pass(600);
        assert_eq!(ui.get_pages(), 2);
        assert!(typing.get_open() && typing.get_draft() == "Hal");
        assert!(waiting(&ui).contains("ready"));
        typing.set_draft("Half".into());
        typing.invoke_finish(false);
        wait_until("page after the words", || ui.get_pages() == 3);
        assert_eq!(ui.get_error_text(), "");
        ui.invoke_organize_undo();
        settle(ui.window());

        // The name of a title.
        let gone = silence(&far);
        tabs.add_files(vec![slow], "", Some(1));
        let titles = ui.global::<Bookmarks>();
        titles.invoke_add(0, 0.0);
        titles.set_draft("Chap".into());
        assert!(titles.get_editing() >= 0);
        drop(gone);
        pass(600);
        assert_eq!(ui.get_pages(), 2);
        assert!(titles.get_editing() >= 0 && titles.get_draft() == "Chap");
        titles.set_draft("Chapter".into());
        titles.invoke_settle(true);
        wait_until("page after the name", || ui.get_pages() == 3);
    });
}

#[test]
fn pages_wait_for_the_text_of_a_comment_and_for_a_form_field() {
    on_ui_thread(|| {
        let folder = Folder::new("fields");
        let far = folder.0.join("far");
        std::fs::create_dir(&far).unwrap();
        let slow = folder.pdf("far/a.pdf", &["slow"]);
        let (ui, tabs, _, _) = common::tabbed(false);
        tabs.open(folder.file("Form.pdf", &sample_form::after(false, 0, 1)));
        settle(ui.window());

        let gone = silence(&far);
        tabs.add_files(vec![slow.clone()], "", Some(0));
        // The text of a comment has the keys.
        ui.global::<Typing>().set_place(2);
        drop(gone);
        pass(600);
        assert_eq!(ui.get_pages(), 2);
        assert!(waiting(&ui).contains("ready"));
        ui.global::<Typing>().set_place(0);
        wait_until("page after the comment", || ui.get_pages() == 3);
        ui.invoke_organize_undo();
        settle(ui.window());

        let gone = silence(&far);
        tabs.add_files(vec![slow], "", Some(0));
        let forms = ui.global::<Forms>();
        let label = sample_form::words(false).name;
        let boxes = forms.invoke_boxes(1, forms.get_version());
        let place = boxes.iter().find(|b| b.label == label).unwrap().place;
        forms.invoke_focus(place);
        forms.set_draft("Sara".into());
        drop(gone);
        pass(600);
        assert_eq!(ui.get_pages(), 2);
        assert_eq!((forms.get_focused(), forms.get_draft()), (place, "Sara".into()));
        assert!(forms.invoke_commit());
        forms.invoke_leave(place);
        wait_until("page after the field", || ui.get_pages() == 3);
        // The words are in their field, on the page behind it.
        let boxes = forms.invoke_boxes(2, forms.get_version());
        assert!(boxes.iter().any(|b| b.label == label && b.text == "Sara"));
        assert_eq!(ui.get_error_text(), "");
    });
}

#[test]
fn replace_duplicate_and_reverse_in_both_directions() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let folder = Folder::new("organize");
            let source = folder.pdf("replacement.pdf", &["skip", "new"]);
            let (ui, tabs) = grid(&folder, rtl, &["one", "two", "three"]);
            ui.window().set_size(LogicalSize::new(1440., 2000.));
            ui.set_inspector_open(true);
            ui.set_dark(rtl);
            settle(ui.window());
            ui.invoke_run_command("reverse-pages".into());
            settle(ui.window());
            assert_eq!(words(&ui), ["three", "two", "one"]);
            ui.invoke_organize_undo();
            settle(ui.window());
            ui.invoke_toggle_page_select(1, false, false);
            let path = source.to_string_lossy();
            ui.invoke_organize_replace(path.as_ref().into(), "".into());
            wait_until("count mismatch", || !ui.get_error_text().is_empty());
            assert_eq!(words(&ui), ["one", "two", "three"]);
            assert!(!ui.get_can_undo());
            let chosen = source.clone();
            ui.global::<Tabs>().on_pick_pages(move |range, at| {
                assert_eq!(at, -2);
                tabs.replace_from_pdf(chosen.clone(), &range);
            });
            ui.set_insert_page_range("٢".into());
            settle(ui.window());
            let labels = if rtl {
                [
                    "استبدال الصفحات المحددة",
                    "تكرار الصفحات المحددة",
                    "عكس ترتيب الصفحات",
                ]
            } else {
                [
                    "Replace selected pages",
                    "Duplicate selected pages",
                    "Reverse page order",
                ]
            };
            for label in labels {
                assert!(find(ui.window(), label).is_some(), "{label}");
            }
            click(ui.window(), labels[0]);
            wait_until("replacement", || ui.get_error_text().is_empty());
            settle(ui.window());
            assert_eq!(words(&ui), ["one", "new", "three"]);
            ui.invoke_run_command("duplicate-pages".into());
            settle(ui.window());
            assert_eq!(words(&ui), ["one", "new", "new", "three"]);
            ui.invoke_organize_undo();
            settle(ui.window());
            assert_eq!(words(&ui), ["one", "new", "three"]);
            ui.invoke_organize_undo();
            settle(ui.window());
            assert_eq!(words(&ui), ["one", "two", "three"]);
            ui.invoke_organize_redo();
            settle(ui.window());
            assert_eq!(words(&ui), ["one", "new", "three"]);
        }
    });
}

#[test]
fn a_selected_page_stays_selected_when_others_come() {
    on_ui_thread(|| {
        let folder = Folder::new("selected");
        let far = folder.0.join("far");
        std::fs::create_dir(&far).unwrap();
        let slow = folder.pdf("far/a.pdf", &["slow"]);
        let (ui, tabs) = grid(&folder, false, &["one", "two", "three"]);
        let selected = |ui: &ViewerWindow| -> Vec<i32> {
            let cards = ui.get_organizer_cards();
            let cards = cards.iter().filter(|card| card.selected);
            cards.map(|card| card.page_index).collect()
        };
        ui.invoke_toggle_page_select(1, false, false);
        assert_eq!(selected(&ui), [1]);

        let gone = silence(&far);
        tabs.add_files(vec![slow.clone()], "", Some(0));
        drop(gone);
        wait_until("page", || ui.get_pages() == 4);
        assert_eq!(selected(&ui), [2]);
        ui.invoke_organize_undo();
        settle(ui.window());
        assert_eq!(selected(&ui), [1]);
        ui.invoke_organize_redo();
        settle(ui.window());
        assert_eq!((ui.get_pages(), selected(&ui)), (4, vec![2]));
        ui.invoke_organize_undo();
        settle(ui.window());
        assert_eq!(selected(&ui), [1]);
        // Files that come at once do the same.
        tabs.add_files(vec![slow.clone()], "", Some(0));
        settle(ui.window());
        assert_eq!(selected(&ui), [2]);
        ui.invoke_organize_delete();
        settle(ui.window());
        assert_eq!(words(&ui), ["slow", "one", "three"]);

        // While a page is dragged none come in between.
        let gone = silence(&far);
        tabs.add_files(vec![slow], "", Some(0));
        ui.set_organize_mode(true);
        settle(ui.window());
        let gap = before(&ui, 2);
        let position = LogicalPosition::new(gap.x + 94., gap.y + 60.);
        let button = slint::platform::PointerEventButton::Left;
        ui.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        drop(gone);
        pass(600);
        assert_eq!(ui.get_pages(), 3);
        ui.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        wait_until("page after the drag", || ui.get_pages() == 4);
    });
}

/// The native events of the pointer, which reach the window before anything in it.
#[cfg(feature = "winit")]
struct Pointer<'a>(&'a ViewerWindow, maktab_kit::drops::Listener);

#[cfg(feature = "winit")]
impl<'a> Pointer<'a> {
    fn new(ui: &'a ViewerWindow) -> Self {
        Self(ui, maktab_kit::drops::Listener::new(ui, |_, _| {}))
    }

    fn hear(&self, event: slint::winit_030::winit::event::WindowEvent) {
        wathaeq_slint::window_event(self.0, &self.1, &event);
    }

    fn go(&self, position: LogicalPosition) {
        use slint::winit_030::winit::{dpi, event};
        let to = dpi::LogicalPosition::new(position.x, position.y);
        self.hear(event::WindowEvent::CursorMoved {
            device_id: event::DeviceId::dummy(),
            position: to.to_physical(f64::from(self.0.window().scale_factor())),
        });
        let moved = WindowEvent::PointerMoved { position };
        self.0.window().dispatch_event(moved);
    }

    fn button(&self, position: LogicalPosition, right: bool, down: bool) {
        use slint::platform::PointerEventButton;
        use slint::winit_030::winit::event;
        self.hear(event::WindowEvent::MouseInput {
            device_id: event::DeviceId::dummy(),
            state: if down {
                event::ElementState::Pressed
            } else {
                event::ElementState::Released
            },
            button: if right {
                event::MouseButton::Right
            } else {
                event::MouseButton::Left
            },
        });
        let button = if right {
            PointerEventButton::Right
        } else {
            PointerEventButton::Left
        };
        self.0.window().dispatch_event(if down {
            WindowEvent::PointerPressed { position, button }
        } else {
            WindowEvent::PointerReleased { position, button }
        });
    }
}

#[cfg(feature = "winit")]
#[test]
fn pages_wait_as_long_as_the_left_button_is_down_and_no_longer() {
    on_ui_thread(|| {
        let folder = Folder::new("button");
        let far = folder.0.join("far");
        std::fs::create_dir(&far).unwrap();
        let slow = folder.pdf("far/a.pdf", &["slow"]);
        let (ui, tabs) = grid(&folder, false, &["page"; 30]);
        let pointer = Pointer::new(&ui);
        let late = || {
            let gone = silence(&far);
            tabs.add_files(vec![slow.clone()], "", Some(0));
            gone
        };
        let stays = |pages: i32| {
            pass(600);
            assert_eq!(ui.get_pages(), pages);
            assert!(waiting(&ui).contains("ready"));
        };

        // On the buttons of a card, which are not part of the card itself.
        for name in ["Rotate page 2 90° CW", "Select page 2"] {
            let gone = late();
            settle(ui.window());
            // The line about the files moves the grid down.
            let (x, y) = find(ui.window(), name).unwrap();
            let at = LogicalPosition::new(x, y);
            pointer.go(at);
            pointer.button(at, false, true);
            drop(gone);
            stays(30);
            // Away from the button, so that nothing is clicked.
            let gap = before(&ui, 2);
            pointer.go(gap);
            pointer.button(gap, false, false);
            wait_until("page after the button", || {
                assert_eq!(ui.get_error_text(), "", "{name}");
                ui.get_pages() == 31
            });
            ui.invoke_organize_undo();
            settle(ui.window());
        }

        // Another button ends what the left one began on a page, so nothing is in the way then.
        ui.set_organize_mode(false);
        settle(ui.window());
        let held = || ui.global::<Waiting>().get_held();
        let mut places = (0..20).map(|i| LogicalPosition::new(750., 250. + 20. * i as f32));
        let on_page = places.find(|at| {
            pointer.button(*at, false, true);
            let on_page = held();
            pointer.button(*at, false, false);
            on_page
        });
        let at = on_page.unwrap();
        assert!(!held());
        let gone = late();
        pointer.go(at);
        pointer.button(at, false, true);
        assert!(held());
        pointer.button(at, true, true);
        assert!(!held());
        drop(gone);
        wait_until("page after the other button", || ui.get_pages() == 31);
        pointer.button(at, true, false);
        pointer.button(at, false, false);
        ui.invoke_organize_undo();
        settle(ui.window());

        // The pressed page is far away when the button goes up.
        ui.set_scroll_y(0.);
        settle(ui.window());
        pointer.button(at, false, true);
        assert!(held());
        let gone = late();
        ui.set_scroll_y(-9000.);
        settle(ui.window());
        drop(gone);
        stays(30);
        pointer.button(at, false, false);
        wait_until("page after the scroll", || ui.get_pages() == 31);
        ui.invoke_organize_undo();
        settle(ui.window());

        // Or its card is deleted.
        ui.set_organize_mode(true);
        settle(ui.window());
        let gap = before(&ui, 1);
        let card = LogicalPosition::new(gap.x + 94., gap.y + 60.);
        pointer.go(card);
        pointer.button(card, false, true);
        ui.invoke_organize_delete_page(0);
        settle(ui.window());
        pointer.button(card, false, false);
        drop(late());
        wait_until("page after the deleted one", || ui.get_pages() == 30);

        // The button goes up in another window, and this one never hears of it.
        use slint::winit_030::winit::event::WindowEvent as Native;
        pointer.go(card);
        pointer.button(card, false, true);
        let gone = late();
        pointer.hear(Native::Focused(false));
        pointer.go(gap);
        drop(gone);
        stays(30);
        pointer.hear(Native::Focused(true));
        assert!(held());
        pointer.go(card);
        wait_until("page after the focus", || ui.get_pages() == 31);
    });
}

#[test]
fn closing_with_files_on_the_way_says_that_they_will_be_missing() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let folder = Folder::new(if rtl { "leave-ar" } else { "leave" });
            let far = folder.0.join("far");
            std::fs::create_dir(&far).unwrap();
            let slow = folder.pdf("far/a.pdf", &["slow"]);
            let (ui, tabs) = grid(&folder, rtl, &["one", "two"]);
            ui.invoke_organize_rotate_page(0, 90);
            let line = if rtl { "قيد الانتظار" } else { "still to come" };
            let question = ui.global::<CloseQuestion>();
            let ask = || {
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                settle(ui.window());
                assert!(question.get_open());
                question.get_warning().contains(line)
            };
            assert!(!ask());
            question.invoke_answer(CloseAnswer::Cancel);
            let gone = silence(&far);
            tabs.add_files(vec![slow], "", Some(0));
            assert!(ask());
            // Nothing comes in behind the question.
            drop(gone);
            pass(600);
            assert!(question.get_open());
            assert_eq!(ui.get_pages(), 2);
            question.invoke_answer(CloseAnswer::Cancel);
            wait_until("the late page", || ui.get_pages() == 3);
            assert!(!question.get_open());
        }
    });
}

#[test]
fn a_drive_that_stops_in_the_middle_of_a_file_is_given_up() {
    on_ui_thread(|| {
        let folder = Folder::new("stuck");
        let far = folder.0.join("far");
        std::fs::create_dir(&far).unwrap();
        let slow = folder.pdf("far/a.pdf", &["slow"]);
        let (ui, tabs) = grid(&folder, false, &["one", "two"]);
        let stuck = stick(&far);
        tabs.add_files(vec![slow.clone()], "", Some(1));
        assert!(waiting(&ui).contains("a.pdf"));
        wait_until("end of the wait", || waiting(&ui).is_empty());
        let said = ui.get_error_text();
        assert!(said.contains("does not answer"), "{said}");

        // The same file right after Cancel is waited for again.
        tabs.add_files(vec![slow.clone()], "", Some(1));
        assert!(waiting(&ui).contains("a.pdf"));
        ui.global::<Waiting>().invoke_cancel();
        assert_eq!(waiting(&ui), "");
        tabs.add_files(vec![slow], "", Some(1));
        assert!(waiting(&ui).contains("a.pdf"));
        drop(stuck);
        wait_until("page", || ui.get_pages() == 3);
        pass(300);
        assert_eq!(words(&ui), ["one", "slow", "two"]);
    });
}

#[test]
fn files_whose_turn_comes_late_on_a_slow_drive_open_too() {
    on_ui_thread(|| {
        let folder = Folder::new("turns");
        let (ui, tabs, _, _) = common::tabbed(false);
        // Four at a time, so the last ones are asked for after more than the two seconds that a
        // drive has here.
        tabs.set_drives(|path| {
            std::thread::sleep(Duration::from_millis(800));
            DriveAnswer {
                real: path.canonicalize().ok(),
                ..DriveAnswer::default()
            }
        });
        let files: Vec<_> = (0..16)
            .map(|i| folder.pdf(&format!("F{i}.pdf"), &["page"]))
            .collect();
        tabs.open_all(files);
        wait_until("all files", || titles(&ui).len() == 16);
        assert_eq!(ui.get_error_text(), "");
        assert_eq!(waiting(&ui), "");
    });
}

#[test]
fn a_tab_that_was_clicked_shows_after_the_comparison() {
    on_ui_thread(|| {
        let folder = Folder::new("clicked");
        let (ui, tabs, _, _) = common::tabbed(false);
        tabs.open(folder.pdf("Near.pdf", &["near"]));
        let awake = slow_drive(&tabs);
        tabs.restore(vec![folder.pdf("Slow.pdf", &["slow"])], 0);
        tabs.select(1);
        assert!(waiting(&ui).contains("Slow.pdf"));
        ui.global::<Comparing>().set_open(true);
        awake.store(true, Ordering::SeqCst);
        pass(600);
        assert!(ui.global::<Comparing>().get_open());
        assert_eq!(ui.global::<Tabs>().get_current(), 0);
        ui.global::<Comparing>().set_open(false);
        wait_until("tab", || ui.global::<Tabs>().get_current() == 1);
        assert_eq!(words(&ui), ["slow"]);
    });
}

/// After a drop people click on the window and go on with the keyboard.
#[test]
fn clicks_on_an_empty_place_leave_the_keys_to_the_viewer() {
    on_ui_thread(|| {
        let folder = Folder::new("clicks");
        let (ui, tabs) = grid(&folder, false, &["one", "two"]);
        let new = folder.pdf("new.pdf", &["new"]);
        let control = SharedString::from(Key::Control);
        for organize in [true, false] {
            ui.set_organize_mode(organize);
            ui.invoke_focus_viewer();
            settle(ui.window());
            for time in 0..4 {
                tabs.add_files(vec![new.clone()], "", Some(1));
                assert_eq!(ui.get_pages(), 3);
                // Below the page cards, or below the small pages at the side.
                tap(ui.window(), (210., 850.));
                settle(ui.window());
                let hold = WindowEvent::KeyPressed { text: control.clone() };
                ui.window().dispatch_event(hold);
                key(ui.window(), "z");
                let let_go = WindowEvent::KeyReleased { text: control.clone() };
                ui.window().dispatch_event(let_go);
                settle(ui.window());
                assert_eq!(ui.get_pages(), 2, "click {time}, organize: {organize}");
            }
        }
    });
}

/// Words that are being typed on a page go there before the pages change under them.
#[test]
fn dropped_files_wait_for_the_words_being_typed_on_a_page() {
    on_ui_thread(|| {
        let folder = Folder::new("typed");
        let (ui, tabs, saved, _) = common::tabbed(false);
        tabs.open(folder.pdf("Book.pdf", &["one", "two"]));
        ui.global::<Markup>().set_open(true);
        settle(ui.window());
        let new = folder.pdf("new.pdf", &["new"]);
        let typing = ui.global::<Writing>();
        typing.invoke_begin(0, 50., 100.);
        // The font lacks this letter, so the words can't leave the field yet.
        typing.set_draft("Kept 漢".into());
        tabs.add_files(vec![new.clone()], "", Some(0));
        assert_eq!(ui.get_pages(), 2);
        assert!(ui.get_error_text().contains("漢"));
        assert!(typing.get_open() && typing.get_draft() == "Kept 漢");
        // The file is not opened over them either.
        tabs.drag(Drag::Dropped(vec![new.clone()], None));
        assert_eq!(titles(&ui), ["Book.pdf"]);
        assert!(typing.get_open() && typing.get_draft() == "Kept 漢");
        // The merge list changes no page.
        tabs.add_files(vec![new.clone()], "", None);
        assert_eq!(ui.get_merge_sources().row_count(), 1);
        assert!(typing.get_open());

        typing.set_draft("Kept".into());
        tabs.add_files(vec![new], "", Some(0));
        assert_eq!(ui.get_error_text(), "");
        assert!(!typing.get_open());
        ui.invoke_organize_save(false, false);
        let file = saved.borrow()[0].1.clone();
        let edit = EditSession::open(file, Limits::standalone()).unwrap();
        assert_eq!(edit.page_count(), 3);
        let marks = edit.marks().0;
        assert_eq!(marks.len(), 1);
        // On the page they were typed on, which is the second one now.
        assert_eq!((marks[0].text.as_str(), marks[0].page), ("Kept", 1));
    });
}

#[test]
fn a_drop_does_not_take_a_password_that_is_being_typed() {
    on_ui_thread(|| {
        let folder = Folder::new("password");
        let (ui, tabs, _, _) = common::tabbed(false);
        let file = folder.pdf("One.pdf", &["one"]);
        ui.set_password_required(true);
        settle(ui.window());
        assert!(!ui.get_password_started());
        click(ui.window(), "Password");
        type_text(ui.window(), "ab");
        settle(ui.window());
        assert!(ui.get_password_started());
        tabs.drag(Drag::Dropped(vec![file.clone()], None));
        assert!(titles(&ui).is_empty() && ui.get_password_started());
        ui.set_password_required(false);
        tabs.drag(Drag::Dropped(vec![file], None));
        assert_eq!(titles(&ui), ["One.pdf"]);
    });
}

#[test]
fn a_picture_dropped_in_the_reader_says_where_pictures_go() {
    on_ui_thread(|| {
        for (rtl, said) in [(false, "This is a picture."), (true, "هذه صورة.")] {
            let folder = Folder::new(if rtl { "picture-ar" } else { "picture" });
            let (ui, tabs, _, _) = common::tabbed(rtl);
            let picture = folder.file("Photo.JPG", include_bytes!("library.jpg"));
            tabs.drag(Drag::Dropped(vec![picture], None));
            assert!(ui.get_error_text().starts_with(said));
            assert!(titles(&ui).is_empty());
        }
    });
}

/// The window has one filter for its events, for the fields and for dropped files.
#[cfg(feature = "winit")]
#[test]
fn an_event_of_the_window_reaches_the_fields_and_the_drops() {
    use maktab_kit::drops::Listener;
    use slint::winit_030::winit::event::WindowEvent;
    on_ui_thread(|| {
        let (ui, _tabs, _, _) = common::tabbed(false);
        let told = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&told);
        let drops = Listener::new(&ui, move |_, drag| sink.borrow_mut().push(drag));
        let hear = |event| wathaeq_slint::window_event(&ui, &drops, &event);
        let active = || ui.global::<Typing>().get_active();
        assert!(active());
        hear(WindowEvent::Focused(false));
        assert!(!active());
        hear(WindowEvent::DroppedFile("one.pdf".into()));
        assert!(!active());
        hear(WindowEvent::Focused(true));
        assert!(active());
        common::wait_until("drop", || !told.borrow().is_empty());
        assert_eq!(*told.borrow(), [Drag::Dropped(vec!["one.pdf".into()], None)]);
    });
}

#[test]
fn one_broken_file_leaves_the_pages_and_the_list_as_they_were() {
    on_ui_thread(|| {
        let folder = Folder::new("broken");
        let (ui, tabs) = grid(&folder, false, &["one", "two"]);
        let good = folder.pdf("Good.pdf", &["good"]);
        let bad = folder.file("Bad.pdf", b"%PDF-1.7\nnothing");
        let gone = folder.0.join("Gone.pdf");
        tabs.add_files(vec![good.clone()], "", None);
        for wrong in [&bad, &gone] {
            tabs.add_files(vec![good.clone(), wrong.clone()], "", Some(1));
            assert_eq!(words(&ui), ["one", "two"]);
            let name = wrong.file_name().unwrap().to_str().unwrap();
            let said = ui.get_error_text();
            assert!(said.contains(name) && !said.contains("Good"), "{said}");
            assert_eq!(ui.get_merge_sources().row_count(), 1);
        }
        assert!(!ui.get_can_undo());
        // Pages are chosen for one file, not for several.
        tabs.add_files(vec![good.clone(), good.clone()], "1", Some(0));
        assert!(ui.get_error_text().starts_with("A page range is for one file only"));
        tabs.add_files(vec![good.clone(), gone], "", None);
        assert_eq!(ui.get_merge_sources().row_count(), 1);
    });
}

#[test]
fn the_buttons_ask_for_files_when_no_path_is_typed() {
    on_ui_thread(|| {
        let folder = Folder::new("dialog");
        let (ui, tabs) = grid(&folder, false, &["one", "two"]);
        ui.window().set_size(LogicalSize::new(1440., 1800.));
        ui.set_inspector_open(true);
        settle(ui.window());
        // In place of the dialog.
        let two = folder.pdf("Two.pdf", &["left out", "taken"]);
        let one = folder.pdf("One.pdf", &["other"]);
        let set = Rc::clone(&tabs);
        ui.global::<Tabs>().on_pick_pages(move |range, at| {
            let files = if range.is_empty() {
                vec![two.clone(), one.clone()]
            } else {
                vec![two.clone()]
            };
            set.add_files(files, &range, usize::try_from(at).ok());
        });
        ui.set_insert_page_range("2".into());
        click(ui.window(), "Choose Files to Insert");
        settle(ui.window());
        assert_eq!(ui.get_error_text(), "");
        assert_eq!(words(&ui), ["taken", "one", "two"]);
        assert!(!ui.get_inline_edit_dirty());

        ui.set_insert_page_range("".into());
        click(ui.window(), "Add to the merge queue");
        settle(ui.window());
        let list: Vec<_> = ui.get_merge_sources().iter().collect();
        assert_eq!(list.len(), 2);
        assert!(list[0].contains("Two.pdf") && list[1].contains("One.pdf"));

        // With a path, the button takes that file.
        ui.set_insert_source_path("somewhere.pdf".into());
        settle(ui.window());
        assert!(find(ui.window(), "Choose Files to Insert").is_none());
        assert!(find(ui.window(), "Insert Here").is_some());
    });
}

#[test]
fn new_documents_from_the_keyboard_and_picture_picker() {
    on_ui_thread(|| {
        let folder = Folder::new("new-documents");
        let picture = |name, w, h| {
            folder.file(
                name,
                &wathaeq_core::image_io::encode_png(w, h, &vec![255; (w * h * 4) as usize])
                    .unwrap(),
            )
        };
        let first = picture("a.png", 24, 12);
        let second = picture("z.png", 12, 36);
        for rtl in [false, true] {
            let (ui, tabs, saved, _) = common::tabbed(rtl);
            ui.set_dark(rtl);
            let controls = ui.global::<Tabs>();
            let blank = if rtl {
                "ملف PDF فارغ جديد…"
            } else {
                "New Blank PDF…"
            };
            let pictures = if rtl {
                "ملف PDF جديد من صور…"
            } else {
                "New PDF from Pictures…"
            };
            assert!(find(ui.window(), blank).is_some());
            assert!(find(ui.window(), pictures).is_some());
            ui.invoke_focus_viewer();
            ui.window().dispatch_event(WindowEvent::KeyPressed {
                text: Key::Control.into(),
            });
            key(ui.window(), if rtl { "ى" } else { "n" });
            ui.window().dispatch_event(WindowEvent::KeyReleased {
                text: Key::Control.into(),
            });
            assert!(controls.get_creating());
            assert!(!controls.get_pictures());
            controls.set_creating(false);
            controls.invoke_create_pdf(1, true, 3, 0, false);
            settle(ui.window());
            assert!(ui.get_dirty() && controls.get_untitled());
            assert_eq!(ui.get_pages(), 3);
            assert!(find(ui.window(), pictures).is_some());
            let asked = Rc::new(std::cell::Cell::new(false));
            let called = Rc::clone(&asked);
            controls.on_save_as(move || called.set(true));
            ui.invoke_organize_save(false, false);
            assert!(asked.get() && saved.borrow().is_empty());
            let picked = Rc::clone(&tabs);
            let paths = vec![first.clone(), second.clone()];
            controls.on_pick_pictures(move || picked.start_pictures(paths.clone()));
            ui.invoke_run_command("new-pictures".into());
            assert!(controls.get_creating() && controls.get_pictures());
            controls.invoke_move_picture(1, -1);
            assert!(controls
                .get_picture_names()
                .row_data(0)
                .unwrap()
                .contains("z.png"));
            controls.set_creating(false);
            controls.invoke_create_pdf(0, false, 0, 0, true);
            wait_until("picture tab", || controls.get_items().row_count() == 2);
            assert_eq!(ui.get_pages(), 2);
            assert!(ui.get_paper_height() > ui.get_paper_width());
            assert!(controls.get_items().iter().all(|item| item.unsaved));
            tabs.select(0);
            assert_eq!(ui.get_pages(), 3);
            assert!(ui.get_dirty());
        }
    });
}
