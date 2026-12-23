// SPDX-License-Identifier: MPL-2.0
//! Save As: the window asks for a file, and the save that follows goes there. The dialog belongs
//! to the app. A question about a signed file can still come between the choice and the save.

use crate::{TabSet, ViewerWindow};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

thread_local! {
    /// The file chosen in the dialog, until the window asks what it has to ask.
    static CHOSEN: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    /// The file the save that runs now goes to.
    static TARGET: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// The file a save sink writes instead of one it names itself.
pub fn save_target() -> Option<PathBuf> {
    TARGET.with_borrow(Clone::clone)
}

pub(crate) fn take_chosen() -> Option<PathBuf> {
    CHOSEN.take()
}

/// Run a save that goes to `target`, or where the sink likes.
pub(crate) fn with_target<R>(target: Option<PathBuf>, save: impl FnOnce() -> R) -> R {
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
    /// Save the file that is showing as `to`, which it is from then on. Nothing happens when
    /// another file than `from` shows by now.
    pub fn save_as(self: &Rc<Self>, from: &Path, to: PathBuf) {
        let shows = self.showing().is_some_and(|(path, _)| path == from);
        if let Some(win) = self.window().filter(|_| shows) {
            CHOSEN.set(Some(to));
            save(&win);
            CHOSEN.set(None);
        }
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
