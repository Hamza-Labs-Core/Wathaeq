// SPDX-License-Identifier: MPL-2.0
//! Asks before a window with unsaved changes closes, by hand or for an update.

use crate::{
    exports::Exports, save_as, Attached, CloseAnswer, CloseQuestion, Markup, Redacting, Tabs,
    Typing, ViewerWindow,
};
use maktab_kit::window::{close_popups, request_close};
use slint::{CloseRequestResponse, ComponentHandle, Model, SharedString, Timer, Weak};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A request to close that follows the last one this fast is a double-click or a key held down,
/// and no answer. Systems wait up to a second before a held key repeats.
const HELD_KEY: Duration = Duration::from_millis(1200);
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
    let others = ui.get_inline_edit_dirty() || has_queue(ui);
    // The bar has no place for the warning about them.
    question.set_others(others || loses_coming(ui));
}

/// Files are still to come, and the question is about the whole window.
fn loses_coming(ui: &ViewerWindow) -> bool {
    !ui.global::<Tabs>().get_closing_tab() && crate::waiting::has_files(ui)
}

/// Something that saving leaves out is in the document or in a file by now, so the open question
/// says less. With nothing left, there is no question: the window stays and shows what came.
pub(crate) fn left_out_changed(ui: &ViewerWindow) {
    let question = ui.global::<CloseQuestion>();
    if !question.get_open() {
        return;
    }
    name_left_out(ui);
    // An update asks again by itself.
    if question.get_unapplied() && !question.get_updating() && !ui.get_dirty() && !has_left_out(ui)
    {
        question.invoke_answer(CloseAnswer::Cancel);
    }
}

/// Nothing else may come up now: the window asks whether to close, prints, or is closed.
pub(crate) fn holds(ui: &ViewerWindow) -> bool {
    ui.global::<CloseQuestion>().get_open()
        || ui.global::<crate::PrintState>().get_open()
        || !ui.window().is_visible()
}

/// Whether something keeps the window open that was asked to close: it asks about changes, a
/// signed file or a print job, or files, a print job or an update have to be done first. Quit from
/// the Dock of macOS waits as long as that is so, and goes on if the window closes then. The end
/// of a print job closes no window: whoever wants to quit after it chooses Quit once more.
pub fn is_closing(ui: &ViewerWindow) -> bool {
    let question = ui.global::<CloseQuestion>();
    question.get_open()
        || question.invoke_writing()
        || ui.get_close_waits_for_print()
        || ui.get_update_installing()
        || !ui.global::<Markup>().get_question().is_empty()
        || ui.global::<Tabs>().get_saves_waiting() > 0
        || crate::print_window::busy(ui)
}

/// [`holds`], or the question was just answered. The next one, or the end of the window, comes at once.
pub(crate) fn settles(ui: &ViewerWindow) -> bool {
    holds(ui) || ui.global::<CloseQuestion>().get_settling()
}

fn writing_line(rtl: bool) -> SharedString {
    if rtl {
        "ما زال وثائق يكتب ملفات. انتظر حتى ينتهي، أو أغلق مرة أخرى لإيقاف ذلك."
    } else {
        "Wathaeq is still writing files. Wait until it is done, or close again to stop it."
    }
    .into()
}

