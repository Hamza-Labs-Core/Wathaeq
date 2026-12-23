// SPDX-License-Identifier: MPL-2.0
//! Several files in one window: each keeps its own changes, and none is lost when closing.
mod common;

use common::{click, find, on_ui_thread, picture, sample_book, sample_form, settle, wait_until};
use slint::{platform::WindowEvent, ComponentHandle, Model};
use std::path::{Path, PathBuf};
use wathaeq_core::{EditSession, Limits};
use wathaeq_slint::{
    CloseAnswer, CloseQuestion, ExportQuestion, Forms, Markup, TabItem, Tabs, ViewerWindow,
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
        assert!(ui.get_dirty());
        ui.invoke_organize_undo();
        assert_eq!(filled(&ui), "");
        assert!(!items(&ui)[0].unsaved);

        click(ui.window(), "book.pdf");
        settle(ui.window());
        assert_eq!((ui.get_current_page(), ui.get_zoom()), (4, 0.5));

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
