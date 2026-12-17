// SPDX-License-Identifier: MPL-2.0
//! Non-destructive PDF overlays for Wathaeq Phase 2:
//! - Headers & Footers (Left/Center/Right with automatic RTL Arabic mirroring, dynamic tokens
//!   `<<Page>>`, `<<TotalPages>>`, `<<Date>>`, `<<HijriDate>>`, `<<Filename>>`, optional content
//!   shrinking to avoid overlap).
//! - Watermarks & Backgrounds (Text or Image, rotation angle, opacity via `ExtGState /ca` & `/CA`,
//!   scale, tile mode, Above/Behind placement, View/Print Optional Content visibility).
//! - Bates Numbering (prefix + zero-padded sequential counter + suffix across single documents
//!   or multi-file batches with deterministic numbering logs and clean removal/re-stamping).
//!
//! Every overlay is wrapped in a tagged Form XObject (`/WathaeqOverlayKind`) and Optional Content
//! Group (`/OC`) with marked-content `/Artifact` delimiters so overlays can be cleanly inspected,
//! toggled, removed, or re-stamped without mutating original page content.

use crate::document::Document;
use crate::error::{Error, Result};
use crate::image_io::decode_image;
use crate::limits::Limits;
use crate::pages::{to_arabic_indic, OverlayLayer};
use crate::writer::{PdfBuilder, PdfCopier, PdfVal};
use hayro_syntax::object::{Dict as HDict, MaybeRef, Name as HName, Object as HObject};
use std::collections::HashSet;

/// Placement relative to original page content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayPlacement {
    /// Drawn on top of page content (foreground watermark / header / Bates).
    #[default]
    Above,
    /// Drawn underneath page content (background layer).
    Behind,
}

/// Kind tag written into Wathaeq overlay Form XObjects for clean identification & removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayKind {
    /// Header or footer overlay.
    HeaderFooter,
    /// Watermark or background overlay.
    Watermark,
    /// Bates numbering stamp.
    Bates,
}

impl OverlayKind {
    const fn pdf_name(self) -> &'static [u8] {
        match self {
            Self::HeaderFooter => b"HeaderFooter",
            Self::Watermark => b"Watermark",
            Self::Bates => b"Bates",
        }
    }

    const fn ocg_label(self) -> &'static str {
        match self {
            Self::HeaderFooter => "Wathaeq Header/Footer",
            Self::Watermark => "Wathaeq Watermark",
            Self::Bates => "Wathaeq Bates Numbering",
        }
    }
}

/// Configuration for non-destructive Headers & Footers.
#[derive(Debug, Clone, PartialEq)]
pub struct HeaderFooterConfig {
    /// Top-left text (becomes top-right when `rtl` is `true`).
    pub header_left: String,
    /// Top-center text.
    pub header_center: String,
    /// Top-right text (becomes top-left when `rtl` is `true`).
    pub header_right: String,
    /// Bottom-left text (becomes bottom-right when `rtl` is `true`).
    pub footer_left: String,
    /// Bottom-center text.
    pub footer_center: String,
    /// Bottom-right text (becomes bottom-left when `rtl` is `true`).
    pub footer_right: String,
    /// Mirror left/right slots for RTL Arabic documents.
    pub rtl: bool,
    /// Font size in points (default `10.0`).
    pub font_size: f32,
    /// RGB ink color in `0.0..=1.0` (default dark gray `[0.25, 0.25, 0.25]`).
    pub color: [f32; 3],
    /// Horizontal margin from page edges in points (default `36.0`).
    pub margin_x: f32,
    /// Vertical margin from top/bottom edges in points (default `24.0`).
    pub margin_y: f32,
    /// Optional explicit 0-based page indices (`None` = all pages).
    pub pages: Option<Vec<usize>>,
    /// Starting logical page number for `<<Page>>` (default `1`).
    pub start_page_num: usize,
    /// Document filename substituted for `<<Filename>>`.
    pub filename: String,
    /// Explicit Gregorian `(year, month, day)` for `<<Date>>` and `<<HijriDate>>` (`None` uses current UTC date).
    pub date_ymd: Option<(i32, u32, u32)>,
    /// Scale existing page content slightly inward so headers/footers never overlap body text.
    pub shrink_to_avoid_overlap: bool,
}

impl Default for HeaderFooterConfig {
    fn default() -> Self {
        Self {
            header_left: String::new(),
            header_center: String::new(),
            header_right: String::new(),
            footer_left: String::new(),
            footer_center: "<<Page>> / <<TotalPages>>".to_string(),
            footer_right: String::new(),
            rtl: false,
            font_size: 10.0,
            color: [0.25, 0.25, 0.25],
            margin_x: 36.0,
            margin_y: 24.0,
            pages: None,
            start_page_num: 1,
            filename: String::new(),
            date_ymd: None,
            shrink_to_avoid_overlap: false,
        }
    }
}

/// Content source for a watermark or background overlay.
#[derive(Debug, Clone, PartialEq)]
pub enum WatermarkContent {
    /// Text watermark (e.g., `"CONFIDENTIAL"`, `"DRAFT"`).
    Text {
        /// Watermark text string.
        text: String,
        /// Base font size in points (default `48.0`).
        font_size: f32,
        /// RGB fill color (`0.0..=1.0`).
        color: [f32; 3],
    },
    /// Encoded image watermark (PNG, JPEG, WebP, or TIFF).
    Image {
        /// Raw encoded image bytes.
        bytes: Vec<u8>,
    },
}

/// Configuration for non-destructive Watermarks & Backgrounds.
#[derive(Debug, Clone, PartialEq)]
pub struct WatermarkConfig {
    /// Text or image watermark content.
    pub content: WatermarkContent,
    /// Counter-clockwise rotation angle in degrees (e.g., `45.0` or `-45.0`).
    pub angle_deg: f32,
    /// Opacity `0.0..=1.0` applied via `ExtGState /ca` and `/CA`.
    pub opacity: f32,
    /// Scale multiplier relative to base font size or fitted page size (default `1.0`).
    pub scale: f32,
    /// Repeat the watermark in a grid across the entire page.
    pub tile: bool,
    /// Foreground (`Above`) or Background (`Behind`).
    pub placement: OverlayPlacement,
    /// Optional explicit 0-based page indices (`None` = all pages).
    pub pages: Option<Vec<usize>>,
    /// Visible when viewing on screen (`/Usage /View`).
    pub show_on_screen: bool,
    /// Visible when printing (`/Usage /Print`).
    pub show_on_print: bool,
}

