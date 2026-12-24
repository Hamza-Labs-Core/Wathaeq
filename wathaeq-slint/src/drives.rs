// SPDX-License-Identifier: MPL-2.0
//! Which file a path leads to, without waiting for a drive that is gone. A save must never write
//! over a file that is open elsewhere in the window, whatever name it has there. That is asked of
//! each file when it opens and remembered, for its drive can be gone by the time of the save.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Long enough for a drive that is there. After that, what is remembered counts.
pub const SOON: Duration = Duration::from_millis(500);
/// For the drive that is written to. One that sleeps takes some seconds to wake up.
pub const PATIENT: Duration =
    Duration::from_secs(if cfg!(feature = "test-probe") { 1 } else { 10 });

/// The drive and the number of a file on it, which all its names share.
type Id = (u64, u64);

/// What tells a file from all others.
#[derive(Clone, Debug)]
pub(crate) struct Identity {
    /// Its one name, whichever way it was reached.
    pub(crate) real: PathBuf,
    id: Option<Id>,
}

impl Identity {
    fn is(&self, other: &Self) -> bool {
        (self.id.is_some() && self.id == other.id) || is_one_name(&self.real, &other.real)
    }
}

#[derive(Default)]
struct Entry {
    known: Option<Identity>,
    /// Since when the drive has not answered.
    asked: Option<Instant>,
}

#[derive(Default)]
struct Drives {
    files: Mutex<HashMap<PathBuf, Entry>>,
    answered: Condvar,
}

static DRIVES: LazyLock<Drives> = LazyLock::new(Drives::default);

fn files() -> MutexGuard<'static, HashMap<PathBuf, Entry>> {
    DRIVES.files.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The path from the root, without asking a drive.
fn whole(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(windows)]
fn is_one_name(a: &Path, b: &Path) -> bool {
    // The system answers with a prefix that nobody types.
    let plain = |path: &Path| {
        let text = path.to_string_lossy();
        match text.strip_prefix(r"\\?\UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => text.strip_prefix(r"\\?\").unwrap_or(&text).to_string(),
        }
    };
    plain(a).eq_ignore_ascii_case(&plain(b))
}

#[cfg(not(windows))]
fn is_one_name(a: &Path, b: &Path) -> bool {
    a == b
}

