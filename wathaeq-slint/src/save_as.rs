// SPDX-License-Identifier: MPL-2.0
//! Save As: the window asks for a file, and the save that follows goes there. The dialog belongs
//! to the app. A question about a signed file can still come between the choice and the save.

use crate::{drives, TabSet, ViewerWindow};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// A file chosen in the dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveTarget {
    pub path: PathBuf,
    /// No file had this name when it was chosen, so nobody agreed to replace one.
    pub new: bool,
}

thread_local! {
    /// The file chosen in the dialog, until the window asks what it has to ask.
    static CHOSEN: RefCell<Option<SaveTarget>> = const { RefCell::new(None) };
    /// The file the save that runs now goes to.
    static TARGET: RefCell<Option<SaveTarget>> = const { RefCell::new(None) };
}

/// The file a save sink writes instead of one it names itself.
pub fn save_target() -> Option<SaveTarget> {
    TARGET.with_borrow(Clone::clone)
}

pub(crate) fn take_chosen() -> Option<SaveTarget> {
    CHOSEN.take()
}

/// Run a save that goes to `target`, or where the sink likes.
pub(crate) fn with_target<R>(target: Option<SaveTarget>, save: impl FnOnce() -> R) -> R {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            TARGET.set(None);
        }
    }
    TARGET.set(target);
    let _clear = Clear;
    save()
}

impl TabSet {
    /// Save the file that is showing as `to`, which it is from then on. When another file than
    /// `from` shows by now, or an update is being installed, the window says that nothing was saved.
    pub fn save_as(self: &Rc<Self>, from: &Path, to: PathBuf) {
        let Some(win) = self.window() else { return };
        let shows = self.showing().is_some_and(|(path, _)| path == from);
        if !shows {
            let said = match (self.installing(), win.get_rtl()) {
                (true, false) => "Nothing was saved, because an update is being installed.",
                (true, true) => "لم يُحفظ شيء لأن تحديثًا يُثبَّت الآن.",
                (false, false) => "Nothing was saved, because another file is showing now. Go back to the file and save it again.",
                (false, true) => "لم يُحفظ شيء لأن ملفًا آخر معروض الآن. ارجع إلى الملف واحفظه من جديد.",
            };
            win.set_error_text(said.into());
            return;
        }
        // The save says so when the drive does not answer.
        let there = drives::answers(&to, drives::PATIENT);
        let new = there && to.symlink_metadata().is_err();
        CHOSEN.set(Some(SaveTarget { path: to, new }));
        save(&win);
        CHOSEN.set(None);
    }

    /// The file that is showing, and the name to offer for it: its own once it was saved, and
    /// otherwise one that keeps the original apart.
    pub fn name_to_save(&self) -> Option<(PathBuf, PathBuf)> {
        let (path, _) = self.showing()?;
        let saved = self.saved().unwrap_or_else(|| {
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            path.with_file_name(format!("{stem}-edited.pdf"))
        });
        Some((path, saved))
    }
}

fn save(win: &ViewerWindow) {
    win.invoke_organize_save(win.get_save_compact(), win.get_allow_decrypt_save());
}
