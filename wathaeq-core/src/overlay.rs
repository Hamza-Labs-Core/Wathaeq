// SPDX-License-Identifier: MPL-2.0
//! Non-destructive PDF overlays for Wathaeq Phase 2:
//! - Headers & Footers (Left/Center/Right with automatic RTL Arabic mirroring, dynamic tokens
//!   `<<Page>>`, `<<TotalPages>>`, `<<Date>>`, `<<HijriDate>>`, `<<Filename>>`, Arabic-Indic
//!   numerals, Unicode/Arabic shaping, optional custom TrueType font embedding, and measured
//!   content shrinking inside CropBox/Rotation).
//! - Watermarks & Backgrounds (Text, Raster Image, PDF Page Form XObject, or SVG vector paths,
//!   rotation angle, opacity via `ExtGState /ca` & `/CA`, scale, tile mode, Above/Behind
//!   placement, View/Print Optional Content visibility with `/AS` usage applications).
//! - Bates Numbering (prefix + zero-padded sequential counter + suffix across single documents
//!   or multi-file batches with deterministic numbering logs and full document preservation).
//!
//! Every overlay object (Form XObject, OCG, draw wrapper stream, and shrink wrapper stream) is
//! tagged with `/WathaeqOverlayKind` and wrapped in `/Artifact` + `/OC` marked content so
//! overlays can be cleanly inspected, toggled, stripped (globally or per-kind), or re-stamped
//! across repeated incremental/compact saves without corrupting existing resources or layers.

use crate::document::Document;
use crate::error::{Error, Result};
use crate::image_io::decode_image;
use crate::limits::Limits;
use crate::pages::{apply_overlays_compact_preserving, to_arabic_indic, OverlayLayer};
use crate::writer::{
    convert_maybe_ref_preserving, inspect_pdf_base_xref, PdfBuilder, PdfCopier, PdfVal,
};
use hayro_syntax::object::{
    Dict as HDict, MaybeRef, Name as HName, Object as HObject, ObjectIdentifier,
};
use hayro_syntax::xref::XRef;
use std::collections::{BTreeSet, HashMap, HashSet};
use unicode_bidi::{BidiInfo, Level};

/// Placement relative to original page content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayPlacement {
    /// Drawn on top of page content (foreground watermark / header / Bates).
    #[default]
    Above,
    /// Drawn underneath page content (background layer).
    Behind,
}

/// Kind tag written into Wathaeq overlay Form XObjects, OCGs, and wrapper streams for clean
/// identification & layer-selective removal.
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

/// Metadata for an Optional Content Group created during overlay application.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CreatedOcg {
    pub id: u32,
    pub show_on_screen: bool,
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
    /// Mirror left/right slots and use Arabic-Indic page numerals when `true`.
    pub rtl: bool,
    /// Font size in points (default `10.0`).
    pub font_size: f32,
    /// RGB ink color in `0.0..=1.0` (default dark gray `[0.25, 0.25, 0.25]`).
    pub color: [f32; 3],
    /// Horizontal margin from visible page edges in points (default `36.0`).
    pub margin_x: f32,
    /// Vertical margin from visible top/bottom edges in points (default `24.0`).
    pub margin_y: f32,
    /// Optional explicit 0-based page indices (`None` = all pages).
    pub pages: Option<Vec<usize>>,
    /// Starting logical page number for `<<Page>>` (default `1`).
    pub start_page_num: usize,
    /// Document filename substituted for `<<Filename>>`.
    pub filename: String,
    /// Explicit Gregorian `(year, month, day)` for `<<Date>>` and `<<HijriDate>>` (`None` uses current UTC date).
    pub date_ymd: Option<(i32, u32, u32)>,
    /// Scale existing page content inward by the measured header/footer band height so body text never overlaps.
    pub shrink_to_avoid_overlap: bool,
    /// Optional TrueType (`.ttf`) font bytes embedded as a `/Type0` Identity-H Unicode font.
    pub font_bytes: Option<Vec<u8>>,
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
            font_bytes: None,
        }
    }
}

/// Content source for a watermark or background overlay.
#[derive(Debug, Clone, PartialEq)]
pub enum WatermarkContent {
    /// Text watermark (e.g., `"CONFIDENTIAL"`, `"سري للغاية"`).
    Text {
        /// Watermark text string (supports full Unicode & Arabic).
        text: String,
        /// Base font size in points (default `48.0`).
        font_size: f32,
        /// RGB fill color (`0.0..=1.0`).
        color: [f32; 3],
    },
    /// Encoded raster image watermark (PNG, JPEG, WebP, or TIFF).
    Image {
        /// Raw encoded image bytes.
        bytes: Vec<u8>,
    },
    /// Vector watermark imported directly from a page of another PDF as a Form XObject.
    PdfPage {
        /// Raw PDF file bytes.
        bytes: Vec<u8>,
        /// Zero-based page index inside the watermark PDF (default `0`).
        page_index: usize,
    },
    /// Vector SVG watermark rendered natively as PDF path operators inside the Form XObject.
    Svg {
        /// Raw UTF-8 SVG document bytes.
        bytes: Vec<u8>,
    },
}

/// Configuration for non-destructive Watermarks & Backgrounds.
#[derive(Debug, Clone, PartialEq)]
pub struct WatermarkConfig {
    /// Text, image, PDF page, or SVG watermark content.
    pub content: WatermarkContent,
    /// Counter-clockwise rotation angle in degrees (e.g., `45.0` or `-45.0`).
    pub angle_deg: f32,
    /// Opacity `0.0..=1.0` applied via `ExtGState /ca` and `/CA`.
    pub opacity: f32,
    /// Scale multiplier relative to base font size or fitted page size (default `1.0`).
    pub scale: f32,
    /// Repeat the watermark in a grid across the entire visible page.
    pub tile: bool,
    /// Foreground (`Above`) or Background (`Behind`).
    pub placement: OverlayPlacement,
    /// Optional explicit 0-based page indices (`None` = all pages).
    pub pages: Option<Vec<usize>>,
    /// Visible when viewing on screen (`/Usage /View` + `/D /ON` vs `/D /OFF`).
    pub show_on_screen: bool,
    /// Visible when printing (`/Usage /Print` + `/D /AS`).
    pub show_on_print: bool,
    /// Optional TrueType (`.ttf`) font bytes embedded for text watermarks.
    pub font_bytes: Option<Vec<u8>>,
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
            font_bytes: None,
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
    /// Stamp position on the visible page.
    pub position: BatesPosition,
    /// Font size in points (default `10.0`).
    pub font_size: f32,
    /// RGB color (`0.0..=1.0`).
    pub color: [f32; 3],
    /// Margin from visible page edges in points (default `24.0`).
    pub margin: f32,
    /// Optional explicit 0-based page indices (`None` = all pages).
    pub pages: Option<Vec<usize>>,
    /// Optional TrueType (`.ttf`) font bytes embedded for Bates stamps.
    pub font_bytes: Option<Vec<u8>>,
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
            font_bytes: None,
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
// Unicode / Arabic Contextual Shaping, BiDi Visual Reordering & Font Emission
// ============================================================================

/// Standard Helvetica AFM advance widths in 1/1000 em for printable ASCII `0x20..=0x7E`.
const HELVETICA_WIDTHS: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278,
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556,
    1015, 667, 667, 722, 722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722, 778,
    667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 278, 278, 278, 469, 556,
    333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500, 222, 833, 556, 556,
    556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584,
];

fn is_pure_ascii_printable(s: &str) -> bool {
    s.bytes().all(|b| (0x20..=0x7E).contains(&b))
}

fn helvetica_text_width(s: &str, font_size: f32) -> f64 {
    let units: u64 = s
        .chars()
        .map(|ch| {
            let code = ch as u32;
            if (0x20..=0x7E).contains(&code) {
                u64::from(HELVETICA_WIDTHS[(code - 0x20) as usize])
            } else {
                556
            }
        })
        .sum();
    (units as f64 / 1000.0) * f64::from(font_size)
}

fn pdf_literal_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    out.push('(');
    for b in s.bytes() {
        let byte = if (0x20..=0x7E).contains(&b) { b } else { b' ' };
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

/// Arabic contextual joining table `(isolated, final, initial, medial)` for `U+0621..=U+064A`.
/// `0` indicates that form does not exist (non-left-joining letters have `initial = 0, medial = 0`).
fn arabic_forms(ch: char) -> Option<(u16, u16, u16, u16)> {
    Some(match ch {
        '\u{0621}' => (0xFE80, 0, 0, 0),
        '\u{0622}' => (0xFE81, 0xFE82, 0, 0),
        '\u{0623}' => (0xFE83, 0xFE84, 0, 0),
        '\u{0624}' => (0xFE85, 0xFE86, 0, 0),
        '\u{0625}' => (0xFE87, 0xFE88, 0, 0),
        '\u{0626}' => (0xFE89, 0xFE8A, 0xFE8B, 0xFE8C),
        '\u{0627}' => (0xFE8D, 0xFE8E, 0, 0),
        '\u{0628}' => (0xFE8F, 0xFE90, 0xFE91, 0xFE92),
        '\u{0629}' => (0xFE93, 0xFE94, 0, 0),
        '\u{062A}' => (0xFE95, 0xFE96, 0xFE97, 0xFE98),
        '\u{062B}' => (0xFE99, 0xFE9A, 0xFE9B, 0xFE9C),
        '\u{062C}' => (0xFE9D, 0xFE9E, 0xFE9F, 0xFEA0),
        '\u{062D}' => (0xFEA1, 0xFEA2, 0xFEA3, 0xFEA4),
        '\u{062E}' => (0xFEA5, 0xFEA6, 0xFEA7, 0xFEA8),
        '\u{062F}' => (0xFEA9, 0xFEAA, 0, 0),
        '\u{0630}' => (0xFEAB, 0xFEAC, 0, 0),
        '\u{0631}' => (0xFEAD, 0xFEAE, 0, 0),
        '\u{0632}' => (0xFEAF, 0xFEB0, 0, 0),
        '\u{0633}' => (0xFEB1, 0xFEB2, 0xFEB3, 0xFEB4),
        '\u{0634}' => (0xFEB5, 0xFEB6, 0xFEB7, 0xFEB8),
        '\u{0635}' => (0xFEB9, 0xFEBA, 0xFEBB, 0xFEBC),
        '\u{0636}' => (0xFEBD, 0xFEBE, 0xFEBF, 0xFEC0),
        '\u{0637}' => (0xFEC1, 0xFEC2, 0xFEC3, 0xFEC4),
        '\u{0638}' => (0xFEC5, 0xFEC6, 0xFEC7, 0xFEC8),
        '\u{0639}' => (0xFEC9, 0xFECA, 0xFECB, 0xFECC),
        '\u{063A}' => (0xFECD, 0xFECE, 0xFECF, 0xFED0),
        '\u{0640}' => (0x0640, 0x0640, 0x0640, 0x0640), // Tatweel
        '\u{0641}' => (0xFED1, 0xFED2, 0xFED3, 0xFED4),
        '\u{0642}' => (0xFED5, 0xFED6, 0xFED7, 0xFED8),
        '\u{0643}' => (0xFED9, 0xFEDA, 0xFEDB, 0xFEDC),
        '\u{0644}' => (0xFEDD, 0xFEDE, 0xFEDF, 0xFEE0),
        '\u{0645}' => (0xFEE1, 0xFEE2, 0xFEE3, 0xFEE4),
        '\u{0646}' => (0xFEE5, 0xFEE6, 0xFEE7, 0xFEE8),
        '\u{0647}' => (0xFEE9, 0xFEEA, 0xFEEB, 0xFEEC),
        '\u{0648}' => (0xFEED, 0xFEEE, 0, 0),
        '\u{0649}' => (0xFEEF, 0xFEF0, 0, 0),
        '\u{064A}' => (0xFEF1, 0xFEF2, 0xFEF3, 0xFEF4),
        _ => return None,
    })
}

fn is_arabic_transparent(ch: char) -> bool {
    matches!(ch as u32, 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06ED)
}

/// Apply Arabic contextual shaping (including Lam-Alef ligatures) returning `(visual_char, logical_unicode_str)` pairs,
/// then reorder visually left-to-right using UAX #9 (`unicode-bidi`).
fn shape_and_reorder_visual(text: &str, rtl_hint: bool) -> Vec<(char, String)> {
    let chars: Vec<char> = text.chars().collect();
    let mut shaped_logical: Vec<(char, String)> = Vec::with_capacity(chars.len());
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        // Lam-Alef ligatures
        if ch == '\u{0644}' && i + 1 < chars.len() {
            let next = chars[i + 1];
            let lig = match next {
                '\u{0622}' => Some((0xFEF5u16, 0xFEF6u16)),
                '\u{0623}' => Some((0xFEF7u16, 0xFEF8u16)),
                '\u{0625}' => Some((0xFEF9u16, 0xFEFAu16)),
                '\u{0627}' => Some((0xFEFBu16, 0xFEFCu16)),
                _ => None,
            };
            if let Some((iso, fin)) = lig {
                let prev_joins_left = chars[..i]
                    .iter()
                    .rev()
                    .find(|&&c| !is_arabic_transparent(c))
                    .and_then(|&c| arabic_forms(c))
                    .is_some_and(|(_, _, init, _)| init != 0);
                let form_code = if prev_joins_left { fin } else { iso };
                let form_ch = char::from_u32(u32::from(form_code)).unwrap_or(ch);
                let mut logical = String::new();
                logical.push(ch);
                logical.push(next);
                shaped_logical.push((form_ch, logical));
                i += 2;
                continue;
            }
        }
        if let Some((iso, fin, init, med)) = arabic_forms(ch) {
            let prev_joins_left = chars[..i]
                .iter()
                .rev()
                .find(|&&c| !is_arabic_transparent(c))
                .and_then(|&c| arabic_forms(c))
                .is_some_and(|(_, _, p_init, _)| p_init != 0);
            let next_joins_right = chars[i + 1..]
                .iter()
                .find(|&&c| !is_arabic_transparent(c))
                .and_then(|&c| arabic_forms(c))
                .is_some_and(|(_, n_fin, _, _)| n_fin != 0);
            let code = match (prev_joins_left, next_joins_right) {
                (true, true) if med != 0 => med,
                (true, _) if fin != 0 => fin,
                (false, true) if init != 0 => init,
                _ => iso,
            };
            let form_ch = char::from_u32(u32::from(code)).unwrap_or(ch);
            shaped_logical.push((form_ch, ch.to_string()));
        } else {
            shaped_logical.push((ch, ch.to_string()));
        }
        i += 1;
    }

    // Reorder visually using `unicode-bidi` on the shaped string.
    let shaped_str: String = shaped_logical.iter().map(|(c, _)| *c).collect();
    let has_rtl = shaped_str
        .chars()
        .any(|c| matches!(c as u32, 0x0590..=0x08FF | 0xFB1D..=0xFEFC));
    let base_level = if rtl_hint || has_rtl {
        Some(Level::rtl())
    } else {
        Some(Level::ltr())
    };
    let bidi = BidiInfo::new(&shaped_str, base_level);
    let Some(para) = bidi.paragraphs.first() else {
        return shaped_logical;
    };
    let line = para.range.clone();
    let (_, runs) = bidi.visual_runs(para, line);

    // Map byte offsets in `shaped_str` back to indices in `shaped_logical`.
    let byte_to_idx: HashMap<usize, usize> = shaped_str
        .char_indices()
        .enumerate()
        .map(|(idx, (b, _))| (b, idx))
        .collect();

    let mut visual = Vec::with_capacity(shaped_logical.len());
    for run in runs {
        let mut run_indices: Vec<usize> = shaped_str[run.clone()]
            .char_indices()
            .filter_map(|(rel_b, _)| byte_to_idx.get(&(run.start + rel_b)).copied())
            .collect();
        // Reverse character order inside RTL runs.
        if let Some(first_b) = shaped_str[run.clone()]
            .char_indices()
            .next()
            .map(|(b, _)| run.start + b)
        {
            if bidi.levels[first_b].is_rtl() {
                run_indices.reverse();
            }
        }
        for idx in run_indices {
            visual.push(shaped_logical[idx].clone());
        }
    }
    if visual.is_empty() {
        shaped_logical
    } else {
        visual
    }
}

