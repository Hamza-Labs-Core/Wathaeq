// SPDX-License-Identifier: MPL-2.0
//! Standalone desktop PDF viewer & Phase 2 organizer/export CLI binary for Wathaeq (وثائق).
//!
//! Viewer & single-page render usage:
//!   wathaeq [--lang=ar|en] [--password <pw>] <file.pdf>
//!   wathaeq --render-png <out.png> [--page <1-based>] [--scale <f32>] [--password <pw>] <file.pdf>
//!
//! Phase 2 page-organization, overlay & export subcommands:
//!   wathaeq rotate --pages <range> --deg <90|180|270|-90> [--incremental|--compact] [--allow-decrypt] -o <out.pdf> <in.pdf>
//!   wathaeq extract --pages <range> [--allow-decrypt] -o <out.pdf> <in.pdf>
//!   wathaeq delete --pages <range> [--incremental|--compact] [--allow-decrypt] -o <out.pdf> <in.pdf>
//!   wathaeq merge [--paper a4|letter|legal] [--allow-decrypt] -o <out.pdf> <in1.pdf[:range]|img> ...
//!   wathaeq split (--every <N> | --by-bookmarks | --ranges <r1;r2> | --max-size <bytes>) [--allow-decrypt] -o <out_dir> <in.pdf>
//!   wathaeq crop --margins <l,t,r,b> [--pages <range>] [--incremental|--compact] [--allow-decrypt] -o <out.pdf> <in.pdf>
//!   wathaeq watermark (--text <text> | --image <file> | --pdf <file> [--pdf-page <n>] | --svg <file>) [--font <ttf>] [--angle <deg>] [--opacity <0..1>] [--scale <f32>] [--tile] [--behind] -o <out.pdf> <in.pdf>
//!   wathaeq header-footer [--header-left ...] [--footer-center ...] [--font <ttf>] [--rtl] [--shrink] -o <out.pdf> <in.pdf>
//!   wathaeq bates --prefix <p> [--suffix <s>] [--start <n>] [--digits <d>] [--font <ttf>] -o <out.pdf> <in.pdf>
//!   wathaeq strip-overlays [--kind watermark|bates|header-footer] [--allow-decrypt] -o <out.pdf> <in.pdf>
//!   wathaeq replace --pages <range> --from <replacement.pdf> [--src-pages <range>] [--incremental|--compact] [--allow-decrypt] -o <out.pdf> <in.pdf>
//!   wathaeq page-labels [--start-page <1-based>] [--style decimal|upper-roman|lower-roman|upper-alpha|lower-alpha|arabic-indic|none|clear] [--prefix <p>] [--start <n>] -o <out.pdf> <in.pdf>
//!   wathaeq export-images [--format png|jpeg|webp] [--dpi <72..600>] [--pages <range>] [--transparent] [--grayscale] -o <out_dir> <in.pdf>
//!   wathaeq export-office --format docx|xlsx|pptx -o <out_file> <in.pdf>
//!   wathaeq export-text [--format txt|md|html] [--pages <range>] -o <out_file> <in.pdf>
//!   wathaeq extract-images [--pages <range>] -o <out_dir> <in.pdf>
//!   wathaeq impose [--booklet] [--n-up <1|2|4|6|9>] [--scale fit|actual|shrink] [--margin <pt>] [--no-annotations] [--grayscale] [--rtl] [--paper a4|letter|legal] [--landscape] -o <out.pdf> <in.pdf>

#![forbid(unsafe_code)]
// A GUI program on Windows: starting it from the Start menu opens no console
// window. `maktab_kit::console` keeps the command line and the errors working.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod asking;
mod attached;
mod batch;
mod comment_files;
mod edited_copy;
mod handoff;
mod hub;
mod open_files;
mod parts;
mod signing;

use edited_copy::EditedCopy;
use slint::{ComponentHandle, Model};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wathaeq_core::logging::{default_log_dir, init_file_logging};
use wathaeq_core::{
    classify_link, export_text_to_writer, extract_embedded_images, extract_pages_checked,
    impose_for_print_checked, merge_sources_checked, parse_page_list_ordered, parse_page_selection,
    sanitize_external_url, split_by_bookmarks, split_by_ranges, split_by_size, split_every_n,
    strip_wathaeq_overlays_checked, write_atomic, write_atomic_stream, BatesConfig, CropSpec,
    Document, EditSession, Error, HeaderFooterConfig, ImageFormat, Limits, LinkClass, MergeInput,
    NUpLayout, OverlayKind, OverlayLayer, OverlayPlacement, PageLabelRange, PageLabelStyle,
    PageSize, PrintOptions, PrintScale, SaveMode, SaveOptions, TextExportFormat, WatermarkConfig,
    WatermarkContent, Written,
};
use wathaeq_render::{
    export_pages_to_images_with, render_checked, ImageExportOptions, RenderOptions,
};
use wathaeq_slint::drives::{self, InUse};
use wathaeq_slint::update::{
    default_managed_install_dir, default_update_config, is_path_inside_dir,
    safe_default_output_dir, saved_as, validate_output_path_outside_install_dir,
};
use wathaeq_slint::{
    after_update, save_target, window_with_tabs, ExportQuestion, ExportTarget, Session, TabSet,
    ViewerWindow,
};

/// The name of the app, for the title of a message box.
const APP: &str = "Wathaeq · وثائق";

const USAGE: &str = "Usage:
  wathaeq batch (--steps <steps> | --workflow <file>) [--save <new file>] [-o <folder> <files or folders>...] [--lang=ar]
  wathaeq verify-cert input.pdf [--ca roots.pem] [--lang=ar]
  wathaeq sign-cert input.pdf --cert chain.pem --key private.pem --output new.pdf [--reason text] [--location text] [--visible]
  wathaeq [--lang=ar|en] [--password <pw>] [file.pdf|file.epub|file.cbz|file.md]
  wathaeq export-pdf -o <new.pdf> <document>
  wathaeq <export-epub|export-cbz|export-pdfa> [--allow-decrypt] -o <new file> <document>
  wathaeq export-text --format txt|md|html -o <new file> <document>
  wathaeq export-comments [--lang=ar|en] -o <comments.xfdf|comments.fdf|comments.annot.json> <document>
  wathaeq import-comments -o <new.pdf> <document> <comments.xfdf|comments.annot.json>
  wathaeq [--lang=ar|en] [--password <pw>] --render-png out.png [--page 1] [--scale 2.0] <file.pdf>
  wathaeq <ocr|rotate|extract|delete|merge|split|crop|watermark|header-footer|bates|strip-overlays|replace|page-labels|export-images|export-office|export-text|extract-images|impose> [options]";

const SUBCOMMANDS: &[&str] = &[
    "ocr",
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
    "replace",
    "page-labels",
    "export-images",
    "export-pdf",
    "export-epub",
    "export-cbz",
    "export-pdfa",
    "export-comments",
    "import-comments",
    "export-office",
    "export-text",
    "extract-images",
    "impose",
];

fn is_password_flag_token(arg: &str) -> bool {
    arg == "--password" || arg.starts_with("--password=") || arg == "-p" || arg.starts_with("-p=")
}

fn looks_like_negative_number(s: &str) -> bool {
    s.strip_prefix('-')
        .and_then(|rest| rest.chars().next())
        .is_some_and(|c| c.is_ascii_digit() || c == '.')
}

