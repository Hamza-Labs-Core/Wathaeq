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

/// Started with no document, as from the Start menu, the app says how to
/// open one instead of ending without a word.
#[test]
fn no_document_is_explained() {
    let bare = run::<[&str; 0], &str>([]);
    assert_eq!(bare.status.code(), Some(2));
    let said = stderr(&bare);
    assert!(said.contains("Wathaeq opens PDF files"), "{said}");
    assert!(said.contains("Usage:"), "{said}");
}
