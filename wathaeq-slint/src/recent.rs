// SPDX-License-Identifier: MPL-2.0
//! The files opened last, on the start page and in the command field. The list itself is the one
//! that all Maktab apps share the code of; each app keeps its own on this computer.

use super::{RecentGone, TabSet, ViewerWindow};
use maktab_kit::recent::Shown;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the start page waits for a drive before it says that a file is not there.
const PATIENCE: Duration = Duration::from_millis(2000);

/// Show the files opened last, and add each file that opens from now on. The list is kept in
/// `folder`; without one it lives in this window only.
pub fn install(win: &ViewerWindow, tabs: &Rc<TabSet>, folder: Option<PathBuf>) {
    let set = Rc::downgrade(tabs);
    let shown = maktab_kit::install_recent_files!(
        win,
        crate,
        folder,
        move |_: &ViewerWindow, path: PathBuf| {
            if let Some(set) = set.upgrade() {
                set.open(path);
            }
        }
    );
    look_for_gone(win, shown.clone());
    let weak = win.as_weak();
    tabs.set_opened(Box::new(move |path| {
        shown.opened(path);
        if let Some(win) = weak.upgrade() {
            win.global::<super::RecentFiles>().invoke_refresh();
        }
    }));
}

/// Tell the start page which of its files are not there. A drive that sleeps must not hold up
/// the window, so the files are looked for beside it.
fn look_for_gone(win: &ViewerWindow, shown: Shown) {
    // The last question, and its answer.
    let found = Arc::new(Mutex::new((0u64, Vec::<bool>::new())));
    let ui = win.global::<RecentGone>();
    let (weak, answer) = (win.as_weak(), Arc::clone(&found));
    ui.on_look(move || {
        let files: Vec<PathBuf> = (0..).map_while(|row| shown.path(row)).collect();
        let question = {
            let mut found = answer.lock().unwrap_or_else(|e| e.into_inner());
            found.0 += 1;
            found.0
        };
        if let Some(win) = weak.upgrade() {
            // What was said about other rows does not count for these.
            win.global::<RecentGone>().set_gone(ModelRc::default());
        }
        let (weak, answer) = (weak.clone(), Arc::clone(&answer));
        let _ = std::thread::Builder::new().spawn(move || {
            let gone = gone(files);
            {
                let mut found = answer.lock().unwrap_or_else(|e| e.into_inner());
                if found.0 != question {
                    return;
                }
                found.1 = gone;
            }
            let _ = weak.upgrade_in_event_loop(|win| win.global::<RecentGone>().invoke_found());
        });
    });
    let weak = win.as_weak();
    ui.on_found(move || {
        let gone = found.lock().unwrap_or_else(|e| e.into_inner()).1.clone();
        if let Some(win) = weak.upgrade() {
            let gone = ModelRc::new(VecModel::from(gone));
            win.global::<RecentGone>().set_gone(gone);
        }
    });
}

/// Which of these files are not there now. One that does not answer in time is not there either.
fn gone(files: Vec<PathBuf>) -> Vec<bool> {
    let mut gone = vec![true; files.len()];
    let (tx, rx) = mpsc::channel();
    for (i, path) in files.into_iter().enumerate() {
        let tx = tx.clone();
        let _ = std::thread::Builder::new().spawn(move || {
            let _ = tx.send((i, !path.is_file()));
        });
    }
    drop(tx);
    let end = Instant::now() + PATIENCE;
    while let Ok((i, is_gone)) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
        gone[i] = is_gone;
    }
    gone
}
