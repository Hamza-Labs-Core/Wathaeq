// SPDX-License-Identifier: MPL-2.0
//! Cross-platform print preparation, RTL Arabic booklet imposition, and native OS print dialog
//! integration for Wathaeq (#18).
//!
//! Safety & design guarantees:
//! - Pure-Rust, `#![forbid(unsafe_code)]`, `wasm32`-clean core (`prepare_print_pdf` and
//!   `build_os_print_dialog_spec` compile and run on all targets).
//! - Original source PDF is NEVER modified by printing.
//! - Embeds ISO 32000-1 `/ViewerPreferences` (`/Duplex`, `/NumCopies`, `/Direction /R2L`,
//!   `/PrintScaling`) into the prepared print-ready PDF.
//! - Supports Arabic-Indic page ranges (`"١-٣، ٥"`), right-bound Arabic booklets (`rtl_binding`),
//!   N-up (`1/2/4/6/9`), scaling (`Fit`, `Actual`, `ShrinkToFit`), two-sided printing (`Simplex`,
//!   `LongEdge`, `ShortEdge`), copies (`1..=99`), grayscale, and annotations toggle.
//! - Automated tests strictly use [`PrintDestination::ToFile`] (verified atomic write) and pure
//!   command-spec verification; no test ever sends a job to a physical printer.

use crate::document::Document;
use crate::error::{Error, Result};
use crate::export::{compute_booklet_spreads, impose_for_print, NUpLayout, PrintOptions, PrintScale};
use crate::limits::Limits;
use crate::pages::{parse_page_list_ordered, PageSize};
use crate::writer::{
    checked_pdf_gen, convert_dict_preserving_refs, inspect_pdf_base_xref, write_incremental_update,
    PdfVal,
};
use hayro_syntax::object::Dict as HDict;
use std::collections::BTreeMap;
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

/// Maximum copies allowed per print job (bounded to prevent accidental resource exhaustion).
pub const MAX_PRINT_COPIES: u16 = 99;

/// Two-sided (duplex) printing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DuplexMode {
    /// One-sided printing (`/Simplex`).
    #[default]
    Simplex,
    /// Two-sided, flip on long edge (`/DuplexFlipLongEdge`, standard book binding).
    LongEdge,
    /// Two-sided, flip on short edge (`/DuplexFlipShortEdge`, calendar/notepad flip).
    ShortEdge,
}

impl DuplexMode {
    /// PDF `/ViewerPreferences /Duplex` name value (ISO 32000-1 Table 150).
    pub const fn pdf_name(self) -> &'static [u8] {
        match self {
            Self::Simplex => b"Simplex",
            Self::LongEdge => b"DuplexFlipLongEdge",
            Self::ShortEdge => b"DuplexFlipShortEdge",
        }
    }

    /// Stable integer index used by UI selectors (`0 = Simplex`, `1 = LongEdge`, `2 = ShortEdge`).
    pub const fn from_ui_index(idx: i32) -> Self {
        match idx {
            1 => Self::LongEdge,
            2 => Self::ShortEdge,
            _ => Self::Simplex,
        }
    }
}

/// Complete print job settings matching the GUI dialog and CLI `print` subcommand.
#[derive(Debug, Clone, PartialEq)]
pub struct PrintJobConfig {
    /// Page selection string (empty = all pages). Accepts Latin or Arabic-Indic numerals
    /// (`"1-3, 5"` or `"١-٣، ٥"`).
    pub pages_spec: String,
    /// Number of copies (`1..=99`).
    pub copies: u16,
    /// Page scaling (`Fit`, `Actual`, `ShrinkToFit`).
    pub scale: PrintScale,
    /// One-sided or two-sided printing.
    pub duplex: DuplexMode,
    /// Multi-page N-up layout (`1`, `2`, `4`, `6`, `9`). Ignored when `booklet == true`.
    pub n_up: NUpLayout,
    /// Saddle-stitch 2-up booklet imposition.
    pub booklet: bool,
    /// Right-to-left binding direction (binds on the right edge for Arabic books/booklets).
    pub rtl_binding: bool,
    /// Output sheet size (default `A4`).
    pub paper: PageSize,
    /// Landscape sheet orientation.
    pub landscape: bool,
    /// Render print job in grayscale.
    pub grayscale: bool,
    /// Include annotations and form fields in print output (default `true`).
    pub include_annotations: bool,
    /// Outer sheet margin in points (default `18.0`).
    pub margin_pt: f32,
}