/// Whether something has this name. An error when the drive can't say, which would be the same for
/// every other name.
fn path_occupied(candidate: &Path) -> std::io::Result<bool> {
    match drives::at(candidate) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn resolve_output_dir(
    base_path: &Path,
    install_dir: Option<&Path>,
    fallback_override: Option<&Path>,
) -> (PathBuf, bool) {
    let base_parent = base_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Some(managed) = install_dir {
        if is_path_inside_dir(base_parent, managed) {
            let target_dir = match fallback_override {
                Some(dir) if !is_path_inside_dir(dir, managed) => dir.to_path_buf(),
                _ => safe_default_output_dir(base_path, Some(managed)),
            };
            return (target_dir, true);
        }
    }
    (base_parent.to_path_buf(), false)
}

/// Resolve a non-colliding edited output path next to `base_path`, verifying the chosen path
/// never aliases `base_path` or any contributing imported/merged source file in `extra_inputs`,
/// never defaults inside the managed Wathaeq installation directory, and never silently
/// overwrites an existing file when redirected out of the managed install directory.
#[cfg(test)]
fn resolve_safe_edited_output_path(
    base_path: &Path,
    extra_inputs: &[PathBuf],
) -> Result<PathBuf, String> {
    let install_dir = default_managed_install_dir();
    resolve_safe_edited_output_path_with_install_dir(
        base_path,
        extra_inputs,
        install_dir.as_deref(),
        false,
    )
    .map(|(path, _)| path)
}

#[cfg(test)]
fn resolve_safe_edited_output_path_with_install_dir(
    base_path: &Path,
    extra_inputs: &[PathBuf],
    install_dir: Option<&Path>,
    rtl: bool,
) -> Result<(PathBuf, bool), String> {
    resolve_safe_edited_output_path_in_dir(base_path, extra_inputs, install_dir, None, rtl)
}

#[cfg(test)]
fn resolve_safe_edited_output_path_in_dir(
    base_path: &Path,
    extra_inputs: &[PathBuf],
    install_dir: Option<&Path>,
    fallback_override: Option<&Path>,
    rtl: bool,
) -> Result<(PathBuf, bool), String> {
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    let (parent, redirected) = resolve_output_dir(base_path, install_dir, fallback_override);

    let collides = |candidate: &Path| -> bool {
        same_file_target(base_path, candidate)
            || extra_inputs.iter().any(|p| same_file_target(p, candidate))
    };

    let first = parent.join(format!("{stem}-edited.pdf"));
    if !collides(&first) && !path_occupied(&first).unwrap() {
        if let Some(managed) = install_dir {
            validate_output_path_outside_install_dir(&first, managed, rtl)?;
        }
        return Ok((first, redirected));
    }
    let start_idx = if redirected { 1usize } else { 2usize };
    for n in start_idx..=10_000 {
        let candidate = parent.join(format!("{stem}-edited-{n}.pdf"));
        if !collides(&candidate) && !path_occupied(&candidate).unwrap() {
            if let Some(managed) = install_dir {
                validate_output_path_outside_install_dir(&candidate, managed, rtl)?;
            }
            return Ok((candidate, redirected));
        }
    }
    Err("Refusing to overwrite any existing or contributing file".to_string())
}

/// Atomically publish an edited PDF to a safe destination outside `install_dir`.
///
/// Publishes exclusively via [`edited_copy::create_new`] with bounded collision retry (`-1`,
/// `-2`, ...) so a save NEVER clobbers an existing file.
fn publish_safe_edited_pdf_in_dir(
    base_path: &Path,
    extra_inputs: &[PathBuf],
    install_dir: Option<&Path>,
    fallback_override: Option<&Path>,
    rtl: bool,
    pdf_bytes: &[u8],
) -> Result<(PathBuf, bool), String> {
    // A copy of a file from the program folder goes to another folder.
    let elsewhere = install_dir.is_some_and(|managed| base_path.starts_with(managed));
    if !elsewhere {
        edited_copy::check_drive(base_path, edited_copy::Chosen::ByItself, rtl)?;
    }
    let failed = |path: &Path, err: &std::io::Error| {
        edited_copy::failure(path, err, edited_copy::Chosen::ByItself, rtl)
    };
    let taken = |path: &Path| path_occupied(path).map_err(|err| failed(path, &err));
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    let (parent, redirected) = resolve_output_dir(base_path, install_dir, fallback_override);

    let base = base_path.to_path_buf();
    let in_use = InUse::of(extra_inputs.iter().chain([&base]));
    let collides = |candidate: &Path| in_use.has(candidate);

    let first = parent.join(format!("{stem}-edited.pdf"));
    if !collides(&first) {
        if let Some(managed) = install_dir {
            validate_output_path_outside_install_dir(&first, managed, rtl)?;
        }
        if !taken(&first)? {
            match edited_copy::create_new(&first, pdf_bytes) {
                Ok(()) => return Ok((first, redirected)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(failed(&first, &e)),
            }
        }
    }

    let start_idx = if redirected { 1usize } else { 2usize };
    for n in start_idx..=10_000 {
        let candidate = parent.join(format!("{stem}-edited-{n}.pdf"));
        if collides(&candidate) || taken(&candidate)? {
            continue;
        }
        if let Some(managed) = install_dir {
            validate_output_path_outside_install_dir(&candidate, managed, rtl)?;
        }
        match edited_copy::create_new(&candidate, pdf_bytes) {
            Ok(()) => return Ok((candidate, redirected)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(failed(&candidate, &e)),
        }
    }
    Err("Refusing to overwrite any existing or contributing file".to_string())
}

/// Resolve a non-colliding page-image export path next to `base_path`, verifying the chosen path
/// never aliases `base_path` or any contributing imported/merged source file (e.g., an imported
/// `report-page-0001.png`), never clobbers unrelated pre-existing files on collision fallback or
/// install-directory redirection, and never defaults inside the managed Wathaeq installation directory.
#[cfg(test)]
fn resolve_safe_export_page_path(
    base_path: &Path,
    page: usize,
    ext: &str,
    extra_inputs: &[PathBuf],
) -> Result<PathBuf, String> {
    let install_dir = default_managed_install_dir();
    resolve_safe_export_page_path_with_install_dir(
        base_path,
        page,
        ext,
        extra_inputs,
        install_dir.as_deref(),
        false,
    )
}

#[cfg(test)]
fn resolve_safe_export_page_path_with_install_dir(
    base_path: &Path,
    page: usize,
    ext: &str,
    extra_inputs: &[PathBuf],
    install_dir: Option<&Path>,
    rtl: bool,
) -> Result<PathBuf, String> {
    resolve_safe_export_page_path_in_dir(base_path, page, ext, extra_inputs, install_dir, None, rtl)
}

#[cfg(test)]
fn resolve_safe_export_page_path_in_dir(
    base_path: &Path,
    page: usize,
    ext: &str,
    extra_inputs: &[PathBuf],
    install_dir: Option<&Path>,
    fallback_override: Option<&Path>,
    rtl: bool,
) -> Result<PathBuf, String> {
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    let (parent, redirected) = resolve_output_dir(base_path, install_dir, fallback_override);

    let collides = |candidate: &Path| -> bool {
        same_file_target(base_path, candidate)
            || extra_inputs.iter().any(|p| same_file_target(p, candidate))
    };

    let first = parent.join(format!("{stem}-page-{:04}.{ext}", page + 1));
    if !collides(&first) && (!redirected || !path_occupied(&first).unwrap()) {
        if let Some(managed) = install_dir {
            validate_output_path_outside_install_dir(&first, managed, rtl)?;
        }
        return Ok(first);
    }
    let start_idx = if redirected { 1usize } else { 2usize };
    for n in start_idx..=10_000 {
        let candidate = parent.join(format!("{stem}-page-{:04}-{n}.{ext}", page + 1));
        if !collides(&candidate) && !path_occupied(&candidate).unwrap() {
            if let Some(managed) = install_dir {
                validate_output_path_outside_install_dir(&candidate, managed, rtl)?;
            }
            return Ok(candidate);
        }
    }
    Err("Refusing to overwrite any existing or contributing file".to_string())
}

/// How many of `pages` already have an image where [`publish_safe_export_page_in_dir`] would
/// put a new one. Images sent to another folder never replace anything, so they do not count.
fn count_taken_page_images(
    base_path: &Path,
    pages: impl Iterator<Item = i32>,
    ext: &str,
    install_dir: Option<&Path>,
) -> i32 {
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    let (parent, redirected) = resolve_output_dir(base_path, install_dir, None);
    if redirected {
        return 0;
    }
    pages
        .filter(|page| {
            path_occupied(&parent.join(format!("{stem}-page-{:04}.{ext}", page + 1)))
                .unwrap_or(false)
        })
        .count() as i32
}

/// Let `win` ask before exported images take the place of others next to the file it shows.
fn ask_before_replacing_images(win: &ViewerWindow, shown: impl Fn() -> Option<PathBuf> + 'static) {
    win.global::<ExportQuestion>().on_taken(move |pages, ext| {
        let shown = shown().filter(|base| drives::answers(base, drives::SOON));
        shown.map_or(0, |base| {
            let install_dir = default_managed_install_dir();
            count_taken_page_images(&base, pages.iter(), &ext, install_dir.as_deref())
        })
    });
}

/// Atomically publish an exported page image to a safe destination outside `install_dir`.
///
/// Files of the same name stay as they are unless `replace` is set. When redirected out of the managed install directory (or falling back past a colliding
/// contributing source), publishes exclusively via [`edited_copy::create_new`] with bounded
/// collision retry (`-1`, `-2`, ...) so concurrent exports NEVER clobber an existing file.
#[allow(clippy::too_many_arguments)]
fn publish_safe_export_page_in_dir(
    base_path: &Path,
    page: usize,
    ext: &str,
    extra_inputs: &[PathBuf],
    install_dir: Option<&Path>,
    fallback_override: Option<&Path>,
    rtl: bool,
    replace: bool,
    img_bytes: &[u8],
) -> Result<(PathBuf, bool), String> {
    let taken =
        |path: &Path| path_occupied(path).map_err(|e| format!("Export failed ({:?})", e.kind()));
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    let (parent, redirected) = resolve_output_dir(base_path, install_dir, fallback_override);

    let base = base_path.to_path_buf();
    let in_use = InUse::of(extra_inputs.iter().chain([&base]));
    let collides = |candidate: &Path| in_use.has(candidate);

    let first = parent.join(format!("{stem}-page-{:04}.{ext}", page + 1));
    if !collides(&first) {
        if let Some(managed) = install_dir {
            validate_output_path_outside_install_dir(&first, managed, rtl)?;
        }
        if replace && !redirected {
            write_atomic(&first, img_bytes)
                .map_err(|e| format!("Export failed ({:?})", e.kind()))?;
            return Ok((first, false));
        }
        if !taken(&first)? {
            match edited_copy::create_new(&first, img_bytes) {
                Ok(()) => return Ok((first, redirected)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("Export failed ({:?})", e.kind())),
            }
        }
    }

    let start_idx = if redirected { 1usize } else { 2usize };
    for n in start_idx..=10_000 {
        let candidate = parent.join(format!("{stem}-page-{:04}-{n}.{ext}", page + 1));
        if collides(&candidate) || taken(&candidate)? {
            continue;
        }
        if let Some(managed) = install_dir {
            validate_output_path_outside_install_dir(&candidate, managed, rtl)?;
        }
        match edited_copy::create_new(&candidate, img_bytes) {
            Ok(()) => return Ok((candidate, redirected)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Export failed ({:?})", e.kind())),
        }
    }
    Err("Refusing to overwrite any existing or contributing file".to_string())
}

#[derive(PartialEq)]
struct CliArgs {
    file: Option<PathBuf>,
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
        Err("unsupported --lang value (supported: en, ar)".to_string())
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
            let val = next_flag_val(&mut args, "--lang")?;
            lang = Some(validate_lang(&val)?);
        } else if let Some(val) = arg.strip_prefix("--password=") {
            password = Some(val.to_string());
        } else if arg == "--password" {
            let val = args
                .next()
                .ok_or_else(|| "--password requires a value".to_string())?;
            password = Some(val);
        } else if arg == "--render-png" {
            let out = next_flag_val(&mut args, "--render-png")?;
            render_png = Some(PathBuf::from(out));
        } else if arg == "--page" {
            let p = next_flag_val(&mut args, "--page")?;
            let parsed = p
                .parse::<usize>()
                .map_err(|_| "invalid --page value (expected positive integer)".to_string())?;
            if parsed == 0 {
                return Err("--page must be >= 1 (1-based page index)".to_string());
            }
            page = parsed;
        } else if arg == "--scale" {
            let s = next_flag_val(&mut args, "--scale")?;
            let parsed = s
                .parse::<f32>()
                .map_err(|_| "invalid --scale value (expected positive number)".to_string())?;
            if !parsed.is_finite() || parsed <= 0.0 || parsed > 8.0 {
                return Err("--scale must be finite and within (0.0, 8.0]".to_string());
            }
            scale = parsed;
        } else if arg == "--help" || arg == "-h" {
            return Err(USAGE.to_string());
        } else if arg.starts_with('-') {
            return Err(format!("unknown option\n{USAGE}"));
        } else if file.is_none() {
            file = Some(PathBuf::from(arg));
        } else {
            return Err("unexpected positional argument (expected a single input PDF)".to_string());
        }
    }

    if render_png.is_some() && file.is_none() {
        return Err(USAGE.to_string());
    }

    Ok(CliArgs {
        file,
        lang,
        password,
        render_png,
        page,
        scale,
    })
}

/// Whether `--lang` asked for Arabic. `None` without it: the shared settings decide.
fn asked_for_arabic(lang: Option<&str>) -> Option<bool> {
    lang.map(|lang| lang.to_ascii_lowercase().starts_with("ar"))
}

/// Read an input file strictly bounded by `max_bytes` before loading it into RAM.
fn read_bounded(path: &Path, max_bytes: usize) -> std::result::Result<Vec<u8>, Error> {
    let file =
        File::open(path).map_err(|e| Error::InvalidPdf(format!("IO error ({:?})", e.kind())))?;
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

/// Return true if `input` and `output` refer to the same file (protecting source PDFs), also as
/// hard links or when `output` is not there yet.
fn same_file_target(input: &Path, output: &Path) -> bool {
    drives::is_same_file(input, output)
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
    next_flag_val_ex(args, flag, false, false)
}

fn next_signed_flag_val(
    args: &mut impl Iterator<Item = String>,
    flag: &str,
) -> Result<String, String> {
    next_flag_val_ex(args, flag, true, false)
}

fn next_text_flag_val(
    args: &mut impl Iterator<Item = String>,
    flag: &str,
) -> Result<String, String> {
    next_flag_val_ex(args, flag, false, true)
}

fn next_flag_val_ex(
    args: &mut impl Iterator<Item = String>,
    flag: &str,
    allow_negative_num: bool,
    allow_free_text: bool,
) -> Result<String, String> {
    let val = args
        .next()
        .ok_or_else(|| format!("{flag} requires a value"))?;
    if is_password_flag_token(&val) {
        return Err(format!("{flag} requires a value"));
    }
    if !allow_free_text
        && val.starts_with('-')
        && !(allow_negative_num && looks_like_negative_number(&val))
    {
        return Err(format!("{flag} requires a value"));
    }
    Ok(val)
}

fn parse_paper_size(val: &str) -> Result<PageSize, String> {
    match val.trim().to_ascii_lowercase().as_str() {
        "a4" => Ok(PageSize::A4),
        "letter" => Ok(PageSize::Letter),
        "legal" => Ok(PageSize::Legal),
        _ => Err("unsupported --paper value (expected a4, letter, legal)".to_string()),
    }
}

fn check_output_not_in_install_dir(output: &Path) -> Result<(), String> {
    if let Some(install_dir) = default_managed_install_dir() {
        validate_output_path_outside_install_dir(output, &install_dir, false)?;
    }
    Ok(())
}

fn check_output_not_input(inputs: &[PathBuf], output: &Path) -> Result<(), String> {
    check_output_not_in_install_dir(output)?;
    for inp in inputs {
        if same_file_target(inp, output) {
            return Err(
                "refusing to overwrite input file in place; specify a different -o output path"
                    .to_string(),
            );
        }
    }
    Ok(())
}

fn write_pdf_safely(inputs: &[PathBuf], output: &Path, bytes: &[u8]) -> Result<(), String> {
    check_output_not_input(inputs, output)?;
    write_atomic(output, bytes).map_err(|e| format!("failed to write output ({:?})", e.kind()))
}

/// The bytes of a new file. Says so when something in it could not be read to its end.
fn noted(new: Written) -> Vec<u8> {
    noted_for(new, None)
}

fn noted_for(new: Written, input: Option<&Path>) -> Vec<u8> {
    if new.unclear {
        let label = input
            .and_then(Path::file_name)
            .map(|name| format!("{}: ", name.to_string_lossy()))
            .unwrap_or_default();
        eprintln!(
            "note: {label}part of the file could not be read, so the result may also contain content \
             from other pages or from deleted ones"
        );
    }
    new.bytes
}

fn check_doc_rewrite_allowed(doc: &Document, allow_decrypt: bool) -> Result<(), String> {
    if doc.security_report().encryption.encrypted && !allow_decrypt {
        return Err(
            "refusing to write unencrypted output from an encrypted PDF without --allow-decrypt"
                .to_string(),
        );
    }
    if doc.has_unexposed_pages() {
        return Err(format!(
            "refusing to rewrite truncated PDF ({} of {} pages exposed)",
            doc.page_count(),
            doc.total_pages()
        ));
    }
    Ok(())
}

fn parse_merge_input_spec(raw: &str) -> (PathBuf, Option<String>) {
    if Path::new(raw).exists() {
        return (PathBuf::from(raw), None);
    }
    if let Some((prefix, suffix)) = raw.rsplit_once(':') {
        let suffix_trimmed = suffix.trim();
        let has_sep = suffix_trimmed.contains('/') || suffix_trimmed.contains('\\');
        let is_drive_only = prefix.len() == 1 && prefix.as_bytes()[0].is_ascii_alphabetic();
        if !prefix.is_empty() && !suffix_trimmed.is_empty() && !has_sep && !is_drive_only {
            return (PathBuf::from(prefix), Some(suffix_trimmed.to_string()));
        }
    }
    (PathBuf::from(raw), None)
}

fn parse_print_scale(val: &str) -> Result<PrintScale, String> {
    let lower = val.trim().to_ascii_lowercase();
    match lower.as_str() {
        "fit" | "fit-to-margins" => Ok(PrintScale::Fit),
        "actual" | "actual-size" => Ok(PrintScale::Actual),
        "shrink" | "shrink-oversized" => Ok(PrintScale::ShrinkOversized),
        other => {
            if let Some(pct_str) = other.strip_suffix('%') {
                if let Ok(pct) = pct_str.trim().parse::<f32>() {
                    if pct.is_finite() && pct > 0.0 {
                        return Ok(PrintScale::CustomPercent(pct));
                    }
                }
            }
            Err("unsupported --scale value (expected fit, actual, shrink, or <pct>%)".to_string())
        }
    }
}

fn parse_label_style(val: &str) -> Result<Option<PageLabelStyle>, String> {
    let trimmed = val.trim();
    match trimmed {
        "D" => return Ok(Some(PageLabelStyle::Decimal)),
        "R" => return Ok(Some(PageLabelStyle::UpperRoman)),
        "r" => return Ok(Some(PageLabelStyle::LowerRoman)),
        "A" => return Ok(Some(PageLabelStyle::UpperAlpha)),
        "a" => return Ok(Some(PageLabelStyle::LowerAlpha)),
        _ => {}
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "decimal" => Ok(Some(PageLabelStyle::Decimal)),
        "upper-roman" => Ok(Some(PageLabelStyle::UpperRoman)),
        "lower-roman" => Ok(Some(PageLabelStyle::LowerRoman)),
        "upper-alpha" => Ok(Some(PageLabelStyle::UpperAlpha)),
        "lower-alpha" => Ok(Some(PageLabelStyle::LowerAlpha)),
        "arabic-indic" | "ar" => Ok(Some(PageLabelStyle::ArabicIndic)),
        "none" => Ok(Some(PageLabelStyle::None)),
        "clear" => Ok(None),
        _ => Err(
            "unsupported --style value (expected decimal, upper-roman, lower-roman, upper-alpha, lower-alpha, arabic-indic, none, clear)"
                .to_string(),
        ),
    }
}

fn allowed_flags_for(subcmd: &str) -> &'static [&'static str] {
    match subcmd {
        "ocr" => &["-o", "--password", "--pages", "--allow-decrypt"],
        "rotate" => &[
            "-o",
            "--password",
            "--pages",
            "--deg",
            "--incremental",
            "--compact",
            "--allow-decrypt",
        ],
        "extract" => &["-o", "--password", "--pages", "--allow-decrypt"],
        "delete" => &[
            "-o",
            "--password",
            "--pages",
            "--incremental",
            "--compact",
            "--allow-decrypt",
        ],
        "merge" => &["-o", "--password", "--paper", "--allow-decrypt"],
        "split" => &[
            "-o",
            "--password",
            "--every",
            "--by-bookmarks",
            "--ranges",
            "--max-size",
            "--allow-decrypt",
        ],
        "crop" => &[
            "-o",
            "--password",
            "--pages",
            "--margins",
            "--incremental",
            "--compact",
            "--allow-decrypt",
        ],
        "watermark" => &[
            "-o",
            "--password",
            "--pages",
            "--text",
            "--image",
            "--pdf",
            "--pdf-page",
            "--svg",
            "--font",
            "--angle",
            "--opacity",
            "--scale",
            "--tile",
            "--behind",
            "--incremental",
            "--compact",
            "--allow-decrypt",
        ],
        "header-footer" => &[
            "-o",
            "--password",
            "--pages",
            "--header-left",
            "--header-center",
            "--header-right",
            "--footer-left",
            "--footer-center",
            "--footer-right",
            "--rtl",
            "--shrink",
            "--font",
            "--incremental",
            "--compact",
            "--allow-decrypt",
        ],
        "bates" => &[
            "-o",
            "--password",
            "--pages",
            "--prefix",
            "--suffix",
            "--start",
            "--digits",
            "--font",
            "--incremental",
            "--compact",
            "--allow-decrypt",
        ],
        "strip-overlays" => &["-o", "--password", "--kind", "--allow-decrypt"],
        "replace" => &[
            "-o",
            "--password",
            "--pages",
            "--from",
            "--src-pages",
            "--incremental",
            "--compact",
            "--allow-decrypt",
        ],
        "page-labels" => &[
            "-o",
            "--password",
            "--start-page",
            "--style",
            "--prefix",
            "--start",
            "--incremental",
            "--compact",
            "--allow-decrypt",
        ],
        "export-images" => &[
            "-o",
            "--password",
            "--pages",
            "--format",
            "--dpi",
            "--transparent",
            "--grayscale",
        ],
        "export-epub" | "export-cbz" | "export-pdfa" => &["-o", "--password", "--allow-decrypt"],
        "export-comments" => &["-o", "--password", "--allow-decrypt", "--lang"],
        "export-pdf" | "import-comments" => &["-o", "--password"],
        "export-office" => &["-o", "--password", "--format", "--allow-decrypt"],
        "export-text" => &["-o", "--password", "--pages", "--format"],
        "extract-images" => &["-o", "--password", "--pages"],
        "impose" => &[
            "-o",
            "--password",
            "--pages",
            "--booklet",
            "--n-up",
            "--rtl",
            "--paper",
            "--landscape",
            "--scale",
            "--no-annotations",
            "--grayscale",
            "--margin",
            "--allow-decrypt",
        ],
        _ => &[],
    }
}

struct StreamTextErr(String);

impl From<std::io::Error> for StreamTextErr {
    fn from(e: std::io::Error) -> Self {
        Self(format!("failed to write text export ({:?})", e.kind()))
    }
}

fn require_single_input<'a>(subcmd: &str, inputs: &'a [PathBuf]) -> Result<&'a PathBuf, String> {
    match inputs {
        [only] => Ok(only),
        [] => Err(format!("{subcmd} requires an input PDF")),
        _ => Err(format!(
            "{subcmd} accepts exactly 1 input PDF, got {}",
            inputs.len()
        )),
    }
}

