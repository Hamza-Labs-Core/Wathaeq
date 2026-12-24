// SPDX-License-Identifier: MPL-2.0
//! The files opened last, on the start page and in the command field. The list itself is the one
//! that all Maktab apps share the code of; each app keeps its own on this computer.

use super::{PaletteItem, RecentFiles, RecentGone, TabSet, ViewerWindow};
use maktab_kit::recent::Shown;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Show the files opened last, and add each file that opens from now on. The list is kept in
/// `folder`; without one it lives in this window only.
pub fn install(win: &ViewerWindow, tabs: &Rc<TabSet>, folder: Option<PathBuf>) {
    install_beside(win, tabs, folder, &std::env::temp_dir());
}

/// [`install`], with another folder for the files that are only there for a while, such as the
/// attachments of a mail. They are not kept in the list.
pub fn install_beside(
    win: &ViewerWindow,
    tabs: &Rc<TabSet>,
    folder: Option<PathBuf>,
    passing: &Path,
) {
    let shown =
        maktab_kit::install_recent_files!(win, crate, folder, |_: &ViewerWindow, _: PathBuf| {});
    let list = Rc::new(List {
        win: win.as_weak(),
        tabs: Rc::downgrade(tabs),
        shown,
        known: Arc::default(),
        turn: Cell::new(0),
        opening: RefCell::new(None),
    });
    // These take the place of the ones that the Kit has just set.
    let ui = win.global::<RecentFiles>();
    let l = Rc::clone(&list);
    ui.on_open(move |row| l.open(row));
    let l = Rc::clone(&list);
    ui.on_commands(move |base, query, first| l.commands(&base, &query, first));
    let ui = win.global::<RecentGone>();
    let l = Rc::clone(&list);
    ui.on_look(move || l.look());
    let l = Rc::clone(&list);
    ui.on_found(move || l.say());
    let l = Rc::clone(&list);
    ui.on_pin(move |row, at| l.pin(row, at));

    let mut passing = vec![passing.to_path_buf()];
    passing.extend(passing[0].canonicalize());
    tabs.set_opened(Box::new(move |path| {
        list.settle();
        // A folder can have two names, for example a short one.
        let real = path.canonicalize();
        let paths = [Some(path), real.as_deref().ok()];
        if (paths.iter().flatten()).any(|path| passing.iter().any(|p| path.starts_with(p))) {
            return;
        }
        list.shown.opened(path);
        if let Some(win) = list.win.upgrade() {
            win.global::<RecentFiles>().invoke_refresh();
        }
    }));
}

/// What is known about a file of the list.
#[derive(Clone, Copy, Default)]
struct Known {
    /// Its drive has not answered yet.
    asked: bool,
    gone: bool,
}

type Answers = Arc<Mutex<HashMap<PathBuf, Known>>>;

fn lock(known: &Answers) -> MutexGuard<'_, HashMap<PathBuf, Known>> {
    known.lock().unwrap_or_else(PoisonError::into_inner)
}

struct List {
    win: slint::Weak<ViewerWindow>,
    tabs: std::rc::Weak<TabSet>,
    shown: Shown,
    known: Answers,
    /// Goes up with each file that opens or is asked for: an answer about an older one is late.
    turn: Cell<u64>,
    /// The file that a drive has to answer for, and what the status bar says about it.
    opening: RefCell<Option<(PathBuf, SharedString)>>,
}

impl List {
    fn is_printing(&self) -> bool {
        let win = self.win.upgrade();
        win.is_some_and(|win| win.global::<crate::PrintState>().get_open())
    }

