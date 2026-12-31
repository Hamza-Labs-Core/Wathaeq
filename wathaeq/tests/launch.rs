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
fn hub_flags_with_extra_arguments_follow_the_normal_cli() {
    for flag in ["--hub-select", "--hub-request", "--hub-recent"] {
        let extra = run([flag, "input.pdf"]);
        assert_eq!(extra.status.code(), Some(2));
        assert!(stderr(&extra).contains("unknown option"));
        let help = run(["--help", flag]);
        assert_eq!(help.status.code(), Some(2));
        assert!(stderr(&help).contains("Usage:"));
    }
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
fn archive_command_checks_the_copy_itself_without_verapdf() {
    let profile = Profile::new();
    let md = profile.0.join("archive.md");
    let archive = profile.0.join("archive.pdf");
    std::fs::write(&md, "# Reading").unwrap();
    let result = profile
        .command()
        .env_remove("WATHAEQ_VERAPDF_JAR")
        .args(["export-pdfa", "-o"])
        .arg(&archive)
        .arg(md)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stderr}");
    // Who checked is said, because the two do not look at the same things.
    let said = String::from_utf8_lossy(&result.stdout);
    assert!(
        said.contains("PDF/A-2b") && said.contains("built-in"),
        "{said}"
    );
    assert!(!said.contains("veraPDF"), "{said}");
    let bytes = std::fs::read(&archive).unwrap();
    let doc = wathaeq_core::Document::open(bytes, wathaeq_core::Limits::attachment()).unwrap();
    assert_eq!(
        wathaeq_core::archive::validate_builtin(&doc, &Default::default()),
        wathaeq_core::archive::Check::Passed("2b".into())
    );
}

#[test]
fn archive_command_saves_nothing_when_the_verapdf_that_is_set_up_gives_no_answer() {
    let profile = Profile::new();
    let md = profile.0.join("archive.md");
    std::fs::write(&md, "# Reading").unwrap();
    let junk = profile.0.join("junk.jar");
    std::fs::write(&junk, "no program").unwrap();
    let cases = [
        ("a missing file", profile.0.join("missing.jar"), true),
        ("no whole path", "verapdf.jar".into(), true),
        ("nothing", "".into(), true),
        // With Java it starts and says nothing useful. Without Java it can't start.
        ("no program", junk, false),
    ];
    for (n, (what, jar, is_known)) in cases.into_iter().enumerate() {
        let archive = profile.0.join(format!("archive-{n}.pdf"));
        let result = profile
            .command()
            .env("WATHAEQ_VERAPDF_JAR", jar)
            .args(["export-pdfa", "-o"])
            .arg(&archive)
            .arg(&md)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(!result.status.success(), "{what}: {stderr}");
        assert!(!archive.exists(), "{what}");
        // The check of the app passed, and is not taken for both.
        let said = String::from_utf8_lossy(&result.stdout);
        assert!(!said.contains("built-in"), "{what}: {said}");
        if is_known {
            assert!(stderr.contains("WATHAEQ_VERAPDF_JAR"), "{what}: {stderr}");
        }
    }
}