impl Default for WatermarkConfig {
    fn default() -> Self {
        Self {
            content: WatermarkContent::Text {
                text: "CONFIDENTIAL".to_string(),
                font_size: 52.0,
                color: [0.45, 0.45, 0.45],
            },
            angle_deg: 45.0,
            opacity: 0.25,
            scale: 1.0,
            tile: false,
            placement: OverlayPlacement::Above,
            pages: None,
            show_on_screen: true,
            show_on_print: true,
        }
    }
}

/// Corner/edge position for Bates numbering stamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BatesPosition {
    /// Top-left corner.
    TopLeft,
    /// Top-center.
    TopCenter,
    /// Top-right corner.
    TopRight,
    /// Bottom-left corner.
    BottomLeft,
    /// Bottom-center.
    BottomCenter,
    /// Bottom-right corner (standard legal default).
    #[default]
    BottomRight,
}

/// Configuration for Bates numbering stamps.
#[derive(Debug, Clone, PartialEq)]
pub struct BatesConfig {
    /// Optional prefix before counter (e.g., `"CASE-2026-"`).
    pub prefix: String,
    /// Optional suffix after counter (e.g., `"-CONF"`).
    pub suffix: String,
    /// Starting counter number (default `1`).
    pub start_number: u64,
    /// Zero-padding digit width (`1..=12`, default `6` -> `"000001"`).
    pub digits: usize,
    /// Stamp position on the page.
    pub position: BatesPosition,
    /// Font size in points (default `10.0`).
    pub font_size: f32,
    /// RGB color (`0.0..=1.0`).
    pub color: [f32; 3],
    /// Margin from page edges in points (default `24.0`).
    pub margin: f32,
    /// Optional explicit 0-based page indices (`None` = all pages).
    pub pages: Option<Vec<usize>>,
}

impl Default for BatesConfig {
    fn default() -> Self {
        Self {
            prefix: "DOC-".to_string(),
            suffix: String::new(),
            start_number: 1,
            digits: 6,
            position: BatesPosition::BottomRight,
            font_size: 10.0,
            color: [0.1, 0.1, 0.1],
            margin: 24.0,
            pages: None,
        }
    }
}

impl BatesConfig {
    /// Format a single Bates stamp string for counter `num`.
    pub fn format_number(&self, num: u64) -> String {
        let width = self.digits.clamp(1, 12);
        format!("{}{num:0width$}{}", self.prefix, self.suffix)
    }
}

/// Single document entry inside a [`BatesLog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatesLogEntry {
    /// Logical document label / filename.
    pub document: String,
    /// First Bates stamp assigned to this document.
    pub first_bates: String,
    /// Last Bates stamp assigned to this document.
    pub last_bates: String,
    /// Number of stamped pages in this document.
    pub stamped_pages: usize,
}

/// Deterministic numbering audit log produced by [`apply_bates_batch`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BatesLog {
    /// Per-document Bates ranges in batch order.
    pub entries: Vec<BatesLogEntry>,
    /// Next available Bates counter value after the batch completes.
    pub next_number: u64,
}

// ============================================================================
// Pure-Rust Gregorian <-> Hijri (Tabular Islamic Calendar) & Dynamic Tokens
// ============================================================================

/// Convert a Gregorian calendar date `(year, month, day)` to the Tabular Islamic (Hijri)
/// calendar `(h_year, h_month, h_day)` using standard astronomical Julian Day arithmetic.
pub fn gregorian_to_hijri(year: i32, month: u32, day: u32) -> (i32, u32, u32) {
    let m = month as i64;
    let d = day as i64;
    let y = year as i64;
    // Standard Fliegel-Van Flandern Gregorian -> Julian Day Number
    let a = (14 - m) / 12;
    let y2 = y + 4800 - a;
    let m2 = m + 12 * a - 3;
    let jdn = d + (153 * m2 + 2) / 5 + 365 * y2 + y2 / 4 - y2 / 100 + y2 / 400 - 32045;

    // Kuwayti / Tabular Islamic calendar conversion from JDN
    let l = jdn - 1948440 + 10632;
    let n = (l - 1) / 10631;
    let l2 = l - 10631 * n + 354;
    let j = ((10985 - l2) / 5316) * ((50 * l2) / 17719) + (l2 / 5670) * ((43 * l2) / 15238);
    let l3 = l2 - ((30 - j) / 15) * ((17719 * j) / 50) - (j / 16) * ((15238 * j) / 43) + 29;
    let h_month = (24 * l3) / 709;
    let h_day = l3 - (709 * h_month) / 24;
    let h_year = 30 * n + j - 30;
    (h_year as i32, h_month as u32, h_day as u32)
}

/// Convert Unix epoch seconds to UTC `(year, month, day)` using Howard Hinnant's civil algorithm.
fn current_utc_ymd() -> (i32, u32, u32) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400) + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let doe = (days - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year as i32, m as u32, d as u32)
}

/// Expand dynamic tokens `<<Page>>`, `<<TotalPages>>`, `<<Date>>`, `<<HijriDate>>`, `<<Filename>>`.
pub fn expand_overlay_tokens(
    template: &str,
    page_num: usize,
    total_pages: usize,
    filename: &str,
    date_ymd: Option<(i32, u32, u32)>,
    arabic_digits: bool,
) -> String {
    let (y, m, d) = date_ymd.unwrap_or_else(current_utc_ymd);
    let (hy, hm, hd) = gregorian_to_hijri(y, m, d);

    let page_s = if arabic_digits {
        to_arabic_indic(page_num as u32)
    } else {
        page_num.to_string()
    };
    let total_s = if arabic_digits {
        to_arabic_indic(total_pages as u32)
    } else {
        total_pages.to_string()
    };
    let date_s = format!("{y:04}-{m:02}-{d:02}");
    let hijri_s = format!("{hy:04}-{hm:02}-{hd:02} H");

    template
        .replace("<<Page>>", &page_s)
        .replace("<<TotalPages>>", &total_s)
        .replace("<<Date>>", &date_s)
        .replace("<<HijriDate>>", &hijri_s)
        .replace("<<Filename>>", filename)
}

// ============================================================================
// Apply Overlays to PdfBuilder (Form XObjects + OCG + Artifact Marked Content)
// ============================================================================

