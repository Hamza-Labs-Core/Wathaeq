// SPDX-License-Identifier: MPL-2.0
//! Save As: the window asks for a file, and the save that follows goes there. The dialog belongs
//! to the app. A question about a signed file can still come between the choice and the save.

use crate::{drives, TabSet, ViewerWindow};
use slint::{ComponentHandle, SharedString, Timer};
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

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
    /// The files whose drives a save waits for.
    static WAITING: RefCell<HashSet<PathBuf>> = RefCell::default();
}

/// Call `then` once the drive of `path` answers, or is given up. That is now, unless the drive is
/// slow. Then the window goes on, and says so. A second save to the same file waits for the first.
pub(crate) fn once_answered(
    win: &ViewerWindow,
    path: &Path,
    then: impl FnOnce(&ViewerWindow) + 'static,
) {
    if !drives::keeps_waiting(path) {
        return then(win);
    }
    if !WAITING.with_borrow_mut(|w| w.insert(path.to_path_buf())) {
        return;
    }
    let said = SharedString::from(if win.get_rtl() {
        "لم يستجب القرص بعد، والحفظ ينتظره. يمكنك مواصلة العمل."
    } else {
        "The drive has not answered yet, and saving waits for it. You can go on working."
    });
    win.set_status(said.clone());
    poll(win.as_weak(), path.to_path_buf(), said, then);
}

fn poll(
    win: slint::Weak<ViewerWindow>,
    path: PathBuf,
    said: SharedString,
    then: impl FnOnce(&ViewerWindow) + 'static,
) {
    Timer::single_shot(Duration::from_millis(50), move || {
        if drives::is_waited_for(&path) && win.upgrade().is_some() {
            return poll(win, path, said, then);
        }
        WAITING.with_borrow_mut(|w| w.remove(&path));
        let Some(win) = win.upgrade() else { return };
        if win.get_status() == said {
            win.set_status("".into());
        }
        then(&win);
    });
}

/// The window says that nothing was saved, because it shows something else by now.
pub(crate) fn nothing_saved(win: &ViewerWindow) {
    let said = match (win.get_update_installing(), win.get_rtl()) {
        (true, false) => "Nothing was saved, because an update is being installed.",
        (true, true) => "لم يُحفظ شيء لأن تحديثًا يُثبَّت الآن.",
        (false, false) => "Nothing was saved, because another file is showing now. Go back to the file and save it again.",
        (false, true) => "لم يُحفظ شيء لأن ملفًا آخر معروض الآن. ارجع إلى الملف واحفظه من جديد.",
    };
    win.set_error_text(said.into());
}

/// A file was chosen, and its drive was waited for already.
pub(crate) fn is_chosen() -> bool {
    CHOSEN.with_borrow(Option::is_some)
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
        let (set, from, target) = (Rc::downgrade(self), from.to_path_buf(), to.clone());
        once_answered(&win, &target, move |win| {
            if let Some(set) = set.upgrade() {
                set.save_as_now(win, &from, to);
            }
        });
    }

    fn save_as_now(&self, win: &ViewerWindow, from: &Path, to: PathBuf) {
        if self.showing().is_none_or(|(path, _)| path != from) {
            return nothing_saved(win);
        }
        // The save says so when the drive does not answer.
        let there = drives::answers(&to, drives::PATIENT);
        let new = there && to.symlink_metadata().is_err();
        CHOSEN.set(Some(SaveTarget { path: to, new }));
        save(win);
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