#[derive(Debug, PartialEq)]
enum SignatureFailure {
    Usage,
    Input,
    Verify,
    Sign,
    Save,
}

impl SignatureFailure {
    fn message(&self, ar: bool) -> &'static str {
        let language = usize::from(ar);
        match self {
            Self::Usage => USAGE,
            Self::Input => ["Cannot read the input PDF.", "تعذرت قراءة ملف PDF."][language],
            Self::Verify => [
                "Cannot check the PDF. Check the revision history and CA bundle.",
                "تعذر الفحص. تحقق من سجل النسخ وملف الشهادات الموثوقة.",
            ][language],
            Self::Sign => [
                "Cannot sign. Check the PDF, certificate and matching PKCS#8 PEM file.",
                "تعذر التوقيع. تحقق من المستند والشهادة وملف PKCS#8 PEM المطابق.",
            ][language],
            Self::Save => [
                "Cannot save. Choose a new writable filename.",
                "تعذر الحفظ. اختر اسمًا جديدًا في مجلد قابل للكتابة.",
            ][language],
        }
    }
}

// Keep signing inputs and backend errors out of the generic CLI output path.
fn certificate_command(signing: bool, rest: Vec<String>, ar: bool) -> Result<(), SignatureFailure> {
    use wathaeq_core::signature::certificate;
    use SignatureFailure::*;
    let mut args = rest.into_iter();
    let input = args.next().filter(|x| !x.starts_with('-')).ok_or(Usage)?;
    let mut values = std::collections::BTreeMap::new();
    let mut visible = false;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--lang=ar" | "--lang=en" => {}
            "--visible" if signing => visible = true,
            "--ca" if !signing => {
                if values
                    .insert(flag, next_flag_val(&mut args, "--ca").map_err(|_| Usage)?)
                    .is_some()
                {
                    return Err(Usage);
                }
            }
            "--output" | "--cert" | "--key" | "--reason" | "--location" if signing => {
                let value = next_flag_val(&mut args, &flag).map_err(|_| Usage)?;
                if values.insert(flag, value).is_some() {
                    return Err(Usage);
                }
            }
            _ => return Err(Usage),
        }
    }
    let path = |f: &str| values.get(f).map(Path::new);
    if signing
        && ["--output", "--cert", "--key"]
            .iter()
            .any(|f| path(f).is_none())
    {
        return Err(Usage);
    }
    let pdf =
        read_bounded(Path::new(&input), Limits::standalone().max_input_bytes).map_err(|_| Input)?;
    if !signing {
        let report = certificate::check(&pdf, path("--ca"), ar).map_err(|_| Verify)?;
        println!("{report}");
        return Ok(());
    }
    let result = certificate::sign(
        pdf,
        path("--cert").ok_or(Usage)?,
        path("--key").ok_or(Usage)?,
        values.get("--reason").map_or("", String::as_str),
        values.get("--location").map_or("", String::as_str),
        visible,
    )
    .map_err(|_| Sign)?;
    wathaeq_core::write_atomic_create_new(path("--output").ok_or(Usage)?, &result)
        .map_err(|_| Save)?;
    Ok(())
}

#[cfg(test)]
#[test]
fn certificate_cli_rejects_missing_or_ambiguous_options() {
    for (command, args) in [
        ("sign-cert", "x.pdf --cert leaf.pem"),
        ("verify-cert", "x.pdf --ca a --ca b"),
        ("verify-cert", "x.pdf --key file"),
        ("sign-cert", "x.pdf --visible"),
    ] {
        assert_eq!(
            certificate_command(
                command == "sign-cert",
                args.split_whitespace().map(String::from).collect(),
                false
            ),
            Err(SignatureFailure::Usage)
        );
    }
}

#[test]
fn signing_diagnostics_do_not_echo_arguments() {
    let marker = format!("unavailable-{}", std::process::id());
    let failure = certificate_command(
        true,
        vec![
            marker.clone(),
            "--cert".into(),
            marker.clone(),
            "--key".into(),
            marker.clone(),
            "--output".into(),
            marker.clone(),
        ],
        false,
    )
    .unwrap_err();
    assert_eq!(failure, SignatureFailure::Input);
    for ar in [false, true] {
        assert!(!failure.message(ar).contains(&marker));
    }
}

fn input_extension(path: &Path) -> &str {
    path.extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
}

fn read_document(path: &Path, limits: Limits) -> Result<Vec<u8>, String> {
    let data = read_bounded(path, limits.max_input_bytes).map_err(|e| e.to_string())?;
    wathaeq_core::input_pdf(data, input_extension(path), limits)
        .map_err(|_| "Could not open document. Check the format and size.".to_owned())
}

