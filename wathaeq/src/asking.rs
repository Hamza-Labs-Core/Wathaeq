// SPDX-License-Identifier: MPL-2.0
//! Counts the windows of the system that ask for a file or a folder, for as long as they are open:
//! the end of the session waits for the answer to one that saves.

use slint::{ComponentHandle, Weak};
use wathaeq_slint::{CloseQuestion, ViewerWindow};

/// One of these windows. It is open until this is dropped.
#[must_use]
pub(crate) struct Asking {
    win: Weak<ViewerWindow>,
    saves: bool,
}

/// It asks where to save.
pub(crate) fn for_place(win: &ViewerWindow) -> Asking {
    Asking::new(win, true)
}

/// It asks for a file to open.
pub(crate) fn for_file(win: &ViewerWindow) -> Asking {
    Asking::new(win, false)
}

impl Asking {
    fn new(win: &ViewerWindow, saves: bool) -> Self {
        let asking = Self {
            win: win.as_weak(),
            saves,
        };
        asking.count(1);
        asking
    }

    fn count(&self, by: i32) {
        let Some(win) = self.win.upgrade() else {
            return;
        };
        let question = win.global::<CloseQuestion>();
        if self.saves {
            question.set_asks_place(question.get_asks_place() + by);
        } else {
            question.set_asks_file(question.get_asks_file() + by);
        }
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        self.count(-1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_counts_until_it_is_closed() {
        i_slint_backend_testing::init_no_event_loop();
        let win = ViewerWindow::new().unwrap();
        let question = win.global::<CloseQuestion>();
        let open = || (question.get_asks_place(), question.get_asks_file());
        let place = for_place(&win);
        let files = [for_file(&win), for_file(&win)];
        assert_eq!(open(), (1, 2));
        drop(place);
        assert_eq!(open(), (0, 2));
        drop(files);
        assert_eq!(open(), (0, 0));
    }
}
