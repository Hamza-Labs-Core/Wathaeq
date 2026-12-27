// SPDX-License-Identifier: MPL-2.0
//! Asks before a window with unsaved changes closes, by hand or for an update.

use crate::{
    exports::Exports, save_as, Attached, CloseAnswer, CloseQuestion, CloseWaits, Forms, Markup,
    Redacting, Tabs, Typing, ViewerWindow,
};
use maktab_kit::window::{close_popups, request_close};
use slint::{CloseRequestResponse, ComponentHandle, Model, Timer, Weak};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// Whether closing `ui` now would lose work. The updater asks the same of each tab in turn, so a
/// new kind of change has to make its `EditSession` dirty, as page edits do.
fn has_changes(ui: &ViewerWindow) -> bool {
    ui.get_dirty() || ui.global::<Tabs>().invoke_others_unsaved()
}

/// Queued files, typed text or marks to black out that saving the document leaves out.
pub(crate) fn has_left_out(ui: &ViewerWindow) -> bool {
    ui.get_pages() > 0 && (has_typed(ui) || has_queue(ui) || has_marks(ui))
}

/// Closing the window now would lose something: changes, what is not applied, a change that waits
/// for an answer, or a print job that was held back.
pub(crate) fn has_unsaved(ui: &ViewerWindow) -> bool {
    ui.global::<CloseQuestion>().get_stuck()
        || has_changes(ui)
        || has_left_out(ui)
        || !ui.global::<Markup>().get_question().is_empty()
        || crate::print::is_held(ui)
}

/// Closing the window now would cut something off: files that are being written, a save, a print
/// job, or a window of the system that asks where to save. One that asks for a file to open has
/// nothing to lose, but no question can be answered under it, so it counts with `changes`.
pub(crate) fn is_running(ui: &ViewerWindow, changes: bool) -> bool {
    let question = ui.global::<CloseQuestion>();
    question.invoke_writing()
        || ui.global::<Tabs>().get_saves_waiting() > 0
        || crate::print_window::busy(ui)
        || question.get_asks_place() > 0
        || (changes && question.get_asks_file() > 0)
}

/// Something typed, ticked or drawn is not applied, and goes with what closes. With one tab of
/// several, that is only what belongs to its file.
fn has_typed(ui: &ViewerWindow) -> bool {
    if closes_one_of_several(ui) {
        ui.get_file_values_wait()
    } else {
        ui.get_inline_edit_dirty()
    }
}

fn closes_one_of_several(ui: &ViewerWindow) -> bool {
    let tabs = ui.global::<Tabs>();
    tabs.get_closing_tab() && tabs.get_items().row_count() > 1
}

/// Places are marked, and nothing is blacked out yet.
fn has_marks(ui: &ViewerWindow) -> bool {
    ui.global::<Redacting>().get_count() > 0
}

/// Let the question say what is left out.
pub(crate) fn name_left_out(ui: &ViewerWindow) {
    let question = ui.global::<CloseQuestion>();
    question.set_marks(has_marks(ui));
    let others = has_typed(ui) || has_queue(ui);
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
    ui.global::<CloseQuestion>().get_asks()
        || ui.global::<crate::PrintState>().get_open()
        || !ui.window().is_visible()
}

/// Whether something keeps the window open that was asked to close: it asks about changes, a
/// signed file or a print job, or files, a print job or an update have to be done first. Quit from
/// the Dock of macOS waits as long as that is so, and goes on if the window closes then. The end
/// of a print job closes no window: whoever wants to quit after it chooses Quit once more.
pub fn is_closing(ui: &ViewerWindow) -> bool {
    let question = ui.global::<CloseQuestion>();
    question.get_asks()
        || ui.get_update_installing()
        || !ui.global::<Markup>().get_question().is_empty()
        || is_running(ui, question.get_asks_file() > 0 && has_unsaved(ui))
}

/// Said when the window was asked to close under a window of the system, in English and Arabic.
const FILE_WINDOW_OPEN: [&str; 2] = [
    "Finish in the file window first.",
    "أكمل في نافذة الملفات أولًا.",
];

/// A window of the system that asked for a place or a file is gone. With the last one goes the line
/// that asked to finish there.
pub fn file_window_closed(ui: &ViewerWindow) {
    let question = ui.global::<CloseQuestion>();
    let is_open = question.get_asks_place() > 0 || question.get_asks_file() > 0;
    if !is_open && FILE_WINDOW_OPEN.contains(&ui.get_error_text().as_str()) {
        ui.set_error_text("".into());
    }
}

/// [`holds`], or the question was just answered. The next one, or the end of the window, comes at once.
pub(crate) fn settles(ui: &ViewerWindow) -> bool {
    holds(ui) || ui.global::<CloseQuestion>().get_settling()
}

