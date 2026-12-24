// SPDX-License-Identifier: MPL-2.0
//! The files this run is still writing. When the app has to end before they are done, they go
//! away again, and only they: never a file that something else made.

use std::collections::BTreeSet;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{Error, Result};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Mutex, MutexGuard, PoisonError, RwLock, TryLockError};
use std::time::{Duration, Instant};

/// Set once the app ends. Held for reading while a file is made, so none is made unseen.
static ENDED: RwLock<bool> = RwLock::new(false);
static OURS: Mutex<Ours> = Mutex::new(Ours {
    work: BTreeSet::new(),
    names: Vec::new(),
});

struct Ours {
    /// Files with names of their own, which get their real name when they are done.
    work: BTreeSet<PathBuf>,
    /// Empty files that hold a name until the file that is written for it is done.
    names: Vec<(PathBuf, Mark)>,
}

fn ours() -> MutexGuard<'static, Ours> {
    OURS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What tells an empty file from another one that got its name.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Mark([u64; 4]);

impl Mark {
    /// `None` for a file that has something in it.
    fn of(meta: &Metadata) -> Option<Self> {
        (meta.is_file() && meta.len() == 0).then(|| Self(numbers(meta)))
    }
}

#[cfg(unix)]
fn numbers(meta: &Metadata) -> [u64; 4] {
    use std::os::unix::fs::MetadataExt;
    let (seconds, rest) = (meta.mtime() as u64, meta.mtime_nsec() as u64);
    [meta.dev(), meta.ino(), seconds, rest]
}

#[cfg(windows)]
fn numbers(meta: &Metadata) -> [u64; 4] {
    use std::os::windows::fs::MetadataExt;
    [meta.creation_time(), meta.last_write_time(), 0, 0]
}

#[cfg(not(any(unix, windows)))]
fn numbers(_: &Metadata) -> [u64; 4] {
    [0; 4]
}

/// Make a file that must not exist yet, and note it with `note` before the app can end.
fn make(path: &Path, note: impl FnOnce(&File) -> Result<()>) -> Result<File> {
    let ended = ENDED.read().unwrap_or_else(PoisonError::into_inner);
    if *ended {
        return Err(Error::other("the app is closing"));
    }
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    if let Err(err) = note(&file) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    Ok(file)
}

/// A work file, known until this is dropped.
pub(crate) struct Work(PathBuf);

impl Work {
    pub(crate) fn make(path: PathBuf) -> Result<(Self, File)> {
        let file = make(&path, |_| {
            ours().work.insert(path.clone());
            Ok(())
        })?;
        Ok((Self(path), file))
    }
}

impl Deref for Work {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        ours().work.remove(&self.0);
    }
}

/// A name taken with an empty file, known until this is dropped.
pub(crate) struct Name(PathBuf, Mark);

impl Name {
    pub(crate) fn take(path: &Path) -> Result<Self> {
        let mut mark = Mark([0; 4]);
        drop(make(path, |file| {
            mark = Mark(numbers(&file.metadata()?));
            ours().names.push((path.to_path_buf(), mark));
            Ok(())
        })?);
        Ok(Self(path.to_path_buf(), mark))
    }

    /// Take the empty file away again.
    pub(crate) fn give_back(&self) {
        give_back(&self.0, self.1);
    }
}

impl Drop for Name {
    fn drop(&mut self) {
        ours()
            .names
            .retain(|(path, mark)| (path, *mark) != (&self.0, self.1));
    }
}

/// Only if the file is still the empty one from before.
fn give_back(path: &Path, mark: Mark) {
    if std::fs::symlink_metadata(path).is_ok_and(|meta| Mark::of(&meta) == Some(mark)) {
        let _ = std::fs::remove_file(path);
    }
}

/// The app ends now, whether or not its files are written: remove those that are not done, and
/// make no more. Call this last. A drive that does not answer is waited for `at_most` this long.
pub fn abandon_unfinished_files(at_most: Duration) {
    // Half of it, so that there is time left to remove them.
    let end = Instant::now() + at_most / 2;
    let (done, wait) = mpsc::channel();
    let started = std::thread::Builder::new().spawn(move || {
        loop {
            match ENDED.try_write() {
                Ok(mut ended) => *ended = true,
                Err(TryLockError::Poisoned(ended)) => *ended.into_inner() = true,
                // A drive takes its time to make a file.
                Err(TryLockError::WouldBlock) if Instant::now() < end => {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(TryLockError::WouldBlock) => {}
            }
            break;
        }
        let (work, names) = {
            let ours = ours();
            (ours.work.clone(), ours.names.clone())
        };
        // Without its work file, no name can get its content any more.
        for path in work {
            let _ = std::fs::remove_file(path);
        }
        for (path, mark) in names {
            give_back(&path, mark);
        }
        let _ = done.send(());
    });
    if started.is_ok() {
        let _ = wait.recv_timeout(at_most);
    }
}
