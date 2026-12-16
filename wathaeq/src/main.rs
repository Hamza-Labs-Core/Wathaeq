// SPDX-License-Identifier: MPL-2.0
//! Standalone desktop PDF viewer binary for Wathaeq (وثائق).
//!
//! Usage:
//!   wathaeq [--lang=ar|en] <file.pdf>
//!   wathaeq --render-png <out.png> [--page <1-based>] [--scale <f32>] <file.pdf>

#![forbid(unsafe_code)]

use slint::ComponentHandle;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use wathaeq_core::logging::{default_log_dir, init_file_logging};
use wathaeq_core::{Document, Limits};
use wathaeq_render::{render_checked, RenderOptions};
use wathaeq_slint::{window, Session};

struct CliArgs {
    file: PathBuf,
    lang: Option<String>,
    render_png: Option<PathBuf>,
    page: usize,
    scale: f32,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut args = std::env::args().skip(1);
    let mut file: Option<PathBuf> = None;
    let mut lang: Option<String> = None;
    let mut render_png: Option<PathBuf> = None;
    let mut page: usize = 1;
    let mut scale: f32 = 2.0;

    while let Some(arg) = args.next() {
        if let Some(val) = arg.strip_prefix("--lang=") {
            lang = Some(val.to_string());
        } else if arg == "--render-png" {
            let out = args
                .next()
                .ok_or_else(|| "--render-png requires an output path".to_string())?;
            render_png = Some(PathBuf::from(out));
        } else if arg == "--page" {
            let p = args
                .next()
                .ok_or_else(|| "--page requires a 1-based page number".to_string())?;
            page = p
                .parse::<usize>()
                .map_err(|_| format!("invalid --page value: {p}"))?
                .max(1);
        } else if arg == "--scale" {
            let s = args
                .next()
                .ok_or_else(|| "--scale requires a float".to_string())?;
            scale = s
                .parse::<f32>()
                .map_err(|_| format!("invalid --scale value: {s}"))?;
        } else if arg == "--help" || arg == "-h" {
            return Err(
                "Usage: wathaeq [--lang=ar|en] [--render-png out.png --page 1 --scale 2.0] <file.pdf>"
                    .to_string(),
            );
        } else if file.is_none() {
            file = Some(PathBuf::from(arg));
        } else {
            return Err(format!("unexpected argument: {arg}"));
        }
    }

    let file = file.ok_or_else(|| {
        "Usage: wathaeq [--lang=ar|en] [--render-png out.png --page 1 --scale 2.0] <file.pdf>"
            .to_string()
    })?;

    Ok(CliArgs {
        file,
        lang,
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

fn main() {
    let _log_guard = init_file_logging(default_log_dir("Wathaeq"), "wathaeq.log").ok().flatten();

    let cli = match parse_args() {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };

    let bytes = match std::fs::read(&cli.file) {
        Ok(b) => b,
        Err(err) => {
            tracing::error!(path = %cli.file.display(), %err, "failed to read input PDF");
            eprintln!("Failed to read {}: {err}", cli.file.display());
            std::process::exit(1);
        }
    };

    if let Some(out_png) = cli.render_png {
        let doc = match Document::open(bytes, Limits::standalone()) {
            Ok(d) => d,
            Err(err) => {
                tracing::error!(%err, "failed to open PDF for PNG render");
                eprintln!("Failed to open PDF: {err}");
                std::process::exit(1);
            }
        };
        let cancel = AtomicBool::new(false);
        let page_idx = cli.page.saturating_sub(1);
        let rendered = match render_checked(&doc, page_idx, cli.scale, RenderOptions::default(), &cancel) {
            Ok(r) => r,
            Err(err) => {
                tracing::error!(page = page_idx, %err, "failed to render PDF page");
                eprintln!("Failed to render page {}: {err}", cli.page);
                std::process::exit(1);
            }
        };
        let png = match rendered.to_png() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("Failed to encode PNG: {err}");
                std::process::exit(1);
            }
        };
        if let Err(err) = std::fs::write(&out_png, png) {
            eprintln!("Failed to write {}: {err}", out_png.display());
            std::process::exit(1);
        }
        tracing::info!(
            out = %out_png.display(),
            width = rendered.width,
            height = rendered.height,
            partial = rendered.partial,
            "rendered PNG cleanly"
        );
        return;
    }

    let filename = cli
        .file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Document.pdf")
        .to_string();
    let session = match Session::open_with_limits(bytes, Limits::standalone(), filename) {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(%err, "failed to open PDF");
            eprintln!("Failed to open PDF: {err}");
            std::process::exit(1);
        }
    };

    let rtl = detect_rtl(cli.lang.as_deref());
    let win = match window(session, rtl) {
        Ok(w) => w,
        Err(err) => {
            eprintln!("Failed to create viewer window: {err}");
            std::process::exit(1);
        }
    };

    win.on_link(|target| {
        println!("link: {target}");
    });

    if let Err(err) = win.run() {
        eprintln!("Viewer exited with error: {err}");
        std::process::exit(1);
    }
}
