// SPDX-License-Identifier: MPL-2.0
//! A smaller copy through the real window: what is said before and after, and the new file.
mod common;

use common::{click, find, key, on_ui_thread, picture, settle, wait_until};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle,
};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wathaeq_core::{Allowed, Document, EditSession, Limits, PageSize, Protection, SaveMode};
use wathaeq_slint::{
    CloseAnswer, CloseQuestion, CloseWaits, PartsWriter, Portable, Shrinking, TabSet, ViewerWindow,
};

/// Keeps the new file in memory.
#[derive(Default)]
struct Shelf {
    made: Mutex<Vec<Vec<u8>>>,
    full: bool,
    /// Held while the disk is slow.
    slow: Mutex<()>,
    writing: AtomicBool,
}

impl PartsWriter for Shelf {
    fn extracted(&self, _: &Path, _: &[u8]) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn redacted(&self, _: &Path, _: &[u8]) -> std::io::Result<PathBuf> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    fn exported(&self, source: &Path, suffix: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
        self.made.lock().unwrap().push(bytes.into());
        Ok(source.with_file_name(suffix))
    }
    fn flattened(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
        self.made.lock().unwrap().push(bytes.into());
        Ok(source.with_file_name("report-flat.pdf"))
    }
    fn smaller(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
        if self.full {
            return Err(std::io::ErrorKind::StorageFull.into());
        }
        self.writing.store(true, Ordering::Relaxed);
        let _slow = self.slow.lock().unwrap();
        self.made.lock().unwrap().push(bytes.into());
        Ok(source.with_file_name("report-smaller.pdf"))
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

/// The agreement with a photo on a page of its own, much finer than the page needs.
fn report(rtl: bool) -> Vec<u8> {
    let lang = if rtl { "ar" } else { "en" };
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../docs/samples/agreement-{lang}.pdf"));
    let mut edit = EditSession::open(std::fs::read(path).unwrap(), Limits::attachment()).unwrap();
    let mut noise = 7u32;
    let pixels: Vec<u8> = (0..1600 * 1200)
        .flat_map(|i| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let (x, y, grain) = (i % 1600, i / 1600, noise >> 28);
            [x / 8 + grain, y / 6 + grain, (x + y) / 14 + grain, 255].map(|v| v as u8)
        })
        .collect();
    let photo = wathaeq_core::encode_jpeg(1600, 1200, &pixels, 95).unwrap();
    edit.insert_image_page(1, &photo, PageSize::A4, 200.0)
        .unwrap();
    edit.save_bytes(SaveMode::Compact).unwrap()
}

fn window(
    name: &str,
    rtl: bool,
    bytes: &[u8],
    full: bool,
) -> (ViewerWindow, Rc<TabSet>, Arc<Shelf>, Folder) {
    let folder = std::env::temp_dir().join(format!("wathaeq-small-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join(if rtl { "تقرير.pdf" } else { "report.pdf" });
    std::fs::write(&file, bytes).unwrap();
    let (ui, tabs, _, _) = common::tabbed(rtl);
    let shelf = Arc::new(Shelf {
        full,
        ..Shelf::default()
    });
    tabs.set_parts_writer(Arc::clone(&shelf) as Arc<dyn PartsWriter>);
    tabs.open(file);
    settle(ui.window());
    ui.invoke_run_command("smaller".into());
    settle(ui.window());
    (ui, tabs, shelf, Folder(folder))
}

fn finish(ui: &ViewerWindow) {
    wait_until("the smaller copy", || !ui.global::<Shrinking>().get_busy());
    settle(ui.window());
}

#[test]
fn a_smaller_copy_is_a_new_file_and_both_sizes_are_shown() {
    on_ui_thread(|| {
        let bytes = report(false);
        let (ui, _tabs, shelf, folder) = window("made", false, &bytes, false);
        // The command shows the panel, and its button has the keyboard.
        assert!(find(ui.window(), "Make a Smaller Copy").is_some());
        assert!(!ui.global::<Shrinking>().get_signed());
        key(ui.window(), Key::Return);
        assert!(ui.global::<Shrinking>().get_busy());
        // Asking again changes nothing.
        ui.global::<Shrinking>().invoke_start();
        finish(&ui);
        let made = std::mem::take(&mut *shelf.made.lock().unwrap());
        assert_eq!(made.len(), 1);
        assert!(made[0].len() < bytes.len() / 2);
        let doc = Document::open(made[0].clone(), Limits::standalone()).unwrap();
        assert_eq!(doc.page_count(), 2);
        let said = ui.get_status();
        assert!(
            said.starts_with("Saved \u{2068}report-smaller.pdf\u{2069}: ")
                && said.contains(" KB instead of "),
            "{said}"
        );
        assert_eq!(ui.get_error_text(), "");
        assert_eq!(std::fs::read(folder.0.join("report.pdf")).unwrap(), bytes);
        assert!(!ui.get_dirty());

        // Of the small one there is no smaller one.
        let (ui, _tabs, shelf, _folder) = window("again", false, &made[0], false);
        click(ui.window(), "Make a Smaller Copy");
        finish(&ui);
        assert!(shelf.made.lock().unwrap().is_empty());
        assert!(
            ui.get_status().contains("already as small"),
            "{}",
            ui.get_status()
        );
        let _ = ui.hide();
    });
}

#[test]
fn a_full_disk_and_stopping_are_said() {
    on_ui_thread(|| {
        let bytes = report(true);
        let (ui, _tabs, _shelf, _folder) = window("full", true, &bytes, true);
        click(ui.window(), "إنشاء نسخة أصغر");
        finish(&ui);
        assert!(ui.get_error_text().contains("تعذّر حفظ"));
        assert_eq!(ui.get_status(), "");

        click(ui.window(), "إنشاء نسخة أصغر");
        ui.global::<Shrinking>().invoke_cancel();
        finish(&ui);
        assert_eq!(ui.get_error_text(), "");
        assert!(ui.get_status().contains("لم يُنشأ"), "{}", ui.get_status());
        let _ = ui.hide();
    });
}

/// The copy is not cut off by a window that closes, unless the person says so.
#[test]
fn a_window_that_makes_a_copy_does_not_just_close() {
    on_ui_thread(|| {
        let bytes = report(false);
        for changed in [false, true] {
            let (ui, _tabs, shelf, _folder) = window("close", false, &bytes, false);
            let question = ui.global::<CloseQuestion>();
            let close = || {
                ui.window().dispatch_event(WindowEvent::CloseRequested);
                settle(ui.window());
            };
            let slow = shelf.slow.lock().unwrap();
            key(ui.window(), Key::Return);
            wait_until("the new file", || shelf.writing.load(Ordering::Relaxed));
            if changed {
                ui.invoke_organize_insert_blank();
            }
            close();
            let asks = || {
                let is_open = question.get_waits() == CloseWaits::Files;
                let title = find(ui.window(), "Wathaeq is still writing files");
                assert_eq!(title.is_some(), is_open);
                is_open && ui.window().is_visible() && !question.get_open()
            };
            assert!(asks());
            // Closing again answers nothing.
            std::thread::sleep(Duration::from_millis(1300));
            close();
            assert!(asks());
            if changed {
                let stop = || {
                    key(ui.window(), Key::Tab);
                    key(ui.window(), Key::Return);
                    settle(ui.window());
                };
                // The changes have their question after it. Whoever stays has stopped nothing,
                // and is asked about the copy again.
                stop();
                assert!(!asks() && ui.window().is_visible() && question.get_open());
                close();
                assert!(ui.window().is_visible() && question.get_open());
                question.invoke_answer(CloseAnswer::Cancel);
                settle(ui.window());
                assert!(ui.window().is_visible() && !question.get_open());
                close();
                assert!(asks());
                stop();
                assert!(ui.window().is_visible() && question.get_open());
                question.invoke_answer(CloseAnswer::Discard);
            } else {
                drop(slow);
                finish(&ui);
                assert_eq!(shelf.made.lock().unwrap().len(), 1);
                assert_eq!(ui.get_error_text(), "");
                wait_until("no question", || !asks());
                close();
            }
            wait_until("closed window", || !ui.window().is_visible());
        }
    });
}

/// A signed page, with a picture that can be packed.
fn signed() -> Vec<u8> {
    let content = "0 0 1 rg 20 20 100 50 re f ".repeat(400);
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] /SigFlags 3 >> >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [4 0 R] /Contents 6 0 R >>"
            .into(),
        "<< /Type /Annot /Subtype /Widget /FT /Sig /T (Signed) /V 5 0 R /P 3 0 R \
         /Rect [0 0 0 0] >>"
            .to_string(),
        "<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /adbe.pkcs7.detached \
         /Contents <3000> /ByteRange [0 10 20 30] >>"
            .into(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    let mut out = "%PDF-1.7\n".to_string();
    let mut table = "0000000000 65535 f \n".to_string();
    for (i, object) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
    }
    let (start, size) = (out.len(), objects.len() + 1);
    out += &format!(
        "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
    );
    out.into_bytes()
}

#[test]
fn a_signed_file_says_so_before_the_copy_is_made() {
    on_ui_thread(|| {
        let (ui, _tabs, shelf, _folder) = window("signed", false, &signed(), false);
        assert!(find(ui.window(), "This file is signed. The copy won't be.").is_some());
        click(ui.window(), "Make a Smaller Copy");
        finish(&ui);
        assert!(
            ui.get_status().ends_with("It is not signed."),
            "{} {}",
            ui.get_status(),
            ui.get_error_text()
        );
        let new = shelf.made.lock().unwrap().pop().unwrap();
        let doc = Document::open(new, Limits::standalone()).unwrap();
        assert!(doc.security_report().signatures.is_empty());
        let _ = ui.hide();
    });
}

#[test]
fn a_new_password_goes_into_the_copy() {
    on_ui_thread(|| {
        let (ui, tabs, shelf, _folder) = window("locked", false, &report(false), false);
        let word: String = ('a'..='h').collect();
        let none = String::new();
        let lock = Protection::new(&word, &none, Allowed::default()).unwrap();
        let session = tabs.session().unwrap();
        session
            .borrow_mut()
            .edit_session_mut()
            .protect(Some(lock))
            .unwrap();
        ui.global::<Shrinking>().invoke_start();
        finish(&ui);
        let new = shelf.made.lock().unwrap().pop().unwrap();
        assert!(Document::open(new.clone(), Limits::standalone()).is_err());
        assert!(Document::open_with_password(new, &word, Limits::standalone()).is_ok());
        let _ = ui.hide();
    });
}

/// `retina-{ar,en}-smaller-{dark,light}.png`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let (ui, _tabs, _, _folder) = window("shots", rtl, &report(rtl), false);
            ui.global::<Shrinking>().invoke_start();
            finish(&ui);
            ui.global::<Shrinking>().set_signed(true);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                paper.set_choice(if dark { 1 } else { -1 });
                picture(&ui, &dir.join(format!("retina-{lang}-smaller-{theme}.png")));
            }
            ui.invoke_run_command("flatten".into());
            settle(ui.window());
            for (theme, dark) in [("dark", true), ("light", false)] {
                ui.set_dark(dark);
                paper.set_choice(if dark { 1 } else { -1 });
                picture(&ui, &dir.join(format!("retina-{lang}-flatten-{theme}.png")));
            }
            let _ = ui.hide();
        }
    });
}