#[test]
fn a_comment_export_says_in_both_languages_what_is_not_in_the_file() {
    use wathaeq_core::{create, EditSession, Limits, MarkKind, NewMark, PageSize, SaveMode};

    let profile = Profile::new();
    let path = |name: &str| profile.0.join(name).to_str().unwrap().to_owned();
    let quad = [60., 700., 160., 700., 60., 680., 160., 680.];
    let date = "D:20261230101500Z";
    let make = |name: &str, note: bool, typed: bool| {
        let blank = create::blank(1, PageSize::Letter, Limits::standalone()).unwrap();
        let mut edit = EditSession::open(blank.clone(), Limits::standalone()).unwrap();
        if note {
            let mark = NewMark {
                kind: MarkKind::Note,
                quads: vec![quad],
                color: [255, 226, 102],
                text: "Review".into(),
                author: String::new(),
                date: date.into(),
            };
            edit.add_mark(0, mark).unwrap();
        }
        if typed {
            edit.add_text(0, quad, "Typed", 12., [0; 3], "", date)
                .unwrap();
        }
        let bytes = if note || typed {
            edit.save_bytes(SaveMode::Incremental).unwrap()
        } else {
            blank
        };
        let path = path(name);
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let empty = make("empty.pdf", false, false);
    let unsupported = make("typed.pdf", false, true);
    let mixed = make("mixed.pdf", true, true);
    let whole = make("whole.pdf", true, false);

    let export = |input: &str, out: &str, lang: &[&str]| {
        let mut args = vec!["export-comments", "-o", out];
        args.extend(lang);
        args.push(input);
        let result = run_in(&profile, args);
        let said = String::from_utf8(result.stdout.clone()).unwrap();
        (result.status.code(), said, stderr(&result))
    };
    let languages: [&[&str]; 4] = [&[], &["--lang=en"], &["--lang=ar"], &["--lang", "ar"]];
    for (i, lang) in languages.into_iter().enumerate() {
        let arabic = i > 1;
        let say = |en: &'static str, ar: &'static str| if arabic { ar } else { en };
        for (input, reason) in [
            (
                &empty,
                say("No comments to export.", "لا توجد تعليقات للتصدير."),
            ),
            (
                &unsupported,
                say(
                    "No comments were saved. Comments that this export does not support: 1.",
                    "لم يُحفظ أي تعليق. عدد التعليقات التي لا يدعمها هذا التصدير: 1.",
                ),
            ),
        ] {
            for ending in ["xfdf", "fdf", "annot.json"] {
                let out = path(&format!("none-{i}.{ending}"));
                let (code, _, errors) = export(input, &out, lang);
                assert_eq!(code, Some(1), "{errors}");
                assert!(errors.contains(reason), "{errors}");
                assert!(!std::path::Path::new(&out).exists());
            }
        }

        let out = path(&format!("mixed-{i}.fdf"));
        let (code, said, errors) = export(&mixed, &out, lang);
        assert_eq!(code, Some(0), "{errors}");
        let status = say(
            "Comments saved: 1. Left out because this export does not support them: 1.",
            "عدد التعليقات المحفوظة: 1. عدد التعليقات التي لم تُحفظ لأن هذا التصدير لا يدعمها: 1.",
        );
        assert!(said.contains(status), "{said}");
        let warning = say(
            "Warning: 1 comments were left out of the export",
            "تحذير: لم يُحفظ 1 تعليقًا في التصدير",
        );
        assert!(errors.contains(warning), "{errors}");
        assert!(std::path::Path::new(&out).exists());

        let out = path(&format!("whole-{i}.xfdf"));
        let (code, said, errors) = export(&whole, &out, lang);
        assert_eq!(code, Some(0), "{errors}");
        assert!(
            said.contains(say("Comments saved", "حُفظت التعليقات")),
            "{said}"
        );
        assert!(!errors.contains(say("Warning", "تحذير")), "{errors}");
    }

    let (code, ..) = export(&whole, &path("other.xfdf"), &["--lang=fr"]);
    assert_eq!(code, Some(1));
    // The other commands have no words in Arabic yet, and do not act as if they had.
    let result = run_in(
        &profile,
        ["export-pdf", "--lang=ar", "-o", &path("a.pdf"), &whole],
    );
    assert_eq!(result.status.code(), Some(1));
}

/// The checks of a pull request compile the app once per profile. Cargo makes the libraries again
/// for each other set of features, and `-p` or `--features` on one step is another set.
#[test]
fn the_checks_share_one_build_and_keep_the_cache_of_main() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let read = |name: &str| {
        let text = std::fs::read_to_string(root.join(name)).unwrap();
        text.replace("\r\n", "\n")
    };

    // Libraries from elsewhere are optimized in debug builds. Our own keep the profile as it is.
    let manifest = read("Cargo.toml");
    let libraries = manifest
        .split("[profile.dev.package.\"*\"]\n")
        .nth(1)
        .expect("a debug profile for the libraries from elsewhere");
    let libraries = libraries.split("\n[").next().unwrap();
    assert!(libraries.lines().any(|line| line == "opt-level = 2"));
    for off in ["debug-assertions", "overflow-checks", "[profile.dev]"] {
        assert!(!manifest.contains(off), "{off} in Cargo.toml");
    }

    let checks = read(".github/workflows/ci.yml");
    let reader = read(".github/workflows/screen-reader.yml");
    for (name, text) in [("ci.yml", &checks), ("screen-reader.yml", &reader)] {
        let caches = text.matches("uses: Swatinem/rust-cache@").count();
        let kept = text
            .matches("save-if: ${{ github.ref == 'refs/heads/main' }}")
            .count();
        assert!(caches > 0, "{name}");
        assert_eq!(kept, caches, "{name}: only main may save a cache");
        for setting in [
            "CARGO_PROFILE_DEV_DEBUG: \"0\"",
            "CARGO_PROFILE_TEST_DEBUG: \"0\"",
            "CARGO_INCREMENTAL: \"0\"",
        ] {
            assert!(text.contains(setting), "{name}: {setting}");
        }
        // The build script of Slint runs again when this changes, and all that uses it is made
        // again. The `test-probe` feature already gives the tests the names of the elements.
        assert!(!text.contains("SLINT_EMIT_DEBUG_INFO"), "{name}");
    }

    let verify = checks.split("\n  verify:\n").nth(1).unwrap();
    let verify = verify.split("\n  reading-order:\n").next().unwrap();
    let steps: Vec<&str> = verify
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter(|line| line.contains("cargo test") || line.contains("cargo clippy"))
        .collect();
    assert_eq!(steps.len(), 9, "{steps:#?}");
    for step in steps {
        assert!(step.contains(" --workspace"), "{step}");
        for other in [" -p ", " --package", "features"] {
            assert!(!step.contains(other), "{other} in {step}");
        }
    }
}
