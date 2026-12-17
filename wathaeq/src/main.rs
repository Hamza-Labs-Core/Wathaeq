// SPDX-License-Identifier: MPL-2.0
//! Standalone desktop PDF viewer & Phase 2 organizer/export CLI binary for Wathaeq (وثائق).
//!
//! Viewer & single-page render usage:
//!   wathaeq [--lang=ar|en] [--password <pw>] <file.pdf>
//!   wathaeq --render-png <out.png> [--page <1-based>] [--scale <f32>] [--password <pw>] <file.pdf>
//!
//! Phase 2 page-organization, overlay & export subcommands:
//!   wathaeq rotate --pages <range> --deg <90|180|270|-90> [--incremental] -o <out.pdf> <in.pdf>
//!   wathaeq extract --pages <range> -o <out.pdf> <in.pdf>
//!   wathaeq delete --pages <range> -o <out.pdf> <in.pdf>
//!   wathaeq merge -o <out.pdf> <in1.pdf|img> <in2.pdf|img> ...
//!   wathaeq split (--every <N> | --by-bookmarks | --ranges <r1;r2>) -o <out_dir> <in.pdf>
//!   wathaeq crop --margins <l,t,r,b> [--pages <range>] -o <out.pdf> <in.pdf>
//!   wathaeq watermark --text <text> [--angle <deg>] [--opacity <0..1>] [--tile] [--behind] -o <out.pdf> <in.pdf>
//!   wathaeq header-footer [--header-left ...] [--footer-center ...] [--rtl] [--shrink] -o <out.pdf> <in.pdf>
//!   wathaeq bates --prefix <p> [--suffix <s>] [--start <n>] [--digits <d>] -o <out.pdf> <in.pdf>
//!   wathaeq strip-overlays [--kind watermark|bates|header-footer] -o <out.pdf> <in.pdf>
//!   wathaeq export-images [--format png|jpeg|webp] [--dpi <72..600>] [--pages <range>] [--transparent] [--grayscale] -o <out_dir> <in.pdf>
//!   wathaeq export-text [--format txt|md|html] [--pages <range>] -o <out_file> <in.pdf>
//!   wathaeq extract-images [--pages <range>] -o <out_dir> <in.pdf>
//!   wathaeq impose [--booklet] [--n-up <1|2|4|6|9>] [--rtl] [--paper a4|letter|legal] [--landscape] -o <out.pdf> <in.pdf>

#![forbid(unsafe_code)]

use slint::ComponentHandle;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::AtomicBool;
use wathaeq_core::logging::{default_log_dir, init_file_logging};
use wathaeq_core::{
    classify_link, export_text, extract_embedded_images, extract_pages, impose_for_print,
    merge_sources, parse_page_list_ordered, parse_page_selection, sanitize_external_url,
    split_by_bookmarks, split_by_ranges, split_every_n, strip_wathaeq_overlays, write_atomic,
    BatesConfig, CropSpec, Document, EditSession, Error, HeaderFooterConfig, ImageFormat, Limits,
    LinkClass, MergeInput, NUpLayout, OverlayKind, OverlayLayer, OverlayPlacement, PageSize,
    PrintOptions, SaveMode, TextExportFormat, WatermarkConfig, WatermarkContent,
};
use wathaeq_render::{export_pages_to_images, render_checked, ImageExportOptions, RenderOptions};
use wathaeq_slint::{window_editable, window_locked, Session};

const USAGE: &str = "Usage:
  wathaeq [--lang=ar|en] [--password <pw>] [--render-png out.png --page 1 --scale 2.0] <file.pdf>
  wathaeq <rotate|extract|delete|merge|split|crop|watermark|header-footer|bates|strip-overlays|export-images|export-text|extract-images|impose> [options]";

const SUBCOMMANDS: &[&str] = &[
    "rotate",
    "extract",
    "delete",
    "merge",
    "split",
    "crop",
    "watermark",
    "header-footer",
    "bates",
    "strip-overlays",
    "export-images",
    "export-text",
    "extract-images",
    "impose",
];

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

// ============================================================================
// Phase 2 Headless CLI Subcommand Execution
// ============================================================================

fn next_flag_val(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{flag} requires a value"))
}

