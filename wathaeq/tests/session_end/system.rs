// SPDX-License-Identifier: MPL-2.0
//! The end of the session, as the system sends it to a program, and the
//! programs that hear it: this test starts itself again for each case, since
//! the system ends one for real. What a program did stands in a file.
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    time::{Duration, Instant},
};

const CASE: &str = "MAKTAB_SESSION_CASE";
const FOLDER: &str = "MAKTAB_SESSION_FOLDER";

/// The case this program was started for, and its folder.
pub fn case() -> Option<(String, PathBuf)> {
    let folder = std::env::var_os(FOLDER)?;
    Some((std::env::var(CASE).ok()?, folder.into()))
}

pub fn log(line: &str) {
    let path = PathBuf::from(std::env::var_os(FOLDER).unwrap()).join("log.txt");
    let mut file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

pub fn later(milliseconds: u64, then: impl FnOnce() + 'static) {
    slint::Timer::single_shot(Duration::from_millis(milliseconds), then);
}

/// Whether a recovery copy with this ending is in the folder.
pub fn has_copy(folder: &Path, ending: &str) -> bool {
    let Ok(files) = std::fs::read_dir(folder) else {
        return false;
    };
    files
        .flatten()
        .any(|file| file.path().extension().is_some_and(|e| e == ending))
}

/// Starts this program for a case, and gives what it did.
fn run(case: &str, folder: &Path) -> (Vec<String>, ExitStatus) {
    std::fs::create_dir_all(folder).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .env(CASE, case)
        .env(FOLDER, folder)
        .env("MAKTAB_SETTINGS_DIR", folder.join("settings"))
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(120) {
            // One that this test started itself.
            let _ = child.kill();
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = std::fs::read_to_string(folder.join("log.txt")).unwrap_or_default();
    (text.lines().map(str::to_owned).collect(), status)
}

/// Starts a program for each case and compares what it did. Gives the folders
/// to `after`, before they are removed.
pub fn check(cases: &[(&str, &[&str])], after: impl Fn(&str, &Path)) {
    let all =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("session-{}", std::process::id()));
    let mut wrong = 0;
    for (case, expected) in cases {
        let folder = all.join(case.replace(' ', "-"));
        let (did, status) = run(case, &folder);
        // A signal ends the program on Linux.
        let ended = status.success() || cfg!(target_os = "linux");
        if did == *expected && ended {
            println!("session end, {case}: ok");
            after(case, &folder);
        } else {
            eprintln!("session end, {case}: {status}\n  did      {did:?}\n  expected {expected:?}");
            wrong += 1;
        }
    }
    let _ = std::fs::remove_dir_all(&all);
    assert_eq!(wrong, 0, "cases that went wrong");
}

/// Windows asks the window, and tells it then whether the session ends.
/// `reason` is what its screen has to say when the window holds it up.
#[cfg(windows)]
pub fn end(window: &slint::Window, reason: &str) {
    use slint::winit_030::{
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
        WinitWindowAccessor,
    };
    use windows_sys::Win32::{
        Foundation::HWND,
        System::Shutdown::ShutdownBlockReasonQuery,
        UI::WindowsAndMessaging::{SendMessageW, WM_ENDSESSION, WM_QUERYENDSESSION},
    };
    let native = window.with_winit_window(|window| {
        let RawWindowHandle::Win32(handle) = window.window_handle().unwrap().as_raw() else {
            panic!("no window of Windows")
        };
        handle.hwnd.get() as HWND
    });
    let native = native.expect("the window is not there yet");
    // SAFETY: a window of this thread, and messages without pointers.
    let may_end = unsafe { SendMessageW(native, WM_QUERYENDSESSION, 0, 0) } != 0;
    log(if may_end { "may end" } else { "not yet" });
    let mut text = [0u16; 512];
    let mut length = text.len() as u32;
    // SAFETY: a window of this program, and room for `length` characters.
    let held = unsafe { ShutdownBlockReasonQuery(native, text.as_mut_ptr(), &mut length) } != 0;
    assert_eq!(held, !may_end, "what the screen of Windows shows");
    if held {
        let end = text.iter().position(|c| *c == 0).unwrap();
        let text = String::from_utf16(&text[..end]).unwrap();
        assert!(text.contains(reason), "{text}");
    }
    // SAFETY: as above.
    unsafe { SendMessageW(native, WM_ENDSESSION, usize::from(may_end), 0) };
}

/// The message that macOS sends to every app when it shuts down.
#[cfg(target_os = "macos")]
pub fn end(_: &slint::Window, _: &str) {
    use objc2::{class, msg_send, runtime::AnyObject};
    const fn code(letters: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*letters)
    }
    let own = std::process::id() as i32;
    // SAFETY: plain messages of Foundation on the main thread, with its types.
    unsafe {
        let kind = class!(NSAppleEventDescriptor);
        let target: *mut AnyObject = msg_send![kind, descriptorWithProcessIdentifier: own];
        let event: *mut AnyObject = msg_send![
            kind,
            appleEventWithEventClass: code(b"aevt"),
            eventID: code(b"quit"),
            targetDescriptor: target,
            returnID: -1_i16,
            transactionID: 0_i32,
        ];
        let why: *mut AnyObject = msg_send![kind, descriptorWithEnumCode: code(b"shut")];
        let _: () = msg_send![event, setAttributeDescriptor: why, forKeyword: code(b"why?")];
        // Without an answer, and without a wait for one.
        let error: *mut *mut AnyObject = std::ptr::null_mut();
        let _: *mut AnyObject = msg_send![
            event, sendEventWithOptions: 1_usize, timeout: 5.0_f64, error: error
        ];
    }
}

/// Linux has no question, only the signal that ends the program.
#[cfg(target_os = "linux")]
pub fn end(_: &slint::Window, _: &str) {
    let own = std::process::id().to_string();
    let sent = Command::new("kill").args(["-s", "TERM", &own]).status();
    assert!(sent.unwrap().success());
}
