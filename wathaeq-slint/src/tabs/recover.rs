// SPDX-License-Identifier: MPL-2.0
//! Copies of unsaved changes, in case the app or the computer stops, and the way back to them.
//!
//! Each running window has a folder of its own and holds the file beside it locked. A folder whose
//! lock is free belongs to a window that stopped without closing. A copy is made some seconds after
//! a change and goes as soon as the changes are saved or not wanted any more.

use super::{Held, Tab, TabSet};
use crate::{read_bounded_local_file, Recover, RecoverAnswer, Session, ViewerWindow};
use slint::{ComponentHandle, Timer, TimerMode};
use std::cell::{Cell, RefCell};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
use wathaeq_core::{EditSession, Error, Protection};

/// How long after a change its copy is made.
const SOON: Duration = Duration::from_secs(5);
/// A copy that takes long is made less often, so that at most this part of the time goes into it.
const SHARE: u32 = 20;

/// The copy that belongs to a tab.
pub(super) struct Kept {
    number: u64,
    /// What the document was when it was made.
    state: State,
}

/// The edits, and the passwords for the saved file.
type State = (u64, Option<Protection>);

fn state(session: &Session) -> State {
    (session.edit.revision(), session.edit.protection().cloned())
}

enum Job {
    Keep {
        number: u64,
        session: Box<EditSession>,
        lock: Option<Box<Protection>>,
        source: PathBuf,
    },
    Forget(u64),
}

/// The copies of this window.
pub(super) struct Store {
    folder: PathBuf,
    lock: File,
    jobs: Option<mpsc::Sender<Job>>,
    writer: Option<JoinHandle<()>>,
    next: Cell<u64>,
    /// How long the last copy took, in milliseconds.
    took: Arc<AtomicU64>,
    timer: Timer,
}

/// What a window that stopped left behind. The lock keeps other windows away from it.
struct Lost {
    folder: PathBuf,
    lock: File,
    files: Vec<(PathBuf, PathBuf)>,
}

#[derive(Default)]
pub(super) struct Recovery {
    store: RefCell<Option<Store>>,
    lost: RefCell<Vec<Lost>>,
}

fn lock_beside(folder: &Path) -> PathBuf {
    folder.with_extension("lock")
}

/// Create or open the lock of a folder, and hold it. An error when another window does.
fn hold(folder: &Path) -> io::Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_beside(folder))?;
    file.try_lock().map_err(|err| match err {
        fs::TryLockError::Error(err) => err,
        fs::TryLockError::WouldBlock => io::ErrorKind::WouldBlock.into(),
    })?;
    Ok(file)
}

fn copy_of(folder: &Path, number: u64) -> PathBuf {
    folder.join(format!("{number}.pdf"))
}

/// The file a copy belongs to is written beside it.
fn source_of(copy: &Path) -> PathBuf {
    copy.with_extension("txt")
}

/// Write a file so that it is whole or not there at all.
fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let part = path.with_extension("part");
    let mut file = File::create(&part)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&part, path)
}

fn forget(copy: &Path) {
    // The copy first: a name alone brings nothing back.
    let _ = fs::remove_file(copy);
    let _ = fs::remove_file(source_of(copy));
}

fn work(folder: &Path, jobs: &mpsc::Receiver<Job>, took: &AtomicU64) {
    while let Ok(job) = jobs.recv() {
        match job {
            Job::Forget(number) => forget(&copy_of(folder, number)),
            Job::Keep {
                number,
                session,
                lock,
                source,
            } => {
                let start = Instant::now();
                let copy = copy_of(folder, number);
                let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    session.recovery_bytes(lock.as_deref())
                }));
                let written = match made {
                    Ok(Ok(bytes)) => {
                        write_whole(&source_of(&copy), source.to_string_lossy().as_bytes())
                            .and_then(|()| write_whole(&copy, &bytes))
                    }
                    Ok(Err(err)) => {
                        tracing::info!(%err, "no copy of the unsaved changes can be kept");
                        Ok(())
                    }
                    Err(_) => Err(io::ErrorKind::Other.into()),
                };
                if let Err(err) = written {
                    tracing::warn!(kind = ?err.kind(), "could not keep a copy of the unsaved changes");
                }
                let time = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
                took.store(time, Ordering::Relaxed);
            }
        }
    }
}

