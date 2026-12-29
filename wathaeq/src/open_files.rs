// SPDX-License-Identifier: MPL-2.0
//! What tabs need from this computer: a dialog to choose files, and the list of files to open
//! again the next time, kept only when the person asks for that.

use crate::edited_copy::{failure, Chosen};
use crate::{asking, path_occupied, signing::own_file};
use slint::{ComponentHandle, SharedString, Weak};
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;
use wathaeq_core::write_atomic;
use wathaeq_slint::update::{default_managed_install_dir, safe_default_output_dir};
use wathaeq_slint::{drives, Comparing, TabSet, Tabs, ViewerWindow};

/// More than this would not fit a row of tabs anyway.
const MOST: usize = 50;

fn pick(weak: &Weak<ViewerWindow>, tabs: &Rc<TabSet>) {
    let Some(win) = weak.upgrade() else { return };
    let title = if win.get_rtl() {
        "اختيار مستندات وكتب"
    } else {
        "Choose documents and books"
    };
    let asking = asking::for_file(&win);
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(&win.window().window_handle())
        .set_title(title)
        .add_filter("PDF, EPUB, CBZ, Markdown", &["pdf", "epub", "cbz", "md"])
        .add_filter("PDF", &["pdf"])
        .add_filter("EPUB", &["epub"])
        .add_filter("CBZ", &["cbz"])
        .add_filter("Markdown", &["md"])
        .pick_files();
    let tabs = Rc::clone(tabs);
    let _ = slint::spawn_local(async move {
        let files = dialog.await.unwrap_or_default();
        drop(asking);
        tabs.open_all(files.iter().map(|f| f.path().to_path_buf()).collect());
    });
}

/// Ask for files to insert in front of page `at`, or for the merge list (-1).
fn pick_pages(weak: &Weak<ViewerWindow>, tabs: &Rc<TabSet>, range: SharedString, at: i32) {
    let (Some(win), Some(document)) = (weak.upgrade(), tabs.path()) else {
        return;
    };
    if at == -2 {
        let title = if win.get_rtl() {
            "اختيار ملف PDF للاستبدال"
        } else {
            "Choose replacement PDF"
        };
        let asking = asking::for_file(&win);
        let dialog = rfd::AsyncFileDialog::new()
            .set_parent(&win.window().window_handle())
            .set_title(title)
            .add_filter("PDF", &["pdf"])
            .pick_file();
        let tabs = Rc::clone(tabs);
        let _ = slint::spawn_local(async move {
            let file = dialog.await;
            drop(asking);
            if let Some(file) = file.filter(|_| tabs.path().is_some_and(|now| now == document)) {
                tabs.replace_from_pdf(file.path().to_path_buf(), &range);
            }
        });
        return;
    }
    let (title, kind) = if win.get_rtl() {
        ("اختيار ملفات لإضافتها", "ملفات PDF وصور")
    } else {
        ("Choose files to add", "PDF files and pictures")
    };
    let asking = asking::for_file(&win);
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(&win.window().window_handle())
        .set_title(title)
        .add_filter(kind, &["pdf", "png", "jpg", "jpeg", "webp", "tif", "tiff"])
        .pick_files();
    let tabs = Rc::clone(tabs);
    let _ = slint::spawn_local(async move {
        let files = dialog.await.unwrap_or_default();
        drop(asking);
        // Not every system keeps the window still while its dialog is open.
        if tabs.path().is_some_and(|now| now == document) {
            let files = files.iter().map(|file| file.path().to_path_buf());
            tabs.add_files(files.collect(), &range, usize::try_from(at).ok());
        }
    });
}

/// Ask which file to compare the one that is showing with.
fn pick_to_compare(weak: &Weak<ViewerWindow>, tabs: &Rc<TabSet>) {
    let Some(win) = weak.upgrade() else { return };
    let title = if win.get_rtl() {
        "اختيار الملف القديم"
    } else {
        "Choose the old file"
    };
    let asking = asking::for_file(&win);
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(&win.window().window_handle())
        .set_title(title)
        .add_filter("PDF", &["pdf"])
        .pick_file();
    let tabs = Rc::clone(tabs);
    let _ = slint::spawn_local(async move {
        let file = dialog.await;
        drop(asking);
        if let Some(file) = file {
            tabs.compare(file.path().to_path_buf());
        }
    });
}