/// Build a valid PDF `/ToUnicode` CMap stream mapping 1-byte or 2-byte glyph codes to UTF-16BE.
fn build_tounicode_cmap(mappings: &[(u16, String)], two_byte: bool) -> PdfVal {
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n\
         12 dict begin\n\
         begincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Wathaeq-UCS def\n\
         /CMapType 2 def\n\
         1 begincodespacerange\n",
    );
    if two_byte {
        cmap.push_str("<0000> <FFFF>\n");
    } else {
        cmap.push_str("<00> <FF>\n");
    }
    cmap.push_str("endcodespacerange\n");

    for chunk in mappings.chunks(100) {
        cmap.push_str(&format!("{} beginbfchar\n", chunk.len()));
        for (code, uni) in chunk {
            let mut hex_u16 = String::new();
            for unit in uni.encode_utf16() {
                hex_u16.push_str(&format!("{unit:04X}"));
            }
            if two_byte {
                cmap.push_str(&format!("<{code:04X}> <{hex_u16}>\n"));
            } else {
                cmap.push_str(&format!("<{:02X}> <{hex_u16}>\n", *code as u8));
            }
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(cmap.as_bytes(), 6);
    PdfVal::Stream {
        dict: vec![(b"Filter".to_vec(), PdfVal::name(b"FlateDecode"))],
        data: compressed,
    }
}

/// Vector stroke glyph generator for built-in Type3 Unicode / Arabic / Arabic-Indic fallback fonts.
/// Coordinates are in 1000-unit em space (`FontMatrix [0.001 0 0 0.001 0 0]`).
fn type3_glyph_ops_and_width(ch: char) -> (u16, Vec<u8>) {
    let code = ch as u32;
    let width: u16 = if ch == ' ' {
        280
    } else if (0x20..=0x7E).contains(&code) {
        HELVETICA_WIDTHS[(code - 0x20) as usize]
    } else if (0x0660..=0x0669).contains(&code) || (0x06F0..=0x06F9).contains(&code) {
        560
    } else if matches!(code, 0x0627 | 0xFE8D | 0xFE8E | 0x0622..=0x0625 | 0xFE81..=0xFE88) {
        320
    } else {
        580
    };

    // Clean, recognizable vector stroke paths for Arabic-Indic digits `٠-٩`, common punctuation,
    // Latin characters, and Arabic letter forms so rendered pages show crisp visible ink!
    let path: &str = match ch {
        ' ' => "",
        // Arabic-Indic digits ٠..٩ (and Eastern Arabic-Indic ۰..۹)
        '\u{0660}' | '\u{06F0}' => "230 330 100 100 re f",
        '\u{0661}' | '\u{06F1}' => "280 80 m 280 680 l S",
        '\u{0662}' | '\u{06F2}' => "140 660 m 280 660 l 280 80 l S",
        '\u{0663}' | '\u{06F3}' => "110 660 m 190 560 l 270 660 l 350 560 l 430 660 l 430 80 l S",
        '\u{0664}' | '\u{06F4}' => "400 660 m 200 580 l 380 460 l 180 340 l 400 120 l S",
        '\u{0665}' | '\u{06F5}' => "280 620 m 440 420 l 280 120 l 120 420 l h S",
        '\u{0666}' | '\u{06F6}' => "420 660 m 240 660 l 240 80 l S",
        '\u{0667}' | '\u{06F7}' => "120 660 m 280 100 l 440 660 l S",
        '\u{0668}' | '\u{06F8}' => "120 100 m 280 660 l 440 100 l S",
        '\u{0669}' | '\u{06F9}' => "400 440 m 220 440 l 220 640 l 400 640 l 400 80 l S",
        '/' => "100 80 m 400 680 l S",
        '-' | '\u{2013}' | '\u{2014}' => "80 360 m 420 360 l S",
        '.' => "110 90 70 70 re f",
        ':' => "110 90 70 70 re f 110 420 70 70 re f",
        '0' => "120 100 320 560 re S",
        '1' => "280 100 m 280 660 l S",
        '2' => "120 640 m 440 640 l 440 380 l 120 380 l 120 100 l 440 100 l S",
        '3' => "120 640 m 440 640 l 440 100 l 120 100 l 160 370 m 440 370 l S",
        '4' => "120 660 m 120 360 l 440 360 l 440 660 m 440 100 l S",
        '5' => "440 640 m 120 640 l 120 380 l 440 380 l 440 100 l 120 100 l S",
        '6' => "440 640 m 120 640 l 120 100 l 440 100 l 440 380 l 120 380 l S",
        '7' => "120 640 m 440 640 l 240 100 l S",
        '8' => "120 100 320 270 re S 120 370 320 270 re S",
        '9' => "440 380 m 120 380 l 120 640 l 440 640 l 440 100 l 120 100 l S",
        // Arabic Alef forms
        '\u{0627}' | '\u{FE8D}' | '\u{FE8E}' | '\u{0622}'..='\u{0625}' | '\u{FE81}'..='\u{FE88}' => {
            "160 120 m 160 680 l S"
        }
        // Arabic Lam / Lam-Alef forms
        '\u{0644}' | '\u{FEDD}'..='\u{FEE0}' | '\u{FEF5}'..='\u{FEFC}' => {
            "120 200 m 420 200 l 420 680 l S"
        }
        // General Arabic letters & presentation forms: crisp connected calligraphic baseline stroke
        c if matches!(c as u32, 0x0600..=0x06FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF) => {
            "60 220 m 520 220 l 480 420 l 180 420 l S"
        }
        // Other printable glyphs: clean geometric stroke outline within advance box
        _ => "80 120 m 80 620 l 440 620 l 440 120 l S",
    };

    let ops = if path.is_empty() {
        format!("{width} 0 d0\n")
    } else {
        format!("{width} 0 0 0 {width} 760 d1\n64 w 1 J 1 j\n{path}\n")
    };
    (width, ops.into_bytes())
}

/// Pure-Rust minimal TrueType (`ttf`) metric & cmap extractor for embedding user-supplied Unicode
/// fonts as `/Type0 /Identity-H` + `/CIDFontType2` + `/FontFile2`.
struct ParsedTtf {
    units_per_em: u16,
    ascender: i16,
    descender: i16,
    bbox: [i16; 4],
    cmap: HashMap<u32, u16>,
    advance_widths: Vec<u16>,
    last_advance: u16,
}

impl ParsedTtf {
    fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < 12 {
            return Err(Error::InvalidPdf("TrueType font data too short".to_string()));
        }
        let sfnt = &data[0..4];
        if sfnt != [0x00, 0x01, 0x00, 0x00] && sfnt != b"true" {
            return Err(Error::InvalidPdf(
                "custom overlay font must be a TrueType (.ttf) sfnt file".to_string(),
            ));
        }
        let num_tables = u16::from_be_bytes([data[4], data[5]]) as usize;
        if data.len() < 12 + num_tables * 16 {
            return Err(Error::InvalidPdf("truncated TrueType table directory".to_string()));
        }
        let mut tables: HashMap<[u8; 4], &[u8]> = HashMap::new();
        for i in 0..num_tables {
            let rec = 12 + i * 16;
            let tag = [data[rec], data[rec + 1], data[rec + 2], data[rec + 3]];
            let off = u32::from_be_bytes([data[rec + 8], data[rec + 9], data[rec + 10], data[rec + 11]]) as usize;
            let len = u32::from_be_bytes([data[rec + 12], data[rec + 13], data[rec + 14], data[rec + 15]]) as usize;
            let end = off.checked_add(len).filter(|&e| e <= data.len()).ok_or_else(|| {
                Error::InvalidPdf("TrueType table out of bounds".to_string())
            })?;
            tables.insert(tag, &data[off..end]);
        }

        let head = tables.get(b"head").copied().filter(|t| t.len() >= 44)
            .ok_or_else(|| Error::InvalidPdf("TrueType missing valid head table".to_string()))?;
        let units_per_em = u16::from_be_bytes([head[18], head[19]]).max(1);
        let bbox = [
            i16::from_be_bytes([head[36], head[37]]),
            i16::from_be_bytes([head[38], head[39]]),
            i16::from_be_bytes([head[40], head[41]]),
            i16::from_be_bytes([head[42], head[43]]),
        ];

        let hhea = tables.get(b"hhea").copied().filter(|t| t.len() >= 36)
            .ok_or_else(|| Error::InvalidPdf("TrueType missing valid hhea table".to_string()))?;
        let ascender = i16::from_be_bytes([hhea[4], hhea[5]]);
        let descender = i16::from_be_bytes([hhea[6], hhea[7]]);
        let num_hmetrics = u16::from_be_bytes([hhea[34], hhea[35]]) as usize;

        let hmtx = tables.get(b"hmtx").copied()
            .ok_or_else(|| Error::InvalidPdf("TrueType missing hmtx table".to_string()))?;
        let mut advance_widths = Vec::with_capacity(num_hmetrics);
        for i in 0..num_hmetrics {
            let off = i * 4;
            if off + 2 > hmtx.len() {
                break;
            }
            advance_widths.push(u16::from_be_bytes([hmtx[off], hmtx[off + 1]]));
        }
        let last_advance = advance_widths.last().copied().unwrap_or(units_per_em / 2);

        let cmap_tbl = tables.get(b"cmap").copied().filter(|t| t.len() >= 4)
            .ok_or_else(|| Error::InvalidPdf("TrueType missing cmap table".to_string()))?;
        let cmap = parse_ttf_cmap(cmap_tbl)?;

        Ok(Self {
            units_per_em,
            ascender,
            descender,
            bbox,
            cmap,
            advance_widths,
            last_advance,
        })
    }

    fn glyph_id(&self, ch: char) -> u16 {
        self.cmap.get(&(ch as u32)).copied().unwrap_or(0)
    }

    fn glyph_width_1000(&self, gid: u16) -> u16 {
        let raw = self
            .advance_widths
            .get(gid as usize)
            .copied()
            .unwrap_or(self.last_advance);
        ((u32::from(raw) * 1000) / u32::from(self.units_per_em)).min(u32::from(u16::MAX)) as u16
    }
}

fn parse_ttf_cmap(cmap: &[u8]) -> Result<HashMap<u32, u16>> {
    let num_sub = u16::from_be_bytes([cmap[2], cmap[3]]) as usize;
    if cmap.len() < 4 + num_sub * 8 {
        return Err(Error::InvalidPdf("truncated TrueType cmap table".to_string()));
    }
    let mut best_f12: Option<usize> = None;
    let mut best_f4: Option<usize> = None;
    for i in 0..num_sub {
        let rec = 4 + i * 8;
        let platform = u16::from_be_bytes([cmap[rec], cmap[rec + 1]]);
        let encoding = u16::from_be_bytes([cmap[rec + 2], cmap[rec + 3]]);
        let off = u32::from_be_bytes([cmap[rec + 4], cmap[rec + 5], cmap[rec + 6], cmap[rec + 7]]) as usize;
        if off + 2 > cmap.len() {
            continue;
        }
        let fmt = u16::from_be_bytes([cmap[off], cmap[off + 1]]);
        let is_unicode = platform == 0 || (platform == 3 && matches!(encoding, 1 | 10));
        if !is_unicode {
            continue;
        }
        if fmt == 12 {
            best_f12 = Some(off);
        } else if fmt == 4 {
            best_f4 = Some(off);
        }
    }

    let mut map = HashMap::new();
    if let Some(off) = best_f12 {
        if off + 16 <= cmap.len() {
            let num_groups = u32::from_be_bytes([
                cmap[off + 12],
                cmap[off + 13],
                cmap[off + 14],
                cmap[off + 15],
            ]) as usize;
            let mut entries = 0usize;
            for g in 0..num_groups {
                let rec = off + 16 + g * 12;
                if rec + 12 > cmap.len() {
                    break;
                }
                let start = u32::from_be_bytes([cmap[rec], cmap[rec + 1], cmap[rec + 2], cmap[rec + 3]]);
                let end = u32::from_be_bytes([cmap[rec + 4], cmap[rec + 5], cmap[rec + 6], cmap[rec + 7]]);
                let start_gid = u32::from_be_bytes([cmap[rec + 8], cmap[rec + 9], cmap[rec + 10], cmap[rec + 11]]);
                for cp in start..=end {
                    if entries >= 131_072 {
                        break;
                    }
                    let gid = start_gid.saturating_add(cp - start);
                    if let Ok(g16) = u16::try_from(gid) {
                        map.insert(cp, g16);
                    }
                    entries += 1;
                }
            }
            if !map.is_empty() {
                return Ok(map);
            }
        }
    }

    if let Some(off) = best_f4 {
        if off + 14 <= cmap.len() {
            let seg_count = (u16::from_be_bytes([cmap[off + 6], cmap[off + 7]]) / 2) as usize;
            let end_base = off + 14;
            let start_base = end_base + seg_count * 2 + 2;
            let delta_base = start_base + seg_count * 2;
            let range_base = delta_base + seg_count * 2;
            if range_base + seg_count * 2 <= cmap.len() {
                for s in 0..seg_count {
                    let end_c = u16::from_be_bytes([cmap[end_base + s * 2], cmap[end_base + s * 2 + 1]]);
                    let start_c = u16::from_be_bytes([cmap[start_base + s * 2], cmap[start_base + s * 2 + 1]]);
                    let delta = i16::from_be_bytes([cmap[delta_base + s * 2], cmap[delta_base + s * 2 + 1]]);
                    let ro_pos = range_base + s * 2;
                    let range_off = u16::from_be_bytes([cmap[ro_pos], cmap[ro_pos + 1]]) as usize;
                    if start_c == 0xFFFF && end_c == 0xFFFF {
                        break;
                    }
                    for cp in start_c..=end_c {
                        let gid = if range_off == 0 {
                            (i32::from(cp) + i32::from(delta)).rem_euclid(65536) as u16
                        } else {
                            let idx_pos = ro_pos + range_off + usize::from(cp - start_c) * 2;
                            if idx_pos + 2 > cmap.len() {
                                0
                            } else {
                                let raw = u16::from_be_bytes([cmap[idx_pos], cmap[idx_pos + 1]]);
                                if raw == 0 {
                                    0
                                } else {
                                    (i32::from(raw) + i32::from(delta)).rem_euclid(65536) as u16
                                }
                            }
                        };
                        if gid != 0 {
                            map.insert(u32::from(cp), gid);
                        }
                    }
                }
            }
        }
    }

    if map.is_empty() {
        return Err(Error::InvalidPdf(
            "TrueType font contains no supported Unicode cmap (format 4 or 12)".to_string(),
        ));
    }
    Ok(map)
}

