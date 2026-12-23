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
    let file = data_folder().map(|folder| moved(old_folder(), &folder));
    let chosen = file
        .as_deref()
        .and_then(|file| std::fs::read_to_string(file).ok())
        .and_then(|saved| saved.trim().parse::<i32>().ok())
        .filter(|id| id.checked_abs().and_then(maktab_kit::paper::theme).is_some());
    view.set_choice(chosen.unwrap_or(DEFAULT_DARK_PAGE));
    view.on_remember(move |id| {
        let Some(file) = &file else { return };
        if let Some(folder) = file.parent() {
            let _ = std::fs::create_dir_all(folder);
        }
        if let Err(error) = std::fs::write(file, id.to_string()) {
            tracing::warn!(kind = ?error.kind(), "could not remember the page");
        }
    });
}

/// The file of the choice. One in the old folder moves to the new one, where a newer choice
/// counts. If it cannot move, it stays in use.
fn moved(old: Option<PathBuf>, folder: &Path) -> PathBuf {
    let file = folder.join(FILE);
    let Some(old) = old.filter(|old| old.join(FILE).is_file()) else {
        return file;
    };
    if !file.exists() {
        let copied = std::fs::create_dir_all(folder)
            .and_then(|()| std::fs::copy(old.join(FILE), &file).map(|_| ()));
        if let Err(error) = copied {
            tracing::warn!(kind = ?error.kind(), "could not move the page");
            return old.join(FILE);
        }
    }
    let _ = std::fs::remove_file(old.join(FILE));
    // Only when nothing else is in it.
    let _ = std::fs::remove_dir(old);
    file
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_choice_moves_once_and_is_never_lost() {
        let root = std::env::temp_dir().join(format!("wathaeq-page-move-{}", std::process::id()));
        let (old, new) = (root.join("old"), root.join("new"));
        let read = |file: PathBuf| std::fs::read_to_string(file).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join(FILE), "-2").unwrap();
        std::fs::write(old.join("other"), "kept").unwrap();

        assert_eq!(moved(Some(old.clone()), &new), new.join(FILE));
        assert_eq!(read(new.join(FILE)), "-2");
        assert!(!old.join(FILE).exists());
        assert_eq!(read(old.join("other")), "kept");

        // A choice made since then counts, and the empty old folder goes.
        std::fs::remove_file(old.join("other")).unwrap();
        std::fs::write(old.join(FILE), "3").unwrap();
        moved(Some(old.clone()), &new);
        assert_eq!(read(new.join(FILE)), "-2");
        assert!(!old.exists());

        // A file is in the way of the new folder: the old choice stays in use.
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join(FILE), "3").unwrap();
        let blocked = root.join("blocked");
        std::fs::write(&blocked, "").unwrap();
        assert_eq!(moved(Some(old.clone()), &blocked), old.join(FILE));
        assert_eq!(read(old.join(FILE)), "3");
        std::fs::remove_dir_all(root).unwrap();
    }
}
