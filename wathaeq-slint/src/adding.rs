// SPDX-License-Identifier: MPL-2.0
//! Files on their way between the pages or onto the merge list. They are read beside the window,
//! because their drive can take long to answer, and the window goes on meanwhile.

use crate::{
    drives,
    files::{about, asking},
    tabs::{opening, SOON},
    Comparing, MergeQueueItem, Session, ViewerWindow, Writing,
};
use slint::{ComponentHandle, SharedString, Timer};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError, TryRecvError},
    Arc,
};
use std::time::Duration;
use wathaeq_core::{Error, Limits};

pub(crate) struct Adding {
    pub paths: Vec<PathBuf>,
    pub range: SharedString,
    /// In front of this page, or on the merge list.
    pub at: Option<usize>,
}

pub(crate) type Read = Result<Vec<MergeQueueItem>, String>;
/// Puts what was read in its place, in the window that shows the document.
pub(crate) type TakeIn = dyn Fn(&ViewerWindow, Adding, Read);

struct Waiting {
    win: slint::Weak<ViewerWindow>,
    session: Weak<RefCell<Session>>,
    installing: Arc<AtomicBool>,
    /// The state of the document when the files were chosen.
    revision: u64,
    said: SharedString,
    adding: Adding,
}

/// Read every file, or say which one cannot be read.
fn read(paths: &[PathBuf], range: &str, limits: Limits) -> Read {
    let said = |path: &Path, err: Error| match paths {
        [_] => err.to_string(),
        _ => about(path, err),
    };
    // As much as the merge list takes.
    let most = limits.max_input_bytes.saturating_mul(4);
    let mut total = 0_usize;
    let mut items = Vec::new();
    for path in paths {
        // Reading the file says what is wrong with it.
        let _ = drives::at(path);
        let item = MergeQueueItem::read(path, range, limits).map_err(|err| said(path, err))?;
        total = total.saturating_add(item.bytes.len());
        if total > most {
            let err = Error::BudgetExceeded("the files are too large together".into());
            return Err(said(path, err));
        }
        items.push(item);
    }
    Ok(items)
}

fn not_read(rtl: bool) -> Read {
    Err(if rtl {
        "تعذّرت قراءة الملفات."
    } else {
        "The files could not be read."
    }
    .into())
}

/// Read the files and hand them to `take_in`, at once when their drive answers soon.
pub(crate) fn start(
    win: &ViewerWindow,
    state: &Rc<RefCell<Session>>,
    installing: &Arc<AtomicBool>,
    take_in: &TakeIn,
    adding: Adding,
) {
    let (limits, revision) = {
        let session = state.borrow();
        (session.edit.limits(), session.edit.revision())
    };
    let (tx, answer) = mpsc::channel();
    let (paths, range) = (adding.paths.clone(), adding.range.to_string());
    // Without a thread nothing is sent, and then the files could not be read.
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = tx.send(read(&paths, &range, limits));
    });
    match answer.recv_timeout(SOON) {
        Ok(read) => return take_in(win, adding, read),
        Err(RecvTimeoutError::Disconnected) => {
            return take_in(win, adding, not_read(win.get_rtl()));
        }
        Err(RecvTimeoutError::Timeout) => {}
    }
    let first = adding.paths.first().map_or(Path::new(""), PathBuf::as_path);
    let said = SharedString::from(opening(first, win.get_rtl()));
    win.set_status(said.clone());
    let waiting = Waiting {
        win: win.as_weak(),
        session: Rc::downgrade(state),
        installing: Arc::clone(installing),
        revision,
        said,
        adding,
    };
    later(waiting, answer);
}

fn later(waiting: Waiting, answer: Receiver<Read>) {
    Timer::single_shot(Duration::from_millis(50), move || {
        let Some(win) = waiting.win.upgrade() else {
            return;
        };
        match answer.try_recv() {
            Ok(read) => came(waiting, read),
            Err(TryRecvError::Empty) => later(waiting, answer),
            Err(TryRecvError::Disconnected) => came(waiting, not_read(win.get_rtl())),
        }
    });
}

enum Now {
    Add(Rc<TakeIn>),
    /// Something has to be answered first.
    Wait,
    /// The document does not show any more.
    Gone,
    /// Its pages can be others by now.
    Changed,
}

fn now(win: &ViewerWindow, waiting: &Waiting) -> Now {
    // An update that is being installed can fail, and then everything goes on.
    if waiting.installing.load(Ordering::SeqCst) {
        return Now::Wait;
    }
    let Some(session) = waiting.session.upgrade() else {
        return Now::Gone;
    };
    let session = session.borrow();
    // Only there while the document is showing.
    let Some(take_in) = session.take_in.as_ref().and_then(Weak::upgrade) else {
        return Now::Gone;
    };
    // The merge list changes no page.
    if waiting.adding.at.is_none() {
        return Now::Add(take_in);
    }
    if win.global::<Comparing>().get_open() {
        return Now::Gone;
    }
    if asking(win) {
        return Now::Wait;
    }
    // Nobody is interrupted in the middle of a word.
    if session.edit.revision() != waiting.revision || win.global::<Writing>().get_open() {
        return Now::Changed;
    }
    Now::Add(take_in)
}

/// The files were read after a while. They are added when the same document still shows and is as
/// it was.
fn came(waiting: Waiting, read: Read) {
    let Some(win) = waiting.win.upgrade() else {
        return;
    };
    let now = now(&win, &waiting);
    if let Now::Wait = now {
        let again = move || came(waiting, read);
        return Timer::single_shot(Duration::from_millis(200), again);
    }
    if win.get_status() == waiting.said {
        win.set_status("".into());
    }
    let said = match (now, win.get_rtl()) {
        (Now::Add(take_in), _) => return take_in(&win, waiting.adding, read),
        (Now::Changed, false) => "Nothing was added, because the document changed before the drive answered. Add the files again.",
        (Now::Changed, true) => "لم يُضف شيء لأن المستند تغيّر قبل أن يستجيب القرص. أضف الملفات من جديد.",
        (_, false) => "Nothing was added, because the document was no longer showing when the drive answered. Go back to it and add the files again.",
        (_, true) => "لم يُضف شيء لأن المستند لم يعد معروضًا عندما استجاب القرص. ارجع إليه وأضف الملفات من جديد.",
    };
    win.set_error_text(said.into());
}
