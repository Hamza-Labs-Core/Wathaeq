// SPDX-License-Identifier: MPL-2.0
//! Saving the files inside a PDF through the real window.
mod common;

use common::{click, find, key, on_ui_thread, picture, settle, wait_until};
use slint::platform::{Key, WindowEvent};
use slint::ComponentHandle;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wathaeq_slint::{
    is_closing, Attached, AttachedStore, Chosen, CloseAnswer, CloseQuestion, CloseWaits, NotStored,
    Splitting, TabSet, Tabs, ViewerWindow,
};

/// Stands in for the windows of the system and the disk.
#[derive(Default)]
struct Shelf {
    /// What the person chooses.
    choice: Mutex<Option<PathBuf>>,
    /// The names the system was asked to save, and the folders it was asked for.
    asked: Mutex<Vec<String>>,
    stored: Mutex<Vec<(PathBuf, Vec<u8>)>>,
    unmarked: bool,
    full: bool,
    /// Write real files, on a drive without hard links.
    real: bool,
    /// Held while the disk is slow.
    slow: Mutex<()>,
    writing: AtomicBool,
}

impl Shelf {
    fn put(&self, file: PathBuf, bytes: &[u8]) -> Result<bool, NotStored> {
        if self.full {
            return Err(NotStored::Io(ErrorKind::StorageFull));
        }
        self.stored.lock().unwrap().push((file, bytes.into()));
        Ok(!self.unmarked)
    }
    fn names(&self) -> Vec<String> {
        let stored = self.stored.lock().unwrap();
        let names = stored.iter().map(|(file, _)| file.file_name().unwrap());
        names.map(|name| name.to_string_lossy().into()).collect()
    }
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }
}

impl AttachedStore for Shelf {
    fn ask_file(&self, _: &ViewerWindow, _: &Path, name: &str, then: Chosen) {
        self.asked.lock().unwrap().push(name.into());
        let chosen = self.choice.lock().unwrap().clone();
        then(chosen);
    }
    fn ask_folder(&self, _: &ViewerWindow, _: &Path, then: Chosen) {
        self.asked.lock().unwrap().push("folder".into());
        let chosen = self.choice.lock().unwrap().clone();
        then(chosen);
    }
    fn store(
        &self,
        file: &Path,
        _: bool,
        in_use: &[PathBuf],
        bytes: &[u8],
    ) -> Result<bool, NotStored> {
        if in_use.iter().any(|open| open == file) {
            return Err(NotStored::InUse);
        }
        self.put(file.into(), bytes)
    }
    fn store_in(&self, folder: &Path, name: &str, bytes: &[u8]) -> Result<bool, NotStored> {
        let file = folder.join(name);
        let wait = || {
            self.writing.store(true, Ordering::Relaxed);
            drop(self.slow.lock().unwrap());
        };
        if self.real {
            wathaeq_core::write_by_taking_name(&file, bytes, |_| wait())?;
        } else {
            wait();
        }
        self.put(file, bytes)
    }
}

/// A page with these files in the PDF.
fn pdf(files: &[(&str, &str)]) -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] >>".into(),
    ];
    let names: String = (0..files.len())
        .map(|i| format!("(f{i:03}) {} 0 R ", 5 + 2 * i))
        .collect();
    objects.push(format!("<< /Names [{names}] >>"));
    for (i, (name, text)) in files.iter().enumerate() {
        let hex: String = name.encode_utf16().map(|c| format!("{c:04X}")).collect();
        objects.push(format!(
            "<< /Type /Filespec /UF <FEFF{hex}> /EF << /F {} 0 R >> >>",
            6 + 2 * i
        ));
        objects.push(format!(
            "<< /Type /EmbeddedFile /Length {} >>\nstream\n{text}\nendstream",
            text.len()
        ));
    }
    assemble(&objects)
}

