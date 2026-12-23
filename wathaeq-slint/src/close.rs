// SPDX-License-Identifier: MPL-2.0
//! Asks before a window with unsaved changes closes, by hand or for an update.

use crate::{CloseAnswer, CloseQuestion, Markup, ViewerWindow};
use maktab_kit::window::{close_popups, request_close};
use slint::{CloseRequestResponse, ComponentHandle, Weak};
use std::cell::Cell;
use std::rc::Rc;

/// Whether closing `ui` now would lose work. The updater and the close question both ask this,
/// so a new kind of change only has to count here: either by making its `EditSession` dirty, as
/// page edits do, or by adding its own test.
pub(crate) fn has_changes(ui: &ViewerWindow) -> bool {
    ui.get_dirty()
}

/// The question must not end up under a menu or in a minimized window.
fn show(ui: &ViewerWindow) {
    close_popups(ui.window());
    if ui.window().is_minimized() {
        ui.window().set_minimized(false);
    }
}

/// Bring the question to the front: the person may be in another window of the app.
pub(crate) fn raise(ui: &ViewerWindow) {
    show(ui);
    #[cfg(feature = "winit")]
    {
        use slint::winit_030::{winit::window::UserAttentionType, WinitWindowAccessor};
        ui.window().with_winit_window(|window| {
            window.focus_window();
            window.request_user_attention(Some(UserAttentionType::Informational));
        });
    }
}

/// Decides whether a window may close, and shows the question when it may not yet.
pub(crate) struct CloseGuard {
    window: Weak<ViewerWindow>,
    /// The person chose to drop the changes, so the next close request goes through.
    discard: Cell<bool>,
}

impl CloseGuard {
    /// Wire the question of `ui`. The window asks on its own from here; a caller with more
    /// reasons to stay open replaces the close handler and calls [`CloseGuard::response`].
    pub(crate) fn bind(ui: &ViewerWindow) -> Rc<Self> {
        let guard = Rc::new(Self {
            window: ui.as_weak(),
            discard: Cell::new(false),
        });
        let answers = Rc::clone(&guard);
        ui.global::<CloseQuestion>()
            .on_answer(move |answer| answers.answer(answer));
        let closing = Rc::clone(&guard);
        ui.window().on_close_requested(move || closing.response());
        let weak = ui.as_weak();
        ui.on_ask_to_quit(move || {
            if let Some(ui) = weak.upgrade() {
                request_close(&ui);
            }
        });
        guard
    }

    pub(crate) fn response(&self) -> CloseRequestResponse {
        let Some(ui) = self.window.upgrade() else {
            return CloseRequestResponse::HideWindow;
        };
        if self.discard.take() {
            return CloseRequestResponse::HideWindow;
        }
        // The question must not end up under the print window.
        let print = ui.global::<crate::PrintState>();
        if print.get_open() {
            print.invoke_close();
        }
        ui.invoke_finish_typing();
        if !ui.global::<Markup>().get_question().is_empty() {
            // A comment still waits for an answer about a signed file.
            return CloseRequestResponse::KeepWindowShown;
        }
        if !has_changes(&ui) {
            return CloseRequestResponse::HideWindow;
        }
        show(&ui);
        let question = ui.global::<CloseQuestion>();
        question.set_warning(ui.invoke_save_warning());
        question.set_open(true);
        CloseRequestResponse::KeepWindowShown
    }

    pub(crate) fn answer(&self, answer: CloseAnswer) {
        let Some(ui) = self.window.upgrade() else {
            return;
        };
        let question = ui.global::<CloseQuestion>();
        if !question.get_open() {
            return;
        }
        question.set_open(false);
        match answer {
            CloseAnswer::Cancel => ui.invoke_focus_viewer(),
            CloseAnswer::Discard => {
                self.discard.set(true);
                request_close(&ui);
            }
            CloseAnswer::Save => {
                ui.invoke_save_answered(ui.get_save_compact(), ui.get_allow_decrypt_save());
                // Saving clears the changes only once the file is on disk. Until then the
                // window stays, with the reason shown.
                if has_changes(&ui) {
                    ui.invoke_focus_viewer();
                } else {
                    request_close(&ui);
                }
            }
        }
    }
}
