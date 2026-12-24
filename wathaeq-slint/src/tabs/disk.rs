// SPDX-License-Identifier: MPL-2.0
//! Asks a drive about a file without holding up the window. A network drive that is gone can take
//! half a minute to say so, and nothing else happens in the window as long as it is waited for.

use crate::{drives, waiting::Progress};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use wathaeq_core::Error;

/// How long the window waits before it goes on without an answer.
pub(crate) const SOON: Duration = Duration::from_millis(250);

/// What a drive said about a file.
#[derive(Clone, Debug, Default)]
pub struct Answer {
    /// The one name of the file, whichever way it was reached.
    pub real: Option<PathBuf>,
    /// Why it cannot be opened.
    pub problem: Option<String>,
    /// The drive, share or mount is itself missing.
    pub away: bool,
}

/// Asks for one file, and can take as long as the drive does.
pub type Ask = Arc<dyn Fn(&Path) -> Answer + Send + Sync>;

pub(super) fn ask(path: &Path) -> Answer {
    match path.metadata() {
        Ok(_) => Answer {
            real: drives::ask_and_wait(path).map(|said| said.real),
            ..Answer::default()
        },
        Err(err) => Answer {
            problem: Some(
                Error::InvalidPdf(format!("failed to open source file: {err}")).to_string(),
            ),
            away: offline(path),
            ..Answer::default()
        },
    }
}

/// Ask beside the window. Nothing is sent when no thread could start.
pub(super) fn start(ask: &Ask, path: &Path) -> Receiver<Answer> {
    let (tx, rx) = mpsc::channel();
    let (ask, path) = (Arc::clone(ask), path.to_path_buf());
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = tx.send(ask(&path));
    });
    rx
}

/// So many files of one drive are asked for at the same time.
const TOGETHER: usize = 4;

/// The answer about one of several files, and what is heard of its drive meanwhile.
pub(super) type Asked = (Receiver<Answer>, Arc<Progress>);

/// The same for several files. A drive that says nothing holds up none of the others.
pub(super) fn start_all<'a>(ask: &Ask, paths: impl Iterator<Item = &'a Path>) -> Vec<Asked> {
    type Jobs = VecDeque<(PathBuf, Sender<Answer>)>;
    let mut answers = Vec::new();
    let mut drives: HashMap<Option<String>, (Jobs, Arc<Progress>)> = HashMap::new();
    for path in paths {
        let (tx, rx) = mpsc::channel();
        let (jobs, progress) = drives.entry(crate::waiting::drive(path)).or_default();
        jobs.push_back((path.to_path_buf(), tx));
        answers.push((rx, Arc::clone(progress)));
    }
    for (jobs, progress) in drives.into_values() {
        let workers = jobs.len().min(TOGETHER);
        let jobs = Arc::new(Mutex::new(jobs));
        for _ in 0..workers {
            let (ask, jobs) = (Arc::clone(ask), Arc::clone(&jobs));
            let progress = Arc::clone(&progress);
            let _ = std::thread::Builder::new().spawn(move || loop {
                let next = jobs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pop_front();
                let Some((path, tx)) = next else { return };
                let answer = ask(&path);
                // The drive works, so the files whose turn comes later have their full time.
                progress.step();
                let _ = tx.send(answer);
            });
        }
    }
    answers
}

/// The answer, if it comes in this time.
pub(super) fn wait(answer: &Receiver<Answer>, time: Duration) -> Option<Answer> {
    match answer.recv_timeout(time) {
        Ok(answer) => Some(answer),
        Err(RecvTimeoutError::Timeout) => None,
        // It could not be asked: reading the file says what is wrong.
        Err(RecvTimeoutError::Disconnected) => Some(Answer::default()),
    }
}

/// Whether the drive, share or mount of a file that cannot be read is itself missing.
pub(super) fn offline(path: &Path) -> bool {
    let missing = |dir: Option<&Path>| dir.is_none_or(|dir| dir.metadata().is_err());
    if cfg!(windows) {
        return missing(path.ancestors().last());
    }
    let mounts = ["/media", "/run/media", "/mnt", "/Volumes"];
    mounts.iter().any(|mounts| path.starts_with(mounts)) && missing(path.parent())
}