fn assemble(objects: &[String]) -> Vec<u8> {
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

struct Opened {
    ui: ViewerWindow,
    tabs: Rc<TabSet>,
    shelf: Arc<Shelf>,
    file: PathBuf,
}

impl Drop for Opened {
    fn drop(&mut self) {
        let _ = self.ui.hide();
        let _ = std::fs::remove_dir_all(self.file.parent().unwrap());
    }
}

impl Opened {
    fn new(name: &str, rtl: bool, files: &[(&str, &str)], shelf: Shelf) -> Self {
        Self::of(name, rtl, &pdf(files), shelf)
    }

    fn of(name: &str, rtl: bool, bytes: &[u8], shelf: Shelf) -> Self {
        let folder =
            std::env::temp_dir().join(format!("wathaeq-inside-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("report.pdf");
        std::fs::write(&file, bytes).unwrap();
        let (ui, tabs, _, _) = common::tabbed(rtl);
        let shelf = Arc::new(shelf);
        shelf
            .choice
            .lock()
            .unwrap()
            .get_or_insert_with(|| folder.join("chosen"));
        tabs.set_attached_store(Arc::clone(&shelf) as Arc<dyn AttachedStore>);
        tabs.open(file.clone());
        settle(ui.window());
        ui.invoke_run_command("attachments".into());
        settle(ui.window());
        Self {
            ui,
            tabs,
            shelf,
            file,
        }
    }

    fn click(&self, label: &str) {
        click(self.ui.window(), label);
        self.finish();
    }

    fn finish(&self) {
        wait_until("the attached files", || {
            !self.ui.global::<Attached>().get_busy()
        });
        settle(self.ui.window());
    }

    fn sees(&self, label: &str) -> bool {
        find(self.ui.window(), label).is_some()
    }

    fn title(&self) -> String {
        self.ui.global::<Attached>().get_title().into()
    }
}

const LIST: &str = "Save \u{2068}list.csv\u{2069}";
const SETUP: &str = "Save \u{2068}setup.exe\u{2069}";

#[test]
fn a_harmless_file_goes_where_the_system_says() {
    on_ui_thread(|| {
        let own = Opened::new("one", false, &[("list.csv", "a,b")], Shelf::default());
        // One file needs no button for all of them.
        assert!(!own.sees("Save All Files"));
        own.click(LIST);
        assert_eq!(own.title(), "");
        assert_eq!(own.shelf.asked(), ["list.csv"]);
        assert_eq!(own.shelf.stored.lock().unwrap()[0].1, b"a,b");
        assert_eq!(own.ui.get_status(), "Saved \u{2068}chosen\u{2069}.");

        // Never over a file that is open here.
        own.shelf.choice.lock().unwrap().replace(own.file.clone());
        own.click(LIST);
        assert!(own.ui.get_error_text().contains("open in Wathaeq"));

        // Closing the window of the system saves nothing.
        own.shelf.choice.lock().unwrap().take();
        own.click(LIST);
        assert_eq!(own.shelf.stored.lock().unwrap().len(), 1);
        assert_eq!(own.ui.get_error_text(), "");
        assert!(!own.ui.get_dirty());
    });
}

#[test]
fn a_program_is_asked_about_and_a_held_key_is_no_answer() {
    on_ui_thread(|| {
        let own = Opened::new("ask", false, &[("setup.exe", "MZ")], Shelf::default());
        let window = own.ui.window();
        own.click(SETUP);
        assert_eq!(own.title(), "\u{2068}setup.exe\u{2069}");
        assert!(own
            .ui
            .global::<Attached>()
            .get_text()
            .contains("This is a program."));
        assert!(own.shelf.asked().is_empty());
        // The key that pressed the button is still down.
        for held in [Key::Return.into(), slint::SharedString::from(" ")] {
            window.dispatch_event(WindowEvent::KeyPressRepeated { text: held });
        }
        settle(window);
        assert_ne!(own.title(), "");
        // Pressed anew it means Cancel.
        key(window, Key::Return);
        settle(window);
        assert_eq!(own.title(), "");
        assert!(own.shelf.asked().is_empty());

        own.click(SETUP);
        key(window, Key::Escape);
        settle(window);
        assert!(own.title().is_empty() && own.shelf.asked().is_empty());

        // With the keyboard to the other answer.
        own.click(SETUP);
        key(window, Key::Tab);
        key(window, Key::Return);
        own.finish();
        assert_eq!(own.shelf.asked(), ["setup.exe"]);
        assert_eq!(own.shelf.names(), ["chosen"]);
    });
}

#[test]
fn all_files_are_saved_with_or_without_those_that_can_run() {
    on_ui_thread(|| {
        let files = [
            ("list.csv", "a,b"),
            ("setup.exe", "MZ"),
            ("bill.pdf.txt", "hello"),
            ("bill.docx.pdf", "no PDF"),
            ("list.csv", "c,d"),
        ];
        let own = Opened::new("all", false, &files, Shelf::default());
        own.click("Save All Files");
        let text = own.ui.global::<Attached>().get_text();
        assert!(
            text.starts_with(
                "\u{2068}setup.exe\u{2069}, a program\n\u{2068}bill.docx.pdf\u{2069}, not really a .pdf file\n"
            ),
            "{text}"
        );
        own.click("Save only the others");
        assert_eq!(own.shelf.asked(), ["folder"]);
        assert_eq!(own.shelf.names(), ["list.csv", "bill.pdf.txt", "list.csv"]);
        assert_eq!(
            own.ui.get_status(),
            "Saved 3 files in \u{2068}chosen\u{2069}."
        );

        own.click("Save All Files");
        own.click("Save all");
        assert_eq!(own.shelf.names().len(), 8);

        own.click("Save All Files");
        own.click("Cancel");
        assert_eq!(own.shelf.names().len(), 8);
    });
}

#[test]
fn a_full_disk_and_a_drive_without_marks_are_said() {
    on_ui_thread(|| {
        let full = Shelf {
            full: true,
            ..Shelf::default()
        };
        let files = [("a.csv", "1"), ("b.csv", "2")];
        let own = Opened::new("full", false, &files, full);
        own.click("Save \u{2068}a.csv\u{2069}");
        assert!(own.ui.get_error_text().contains("StorageFull"));
        own.click("Save All Files");
        let said = own.ui.get_error_text();
        assert!(
            said.starts_with("Saved 0 files") && said.contains("The drive is full"),
            "{said}"
        );
        drop(own);

        let stick = Shelf {
            unmarked: true,
            ..Shelf::default()
        };
        let own = Opened::new("stick", true, &files, stick);
        own.click("حفظ كل الملفات");
        let said = own.ui.get_status();
        assert!(
            said.starts_with("حُفظ ملفان في") && said.contains("لن يحذّرك النظام"),
            "{said}"
        );
    });
}

/// Many names for one stream of 200 MB, which is small in the file.
fn many_in_one() -> Vec<u8> {
    let packed = miniz_oxide::deflate::compress_to_vec_zlib(&vec![b' '; 200 << 20], 1);
    let names: String = (0..1_024)
        .map(|i| format!("(f{i:05}) << /Type /Filespec /UF (a.txt) /EF << /F 5 0 R >> >> "))
        .collect();
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = "0000000000 65535 f \n".to_string();
    let mut add = |object: &[u8], out: &mut Vec<u8>, i: usize| {
        table += &format!("{:010} 00000 n \n", out.len());
        out.extend(format!("{i} 0 obj\n").into_bytes());
        out.extend(object);
        out.extend(b"\nendobj\n");
    };
    let catalog = "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles 4 0 R >> >>";
    add(catalog.as_bytes(), &mut out, 1);
    add(b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>", &mut out, 2);
    let page = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] >>";
    add(page.as_bytes(), &mut out, 3);
    add(format!("<< /Names [{names}] >>").as_bytes(), &mut out, 4);
    let mut stream = format!(
        "<< /Type /EmbeddedFile /Filter /FlateDecode /Length {} >>\nstream\n",
        packed.len()
    )
    .into_bytes();
    stream.extend(packed);
    stream.extend(b"\nendstream");
    add(&stream, &mut out, 5);
    let start = out.len();
    out.extend(
        format!(
            "xref\n0 6\n{table}trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
        )
        .into_bytes(),
    );
    out
}

#[test]
fn files_that_would_fill_the_disk_are_not_saved_and_stopping_works() {
    on_ui_thread(|| {
        let own = Opened::of("bomb", false, &many_in_one(), Shelf::default());
        own.click("Save All Files");
        let said = own.ui.get_error_text();
        assert!(said.contains("more than 1 GB"), "{said}");
        assert!(own.shelf.asked().is_empty() && own.shelf.names().is_empty());

        assert!(!own.sees("Stop"));
        drop(own);

        // The first file is being written when the work is stopped.
        let files = [("a.csv", "1"), ("b.csv", "2"), ("c.csv", "3")];
        let own = Opened::new("stop", false, &files, Shelf::default());
        let slow = own.shelf.slow.lock().unwrap();
        click(own.ui.window(), "Save All Files");
        wait_until("the first file", || {
            own.shelf.writing.load(Ordering::Relaxed)
        });
        settle(own.ui.window());
        click(own.ui.window(), "Stop");
        drop(slow);
        own.finish();
        assert_eq!(own.shelf.names(), ["a.csv"]);
        assert_eq!(
            own.ui.get_status(),
            "Stopped. Saved 1 file in \u{2068}chosen\u{2069}."
        );
        assert!(!own.sees("Stop"));
    });
}

fn pump_for(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        common::pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether the question about files that are being written shows. Its title is on screen then.
fn asks(own: &Opened) -> bool {
    let is_open = own.ui.global::<CloseQuestion>().get_waits() == CloseWaits::Files;
    let title = if own.ui.get_rtl() {
        "ما زال وثائق يكتب ملفات"
    } else {
        "Wathaeq is still writing files"
    };
    assert_eq!(own.sees(title), is_open);
    is_open
}

fn close(own: &Opened) {
    let window = own.ui.window();
    window.dispatch_event(WindowEvent::CloseRequested);
    settle(window);
}

/// A tab asks, and then the whole window is to close while files are written: there is one question
/// at a time, and none is left behind it.
#[test]
fn the_question_about_files_takes_the_place_of_the_one_of_a_tab() {
    on_ui_thread(|| {
        let files = [("a.csv", "1"), ("b.csv", "2")];
        for (typed, goes_back) in [(false, true), (true, true), (false, false), (true, false)] {
            let own = Opened::new("one-question", false, &files, Shelf::default());
            let window = own.ui.window();
            let shelf = Arc::clone(&own.shelf);
            let slow = shelf.slow.lock().unwrap();
            click(window, "Save All Files");
            wait_until("the first file", || shelf.writing.load(Ordering::Relaxed));
            settle(window);
            let cut = own.ui.global::<Splitting>();
            if typed {
                cut.set_pages("1".into());
            } else {
                own.ui.invoke_organize_insert_blank();
            }
            let question = own.ui.global::<CloseQuestion>();
            own.tabs.close(0);
            settle(window);
            assert!(question.get_open() && question.get_unapplied() == typed);
            close(&own);
            assert!(asks(&own) && !question.get_open() && !own.ui.get_unsaved_open());
            if goes_back {
                // Held down, the key goes on nowhere.
                let text = slint::SharedString::from(Key::Return);
                window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                window.dispatch_event(WindowEvent::KeyPressRepeated { text: text.clone() });
                settle(window);
                assert!(asks(&own));
                window.dispatch_event(WindowEvent::KeyReleased { text });
                settle(window);
                assert!(!asks(&own));
            }
            drop(slow);
            own.finish();
            wait_until("no question", || !asks(&own));
            settle(window);
            assert!(window.is_visible() && !question.get_open());
            assert!(!own.ui.global::<Tabs>().get_closing_tab());
            assert_eq!(cut.get_pages(), if typed { "1" } else { "" });
            assert_eq!(own.ui.get_dirty(), !typed);
            // Now there is only the one about the changes.
            close(&own);
            assert!(question.get_open() && !asks(&own));
            question.invoke_answer(CloseAnswer::Discard);
            wait_until("closed window", || !window.is_visible());
        }
    });
}

#[test]
fn a_window_that_writes_files_asks_before_it_closes() {
    on_ui_thread(|| {
        let files = [("a.csv", "1"), ("b.csv", "2"), ("c.csv", "3")];
        for answer in ["", "Keep waiting", "Stop and close"] {
            let own = Opened::new("close", false, &files, Shelf::default());
            let shelf = Arc::clone(&own.shelf);
            let slow = shelf.slow.lock().unwrap();
            click(own.ui.window(), "Save All Files");
            wait_until("the first file", || shelf.writing.load(Ordering::Relaxed));
            settle(own.ui.window());
            // The second click of a double-click changes nothing.
            let window = own.ui.window();
            window.dispatch_event(WindowEvent::CloseRequested);
            window.dispatch_event(WindowEvent::CloseRequested);
            assert!(window.is_visible());
            settle(window);
            assert!(asks(&own) && own.ui.get_error_text().is_empty());
            // Quit from the Dock waits for the files.
            assert!(is_closing(&own.ui));
            // A click that was meant for what was here before is no answer.
            click(window, "Stop and close");
            settle(window);
            assert!(asks(&own) && window.is_visible());
            pump_for(700);
            if !answer.is_empty() {
                click(window, answer);
                settle(window);
                assert!(!asks(&own));
            }
            if answer != "Stop and close" {
                assert!(window.is_visible() && is_closing(&own.ui));
                drop(slow);
                own.finish();
                assert_eq!(shelf.names(), ["a.csv", "b.csv", "c.csv"]);
                // The question has gone by itself.
                wait_until("no question", || !asks(&own));
                assert_eq!(own.ui.get_error_text(), "");
                assert!(!is_closing(&own.ui) && window.is_visible());
                close(&own);
            }
            wait_until("closed window", || !own.ui.window().is_visible());
        }
    });
}

/// Only the button stops the files: not closing again, however late and often, and not a key that
/// is held down. The answer about one job is none about the next.
#[test]
fn each_job_is_asked_about_and_closing_again_stops_nothing() {
    on_ui_thread(|| {
        let files = [("a.csv", "1"), ("b.csv", "2"), ("c.csv", "3")];
        let own = Opened::new("next", false, &files, Shelf::default());
        let (window, shelf) = (own.ui.window(), Arc::clone(&own.shelf));
        let start = || {
            shelf.writing.store(false, Ordering::Relaxed);
            click(window, "Save All Files");
            wait_until("the first file", || shelf.writing.load(Ordering::Relaxed));
            settle(window);
        };
        let slow = shelf.slow.lock().unwrap();
        start();
        close(&own);
        assert!(window.is_visible() && asks(&own));
        // The question follows the language, and goes away in the other one too.
        own.ui.set_rtl(true);
        pump_for(300);
        assert!(asks(&own));
        drop(slow);
        own.finish();
        pump_for(300);
        assert!(!asks(&own) && own.ui.get_error_text().is_empty());
        own.ui.set_rtl(false);
        settle(window);
        assert_eq!(shelf.names().len(), 3);

        let slow = shelf.slow.lock().unwrap();
        start();
        pump_for(1300);
        close(&own);
        assert!(window.is_visible() && asks(&own));
        // Some systems wait a second before a held key repeats, then it goes fast.
        pump_for(1000);
        for _ in 0..12 {
            window.dispatch_event(WindowEvent::CloseRequested);
            pump_for(100);
            assert!(window.is_visible());
        }
        pump_for(1300);
        close(&own);
        assert!(window.is_visible() && asks(&own));
        // It starts at the answer that stops nothing, also when it is asked again.
        key(window, Key::Tab);
        close(&own);
        for held in [Key::Return.into(), slint::SharedString::from(" ")] {
            window.dispatch_event(WindowEvent::KeyPressRepeated { text: held });
        }
        settle(window);
        assert!(window.is_visible() && asks(&own));
        for answer in [Key::Return, Key::Escape] {
            key(window, answer);
            settle(window);
            assert!(window.is_visible() && !asks(&own));
            assert!(own.ui.global::<Attached>().get_busy());
            close(&own);
            assert!(window.is_visible() && asks(&own));
        }
        key(window, Key::Tab);
        key(window, Key::Return);
        wait_until("closed window", || !window.is_visible());
        drop(slow);
        assert!(own.tabs.stop_writing(Duration::from_secs(20)));
        // The file that was being written is whole, and no other was begun.
        assert_eq!(shelf.names().len(), 4);
    });
}

/// A window that closes while a file has its name but no content yet.
#[test]
fn closing_leaves_whole_files_or_none() {
    on_ui_thread(|| {
        let shelf = Shelf {
            real: true,
            ..Shelf::default()
        };
        let own = Opened::new("whole", false, &[("a.csv", "1"), ("b.csv", "2")], shelf);
        let (window, shelf) = (own.ui.window(), Arc::clone(&own.shelf));
        let folder = own.file.with_file_name("chosen");
        std::fs::create_dir(&folder).unwrap();
        let slow = shelf.slow.lock().unwrap();
        click(window, "Save All Files");
        wait_until("the first file", || shelf.writing.load(Ordering::Relaxed));
        assert_eq!(std::fs::read(folder.join("a.csv")).unwrap(), b"");
        close(&own);
        assert!(asks(&own));
        key(window, Key::Tab);
        key(window, Key::Return);
        wait_until("closed window", || !window.is_visible());
        assert!(!own.tabs.stop_writing(Duration::from_millis(50)));
        drop(slow);
        assert!(own.tabs.stop_writing(Duration::from_secs(20)));
        let names: Vec<_> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["a.csv"]);
        assert_eq!(std::fs::read(folder.join("a.csv")).unwrap(), b"1");
    });
}

/// Neither the question about a file nor the window of the system comes over the one about
/// closing, and nothing is forgotten.
#[test]
fn what_is_ready_waits_for_the_question_about_closing() {
    on_ui_thread(|| {
        let files = [("list.csv", "a,b"), ("setup.exe", "MZ")];
        let own = Opened::new("wait", false, &files, Shelf::default());
        let window = own.ui.window();
        let question = own.ui.global::<CloseQuestion>();
        own.ui.invoke_organize_insert_blank();
        // The harmless file goes on to the window of the system, the other one is asked about.
        let rounds: [(i32, &str, &[&str]); 2] = [
            (0, "", &["list.csv"]),
            (1, "\u{2068}setup.exe\u{2069}", &[]),
        ];
        for (index, title, asked) in rounds {
            close(&own);
            assert!(question.get_open());
            own.ui.global::<Attached>().invoke_save(index);
            pump_for(500);
            assert!(question.get_open() && own.shelf.asked().is_empty());
            assert_eq!(own.title(), "");
            key(window, Key::Escape);
            own.finish();
            assert!(!question.get_open());
            assert_eq!(own.title(), title);
            // Reading the list empties it for the next round.
            assert_eq!(own.shelf.asked(), asked);
        }
        assert_eq!(own.shelf.names(), ["chosen"]);
        // The question about closing comes over the one about the file, which then has the
        // keyboard again.
        // The attachment row also starts with the filename. Match the whole warning.
        let warning = format!(
            "{}. {}",
            own.title(),
            own.ui.global::<Attached>().get_text()
        );
        let shows = || own.sees(&warning);
        assert!(shows());
        close(&own);
        assert!(question.get_open() && !shows());
        key(window, Key::Escape);
        settle(window);
        assert!(!question.get_open() && shows());
        key(window, Key::Escape);
        settle(window);
        assert_eq!(own.title(), "");
        assert!(window.is_visible() && own.ui.get_dirty());
        close(&own);
        question.invoke_answer(CloseAnswer::Discard);
        wait_until("closed window", || !window.is_visible());
    });
}

/// `retina-{ar,en}-attached{,-question}-{dark,light}.png`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl, files) in [
            (
                "ar",
                true,
                [
                    ("المبيعات.xlsx", "x"),
                    ("فاتورة.pdf.exe", "MZ"),
                    ("صورة المقر.jpg", "y"),
                ],
            ),
            (
                "en",
                false,
                [
                    ("Sales.xlsx", "x"),
                    ("invoice.pdf.exe", "MZ"),
                    ("Office photo.jpg", "y"),
                ],
            ),
        ] {
            let own = Opened::new("shots", rtl, &files, Shelf::default());
            let ui = &own.ui;
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            for part in ["", "-question"] {
                if !part.is_empty() {
                    ui.global::<Attached>().invoke_save(1);
                    own.finish();
                }
                for (theme, dark) in [("dark", true), ("light", false)] {
                    ui.set_dark(dark);
                    paper.set_choice(if dark { 1 } else { -1 });
                    let name = format!("retina-{lang}-attached{part}-{theme}.png");
                    picture(ui, &dir.join(name));
                }
            }
        }
    });
}