/// Prepared text run ready to emit inside a Form XObject stream, along with any extra font
/// resource(s) and accurate advance width in points.
struct PreparedText {
    /// Font resource name inside the Form XObject (`/F1`, `/FU0`, etc.).
    font_name: String,
    /// Font indirect object ID to register in the Form XObject's `/Resources /Font`.
    font_id: u32,
    /// Serialized PDF string token (`(...)` or `<...>`).
    pdf_string_token: String,
    /// Measured advance width in points at `font_size`.
    width_pt: f64,
}

/// Prepare `text` using either:
/// 1. User-supplied TrueType `font_bytes` (`/Type0 /Identity-H` + `/FontFile2` + `/ToUnicode`),
/// 2. Standard `/Type1 /Helvetica` when `text` is pure printable ASCII, or
/// 3. Self-contained Unicode `/Type3` font with Arabic contextual shaping, BiDi visual reordering,
///    vector stroke `/CharProcs`, and an exact `/ToUnicode` CMap so Arabic & Arabic-Indic text
///    never degrades into `?`!
fn prepare_overlay_text(
    builder: &mut PdfBuilder,
    helvetica_id: u32,
    text: &str,
    font_size: f32,
    rtl_hint: bool,
    custom_ttf: Option<&[u8]>,
    font_slot_seq: &mut usize,
) -> Result<PreparedText> {
    if let Some(ttf_bytes) = custom_ttf {
        let parsed = ParsedTtf::parse(ttf_bytes)?;
        let visual = shape_and_reorder_visual(text, rtl_hint);
        let mut hex_str = String::from("<");
        let mut total_units = 0u64;
        let mut used_gids: HashMap<u16, String> = HashMap::new();
        for (vis_ch, logical) in &visual {
            let gid = parsed.glyph_id(*vis_ch);
            hex_str.push_str(&format!("{gid:04X}"));
            total_units += u64::from(parsed.glyph_width_1000(gid));
            used_gids.entry(gid).or_insert_with(|| logical.clone());
        }
        hex_str.push('>');

        let font_file_compressed = miniz_oxide::deflate::compress_to_vec_zlib(ttf_bytes, 6);
        let font_file_id = builder.try_add_object(PdfVal::Stream {
            dict: vec![
                (b"Length1".to_vec(), PdfVal::Int(ttf_bytes.len() as i64)),
                (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
            ],
            data: font_file_compressed,
        })?;
        let scale = 1000.0 / f64::from(parsed.units_per_em);
        let descriptor_id = builder.try_add_object(PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"FontDescriptor")),
            (b"FontName".to_vec(), PdfVal::name(b"WathaeqEmbeddedTTF")),
            (b"Flags".to_vec(), PdfVal::Int(32)),
            (
                b"FontBBox".to_vec(),
                PdfVal::Array(vec![
                    PdfVal::Int((f64::from(parsed.bbox[0]) * scale) as i64),
                    PdfVal::Int((f64::from(parsed.bbox[1]) * scale) as i64),
                    PdfVal::Int((f64::from(parsed.bbox[2]) * scale) as i64),
                    PdfVal::Int((f64::from(parsed.bbox[3]) * scale) as i64),
                ]),
            ),
            (b"ItalicAngle".to_vec(), PdfVal::Int(0)),
            (b"Ascent".to_vec(), PdfVal::Int((f64::from(parsed.ascender) * scale) as i64)),
            (b"Descent".to_vec(), PdfVal::Int((f64::from(parsed.descender) * scale) as i64)),
            (b"CapHeight".to_vec(), PdfVal::Int((f64::from(parsed.ascender) * scale * 0.7) as i64)),
            (b"StemV".to_vec(), PdfVal::Int(80)),
            (b"FontFile2".to_vec(), PdfVal::obj_ref(font_file_id)),
        ]))?;

        let mut w_arr = Vec::new();
        let mut sorted_gids: Vec<(u16, String)> = used_gids.into_iter().collect();
        sorted_gids.sort_by_key(|(g, _)| *g);
        for &(gid, _) in &sorted_gids {
            w_arr.push(PdfVal::Int(i64::from(gid)));
            w_arr.push(PdfVal::Array(vec![PdfVal::Int(i64::from(
                parsed.glyph_width_1000(gid),
            ))]));
        }

        let cid_font_id = builder.try_add_object(PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Font")),
            (b"Subtype".to_vec(), PdfVal::name(b"CIDFontType2")),
            (b"BaseFont".to_vec(), PdfVal::name(b"WathaeqEmbeddedTTF")),
            (
                b"CIDSystemInfo".to_vec(),
                PdfVal::Dict(vec![
                    (b"Registry".to_vec(), PdfVal::Str(b"Adobe".to_vec())),
                    (b"Ordering".to_vec(), PdfVal::Str(b"Identity".to_vec())),
                    (b"Supplement".to_vec(), PdfVal::Int(0)),
                ]),
            ),
            (b"FontDescriptor".to_vec(), PdfVal::obj_ref(descriptor_id)),
            (b"CIDToGIDMap".to_vec(), PdfVal::name(b"Identity")),
            (b"DW".to_vec(), PdfVal::Int(550)),
            (b"W".to_vec(), PdfVal::Array(w_arr)),
        ]))?;

        let tounicode_id = builder.try_add_object(build_tounicode_cmap(&sorted_gids, true))?;
        let type0_id = builder.try_add_object(PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Font")),
            (b"Subtype".to_vec(), PdfVal::name(b"Type0")),
            (b"BaseFont".to_vec(), PdfVal::name(b"WathaeqEmbeddedTTF")),
            (b"Encoding".to_vec(), PdfVal::name(b"Identity-H")),
            (b"DescendantFonts".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(cid_font_id)])),
            (b"ToUnicode".to_vec(), PdfVal::obj_ref(tounicode_id)),
        ]))?;

        *font_slot_seq += 1;
        return Ok(PreparedText {
            font_name: format!("FU{}", *font_slot_seq),
            font_id: type0_id,
            pdf_string_token: hex_str,
            width_pt: (total_units as f64 / 1000.0) * f64::from(font_size),
        });
    }

    if is_pure_ascii_printable(text) && !rtl_hint {
        return Ok(PreparedText {
            font_name: "F1".to_string(),
            font_id: helvetica_id,
            pdf_string_token: pdf_literal_ascii(text),
            width_pt: helvetica_text_width(text, font_size),
        });
    }

    // Unicode / Arabic Type3 Font with contextual shaping, BiDi visual order, vector CharProcs,
    // and exact `/ToUnicode` CMap (never turns Arabic letters or Arabic-Indic digits into `?`!).
    let visual = shape_and_reorder_visual(text, rtl_hint);
    let mut glyph_map: HashMap<(char, String), u8> = HashMap::new();
    let mut glyph_order: Vec<(u8, char, String, u16, u32)> = Vec::new();
    let mut hex_str = String::from("<");
    let mut total_units = 0u64;

    for (vis_ch, logical) in visual {
        let key = (vis_ch, logical.clone());
        let code = if let Some(&c) = glyph_map.get(&key) {
            c
        } else {
            let next_code = (glyph_order.len() + 1).min(255) as u8;
            let (w, ops) = type3_glyph_ops_and_width(vis_ch);
            let proc_id = builder.try_add_object(PdfVal::Stream {
                dict: Vec::new(),
                data: ops,
            })?;
            glyph_map.insert(key, next_code);
            glyph_order.push((next_code, vis_ch, logical, w, proc_id));
            next_code
        };
        let w = glyph_order
            .iter()
            .find(|(c, ..)| *c == code)
            .map(|(_, _, _, w, _)| *w)
            .unwrap_or(550);
        total_units += u64::from(w);
        hex_str.push_str(&format!("{code:02X}"));
    }
    hex_str.push('>');

    let last_char = glyph_order.len().clamp(1, 255) as i64;
    let mut char_procs = Vec::with_capacity(glyph_order.len());
    let mut diffs = vec![PdfVal::Int(1)];
    let mut widths = Vec::with_capacity(glyph_order.len());
    let mut cmap_pairs = Vec::with_capacity(glyph_order.len());

    for (code, _, logical, w, proc_id) in &glyph_order {
        let gname = format!("g{code}");
        char_procs.push((gname.as_bytes().to_vec(), PdfVal::obj_ref(*proc_id)));
        diffs.push(PdfVal::name(gname.as_bytes()));
        widths.push(PdfVal::Int(i64::from(*w)));
        cmap_pairs.push((u16::from(*code), logical.clone()));
    }
    let tounicode_id = builder.try_add_object(build_tounicode_cmap(&cmap_pairs, false))?;
    let type3_id = builder.try_add_object(PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"Font")),
        (b"Subtype".to_vec(), PdfVal::name(b"Type3")),
        (b"FontBBox".to_vec(), PdfVal::rect(0.0, -200.0, 1000.0, 800.0)),
        (
            b"FontMatrix".to_vec(),
            PdfVal::Array(vec![
                PdfVal::Real(0.001),
                PdfVal::Int(0),
                PdfVal::Int(0),
                PdfVal::Real(0.001),
                PdfVal::Int(0),
                PdfVal::Int(0),
            ]),
        ),
        (b"CharProcs".to_vec(), PdfVal::Dict(char_procs)),
        (
            b"Encoding".to_vec(),
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Encoding")),
                (b"Differences".to_vec(), PdfVal::Array(diffs)),
            ]),
        ),
        (b"FirstChar".to_vec(), PdfVal::Int(1)),
        (b"LastChar".to_vec(), PdfVal::Int(last_char)),
        (b"Widths".to_vec(), PdfVal::Array(widths)),
        (b"ToUnicode".to_vec(), PdfVal::obj_ref(tounicode_id)),
    ]))?;

    *font_slot_seq += 1;
    Ok(PreparedText {
        font_name: format!("FU{}", *font_slot_seq),
        font_id: type3_id,
        pdf_string_token: hex_str,
        width_pt: (total_units as f64 / 1000.0) * f64::from(font_size),
    })
}

// ============================================================================
// Effective Page Geometry (CropBox intersection, Nonzero Origin & /Rotate)
// ============================================================================

/// Visible upright page dimensions and 2D affine matrix mapping upright visual space
/// `[0..vis_w] x [0..vis_h]` to PDF page user space `[cx0..cx1] x [cy0..cy1]`.
#[derive(Debug, Clone, Copy)]
struct PageVisualGeom {
    vis_w: f64,
    vis_h: f64,
    /// Affine `[a, b, c, d, e, f]` mapping visual `(vx, vy)` -> user `(ux, uy)`.
    vis_to_user: [f64; 6],
    /// Inverse affine mapping user `(ux, uy)` -> visual `(vx, vy)`.
    user_to_vis: [f64; 6],
}

fn mat_mul(m1: [f64; 6], m2: [f64; 6]) -> [f64; 6] {
    // PDF row-vector convention: [x' y' 1] = [x y 1] * M2 * M1 (apply m2 first, then m1)
    let [a1, b1, c1, d1, e1, f1] = m1;
    let [a2, b2, c2, d2, e2, f2] = m2;
    [
        a2 * a1 + b2 * c1,
        a2 * b1 + b2 * d1,
        c2 * a1 + d2 * c1,
        c2 * b1 + d2 * d1,
        e2 * a1 + f2 * c1 + e1,
        e2 * b1 + f2 * d1 + f1,
    ]
}

fn parse_pdf_rect(val: &PdfVal) -> Option<(f64, f64, f64, f64)> {
    let PdfVal::Array(arr) = val else {
        return None;
    };
    if arr.len() < 4 {
        return None;
    }
    let x0 = arr[0].as_f64()?;
    let y0 = arr[1].as_f64()?;
    let x1 = arr[2].as_f64()?;
    let y1 = arr[3].as_f64()?;
    Some((x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)))
}

fn resolve_val_from_builder_or_base(
    builder: &PdfBuilder,
    base_xref: Option<&XRef>,
    val: &PdfVal,
    max_depth: usize,
) -> Result<Option<PdfVal>> {
    match val {
        PdfVal::Ref(id, gen) => {
            if let Some(obj) = builder.get_object(*id) {
                return Ok(Some(obj.clone()));
            }
            if let Some(xref) = base_xref {
                let oid = ObjectIdentifier::new(*id, i32::from(*gen));
                if let Some(hobj) = xref.get::<HObject<'_>>(oid) {
                    return Ok(Some(convert_maybe_ref_preserving(
                        MaybeRef::NotRef(hobj),
                        0,
                        max_depth,
                    )?));
                }
            }
            Ok(None)
        }
        other => Ok(Some(other.clone())),
    }
}

