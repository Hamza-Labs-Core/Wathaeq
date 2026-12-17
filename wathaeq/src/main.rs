// SPDX-License-Identifier: MPL-2.0
//! Standalone desktop PDF viewer binary for Wathaeq (وثائق).
//!
//! Usage:
//!   wathaeq [--lang=ar|en] [--password <pw>] <file.pdf>
//!   wathaeq --render-png <out.png> [--page <1-based>] [--scale <f32>] [--password <pw>] <file.pdf>

#![forbid(unsafe_code)]

use slint::ComponentHandle;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::AtomicBool;
use wathaeq_core::logging::{default_log_dir, init_file_logging};
use wathaeq_core::{classify_link, sanitize_external_url, Document, Error, Limits, LinkClass};
use wathaeq_render::{render_checked, RenderOptions};
use wathaeq_slint::{window, window_locked, Session};

const USAGE: &str = "Usage: wathaeq [--lang=ar|en] [--password <pw>] [--render-png out.png --page 1 --scale 2.0] <file.pdf>";

#[derive(PartialEq)]
struct CliArgs {
    file: PathBuf,
    lang: Option<String>,
    password: Option<String>,
    render_png: Option<PathBuf>,
    page: usize,
    scale: f32,
}

impl fmt::Debug for CliArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CliArgs")
            .field("has_lang", &self.lang.is_some())
            .field("has_password", &self.password.is_some())
            .field("render_png_mode", &self.render_png.is_some())
            .field("page", &self.page)
            .field("scale", &self.scale)
            .finish()
    }
}

fn validate_lang(val: &str) -> Result<String, String> {
    let lower = val.trim().to_ascii_lowercase();
    if lower == "en"
        || lower == "ar"
        || lower.starts_with("en-")
        || lower.starts_with("en_")
        || lower.starts_with("ar-")
        || lower.starts_with("ar_")
    {
        Ok(lower)
    } else {
        Err(format!(
            "unsupported --lang value '{val}' (supported: en, ar)"
        ))
    }
}

fn parse_args_from<I>(iter: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = String>,
{
    let mut args = iter.into_iter();
    let mut file: Option<PathBuf> = None;
    let mut lang: Option<String> = None;
    let mut password: Option<String> = None;
    let mut render_png: Option<PathBuf> = None;
    let mut page: usize = 1;
    let mut scale: f32 = 2.0;

    while let Some(arg) = args.next() {
        if let Some(val) = arg.strip_prefix("--lang=") {
            lang = Some(validate_lang(val)?);
        } else if arg == "--lang" {
            let val = args
                .next()
                .ok_or_else(|| "--lang requires a value (en or ar)".to_string())?;
            lang = Some(validate_lang(&val)?);
        } else if let Some(val) = arg.strip_prefix("--password=") {
            password = Some(val.to_string());
        } else if arg == "--password" {
            let val = args
                .next()
                .ok_or_else(|| "--password requires a value".to_string())?;
            password = Some(val);
        } else if arg == "--render-png" {
            let out = args
                .next()
                .ok_or_else(|| "--render-png requires an output path".to_string())?;
            render_png = Some(PathBuf::from(out));
        } else if arg == "--page" {
            let p = args
                .next()
                .ok_or_else(|| "--page requires a 1-based page number".to_string())?;
            let parsed = p
                .parse::<usize>()
                .map_err(|_| format!("invalid --page value: {p}"))?;
            if parsed == 0 {
                return Err("--page must be >= 1 (1-based page index)".to_string());
            }
            page = parsed;
        } else if arg == "--scale" {
            let s = args
                .next()
                .ok_or_else(|| "--scale requires a positive finite float".to_string())?;
            let parsed = s
                .parse::<f32>()
                .map_err(|_| format!("invalid --scale value: {s}"))?;
            if !parsed.is_finite() || parsed <= 0.0 || parsed > 8.0 {
                return Err(format!(
                    "--scale must be finite and within (0.0, 8.0], got: {s}"
                ));
            }
            scale = parsed;
        } else if arg == "--help" || arg == "-h" {
            return Err(USAGE.to_string());
        } else if arg.starts_with('-') {
            return Err(format!("unknown option: {arg}\n{USAGE}"));
        } else if file.is_none() {
            file = Some(PathBuf::from(arg));
        } else {
            return Err(format!("unexpected argument: {arg}"));
        }
    }

    let file = file.ok_or_else(|| USAGE.to_string())?;

    Ok(CliArgs {
        file,
        lang,
        password,
        render_png,
        page,
        scale,
    })
}

fn detect_rtl(cli_lang: Option<&str>) -> bool {
    if let Some(l) = cli_lang {
        return l.to_ascii_lowercase().starts_with("ar");
    }
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(key) {
            if !val.trim().is_empty() {
                return val.to_ascii_lowercase().starts_with("ar");
            }
        }
    }
    false
}

