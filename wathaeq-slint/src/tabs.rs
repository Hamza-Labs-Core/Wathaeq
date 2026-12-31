// SPDX-License-Identifier: MPL-2.0
//! Several files in one window. Each tab keeps its own session, so edits, undo and unsaved
//! changes stay with their file. The window shows one session at a time and is wired to it
//! again when another tab is chosen.

use super::{
    aside, bind_session,
    compare::Desk,
    drives, forms, markup, read_bounded_local_file, save_as, save_target,
    update::{restore_place, saved_as, take_saved_as, view, Left, WindowUpdaterBinding, NEXT_TIME},
    CloseQuestion, Comparing, ExportPageSink, ExportQuestion, Forms, LruCache, Markup, PageLayout,
    Recover, Redacting, SaveSink, Session, Signing, Splitting, TabItem, Tabs, ViewerWindow,
    Waiting, PAGE_CACHE_BYTES,
};
use crate::exports::Exports;
use crate::waiting::{self, Wait};
use disk::{offline, Answer, Ask};
use recover::{Kept, Recovery};
use slint::{ComponentHandle, VecModel, Weak};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{atomic::Ordering, mpsc, Arc};
use std::time::{Duration, Instant};
use wathaeq_core::{Error, Limits};

mod create;
mod disk;
mod folder;
mod many;
pub(crate) mod reading;
mod recover;

#[cfg(feature = "test-probe")]
pub use disk::Answer as DriveAnswer;
pub(crate) use disk::SOON;

type Save = Rc<dyn Fn(Vec<u8>, bool, &[PathBuf]) -> Result<String, String>>;
pub(crate) type MakeSinks = Box<dyn Fn(PathBuf, bool) -> (SaveSink, ExportPageSink)>;
/// Keeps the open files and the current one for the next start, or forgets them.
pub(crate) type Remember = Box<dyn Fn(Option<(&[PathBuf], usize)>)>;

struct Open {
    state: Rc<RefCell<Session>>,
    save: Save,
    export: ExportPageSink,
    /// The file that a save goes to, or lies beside.
    place: Rc<RefCell<PathBuf>>,
}

enum Held {
    /// From the last time, read when the tab is first shown.
    Waiting,
    Locked(Vec<u8>),
    Open(Open),
}

/// Where the reader was in a file.
#[derive(Clone, Copy, Default)]
struct View {
    zoom: f32,
    page: i32,
    scroll: f32,
    rotation: i32,
    single: bool,
    organize: bool,
    two: bool,
    cover: bool,
    from_right: bool,
    compact: bool,
    decrypt: bool,
}

struct Tab {
    untitled: bool,
    path: PathBuf,
    /// The one name of the file, whichever way it was reached, from when its drive answered. The
    /// drive is not asked again: it can be gone by now, and the window would wait for it.
    real: Option<PathBuf>,
    /// The edited copy this tab wrote last, which an update brings back in place of `path`.
    saved: Option<PathBuf>,
    held: Held,
    view: Option<View>,
    /// Where the reader was before an update closed the file, until the file shows again.
    back: Option<String>,
    /// The same for the next update, from when another tab was chosen.
    place: String,
    /// The changes are not wanted when the update that asked about them goes on.
    let_go: bool,
    /// The copy of its unsaved changes.
    kept: Option<Kept>,
    /// Such a copy, brought back, that still waits for its password.
    back_unsaved: bool,
}

/// How long the start waits for drives before another file shows.
const PATIENCE: Duration = Duration::from_millis(1500);

impl Tab {
    fn new(path: PathBuf, held: Held) -> Self {
        Self {
            path,
            untitled: false,
            real: None,
            saved: None,
            held,
            view: None,
            back: None,
            place: String::new(),
            let_go: false,
            kept: None,
            back_unsaved: false,
        }
    }

    /// Whether an update would lose something here.
    fn asks_before_update(&self) -> bool {
        !self.let_go && self.asks()
    }

    /// Whether closing would lose something here.
    fn asks(&self) -> bool {
        self.left_out() || self.unsaved()
    }

    /// Files wait in the merge queue, places are marked to black out, or something waits in a
    /// panel. Saving leaves them out.
    fn left_out(&self) -> bool {
        matches!(&self.held, Held::Open(o) if {
            let session = o.state.borrow();
            !session.merge_queue().is_empty()
                || session.marked.is_unused()
                || session.aside.waits()
        })
    }

    fn name(&self) -> String {
        name(&self.path)
    }

    fn unsaved(&self) -> bool {
        matches!(&self.held, Held::Open(o) if {
            let session = o.state.borrow();
            session.edit.is_dirty() || session.has_words_aside()
        })
    }
}

pub(crate) fn name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Document.pdf")
        .to_string()
}

/// What came of looking for the next tab an update has to ask about.
pub(crate) enum NextTab {
    None,
    Shown,
    /// Something in the tab that is showing has to be settled first.
    Stuck,
}

/// The files open in one window.
pub struct TabSet {
    weak: Weak<ViewerWindow>,
    binding: Rc<WindowUpdaterBinding>,
    limits: Limits,
    make_sinks: MakeSinks,
    remember: Remember,
    tabs: RefCell<Vec<Tab>>,
    current: Cell<Option<usize>>,
    items: Rc<VecModel<TabItem>>,
    /// The window is closing, so tabs that go now still come back the next time.
    closing: Cell<bool>,
    /// The tab that was showing before an update asked about the others.
    asked_from: Cell<Option<usize>>,
    /// Why a file of the last time did not come back, said once another one shows.
    problem: RefCell<String>,
    /// Copies of unsaved changes, for when the app stops.
    recovery: Recovery,
    /// Hears of each file that opens, or is saved under a new name.
    opened: RefCell<Option<Opened>>,
    comparing: Rc<Desk>,
    ask: RefCell<Ask>,
    /// Goes up when a file is chosen: what a drive says about an earlier one is late.
    turn: Cell<u64>,
    /// The wait for the file of a tab that was clicked.
    choosing: RefCell<Option<Rc<Wait>>>,
    pictures: RefCell<Vec<PathBuf>>,
    serial: Cell<u64>,
    search_folder: RefCell<Option<PathBuf>>,
}

/// Whether a file shows once its drive has answered.
#[derive(Clone, Copy, PartialEq)]
enum Wanted {
    Now,
    /// After what the window asks, or compares, since the file was chosen.
    Later,
    /// Another file was chosen meanwhile.
    No,
}

/// Called with a file and its one name, if its drive could say it.
type Opened = Box<dyn Fn(&Path, Option<&Path>)>;

