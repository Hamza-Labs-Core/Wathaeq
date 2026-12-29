// SPDX-License-Identifier: MPL-2.0
//! Which file a path leads to, without waiting for a drive that is gone. A save must never write
//! over a file that is open elsewhere in the window, whatever name it has there. That is asked of
//! each file when it opens and remembered, for its drive can be gone by the time of the save.

use std::collections::HashMap;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Long enough for a drive that is there. After that, what is remembered counts.
pub const SOON: Duration = Duration::from_millis(500);
/// For the drive that is written to. One that sleeps takes some seconds to wake up.
pub const PATIENT: Duration =
    Duration::from_secs(if cfg!(feature = "test-probe") { 2 } else { 10 });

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
    /// Whether both are one file. Some network drives give one number to several files, so
    /// `fresh` ones, whose drives have just answered, are looked at once more. Otherwise the
    /// number counts: rather a save under another name than one over a file that is open.
    fn is(&self, other: &Self, fresh: bool) -> bool {
        if is_one_name(&self.real, &other.real) {
            return true;
        }
        if self.id.is_none() || self.id != other.id {
            return false;
        }
        let apart = fresh && are_apart(&self.real, &other.real);
        if apart {
            tracing::warn!("a drive gave one number to two files");
        }
        !apart
    }
}

/// Whether two names with one number are certainly two files: these have another size or were
/// written at another time. Each is read twice, because one file can change in between.
fn are_apart(a: &Path, b: &Path) -> bool {
    let facts = |path: &Path| {
        let meta = path.metadata().ok()?;
        Some((meta.len(), meta.modified().ok()?))
    };
    let (Some(one), Some(two)) = (facts(a), facts(b)) else {
        return false;
    };
    one != two && facts(a) == Some(one) && facts(b) == Some(two)
}

#[derive(Default)]
struct Entry {
    known: Option<Identity>,
    /// Since when the drive has not answered.
    asked: Option<Instant>,
    /// Why neither the file nor its folder could be reached the last time.
    failed: Option<ErrorKind>,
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

/// Whether there is something at `path`, a link too.
pub fn at(path: &Path) -> Result<std::fs::Metadata> {
    #[cfg(feature = "test-probe")]
    trouble(path)?;
    path.symlink_metadata()
}

/// The file is there, or at least its folder.
fn reach(path: &Path) -> Result<()> {
    #[cfg(feature = "test-probe")]
    trouble(path)?;
    match path.metadata() {
        // The folder counts for a file that is not there, or that only its name keeps closed.
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::PermissionDenied
            ) =>
        {
            let folder = path.parent().filter(|p| !p.as_os_str().is_empty());
            folder.unwrap_or(Path::new(".")).metadata().map(drop)
        }
        found => found.map(drop),
    }
}

/// Ask the drive and wait for it as long as it takes. `None` when it can't say which file it is.
fn look(path: &Path) -> Result<Option<Identity>> {
    // One question is enough for a drive that is gone: each can take a while.
    reach(path)?;
    Ok(identity(path))
}

fn identity(path: &Path) -> Option<Identity> {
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
        let first = same
            .into_iter()
            .find(|known| id_of(&known.real) == id && !are_apart(&known.real, path));
        Some(first.map_or_else(|| whole(path), |known| known.real))
    })?;
    Some(Identity { real, id })
}

/// Keep what a drive said. What it said before stays when it can't say now.
fn keep(path: &Path, said: Option<&Identity>, failed: Option<ErrorKind>) {
    let mut files = files();
    let entry = files.entry(path.to_path_buf()).or_default();
    entry.asked = None;
    entry.failed = failed;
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
    let failed = said.as_ref().err().map(Error::kind);
    let said = said.ok().flatten();
    keep(path, said.as_ref(), failed);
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
        keep(path, None, None);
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

/// Whether the file or its folder can be reached, and otherwise why not. A drive that says nothing
/// in this time has timed out.
pub fn check(path: &Path, time: Duration) -> std::result::Result<(), ErrorKind> {
    ask(path);
    if !wait(path, time) {
        return Err(ErrorKind::TimedOut);
    }
    match files().get(path).and_then(|entry| entry.failed) {
        Some(kind) => Err(kind),
        None => Ok(()),
    }
}

/// Whether the file or its folder can be reached in this time.
pub fn answers(path: &Path, time: Duration) -> bool {
    check(path, time).is_ok()
}

/// The drive has not answered soon, and it is not given up yet.
pub(crate) fn keeps_waiting(path: &Path) -> bool {
    ask(path);
    !wait(path, SOON) && is_waited_for(path)
}

/// The same, without waiting or asking again.
pub(crate) fn is_waited_for(path: &Path) -> bool {
    let asked = files().get(path).and_then(|entry| entry.asked);
    asked.is_some_and(|since| since.elapsed() < PATIENT)
}

/// Whether both paths lead to the same file. Waits for their drives.
pub fn is_same_file(a: &Path, b: &Path) -> bool {
    let of = |path: &Path| {
        look(path).ok().flatten().unwrap_or_else(|| Identity {
            real: whole(path),
            id: None,
        })
    };
    of(a).is(&of(b), true)
}

/// Do something that asks a drive beside the window, which goes on meanwhile. `None` when it could
/// not be done at all.
#[cfg(not(target_arch = "wasm32"))]
pub async fn beside<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    crate::selection::worker(work).await
}

/// Files that must not be written over, and whether the drive of each has just answered.
pub struct InUse(Vec<(Identity, bool)>);

