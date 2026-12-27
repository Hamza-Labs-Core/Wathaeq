// SPDX-License-Identifier: MPL-2.0
//! Search saved PDFs one at a time. Only the small result batches cross to the UI.
use super::{TabSet, Wanted};
use crate::{FolderRow, FolderSearch, ReadAloud, ViewerWindow};
use slint::{ComponentHandle, VecModel};
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use wathaeq_core::{
    search::{snippet, SearchOptions},
    Document, Error, Limits, SearchMatch,
};

#[derive(Clone)]
struct Query {
    text: String,
    options: SearchOptions,
}

enum Event {
    Hits(Arc<PathBuf>, Vec<(SearchMatch, String)>),
    Problem(PathBuf, i32),
    Done,
}

struct Job {
    stop: Arc<AtomicBool>,
    events: mpsc::Receiver<Event>,
}

impl Drop for Job {
    fn drop(&mut self) {
        // Dropping the receiver also releases a worker waiting for room in the queue.
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn scan_file(
    path: &Path,
    limits: Limits,
    query: &Query,
    stop: &AtomicBool,
    tx: &mpsc::SyncSender<Event>,
) -> Result<bool, Error> {
    let proceed = || {
        if stop.load(Ordering::Relaxed) {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    };
    let bytes = crate::read_until(path, limits, proceed)?;
    proceed()?;
    let doc = Document::open(bytes, limits)?;
    let path = Arc::new(path.to_owned());
    let order: Vec<_> = (0..doc.page_count()).collect();
    let capped =
        doc.search_progressive(&query.text, &order, stop, query.options, |text, hits| {
            for batch in hits.chunks(64) {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let rows = batch.iter().map(|&hit| (hit, snippet(text, hit))).collect();
                if tx.send(Event::Hits(path.clone(), rows)).is_err() {
                    break;
                }
            }
        })?;
    proceed()?;
    if capped || doc.truncated() {
        return Ok(true);
    }
    // The progressive search has populated the text cache for every page.
    for page in order {
        proceed()?;
        let text = doc.page_text_cancellable(page, stop)?;
        if text.unknown_letters || text.truncated {
            return Ok(true);
        }
    }
    Ok(false)
}

#[tracing::instrument(
    level = "info", skip_all,
    fields(recursive = recursive, whole_words = query.options.whole_words, exact = query.options.exact)
)]
fn scan(
    root: PathBuf,
    recursive: bool,
    limits: Limits,
    query: Query,
    stop: Arc<AtomicBool>,
    tx: mpsc::SyncSender<Event>,
) {
    let mut dirs = VecDeque::from([root]);
    let mut files = 0usize;
    let mut problems = 0usize;
    let mut problem = |path, reason| {
        problems += 1;
        tracing::debug!(
            reason,
            "folder search could not read a complete file or directory"
        );
        let _ = tx.send(Event::Problem(path, reason));
    };
    while let Some(dir) = dirs.pop_front() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            problem(dir, 1);
            continue;
        };
        // read_dir has no defined order. Order just this directory, keeping the
        // parent files first and queuing child folders in the same name order.
        let mut ordered = BTreeMap::new();
        for entry in entries {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let Ok(entry) = entry else {
                problem(dir.clone(), 1);
                continue;
            };
            ordered.insert(entry.path(), entry.file_type());
        }
        for (path, kind) in ordered {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let Ok(kind) = kind else {
                problem(path, 1);
                continue;
            };
            // Never follow directory links or junctions back into a parent.
            if kind.is_dir() {
                if recursive && !kind.is_symlink() {
                    dirs.push_back(path);
                }
                continue;
            }
            if path
                .extension()
                .is_none_or(|ext| !ext.eq_ignore_ascii_case("pdf"))
            {
                continue;
            }
            if !kind.is_file() {
                problem(path, 1);
                continue;
            }
            files += 1;
            let result = catch_unwind(AssertUnwindSafe(|| {
                scan_file(&path, limits, &query, &stop, &tx)
            }));
            if stop.load(Ordering::Relaxed) {
                return;
            }
            match result {
                Ok(Ok(false)) => {}
                Ok(Ok(true)) => problem(path, 3),
                Ok(Err(Error::PasswordRequired | Error::EncryptionUnsupported(_))) => {
                    problem(path, 2)
                }
                _ => problem(path, 1),
            }
        }
    }
    tracing::info!(files, problems, "folder search finished");
    let _ = tx.send(Event::Done);
}

#[derive(Default)]
struct Search {
    job: Option<Job>,
    query: Option<Query>,
    targets: Vec<Option<(Arc<PathBuf>, SearchMatch)>>,
    rows: Rc<VecModel<FolderRow>>,
}

fn file_name(path: &Path) -> slint::SharedString {
    let name = path.file_name().unwrap_or(path.as_os_str());
    slint::SharedString::from(&*name.to_string_lossy())
}

