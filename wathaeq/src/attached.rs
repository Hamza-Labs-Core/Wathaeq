// SPDX-License-Identifier: MPL-2.0
//! Writes the files that were inside a PDF, where the person chose. Each gets the mark of a file
//! that came from elsewhere, so the system asks before it opens one.

use crate::{default_managed_install_dir, edited_copy, path_occupied};
use rfd::AsyncFileDialog;
use slint::ComponentHandle;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use wathaeq_core::write_atomic;
use wathaeq_slint::drives::{self, InUse};
use wathaeq_slint::update::{safe_default_output_dir, validate_output_path_outside_install_dir};
use wathaeq_slint::{AttachedStore, Chosen, NotStored, ViewerWindow};

pub(crate) struct ChosenPlace;

fn dialog(win: &ViewerWindow, source: &Path, en: &str, ar: &str) -> AsyncFileDialog {
    let dialog = AsyncFileDialog::new()
        .set_parent(&win.window().window_handle())
        .set_title(if win.get_rtl() { ar } else { en });
    // When the drive of the file is gone, the system offers a folder it knows.
    if !drives::answers(source, drives::SOON) {
        return dialog;
    }
    let folder = safe_default_output_dir(source, default_managed_install_dir().as_deref());
    dialog.set_directory(std::path::absolute(&folder).unwrap_or(folder))
}

fn outside_app(path: &Path) -> Result<(), NotStored> {
    match default_managed_install_dir() {
        Some(app) => validate_output_path_outside_install_dir(path, &app, false)
            .map_err(|_| NotStored::AppFolder),
        None => Ok(()),
    }
}

impl AttachedStore for ChosenPlace {
    fn ask_file(&self, win: &ViewerWindow, source: &Path, name: &str, then: Chosen) {
        let dialog = dialog(win, source, "Save the attached file", "حفظ الملف المرفق")
            .set_file_name(name)
            .save_file();
        let _ = slint::spawn_local(async move {
            then(dialog.await.map(|file| file.path().to_path_buf()));
        });
    }

    fn ask_folder(&self, win: &ViewerWindow, source: &Path, then: Chosen) {
        let dialog = dialog(
            win,
            source,
            "Choose a folder for the attached files",
            "اختيار مجلد للملفات المرفقة",
        )
        .pick_folder();
        let _ = slint::spawn_local(async move {
            then(dialog.await.map(|folder| folder.path().to_path_buf()));
        });
    }

    fn store(
        &self,
        file: &Path,
        new: bool,
        in_use: &[PathBuf],
        bytes: &[u8],
    ) -> Result<bool, NotStored> {
        if InUse::of(in_use).has(file) {
            return Err(NotStored::InUse);
        }
        outside_app(file)?;
        if new {
            edited_copy::create_new(file, bytes)?;
        } else {
            write_atomic(file, bytes)?;
        }
        Ok(mark(file))
    }

    fn store_in(&self, folder: &Path, name: &str, bytes: &[u8]) -> Result<bool, NotStored> {
        outside_app(folder)?;
        for n in 1..=10_000 {
            let path = folder.join(numbered(name, n));
            if path_occupied(&path)? {
                continue;
            }
            match edited_copy::create_new(&path, bytes) {
                Ok(()) => return Ok(mark(&path)),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.into()),
            }
        }
        Err(NotStored::Io(ErrorKind::AlreadyExists))
    }
}

/// `data.csv`, then `data-2.csv`.
fn numbered(name: &str, n: usize) -> String {
    match name.rsplit_once('.') {
        _ if n == 1 => name.into(),
        Some((stem, end)) => format!("{stem}-{n}.{end}"),
        None => format!("{name}-{n}"),
    }
}

/// Note that the file came from elsewhere, and tell whether that worked. Some drives, such as
/// USB sticks, cannot keep it.
#[cfg(windows)]
fn mark(file: &Path) -> bool {
    let mut stream = file.as_os_str().to_os_string();
    stream.push(":Zone.Identifier");
    let text = "[ZoneTransfer]\r\nZoneId=3\r\n";
    // Without streams the name is refused, or the text is gone again.
    std::fs::write(&stream, text).is_ok()
        && std::fs::read(&stream).is_ok_and(|kept| kept == text.as_bytes())
}

#[cfg(target_os = "macos")]
fn mark(file: &Path) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    // Not opened yet, when it was saved, and by which app.
    let value = format!("0081;{now:08x};Wathaeq;");
    xattr::set(file, "com.apple.quarantine", value.as_bytes()).is_ok()
}

/// Other systems have no such mark. A new file cannot be run there until someone allows it.
#[cfg(not(any(windows, target_os = "macos")))]
fn mark(_: &Path) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);
    impl Folder {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("wathaeq-attached-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The mark as the system reads it.
    #[cfg(windows)]
    fn is_marked(file: &Path) -> bool {
        let mut stream = file.as_os_str().to_os_string();
        stream.push(":Zone.Identifier");
        std::fs::read_to_string(stream).is_ok_and(|text| text.contains("ZoneId=3"))
    }
    #[cfg(target_os = "macos")]
    fn is_marked(file: &Path) -> bool {
        let read = std::process::Command::new("/usr/bin/xattr")
            .args(["-p", "com.apple.quarantine"])
            .arg(file)
            .output()
            .unwrap();
        String::from_utf8_lossy(&read.stdout).contains(";Wathaeq;")
    }
    /// No program: nobody may run it.
    #[cfg(not(any(windows, target_os = "macos")))]
    fn is_marked(file: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(file).unwrap().permissions().mode() & 0o111 == 0
    }

    #[test]
    fn a_saved_file_is_marked_and_replaces_only_what_was_agreed_to() {
        let folder = Folder::new("one");
        let file = folder.0.join("مرفق.exe");
        assert!(ChosenPlace.store(&file, true, &[], b"one").unwrap());
        assert!(is_marked(&file));
        assert_eq!(std::fs::read(&file).unwrap(), b"one");

        // It came after the choice, so nobody was asked.
        let again = ChosenPlace.store(&file, true, &[], b"two");
        assert!(matches!(
            again,
            Err(NotStored::Io(ErrorKind::AlreadyExists))
        ));
        assert_eq!(std::fs::read(&file).unwrap(), b"one");
        ChosenPlace.store(&file, false, &[], b"two").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
        assert!(is_marked(&file));

        let open = [folder.0.join(".").join("مرفق.exe")];
        let taken = ChosenPlace.store(&file, false, &open, b"three");
        assert!(matches!(taken, Err(NotStored::InUse)));
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
    }

    #[test]
    fn files_of_one_name_are_all_kept() {
        let folder = Folder::new("many");
        std::fs::write(folder.0.join("data.csv"), "mine").unwrap();
        for text in ["one", "two"] {
            assert!(ChosenPlace
                .store_in(&folder.0, "data.csv", text.as_bytes())
                .unwrap());
        }
        ChosenPlace.store_in(&folder.0, "README", b"three").unwrap();
        ChosenPlace.store_in(&folder.0, "README", b"four").unwrap();
        for (name, text) in [
            ("data.csv", "mine"),
            ("data-2.csv", "one"),
            ("data-3.csv", "two"),
            ("README", "three"),
            ("README-2", "four"),
        ] {
            let file = folder.0.join(name);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text, "{name}");
            assert_eq!(
                is_marked(&file),
                name != "data.csv" || cfg!(target_os = "linux")
            );
        }
        // Nothing else was left behind.
        assert_eq!(std::fs::read_dir(&folder.0).unwrap().count(), 5);
    }
}