impl InUse {
    /// Their drives are asked once, all together, and only for a short time. When one does not
    /// answer, what it said when the file opened counts.
    pub fn of<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Self {
        let paths: Vec<&PathBuf> = paths.into_iter().collect();
        paths.iter().for_each(|path| ask(path));
        let identities = paths.iter().map(|path| {
            let answered = wait(path, SOON);
            let files = files();
            let entry = files.get(*path);
            let fresh = answered && entry.is_some_and(|entry| entry.failed.is_none());
            let known = entry.and_then(|entry| entry.known.clone());
            let known = known.unwrap_or_else(|| Identity {
                real: whole(path),
                id: None,
            });
            (known, fresh)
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
        let real = look(target).ok().flatten();
        self.0.iter().any(|(file, fresh)| {
            file.is(&named, *fresh) || real.as_ref().is_some_and(|real| file.is(real, *fresh))
        })
    }
}

#[cfg(feature = "test-probe")]
static GONE: Mutex<Vec<(PathBuf, Option<ErrorKind>)>> = Mutex::new(Vec::new());

/// Do as a drive that is gone, for a path on one.
#[cfg(feature = "test-probe")]
fn trouble(path: &Path) -> Result<()> {
    loop {
        let gone = GONE.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let how = gone
            .into_iter()
            .find(|(folder, _)| path.starts_with(folder));
        let Some((_, how)) = how else { return Ok(()) };
        if let Some(kind) = how {
            std::thread::sleep(Duration::from_millis(50));
            return Err(kind.into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The drive of a folder is gone as long as this is there.
#[cfg(feature = "test-probe")]
pub struct Gone(PathBuf);

#[cfg(feature = "test-probe")]
fn lose(folder: &Path, how: Option<ErrorKind>) -> Gone {
    let mut gone = GONE.lock().unwrap_or_else(PoisonError::into_inner);
    gone.push((folder.to_path_buf(), how));
    Gone(folder.to_path_buf())
}

/// Let a folder stand in for a drive that says nothing.
#[cfg(feature = "test-probe")]
pub fn silence(folder: &Path) -> Gone {
    lose(folder, None)
}

/// Let a folder stand in for a drive that answers everything with this error, after a while.
#[cfg(feature = "test-probe")]
pub fn fail(folder: &Path, how: ErrorKind) -> Gone {
    lose(folder, Some(how))
}

#[cfg(feature = "test-probe")]
static STUCK: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// The drive of a folder stops in the middle of every file as long as this is there.
#[cfg(feature = "test-probe")]
pub struct Stuck(PathBuf);

/// Let a folder stand in for a drive that hands out the beginning of a file and then says nothing.
#[cfg(feature = "test-probe")]
pub fn stick(folder: &Path) -> Stuck {
    let mut stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner);
    stuck.push(folder.to_path_buf());
    Stuck(folder.to_path_buf())
}

#[cfg(feature = "test-probe")]
impl Drop for Stuck {
    fn drop(&mut self) {
        let mut stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner);
        stuck.retain(|folder| *folder != self.0);
    }
}

/// Wait as long as the drive of this file is stuck.
#[cfg(feature = "test-probe")]
pub(crate) fn hold(path: &Path) {
    let is_stuck = || {
        let stuck = STUCK.lock().unwrap_or_else(PoisonError::into_inner);
        stuck.iter().any(|folder| path.starts_with(folder))
    };
    while is_stuck() {
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(feature = "test-probe")]
impl Drop for Gone {
    fn drop(&mut self) {
        let mut gone = GONE.lock().unwrap_or_else(PoisonError::into_inner);
        gone.retain(|(folder, _)| *folder != self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two files of a drive that numbers them alike are two files, once it can be asked.
    #[test]
    fn one_number_for_two_files_does_not_make_them_one() {
        let folder = std::env::temp_dir().join(format!("wathaeq-numbers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let file = |name: &str, text: &str| {
            let path = folder.join(name);
            std::fs::write(&path, text).unwrap();
            Identity {
                real: path.canonicalize().unwrap(),
                id: Some((7, 7)),
            }
        };
        let (a, b) = (file("a.pdf", "a"), file("b.pdf", "longer"));
        assert!(a.is(&a, true) && !a.is(&b, true) && !b.is(&a, true));
        // Nobody can look: rather another name than one file over the other.
        assert!(a.is(&b, false));
        let gone = Identity {
            real: folder.join("gone.pdf"),
            ..a.clone()
        };
        assert!(a.is(&gone, true));
        // One file with two names has one number and nothing that tells them apart.
        let hard = folder.join("hard.pdf");
        std::fs::hard_link(&a.real, &hard).unwrap();
        let hard = Identity {
            real: hard.canonicalize().unwrap(),
            ..a.clone()
        };
        assert!(a.is(&hard, true) && hard.is(&a, true));
        // The save itself does not refuse the other file either.
        let real = |of: &Identity| Identity {
            id: id_of(&b.real),
            ..of.clone()
        };
        assert!(!InUse(vec![(real(&a), true)]).has(&b.real));
        assert!(InUse(vec![(real(&a), false)]).has(&b.real));
        std::fs::remove_dir_all(folder).unwrap();
    }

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
        keep(&file, None, Some(ErrorKind::TimedOut));
        assert!(files()
            .get(&file)
            .is_some_and(|entry| entry.known.is_some()));
        // The folder is enough, but nothing without it.
        assert!(answers(&new, PATIENT));
        let nowhere = folder.join("none").join("a.pdf");
        assert_eq!(check(&nowhere, PATIENT), Err(ErrorKind::NotFound));
        std::fs::remove_dir_all(folder).unwrap();
    }
}
