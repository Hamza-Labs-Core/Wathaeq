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

// Each child gets its own app data, including the window lock and inbox.
struct Profile(std::path::PathBuf);

impl Profile {
    fn new() -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wathaeq-launch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(EXE);
        cmd.env("LOCALAPPDATA", &self.0)
            .env("XDG_DATA_HOME", &self.0)
            .env("HOME", &self.0);
        cmd
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs the app with its three streams redirected, as a script does, and
/// waits for it to end. A window or a message box left open fails the test.
fn run<I, S>(args: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_in(&Profile::new(), args)
}

fn run_in(profile: &Profile, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Output {
    let mut child = profile
        .command()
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
}

#[test]
fn unreadable_inputs_fail_before_contacting_a_running_window() {
    let profile = Profile::new();
    let base = if cfg!(target_os = "macos") {
        profile.0.join("Library/Application Support")
    } else {
        profile.0.clone()
    };
    let inbox = base.join("Wathaeq/inbox");
    std::fs::create_dir_all(&inbox).unwrap();
    let owner = std::fs::File::create(inbox.join("window.lock")).unwrap();
    owner.try_lock().unwrap();
    for path in [profile.0.join("missing.pdf"), profile.0.clone()] {
        let failed = run_in(&profile, [path]);
        assert_eq!(failed.status.code(), Some(1));
        assert!(stderr(&failed).contains("Failed to read input PDF"));
        // A timeout would also fail locally, but would leave this lock file.
        assert!(!inbox.join("sender.lock").exists());
    }
}

/// Started with no arguments (e.g. from the Start menu or `maktab-setup --relaunch`),
/// Wathaeq opens an empty viewer window instead of printing help and exiting with code 2.
#[test]
fn empty_args_launches_viewer_instead_of_exiting_with_code_2() {
    let profile = Profile::new();
    let mut child = profile
        .command()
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
    let profile = Profile::new();
    let mut child = profile
        .command()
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

#[test]
fn books_comments_and_text_exports_use_the_same_cli_input_guards() {
    let profile = Profile::new();
    let path = |name: &str| profile.0.join(name).to_str().unwrap().to_owned();
    let md = path("source.MD");
    let epub = path("out.epub");
    let comic = path("out.cbz");
    let pdf = path("out.pdf");
    let comments = path("review.annot.json");
    let edited = path("review.pdf");
    let xfdf = path("out.xfdf");
    let html = path("out.html");
    std::fs::write(&md, "# Heading\n\nReading canary").unwrap();
    std::fs::write(&comments,br##"{"type":"Annotation","motivation":"commenting","body":{"type":"TextualBody","value":"Review"},"target":"#page=1&xywh=10,20,20,20"}"##).unwrap();
    let run_ok = |args: &[&str]| {
        let result = run_in(&profile, args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    };
    run_ok(&["export-epub", "-o", &epub, &md]);
    run_ok(&["export-pdf", "-o", &pdf, &epub]);
    run_ok(&["export-cbz", "-o", &comic, &pdf]);
    let limits = wathaeq_core::Limits::attachment();
    let pages = wathaeq_core::cbz::open_to_pdf(&std::fs::read(comic).unwrap(), limits).unwrap();
    assert_eq!(
        wathaeq_core::Document::open(pages, limits)
            .unwrap()
            .page_count(),
        1
    );
    run_ok(&["export-text", "--format", "html", "-o", &html, &pdf]);
    assert!(std::fs::read_to_string(html).unwrap().contains("canary"));
    run_ok(&["import-comments", "-o", &edited, &pdf, &comments]);
    run_ok(&["export-comments", "-o", &xfdf, &edited]);
    assert!(std::fs::read_to_string(xfdf).unwrap().contains("Review"));
    assert!(!run_in(&profile, ["export-epub", "-o", &md, &md])
        .status
        .success());
    assert_eq!(
        std::fs::read_to_string(md).unwrap(),
        "# Heading\n\nReading canary"
    );
}

#[test]
fn archive_command_never_publishes_without_local_validation() {
    let profile = Profile::new();
    let md = profile.0.join("archive.md");
    let archive = profile.0.join("archive.pdf");
    std::fs::write(&md, "# Reading").unwrap();
    let result = profile
        .command()
        .env("WATHAEQ_VERAPDF_JAR", profile.0.join("missing.jar"))
        .args(["export-pdfa", "-o"])
        .arg(&archive)
        .arg(md)
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(!archive.exists());
    assert!(String::from_utf8_lossy(&result.stderr).contains("PDF/A-2b"));
}