impl Default for PrintJobConfig {
    fn default() -> Self {
        Self {
            pages_spec: String::new(),
            copies: 1,
            scale: PrintScale::Fit,
            duplex: DuplexMode::Simplex,
            n_up: NUpLayout::One,
            booklet: false,
            rtl_binding: true,
            paper: PageSize::A4,
            landscape: false,
            grayscale: false,
            include_annotations: true,
            margin_pt: 18.0,
        }
    }
}

/// Output result of [`prepare_print_pdf`].
#[derive(Debug, Clone)]
pub struct PreparedPrintJob {
    /// Print-ready, imposed PDF bytes with `/ViewerPreferences` metadata.
    pub pdf_bytes: Vec<u8>,
    /// Selected 0-based page indices from the source document.
    pub selected_pages: Vec<usize>,
    /// Number of output physical sheets/pages in `pdf_bytes`.
    pub output_page_count: usize,
    /// Booklet spread pairs `(left_page, right_page)` if `booklet == true`.
    pub booklet_spreads: Vec<(Option<usize>, Option<usize>)>,
    /// Effective copy count (`1..=99`).
    pub copies: u16,
    /// Effective duplex mode.
    pub duplex: DuplexMode,
    /// Effective binding direction (`true` = right-bound Arabic RTL).
    pub rtl_binding: bool,
}

/// Prepare a print-ready PDF from `doc` using `cfg` without ever touching the source file.
#[tracing::instrument(level = "info", skip(doc), fields(copies = cfg.copies, booklet = cfg.booklet, rtl = cfg.rtl_binding))]
pub fn prepare_print_pdf(doc: &Document, cfg: &PrintJobConfig) -> Result<PreparedPrintJob> {
    if doc.page_count() == 0 {
        return Err(Error::InvalidPdf(
            "cannot print a document with zero pages".to_string(),
        ));
    }
    if cfg.copies == 0 || cfg.copies > MAX_PRINT_COPIES {
        return Err(Error::InvalidPdf(format!(
            "copies must be between 1 and {MAX_PRINT_COPIES}"
        )));
    }
    if !cfg.margin_pt.is_finite() || cfg.margin_pt < 0.0 || cfg.margin_pt > 200.0 {
        return Err(Error::InvalidPdf(
            "print margin must be finite and between 0 and 200 pt".to_string(),
        ));
    }

    let selected_pages: Vec<usize> = if cfg.pages_spec.trim().is_empty() {
        (0..doc.page_count()).collect()
    } else {
        parse_page_list_ordered(&cfg.pages_spec, doc.page_count())?
    };
    if selected_pages.is_empty() {
        return Err(Error::InvalidPdf("no pages selected for printing".to_string()));
    }

    let booklet_spreads = if cfg.booklet {
        compute_booklet_spreads(selected_pages.len(), cfg.rtl_binding)
    } else {
        Vec::new()
    };

    let imposed = impose_for_print(
        doc,
        Some(&selected_pages),
        PrintOptions {
            sheet_size: cfg.paper,
            landscape: cfg.landscape,
            scale: cfg.scale,
            n_up: cfg.n_up,
            booklet: cfg.booklet,
            rtl_binding: cfg.rtl_binding,
            include_annotations: cfg.include_annotations,
            grayscale: cfg.grayscale,
            margin_pt: cfg.margin_pt,
        },
    )?;

    let pdf_bytes = embed_print_viewer_preferences(&imposed, cfg, doc.limits())?;
    let reopened = Document::open(pdf_bytes.clone(), doc.limits())?;

    Ok(PreparedPrintJob {
        pdf_bytes,
        selected_pages,
        output_page_count: reopened.page_count(),
        booklet_spreads,
        copies: cfg.copies,
        duplex: cfg.duplex,
        rtl_binding: cfg.rtl_binding,
    })
}