#[test]
fn flatten_waits_for_confirmation_in_both_languages() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let bytes = report(rtl);
            let (ui, _tabs, shelf, _folder) =
                window(if rtl { "flat-ar" } else { "flat" }, rtl, &bytes, false);
            ui.invoke_run_command("flatten".into());
            settle(ui.window());
            assert!(find(
                ui.window(),
                if rtl {
                    "إنشاء نسخة ثابتة"
                } else {
                    "Make a Flattened Copy"
                }
            )
            .is_some());
            assert!(shelf.made.lock().unwrap().is_empty());
            key(ui.window(), Key::Return);
            finish(&ui);
            assert_eq!(shelf.made.lock().unwrap().len(), 1);
            ui.hide().unwrap();
        }
    });
}

#[test]
fn recognition_waits_for_confirmation_in_both_languages() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let bytes = report(rtl);
            let (ui, _tabs, shelf, _folder) =
                window(if rtl { "flat-ar" } else { "flat" }, rtl, &bytes, false);
            ui.invoke_run_command("ocr".into());
            settle(ui.window());
            assert!(find(
                ui.window(),
                if rtl {
                    "تعرّف على الصفحة الحالية"
                } else {
                    "Recognize current page"
                }
            )
            .is_some());
            assert!(shelf.made.lock().unwrap().is_empty());
            key(ui.window(), Key::Return);
            finish(&ui);
            assert!(shelf.made.lock().unwrap().is_empty());
            assert!(!ui.get_status().is_empty());
            ui.hide().unwrap();
        }
    });
}

