// SPDX-License-Identifier: MPL-2.0
//! A plain save can reuse a copy only while it still matches our last write.

use super::{publish_safe_edited_pdf_in_dir, validate_output_path_outside_install_dir};
use std::cell::RefCell;
use std::fs::OpenOptions;
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use wathaeq_core::signature::sha256;
use wathaeq_core::{write_atomic, write_atomic_create_new_with, write_by_taking_name};
use wathaeq_slint::drives::{self, InUse};
use wathaeq_slint::SaveTarget;

struct Saved {
    path: PathBuf,
    redirected: bool,
    len: u64,
    hash: [u8; 32],
}

impl Saved {
    fn new(path: PathBuf, redirected: bool, bytes: &[u8]) -> Self {
        Self {
            path,
            redirected,
            len: bytes.len() as u64,
            hash: sha256(bytes),
        }
    }

    /// The file still holds exactly what this window wrote.
    fn untouched(&self) -> bool {
        std::fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| meta.is_file() && meta.len() == self.len)
            && std::fs::read(&self.path).is_ok_and(|bytes| sha256(&bytes) == self.hash)
    }
}

// A missing or damaged receipt always falls back to creating a new copy.
// No paths or document contents are written to the app data folder.
fn receipt(path: &Path) -> Option<PathBuf> {
    #[cfg(not(test))]
    let folder = wathaeq_slint::data_folder()?.join("edited-copies");
    #[cfg(test)]
    let folder = path.parent()?.join(".test-receipts");
    let absolute = std::path::absolute(path).ok()?;
    let digest = sha256(absolute.as_os_str().as_encoded_bytes());
    let name: String = digest
        .into_iter()
        .flat_map(|byte| {
            const HEX: &[u8] = b"0123456789abcdef";
            [
                HEX[usize::from(byte >> 4)] as char,
                HEX[usize::from(byte & 15)] as char,
            ]
        })
        .collect();
    Some(folder.join(name))
}

impl Saved {
    fn reopen(path: &Path) -> Option<Self> {
        let file = receipt(path)?;
        if std::fs::symlink_metadata(&file).ok()?.len() != 40 {
            return None;
        }
        let data: [u8; 40] = std::fs::read(file).ok()?.try_into().ok()?;
        Some(Self {
            path: path.to_owned(),
            redirected: false,
            len: u64::from_le_bytes(data[..8].try_into().ok()?),
            hash: data[8..].try_into().ok()?,
        })
    }

