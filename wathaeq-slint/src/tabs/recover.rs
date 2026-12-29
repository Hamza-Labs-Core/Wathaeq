// SPDX-License-Identifier: MPL-2.0
//! Copies of unsaved changes, in case the app or the computer stops, and the way back to them.
//!
//! Each running window has a folder of its own and holds the file beside it locked. A folder whose
//! lock is free belongs to a window that stopped without closing. A copy is made some seconds after
//! a change and goes as soon as the changes are saved or not wanted any more.

use super::{Held, Tab, TabSet};
use crate::{markup::Action, CloseQuestion, Markup, Recover, RecoverAnswer, Session, ViewerWindow};
use slint::{ComponentHandle, Timer, TimerMode};
use std::cell::{Cell, RefCell};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
use wathaeq_core::{EditSession, Error, PendingMarks, Protection};

/// The extension of a copy that could not be read. It stays, and is not offered again.
const UNREAD: &str = "unreadable";
/// How long after a change its copy is made.
const SOON: Duration = Duration::from_secs(5);
/// A copy that takes long is made less often, so that at most this part of the time goes into it.
const SHARE: u32 = 20;
const LISTEN: Duration = Duration::from_millis(500);
/// Before a copy that failed is tried once more at the end of the session. What stood in the way
/// is often a virus scanner.
const AGAIN: Duration = Duration::from_millis(100);

/// At least a second for every this many bytes, so that a large file does not wear out the disk.
const BYTES_A_SECOND: u64 = 4 << 20;
/// The longest wait before a copy that failed is tried again.
const MOST: Duration = Duration::from_secs(180);
/// How many files the question names.
const NAMES: usize = 8;
/// How often a copy may fail before the person hears of it. Once can be a virus scanner.
const TELL: u32 = 2;

/// The copy that belongs to a tab.
#[derive(Default)]
pub(super) struct Kept {
    number: u64,
    /// What the document was when the copy that is there was made.
    copy: Option<State>,
    /// What it was in the copy that is being made. There is only one at a time, so that a copy
    /// which is not needed any more is deleted soon.
    sent: Option<State>,
    /// What it was when no copy was allowed, or when a copy would have had nothing new.
    refused: Option<State>,
    /// The last copy has not all of what waits for the answer to a question.
    lacks: bool,
    failures: u32,
    /// The next copy is not made before.
    next: Option<Instant>,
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
        // A copy that was marked as lacking later changes is made again when those are undone.
        self.refused.as_ref() == Some(state)
            || self.copy.as_ref() == Some(state) && self.refused.is_none()
    }
}

/// A copy of what the tab holds now has to be made, and none is on its way.
fn needs(tab: &Tab) -> bool {
    let Held::Open(open) = &tab.held else {
        return false;
    };
    let Ok(session) = open.state.try_borrow() else {
        return false;
    };
    is_changed(&session)
        && tab
            .kept
            .as_ref()
            .is_none_or(|k| k.sent.is_none() && !k.has(&state(&session)))
}

/// How long to wait before the next copy of a tab.
fn wait(tab: &Tab) -> Duration {
    let next = tab.kept.as_ref().and_then(|k| k.next);
    next.map_or(SOON, |at| {
        SOON.max(at.saturating_duration_since(Instant::now()))
    })
}

/// Which tabs with changes get a copy.
#[derive(Clone, Copy, PartialEq)]
enum Which {
    /// Those that waited long enough.
    Due,
    /// All that have none on its way.
    All,
    /// The same at the end of the session, but not those whose changes are not wanted.
    End,
    /// All, because nobody asks again.
    Last,
}

/// What became of a copy.
enum Outcome {
    Kept,
    Failed,
    /// It would need a password that is not known.
    Refused,
}

/// The edits, the passwords for the saved file, what waits for the answer to a question, and the
/// marks to black out.
type State = (u64, Option<Protection>, Vec<Action>, PendingMarks);