#[test]
fn an_archive_check_says_who_made_it_in_both_languages() {
    on_ui_thread(|| {
        // The full check is used where it is installed.
        let full = wathaeq_core::archive::verapdf_available();
        for rtl in [false, true] {
            let name = if rtl { "pdfa-ar" } else { "pdfa-en" };
            let (ui, _tabs, shelf, _folder) = window(name, rtl, &common::pages(&["Hello"]), false);
            ui.invoke_run_command("archive".into());
            settle(ui.window());
            let portable = ui.global::<Portable>();
            for kind in ["check", "archive"] {
                // The file names no profile that veraPDF could check it with, and the copy does.
                let who = match (full && kind == "archive", rtl) {
                    (true, _) => "veraPDF",
                    (false, false) => "built-in",
                    (false, true) => "المدمج",
                };
                portable.invoke_run(kind.into());
                wait_until("the archive", || !portable.get_busy());
                settle(ui.window());
                let said = portable.get_result();
                assert!(said.contains(who), "{kind}: {said}");
                assert!(!said.contains("WATHAEQ_VERAPDF_JAR"), "{said}");
                // The page has a font by name only, so the file as it is fails and nothing is
                // written for a check. The copy is made in another way.
                let made = shelf.made.lock().unwrap();
                assert_eq!(made.len(), usize::from(kind == "archive"), "{said}");
                assert_eq!(ui.get_error_text().is_empty(), kind == "archive", "{said}");
            }
            assert!(shelf.made.lock().unwrap()[0].starts_with(b"%PDF-1."));
            ui.hide().unwrap();
        }
    });
}

#[test]
fn office_commands_show_accessible_controls_and_export_from_the_keyboard() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _tabs, shelf, _folder) = window(
                if rtl { "portable-ar" } else { "portable-en" },
                rtl,
                &common::pages(&["Hello"]),
                false,
            );
            ui.set_dark(rtl);
            ui.invoke_run_command("office".into());
            settle(ui.window());
            assert!(find(
                ui.window(),
                if rtl {
                    "وورد (DOCX)"
                } else {
                    "Word (DOCX)"
                }
            )
            .is_some());
            key(ui.window(), Key::Return);
            wait_until("editable copy", || !shelf.made.lock().unwrap().is_empty());
            assert!(shelf.made.lock().unwrap()[0].starts_with(b"PK"));
            for (id, en, ar) in [
                ("archive", "Check original PDF/A", "فحص الملف الأصلي"),
                ("recipients", "Add certificate", "إضافة شهادة"),
            ] {
                ui.invoke_run_command(id.into());
                settle(ui.window());
                assert!(find(ui.window(), if rtl { ar } else { en }).is_some());
            }
            ui.hide().unwrap();
        }
    });
}
