// SPDX-License-Identifier: MPL-2.0
//! Writes extracted pages and the parts of a split file next to the file they came from.

use crate::{default_managed_install_dir, edited_copy, path_occupied, resolve_output_dir};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;
use wathaeq_slint::PartsWriter;

#[derive(Default)]
pub(crate) struct BesideSource {
    /// How each part looked when it was written.
    written: Mutex<HashMap<PathBuf, Mark>>,
}

/// Size and time of the last change. A file that has another mark now is no longer ours.
type Mark = (u64, SystemTime);

fn mark(path: &Path) -> Option<Mark> {
    let found = std::fs::symlink_metadata(path).ok()?;
    if !found.is_file() {
        return None;
    }
    Some((found.len(), found.modified().ok()?))
}

/// Make something under the first free name: `report-pages`, then `report-pages-2`.
fn first_free(
    source: &Path,
    what: &str,
    make: impl Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    let install_dir = default_managed_install_dir();
    let (folder, _) = resolve_output_dir(source, install_dir.as_deref(), None);
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    for n in 1..=10_000 {
        let path = folder.join(match (what.split_once('.'), n) {
            (_, 1) => format!("{stem}-{what}"),
            (Some((what, end)), n) => format!("{stem}-{what}-{n}.{end}"),
            (None, n) => format!("{stem}-{what}-{n}"),
        });
        if path_occupied(&path)? {
            continue;
        }
        match make(&path) {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(ErrorKind::AlreadyExists.into())
}

impl PartsWriter for BesideSource {
    fn extracted(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
        first_free(source, "pages.pdf", |path| {
            edited_copy::create_new(path, bytes)
        })
    }

    fn redacted(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
        first_free(source, "redacted.pdf", |path| {
            edited_copy::create_new(path, bytes)
        })
    }

    fn smaller(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
        first_free(source, "smaller.pdf", |path| {
            edited_copy::create_new(path, bytes)
        })
    }

    fn searchable(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
        first_free(source, "searchable.pdf", |path| {
            edited_copy::create_new(path, bytes)
        })
    }

    fn flattened(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
        first_free(source, "flattened.pdf", |path| {
            edited_copy::create_new(path, bytes)
        })
    }

    fn choose_clean_copy(
        &self,
        win: &wathaeq_slint::ViewerWindow,
        source: &Path,
        then: wathaeq_slint::Chosen,
    ) {
        let stem = source.file_stem().unwrap_or_default().to_string_lossy();
        let asking = crate::asking::for_place(win);
        let dialog = crate::attached::dialog(win, source, "Save a new PDF", "حفظ ملف PDF جديد")
            .add_filter("PDF", &["pdf"])
            .set_file_name(format!("{stem}-clean.pdf"))
            .save_file();
        let _ = slint::spawn_local(async move {
            let chosen = dialog.await;
            drop(asking);
            then(chosen.map(|f| f.path().to_path_buf()));
        });
    }

    fn write_clean_copy(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(app) = default_managed_install_dir() {
            wathaeq_slint::update::validate_output_path_outside_install_dir(path, &app, false)
                .map_err(|_| std::io::Error::from(ErrorKind::PermissionDenied))?;
        }
        wathaeq_core::write_atomic_create_new(path, bytes)
    }

    fn exported(&self, source: &Path, suffix: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
        if !matches!(
            suffix,
            "export.docx"
                | "export.xlsx"
                | "export.pptx"
                | "protected.pdf"
                | "archive.pdf"
                | "export.epub"
                | "export.cbz"
                | "export.md"
                | "export.txt"
                | "export.html"
        ) {
            return Err(ErrorKind::InvalidInput.into());
        }
        first_free(source, suffix, |path| edited_copy::create_new(path, bytes))
    }

    fn text(&self, source: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
        first_free(source, "text.txt", |path| {
            edited_copy::create_new(path, bytes)
        })
    }

    fn pictures(&self, source: &Path) -> std::io::Result<PathBuf> {
        first_free(source, "pictures", |path| std::fs::create_dir(path))
    }

    fn folder(&self, source: &Path) -> std::io::Result<PathBuf> {
        first_free(source, "parts", |path| std::fs::create_dir(path))
    }

    fn part(&self, folder: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        let path = folder.join(name);
        edited_copy::create_new(&path, bytes)?;
        if let Some(mark) = mark(&path) {
            let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
            written.insert(path, mark);
        }
        Ok(())
    }

    fn abandon(&self, folder: &Path, names: &[String]) {
        for name in names {
            let path = folder.join(name);
            let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
            let ours = written.remove(&path);
            drop(written);
            if ours.is_some() && ours == mark(&path) {
                let _ = std::fs::remove_file(path);
            }
        }
        // Stays when a changed part or something else is in it.
        let _ = std::fs::remove_dir(folder);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_that_exists_is_ever_replaced() {
        let dir = std::env::temp_dir().join(format!("wathaeq-parts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("عقد 2.pdf");
        let writer = BesideSource::default();
        let original = writer.text(&source, b"original").unwrap();
        assert_ne!(writer.text(&source, b"second").unwrap(), original);
        assert_eq!(std::fs::read(original).unwrap(), b"original");
        let pictures = writer.pictures(&source).unwrap();
        writer
            .part(&pictures, "page-0001-0001.png", b"first")
            .unwrap();
        assert!(writer
            .part(&pictures, "page-0001-0001.png", b"second")
            .is_err());
        assert_eq!(
            std::fs::read(pictures.join("page-0001-0001.png")).unwrap(),
            b"first"
        );
        assert_ne!(writer.pictures(&source).unwrap(), pictures);
        for (n, name) in ["عقد 2-pages.pdf", "عقد 2-pages-2.pdf", "عقد 2-pages-3.pdf"]
            .iter()
            .enumerate()
        {
            let bytes = [n as u8];
            assert_eq!(writer.extracted(&source, &bytes).unwrap(), dir.join(name));
            assert_eq!(std::fs::read(dir.join(name)).unwrap(), bytes);
        }
        for (n, name) in ["عقد 2-redacted.pdf", "عقد 2-redacted-2.pdf"]
            .iter()
            .enumerate()
        {
            let bytes = [n as u8];
            assert_eq!(writer.redacted(&source, &bytes).unwrap(), dir.join(name));
            assert_eq!(std::fs::read(dir.join(name)).unwrap(), bytes);
        }
        for (n, name) in ["عقد 2-smaller.pdf", "عقد 2-smaller-2.pdf"]
            .iter()
            .enumerate()
        {
            let bytes = [n as u8];
            assert_eq!(writer.smaller(&source, &bytes).unwrap(), dir.join(name));
            assert_eq!(std::fs::read(dir.join(name)).unwrap(), bytes);
        }

        for (n, name) in ["عقد 2-flattened.pdf", "عقد 2-flattened-2.pdf"]
            .iter()
            .enumerate()
        {
            let bytes = [n as u8];
            assert_eq!(writer.flattened(&source, &bytes).unwrap(), dir.join(name));
            assert_eq!(std::fs::read(dir.join(name)).unwrap(), bytes);
        }

        std::fs::write(&source, b"original").unwrap();
        assert!(writer.write_clean_copy(&source, b"sanitized").is_err());
        assert_eq!(std::fs::read(&source).unwrap(), b"original");
        let clean = dir.join("نسخة.pdf");
        writer.write_clean_copy(&clean, b"sanitized").unwrap();
        assert!(writer.write_clean_copy(&clean, b"later").is_err());
        assert_eq!(std::fs::read(clean).unwrap(), b"sanitized");

        let first = writer.folder(&source).unwrap();
        assert_eq!(first, dir.join("عقد 2-parts"));
        writer.part(&first, "01.pdf", b"one").unwrap();
        assert!(writer.part(&first, "01.pdf", b"two").is_err());
        assert_eq!(std::fs::read(first.join("01.pdf")).unwrap(), b"one");
        let second = writer.folder(&source).unwrap();
        assert_eq!(second, dir.join("عقد 2-parts-2"));

        // Only what was written goes away again.
        writer.part(&second, "01.pdf", b"one").unwrap();
        std::fs::write(second.join("mine.txt"), b"mine").unwrap();
        writer.abandon(&second, &["01.pdf".into()]);
        assert!(second.join("mine.txt").exists() && !second.join("01.pdf").exists());
        writer.abandon(&first, &["01.pdf".into()]);
        assert!(!first.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_part_that_was_changed_stays() {
        let dir = std::env::temp_dir().join(format!("wathaeq-changed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let writer = BesideSource::default();
        let folder = writer.folder(&dir.join("book.pdf")).unwrap();
        let names = ["01.pdf", "02.pdf", "03.pdf"].map(String::from);
        for name in &names {
            writer.part(&folder, name, b"part").unwrap();
        }
        std::fs::write(folder.join("01.pdf"), b"part with a note").unwrap();
        // As long as before, but changed later.
        let later = SystemTime::now() + std::time::Duration::from_secs(60);
        let same = std::fs::File::options()
            .write(true)
            .open(folder.join("02.pdf"))
            .unwrap();
        same.set_modified(later).unwrap();
        drop(same);
        writer.abandon(&folder, &names);
        assert_eq!(
            std::fs::read(folder.join("01.pdf")).unwrap(),
            b"part with a note"
        );
        assert!(folder.join("02.pdf").exists() && !folder.join("03.pdf").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