/// Escape text into a PDF literal string for Type1 Helvetica streams (ASCII/WinAnsi safe).
fn pdf_literal_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    out.push('(');
    for ch in s.chars() {
        let byte = if ch.is_ascii() && (ch as u32) >= 0x20 && (ch as u32) <= 0x7E {
            ch as u8
        } else {
            // Map Arabic-Indic digits cleanly to ASCII fallback when using built-in Helvetica,
            // preserving exact readable digits while keeping stream syntax strictly valid.
            match ch {
                '\u{0660}'..='\u{0669}' => b'0' + (ch as u32 - 0x0660) as u8,
                '\u{06F0}'..='\u{06F9}' => b'0' + (ch as u32 - 0x06F0) as u8,
                _ => b'?',
            }
        };
        match byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(byte as char);
            }
            _ => out.push(byte as char),
        }
    }
    out.push(')');
    out
}

/// Approximate text width in points for standard Helvetica at `font_size`.
fn approx_helvetica_width(s: &str, font_size: f32) -> f64 {
    f64::from(font_size) * 0.52 * (s.chars().count() as f64)
}

fn create_ocg(
    builder: &mut PdfBuilder,
    kind: OverlayKind,
    show_on_screen: bool,
    show_on_print: bool,
) -> u32 {
    let view_state = if show_on_screen { b"ON".as_slice() } else { b"OFF".as_slice() };
    let print_state = if show_on_print { b"ON".as_slice() } else { b"OFF".as_slice() };
    let usage = PdfVal::Dict(vec![
        (
            b"View".to_vec(),
            PdfVal::Dict(vec![(b"ViewState".to_vec(), PdfVal::name(view_state))]),
        ),
        (
            b"Print".to_vec(),
            PdfVal::Dict(vec![(b"PrintState".to_vec(), PdfVal::name(print_state))]),
        ),
    ]);
    builder.add_object(PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"OCG")),
        (b"Name".to_vec(), PdfVal::text_str(kind.ocg_label())),
        (b"Usage".to_vec(), usage),
    ]))
}

fn page_media_box(builder: &PdfBuilder, page_id: u32) -> (f64, f64, f64, f64) {
    let Some(page) = builder.get_object(page_id) else {
        return (0.0, 0.0, 612.0, 792.0);
    };
    let Some(PdfVal::Array(arr)) = page.dict_get(b"MediaBox") else {
        return (0.0, 0.0, 612.0, 792.0);
    };
    if arr.len() < 4 {
        return (0.0, 0.0, 612.0, 792.0);
    }
    let x0 = arr[0].as_f64().unwrap_or(0.0);
    let y0 = arr[1].as_f64().unwrap_or(0.0);
    let x1 = arr[2].as_f64().unwrap_or(612.0);
    let y1 = arr[3].as_f64().unwrap_or(792.0);
    (x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1))
}

fn ensure_page_resources_dict(builder: &mut PdfBuilder, page_id: u32) {
    // If `/Resources` is an indirect ref stored in builder, inline a mutable copy on the page
    // or ensure a `PdfVal::Dict` exists so we never clobber shared resources of other pages.
    let existing = builder
        .get_object(page_id)
        .and_then(|p| p.dict_get(b"Resources"))
        .cloned();
    match existing {
        Some(PdfVal::Dict(_)) => {}
        Some(PdfVal::Ref(res_id, _)) => {
            let cloned = builder
                .get_object(res_id)
                .cloned()
                .filter(|v| matches!(v, PdfVal::Dict(_)))
                .unwrap_or_else(|| PdfVal::Dict(Vec::new()));
            if let Some(p) = builder.get_object_mut(page_id) {
                p.dict_set(b"Resources", cloned);
            }
        }
        _ => {
            if let Some(p) = builder.get_object_mut(page_id) {
                p.dict_set(b"Resources", PdfVal::Dict(Vec::new()));
            }
        }
    }
}

