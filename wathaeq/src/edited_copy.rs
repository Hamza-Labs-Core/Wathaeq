// SPDX-License-Identifier: MPL-2.0
//! The `<name>-edited.pdf` a window saves to. The first save always makes a new file, so an
//! edited copy from an earlier day stays as it was. Later saves update the file this window
//! made, unless something else changed it since.

use super::{
    publish_safe_edited_pdf_in_dir, same_file_target, validate_output_path_outside_install_dir,
};
use std::cell::RefCell;
use std::fs::OpenOptions;
use std::hash::{DefaultHasher, Hasher};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use wathaeq_core::{write_atomic, write_atomic_create_new};

struct Saved {
    path: PathBuf,
    redirected: bool,
    len: u64,
    hash: u64,
}

impl Saved {
    fn new(path: PathBuf, redirected: bool, bytes: &[u8]) -> Self {
        Self {
            path,
            redirected,
            len: bytes.len() as u64,
            hash: hash(bytes),
        }
    }

    /// The file still holds exactly what this window wrote.
    fn untouched(&self) -> bool {
        std::fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| meta.is_file() && meta.len() == self.len)
            && std::fs::read(&self.path).is_ok_and(|bytes| hash(&bytes) == self.hash)
    }
}

fn hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

/// Where the edited copy of one opened file goes, for as long as its window is open.
pub(crate) struct EditedCopy {
    original: PathBuf,
    /// What new files are named after and put beside: the original, or the file chosen since.
    base: Arc<Mutex<PathBuf>>,
    last: RefCell<Option<Saved>>,
}

pub(crate) fn lock(base: &Mutex<PathBuf>) -> MutexGuard<'_, PathBuf> {
    base.lock().unwrap_or_else(PoisonError::into_inner)
}

impl EditedCopy {
    #[cfg(test)]
    pub(crate) fn new(original: PathBuf) -> Self {
        Self::beside(Arc::new(Mutex::new(original.clone())), original)
    }

    /// The same, for a `base` that the exported pictures follow too.
    pub(crate) fn beside(base: Arc<Mutex<PathBuf>>, original: PathBuf) -> Self {
        Self {
            original,
            base,
            last: RefCell::new(None),
        }
    }

    /// Save `bytes` as the file the person chose, which later saves then update. The original and
    /// the files this window uses stay as they are, whatever was chosen.
    pub(crate) fn save_as(
        &self,
        target: &Path,
        inputs: &[PathBuf],
        install_dir: Option<&Path>,
        rtl: bool,
        bytes: &[u8],
    ) -> Result<(), String> {
        if same_file_target(&self.original, target) {
            return Err(if rtl {
                "هذا هو الملف الذي فتحته، ويبقى كما هو. اختر اسمًا آخر."
            } else {
                "This is the file you opened, and it stays as it is. Choose another name."
            }
            .into());
        }
        if inputs.iter().any(|input| same_file_target(input, target)) {
            return Err(if rtl {
                "هذا الملف مستخدم في هذه النافذة. اختر اسمًا آخر."
            } else {
                "This file is in use in this window. Choose another name."
            }
            .into());
        }
        if let Some(managed) = install_dir {
            validate_output_path_outside_install_dir(target, managed, rtl)?;
        }
        write_atomic(target, bytes).map_err(|e| format!("Save failed ({:?})", e.kind()))?;
        *self.last.borrow_mut() = Some(Saved::new(target.to_path_buf(), false, bytes));
        *lock(&self.base) = target.to_path_buf();
        Ok(())
    }

    /// Save `bytes` and return the file written, and whether it had to go to another folder.
    pub(crate) fn save(
        &self,
        extra_inputs: &[PathBuf],
        install_dir: Option<&Path>,
        fallback_override: Option<&Path>,
        rtl: bool,
        bytes: &[u8],
    ) -> Result<(PathBuf, bool), String> {
        let mut last = self.last.borrow_mut();
        let own = last.as_ref().filter(|saved| {
            !extra_inputs
                .iter()
                .any(|input| same_file_target(input, &saved.path))
                && saved.untouched()
        });
        if let Some(own) = own {
            // A reader that locks the file must not cost the person this save: a failed update
            // leaves the file alone and goes on to a new one.
            if write_atomic(&own.path, bytes).is_ok() {
                let (path, redirected) = (own.path.clone(), own.redirected);
                *last = Some(Saved::new(path.clone(), redirected, bytes));
                return Ok((path, redirected));
            }
        }
        let base = lock(&self.base).clone();
        let (path, redirected) = publish_safe_edited_pdf_in_dir(
            &base,
            extra_inputs,
            install_dir,
            fallback_override,
            rtl,
            bytes,
        )?;
        *last = Some(Saved::new(path.clone(), redirected, bytes));
        Ok((path, redirected))
    }
}

/// Write a file that must not exist yet. Some disks (exFAT sticks, some network folders) cannot
/// do that in one step, so there the name is taken with an empty file first.
pub(crate) fn create_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    match write_atomic_create_new(path, bytes) {
        Err(err) if err.kind() != ErrorKind::AlreadyExists => take_name_then_write(path, bytes),
        done => done,
    }
}