    fn paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        (0..).map_while(|row| self.shown.path(row))
    }

    fn row_of(&self, path: &Path) -> i32 {
        let at = self.paths().position(|p| p == path);
        at.map_or(-1, |at| at as i32)
    }

    /// Ask for each file whether it is there. A drive that sleeps must not hold up the window, so
    /// they are asked beside it, and a file is only gone once its drive said so.
    fn look(&self) {
        let paths: Vec<PathBuf> = self.paths().collect();
        {
            let mut known = lock(&self.known);
            known.retain(|path, k| k.asked || paths.contains(path));
        }
        for path in paths {
            {
                let mut known = lock(&self.known);
                let one = known.entry(path.clone()).or_default();
                if std::mem::replace(&mut one.asked, true) {
                    continue;
                }
            }
            let (weak, known, asked) = (self.win.clone(), Arc::clone(&self.known), path.clone());
            let started = std::thread::Builder::new().spawn(move || {
                let gone = !asked.is_file();
                lock(&known).insert(asked, Known { asked: false, gone });
                let _ = weak.upgrade_in_event_loop(|win| win.global::<RecentGone>().invoke_found());
            });
            if started.is_err() {
                lock(&self.known).remove(&path);
            }
        }
        self.say();
    }

    /// Show what is known about the rows as they are now.
    fn say(&self) {
        let Some(win) = self.win.upgrade() else {
            return;
        };
        let gone: Vec<bool> = {
            let known = lock(&self.known);
            self.paths()
                .map(|path| known.get(&path).is_some_and(|k| k.gone))
                .collect()
        };
        let ui = win.global::<RecentGone>();
        ui.set_gone(ModelRc::new(VecModel::from(gone)));
        let opening = self.opening.borrow();
        ui.set_opening(opening.as_ref().map_or(-1, |(path, _)| self.row_of(path)));
    }

    /// Pin a file or let it go. Says where the file of the row `at` is after that.
    fn pin(&self, row: i32, at: i32) -> i32 {
        let kept = self.shown.path(at);
        if let Some(win) = self.win.upgrade() {
            win.global::<RecentFiles>().invoke_pin(row);
        }
        self.say();
        kept.map_or(at, |path| self.row_of(&path))
    }

    fn open(self: &Rc<Self>, row: i32) {
        // The document rests behind the print window.
        if self.is_printing() {
            return;
        }
        let Some(path) = self.shown.path(row) else {
            return;
        };
        self.settle();
        let turn = self.turn.get();
        *self.opening.borrow_mut() = Some((path.clone(), SharedString::new()));
        let list = Rc::clone(self);
        maktab_kit::files::when_found(path, move |path, found| {
            if list.turn.get() == turn {
                list.settle();
                list.answered(path, found);
            }
        });
        // Not answered at once.
        if self.turn.get() == turn {
            if let Some(win) = self.win.upgrade() {
                let mut opening = self.opening.borrow_mut();
                if let Some((path, said)) = opening.as_mut() {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    let text = if win.get_rtl() {
                        format!("يجري فتح \u{2068}{name}\u{2069}. قد يحتاج القرص إلى بعض الوقت.")
                    } else {
                        format!("Opening \u{2068}{name}\u{2069}. The drive can take a while.")
                    };
                    *said = text.into();
                    win.set_status(said.clone());
                }
            }
            self.say();
        }
    }

    fn answered(&self, path: PathBuf, found: bool) {
        if found {
            if let Some(tabs) = self.tabs.upgrade() {
                tabs.open(path);
            }
        } else if let Some(win) = self.win.upgrade() {
            let name = self.shown.missing(path);
            win.global::<RecentFiles>().set_missing(name.into());
        }
    }

    /// Another file opens or is asked for, so nobody waits for this one any more.
    fn settle(&self) {
        self.turn.set(self.turn.get() + 1);
        let Some((_, said)) = self.opening.take() else {
            return;
        };
        if let Some(win) = self.win.upgrade() {
            if !said.is_empty() && win.get_status() == said {
                win.set_status("".into());
            }
        }
        self.say();
    }

    /// The commands, and after them the files whose name or folder matches. The start of a long
    /// folder is not shown, but it is searched.
    fn commands(
        &self,
        base: &ModelRc<PaletteItem>,
        query: &str,
        first: i32,
    ) -> ModelRc<PaletteItem> {
        if self.is_printing() {
            return base.clone();
        }
        let mut rows: Vec<PaletteItem> = base.iter().collect();
        for ((id, row), path) in (first..).zip(self.shown.rows()).zip(self.paths()) {
            let folder = path.parent().unwrap_or(Path::new("")).to_string_lossy();
            if maktab_kit::commands::matches(query, &[&*row.name, &*folder]) {
                let text = row.line();
                rows.push(PaletteItem {
                    id,
                    ar: format!("فتح {text}").into(),
                    en: format!("Open {text}").into(),
                    keys: "".into(),
                });
            }
        }
        ModelRc::new(VecModel::from(rows))
    }
}