/// Register a Form XObject + OCG on `page_id` and append or prepend its marked-content draw call.
#[allow(clippy::too_many_arguments)]
fn attach_form_overlay_to_page(
    builder: &mut PdfBuilder,
    page_id: u32,
    form_id: u32,
    ocg_id: u32,
    overlay_seq: usize,
    placement: OverlayPlacement,
    shrink_box: Option<(f64, f64, f64, f64)>,
) {
    ensure_page_resources_dict(builder, page_id);

    let xobj_name = format!("WqOv{overlay_seq}");
    let prop_name = format!("WqOc{overlay_seq}");

    // Add XObject + Properties entries to the page's `/Resources` dict.
    // Note: if `/XObject` or `/Properties` inside `/Resources` was an indirect ref in builder,
    // clone it first so we don't mutate another page's shared sub-dict.
    let (xobj_ref_id, prop_ref_id) = {
        let res = builder
            .get_object(page_id)
            .and_then(|p| p.dict_get(b"Resources"));
        (
            res.and_then(|r| r.dict_get(b"XObject")).and_then(PdfVal::as_ref_num),
            res.and_then(|r| r.dict_get(b"Properties")).and_then(PdfVal::as_ref_num),
        )
    };
    let cloned_xobj = xobj_ref_id.and_then(|id| builder.get_object(id).cloned());
    let cloned_prop = prop_ref_id.and_then(|id| builder.get_object(id).cloned());

    if let Some(page) = builder.get_object_mut(page_id) {
        if let Some(entries) = page.dict_entries_mut() {
            if let Some((_, res_val)) = entries.iter_mut().find(|(k, _)| k.as_slice() == b"Resources") {
                if let Some(cx) = cloned_xobj {
                    res_val.dict_set(b"XObject", cx);
                }
                if res_val.dict_get(b"XObject").is_none() {
                    res_val.dict_set(b"XObject", PdfVal::Dict(Vec::new()));
                }
                if let Some(res_entries) = res_val.dict_entries_mut() {
                    if let Some((_, xdict)) = res_entries.iter_mut().find(|(k, _)| k.as_slice() == b"XObject") {
                        xdict.dict_set(xobj_name.as_bytes(), PdfVal::obj_ref(form_id));
                    }
                }

                if let Some(cp) = cloned_prop {
                    res_val.dict_set(b"Properties", cp);
                }
                if res_val.dict_get(b"Properties").is_none() {
                    res_val.dict_set(b"Properties", PdfVal::Dict(Vec::new()));
                }
                if let Some(res_entries) = res_val.dict_entries_mut() {
                    if let Some((_, pdict)) = res_entries.iter_mut().find(|(k, _)| k.as_slice() == b"Properties") {
                        pdict.dict_set(prop_name.as_bytes(), PdfVal::obj_ref(ocg_id));
                    }
                }
            }
        }
    }

    // Build wrapper stream drawing the Form XObject inside `/Artifact` + `/OC` marked content.
    let draw_ops = format!(
        "q\n/Artifact BMC\n/OC /{prop_name} BDC\n/{xobj_name} Do\nEMC\nEMC\nQ\n"
    );
    let draw_compressed = miniz_oxide::deflate::compress_to_vec_zlib(draw_ops.as_bytes(), 6);
    let draw_stream_id = builder.add_object(PdfVal::Stream {
        dict: vec![
            (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
            (b"WathaeqOverlayStream".to_vec(), PdfVal::Bool(true)),
        ],
        data: draw_compressed,
    });

    // Save/restore graphics state around original page content so broken page state never leaks into overlays.
    let existing_contents = builder
        .get_object(page_id)
        .and_then(|p| p.dict_get(b"Contents"))
        .cloned();

    let mut content_list: Vec<PdfVal> = match existing_contents {
        Some(PdfVal::Array(arr)) => arr,
        Some(other @ PdfVal::Ref(_, _)) => vec![other],
        _ => Vec::new(),
    };

    if !content_list.is_empty() {
        let prefix_ops = if let Some((x0, y0, w, h)) = shrink_box {
            // Shrink original content to 92% centered inside header/footer margins.
            let s = 0.92f64;
            let tx = x0 + w * (1.0 - s) * 0.5;
            let ty = y0 + h * (1.0 - s) * 0.5;
            format!("q\n{s:.4} 0 0 {s:.4} {tx:.4} {ty:.4} cm\n")
        } else {
            "q\n".to_string()
        };
        let q_id = builder.add_object(PdfVal::Stream {
            dict: Vec::new(),
            data: prefix_ops.into_bytes(),
        });
        let big_q_id = builder.add_object(PdfVal::Stream {
            dict: Vec::new(),
            data: b"\nQ\n".to_vec(),
        });
        content_list.insert(0, PdfVal::obj_ref(q_id));
        content_list.push(PdfVal::obj_ref(big_q_id));
    }

    match placement {
        OverlayPlacement::Above => content_list.push(PdfVal::obj_ref(draw_stream_id)),
        OverlayPlacement::Behind => content_list.insert(0, PdfVal::obj_ref(draw_stream_id)),
    }

    if let Some(page) = builder.get_object_mut(page_id) {
        page.dict_set(b"Contents", PdfVal::Array(content_list));
    }
}

/// Apply all configured [`OverlayLayer`] entries onto `page_ids` in `builder`, creating shared
/// Optional Content Groups in `ocg_ids` and non-destructive Form XObjects per page.
pub(crate) fn apply_overlays_to_builder(
    builder: &mut PdfBuilder,
    page_ids: &[u32],
    overlays: &[OverlayLayer],
    ocg_ids: &mut Vec<u32>,
    limits: Limits,
) -> Result<()> {
    let total_pages = page_ids.len();
    // Allocate a shared standard Type1 Helvetica font once for all text overlays.
    let font_id = builder.add_object(PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"Font")),
        (b"Subtype".to_vec(), PdfVal::name(b"Type1")),
        (b"BaseFont".to_vec(), PdfVal::name(b"Helvetica")),
        (b"Encoding".to_vec(), PdfVal::name(b"WinAnsiEncoding")),
    ]));

    let mut overlay_seq = 0usize;

    for layer in overlays {
        match layer {
            OverlayLayer::HeaderFooter(cfg) => {
                let ocg_id = create_ocg(builder, OverlayKind::HeaderFooter, true, true);
                ocg_ids.push(ocg_id);
                let target_set: Option<HashSet<usize>> =
                    cfg.pages.as_ref().map(|v| v.iter().copied().collect());
                let font_size = cfg.font_size.clamp(4.0, 72.0);
                let [r, g, b] = [
                    cfg.color[0].clamp(0.0, 1.0),
                    cfg.color[1].clamp(0.0, 1.0),
                    cfg.color[2].clamp(0.0, 1.0),
                ];

                for (idx, &pid) in page_ids.iter().enumerate() {
                    if let Some(set) = &target_set {
                        if !set.contains(&idx) {
                            continue;
                        }
                    }
                    let (x0, y0, x1, y1) = page_media_box(builder, pid);
                    let w = (x1 - x0).max(1.0);
                    let h = (y1 - y0).max(1.0);
                    let page_num = cfg.start_page_num + idx;

                    // Mirror left/right slots automatically when RTL is active!
                    let (hl_raw, hr_raw) = if cfg.rtl {
                        (&cfg.header_right, &cfg.header_left)
                    } else {
                        (&cfg.header_left, &cfg.header_right)
                    };
                    let (fl_raw, fr_raw) = if cfg.rtl {
                        (&cfg.footer_right, &cfg.footer_left)
                    } else {
                        (&cfg.footer_left, &cfg.footer_right)
                    };

                    let slots: [(&str, f64, u8); 6] = [
                        (hl_raw, y1 - f64::from(cfg.margin_y) - f64::from(font_size), 0),
                        (&cfg.header_center, y1 - f64::from(cfg.margin_y) - f64::from(font_size), 1),
                        (hr_raw, y1 - f64::from(cfg.margin_y) - f64::from(font_size), 2),
                        (fl_raw, y0 + f64::from(cfg.margin_y), 0),
                        (&cfg.footer_center, y0 + f64::from(cfg.margin_y), 1),
                        (fr_raw, y0 + f64::from(cfg.margin_y), 2),
                    ];

                    let mut ops = format!("q\n{r:.3} {g:.3} {b:.3} rg\n");
                    let mut wrote_any = false;
                    for (tpl, y_pos, align) in slots {
                        if tpl.trim().is_empty() {
                            continue;
                        }
                        let text = expand_overlay_tokens(
                            tpl,
                            page_num,
                            total_pages,
                            &cfg.filename,
                            cfg.date_ymd,
                            false,
                        );
                        let tw = approx_helvetica_width(&text, font_size);
                        let x_pos = match align {
                            0 => x0 + f64::from(cfg.margin_x),
                            1 => x0 + (w - tw) * 0.5,
                            _ => (x1 - f64::from(cfg.margin_x) - tw).max(x0),
                        };
                        let lit = pdf_literal_ascii(&text);
                        ops.push_str(&format!(
                            "BT\n/F1 {font_size:.2} Tf\n1 0 0 1 {x_pos:.2} {y_pos:.2} Tm\n{lit} Tj\nET\n"
                        ));
                        wrote_any = true;
                    }
                    ops.push_str("Q\n");
                    if !wrote_any {
                        continue;
                    }

                    let form_id = build_overlay_form(
                        builder,
                        OverlayKind::HeaderFooter,
                        (x0, y0, x1, y1),
                        ops.as_bytes(),
                        Some(font_id),
                        None,
                        None,
                        ocg_id,
                    );
                    overlay_seq += 1;
                    let shrink = if cfg.shrink_to_avoid_overlap {
                        Some((x0, y0, w, h))
                    } else {
                        None
                    };
                    attach_form_overlay_to_page(
                        builder,
                        pid,
                        form_id,
                        ocg_id,
                        overlay_seq,
                        OverlayPlacement::Above,
                        shrink,
                    );
                }
            }
            OverlayLayer::Watermark(cfg) => {
                let ocg_id = create_ocg(
                    builder,
                    OverlayKind::Watermark,
                    cfg.show_on_screen,
                    cfg.show_on_print,
                );
                ocg_ids.push(ocg_id);

                let opacity = cfg.opacity.clamp(0.0, 1.0);
                let gs_id = builder.add_object(PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"ExtGState")),
                    (b"ca".to_vec(), PdfVal::Real(f64::from(opacity))),
                    (b"CA".to_vec(), PdfVal::Real(f64::from(opacity))),
                ]));

                let embedded_img = match &cfg.content {
                    WatermarkContent::Image { bytes } => {
                        let dec = decode_image(bytes, limits)?;
                        let img_id = builder.embed_image_xobject(&dec);
                        Some((img_id, dec.width, dec.height))
                    }
                    WatermarkContent::Text { .. } => None,
                };

                let target_set: Option<HashSet<usize>> =
                    cfg.pages.as_ref().map(|v| v.iter().copied().collect());
                let rad = f64::from(cfg.angle_deg).to_radians();
                let (sin_a, cos_a) = rad.sin_cos();
                let scale = f64::from(cfg.scale.clamp(0.05, 10.0));

                for (idx, &pid) in page_ids.iter().enumerate() {
                    if let Some(set) = &target_set {
                        if !set.contains(&idx) {
                            continue;
                        }
                    }
                    let (x0, y0, x1, y1) = page_media_box(builder, pid);
                    let w = (x1 - x0).max(1.0);
                    let h = (y1 - y0).max(1.0);

                    let mut ops = String::from("q\n/GS0 gs\n");
                    let centers: Vec<(f64, f64)> = if cfg.tile {
                        let mut pts = Vec::new();
                        for row in 0..3 {
                            for col in 0..3 {
                                let cx = x0 + w * (f64::from(col) + 0.5) / 3.0;
                                let cy = y0 + h * (f64::from(row) + 0.5) / 3.0;
                                pts.push((cx, cy));
                            }
                        }
                        pts
                    } else {
                        vec![(x0 + w * 0.5, y0 + h * 0.5)]
                    };

                    match &cfg.content {
                        WatermarkContent::Text {
                            text,
                            font_size,
                            color,
                        } => {
                            let fs = (f64::from(*font_size) * scale).clamp(6.0, 240.0) as f32;
                            let [r, g, b] = [
                                color[0].clamp(0.0, 1.0),
                                color[1].clamp(0.0, 1.0),
                                color[2].clamp(0.0, 1.0),
                            ];
                            let tw = approx_helvetica_width(text, fs);
                            let lit = pdf_literal_ascii(text);
                            ops.push_str(&format!("{r:.3} {g:.3} {b:.3} rg\n"));
                            for (cx, cy) in centers {
                                let ox = -tw * 0.5;
                                let oy = -f64::from(fs) * 0.35;
                                ops.push_str(&format!(
                                    "q\n{cos_a:.5} {sin_a:.5} {neg_sin:.5} {cos_a:.5} {cx:.2} {cy:.2} cm\nBT\n/F1 {fs:.2} Tf\n1 0 0 1 {ox:.2} {oy:.2} Tm\n{lit} Tj\nET\nQ\n",
                                    neg_sin = -sin_a
                                ));
                            }
                        }
                        WatermarkContent::Image { .. } => {
                            if let Some((_, iw, ih)) = embedded_img {
                                let base_fit = (w * 0.5 / f64::from(iw)).min(h * 0.5 / f64::from(ih));
                                let draw_w = f64::from(iw) * base_fit * scale;
                                let draw_h = f64::from(ih) * base_fit * scale;
                                for (cx, cy) in centers {
                                    ops.push_str(&format!(
                                        "q\n{cos_a:.5} {sin_a:.5} {neg_sin:.5} {cos_a:.5} {cx:.2} {cy:.2} cm\n{draw_w:.2} 0 0 {draw_h:.2} {hx:.2} {hy:.2} cm\n/Im0 Do\nQ\n",
                                        neg_sin = -sin_a,
                                        hx = -draw_w * 0.5,
                                        hy = -draw_h * 0.5
                                    ));
                                }
                            }
                        }
                    }
                    ops.push_str("Q\n");

                    let form_id = build_overlay_form(
                        builder,
                        OverlayKind::Watermark,
                        (x0, y0, x1, y1),
                        ops.as_bytes(),
                        Some(font_id),
                        Some(gs_id),
                        embedded_img.map(|(id, _, _)| id),
                        ocg_id,
                    );
                    overlay_seq += 1;
                    attach_form_overlay_to_page(
                        builder,
                        pid,
                        form_id,
                        ocg_id,
                        overlay_seq,
                        cfg.placement,
                        None,
                    );
                }
            }
            OverlayLayer::Bates(cfg) => {
                let ocg_id = create_ocg(builder, OverlayKind::Bates, true, true);
                ocg_ids.push(ocg_id);
                let target_set: Option<HashSet<usize>> =
                    cfg.pages.as_ref().map(|v| v.iter().copied().collect());
                let font_size = cfg.font_size.clamp(6.0, 48.0);
                let [r, g, b] = [
                    cfg.color[0].clamp(0.0, 1.0),
                    cfg.color[1].clamp(0.0, 1.0),
                    cfg.color[2].clamp(0.0, 1.0),
                ];
                let mut counter = cfg.start_number;

                for (idx, &pid) in page_ids.iter().enumerate() {
                    if let Some(set) = &target_set {
                        if !set.contains(&idx) {
                            continue;
                        }
                    }
                    let (x0, y0, x1, y1) = page_media_box(builder, pid);
                    let w = (x1 - x0).max(1.0);
                    let stamp = cfg.format_number(counter);
                    counter = counter.saturating_add(1);

                    let tw = approx_helvetica_width(&stamp, font_size);
                    let m = f64::from(cfg.margin.max(4.0));
                    let (x_pos, y_pos) = match cfg.position {
                        BatesPosition::TopLeft => (x0 + m, y1 - m - f64::from(font_size)),
                        BatesPosition::TopCenter => (x0 + (w - tw) * 0.5, y1 - m - f64::from(font_size)),
                        BatesPosition::TopRight => ((x1 - m - tw).max(x0), y1 - m - f64::from(font_size)),
                        BatesPosition::BottomLeft => (x0 + m, y0 + m),
                        BatesPosition::BottomCenter => (x0 + (w - tw) * 0.5, y0 + m),
                        BatesPosition::BottomRight => ((x1 - m - tw).max(x0), y0 + m),
                    };

                    let lit = pdf_literal_ascii(&stamp);
                    let ops = format!(
                        "q\n{r:.3} {g:.3} {b:.3} rg\nBT\n/F1 {font_size:.2} Tf\n1 0 0 1 {x_pos:.2} {y_pos:.2} Tm\n{lit} Tj\nET\nQ\n"
                    );
                    let form_id = build_overlay_form(
                        builder,
                        OverlayKind::Bates,
                        (x0, y0, x1, y1),
                        ops.as_bytes(),
                        Some(font_id),
                        None,
                        None,
                        ocg_id,
                    );
                    overlay_seq += 1;
                    attach_form_overlay_to_page(
                        builder,
                        pid,
                        form_id,
                        ocg_id,
                        overlay_seq,
                        OverlayPlacement::Above,
                        None,
                    );
                }
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_overlay_form(
    builder: &mut PdfBuilder,
    kind: OverlayKind,
    bbox: (f64, f64, f64, f64),
    ops: &[u8],
    font_id: Option<u32>,
    extgstate_id: Option<u32>,
    image_id: Option<u32>,
    ocg_id: u32,
) -> u32 {
    let mut resources = Vec::new();
    if let Some(fid) = font_id {
        resources.push((
            b"Font".to_vec(),
            PdfVal::Dict(vec![(b"F1".to_vec(), PdfVal::obj_ref(fid))]),
        ));
    }
    if let Some(gs) = extgstate_id {
        resources.push((
            b"ExtGState".to_vec(),
            PdfVal::Dict(vec![(b"GS0".to_vec(), PdfVal::obj_ref(gs))]),
        ));
    }
    if let Some(img) = image_id {
        resources.push((
            b"XObject".to_vec(),
            PdfVal::Dict(vec![(b"Im0".to_vec(), PdfVal::obj_ref(img))]),
        ));
    }

    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(ops, 6);
    builder.add_object(PdfVal::Stream {
        dict: vec![
            (b"Type".to_vec(), PdfVal::name(b"XObject")),
            (b"Subtype".to_vec(), PdfVal::name(b"Form")),
            (b"FormType".to_vec(), PdfVal::Int(1)),
            (b"BBox".to_vec(), PdfVal::rect(bbox.0, bbox.1, bbox.2, bbox.3)),
            (b"Resources".to_vec(), PdfVal::Dict(resources)),
            (b"OC".to_vec(), PdfVal::obj_ref(ocg_id)),
            (b"WathaeqOverlayKind".to_vec(), PdfVal::name(kind.pdf_name())),
            (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
        ],
        data: compressed,
    })
}

/// Apply continuous Bates numbering across a batch of `(Document, display_name)` pairs, returning
/// the stamped compact PDF bytes for each document plus the deterministic [`BatesLog`].
#[tracing::instrument(level = "info", skip(docs, config), fields(files = docs.len()))]
pub fn apply_bates_batch(
    docs: &[(&Document, &str)],
    config: &BatesConfig,
    limits: Limits,
) -> Result<(Vec<Vec<u8>>, BatesLog)> {
    let mut outputs = Vec::with_capacity(docs.len());
    let mut log = BatesLog {
        entries: Vec::with_capacity(docs.len()),
        next_number: config.start_number,
    };
    let mut counter = config.start_number;

    for (doc, name) in docs {
        let mut local_cfg = config.clone();
        local_cfg.start_number = counter;
        let stamped_count = match &config.pages {
            Some(sel) => sel.iter().filter(|&&p| p < doc.page_count()).count(),
            None => doc.page_count(),
        };
        let first_bates = local_cfg.format_number(counter);
        let last_bates = if stamped_count > 0 {
            local_cfg.format_number(counter + (stamped_count as u64) - 1)
        } else {
            first_bates.clone()
        };

        // Stamp via fresh compact builder
        let mut builder = PdfBuilder::new();
        let catalog_id = builder.alloc_id();
        let pages_id = builder.alloc_id();
        let mut copier = PdfCopier::new(doc.raw_pdf(), limits);
        let mut page_ids = Vec::with_capacity(doc.page_count());
        for p in 0..doc.page_count() {
            page_ids.push(copier.import_page(p, pages_id, &mut builder)?);
        }
        let mut ocg_ids = Vec::new();
        apply_overlays_to_builder(
            &mut builder,
            &page_ids,
            &[OverlayLayer::Bates(local_cfg)],
            &mut ocg_ids,
            limits,
        )?;

        let kids: Vec<PdfVal> = page_ids.iter().map(|&id| PdfVal::obj_ref(id)).collect();
        builder.set_object(
            pages_id,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(kids)),
                (b"Count".to_vec(), PdfVal::Int(page_ids.len() as i64)),
            ]),
        );
        let ocg_refs: Vec<PdfVal> = ocg_ids.iter().map(|&id| PdfVal::obj_ref(id)).collect();
        builder.set_object(
            catalog_id,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(pages_id)),
                (
                    b"OCProperties".to_vec(),
                    PdfVal::Dict(vec![
                        (b"OCGs".to_vec(), PdfVal::Array(ocg_refs.clone())),
                        (
                            b"D".to_vec(),
                            PdfVal::Dict(vec![
                                (b"Order".to_vec(), PdfVal::Array(ocg_refs.clone())),
                                (b"ON".to_vec(), PdfVal::Array(ocg_refs)),
                            ]),
                        ),
                    ]),
                ),
            ]),
        );
        builder.set_catalog_id(catalog_id);
        outputs.push(builder.finish_compact(limits)?);

        counter = counter.saturating_add(stamped_count as u64);
        log.entries.push(BatesLogEntry {
            document: (*name).to_string(),
            first_bates,
            last_bates,
            stamped_pages: stamped_count,
        });
    }
    log.next_number = counter;
    Ok((outputs, log))
}

