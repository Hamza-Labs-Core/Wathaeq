// SPDX-License-Identifier: MPL-2.0
//! Save As: the window asks for a file, and the save that follows goes there. The dialog belongs
//! to the app. A question about a signed file can still come between the choice and the save.

use crate::{drives, Session, TabSet, Tabs, ViewerWindow};
use slint::{ComponentHandle, SharedString, Timer};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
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
    /// The saves that wait for a drive.
    static WAITING: RefCell<Vec<Waiting>> = const { RefCell::new(Vec::new()) };
    static LAST: Cell<u64> = const { Cell::new(0) };
}

struct Waiting {
    session: Weak<RefCell<Session>>,
    later: Later,
}

/// A save with nothing left to ask or to finish, but for the drive of `path`.
#[derive(Clone)]
pub(crate) struct Later {
    pub path: PathBuf,
    pub compact: bool,
    pub decrypt: bool,
    /// The file from Save As.
    pub target: Option<SaveTarget>,
    /// The person was told that this save breaks a signature.
    pub told: bool,
    /// A later save has a higher one. Given when the wait begins.
    pub number: u64,
}

/// Runs such a save in the window that shows the file.
pub(crate) type LateSave = dyn Fn(&ViewerWindow, Later);

fn count(win: &ViewerWindow, by: i32) {
    let tabs = win.global::<Tabs>();
    tabs.set_saves_waiting(tabs.get_saves_waiting() + by);
}

fn drop_waiting(win: &ViewerWindow, needless: impl Fn(&Waiting) -> bool) {
    let gone = WAITING.with_borrow_mut(|all| {
        let before = all.len();
        all.retain(|w| !needless(w));
        before - all.len()
    });
    count(win, -(gone as i32));
}

/// The save with this number wrote the file, so the ones before it that still wait are needless.
/// Only a plain save does not stand for one to a `chosen` file.
pub(crate) fn drop_older(
    win: &ViewerWindow,
    state: &Rc<RefCell<Session>>,
    chosen: bool,
    number: u64,
) {
    let mine = Rc::downgrade(state);
    drop_waiting(win, |w| {
        w.session.ptr_eq(&mine) && w.later.number < number && (chosen || w.later.target.is_none())
    });
}

pub(crate) fn waits(state: &Rc<RefCell<Session>>) -> bool {
    let mine = Rc::downgrade(state);
    WAITING.with_borrow(|all| all.iter().any(|w| w.session.ptr_eq(&mine)))
}

fn waiting_line(win: &ViewerWindow) -> SharedString {
    if win.get_rtl() {
        "لم يستجب القرص بعد، والحفظ ينتظره. يمكنك مواصلة العمل."
    } else {
        "The drive has not answered yet, and saving waits for it. You can go on working."
    }
    .into()
}

fn open_line(win: &ViewerWindow) -> SharedString {
    if win.get_rtl() {
        "ما زال الحفظ ينتظر القرص، ولذلك لم يُغلق شيء. أغلق مرة أخرى بعد انتهاء الحفظ."
    } else {
        "A save still waits for its drive, so nothing was closed. Close again once it is done."
    }
    .into()
}

/// Say why nothing closes now.
pub(crate) fn stay_open(win: &ViewerWindow) {
    win.set_error_text(open_line(win));
}

/// Save once the drive answers, or say so when it is given up. The window goes on until then.
pub(crate) fn wait(win: &ViewerWindow, state: &Rc<RefCell<Session>>, mut later: Later) {
    let session = Rc::downgrade(state);
    let chosen = later.target.is_some();
    let taken = WAITING.with_borrow(|all| {
        let to_it = |w: &Waiting| w.later.target.is_some() && w.later.path == later.path;
        all.iter().any(|w| to_it(w) && !w.session.ptr_eq(&session))
    });
    if chosen && taken {
        let said = if win.get_rtl() {
            "ينتظر ملف آخر في هذه النافذة أن يُحفظ بهذا الاسم. اختر اسمًا آخر."
        } else {
            "Another file in this window is waiting to be saved with this name. Choose another name."
        };
        win.set_error_text(said.into());
        return;
    }
    // Once is enough for the same file. One to another file goes on, because this one can fail.
    drop_waiting(win, |w| {
        w.session.ptr_eq(&session)
            && w.later.path == later.path
            && (chosen || w.later.target.is_none())
    });
    let number = LAST.get() + 1;
    LAST.set(number);
    later.number = number;
    let one = Waiting { session, later };
    WAITING.with_borrow_mut(|all| all.push(one));
    count(win, 1);
    win.set_status(waiting_line(win));
    poll(win.as_weak(), number);
}

fn poll(win: slint::Weak<ViewerWindow>, number: u64) {
    Timer::single_shot(Duration::from_millis(50), move || {
        let at = |all: &Vec<Waiting>| all.iter().position(|w| w.later.number == number);
        let path = WAITING.with_borrow(|all| at(all).map(|i| all[i].later.path.clone()));
        let ui = win.upgrade();
        if ui.is_some() && path.as_ref().is_some_and(|p| drives::is_waited_for(p)) {
            return poll(win, number);
        }
        let one = WAITING.with_borrow_mut(|all| at(all).map(|i| all.remove(i)));
        let Some(ui) = ui else { return };
        if one.is_some() {
            count(&ui, -1);
        }
        // The lines about the wait are no longer true.
        if ui.global::<Tabs>().get_saves_waiting() == 0 {
            if ui.get_status() == waiting_line(&ui) {
                ui.set_status("".into());
            }
            if ui.get_error_text() == open_line(&ui) {
                ui.set_error_text("".into());
            }
        }
        // Otherwise a later save stands for it.
        let Some(one) = one else { return };
        // Only there while the file is showing.
        let session = one.session.upgrade();
        let save = session.and_then(|s| s.borrow().late_save.as_ref()?.upgrade());
        match save.filter(|_| !ui.get_update_installing()) {
            Some(save) => save(&ui, one.later),
            None => nothing_saved(&ui),
        }
    });
}

/// The drive can say now whether the chosen file is there. Nobody agreed to replace it. False when it is there. Then the window says so.
pub(crate) fn is_free(win: &ViewerWindow, target: &SaveTarget) -> bool {
    // A drive that still says nothing is what the save complains about.
    let answers = target.new && drives::answers(&target.path, drives::PATIENT);
    if !answers || drives::at(&target.path).is_err() {
        return true;
    }
    let said = if win.get_rtl() {
        "يوجد ملف بهذا الاسم، ولم يُستبدل. لاستبداله أو لاختيار اسم آخر، استخدم «حفظ باسم» مرة أخرى."
    } else {
        "There is a file with this name, and it was not replaced. To replace it or choose another name, use Save As again."
    };
    win.set_error_text(said.into());
    false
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
        if self.showing().is_none_or(|(path, _)| path != from) {
            return nothing_saved(&win);
        }
        // While the drive has not answered nobody knows whether the file is there. The save waits
        // then, and looks again.
        let new = drives::keeps_waiting(&to)
            || !drives::answers(&to, drives::PATIENT)
            || to.symlink_metadata().is_err();
        CHOSEN.set(Some(SaveTarget { path: to, new }));
        save(&win);
        CHOSEN.set(None);
    }

    /// The file that is showing, and the name to offer for it: its own once it was saved, and
    /// otherwise one that keeps the original apart.
    pub fn name_to_save(&self) -> Option<(PathBuf, PathBuf)> {
        let (path, _) = self.showing()?;
        if self.untitled() {
            return Some((path.clone(), PathBuf::from(crate::tabs::name(&path))));
        }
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
