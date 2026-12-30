// SPDX-License-Identifier: MPL-2.0
//! Native v1 exchanges after the launcher has authenticated its parent.
mod wire;

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::Path,
    process::ExitCode,
    time::{SystemTime, UNIX_EPOCH},
};
pub use wire::{Action, Mode, Outcome, Request};

/// Handle one private exchange. The standalone host has no active account,
/// regional grant or OS bookmark authority. A valid request still receives a
/// correlated rejection. Selection returns no metadata.
pub fn run(mode: Mode, state: &Path, input: impl Read, output: impl Write) -> ExitCode {
    let result = exchange(mode, state, input, output);
    let mode = match mode {
        Mode::Select => "hub.select",
        Mode::Request => "hub.request",
        Mode::Recent => "hub.recent",
    };
    let (status, code) = match result {
        Some(Outcome::Rejected) => ("rejected", ExitCode::SUCCESS),
        Some(Outcome::Busy) => ("busy", ExitCode::SUCCESS),
        Some(Outcome::Accepted(_)) => ("accepted", ExitCode::SUCCESS),
        None => ("unavailable", ExitCode::FAILURE),
    };
    let event = || tracing::info!(mode, status, "Hub IPC");
    #[cfg(feature = "logging")]
    if let Some((_lock, log)) = file_log(state) {
        tracing::subscriber::with_default(log, event);
        return code;
    }
    event();
    code
}

// The normal app subscriber uses a background worker and honors RUST_LOG.
// Scope a synchronous file-only subscriber to one static status event. Keep
// the lock through the write, including when rotation replaces the file.
#[cfg(feature = "logging")]
fn file_log(state: &Path) -> Option<(File, impl tracing::Subscriber + Send + Sync)> {
    let logs = state.join("logs");
    fs::create_dir_all(&logs).ok()?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(logs.join("hub.log.lock"))
        .ok()?;
    lock.try_lock().ok()?;
    let path = logs.join("hub.log");
    // Leave room for the next fixed-size status event.
    if fs::metadata(&path).is_ok_and(|m| m.len() >= 1024 * 1024 - 256) {
        let _ = fs::remove_file(logs.join("hub.log.1"));
        fs::rename(&path, logs.join("hub.log.1")).ok()?;
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()?;
    let log = tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(file))
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .finish();
    Some((lock, log))
}

fn exchange(mode: Mode, state: &Path, input: impl Read, output: impl Write) -> Option<Outcome> {
    if matches!(mode, Mode::Select) {
        return None;
    }
    let request = Request::read(mode, input)?;
    reserve(state, &request)?;
    let outcome = Outcome::Rejected;
    request.write_reply(output, &outcome).ok()?;
    Some(outcome)
}

const CAPACITY: usize = 4096;
const RECORD: usize = 36 + 8;

// The lock has a stable name across atomic replacements. Never evict a live
// ID, reset an unreadable ledger, or return a reply before persistence.
fn reserve(state: &Path, request: &Request) -> Option<()> {
    let folder = state.join("hub");
    fs::create_dir_all(&folder).ok()?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(folder.join("replay.lock"))
        .ok()?;
    lock.try_lock().ok()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    if request.expires <= now || request.expires - now > 60 {
        return None;
    }
    let path = folder.join("replay.v1");
    let mut previous = Vec::new();
    match File::open(&path) {
        Ok(file) => {
            file.take((CAPACITY * RECORD + 1) as u64)
                .read_to_end(&mut previous)
                .ok()?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    let (records, tail) = previous.as_chunks::<RECORD>();
    if !tail.is_empty() {
        return None;
    }
    let mut next = Vec::new();
    for record in records {
        let (id, expiry) = record.split_at(36);
        let expires = u64::from_be_bytes(expiry.try_into().ok()?);
        if !wire::uuid(std::str::from_utf8(id).ok()?) || expires == 0 {
            return None;
        }
        if expires > now {
            if id == request.id().as_bytes() {
                return None;
            }
            next.extend_from_slice(record);
        }
    }
    if next.len() >= CAPACITY * RECORD {
        return None;
    }
    next.extend_from_slice(request.id().as_bytes());
    next.extend_from_slice(&request.expires.to_be_bytes());
    publish(&folder, &path, &next).ok()?;
    Some(())
}

// The ordinary document writer uses the system's default file permissions.
// A replay ledger must be private from the moment the temporary file exists.
fn publish(folder: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = folder.join(format!(".replay-{}-{nonce}.tmp", std::process::id()));
    let mut file = options.open(&temp)?;
    let written = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = written.and_then(|_| fs::rename(&temp, path)) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    // The file itself is always synced above. Some filesystems cannot
    // flush a directory handle after a successful rename.
    #[cfg(unix)]
    if let Err(error) = File::open(folder)?.sync_all() {
        use std::io::ErrorKind;
        if !matches!(
            error.kind(),
            ErrorKind::InvalidInput | ErrorKind::Unsupported
        ) {
            return Err(error);
        }
    }
    Ok(())
}