impl TabSet {
    pub(crate) fn bind(
        win: &ViewerWindow,
        binding: Rc<WindowUpdaterBinding>,
        limits: Limits,
        make_sinks: MakeSinks,
        remember: Remember,
    ) -> Rc<Self> {
        let set = Rc::new(Self {
            weak: win.as_weak(),
            binding,
            limits,
            make_sinks,
            remember,
            tabs: RefCell::default(),
            current: Cell::new(None),
            items: Rc::default(),
            closing: Cell::new(false),
            asked_from: Cell::new(None),
            problem: RefCell::default(),
            recovery: Recovery::default(),
            opened: RefCell::default(),
            comparing: Desk::bind(win, limits),
            ask: RefCell::new(Arc::new(disk::ask)),
            turn: Cell::new(0),
            choosing: RefCell::default(),
            pictures: RefCell::default(),
            serial: Cell::new(0),
            search_folder: RefCell::default(),
        });
        *set.binding.tabs.borrow_mut() = Rc::downgrade(&set);
        waiting::bind(win);
        let ui = win.global::<Tabs>();
        ui.set_available(true);
        set.bind_creation(win);
        set.bind_folder_search(win);
        ui.set_items(Rc::clone(&set.items).into());
        let s = Rc::clone(&set);
        ui.on_select(move |i| {
            if let Ok(i) = usize::try_from(i) {
                s.select(i);
            }
        });
        let s = Rc::clone(&set);
        ui.on_close(move |i| {
            if let Ok(i) = usize::try_from(i) {
                s.close(i);
            }
        });
        let s = Rc::clone(&set);
        ui.on_set_reopen(move |on| {
            s.set_reopen(on);
            if on {
                s.store();
            } else {
                (s.remember)(None);
            }
            s.say_reopen(on);
        });
        let s = Rc::clone(&set);
        ui.on_others_unsaved(move || s.other_unsaved().is_some());
        let s = Rc::clone(&set);
        ui.on_show_unsaved(move || {
            let Some(i) = s.other_unsaved() else {
                return false;
            };
            s.closing.set(true);
            s.go(i);
            let shown = s.current.get() == Some(i);
            if !shown {
                s.closing.set(false);
            }
            shown
        });
        let s = Rc::clone(&set);
        ui.on_leaving(move || s.closing.set(true));
        let s = Rc::clone(&set);
        ui.on_left_to_ask(move || s.left_to_ask(false));
        let s = Rc::clone(&set);
        ui.on_drop_current(move || {
            if let Some(i) = s.current.get() {
                s.remove(i);
            }
        });
        let s = Rc::clone(&set);
        ui.on_stay(move || {
            if s.closing.take() {
                s.store();
            }
        });
        let s = Rc::clone(&set);
        win.on_open_document(move |raw| {
            let path = raw.trim().trim_matches('"').trim_matches('\'');
            if !path.is_empty() {
                s.open(PathBuf::from(path));
            }
        });
        set
    }

    /// Show what changed from `path` to the file that is showing.
    pub fn compare(&self, path: PathBuf) {
        let (Some(win), Some((_, state))) = (self.weak.upgrade(), self.showing()) else {
            return;
        };
        // The way it is now when it is open here too, with changes that are not saved. The file
        // that is showing is compared with what is saved of it.
        let found = self.find(&path, None);
        let found = found.or_else(|| self.find(&path, self.real(&path).as_deref()));
        let open = found.filter(|i| Some(*i) != self.current.get());
        let live = open.and_then(|i| match &self.tabs.borrow()[i].held {
            Held::Open(open) => Some(Arc::clone(open.state.borrow().document())),
            _ => None,
        });
        let state = state.borrow();
        // Both by the name of the file: two versions often have the same title.
        let title = self.current.get().map(|i| self.tabs.borrow()[i].name());
        let title = title.unwrap_or_else(|| state.title().to_string());
        let new = (title, Arc::clone(state.document()));
        self.comparing.start(&win, new, name(&path), path, live);
    }

    /// Call `opened` with each file that opens from now on, or is saved under a new name. Files
    /// that come back from the last time don't count.
    #[cfg(feature = "recent-files")]
    pub(crate) fn set_opened(&self, opened: Opened) {
        *self.opened.borrow_mut() = Some(opened);
    }

    fn say_opened(&self, path: &Path, real: Option<&Path>) {
        if let Some(opened) = self.opened.borrow().as_ref() {
            opened(path, real);
        }
    }

    /// Let something else stand in for the drives.
    #[cfg(feature = "test-probe")]
    pub fn set_drives(&self, ask: impl Fn(&Path) -> Answer + Send + Sync + 'static) {
        *self.ask.borrow_mut() = Arc::new(ask);
    }

    /// The one name of a file, if its drive says it soon.
    fn real(&self, path: &Path) -> Option<PathBuf> {
        let answer = disk::start(&self.ask.borrow(), path);
        disk::wait(&answer, SOON)?.real
    }

    /// Another file is chosen, so nobody waits for the last one any more. One that is not in a tab
    /// yet still gets its own.
    fn stop_waiting(&self) {
        self.turn.set(self.turn.get() + 1);
        if let Some(wait) = self.choosing.take() {
            wait.stop();
        }
    }

    /// Call `then` once the drive has answered for this file, and say whether the user still
    /// waits for it. They do until another file is chosen. `tab` is true when the file has a tab
    /// already.
    fn when_answered(
        self: &Rc<Self>,
        path: &Path,
        tab: bool,
        then: impl FnOnce(&Rc<Self>, Answer, Wanted) + 'static,
    ) {
        self.stop_waiting();
        let turn = self.turn.get();
        let answer = disk::start(&self.ask.borrow(), path);
        if let Some(answer) = disk::wait(&answer, SOON) {
            return then(self, answer, Wanted::Now);
        }
        let wait = self.wait_for(path, (answer, Arc::default()), turn, then);
        if tab {
            self.choosing.replace(wait);
        }
    }

    /// Go on beside the window until the drive answers.
    fn wait_for(
        self: &Rc<Self>,
        path: &Path,
        (answer, progress): disk::Asked,
        turn: u64,
        then: impl FnOnce(&Rc<Self>, Answer, Wanted) + 'static,
    ) -> Option<Rc<Wait>> {
        let win = self.weak.upgrade()?;
        let set = Rc::downgrade(self);
        let answer = waiting::Answer {
            from: answer,
            lost: Answer::default(),
            progress,
        };
        let paths = vec![path.to_path_buf()];
        Some(waiting::start(
            &win,
            paths,
            answer,
            || false,
            move |wait, answer| {
                wait.stop();
                Self::deliver(set, turn, answer, then);
            },
        ))
    }