/// Ask where to save the file that is showing, and save it there. The dialog of the system asks
/// before it lets a file be replaced.
fn save_as(weak: &Weak<ViewerWindow>, tabs: &Rc<TabSet>) {
    let (Some(win), Some((from, name))) = (weak.upgrade(), tabs.name_to_save()) else {
        return;
    };
    // When the drive of the file is gone, the system offers a folder it knows.
    let folder = (!win.global::<Tabs>().get_untitled() && drives::answers(&name, drives::SOON))
        .then(|| {
            let folder = safe_default_output_dir(&name, default_managed_install_dir().as_deref());
            std::path::absolute(&folder).unwrap_or(folder)
        });
    let title = if win.get_rtl() {
        "حفظ باسم"
    } else {
        "Save As"
    };
    let asking = asking::for_place(&win);
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(&win.window().window_handle())
        .set_title(title)
        .add_filter("PDF", &["pdf"])
        .set_file_name(name.file_name().unwrap_or_default().to_string_lossy());
    let dialog = match folder {
        Some(folder) => dialog.set_directory(folder),
        None => dialog,
    };
    let dialog = dialog.save_file();
    let (weak, tabs) = (weak.clone(), Rc::clone(tabs));
    let _ = slint::spawn_local(async move {
        let file = dialog.await;
        drop(asking);
        let Some(file) = file else { return };
        let Some(rtl) = weak.upgrade().map(|win| win.get_rtl()) else {
            return;
        };
        let chosen = file.path().to_path_buf();
        let to = if is_pdf(&chosen) {
            Ok(chosen)
        } else {
            // Its drive can be gone, and the window goes on while nobody knows.
            let waits = say_waiting(&weak, rtl);
            let asked = chosen.clone();
            let named = drives::beside(move || {
                as_pdf(&asked, drives::PATIENT).map_err(|refused| refused.said(rtl))
            });
            let named = named.await;
            drop(waits);
            named.unwrap_or_else(|| {
                Err(failure(
                    &chosen,
                    &ErrorKind::Other.into(),
                    Chosen::ByHand,
                    rtl,
                ))
            })
        };
        let Some(win) = weak.upgrade() else { return };
        match to {
            Ok(to) => tabs.save_as(&from, to),
            Err(said) => win.set_error_text(said.into()),
        }
    });
}

/// Said in the status bar while a drive takes its time, in English and Arabic.
const WAITING: [&str; 2] = ["Waiting for the drive…", "في انتظار القرص…"];

/// Says that a drive is waited for, as long as this is there, but not for a moment only.
struct Waiting {
    weak: Weak<ViewerWindow>,
    _soon: slint::Timer,
}

fn say_waiting(weak: &Weak<ViewerWindow>, rtl: bool) -> Waiting {
    let (soon, win) = (slint::Timer::default(), weak.clone());
    soon.start(slint::TimerMode::SingleShot, drives::SOON, move || {
        if let Some(win) = win.upgrade() {
            win.set_status(WAITING[usize::from(rtl)].into());
        }
    });
    Waiting {
        weak: weak.clone(),
        _soon: soon,
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let win = self.weak.upgrade();
        if let Some(win) = win.filter(|win| WAITING.contains(&win.get_status().as_str())) {
            win.set_status("".into());
        }
    }
}

/// Why nothing can be saved under the name from the dialog.
#[derive(Debug)]
enum Refused {
    /// A file has this name, and nobody agreed to replace it.
    Taken(String),
    /// Nobody can say whether one has it.
    Unknown(PathBuf, Error),
}

impl Refused {
    /// In words for the window. This can ask the drive once more.
    fn said(&self, rtl: bool) -> String {
        match self {
            Self::Taken(name) if rtl => {
                format!("يوجد ملف باسم \u{2068}{name}\u{2069}. اختر اسمًا آخر.")
            }
            Self::Taken(name) => {
                format!(
                    "There is already a file named \u{2068}{name}\u{2069}. Choose another name."
                )
            }
            Self::Unknown(path, err) => failure(path, err, Chosen::ByHand, rtl),
        }
    }
}