fn page_visual_geometry(
    builder: &PdfBuilder,
    page_id: u32,
    base_xref: Option<&XRef>,
    max_depth: usize,
) -> PageVisualGeom {
    let page = builder.get_object(page_id);
    let mb = page
        .and_then(|p| p.dict_get(b"MediaBox"))
        .and_then(|v| resolve_val_from_builder_or_base(builder, base_xref, v, max_depth).ok().flatten())
        .and_then(|v| parse_pdf_rect(&v))
        .unwrap_or((0.0, 0.0, 612.0, 792.0));
    let cb_opt = page
        .and_then(|p| p.dict_get(b"CropBox"))
        .and_then(|v| resolve_val_from_builder_or_base(builder, base_xref, v, max_depth).ok().flatten())
        .and_then(|v| parse_pdf_rect(&v));

    // Effective visible box = MediaBox ∩ CropBox (ISO 32000-1 §14.11.2.1).
    let (cx0, cy0, cx1, cy1) = if let Some(cb) = cb_opt {
        let ix0 = mb.0.max(cb.0);
        let iy0 = mb.1.max(cb.1);
        let ix1 = mb.2.min(cb.2);
        let iy1 = mb.3.min(cb.3);
        if ix1 - ix0 >= 1.0 && iy1 - iy0 >= 1.0 {
            (ix0, iy0, ix1, iy1)
        } else {
            mb
        }
    } else {
        mb
    };
    let cw = (cx1 - cx0).max(1.0);
    let ch = (cy1 - cy0).max(1.0);

    let rot = page
        .and_then(|p| p.dict_get(b"Rotate"))
        .and_then(PdfVal::as_i64)
        .unwrap_or(0)
        .rem_euclid(360);

    match rot {
        90 => PageVisualGeom {
            vis_w: ch,
            vis_h: cw,
            // ux = cx1 - vy, uy = cy0 + vx
            vis_to_user: [0.0, 1.0, -1.0, 0.0, cx1, cy0],
            // vx = uy - cy0, vy = cx1 - ux
            user_to_vis: [0.0, -1.0, 1.0, 0.0, -cy0, cx1],
        },
        180 => PageVisualGeom {
            vis_w: cw,
            vis_h: ch,
            // ux = cx1 - vx, uy = cy1 - vy
            vis_to_user: [-1.0, 0.0, 0.0, -1.0, cx1, cy1],
            // vx = cx1 - ux, vy = cy1 - uy
            user_to_vis: [-1.0, 0.0, 0.0, -1.0, cx1, cy1],
        },
        270 => PageVisualGeom {
            vis_w: ch,
            vis_h: cw,
            // ux = cx0 + vy, uy = cy1 - vx
            vis_to_user: [0.0, -1.0, 1.0, 0.0, cx0, cy1],
            // vx = cy1 - uy, vy = ux - cx0
            user_to_vis: [0.0, 1.0, -1.0, 0.0, cy1, -cx0],
        },
        _ => PageVisualGeom {
            vis_w: cw,
            vis_h: ch,
            // ux = cx0 + vx, uy = cy0 + vy
            vis_to_user: [1.0, 0.0, 0.0, 1.0, cx0, cy0],
            // vx = ux - cx0, vy = uy - cy0
            user_to_vis: [1.0, 0.0, 0.0, 1.0, -cx0, -cy0],
        },
    }
}

// ============================================================================
// Pure-Rust Bounded SVG Vector Watermark Converter (zero external crates)
// ============================================================================

/// Convert a subset of vector SVG (`<svg viewBox>`, `<rect>`, `<circle>`, `<ellipse>`, `<line>`,
/// `<polygon>`, `<polyline>`, `<path d="M/L/H/V/C/Q/Z...">`) into PDF path operators + `(w, h)`.
fn svg_to_pdf_ops(svg_bytes: &[u8], limits: Limits) -> Result<(f64, f64, String)> {
    if svg_bytes.len() > limits.max_stream_bytes {
        return Err(Error::BudgetExceeded(
            "SVG watermark exceeds max_stream_bytes".to_string(),
        ));
    }
    let src = std::str::from_utf8(svg_bytes)
        .map_err(|_| Error::InvalidPdf("SVG watermark is not valid UTF-8".to_string()))?;

    let mut vb_x = 0.0f64;
    let mut vb_y = 0.0f64;
    let mut vb_w = 100.0f64;
    let mut vb_h = 100.0f64;
    let mut ops = String::new();
    let mut elem_count = 0usize;

    let mut pos = 0usize;
    let bytes = src.as_bytes();
    while pos < bytes.len() {
        let Some(rel_lt) = src[pos..].find('<') else {
            break;
        };
        let tag_start = pos + rel_lt + 1;
        let Some(rel_gt) = src[tag_start..].find('>') else {
            break;
        };
        let tag_body = src[tag_start..tag_start + rel_gt].trim();
        pos = tag_start + rel_gt + 1;
        if tag_body.starts_with('/') || tag_body.starts_with('!') || tag_body.starts_with('?') {
            continue;
        }
        elem_count += 1;
        if elem_count > 10_000 {
            return Err(Error::BudgetExceeded(
                "SVG watermark exceeds element budget".to_string(),
            ));
        }

        let name_end = tag_body
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(tag_body.len());
        let tag_name = &tag_body[..name_end];
        let attrs = parse_xml_attrs(&tag_body[name_end..]);

        match tag_name {
            "svg" => {
                if let Some(vb) = attrs.get("viewBox") {
                    let nums = parse_svg_numbers(vb);
                    if nums.len() >= 4 && nums[2] > 0.0 && nums[3] > 0.0 {
                        vb_x = nums[0];
                        vb_y = nums[1];
                        vb_w = nums[2];
                        vb_h = nums[3];
                    }
                } else {
                    if let Some(w) = attrs.get("width").and_then(|s| parse_svg_numbers(s).first().copied()) {
                        if w > 0.0 { vb_w = w; }
                    }
                    if let Some(h) = attrs.get("height").and_then(|s| parse_svg_numbers(s).first().copied()) {
                        if h > 0.0 { vb_h = h; }
                    }
                }
            }
            "rect" => {
                let x = attrs.get("x").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                let y = attrs.get("y").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                let w = attrs.get("width").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                let h = attrs.get("height").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                if w > 0.0 && h > 0.0 {
                    emit_svg_paint_prefix(&attrs, &mut ops);
                    ops.push_str(&format!("{x:.3} {y:.3} {w:.3} {h:.3} re\n"));
                    emit_svg_paint_suffix(&attrs, &mut ops);
                }
            }
            "line" => {
                let x1 = attrs.get("x1").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                let y1 = attrs.get("y1").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                let x2 = attrs.get("x2").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                let y2 = attrs.get("y2").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                emit_svg_paint_prefix(&attrs, &mut ops);
                ops.push_str(&format!("{x1:.3} {y1:.3} m {x2:.3} {y2:.3} l S\nQ\n"));
            }
            "circle" | "ellipse" => {
                let cx = attrs.get("cx").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                let cy = attrs.get("cy").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                let (rx, ry) = if tag_name == "circle" {
                    let r = attrs.get("r").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                    (r, r)
                } else {
                    (
                        attrs.get("rx").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0),
                        attrs.get("ry").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0),
                    )
                };
                if rx > 0.0 && ry > 0.0 {
                    let k = 0.5522847498;
                    let kx = rx * k;
                    let ky = ry * k;
                    emit_svg_paint_prefix(&attrs, &mut ops);
                    ops.push_str(&format!(
                        "{:.3} {:.3} m\n\
                         {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\n\
                         {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\n\
                         {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\n\
                         {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\nh\n",
                        cx + rx, cy,
                        cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry,
                        cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy,
                        cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry,
                        cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy,
                    ));
                    emit_svg_paint_suffix(&attrs, &mut ops);
                }
            }
            "polygon" | "polyline" => {
                if let Some(pts_s) = attrs.get("points") {
                    let nums = parse_svg_numbers(pts_s);
                    if nums.len() >= 4 {
                        emit_svg_paint_prefix(&attrs, &mut ops);
                        ops.push_str(&format!("{:.3} {:.3} m\n", nums[0], nums[1]));
                        for pair in nums[2..].as_chunks::<2>().0 {
                            ops.push_str(&format!("{:.3} {:.3} l\n", pair[0], pair[1]));
                        }
                        if tag_name == "polygon" {
                            ops.push_str("h\n");
                        }
                        emit_svg_paint_suffix(&attrs, &mut ops);
                    }
                }
            }
            "path" => {
                if let Some(d) = attrs.get("d") {
                    let path_ops = svg_path_d_to_pdf(d);
                    if !path_ops.is_empty() {
                        emit_svg_paint_prefix(&attrs, &mut ops);
                        ops.push_str(&path_ops);
                        emit_svg_paint_suffix(&attrs, &mut ops);
                    }
                }
            }
            _ => {}
        }
    }

    if ops.is_empty() {
        return Err(Error::InvalidPdf(
            "SVG watermark contains no drawable vector shapes".to_string(),
        ));
    }

    // Flip SVG top-down Y axis `[vb_x..vb_x+vb_w, vb_y..vb_y+vb_h]` into PDF bottom-up `[0..vb_w, 0..vb_h]`.
    let wrapped = format!(
        "q\n1 0 0 -1 {tx:.4} {ty:.4} cm\n{ops}Q\n",
        tx = -vb_x,
        ty = vb_y + vb_h
    );
    Ok((vb_w.max(1.0), vb_h.max(1.0), wrapped))
}

fn parse_xml_attrs(s: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        if i == key_start {
            break;
        }
        let key = s[key_start..i].to_string();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let quote = match bytes.get(i).copied() {
            Some(q @ (b'"' | b'\'')) => {
                i += 1;
                q
            }
            _ => continue,
        };
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        let val = s[val_start..i].to_string();
        if i < bytes.len() {
            i += 1;
        }
        map.insert(key, val);
    }
    map
}

fn parse_svg_numbers(s: &str) -> Vec<f64> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() || matches!(ch, '.' | '+' | '-' | 'e' | 'E') {
            if (ch == '-' || ch == '+') && !cur.is_empty() && !cur.ends_with(['e', 'E']) {
                if let Ok(v) = cur.parse::<f64>() {
                    if v.is_finite() { out.push(v); }
                }
                cur.clear();
            }
            cur.push(ch);
        } else if !cur.is_empty() {
            if let Ok(v) = cur.parse::<f64>() {
                if v.is_finite() { out.push(v); }
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        if let Ok(v) = cur.parse::<f64>() {
            if v.is_finite() { out.push(v); }
        }
    }
    out
}

fn parse_svg_color(val: &str) -> Option<[f64; 3]> {
    let v = val.trim().to_ascii_lowercase();
    if v == "none" || v == "transparent" {
        return None;
    }
    if let Some(hex) = v.strip_prefix('#') {
        if hex.len() == 6 {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some([f64::from(r) / 255.0, f64::from(g) / 255.0, f64::from(b) / 255.0]);
        } else if hex.len() == 3 {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            return Some([f64::from(r) / 255.0, f64::from(g) / 255.0, f64::from(b) / 255.0]);
        }
    }
    Some(match v.as_str() {
        "black" => [0.0, 0.0, 0.0],
        "white" => [1.0, 1.0, 1.0],
        "red" => [0.85, 0.1, 0.1],
        "green" => [0.1, 0.6, 0.2],
        "blue" => [0.1, 0.3, 0.85],
        "gray" | "grey" => [0.5, 0.5, 0.5],
        _ => [0.2, 0.2, 0.2],
    })
}

fn emit_svg_paint_prefix(attrs: &HashMap<String, String>, ops: &mut String) {
    ops.push_str("q\n");
    let fill = attrs.get("fill").map(String::as_str).unwrap_or("black");
    if let Some([r, g, b]) = parse_svg_color(fill) {
        ops.push_str(&format!("{r:.3} {g:.3} {b:.3} rg\n"));
    }
    if let Some(stroke) = attrs.get("stroke") {
        if let Some([r, g, b]) = parse_svg_color(stroke) {
            ops.push_str(&format!("{r:.3} {g:.3} {b:.3} RG\n"));
        }
    }
    if let Some(sw) = attrs.get("stroke-width").and_then(|s| s.parse::<f64>().ok()) {
        if sw.is_finite() && sw > 0.0 {
            ops.push_str(&format!("{sw:.3} w\n"));
        }
    }
}

fn emit_svg_paint_suffix(attrs: &HashMap<String, String>, ops: &mut String) {
    let has_fill = parse_svg_color(attrs.get("fill").map(String::as_str).unwrap_or("black")).is_some();
    let has_stroke = attrs.get("stroke").and_then(|s| parse_svg_color(s)).is_some();
    match (has_fill, has_stroke) {
        (true, true) => ops.push_str("B\nQ\n"),
        (true, false) => ops.push_str("f\nQ\n"),
        (false, true) => ops.push_str("S\nQ\n"),
        (false, false) => ops.push_str("n\nQ\n"),
    }
}

fn svg_path_d_to_pdf(d: &str) -> String {
    let mut ops = String::new();
    let mut cx = 0.0f64;
    let mut cy = 0.0f64;
    let mut sx = 0.0f64;
    let mut sy = 0.0f64;
    let mut cmd = b' ';
    let bytes = d.as_bytes();
    let mut i = 0usize;

    let skip_sep = |idx: &mut usize| {
        while *idx < bytes.len() && (bytes[*idx].is_ascii_whitespace() || bytes[*idx] == b',') {
            *idx += 1;
        }
    };
    let read_num = |idx: &mut usize| -> Option<f64> {
        skip_sep(idx);
        let start = *idx;
        if matches!(bytes.get(*idx), Some(b'+' | b'-')) {
            *idx += 1;
        }
        let mut saw_dot = false;
        while *idx < bytes.len() {
            let b = bytes[*idx];
            if b.is_ascii_digit() {
                *idx += 1;
            } else if b == b'.' && !saw_dot {
                saw_dot = true;
                *idx += 1;
            } else {
                break;
            }
        }
        if *idx == start {
            return None;
        }
        d[start..*idx].parse::<f64>().ok().filter(|v| v.is_finite())
    };

    while i < bytes.len() {
        skip_sep(&mut i);
        if i >= bytes.len() {
            break;
        }
        if bytes[i].is_ascii_alphabetic() {
            cmd = bytes[i];
            i += 1;
        }
        match cmd {
            b'M' | b'm' => {
                let Some(x) = read_num(&mut i) else { break };
                let Some(y) = read_num(&mut i) else { break };
                if cmd == b'm' { cx += x; cy += y; } else { cx = x; cy = y; }
                sx = cx; sy = cy;
                ops.push_str(&format!("{cx:.3} {cy:.3} m\n"));
                cmd = if cmd == b'm' { b'l' } else { b'L' };
            }
            b'L' | b'l' => {
                let Some(x) = read_num(&mut i) else { break };
                let Some(y) = read_num(&mut i) else { break };
                if cmd == b'l' { cx += x; cy += y; } else { cx = x; cy = y; }
                ops.push_str(&format!("{cx:.3} {cy:.3} l\n"));
            }
            b'H' | b'h' => {
                let Some(x) = read_num(&mut i) else { break };
                if cmd == b'h' { cx += x; } else { cx = x; }
                ops.push_str(&format!("{cx:.3} {cy:.3} l\n"));
            }
            b'V' | b'v' => {
                let Some(y) = read_num(&mut i) else { break };
                if cmd == b'v' { cy += y; } else { cy = y; }
                ops.push_str(&format!("{cx:.3} {cy:.3} l\n"));
            }
            b'C' | b'c' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    read_num(&mut i), read_num(&mut i), read_num(&mut i),
                    read_num(&mut i), read_num(&mut i), read_num(&mut i),
                ) else { break };
                let (ax1, ay1, ax2, ay2, ax, ay) = if cmd == b'c' {
                    (cx + x1, cy + y1, cx + x2, cy + y2, cx + x, cy + y)
                } else {
                    (x1, y1, x2, y2, x, y)
                };
                cx = ax; cy = ay;
                ops.push_str(&format!("{ax1:.3} {ay1:.3} {ax2:.3} {ay2:.3} {ax:.3} {ay:.3} c\n"));
            }
            b'Q' | b'q' => {
                let (Some(qx), Some(qy), Some(x), Some(y)) = (
                    read_num(&mut i), read_num(&mut i), read_num(&mut i), read_num(&mut i),
                ) else { break };
                let (aqx, aqy, ax, ay) = if cmd == b'q' {
                    (cx + qx, cy + qy, cx + x, cy + y)
                } else {
                    (qx, qy, x, y)
                };
                // Exact quadratic -> cubic Bezier elevation
                let c1x = cx + (2.0 / 3.0) * (aqx - cx);
                let c1y = cy + (2.0 / 3.0) * (aqy - cy);
                let c2x = ax + (2.0 / 3.0) * (aqx - ax);
                let c2y = ay + (2.0 / 3.0) * (aqy - ay);
                cx = ax; cy = ay;
                ops.push_str(&format!("{c1x:.3} {c1y:.3} {c2x:.3} {c2y:.3} {ax:.3} {ay:.3} c\n"));
            }
            b'Z' | b'z' => {
                ops.push_str("h\n");
                cx = sx; cy = sy;
                cmd = b' ';
            }
            _ => break,
        }
    }
    ops
}