/// Append ISO 32000-1 `/ViewerPreferences` (`/Duplex`, `/NumCopies`, `/Direction`, `/PrintScaling`)
/// to a prepared print PDF via incremental update so downstream OS print dialogs and spoolers
/// respect Wathaeq's print settings.
fn embed_print_viewer_preferences(
    pdf_bytes: &[u8],
    cfg: &PrintJobConfig,
    limits: Limits,
) -> Result<Vec<u8>> {
    let doc = Document::open(pdf_bytes.to_vec(), limits)?;
    let raw = doc.raw_pdf();
    let xref = raw.xref();
    let info = inspect_pdf_base_xref(raw, limits)?;
    let root_oid = xref.root_id();
    let root_gen = match info.obj_gens.get(&root_oid.obj_number).copied() {
        Some(g) => g,
        None => checked_pdf_gen(root_oid.gen_number)?,
    };
    let mut catalog = if let Some(cat_dict) = xref.get::<HDict<'_>>(root_oid) {
        convert_dict_preserving_refs(&cat_dict, limits.max_depth, &[])?
    } else {
        PdfVal::Dict(vec![(b"Type".to_vec(), PdfVal::name(b"Catalog"))])
    };

    let scaling_name = match cfg.scale {
        PrintScale::Actual => b"None".as_slice(),
        PrintScale::Fit | PrintScale::ShrinkOversized | PrintScale::CustomPercent(_) => {
            b"AppDefault".as_slice()
        }
    };
    let dir_name = if cfg.rtl_binding {
        b"R2L".as_slice()
    } else {
        b"L2R".as_slice()
    };
    let vp = PdfVal::Dict(vec![
        (b"Duplex".to_vec(), PdfVal::name(cfg.duplex.pdf_name())),
        (b"NumCopies".to_vec(), PdfVal::Int(i64::from(cfg.copies))),
        (b"Direction".to_vec(), PdfVal::name(dir_name)),
        (b"PrintScaling".to_vec(), PdfVal::name(scaling_name)),
    ]);
    catalog.dict_set(b"ViewerPreferences", vp);

    let mut updates = BTreeMap::new();
    updates.insert(root_oid.obj_number, catalog);
    let info_ref = match info.info_ref {
        Some(r) => Some((r.obj_number, checked_pdf_gen(r.gen_number)?)),
        None => None,
    };
    write_incremental_update(
        pdf_bytes,
        false,
        &updates,
        &info.obj_gens,
        (root_oid.obj_number, root_gen),
        info_ref,
        info.max_obj_id,
        info.startxref_offset,
        info.uses_xref_stream,
    )
}

/// Target operating system for native print dialog command construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrintPlatform {
    /// Microsoft Windows native print dialog.
    Windows,
    /// Apple macOS native `NSPrintOperation` / `NSPrintPanel` dialog.
    MacOs,
    /// Linux XDG Desktop Portal / GTK / CUPS interactive print dialog.
    Linux,
}

impl PrintPlatform {
    /// Detect the current compilation target platform.
    pub const fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Self::Linux
        }
    }
}

/// Pure, testable description of the native OS print dialog invocation (never executes silent
/// raw printing; always presents the system print dialog so the user controls printer & job).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintCommandSpec {
    /// Executable name to launch.
    pub program: String,
    /// Command-line arguments (PDF path is passed via `env`, never string-interpolated into scripts).
    pub args: Vec<String>,
    /// Environment variables carrying file path & sanitized numeric parameters.
    pub env: Vec<(String, String)>,
    /// Target OS this command was built for.
    pub platform: PrintPlatform,
    /// Whether this command opens an interactive system dialog (always `true`).
    pub interactive_dialog: bool,
}

