// SPDX-License-Identifier: MPL-2.0
//! Asks before a window with unsaved changes closes, by hand or for an update.

use crate::{CloseAnswer, CloseQuestion, Markup, Tabs, Typing, ViewerWindow};
use maktab_kit::window::{close_popups, request_close};
use slint::{CloseRequestResponse, ComponentHandle, Model, Weak};
use std::cell::Cell;
use std::rc::Rc;

/// Whether closing `ui` now would lose work. The updater asks the same of each tab in turn, so a
/// new kind of change has to make its `EditSession` dirty, as page edits do.
fn has_changes(ui: &ViewerWindow) -> bool {
    ui.get_dirty() || ui.global::<Tabs>().invoke_others_unsaved()
}

/// Queued files or typed text that saving the document leaves out.
pub(crate) fn has_left_out(ui: &ViewerWindow) -> bool {
    ui.get_pages() > 0 && (ui.get_inline_edit_dirty() || has_queue(ui))
}

fn has_queue(ui: &ViewerWindow) -> bool {
    ui.get_merge_sources().row_count() > 0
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
        maktab_kit::install_unsaved! { ui: ui, types: crate }
        let answers = Rc::clone(&guard);
        ui.global::<CloseQuestion>()
            .on_answer(move |answer| answers.answer(answer));
        let asks = Rc::clone(&guard);
        ui.global::<CloseQuestion>().on_ask(move || asks.ask());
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
        let stuck = ui.invoke_finish_typing();
        if !ui.global::<Markup>().get_question().is_empty() {
            // A change still waits for an answer about a signed file.
            return CloseRequestResponse::KeepWindowShown;
        }
        // From here the answer is about the window, also when one tab was asked about before.
        ui.global::<Tabs>().set_closing_tab(false);
        // The other files come after the one that is showing, one at a time.
        let mut changes = stuck || ui.get_dirty();
        if !changes && !has_left_out(&ui) {
            if !ui.global::<Tabs>().invoke_show_unsaved() {
                return if has_changes(&ui) {
                    CloseRequestResponse::KeepWindowShown
                } else {
                    CloseRequestResponse::HideWindow
                };
            }
            changes = ui.invoke_finish_typing() || ui.get_dirty();
        }
        ui.global::<CloseQuestion>().set_unapplied(!changes);
        ui.global::<Tabs>().invoke_leaving();
        self.ask();
        CloseRequestResponse::KeepWindowShown
    }

    /// Ask about the file that is showing.
    fn ask(&self) {
        let Some(ui) = self.window.upgrade() else {
            return;
        };
        show(&ui);
        let question = ui.global::<CloseQuestion>();
        question.set_warning(ui.invoke_save_warning());
        let tabs = ui.global::<Tabs>();
        if tabs.get_closing_tab() || !tabs.get_available() {
            question.set_total(0);
        } else {
            question.invoke_count(tabs.invoke_left_to_ask());
        }
        question.invoke_show();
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
        let left_out = question.get_unapplied();
        question.set_unapplied(false);
        let tabs = ui.global::<Tabs>();
        let one_tab = tabs.get_closing_tab();
        tabs.set_closing_tab(false);
        match answer {
            CloseAnswer::Cancel => {
                question.set_total(0);
                tabs.invoke_stay();
                // Leaving a field would drop letters that are still being composed.
                if !(left_out && ui.get_inline_editor_focused()) {
                    ui.invoke_give_keys_back();
                }
            }
            // The document was changed while the bar was there: that is another question.
            CloseAnswer::Discard if left_out && ui.get_dirty() => {
                if one_tab {
                    tabs.invoke_close(tabs.get_current());
                } else {
                    request_close(&ui);
                }
            }
            // Only typed text is left out, and it belongs to no file.
            CloseAnswer::Discard if left_out && !one_tab && !has_queue(&ui) => {
                ui.invoke_let_typed_go();
                request_close(&ui);
            }
            CloseAnswer::Discard if tabs.get_available() => {
                if !one_tab {
                    ui.invoke_let_typed_go();
                }
                // The field that was typed in goes with its file.
                ui.global::<Typing>().set_place(0);
                tabs.invoke_drop_current();
                if one_tab {
                    ui.invoke_focus_viewer();
                } else {
                    request_close(&ui);
                }
            }
            CloseAnswer::Discard => {
                self.discard.set(true);
                request_close(&ui);
            }
            CloseAnswer::Save => {
                let saved =
                    ui.invoke_save_answered(ui.get_save_compact(), ui.get_allow_decrypt_save());
                // Saving clears the changes only once the file is on disk. Until then the
                // window stays, with the reason shown.
                if saved && !ui.get_dirty() {
                    ui.global::<Typing>().set_place(0);
                    if one_tab {
                        tabs.invoke_drop_current();
                        ui.invoke_focus_viewer();
                    } else {
                        request_close(&ui);
                    }
                } else {
                    question.set_total(0);
                    tabs.invoke_stay();
                    ui.invoke_give_keys_back();
                }
            }
        }
    }
}