/// Take the line away once it is no longer true, and keep it in the language of the window.
fn clear_writing_line(ui: Weak<ViewerWindow>, exports: Arc<Exports>) {
    Timer::single_shot(Duration::from_millis(100), move || {
        let Some(win) = ui.upgrade() else { return };
        let (shown, line) = (win.get_error_text(), writing_line(win.get_rtl()));
        if shown != line && shown != writing_line(!win.get_rtl()) {
            return;
        }
        if exports.busy() {
            if shown != line {
                win.set_error_text(line);
            }
            clear_writing_line(ui, exports);
        } else {
            win.set_error_text("".into());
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
    /// The files being written.
    exports: Arc<Exports>,
    /// Up to which job the window said that files are being written, and when it was asked last.
    told: Cell<Option<(u64, Instant)>>,
    /// The question was answered, so the window closes without saying it again.
    agreed: Cell<bool>,
    /// When the window was asked to close last while a print job is held back.
    held: Cell<Option<Instant>>,
}

impl CloseGuard {
    /// Wire the question of `ui`. The window asks on its own from here; a caller with more
    /// reasons to stay open replaces the close handler and calls [`CloseGuard::response`].
    pub(crate) fn bind(ui: &ViewerWindow, exports: Arc<Exports>) -> Rc<Self> {
        let guard = Rc::new(Self {
            window: ui.as_weak(),
            discard: Cell::new(false),
            exports,
            told: Cell::new(None),
            agreed: Cell::new(false),
            held: Cell::new(None),
        });
        maktab_kit::install_unsaved! { ui: ui, types: crate }
        let answers = Rc::clone(&guard);
        ui.global::<CloseQuestion>()
            .on_answer(move |answer| answers.answer(answer));
        let writes = Arc::clone(&guard.exports);
        ui.global::<CloseQuestion>()
            .on_writing(move || writes.busy());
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

    /// When the window said so about every file that is being written now. What it said about
    /// earlier ones is no warning about these.
    fn told(&self) -> Option<Instant> {
        let newest = self.exports.newest()?;
        let (job, at) = self.told.get()?;
        (newest <= job).then_some(at)
    }

    /// Files are being written, and the person did not choose to stop that yet. `agreed` when
    /// the question was answered since the window said it.
    fn writes_on(&self, ui: &ViewerWindow, agreed: bool) -> bool {
        let Some(newest) = self.exports.newest() else {
            self.told.set(None);
            return false;
        };
        if let Some(at) = self.told() {
            if agreed {
                return false;
            }
            let since = at.elapsed();
            if since < HELD_KEY {
                // Held down, the keys ask again and again. Only a new press counts.
                self.told.set(Some((newest, Instant::now())));
                return true;
            }
            if since < FORGOTTEN {
                return false;
            }
        }
        self.told.set(Some((newest, Instant::now())));
        show(ui);
        ui.set_error_text(writing_line(ui.get_rtl()));
        clear_writing_line(ui.as_weak(), Arc::clone(&self.exports));
        true
    }

    /// A print job was held back, and the window has not said yet that closing drops it. Someone
    /// who did not see that would believe that it was printed.
    fn drops_job(&self, ui: &ViewerWindow) -> bool {
        if !crate::print::is_held(ui) {
            return false;
        }
        let last = self.held.replace(Some(Instant::now()));
        if !ui.get_close_waits_for_print() {
            ui.set_close_waits_for_print(true);
            raise(ui);
            return true;
        }
        // Held down, the keys ask again and again. Only a new press counts.
        last.is_some_and(|at| at.elapsed() < HELD_KEY)
    }

    pub(crate) fn response(&self) -> CloseRequestResponse {
        let response = self.decide();
        if response == CloseRequestResponse::HideWindow {
            self.exports.stop();
        }
        response
    }

    fn decide(&self) -> CloseRequestResponse {
        // An answer counts for the request that follows it, whatever comes of that.
        let agreed = self.agreed.take();
        let Some(ui) = self.window.upgrade() else {
            return CloseRequestResponse::HideWindow;
        };
        if self.discard.take() && (agreed || !self.exports.busy()) {
            return CloseRequestResponse::HideWindow;
        }
        // A job on its way to the printer: the print window asks first. So does
        // the window that asks where to save the PDF.
        if crate::print_window::hold_close(&ui) || crate::print_window::busy(&ui) {
            return CloseRequestResponse::KeepWindowShown;
        }
        if self.drops_job(&ui) {
            return CloseRequestResponse::KeepWindowShown;
        }
        // The question must not end up under the print window.
        crate::print_window::dismiss(&ui);
        if ui.global::<Tabs>().get_saves_waiting() > 0 {
            show(&ui);
            save_as::stay_open(&ui);
            return CloseRequestResponse::KeepWindowShown;
        }
        if self.writes_on(&ui, agreed) {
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
        if loses_coming(&ui) {
            if !warning.is_empty() {
                warning.push_str(" ");
            }
            warning.push_str(if ui.get_rtl() {
                "ولن تُضاف الملفات التي ما زالت قيد الانتظار."
            } else {
                "Files that are still to come will not be added."
            });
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
        // Only if the window said that files are being written.
        let goes_on = !one_tab && !matches!(answer, CloseAnswer::Cancel);
        self.agreed.set(goes_on && self.told().is_some());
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
                let saved = saved && !ui.get_dirty();
                if saved {
                    ui.global::<Typing>().set_place(0);
                }
                // It also stays once when there is something to read about the new file. The
                // changes are saved, so the next request asks nothing about them.
                if saved && !question.get_unread() {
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
