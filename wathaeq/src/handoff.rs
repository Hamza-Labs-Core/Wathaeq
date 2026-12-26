// SPDX-License-Identifier: MPL-2.0
//! A per-user inbox. Only the window holding the OS lock consumes requests.
//! The sender waits for an atomic claim, so an unresponsive window can be
//! bypassed without also opening the file later.
use slint::{ComponentHandle, Timer, TimerMode};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};
use wathaeq_slint::{TabSet, Tabs, ViewerWindow};

fn inbox() -> io::Result<PathBuf> {
    let dir = crate::signing::own_file("inbox").ok_or(io::ErrorKind::NotFound)?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(&dir)?;
    Ok(dir)
}

fn use_tabs(dir: &Path) -> bool {
    !dir.join("separate-windows").exists()
}

fn set_tabs(dir: &Path, tabs: bool) -> io::Result<()> {
    let flag = dir.join("separate-windows");
    if tabs {
        match fs::remove_file(flag) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    } else {
        File::create(flag).map(drop)
    }
}

fn lock(path: PathBuf) -> io::Result<Option<File>> {
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

fn claim(dir: &Path) -> io::Result<Option<File>> {
    lock(dir.join("window.lock"))
}

fn forward(dir: &Path, path: &Path, timeout: Duration) -> io::Result<bool> {
    if !use_tabs(dir) {
        return Ok(false);
    }
    let deadline = Instant::now() + timeout;
    // Serialize simultaneous launches. No window ever waits on this lock.
    let _sender = loop {
        if let Some(file) = lock(dir.join("sender.lock"))? {
            break file;
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let request = dir.join("request");
    let absolute = std::path::absolute(path)?;
    let text = absolute.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    wathaeq_core::write_atomic(&request, text.as_bytes())?;
    while Instant::now() < deadline {
        if !request.try_exists()? {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    match fs::remove_file(request) {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

fn receive(dir: &Path) -> io::Result<Option<PathBuf>> {
    let request = dir.join("request");
    if !request.try_exists()? {
        return Ok(None);
    }
    let accepted = dir.join("accepted");
    match fs::rename(request, &accepted) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    }
    let text = fs::read_to_string(&accepted);
    fs::remove_file(accepted)?;
    let path = PathBuf::from(text?);
    Ok(path.is_absolute().then_some(path))
}

pub enum Launch {
    Sent,
    Local(Option<File>),
}

pub fn launch(path: Option<&Path>) -> io::Result<Launch> {
    let dir = inbox()?;
    let owner = claim(&dir)?;
    if owner.is_none() {
        if let Some(path) = path {
            if forward(&dir, path, Duration::from_secs(3))? {
                tracing::info!("forwarded document to running window");
                return Ok(Launch::Sent);
            }
        }
    }
    Ok(Launch::Local(owner))
}

pub fn listen(win: &ViewerWindow, tabs: &Rc<TabSet>, owner: Option<File>) -> io::Result<Timer> {
    let dir = inbox()?;
    let ui = win.global::<Tabs>();
    ui.set_external_tabs(use_tabs(&dir));
    let weak = win.as_weak();
    let folder = dir.clone();
    ui.on_set_external_tabs(move |enabled| {
        if let Some(win) = weak.upgrade() {
            if set_tabs(&folder, enabled).is_err() {
                tracing::warn!("could not save document opening preference");
                win.set_error_text(
                    if win.get_rtl() {
                        "تعذر حفظ إعداد فتح الملفات."
                    } else {
                        "Could not save the file opening preference."
                    }
                    .into(),
                );
            }
            win.global::<Tabs>().set_external_tabs(use_tabs(&folder));
        }
    });

    let weak = win.as_weak();
    let tabs = Rc::clone(tabs);
    let owner = std::cell::RefCell::new(owner);
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(200), move || {
        let Some(win) = weak.upgrade() else { return };
        let enabled = use_tabs(&dir);
        let ui = win.global::<Tabs>();
        if ui.get_external_tabs() != enabled {
            ui.set_external_tabs(enabled);
        }
        if !enabled || wathaeq_slint::is_closing(&win) {
            return;
        }
        // Another window can take over when the first one closes.
        if owner.borrow().is_none() {
            owner.replace(claim(&dir).ok().flatten());
        }
        if owner.borrow().is_some() {
            match receive(&dir) {
                Ok(Some(path)) => tabs.open_external(path),
                Ok(None) => {}
                Err(_) => tracing::warn!("could not receive document request"),
            }
        }
    });
    Ok(timer)
}

/// Finder can send an Apple event without starting another process. Retain
/// the registration through the event loop and drain on the Slint thread.
#[cfg(target_os = "macos")]
pub fn finder(win: &ViewerWindow, tabs: &Rc<TabSet>) -> (fmv_macos_events::Registration, Timer) {
    use fmv_macos_events::{Event, Registration};
    let (registration, events) = Registration::install();
    let timer = Timer::default();
    let tabs = Rc::clone(tabs);
    let weak = win.as_weak();
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some(win) = weak.upgrade() else { return };
        for event in events.drain() {
            match event {
                Event::Open(paths) => {
                    let separate = inbox().is_ok_and(|dir| !use_tabs(&dir));
                    let mut empty = tabs.path().is_none();
                    for path in paths {
                        if separate && !empty {
                            // A direct executable launch receives argv, not another Apple event.
                            let child = std::env::current_exe()
                                .and_then(|exe| std::process::Command::new(exe).arg(&path).spawn());
                            if let Ok(mut child) = child {
                                std::thread::spawn(move || {
                                    let _ = child.wait();
                                });
                                continue;
                            }
                            tracing::warn!("could not start separate document window");
                        }
                        tabs.open_external(path);
                        empty = false;
                    }
                }
                // The adapter also receives Quit. Keep the normal unsaved-work prompt.
                Event::Quit => win.invoke_ask_to_quit(),
                _ => {}
            }
        }
    });
    (registration, timer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wathaeq-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_second_launch_waits_for_the_first_window_to_accept_the_absolute_path() {
        let dir = folder("forward");
        let owner = claim(&dir).unwrap().unwrap();
        assert!(claim(&dir).unwrap().is_none());
        let path = Path::new("وثيقة with spaces.pdf");
        std::thread::scope(|scope| {
            let sent = scope.spawn(|| forward(&dir, path, Duration::from_secs(3)).unwrap());
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                if let Some(got) = receive(&dir).unwrap() {
                    assert_eq!(got, std::path::absolute(path).unwrap());
                    break;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(sent.join().unwrap());
        });
        assert_eq!(receive(&dir).unwrap(), None);
        drop(owner);
        assert!(claim(&dir).unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn simultaneous_launches_each_get_an_acknowledgement() {
        let dir = folder("concurrent");
        std::thread::scope(|scope| {
            let send = |name: &'static str| {
                let dir = &dir;
                scope.spawn(move || forward(dir, Path::new(name), Duration::from_secs(5)).unwrap())
            };
            let a = send("a.pdf");
            let b = send("b.pdf");
            let mut received = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(6);
            while received.len() < 2 {
                if let Some(path) = receive(&dir).unwrap() {
                    received.push(path);
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(a.join().unwrap() && b.join().unwrap());
            received.sort();
            assert_eq!(
                received,
                ["a.pdf", "b.pdf"].map(|p| std::path::absolute(p).unwrap())
            );
        });
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn timeout_withdraws_the_request_before_opening_locally() {
        let dir = folder("timeout");
        assert!(!forward(&dir, Path::new("test.pdf"), Duration::ZERO).unwrap());
        assert_eq!(receive(&dir).unwrap(), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn separate_windows_survive_restart_and_can_be_switched_off() {
        let dir = folder("preference");
        assert!(use_tabs(&dir));
        set_tabs(&dir, false).unwrap();
        assert!(!use_tabs(&dir));
        assert!(!forward(&dir, Path::new("test.pdf"), Duration::from_secs(1)).unwrap());
        assert_eq!(receive(&dir).unwrap(), None);
        set_tabs(&dir, true).unwrap();
        assert!(use_tabs(&dir));
        fs::remove_dir_all(dir).unwrap();
    }
}