impl Search {
    fn drain(&mut self, win: &ViewerWindow) {
        let ui = win.global::<FolderSearch>();
        // Bound the work in a frame so Stop remains responsive on very common words.
        for _ in 0..8 {
            let Some(job) = self.job.as_ref() else { break };
            match job.events.try_recv() {
                Ok(Event::Hits(path, batch)) => {
                    let file = slint::SharedString::from(&*path.to_string_lossy());
                    let name = file_name(&path);
                    ui.set_hits(ui.get_hits() + batch.len() as i32);
                    for (hit, context) in batch {
                        self.targets.push(Some((path.clone(), hit)));
                        self.rows.push(FolderRow {
                            name: name.clone(),
                            file: file.clone(),
                            page: hit.page as i32 + 1,
                            context: context.into(),
                            problem: 0,
                        });
                    }
                }
                Ok(Event::Problem(path, problem)) => {
                    self.targets.push(None);
                    self.rows.push(FolderRow {
                        name: file_name(&path),
                        file: slint::SharedString::from(&*path.to_string_lossy()),
                        problem,
                        ..Default::default()
                    });
                    ui.set_problems(ui.get_problems() + 1);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                end => {
                    self.job = None;
                    ui.set_busy(false);
                    ui.set_failed(end.is_err());
                    break;
                }
            }
        }
    }
}

impl TabSet {
    /// A native folder picker may return a path that isn't UTF-8. Keep the original.
    pub fn choose_search_folder(&self, path: PathBuf) {
        if let Some(win) = self.free_window() {
            let ui = win.global::<FolderSearch>();
            if ui.get_busy() {
                return;
            }
            ui.set_folder(slint::SharedString::from(&*path.to_string_lossy()));
            self.search_folder.replace(Some(path));
        }
    }

    pub(super) fn bind_folder_search(self: &Rc<Self>, win: &ViewerWindow) {
        let ui = win.global::<FolderSearch>();
        let search = Rc::new(RefCell::new(Search::default()));
        ui.set_available(true);
        ui.set_items(search.borrow().rows.clone().into());
        let (tabs, state) = (self.clone(), search.clone());
        ui.on_start(move || {
            let (Some(win), Some(folder)) =
                (tabs.free_window(), tabs.search_folder.borrow().clone())
            else {
                return;
            };
            let ui = win.global::<FolderSearch>();
            let query = Query {
                text: ui.get_query().to_string(),
                options: SearchOptions {
                    whole_words: ui.get_whole(),
                    exact: ui.get_exact(),
                },
            };
            if query.text.trim().is_empty() {
                return;
            }
            let mut state = state.borrow_mut();
            state.job = None;
            state.targets.clear();
            state.rows.set_vec(Vec::new());
            state.query = Some(query.clone());
            ui.set_hits(0);
            ui.set_problems(0);
            ui.set_chosen(0);
            ui.set_stopped(false);
            ui.set_started(true);
            let (tx, events) = mpsc::sync_channel(16);
            let stop = Arc::<AtomicBool>::default();
            let (flag, limits, recursive) = (stop.clone(), tabs.limits, ui.get_recursive());
            let started = std::thread::Builder::new()
                .name("wathaeq-folder-search".into())
                .spawn(move || scan(folder, recursive, limits, query, flag, tx));
            ui.set_failed(started.is_err());
            ui.set_busy(started.is_ok());
            if started.is_ok() {
                state.job = Some(Job { stop, events })
            }
        });
        let (weak, state) = (win.as_weak(), search.clone());
        ui.on_stop(move || {
            if let Some(win) = weak.upgrade() {
                let ui = win.global::<FolderSearch>();
                if state.borrow_mut().job.take().is_some() {
                    tracing::info!(hits = ui.get_hits(), "folder search stopped");
                    ui.set_stopped(true);
                    ui.set_busy(false);
                }
            }
        });
        let (weak, state) = (win.as_weak(), search.clone());
        ui.on_drain(move || {
            if let Some(win) = weak.upgrade() {
                state.borrow_mut().drain(&win);
            }
        });
        let tabs = self.clone();
        ui.on_activate(move |index| {
            let state = search.borrow();
            let Some(Some((path, hit))) = state.targets.get(index as usize) else {
                return;
            };
            let Some(query) = state.query.clone() else {
                return;
            };
            tabs.show_hit(path.as_ref().clone(), *hit, query);
        });
    }

    fn show_hit(self: &Rc<Self>, path: PathBuf, hit: SearchMatch, query: Query) {
        if self.free_window().is_none() {
            return;
        }
        self.when_answered(&path.clone(), false, move |tabs, answer, wanted| {
            if wanted != Wanted::Now {
                return;
            }
            let Some(win) = tabs.free_window() else {
                return;
            };
            let real = answer.real.clone();
            if let Err(err) = tabs.open_found(path.clone(), answer) {
                win.set_error_text(crate::files::about(&path, err).into());
                return;
            }
            if tabs.current.get() != tabs.find(&path, real.as_deref()) || tabs.showing().is_none() {
                return;
            }
            tracing::info!(page = hit.page, "opening folder search result");
            win.global::<ReadAloud>().set_reflow(false);
            win.set_organize_mode(false);
            win.invoke_forget_place();
            win.invoke_find(Default::default(), false);
            win.set_whole_words(query.options.whole_words);
            win.set_exact_letters(query.options.exact);
            win.invoke_find_text(query.text.into());
            win.set_results_open(false);
            win.global::<FolderSearch>().invoke_reveal(
                hit.page as i32,
                hit.start as i32,
                hit.end as i32,
            );
        });
    }
}