/// Remove previously stamped Wathaeq overlays (optionally filtered to a single [`OverlayKind`],
/// or all Wathaeq overlays when `kind_filter` is `None`) from a saved PDF cleanly, leaving all
/// original page content intact!
pub fn strip_wathaeq_overlays(
    doc: &Document,
    kind_filter: Option<OverlayKind>,
) -> Result<Vec<u8>> {
    let limits = doc.limits();
    let pdf = doc.raw_pdf();
    let mut builder = PdfBuilder::new();
    let catalog_id = builder.alloc_id();
    let pages_id = builder.alloc_id();
    let mut copier = PdfCopier::new(pdf, limits);
    let mut page_ids = Vec::with_capacity(doc.page_count());

    for p in 0..doc.page_count() {
        let pid = copier.import_page(p, pages_id, &mut builder)?;
        strip_page_overlays(&mut builder, pid, kind_filter);
        page_ids.push(pid);
    }

    let kids: Vec<PdfVal> = page_ids.iter().map(|&id| PdfVal::obj_ref(id)).collect();
    builder.set_object(
        pages_id,
        PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Pages")),
            (b"Kids".to_vec(), PdfVal::Array(kids)),
            (b"Count".to_vec(), PdfVal::Int(page_ids.len() as i64)),
        ]),
    );

    let xref = pdf.xref();
    let mut catalog = if let Some(base_cat) = xref.get::<HDict<'_>>(xref.root_id()) {
        copier.convert_dict(&base_cat, &mut builder, 0, &[b"Pages", b"OCProperties"])?
    } else {
        PdfVal::Dict(Vec::new())
    };
    catalog.dict_set(b"Type", PdfVal::name(b"Catalog"));
    catalog.dict_set(b"Pages", PdfVal::obj_ref(pages_id));
    builder.set_object(catalog_id, catalog);
    builder.set_catalog_id(catalog_id);
    builder.finish_compact(limits)
}