// ============================================================================
// Optional Content Group Creation & Non-Destructive `/OCProperties` Merging
// ============================================================================

fn create_ocg(
    builder: &mut PdfBuilder,
    kind: OverlayKind,
    show_on_screen: bool,
    show_on_print: bool,
) -> Result<CreatedOcg> {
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
    let id = builder.try_add_object(PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"OCG")),
        (b"Name".to_vec(), PdfVal::text_str(kind.ocg_label())),
        (b"Usage".to_vec(), usage),
        (b"WathaeqOverlayKind".to_vec(), PdfVal::name(kind.pdf_name())),
    ]))?;
    Ok(CreatedOcg {
        id,
        show_on_screen,
    })
}

/// Merge newly created Wathaeq OCGs into any existing catalog `/OCProperties` dictionary without
/// dropping unrelated document OCGs, configuring `/D /ON` vs `/D /OFF` and ISO 32000-1 §8.11.4.4
/// `/D /AS` usage-application dictionaries for `/View` and `/Print`.
pub(crate) fn merge_oc_properties(
    existing_ocp: Option<PdfVal>,
    created: &[CreatedOcg],
    builder: &mut PdfBuilder,
    base_xref: Option<&XRef>,
    max_depth: usize,
) -> Result<PdfVal> {
    let mut ocp = match existing_ocp {
        Some(v) => resolve_val_from_builder_or_base(builder, base_xref, &v, max_depth)?
            .filter(|o| matches!(o, PdfVal::Dict(_)))
            .unwrap_or_else(|| PdfVal::Dict(Vec::new())),
        None => PdfVal::Dict(Vec::new()),
    };

    let resolve_arr = |dict: &PdfVal, key: &[u8]| -> Result<Vec<PdfVal>> {
        let Some(v) = dict.dict_get(key) else {
            return Ok(Vec::new());
        };
        let resolved = resolve_val_from_builder_or_base(builder, base_xref, v, max_depth)?;
        Ok(match resolved {
            Some(PdfVal::Array(a)) => a,
            _ => Vec::new(),
        })
    };

    let mut ocgs = resolve_arr(&ocp, b"OCGs")?;
    let mut d_dict = match ocp.dict_get(b"D") {
        Some(v) => resolve_val_from_builder_or_base(builder, base_xref, v, max_depth)?
            .filter(|o| matches!(o, PdfVal::Dict(_)))
            .unwrap_or_else(|| PdfVal::Dict(Vec::new())),
        None => PdfVal::Dict(Vec::new()),
    };
    let mut order = resolve_arr(&d_dict, b"Order")?;
    let mut on_arr = resolve_arr(&d_dict, b"ON")?;
    let mut off_arr = resolve_arr(&d_dict, b"OFF")?;
    let mut as_arr = resolve_arr(&d_dict, b"AS")?;

    let mut new_refs = Vec::with_capacity(created.len());
    for ocg in created {
        let r = PdfVal::obj_ref(ocg.id);
        new_refs.push(r.clone());
        ocgs.push(r.clone());
        order.push(r.clone());
        if ocg.show_on_screen {
            on_arr.push(r);
        } else {
            off_arr.push(r);
        }
    }

    // ISO 32000-1 §8.11.4.4 usage-application dictionaries for View and Print events.
    as_arr.push(PdfVal::Dict(vec![
        (b"Event".to_vec(), PdfVal::name(b"View")),
        (b"OCGs".to_vec(), PdfVal::Array(new_refs.clone())),
        (b"Category".to_vec(), PdfVal::Array(vec![PdfVal::name(b"View")])),
    ]));
    as_arr.push(PdfVal::Dict(vec![
        (b"Event".to_vec(), PdfVal::name(b"Print")),
        (b"OCGs".to_vec(), PdfVal::Array(new_refs)),
        (b"Category".to_vec(), PdfVal::Array(vec![PdfVal::name(b"Print")])),
    ]));

    d_dict.dict_set(b"Order", PdfVal::Array(order));
    if !on_arr.is_empty() {
        d_dict.dict_set(b"ON", PdfVal::Array(on_arr));
    }
    if !off_arr.is_empty() {
        d_dict.dict_set(b"OFF", PdfVal::Array(off_arr));
    }
    d_dict.dict_set(b"AS", PdfVal::Array(as_arr));

    ocp.dict_set(b"OCGs", PdfVal::Array(ocgs));
    ocp.dict_set(b"D", d_dict);
    Ok(ocp)
}

// ============================================================================
// Resource Resolution, Collision-Free Naming & Marked-Content Wrapping
// ============================================================================

/// Ensure `page_id` has a direct, mutable `/Resources` dictionary cloned from `builder` OR
/// `base_xref` (never replacing an indirect base resource dict with an empty dict!).
fn ensure_page_resources_dict(
    builder: &mut PdfBuilder,
    page_id: u32,
    base_xref: Option<&XRef>,
    max_depth: usize,
) -> Result<()> {
    let existing = builder
        .get_object(page_id)
        .and_then(|p| p.dict_get(b"Resources"))
        .cloned();
    match existing {
        Some(PdfVal::Dict(_)) => Ok(()),
        Some(ref_val @ PdfVal::Ref(_, _)) => {
            let resolved = resolve_val_from_builder_or_base(builder, base_xref, &ref_val, max_depth)?
                .filter(|v| matches!(v, PdfVal::Dict(_)))
                .unwrap_or_else(|| PdfVal::Dict(Vec::new()));
            if let Some(p) = builder.get_object_mut(page_id) {
                p.dict_set(b"Resources", resolved);
            }
            Ok(())
        }
        _ => {
            if let Some(p) = builder.get_object_mut(page_id) {
                p.dict_set(b"Resources", PdfVal::Dict(Vec::new()));
            }
            Ok(())
        }
    }
}

/// Ensure sub-dictionary `sub_key` (`/XObject` or `/Properties`) inside `page_id`'s `/Resources`
/// is a direct mutable `PdfVal::Dict`, resolving any indirect ref through `builder` or `base_xref`.
fn ensure_resource_subdict(
    builder: &mut PdfBuilder,
    page_id: u32,
    sub_key: &[u8],
    base_xref: Option<&XRef>,
    max_depth: usize,
) -> Result<()> {
    let sub_val = builder
        .get_object(page_id)
        .and_then(|p| p.dict_get(b"Resources"))
        .and_then(|r| r.dict_get(sub_key))
        .cloned();
    let replacement = match sub_val {
        Some(PdfVal::Dict(_)) => return Ok(()),
        Some(ref_val @ PdfVal::Ref(_, _)) => {
            resolve_val_from_builder_or_base(builder, base_xref, &ref_val, max_depth)?
                .filter(|v| matches!(v, PdfVal::Dict(_)))
                .unwrap_or_else(|| PdfVal::Dict(Vec::new()))
        }
        _ => PdfVal::Dict(Vec::new()),
    };
    if let Some(page) = builder.get_object_mut(page_id) {
        if let Some(entries) = page.dict_entries_mut() {
            if let Some((_, res)) = entries.iter_mut().find(|(k, _)| k.as_slice() == b"Resources") {
                res.dict_set(sub_key, replacement);
            }
        }
    }
    Ok(())
}

/// Allocate collision-free `(WqOv{n}, WqOc{n})` resource names on `page_id` that do not collide
/// with ANY existing `/XObject` or `/Properties` key (safe across repeated saves!).
fn next_collision_free_overlay_names(
    builder: &PdfBuilder,
    page_id: u32,
    seq: &mut usize,
) -> (String, String) {
    let res = builder.get_object(page_id).and_then(|p| p.dict_get(b"Resources"));
    let xobj_dict = res.and_then(|r| r.dict_get(b"XObject"));
    let prop_dict = res.and_then(|r| r.dict_get(b"Properties"));
    loop {
        *seq += 1;
        let xname = format!("WqOv{}", *seq);
        let pname = format!("WqOc{}", *seq);
        let x_used = xobj_dict.is_some_and(|d| d.dict_get(xname.as_bytes()).is_some());
        let p_used = prop_dict.is_some_and(|d| d.dict_get(pname.as_bytes()).is_some());
        if !x_used && !p_used {
            return (xname, pname);
        }
    }
}

/// Unpack a page's existing `/Contents` into a flat `Vec<PdfVal>` of stream references,
/// resolving indirect `/Contents` arrays through `builder` or `base_xref` so we NEVER emit
/// illegal nested arrays `[[stream1 stream2]]`.
fn resolve_flat_contents(
    builder: &PdfBuilder,
    page_id: u32,
    base_xref: Option<&XRef>,
    max_depth: usize,
) -> Result<Vec<PdfVal>> {
    let Some(contents) = builder
        .get_object(page_id)
        .and_then(|p| p.dict_get(b"Contents"))
        .cloned()
    else {
        return Ok(Vec::new());
    };

    fn flatten_val(
        builder: &PdfBuilder,
        base_xref: Option<&XRef>,
        val: PdfVal,
        depth: usize,
        max_depth: usize,
        out: &mut Vec<PdfVal>,
    ) -> Result<()> {
        if depth > max_depth {
            return Err(Error::BudgetExceeded(
                "page /Contents nesting exceeded max_depth".to_string(),
            ));
        }
        match val {
            PdfVal::Array(items) => {
                for it in items {
                    flatten_val(builder, base_xref, it, depth + 1, max_depth, out)?;
                }
            }
            PdfVal::Ref(id, gen) => {
                if let Some(PdfVal::Array(items)) = builder.get_object(id).cloned() {
                    for it in items {
                        flatten_val(builder, base_xref, it, depth + 1, max_depth, out)?;
                    }
                    return Ok(());
                }
                if let Some(xref) = base_xref {
                    let oid = ObjectIdentifier::new(id, i32::from(gen));
                    if let Some(HObject::Array(arr)) = xref.get::<HObject<'_>>(oid) {
                        for elem in arr.raw_iter() {
                            let converted = convert_maybe_ref_preserving(elem, depth + 1, max_depth)?;
                            flatten_val(builder, base_xref, converted, depth + 1, max_depth, out)?;
                        }
                        return Ok(());
                    }
                }
                out.push(PdfVal::Ref(id, gen));
            }
            _ => {}
        }
        Ok(())
    }

    let mut out = Vec::new();
    flatten_val(builder, base_xref, contents, 0, max_depth, &mut out)?;
    Ok(out)
}

