// SPDX-License-Identifier: MPL-2.0
//! Several files chosen at once. All their drives are asked together, so the window waits once.

use super::disk::{self, SOON};
use super::{TabSet, Wanted};
use crate::files::{about, not_a_document};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

/// What an answer belongs to when nobody waits for that file to show.
const NOBODY: u64 = u64::MAX;

/// The files that cannot be read, each with the reason.
#[derive(Clone, Default)]
struct Failed(Rc<RefCell<Vec<String>>>);

impl Failed {
    fn add(&self, path: &Path, err: String, rtl: bool) {
        let err = not_a_document(path, err, rtl);
        self.0.borrow_mut().push(about(path, err));
    }

    fn text(&self) -> String {
        self.0.borrow().join("\n")
    }
}

impl TabSet {
    /// Open files in tabs of their own, in this order, and say which ones cannot be read. The last
    /// one shows.
    pub fn open_all(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if let [path] = &paths[..] {
            return self.open(path.clone());
        }
        let Some(win) = self.free_window() else {
            return;
        };
        if paths.is_empty() {
            return;
        }
        self.stop_waiting();
        let ask = self.ask.borrow().clone();
        // One that is open and was read is not asked for again.
        let is_new = |path: &Path| {
            let tab = self.find(path, None);
            tab.is_none_or(|i| self.waiting(i).is_some())
        };
        let paths: Vec<_> = paths.into_iter().map(|p| (is_new(&p), p)).collect();
        let new = paths.iter().filter(|(new, _)| *new);
        let mut answers = disk::start_all(&ask, new.map(|(_, p)| p.as_path())).into_iter();
        let asked: Vec<_> = paths
            .into_iter()
            .map(|(new, path)| {
                let answer = if new { answers.next() } else { None };
                (path, answer)
            })
            .collect();
        let end = Instant::now() + SOON;
        let count = asked.len();
        let failed = Failed::default();
        let mut slow = Vec::new();
        for (n, (path, answer)) in asked.into_iter().enumerate() {
            let Some(answer) = answer else {
                if let Some(i) = self.find(&path, None) {
                    self.show_again(i, &path);
                }
                continue;
            };
            match disk::wait(&answer.0, end.saturating_duration_since(Instant::now())) {
                Some(answer) => {
                    if let Err(err) = self.open_found(path.clone(), answer) {
                        failed.add(&path, err, win.get_rtl());
                    }
                }
                None => slow.push((n + 1 == count, path, answer)),
            }
        }
        // Showing a file takes it away.
        let said = failed.text();
        if !said.is_empty() {
            win.set_error_text(said.into());
        }
        for (last, path, answer) in slow {
            let turn = if last { self.turn.get() } else { NOBODY };
            let (file, failed) = (path.clone(), failed.clone());
            self.wait_for(&file, answer, turn, move |set, answer, wanted| {
                set.open_late(path, answer, wanted == Wanted::Now, &failed);
            });
        }
    }

    fn open_late(
        self: &Rc<Self>,
        path: PathBuf,
        answer: disk::Answer,
        chosen: bool,
        failed: &Failed,
    ) {
        let Some(win) = self.window() else { return };
        let before = win.get_error_text();
        let known = failed.text();
        let opened = if chosen {
            self.open_found(path.clone(), answer)
        } else {
            self.add_late(path.clone(), answer)
        };
        if let Err(err) = opened {
            failed.add(&path, err, win.get_rtl());
            win.set_error_text(failed.text().into());
        } else if !known.is_empty()
            && before.starts_with(known.as_str())
            && win.get_error_text().is_empty()
        {
            // This file took the text about the others away.
            win.set_error_text(before);
        }
    }
}