    /// The answer of a slow drive. While an update is being installed it waits: the update can
    /// fail, and then the file still opens. Behind a question, a comparison or a password that is
    /// being typed a new file does not show, because that would be lost.
    fn deliver(
        set: std::rc::Weak<Self>,
        turn: u64,
        answer: Answer,
        then: impl FnOnce(&Rc<Self>, Answer, Wanted) + 'static,
    ) {
        let Some(this) = set.upgrade() else { return };
        let Some(win) = this.weak.upgrade() else {
            return;
        };
        if this.installing() {
            let again = move || Self::deliver(set, turn, answer, then);
            slint::Timer::single_shot(Duration::from_millis(200), again);
            return;
        }
        let chosen = this.turn.get() == turn;
        if chosen {
            this.stop_waiting();
        }
        let wanted = match chosen {
            false => Wanted::No,
            true if crate::files::asking(&win) => Wanted::Later,
            true => Wanted::Now,
        };
        then(&this, answer, wanted);
    }

    /// Whether to open the same files the next time. A window started with one file of its own
    /// says no here, and so leaves the list of the other window alone.
    pub fn set_reopen(&self, on: bool) {
        if let Some(win) = self.weak.upgrade() {
            win.global::<Tabs>().set_reopen(on);
        }
    }

    /// The tick alone is easy to miss when a command changes it.
    fn say_reopen(&self, on: bool) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        win.set_status(
            match (on, win.get_rtl()) {
                (true, false) => "These files open again next time.",
                (true, true) => "ستُفتح هذه الملفات من جديد في المرة القادمة.",
                (false, false) => "Files no longer open again next time.",
                (false, true) => "لن تُفتح الملفات من جديد في المرة القادمة.",
            }
            .into(),
        );
    }

    /// A document requested by the desktop uses the same tab and edit state as Open.
    pub fn open_external(self: &Rc<Self>, path: PathBuf) {
        if let Some(win) = self.free_window() {
            tracing::info!("received external document request");
            crate::close::raise(&win);
            self.open(path);
        }
    }

    /// Open a file in a tab of its own, or show the tab it is already open in.
    pub fn open(self: &Rc<Self>, path: PathBuf) {
        self.open_or(path, |win, path, err, chosen| {
            let err = crate::files::not_a_document(path, err, win.get_rtl());
            // Another file shows by now.
            let named = || crate::files::about(path, &err);
            let said = if chosen { err.clone() } else { named() };
            win.set_error_text(said.into());
        });
    }

    /// The same, and `failed` hears why a file cannot be read and whether the user still waits
    /// for it.
    pub(crate) fn open_or(
        self: &Rc<Self>,
        path: PathBuf,
        failed: impl FnOnce(&ViewerWindow, &Path, String, bool) + 'static,
    ) {
        if self.free_window().is_none() {
            return;
        }
        if let Some(i) = self.find(&path, None) {
            return self.show_again(i, &path);
        }
        let asked = path.clone();
        self.when_answered(&asked, false, move |set, answer, wanted| {
            let chosen = wanted == Wanted::Now;
            let opened = if chosen {
                set.open_found(path.clone(), answer)
            } else {
                set.add_late(path.clone(), answer)
            };
            if let (Err(err), Some(win)) = (opened, set.weak.upgrade()) {
                failed(&win, &path, err, chosen);
            }
        });
    }

    /// The file is open in this tab already.
    fn show_again(self: &Rc<Self>, i: usize, path: &Path) {
        let real = {
            let tab = &self.tabs.borrow()[i];
            // One that was never read is not known to be there.
            (!matches!(tab.held, Held::Waiting)).then(|| tab.real.clone())
        };
        self.select(i);
        if let Some(real) = real {
            self.say_opened(path, real.as_deref());
        }
        self.binding.opened_by_hand(path);
    }

    /// The user reads another file by now, or chose several at once. This one gets its tab and is
    /// read once it is chosen.
    fn add_late(&self, path: PathBuf, answer: Answer) -> Result<(), String> {
        if let Some(problem) = answer.problem {
            return Err(problem);
        }
        self.say_opened(&path, answer.real.as_deref());
        self.binding.opened_by_hand(&path);
        if self.find(&path, answer.real.as_deref()).is_none() {
            self.tabs.borrow_mut().push(Tab::new(path, Held::Waiting));
            self.refresh();
        }
        Ok(())
    }

    fn open_found(self: &Rc<Self>, path: PathBuf, answer: Answer) -> Result<(), String> {
        if let Some(i) = self.find(&path, answer.real.as_deref()) {
            if self.waiting(i).is_none() {
                self.show_again(i, &path);
                return Ok(());
            }
            // Its drive was asked already.
            let real = answer.real.clone();
            let i = self.wake_or(i, answer)?;
            self.say_opened(&path, real.as_deref());
            self.binding.opened_by_hand(&path);
            self.choose(i);
            return Ok(());
        }
        let held = answer.problem.map_or_else(|| self.load(&path), Err)?;
        self.binding.opened_by_hand(&path);
        if self.leave() {
            self.drop_question();
            self.add(path, answer.real, held);
        }
        Ok(())
    }

    /// Show a session that is already open, as the file it came from, in the window it opened.
    pub fn open_session(self: &Rc<Self>, path: PathBuf, session: Session) {
        self.set_reopen(false);
        self.binding.opened_by_hand(&path);
        if self.leave() {
            self.drop_question();
            let held = self.held(&path, session);
            let real = self.real(&path);
            self.add(path, real, held);
        }
    }

    /// Bring back the files of the last time, and show the one that was showing.
    pub fn restore(self: &Rc<Self>, paths: Vec<PathBuf>, current: usize) {
        self.tabs
            .borrow_mut()
            .extend(paths.into_iter().map(|path| Tab::new(path, Held::Waiting)));
        self.show_first(current);
    }

    /// Bring back the files of the last time that an update did not, beside those it did.
    pub(crate) fn restore_others(self: &Rc<Self>, paths: Vec<PathBuf>, current: usize) {
        // The same file under another name shows once it is chosen.
        let others = paths
            .into_iter()
            .filter(|path| self.find(path, None).is_none());
        self.restore(others.collect(), current);
    }

    /// Bring back the files an update closed, and return those that are gone.
    pub(crate) fn come_back(self: &Rc<Self>, left: Left) -> Vec<PathBuf> {
        let missing = missing(&left.files);
        let before = missing.iter().take(left.current).filter(|m| **m).count();
        let mut gone = Vec::new();
        for ((path, place), missing) in left.files.into_iter().zip(missing) {
            if missing {
                gone.push(path);
            } else {
                let mut tab = Tab::new(path, Held::Waiting);
                tab.back = Some(place);
                self.tabs.borrow_mut().push(tab);
            }
        }
        self.show_first(left.current - before.min(left.current));
        gone
    }

    /// The files of this window as they are on disk, for an update that closes it.
    pub(crate) fn left(&self) -> Left {
        let Some(win) = self.weak.upgrade() else {
            return Left::default();
        };
        let mut window = view(&win);
        if win.global::<Tabs>().get_reopen() {
            window += NEXT_TIME;
        }
        let current = self.current.get();
        let files = self.tabs.borrow();
        let wanted = self.asked_from.get().or(current).unwrap_or(0);
        let selected = files
            .iter()
            .take(wanted)
            .filter(|tab| !tab.untitled)
            .count();
        let files = files
            .iter()
            .enumerate()
            .filter(|(_, tab)| !tab.untitled)
            .map(|(i, tab)| {
                let file = tab.saved.as_ref().unwrap_or(&tab.path);
                let place = match &tab.back {
                    Some(back) => back,
                    None if Some(i) == current => &window,
                    None => &tab.place,
                };
                let file = std::path::absolute(file).unwrap_or_else(|_| file.clone());
                (file, place.clone())
            });
        let files: Vec<_> = files.collect();
        let selected = selected.min(files.len().saturating_sub(1));
        Left {
            window,
            files,
            current: selected,
        }
    }

    /// Show the next tab an update has to ask about.
    pub(crate) fn show_next_for_update(self: &Rc<Self>) -> NextTab {
        let current = self.current.get();
        let next = self
            .tabs
            .borrow()
            .iter()
            .enumerate()
            .position(|(i, tab)| Some(i) != current && tab.asks_before_update());
        let Some(next) = next else {
            return NextTab::None;
        };
        if self.asked_from.get().is_none() {
            self.asked_from.set(current);
        }
        self.closing.set(true);
        self.go(next);
        if self.current.get() == Some(next) {
            NextTab::Shown
        } else {
            NextTab::Stuck
        }
    }

    /// The user does not want the changes of the tab that is showing.
    pub(crate) fn let_go(&self) {
        if let Some(i) = self.current.get() {
            self.tabs.borrow_mut()[i].let_go = true;
        }
    }

    pub(crate) fn is_let_go(&self) -> bool {
        let tabs = self.tabs.borrow();
        self.current.get().is_some_and(|i| tabs[i].let_go)
    }

    /// The update did not happen, so every change is still there.
    pub(crate) fn stay_after_update(&self) {
        for tab in self.tabs.borrow_mut().iter_mut() {
            tab.let_go = false;
        }
        self.asked_from.set(None);
        if self.closing.take() {
            self.store();
        }
    }

    /// Show the file that was showing the last time, or one near it. When no other can show, wait
    /// for the drive that is slow.
    fn show_first(self: &Rc<Self>, i: usize) {
        let slow = self.show_near(i);
        self.refresh();
        if let Some(slow) = slow.filter(|_| self.current.get().is_none()) {
            // The window says it already.
            self.problem.take();
            if let Some(i) = self.find(&slow, None) {
                self.select(i);
            }
        }
    }

    /// Show this tab, or one near it when its file cannot be read. Files that are gone fall away.
    /// Returns the first file whose drive does not answer.
    fn show_near(self: &Rc<Self>, i: usize) -> Option<PathBuf> {
        let mut tried = vec![false; self.tabs.borrow().len()];
        let mut at = i;
        let mut slow = None;
        let mut asked = std::collections::HashMap::new();
        let mut end = Instant::now() + PATIENCE;
        while self.current.get().is_none() {
            at = at.min(tried.len().saturating_sub(1));
            let next = (at..tried.len()).chain(0..at).find(|n| !tried[*n]);
            let Some(next) = next else { return slow };
            at = next;
            if let Some(path) = self.waiting(at) {
                let answer = asked.remove(&path);
                let answer = answer.unwrap_or_else(|| disk::start(&self.ask.borrow(), &path));
                match disk::wait(&answer, end.saturating_duration_since(Instant::now())) {
                    Some(answer) => {
                        if let Some(i) = self.wake(at, answer) {
                            self.go(i);
                        }
                    }
                    None => {
                        self.say_slow(&path);
                        // All the others are asked together, so the wait stays short.
                        if slow.is_none() {
                            for (n, path) in
                                (0..tried.len()).filter_map(|n| Some((n, self.waiting(n)?)))
                            {
                                if n != at && !tried[n] {
                                    let answer = disk::start(&self.ask.borrow(), &path);
                                    asked.insert(path, answer);
                                }
                            }
                            end = Instant::now() + PATIENCE;
                            slow = Some(path);
                        }
                    }
                }
            } else {
                self.go(at);
            }
            if self.tabs.borrow().len() < tried.len() {
                tried.remove(at);
            } else {
                tried[at] = true;
            }
        }
        slow
    }

    /// The file of this tab, if it was not read yet.
    fn waiting(&self, i: usize) -> Option<PathBuf> {
        let tabs = self.tabs.borrow();
        let tab = tabs.get(i)?;
        matches!(tab.held, Held::Waiting).then(|| tab.path.clone())
    }

    fn say_slow(&self, path: &Path) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        let name = name(path);
        self.say_problem(if win.get_rtl() {
            format!("\u{2068}{name}\u{2069}: القرص لا يستجيب. اختر علامة التبويب للمحاولة من جديد.")
        } else {
            format!(
                "\u{2068}{name}\u{2069}: The drive does not answer. Choose the tab to try again."
            )
        });
    }

    fn say_problem(&self, text: String) {
        if let Some(win) = self.weak.upgrade() {
            win.set_error_text(text.as_str().into());
        }
        if self.current.get().is_none() {
            self.problem.replace(text);
        }
    }

    pub(crate) fn installing(&self) -> bool {
        self.binding.installing_flag.load(Ordering::SeqCst)
    }

    /// The files that are open, also those that are locked or gone.
    pub(crate) fn open_paths(&self) -> Vec<PathBuf> {
        self.tabs
            .borrow()
            .iter()
            .map(|tab| tab.path.clone())
            .collect()
    }

    pub(crate) fn window(&self) -> Option<ViewerWindow> {
        self.weak.upgrade()
    }

    /// The files being written, which an update waits for.
    pub(crate) fn exports(&self) -> Arc<Exports> {
        Arc::clone(&self.binding.active_exports)
    }

    /// The file that is showing, unless it is locked or an update is being installed.
    pub(crate) fn showing(&self) -> Option<(PathBuf, Rc<RefCell<Session>>)> {
        self.free_window()?;
        let tabs = self.tabs.borrow();
        let tab = tabs.get(self.current.get()?)?;
        match &tab.held {
            Held::Open(open) => Some((tab.path.clone(), Rc::clone(&open.state))),
            _ => None,
        }
    }

    /// A question about unsaved changes is about the file that was showing. It goes away with
    /// that file, so an answer never reaches another one. The window then stays open.
    fn drop_question(&self) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        win.global::<CloseQuestion>().set_open(false);
        win.global::<CloseQuestion>().set_unapplied(false);
        win.global::<CloseQuestion>().set_total(0);
        win.global::<Tabs>().set_closing_tab(false);
        self.asked_from.set(None);
        if self.closing.take() {
            self.store();
        }
    }

    /// The window, unless an update is being installed.
    fn free_window(&self) -> Option<ViewerWindow> {
        self.weak
            .upgrade()
            .filter(|_| !self.binding.installing_flag.load(Ordering::SeqCst))
    }

    /// The tab of this file, by the name it was opened with or by its one name.
    fn find(&self, path: &Path, real: Option<&Path>) -> Option<usize> {
        let tabs = self.tabs.borrow();
        let named = tabs.iter().position(|t| t.path == path);
        named.or_else(|| {
            let real = real?;
            tabs.iter()
                .position(|t| t.real.as_deref() == Some(real) || t.path == real)
        })
    }

    /// How many files the question still has to go through, with the one that is showing.
    pub(crate) fn left_to_ask(&self, updating: bool) -> i32 {
        let current = self.current.get();
        let tabs = self.tabs.borrow();
        let others = tabs.iter().enumerate().filter(|(i, tab)| {
            let asks = if updating {
                tab.asks_before_update()
            } else {
                tab.asks()
            };
            Some(*i) != current && asks
        });
        others.count() as i32 + 1
    }

    /// The job that made files out of a document is over. Another tab can show by now.
    pub(crate) fn parts_ended(&self, job: i32, made: bool) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        let current = self.current.get();
        for (i, tab) in self.tabs.borrow().iter().enumerate() {
            let Held::Open(open) = &tab.held else {
                continue;
            };
            let aside = &mut open.state.borrow_mut().aside;
            if aside.job != job {
                continue;
            }
            if Some(i) == current {
                aside.pages = aside::Pages::of(&win);
            }
            aside.pages.end(made);
            if Some(i) == current {
                std::mem::take(&mut aside.pages).show(&win);
            }
            return;
        }
    }

    fn other_unsaved(&self) -> Option<usize> {
        let current = self.current.get();
        self.tabs
            .borrow()
            .iter()
            .enumerate()
            .position(|(i, t)| Some(i) != current && t.asks())
    }

    fn load(&self, path: &Path) -> Result<Held, String> {
        let bytes = read_bounded_local_file(path, self.limits).map_err(|e| e.to_string())?;
        let extension = path
            .extension()
            .and_then(|v| v.to_str())
            .unwrap_or_default();
        let bytes = wathaeq_core::input_pdf(bytes, extension, self.limits).map_err(|_| {
            if self.weak.upgrade().is_some_and(|w| w.get_rtl()) {
                "تعذّر فتح المستند. تحقّق من الصيغة والحجم.".to_owned()
            } else {
                "Could not open the document. Check its format and size.".to_owned()
            }
        })?;
        match Session::open_with_limits(bytes.clone(), self.limits, name(path)) {
            Ok(session) => Ok(self.held(path, session)),
            Err(Error::PasswordRequired | Error::CertificateRequired { .. }) => {
                Ok(Held::Locked(bytes))
            }
            Err(err) => Err(err.to_string()),
        }
    }

    fn held(&self, path: &Path, mut session: Session) -> Held {
        let place = Rc::new(RefCell::new(path.to_path_buf()));
        session.save_place = Some(Rc::clone(&place));
        let rtl = self.weak.upgrade().is_some_and(|w| w.get_rtl());
        let (save, export) = (self.make_sinks)(path.to_path_buf(), rtl);
        Held::Open(Open {
            state: Rc::new(RefCell::new(session)),
            place,
            save: Rc::from(save),
            export,
        })
    }

    /// Put a file that was read in a new tab after the others. The last tab was left already.
    fn add(self: &Rc<Self>, path: PathBuf, real: Option<PathBuf>, held: Held) {
        self.say_opened(&path, real.as_deref());
        let at = {
            let mut tabs = self.tabs.borrow_mut();
            let mut tab = Tab::new(path, held);
            tab.real = real;
            tabs.push(tab);
            tabs.len() - 1
        };
        self.show(at);
    }

    /// Keep what is being typed and the place in the file before another tab shows. False when
    /// something has to be settled first, which the window then says.
    fn leave(&self) -> bool {
        let (Some(win), Some(i)) = (self.weak.upgrade(), self.current.get()) else {
            return true;
        };
        if !matches!(self.tabs.borrow()[i].held, Held::Open(_)) {
            return true;
        }
        let let_go = self.tabs.borrow()[i].let_go;
        if !let_go && win.invoke_finish_typing()
            || !win.global::<Markup>().get_question().is_empty()
        {
            return false;
        }
        let state = match &self.tabs.borrow()[i].held {
            Held::Open(open) => Some(Rc::clone(&open.state)),
            _ => None,
        };
        if let Some(state) = state {
            // Also when an update asked: it can still be cancelled.
            aside::set_aside(&win, &state);
        }
        let layout = win.global::<PageLayout>();
        self.save_reading_place();
        let place = view(&win);
        let mut tabs = self.tabs.borrow_mut();
        let tab = &mut tabs[i];
        tab.place = place;
        tab.view = Some(View {
            zoom: win.get_zoom(),
            page: win.get_current_page(),
            scroll: win.get_scroll_y(),
            rotation: win.get_rotation(),
            single: win.get_single_page_mode(),
            organize: win.get_organize_mode(),
            two: layout.get_two(),
            cover: layout.get_cover(),
            from_right: layout.get_from_right(),
            compact: win.get_save_compact(),
            decrypt: win.get_allow_decrypt_save(),
        });
        if let Held::Open(open) = &tab.held {
            if let_go {
                // The update can still be cancelled.
                forms::set_aside(&win, &mut open.state.borrow_mut());
            }
            // Pictures of the pages are quick to make again and large to keep.
            open.state.borrow_mut().page_cache = LruCache::new(PAGE_CACHE_BYTES);
        }
        true
    }

    /// The file of the tab that is showing.
    pub fn path(&self) -> Option<PathBuf> {
        let tabs = self.tabs.borrow();
        Some(tabs.get(self.current.get()?)?.path.clone())
    }

    /// Show a tab, reading its file first if that has not happened yet.
    pub fn select(self: &Rc<Self>, i: usize) {
        if self.free_window().is_none() {
            return;
        }
        let Some(path) = self.waiting(i) else {
            self.stop_waiting();
            return self.choose(i);
        };
        self.when_answered(
            &path.clone(),
            true,
            move |set, answer, wanted| match wanted {
                Wanted::No => {}
                Wanted::Now => set.show_waiting(&path, answer),
                Wanted::Later => set.show_when_free(set.turn.get(), path, answer),
            },
        );
    }

    /// Show the tab of a file whose drive answered, after the questions and the comparison that
    /// came meanwhile.
    fn show_when_free(self: &Rc<Self>, turn: u64, path: PathBuf, answer: Answer) {
        let Some(win) = self.weak.upgrade().filter(|_| self.turn.get() == turn) else {
            return;
        };
        if self.installing() || crate::files::asking(&win) {
            let set = Rc::downgrade(self);
            let again = move || {
                if let Some(set) = set.upgrade() {
                    set.show_when_free(turn, path, answer);
                }
            };
            return slint::Timer::single_shot(Duration::from_millis(200), again);
        }
        self.show_waiting(&path, answer);
    }

    /// Show the tab of a file that was not read yet.
    fn show_waiting(self: &Rc<Self>, path: &Path, answer: Answer) {
        // The tabs can have moved since.
        let at = (0..self.tabs.borrow().len()).find(|n| self.waiting(*n).as_deref() == Some(path));
        if let Some(i) = at.and_then(|at| self.wake(at, answer)) {
            self.choose(i);
        }
    }

    fn choose(self: &Rc<Self>, i: usize) {
        let before = self.current.get();
        self.go(i);
        let now = self.current.get();
        if now != before {
            self.drop_question();
            // Whoever comes back to a tab may change it again.
            if let Some(i) = now {
                self.tabs.borrow_mut()[i].let_go = false;
            }
        }
    }

    /// Read the file of a tab from the last time, whose drive has answered. Returns the tab that
    /// has the file then: it can be open in another one, under another name.
    fn wake(&self, i: usize, answer: Answer) -> Option<usize> {
        let path = self.waiting(i)?;
        match self.wake_or(i, answer) {
            Ok(i) => Some(i),
            Err(err) => {
                self.say_problem(format!("\u{2068}{}\u{2069}: {err}", name(&path)));
                None
            }
        }
    }

    /// The same, with the reason when the file cannot be read.
    fn wake_or(&self, i: usize, answer: Answer) -> Result<usize, String> {
        let Some(path) = self.waiting(i) else {
            return Ok(i);
        };
        let twin = answer.real.as_ref().and_then(|real| {
            let tabs = self.tabs.borrow();
            tabs.iter().position(|t| t.real.as_ref() == Some(real))
        });
        if let Some(twin) = twin {
            self.drop_waiting(i);
            self.refresh();
            return Ok(if twin > i { twin - 1 } else { twin });
        }
        match answer.problem.map_or_else(|| self.load(&path), Err) {
            Ok(held) => {
                let tab = &mut self.tabs.borrow_mut()[i];
                tab.held = held;
                tab.real = answer.real;
                Ok(i)
            }
            Err(err) => {
                // A drive can be connected again, and then the tab opens.
                if !answer.away {
                    self.drop_waiting(i);
                }
                self.refresh();
                Err(err)
            }
        }
    }

    /// Take away a tab that was never shown.
    fn drop_waiting(&self, i: usize) {
        self.tabs.borrow_mut().remove(i);
        if let Some(c) = self.current.get().filter(|c| *c > i) {
            self.current.set(Some(c - 1));
        }
    }

    /// Show a tab whose file was read.
    fn go(self: &Rc<Self>, i: usize) {
        if self.free_window().is_none()
            || self.current.get() == Some(i)
            || i >= self.tabs.borrow().len()
            || self.waiting(i).is_some()
        {
            return;
        }
        if self.leave() {
            self.show(i);
        }
    }

    /// Wire the window to a tab whose file was read.
    fn show(self: &Rc<Self>, i: usize) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        self.current.set(Some(i));
        win.global::<CloseQuestion>().set_print_is_here(false);
        let (view, locked, title) = {
            let tabs = self.tabs.borrow();
            let tab = &tabs[i];
            let file = tab.saved.as_ref().unwrap_or(&tab.path);
            self.binding.document_is(file.clone());
            let locked = matches!(tab.held, Held::Locked(_));
            (tab.view, locked, tab.name())
        };
        clear(&win, view);
        win.global::<crate::Portable>().invoke_clear();
        win.global::<crate::Portable>().set_certificate("".into());
        if locked {
            if let Held::Locked(data) = &self.tabs.borrow()[i].held {
                crate::portable::describe(&win, data, self.limits);
            }
            self.park(&win);
            win.set_doc_title(title.into());
            win.set_can_save(true);
            win.set_on_device(true);
            win.set_password_required(true);
            let set = Rc::clone(self);
            win.on_unlock_password(move |password| set.unlock(&password));
        } else {
            win.set_can_save(true);
            win.set_on_device(true);
            win.set_sidebar_open(true);
            let parts = match &self.tabs.borrow()[i].held {
                Held::Open(o) => (Rc::clone(&o.state), Rc::clone(&o.save), o.export.clone()),
                _ => return,
            };
            let (state, save, export) = parts;
            let set = Rc::downgrade(self);
            let bound = bind_session(
                &win,
                Rc::clone(&state),
                win.get_rtl(),
                Some(Box::new(move |bytes, compact, inputs| {
                    let Some(set) = set.upgrade() else {
                        return save(bytes, compact, inputs);
                    };
                    set.save(&save, bytes, compact, inputs)
                })),
                Some(export),
                Rc::clone(&self.binding),
            );
            if let Err(err) = bound {
                win.set_error_text(format!("Viewer setup error: {err}").into());
            }
            if let Some(view) = view {
                win.set_save_compact(view.compact);
                win.set_allow_decrypt_save(view.decrypt);
                win.set_current_page(view.page);
                win.set_scroll_y(view.scroll);
            }
            let back = self.tabs.borrow_mut()[i].back.take();
            if let Some(back) = back {
                restore_place(&win, &back);
            } else if view.is_none() {
                self.restore_reading_place(&win);
            }
            aside::bring_back(&win, &state);
            // Another tab may have come before the user could read it.
            let session = state.borrow();
            if let Some(unread) = session.unread.as_ref().filter(|_| !session.edit.is_dirty()) {
                win.set_status(unread.into());
            }
        }
        let problem = self.problem.take();
        if !problem.is_empty() {
            win.set_error_text(problem.into());
        }
        self.refresh();
    }

    /// Save the tab that is showing. The files of the other tabs are never written over, so a
    /// copy saved from here earlier and then opened beside it stays as it is.
    fn save(
        &self,
        save: &Save,
        bytes: Vec<u8>,
        compact: bool,
        inputs: &[PathBuf],
    ) -> Result<String, String> {
        let mut keep = inputs.to_vec();
        let current = self.current.get();
        for (i, tab) in self.tabs.borrow().iter().enumerate() {
            if Some(i) != current {
                keep.push(tab.path.clone());
                keep.extend(tab.saved.clone());
            }
        }
        let said = save(bytes, compact, &keep)?;
        if let Some(file) = take_saved_as() {
            // The window reads this after the save as well.
            saved_as(&file);
            // It was just written, so its drive answers.
            let real = drives::ask_and_wait(&file).map(|said| said.real);
            self.say_opened(&file, real.as_deref());
            if let Some(i) = current {
                let tab = &mut self.tabs.borrow_mut()[i];
                // After Save As the tab is the saved file, whatever name the next save has to take.
                if save_target().is_some() || tab.saved.as_ref() == Some(&tab.path) {
                    if tab.untitled {
                        tab.untitled = false;
                        if let Some(win) = self.window() {
                            win.global::<Tabs>().set_untitled(false);
                        }
                    }
                    tab.path = file.clone();
                    tab.real = real;
                }
                if let Held::Open(open) = &tab.held {
                    open.place.replace(file.clone());
                }
                tab.saved = Some(file);
            }
        }
        Ok(said)
    }

    /// What was written last for the tab that is showing.
    pub(crate) fn saved(&self) -> Option<PathBuf> {
        self.tabs.borrow().get(self.current.get()?)?.saved.clone()
    }

    /// Wire the window to nothing, so no key or button reaches a file that is not showing.
    fn park(&self, win: &ViewerWindow) {
        win.set_can_save(false);
        win.set_on_device(false);
        let Ok(session) = Session::open_with_limits(blank(), self.limits, String::new()) else {
            return;
        };
        let state = Rc::new(RefCell::new(session));
        let binding = Rc::clone(&self.binding);
        let _ = bind_session(win, state, win.get_rtl(), None, None, binding);
        win.set_pages(0);
        win.set_footer_meta("".into());
    }

    fn unlock(self: &Rc<Self>, password: &str) {
        let (Some(win), Some(i)) = (self.free_window(), self.current.get()) else {
            return;
        };
        // A native identity picker can run a nested event loop. Release the tab
        // borrow before opening it, and only apply the result to the same file.
        let (bytes, path, back) = match &self.tabs.borrow()[i] {
            Tab {
                held: Held::Locked(bytes),
                path,
                back_unsaved,
                ..
            } => (bytes.clone(), path.clone(), *back_unsaved),
            _ => return,
        };
        let title = name(&path);
        let opened = if back {
            Session::from_copy(&bytes, Some(password), self.limits, title)
        } else {
            crate::portable::unlock(&win, bytes, password, self.limits, title)
        };
        if self.current.get() != Some(i)
            || !matches!(self.tabs.borrow().get(i), Some(Tab { held: Held::Locked(_), path: current, .. }) if current == &path)
        {
            return;
        }
        match opened {
            Ok(session) => {
                let back = std::mem::take(&mut self.tabs.borrow_mut()[i].back_unsaved);
                if back {
                    self.came_back(i, &session);
                }
                let no_adobe = back && session.lost_adobe_copy();
                let held = self.held(&path, session);
                self.tabs.borrow_mut()[i].held = held;
                self.show(i);
                if no_adobe {
                    win.set_error_text(crate::forms::copy_warning(win.get_rtl()).into());
                }
            }
            Err(Error::CertificateRequired { .. }) => {
                win.set_password_error(crate::portable::key_error(win.get_rtl()))
            }
            Err(Error::PasswordRequired) => win.set_password_error(
                if win.get_rtl() {
                    "كلمة المرور غير صحيحة. حاول مرة أخرى."
                } else {
                    "Incorrect password. Please try again."
                }
                .into(),
            ),
            Err(err) => win.set_password_error(err.to_string().into()),
        }
    }

    /// Close a tab, asking first when it has unsaved changes.
    pub fn close(self: &Rc<Self>, i: usize) {
        let Some(win) = self.free_window() else {
            return;
        };
        if i >= self.tabs.borrow().len() {
            return;
        }
        let waits = match &self.tabs.borrow()[i].held {
            Held::Open(open) => save_as::waits(&open.state),
            _ => false,
        };
        if waits {
            return save_as::stay_open(&win);
        }
        if self.current.get() != Some(i) {
            if !self.tabs.borrow()[i].asks() {
                return self.remove(i);
            }
            self.select(i);
            if self.current.get() != Some(i) {
                return;
            }
        }
        let open = matches!(self.tabs.borrow()[i].held, Held::Open(_));
        let stuck = open && win.invoke_finish_typing();
        if !win.global::<Markup>().get_question().is_empty() {
            return;
        }
        // The answer is about this tab alone, also when the window asked before.
        self.drop_question();
        let changes = stuck || self.tabs.borrow()[i].unsaved();
        let left_out = self.tabs.borrow()[i].left_out();
        win.global::<Tabs>().set_closing_tab(true);
        if changes || left_out || (open && crate::close::has_left_out(&win)) {
            win.global::<CloseQuestion>().set_unapplied(!changes);
            win.global::<CloseQuestion>().invoke_ask();
        } else {
            win.global::<Tabs>().set_closing_tab(false);
            self.remove(i);
        }
    }

    fn remove(self: &Rc<Self>, i: usize) {
        self.asked_from.set(None);
        let shows = self.current.get() == Some(i);
        if let Some(win) = self.weak.upgrade().filter(|_| shows) {
            self.save_reading_place();
            crate::close::file_goes(&win);
        }
        let gone = self.tabs.borrow_mut().remove(i);
        if matches!(gone.held, Held::Waiting) {
            self.stop_waiting();
        }
        self.forget_copy(&gone);
        if let Held::Open(open) = &gone.held {
            open.state.borrow().coming.close();
        }
        match self.current.get() {
            Some(c) if c == i => {
                self.current.set(None);
                self.show_near(i);
                if let (None, Some(win)) = (self.current.get(), self.weak.upgrade()) {
                    clear(&win, None);
                    win.set_sidebar_open(false);
                    self.park(&win);
                    win.set_doc_title("".into());
                    win.set_error_text(self.problem.take().into());
                }
            }
            Some(c) if c > i => self.current.set(Some(c - 1)),
            _ => {}
        }
        self.refresh();
    }

    /// Bring the row of tabs up to date.
    pub(crate) fn refresh(&self) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        let rows = {
            let tabs = self.tabs.borrow();
            let names: Vec<String> = tabs.iter().map(Tab::name).collect();
            tabs.iter()
                .enumerate()
                .map(|(i, tab)| {
                    let twin = names
                        .iter()
                        .enumerate()
                        .any(|(j, n)| j != i && *n == names[i]);
                    let folder = tab.path.parent().and_then(Path::file_name);
                    let title = match folder.filter(|_| twin) {
                        Some(f) => format!(
                            "\u{2068}{}\u{2069} · \u{2068}{}\u{2069}",
                            names[i],
                            f.to_string_lossy()
                        ),
                        None => names[i].clone(),
                    };
                    TabItem {
                        title: title.into(),
                        unsaved: tab.unsaved(),
                    }
                })
                .collect()
        };
        markup::sync_rows(&self.items, rows);
        let current = self.current.get().map_or(-1, |i| i as i32);
        win.global::<Tabs>().set_current(current);
        win.global::<Tabs>().set_untitled(self.untitled());
        if !self.closing.get() {
            self.store();
        }
    }

    fn store(&self) {
        let Some(win) = self.weak.upgrade() else {
            return;
        };
        if !win.global::<Tabs>().get_reopen() {
            return;
        }
        let tabs = self.tabs.borrow();
        let current = tabs
            .iter()
            .take(self.current.get().unwrap_or(0))
            .filter(|tab| !tab.untitled)
            .count();
        let paths: Vec<PathBuf> = tabs
            .iter()
            .filter(|tab| !tab.untitled)
            .map(|t| std::path::absolute(&t.path).unwrap_or_else(|_| t.path.clone()))
            .collect();
        (self.remember)(Some((&paths, current.min(paths.len().saturating_sub(1)))));
    }

    /// The current file was changed, saved or undone.
    pub(crate) fn changed(win: &ViewerWindow) {
        use slint::Model;
        win.global::<Recover>().invoke_edited();
        let ui = win.global::<Tabs>();
        let (Ok(i), items) = (usize::try_from(ui.get_current()), ui.get_items()) else {
            return;
        };
        if let Some(mut item) = items.row_data(i) {
            if item.unsaved != win.get_dirty() {
                item.unsaved = win.get_dirty();
                items.set_row_data(i, item);
            }
        }
    }
}