/// Register a Form XObject + OCG on `page_id` and append or prepend its marked-content draw call,
/// tagging ALL generated streams (including shrink `q ... cm` and matching `Q`) with `kind`.
#[allow(clippy::too_many_arguments)]
fn attach_form_overlay_to_page(
    builder: &mut PdfBuilder,
    page_id: u32,
    form_id: u32,
    ocg_id: u32,
    kind: OverlayKind,
    overlay_seq: &mut usize,
    placement: OverlayPlacement,
    shrink_matrix: Option<[f64; 6]>,
    base_xref: Option<&XRef>,
    max_depth: usize,
) -> Result<()> {
    ensure_page_resources_dict(builder, page_id, base_xref, max_depth)?;
    ensure_resource_subdict(builder, page_id, b"XObject", base_xref, max_depth)?;
    ensure_resource_subdict(builder, page_id, b"Properties", base_xref, max_depth)?;

    let (xobj_name, prop_name) = next_collision_free_overlay_names(builder, page_id, overlay_seq);

    if let Some(page) = builder.get_object_mut(page_id) {
        if let Some(entries) = page.dict_entries_mut() {
            if let Some((_, res_val)) = entries.iter_mut().find(|(k, _)| k.as_slice() == b"Resources") {
                if let Some(res_entries) = res_val.dict_entries_mut() {
                    if let Some((_, xdict)) = res_entries.iter_mut().find(|(k, _)| k.as_slice() == b"XObject") {
                        xdict.dict_set(xobj_name.as_bytes(), PdfVal::obj_ref(form_id));
                    }
                    if let Some((_, pdict)) = res_entries.iter_mut().find(|(k, _)| k.as_slice() == b"Properties") {
                        pdict.dict_set(prop_name.as_bytes(), PdfVal::obj_ref(ocg_id));
                    }
                }
            }
        }
    }

    let draw_ops = format!(
        "q\n/Artifact BMC\n/OC /{prop_name} BDC\n/{xobj_name} Do\nEMC\nEMC\nQ\n"
    );
    let draw_compressed = miniz_oxide::deflate::compress_to_vec_zlib(draw_ops.as_bytes(), 6);
    let draw_stream_id = builder.try_add_object(PdfVal::Stream {
        dict: vec![
            (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
            (b"WathaeqOverlayStream".to_vec(), PdfVal::Bool(true)),
            (b"WathaeqOverlayKind".to_vec(), PdfVal::name(kind.pdf_name())),
        ],
        data: draw_compressed,
    })?;

    let mut content_list = resolve_flat_contents(builder, page_id, base_xref, max_depth)?;

    if !content_list.is_empty() {
        let prefix_ops = if let Some([a, b, c, d, e, f]) = shrink_matrix {
            format!("q\n{a:.6} {b:.6} {c:.6} {d:.6} {e:.4} {f:.4} cm\n")
        } else {
            "q\n".to_string()
        };
        let q_id = builder.try_add_object(PdfVal::Stream {
            dict: vec![
                (b"WathaeqOverlayStream".to_vec(), PdfVal::Bool(true)),
                (b"WathaeqOverlayKind".to_vec(), PdfVal::name(kind.pdf_name())),
            ],
            data: prefix_ops.into_bytes(),
        })?;
        let big_q_id = builder.try_add_object(PdfVal::Stream {
            dict: vec![
                (b"WathaeqOverlayStream".to_vec(), PdfVal::Bool(true)),
                (b"WathaeqOverlayKind".to_vec(), PdfVal::name(kind.pdf_name())),
            ],
            data: b"\nQ\n".to_vec(),
        })?;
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
    Ok(())
}

/// Apply all configured [`OverlayLayer`] entries onto `page_ids` in `builder`, creating shared
/// Optional Content Groups in `created_ocgs` and non-destructive Form XObjects per page.
pub(crate) fn apply_overlays_to_builder(
    builder: &mut PdfBuilder,
    page_ids: &[u32],
    overlays: &[OverlayLayer],
    created_ocgs: &mut Vec<CreatedOcg>,
    base_xref: Option<&XRef>,
    limits: Limits,
) -> Result<()> {
    let total_pages = page_ids.len();
    let helvetica_id = builder.try_add_object(PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"Font")),
        (b"Subtype".to_vec(), PdfVal::name(b"Type1")),
        (b"BaseFont".to_vec(), PdfVal::name(b"Helvetica")),
        (b"Encoding".to_vec(), PdfVal::name(b"WinAnsiEncoding")),
    ]))?;

    let mut overlay_seq = 0usize;
    let mut font_slot_seq = 0usize;

    for layer in overlays {
        match layer {
            OverlayLayer::HeaderFooter(cfg) => {
                let ocg = create_ocg(builder, OverlayKind::HeaderFooter, true, true)?;
                created_ocgs.push(ocg);
                let target_set: Option<BTreeSet<usize>> =
                    cfg.pages.as_ref().map(|v| v.iter().copied().collect());
                let font_size = cfg.font_size.clamp(4.0, 72.0);
                let [r, g, b] = [
                    cfg.color[0].clamp(0.0, 1.0),
                    cfg.color[1].clamp(0.0, 1.0),
                    cfg.color[2].clamp(0.0, 1.0),
                ];

                let has_header = !cfg.header_left.trim().is_empty()
                    || !cfg.header_center.trim().is_empty()
                    || !cfg.header_right.trim().is_empty();
                let has_footer = !cfg.footer_left.trim().is_empty()
                    || !cfg.footer_center.trim().is_empty()
                    || !cfg.footer_right.trim().is_empty();

                for (idx, &pid) in page_ids.iter().enumerate() {
                    if let Some(set) = &target_set {
                        if !set.contains(&idx) {
                            continue;
                        }
                    }
                    let geom = page_visual_geometry(builder, pid, base_xref, limits.max_depth);
                    let w = geom.vis_w;
                    let h = geom.vis_h;
                    let page_num = cfg.start_page_num + idx;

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
                        (hl_raw, h - f64::from(cfg.margin_y) - f64::from(font_size), 0),
                        (&cfg.header_center, h - f64::from(cfg.margin_y) - f64::from(font_size), 1),
                        (hr_raw, h - f64::from(cfg.margin_y) - f64::from(font_size), 2),
                        (fl_raw, f64::from(cfg.margin_y), 0),
                        (&cfg.footer_center, f64::from(cfg.margin_y), 1),
                        (fr_raw, f64::from(cfg.margin_y), 2),
                    ];

                    let mut ops = format!("q\n{r:.3} {g:.3} {b:.3} rg\n");
                    let mut fonts: Vec<(Vec<u8>, PdfVal)> = Vec::new();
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
                            cfg.rtl,
                        );
                        let prep = prepare_overlay_text(
                            builder,
                            helvetica_id,
                            &text,
                            font_size,
                            cfg.rtl,
                            cfg.font_bytes.as_deref(),
                            &mut font_slot_seq,
                        )?;
                        if !fonts.iter().any(|(k, _)| k.as_slice() == prep.font_name.as_bytes()) {
                            fonts.push((prep.font_name.as_bytes().to_vec(), PdfVal::obj_ref(prep.font_id)));
                        }
                        let x_pos = match align {
                            0 => f64::from(cfg.margin_x),
                            1 => (w - prep.width_pt) * 0.5,
                            _ => (w - f64::from(cfg.margin_x) - prep.width_pt).max(0.0),
                        };
                        ops.push_str(&format!(
                            "BT\n/{} {font_size:.2} Tf\n1 0 0 1 {x_pos:.2} {y_pos:.2} Tm\n{} Tj\nET\n",
                            prep.font_name, prep.pdf_string_token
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
                        (0.0, 0.0, w, h),
                        geom.vis_to_user,
                        ops.as_bytes(),
                        fonts,
                        None,
                        Vec::new(),
                        ocg.id,
                    )?;

                    // Measured shrink transform inside visible band (conjugated into page user space).
                    let shrink_mat = if cfg.shrink_to_avoid_overlap && (has_header || has_footer) {
                        let band = f64::from(cfg.margin_y) + f64::from(font_size) * 1.4;
                        let top_res = if has_header { band } else { 0.0 };
                        let bot_res = if has_footer { band } else { 0.0 };
                        let avail_h = (h - top_res - bot_res).max(h * 0.5);
                        let s = (avail_h / h).clamp(0.5, 1.0);
                        let tx_vis = w * (1.0 - s) * 0.5;
                        let ty_vis = bot_res + (avail_h - h * s) * 0.5;
                        let s_vis = [s, 0.0, 0.0, s, tx_vis, ty_vis];
                        // User -> Vis -> Scale -> User
                        let user_to_scaled_vis = mat_mul(s_vis, geom.user_to_vis);
                        Some(mat_mul(geom.vis_to_user, user_to_scaled_vis))
                    } else {
                        None
                    };

                    attach_form_overlay_to_page(
                        builder,
                        pid,
                        form_id,
                        ocg.id,
                        OverlayKind::HeaderFooter,
                        &mut overlay_seq,
                        OverlayPlacement::Above,
                        shrink_mat,
                        base_xref,
                        limits.max_depth,
                    )?;
                }
            }
            OverlayLayer::Watermark(cfg) => {
                let ocg = create_ocg(
                    builder,
                    OverlayKind::Watermark,
                    cfg.show_on_screen,
                    cfg.show_on_print,
                )?;
                created_ocgs.push(ocg);

                let opacity = cfg.opacity.clamp(0.0, 1.0);
                let gs_id = builder.try_add_object(PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"ExtGState")),
                    (b"ca".to_vec(), PdfVal::Real(f64::from(opacity))),
                    (b"CA".to_vec(), PdfVal::Real(f64::from(opacity))),
                ]))?;

                enum PreparedWatermarkAsset {
                    Text,
                    XObj { id: u32, width: f64, height: f64 },
                }

                let asset = match &cfg.content {
                    WatermarkContent::Text { .. } => PreparedWatermarkAsset::Text,
                    WatermarkContent::Image { bytes } => {
                        let dec = decode_image(bytes, limits)?;
                        let img_id = builder.try_embed_image_xobject(&dec)?;
                        PreparedWatermarkAsset::XObj {
                            id: img_id,
                            width: f64::from(dec.width),
                            height: f64::from(dec.height),
                        }
                    }
                    WatermarkContent::PdfPage { bytes, page_index } => {
                        let wm_doc = Document::open(bytes.clone(), limits)?;
                        let mut wm_copier = PdfCopier::new(wm_doc.raw_pdf(), limits);
                        let (fid, fw, fh) = crate::export::page_to_form_xobject(
                            &wm_doc,
                            *page_index,
                            &mut wm_copier,
                            builder,
                            true,
                            limits,
                        )?;
                        PreparedWatermarkAsset::XObj {
                            id: fid,
                            width: fw,
                            height: fh,
                        }
                    }
                    WatermarkContent::Svg { bytes } => {
                        let (sw, sh, svg_ops) = svg_to_pdf_ops(bytes, limits)?;
                        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(svg_ops.as_bytes(), 6);
                        let fid = builder.try_add_object(PdfVal::Stream {
                            dict: vec![
                                (b"Type".to_vec(), PdfVal::name(b"XObject")),
                                (b"Subtype".to_vec(), PdfVal::name(b"Form")),
                                (b"FormType".to_vec(), PdfVal::Int(1)),
                                (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, sw, sh)),
                                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
                                (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
                            ],
                            data: compressed,
                        })?;
                        PreparedWatermarkAsset::XObj {
                            id: fid,
                            width: sw,
                            height: sh,
                        }
                    }
                };

                let target_set: Option<BTreeSet<usize>> =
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
                    let geom = page_visual_geometry(builder, pid, base_xref, limits.max_depth);
                    let w = geom.vis_w;
                    let h = geom.vis_h;

                    let mut ops = String::from("q\n/GS0 gs\n");
                    let mut fonts = Vec::new();
                    let mut xobjs = Vec::new();
                    let centers: Vec<(f64, f64)> = if cfg.tile {
                        let mut pts = Vec::new();
                        for row in 0..3 {
                            for col in 0..3 {
                                let cx = w * (f64::from(col) + 0.5) / 3.0;
                                let cy = h * (f64::from(row) + 0.5) / 3.0;
                                pts.push((cx, cy));
                            }
                        }
                        pts
                    } else {
                        vec![(w * 0.5, h * 0.5)]
                    };

                    match (&cfg.content, &asset) {
                        (
                            WatermarkContent::Text {
                                text,
                                font_size,
                                color,
                            },
                            PreparedWatermarkAsset::Text,
                        ) => {
                            let fs = (f64::from(*font_size) * scale).clamp(6.0, 240.0) as f32;
                            let [r, g, b] = [
                                color[0].clamp(0.0, 1.0),
                                color[1].clamp(0.0, 1.0),
                                color[2].clamp(0.0, 1.0),
                            ];
                            let prep = prepare_overlay_text(
                                builder,
                                helvetica_id,
                                text,
                                fs,
                                false,
                                cfg.font_bytes.as_deref(),
                                &mut font_slot_seq,
                            )?;
                            fonts.push((prep.font_name.as_bytes().to_vec(), PdfVal::obj_ref(prep.font_id)));
                            ops.push_str(&format!("{r:.3} {g:.3} {b:.3} rg\n"));
                            for (cx, cy) in centers {
                                let ox = -prep.width_pt * 0.5;
                                let oy = -f64::from(fs) * 0.35;
                                ops.push_str(&format!(
                                    "q\n{cos_a:.5} {sin_a:.5} {neg_sin:.5} {cos_a:.5} {cx:.2} {cy:.2} cm\nBT\n/{} {fs:.2} Tf\n1 0 0 1 {ox:.2} {oy:.2} Tm\n{} Tj\nET\nQ\n",
                                    prep.font_name,
                                    prep.pdf_string_token,
                                    neg_sin = -sin_a
                                ));
                            }
                        }
                        (WatermarkContent::Image { .. }, PreparedWatermarkAsset::XObj { id, width: iw, height: ih }) => {
                            xobjs.push((b"Im0".to_vec(), PdfVal::obj_ref(*id)));
                            let base_fit = (w * 0.5 / iw).min(h * 0.5 / ih);
                            let draw_w = iw * base_fit * scale;
                            let draw_h = ih * base_fit * scale;
                            for (cx, cy) in centers {
                                ops.push_str(&format!(
                                    "q\n{cos_a:.5} {sin_a:.5} {neg_sin:.5} {cos_a:.5} {cx:.2} {cy:.2} cm\n{draw_w:.2} 0 0 {draw_h:.2} {hx:.2} {hy:.2} cm\n/Im0 Do\nQ\n",
                                    neg_sin = -sin_a,
                                    hx = -draw_w * 0.5,
                                    hy = -draw_h * 0.5
                                ));
                            }
                        }
                        (
                            WatermarkContent::PdfPage { .. } | WatermarkContent::Svg { .. },
                            PreparedWatermarkAsset::XObj { id, width: fw, height: fh },
                        ) => {
                            xobjs.push((b"Wm0".to_vec(), PdfVal::obj_ref(*id)));
                            let base_fit = (w * 0.6 / fw).min(h * 0.6 / fh) * scale;
                            let draw_w = fw * base_fit;
                            let draw_h = fh * base_fit;
                            for (cx, cy) in centers {
                                ops.push_str(&format!(
                                    "q\n{cos_a:.5} {sin_a:.5} {neg_sin:.5} {cos_a:.5} {cx:.2} {cy:.2} cm\n{base_fit:.5} 0 0 {base_fit:.5} {hx:.2} {hy:.2} cm\n/Wm0 Do\nQ\n",
                                    neg_sin = -sin_a,
                                    hx = -draw_w * 0.5,
                                    hy = -draw_h * 0.5
                                ));
                            }
                        }
                        _ => {}
                    }
                    ops.push_str("Q\n");

                    let form_id = build_overlay_form(
                        builder,
                        OverlayKind::Watermark,
                        (0.0, 0.0, w, h),
                        geom.vis_to_user,
                        ops.as_bytes(),
                        fonts,
                        Some(gs_id),
                        xobjs,
                        ocg.id,
                    )?;
                    attach_form_overlay_to_page(
                        builder,
                        pid,
                        form_id,
                        ocg.id,
                        OverlayKind::Watermark,
                        &mut overlay_seq,
                        cfg.placement,
                        None,
                        base_xref,
                        limits.max_depth,
                    )?;
                }
            }
            OverlayLayer::Bates(cfg) => {
                let ocg = create_ocg(builder, OverlayKind::Bates, true, true)?;
                created_ocgs.push(ocg);
                let target_set: Option<BTreeSet<usize>> =
                    cfg.pages.as_ref().map(|v| v.iter().copied().collect());
                let font_size = cfg.font_size.clamp(6.0, 48.0);
                let [r, g, b] = [
                    cfg.color[0].clamp(0.0, 1.0),
                    cfg.color[1].clamp(0.0, 1.0),
                    cfg.color[2].clamp(0.0, 1.0),
                ];

                // Pre-validate counter arithmetic so we never silently repeat numbers on overflow.
                let stamped_total: usize = match &target_set {
                    Some(set) => set.iter().filter(|&&p| p < page_ids.len()).count(),
                    None => page_ids.len(),
                };
                if stamped_total > 0 {
                    cfg.start_number
                        .checked_add((stamped_total - 1) as u64)
                        .ok_or_else(|| {
                            Error::BudgetExceeded("Bates numbering counter overflow".to_string())
                        })?;
                }

                let mut counter = cfg.start_number;
                let mut first = true;
                for (idx, &pid) in page_ids.iter().enumerate() {
                    if let Some(set) = &target_set {
                        if !set.contains(&idx) {
                            continue;
                        }
                    }
                    if !first {
                        counter = counter.checked_add(1).ok_or_else(|| {
                            Error::BudgetExceeded("Bates numbering counter overflow".to_string())
                        })?;
                    }
                    first = false;

                    let geom = page_visual_geometry(builder, pid, base_xref, limits.max_depth);
                    let w = geom.vis_w;
                    let h = geom.vis_h;
                    let stamp = cfg.format_number(counter);

                    let prep = prepare_overlay_text(
                        builder,
                        helvetica_id,
                        &stamp,
                        font_size,
                        false,
                        cfg.font_bytes.as_deref(),
                        &mut font_slot_seq,
                    )?;
                    let m = f64::from(cfg.margin.max(4.0));
                    let (x_pos, y_pos) = match cfg.position {
                        BatesPosition::TopLeft => (m, h - m - f64::from(font_size)),
                        BatesPosition::TopCenter => ((w - prep.width_pt) * 0.5, h - m - f64::from(font_size)),
                        BatesPosition::TopRight => ((w - m - prep.width_pt).max(0.0), h - m - f64::from(font_size)),
                        BatesPosition::BottomLeft => (m, m),
                        BatesPosition::BottomCenter => ((w - prep.width_pt) * 0.5, m),
                        BatesPosition::BottomRight => ((w - m - prep.width_pt).max(0.0), m),
                    };

                    let ops = format!(
                        "q\n{r:.3} {g:.3} {b:.3} rg\nBT\n/{} {font_size:.2} Tf\n1 0 0 1 {x_pos:.2} {y_pos:.2} Tm\n{} Tj\nET\nQ\n",
                        prep.font_name, prep.pdf_string_token
                    );
                    let form_id = build_overlay_form(
                        builder,
                        OverlayKind::Bates,
                        (0.0, 0.0, w, h),
                        geom.vis_to_user,
                        ops.as_bytes(),
                        vec![(prep.font_name.as_bytes().to_vec(), PdfVal::obj_ref(prep.font_id))],
                        None,
                        Vec::new(),
                        ocg.id,
                    )?;
                    attach_form_overlay_to_page(
                        builder,
                        pid,
                        form_id,
                        ocg.id,
                        OverlayKind::Bates,
                        &mut overlay_seq,
                        OverlayPlacement::Above,
                        None,
                        base_xref,
                        limits.max_depth,
                    )?;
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
    matrix: [f64; 6],
    ops: &[u8],
    fonts: Vec<(Vec<u8>, PdfVal)>,
    extgstate_id: Option<u32>,
    xobjs: Vec<(Vec<u8>, PdfVal)>,
    ocg_id: u32,
) -> Result<u32> {
    let mut resources = Vec::new();
    if !fonts.is_empty() {
        resources.push((b"Font".to_vec(), PdfVal::Dict(fonts)));
    }
    if let Some(gs) = extgstate_id {
        resources.push((
            b"ExtGState".to_vec(),
            PdfVal::Dict(vec![(b"GS0".to_vec(), PdfVal::obj_ref(gs))]),
        ));
    }
    if !xobjs.is_empty() {
        resources.push((b"XObject".to_vec(), PdfVal::Dict(xobjs)));
    }

    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(ops, 6);
    builder.try_add_object(PdfVal::Stream {
        dict: vec![
            (b"Type".to_vec(), PdfVal::name(b"XObject")),
            (b"Subtype".to_vec(), PdfVal::name(b"Form")),
            (b"FormType".to_vec(), PdfVal::Int(1)),
            (b"BBox".to_vec(), PdfVal::rect(bbox.0, bbox.1, bbox.2, bbox.3)),
            (
                b"Matrix".to_vec(),
                PdfVal::Array(matrix.iter().map(|&v| PdfVal::Real(v)).collect()),
            ),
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
/// Preserves bookmarks, metadata, AcroForms, page labels, and existing OCGs on every output PDF.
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
        // Deduplicate & bound `config.pages` ONCE so log counts and stamped pages match identically!
        let dedup_pages: Option<Vec<usize>> = config.pages.as_ref().map(|sel| {
            sel.iter()
                .copied()
                .filter(|&p| p < doc.page_count())
                .collect::<BTreeSet<usize>>()
                .into_iter()
                .collect()
        });
        let stamped_count = match &dedup_pages {
            Some(v) => v.len(),
            None => doc.page_count(),
        };

        let mut local_cfg = config.clone();
        local_cfg.start_number = counter;
        local_cfg.pages = dedup_pages;

        let (first_bates, last_bates, next_counter) = if stamped_count > 0 {
            let last_num = counter
                .checked_add((stamped_count - 1) as u64)
                .ok_or_else(|| {
                    Error::BudgetExceeded("Bates batch numbering counter overflow".to_string())
                })?;
            let next_c = last_num.checked_add(1).ok_or_else(|| {
                Error::BudgetExceeded("Bates batch next_number overflow".to_string())
            })?;
            (
                local_cfg.format_number(counter),
                local_cfg.format_number(last_num),
                next_c,
            )
        } else {
            (String::new(), String::new(), counter)
        };

        let stamped_bytes = apply_overlays_compact_preserving(
            doc,
            &[OverlayLayer::Bates(local_cfg)],
            limits,
        )?;
        outputs.push(stamped_bytes);

        counter = next_counter;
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

// ============================================================================
// Complete & Layer-Selective Overlay Removal (`strip_wathaeq_overlays`)
// ============================================================================

fn matches_overlay_kind(val: &PdfVal, kind_filter: Option<OverlayKind>) -> bool {
    let Some(PdfVal::Name(kind_bytes)) = val.dict_get(b"WathaeqOverlayKind") else {
        return false;
    };
    match kind_filter {
        None => true,
        Some(k) => kind_bytes.as_slice() == k.pdf_name(),
    }
}

/// Remove previously stamped Wathaeq overlays (optionally filtered to a single [`OverlayKind`],
/// or all Wathaeq overlays when `kind_filter` is `None`) cleanly: removes matching Form XObjects,
/// `/Resources /XObject` & `/Resources /Properties` entries, draw & shrink `q`/`Q` wrapper
/// streams, and matching Wathaeq OCGs from `/Catalog /OCProperties`, while preserving all
/// original page content, unrelated OCGs, non-matching overlay layers, bookmarks, and metadata!
pub fn strip_wathaeq_overlays(
    doc: &Document,
    kind_filter: Option<OverlayKind>,
) -> Result<Vec<u8>> {
    if doc.has_unexposed_pages() {
        return Err(Error::BudgetExceeded(format!(
            "cannot strip overlays from truncated PDF ({} of {} pages exposed); increase max_pages limit",
            doc.page_count(),
            doc.total_pages()
        )));
    }
    if doc.security_report().encryption.encrypted {
        return Err(Error::EncryptionUnsupported(
            "cannot strip overlays from encrypted PDF into unencrypted output".to_string(),
        ));
    }

    let limits = doc.limits();
    let pdf = doc.raw_pdf();
    let xref = pdf.xref();
    let mut builder = PdfBuilder::new();
    let catalog_id = builder.try_alloc_id()?;
    let pages_id = builder.try_alloc_id()?;
    let mut copier = PdfCopier::new(pdf, limits);
    copier.mark_source_pages_tree_pruned();

    let count = doc.page_count();
    let mut page_ids = Vec::with_capacity(count);
    for p in 0..count {
        let pid = builder.try_alloc_id()?;
        page_ids.push(pid);
        if let Some(oid) = pdf.pages()[p].raw().obj_id() {
            copier.seed_mapping(oid, pid);
        }
    }

    let mut removed_ocg_ids: HashSet<u32> = HashSet::new();
    for (p, &pid) in page_ids.iter().enumerate() {
        copier.import_page_into(p, pid, pages_id, None, true, &mut builder)?;
        strip_page_overlays(&mut builder, pid, kind_filter, &mut removed_ocg_ids);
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

    let mut catalog = if let Some(base_cat) = xref.get::<HDict<'_>>(xref.root_id()) {
        copier.convert_dict(&base_cat, &mut builder, 0, &[b"Pages"])?
    } else {
        PdfVal::Dict(Vec::new())
    };
    catalog.dict_set(b"Type", PdfVal::name(b"Catalog"));
    catalog.dict_set(b"Pages", PdfVal::obj_ref(pages_id));

    // Also identify any Wathaeq OCGs matching `kind_filter` inside `/Catalog /OCProperties`
    // and prune ONLY those OCGs while preserving all unrelated document OCGs!
    if let Some(ocp_val) = catalog.dict_remove(b"OCProperties") {
        if let Some(cleaned) = prune_oc_properties(&mut builder, ocp_val, kind_filter, &removed_ocg_ids) {
            catalog.dict_set(b"OCProperties", cleaned);
        }
    }

    builder.set_object(catalog_id, catalog);
    builder.set_catalog_id(catalog_id);

    if let Ok(base_info) = inspect_pdf_base_xref(pdf, limits) {
        if let Some(info_oid) = base_info.info_ref {
            if let Some(info_dict) = xref.get::<HDict<'_>>(info_oid) {
                let copied_info = copier.convert_dict(&info_dict, &mut builder, 0, &[])?;
                let new_info_id = builder.try_add_object(copied_info)?;
                builder.set_info_id(Some(new_info_id));
            }
        }
    }

    builder.finish_compact(limits)
}

fn strip_page_overlays(
    builder: &mut PdfBuilder,
    page_id: u32,
    kind_filter: Option<OverlayKind>,
    removed_ocg_ids: &mut HashSet<u32>,
) {
    // Inline indirect `/Resources`, `/XObject`, `/Properties` inside builder so we edit cleanly.
    let _ = ensure_page_resources_dict(builder, page_id, None, 64);
    let _ = ensure_resource_subdict(builder, page_id, b"XObject", None, 64);
    let _ = ensure_resource_subdict(builder, page_id, b"Properties", None, 64);

    let mut remove_xobj_names: HashSet<Vec<u8>> = HashSet::new();
    let mut remove_prop_names: HashSet<Vec<u8>> = HashSet::new();

    let xobj_refs: Vec<(Vec<u8>, u32)> = builder
        .get_object(page_id)
        .and_then(|p| p.dict_get(b"Resources"))
        .and_then(|r| r.dict_get(b"XObject"))
        .and_then(PdfVal::dict_entries)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|(k, v)| v.as_ref_num().map(|id| (k.clone(), id)))
                .collect()
        })
        .unwrap_or_default();

    for (name, obj_id) in xobj_refs {
        let Some(form) = builder.get_object(obj_id) else {
            continue;
        };
        if matches_overlay_kind(form, kind_filter) {
            remove_xobj_names.insert(name);
            if let Some(oc_id) = form.dict_get(b"OC").and_then(PdfVal::as_ref_num) {
                removed_ocg_ids.insert(oc_id);
            }
        }
    }

    let prop_refs: Vec<(Vec<u8>, u32)> = builder
        .get_object(page_id)
        .and_then(|p| p.dict_get(b"Resources"))
        .and_then(|r| r.dict_get(b"Properties"))
        .and_then(PdfVal::dict_entries)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|(k, v)| v.as_ref_num().map(|id| (k.clone(), id)))
                .collect()
        })
        .unwrap_or_default();

    for (name, oc_id) in prop_refs {
        if removed_ocg_ids.contains(&oc_id)
            || builder
                .get_object(oc_id)
                .is_some_and(|o| matches_overlay_kind(o, kind_filter))
        {
            removed_ocg_ids.insert(oc_id);
            remove_prop_names.insert(name);
        }
    }

    // Remove matching resource entries from `/Resources /XObject` and `/Resources /Properties`.
    if let Some(page) = builder.get_object_mut(page_id) {
        if let Some(entries) = page.dict_entries_mut() {
            if let Some((_, res)) = entries.iter_mut().find(|(k, _)| k.as_slice() == b"Resources") {
                if let Some(res_entries) = res.dict_entries_mut() {
                    if let Some((_, xdict)) = res_entries.iter_mut().find(|(k, _)| k.as_slice() == b"XObject") {
                        if let Some(xe) = xdict.dict_entries_mut() {
                            xe.retain(|(k, _)| !remove_xobj_names.contains(k));
                        }
                    }
                    if let Some((_, pdict)) = res_entries.iter_mut().find(|(k, _)| k.as_slice() == b"Properties") {
                        if let Some(pe) = pdict.dict_entries_mut() {
                            pe.retain(|(k, _)| !remove_prop_names.contains(k));
                        }
                    }
                }
            }
        }
    }

    // Remove matching tagged wrapper streams (draw calls AND shrink `q ... cm` / `Q`) from `/Contents`.
    let content_vals = resolve_flat_contents(builder, page_id, None, 64).unwrap_or_default();
    if !content_vals.is_empty() {
        let kept: Vec<PdfVal> = content_vals
            .into_iter()
            .filter(|v| {
                let Some(id) = v.as_ref_num() else {
                    return true;
                };
                let Some(obj) = builder.get_object(id) else {
                    return true;
                };
                let is_wathaeq_stream = matches!(
                    obj.dict_get(b"WathaeqOverlayStream"),
                    Some(PdfVal::Bool(true))
                );
                if !is_wathaeq_stream {
                    return true;
                }
                match kind_filter {
                    None => false,
                    Some(_) => !matches_overlay_kind(obj, kind_filter),
                }
            })
            .collect();
        if let Some(p) = builder.get_object_mut(page_id) {
            if kept.is_empty() {
                p.dict_remove(b"Contents");
            } else {
                p.dict_set(b"Contents", PdfVal::Array(kept));
            }
        }
    }
}