fn take_name_then_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    drop(OpenOptions::new().write(true).create_new(true).open(path)?);
    write_atomic(path, bytes).inspect_err(|_| {
        // Only the empty file from above is ours to remove.
        if std::fs::metadata(path).is_ok_and(|meta| meta.len() == 0) {
            let _ = std::fs::remove_file(path);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("wathaeq-edited-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn save(copy: &EditedCopy, inputs: &[PathBuf], bytes: &[u8]) -> PathBuf {
        copy.save(inputs, None, None, false, bytes).unwrap().0
    }

    #[test]
    fn the_first_save_keeps_an_earlier_edited_copy() {
        let dir = folder("earlier");
        let earlier = dir.join("عقد-edited.pdf");
        std::fs::write(&earlier, b"edited last week").unwrap();
        let copy = EditedCopy::new(dir.join("عقد.pdf"));
        assert_eq!(save(&copy, &[], b"one"), dir.join("عقد-edited-2.pdf"));
        assert_eq!(std::fs::read(&earlier).unwrap(), b"edited last week");

        // A second window on the same file makes its own copy too.
        let other = EditedCopy::new(dir.join("عقد.pdf"));
        assert_eq!(save(&other, &[], b"two"), dir.join("عقد-edited-3.pdf"));
        assert_eq!(std::fs::read(dir.join("عقد-edited-2.pdf")).unwrap(), b"one");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn later_saves_update_the_file_this_window_made() {
        let dir = folder("later");
        let copy = EditedCopy::new(dir.join("a.pdf"));
        let made = dir.join("a-edited.pdf");
        assert_eq!(save(&copy, &[], b"one"), made);
        assert_eq!(save(&copy, &[], b"two!"), made);
        assert_eq!(save(&copy, &[], b"three"), made);
        assert_eq!(std::fs::read(&made).unwrap(), b"three");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_copy_changed_elsewhere_is_left_alone() {
        let dir = folder("changed");
        let copy = EditedCopy::new(dir.join("a.pdf"));
        let made = save(&copy, &[], b"one");
        // Same length, so only the content tells.
        std::fs::write(&made, b"ONE").unwrap();
        let next = save(&copy, &[], b"two");
        assert_eq!(next, dir.join("a-edited-2.pdf"));
        assert_eq!(std::fs::read(&made).unwrap(), b"ONE");
        // The new file is now the one that later saves update.
        assert_eq!(save(&copy, &[], b"three"), next);
        // Removed in between: the name is free again.
        std::fs::remove_file(&next).unwrap();
        std::fs::remove_file(&made).unwrap();
        assert_eq!(save(&copy, &[], b"four"), made);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_copy_that_pages_were_taken_from_is_not_replaced() {
        let dir = folder("inserted");
        let copy = EditedCopy::new(dir.join("a.pdf"));
        let made = save(&copy, &[], b"one");
        let next = save(&copy, std::slice::from_ref(&made), b"two");
        assert_eq!(next, dir.join("a-edited-2.pdf"));
        assert_eq!(std::fs::read(&made).unwrap(), b"one");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_chosen_file_is_replaced_and_updated_by_later_saves() {
        let dir = folder("chosen");
        std::fs::create_dir(dir.join("other")).unwrap();
        let chosen = dir.join("other").join("نسخة.pdf");
        std::fs::write(&chosen, b"replace me").unwrap();
        let base = Arc::new(Mutex::new(dir.join("a.pdf")));
        let copy = EditedCopy::beside(Arc::clone(&base), dir.join("a.pdf"));
        let beside = save(&copy, &[], b"zero");
        copy.save_as(&chosen, &[], None, false, b"one").unwrap();
        assert_eq!(*lock(&base), chosen);
        assert_eq!(save(&copy, &[], b"two"), chosen);
        assert_eq!(std::fs::read(&chosen).unwrap(), b"two");
        assert_eq!(std::fs::read(&beside).unwrap(), b"zero");
        // Changed elsewhere since: the next save goes beside it, not over it.
        std::fs::write(&chosen, b"TWO").unwrap();
        let next = save(&copy, &[], b"three");
        assert_eq!(next, chosen.with_file_name("نسخة-edited.pdf"));
        assert_eq!(std::fs::read(&chosen).unwrap(), b"TWO");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_choice_never_replaces_the_original_or_a_file_in_use() {
        let dir = folder("refused");
        let (original, used, program) = (dir.join("a.pdf"), dir.join("b.pdf"), dir.join("app"));
        for file in [&original, &used] {
            std::fs::write(file, b"keep").unwrap();
        }
        std::fs::create_dir(&program).unwrap();
        let copy = EditedCopy::new(original.clone());
        let try_save = |target: &Path| {
            let used = [used.clone()];
            copy.save_as(target, &used, Some(&program), false, b"new")
        };
        assert!(try_save(&original).unwrap_err().contains("you opened"));
        assert!(try_save(&used).unwrap_err().contains("in use"));
        assert!(try_save(&program.join("c.pdf")).is_err());
        // A folder of that name, and one that is not there.
        assert!(try_save(&program).is_err() && try_save(&dir.join("no/c.pdf")).is_err());
        // Also after another file was chosen, and the next plain save still goes there.
        let chosen = dir.join("c.pdf");
        try_save(&chosen).unwrap();
        assert!(try_save(&original).is_err());
        assert_eq!(save(&copy, &[], b"later"), chosen);
        for file in [&original, &used] {
            assert_eq!(std::fs::read(file).unwrap(), b"keep");
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 4);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_disk_without_links_still_gets_a_new_file_only() {
        let dir = folder("no-links");
        let path = dir.join("a-edited.pdf");
        take_name_then_write(&path, b"one").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        let err = take_name_then_write(&path, b"two").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_missing_folder_is_an_error_and_leaves_nothing() {
        let dir = folder("missing");
        let copy = EditedCopy::new(dir.join("gone").join("a.pdf"));
        assert!(copy.save(&[], None, None, false, b"one").is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