fn is_pdf(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

/// The chosen file, ending in `.pdf`. Not every dialog adds that, and then it has not asked about
/// a file that already has the longer name. A drive that says nothing in `time` is given up.
fn as_pdf(chosen: &Path, time: Duration) -> Result<PathBuf, Refused> {
    if is_pdf(chosen) {
        return Ok(chosen.to_path_buf());
    }
    let mut name = chosen.file_name().unwrap_or_default().to_os_string();
    name.push(".pdf");
    let path = chosen.with_file_name(&name);
    let (tell, said) = mpsc::channel();
    let asked = path.clone();
    let look = std::thread::Builder::new().spawn(move || {
        let _ = tell.send(path_occupied(&asked));
    });
    let taken = look.and_then(|_| {
        let late = |_| Err(ErrorKind::TimedOut.into());
        said.recv_timeout(time).unwrap_or_else(late)
    });
    match taken {
        Ok(false) => Ok(path),
        Ok(true) => Err(Refused::Taken(name.to_string_lossy().into_owned())),
        Err(err) => {
            tracing::warn!(kind = ?err.kind(), "nobody can say whether a chosen name is free");
            Err(Refused::Unknown(path, err))
        }
    }
}

/// Let `win` ask for files, and say whether the last ones come back.
pub(crate) fn wire(win: &ViewerWindow, tabs: &Rc<TabSet>) {
    let picker = win.as_weak();
    let (folder_window, folder_tabs) = (win.as_weak(), tabs.clone());
    win.global::<wathaeq_slint::FolderSearch>()
        .on_pick(move || {
            let Some(win) = folder_window.upgrade() else {
                return;
            };
            let asking = asking::for_file(&win);
            let title = if win.get_rtl() {
                "اختيار مجلد للبحث"
            } else {
                "Choose folder to search"
            };
            let picker = rfd::AsyncFileDialog::new()
                .set_parent(&win.window().window_handle())
                .set_title(title)
                .pick_folder();
            let tabs = folder_tabs.clone();
            let _ = slint::spawn_local(async move {
                let chosen = picker.await;
                drop(asking);
                if let Some(folder) = chosen {
                    tabs.choose_search_folder(folder.path().to_path_buf());
                }
            });
        });
    win.on_pick_mark(move || {
        let Some(win) = picker.upgrade() else { return };
        if win.get_update_installing() {
            return;
        }
        let asking = asking::for_file(&win);
        let dialog = rfd::AsyncFileDialog::new()
            .set_parent(&win.window().window_handle())
            .set_title(if win.get_rtl() {
                "اختيار صورة أو ملف PDF"
            } else {
                "Choose a picture or PDF"
            })
            .add_filter(
                "PNG, JPEG, WebP, TIFF, PDF",
                &["png", "jpg", "jpeg", "webp", "tif", "tiff", "pdf"],
            )
            .pick_file();
        let weak = picker.clone();
        let _ = slint::spawn_local(async move {
            let file = dialog.await;
            drop(asking);
            if let (Some(file), Some(win)) = (file, weak.upgrade()) {
                if let Some(path) = file.path().to_str() {
                    win.invoke_mark_chosen(path.into());
                }
            }
        });
    });
    tabs.set_reopen(own_file("open-files").is_some_and(|f| f.exists()));
    let weak = win.as_weak();
    let ui = win.global::<Tabs>();
    ui.set_can_save_as(true);
    let (w, t) = (weak.clone(), Rc::clone(tabs));
    ui.on_pick_pictures(move || {
        let Some(win) = w.upgrade() else { return };
        let asking = asking::for_file(&win);
        let title = if win.get_rtl() {
            "اختيار صور"
        } else {
            "Choose pictures"
        };
        let dialog = rfd::AsyncFileDialog::new()
            .set_parent(&win.window().window_handle())
            .set_title(title)
            .add_filter(title, &["jpg", "jpeg", "png", "webp", "tif", "tiff"])
            .pick_files();
        let tabs = Rc::clone(&t);
        let _ = slint::spawn_local(async move {
            let files = dialog.await.unwrap_or_default();
            drop(asking);
            tabs.start_pictures(files.iter().map(|file| file.path().to_path_buf()).collect());
        });
    });
    let (w, t) = (weak.clone(), Rc::clone(tabs));
    ui.on_save_as(move || save_as(&w, &t));
    let ui_compare = win.global::<Comparing>();
    ui_compare.set_available(true);
    let (w, t) = (weak.clone(), Rc::clone(tabs));
    ui_compare.on_pick(move || pick_to_compare(&w, &t));
    let (w, t) = (weak.clone(), Rc::clone(tabs));
    ui.on_pick_pages(move |range, at| pick_pages(&w, &t, range, at));
    tabs.take_drops();
    let tabs = Rc::clone(tabs);
    ui.on_pick(move || pick(&weak, &tabs));
}

/// Keep the open files for the next time, or forget them.
pub(crate) fn remember(files: Option<(&[PathBuf], usize)>) {
    if let Some(file) = own_file("open-files") {
        if let Err(err) = keep(&file, files) {
            tracing::warn!(kind = ?err.kind(), "could not keep the list of open files");
        }
    }
}

/// The files that were open the last time and the position of the one that was showing.
pub(crate) fn last_time() -> Option<(Vec<PathBuf>, usize)> {
    read(&own_file("open-files")?)
}

fn keep(file: &Path, files: Option<(&[PathBuf], usize)>) -> std::io::Result<()> {
    let Some((paths, current)) = files else {
        return match std::fs::remove_file(file) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        };
    };
    let mut text = format!("{current}\n");
    // A name that cannot be written as one line of text is left out.
    for path in paths.iter().filter_map(|p| p.to_str()).take(MOST) {
        if !path.contains(['\n', '\r']) {
            text += path;
            text.push('\n');
        }
    }
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    write_atomic(file, text.as_bytes())
}