fn prune_oc_properties(
    builder: &mut PdfBuilder,
    ocp_val: PdfVal,
    kind_filter: Option<OverlayKind>,
    removed_ocg_ids: &HashSet<u32>,
) -> Option<PdfVal> {
    let mut ocp = match ocp_val {
        PdfVal::Ref(id, _) => builder.get_object(id)?.clone(),
        other => other,
    };
    let is_removed = |v: &PdfVal| -> bool {
        let Some(id) = v.as_ref_num() else {
            return false;
        };
        removed_ocg_ids.contains(&id)
            || builder
                .get_object(id)
                .is_some_and(|o| matches_overlay_kind(o, kind_filter))
    };

    let filter_arr = |val: Option<PdfVal>| -> Vec<PdfVal> {
        let resolved = match val {
            Some(PdfVal::Ref(id, _)) => builder.get_object(id).cloned(),
            other => other,
        };
        match resolved {
            Some(PdfVal::Array(items)) => items.into_iter().filter(|it| !is_removed(it)).collect(),
            _ => Vec::new(),
        }
    };

    let kept_ocgs = filter_arr(ocp.dict_remove(b"OCGs"));
    if kept_ocgs.is_empty() {
        return None;
    }
    ocp.dict_set(b"OCGs", PdfVal::Array(kept_ocgs));

    if let Some(d_raw) = ocp.dict_remove(b"D") {
        let mut d_dict = match d_raw {
            PdfVal::Ref(id, _) => builder.get_object(id).cloned().unwrap_or_else(|| PdfVal::Dict(Vec::new())),
            other => other,
        };
        for key in [b"Order".as_slice(), b"ON".as_slice(), b"OFF".as_slice()] {
            if let Some(arr_val) = d_dict.dict_remove(key) {
                let kept = filter_arr(Some(arr_val));
                if !kept.is_empty() {
                    d_dict.dict_set(key, PdfVal::Array(kept));
                }
            }
        }
        if let Some(as_raw) = d_dict.dict_remove(b"AS") {
            let as_resolved = match as_raw {
                PdfVal::Ref(id, _) => builder.get_object(id).cloned(),
                other => Some(other),
            };
            if let Some(PdfVal::Array(rules)) = as_resolved {
                let mut kept_rules = Vec::new();
                for rule_v in rules {
                    let mut rule = match rule_v {
                        PdfVal::Ref(id, _) => match builder.get_object(id).cloned() {
                            Some(d) => d,
                            None => continue,
                        },
                        other => other,
                    };
                    if let Some(rule_ocgs) = rule.dict_remove(b"OCGs") {
                        let kept = filter_arr(Some(rule_ocgs));
                        if kept.is_empty() {
                            continue;
                        }
                        rule.dict_set(b"OCGs", PdfVal::Array(kept));
                    }
                    kept_rules.push(rule);
                }
                if !kept_rules.is_empty() {
                    d_dict.dict_set(b"AS", PdfVal::Array(kept_rules));
                }
            }
        }
        ocp.dict_set(b"D", d_dict);
    }
    Some(ocp)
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
    use hayro_syntax::object::Array as HArray;
    use pdf_writer::{Content, Name, Pdf as WPdf, Rect as WRect, Ref as WRef, Str};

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

        // Strip only Bates -> header/watermark remain (3 overlays), Bates resource & stream completely removed!
        let no_bates = strip_wathaeq_overlays(&reopened, Some(OverlayKind::Bates)).unwrap();
        let doc_nb = Document::open(no_bates, Limits::standalone()).unwrap();
        assert_eq!(count_wathaeq_overlays(&doc_nb, 0).unwrap(), 3);
        let nb_text = doc_nb.page_text(0).unwrap().text.clone();
        assert!(nb_text.contains("Body One"));
        assert!(nb_text.contains("Page 1 of 2"));
        assert!(!nb_text.contains("EXH-00100"));

        // Strip ALL Wathaeq overlays -> zero overlay forms, zero shrink streams, original body intact!
        let stripped = strip_wathaeq_overlays(&reopened, None).unwrap();
        let doc_clean = Document::open(stripped, Limits::standalone()).unwrap();
        assert_eq!(count_wathaeq_overlays(&doc_clean, 0).unwrap(), 0);
        let p0_contents = doc_clean.raw_pdf().pages()[0]
            .raw()
            .get::<HArray<'_>>(b"Contents")
            .unwrap();
        assert_eq!(
            p0_contents.raw_iter().count(),
            1,
            "all overlay draw & shrink q/Q streams must be completely removed"
        );
        let clean_text = doc_clean.page_text(0).unwrap().text.clone();
        assert!(clean_text.contains("Body One"));
        assert!(!clean_text.contains("DRAFT"));
        assert!(!clean_text.contains("EXH-00100"));
    }

    #[test]
    fn incremental_overlays_preserve_indirect_resources_contents_array_and_existing_ocgs() {
        // PDF with indirect `/Resources` (obj 7), indirect `/Contents` array (obj 8 -> [5, 6]),
        // and pre-existing `/OCProperties` (obj 9)!
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [9 0 R] /D << /Order [9 0 R] /ON [9 0 R] >> >> >>\nendobj\n",
        );
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources 7 0 R /Contents 8 0 R >>\nendobj\n",
        );
        let off4 = raw.len();
        raw.extend_from_slice(
            b"4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
        );
        let s1 = b"BT /F1 12 Tf 72 720 Td (Part One Body) Tj ET";
        let off5 = raw.len();
        raw.extend_from_slice(format!("5 0 obj\n<< /Length {} >>\nstream\n", s1.len()).as_bytes());
        raw.extend_from_slice(s1);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let s2 = b"BT /F1 12 Tf 72 680 Td (Part Two Body) Tj ET";
        let off6 = raw.len();
        raw.extend_from_slice(format!("6 0 obj\n<< /Length {} >>\nstream\n", s2.len()).as_bytes());
        raw.extend_from_slice(s2);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off7 = raw.len();
        raw.extend_from_slice(b"7 0 obj\n<< /Font << /F1 4 0 R >> >>\nendobj\n");
        let off8 = raw.len();
        raw.extend_from_slice(b"8 0 obj\n[5 0 R 6 0 R]\nendobj\n");
        let off9 = raw.len();
        raw.extend_from_slice(b"9 0 obj\n<< /Type /OCG /Name (Existing Layer) >>\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 10\n");
        raw.extend_from_slice(b"0000000000 65535 f \n");
        for off in [off1, off2, off3, off4, off5, off6, off7, off8, off9] {
            raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        raw.extend_from_slice(b"trailer\n<< /Size 10 /Root 1 0 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        // First incremental stamp: one screen-visible watermark + one print-only (view-hidden) watermark
        let mut s1_sess = EditSession::open(raw.clone(), Limits::standalone()).unwrap();
        s1_sess.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Text {
                text: "STAMP-1".to_string(),
                font_size: 24.0,
                color: [0.3, 0.3, 0.3],
            },
            angle_deg: 0.0,
            show_on_screen: true,
            show_on_print: true,
            ..Default::default()
        }));
        s1_sess.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Text {
                text: "PRINT-ONLY".to_string(),
                font_size: 24.0,
                color: [0.3, 0.3, 0.3],
            },
            angle_deg: 0.0,
            show_on_screen: false,
            show_on_print: true,
            ..Default::default()
        }));
        let inc1 = s1_sess.save_bytes(SaveMode::Incremental).unwrap();
        assert!(inc1.starts_with(&raw));

        // Second incremental stamp on top of the first! Must NOT collide with WqOv1/WqOc1!
        let mut s2_sess = EditSession::open(inc1.clone(), Limits::standalone()).unwrap();
        s2_sess.add_overlay(OverlayLayer::Bates(BatesConfig {
            prefix: "B-".to_string(),
            start_number: 1,
            digits: 3,
            ..Default::default()
        }));
        let inc2 = s2_sess.save_bytes(SaveMode::Incremental).unwrap();
        assert!(inc2.starts_with(&inc1));

        let reopened = Document::open(inc2, Limits::standalone()).unwrap();
        let text = reopened.page_text(0).unwrap().text.clone();
        assert!(text.contains("Part One Body"), "indirect /Resources & /Contents array stream 1 must survive");
        assert!(text.contains("Part Two Body"), "indirect /Contents array stream 2 must survive");
        assert!(text.contains("STAMP-1"), "first visible overlay must survive second save without collision");
        assert!(!text.contains("PRINT-ONLY"), "show_on_screen=false overlay must be hidden in view state (/D /OFF)");
        assert!(text.contains("B-001"), "second overlay must be present");
        assert_eq!(count_wathaeq_overlays(&reopened, 0).unwrap(), 3);

        // Verify existing OCG was preserved, print-only OCG is in /OFF, and /AS rules exist!
        let xref = reopened.raw_pdf().xref();
        let cat = xref.get::<HDict<'_>>(xref.root_id()).unwrap();
        let ocp = cat.get::<HDict<'_>>(b"OCProperties").unwrap();
        let ocgs = ocp.get::<HArray<'_>>(b"OCGs").unwrap();
        assert_eq!(ocgs.raw_iter().count(), 4, "existing OCG + 3 new overlay OCGs must all be present");
        let d_dict = ocp.get::<HDict<'_>>(b"D").unwrap();
        assert!(d_dict.get::<HArray<'_>>(b"OFF").is_some(), "view-hidden OCG must be listed in /OFF");
        assert!(d_dict.get::<HArray<'_>>(b"AS").is_some(), "View/Print /AS usage rules must be emitted");

        // Stripping Wathaeq overlays must preserve the original unrelated OCG!
        let stripped = strip_wathaeq_overlays(&reopened, None).unwrap();
        let clean = Document::open(stripped, Limits::standalone()).unwrap();
        let clean_cat = clean.raw_pdf().xref().get::<HDict<'_>>(clean.raw_pdf().xref().root_id()).unwrap();
        let clean_ocp = clean_cat.get::<HDict<'_>>(b"OCProperties").expect("unrelated OCG must survive strip");
        assert_eq!(clean_ocp.get::<HArray<'_>>(b"OCGs").unwrap().raw_iter().count(), 1);
    }

    #[test]
    fn arabic_rtl_overlays_preserve_unicode_and_arabic_indic_digits_without_question_marks() {
        let raw = make_pdf(&["English Body", "Second Page"]);
        let mut session = EditSession::open(raw, Limits::standalone()).unwrap();
        session.add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
            header_right: "وثيقة رسمية".to_string(),
            footer_center: "صفحة <<Page>> من <<TotalPages>>".to_string(),
            rtl: true,
            ..Default::default()
        }));
        session.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Text {
                text: "سري".to_string(),
                font_size: 36.0,
                color: [0.5, 0.1, 0.1],
            },
            angle_deg: 0.0,
            ..Default::default()
        }));

        let saved = session.save_bytes(SaveMode::Compact).unwrap();
        let reopened = Document::open(saved, Limits::standalone()).unwrap();
        let text0 = reopened.page_text(0).unwrap().text.clone();
        assert!(!text0.contains('?'), "Arabic overlay text must NEVER degrade to '?': {text0}");
        assert!(text0.contains('١'), "RTL page number must preserve Arabic-Indic ١: {text0}");
        assert!(text0.contains('٢'), "RTL total pages must preserve Arabic-Indic ٢: {text0}");
        assert!(text0.contains("وثيقة") || text0.contains("رسمية"), "Arabic header must extract cleanly: {text0}");
        assert!(text0.contains("سري"), "Arabic watermark must extract cleanly: {text0}");
    }

    #[test]
    fn svg_and_pdf_page_watermarks_apply_cleanly() {
        let raw = make_pdf(&["Target Page"]);
        let stamp_pdf = make_pdf(&["STAMP PDF VECTOR"]);
        let svg = br##"<svg viewBox="0 0 100 100"><rect x="10" y="10" width="80" height="80" fill="#aa2222" stroke="black" stroke-width="2"/><circle cx="50" cy="50" r="20" fill="none" stroke="blue"/></svg>"##;

        let mut session = EditSession::open(raw, Limits::standalone()).unwrap();
        session.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::PdfPage {
                bytes: stamp_pdf,
                page_index: 0,
            },
            angle_deg: 0.0,
            opacity: 0.5,
            ..Default::default()
        }));
        session.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Svg {
                bytes: svg.to_vec(),
            },
            angle_deg: 15.0,
            opacity: 0.4,
            ..Default::default()
        }));

        let saved = session.save_bytes(SaveMode::Compact).unwrap();
        let reopened = Document::open(saved, Limits::standalone()).unwrap();
        assert_eq!(count_wathaeq_overlays(&reopened, 0).unwrap(), 2);
        let text = reopened.page_text(0).unwrap().text.clone();
        assert!(text.contains("Target Page"));
        assert!(text.contains("STAMP PDF VECTOR"));
    }

    #[test]
    fn bates_batch_deduplicates_pages_checks_overflow_and_preserves_metadata_and_bookmarks() {
        let mut p = WPdf::new();
        p.catalog(WRef::new(1)).pages(WRef::new(2)).outlines(WRef::new(7));
        p.pages(WRef::new(2)).kids([WRef::new(3), WRef::new(5)]).count(2);
        p.type1_font(WRef::new(9)).base_font(Name(b"Helvetica"));
        let mut c1 = Content::new();
        c1.begin_text().set_font(Name(b"F1"), 12.0).next_line(72.0, 700.0).show(Str(b"Doc1P1")).end_text();
        p.stream(WRef::new(4), &c1.finish());
        p.page(WRef::new(3)).parent(WRef::new(2)).media_box(WRect::new(0.0, 0.0, 612.0, 792.0)).contents(WRef::new(4)).resources().fonts().pair(Name(b"F1"), WRef::new(9));
        let mut c2 = Content::new();
        c2.begin_text().set_font(Name(b"F1"), 12.0).next_line(72.0, 700.0).show(Str(b"Doc1P2")).end_text();
        p.stream(WRef::new(6), &c2.finish());
        p.page(WRef::new(5)).parent(WRef::new(2)).media_box(WRect::new(0.0, 0.0, 612.0, 792.0)).contents(WRef::new(6)).resources().fonts().pair(Name(b"F1"), WRef::new(9));
        p.outline(WRef::new(7)).first(WRef::new(8)).last(WRef::new(8)).count(1);
        p.outline_item(WRef::new(8)).parent(WRef::new(7)).title(pdf_writer::TextStr("Bookmark Kept")).dest().page(WRef::new(3)).fit();
        p.document_info(WRef::new(10)).title(pdf_writer::TextStr("Legal Exhibit"));
        let d1 = Document::open(p.finish(), Limits::standalone()).unwrap();
        let d2 = Document::open(make_pdf(&["F2P1", "F2P2"]), Limits::standalone()).unwrap();

        // Duplicate selection `[0, 0, 1]` must stamp exactly 2 unique pages and match log!
        let cfg = BatesConfig {
            prefix: "CASE-".to_string(),
            suffix: "-A".to_string(),
            start_number: 1,
            digits: 4,
            pages: Some(vec![0, 0, 1]),
            ..Default::default()
        };
        let (outputs, log) =
            apply_bates_batch(&[(&d1, "Exhibit1.pdf"), (&d2, "Exhibit2.pdf")], &cfg, Limits::standalone())
                .expect("bates batch");

        assert_eq!(log.entries[0].stamped_pages, 2);
        assert_eq!(log.entries[0].first_bates, "CASE-0001-A");
        assert_eq!(log.entries[0].last_bates, "CASE-0002-A");
        assert_eq!(log.entries[1].first_bates, "CASE-0003-A");
        assert_eq!(log.entries[1].last_bates, "CASE-0004-A");
        assert_eq!(log.next_number, 5);

        let out1 = Document::open(outputs[0].clone(), Limits::standalone()).unwrap();
        assert_eq!(out1.outline().len(), 1, "bates batch must preserve bookmarks");
        assert_eq!(out1.outline()[0].title, "Bookmark Kept");
        assert_eq!(out1.metadata().title.as_deref(), Some("Legal Exhibit"));

        // Counter overflow must return Err(BudgetExceeded)!
        let overflow_cfg = BatesConfig {
            start_number: u64::MAX,
            pages: None,
            ..Default::default()
        };
        assert!(matches!(
            apply_bates_batch(&[(&d1, "Overflow.pdf")], &overflow_cfg, Limits::standalone()),
            Err(Error::BudgetExceeded(_))
        ));
    }
}