fn run_subcommand(subcmd: &str, rest: Vec<String>) -> Result<String, String> {
    if !SUBCOMMANDS.contains(&subcmd) {
        return Err(format!("unknown subcommand\n{USAGE}"));
    }
    let limits = Limits::standalone();
    let mut iter = rest.into_iter();
    let mut used_flags: Vec<&'static str> = Vec::new();
    let mut output: Option<PathBuf> = None;
    let mut password = String::new();
    let mut pages_spec: Option<String> = None;
    let mut deg: i32 = 90;
    let mut incremental = false;
    let mut compact = false;
    let mut allow_decrypt = false;
    let mut every: Option<usize> = None;
    let mut by_bookmarks = false;
    let mut ranges_spec: Option<String> = None;
    let mut max_size_bytes: Option<usize> = None;
    let mut margins_spec: Option<String> = None;
    let mut text_val = String::new();
    let mut image_wm_path: Option<PathBuf> = None;
    let mut pdf_wm_path: Option<PathBuf> = None;
    let mut pdf_wm_page: usize = 1;
    let mut svg_wm_path: Option<PathBuf> = None;
    let mut font_path: Option<PathBuf> = None;
    let mut angle: f32 = 45.0;
    let mut opacity: f32 = 0.25;
    let mut scale_raw: Option<String> = None;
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
    let mut prefix_set = false;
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
    let mut no_annotations = false;
    let mut margin_pt: f32 = 18.0;
    let mut from_path: Option<PathBuf> = None;
    let mut src_pages_spec: Option<String> = None;
    let mut start_page: usize = 1;
    let mut label_style_str = "decimal".to_string();
    let mut raw_inputs: Vec<String> = Vec::new();
    let mut arabic = false;

    while let Some(arg) = iter.next() {
        if let Some(val) = arg.strip_prefix("--password=") {
            used_flags.push("--password");
            password = val.to_string();
            continue;
        }
        if let Some(val) = arg.strip_prefix("--lang=") {
            used_flags.push("--lang");
            arabic = validate_lang(val)?.starts_with("ar");
            continue;
        }
        match arg.as_str() {
            "-o" | "--output" => {
                used_flags.push("-o");
                output = Some(PathBuf::from(next_flag_val(&mut iter, &arg)?));
            }
            "--password" => {
                used_flags.push("--password");
                password = iter
                    .next()
                    .ok_or_else(|| "--password requires a value".to_string())?;
            }
            "--lang" => {
                used_flags.push("--lang");
                let val = next_flag_val(&mut iter, "--lang")?;
                arabic = validate_lang(&val)?.starts_with("ar");
            }
            "--pages" => {
                used_flags.push("--pages");
                pages_spec = Some(next_flag_val(&mut iter, "--pages")?);
            }
            "--deg" => {
                used_flags.push("--deg");
                let v = next_signed_flag_val(&mut iter, "--deg")?;
                deg = v
                    .parse::<i32>()
                    .map_err(|_| "invalid --deg value (expected integer degrees)".to_string())?;
            }
            "--incremental" => {
                used_flags.push("--incremental");
                incremental = true;
            }
            "--compact" => {
                used_flags.push("--compact");
                compact = true;
            }
            "--allow-decrypt" => {
                used_flags.push("--allow-decrypt");
                allow_decrypt = true;
            }
            "--every" => {
                used_flags.push("--every");
                let v = next_flag_val(&mut iter, "--every")?;
                every = Some(v.parse::<usize>().map_err(|_| {
                    "invalid --every value (expected positive integer)".to_string()
                })?);
            }
            "--by-bookmarks" => {
                used_flags.push("--by-bookmarks");
                by_bookmarks = true;
            }
            "--ranges" => {
                used_flags.push("--ranges");
                ranges_spec = Some(next_flag_val(&mut iter, "--ranges")?);
            }
            "--max-size" => {
                used_flags.push("--max-size");
                let v = next_flag_val(&mut iter, "--max-size")?;
                max_size_bytes =
                    Some(v.parse::<usize>().map_err(|_| {
                        "invalid --max-size value (expected byte count)".to_string()
                    })?);
            }
            "--margins" => {
                used_flags.push("--margins");
                margins_spec = Some(next_flag_val(&mut iter, "--margins")?);
            }
            "--text" => {
                used_flags.push("--text");
                text_val = next_text_flag_val(&mut iter, "--text")?;
            }
            "--image" => {
                used_flags.push("--image");
                image_wm_path = Some(PathBuf::from(next_flag_val(&mut iter, "--image")?));
            }
            "--pdf" => {
                used_flags.push("--pdf");
                pdf_wm_path = Some(PathBuf::from(next_flag_val(&mut iter, "--pdf")?));
            }
            "--pdf-page" => {
                used_flags.push("--pdf-page");
                let v = next_flag_val(&mut iter, "--pdf-page")?;
                let parsed = v.parse::<usize>().map_err(|_| {
                    "invalid --pdf-page value (expected positive integer)".to_string()
                })?;
                if parsed == 0 {
                    return Err("--pdf-page must be >= 1".to_string());
                }
                pdf_wm_page = parsed;
            }
            "--svg" => {
                used_flags.push("--svg");
                svg_wm_path = Some(PathBuf::from(next_flag_val(&mut iter, "--svg")?));
            }
            "--font" => {
                used_flags.push("--font");
                font_path = Some(PathBuf::from(next_flag_val(&mut iter, "--font")?));
            }
            "--angle" => {
                used_flags.push("--angle");
                let v = next_signed_flag_val(&mut iter, "--angle")?;
                angle = v
                    .parse::<f32>()
                    .map_err(|_| "invalid --angle value (expected numeric degrees)".to_string())?;
            }
            "--opacity" => {
                used_flags.push("--opacity");
                let v = next_flag_val(&mut iter, "--opacity")?;
                opacity = v
                    .parse::<f32>()
                    .map_err(|_| "invalid --opacity value (expected 0.0..=1.0)".to_string())?;
            }
            "--scale" => {
                used_flags.push("--scale");
                scale_raw = Some(next_flag_val(&mut iter, "--scale")?);
            }
            "--tile" => {
                used_flags.push("--tile");
                tile = true;
            }
            "--behind" => {
                used_flags.push("--behind");
                behind = true;
            }
            "--header-left" => {
                used_flags.push("--header-left");
                header_left = next_text_flag_val(&mut iter, "--header-left")?;
            }
            "--header-center" => {
                used_flags.push("--header-center");
                header_center = next_text_flag_val(&mut iter, "--header-center")?;
            }
            "--header-right" => {
                used_flags.push("--header-right");
                header_right = next_text_flag_val(&mut iter, "--header-right")?;
            }
            "--footer-left" => {
                used_flags.push("--footer-left");
                footer_left = next_text_flag_val(&mut iter, "--footer-left")?;
            }
            "--footer-center" => {
                used_flags.push("--footer-center");
                footer_center = next_text_flag_val(&mut iter, "--footer-center")?;
            }
            "--footer-right" => {
                used_flags.push("--footer-right");
                footer_right = next_text_flag_val(&mut iter, "--footer-right")?;
            }
            "--rtl" => {
                used_flags.push("--rtl");
                rtl = true;
            }
            "--shrink" => {
                used_flags.push("--shrink");
                shrink = true;
            }
            "--prefix" => {
                used_flags.push("--prefix");
                prefix = next_text_flag_val(&mut iter, "--prefix")?;
                prefix_set = true;
            }
            "--suffix" => {
                used_flags.push("--suffix");
                suffix = next_text_flag_val(&mut iter, "--suffix")?;
            }
            "--start" => {
                used_flags.push("--start");
                let v = next_flag_val(&mut iter, "--start")?;
                start_num = v.parse::<u64>().map_err(|_| {
                    "invalid --start value (expected non-negative integer)".to_string()
                })?;
            }
            "--digits" => {
                used_flags.push("--digits");
                let v = next_flag_val(&mut iter, "--digits")?;
                digits = v.parse::<usize>().map_err(|_| {
                    "invalid --digits value (expected positive integer)".to_string()
                })?;
            }
            "--kind" => {
                used_flags.push("--kind");
                kind_str = Some(next_flag_val(&mut iter, "--kind")?);
            }
            "--format" => {
                used_flags.push("--format");
                format_str = next_flag_val(&mut iter, "--format")?;
            }
            "--dpi" => {
                used_flags.push("--dpi");
                let v = next_flag_val(&mut iter, "--dpi")?;
                dpi = v
                    .parse::<u16>()
                    .map_err(|_| "invalid --dpi value (expected 72..=600)".to_string())?;
            }
            "--transparent" => {
                used_flags.push("--transparent");
                transparent = true;
            }
            "--grayscale" => {
                used_flags.push("--grayscale");
                grayscale = true;
            }
            "--booklet" => {
                used_flags.push("--booklet");
                booklet = true;
            }
            "--n-up" => {
                used_flags.push("--n-up");
                let v = next_flag_val(&mut iter, "--n-up")?;
                n_up = v
                    .parse::<usize>()
                    .map_err(|_| "invalid --n-up value (expected 1, 2, 4, 6, 9)".to_string())?;
            }
            "--paper" => {
                used_flags.push("--paper");
                paper = parse_paper_size(&next_flag_val(&mut iter, "--paper")?)?;
            }
            "--landscape" => {
                used_flags.push("--landscape");
                landscape = true;
            }
            "--no-annotations" => {
                used_flags.push("--no-annotations");
                no_annotations = true;
            }
            "--margin" => {
                used_flags.push("--margin");
                let v = next_flag_val(&mut iter, "--margin")?;
                margin_pt = v.parse::<f32>().map_err(|_| {
                    "invalid --margin value (expected non-negative points)".to_string()
                })?;
                if !margin_pt.is_finite() || margin_pt < 0.0 {
                    return Err("--margin must be finite and >= 0".to_string());
                }
            }
            "--from" => {
                used_flags.push("--from");
                from_path = Some(PathBuf::from(next_flag_val(&mut iter, "--from")?));
            }
            "--src-pages" => {
                used_flags.push("--src-pages");
                src_pages_spec = Some(next_flag_val(&mut iter, "--src-pages")?);
            }
            "--start-page" => {
                used_flags.push("--start-page");
                let v = next_flag_val(&mut iter, "--start-page")?;
                let parsed = v.parse::<usize>().map_err(|_| {
                    "invalid --start-page value (expected positive integer)".to_string()
                })?;
                if parsed == 0 {
                    return Err("--start-page must be >= 1".to_string());
                }
                start_page = parsed;
            }
            "--style" => {
                used_flags.push("--style");
                label_style_str = next_flag_val(&mut iter, "--style")?;
            }
            "-h" | "--help" => return Err(USAGE.to_string()),
            other if other.starts_with('-') => {
                return Err(format!("unknown option for {subcmd}"));
            }
            path => raw_inputs.push(path.to_string()),
        }
    }

    let allowed = allowed_flags_for(subcmd);
    for flag in &used_flags {
        if !allowed.contains(flag) {
            return Err(format!("option '{flag}' is not valid for '{subcmd}'"));
        }
    }
    if incremental && compact {
        return Err("cannot specify both --incremental and --compact".to_string());
    }

    let out_path = output.ok_or_else(|| format!("{subcmd} requires -o <output>"))?;
    // Default to Incremental save mode (preserving original bytes verbatim for signed PDFs);
    // `--compact` explicitly opts into full rewrite + GC + compressed object streams.
    let save_options = SaveOptions {
        mode: if compact {
            SaveMode::Compact
        } else {
            SaveMode::Incremental
        },
        allow_decrypt,
    };
    let inputs: Vec<PathBuf> = raw_inputs.iter().map(PathBuf::from).collect();
    let font_bytes = match &font_path {
        Some(p) => Some(read_bounded(p, limits.max_input_bytes).map_err(|e| e.to_string())?),
        None => None,
    };

    match subcmd {
        "ocr" => {
            let inp = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let session = EditSession::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => {
                    parse_page_selection(s, session.page_count()).map_err(|e| e.to_string())?
                }
                None => (0..session.page_count()).collect(),
            };
            check_doc_rewrite_allowed(session.base_document(), allow_decrypt)?;
            let (copy, count) = wathaeq_render::ocr::searchable(
                &session,
                &pages,
                allow_decrypt,
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .map_err(|e| e.to_string())?
            .ok_or("No text recognized in scans or pictures")?;
            write_pdf_safely(&inputs, &out_path, &noted(copy))?;
            Ok(format!("Recognized text on {count} page(s)"))
        }
        "rotate" => {
            let inp = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session = EditSession::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => {
                    parse_page_selection(s, session.page_count()).map_err(|e| e.to_string())?
                }
                None => (0..session.page_count()).collect(),
            };
            session
                .rotate_pages(&pages, deg)
                .map_err(|e| e.to_string())?;
            let out_bytes = noted(
                session
                    .save_checked(save_options)
                    .map_err(|e| e.to_string())?,
            );
            write_pdf_safely(&inputs, &out_path, &out_bytes)?;
            Ok(format!("Rotated {} page(s) by {deg}°", pages.len()))
        }
        "extract" => {
            let inp = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let spec = pages_spec
                .as_deref()
                .ok_or("extract requires --pages <range>")?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let doc = Document::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            check_doc_rewrite_allowed(&doc, allow_decrypt)?;
            let pages =
                parse_page_list_ordered(spec, doc.page_count()).map_err(|e| e.to_string())?;
            let out_bytes = noted(extract_pages_checked(&doc, &pages).map_err(|e| e.to_string())?);
            write_pdf_safely(&inputs, &out_path, &out_bytes)?;
            Ok(format!("Extracted {} page(s)", pages.len()))
        }
        "delete" => {
            let inp = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let spec = pages_spec
                .as_deref()
                .ok_or("delete requires --pages <range>")?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session = EditSession::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            let pages =
                parse_page_selection(spec, session.page_count()).map_err(|e| e.to_string())?;
            session.delete_pages(&pages).map_err(|e| e.to_string())?;
            let out_bytes = noted(
                session
                    .save_checked(save_options)
                    .map_err(|e| e.to_string())?,
            );
            write_pdf_safely(&inputs, &out_path, &out_bytes)?;
            Ok(format!("Deleted {} page(s)", pages.len()))
        }
        "merge" => {
            if raw_inputs.is_empty() {
                return Err("merge requires at least one input PDF or image".to_string());
            }
            let parsed_specs: Vec<(PathBuf, Option<String>)> = raw_inputs
                .iter()
                .map(|s| parse_merge_input_spec(s))
                .collect();
            let all_paths: Vec<PathBuf> = parsed_specs.iter().map(|(p, _)| p.clone()).collect();
            check_output_not_input(&all_paths, &out_path)?;

            enum Loaded {
                Pdf(Box<Document>, Option<Vec<usize>>, String),
                Img(Vec<u8>, String),
            }
            let mut loaded = Vec::with_capacity(parsed_specs.len());
            for (p, range_opt) in &parsed_specs {
                let raw = read_bounded(p, limits.max_input_bytes).map_err(|e| e.to_string())?;
                let title = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Document")
                    .to_string();
                if ImageFormat::detect(&raw).is_some() {
                    if range_opt.is_some() {
                        return Err("cannot specify a page range on an image input".to_string());
                    }
                    loaded.push(Loaded::Img(raw, title));
                } else {
                    let doc = Document::open_with_password(raw, &password, limits)
                        .map_err(|e| e.to_string())?;
                    check_doc_rewrite_allowed(&doc, allow_decrypt)?;
                    let pages = match range_opt {
                        Some(spec) => Some(
                            parse_page_list_ordered(spec, doc.page_count())
                                .map_err(|e| e.to_string())?,
                        ),
                        None => None,
                    };
                    loaded.push(Loaded::Pdf(Box::new(doc), pages, title));
                }
            }
            let merge_inputs: Vec<MergeInput<'_>> = loaded
                .iter()
                .map(|item| match item {
                    Loaded::Pdf(doc, pages, title) => MergeInput::Pdf {
                        doc: doc.as_ref(),
                        pages: pages.as_deref(),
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
            let merged =
                noted(merge_sources_checked(&merge_inputs, limits).map_err(|e| e.to_string())?);
            write_pdf_safely(&all_paths, &out_path, &merged)?;
            Ok(format!("Merged {} input(s)", parsed_specs.len()))
        }
        "split" => {
            let inp = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let mode_count = usize::from(every.is_some())
                + usize::from(by_bookmarks)
                + usize::from(ranges_spec.is_some())
                + usize::from(max_size_bytes.is_some());
            if mode_count > 1 {
                return Err(
                    "split accepts only one of --every, --by-bookmarks, --ranges, or --max-size"
                        .to_string(),
                );
            }
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let doc = Document::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            check_doc_rewrite_allowed(&doc, allow_decrypt)?;
            let all: Vec<usize> = (0..doc.page_count()).collect();
            if let Ok(whole) = extract_pages_checked(&doc, &all) {
                noted(whole);
            }
            let parts: Vec<(String, Vec<u8>)> = if by_bookmarks {
                split_by_bookmarks(&doc).map_err(|e| e.to_string())?
            } else if let Some(rs) = &ranges_spec {
                let specs: Vec<&str> = rs
                    .split(';')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                split_by_ranges(&doc, &specs)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .enumerate()
                    .map(|(i, b)| (format!("part-{}", i + 1), b))
                    .collect()
            } else if let Some(max_b) = max_size_bytes {
                split_by_size(&doc, max_b)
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
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("failed to create output dir ({:?})", e.kind()))?;
            let count = parts.len();
            for (idx, (label, part_bytes)) in parts.into_iter().enumerate() {
                let safe: String = label
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .take(48)
                    .collect();
                let fname = format!(
                    "{:03}-{}.pdf",
                    idx + 1,
                    if safe.is_empty() { "part" } else { &safe }
                );
                let target = out_path.join(fname);
                check_output_not_input(&inputs, &target)?;
                write_atomic(&target, &part_bytes)
                    .map_err(|e| format!("failed to write split part ({:?})", e.kind()))?;
            }
            Ok(format!("Split into {count} PDF file(s)"))
        }
        "crop" => {
            let inp = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let ms = margins_spec
                .as_deref()
                .ok_or("crop requires --margins l,t,r,b")?;
            let nums: Vec<f64> = ms
                .split(',')
                .map(|s| {
                    s.trim().parse::<f64>().map_err(|_| {
                        "invalid --margins value (expected 1 or 4 non-negative numbers)".to_string()
                    })
                })
                .collect::<Result<_, _>>()?;
            if nums.len() != 4 {
                return Err(
                    "--margins requires 4 comma-separated numbers: left,top,right,bottom"
                        .to_string(),
                );
            }
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session = EditSession::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => {
                    parse_page_selection(s, session.page_count()).map_err(|e| e.to_string())?
                }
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
            let out_bytes = noted(
                session
                    .save_checked(save_options)
                    .map_err(|e| e.to_string())?,
            );
            write_pdf_safely(&inputs, &out_path, &out_bytes)?;
            Ok(format!("Cropped {} page(s)", pages.len()))
        }
        "watermark" => {
            let inp = require_single_input(subcmd, &inputs)?;
            let mut protected_inputs = inputs.clone();
            if let Some(p) = &image_wm_path {
                protected_inputs.push(p.clone());
            }
            if let Some(p) = &pdf_wm_path {
                protected_inputs.push(p.clone());
            }
            if let Some(p) = &svg_wm_path {
                protected_inputs.push(p.clone());
            }
            if let Some(p) = &font_path {
                protected_inputs.push(p.clone());
            }
            check_output_not_input(&protected_inputs, &out_path)?;

            let source_count = usize::from(!text_val.trim().is_empty())
                + usize::from(image_wm_path.is_some())
                + usize::from(pdf_wm_path.is_some())
                + usize::from(svg_wm_path.is_some());
            if source_count != 1 {
                return Err(
                    "watermark requires exactly one of --text, --image, --pdf, or --svg"
                        .to_string(),
                );
            }
            let wm_scale = match &scale_raw {
                Some(v) => {
                    let s = v.parse::<f32>().map_err(|_| {
                        "invalid --scale value (expected positive number)".to_string()
                    })?;
                    if !s.is_finite() || s <= 0.0 {
                        return Err("--scale must be finite and > 0".to_string());
                    }
                    s
                }
                None => 1.0,
            };
            let content = if let Some(p) = &image_wm_path {
                let raw = read_bounded(p, limits.max_input_bytes).map_err(|e| e.to_string())?;
                WatermarkContent::Image { bytes: raw }
            } else if let Some(p) = &pdf_wm_path {
                let raw = read_bounded(p, limits.max_input_bytes).map_err(|e| e.to_string())?;
                WatermarkContent::PdfPage {
                    bytes: raw,
                    page_index: pdf_wm_page - 1,
                }
            } else if let Some(p) = &svg_wm_path {
                let raw = read_bounded(p, limits.max_input_bytes).map_err(|e| e.to_string())?;
                WatermarkContent::Svg { bytes: raw }
            } else {
                WatermarkContent::Text {
                    text: text_val,
                    font_size: 0.0, // Span the page.
                    color: [0.45, 0.45, 0.45],
                }
            };

            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session = EditSession::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => {
                    Some(parse_page_selection(s, session.page_count()).map_err(|e| e.to_string())?)
                }
                None => None,
            };
            session
                .add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                    content,
                    angle_deg: angle,
                    opacity,
                    offset_x: 0.,
                    offset_y: 0.,
                    scale: wm_scale,
                    tile,
                    placement: if behind {
                        OverlayPlacement::Behind
                    } else {
                        OverlayPlacement::Above
                    },
                    pages,
                    show_on_screen: true,
                    show_on_print: true,
                    font_bytes,
                }))
                .map_err(|e| e.to_string())?;
            let out_bytes = noted(
                session
                    .save_checked(save_options)
                    .map_err(|e| e.to_string())?,
            );
            write_pdf_safely(&protected_inputs, &out_path, &out_bytes)?;
            Ok("Applied non-destructive watermark".to_string())
        }
        "header-footer" => {
            let inp = require_single_input(subcmd, &inputs)?;
            let mut protected_inputs = inputs.clone();
            if let Some(p) = &font_path {
                protected_inputs.push(p.clone());
            }
            check_output_not_input(&protected_inputs, &out_path)?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session = EditSession::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => {
                    Some(parse_page_selection(s, session.page_count()).map_err(|e| e.to_string())?)
                }
                None => None,
            };
            let filename = inp
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("Document.pdf")
                .to_string();
            session
                .add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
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
                    font_bytes,
                    ..Default::default()
                }))
                .map_err(|e| e.to_string())?;
            let out_bytes = noted(
                session
                    .save_checked(save_options)
                    .map_err(|e| e.to_string())?,
            );
            write_pdf_safely(&protected_inputs, &out_path, &out_bytes)?;
            Ok("Applied non-destructive header/footer".to_string())
        }
        "bates" => {
            let inp = require_single_input(subcmd, &inputs)?;
            let mut protected_inputs = inputs.clone();
            if let Some(p) = &font_path {
                protected_inputs.push(p.clone());
            }
            check_output_not_input(&protected_inputs, &out_path)?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session = EditSession::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => {
                    Some(parse_page_selection(s, session.page_count()).map_err(|e| e.to_string())?)
                }
                None => None,
            };
            session
                .add_overlay(OverlayLayer::Bates(BatesConfig {
                    prefix,
                    suffix,
                    start_number: start_num,
                    digits,
                    pages,
                    font_bytes,
                    ..Default::default()
                }))
                .map_err(|e| e.to_string())?;
            let out_bytes = noted_for(
                session
                    .save_checked(save_options)
                    .map_err(|e| e.to_string())?,
                Some(inp),
            );
            write_pdf_safely(&protected_inputs, &out_path, &out_bytes)?;
            Ok("Applied Bates numbering".to_string())
        }
        "strip-overlays" => {
            let inp = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let kind = match kind_str.as_deref() {
                None => None,
                Some("watermark") => Some(OverlayKind::Watermark),
                Some("bates") => Some(OverlayKind::Bates),
                Some("header-footer") => Some(OverlayKind::HeaderFooter),
                Some(_) => {
                    return Err(
                        "unsupported --kind value (expected watermark, bates, header-footer)"
                            .to_string(),
                    );
                }
            };
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let doc = Document::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            check_doc_rewrite_allowed(&doc, allow_decrypt)?;
            let out_bytes = noted(
                strip_wathaeq_overlays_checked(&doc, kind, allow_decrypt)
                    .map_err(|e| e.to_string())?,
            );
            write_pdf_safely(&inputs, &out_path, &out_bytes)?;
            Ok("Stripped Wathaeq overlays".to_string())
        }
        "replace" => {
            let inp = require_single_input(subcmd, &inputs)?;
            let src_pdf = from_path
                .as_ref()
                .ok_or("replace requires --from <replacement.pdf>")?;
            let protected = vec![inp.clone(), src_pdf.clone()];
            check_output_not_input(&protected, &out_path)?;
            let target_spec = pages_spec
                .as_deref()
                .ok_or("replace requires --pages <range>")?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session = EditSession::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            let target_pages = parse_page_list_ordered(target_spec, session.page_count())
                .map_err(|e| e.to_string())?;
            let rep_bytes =
                read_bounded(src_pdf, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let rep_doc = Arc::new(
                Document::open_with_password(rep_bytes, &password, limits)
                    .map_err(|e| e.to_string())?,
            );
            check_doc_rewrite_allowed(&rep_doc, allow_decrypt)?;
            let rep_pages = match &src_pages_spec {
                Some(spec) => parse_page_list_ordered(spec, rep_doc.page_count())
                    .map_err(|e| e.to_string())?,
                None => (0..target_pages.len()).collect(),
            };
            session
                .replace_pages(&target_pages, rep_doc, &rep_pages)
                .map_err(|e| e.to_string())?;
            let out_bytes = noted(
                session
                    .save_checked(save_options)
                    .map_err(|e| e.to_string())?,
            );
            write_pdf_safely(&protected, &out_path, &out_bytes)?;
            Ok(format!("Replaced {} page(s)", target_pages.len()))
        }
        "page-labels" => {
            let inp = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let style_opt = parse_label_style(&label_style_str)?;
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let mut session = EditSession::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            match style_opt {
                None => {
                    session
                        .set_page_labels(Vec::new())
                        .map_err(|e| e.to_string())?;
                }
                Some(style) => {
                    let lbl_prefix = if prefix_set { prefix } else { String::new() };
                    let start_u32 = u32::try_from(start_num.max(1)).unwrap_or(u32::MAX);
                    session
                        .upsert_page_label_range(PageLabelRange::new(
                            start_page - 1,
                            style,
                            lbl_prefix,
                            start_u32,
                        ))
                        .map_err(|e| e.to_string())?;
                }
            }
            let out_bytes = noted(
                session
                    .save_checked(save_options)
                    .map_err(|e| e.to_string())?,
            );
            write_pdf_safely(&inputs, &out_path, &out_bytes)?;
            Ok("Updated PDF page labels".to_string())
        }
        "export-images" => {
            let inp = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let format = match format_str.to_ascii_lowercase().as_str() {
                "" | "png" => ImageFormat::Png,
                "jpg" | "jpeg" => ImageFormat::Jpeg,
                "webp" => ImageFormat::WebP,
                _ => {
                    return Err("unsupported --format value (expected png, jpeg, webp)".to_string());
                }
            };
            let bytes = read_document(inp, limits)?;
            let doc = Document::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => {
                    Some(parse_page_selection(s, doc.page_count()).map_err(|e| e.to_string())?)
                }
                None => None,
            };
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("failed to create output dir ({:?})", e.kind()))?;
            let cancel = AtomicBool::new(false);
            let summary = export_pages_to_images_with(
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
                |img| {
                    let name = format!("page-{:04}.{}", img.page + 1, img.format.extension());
                    let target = out_path.join(name);
                    if check_output_not_input(&inputs, &target).is_err() {
                        return Err(Error::InvalidPdf(
                            "refusing to overwrite input file during image export".to_string(),
                        ));
                    }
                    write_atomic(&target, &img.bytes).map_err(|e| {
                        Error::InvalidPdf(format!("failed to write image ({:?})", e.kind()))
                    })
                },
            )
            .map_err(|e| e.to_string())?;
            let mut msg = format!("Exported {} image(s)", summary.exported_pages);
            if !summary.partial_pages.is_empty() || !summary.clamped_pages.is_empty() {
                let warn = format!(
                    " (warning: {} partial, {} resolution-clamped)",
                    summary.partial_pages.len(),
                    summary.clamped_pages.len()
                );
                eprintln!("Warning: image export degraded{warn}");
                msg.push_str(&warn);
            }
            Ok(msg)
        }
        "export-pdf" | "export-epub" | "export-cbz" | "export-pdfa" | "import-comments"
        | "export-comments" => {
            use wathaeq_core::{archive::Validator, marks::exchange};
            check_output_not_input(&inputs, &out_path)?;
            let input = if subcmd == "import-comments" {
                if inputs.len() != 2 {
                    return Err("expected one document and one comment file".into());
                }
                &inputs[0]
            } else {
                require_single_input(subcmd, &inputs)?
            };
            let bytes = read_document(input, limits)?;
            if subcmd == "export-pdf" {
                // Imported publications already are complete PDFs. Preserve existing
                // signatures and encryption when the source itself is a PDF.
                Document::open_with_password(bytes.clone(), &password, limits)
                    .map_err(|e| e.to_string())?;
                write_pdf_safely(&inputs, &out_path, &bytes)?;
                tracing::info!(
                    format = "pdf",
                    operation = "export",
                    success = true,
                    "saved document copy"
                );
                return Ok("Saved PDF copy".into());
            }
            let mut edit = EditSession::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            let stop = AtomicBool::new(false);
            let mut warning = None;
            let mut done = String::from("Saved a new copy");
            // Only the comment export takes a language. The others stay in English.
            let say = |en: &str, ar: &str| String::from(if arabic { ar } else { en });
            check_doc_rewrite_allowed(edit.base_document(), allow_decrypt)?;
            if subcmd != "import-comments" && !edit.may_copy() {
                return Err(say(
                    "This file restricts copying.",
                    "هذا الملف لا يسمح بالنسخ.",
                ));
            }
            let output = match subcmd {
                "export-epub" => wathaeq_core::epub::export_epub(edit.base_document()),
                "export-cbz" => wathaeq_render::formats::comic(edit.base_document(), &stop),
                "export-pdfa" => wathaeq_render::formats::archive(&edit, allow_decrypt, &stop)
                    .map(|archive| {
                        done = match archive.by {
                            Validator::BuiltIn => {
                                "Saved a new copy. It passes the built-in check for PDF/A-2b, which \
                                 does not cover every rule"
                            }
                            Validator::VeraPdf => "Saved a new copy. veraPDF: it passes PDF/A-2b",
                        }
                        .into();
                        archive.bytes
                    })
                    .map_err(|_| {
                        let why = if wathaeq_core::archive::verapdf_broken() {
                            "PDF/A-2b verification failed: veraPDF is set up but could not start. \
                             Check Java and WATHAEQ_VERAPDF_JAR"
                        } else {
                            "PDF/A-2b verification failed"
                        };
                        Error::InvalidPdf(why.into())
                    }),
                "export-comments" => {
                    let (rows, capped) = edit.marks();
                    if capped {
                        return Err(say(
                            "Too many comments to export.",
                            "التعليقات أكثر من أن تُصدَّر.",
                        ));
                    }
                    if rows.is_empty() {
                        return Err(say("No comments to export.", "لا توجد تعليقات للتصدير."));
                    }
                    let export = match input_extension(&out_path).to_ascii_lowercase().as_str() {
                        "json" => exchange::export_web_session(&edit, &rows),
                        "xfdf" => exchange::export_session(&edit, &rows, false),
                        "fdf" => exchange::export_session(&edit, &rows, true),
                        _ => {
                            return Err(say(
                                "expected .annot.json, .xfdf or .fdf",
                                "اختر امتدادًا من annot.json أو xfdf أو fdf.",
                            ))
                        }
                    }
                    .map_err(|e| e.to_string())?;
                    let (exported, skipped) = (export.exported, export.skipped);
                    done = wathaeq_slint::export_notice(exported, skipped, arabic);
                    if exported == 0 {
                        return Err(done);
                    }
                    if skipped > 0 {
                        warning = Some(say(
                            &format!("Warning: {skipped} comments were left out of the export"),
                            &format!("تحذير: لم يُحفظ {skipped} تعليقًا في التصدير"),
                        ));
                    }
                    Ok(export.bytes)
                }
                _ => {
                    if edit.comment_notice().is_refusal() {
                        return Err("This document cannot accept comments.".into());
                    }
                    let data =
                        read_bounded(&inputs[1], exchange::MAX_BYTES).map_err(|e| e.to_string())?;
                    exchange::import(&mut edit, &data).map_err(|e| e.to_string())?;
                    edit.save_checked(save_options).map(noted)
                }
            }
            .map_err(|e| e.to_string())?;
            write_pdf_safely(&inputs, &out_path, &output)?;
            if let Some(warning) = warning {
                eprintln!("{warning}");
            }
            Ok(done)
        }
        "export-office" => {
            use wathaeq_core::export::{export_office, OfficeFormat};
            let input = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let extension = out_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default();
            let format = OfficeFormat::parse(if format_str.is_empty() {
                extension
            } else {
                &format_str
            })
            .ok_or_else(|| "expected docx, xlsx or pptx".to_string())?;
            let bytes = read_document(input, limits)?;
            let doc = Document::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            check_doc_rewrite_allowed(&doc, allow_decrypt)?;
            let output = export_office(&doc, format).map_err(|e| e.to_string())?;
            write_pdf_safely(&inputs, &out_path, &output)?;
            Ok(format!(
                "Exported {} pages to {}",
                doc.page_count(),
                format.extension()
            ))
        }
        "export-text" => {
            let inp = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let fmt = match format_str.to_ascii_lowercase().as_str() {
                "" | "txt" | "text" => TextExportFormat::PlainText,
                "md" | "markdown" => TextExportFormat::Markdown,
                "html" | "htm" => TextExportFormat::Html,
                _ => {
                    return Err("unsupported --format value (expected txt, md, html)".to_string());
                }
            };
            let bytes = read_document(inp, limits)?;
            let doc = Document::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => {
                    Some(parse_page_selection(s, doc.page_count()).map_err(|e| e.to_string())?)
                }
                None => None,
            };
            write_atomic_stream(&out_path, |writer| {
                export_text_to_writer(&doc, pages.as_deref(), fmt, writer)
                    .map_err(|e| StreamTextErr(e.to_string()))
            })
            .map_err(|e| e.0)?;
            let written = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
            Ok(format!("Exported {written} bytes of text"))
        }
        "extract-images" => {
            let inp = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let bytes = read_document(inp, limits)?;
            let doc = Document::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            let pages = match &pages_spec {
                Some(s) => {
                    Some(parse_page_selection(s, doc.page_count()).map_err(|e| e.to_string())?)
                }
                None => None,
            };
            let imgs =
                extract_embedded_images(&doc, pages.as_deref()).map_err(|e| e.to_string())?;
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("failed to create output dir ({:?})", e.kind()))?;
            for (idx, img) in imgs.iter().enumerate() {
                let name = format!(
                    "img-{:04}-p{}.{}",
                    idx + 1,
                    img.page + 1,
                    img.format.extension()
                );
                let target = out_path.join(name);
                check_output_not_input(&inputs, &target)?;
                write_atomic(&target, &img.bytes)
                    .map_err(|e| format!("failed to write extracted image ({:?})", e.kind()))?;
            }
            Ok(format!("Extracted {} embedded image(s)", imgs.len()))
        }
        "impose" => {
            let inp = require_single_input(subcmd, &inputs)?;
            check_output_not_input(&inputs, &out_path)?;
            let nup_layout = match n_up {
                1 => NUpLayout::One,
                2 => NUpLayout::Two,
                4 => NUpLayout::Four,
                6 => NUpLayout::Six,
                9 => NUpLayout::Nine,
                _ => {
                    return Err("unsupported --n-up value (expected 1, 2, 4, 6, 9)".to_string());
                }
            };
            let print_scale = match &scale_raw {
                Some(v) => parse_print_scale(v)?,
                None => PrintScale::Fit,
            };
            let bytes = read_bounded(inp, limits.max_input_bytes).map_err(|e| e.to_string())?;
            let doc = Document::open_with_password(bytes, &password, limits)
                .map_err(|e| e.to_string())?;
            check_doc_rewrite_allowed(&doc, allow_decrypt)?;
            let pages = match &pages_spec {
                Some(s) => {
                    Some(parse_page_list_ordered(s, doc.page_count()).map_err(|e| e.to_string())?)
                }
                None => None,
            };
            let new = impose_for_print_checked(
                &doc,
                pages.as_deref(),
                PrintOptions {
                    sheet_size: paper,
                    landscape,
                    scale: print_scale,
                    n_up: nup_layout,
                    booklet,
                    rtl_binding: rtl,
                    include_annotations: !no_annotations,
                    grayscale,
                    margin_pt,
                },
            )
            .map_err(|e| e.to_string())?;
            let out_bytes = noted(new);
            write_pdf_safely(&inputs, &out_path, &out_bytes)?;
            Ok(if booklet {
                "Generated saddle-stitch booklet PDF".to_string()
            } else {
                format!("Generated {n_up}-up print PDF")
            })
        }
        _ => Err(format!("unknown subcommand\n{USAGE}")),
    }
}

