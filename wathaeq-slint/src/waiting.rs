// SPDX-License-Identifier: MPL-2.0
//! Waiting for a drive beside the window, for files that are opened, inserted or put on the merge
//! list. A line in the window says so until the drive answers, somebody cancels, or it is given up.

use crate::{drives, ViewerWindow, Waiting};
use slint::{ComponentHandle, Timer};
use std::cell::{Cell, RefCell};
use std::path::{Component, Path, PathBuf, Prefix};
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{Receiver, TryRecvError},
    Arc,
};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq)]
enum State {
    Waiting,
    /// The files were read, but something in the window comes first.
    Ready,
    /// Answered, cancelled or given up.
    Over,
}

pub(crate) struct Wait {
    win: slint::Weak<ViewerWindow>,
    paths: Vec<PathBuf>,
    /// The drive is given up then.
    until: Cell<Instant>,
    /// How often the drive had been heard of the last time.
    heard: Cell<u64>,
    /// Its time was over and no answer was there. After the computer slept, the time of all waits is
    /// over at once, though some answers have come.
    late: Cell<bool>,
    state: Cell<State>,
}

thread_local! {
    static ALL: RefCell<Vec<Rc<Wait>>> = const { RefCell::new(Vec::new()) };
}

/// What is heard of a drive while its files are waited for.
#[derive(Default)]
pub(crate) struct Progress {
    steps: AtomicU64,
    working: AtomicBool,
}

impl Progress {
    /// The drive answered, or a part of a file arrived.
    pub(crate) fn step(&self) {
        self.steps.fetch_add(1, Ordering::SeqCst);
    }

    /// Something that needs no drive begins or ends. It can take any time.
    pub(crate) fn work(&self, on: bool) {
        self.working.store(on, Ordering::SeqCst);
    }
}

/// What a wait needs besides the files.
pub(crate) struct Answer<T> {
    pub from: Receiver<T>,
    /// Taken when nothing is ever sent.
    pub lost: T,
    /// Files that wait for the same drive have the same.
    pub progress: Arc<Progress>,
}

/// Call `then` once there is an answer. It says itself when the wait is over. Nothing more happens
/// when the wait is stopped, the drive is given up, or `unwanted` says so.
pub(crate) fn start<T: 'static>(
    win: &ViewerWindow,
    paths: Vec<PathBuf>,
    answer: Answer<T>,
    unwanted: impl Fn() -> bool + 'static,
    then: impl FnOnce(&Rc<Wait>, T) + 'static,
) -> Rc<Wait> {
    let wait = Rc::new(Wait {
        win: win.as_weak(),
        paths,
        until: Cell::new(Instant::now() + drives::PATIENT),
        heard: Cell::new(0),
        late: Cell::new(false),
        state: Cell::new(State::Waiting),
    });
    ALL.with_borrow_mut(|all| all.push(Rc::clone(&wait)));
    show(win);
    poll(Rc::clone(&wait), answer, unwanted, then);
    wait
}

fn poll<T: 'static>(
    wait: Rc<Wait>,
    answer: Answer<T>,
    unwanted: impl Fn() -> bool + 'static,
    then: impl FnOnce(&Rc<Wait>, T) + 'static,
) {
    Timer::single_shot(Duration::from_millis(50), move || {
        let win = wait.win.upgrade();
        if win.is_none() || unwanted() {
            wait.stop();
        }
        let Some(win) = win.filter(|_| !wait.is_over()) else {
            return;
        };
        match answer.from.try_recv() {
            Ok(said) => then(&wait, said),
            Err(TryRecvError::Disconnected) => then(&wait, answer.lost),
            Err(TryRecvError::Empty) => {
                // The time counts from the last sign of life.
                let steps = answer.progress.steps.load(Ordering::SeqCst);
                let working = answer.progress.working.load(Ordering::SeqCst);
                if wait.heard.replace(steps) != steps || working {
                    wait.until.set(Instant::now() + drives::PATIENT);
                    wait.late.set(false);
                }
                // Looked for once more, and the other waits look too meanwhile.
                if wait.until.get() <= Instant::now() && wait.late.replace(true) {
                    give_up(&win);
                } else {
                    poll(wait, answer, unwanted, then);
                }
            }
        }
    });
}

impl Wait {
    pub(crate) fn window(&self) -> Option<ViewerWindow> {
        self.win.upgrade()
    }

    pub(crate) fn is_over(&self) -> bool {
        self.state.get() == State::Over
    }

    /// The files were read and have to wait a little longer.
    pub(crate) fn hold(&self) {
        if self.state.replace(State::Ready) != State::Ready {
            self.show();
        }
    }

    /// It came to an end, or nobody wants the files any more.
    pub(crate) fn stop(&self) {
        self.state.set(State::Over);
        self.show();
    }

    fn show(&self) {
        ALL.with_borrow_mut(|all| all.retain(|wait| !wait.is_over()));
        if let Some(win) = self.win.upgrade() {
            show(&win);
        }
    }
}

/// The waits of this window that are in this state.
fn of(win: &ViewerWindow, state: State) -> Vec<Rc<Wait>> {
    let here = |wait: &&Rc<Wait>| {
        let its = wait.win.upgrade();
        wait.state.get() == state && its.is_some_and(|its| std::ptr::eq(its.window(), win.window()))
    };
    ALL.with_borrow(|all| all.iter().filter(here).cloned().collect())
}

/// Whether files are still to come in this window.
pub(crate) fn has_files(win: &ViewerWindow) -> bool {
    let states = [State::Waiting, State::Ready];
    states.iter().any(|state| !of(win, *state).is_empty())
}

