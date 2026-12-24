// SPDX-License-Identifier: MPL-2.0
//! Asks before a window with unsaved changes closes, by hand or for an update.

use crate::{
    save_as, Attached, CloseAnswer, CloseQuestion, Markup, Redacting, Tabs, Typing, ViewerWindow,
};
use maktab_kit::window::{close_popups, request_close};
use slint::{CloseRequestResponse, ComponentHandle, Model, SharedString, Timer, Weak};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The second click of a double-click on the close button is no answer.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);
/// Closing again after this long says once more that files are being written.
const FORGOTTEN: Duration = Duration::from_secs(30);

/// Whether closing `ui` now would lose work. The updater asks the same of each tab in turn, so a
/// new kind of change has to make its `EditSession` dirty, as page edits do.
fn has_changes(ui: &ViewerWindow) -> bool {
    ui.get_dirty() || ui.global::<Tabs>().invoke_others_unsaved()
}

/// Queued files, typed text or marks to black out that saving the document leaves out.
pub(crate) fn has_left_out(ui: &ViewerWindow) -> bool {
    ui.get_pages() > 0 && (ui.get_inline_edit_dirty() || has_queue(ui) || has_marks(ui))
}

/// Places are marked, and nothing is blacked out yet.
fn has_marks(ui: &ViewerWindow) -> bool {
    ui.global::<Redacting>().get_count() > 0
}

/// Let the question say what is left out.
pub(crate) fn name_left_out(ui: &ViewerWindow) {
    let question = ui.global::<CloseQuestion>();
    question.set_marks(has_marks(ui));
    question.set_others(ui.get_inline_edit_dirty() || has_queue(ui));
}

/// Nothing else may come up now: the window asks whether to close, or is closed.
pub(crate) fn holds(ui: &ViewerWindow) -> bool {
    ui.global::<CloseQuestion>().get_open() || !ui.window().is_visible()
}

/// The same, or the question was just answered. The next one, or the end of the window, comes at once.
pub(crate) fn settles(ui: &ViewerWindow) -> bool {
    holds(ui) || ui.global::<CloseQuestion>().get_settling()
}

fn writing_line(ui: &ViewerWindow) -> SharedString {
    if ui.get_rtl() {
        "ما زال وثائق يكتب ملفات. انتظر حتى ينتهي، أو أغلق مرة أخرى لإيقاف ذلك."
    } else {
        "Wathaeq is still writing files. Wait until it is done, or close again to stop it."
    }
    .into()
}

/// Take the line away once it is no longer true.
fn clear_writing_line(ui: Weak<ViewerWindow>, exports: Arc<AtomicUsize>) {
    Timer::single_shot(Duration::from_millis(100), move || {
        let Some(win) = ui.upgrade() else { return };
        if win.get_error_text() != writing_line(&win) {
            return;
        }
        if exports.load(Ordering::Acquire) == 0 {
            win.set_error_text("".into());
        } else {
            clear_writing_line(ui, exports);
        }
    });
}

fn has_queue(ui: &ViewerWindow) -> bool {
    ui.get_merge_sources().row_count() > 0
}

/// The question must not end up under a menu or in a minimized window. A drag on the pages ends
/// here: its button is let go over the question.
fn show(ui: &ViewerWindow) {
    ui.invoke_drag_stop();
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
    /// Counts the files being written.
    exports: Arc<AtomicUsize>,
    /// When the window said that files are being written.
    told: Cell<Option<Instant>>,
    /// The question was answered, so the window closes without saying it again.
    agreed: Cell<bool>,
}

