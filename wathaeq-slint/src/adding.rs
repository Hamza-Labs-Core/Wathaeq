// SPDX-License-Identifier: MPL-2.0
//! Files on their way between the pages or onto the merge list. They are read beside the window,
//! because their drive can take long to answer, and the window goes on meanwhile.

use crate::{
    drives,
    files::{about, asking},
    tabs::SOON,
    waiting::{self, Answer, Progress, Wait},
    Bookmarks, Forms, Markup, MergeQueueItem, Session, Typing, ViewerWindow, Waiting, Writing,
};
use slint::{ComponentHandle, SharedString, Timer};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, RecvTimeoutError},
    Arc,
};
use std::time::Duration;
use wathaeq_core::{Error, Limits};

/// Where files go.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Target {
    MergeList,
    /// In front of this page.
    Page(usize),
    /// Replace the selection captured when the read started.
    Replace,
    /// The pages changed, so the place is not known any more.
    Lost,
    /// The document was closed, so nothing is missing.
    Closed,
}

/// Files that were chosen for a document and are not there yet.
pub(crate) struct Adding {
    pub targets: Vec<usize>,
    pub paths: Vec<PathBuf>,
    pub range: SharedString,
    pub to: Cell<Target>,
    /// Higher for files that were chosen later.
    pub number: u64,
    /// Set once their drive is waited for.
    wait: RefCell<Option<Weak<Wait>>>,
}

impl Adding {
    /// Cancelled or given up, though a slow drive may still be reading them.
    fn is_over(&self) -> bool {
        let wait = self.wait.borrow();
        let wait = wait.as_ref();
        wait.is_some_and(|wait| wait.upgrade().is_none_or(|wait| wait.is_over()))
    }
}

/// Pages that came into a document.
pub(crate) struct Added {
    /// The document right after that.
    pub revision: u64,
    pub at: usize,
    pub count: usize,
    pub number: u64,
}

/// What still comes into a document.
#[derive(Default)]
pub(crate) struct Coming {
    all: Vec<Weak<Adding>>,
    last: u64,
}

impl Coming {
    fn iter(&self) -> impl Iterator<Item = Rc<Adding>> + '_ {
        self.all.iter().filter_map(Weak::upgrade)
    }

    /// The same files that go to the same place count once.
    fn add(
        &mut self,
        paths: Vec<PathBuf>,
        range: SharedString,
        to: Target,
        targets: Vec<usize>,
    ) -> Option<Rc<Adding>> {
        self.all.retain(|adding| adding.strong_count() > 0);
        if self.iter().any(|a| {
            !a.is_over()
                && a.paths == paths
                && a.range == range
                && a.to.get() == to
                && a.targets == targets
        }) {
            return None;
        }
        self.last += 1;
        let adding = Rc::new(Adding {
            targets,
            paths,
            range,
            to: Cell::new(to),
            number: self.last,
            wait: RefCell::default(),
        });
        self.all.push(Rc::downgrade(&adding));
        Some(adding)
    }

    /// The document goes, and its files with it.
    pub(crate) fn close(&self) {
        self.iter().for_each(|adding| adding.to.set(Target::Closed));
    }

    /// Each place moves along with its page. At the same place, files stay in the order in which
    /// they were chosen, whichever drive answers first.
    pub(crate) fn pages_changed(&self, added: Option<&Added>) {
        for adding in self.iter() {
            if adding.to.get() == Target::Replace {
                adding.to.set(Target::Lost);
                continue;
            }
            let Target::Page(at) = adding.to.get() else {
                continue;
            };
            adding.to.set(match added {
                None => Target::Lost,
                Some(new) if at > new.at || at == new.at && adding.number > new.number => {
                    Target::Page(at + new.count)
                }
                Some(_) => Target::Page(at),
            });
        }
    }
}

pub(crate) type Read = Result<Vec<MergeQueueItem>, String>;
/// Puts what was read in its place, in the window that shows the document.
pub(crate) type TakeIn = dyn Fn(&ViewerWindow, &Adding, Read);