/// Whether an update has to wait. It would close the window, and the files would be missing.
pub(crate) fn holds_update(win: &ViewerWindow) -> bool {
    let waits = has_files(win);
    if waits {
        win.set_status(
            if win.get_rtl() {
                "ينتظر التحديث ملفات لم تُضف بعد. ألغِ انتظارها للتحديث الآن."
            } else {
                "The update waits for files that are still to come. Cancel them to update now."
            }
            .into(),
        );
    }
    waits
}

/// Let the window cancel what it waits for.
pub(crate) fn bind(win: &ViewerWindow) {
    let weak = win.as_weak();
    win.global::<Waiting>().on_cancel(move || {
        let Some(win) = weak.upgrade() else { return };
        for state in [State::Waiting, State::Ready] {
            of(&win, state).iter().for_each(|wait| wait.stop());
        }
    });
}

/// The drive of a file as people know it.
pub(crate) fn drive(path: &Path) -> Option<String> {
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        return match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                Some(format!("{}:", char::from(letter)))
            }
            Prefix::UNC(host, share) | Prefix::VerbatimUNC(host, share) => Some(format!(
                "\\\\{}\\{}",
                host.to_string_lossy(),
                share.to_string_lossy()
            )),
            _ => None,
        };
    }
    // How deep the names of the drives are.
    let places = [
        ("/Volumes", 0),
        ("/mnt", 0),
        ("/media", 1),
        ("/run/media", 1),
    ];
    places.iter().find_map(|(place, deep)| {
        let name = path.strip_prefix(place).ok()?.components().nth(*deep)?;
        Some(name.as_os_str().to_string_lossy().into_owned())
    })
}

fn name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    format!("\u{2068}{}\u{2069}", name.to_string_lossy())
}

fn paths(waits: &[Rc<Wait>]) -> Vec<&Path> {
    let paths = waits.iter().flat_map(|wait| &wait.paths);
    paths.map(PathBuf::as_path).collect()
}

fn show(win: &ViewerWindow) {
    let rtl = win.get_rtl();
    let (waiting, ready) = (of(win, State::Waiting), of(win, State::Ready));
    let text = match (&paths(&waiting)[..], &paths(&ready)[..]) {
        ([], []) => String::new(),
        ([], [one]) if rtl => format!("{} جاهز، وسيُضاف عندما تنتهي مما تفعله.", name(one)),
        ([], [one]) => format!(
            "{} is ready. It is added when you finish what you are doing.",
            name(one)
        ),
        ([], many) if rtl => format!(
            "الملفات جاهزة ({})، وستُضاف عندما تنتهي مما تفعله.",
            many.len()
        ),
        ([], many) => format!(
            "{} files are ready. They are added when you finish what you are doing.",
            many.len()
        ),
        (files, _) => {
            let at =
                drive(files[0]).filter(|at| files.iter().all(|f| drive(f).as_ref() == Some(at)));
            let at = at.map(|at| format!("\u{2068}{at}\u{2069}"));
            match (files, at, rtl) {
                ([one], Some(at), false) => format!("Waiting for {} on {at}…", name(one)),
                ([one], Some(at), true) => format!("بانتظار {} على {at}…", name(one)),
                ([one], None, false) => format!("Waiting for {}…", name(one)),
                ([one], None, true) => format!("بانتظار {}…", name(one)),
                (many, Some(at), false) => format!("Waiting for {} files on {at}…", many.len()),
                (many, Some(at), true) => format!("بانتظار الملفات ({}) على {at}…", many.len()),
                (many, None, false) => format!("Waiting for {} files…", many.len()),
                (many, None, true) => format!("بانتظار الملفات ({})…", many.len()),
            }
        }
    };
    win.global::<Waiting>().set_text(text.into());
}

/// These drives say nothing. What they say later is not wanted any more.
fn give_up(win: &ViewerWindow) {
    let now = Instant::now();
    let mut late = of(win, State::Waiting);
    late.retain(|wait| wait.late.get() && wait.until.get() <= now);
    late.iter().for_each(|wait| wait.stop());
    let said = match (&paths(&late)[..], win.get_rtl()) {
        ([], _) => return,
        ([one], false) => format!("{}: The drive does not answer. Try again later.", name(one)),
        ([one], true) => format!("{}: القرص لا يستجيب. حاول من جديد لاحقًا.", name(one)),
        (many, false) => format!(
            "The drive does not answer. Files that were not read: {}. Try again later.",
            many.len()
        ),
        (many, true) => format!(
            "القرص لا يستجيب. عدد الملفات التي لم تُقرأ: {}. حاول من جديد لاحقًا.",
            many.len()
        ),
    };
    // What is wrong with other files stays.
    let before = win.get_error_text();
    let said = if before.is_empty() {
        said
    } else {
        format!("{before}\n{said}")
    };
    win.set_error_text(said.into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drives_have_the_names_people_know() {
        let named = |path: &str| drive(Path::new(path));
        if cfg!(windows) {
            assert_eq!(named(r"D:\a\b.pdf").as_deref(), Some("D:"));
            assert_eq!(named(r"\\nas\files\b.pdf").as_deref(), Some(r"\\nas\files"));
        } else {
            assert_eq!(named("/Volumes/Backup/b.pdf").as_deref(), Some("Backup"));
            assert_eq!(named("/media/me/Stick/a/b.pdf").as_deref(), Some("Stick"));
            assert_eq!(named("/home/me/b.pdf"), None);
        }
        assert_eq!(named("b.pdf"), None);
    }
}