/// Size-based splits learn their final count only when the last part is written.
fn report_progress(ui: &ViewerWindow, exports: &Exports) {
    let line = match (ui.get_rtl(), exports.progress()) {
        (false, Some((n, Some(total)))) => format!(" Written: {n} of {total}."),
        (true, Some((n, Some(total)))) => format!(" كُتب {n} من {total}."),
        (false, Some((n, None))) => format!(" Written: {n}. Total depends on part sizes."),
        (true, Some((n, None))) => {
            format!(" عدد الملفات المكتوبة: {n}. يعتمد المجموع على أحجام الأجزاء.")
        }
        (_, None) => String::new(),
    };
    ui.global::<CloseQuestion>().set_progress(line.into());
}

fn end_with_writing(ui: Weak<ViewerWindow>, exports: Arc<Exports>, failures: u64) {
    Timer::single_shot(Duration::from_millis(100), move || {
        let Some(win) = ui.upgrade() else { return };
        let question = win.global::<CloseQuestion>();
        if question.get_waits() != CloseWaits::Files {
            return;
        }
        if exports.busy() {
            report_progress(&win, &exports);
            end_with_writing(ui, exports, failures);
        } else {
            let finish = question.get_finishing() && failures == exports.failures();
            question.set_finishing(false);
            question.set_waits(CloseWaits::None);
            if finish {
                request_close(&win);
            } else {
                win.invoke_give_keys_back();
            }
        }
    });
}

/// Show the print job again that the person agreed to lose, because the window stays. False if
/// there is none.
fn bring_print_back(ui: &ViewerWindow) -> bool {
    let question = ui.global::<CloseQuestion>();
    if !question.get_keeps_print() {
        return false;
    }
    if !ui.global::<Markup>().get_question().is_empty()
        || ui.global::<Tabs>().get_saves_waiting() > 0
    {
        // The print window would cover that.
        let weak = ui.as_weak();
        Timer::single_shot(Duration::from_millis(200), move || {
            if let Some(ui) = weak.upgrade().filter(|ui| !holds(ui)) {
                bring_print_back(&ui);
            }
        });
        return true;
    }
    question.set_keeps_print(false);
    question.set_settling(false);
    // The print window lies over the line that says why nothing was saved.
    let reason = if question.get_save_failed() {
        why_not_saved(ui)
    } else {
        "".into()
    };
    question.set_print_reason(reason);
    ui.global::<crate::PrintState>().set_open(true);
    true
}

/// What there is to say about the save that was the last answer.
fn why_not_saved(ui: &ViewerWindow) -> slint::SharedString {
    let field = ui.global::<Forms>().get_problem();
    if !ui.get_error_text().is_empty() {
        ui.get_error_text()
    } else if !ui.get_dirty() {
        // It worked after all, and not all of the file could be read.
        if ui.global::<CloseQuestion>().get_unread() {
            ui.get_status()
        } else {
            "".into()
        }
    } else if !field.is_empty() {
        field
    } else if ui.get_rtl() {
        "لم يُحفظ شيء بعد.".into()
    } else {
        "Nothing was saved yet.".into()
    }
}

/// Give up the print job that is out of sight, for good.
fn give_up_print(ui: &ViewerWindow) {
    let question = ui.global::<CloseQuestion>();
    if question.get_keeps_print() {
        question.set_keeps_print(false);
        ui.global::<crate::PrintState>().set_open(true);
        crate::print_window::dismiss(ui);
    }
}

/// The file that is showing closes, and its print job goes with it.
pub(crate) fn file_goes(ui: &ViewerWindow) {
    if ui.global::<CloseQuestion>().get_print_is_here() {
        give_up_print(ui);
    }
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
    /// The person chose to stop writing files, up to the job with this number.
    stops: Cell<Option<u64>>,
    /// The person chose to close without the print job that is held back.
    drops: Cell<bool>,
}