fn parse_paper_size(val: &str) -> Result<PageSize, String> {
    match val.trim().to_ascii_lowercase().as_str() {
        "a4" => Ok(PageSize::A4),
        "letter" => Ok(PageSize::Letter),
        "legal" => Ok(PageSize::Legal),
        other => Err(format!("unsupported --paper '{other}' (expected a4, letter, legal)")),
    }
}

fn write_pdf_safely(input: Option<&Path>, output: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(inp) = input {
        if same_file_target(inp, output) {
            return Err("refusing to overwrite input PDF in place; specify a different -o output path".to_string());
        }
    }
    write_atomic(output, bytes).map_err(|e| format!("failed to write output ({:?})", e.kind()))
}

fn run_subcommand(subcmd: &str, rest: Vec<String>) -> Result<String, String> {
    let limits = Limits::standalone();
    let mut iter = rest.into_iter();
    let mut output: Option<PathBuf> = None;
    let mut password = String::new();
    let mut pages_spec: Option<String> = None;
    let mut deg: i32 = 90;
    let mut incremental = false;
    let mut every: Option<usize> = None;
    let mut by_bookmarks = false;
    let mut ranges_spec: Option<String> = None;
    let mut margins_spec: Option<String> = None;
    let mut text_val = String::new();
    let mut angle: f32 = 45.0;
    let mut opacity: f32 = 0.25;
    let mut tile = false;
    let mut behind = false;
    let mut header_left = String::new();
    let mut header_center = String::new();
    let mut header_right = String::new();
    let mut footer_left = String::new();
    let mut footer_center = String::new();
    let mut footer_right = String::new();
    let mut rtl = false;
    let mut shrink = false;
    let mut prefix = "DOC-".to_string();
    let mut suffix = String::new();
    let mut start_num: u64 = 1;
    let mut digits: usize = 6;
    let mut kind_str: Option<String> = None;
    let mut format_str = String::new();
    let mut dpi: u16 = 150;
    let mut transparent = false;
    let mut grayscale = false;
    let mut booklet = false;
    let mut n_up: usize = 1;
    let mut paper = PageSize::A4;
    let mut landscape = false;
    let mut inputs: Vec<PathBuf> = Vec::new();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-o" | "--output" => output = Some(PathBuf::from(next_flag_val(&mut iter, &arg)?)),
            "--password" => password = next_flag_val(&mut iter, "--password")?,
            "--pages" => pages_spec = Some(next_flag_val(&mut iter, "--pages")?),
            "--deg" => {
                let v = next_flag_val(&mut iter, "--deg")?;
                deg = v.parse::<i32>().map_err(|_| format!("invalid --deg '{v}'"))?;
            }
            "--incremental" => incremental = true,
            "--every" => {
                let v = next_flag_val(&mut iter, "--every")?;
                every = Some(v.parse::<usize>().map_err(|_| format!("invalid --every '{v}'"))?);
            }
            "--by-bookmarks" => by_bookmarks = true,
            "--ranges" => ranges_spec = Some(next_flag_val(&mut iter, "--ranges")?),
            "--margins" => margins_spec = Some(next_flag_val(&mut iter, "--margins")?),
            "--text" => text_val = next_flag_val(&mut iter, "--text")?,
            "--angle" => {
                let v = next_flag_val(&mut iter, "--angle")?;
                angle = v.parse::<f32>().map_err(|_| format!("invalid --angle '{v}'"))?;
            }
            "--opacity" => {
                let v = next_flag_val(&mut iter, "--opacity")?;
                opacity = v.parse::<f32>().map_err(|_| format!("invalid --opacity '{v}'"))?;
            }
            "--tile" => tile = true,
            "--behind" => behind = true,
            "--header-left" => header_left = next_flag_val(&mut iter, "--header-left")?,
            "--header-center" => header_center = next_flag_val(&mut iter, "--header-center")?,
            "--header-right" => header_right = next_flag_val(&mut iter, "--header-right")?,
            "--footer-left" => footer_left = next_flag_val(&mut iter, "--footer-left")?,
            "--footer-center" => footer_center = next_flag_val(&mut iter, "--footer-center")?,
            "--footer-right" => footer_right = next_flag_val(&mut iter, "--footer-right")?,
            "--rtl" => rtl = true,
            "--shrink" => shrink = true,
            "--prefix" => prefix = next_flag_val(&mut iter, "--prefix")?,
            "--suffix" => suffix = next_flag_val(&mut iter, "--suffix")?,
            "--start" => {
                let v = next_flag_val(&mut iter, "--start")?;
                start_num = v.parse::<u64>().map_err(|_| format!("invalid --start '{v}'"))?;
            }
            "--digits" => {
                let v = next_flag_val(&mut iter, "--digits")?;
                digits = v.parse::<usize>().map_err(|_| format!("invalid --digits '{v}'"))?;
            }
            "--kind" => kind_str = Some(next_flag_val(&mut iter, "--kind")?),
            "--format" => format_str = next_flag_val(&mut iter, "--format")?,
            "--dpi" => {
                let v = next_flag_val(&mut iter, "--dpi")?;
                dpi = v.parse::<u16>().map_err(|_| format!("invalid --dpi '{v}'"))?;
            }
            "--transparent" => transparent = true,
            "--grayscale" => grayscale = true,
            "--booklet" => booklet = true,
            "--n-up" => {
                let v = next_flag_val(&mut iter, "--n-up")?;
                n_up = v.parse::<usize>().map_err(|_| format!("invalid --n-up '{v}'"))?;
            }
            "--paper" => paper = parse_paper_size(&next_flag_val(&mut iter, "--paper")?)?,
            "--landscape" => landscape = true,
            "-h" | "--help" => return Err(USAGE.to_string()),
            other if other.starts_with('-') => return Err(format!("unknown option '{other}' for {subcmd}")),
            path => inputs.push(PathBuf::from(path)),
        }
    }

    let out_path = output.ok_or_else(|| format!("{subcmd} requires -o <output>"))?;
    let save_mode = if incremental {
        SaveMode::Incremental
    } else {
        SaveMode::Compact
    };

    match subcmd {
        "rotate" => {
            let inp = inputs.first().ok_or("rotate requires an input PDF")?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session =
                EditSession::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => parse_page_selection(s, session.page_count()).map_err(|e| e.to_string())?,
                None => (0..session.page_count()).collect(),
            };
            session.rotate_pages(&pages, deg).map_err(|e| e.to_string())?;
            let out_bytes = session.save_bytes(save_mode).map_err(|e| e.to_string())?;
            write_pdf_safely(Some(inp), &out_path, &out_bytes)?;
            Ok(format!("Rotated {} page(s) by {deg}°", pages.len()))
        }
        "extract" => {
            let inp = inputs.first().ok_or("extract requires an input PDF")?;
            let spec = pages_spec.as_deref().ok_or("extract requires --pages <range>")?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let doc = Document::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            let pages = parse_page_list_ordered(spec, doc.page_count()).map_err(|e| e.to_string())?;
            let out_bytes = extract_pages(&doc, &pages).map_err(|e| e.to_string())?;
            write_pdf_safely(Some(inp), &out_path, &out_bytes)?;
            Ok(format!("Extracted {} page(s)", pages.len()))
        }
        "delete" => {
            let inp = inputs.first().ok_or("delete requires an input PDF")?;
            let spec = pages_spec.as_deref().ok_or("delete requires --pages <range>")?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session =
                EditSession::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            let pages = parse_page_selection(spec, session.page_count()).map_err(|e| e.to_string())?;
            session.delete_pages(&pages).map_err(|e| e.to_string())?;
            let out_bytes = session.save_bytes(save_mode).map_err(|e| e.to_string())?;
            write_pdf_safely(Some(inp), &out_path, &out_bytes)?;
            Ok(format!("Deleted {} page(s)", pages.len()))
        }
        "merge" => {
            if inputs.is_empty() {
                return Err("merge requires at least one input PDF or image".to_string());
            }
            enum Loaded {
                Pdf(Box<Document>, String),
                Img(Vec<u8>, String),
            }
            let mut loaded = Vec::with_capacity(inputs.len());
            for p in &inputs {
                let raw = read_bounded(p, limits.max_input_bytes).map_err(|e| e.to_string())?;
                let title = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Document")
                    .to_string();
                if ImageFormat::detect(&raw).is_some() {
                    loaded.push(Loaded::Img(raw, title));
                } else {
                    let doc = Document::open_with_password(raw, &password, limits)
                        .map_err(|e| e.to_string())?;
                    loaded.push(Loaded::Pdf(Box::new(doc), title));
                }
            }
            let merge_inputs: Vec<MergeInput<'_>> = loaded
                .iter()
                .map(|item| match item {
                    Loaded::Pdf(doc, title) => MergeInput::Pdf {
                        doc: doc.as_ref(),
                        pages: None,
                        bookmark_title: title.clone(),
                    },
                    Loaded::Img(bytes, title) => MergeInput::Image {
                        bytes,
                        page_size: paper,
                        margin_pt: 24.0,
                        bookmark_title: title.clone(),
                    },
                })
                .collect();
            let merged = merge_sources(&merge_inputs, limits).map_err(|e| e.to_string())?;
            write_pdf_safely(inputs.first().map(|p| p.as_path()), &out_path, &merged)?;
            Ok(format!("Merged {} input(s)", inputs.len()))
        }
        "split" => {
            let inp = inputs.first().ok_or("split requires an input PDF")?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let doc = Document::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("failed to create output dir ({:?})", e.kind()))?;
            let parts: Vec<(String, Vec<u8>)> = if by_bookmarks {
                split_by_bookmarks(&doc).map_err(|e| e.to_string())?
            } else if let Some(rs) = &ranges_spec {
                let specs: Vec<&str> = rs.split(';').map(str::trim).filter(|s| !s.is_empty()).collect();
                split_by_ranges(&doc, &specs)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .enumerate()
                    .map(|(i, b)| (format!("part-{}", i + 1), b))
                    .collect()
            } else {
                let n = every.unwrap_or(1);
                split_every_n(&doc, n)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .enumerate()
                    .map(|(i, b)| (format!("part-{}", i + 1), b))
                    .collect()
            };
            let count = parts.len();
            for (idx, (label, part_bytes)) in parts.into_iter().enumerate() {
                let safe: String = label
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                    .take(48)
                    .collect();
                let fname = format!("{:03}-{}.pdf", idx + 1, if safe.is_empty() { "part" } else { &safe });
                write_atomic(&out_path.join(fname), &part_bytes)
                    .map_err(|e| format!("failed to write split part ({:?})", e.kind()))?;
            }
            Ok(format!("Split into {count} PDF file(s)"))
        }
        "crop" => {
            let inp = inputs.first().ok_or("crop requires an input PDF")?;
            let ms = margins_spec.as_deref().ok_or("crop requires --margins l,t,r,b")?;
            let nums: Vec<f64> = ms
                .split(',')
                .map(|s| s.trim().parse::<f64>().map_err(|_| format!("invalid margin '{s}'")))
                .collect::<Result<_, _>>()?;
            if nums.len() != 4 {
                return Err("--margins requires 4 comma-separated numbers: left,top,right,bottom".to_string());
            }
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session =
                EditSession::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => parse_page_selection(s, session.page_count()).map_err(|e| e.to_string())?,
                None => (0..session.page_count()).collect(),
            };
            session
                .crop_pages(
                    &pages,
                    CropSpec::Margins {
                        left: nums[0],
                        top: nums[1],
                        right: nums[2],
                        bottom: nums[3],
                    },
                )
                .map_err(|e| e.to_string())?;
            let out_bytes = session.save_bytes(save_mode).map_err(|e| e.to_string())?;
            write_pdf_safely(Some(inp), &out_path, &out_bytes)?;
            Ok(format!("Cropped {} page(s)", pages.len()))
        }
        "watermark" => {
            let inp = inputs.first().ok_or("watermark requires an input PDF")?;
            if text_val.trim().is_empty() {
                return Err("watermark requires --text <text>".to_string());
            }
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session =
                EditSession::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => Some(parse_page_selection(s, session.page_count()).map_err(|e| e.to_string())?),
                None => None,
            };
            session.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                content: WatermarkContent::Text {
                    text: text_val,
                    font_size: 52.0,
                    color: [0.45, 0.45, 0.45],
                },
                angle_deg: angle,
                opacity,
                scale: 1.0,
                tile,
                placement: if behind {
                    OverlayPlacement::Behind
                } else {
                    OverlayPlacement::Above
                },
                pages,
                show_on_screen: true,
                show_on_print: true,
            }));
            let out_bytes = session.save_bytes(save_mode).map_err(|e| e.to_string())?;
            write_pdf_safely(Some(inp), &out_path, &out_bytes)?;
            Ok("Applied non-destructive watermark".to_string())
        }
        "header-footer" => {
            let inp = inputs.first().ok_or("header-footer requires an input PDF")?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session =
                EditSession::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => Some(parse_page_selection(s, session.page_count()).map_err(|e| e.to_string())?),
                None => None,
            };
            let filename = inp
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Document.pdf")
                .to_string();
            session.add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
                header_left,
                header_center,
                header_right,
                footer_left,
                footer_center,
                footer_right,
                rtl,
                pages,
                filename,
                shrink_to_avoid_overlap: shrink,
                ..Default::default()
            }));
            let out_bytes = session.save_bytes(save_mode).map_err(|e| e.to_string())?;
            write_pdf_safely(Some(inp), &out_path, &out_bytes)?;
            Ok("Applied non-destructive header/footer".to_string())
        }
        "bates" => {
            let inp = inputs.first().ok_or("bates requires an input PDF")?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session =
                EditSession::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => Some(parse_page_selection(s, session.page_count()).map_err(|e| e.to_string())?),
                None => None,
            };
            session.add_overlay(OverlayLayer::Bates(BatesConfig {
                prefix,
                suffix,
                start_number: start_num,
                digits,
                pages,
                ..Default::default()
            }));
            let out_bytes = session.save_bytes(save_mode).map_err(|e| e.to_string())?;
            write_pdf_safely(Some(inp), &out_path, &out_bytes)?;
            Ok("Applied Bates numbering".to_string())
        }
        "strip-overlays" => {
            let inp = inputs.first().ok_or("strip-overlays requires an input PDF")?;
            let kind = match kind_str.as_deref() {
                None => None,
                Some("watermark") => Some(OverlayKind::Watermark),
                Some("bates") => Some(OverlayKind::Bates),
                Some("header-footer") => Some(OverlayKind::HeaderFooter),
                Some(other) => return Err(format!("unknown --kind '{other}'")),
            };
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let doc = Document::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            let out_bytes = strip_wathaeq_overlays(&doc, kind).map_err(|e| e.to_string())?;
            write_pdf_safely(Some(inp), &out_path, &out_bytes)?;
            Ok("Stripped Wathaeq overlays".to_string())
        }
        "export-images" => {
            let inp = inputs.first().ok_or("export-images requires an input PDF")?;
            let format = match format_str.to_ascii_lowercase().as_str() {
                "" | "png" => ImageFormat::Png,
                "jpg" | "jpeg" => ImageFormat::Jpeg,
                "webp" => ImageFormat::WebP,
                other => return Err(format!("unsupported --format '{other}' (expected png, jpeg, webp)")),
            };
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let doc = Document::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => Some(parse_page_selection(s, doc.page_count()).map_err(|e| e.to_string())?),
                None => None,
            };
            let cancel = AtomicBool::new(false);
            let exported = export_pages_to_images(
                &doc,
                pages.as_deref(),
                ImageExportOptions {
                    format,
                    dpi,
                    transparent_bg: transparent,
                    grayscale,
                    ..Default::default()
                },
                &cancel,
            )
            .map_err(|e| e.to_string())?;
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("failed to create output dir ({:?})", e.kind()))?;
            for img in &exported {
                let name = format!("page-{:04}.{}", img.page + 1, img.format.extension());
                write_atomic(&out_path.join(name), &img.bytes)
                    .map_err(|e| format!("failed to write image ({:?})", e.kind()))?;
            }
            Ok(format!("Exported {} image(s)", exported.len()))
        }
        "export-text" => {
            let inp = inputs.first().ok_or("export-text requires an input PDF")?;
            let fmt = match format_str.to_ascii_lowercase().as_str() {
                "" | "txt" | "text" => TextExportFormat::PlainText,
                "md" | "markdown" => TextExportFormat::Markdown,
                "html" | "htm" => TextExportFormat::Html,
                other => return Err(format!("unsupported --format '{other}' (expected txt, md, html)")),
            };
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let doc = Document::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => Some(parse_page_selection(s, doc.page_count()).map_err(|e| e.to_string())?),
                None => None,
            };
            let txt = export_text(&doc, pages.as_deref(), fmt).map_err(|e| e.to_string())?;
            write_atomic(&out_path, txt.as_bytes())
                .map_err(|e| format!("failed to write text export ({:?})", e.kind()))?;
            Ok(format!("Exported {} bytes of text", txt.len()))
        }
        "extract-images" => {
            let inp = inputs.first().ok_or("extract-images requires an input PDF")?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let doc = Document::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => Some(parse_page_selection(s, doc.page_count()).map_err(|e| e.to_string())?),
                None => None,
            };
            let imgs = extract_embedded_images(&doc, pages.as_deref()).map_err(|e| e.to_string())?;
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("failed to create output dir ({:?})", e.kind()))?;
            for (idx, img) in imgs.iter().enumerate() {
                let name = format!("img-{:04}-p{}.{}", idx + 1, img.page + 1, img.format.extension());
                write_atomic(&out_path.join(name), &img.bytes)
                    .map_err(|e| format!("failed to write extracted image ({:?})", e.kind()))?;
            }
            Ok(format!("Extracted {} embedded image(s)", imgs.len()))
        }
        "impose" => {
            let inp = inputs.first().ok_or("impose requires an input PDF")?;
            let nup_layout = match n_up {
                1 => NUpLayout::One,
                2 => NUpLayout::Two,
                4 => NUpLayout::Four,
                6 => NUpLayout::Six,
                9 => NUpLayout::Nine,
                other => return Err(format!("unsupported --n-up {other} (expected 1, 2, 4, 6, 9)")),
            };
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let doc = Document::open_with_password(bytes, &password, limits).map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => Some(parse_page_list_ordered(s, doc.page_count()).map_err(|e| e.to_string())?),
                None => None,
            };
            let out_bytes = impose_for_print(
                &doc,
                pages.as_deref(),
                PrintOptions {
                    sheet_size: paper,
                    landscape,
                    n_up: nup_layout,
                    booklet,
                    rtl_binding: rtl,
                    ..Default::default()
                },
            )
            .map_err(|e| e.to_string())?;
            write_pdf_safely(Some(inp), &out_path, &out_bytes)?;
            Ok(if booklet {
                "Generated saddle-stitch booklet PDF".to_string()
            } else {
                format!("Generated {n_up}-up print PDF")
            })
        }
        _ => Err(format!("unknown subcommand '{subcmd}'\n{USAGE}")),
    }
}