/// Build the native OS print dialog command specification for `platform`.
///
/// The PDF path is passed strictly via environment variable (`WATHAEQ_PRINT_PDF`) to prevent any
/// shell/script injection on all platforms. This function is pure and safe to test on every OS
/// without launching any process or touching any printer.
pub fn build_os_print_dialog_spec(
    platform: PrintPlatform,
    pdf_path_display: &str,
    cfg: &PrintJobConfig,
) -> PrintCommandSpec {
    let copies_str = cfg.copies.clamp(1, MAX_PRINT_COPIES).to_string();
    let duplex_str = match cfg.duplex {
        DuplexMode::Simplex => "simplex",
        DuplexMode::LongEdge => "long-edge",
        DuplexMode::ShortEdge => "short-edge",
    }
    .to_string();
    let env = vec![
        ("WATHAEQ_PRINT_PDF".to_string(), pdf_path_display.to_string()),
        ("WATHAEQ_PRINT_COPIES".to_string(), copies_str),
        ("WATHAEQ_PRINT_DUPLEX".to_string(), duplex_str),
    ];

    match platform {
        PrintPlatform::Windows => {
            // Opens the native Windows PrintDialog (System.Windows.Forms.PrintDialog) pre-filled
            // with copies & duplex; cancels cleanly if user dismisses dialog, and hands the PDF
            // to Windows Shell printto ONLY for the printer explicitly chosen by the user.
            let script = r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$pdf = $env:WATHAEQ_PRINT_PDF
if (-not (Test-Path -LiteralPath $pdf)) { exit 2 }
$dlg = New-Object System.Windows.Forms.PrintDialog
$dlg.AllowSomePages = $false
$dlg.UseEXDialog = $true
$dlg.PrinterSettings.Copies = [int16]([Math]::Max(1, [Math]::Min(99, [int]$env:WATHAEQ_PRINT_COPIES)))
switch ($env:WATHAEQ_PRINT_DUPLEX) {
  'long-edge'  { $dlg.PrinterSettings.Duplex = [System.Drawing.Printing.Duplex]::Vertical }
  'short-edge' { $dlg.PrinterSettings.Duplex = [System.Drawing.Printing.Duplex]::Horizontal }
  default      { $dlg.PrinterSettings.Duplex = [System.Drawing.Printing.Duplex]::Simplex }
}
if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
  $printer = $dlg.PrinterSettings.PrinterName
  Start-Process -FilePath $pdf -Verb PrintTo -ArgumentList ('"' + $printer.Replace('"', '') + '"')
}
"#;
            PrintCommandSpec {
                program: "powershell.exe".to_string(),
                args: vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-STA".to_string(),
                    "-WindowStyle".to_string(),
                    "Hidden".to_string(),
                    "-Command".to_string(),
                    script.trim().to_string(),
                ],
                env,
                platform,
                interactive_dialog: true,
            }
        }
        PrintPlatform::MacOs => {
            // Opens the native macOS NSPrintPanel via JXA + PDFKit/AppKit so the user sees the
            // real macOS Print sheet (including Apple's built-in Save as PDF & printer picker).
            let jxa = r#"
ObjC.import('Foundation');
ObjC.import('AppKit');
ObjC.import('PDFKit');
const env = $.NSProcessInfo.processInfo.environment;
const pdfPath = ObjC.unwrap(env.objectForKey('WATHAEQ_PRINT_PDF'));
const copies = parseInt(ObjC.unwrap(env.objectForKey('WATHAEQ_PRINT_COPIES')) || '1', 10);
const url = $.NSURL.fileURLWithPath(pdfPath);
const pdfDoc = $.PDFDocument.alloc.initWithURL(url);
if (pdfDoc && pdfDoc.pageCount > 0) {
  $.NSApplication.sharedApplication;
  $.NSApp.setActivationPolicy($.NSApplicationActivationPolicyAccessory);
  const info = $.NSPrintInfo.sharedPrintInfo.copy;
  info.dictionary.setObjectForKey(copies, $.NSPrintCopies);
  const op = pdfDoc.printOperationForPrintInfoScalingModeAutoRotate(info, 1, true);
  op.showsPrintPanel = true;
  op.showsProgressPanel = true;
  $.NSApp.activateIgnoringOtherApps(true);
  op.runOperation;
}
"#;
            PrintCommandSpec {
                program: "osascript".to_string(),
                args: vec![
                    "-l".to_string(),
                    "JavaScript".to_string(),
                    "-e".to_string(),
                    jxa.trim().to_string(),
                ],
                env,
                platform,
                interactive_dialog: true,
            }
        }
        PrintPlatform::Linux => {
            // Prefers an interactive Linux print dialog (gtklp or xpp), falling back to xdg-open
            // on the prepared print PDF so the user prints from their desktop viewer dialog.
            // Never invokes silent `lp`/`lpr` without user interaction!
            let sh = r#"
if command -v gtklp >/dev/null 2>&1; then
  exec gtklp -n "$WATHAEQ_PRINT_COPIES" "$WATHAEQ_PRINT_PDF"
elif command -v xpp >/dev/null 2>&1; then
  exec xpp "$WATHAEQ_PRINT_PDF"
else
  exec xdg-open "$WATHAEQ_PRINT_PDF"
fi
"#;
            PrintCommandSpec {
                program: "sh".to_string(),
                args: vec!["-c".to_string(), sh.trim().to_string()],
                env,
                platform,
                interactive_dialog: true,
            }
        }
    }
}