#[test]
fn page_comments_have_accessible_details_navigation_and_the_same_question() {
    on_ui_thread(|| {
        let bytes = assemble(&[
            "<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles << /Names [(list) 5 0 R] >> >> >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Annots [<< /Type /Annot /Subtype /FileAttachment /Rect [10 10 30 30] /Contents (Review) /FS << /F (../setup.exe) /EF << /F 7 0 R >> >> >>] >>".into(),
            "<< /F (list.csv) /EF << /F 6 0 R >> >>".into(),
            "<< /Length 3 >>\nstream\na,b\nendstream".into(),
            "<< /Length 2 >>\nstream\nMZ\nendstream".into(),
        ]);
        for (rtl, page, jump, save, size) in [
            (false, "Page 2", "Go to page 2", "Save", "2 B"),
            (true, "الصفحة 2", "انتقل إلى الصفحة 2", "حفظ", "2 بايت"),
        ] {
            let own = Opened::of("comment", rtl, &bytes, Shelf::default());
            for dark in [true, false] {
                own.ui.set_dark(dark);
                settle(own.ui.window());
                assert!(own.sees(&format!(
                    "\u{2068}setup.exe\u{2069}. {page} · {size}. \u{2068}Review\u{2069}"
                )));
            }
            own.click(jump);
            assert_eq!(own.ui.get_current_page(), 2);
            own.click(&format!("{save} \u{2068}setup.exe\u{2069} · {page}"));
            assert_eq!(own.title(), "\u{2068}setup.exe\u{2069}");
            assert!(own.shelf.asked().is_empty());
            key(own.ui.window(), Key::Escape);
            settle(own.ui.window());
            assert!(own.shelf.names().is_empty());
            if !rtl {
                own.click("Save All Files");
                own.click("Save only the others");
                assert_eq!(own.shelf.names(), ["list.csv"]);
                own.click("Save \u{2068}setup.exe\u{2069} · Page 2");
                key(own.ui.window(), Key::Tab);
                key(own.ui.window(), Key::Return);
                own.finish();
                assert_eq!(own.shelf.asked(), ["folder", "setup.exe"]);
                assert_eq!(own.shelf.stored.lock().unwrap()[1].1, b"MZ");
            }
        }
    });
}

