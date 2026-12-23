// SPDX-License-Identifier: MPL-2.0
//! The page the reader chose for the dark theme, kept with the rest of what Wathaeq keeps.
use crate::{PageView, ViewerWindow};
use slint::ComponentHandle;
use std::path::{Path, PathBuf};

/// The page shown in the dark theme until the reader chooses one: Graphite.
const DEFAULT_DARK_PAGE: i32 = 1;

/// The Kit's format: the number of a dark page, negative for a white one.
const FILE: &str = "page-view";

fn var(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Where Wathaeq keeps what belongs to the reader. "Delete my data" in the Windows uninstaller
/// deletes it all, so keep nothing outside it, and no document in it.
pub fn data_folder() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        var("LOCALAPPDATA")?
    } else if cfg!(target_os = "macos") {
        var("HOME")?.join("Library").join("Application Support")
    } else {
        var("XDG_DATA_HOME").or_else(|| Some(var("HOME")?.join(".local").join("share")))?
    };
    Some(base.join("Wathaeq"))
}

/// Where the Kit kept the page, before Wathaeq kept it in its own folder.
fn old_folder() -> Option<PathBuf> {
    let root = if cfg!(windows) {
        var("APPDATA")
    } else {
        var("XDG_CONFIG_HOME").or_else(|| Some(var("HOME")?.join(".config")))
    }?;
    Some(root.join("Maktab").join("Wathaeq"))
}

/// Open with the page the reader chose last, and remember the next choice.
pub(crate) fn remember(win: &ViewerWindow) {
    let view = win.global::<PageView>();
    let file = data_folder().map(|folder| folder.join(FILE));
    let chosen = file
        .as_deref()
        .and_then(|file| kept(old_folder().as_deref(), file))
        .and_then(|saved| saved.trim().parse::<i32>().ok())
        .filter(|id| id.checked_abs().and_then(maktab_kit::paper::theme).is_some());
    view.set_choice(chosen.unwrap_or(DEFAULT_DARK_PAGE));
    view.on_remember(move |id| {
        let Some(file) = &file else { return };
        if let Err(error) = put(file, &id.to_string(), true) {
            tracing::warn!(kind = ?error.kind(), "could not remember the page");
        }
    });
}

/// The choice kept last. One in the old folder moves to the new one, which always wins. No
/// window writes to the old folder again, also when several start together. If the move fails,
/// the old one stays for the next start.
fn kept(old: Option<&Path>, file: &Path) -> Option<String> {
    let read = |file: &Path| std::fs::read_to_string(file).ok();
    let before = old.map(|old| old.join(FILE));
    let Some(before) = before.filter(|before| before.is_file()) else {
        return read(file);
    };
    // Without a text, another window has just moved it.
    let text = if file.exists() { None } else { read(&before) };
    if let Some(text) = &text {
        // Another window may be first. Its file stays, as a newer choice may be in it.
        if let Err(error) = put(file, text, false) {
            if !file.exists() {
                tracing::warn!(kind = ?error.kind(), "could not move the page");
            }
        }
    }
    let now = read(file);
    if now.is_some() {
        let _ = std::fs::remove_file(&before);
        // Only when nothing else is in it.
        let _ = old.map(std::fs::remove_dir);
    }
    now.or(text)
}

/// Writes the whole file or nothing, so a full disk loses no choice.
fn put(file: &Path, text: &str, replace: bool) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    if replace {
        wathaeq_core::write_atomic(file, text.as_bytes())
    } else {
        wathaeq_core::write_atomic_create_new(file, text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_in_the_old_folder_is_not_lost() {
        let dir = std::env::temp_dir().join(format!("wathaeq-page-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (old, file) = (dir.join("old"), dir.join("new").join(FILE));
        let before = |text: &str| {
            std::fs::create_dir_all(&old).unwrap();
            std::fs::write(old.join(FILE), text).unwrap();
        };
        let read = |file: &Path| std::fs::read_to_string(file).unwrap();
        // Nothing was chosen: nothing is made.
        assert_eq!(kept(Some(&old), &file), None);
        assert_eq!(kept(None, &file), None);
        assert!(!dir.exists());
        // The choice moves, and the empty folder goes.
        before("-1");
        assert_eq!(kept(Some(&old), &file).as_deref(), Some("-1"));
        assert_eq!(read(&file), "-1");
        assert!(!old.exists());
        // The new folder wins, and other files stay.
        before("1");
        std::fs::write(old.join("other"), "kept").unwrap();
        assert_eq!(kept(Some(&old), &file).as_deref(), Some("-1"));
        assert!(!old.join(FILE).exists());
        assert_eq!(read(&old.join("other")), "kept");
        // A file is where the new folder should be: the old choice counts and stays.
        before("-1");
        let blocked = file.join(FILE);
        assert_eq!(kept(Some(&old), &blocked).as_deref(), Some("-1"));
        assert_eq!(read(&old.join(FILE)), "-1");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn windows_that_start_together_all_get_the_old_choice() {
        let dir = std::env::temp_dir().join(format!("wathaeq-page-many-{}", std::process::id()));
        for round in 0..20 {
            let (old, new) = (dir.join("old"), dir.join(round.to_string()));
            let file = new.join(FILE);
            std::fs::create_dir_all(&old).unwrap();
            std::fs::write(old.join(FILE), "-1").unwrap();
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|scope| {
                for _ in 0..8 {
                    scope.spawn(|| {
                        start.wait();
                        assert_eq!(kept(Some(&old), &file).as_deref(), Some("-1"));
                    });
                }
            });
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "-1");
            assert!(!old.join(FILE).exists());
            assert_eq!(std::fs::read_dir(&new).unwrap().count(), 1, "nothing is left over");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