/// Read an input file strictly bounded by `max_bytes` before loading it into RAM.
fn read_bounded(path: &Path, max_bytes: usize) -> std::result::Result<Vec<u8>, Error> {
    let file = File::open(path).map_err(|e| Error::InvalidPdf(format!("IO error ({:?})", e.kind())))?;
    if let Ok(meta) = file.metadata() {
        let len = meta.len();
        if len > max_bytes as u64 {
            return Err(Error::InputTooLarge {
                actual: usize::try_from(len).unwrap_or(usize::MAX),
                limit: max_bytes,
            });
        }
    }
    let mut buf = Vec::new();
    let cap = (max_bytes as u64).saturating_add(1);
    file.take(cap)
        .read_to_end(&mut buf)
        .map_err(|e| Error::InvalidPdf(format!("IO error ({:?})", e.kind())))?;
    if buf.len() > max_bytes {
        return Err(Error::InputTooLarge {
            actual: buf.len(),
            limit: max_bytes,
        });
    }
    Ok(buf)
}

/// Normalize a path for same-file comparison, handling non-existent output paths via parent canonicalization.
fn normalized_identity(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        let parent_dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(canon_parent) = std::fs::canonicalize(parent_dir) {
            return canon_parent.join(name);
        }
    }
    path.to_path_buf()
}