/// Write the edited copy of `original`, and say where in the language of the app at that moment.
fn save_sink(
    base: Arc<Mutex<PathBuf>>,
    original: PathBuf,
) -> impl Fn(Vec<u8>, bool, &[PathBuf]) -> Result<String, String> {
    let copy = EditedCopy::beside(base, original);
    move |pdf_bytes: Vec<u8>, compact: bool, extra_inputs: &[PathBuf]| {
        let rtl = wathaeq_slint::in_arabic();
        let install_dir = default_managed_install_dir();
        let install_dir = install_dir.as_deref();
        let (out, redirected) = match save_target() {
            Some(target) => {
                copy.save_as(&target, extra_inputs, install_dir, rtl, &pdf_bytes)?;
                (target.path, false)
            }
            None => copy.save(extra_inputs, install_dir, None, rtl, &pdf_bytes)?,
        };
        saved_as(&out);
        let mode_tag = if compact { "compact" } else { "incremental" };
        let chosen_display = out.display();
        tracing::info!(
            bytes = pdf_bytes.len(),
            mode = mode_tag,
            redirected,
            "saved edited PDF atomically"
        );
        Ok(if redirected {
            if rtl {
                format!("حُفظ الملف ({mode_tag}): {chosen_display}")
            } else {
                format!("Saved ({mode_tag}): {chosen_display}")
            }
        } else {
            let name = out.file_name().unwrap_or_default().to_string_lossy();
            if rtl {
                format!("حُفظ الملف ({mode_tag}): {name}")
            } else {
                format!("Saved ({mode_tag}): {name}")
            }
        })
    }
}

