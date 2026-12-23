// SPDX-License-Identifier: MPL-2.0
//! The app as it is started. On Windows it is a GUI program, with no console
//! window of its own; an error still reaches standard error and ends the
//! app.
use std::{
    ffi::OsStr,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

const EXE: &str = env!("CARGO_BIN_EXE_wathaeq");

/// Runs the app with its three streams redirected, as a script does, and
/// waits for it to end. A window or a message box left open fails the test.
fn run<I, S>(args: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut child = Command::new(EXE)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(120) {
            let _ = child.kill();
            panic!("the app did not end: it waits on a window or a message box");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().unwrap()
}

/// The app is a GUI program on Windows: started from the Start menu, it
/// opens no console window. The subsystem is a field of the PE header.
#[cfg(windows)]
#[test]
fn the_app_is_a_gui_program_on_windows() {
    let exe = std::fs::read(EXE).unwrap();
    let word = |at: usize| u16::from_le_bytes([exe[at], exe[at + 1]]);
    // The PE header is where the DOS header says, at 0x3c.
    let pe = u32::from_le_bytes(exe[0x3c..0x40].try_into().unwrap()) as usize;
    assert_eq!(&exe[pe..pe + 4], b"PE\0\0");
    // After the signature (4 bytes) and the COFF header (20), the optional
    // header holds the subsystem at 68: 2 is GUI, 3 is the console.
    assert_eq!(word(pe + 4 + 20 + 68), 2, "{EXE} opens a console window");
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn an_error_reaches_standard_error_and_ends_the_app() {
    // A command of the terminal.
    let command = run(["rotate"]);
    assert_eq!(command.status.code(), Some(1));
    assert!(!command.stderr.is_empty());
    // Starts of the window: with standard error redirected there is no
    // message box to wait on.
    let help = run(["--help"]);
    assert_eq!(help.status.code(), Some(2));
    assert!(stderr(&help).contains("Usage:"));
    let missing = std::env::temp_dir().join(format!("wathaeq-none-{}.pdf", std::process::id()));
    let _ = std::fs::remove_file(&missing);
    let failed = run([missing.as_os_str()]);
    assert_eq!(failed.status.code(), Some(1));
    assert!(stderr(&failed).contains("Failed to read input PDF"));
}

/// Started with no arguments (e.g. from the Start menu or `maktab-setup --relaunch`),
/// Wathaeq opens an empty viewer window instead of printing help and exiting with code 2.
#[test]
fn empty_args_launches_viewer_instead_of_exiting_with_code_2() {
    let mut child = Command::new(EXE)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let exited = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if started.elapsed() >= Duration::from_millis(750) {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    if let Some(status) = exited {
        let output = child.wait_with_output().unwrap();
        let said = stderr(&output);
        assert_ne!(
            status.code(),
            Some(2),
            "empty args must not exit with usage code 2 (stderr: {said})"
        );
        assert!(
            !said.contains("Usage:"),
            "empty args must not dump CLI usage and exit (stderr: {said})"
        );
    }
}

/// A file without a password opens with and without the option, and a protected file only
/// with the right one.
#[test]
fn only_a_protected_file_needs_a_password() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
    let plain = format!("{root}/docs/samples/agreement-en.pdf");
    let locked = format!("{root}/wathaeq-slint/tests/data/locked.pdf");
    let picture = std::env::temp_dir().join(format!("wathaeq-locked-{}.png", std::process::id()));
    let render = |file: &str, option: &[&str]| {
        let _ = std::fs::remove_file(&picture);
        let mut args = vec!["--render-png", picture.to_str().unwrap()];
        args.extend(option);
        args.push(file);
        let output = run(args);
        assert_eq!(
            picture.exists(),
            output.status.success(),
            "{file} {option:?}"
        );
        (output.status.code(), stderr(&output))
    };

    for option in [&[][..], &["--password="], &["--password", "not needed"]] {
        assert_eq!(render(&plain, option).0, Some(0), "{option:?}");
    }
    for option in [&[][..], &["--password="], &["--password", "wrong"]] {
        let (code, said) = render(&locked, option);
        assert_eq!(code, Some(1), "{option:?}");
        assert!(said.contains("Failed to open PDF"), "{said}");
    }
    for option in [&["--password", "secret"][..], &["--password=secret"]] {
        assert_eq!(render(&locked, option).0, Some(0), "{option:?}");
    }
    let _ = std::fs::remove_file(&picture);
}

/// Started with a protected file and no password, the window asks for it instead of failing.
#[test]
fn a_protected_file_opens_the_window_that_asks() {
    let locked = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../wathaeq-slint/tests/data/locked.pdf"
    );
    let mut child = Command::new(EXE)
        .arg(locked)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() && started.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let said = stderr(&child.wait_with_output().unwrap());
    // Without a screen the window itself cannot open, which is another message.
    assert!(!said.contains("Failed to open PDF"), "{said}");
}