#[test]
fn additions_and_removals_update_the_real_file_list() {
    use slint::Model;
    on_ui_thread(|| {
        for rtl in [false, true] {
            let own = Opened::new("changes", rtl, &[], Shelf::default());
            let path = own.file.with_file_name("بيانات.txt");
            std::fs::write(&path, b"row one").unwrap();
            let attachment = own.ui.global::<Attached>();
            assert!(attachment.get_editable());
            for comment in [false, true] {
                own.ui.set_dark(comment);
                attachment.invoke_add_file(comment, path.to_str().unwrap().into());
                settle(own.ui.window());
                let files = own.ui.get_attachments();
                assert_eq!(files.row_count(), 1);
                assert_eq!(files.row_data(0).unwrap().page, i32::from(comment));
                let label = if rtl { "إزالة" } else { "Remove" };
                let page = match (comment, rtl) {
                    (false, _) => "",
                    (true, true) => " · الصفحة 1",
                    (true, false) => " · Page 1",
                };
                own.click(&format!("{label} \u{2068}بيانات.txt\u{2069}{page}"));
                assert_eq!(own.ui.get_attachments().row_count(), 0);
            }
        }
    });
}

#[test]
fn changing_an_ordinary_destination_to_a_script_needs_a_new_answer() {
    on_ui_thread(|| {
        let own = Opened::new("renamed", false, &[("list.csv", "ok")], Shelf::default());
        own.shelf
            .choice
            .lock()
            .unwrap()
            .replace(own.file.with_file_name("saved.cmd"));
        own.click(LIST);
        assert_eq!(own.title(), "Security warning");
        key(own.ui.window(), Key::Escape);
        own.finish();
        assert!(own.shelf.names().is_empty());
    });
}

#[test]
fn keyboard_layer_changes_are_temporary_and_accessible() {
    use slint::Model;
    use wathaeq_slint::Layers;
    on_ui_thread(|| {
        let bytes = assemble(&[
            "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [4 0 R] /D << /OFF [4 0 R] >> >> >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] >>".into(),
            "<< /Type /OCG /Name (Walls) >>".into(),
        ]);
        for rtl in [false, true] {
            let (ui, _) = common::window(bytes.clone(), "layers.pdf", rtl);
            ui.invoke_run_command("layers".into());
            let state = || ui.global::<Layers>().get_items().row_data(0).unwrap().shown;
            for dark in [true, false] {
                ui.set_dark(dark);
                settle(ui.window());
                assert!(!state());
                common::tick(ui.window(), "\u{2068}Walls\u{2069}");
                settle(ui.window());
                assert!(state());
                key(ui.window(), Key::Space);
                settle(ui.window());
                assert!(!state());
                assert!(!ui.get_dirty());
            }
        }
    });
}
