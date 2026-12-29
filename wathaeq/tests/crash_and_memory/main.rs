// SPDX-License-Identifier: MPL-2.0
//! A separate process for the viewer high-water mark, with no other tests
//! sharing the cache or running commands at the same time.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

mod peak;

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use wathaeq_core::{create, Limits, PageSize};
use wathaeq_slint::{compute_visible_pages, mapping_count, Session};

const MIB: u64 = 1024 * 1024;
const EXE: &str = env!("CARGO_BIN_EXE_wathaeq");

struct Profile(PathBuf);

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Profile {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("wathaeq-rss-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn run(&self, action: &str, output: &str, inputs: &[&str]) -> u64 {
        let mut cmd = Command::new(EXE);
        cmd.arg(action);
        if action == "export-text" {
            cmd.args(["--format", "md"]);
        }
        if action != "--render-png" {
            cmd.arg("-o");
        }
        let stderr = self.0.join("stderr");
        let mut child = cmd
            .arg(self.0.join(output))
            .args(inputs.iter().map(|name| self.0.join(name)))
            .env("LOCALAPPDATA", &self.0)
            .env("XDG_DATA_HOME", &self.0)
            .env("HOME", &self.0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let (status, rss) = loop {
            if let Some(measured) = peak::try_wait(&mut child).unwrap() {
                break measured;
            }
            if start.elapsed() > Duration::from_secs(300) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{action} timed out");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(0), "{action} exited with {status}");
        // A worker can panic even when its caller recovers and exits normally.
        let errors = fs::read_to_string(stderr).unwrap();
        for failure in [
            "panicked",
            "fatal runtime error",
            "stack overflow",
            "with overflow",
        ] {
            assert!(!errors.contains(failure), "{action}: {failure}");
        }
        assert!(
            fs::metadata(self.0.join(output)).unwrap().len() > 0,
            "{action}"
        );
        rss
    }
}

fn commands() -> (u64, u64) {
    let profile = Profile::new();
    fs::write(profile.0.join("book.md"), "# Reading\n\nHello\n\nمرحبا").unwrap();
    fs::write(profile.0.join("note.xfdf"),
        r#"<xfdf><annots><text page="0" rect="10,20,30,40"><contents>canary</contents></text></annots></xfdf>"#
    ).unwrap();

    let mut peaks = vec![
        profile.run("export-epub", "book.epub", &["book.md"]),
        profile.run("export-pdf", "book.pdf", &["book.epub"]),
        profile.run("export-text", "export.md", &["book.pdf"]),
        profile.run("export-cbz", "pages.cbz", &["book.pdf"]),
        profile.run("export-pdf", "pages.pdf", &["pages.cbz"]),
        profile.run("--render-png", "page.png", &["pages.pdf"]),
        profile.run("import-comments", "noted.pdf", &["book.pdf", "note.xfdf"]),
        profile.run("export-comments", "note.annot.json", &["noted.pdf"]),
        profile.run(
            "import-comments",
            "review.pdf",
            &["book.pdf", "note.annot.json"],
        ),
        profile.run("export-comments", "review.xfdf", &["review.pdf"]),
    ];
    assert!(fs::read_to_string(profile.0.join("export.md"))
        .unwrap()
        .contains("Hello"));
    assert!(fs::read_to_string(profile.0.join("review.xfdf"))
        .unwrap()
        .contains("canary"));

    // Report this command separately. On Linux a waited-for validator can
    // contribute to the command's high-water mark.
    let archive = profile.run("export-pdfa", "archive.pdf", &["book.pdf"]);
    peaks.push(profile.run("--render-png", "archive.png", &["archive.pdf"]));
    assert!(
        peaks.iter().all(|&rss| rss >= MIB),
        "missing CLI measurement"
    );
    (peaks.into_iter().max().unwrap(), archive)
}

fn navigate() {
    i_slint_backend_testing::init_no_event_loop();
    // Each 512 pt square at 2x occupies 4 MiB. Scroll through two full
    // 96 MiB caches, then go back. Page zero is pinned by the initial view.
    const CAPACITY: usize = 24;
    let pages = 2 * CAPACITY;
    let pdf = create::blank(pages, PageSize::Custom(512., 512.), Limits::attachment()).unwrap();
    let mut session = Session::open(pdf).unwrap();
    session.set_reading_paper(1);
    let metrics = session.page_metrics();
    assert_eq!(metrics.len(), pages);
    let mut visit = |index: usize, hit: bool| {
        let top = metrics[index].offset * 2.;
        let (visible, current) = compute_visible_pages(&metrics, top, 1024., 2., 0.);
        assert_eq!(visible, [index]);
        assert_eq!(current, Some(index));
        let before = mapping_count();
        let image = session.raster_sync(current.unwrap(), 2., false).unwrap();
        assert_eq!((image.size().width, image.size().height), (1024, 1024));
        assert_eq!(mapping_count() - before, usize::from(!hit), "page {index}");
        let (bytes, count) = session.page_cache_stats();
        assert_eq!(bytes, count * 4 * MIB as usize);
        assert!((1..=CAPACITY).contains(&count));
        count
    };
    for page in 0..CAPACITY {
        assert_eq!(visit(page, false), page + 1);
    }
    // Refresh the oldest unpinned page. Adding the next page must evict
    // page 2 instead. Hits do not run the dark-paper mapping pass again.
    assert_eq!(visit(1, true), CAPACITY);
    assert_eq!(visit(CAPACITY, false), CAPACITY);
    assert_eq!(visit(1, true), CAPACITY);
    assert_eq!(visit(2, false), CAPACITY);
    for page in CAPACITY + 1..pages {
        assert_eq!(visit(page, false), CAPACITY);
    }
    assert_eq!(visit(1, false), CAPACITY);
}

#[test]
#[ignore = "requires the pinned veraPDF CLI; run separately in each CI profile"]
fn app_exits_cleanly_and_peak_memory_stays_in_range() {
    static PANICKED: AtomicBool = AtomicBool::new(false);
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        PANICKED.store(true, Ordering::SeqCst);
        original(info);
    }));
    let (profile, max_mib) = if cfg!(debug_assertions) {
        ("Debug", 350)
    } else {
        ("Release", 250)
    };
    let (cli, archive) = commands();
    navigate();
    let viewer = peak::current();
    let mib = |bytes: u64| bytes as f64 / MIB as f64;
    let row = format!(
        "| {profile} | {:.1} | {:.1} | {:.1} | 1–{max_mib} |",
        mib(cli),
        mib(archive),
        mib(viewer)
    );
    println!("{row}");
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        let mut summary = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(summary, "{row}").unwrap();
    }
    assert!(!PANICKED.load(Ordering::SeqCst), "caught a worker panic");
    for (name, rss) in [("CLI", cli), ("PDF/A", archive), ("viewer", viewer)] {
        assert!(
            (MIB..=max_mib * MIB).contains(&rss),
            "{profile} {name}: {rss} bytes"
        );
    }
}
