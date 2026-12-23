// SPDX-License-Identifier: MPL-2.0
//! What tabs need from this computer: a dialog to choose files, and the list of files to open
//! again the next time, kept only when the person asks for that.

use crate::signing::own_file;
use slint::{ComponentHandle, Weak};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use wathaeq_core::write_atomic;
use wathaeq_slint::{TabSet, Tabs, ViewerWindow};

/// More than this would not fit a row of tabs anyway.
const MOST: usize = 50;

fn pick(weak: &Weak<ViewerWindow>, tabs: &Rc<TabSet>) {
    let Some(win) = weak.upgrade() else { return };
    let title = if win.get_rtl() {
        "اختيار ملفات PDF"
    } else {
        "Choose PDF files"
    };
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(&win.window().window_handle())
        .set_title(title)
        .add_filter("PDF", &["pdf"])
        .pick_files();
    let tabs = Rc::clone(tabs);
    let _ = slint::spawn_local(async move {
        for file in dialog.await.unwrap_or_default() {
            tabs.open(file.path().to_path_buf());
        }
    });
}

/// Let `win` ask for files, and say whether the last ones come back.
pub(crate) fn wire(win: &ViewerWindow, tabs: &Rc<TabSet>) {
    tabs.set_reopen(own_file("open-files").is_some_and(|f| f.exists()));
    let weak = win.as_weak();
    let tabs = Rc::clone(tabs);
    win.global::<Tabs>().on_pick(move || pick(&weak, &tabs));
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