#[cfg(unix)]
fn id_of(path: &Path) -> Option<Id> {
    use std::os::unix::fs::MetadataExt;
    let meta = path.metadata().ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn id_of(path: &Path) -> Option<Id> {
    let file = std::fs::File::open(path).ok()?;
    let info = winapi_util::file::information(&file).ok()?;
    // Some drives have no numbers.
    let id = (info.volume_serial_number(), info.file_index());
    (id.1 != 0).then_some(id)
}

#[cfg(not(any(unix, windows)))]
fn id_of(_: &Path) -> Option<Id> {
    None
}

/// The one name of a file, or the one it would have when it is not there yet.
fn name_of(path: &Path) -> Option<PathBuf> {
    path.canonicalize().ok().or_else(|| {
        let folder = path.parent()?;
        let folder = if folder.as_os_str().is_empty() {
            Path::new(".")
        } else {
            folder
        };
        Some(folder.canonicalize().ok()?.join(path.file_name()?))
    })
}

/// Ask the drive and wait for it as long as it takes. `None` when it can't say.
fn look(path: &Path) -> Option<Identity> {
    #[cfg(feature = "test-probe")]
    while is_silent(path) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let id = id_of(path);
    let real = name_of(path).or_else(|| {
        // Some drives don't tell the one name of a file. Then it is the first name it was seen by.
        id?;
        let same: Vec<Identity> = files()
            .iter()
            .filter(|(other, _)| *other != path)
            .filter_map(|(other, entry)| Some((other, entry.known.as_ref()?)))
            .filter(|(_, known)| known.id == id)
            .map(|(other, _)| Identity {
                real: other.clone(),
                id,
            })
            .collect();
        // Another file can have got the number since.
        let first = same.into_iter().find(|known| id_of(&known.real) == id);
        Some(first.map_or_else(|| whole(path), |known| known.real))
    })?;
    Some(Identity { real, id })
}

/// Keep what a drive said. What it said before stays when it can't say now.
fn keep(path: &Path, said: Option<&Identity>) {
    let mut files = files();
    let entry = files.entry(path.to_path_buf()).or_default();
    entry.asked = None;
    if let Some(said) = said {
        entry.known = Some(said.clone());
    }
    drop(files);
    DRIVES.answered.notify_all();
}

/// Ask the drive, wait for it, and remember what it says. Not for the thread of the window,
/// unless the drive has just answered.
pub(crate) fn ask_and_wait(path: &Path) -> Option<Identity> {
    let said = look(path);
    keep(path, said.as_ref());
    said
}

/// Ask beside the window, and remember what the drive says once it does.
pub(crate) fn ask(path: &Path) {
    let mut files = files();
    let entry = files.entry(path.to_path_buf()).or_default();
    if entry.asked.is_some() {
        return;
    }
    entry.asked = Some(Instant::now());
    drop(files);
    let asked = path.to_path_buf();
    let started = std::thread::Builder::new().spawn(move || {
        ask_and_wait(&asked);
    });
    if started.is_err() {
        keep(path, None);
    }
}

/// Wait until the drive has said something about this file. One that was asked earlier and has
/// not answered yet is not waited for again.
fn wait(path: &Path, time: Duration) -> bool {
    let mut files = files();
    loop {
        let Some(since) = files.get(path).and_then(|entry| entry.asked) else {
            return true;
        };
        let left = time.saturating_sub(since.elapsed());
        if left.is_zero() {
            return false;
        }
        let woken = DRIVES.answered.wait_timeout(files, left);
        files = woken.unwrap_or_else(PoisonError::into_inner).0;
    }
}

/// Whether the drive of this file says anything in this time, also that the file is not there.
pub fn answers(path: &Path, time: Duration) -> bool {
    ask(path);
    wait(path, time)
}

/// Whether both paths lead to the same file. Waits for their drives.
pub fn is_same_file(a: &Path, b: &Path) -> bool {
    let of = |path: &Path| {
        look(path).unwrap_or_else(|| Identity {
            real: whole(path),
            id: None,
        })
    };
    of(a).is(&of(b))
}

/// Files that must not be written over.
pub struct InUse(Vec<Identity>);

impl InUse {
    /// Their drives are asked once, all together, and only for a short time. When one does not
    /// answer, what it said when the file opened counts.
    pub fn of<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Self {
        let paths: Vec<&PathBuf> = paths.into_iter().collect();
        paths.iter().for_each(|path| ask(path));
        let identities = paths.iter().map(|path| {
            wait(path, SOON);
            let known = files().get(*path).and_then(|entry| entry.known.clone());
            known.unwrap_or_else(|| Identity {
                real: whole(path),
                id: None,
            })
        });
        Self(identities.collect())
    }

    /// Whether a save to `target` would write over one of them. The drive of `target` is one that
    /// has just answered.
    pub fn has(&self, target: &Path) -> bool {
        let named = Identity {
            real: whole(target),
            id: None,
        };
        let real = look(target);
        self.0
            .iter()
            .any(|file| file.is(&named) || real.as_ref().is_some_and(|real| file.is(real)))
    }
}

#[cfg(feature = "test-probe")]
static SILENT: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[cfg(feature = "test-probe")]
fn is_silent(path: &Path) -> bool {
    let silent = SILENT.lock().unwrap_or_else(PoisonError::into_inner);
    silent.iter().any(|folder| path.starts_with(folder))
}

/// The drive of a folder says nothing as long as this is there.
#[cfg(feature = "test-probe")]
pub struct Silence(PathBuf);

/// Let a folder stand in for a drive that is gone.
#[cfg(feature = "test-probe")]
pub fn silence(folder: &Path) -> Silence {
    let mut silent = SILENT.lock().unwrap_or_else(PoisonError::into_inner);
    silent.push(folder.to_path_buf());
    Silence(folder.to_path_buf())
}

#[cfg(feature = "test-probe")]
impl Drop for Silence {
    fn drop(&mut self) {
        let mut silent = SILENT.lock().unwrap_or_else(PoisonError::into_inner);
        silent.retain(|folder| *folder != self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_known_by_all_its_names() {
        let folder = std::env::temp_dir().join(format!("wathaeq-drives-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("inside")).unwrap();
        let (file, other) = (folder.join("a.pdf"), folder.join("b.pdf"));
        std::fs::write(&file, b"a").unwrap();
        std::fs::write(&other, b"a").unwrap();
        let hard = folder.join("hard.pdf");
        std::fs::hard_link(&file, &hard).unwrap();
        let around = folder.join("inside").join("..").join("a.pdf");

        let used = InUse::of([&file]);
        for name in [&file, &hard, &around] {
            assert!(used.has(name) && is_same_file(&file, name), "{name:?}");
        }
        assert!(!used.has(&other) && !is_same_file(&file, &other));
        // One that is not there yet has a name as well.
        let new = folder.join("new.pdf");
        let used = InUse::of([&new]);
        assert!(used.has(&folder.join("inside").join("..").join("new.pdf")));
        assert!(!used.has(&file));
        // Without an answer now, the earlier one stays.
        keep(&file, None);
        assert!(files()
            .get(&file)
            .is_some_and(|entry| entry.known.is_some()));
        std::fs::remove_dir_all(folder).unwrap();
    }
}