/// Read every file, or say which one cannot be read.
fn read(paths: &[PathBuf], range: &str, limits: Limits, progress: &Progress) -> Read {
    let said = |path: &Path, err: Error| match paths {
        [_] => err.to_string(),
        _ => about(path, err),
    };
    // As much as the merge list takes.
    let most = limits.max_input_bytes.saturating_mul(4);
    let mut total = 0_usize;
    let mut items = Vec::new();
    for path in paths {
        progress.work(false);
        // Reading the file says what is wrong with it.
        let _ = drives::at(path);
        progress.step();
        let item = MergeQueueItem::read(path, range, limits, progress);
        let item = item.map_err(|err| said(path, err))?;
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

/// Said when the place is gone.
pub(crate) fn pages_changed(rtl: bool) -> &'static str {
    if rtl {
        "لم يُضف شيء لأن المستند تغيّر قبل أن يستجيب القرص. أضف الملفات من جديد."
    } else {
        "Nothing was added, because the document changed before the drive answered. Add the files again."
    }
}

/// Finish what is being typed on a page before others come. When that is not possible, the window
/// says what is wrong with the words, and this says what became of the files.
pub(crate) fn make_way(win: &ViewerWindow) -> bool {
    let free = crate::writing::make_way(win);
    if !free {
        win.set_status(
            if win.get_rtl() {
                "لم تُضف الملفات. أنهِ النص الذي تكتبه على الصفحة أولًا."
            } else {
                "The files were not added. Finish the text on the page first."
            }
            .into(),
        );
    }
    free
}

/// Read the files and hand them to `take_in`, at once when their drive answers soon.
pub(crate) fn start(
    win: &ViewerWindow,
    state: &Rc<RefCell<Session>>,
    installing: &Arc<AtomicBool>,
    take_in: &TakeIn,
    (paths, range, to): (Vec<PathBuf>, SharedString, Target),
) {
    let (limits, adding) = {
        let mut session = state.borrow_mut();
        let limits = session.edit.limits();
        let targets = if to == Target::Replace {
            session.selected_organizer_pages()
        } else {
            Vec::new()
        };
        (limits, session.coming.add(paths, range, to, targets))
    };
    // They are waited for already, and the window says so.
    let Some(adding) = adding else { return };
    let (tx, from) = mpsc::channel();
    let (paths, range) = (adding.paths.clone(), adding.range.to_string());
    let progress = Arc::<Progress>::default();
    let sign = Arc::clone(&progress);
    // Without a thread nothing is sent, and then the files could not be read.
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = tx.send(read(&paths, &range, limits, &sign));
    });
    let lost = not_read(win.get_rtl());
    match from.recv_timeout(SOON) {
        Ok(read) => return take_in(win, &adding, read),
        Err(RecvTimeoutError::Disconnected) => return take_in(win, &adding, lost),
        Err(RecvTimeoutError::Timeout) => {}
    }
    let session = Rc::downgrade(state);
    let closed = Rc::clone(&adding);
    let installing = Arc::clone(installing);
    let answer = Answer {
        from,
        lost,
        progress,
    };
    let its = Rc::clone(&adding);
    let wait = waiting::start(
        win,
        adding.paths.clone(),
        answer,
        move || closed.to.get() == Target::Closed,
        move |wait, read| came(Rc::clone(wait), session, installing, adding, read),
    );
    its.wait.replace(Some(Rc::downgrade(&wait)));
}

