// SPDX-License-Identifier: MPL-2.0
//! Copies of unsaved changes, in case the app or the computer stops, and the way back to them.
//!
//! Each running window has a folder of its own and holds the file beside it locked. A folder whose
//! lock is free belongs to a window that stopped without closing. A copy is made some seconds after
//! a change and goes as soon as the changes are saved or not wanted any more.

use super::{Held, Tab, TabSet};
use crate::{Recover, RecoverAnswer, Session, ViewerWindow};
use slint::{ComponentHandle, Timer, TimerMode};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
use wathaeq_core::{EditSession, Error, Protection};

/// The extension of a copy that could not be read. It stays, and is not offered again.
const UNREAD: &str = "unreadable";
/// How long after a change its copy is made.
const SOON: Duration = Duration::from_secs(5);
/// A copy that takes long is made less often, so that at most this part of the time goes into it.
const SHARE: u32 = 20;
const LISTEN: Duration = Duration::from_millis(500);

/// At least a second for every this many bytes, so that a large file does not wear out the disk.
const BYTES_A_SECOND: u64 = 4 << 20;
/// How often a copy may fail before the person hears of it. Once can be a virus scanner.
const TELL: u32 = 2;

/// The copy that belongs to a tab.
#[derive(Default)]
pub(super) struct Kept {
    number: u64,
    /// What the document was when the copy that is there was made.
    copy: Option<State>,
    /// What it was in the copies that are being made, the oldest first.
    sent: VecDeque<State>,
    /// What it was when no copy was allowed.
    refused: Option<State>,
    failures: u32,
}

impl Kept {
    fn of(number: u64, copy: State) -> Self {
        Self {
            number,
            copy: Some(copy),
            ..Self::default()
        }
    }

    /// There is nothing to do about this state.
    fn has(&self, state: &State) -> bool {
        match self.sent.back() {
            Some(sent) => sent == state,
            None => [&self.copy, &self.refused]
                .into_iter()
                .any(|known| known.as_ref() == Some(state)),
        }
    }
}

/// What became of a copy.
enum Outcome {
    Kept,
    Failed,
    /// It would need a password that is not known.
    Refused,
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
    /// How long to wait after the last copy, in milliseconds.
    rest: Arc<AtomicU64>,
    done: Arc<Mutex<Vec<(u64, Outcome)>>>,
    timer: Timer,
    /// Runs while copies are being made, to hear what became of them.
    listen: Timer,
    /// The session was in use when it changed, so it is looked at right after.
    look: Cell<bool>,
}

/// A copy that a window left.
struct LostFile {
    copy: PathBuf,
    source: PathBuf,
    /// When it was made.
    when: String,
    /// There were later changes that no copy could be made of.
    late: bool,
}

/// What a window that stopped left behind. The lock keeps other windows away from it.
struct Lost {
    folder: PathBuf,
    lock: File,
    files: Vec<LostFile>,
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
    folder.join(format!("{number}.unsaved"))
}

/// The file a copy belongs to is written beside it.
fn source_of(copy: &Path) -> PathBuf {
    copy.with_extension("txt")
}

/// Its presence says that the copy lacks later changes.
fn late_of(copy: &Path) -> PathBuf {
    copy.with_extension("late")
}

/// Write a file so that it is whole or not there at all.
fn write_whole(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<&File>) -> io::Result<()>,
) -> io::Result<()> {
    let part = path.with_extension("part");
    let done = File::create(&part).and_then(|file| {
        let mut out = BufWriter::new(&file);
        write(&mut out)?;
        out.flush()?;
        file.sync_all()
    });
    done.and_then(|()| fs::rename(&part, path))
        .inspect_err(|_| {
            // A disk that is full needs the room.
            let _ = fs::remove_file(&part);
        })
}

fn forget(copy: &Path) {
    // The copy first: a name alone brings nothing back.
    for file in [copy, &late_of(copy), &source_of(copy)] {
        let _ = fs::remove_file(file);
    }
}

fn keep(copy: &Path, session: &EditSession, lock: Option<&Protection>, source: &Path) -> Outcome {
    let written = match session.recovery_copy(lock) {
        Ok(bytes) => {
            let name = source.to_string_lossy();
            write_whole(&source_of(copy), |out| out.write_all(name.as_bytes()))
                .and_then(|()| write_whole(copy, |out| bytes.write_to(out)))
        }
        Err(Error::EncryptionUnsupported(why)) => {
            tracing::info!(%why, "no copy of the unsaved changes can be kept");
            if copy.exists() {
                let _ = write_whole(&late_of(copy), |_| Ok(()));
            }
            return Outcome::Refused;
        }
        Err(err) => Err(io::Error::other(err.to_string())),
    };
    match written {
        Ok(()) => {
            let _ = fs::remove_file(late_of(copy));
            Outcome::Kept
        }
        Err(err) => {
            tracing::warn!(kind = ?err.kind(), "could not keep a copy of the unsaved changes");
            Outcome::Failed
        }
    }
}