    fn remember(self) -> Self {
        if let Some(file) = receipt(&self.path) {
            let mut data = self.len.to_le_bytes().to_vec();
            data.extend(self.hash);
            if let Some(folder) = file.parent() {
                if std::fs::create_dir_all(folder).is_ok() {
                    let _ = write_atomic(&file, &data);
                }
            }
        }
        self
    }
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
        let last = RefCell::new(Saved::reopen(&original));
        Self {
            original,
            base,
            last,
        }
    }

    /// Save `bytes` as the file the person chose, which later saves then update. The original and
    /// the files this window uses stay as they are, whatever was chosen.
    pub(crate) fn save_as(
        &self,
        target: &SaveTarget,
        inputs: &[PathBuf],
        install_dir: Option<&Path>,
        rtl: bool,
        bytes: &[u8],
    ) -> Result<(), String> {
        let SaveTarget { path: target, new } = target;
        check_drive(target, Chosen::ByHand, rtl)?;
        // Resolve before all identity and installation checks, and remember the
        // destination for subsequent atomic saves. Preserve create-new semantics.
        let resolved;
        let target = if !*new
            && match target.symlink_metadata() {
                Ok(meta) => meta.is_symlink(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(failure(target, &e, Chosen::ByHand, rtl)),
            } {
            resolved = target
                .canonicalize()
                .ok()
                .filter(|p| p.is_file())
                .ok_or_else(|| {
                    tracing::warn!("Save As link target unavailable");
                    if rtl {
                        "تعذر الوصول إلى الملف الذي يشير إليه الرابط. اختر ملفًا آخر."
                    } else {
                        "The link target is missing or unavailable. Choose another file."
                    }
                    .to_owned()
                })?;
            tracing::debug!("resolved Save As link");
            &resolved
        } else {
            target
        };
        if InUse::of([&self.original]).has(target) {
            return Err(if rtl {
                "هذا هو الملف الذي فتحته، ويبقى كما هو. اختر اسمًا آخر."
            } else {
                "This is the file you opened, and it stays as it is. Choose another name."
            }
            .into());
        }
        if InUse::of(inputs).has(target) {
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
        // Nobody agreed to replace a file that came after the choice.
        let write = if *new { create_new } else { write_atomic };
        write(target, bytes).map_err(|e| failure(target, &e, Chosen::ByHand, rtl))?;
        *self.last.borrow_mut() = Some(Saved::new(target.clone(), false, bytes).remember());
        *lock(&self.base) = target.clone();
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
        if let Some(saved) = last.as_ref() {
            check_drive(&saved.path, Chosen::ByItself, rtl)?;
        }
        let own = last.as_ref().filter(|saved| {
            !InUse::of(extra_inputs).has(&saved.path)
                && install_dir.is_none_or(|dir| {
                    validate_output_path_outside_install_dir(&saved.path, dir, rtl).is_ok()
                })
                && saved.untouched()
        });
        if let Some(own) = own {
            // A reader that locks the file must not cost the person this save: a failed update
            // leaves the file alone and goes on to a new one.
            if write_atomic(&own.path, bytes).is_ok() {
                let (path, redirected) = (own.path.clone(), own.redirected);
                *last = Some(Saved::new(path.clone(), redirected, bytes).remember());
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
        *last = Some(Saved::new(path.clone(), redirected, bytes).remember());
        Ok((path, redirected))
    }
}

/// Who chose the file that could not be written.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chosen {
    /// The person did, with Save As.
    ByHand,
    /// A plain save did, so there was nothing to choose yet.
    ByItself,
}

/// Everything after this would hold up the window when the drive of `path` is gone. The window
/// has waited for it already, so this does not wait again.
pub(crate) fn check_drive(path: &Path, chosen: Chosen, rtl: bool) -> Result<(), String> {
    let Err(kind) = drives::check(path, drives::PATIENT) else {
        return Ok(());
    };
    let kind = match kind {
        ErrorKind::NotFound
        | ErrorKind::NotADirectory
        | ErrorKind::PermissionDenied
        | ErrorKind::InvalidFilename => kind,
        // A drive that can't even say whether the folder is there has many names for that.
        _ => ErrorKind::TimedOut,
    };
    Err(failure(path, &kind.into(), chosen, rtl))
}

/// Why `path` could not be written and what to do, in words for the window.
pub(crate) fn failure(path: &Path, err: &Error, chosen: Chosen, rtl: bool) -> String {
    let name = ("Choose another name.", "اختر اسمًا آخر.");
    let folder = ("Choose another folder.", "اختر مجلدًا آخر.");
    let (reason, advice) = match err.kind() {
        // Also what Windows says about a file that another program holds.
        ErrorKind::PermissionDenied if can_write_beside(path) => (
            (
                "This file is protected or open in another program. If it is open there, close it.",
                "هذا الملف محمي أو مفتوح في برنامج آخر. إن كان مفتوحًا هناك فأغلقه.",
            ),
            name,
        ),
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => (
            (
                "You can't write in this folder.",
                "لا يمكنك الكتابة في هذا المجلد.",
            ),
            folder,
        ),
        ErrorKind::NotFound | ErrorKind::NotADirectory => (
            ("This folder is not there.", "هذا المجلد غير موجود."),
            folder,
        ),
        ErrorKind::TimedOut
        | ErrorKind::HostUnreachable
        | ErrorKind::NetworkUnreachable
        | ErrorKind::NetworkDown
        | ErrorKind::NotConnected
        | ErrorKind::StaleNetworkFileHandle => {
            (("The drive does not answer.", "القرص لا يستجيب."), folder)
        }
        ErrorKind::IsADirectory => (
            ("There is a folder with this name.", "يوجد مجلد بهذا الاسم."),
            name,
        ),
        ErrorKind::InvalidFilename => (
            (
                "The file can't have this name here.",
                "لا يمكن استخدام هذا الاسم للملف هنا.",
            ),
            name,
        ),
        ErrorKind::AlreadyExists => (
            (
                "Another program has just made a file with this name. It was not replaced.",
                "أنشأ برنامج آخر ملفًا بهذا الاسم للتو، ولم يُستبدل.",
            ),
            name,
        ),
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => (
            ("There is not enough space here.", "لا توجد مساحة كافية هنا."),
            folder,
        ),
        kind => {
            tracing::warn!(?kind, "could not write the saved file");
            (
                (
                    "The file could not be written here.",
                    "تعذّرت كتابة الملف هنا.",
                ),
                folder,
            )
        }
    };
    let advice = match chosen {
        Chosen::ByHand => advice,
        Chosen::ByItself => (
            "Use Save As to save it under another name or in another folder.",
            "استخدم «حفظ باسم» لحفظه باسم آخر أو في مجلد آخر.",
        ),
    };
    if rtl {
        format!("{} {}", reason.1, advice.1)
    } else {
        format!("{} {}", reason.0, advice.0)
    }
}

/// The folder takes new files, so only the file itself refuses.
fn can_write_beside(path: &Path) -> bool {
    let probe = path.with_file_name(format!(".wathaeq-probe-{}", std::process::id()));
    let made = OpenOptions::new().write(true).create_new(true).open(&probe);
    made.is_ok_and(|file| {
        drop(file);
        std::fs::remove_file(&probe).is_ok()
    })
}

/// Write a file that must not exist yet. Some disks (exFAT sticks, some network folders) cannot
/// do that in one step, so there the name is taken with an empty file first.
pub(crate) fn create_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    create_new_with(path, bytes, &|_| {})
}

/// The same, with `ready` called for the finished file before it gets its name.
pub(crate) fn create_new_with(
    path: &Path,
    bytes: &[u8],
    ready: &dyn Fn(&Path),
) -> std::io::Result<()> {
    match write_atomic_create_new_with(path, bytes, ready) {
        Err(err) if err.kind() != ErrorKind::AlreadyExists => {
            write_by_taking_name(path, bytes, ready)
        }
        done => done,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_occupied;
    use std::time::{Duration, Instant};

    fn folder(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("wathaeq-edited-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A choice the person confirmed, whether or not the file is there.
    fn replacing(path: &Path) -> SaveTarget {
        SaveTarget {
            path: path.to_path_buf(),
            new: false,
        }
    }

    fn save(copy: &EditedCopy, inputs: &[PathBuf], bytes: &[u8]) -> PathBuf {
        copy.save(inputs, None, None, false, bytes).unwrap().0
    }

    #[test]
    fn reopening_reuses_only_the_exact_copy_we_wrote() {
        let dir = folder("reopened");
        let path = save(&EditedCopy::new(dir.join("a.pdf")), &[], b"one");
        assert_eq!(save(&EditedCopy::new(path.clone()), &[], b"two"), path);
        std::fs::write(&path, b"new").unwrap();
        assert_ne!(save(&EditedCopy::new(path.clone()), &[], b"three"), path);
        assert_eq!(std::fs::read(path).unwrap(), b"new");
        std::fs::remove_dir_all(dir).unwrap();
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
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2); // PDF and test receipts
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
        copy.save_as(&replacing(&chosen), &[], None, false, b"one")
            .unwrap();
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
            copy.save_as(&replacing(target), &used, Some(&program), false, b"new")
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
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 5); // Includes test receipts
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_that_came_after_the_choice_is_not_replaced() {
        let dir = folder("free");
        let copy = EditedCopy::new(dir.join("a.pdf"));
        let path = dir.join("b.pdf");
        let free = SaveTarget {
            path: path.clone(),
            new: true,
        };
        std::fs::write(&path, b"another program").unwrap();
        for (rtl, says) in [(false, "It was not replaced"), (true, "ولم يُستبدل")] {
            let said = copy.save_as(&free, &[], None, rtl, b"new").unwrap_err();
            assert!(said.contains(says), "{said}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"another program");
        // A plain save still goes beside the original.
        assert_eq!(save(&copy, &[], b"plain"), dir.join("a-edited.pdf"));
        std::fs::remove_file(&path).unwrap();
        copy.save_as(&free, &[], None, false, b"new").unwrap();
        assert_eq!(save(&copy, &[], b"later"), path);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn what_went_wrong_is_said_in_both_languages() {
        let dir = folder("words");
        let copy = EditedCopy::new(dir.join("a.pdf"));
        let gone = SaveTarget {
            path: dir.join("gone").join("b.pdf"),
            new: true,
        };
        let said = |rtl| copy.save_as(&gone, &[], None, rtl, b"x").unwrap_err();
        assert_eq!(
            said(false),
            "This folder is not there. Choose another folder."
        );
        assert_eq!(said(true), "هذا المجلد غير موجود. اختر مجلدًا آخر.");
        // The folder can be written, so the file itself is the reason.
        let denied = Error::from(ErrorKind::PermissionDenied);
        let said = |chosen| failure(&dir.join("b.pdf"), &denied, chosen, false);
        assert!(said(Chosen::ByHand).contains("open in another program"));
        assert!(said(Chosen::ByHand).ends_with("Choose another name."));
        assert!(said(Chosen::ByItself).contains("Use Save As"));
        let long = Error::from(ErrorKind::InvalidFilename);
        let said = failure(&dir.join("b.pdf"), &long, Chosen::ByHand, false);
        assert!(said.ends_with("Choose another name."), "{said}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_written_is_named_as_the_reason() {
        use std::os::unix::fs::PermissionsExt;
        let dir = folder("read-only");
        let closed = dir.join("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::write(closed.join("there.pdf"), b"keep").unwrap();
        let mode = |bits| std::fs::set_permissions(&closed, PermissionsExt::from_mode(bits));
        mode(0o555).unwrap();
        // Nothing is closed to the administrator.
        if !can_write_beside(&closed.join("x.pdf")) {
            let chosen = EditedCopy::new(dir.join("a.pdf"));
            for (path, new) in [("b.pdf", true), ("there.pdf", false)] {
                let path = closed.join(path);
                let target = SaveTarget { path, new };
                let said = |rtl| chosen.save_as(&target, &[], None, rtl, b"x").unwrap_err();
                assert_eq!(
                    said(false),
                    "You can't write in this folder. Choose another folder."
                );
                assert_eq!(said(true), "لا يمكنك الكتابة في هذا المجلد. اختر مجلدًا آخر.");
            }
            // The plain save says the same, and the next choice works.
            let beside = EditedCopy::new(closed.join("a.pdf"));
            let said = beside.save(&[], None, None, false, b"x").unwrap_err();
            assert_eq!(
                said,
                "You can't write in this folder. Use Save As to save it under another name or in another folder."
            );
            let open = replacing(&dir.join("c.pdf"));
            beside.save_as(&open, &[], None, false, b"x").unwrap();
            assert_eq!(save(&beside, &[], b"y"), open.path);
        }
        mode(0o755).unwrap();
        assert_eq!(std::fs::read(closed.join("there.pdf")).unwrap(), b"keep");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn save_through_link_preserves_link_and_rejects_missing_target() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_file as symlink;
        let dir = folder("save-through");
        let link = dir.join("alias.pdf");
        let real = dir.join("real.pdf");
        if let Err(e) = symlink("real.pdf", &link) {
            if cfg!(windows) && e.raw_os_error() == Some(1314) {
                return;
            }
            panic!("{e}");
        }
        let copy = EditedCopy::new(dir.join("source.pdf"));
        for rtl in [false, true] {
            assert!(copy
                .save_as(&replacing(&link), &[], None, rtl, b"x")
                .is_err());
        }
        assert!(!real.exists());
        std::fs::write(&real, b"old").unwrap();
        copy.save_as(&replacing(&link), &[], None, false, b"new")
            .unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(real).unwrap(), b"new");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_link_to_the_original_is_the_original() {
        let dir = folder("links");
        let original = dir.join("a.pdf");
        std::fs::write(&original, b"keep").unwrap();
        let copy = EditedCopy::new(original.clone());
        let links = [dir.join("folder").join("..").join("a.pdf")];
        #[cfg(unix)]
        let links = {
            let hard = dir.join("hard.pdf");
            std::fs::hard_link(&original, &hard).unwrap();
            let soft = dir.join("soft.pdf");
            std::os::unix::fs::symlink(&original, &soft).unwrap();
            let [up] = links;
            [up, hard, soft]
        };
        std::fs::create_dir(dir.join("folder")).unwrap();
        for link in links {
            let said = copy.save_as(&replacing(&link), &[], None, false, b"new");
            assert!(said.unwrap_err().contains("you opened"), "{link:?}");
        }
        assert_eq!(std::fs::read(&original).unwrap(), b"keep");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The drive of one file is gone, and another file or the same one is saved.
    #[test]
    fn a_drive_that_is_gone_holds_up_no_save_beside_it() {
        let dir = folder("gone-drive");
        let (near, far) = (dir.join("near"), dir.join("far"));
        for folder in [&near, &far] {
            std::fs::create_dir(folder).unwrap();
        }
        let (lost, kept, used) = (far.join("a.pdf"), near.join("b.pdf"), near.join("c.pdf"));
        for file in [&lost, &kept, &used] {
            std::fs::write(file, b"keep").unwrap();
        }
        let link = near.join("link.pdf");
        std::fs::hard_link(&lost, &link).unwrap();
        // As when they were opened.
        let open = [lost.clone(), used.clone()];
        InUse::of(&open);
        let gone = drives::silence(&far);

        let start = Instant::now();
        let copy = EditedCopy::new(kept.clone());
        assert_eq!(save(&copy, &open, b"one"), near.join("b-edited.pdf"));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(save(&copy, &open, b"two"), near.join("b-edited.pdf"));
        assert_eq!(std::fs::read(near.join("b-edited.pdf")).unwrap(), b"two");

        // The files that are open stay as they are, under every name.
        std::fs::create_dir(near.join("inside")).unwrap();
        let around = near.join("inside").join("..").join("c.pdf");
        for name in [&used, &around, &link] {
            let said = copy.save_as(&replacing(name), &open, None, false, b"new");
            assert!(said.unwrap_err().contains("in use"), "{name:?}");
        }

        // Nothing can be written on the drive that is gone, and the changes can go elsewhere.
        let start = Instant::now();
        let rescue = EditedCopy::new(lost.clone());
        let said = |rtl| rescue.save(&open[1..], None, None, rtl, b"x").unwrap_err();
        assert_eq!(
            said(false),
            "The drive does not answer. Use Save As to save it under another name or in another folder."
        );
        assert!(said(true).starts_with("القرص لا يستجيب."));
        let there = replacing(&far.join("d.pdf"));
        let there = rescue.save_as(&there, &open[1..], None, false, b"x");
        assert!(there.unwrap_err().ends_with("Choose another folder."));
        // The other name of the lost file is that file still.
        let said = rescue.save_as(&replacing(&link), &open[1..], None, false, b"x");
        assert!(said.unwrap_err().contains("you opened"));
        let safe = near.join("safe.pdf");
        rescue
            .save_as(&replacing(&safe), &open[1..], None, false, b"safe")
            .unwrap();
        assert_eq!(save(&rescue, &open[1..], b"later"), safe);
        assert!(start.elapsed() < Duration::from_secs(8));

        drop(gone);
        for file in [&lost, &used, &link] {
            assert_eq!(std::fs::read(file).unwrap(), b"keep");
        }
        // The drive is being asked again now, which can keep the folder there for a moment.
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The drive is gone, and the system says so each time after a while.
    #[test]
    fn a_drive_that_answers_with_an_error_ends_the_save() {
        let dir = folder("error-drive");
        let (near, far) = (dir.join("near"), dir.join("far"));
        for folder in [&near, &far] {
            std::fs::create_dir(folder).unwrap();
        }
        let (lost, kept) = (far.join("a.pdf"), near.join("b.pdf"));
        for file in [&lost, &kept] {
            std::fs::write(file, b"keep").unwrap();
        }
        let copy = EditedCopy::new(lost.clone());
        save(&copy, &[], b"before");
        for how in [ErrorKind::TimedOut, ErrorKind::HostUnreachable] {
            let gone = drives::fail(&far, how);
            let start = Instant::now();
            for copy in [&copy, &EditedCopy::new(lost.clone())] {
                let said = copy.save(&[], None, None, false, b"x").unwrap_err();
                assert!(said.starts_with("The drive does not answer."), "{said}");
            }
            // Another file is saved all the same.
            let other = EditedCopy::new(kept.clone());
            let open = std::slice::from_ref(&lost);
            other.save(open, None, None, false, b"x").unwrap();
            assert!(start.elapsed() < Duration::from_secs(2));
            // A name is asked for only once.
            assert_eq!(path_occupied(&lost).unwrap_err().kind(), how);
            drop(gone);
        }
        assert_eq!(std::fs::read(far.join("a-edited.pdf")).unwrap(), b"before");
        assert!(path_occupied(&lost).unwrap() && !path_occupied(&far.join("c.pdf")).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_disk_without_links_still_gets_a_new_file_only() {
        let dir = folder("no-links");
        let path = dir.join("a-edited.pdf");
        write_by_taking_name(&path, b"one", |_| {}).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        let err = write_by_taking_name(&path, b"two", |_| {}).unwrap_err();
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
