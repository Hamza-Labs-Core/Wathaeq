// SPDX-License-Identifier: MPL-2.0
//! The files opened last: on the page without a file, in the command field, and on disk.
mod common;

use common::{click, find, key, on_ui_thread, picture, sample_book, settle, type_text, wait_until};
use i_slint_backend_testing::ElementHandle;
use slint::{platform::Key, ComponentHandle, Model};
use std::path::PathBuf;
use std::rc::Rc;
use wathaeq_slint::{recent, RecentFiles, RecentGone, TabSet, ViewerWindow};

struct Folder(PathBuf);
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Folder {
    fn new(name: &str) -> Self {
        let folder =
            std::env::temp_dir().join(format!("wathaeq-recent-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn book(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, sample_book::bytes(false, 2, "")).unwrap();
        path
    }

    /// A window that keeps its list in this folder.
    fn window(&self, rtl: bool) -> (ViewerWindow, Rc<TabSet>) {
        let (ui, tabs, _, _) = common::tabbed(rtl);
        // This folder is in the one for passing files, which the list leaves out.
        let (own, passing) = (self.0.join("own"), self.0.join("passing"));
        std::fs::create_dir_all(&passing).unwrap();
        maktab_kit::recent::stand_in_temporary(&passing);
        recent::install_beside(&ui, &tabs, Some(own), &passing);
        settle(ui.window());
        (ui, tabs)
    }
}

fn names(ui: &ViewerWindow) -> Vec<String> {
    let files = ui.global::<RecentFiles>().get_files();
    files.iter().map(|f| f.name.to_string()).collect()
}

/// Wait until these rows, and no others, say that their file is not there.
fn wait_for_gone(ui: &ViewerWindow, rows: &[bool]) {
    let ui = ui.global::<RecentGone>();
    wait_until("answer about the files", || {
        ui.get_gone().iter().eq(rows.iter().copied())
    });
}

fn row(ui: &ViewerWindow, name: &str) -> String {
    let files = ui.global::<RecentFiles>().get_files();
    let file = files.iter().find(|f| f.name == name).unwrap();
    format!("{name}, {}", file.folder)
}

fn is_chosen(ui: &ViewerWindow, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(ui, label)
        .any(|row| row.accessible_item_selected() == Some(true))
}

#[test]
fn a_file_that_opens_is_first_in_the_list_and_opens_from_there() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let folder = Folder::new("open");
            let (a, b) = (folder.book("a.pdf"), folder.book("far/b.pdf"));
            let (ui, tabs) = folder.window(rtl);
            assert!(names(&ui).is_empty());
            assert!(
                find(ui.window(), "Recent files").is_none(),
                "nothing to show"
            );
            for path in [&a, &b, &a] {
                tabs.open(path.clone());
                settle(ui.window());
            }
            assert_eq!(names(&ui), ["a.pdf", "b.pdf"]);
            assert_eq!(
                ui.global::<wathaeq_slint::Tabs>().get_items().row_count(),
                2
            );
            let _ = ui.hide();

            // The next window has the list too, and a file that cannot be read stays out.
            let (ui, tabs) = folder.window(rtl);
            tabs.open(folder.0.join("nothing.pdf"));
            settle(ui.window());
            assert_eq!(names(&ui), ["a.pdf", "b.pdf"]);
            click(ui.window(), &row(&ui, "b.pdf"));
            wait_until("opened file", || ui.get_pages() == 2);
            assert_eq!(ui.get_doc_title(), "b.pdf");
            assert_eq!(names(&ui), ["b.pdf", "a.pdf"]);
            let _ = ui.hide();
        }
    });
}

#[test]
fn the_list_works_with_the_keyboard() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let folder = Folder::new("keys");
            let (first, tabs) = folder.window(rtl);
            for name in ["c.pdf", "b.pdf", "a.pdf"] {
                tabs.open(folder.book(name));
                settle(first.window());
            }
            let _ = first.hide();
            let (ui, _tabs) = folder.window(rtl);
            assert_eq!(names(&ui), ["a.pdf", "b.pdf", "c.pdf"]);
            let press = |k: Key| {
                key(ui.window(), k);
                settle(ui.window());
            };
            let mut tries = 0;
            while !is_chosen(&ui, &row(&ui, "a.pdf")) {
                press(Key::Tab);
                tries += 1;
                assert!(tries < 60, "Tab never reaches the list");
            }
            press(Key::DownArrow);
            press(Key::DownArrow);
            press(Key::DownArrow);
            assert!(is_chosen(&ui, &row(&ui, "c.pdf")), "it stops at the end");
            // To the pin, which is on the other side in Arabic.
            press(if rtl { Key::LeftArrow } else { Key::RightArrow });
            assert!(!is_chosen(&ui, &row(&ui, "c.pdf")));
            press(Key::Return);
            assert_eq!(names(&ui), ["c.pdf", "a.pdf", "b.pdf"]);
            press(if rtl { Key::RightArrow } else { Key::LeftArrow });
            assert!(
                is_chosen(&ui, &row(&ui, "c.pdf")),
                "the file, not its place"
            );
            press(Key::End);
            press(Key::Delete);
            assert_eq!(names(&ui), ["c.pdf", "a.pdf"]);
            press(Key::Home);
            press(Key::Return);
            wait_until("opened file", || ui.get_pages() == 2);
            assert_eq!(ui.get_doc_title(), "c.pdf");
            let _ = ui.hide();
        }
    });
}