/// Destination for executing a prepared print job on native targets.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrintDestination {
    /// Save the prepared print-ready PDF atomically to a file and verify it re-opens cleanly.
    /// Used for "Print to PDF" and ALL automated tests (never touches a physical printer).
    ToFile(PathBuf),
    /// Stage the prepared PDF in a temporary file and open the operating system's native Print
    /// dialog (Windows PrintDialog, macOS NSPrintPanel, Linux interactive print dialog).
    SystemDialog,
}

/// Execute a print job to either a verified print-to-file PDF ([`PrintDestination::ToFile`]) or
/// the native OS print dialog ([`PrintDestination::SystemDialog`]).
///
/// The original source PDF is never modified. When saving to a file, writes atomically via a
/// temporary sibling and verifies the written file parses cleanly before publishing.
#[cfg(not(target_arch = "wasm32"))]
#[tracing::instrument(level = "info", skip(doc), fields(copies = cfg.copies, booklet = cfg.booklet))]
pub fn execute_print_job(
    doc: &Document,
    cfg: &PrintJobConfig,
    destination: &PrintDestination,
) -> Result<PreparedPrintJob> {
    let prepared = prepare_print_pdf(doc, cfg)?;
    match destination {
        PrintDestination::ToFile(out_path) => {
            write_print_pdf_verified(out_path, &prepared.pdf_bytes, doc.limits())?;
            Ok(prepared)
        }
        PrintDestination::SystemDialog => {
            let tmp_path = stage_temp_print_pdf(&prepared.pdf_bytes)?;
            let spec = build_os_print_dialog_spec(
                PrintPlatform::current(),
                &tmp_path.to_string_lossy(),
                cfg,
            );
            let mut cmd = std::process::Command::new(&spec.program);
            cmd.args(&spec.args);
            for (k, v) in &spec.env {
                cmd.env(k, v);
            }
            cmd.spawn().map_err(|err| {
                let _ = std::fs::remove_file(&tmp_path);
                Error::InvalidPdf(format!(
                    "could not launch system print dialog ({}): {:?}",
                    spec.program,
                    err.kind()
                ))
            })?;
            Ok(prepared)
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn write_print_pdf_verified(out_path: &Path, pdf_bytes: &[u8], limits: Limits) -> Result<()> {
    // Verify the serialized PDF bytes BEFORE touching or replacing out_path.
    let reopened = Document::open(pdf_bytes.to_vec(), limits)?;
    if reopened.page_count() == 0 {
        return Err(Error::InvalidPdf(
            "verified print-to-file PDF had zero pages".to_string(),
        ));
    }
    crate::writer::write_atomic(out_path, pdf_bytes).map_err(|err| {
        Error::InvalidPdf(format!(
            "failed to write print-to-file PDF ({:?})",
            err.kind()
        ))
    })?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn stage_temp_print_pdf(pdf_bytes: &[u8]) -> Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static PRINT_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = PRINT_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join("wathaeq-print-spool");
    std::fs::create_dir_all(&dir).map_err(|e| {
        Error::InvalidPdf(format!(
            "could not create print spool directory ({:?})",
            e.kind()
        ))
    })?;
    let path = dir.join(format!("wathaeq-print-{pid}-{seq}.pdf"));
    crate::writer::write_atomic(&path, pdf_bytes).map_err(|e| {
        Error::InvalidPdf(format!(
            "could not write temporary print PDF ({:?})",
            e.kind()
        ))
    })?;
    Ok(path)
}