impl Store {
    fn new(all: &Path) -> io::Result<Self> {
        fs::create_dir_all(all)?;
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |t| t.as_nanos());
        let folder = all.join(format!("{now}-{}", std::process::id()));
        // Locked before the folder is there, so nobody takes it for one that was left.
        let lock = hold(&folder)?;
        make_private(&folder)?;
        let (jobs, todo) = mpsc::channel();
        let took = Arc::new(AtomicU64::new(0));
        let (at, time) = (folder.clone(), Arc::clone(&took));
        let writer = std::thread::Builder::new()
            .name("wathaeq-unsaved".into())
            .spawn(move || work(&at, &todo, &time))?;
        Ok(Self {
            folder,
            lock,
            jobs: Some(jobs),
            writer: Some(writer),
            next: Cell::new(1),
            took,
            timer: Timer::default(),
        })
    }

    fn send(&self, job: Job) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(job);
        }
    }

    fn number(&self) -> u64 {
        self.next.replace(self.next.get() + 1)
    }

    fn pause(&self) -> Duration {
        SOON.max(Duration::from_millis(self.took.load(Ordering::Relaxed)) * SHARE)
    }

    /// Finish what is being written, and leave nothing behind when nothing is kept.
    fn close(mut self) {
        self.jobs = None;
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
        let empty = fs::read_dir(&self.folder).is_ok_and(|mut files| files.next().is_none());
        if empty {
            let _ = fs::remove_dir(&self.folder);
            drop(self.lock);
            let _ = fs::remove_file(lock_beside(&self.folder));
        }
    }
}

/// A folder that only this person can read.
fn make_private(folder: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(folder)
    }
    #[cfg(not(unix))]
    fs::create_dir(folder)
}

/// What windows left that are not there any more.
fn lost_in(all: &Path) -> Vec<Lost> {
    let Ok(entries) = fs::read_dir(all) else {
        return Vec::new();
    };
    let mut lost = Vec::new();
    for folder in entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let Ok(lock) = hold(&folder) else { continue };
        let mut files: Vec<(PathBuf, PathBuf)> = Vec::new();
        for copy in fs::read_dir(&folder).into_iter().flatten().flatten() {
            let copy = copy.path();
            if copy.extension().is_some_and(|e| e == "pdf") {
                let source = fs::read_to_string(source_of(&copy)).unwrap_or_default();
                let source = match source.is_empty() {
                    true => PathBuf::from("Document.pdf"),
                    false => PathBuf::from(source),
                };
                files.push((copy, source));
            }
        }
        files.sort();
        let left = Lost {
            folder,
            lock,
            files,
        };
        if left.files.is_empty() {
            left.remove();
        } else {
            lost.push(left);
        }
    }
    lost.sort_by(|a, b| a.folder.cmp(&b.folder));
    lost
}

impl Lost {
    fn remove(self) {
        let _ = fs::remove_dir_all(&self.folder);
        drop(self.lock);
        let _ = fs::remove_file(lock_beside(&self.folder));
    }
}