fn read(file: &Path) -> Option<(Vec<PathBuf>, usize)> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines();
    let current = lines.next()?.parse().unwrap_or(0);
    let paths: Vec<PathBuf> = lines
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .take(MOST)
        .collect();
    (!paths.is_empty()).then_some((paths, current))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chosen_name_ends_in_pdf_without_replacing_anything() {
        let folder = std::env::temp_dir().join(format!("wathaeq-names-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("عقد.pdf"), "").unwrap();
        let name = |name: &str| as_pdf(&folder.join(name), drives::PATIENT);
        assert_eq!(name("عقد.pdf").unwrap(), folder.join("عقد.pdf"));
        assert_eq!(name("b.PDF").unwrap(), folder.join("b.PDF"));
        assert_eq!(name("v1.2").unwrap(), folder.join("v1.2.pdf"));
        let taken = name("عقد").unwrap_err();
        assert!(matches!(&taken, Refused::Taken(name) if name == "عقد.pdf"));
        assert_eq!(
            taken.said(false),
            "There is already a file named \u{2068}عقد.pdf\u{2069}. Choose another name."
        );
        assert!(taken.said(true).starts_with("يوجد ملف باسم"));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// Nobody agreed to replace a file that may be there, so nothing is saved then.
    #[test]
    fn a_name_on_a_drive_that_is_gone_is_given_up_in_time() {
        let home = std::env::temp_dir().join(format!("wathaeq-far-{}", std::process::id()));
        let time = Duration::from_millis(300);
        let start = std::time::Instant::now();
        for how in [None, Some(ErrorKind::HostUnreachable)] {
            // Each its own drive, because the first is still being asked.
            let folder = home.join(format!("{how:?}"));
            std::fs::create_dir_all(&folder).unwrap();
            let gone = match how {
                None => drives::silence(&folder),
                Some(kind) => drives::fail(&folder, kind),
            };
            let refused = as_pdf(&folder.join("عقد"), time).unwrap_err();
            assert!(matches!(refused, Refused::Unknown(..)));
            assert_eq!(
                refused.said(false),
                "The drive does not answer. Choose another folder."
            );
            assert_eq!(refused.said(true), "القرص لا يستجيب. اختر مجلدًا آخر.");
            drop(gone);
        }
        // A name that ends in .pdf was asked about by the dialog itself.
        let gone = drives::silence(&home);
        assert!(as_pdf(&home.join("عقد.pdf"), time).is_ok());
        drop(gone);
        assert!(start.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn open_files_come_back_only_when_kept() {
        let folder = std::env::temp_dir().join(format!("wathaeq-files-{}", std::process::id()));
        let file = folder.join("Wathaeq").join("open-files");
        let paths = [folder.join("تقرير.pdf"), folder.join("b c.pdf")];
        assert!(read(&file).is_none());
        keep(&file, None).unwrap();
        keep(&file, Some((&paths, 1))).unwrap();
        assert_eq!(read(&file), Some((paths.to_vec(), 1)));
        keep(&file, None).unwrap();
        assert!(!file.exists() && read(&file).is_none());

        // A damaged list opens nothing strange.
        std::fs::write(&file, "x\nnot-absolute.pdf\n\n").unwrap();
        assert!(read(&file).is_none());
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
