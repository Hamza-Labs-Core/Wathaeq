// SPDX-License-Identifier: MPL-2.0
//! Asks a drive about a file without holding up the window. A network drive that is gone can take
//! half a minute to say so, and nothing else happens in the window as long as it is waited for.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::Arc;
use std::time::Duration;
use wathaeq_core::Error;

/// How long the window waits before it goes on without an answer.
pub(super) const SOON: Duration = Duration::from_millis(250);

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
        // Some drives cannot say the one name of a file that is there.
        Ok(_) => Answer {
            real: path.canonicalize().ok(),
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

/// Said while a drive is asked for this file.
pub(crate) fn opening(path: &Path, rtl: bool) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if rtl {
        format!("يجري فتح \u{2068}{name}\u{2069}. قد يحتاج القرص إلى بعض الوقت.")
    } else {
        format!("Opening \u{2068}{name}\u{2069}. The drive can take a while.")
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

/// The answer, if it comes in this time.
pub(super) fn wait(answer: &Receiver<Answer>, time: Duration) -> Option<Answer> {
    match answer.recv_timeout(time) {
        Ok(answer) => Some(answer),
        Err(RecvTimeoutError::Timeout) => None,
        // It could not be asked: reading the file says what is wrong.
        Err(RecvTimeoutError::Disconnected) => Some(Answer::default()),
    }
}

/// Call `then` on this thread once the answer is there.
pub(super) fn later(answer: Receiver<Answer>, then: impl FnOnce(Answer) + 'static) {
    slint::Timer::single_shot(Duration::from_millis(50), move || match answer.try_recv() {
        Ok(answer) => then(answer),
        Err(TryRecvError::Empty) => later(answer, then),
        Err(TryRecvError::Disconnected) => then(Answer::default()),
    });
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