impl TabSet {
    /// Keep copies of unsaved changes in `folder`, and offer those that are still there from a
    /// window that stopped.
    pub fn keep_unsaved(self: &Rc<Self>, folder: &Path) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        let lost = lost_in(folder);
        match Store::new(folder) {
            Ok(store) => *self.recovery.store.borrow_mut() = Some(store),
            Err(err) => {
                tracing::warn!(kind = ?err.kind(), "unsaved changes cannot be kept");
            }
        }
        let ui = win.global::<Recover>();
        let set = Rc::downgrade(self);
        ui.on_answer(move |answer| {
            if let Some(set) = set.upgrade() {
                set.answer_lost(answer);
            }
        });
        let set = Rc::downgrade(self);
        ui.on_edited(move || {
            if let Some(set) = set.upgrade() {
                set.edited();
            }
        });
        *self.recovery.lost.borrow_mut() = lost;
        self.ask_lost(&win);
    }

    fn ask_lost(&self, win: &ViewerWindow) {
        let names: Vec<String> = self
            .recovery
            .lost
            .borrow()
            .iter()
            .flat_map(|l| l.files.iter().map(|(_, source)| super::name(source)))
            .collect();
        let ui = win.global::<Recover>();
        ui.set_name(names.first().map(String::as_str).unwrap_or_default().into());
        ui.set_count(i32::try_from(names.len()).unwrap_or(i32::MAX));
        ui.set_open(!names.is_empty());
    }

    fn answer_lost(self: &Rc<Self>, answer: RecoverAnswer) {
        // Nothing opens while an update is being installed, so the question waits.
        let Some(win) = self.free_window() else {
            return;
        };
        if !win.global::<Recover>().get_open() {
            return;
        }
        if answer == RecoverAnswer::GetBack && !self.leave() {
            return;
        }
        win.global::<Recover>().set_open(false);
        let lost = self.recovery.lost.take();
        match answer {
            // Asked again the next time.
            RecoverAnswer::Later => {}
            RecoverAnswer::Drop => lost.into_iter().for_each(Lost::remove),
            RecoverAnswer::GetBack => self.get_back(lost, &win),
        }
    }

    fn get_back(self: &Rc<Self>, lost: Vec<Lost>, win: &ViewerWindow) {
        self.drop_question();
        let mut first = None;
        let mut failed = Vec::new();
        for left in lost {
            let mut whole = true;
            for (copy, source) in &left.files {
                match self.open_copy(copy, source) {
                    Ok(i) => first = first.or(Some(i)),
                    Err(err) => {
                        whole = false;
                        tracing::warn!(%err, "a copy of unsaved changes cannot be opened");
                        failed.push(super::name(source));
                    }
                }
            }
            if whole {
                left.remove();
            }
        }
        if let Some(i) = first {
            self.show(i);
            self.edited();
        }
        if first.is_some_and(|i| !self.tabs.borrow()[i].back_unsaved) {
            win.set_status(
                if win.get_rtl() {
                    "عادت التغييرات. احفظ الملف لتبقى."
                } else {
                    "The changes are back. Save the file to keep them."
                }
                .into(),
            );
        }
        if !failed.is_empty() {
            let names = failed.join(if win.get_rtl() { "، " } else { ", " });
            win.set_error_text(
                if win.get_rtl() {
                    format!("تعذّرت استعادة التغييرات في \u{2068}{names}\u{2069}.")
                } else {
                    format!("The changes to \u{2068}{names}\u{2069} can't be brought back.")
                }
                .into(),
            );
        }
        self.refresh();
    }

    /// Put a copy in a tab that says it is unsaved, in place of the same file without changes.
    fn open_copy(self: &Rc<Self>, copy: &Path, source: &Path) -> Result<usize, String> {
        let bytes = read_bounded_local_file(copy, self.limits).map_err(|e| e.to_string())?;
        let opened = Session::open_with_limits(bytes.clone(), self.limits, super::name(source));
        let (held, state) = match opened {
            Ok(mut session) => {
                session.edit.mark_unsaved();
                let state = state(&session);
                (self.held(source, session), state)
            }
            Err(Error::PasswordRequired) => (Held::Locked(bytes), (0, None)),
            Err(err) => return Err(err.to_string()),
        };
        let mut tab = Tab::new(source.to_path_buf(), held);
        tab.back_unsaved = matches!(tab.held, Held::Locked(_));
        // From here on it is a copy of this window.
        {
            let store = self.recovery.store.borrow();
            let store = store.as_ref().ok_or("no place to keep it")?;
            let number = store.number();
            let new = copy_of(&store.folder, number);
            let _ = fs::rename(source_of(copy), source_of(&new));
            fs::rename(copy, &new).map_err(|e| e.to_string())?;
            tab.kept = Some(Kept { number, state });
        }
        let clean = self
            .find(source)
            .filter(|i| !self.tabs.borrow()[*i].unsaved() && !self.tabs.borrow()[*i].back_unsaved);
        let mut tabs = self.tabs.borrow_mut();
        Ok(match clean {
            Some(i) => {
                tabs[i] = tab;
                i
            }
            None => {
                tabs.push(tab);
                tabs.len() - 1
            }
        })
    }

    /// Something was changed, saved or undone in the file that is showing.
    fn edited(self: &Rc<Self>) {
        let store = self.recovery.store.borrow();
        let Some(store) = store.as_ref() else { return };
        let Some(i) = self.current.get() else { return };
        // While a question is answered a tab can be in use.
        let Ok(tabs) = self.tabs.try_borrow() else {
            return;
        };
        let Some(tab) = tabs.get(i) else { return };
        let clean = matches!(&tab.held, Held::Open(open)
            if open.state.try_borrow().is_ok_and(|s| !s.edit.is_dirty()));
        if clean {
            // Saved, or undone: at once, so that nobody is asked about it later.
            self.forget_copy(tab);
            drop(tabs);
            if let Ok(mut tabs) = self.tabs.try_borrow_mut() {
                tabs[i].kept = None;
            }
            return;
        }
        let needs = match &tab.held {
            // The session is in use right now, so look at it when the time comes.
            Held::Open(open) => open.state.try_borrow().map_or(true, |s| {
                tab.kept.as_ref().is_none_or(|k| k.state != state(&s))
            }),
            _ => false,
        };
        if !needs || store.timer.running() {
            return;
        }
        let set = Rc::downgrade(self);
        store
            .timer
            .start(TimerMode::SingleShot, store.pause(), move || {
                if let Some(set) = set.upgrade() {
                    set.keep_now();
                }
            });
    }

    /// Make a copy of every tab with changes that have none yet, and drop those not needed.
    pub fn keep_now(&self) {
        let store = self.recovery.store.borrow();
        let Some(store) = store.as_ref() else { return };
        for tab in self.tabs.borrow_mut().iter_mut() {
            let Held::Open(open) = &tab.held else {
                continue;
            };
            let session = open.state.borrow();
            if !session.edit.is_dirty() {
                if let Some(kept) = tab.kept.take() {
                    store.send(Job::Forget(kept.number));
                }
                continue;
            }
            let state = state(&session);
            if tab.kept.as_ref().is_some_and(|k| k.state == state) {
                continue;
            }
            let number = tab
                .kept
                .as_ref()
                .map_or_else(|| store.number(), |k| k.number);
            tab.kept = Some(Kept { number, state });
            store.send(Job::Keep {
                number,
                session: Box::new(session.edit.snapshot()),
                lock: session.lock.clone().map(Box::new),
                source: std::path::absolute(&tab.path).unwrap_or_else(|_| tab.path.clone()),
            });
        }
    }

    /// A copy got its password, so its tab is one with unsaved changes from here on.
    pub(super) fn came_back(&self, i: usize, session: &mut Session) {
        session.edit.mark_unsaved();
        if let Some(kept) = &mut self.tabs.borrow_mut()[i].kept {
            kept.state = state(session);
        }
    }

    /// The changes of a tab are saved or not wanted. A copy that never got its password was not
    /// seen, so it stays for the next time.
    pub(super) fn forget_copy(&self, tab: &Tab) {
        if tab.back_unsaved {
            return;
        }
        if let (Some(store), Some(kept)) = (self.recovery.store.borrow().as_ref(), &tab.kept) {
            store.send(Job::Forget(kept.number));
        }
    }

    /// The window closed. A file that still has changes was not asked about, as when the person
    /// signs out, so its copy stays for the next time.
    pub fn finish(&self) {
        self.keep_now();
        let Some(store) = self.recovery.store.take() else {
            return;
        };
        store.timer.stop();
        for tab in self.tabs.borrow().iter().filter(|tab| tab.let_go) {
            if let Some(kept) = &tab.kept {
                store.send(Job::Forget(kept.number));
            }
        }
        store.close();
        self.recovery.lost.take();
    }

    /// Stop as when the app is ended from outside, once the last copy is written.
    #[cfg(feature = "test-probe")]
    pub fn stop_at_once(&self) {
        if let Some(mut store) = self.recovery.store.take() {
            store.jobs = None;
            if let Some(writer) = store.writer.take() {
                let _ = writer.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let all =
            std::env::temp_dir().join(format!("wathaeq-unsaved-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&all);
        all
    }

    #[test]
    fn only_what_a_stopped_window_left_is_found() {
        let all = folder("found");
        assert!(lost_in(&all).is_empty());
        let store = Store::new(&all).unwrap();
        let copy = copy_of(&store.folder, 1);
        write_whole(&copy, b"x").unwrap();
        write_whole(&source_of(&copy), "/a/عقد.pdf".as_bytes()).unwrap();
        assert!(lost_in(&all).is_empty(), "it is still running");
        // It stops without closing: the lock goes, the files stay.
        let Store {
            folder: at, lock, ..
        } = store;
        drop(lock);
        let lost = lost_in(&all);
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].files, [(copy, PathBuf::from("/a/عقد.pdf"))]);
        assert!(lost_in(&all).is_empty(), "nobody else is asked meanwhile");
        lost.into_iter().for_each(Lost::remove);
        assert!(!at.exists() && fs::read_dir(&all).unwrap().next().is_none());
        fs::remove_dir_all(all).unwrap();
    }

    #[test]
    fn a_window_that_closes_with_nothing_to_keep_leaves_nothing() {
        let all = folder("closed");
        Store::new(&all).unwrap().close();
        assert!(fs::read_dir(&all).unwrap().next().is_none());
        fs::remove_dir_all(all).unwrap();
    }
}