#[test]
fn a_file_that_is_not_there_says_so_and_can_leave_the_list() {
    on_ui_thread(|| {
        let folder = Folder::new("gone");
        let (first, tabs) = folder.window(false);
        let (a, b) = (folder.book("a.pdf"), folder.book("b.pdf"));
        for path in [&a, &b] {
            tabs.open(path.clone());
            settle(first.window());
        }
        let _ = first.hide();
        std::fs::remove_file(&a).unwrap();
        let (ui, tabs) = folder.window(false);
        wait_for_gone(&ui, &[false, true]);
        settle(ui.window());
        let missing = format!("{}, Not found", row(&ui, "a.pdf"));
        let text = ui.global::<wathaeq_slint::KitText>();
        for (answer, left) in [
            (text.get_keep_in_list(), 2),
            (text.get_remove_from_list(), 1),
        ] {
            click(ui.window(), &missing);
            let ask = ui.global::<RecentFiles>();
            wait_until("question", || ask.get_missing() == "a.pdf");
            settle(ui.window());
            // Return keeps the file: its drive can be away.
            key(ui.window(), Key::Return);
            settle(ui.window());
            assert!(ask.get_missing().is_empty());
            assert_eq!(names(&ui).len(), 2);
            click(ui.window(), &missing);
            wait_until("question", || ask.get_missing() == "a.pdf");
            settle(ui.window());
            click(ui.window(), &answer);
            settle(ui.window());
            assert!(ask.get_missing().is_empty());
            assert_eq!(names(&ui).len(), left);
        }
        // Clearing leaves what is pinned.
        ui.global::<RecentFiles>().invoke_pin(0);
        tabs.open(folder.book("c.pdf"));
        settle(ui.window());
        assert_eq!(names(&ui), ["b.pdf", "c.pdf"]);
        ui.global::<RecentFiles>().invoke_clear();
        assert_eq!(names(&ui), ["b.pdf"]);
        let _ = ui.hide();
    });
}

#[test]
fn a_file_that_is_only_there_for_a_while_is_not_listed() {
    on_ui_thread(|| {
        let folder = Folder::new("passing");
        let (ui, tabs) = folder.window(false);
        tabs.open(folder.book("passing/mail/attachment.pdf"));
        settle(ui.window());
        assert_eq!(ui.get_doc_title(), "attachment.pdf");
        assert!(names(&ui).is_empty());
        tabs.open(folder.book("kept.pdf"));
        settle(ui.window());
        assert_eq!(names(&ui), ["kept.pdf"]);
        let _ = ui.hide();
    });
}

#[test]
fn what_is_said_about_a_file_follows_it_when_another_window_changes_the_order() {
    on_ui_thread(|| {
        let folder = Folder::new("order");
        let (first, tabs) = folder.window(false);
        let gone = folder.book("gone.pdf");
        for path in [&gone, &folder.book("b.pdf"), &folder.book("a.pdf")] {
            tabs.open(path.clone());
            settle(first.window());
        }
        std::fs::remove_file(&gone).unwrap();
        let (ui, _tabs) = folder.window(false);
        assert_eq!(names(&ui), ["a.pdf", "b.pdf", "gone.pdf"]);
        wait_for_gone(&ui, &[false, false, true]);
        first.global::<RecentFiles>().invoke_pin(2);
        ui.global::<RecentFiles>().invoke_refresh();
        settle(ui.window());
        assert_eq!(names(&ui), ["gone.pdf", "a.pdf", "b.pdf"]);
        wait_for_gone(&ui, &[true, false, false]);
        for ui in [first, ui] {
            let _ = ui.hide();
        }
    });
}

#[test]
fn the_command_field_finds_recent_files() {
    on_ui_thread(|| {
        let folder = Folder::new("field");
        let (first, tabs) = folder.window(false);
        let long = "a folder with quite a long name".to_owned();
        let deep = format!("Taxes/{long}/{long}/budget.pdf");
        for name in [&*deep, "letter.pdf"] {
            tabs.open(folder.book(name));
            settle(first.window());
        }
        let _ = first.hide();
        let (ui, _tabs) = folder.window(false);
        // The start of a long folder is not shown, but it is found.
        assert!(!row(&ui, "budget.pdf").contains("Taxes"));
        let recent = ui.global::<RecentFiles>();
        let found = recent.invoke_commands(Default::default(), "taxes".into(), 9300);
        assert_eq!(found.row_count(), 1);
        ui.invoke_show_palette();
        settle(ui.window());
        type_text(ui.window(), "budget");
        settle(ui.window());
        key(ui.window(), Key::Return);
        wait_until("opened file", || ui.get_pages() == 2);
        assert_eq!(ui.get_doc_title(), "budget.pdf");
        let _ = ui.hide();
    });
}

/// `retina-{ar,en}-recent-{dark,light}.png`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let folder = Folder::new("shots");
            let files = if rtl {
                [
                    "العمل/عقد الإيجار.pdf",
                    "المدرسة/تسجيل.pdf",
                    "كتب/فن الخط.pdf",
                    "العمل/التقرير السنوي.pdf",
                    "البيت/ضمان الغسالة.pdf",
                ]
            } else {
                [
                    "Work/Lease agreement.pdf",
                    "School/Registration.pdf",
                    "Books/Calligraphy.pdf",
                    "Work/Annual report.pdf",
                    "Home/Washing machine warranty.pdf",
                ]
            };
            let (first, tabs) = folder.window(rtl);
            for name in files {
                tabs.open(folder.book(name));
                settle(first.window());
            }
            first.global::<RecentFiles>().invoke_pin(2);
            let _ = first.hide();
            std::fs::remove_file(folder.0.join(files[1])).unwrap();
            let (ui, _tabs) = folder.window(rtl);
            wait_until("the file that is gone", || {
                let ui = ui.global::<RecentGone>();
                ui.get_gone().iter().filter(|gone| *gone).count() == 1
            });
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                picture(&ui, &dir.join(format!("retina-{lang}-recent-{theme}.png")));
            }
            let _ = ui.hide();
        }
    });
}