fn state(session: &Session) -> State {
    let edit = &session.edit;
    (
        edit.revision(),
        edit.protection().cloned(),
        session.waiting(),
        session.marked.to_keep(),
    )
}

/// Something would be lost if the app stopped now.
fn is_changed(session: &Session) -> bool {
    session.edit.is_dirty() || session.marked.is_unused() || !session.waiting().is_empty()
}

/// The number of a copy, what became of it, and how long to wait before the next one.
type Report = (u64, Outcome, Duration);

enum Job {
    Keep {
        number: u64,
        session: Box<EditSession>,
        lock: Option<Box<Protection>>,
        source: PathBuf,
        /// Something that waits for an answer is not in it.
        late: bool,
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
    done: Arc<Mutex<Vec<Report>>>,
    timer: Timer,
    /// When the timer ends.
    due: Cell<Option<Instant>>,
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
    /// Files with changes that only a newer version can bring back.
    newer: RefCell<Vec<String>>,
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

fn keep(
    copy: &Path,
    session: &EditSession,
    lock: Option<&Protection>,
    source: &Path,
    late: bool,
) -> Outcome {
    let written = match session.recovery_copy(lock) {
        Ok(bytes) => {
            let name = source.to_string_lossy();
            // First, so that the copy is never there without it.
            let marked = if late {
                write_whole(&late_of(copy), |_| Ok(()))
            } else {
                Ok(())
            };
            marked
                .and_then(|()| write_whole(&source_of(copy), |out| out.write_all(name.as_bytes())))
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
            if !late {
                let _ = fs::remove_file(late_of(copy));
            }
            Outcome::Kept
        }
        Err(err) => {
            tracing::warn!(kind = ?err.kind(), "could not keep a copy of the unsaved changes");
            Outcome::Failed
        }
    }
}

fn work(folder: &Path, jobs: &mpsc::Receiver<Job>, done: &Mutex<Vec<Report>>) {
    while let Ok(job) = jobs.recv() {
        match job {
            Job::Forget(number) => forget(&copy_of(folder, number)),
            Job::Keep {
                number,
                session,
                lock,
                source,
                late,
            } => {
                let start = Instant::now();
                let copy = copy_of(folder, number);
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    keep(&copy, &session, lock.as_deref(), &source, late)
                }));
                let size = fs::metadata(&copy).map_or(0, |file| file.len());
                let took = start.elapsed() * SHARE;
                let pause = took.max(Duration::from_secs(size / BYTES_A_SECOND));
                done.lock().unwrap_or_else(PoisonError::into_inner).push((
                    number,
                    outcome.unwrap_or(Outcome::Failed),
                    pause,
                ));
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
        let done = Arc::default();
        let (at, tell) = (folder.clone(), Arc::clone(&done));
        let writer = std::thread::Builder::new()
            .name("wathaeq-unsaved".into())
            .spawn(move || work(&at, &todo, &tell))?;
        Ok(Self {
            folder,
            lock,
            jobs: Some(jobs),
            writer: Some(writer),
            next: Cell::new(1),
            done,
            timer: Timer::default(),
            due: Cell::new(None),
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

/// The folder of a file as a sentence can have it, or nothing.
fn folder_of(source: &Path) -> String {
    let turns = |c: char| matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let folder = source.parent().map(|f| f.to_string_lossy().into_owned());
    let folder = folder.unwrap_or_default();
    folder
        .chars()
        .filter(|c| !c.is_control() && !turns(*c))
        .collect()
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

/// Whether a newer version made this copy.
fn is_newer(copy: &Path) -> bool {
    let mut start = Vec::new();
    let read = File::open(copy).and_then(|file| file.take(64).read_to_end(&mut start));
    read.is_ok() && EditSession::is_newer_recovery(&start)
}

/// What windows left that are not there any more, and the files whose copies only a newer version
/// can read. Those stay as they are.
fn lost_in(all: &Path) -> (Vec<Lost>, Vec<String>) {
    let (mut lost, mut newer) = (Vec::new(), Vec::new());
    let Ok(entries) = fs::read_dir(all) else {
        return (lost, newer);
    };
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
                if is_newer(&copy) {
                    unread = true;
                    newer.push(super::name(&source));
                    continue;
                }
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
    (lost, newer)
}

impl Lost {
    /// Delete the copies that were offered, and the folder if that is all it holds.
    fn forget(self) {
        for file in &self.files {
            forget(&file.copy);
        }
        self.remove_empty();
    }

    /// The folder can still hold a copy that nobody could read.
    fn remove_empty(self) {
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
        let (lost, newer) = lost_in(folder);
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
        if !newer.is_empty() {
            win.set_error_text(for_newer(&newer, win.get_rtl()).into());
        }
        *self.recovery.newer.borrow_mut() = newer;
    }

    fn ask_lost(&self, win: &ViewerWindow) {
        let lost = self.recovery.lost.borrow();
        let files: Vec<&LostFile> = lost.iter().flat_map(|l| &l.files).collect();
        let names: Vec<String> = files.iter().map(|f| super::name(&f.source)).collect();
        let ui = win.global::<Recover>();
        ui.set_sure(false);
        let rtl = win.get_rtl();
        // Files in two folders can have the same name.
        let folders: Vec<String> = files.iter().map(|f| folder_of(&f.source)).collect();
        let alone = names.len() == 1;
        let isolated: Vec<String> = names
            .iter()
            .zip(&folders)
            .take(NAMES)
            .map(|(name, folder)| match folder.as_str() {
                folder if !alone && !folder.is_empty() => {
                    format!("\u{2068}{name}\u{2069} (\u{2068}{folder}\u{2069})")
                }
                _ => format!("\u{2068}{name}\u{2069}"),
            })
            .collect();
        let folder = folders.first().filter(|folder| alone && !folder.is_empty());
        ui.set_folder(
            folder
                .map_or(String::new(), |f| format!("\u{2068}{f}\u{2069}"))
                .into(),
        );
        let mut listed = isolated.join(if rtl { "، " } else { ", " });
        let more = names.len().saturating_sub(NAMES);
        if more > 0 {
            listed += &if rtl {
                format!("، وعدد غيرها {more}")
            } else {
                format!(", and {more} more")
            };
        }
        ui.set_names(listed.into());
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
        // Those that cannot be read, and those that are offered again.
        let (mut unread, mut failed) = (Vec::new(), Vec::new());
        let (mut late, mut changed, mut marked) = (false, false, false);
        let mut no_adobe = false;
        for left in lost {
            for file in &left.files {
                match self.open_copy(&file.copy, &file.source) {
                    Ok(i) => {
                        first = first.or(Some(i));
                        late |= file.late;
                        if let Held::Open(open) = &self.tabs.borrow()[i].held {
                            let session = open.state.borrow();
                            no_adobe |= session.lost_adobe_copy();
                            changed |= session.edit.is_dirty();
                            marked |= session.has_marks_to_black_out();
                        }
                    }
                    Err(err) => {
                        tracing::warn!(%err, "a copy of unsaved changes cannot be opened");
                        let names = if file.copy.exists() {
                            &mut failed
                        } else {
                            &mut unread
                        };
                        names.push(super::name(&file.source));
                    }
                }
            }
            left.remove_empty();
        }
        if let Some(i) = first {
            self.show(i);
            self.edited();
        }
        if first.is_some_and(|i| !self.tabs.borrow()[i].back_unsaved) {
            win.set_status(are_back(late, changed, marked, win.get_rtl()).into());
        }
        let mut said: Vec<String> = [(unread, false), (failed, true)]
            .into_iter()
            .filter(|(names, _)| !names.is_empty())
            .map(|(names, again)| not_back(&names, again, win.get_rtl()))
            .collect();
        if no_adobe {
            // The question about it may have been open when the app stopped.
            said.push(crate::forms::copy_warning(win.get_rtl()).into());
        }
        // Showing a file took the line about them away.
        let newer = self.recovery.newer.borrow();
        if !newer.is_empty() {
            said.push(for_newer(&newer, win.get_rtl()));
        }
        if !said.is_empty() {
            win.set_error_text(said.join(" ").into());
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
            Err(Error::PasswordRequired | Error::CertificateRequired { .. }) => {
                (Held::Locked(bytes), State::default())
            }
            // It belongs to a newer version, and stays for it.
            Err(err @ Error::NewerVersion) => return Err(err.to_string()),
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
        let real = self.real(source);
        tab.real.clone_from(&real);
        let clean = self
            .find(source, real.as_deref())
            .filter(|i| !self.tabs.borrow()[*i].asks() && !self.tabs.borrow()[*i].back_unsaved);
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
        let clean = matches!(&tab.held, Held::Open(open) if !is_changed(&open.state.borrow()));
        if clean {
            // Saved, or undone: at once, so that nobody is asked about it later.
            self.forget_copy(tab);
            drop(tabs);
            if let Ok(mut tabs) = self.tabs.try_borrow_mut() {
                tabs[i].kept = None;
            }
            return;
        }
        if needs(tab) {
            self.keep_after(store, wait(tab));
        }
    }

    /// Look for tabs that need a copy after this time, or before if that was planned already.
    fn keep_after(self: &Rc<Self>, store: &Store, pause: Duration) {
        let at = Instant::now() + pause;
        if store.timer.running() && store.due.get().is_some_and(|due| due <= at) {
            return;
        }
        store.due.set(Some(at));
        let set = Rc::downgrade(self);
        store.timer.start(TimerMode::SingleShot, pause, move || {
            if let Some(set) = set.upgrade() {
                set.keep(Which::Due);
            }
        });
    }

    /// Each tab waits for itself, so that one that fails does not hold up the others.
    fn plan(self: &Rc<Self>, store: &Store, tabs: &[Tab]) {
        if let Some(pause) = tabs.iter().filter(|tab| needs(tab)).map(wait).min() {
            self.keep_after(store, pause);
        }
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
        let heard = !done.is_empty();
        for (number, outcome, rest) in done {
            // A tab that is gone does not ask.
            let Some((tab, kept)) = tabs.iter_mut().find_map(|tab| {
                let kept = tab.kept.as_mut().filter(|k| k.number == number)?;
                Some((&tab.path, kept))
            }) else {
                continue;
            };
            let state = kept.sent.take();
            let now = Instant::now();
            kept.next = Some(now + rest);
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
                    let pause = rest.max(SOON) * (1 << kept.failures.min(6));
                    kept.next = Some(now + pause.min(MOST));
                }
            }
        }
        let waits = |tab: &Tab| tab.kept.as_ref().is_some_and(|k| k.sent.is_some());
        if !tabs.iter().any(waits) {
            store.listen.stop();
        }
        if heard {
            // There can be later changes than those in the copy.
            self.plan(store, &tabs);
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
        self.keep(Which::All);
    }

    /// The session of the computer ends: when this returns, what is typed now is in the copies,
    /// or `left` is over. Whether nothing is missing. It asks nothing, and the window can go on
    /// after it.
    pub fn keep_for_shutdown(self: &Rc<Self>, left: Duration) -> bool {
        let start = Instant::now();
        // In the middle of a command, the last regular copies are what is left.
        let Some(win) = self.weak.upgrade().filter(|_| self.is_idle()) else {
            return false;
        };
        // Typed words that don't fit their field are in no copy.
        let stuck = win.invoke_finish_last_words();
        win.global::<CloseQuestion>().set_stuck(stuck);
        // A copy on its way can be older than the changes, and its report must not pass for
        // that of the next one.
        self.heard_all(start, left);
        self.keep(Which::End);
        self.heard_all(start, left);
        if !self.all_kept() && start.elapsed() + AGAIN < left {
            std::thread::sleep(AGAIN);
            self.keep(Which::End);
            self.heard_all(start, left);
        }
        !stuck && self.all_kept()
    }

    /// No command is changing a file at this moment.
    fn is_idle(&self) -> bool {
        let free = |tab: &Tab| match &tab.held {
            Held::Open(open) => open.state.try_borrow_mut().is_ok(),
            _ => true,
        };
        let tabs = self.tabs.try_borrow_mut();
        tabs.is_ok_and(|tabs| tabs.iter().all(free))
    }

    /// Whether closing the window now would lose something, and whether it would cut off something
    /// that runs. [`TabSet::keep_for_shutdown`] comes right before it: that finishes what is typed.
    pub fn would_lose(&self) -> (bool, bool) {
        // It has asked already, before it agreed to the update.
        let win = self.weak.upgrade();
        let Some(win) = win.filter(|win| !win.get_update_installing()) else {
            return (false, false);
        };
        // In the middle of a command nobody can tell.
        let changes = !self.is_idle() || crate::close::has_unsaved(&win);
        (changes, crate::close::is_running(&win, changes))
    }

    /// Every change that is wanted is in a copy now.
    fn all_kept(&self) -> bool {
        self.tabs.borrow().iter().all(|tab| match &tab.held {
            Held::Open(open) if !tab.let_go => {
                let session = open.state.borrow();
                let copy = tab
                    .kept
                    .as_ref()
                    .filter(|k| k.refused.is_none() && !k.lacks);
                !is_changed(&session)
                    || copy.is_some_and(|k| k.copy.as_ref() == Some(&state(&session)))
            }
            _ => true,
        })
    }

    /// Wait until no copy is on its way, but not longer than `left` from `start`.
    fn heard_all(self: &Rc<Self>, start: Instant, left: Duration) {
        loop {
            self.listen();
            let waits = |tab: &Tab| tab.kept.as_ref().is_some_and(|k| k.sent.is_some());
            if !self.tabs.borrow().iter().any(waits) || start.elapsed() >= left {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn keep(self: &Rc<Self>, which: Which) {
        self.listen();
        let store = self.recovery.store.borrow();
        let Some(store) = store.as_ref() else { return };
        let author = self
            .weak
            .upgrade()
            .map(|win| win.global::<Markup>().get_author());
        let author = author.unwrap_or_default();
        let mut tabs = self.tabs.borrow_mut();
        for tab in tabs.iter_mut() {
            let Held::Open(open) = &tab.held else {
                continue;
            };
            if which == Which::End && tab.let_go {
                continue;
            }
            let session = open.state.borrow();
            if !is_changed(&session) {
                if let Some(kept) = tab.kept.take() {
                    store.send(Job::Forget(kept.number));
                }
                continue;
            }
            let state = state(&session);
            let now = Instant::now();
            let done = tab.kept.as_ref().is_some_and(|k| match &k.sent {
                Some(sent) => which != Which::Last || *sent == state,
                None => {
                    k.has(&state) || which == Which::Due && k.next.is_some_and(|next| next > now)
                }
            });
            if done {
                continue;
            }
            let kept = tab.kept.get_or_insert_with(|| Kept {
                number: store.number(),
                ..Kept::default()
            });
            let number = kept.number;
            let lock = session.lock.clone().map(Box::new);
            let (copy, whole) = if state.2.is_empty() {
                (Some(session.to_keep()), true)
            } else {
                drop(session);
                open.state.borrow_mut().with_waiting(&author)
            };
            kept.lacks = !whole;
            let Some(copy) = copy else {
                // Nothing of what waits could go in, and there is nothing to offer.
                kept.copy = None;
                kept.refused = Some(state);
                store.send(Job::Forget(number));
                continue;
            };
            kept.sent = Some(state);
            store.send(Job::Keep {
                number,
                session: Box::new(copy),
                lock,
                source: std::path::absolute(&tab.path).unwrap_or_else(|_| tab.path.clone()),
                late: !whole,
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
        self.plan(store, &tabs);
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
        self.save_reading_place();
        self.keep(Which::Last);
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

/// What came back: changes, all but the latest ones if `late`, and marks to black out. Marks alone
/// are nothing to save.
fn are_back(late: bool, changed: bool, marked: bool, rtl: bool) -> &'static str {
    match (late, changed || !marked, marked, rtl) {
        (true, .., true) => "عادت التغييرات إلا آخرها. احفظ الملف لتبقى.",
        (true, .., false) => {
            "The changes are back, but not the latest. Save the file to keep them."
        }
        (false, true, false, true) => "عادت التغييرات. احفظ الملف لتبقى.",
        (false, true, false, false) => "The changes are back. Save the file to keep them.",
        (false, true, true, true) => {
            "عادت التغييرات والمواضع المحددة للحجب. احفظ الملف لتبقى التغييرات."
        }
        (false, true, true, false) => {
            "The changes and the marks to black out are back. Save the file to keep the changes."
        }
        (false, false, _, true) => "عادت المواضع المحددة للحجب. لم يُحجب شيء بعد.",
        (false, false, _, false) => "The marks to black out are back. Nothing is blacked out yet.",
    }
}

/// The changes to these files stay in their copies. `again` when those are offered again.
fn not_back(names: &[String], again: bool, rtl: bool) -> String {
    let names = names.join(if rtl { "، " } else { ", " });
    match (again, rtl) {
        (false, false) => format!(
            "The changes to \u{2068}{names}\u{2069} can't be brought back. The copy is not \
             deleted, but Wathaeq won't offer it again."
        ),
        (false, true) => format!(
            "تعذّرت استعادة التغييرات في \u{2068}{names}\u{2069}. لم تُحذف النسخة، لكن وثائق \
             لن يعرضها مرة أخرى."
        ),
        (true, false) => format!(
            "The changes to \u{2068}{names}\u{2069} can't be brought back now. The copy is not \
             deleted, and Wathaeq offers it again the next time you open it."
        ),
        (true, true) => format!(
            "تعذّرت استعادة التغييرات في \u{2068}{names}\u{2069} الآن. لم تُحذف النسخة، وسيعرضها \
             وثائق مرة أخرى عند فتحه."
        ),
    }
}

/// Copies are there that only a newer version can read.
fn for_newer(names: &[String], rtl: bool) -> String {
    let names = names.join(if rtl { "، " } else { ", " });
    if rtl {
        format!(
            "توجد تغييرات غير محفوظة في \u{2068}{names}\u{2069} من إصدار أحدث من وثائق. حدّث \
             وثائق لاستعادتها."
        )
    } else {
        format!(
            "There are unsaved changes to \u{2068}{names}\u{2069} from a newer version of \
             Wathaeq. Update Wathaeq to get them back."
        )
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
        assert!(lost_in(&all).0.is_empty());
        let store = Store::new(&all).unwrap();
        let copy = copy_of(&store.folder, 1);
        write_whole(&copy, |out| out.write_all(b"x")).unwrap();
        write_whole(&source_of(&copy), |out| {
            out.write_all("/a/عقد.pdf".as_bytes())
        })
        .unwrap();
        assert!(lost_in(&all).0.is_empty(), "it is still running");
        // It stops without closing: the lock goes, the files stay.
        let Store {
            folder: at, lock, ..
        } = store;
        drop(lock);
        let lost = lost_in(&all).0;
        assert_eq!(lost.len(), 1);
        let file = &lost[0].files[0];
        assert_eq!(
            (&file.copy, file.source.as_path()),
            (&copy, Path::new("/a/عقد.pdf"))
        );
        assert!(!file.late && file.when.contains(':'));
        assert!(lost_in(&all).0.is_empty(), "nobody else is asked meanwhile");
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