/// Return true if `input` and `output` refer to the same filesystem target (protecting source PDFs).
fn same_file_target(input: &Path, output: &Path) -> bool {
    let a = normalized_identity(input);
    let b = normalized_identity(output);
    #[cfg(windows)]
    {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Write `bytes` safely via an exclusively-created (`create_new(true)`) sibling temporary file
/// followed by atomic rename, guaranteeing existing files and symlinks at the temporary path
/// can never be clobbered.
fn write_atomic(out_path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("wathaeq");
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);

    let mut created: Option<(PathBuf, File)> = None;
    for attempt in 0u32..64 {
        let candidate = parent.join(format!(".{stem}.wathaeq-tmp-{pid}-{nanos}-{attempt}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                created = Some((candidate, f));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let (tmp_path, mut tmp_file) = created.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate unique temporary file",
        )
    })?;

    if let Err(err) = tmp_file.write_all(bytes).and_then(|_| tmp_file.sync_all()) {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(tmp_file);

    if let Err(err) = std::fs::rename(&tmp_path, out_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Launch a user-confirmed, strictly validated and normalized `http`/`https`/`mailto` link
/// in the OS default handler without invoking a shell interpreter or passing raw unnormalized strings.
fn open_external_link_safely(raw_url: &str) {
    let LinkClass::Allowed { scheme, host, .. } = classify_link(raw_url) else {
        tracing::warn!("refused unvalidated external link");
        return;
    };
    let Some(normalized) = sanitize_external_url(raw_url) else {
        tracing::warn!("refused external link containing unsafe characters");
        return;
    };
    tracing::info!(scheme = %scheme, has_host = !host.is_empty(), "opening user-confirmed external link");

    #[cfg(windows)]
    let status = {
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let rundll = sys_root.join("System32").join("rundll32.exe");
        Command::new(rundll)
            .args(["url.dll,FileProtocolHandler", &normalized])
            .spawn()
    };
    #[cfg(target_os = "macos")]
    let status = Command::new("open").arg(&normalized).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let status = Command::new("xdg-open").arg(&normalized).spawn();

    if let Err(err) = status {
        tracing::warn!(kind = ?err.kind(), "failed to launch OS URL handler");
    }
}

fn run() -> ExitCode {
    let cli = match parse_args_from(std::env::args().skip(1)) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };

    let limits = Limits::standalone();
    let bytes = match read_bounded(&cli.file, limits.max_input_bytes) {
        Ok(b) => b,
        Err(err) => {
            tracing::error!(error_kind = %err, "failed to read input PDF");
            eprintln!("Failed to read input PDF: {err}");
            return ExitCode::from(1);
        }
    };

    let password = cli.password.as_deref().unwrap_or("");

    if let Some(out_png) = cli.render_png {
        if same_file_target(&cli.file, &out_png) {
            tracing::warn!("refused --render-png overwrite of source PDF");
            eprintln!("Refusing to overwrite input PDF with PNG output");
            return ExitCode::from(2);
        }
        let doc = match Document::open_with_password(bytes, password, limits) {
            Ok(d) => d,
            Err(err) => {
                tracing::error!(%err, "failed to open PDF for PNG render");
                eprintln!("Failed to open PDF: {err}");
                return ExitCode::from(1);
            }
        };
        if doc.truncated() {
            eprintln!(
                "Warning: document truncated for safety (showing {} of {} pages)",
                doc.page_count(),
                doc.total_pages()
            );
        }
        let cancel = AtomicBool::new(false);
        let page_idx = cli.page.saturating_sub(1);
        let rendered = match render_checked(&doc, page_idx, cli.scale, RenderOptions::default(), &cancel)
        {
            Ok(r) => r,
            Err(err) => {
                tracing::error!(page = page_idx, %err, "failed to render PDF page");
                eprintln!("Failed to render page {}: {err}", cli.page);
                return ExitCode::from(1);
            }
        };
        let png = match rendered.to_png() {
            Ok(p) => p,
            Err(err) => {
                tracing::error!(%err, "failed to encode PNG");
                eprintln!("Failed to encode PNG: {err}");
                return ExitCode::from(1);
            }
        };
        if let Err(err) = write_atomic(&out_png, &png) {
            tracing::error!(kind = ?err.kind(), "failed to write output PNG");
            eprintln!("Failed to write output PNG: {err}");
            return ExitCode::from(1);
        }
        if rendered.partial || rendered.resolution_clamped {
            tracing::warn!(
                width = rendered.width,
                height = rendered.height,
                partial = rendered.partial,
                resolution_clamped = rendered.resolution_clamped,
                reasons = ?rendered.reasons,
                "rendered PNG with degradation"
            );
            eprintln!(
                "Warning: rendered page {} with degradation ({:?})",
                cli.page, rendered.reasons
            );
        } else {
            tracing::info!(
                width = rendered.width,
                height = rendered.height,
                "rendered PNG cleanly"
            );
        }
        return ExitCode::SUCCESS;
    }

    let filename = cli
        .file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Document.pdf")
        .to_string();
    let rtl = detect_rtl(cli.lang.as_deref());

    // Open once; only retain raw bytes for interactive unlock if PasswordRequired occurs.
    let win = match Session::open_with_password(bytes, password, limits, filename.clone()) {
        Ok(session) => match window(session, rtl) {
            Ok(w) => w,
            Err(err) => {
                tracing::error!(%err, "failed to create viewer window");
                eprintln!("Failed to create viewer window: {err}");
                return ExitCode::from(1);
            }
        },
        Err(Error::PasswordRequired) => {
            let locked_bytes = match read_bounded(&cli.file, limits.max_input_bytes) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("Failed to re-read encrypted PDF: {err}");
                    return ExitCode::from(1);
                }
            };
            match window_locked(locked_bytes, limits, filename, rtl) {
                Ok(w) => w,
                Err(err) => {
                    tracing::error!(%err, "failed to create password unlock window");
                    eprintln!("Failed to create viewer window: {err}");
                    return ExitCode::from(1);
                }
            }
        }
        Err(err) => {
            tracing::error!(%err, "failed to open PDF");
            eprintln!("Failed to open PDF: {err}");
            return ExitCode::from(1);
        }
    };

    win.on_link(|target| {
        open_external_link_safely(target.as_str());
    });

    if let Err(err) = win.run() {
        tracing::error!(%err, "viewer exited with error");
        eprintln!("Viewer exited with error: {err}");
        return ExitCode::from(1);
    }

    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let _log_guard = init_file_logging(default_log_dir("Wathaeq"), "wathaeq.log")
        .ok()
        .flatten();
    run()
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<CliArgs, String> {
        parse_args_from(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn cli_rejects_invalid_lang_page_zero_non_finite_scale_and_unknown_flags() {
        assert!(parse(&["--lang=fr", "doc.pdf"]).is_err());
        assert!(parse(&["--lang", "de", "doc.pdf"]).is_err());
        assert!(parse(&["--page", "0", "doc.pdf"]).is_err());
        assert!(parse(&["--scale", "NaN", "doc.pdf"]).is_err());
        assert!(parse(&["--scale", "inf", "doc.pdf"]).is_err());
        assert!(parse(&["--scale", "0", "doc.pdf"]).is_err());
        assert!(parse(&["--scale", "-2.0", "doc.pdf"]).is_err());
        assert!(parse(&["--unknown-flag", "doc.pdf"]).is_err());

        let ok = parse(&["--lang", "ar", "--page", "2", "--scale", "1.5", "--password", "s3cr3t", "doc.pdf"]).unwrap();
        assert_eq!(ok.lang.as_deref(), Some("ar"));
        assert_eq!(ok.page, 2);
        assert_eq!(ok.scale, 1.5);
        // Debug formatting must never leak password or file path.
        let dbg = format!("{ok:?}");
        assert!(!dbg.contains("s3cr3t"));
        assert!(!dbg.contains("doc.pdf"));
    }

    #[test]
    fn same_file_target_detects_identical_and_relative_aliases() {
        let p1 = Path::new("sample.pdf");
        let p2 = Path::new("./sample.pdf");
        assert!(same_file_target(p1, p1));
        assert!(same_file_target(p1, p2));
        assert!(!same_file_target(p1, Path::new("sample.png")));
    }

    #[test]
    fn write_atomic_writes_and_replaces_cleanly_without_leaving_temp_files() {
        let dir = std::env::temp_dir().join(format!("wathaeq-atomic-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let target = dir.join("out.png");

        write_atomic(&target, b"first-payload").expect("initial atomic write");
        assert_eq!(std::fs::read(&target).unwrap(), b"first-payload");

        write_atomic(&target, b"second-payload").expect("overwrite atomic write");
        assert_eq!(std::fs::read(&target).unwrap(), b"second-payload");

        let leftover_tmps = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".wathaeq-tmp-"))
            .count();
        assert_eq!(leftover_tmps, 0, "write_atomic must leave zero temp files");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