fn work(
    folder: &Path,
    jobs: &mpsc::Receiver<Job>,
    rest: &AtomicU64,
    done: &Mutex<Vec<(u64, Outcome)>>,
) {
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
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    keep(&copy, &session, lock.as_deref(), &source)
                }));
                let size = fs::metadata(&copy).map_or(0, |file| file.len());
                let took = start.elapsed() * SHARE;
                let pause = took.max(Duration::from_secs(size / BYTES_A_SECOND));
                let pause = u64::try_from(pause.as_millis()).unwrap_or(u64::MAX);
                rest.store(pause, Ordering::Relaxed);
                done.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((number, outcome.unwrap_or(Outcome::Failed)));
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
        let (rest, done) = (Arc::new(AtomicU64::new(0)), Arc::default());
        let (at, time, tell) = (folder.clone(), Arc::clone(&rest), Arc::clone(&done));
        let writer = std::thread::Builder::new()
            .name("wathaeq-unsaved".into())
            .spawn(move || work(&at, &todo, &time, &tell))?;
        Ok(Self {
            folder,
            lock,
            jobs: Some(jobs),
            writer: Some(writer),
            next: Cell::new(1),
            rest,
            done,
            timer: Timer::default(),
            listen: Timer::default(),
            look: Cell::new(false),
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
        SOON.max(Duration::from_millis(self.rest.load(Ordering::Relaxed)))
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

/// When a copy was made, with the day unless that is today.
fn time_of(copy: &Path) -> String {
    let Ok(made) = fs::metadata(copy).and_then(|file| file.modified()) else {
        return String::new();
    };
    let made = chrono::DateTime::<chrono::Local>::from(made);
    let today = made.date_naive() == chrono::Local::now().date_naive();
    let form = if today { "%H:%M" } else { "%Y-%m-%d %H:%M" };
    made.format(form).to_string()
}

/// What windows left that are not there any more.
fn lost_in(all: &Path) -> Vec<Lost> {
    let Ok(entries) = fs::read_dir(all) else {
        return Vec::new();
    };
    let mut lost = Vec::new();
    for folder in entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let Ok(lock) = hold(&folder) else { continue };
        let mut files: Vec<LostFile> = Vec::new();
        let mut unread = false;
        for copy in fs::read_dir(&folder).into_iter().flatten().flatten() {
            let copy = copy.path();
            unread |= copy.extension().is_some_and(|e| e == UNREAD);
            if copy.extension().is_some_and(|e| e == "unsaved") {
                let source = fs::read_to_string(source_of(&copy)).unwrap_or_default();
                let source = match source.is_empty() {
                    true => PathBuf::from("Document.pdf"),
                    false => PathBuf::from(source),
                };
                files.push(LostFile {
                    source,
                    when: time_of(&copy),
                    late: late_of(&copy).exists(),
                    copy,
                });
            }
        }
        files.sort_by(|a, b| a.copy.cmp(&b.copy));
        let left = Lost {
            folder,
            lock,
            files,
        };
        if !left.files.is_empty() {
            lost.push(left);
        } else if !unread {
            left.remove();
        }
    }
    lost.sort_by(|a, b| a.folder.cmp(&b.folder));
    lost
}

impl Lost {
    /// Delete the copies that were offered, and the folder if that is all it holds.
    fn forget(self) {
        for file in &self.files {
            forget(&file.copy);
        }
        if fs::read_dir(&self.folder).is_ok_and(|mut rest| rest.next().is_none()) {
            self.remove();
        }
    }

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
        let lost = self.recovery.lost.borrow();
        let files: Vec<&LostFile> = lost.iter().flat_map(|l| &l.files).collect();
        let names: Vec<String> = files.iter().map(|f| super::name(&f.source)).collect();
        let ui = win.global::<Recover>();
        ui.set_sure(false);
        let isolated: Vec<String> = names
            .iter()
            .map(|name| format!("\u{2068}{name}\u{2069}"))
            .collect();
        ui.set_names(
            isolated
                .join(if win.get_rtl() { "، " } else { ", " })
                .into(),
        );
        ui.set_when(files.first().map_or("", |f| f.when.as_str()).into());
        ui.set_late(files.iter().any(|f| f.late));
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
            RecoverAnswer::Drop => lost.into_iter().for_each(Lost::forget),
            RecoverAnswer::GetBack => self.get_back(lost, &win),
        }
    }

    fn get_back(self: &Rc<Self>, lost: Vec<Lost>, win: &ViewerWindow) {
        self.drop_question();
        let mut first = None;
        let mut failed = Vec::new();
        let mut late = false;
        for left in lost {
            let mut whole = true;
            for file in &left.files {
                match self.open_copy(&file.copy, &file.source) {
                    Ok(i) => {
                        first = first.or(Some(i));
                        late |= file.late;
                    }
                    Err(err) => {
                        whole = false;
                        tracing::warn!(%err, "a copy of unsaved changes cannot be opened");
                        failed.push(super::name(&file.source));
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
                match (late, win.get_rtl()) {
                    (false, true) => "عادت التغييرات. احفظ الملف لتبقى.",
                    (false, false) => "The changes are back. Save the file to keep them.",
                    (true, true) => "عادت التغييرات إلا آخرها. احفظ الملف لتبقى.",
                    (true, false) => {
                        "The changes are back, but not the latest. Save the file to keep them."
                    }
                }
                .into(),
            );
        }
        if !failed.is_empty() {
            let names = failed.join(if win.get_rtl() { "، " } else { ", " });
            win.set_error_text(
                if win.get_rtl() {
                    format!(
                        "تعذّرت استعادة التغييرات في \u{2068}{names}\u{2069}. \
                         لم تُحذف النسخة، لكن وثائق لن يعرضها مرة أخرى."
                    )
                } else {
                    format!(
                        "The changes to \u{2068}{names}\u{2069} can't be brought back. \
                         The copy is not deleted, but Wathaeq won't offer it again."
                    )
                }
                .into(),
            );
        }
        self.refresh();
    }

    /// Put a copy in a tab that says it is unsaved, in place of the same file without changes.
    fn open_copy(self: &Rc<Self>, copy: &Path, source: &Path) -> Result<usize, String> {
        let bytes = fs::read(copy).map_err(|e| e.to_string())?;
        let opened = Session::from_copy(&bytes, None, self.limits, super::name(source));
        let (held, state) = match opened {
            Ok(session) => {
                let state = state(&session);
                (self.held(source, session), state)
            }
            Err(Error::PasswordRequired) => (Held::Locked(bytes), (0, None)),
            Err(err) => {
                let _ = fs::rename(copy, copy.with_extension(UNREAD));
                return Err(err.to_string());
            }
        };
        let mut tab = Tab::new(source.to_path_buf(), held);
        tab.back_unsaved = matches!(tab.held, Held::Locked(_));
        // From here on it is a copy of this window.
        {
            let store = self.recovery.store.borrow();
            let store = store.as_ref().ok_or("no place to keep it")?;
            let number = store.number();
            let new = copy_of(&store.folder, number);
            // The name is in both places until the copy has moved.
            let _ = fs::copy(source_of(copy), source_of(&new));
            if late_of(copy).exists() {
                let _ = write_whole(&late_of(&new), |_| Ok(()));
            }
            if let Err(err) = fs::rename(copy, &new) {
                forget(&new);
                return Err(err.to_string());
            }
            forget(copy);
            tab.kept = Some(Kept::of(number, state));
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
        let in_use = matches!(&tab.held, Held::Open(open) if open.state.try_borrow().is_err());
        if in_use {
            // It says that it changed before it lets go. Look once it has.
            if !store.look.replace(true) {
                let set = Rc::downgrade(self);
                Timer::single_shot(Duration::ZERO, move || {
                    let Some(set) = set.upgrade() else { return };
                    if let Some(store) = set.recovery.store.borrow().as_ref() {
                        store.look.set(false);
                    }
                    set.edited();
                });
            }
            return;
        }
        let clean = matches!(&tab.held, Held::Open(open) if !open.state.borrow().edit.is_dirty());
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
            Held::Open(open) => {
                let now = state(&open.state.borrow());
                tab.kept.as_ref().is_none_or(|k| !k.has(&now))
            }
            _ => false,
        };
        if needs && !store.timer.running() {
            self.keep_after(store, store.pause());
        }
    }

    fn keep_after(self: &Rc<Self>, store: &Store, pause: Duration) {
        let set = Rc::downgrade(self);
        store.timer.start(TimerMode::SingleShot, pause, move || {
            if let Some(set) = set.upgrade() {
                set.keep_now();
            }
        });
    }

    /// Hear what became of the copies that were being made.
    fn listen(self: &Rc<Self>) {
        let store = self.recovery.store.borrow();
        let Some(store) = store.as_ref() else { return };
        let Ok(mut tabs) = self.tabs.try_borrow_mut() else {
            return;
        };
        let done = std::mem::take(&mut *store.done.lock().unwrap_or_else(PoisonError::into_inner));
        let mut told = None;
        for (number, outcome) in done {
            // A tab that is gone does not ask.
            let Some((tab, kept)) = tabs.iter_mut().find_map(|tab| {
                let kept = tab.kept.as_mut().filter(|k| k.number == number)?;
                Some((&tab.path, kept))
            }) else {
                continue;
            };
            let state = kept.sent.pop_front();
            match outcome {
                Outcome::Kept => {
                    kept.copy = state;
                    kept.refused = None;
                    kept.failures = 0;
                }
                Outcome::Refused => {
                    if kept.refused.is_none() {
                        told = Some((super::name(tab), true));
                    }
                    kept.refused = state;
                }
                Outcome::Failed => {
                    kept.failures += 1;
                    if kept.failures == TELL {
                        told = Some((super::name(tab), false));
                    }
                    let pause = store.pause() * (1 << kept.failures.min(6));
                    if !store.timer.running() {
                        self.keep_after(store, pause);
                    }
                }
            }
        }
        let waits = |tab: &Tab| tab.kept.as_ref().is_some_and(|k| !k.sent.is_empty());
        if !tabs.iter().any(waits) {
            store.listen.stop();
        }
        drop(tabs);
        if let (Some((name, locked)), Some(win)) = (told, self.weak.upgrade()) {
            win.set_error_text(not_kept(&name, locked, win.get_rtl()).into());
        }
    }

    /// The document that is showing, to change it in ways that the window has no button for.
    #[cfg(feature = "test-probe")]
    pub fn session(&self) -> Option<Rc<RefCell<Session>>> {
        match &self.tabs.borrow().get(self.current.get()?)?.held {
            Held::Open(open) => Some(Rc::clone(&open.state)),
            _ => None,
        }
    }

    /// Make a copy of every tab with changes that have none yet, and drop those not needed.
    pub fn keep_now(self: &Rc<Self>) {
        self.listen();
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
            if tab.kept.as_ref().is_some_and(|k| k.has(&state)) {
                continue;
            }
            let kept = tab.kept.get_or_insert_with(|| Kept {
                number: store.number(),
                ..Kept::default()
            });
            let number = kept.number;
            kept.sent.push_back(state);
            store.send(Job::Keep {
                number,
                session: Box::new(session.edit.snapshot()),
                lock: session.lock.clone().map(Box::new),
                source: std::path::absolute(&tab.path).unwrap_or_else(|_| tab.path.clone()),
            });
            if !store.listen.running() {
                let set = Rc::downgrade(self);
                store.listen.start(TimerMode::Repeated, LISTEN, move || {
                    if let Some(set) = set.upgrade() {
                        set.listen();
                    }
                });
            }
        }
    }

    /// A copy got its password, so its tab is one with unsaved changes from here on.
    pub(super) fn came_back(&self, i: usize, session: &Session) {
        if let Some(kept) = &mut self.tabs.borrow_mut()[i].kept {
            kept.copy = Some(state(session));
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
    pub fn finish(self: &Rc<Self>) {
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

/// Why the changes to this file would be lost if the app stopped now.
fn not_kept(name: &str, locked: bool, rtl: bool) -> String {
    match (locked, rtl) {
        (true, false) => format!(
            "“\u{2068}{name}\u{2069}” has pages of another file with a password, so Wathaeq keeps \
             no copy of new changes. Save the file to keep them."
        ),
        (true, true) => format!(
            "في «\u{2068}{name}\u{2069}» صفحات من ملف آخر محمي بكلمة مرور، فلا يحتفظ وثائق بنسخة \
             من التغييرات الجديدة. احفظ الملف لتبقى."
        ),
        (false, false) => format!(
            "Wathaeq can't keep a copy of the unsaved changes to “\u{2068}{name}\u{2069}”. Save the \
             file, in case Wathaeq stops."
        ),
        (false, true) => format!(
            "تعذّر الاحتفاظ بنسخة من التغييرات غير المحفوظة في «\u{2068}{name}\u{2069}». احفظ \
             الملف تحسبًا لتوقف وثائق."
        ),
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
        write_whole(&copy, |out| out.write_all(b"x")).unwrap();
        write_whole(&source_of(&copy), |out| {
            out.write_all("/a/عقد.pdf".as_bytes())
        })
        .unwrap();
        assert!(lost_in(&all).is_empty(), "it is still running");
        // It stops without closing: the lock goes, the files stay.
        let Store {
            folder: at, lock, ..
        } = store;
        drop(lock);
        let lost = lost_in(&all);
        assert_eq!(lost.len(), 1);
        let file = &lost[0].files[0];
        assert_eq!(
            (&file.copy, file.source.as_path()),
            (&copy, Path::new("/a/عقد.pdf"))
        );
        assert!(!file.late && file.when.contains(':'));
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