fn run() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = raw_args.first() {
        if SUBCOMMANDS.contains(&first.as_str()) {
            let subcmd = first.clone();
            let rest = raw_args.into_iter().skip(1).collect();
            return match run_subcommand(&subcmd, rest) {
                Ok(msg) => {
                    tracing::info!(subcommand = %subcmd, "CLI subcommand succeeded");
                    println!("{msg}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    tracing::warn!(subcommand = %subcmd, "CLI subcommand failed");
                    eprintln!("{err}");
                    ExitCode::from(1)
                }
            };
        }
    }

    let cli = match parse_args_from(raw_args) {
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

    let save_base_path = cli.file.clone();
    let export_base_path = cli.file.clone();

    // Open once; only retain raw bytes for interactive unlock if PasswordRequired occurs.
    let win = match Session::open_with_password(bytes, password, limits, filename.clone()) {
        Ok(session) => match window_editable(
            session,
            rtl,
            move |pdf_bytes, compact| {
                let stem = save_base_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("document");
                let parent = save_base_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let out = parent.join(format!("{stem}-edited.pdf"));
                write_atomic(&out, &pdf_bytes)
                    .map_err(|e| format!("Save failed ({:?})", e.kind()))?;
                let mode_tag = if compact { "compact" } else { "incremental" };
                tracing::info!(bytes = pdf_bytes.len(), mode = mode_tag, "saved edited PDF atomically");
                Ok(if rtl {
                    format!("تم الحفظ ({mode_tag})")
                } else {
                    format!("Saved ({mode_tag})")
                })
            },
            move |images| {
                let stem = export_base_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("document");
                let parent = export_base_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                for img in &images {
                    let out = parent.join(format!(
                        "{stem}-page-{:04}.{}",
                        img.page + 1,
                        img.format.extension()
                    ));
                    write_atomic(&out, &img.bytes)
                        .map_err(|e| format!("Export failed ({:?})", e.kind()))?;
                }
                tracing::info!(count = images.len(), "exported page images atomically");
                Ok(if rtl {
                    format!("تم تصدير {} صورة", images.len())
                } else {
                    format!("Exported {} image(s)", images.len())
                })
            },
        ) {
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

    #[test]
    fn phase2_cli_subcommands_round_trip_rotate_watermark_export_and_impose() {
        let dir = std::env::temp_dir().join(format!("wathaeq-cli-p2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Build a minimal 2-page PDF using PdfBuilder (zero extra dev-deps needed in `wathaeq`).
        let mut builder = wathaeq_core::PdfBuilder::new();
        let cat = builder.alloc_id();
        let pages = builder.alloc_id();
        let p1 = builder.add_object(wathaeq_core::PdfVal::Dict(vec![
            (b"Type".to_vec(), wathaeq_core::PdfVal::name(b"Page")),
            (b"Parent".to_vec(), wathaeq_core::PdfVal::obj_ref(pages)),
            (b"MediaBox".to_vec(), wathaeq_core::PdfVal::rect(0.0, 0.0, 300.0, 400.0)),
        ]));
        let p2 = builder.add_object(wathaeq_core::PdfVal::Dict(vec![
            (b"Type".to_vec(), wathaeq_core::PdfVal::name(b"Page")),
            (b"Parent".to_vec(), wathaeq_core::PdfVal::obj_ref(pages)),
            (b"MediaBox".to_vec(), wathaeq_core::PdfVal::rect(0.0, 0.0, 300.0, 400.0)),
        ]));
        builder.set_object(
            pages,
            wathaeq_core::PdfVal::Dict(vec![
                (b"Type".to_vec(), wathaeq_core::PdfVal::name(b"Pages")),
                (
                    b"Kids".to_vec(),
                    wathaeq_core::PdfVal::Array(vec![
                        wathaeq_core::PdfVal::obj_ref(p1),
                        wathaeq_core::PdfVal::obj_ref(p2),
                    ]),
                ),
                (b"Count".to_vec(), wathaeq_core::PdfVal::Int(2)),
            ]),
        );
        builder.set_object(
            cat,
            wathaeq_core::PdfVal::Dict(vec![
                (b"Type".to_vec(), wathaeq_core::PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), wathaeq_core::PdfVal::obj_ref(pages)),
            ]),
        );
        builder.set_catalog_id(cat);
        let src_pdf = dir.join("in.pdf");
        write_atomic(&src_pdf, &builder.finish_compact(Limits::standalone()).unwrap()).unwrap();

        // 1. Rotate page 1 incrementally
        let rot_pdf = dir.join("rot.pdf");
        run_subcommand(
            "rotate",
            vec![
                "--pages".into(),
                "1".into(),
                "--deg".into(),
                "90".into(),
                "--incremental".into(),
                "-o".into(),
                rot_pdf.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .expect("cli rotate");
        let rot_doc = Document::open(std::fs::read(&rot_pdf).unwrap(), Limits::standalone()).unwrap();
        assert_eq!(rot_doc.page_info(0).unwrap().rotation, 90);
        assert_eq!(rot_doc.page_info(1).unwrap().rotation, 0);

        // 2. Bates numbering
        let bates_pdf = dir.join("bates.pdf");
        run_subcommand(
            "bates",
            vec![
                "--prefix".into(),
                "EX-".into(),
                "--start".into(),
                "10".into(),
                "--digits".into(),
                "4".into(),
                "-o".into(),
                bates_pdf.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .expect("cli bates");
        let bdoc = Document::open(std::fs::read(&bates_pdf).unwrap(), Limits::standalone()).unwrap();
        assert!(bdoc.page_text(0).unwrap().text.contains("EX-0010"));
        assert!(bdoc.page_text(1).unwrap().text.contains("EX-0011"));

        // 3. Export text as HTML
        let html_out = dir.join("out.html");
        run_subcommand(
            "export-text",
            vec![
                "--format".into(),
                "html".into(),
                "-o".into(),
                html_out.to_string_lossy().into(),
                bates_pdf.to_string_lossy().into(),
            ],
        )
        .expect("cli export-text");
        let html = std::fs::read_to_string(&html_out).unwrap();
        assert!(html.contains("EX-0010"));

        // 4. Booklet imposition
        let booklet_out = dir.join("booklet.pdf");
        run_subcommand(
            "impose",
            vec![
                "--booklet".into(),
                "--rtl".into(),
                "-o".into(),
                booklet_out.to_string_lossy().into(),
                bates_pdf.to_string_lossy().into(),
            ],
        )
        .expect("cli impose booklet");
        let imp_doc =
            Document::open(std::fs::read(&booklet_out).unwrap(), Limits::standalone()).unwrap();
        assert_eq!(imp_doc.page_count(), 2);

        // 5. Refuse overwriting input PDF in place
        assert!(run_subcommand(
            "rotate",
            vec![
                "--deg".into(),
                "90".into(),
                "-o".into(),
                src_pdf.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