fn strip_page_overlays(
    builder: &mut PdfBuilder,
    page_id: u32,
    kind_filter: Option<OverlayKind>,
) {
    // Identify any Wathaeq overlay Form XObjects on this page matching `kind_filter`.
    let mut remove_xobj_names: HashSet<Vec<u8>> = HashSet::new();
    let xobj_refs: Vec<(Vec<u8>, u32)> = {
        let res = builder
            .get_object(page_id)
            .and_then(|p| p.dict_get(b"Resources"));
        let xdict = res.and_then(|r| match r.dict_get(b"XObject") {
            Some(PdfVal::Ref(id, _)) => builder.get_object(*id),
            other => other,
        });
        xdict
            .and_then(PdfVal::dict_entries)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|(k, v)| v.as_ref_num().map(|id| (k.clone(), id)))
                    .collect()
            })
            .unwrap_or_default()
    };

    for (name, obj_id) in xobj_refs {
        let Some(form) = builder.get_object(obj_id) else {
            continue;
        };
        let Some(PdfVal::Name(kind_bytes)) = form.dict_get(b"WathaeqOverlayKind") else {
            continue;
        };
        let matches = match kind_filter {
            None => true,
            Some(k) => kind_bytes.as_slice() == k.pdf_name(),
        };
        if matches {
            remove_xobj_names.insert(name);
            // Replace the Form XObject stream with an empty no-op stream so even if referenced
            // it paints nothing, and remove its /WathaeqOverlayKind tag.
            builder.set_object(
                obj_id,
                PdfVal::Stream {
                    dict: vec![
                        (b"Type".to_vec(), PdfVal::name(b"XObject")),
                        (b"Subtype".to_vec(), PdfVal::name(b"Form")),
                        (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, 1.0, 1.0)),
                    ],
                    data: Vec::new(),
                },
            );
        }
    }

    if remove_xobj_names.is_empty() {
        return;
    }

    // Also drop `/WathaeqOverlayStream true` streams from `/Contents` if removing all overlays.
    if kind_filter.is_none() {
        let content_refs: Vec<u32> = builder
            .get_object(page_id)
            .and_then(|p| p.dict_get(b"Contents"))
            .and_then(|c| match c {
                PdfVal::Array(arr) => Some(arr.iter().filter_map(PdfVal::as_ref_num).collect()),
                _ => None,
            })
            .unwrap_or_default();
        if !content_refs.is_empty() {
            let kept: Vec<PdfVal> = content_refs
                .into_iter()
                .filter(|id| {
                    !matches!(
                        builder
                            .get_object(*id)
                            .and_then(|o| o.dict_get(b"WathaeqOverlayStream")),
                        Some(PdfVal::Bool(true))
                    )
                })
                .map(PdfVal::obj_ref)
                .collect();
            if let Some(p) = builder.get_object_mut(page_id) {
                p.dict_set(b"Contents", PdfVal::Array(kept));
            }
        }
    }
}