impl CloseGuard {
    /// Wire the question of `ui`. The window asks on its own from here; a caller with more
    /// reasons to stay open replaces the close handler and calls [`CloseGuard::response`].
    pub(crate) fn bind(ui: &ViewerWindow, exports: Arc<AtomicUsize>) -> Rc<Self> {
        let guard = Rc::new(Self {
            window: ui.as_weak(),
            discard: Cell::new(false),
            exports,
            told: Cell::new(None),
            agreed: Cell::new(false),
        });
        maktab_kit::install_unsaved! { ui: ui, types: crate }
        let answers = Rc::clone(&guard);
        ui.global::<CloseQuestion>()
            .on_answer(move |answer| answers.answer(answer));
        let asks = Rc::clone(&guard);
        ui.global::<CloseQuestion>().on_ask(move || asks.ask());
        let weak = ui.as_weak();
        ui.global::<CloseQuestion>().on_ended(move || {
            // The next question, or the end of the window, comes at once.
            let weak = weak.clone();
            if let Some(ui) = weak.upgrade() {
                ui.global::<CloseQuestion>().set_settling(true);
            }
            Timer::single_shot(Duration::from_millis(200), move || {
                if let Some(ui) = weak.upgrade().filter(|ui| !holds(ui)) {
                    // Files whose drive was slow look at this again and again.
                    ui.global::<CloseQuestion>().set_settling(false);
                    ui.global::<Attached>().invoke_ready();
                    ui.global::<Redacting>().invoke_finished();
                }
            });
        });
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

    /// Files are being written, and the person did not choose to stop that yet.
    fn writes_on(&self, ui: &ViewerWindow) -> bool {
        let agreed = self.agreed.take();
        if self.exports.load(Ordering::Acquire) == 0 {
            self.told.set(None);
            return false;
        }
        if agreed {
            return false;
        }
        if let Some(told) = self.told.get().map(|at| at.elapsed()) {
            if told < FORGOTTEN {
                return told < DOUBLE_CLICK;
            }
        }
        self.told.set(Some(Instant::now()));
        show(ui);
        ui.set_error_text(writing_line(ui));
        clear_writing_line(ui.as_weak(), Arc::clone(&self.exports));
        true
    }

    pub(crate) fn response(&self) -> CloseRequestResponse {
        let Some(ui) = self.window.upgrade() else {
            return CloseRequestResponse::HideWindow;
        };
        if self.discard.take() {
            return CloseRequestResponse::HideWindow;
        }
        if ui.global::<Tabs>().get_saves_waiting() > 0 {
            show(&ui);
            save_as::stay_open(&ui);
            return CloseRequestResponse::KeepWindowShown;
        }
        if self.writes_on(&ui) {
            return CloseRequestResponse::KeepWindowShown;
        }
        let stuck = ui.invoke_finish_typing();
        if !ui.global::<Markup>().get_question().is_empty() {
            // A change still waits for an answer about a signed file.
            show(&ui);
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
        name_left_out(&ui);
        let mut warning = ui.invoke_save_warning();
        if !ui.global::<Tabs>().get_closing_tab() && crate::waiting::has_files(&ui) {
            if !warning.is_empty() {
                warning.push_str(" ");
            }
            warning.push_str(if ui.get_rtl() {
                "ولن تُضاف الملفات التي ما زالت قيد الانتظار."
            } else {
                "Files that are still to come will not be added."
            });
            // The bar has no place for the warning.
            question.set_others(true);
        }
        question.set_warning(warning);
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
        question.set_settling(true);
        question.set_open(false);
        let left_out = question.get_unapplied();
        question.set_unapplied(false);
        let tabs = ui.global::<Tabs>();
        let one_tab = tabs.get_closing_tab();
        tabs.set_closing_tab(false);
        self.agreed
            .set(!one_tab && !matches!(answer, CloseAnswer::Cancel));
        match answer {
            CloseAnswer::Cancel => {
                self.told.set(None);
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
            CloseAnswer::Discard if left_out && !one_tab && !has_queue(&ui) && !has_marks(&ui) => {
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
                        // Asks about what saving left out, if there is anything.
                        tabs.invoke_close(tabs.get_current());
                        if !question.get_open() {
                            ui.invoke_focus_viewer();
                        }
                    } else {
                        request_close(&ui);
                    }
                } else {
                    self.agreed.set(false);
                    question.set_total(0);
                    tabs.invoke_stay();
                    ui.invoke_give_keys_back();
                }
            }
        }
    }
}