enum Now {
    Add(Rc<TakeIn>),
    /// Something else comes first.
    Wait,
    Drop,
    Refuse(&'static str),
}

/// Someone is doing something that would be cut off, or go to another page, when the pages change.
fn is_busy(win: &ViewerWindow) -> bool {
    // The next press on a page marks something there.
    win.global::<Markup>().get_tool() != 0
        || win.global::<Writing>().get_open()
        || win.global::<Bookmarks>().get_editing() >= 0
        || win.global::<Forms>().get_focused() >= 0
        // The text of a comment.
        || win.global::<Typing>().get_place() == 2
}

fn now(
    win: &ViewerWindow,
    session: &Weak<RefCell<Session>>,
    installing: &AtomicBool,
    to: Target,
) -> Now {
    // An update that is being installed can fail, and then everything goes on.
    // So can a window whose question about unsaved changes is still open.
    if installing.load(Ordering::SeqCst) || crate::close::settles(win) {
        return Now::Wait;
    }
    let Some(session) = session.upgrade() else {
        return Now::Drop;
    };
    let session = session.borrow();
    let rtl = win.get_rtl();
    // Only there while the document is showing.
    let Some(take_in) = session.take_in.as_ref().and_then(Weak::upgrade) else {
        return Now::Refuse(if rtl {
            "لم يُضف شيء لأن المستند لم يعد معروضًا عندما استجاب القرص. ارجع إليه وأضف الملفات من جديد."
        } else {
            "Nothing was added, because the document was no longer showing when the drive answered. Go back to it and add the files again."
        });
    };
    match to {
        // It changes no page.
        Target::MergeList => return Now::Add(take_in),
        Target::Lost => return Now::Refuse(pages_changed(rtl)),
        Target::Closed => return Now::Drop,
        Target::Page(_) | Target::Replace => {}
    }
    // What the pointer began on a page ends there, and can leave a mark.
    if win.global::<Waiting>().get_held() {
        return Now::Wait;
    }
    if session.has_marks_to_black_out() {
        return Now::Refuse(if rtl {
            "لم يُضف شيء لأن في المستند مواضع محددة للحجب. احجبها أو أزل تحديدها، ثم أضف الملفات من جديد."
        } else {
            "Nothing was added, because places are marked to black out. Black them out or clear the marks, then add the files again."
        });
    }
    if asking(win) || is_busy(win) {
        return Now::Wait;
    }
    Now::Add(take_in)
}

/// The files were read after a while. They are added when the same document still shows and their
/// place is known.
fn came(
    wait: Rc<Wait>,
    session: Weak<RefCell<Session>>,
    installing: Arc<AtomicBool>,
    adding: Rc<Adding>,
    read: Read,
) {
    let Some(win) = wait.window().filter(|_| !wait.is_over()) else {
        return;
    };
    let now = now(&win, &session, &installing, adding.to.get());
    if let Now::Wait = now {
        wait.hold();
        let again = move || came(wait, session, installing, adding, read);
        return Timer::single_shot(Duration::from_millis(200), again);
    }
    wait.stop();
    match now {
        Now::Add(take_in) => take_in(&win, &adding, read),
        Now::Refuse(why) => win.set_error_text(why.into()),
        Now::Wait | Now::Drop => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_move_with_their_pages_and_files_keep_their_order() {
        let mut coming = Coming::default();
        let mut add = |name: &str, to| coming.add(vec![name.into()], "".into(), to, vec![]);
        let first = add("a.pdf", Target::Page(2)).unwrap();
        assert!(add("a.pdf", Target::Page(2)).is_none(), "the same again");
        let second = add("b.pdf", Target::Page(2)).unwrap();
        let before = add("c.pdf", Target::Page(1)).unwrap();
        let list = add("a.pdf", Target::MergeList).unwrap();
        let replace = add("new.pdf", Target::Replace).unwrap();
        // The second one comes first, with three pages.
        let new = Added {
            revision: 0,
            at: 2,
            count: 3,
            number: second.number,
        };
        coming.pages_changed(Some(&new));
        assert!(replace.to.get() == Target::Lost);
        assert!(first.to.get() == Target::Page(2) && before.to.get() == Target::Page(1));
        let new = Added {
            number: first.number,
            count: 1,
            ..new
        };
        second.to.set(Target::Page(2));
        coming.pages_changed(Some(&new));
        assert!(second.to.get() == Target::Page(3));
        // Files that were cancelled can be chosen again at once.
        first.wait.replace(Some(Weak::new()));
        let to = first.to.get();
        assert!(coming
            .add(vec!["a.pdf".into()], "".into(), to, vec![])
            .is_some());
        coming.pages_changed(None);
        assert!(first.to.get() == Target::Lost && list.to.get() == Target::MergeList);
    }
}