impl CloseGuard {
    /// Wire the question of `ui`. The window asks on its own from here; a caller with more
    /// reasons to stay open replaces the close handler and calls [`CloseGuard::response`].
    pub(crate) fn bind(ui: &ViewerWindow, exports: Arc<Exports>) -> Rc<Self> {
        let guard = Rc::new(Self {
            window: ui.as_weak(),
            discard: Cell::new(false),
            exports,
            stops: Cell::new(None),
            drops: Cell::new(false),
        });
        maktab_kit::install_unsaved! { ui: ui, types: crate }
        let answers = Rc::clone(&guard);
        ui.global::<CloseQuestion>()
            .on_answer(move |answer| answers.answer(answer));
        let cuts = Rc::clone(&guard);
        ui.global::<CloseQuestion>()
            .on_cut_off(move |goes_on| cuts.cut_off(goes_on));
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
                    if bring_print_back(&ui) {
                        return;
                    }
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

    /// Files are being written, and the person did not choose to stop all of them.
    fn writes_on(&self) -> bool {
        let newest = self.exports.newest();
        if newest.is_none() {
            self.stops.set(None);
        }
        newest > self.stops.get()
    }

    /// Ask whether to close over what is being done. Asked to close again, the window asks again:
    /// only the buttons answer.
    fn ask_to_cut_off(&self, ui: &ViewerWindow, what: CloseWaits) {
        let question = ui.global::<CloseQuestion>();
        if question.get_open() {
            // This one is about more. The one about the changes comes after it, if there is a need.
            question.invoke_answer(CloseAnswer::Cancel);
        }
        // The question takes the keyboard, and would drop a word that is not finished.
        crate::composing::finish(ui.window());
        raise(ui);
        let is_new = question.get_waits() != what;
        question.invoke_wait_for(what);
        if is_new && what == CloseWaits::Files {
            question.set_finishing(false);
            report_progress(ui, &self.exports);
            end_with_writing(
                ui.as_weak(),
                Arc::clone(&self.exports),
                self.exports.failures(),
            );
        }
    }

    fn cut_off(&self, goes_on: bool) {
        let Some(ui) = self.window.upgrade() else {
            return;
        };
        let question = ui.global::<CloseQuestion>();
        let what = question.get_waits();
        if what == CloseWaits::None {
            return;
        }
        // The next question, or the end of the window, comes at once.
        question.set_settling(true);
        question.set_waits(CloseWaits::None);
        if what == CloseWaits::Files {
            tracing::debug!(stop = goes_on, "answered close during export");
            question.set_finishing(false);
            self.stops.set(self.exports.newest().filter(|_| goes_on));
            if !goes_on {
                ui.invoke_give_keys_back();
            }
        } else {
            self.drops.set(goes_on);
        }
        if goes_on {
            request_close(&ui);
        }
    }

    pub(crate) fn response(&self) -> CloseRequestResponse {
        let response = self.decide();
        if response == CloseRequestResponse::HideWindow {
            if let Some(ui) = self.window.upgrade() {
                give_up_print(&ui);
            }
            self.exports.stop();
        }
        response
    }

    fn decide(&self) -> CloseRequestResponse {
        // An answer counts for the request that follows it, whatever comes of that.
        let (drops, discards) = (self.drops.take(), self.discard.take());
        let Some(ui) = self.window.upgrade() else {
            return CloseRequestResponse::HideWindow;
        };
        // A window of the system asks for a place or a file. It would go with this one, before a
        // save is done, and a question would come up under it, about work it may be saving.
        let question = ui.global::<CloseQuestion>();
        if question.get_asks_place() > 0 || question.get_asks_file() > 0 {
            self.stops.set(None);
            // Quit from the Dock, or a file window that does not answer: say what is waited for.
            show(&ui);
            ui.set_error_text(FILE_WINDOW_OPEN[usize::from(ui.get_rtl())].into());
            return CloseRequestResponse::KeepWindowShown;
        }
        if discards && !self.writes_on() {
            return CloseRequestResponse::HideWindow;
        }
        // A job on its way to the printer: the print window asks first. So does
        // the window that asks where to save the PDF.
        if crate::print_window::hold_close(&ui) || crate::print_window::busy(&ui) {
            return CloseRequestResponse::KeepWindowShown;
        }
        // Someone who does not see that a job was held back would believe that it was printed.
        if crate::print::is_held(&ui) && !question.get_keeps_print() {
            let state = ui.global::<crate::PrintState>();
            if !drops {
                let is_pdf = state.get_why_not_printed().is_empty();
                let what = if is_pdf {
                    CloseWaits::Pdf
                } else {
                    CloseWaits::Print
                };
                self.ask_to_cut_off(&ui, what);
                return CloseRequestResponse::KeepWindowShown;
            }
            // Only out of sight: the window can still stay.
            question.set_keeps_print(true);
            question.set_print_is_here(true);
            question.set_save_failed(false);
            state.set_open(false);
        }
        // The question must not end up under the print window.
        crate::print_window::dismiss(&ui);
        if ui.global::<Tabs>().get_saves_waiting() > 0 {
            show(&ui);
            save_as::stay_open(&ui);
            return CloseRequestResponse::KeepWindowShown;
        }
        if self.writes_on() {
            self.ask_to_cut_off(&ui, CloseWaits::Files);
            return CloseRequestResponse::KeepWindowShown;
        }
        let stuck = ui.invoke_finish_typing();
        question.set_stuck(stuck);
        if !ui.global::<Markup>().get_question().is_empty() {
            // A change still waits for an answer about a signed file.
            self.stops.set(None);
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
                    self.stops.set(None);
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
        question.set_save_failed(false);
        question.set_open(false);
        let left_out = question.get_unapplied();
        question.set_unapplied(false);
        let tabs = ui.global::<Tabs>();
        let one_tab = tabs.get_closing_tab();
        tabs.set_closing_tab(false);
        match answer {
            CloseAnswer::Cancel => {
                self.stops.set(None);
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
            // Only what was typed or drawn is left out, so the file stays as it is.
            CloseAnswer::Discard if left_out && !one_tab && !has_queue(&ui) && !has_marks(&ui) => {
                ui.invoke_let_typed_go();
                request_close(&ui);
            }
            CloseAnswer::Discard if tabs.get_available() => {
                if !one_tab || tabs.get_items().row_count() == 1 {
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
                // Not every save that stops says why here, and an older line is about something else.
                ui.set_error_text("".into());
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
                    question.set_save_failed(true);
                    self.stops.set(None);
                    question.set_total(0);
                    tabs.invoke_stay();
                    ui.invoke_give_keys_back();
                }
            }
        }
    }
}