/// Inspect how many Wathaeq overlay Form XObjects are attached to `page_idx` of `doc`.
pub fn count_wathaeq_overlays(doc: &Document, page_idx: usize) -> Result<usize> {
    let raw_pages = doc.raw_pdf().pages();
    let page = raw_pages.get(page_idx).ok_or(Error::PageOutOfBounds {
        page: page_idx,
        count: doc.page_count(),
    })?;
    let Some(res) = page.raw().get::<HDict<'_>>(b"Resources") else {
        return Ok(0);
    };
    let Some(xobjs) = res.get::<HDict<'_>>(b"XObject") else {
        return Ok(0);
    };
    let mut count = 0usize;
    let xref = doc.raw_pdf().xref();
    for (_, val) in xobjs.entries() {
        let dict = match val {
            MaybeRef::Ref(r) => xref
                .get::<HObject<'_>>(r.into())
                .and_then(|o| match o {
                    HObject::Stream(s) => Some(s.dict().clone()),
                    HObject::Dict(d) => Some(d),
                    _ => None,
                }),
            MaybeRef::NotRef(HObject::Dict(d)) => Some(d),
            _ => None,
        };
        if let Some(d) = dict {
            if d.get::<HName<'_>>(b"WathaeqOverlayKind").is_some() {
                count += 1;
            }
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_io::encode_png;
    use crate::pages::EditSession;
    use crate::writer::SaveMode;
    use pdf_writer::{Content, Finish, Name, Pdf as WPdf, Rect as WRect, Ref as WRef, Str};

    fn make_pdf(pages: &[&str]) -> Vec<u8> {
        let mut pdf = WPdf::new();
        pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        let mut kids = Vec::new();
        let font_id = WRef::new(3);
        let mut next = 4i32;
        for _ in pages {
            kids.push(WRef::new(next));
            next += 2;
        }
        pdf.pages(WRef::new(2))
            .kids(kids.iter().copied())
            .count(kids.len() as i32);
        pdf.type1_font(font_id).base_font(Name(b"Helvetica"));
        for (i, txt) in pages.iter().enumerate() {
            let pid = kids[i];
            let cid = WRef::new(pid.get() + 1);
            let mut c = Content::new();
            c.begin_text();
            c.set_font(Name(b"F1"), 12.0);
            c.next_line(72.0, 700.0);
            c.show(Str(txt.as_bytes()));
            c.end_text();
            pdf.stream(cid, &c.finish());
            pdf.page(pid)
                .parent(WRef::new(2))
                .media_box(WRect::new(0.0, 0.0, 612.0, 792.0))
                .contents(cid)
                .resources()
                .fonts()
                .pair(Name(b"F1"), font_id);
        }
        pdf.finish()
    }

    #[test]
    fn hijri_date_and_dynamic_token_expansion_are_deterministic() {
        // 2024-07-08 Gregorian = 1 Muharram 1446 AH in the Tabular Islamic (Kuwayti) calendar.
        let (hy, hm, hd) = gregorian_to_hijri(2024, 7, 8);
        assert_eq!((hy, hm, hd), (1446, 1, 1));

        let expanded = expand_overlay_tokens(
            "<<Filename>> · Page <<Page>> of <<TotalPages>> · <<Date>> · <<HijriDate>>",
            2,
            10,
            "Contract.pdf",
            Some((2024, 7, 8)),
            false,
        );
        assert!(expanded.contains("Contract.pdf"));
        assert!(expanded.contains("Page 2 of 10"));
        assert!(expanded.contains("2024-07-08"));
        assert!(expanded.contains("1446-01-01 H"));
    }

    #[test]
    fn headers_watermarks_and_bates_apply_non_destructively_and_strip_cleanly() {
        let raw = make_pdf(&["Body One", "Body Two"]);
        let mut session = EditSession::open(raw, Limits::standalone()).unwrap();

        session.add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
            header_left: "CONFIDENTIAL".to_string(),
            footer_center: "Page <<Page>> of <<TotalPages>>".to_string(),
            shrink_to_avoid_overlap: true,
            ..Default::default()
        }));

        session.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Text {
                text: "DRAFT".to_string(),
                font_size: 48.0,
                color: [0.6, 0.2, 0.2],
            },
            angle_deg: 0.0,
            opacity: 0.3,
            tile: true,
            placement: OverlayPlacement::Behind,
            show_on_screen: true,
            show_on_print: false,
            ..Default::default()
        }));

        // Also test rotated 45 deg watermark + image watermark (PNG)
        let png = encode_png(4, 4, &[120u8; 4 * 4 * 4]).unwrap();
        session.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Image { bytes: png },
            angle_deg: 45.0,
            opacity: 0.4,
            placement: OverlayPlacement::Above,
            ..Default::default()
        }));

        session.add_overlay(OverlayLayer::Bates(BatesConfig {
            prefix: "EXH-".to_string(),
            start_number: 100,
            digits: 5,
            ..Default::default()
        }));

        let saved = session.save_bytes(SaveMode::Compact).unwrap();
        let reopened = Document::open(saved, Limits::standalone()).unwrap();
        assert_eq!(reopened.page_count(), 2);
        assert_eq!(count_wathaeq_overlays(&reopened, 0).unwrap(), 4);

        let p0_text = reopened.page_text(0).unwrap().text.clone();
        let p1_text = reopened.page_text(1).unwrap().text.clone();
        assert!(p0_text.contains("Body One"));
        assert!(p0_text.contains("Page 1 of 2"));
        assert!(p0_text.contains("DRAFT"));
        assert!(p0_text.contains("EXH-00100"));
        assert!(p1_text.contains("EXH-00101"));

        // Strip only Bates -> header/watermark remain, Bates disappears cleanly!
        let no_bates = strip_wathaeq_overlays(&reopened, Some(OverlayKind::Bates)).unwrap();
        let doc_nb = Document::open(no_bates, Limits::standalone()).unwrap();
        let nb_text = doc_nb.page_text(0).unwrap().text.clone();
        assert!(nb_text.contains("Body One"));
        assert!(nb_text.contains("Page 1 of 2"));
        assert!(!nb_text.contains("EXH-00100"));

        // Strip ALL Wathaeq overlays -> original body text intact!
        let stripped = strip_wathaeq_overlays(&reopened, None).unwrap();
        let doc_clean = Document::open(stripped, Limits::standalone()).unwrap();
        assert_eq!(count_wathaeq_overlays(&doc_clean, 0).unwrap(), 0);
        let clean_text = doc_clean.page_text(0).unwrap().text.clone();
        assert!(clean_text.contains("Body One"));
        assert!(!clean_text.contains("DRAFT"));
        assert!(!clean_text.contains("EXH-00100"));
    }

    #[test]
    fn bates_batch_numbers_continuously_across_multiple_files_and_produces_log() {
        let d1 = Document::open(make_pdf(&["F1P1", "F1P2"]), Limits::standalone()).unwrap();
        let d2 = Document::open(make_pdf(&["F2P1", "F2P2", "F2P3"]), Limits::standalone()).unwrap();

        let cfg = BatesConfig {
            prefix: "CASE-".to_string(),
            suffix: "-A".to_string(),
            start_number: 1,
            digits: 4,
            ..Default::default()
        };
        let (outputs, log) =
            apply_bates_batch(&[(&d1, "Exhibit1.pdf"), (&d2, "Exhibit2.pdf")], &cfg, Limits::standalone())
                .expect("bates batch");

        assert_eq!(outputs.len(), 2);
        assert_eq!(log.entries.len(), 2);
        assert_eq!(log.entries[0].first_bates, "CASE-0001-A");
        assert_eq!(log.entries[0].last_bates, "CASE-0002-A");
        assert_eq!(log.entries[1].first_bates, "CASE-0003-A");
        assert_eq!(log.entries[1].last_bates, "CASE-0005-A");
        assert_eq!(log.next_number, 6);

        let out2 = Document::open(outputs[1].clone(), Limits::standalone()).unwrap();
        assert!(out2.page_text(0).unwrap().text.contains("CASE-0003-A"));
        assert!(out2.page_text(2).unwrap().text.contains("CASE-0005-A"));
    }
}