/// Write one exported page image beside the document.
fn export_sink(
    base: Arc<Mutex<PathBuf>>,
) -> impl Fn(wathaeq_render::ExportedPageImage, &ExportTarget) -> Result<String, String> + Send + Sync
{
    move |img: wathaeq_render::ExportedPageImage,
          target: &ExportTarget|
          -> std::result::Result<String, String> {
        let base_path = edited_copy::lock(&base).clone();
        let install_dir = default_managed_install_dir();
        let (out, redirected) = publish_safe_export_page_in_dir(
            &base_path,
            img.page,
            img.format.extension(),
            &target.inputs,
            install_dir.as_deref(),
            None,
            target.rtl,
            target.replace,
            &img.bytes,
        )?;
        let chosen_display = out.display().to_string();
        tracing::info!(
            page = img.page,
            redirected,
            "exported page image atomically"
        );
        Ok(chosen_display)
    }
}

fn run() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = raw_args.first() {
        if first == "batch" {
            return match batch::run(&raw_args[1..]) {
                Ok(()) => ExitCode::SUCCESS,
                Err(reason) => {
                    eprintln!("{reason}");
                    ExitCode::FAILURE
                }
            };
        }
        if matches!(first.as_str(), "sign-cert" | "verify-cert") {
            let signing = first == "sign-cert";
            let ar = raw_args
                .iter()
                .rev()
                .find(|arg| matches!(arg.as_str(), "--lang=ar" | "--lang=en"))
                .is_some_and(|arg| arg == "--lang=ar");
            return match certificate_command(signing, raw_args.into_iter().skip(1).collect(), ar) {
                Ok(()) => {
                    tracing::info!("PDF signature operation completed");
                    if signing {
                        if ar {
                            println!("حُفظت نسخة موقعة");
                        } else {
                            println!("Signed copy saved");
                        }
                    }
                    ExitCode::SUCCESS
                }
                Err(failure) => {
                    tracing::warn!("PDF signature operation failed");
                    eprintln!("{}", failure.message(ar));
                    ExitCode::from(1)
                }
            };
        }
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

    // Rendering a page to a file opens no window: its errors go to standard
    // error alone. The errors of a start of the window may need a message
    // box, when there is no terminal to read them in.
    let terminal = raw_args.iter().any(|arg| arg.starts_with("--render-png"));
    let report = |message: &str| {
        if terminal {
            eprintln!("{message}");
        } else {
            maktab_kit::console::fail(APP, message);
        }
    };

    // Only a start without arguments brings back what an update closed.
    let (reopen, failed) =
        maktab_kit::update::reopen::plain_start(&raw_args, default_update_config);

    let cli = match parse_args_from(raw_args) {
        Ok(c) => c,
        Err(msg) => {
            report(&msg);
            return ExitCode::from(2);
        }
    };

    let limits = Limits::standalone();
    let arabic = asked_for_arabic(cli.lang.as_deref());
    // A receiver acknowledges delivery, not readability. Keep CLI read
    // failures on this process's stderr even when another window is open.
    let input = match cli
        .file
        .map(|path| read_bounded(&path, limits.max_input_bytes).map(|bytes| (path, bytes)))
        .transpose()
    {
        Ok(input) => input,
        Err(err) => {
            tracing::error!(error_kind = %err, "failed to read input PDF");
            report(&format!("Failed to read input PDF: {err}"));
            return ExitCode::from(1);
        }
    };

    // Exports have no window. A password belongs only to this process.
    let owner = if cli.render_png.is_none() {
        let send = input
            .as_ref()
            .filter(|_| cli.password.is_none())
            .map(|(path, _)| path.as_path());
        match handoff::launch(send) {
            Ok(handoff::Launch::Sent) => return ExitCode::SUCCESS,
            Ok(handoff::Launch::Local(owner)) => owner,
            Err(_) => {
                tracing::warn!("document handoff unavailable");
                None
            }
        }
    } else {
        None
    };

    let tabbed = move || {
        let made = window_with_tabs(
            wathaeq_slint::start_settings(arabic),
            limits,
            |path: PathBuf, _| {
                let base = Arc::new(Mutex::new(path.clone()));
                (save_sink(Arc::clone(&base), path), export_sink(base))
            },
            open_files::remember,
        );
        match made {
            Ok((win, tabs)) => {
                signing::wire(&win);
                comment_files::wire(&win, &tabs);
                open_files::wire(&win, &tabs);
                wathaeq_slint::recent::install(&win, &tabs, wathaeq_slint::data_folder());
                tabs.set_parts_writer(Arc::new(parts::BesideSource::default()));
                tabs.set_attached_store(Arc::new(attached::ChosenPlace));
                let shown = Rc::downgrade(&tabs);
                ask_before_replacing_images(&win, move || shown.upgrade()?.path());
                win.set_app_menu(cfg!(target_os = "macos"));
                win.on_link(|target| {
                    open_external_link_safely(target.as_str());
                });
                Ok((win, tabs))
            }
            Err(err) => {
                tracing::error!(%err, "failed to create viewer window");
                report(&format!("Failed to create viewer window: {err}"));
                Err(ExitCode::from(1))
            }
        }
    };

    let Some((file_path, bytes)) = input else {
        let (win, tabs) = match tabbed() {
            Ok(made) => made,
            Err(code) => return code,
        };
        // What an update closed comes back in any case, the other files only if that was asked.
        // Read before any file opens, because that writes the list again.
        let last_time = open_files::last_time();
        if reopen.is_some() || failed {
            after_update(&win, &tabs, reopen, failed, last_time);
        } else if let Some((paths, current)) = last_time {
            tabs.restore(paths, current);
        }
        return show(&win, &tabs, owner);
    };

    let bytes = match wathaeq_core::input_pdf(bytes, input_extension(&file_path), limits) {
        Ok(data) => data,
        Err(_) => {
            report(if arabic.unwrap_or(false) {
                "تعذّر فتح المستند. تحقّق من الصيغة والحجم."
            } else {
                "Could not open the document. Check its format and size."
            });
            return ExitCode::from(1);
        }
    };
    let password = cli.password.as_deref();

    if let Some(out_png) = cli.render_png {
        if let Err(err) = check_output_not_in_install_dir(&out_png) {
            tracing::warn!("refused --render-png inside managed install directory");
            eprintln!("{err}");
            return ExitCode::from(2);
        }
        if same_file_target(&file_path, &out_png) {
            tracing::warn!("refused --render-png overwrite of source PDF");
            eprintln!("Refusing to overwrite input PDF with PNG output");
            return ExitCode::from(2);
        }
        let doc = match Document::open_with(bytes, password, limits) {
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
        let rendered = match doc
            .layer_snapshot(wathaeq_core::LayerIntent::Export, &[])
            .and_then(|snapshot| {
                render_checked(
                    snapshot.as_ref().unwrap_or(&doc),
                    page_idx,
                    cli.scale,
                    RenderOptions::default(),
                    &cancel,
                )
            }) {
            Ok(r) => r,
            Err(err) => {
                tracing::error!(page = page_idx, %err, "failed to render PDF page");
                eprintln!("Failed to render requested page: {err}");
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

    let filename = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Document.pdf")
        .to_string();

    let session = match Session::open_with(bytes, password, limits, filename) {
        Ok(session) => Some(session),
        Err(Error::PasswordRequired | Error::CertificateRequired { .. }) => None,
        Err(err) => {
            tracing::error!(%err, "failed to open PDF");
            report(&format!("Failed to open PDF: {err}"));
            return ExitCode::from(1);
        }
    };
    let (win, tabs) = match tabbed() {
        Ok(made) => made,
        Err(code) => return code,
    };
    match session {
        Some(session) => tabs.open_session(file_path, session),
        // The window asks for the password.
        None => {
            tabs.set_reopen(false);
            tabs.open(file_path);
        }
    }
    show(&win, &tabs, owner)
}

/// Run the window until it closes.
fn show(win: &ViewerWindow, tabs: &Rc<TabSet>, owner: Option<File>) -> ExitCode {
    // The window outlives the terminal the app was started from.
    maktab_kit::console::detach();
    if let Some(folder) = signing::own_file("unsaved") {
        tabs.keep_unsaved(&folder);
    }
    // Shutdown, sign-out and Quit from the Dock do not close the window.
    wathaeq_slint::leaving::hear_the_end(win, tabs);
    #[cfg(target_os = "macos")]
    let _finder = handoff::finder(win, tabs);
    let listener = handoff::listen(win, tabs, owner);
    if listener.is_err() {
        tracing::warn!("document listener unavailable");
    }
    let ran = win.run();
    drop(listener);
    tabs.finish();
    // Files that are still being written get a moment to end. Then nothing half done may stay.
    if !tabs.stop_writing(Duration::from_secs(5)) {
        wathaeq_core::abandon_unfinished_files(Duration::from_secs(2));
    }
    if let Err(err) = ran {
        tracing::error!(%err, "viewer exited with error");
        maktab_kit::console::fail(APP, &format!("Viewer exited with error: {err}"));
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    // Attaching the Windows console can replace the inherited Hub pipes.
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some(mode) = wathaeq_core::hub::Mode::from_args(&args) {
        return hub::run(mode);
    }
    maktab_kit::console::attach();
    let _log_guard = init_file_logging(default_log_dir("Wathaeq"), "wathaeq.log")
        .ok()
        .flatten();
    run()
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    use wathaeq_core::write_atomic_create_new;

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

        let ok = parse(&[
            "--lang",
            "ar",
            "--page",
            "2",
            "--scale",
            "1.5",
            "--password",
            "s3cr3t",
            "doc.pdf",
        ])
        .unwrap();
        assert_eq!(ok.file.as_deref(), Some(Path::new("doc.pdf")));
        assert_eq!(ok.lang.as_deref(), Some("ar"));
        assert_eq!(ok.page, 2);
        assert_eq!(ok.scale, 1.5);
        // Debug formatting must never leak password or file path.
        let dbg = format!("{ok:?}");
        assert!(!dbg.contains("s3cr3t"));
        assert!(!dbg.contains("doc.pdf"));

        // Empty args and language-only args launch the empty viewer window (e.g. maktab-setup --relaunch).
        let empty = parse(&[]).expect("empty args must parse cleanly for viewer launch");
        assert!(empty.file.is_none());
        let lang_only = parse(&["--lang=ar"]).expect("lang-only args must parse cleanly");
        assert!(lang_only.file.is_none());
        assert_eq!(lang_only.lang.as_deref(), Some("ar"));
        // --help and --render-png without input PDF must still report usage error.
        assert!(parse(&["--help"]).unwrap_err().contains("Usage:"));
        assert!(parse(&["--render-png", "out.png"]).is_err());
    }

    #[test]
    fn a_save_is_reported_in_the_language_of_that_moment() {
        use maktab_kit::settings;
        use maktab_kit::shared::{Choices, Language};
        let folder =
            std::env::temp_dir().join(format!("wathaeq-save-words-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("a.pdf");
        std::fs::write(&file, "original").unwrap();
        wathaeq_slint::start_settings(None);
        // The sink of one open file, through a change of the language in Settings.
        let save = save_sink(Arc::new(Mutex::new(file.clone())), file);
        for (language, word) in [
            (Language::English, "Saved ("),
            (Language::Arabic, "حُفظ الملف ("),
            (Language::English, "Saved ("),
        ] {
            settings::change(Choices {
                language: Some(language),
                ..Choices::default()
            });
            let said = save(b"edited".to_vec(), false, &[]).unwrap();
            assert!(said.starts_with(word), "{said}");
        }
        let _ = std::fs::remove_dir_all(&folder);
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
            (
                b"MediaBox".to_vec(),
                wathaeq_core::PdfVal::rect(0.0, 0.0, 300.0, 400.0),
            ),
        ]));
        let p2 = builder.add_object(wathaeq_core::PdfVal::Dict(vec![
            (b"Type".to_vec(), wathaeq_core::PdfVal::name(b"Page")),
            (b"Parent".to_vec(), wathaeq_core::PdfVal::obj_ref(pages)),
            (
                b"MediaBox".to_vec(),
                wathaeq_core::PdfVal::rect(0.0, 0.0, 300.0, 400.0),
            ),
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
        write_atomic(
            &src_pdf,
            &builder.finish_compact(Limits::standalone()).unwrap(),
        )
        .unwrap();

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
        let rot_doc =
            Document::open(std::fs::read(&rot_pdf).unwrap(), Limits::standalone()).unwrap();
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
        let bdoc =
            Document::open(std::fs::read(&bates_pdf).unwrap(), Limits::standalone()).unwrap();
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

        for format in ["docx", "xlsx", "pptx"] {
            let office = dir.join(format!("editable.{format}"));
            run_subcommand(
                "export-office",
                vec![
                    "--format".into(),
                    format.into(),
                    "-o".into(),
                    office.to_string_lossy().into(),
                    bates_pdf.to_string_lossy().into(),
                ],
            )
            .expect("cli export-office");
            assert!(std::fs::read(office).unwrap().starts_with(b"PK\x03\x04"));
        }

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

        // 5. Refuse overwriting input PDF in place (rotate, export-text, AND merge 2nd input!)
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
        assert!(run_subcommand(
            "export-text",
            vec![
                "-o".into(),
                src_pdf.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .is_err());
        assert!(run_subcommand(
            "merge",
            vec![
                "-o".into(),
                bates_pdf.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
                bates_pdf.to_string_lossy().into(),
            ],
        )
        .is_err());

        // 6. Default save mode is Incremental (base prefix preserved byte-for-byte), --compact opts into rewrite
        let orig_bytes = std::fs::read(&src_pdf).unwrap();
        let default_rot = dir.join("rot-default.pdf");
        run_subcommand(
            "rotate",
            vec![
                "--pages".into(),
                "1".into(),
                "--deg".into(),
                "90".into(),
                "-o".into(),
                default_rot.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .expect("default rotate is incremental");
        let default_rot_bytes = std::fs::read(&default_rot).unwrap();
        assert!(
            default_rot_bytes.starts_with(&orig_bytes),
            "default CLI edit save must preserve original base prefix incrementally"
        );

        // 7. --password=<pw> accepted in subcommands AND never leaked in errors
        let pw_rot = dir.join("rot-pw.pdf");
        run_subcommand(
            "rotate",
            vec![
                "--password=top-secret-pw".into(),
                "--deg".into(),
                "180".into(),
                "-o".into(),
                pw_rot.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .expect("--password= syntax works");
        let err_bad = run_subcommand(
            "rotate",
            vec![
                "--password=super-secret-value".into(),
                "--dpi".into(),
                "300".into(),
                "-o".into(),
                pw_rot.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .unwrap_err();
        assert!(
            err_bad.contains("--dpi"),
            "foreign flag rejected: {err_bad}"
        );
        assert!(
            !err_bad.contains("super-secret-value"),
            "password value must never appear in error diagnostics"
        );

        // 8. Per-input range merge, split --max-size, page-labels, and impose --no-annotations --scale actual
        let merged_range = dir.join("merged-range.pdf");
        run_subcommand(
            "merge",
            vec![
                "-o".into(),
                merged_range.to_string_lossy().into(),
                format!("{}:2", bates_pdf.to_string_lossy()),
                format!("{}:1", src_pdf.to_string_lossy()),
            ],
        )
        .expect("merge with per-input range");
        let mdoc =
            Document::open(std::fs::read(&merged_range).unwrap(), Limits::standalone()).unwrap();
        assert_eq!(mdoc.page_count(), 2);
        assert!(mdoc.page_text(0).unwrap().text.contains("EX-0011"));

        let split_size_dir = dir.join("split-size");
        run_subcommand(
            "split",
            vec![
                "--max-size".into(),
                "1024".into(),
                "-o".into(),
                split_size_dir.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .expect("split --max-size");
        assert!(split_size_dir.join("001-part-1.pdf").exists());

        let labeled_pdf = dir.join("labeled.pdf");
        run_subcommand(
            "page-labels",
            vec![
                "--style".into(),
                "lower-roman".into(),
                "--prefix".into(),
                "A-".into(),
                "-o".into(),
                labeled_pdf.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .expect("page-labels subcommand");
        let ldoc =
            Document::open(std::fs::read(&labeled_pdf).unwrap(), Limits::standalone()).unwrap();
        let labels = wathaeq_core::read_page_labels(&ldoc);
        assert_eq!(wathaeq_core::format_page_label(&labels, 0), "A-i");

        let impose_opts = dir.join("impose-opts.pdf");
        run_subcommand(
            "impose",
            vec![
                "--n-up".into(),
                "2".into(),
                "--scale".into(),
                "actual".into(),
                "--no-annotations".into(),
                "--grayscale".into(),
                "--margin".into(),
                "12".into(),
                "-o".into(),
                impose_opts.to_string_lossy().into(),
                bates_pdf.to_string_lossy().into(),
            ],
        )
        .expect("impose with scale/no-annotations/grayscale/margin");
        assert!(impose_opts.exists());
        let gray_bytes = std::fs::read(&impose_opts).unwrap();
        assert!(
            gray_bytes
                .windows(b"/DeviceGray".len())
                .any(|w| w == b"/DeviceGray"),
            "impose --grayscale must emit /DeviceGray"
        );

        // 9. Round 3: Password tokens following missing flag values MUST NEVER leak into diagnostics!
        let err_deg_eq = run_subcommand(
            "rotate",
            vec![
                "--deg".into(),
                "--password=example-secret".into(),
                "-o".into(),
                pw_rot.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .unwrap_err();
        assert!(
            !err_deg_eq.contains("example-secret"),
            "missing --deg before --password= must never leak password: {err_deg_eq}"
        );
        let err_deg_sep = run_subcommand(
            "rotate",
            vec![
                "--deg".into(),
                "--password".into(),
                "example-secret".into(),
                "-o".into(),
                pw_rot.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .unwrap_err();
        assert!(
            !err_deg_sep.contains("example-secret"),
            "missing --deg before --password <pw> must never leak password: {err_deg_sep}"
        );
        let err_top_page = parse(&["--page", "--password=top-secret-pw", "doc.pdf"]).unwrap_err();
        assert!(!err_top_page.contains("top-secret-pw"));
        let err_top_scale = parse(&["--scale", "--password=top-secret-pw", "doc.pdf"]).unwrap_err();
        assert!(!err_top_scale.contains("top-secret-pw"));
        let err_top_lang = parse(&["--lang", "--password=top-secret-pw", "doc.pdf"]).unwrap_err();
        assert!(!err_top_lang.contains("top-secret-pw"));
        // Negative degrees (-90) must still work!
        let neg_rot = dir.join("rot-neg.pdf");
        run_subcommand(
            "rotate",
            vec![
                "--deg".into(),
                "-90".into(),
                "-o".into(),
                neg_rot.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .expect("--deg -90 must be accepted");

        // 10. Round 3: page-labels starting after page 1 preserves page-0 decimal range!
        let later_lbl = dir.join("labeled-p2.pdf");
        run_subcommand(
            "page-labels",
            vec![
                "--start-page".into(),
                "2".into(),
                "--style".into(),
                "lower-roman".into(),
                "-o".into(),
                later_lbl.to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .expect("page-labels starting at page 2");
        let ldoc2 =
            Document::open(std::fs::read(&later_lbl).unwrap(), Limits::standalone()).unwrap();
        let labels2 = wathaeq_core::read_page_labels(&ldoc2);
        assert_eq!(labels2[0].start_page, 0);
        assert_eq!(wathaeq_core::format_page_label(&labels2, 0), "1");
        assert_eq!(wathaeq_core::format_page_label(&labels2, 1), "i");

        // 11. Round 3: hard-link alias detection!
        {
            let alias = dir.join("src-hardlink.pdf");
            if std::fs::hard_link(&src_pdf, &alias).is_ok() {
                assert!(
                    same_file_target(&src_pdf, &alias),
                    "same_file_target must catch hard-link aliases via native dev/ino"
                );
            }
        }

        // 12. Round 4: Save target resolution protects all contributing imported/merged files!
        let report_base = dir.join("report.pdf");
        let report_merged = dir.join("report-edited.pdf");
        std::fs::copy(&src_pdf, &report_base).unwrap();
        std::fs::copy(&src_pdf, &report_merged).unwrap();
        let chosen =
            resolve_safe_edited_output_path(&report_base, std::slice::from_ref(&report_merged))
                .unwrap();
        assert_ne!(
            chosen, report_merged,
            "save output must never collide with a contributing merged source"
        );
        assert_eq!(chosen, dir.join("report-edited-2.pdf"));

        // 12b. Round 5: fallback numbering MUST NOT overwrite unrelated pre-existing files,
        //      and page-image export protects contributing imported images & existing fallbacks!
        let existing_fallback = dir.join("report-edited-2.pdf");
        std::fs::write(&existing_fallback, b"unrelated-pdf").unwrap();
        let chosen2 =
            resolve_safe_edited_output_path(&report_base, std::slice::from_ref(&report_merged))
                .unwrap();
        assert_eq!(
            chosen2,
            dir.join("report-edited-3.pdf"),
            "fallback must skip unrelated existing report-edited-2.pdf"
        );
        let imported_png = dir.join("report-page-0001.png");
        let existing_exp_fallback = dir.join("report-page-0001-2.png");
        std::fs::write(&imported_png, b"imported-img").unwrap();
        std::fs::write(&existing_exp_fallback, b"unrelated-img").unwrap();
        let exp_out = resolve_safe_export_page_path(
            &report_base,
            0,
            "png",
            std::slice::from_ref(&imported_png),
        )
        .unwrap();
        assert_eq!(
            exp_out,
            dir.join("report-page-0001-3.png"),
            "image export must protect imported source and skip unrelated existing fallback"
        );

        // 13. Round 4: CLI diagnostics must NEVER echo raw invalid option values!
        let sentinel = "RAW_SENTINEL_VAL_99";
        let e_scale = parse_print_scale(sentinel).unwrap_err();
        assert!(
            !e_scale.contains(sentinel),
            "impose --scale echoed raw value: {e_scale}"
        );
        let e_style = parse_label_style(sentinel).unwrap_err();
        assert!(
            !e_style.contains(sentinel),
            "page-labels --style echoed raw value: {e_style}"
        );
        let e_fmt = run_subcommand(
            "export-text",
            vec![
                "--format".into(),
                sentinel.into(),
                "-o".into(),
                dir.join("never.txt").to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .unwrap_err();
        assert!(
            !e_fmt.contains(sentinel),
            "export-text --format echoed raw value: {e_fmt}"
        );
        let e_wm_scale = run_subcommand(
            "watermark",
            vec![
                "--text".into(),
                "X".into(),
                "--scale".into(),
                sentinel.into(),
                "-o".into(),
                dir.join("never-wm.pdf").to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .unwrap_err();
        assert!(
            !e_wm_scale.contains(sentinel),
            "watermark --scale echoed raw value: {e_wm_scale}"
        );
        let e_pages = run_subcommand(
            "rotate",
            vec![
                "--pages".into(),
                sentinel.into(),
                "-o".into(),
                dir.join("never-rot.pdf").to_string_lossy().into(),
                src_pdf.to_string_lossy().into(),
            ],
        )
        .unwrap_err();
        assert!(
            !e_pages.contains(sentinel),
            "page-range error echoed raw value: {e_pages}"
        );
        let e_unk = parse(&[&format!("--{sentinel}"), "doc.pdf"]).unwrap_err();
        assert!(
            !e_unk.contains(sentinel),
            "unknown option echoed raw value: {e_unk}"
        );

        // 14. In-app update install-directory protection: default save/export paths NEVER resolve
        //     inside the managed install directory!
        let managed_install = dir.join("Programs").join("Wathaeq");
        std::fs::create_dir_all(&managed_install).unwrap();
        let inside_pdf = managed_install.join("inside.pdf");
        std::fs::copy(&src_pdf, &inside_pdf).unwrap();
        let (guarded_edit, redirected) = resolve_safe_edited_output_path_with_install_dir(
            &inside_pdf,
            &[],
            Some(&managed_install),
            false,
        )
        .unwrap();
        assert!(redirected);
        assert!(
            !wathaeq_slint::update::is_path_inside_dir(&guarded_edit, &managed_install),
            "default edited save path must never land inside managed install dir: {}",
            guarded_edit.display()
        );
        let guarded_export = resolve_safe_export_page_path_with_install_dir(
            &inside_pdf,
            0,
            "png",
            &[],
            Some(&managed_install),
            false,
        )
        .unwrap();
        assert!(
            !wathaeq_slint::update::is_path_inside_dir(&guarded_export, &managed_install),
            "default image export path must never land inside managed install dir: {}",
            guarded_export.display()
        );

        // 15. Redirected saves and exports out of managed install_dir MUST NEVER silently
        //     overwrite unrelated existing files in the fallback Documents directory!
        let fake_docs = dir.join("Documents");
        std::fs::create_dir_all(&fake_docs).unwrap();
        let existing_doc_pdf = fake_docs.join("inside-edited.pdf");
        let existing_doc_pdf_1 = fake_docs.join("inside-edited-1.pdf");
        std::fs::write(&existing_doc_pdf, b"user-existing-pdf").unwrap();
        std::fs::write(&existing_doc_pdf_1, b"user-existing-pdf-1").unwrap();

        let (redir_edit, was_redirected) = resolve_safe_edited_output_path_in_dir(
            &inside_pdf,
            &[],
            Some(&managed_install),
            Some(&fake_docs),
            false,
        )
        .unwrap();
        assert!(was_redirected);
        assert_eq!(
            redir_edit,
            fake_docs.join("inside-edited-2.pdf"),
            "redirected edited save must skip existing files in Documents and pick unused name"
        );
        assert_eq!(
            std::fs::read(&existing_doc_pdf).unwrap(),
            b"user-existing-pdf"
        );

        let existing_doc_png = fake_docs.join("inside-page-0001.png");
        let existing_doc_png_1 = fake_docs.join("inside-page-0001-1.png");
        std::fs::write(&existing_doc_png, b"user-existing-png").unwrap();
        std::fs::write(&existing_doc_png_1, b"user-existing-png-1").unwrap();
        let redir_export = resolve_safe_export_page_path_in_dir(
            &inside_pdf,
            0,
            "png",
            &[],
            Some(&managed_install),
            Some(&fake_docs),
            false,
        )
        .unwrap();
        assert_eq!(
            redir_export,
            fake_docs.join("inside-page-0001-2.png"),
            "redirected page export must skip existing files in Documents and pick unused name"
        );

        // 16. Atomic no-replace publication (`write_atomic_create_new`) & collision retry
        //     under concurrent redirected saves and image exports!
        let atomic_err = write_atomic_create_new(&existing_doc_pdf, b"clobber-attempt")
            .expect_err("write_atomic_create_new must refuse to overwrite an existing file");
        assert_eq!(atomic_err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(&existing_doc_pdf).unwrap(),
            b"user-existing-pdf",
            "pre-existing target in fallback dir must remain completely untouched"
        );

        let (published_pdf, was_redir_pdf) = publish_safe_edited_pdf_in_dir(
            &inside_pdf,
            &[],
            Some(&managed_install),
            Some(&fake_docs),
            false,
            b"redirected-pdf-payload",
        )
        .unwrap();
        assert!(was_redir_pdf);
        assert_eq!(published_pdf, fake_docs.join("inside-edited-2.pdf"));
        assert_eq!(
            std::fs::read(&published_pdf).unwrap(),
            b"redirected-pdf-payload"
        );
        assert_eq!(
            std::fs::read(&existing_doc_pdf).unwrap(),
            b"user-existing-pdf"
        );
        assert_eq!(
            std::fs::read(&existing_doc_pdf_1).unwrap(),
            b"user-existing-pdf-1"
        );

        let (published_png, was_redir_png) = publish_safe_export_page_in_dir(
            &inside_pdf,
            0,
            "png",
            &[],
            Some(&managed_install),
            Some(&fake_docs),
            false,
            true,
            b"redirected-png-payload",
        )
        .unwrap();
        assert!(was_redir_png);
        assert_eq!(published_png, fake_docs.join("inside-page-0001-2.png"));
        assert_eq!(
            std::fs::read(&published_png).unwrap(),
            b"redirected-png-payload"
        );
        assert_eq!(
            std::fs::read(&existing_doc_png).unwrap(),
            b"user-existing-png"
        );
        assert_eq!(
            std::fs::read(&existing_doc_png_1).unwrap(),
            b"user-existing-png-1"
        );

        // Beside the opened file, an image of the same name stays unless replacing was chosen.
        let beside = dir.join("Beside");
        std::fs::create_dir_all(&beside).unwrap();
        let doc = beside.join("report.pdf");
        std::fs::write(&doc, b"pdf").unwrap();
        let export = |replace: bool, inputs: &[PathBuf], bytes: &[u8]| {
            publish_safe_export_page_in_dir(
                &doc, 1, "png", inputs, None, None, false, replace, bytes,
            )
            .unwrap()
            .0
        };
        let taken = || count_taken_page_images(&doc, 0..3, "png", None);
        assert_eq!(taken(), 0);
        let first = export(false, &[], b"one");
        assert_eq!(first, beside.join("report-page-0002.png"));
        assert_eq!(taken(), 1);
        assert_eq!(count_taken_page_images(&doc, 0..3, "jpg", None), 0);
        let second = export(false, &[], b"two");
        assert_eq!(second, beside.join("report-page-0002-2.png"));
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        assert_eq!(export(true, &[], b"three"), first);
        assert_eq!(std::fs::read(&first).unwrap(), b"three");
        assert_eq!(std::fs::read(&second).unwrap(), b"two");
        // Never over a file whose pages are part of this document, whatever was chosen.
        let inputs = [first.clone()];
        assert_eq!(
            export(true, &inputs, b"four"),
            beside.join("report-page-0002-3.png")
        );
        assert_eq!(std::fs::read(&first).unwrap(), b"three");

        // Concurrent redirected saves & exports MUST NEVER clobber each other!
        let conc_docs = dir.join("ConcurrentDocs");
        std::fs::create_dir_all(&conc_docs).unwrap();
        let pre_existing_pdf = conc_docs.join("inside-edited.pdf");
        let pre_existing_png = conc_docs.join("inside-page-0001.png");
        std::fs::write(&pre_existing_pdf, b"sentinel-pdf").unwrap();
        std::fs::write(&pre_existing_png, b"sentinel-png").unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for idx in 0..4usize {
            let b = std::sync::Arc::clone(&barrier);
            let inside = inside_pdf.clone();
            let managed = managed_install.clone();
            let docs = conc_docs.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let payload = format!("pdf-worker-{idx}").into_bytes();
                let (path, redir) = publish_safe_edited_pdf_in_dir(
                    &inside,
                    &[],
                    Some(&managed),
                    Some(&docs),
                    false,
                    &payload,
                )
                .unwrap();
                assert!(redir);
                (path, payload)
            }));
        }
        for idx in 0..4usize {
            let b = std::sync::Arc::clone(&barrier);
            let inside = inside_pdf.clone();
            let managed = managed_install.clone();
            let docs = conc_docs.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let payload = format!("png-worker-{idx}").into_bytes();
                let (path, redir) = publish_safe_export_page_in_dir(
                    &inside,
                    0,
                    "png",
                    &[],
                    Some(&managed),
                    Some(&docs),
                    false,
                    false,
                    &payload,
                )
                .unwrap();
                assert!(redir);
                (path, payload)
            }));
        }
        let mut distinct_paths = std::collections::HashSet::new();
        for h in handles {
            let (path, payload) = h.join().unwrap();
            assert!(
                distinct_paths.insert(path.clone()),
                "concurrent redirected writers must never collide on {}",
                path.display()
            );
            assert_eq!(std::fs::read(&path).unwrap(), payload);
        }
        assert_eq!(std::fs::read(&pre_existing_pdf).unwrap(), b"sentinel-pdf");
        assert_eq!(std::fs::read(&pre_existing_png).unwrap(), b"sentinel-png");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