/// Which of these files are gone. Files on a drive that is missing or does not answer soon count
/// as there, and say what is wrong once they are chosen.
fn missing(files: &[(PathBuf, String)]) -> Vec<bool> {
    let mut missing = vec![false; files.len()];
    let (tx, rx) = mpsc::channel();
    for (i, (path, _)) in files.iter().enumerate() {
        let (tx, path) = (tx.clone(), path.clone());
        let _ = std::thread::Builder::new().spawn(move || {
            let gone = path
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                && !offline(&path);
            let _ = tx.send((i, gone));
        });
    }
    drop(tx);
    let end = Instant::now() + PATIENCE;
    while let Ok((i, gone)) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
        missing[i] = gone;
    }
    missing
}

/// Take away what belongs to the last file, and go to the place kept for the next one.
fn clear(win: &ViewerWindow, view: Option<View>) {
    // While the window still belongs to the last file: a drag there must not end in the next.
    win.invoke_drag_stop();
    win.global::<crate::ReadAloud>().set_reflow(false);
    win.global::<crate::PaperResize>().set_open(false);
    win.global::<crate::PageTools>().invoke_reset();
    win.invoke_forget_place();
    win.global::<Waiting>().set_held(false);
    win.global::<Comparing>().invoke_close();
    win.set_error_text("".into());
    win.set_status("".into());
    win.set_password_error("".into());
    win.set_password_required(false);
    win.set_pending_link_url("".into());
    win.set_partial_notice(false);
    // Asked about the pages of the last file. Without an answer nothing is exported.
    win.global::<ExportQuestion>().set_open(false);
    let marks = win.global::<Markup>();
    marks.set_tool(0);
    win.global::<Signing>().set_open(false);
    #[cfg(not(target_arch = "wasm32"))]
    crate::signatures::clear(win);
    let redacting = win.global::<Redacting>();
    redacting.set_open(false);
    redacting.set_report("".into());
    redacting.set_count(0);
    redacting.set_lost(0);
    redacting.set_over(Default::default());
    redacting.set_unread(Default::default());
    redacting.set_pictures(Default::default());
    redacting.set_divided(Default::default());
    redacting.set_unchecked(Default::default());
    redacting.set_mostly_pictures(Default::default());
    redacting.set_checking(false);
    redacting.set_asks_lost(false);
    // Page numbers written for the last file.
    let splitting = win.global::<Splitting>();
    splitting.set_pages("".into());
    splitting.set_lists("".into());
    splitting.set_applied_pages("".into());
    splitting.set_applied_lists("".into());
    splitting.set_making_pages("".into());
    splitting.set_making_lists("".into());
    let forms = win.global::<Forms>();
    forms.set_available(false);
    forms.set_note("".into());
    forms.set_focused(-1);
    forms.set_menu(false);
    crate::forms::reset_design(win);
    forms.set_version(forms.get_version().wrapping_add(1));
    let layout = win.global::<PageLayout>();
    let place = view.unwrap_or(View {
        page: 1,
        single: win.get_single_page_mode(),
        two: layout.get_two(),
        ..View::default()
    });
    layout.set_two(place.two);
    layout.set_cover(place.cover);
    layout.set_from_right(place.from_right);
    win.set_zoom(place.zoom);
    win.set_rotation(place.rotation);
    win.set_single_page_mode(place.single);
    win.set_organize_mode(place.organize);
    win.set_save_compact(place.compact);
    win.set_allow_decrypt_save(place.decrypt);
    win.set_current_page(place.page);
    win.set_scroll_y(0.0);
}

/// One empty page, to have something to wire the window to.
fn blank() -> Vec<u8> {
    let bodies = [
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
    ];
    let mut out = String::from("%PDF-1.7\n");
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in bodies.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out += &format!("{} 0 obj\n{body}\nendobj\n", i + 1);
    }
    let start = out.len();
    out += &format!(
        "xref\n0 4\n{table}trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
    );
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_empty_page_opens() {
        let session = Session::open_with_limits(blank(), Limits::standalone(), String::new());
        assert_eq!(session.unwrap().document().page_count(), 1);
    }
}
