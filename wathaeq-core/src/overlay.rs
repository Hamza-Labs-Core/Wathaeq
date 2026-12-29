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

#[cfg(feature = "write-text")]
pub(crate) mod form_text;
#[cfg(not(feature = "write-text"))]
#[path = "overlay/no_text.rs"]
pub(crate) mod form_text;
pub(crate) mod wrap;
pub mod recognized;
pub(crate) mod contents;

use self::form_text::{can_write, TextFont};
use crate::document::Document;
use crate::error::{Error, Result};
use crate::image_io::decode_image;
use crate::limits::Limits;
use crate::shaping::{is_mark as is_arabic_transparent, reverse_rtl_clusters, ARABIC_FONT};
use crate::pages::{apply_overlays_compact_preserving, to_arabic_indic, OverlayLayer};
use crate::writer::{
    convert_maybe_ref_preserving, inspect_pdf_base_xref, PdfBuilder, PdfCopier, PdfVal, Written,
};
use hayro_syntax::object::{
    Array as HArray, Dict as HDict, MaybeRef, Name as HName, Object as HObject, ObjectIdentifier,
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
    /// Number of the first page of the document for `<<Page>>` (default `1`). Numbers that
    /// start further on count back from there, wrapping below zero.
    pub start_page_num: usize,
    /// Document filename substituted for `<<Filename>>`.
    pub filename: String,
    /// Explicit Gregorian `(year, month, day)` for `<<Date>>` and `<<HijriDate>>`.
    /// With `None`, native builds use the current UTC date and wasm32 leaves both tokens intact.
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
        /// Base font size in points (default `48.0`). Zero makes the text span the page,
        /// whatever its length.
        font_size: f32,
        /// RGB fill color (`0.0..=1.0`).
        color: [f32; 3],
    },
    /// Solid fill underneath the entire visible page.
    Background {
        /// RGB channels in 0..=1.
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
    /// Horizontal shift from center as a fraction of visible width, positive right.
    pub offset_x: f32,
    /// Vertical shift from center as a fraction of visible height, positive down.
    pub offset_y: f32,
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
            offset_x: 0.,
            offset_y: 0.,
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
    /// A part could not be read to its end, so content from other or deleted pages may remain.
    pub unclear: bool,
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
#[cfg(not(target_arch = "wasm32"))]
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
/// On wasm32, supply `date_ymd` to expand date tokens. Other targets default to the current UTC date.
pub fn expand_overlay_tokens(
    template: &str,
    page_num: usize,
    total_pages: usize,
    filename: &str,
    date_ymd: Option<(i32, u32, u32)>,
    arabic_digits: bool,
) -> String {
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
    let mut text = template
        .replace("<<Page>>", &page_s)
        .replace("<<TotalPages>>", &total_s);
    #[cfg(not(target_arch = "wasm32"))]
    let date_ymd = date_ymd.or_else(|| Some(current_utc_ymd()));
    if let Some((y, m, d)) = date_ymd {
        let (hy, hm, hd) = gregorian_to_hijri(y, m, d);
        text = text
            .replace("<<Date>>", &format!("{y:04}-{m:02}-{d:02}"))
            .replace("<<HijriDate>>", &format!("{hy:04}-{hm:02}-{hd:02} H"));
    }
    text.replace("<<Filename>>", filename)
}

// ============================================================================
// Unicode / Arabic Contextual Shaping, BiDi Visual Reordering & Font Emission
// ============================================================================

/// Standard Helvetica AFM advance widths in 1/1000 em for printable ASCII `0x20..=0x7E`.
pub(crate) const HELVETICA_WIDTHS: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, 556, 556, 556,
    556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, 1015, 667, 667, 722, 722, 667,
    611, 778, 722, 278, 500, 667, 556, 833, 722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667,
    667, 611, 278, 278, 278, 469, 556, 333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500,
    222, 833, 556, 556, 556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584,
];

/// Whether every reader has the letters of this text, so that no font has to be written for it.
#[cfg(not(feature = "write-text"))]
fn is_plain(text: &str, rtl: bool, font: Option<&[u8]>) -> bool {
    font.is_none() && !rtl && is_pure_ascii_printable(text)
}

/// Says so when this build cannot write the text of `layer`. Nobody should find out at the save
/// that a stamp they took for done keeps the whole file from being saved.
pub(crate) fn check_text(layer: &OverlayLayer) -> Result<()> {
    #[cfg(feature = "write-text")]
    let _ = layer;
    #[cfg(not(feature = "write-text"))]
    {
        let plain = match layer {
            OverlayLayer::HeaderFooter(cfg) => {
                let slots = [
                    &cfg.header_left,
                    &cfg.header_center,
                    &cfg.header_right,
                    &cfg.footer_left,
                    &cfg.footer_center,
                    &cfg.footer_right,
                ];
                slots.iter().all(|slot| {
                    // Any number of pages has the same digits.
                    let text =
                        expand_overlay_tokens(slot, 1, 1, &cfg.filename, cfg.date_ymd, cfg.rtl);
                    slot.trim().is_empty() || is_plain(&text, cfg.rtl, cfg.font_bytes.as_deref())
                })
            }
            OverlayLayer::Watermark(cfg) => match &cfg.content {
                WatermarkContent::Text { text, .. } => {
                    is_plain(text, false, cfg.font_bytes.as_deref())
                }
                _ => true,
            },
            OverlayLayer::Bates(cfg) => is_plain(
                &cfg.format_number(cfg.start_number),
                false,
                cfg.font_bytes.as_deref(),
            ),
        };
        if !plain {
            tracing::warn!("a stamp needs a font, and this build writes none");
            return Err(Error::NoTextWriting);
        }
    }
    Ok(())
}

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
                reverse_rtl_clusters(&mut run_indices, |&idx| {
                    is_arabic_transparent(shaped_logical[idx].0)
                });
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
pub(crate) fn build_tounicode_cmap(mappings: &[(u16, String)], two_byte: bool) -> PdfVal {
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

/// Decompose an Arabic Presentation Form-B character (`\u{FE80}..=\u{FEFC}`) back to its
/// `(base_arabic_char, form_kind)` where `form_kind`: `0 = isol, 1 = fina, 2 = init, 3 = medi`.
fn arabic_presentation_to_base_and_form(ch: char) -> Option<(char, u8)> {
    let cp = ch as u32;
    let mapped = match cp {
        0xFE80 => ('\u{0621}', 0), // ء
        0xFE81 => ('\u{0622}', 0),
        0xFE82 => ('\u{0622}', 1), // آ
        0xFE83 => ('\u{0623}', 0),
        0xFE84 => ('\u{0623}', 1), // أ
        0xFE85 => ('\u{0624}', 0),
        0xFE86 => ('\u{0624}', 1), // ؤ
        0xFE87 => ('\u{0625}', 0),
        0xFE88 => ('\u{0625}', 1), // إ
        0xFE89 => ('\u{0626}', 0),
        0xFE8A => ('\u{0626}', 1),
        0xFE8B => ('\u{0626}', 2),
        0xFE8C => ('\u{0626}', 3), // ئ
        0xFE8D => ('\u{0627}', 0),
        0xFE8E => ('\u{0627}', 1), // ا
        0xFE8F => ('\u{0628}', 0),
        0xFE90 => ('\u{0628}', 1),
        0xFE91 => ('\u{0628}', 2),
        0xFE92 => ('\u{0628}', 3), // ب
        0xFE93 => ('\u{0629}', 0),
        0xFE94 => ('\u{0629}', 1), // ة
        0xFE95 => ('\u{062A}', 0),
        0xFE96 => ('\u{062A}', 1),
        0xFE97 => ('\u{062A}', 2),
        0xFE98 => ('\u{062A}', 3), // ت
        0xFE99 => ('\u{062B}', 0),
        0xFE9A => ('\u{062B}', 1),
        0xFE9B => ('\u{062B}', 2),
        0xFE9C => ('\u{062B}', 3), // ث
        0xFE9D => ('\u{062C}', 0),
        0xFE9E => ('\u{062C}', 1),
        0xFE9F => ('\u{062C}', 2),
        0xFEA0 => ('\u{062C}', 3), // ج
        0xFEA1 => ('\u{062D}', 0),
        0xFEA2 => ('\u{062D}', 1),
        0xFEA3 => ('\u{062D}', 2),
        0xFEA4 => ('\u{062D}', 3), // ح
        0xFEA5 => ('\u{062E}', 0),
        0xFEA6 => ('\u{062E}', 1),
        0xFEA7 => ('\u{062E}', 2),
        0xFEA8 => ('\u{062E}', 3), // خ
        0xFEA9 => ('\u{062F}', 0),
        0xFEAA => ('\u{062F}', 1), // د
        0xFEAB => ('\u{0630}', 0),
        0xFEAC => ('\u{0630}', 1), // ذ
        0xFEAD => ('\u{0631}', 0),
        0xFEAE => ('\u{0631}', 1), // ر
        0xFEAF => ('\u{0632}', 0),
        0xFEB0 => ('\u{0632}', 1), // ز
        0xFEB1 => ('\u{0633}', 0),
        0xFEB2 => ('\u{0633}', 1),
        0xFEB3 => ('\u{0633}', 2),
        0xFEB4 => ('\u{0633}', 3), // س
        0xFEB5 => ('\u{0634}', 0),
        0xFEB6 => ('\u{0634}', 1),
        0xFEB7 => ('\u{0634}', 2),
        0xFEB8 => ('\u{0634}', 3), // ش
        0xFEB9 => ('\u{0635}', 0),
        0xFEBA => ('\u{0635}', 1),
        0xFEBB => ('\u{0635}', 2),
        0xFEBC => ('\u{0635}', 3), // ص
        0xFEBD => ('\u{0636}', 0),
        0xFEBE => ('\u{0636}', 1),
        0xFEBF => ('\u{0636}', 2),
        0xFEC0 => ('\u{0636}', 3), // ض
        0xFEC1 => ('\u{0637}', 0),
        0xFEC2 => ('\u{0637}', 1),
        0xFEC3 => ('\u{0637}', 2),
        0xFEC4 => ('\u{0637}', 3), // ط
        0xFEC5 => ('\u{0638}', 0),
        0xFEC6 => ('\u{0638}', 1),
        0xFEC7 => ('\u{0638}', 2),
        0xFEC8 => ('\u{0638}', 3), // ظ
        0xFEC9 => ('\u{0639}', 0),
        0xFECA => ('\u{0639}', 1),
        0xFECB => ('\u{0639}', 2),
        0xFECC => ('\u{0639}', 3), // ع
        0xFECD => ('\u{063A}', 0),
        0xFECE => ('\u{063A}', 1),
        0xFECF => ('\u{063A}', 2),
        0xFED0 => ('\u{063A}', 3), // غ
        0xFED1 => ('\u{0641}', 0),
        0xFED2 => ('\u{0641}', 1),
        0xFED3 => ('\u{0641}', 2),
        0xFED4 => ('\u{0641}', 3), // ف
        0xFED5 => ('\u{0642}', 0),
        0xFED6 => ('\u{0642}', 1),
        0xFED7 => ('\u{0642}', 2),
        0xFED8 => ('\u{0642}', 3), // ق
        0xFED9 => ('\u{0643}', 0),
        0xFEDA => ('\u{0643}', 1),
        0xFEDB => ('\u{0643}', 2),
        0xFEDC => ('\u{0643}', 3), // ك
        0xFEDD => ('\u{0644}', 0),
        0xFEDE => ('\u{0644}', 1),
        0xFEDF => ('\u{0644}', 2),
        0xFEE0 => ('\u{0644}', 3), // ل
        0xFEE1 => ('\u{0645}', 0),
        0xFEE2 => ('\u{0645}', 1),
        0xFEE3 => ('\u{0645}', 2),
        0xFEE4 => ('\u{0645}', 3), // م
        0xFEE5 => ('\u{0646}', 0),
        0xFEE6 => ('\u{0646}', 1),
        0xFEE7 => ('\u{0646}', 2),
        0xFEE8 => ('\u{0646}', 3), // ن
        0xFEE9 => ('\u{0647}', 0),
        0xFEEA => ('\u{0647}', 1),
        0xFEEB => ('\u{0647}', 2),
        0xFEEC => ('\u{0647}', 3), // ه
        0xFEED => ('\u{0648}', 0),
        0xFEEE => ('\u{0648}', 1), // و
        0xFEEF => ('\u{0649}', 0),
        0xFEF0 => ('\u{0649}', 1), // ى
        0xFEF1 => ('\u{064A}', 0),
        0xFEF2 => ('\u{064A}', 1),
        0xFEF3 => ('\u{064A}', 2),
        0xFEF4 => ('\u{064A}', 3), // ي
        _ => return None,
    };
    Some(mapped)
}

/// Distinct calligraphic vector outline generator for every supported Arabic letter & contextual
/// form, Lam-Alef ligatures, Arabic-Indic digits, ASCII printable letters/digits/punctuation,
/// and common symbols. Returns `Err` for scripts that require a custom TrueType font (`--font`).
fn type3_glyph_ops_and_width(ch: char) -> Result<(u16, Vec<u8>)> {
    if ch == ' ' || ch == '\u{00A0}' {
        return Ok((280, b"280 0 d0\n".to_vec()));
    }
    // Arabic tashkeel / combining diacritics (zero-width marks above/below baseline).
    if matches!(ch as u32, 0x064B..=0x0655 | 0x0670) {
        let mark = match ch {
            '\u{064E}' => "120 680 m 260 740 l S",                 // Fatha
            '\u{064D}' => "120 -60 m 260 0 l 120 10 m 260 70 l S", // Kasratan
            '\u{0650}' => "120 -60 m 260 0 l S",                   // Kasra
            '\u{064F}' => "180 700 m 240 760 l 220 660 l S",       // Damma
            '\u{0651}' => "110 720 m 150 670 l 190 720 l 230 670 l 270 720 l S", // Shadda
            '\u{0652}' => "160 670 60 60 re S",                    // Sukun
            _ => "120 710 m 260 760 l 120 670 m 260 720 l S",
        };
        return Ok((
            0,
            format!("0 0 0 -100 300 800 d1\n44 w 1 J 1 j\n{mark}\n").into_bytes(),
        ));
    }

    let code = ch as u32;
    let (width, path): (u16, String) = if let Some((base, form)) =
        arabic_presentation_to_base_and_form(ch)
            .or_else(|| matches!(code, 0x0621..=0x063A | 0x0641..=0x064A).then_some((ch, 0)))
    {
        // Distinct contextual calligraphic stroke geometry per Arabic letter with letter-specific
        // baseline joining anchors (`y = 200`) reaching cleanly from `x = 0` (left join) to
        // `x = w` (right join) with zero gaps between adjacent glyphs.
        let (w, body): (u16, String) = match (base, form) {
            ('\u{0621}', _) => (360, "240 420 m 120 420 l 120 300 l 260 280 l 100 200 l S".to_string()), // ء
            // Alef family (right-joining only: stem anchored at baseline y=200; final extends right to w)
            ('\u{0627}', 1) => (280, "140 680 m 140 200 l 280 200 l S".to_string()),
            ('\u{0627}', _) => (280, "140 200 m 140 680 l S".to_string()),
            ('\u{0622}', 1) => (320, "160 640 m 160 200 l 320 200 l 70 720 m 130 760 l 190 710 l 250 750 l S".to_string()),
            ('\u{0622}', _) => (320, "160 200 m 160 640 l 70 720 m 130 760 l 190 710 l 250 750 l S".to_string()),
            ('\u{0623}', 1) => (320, "160 600 m 160 200 l 320 200 l 220 720 m 120 720 l 120 660 l 220 650 l S".to_string()),
            ('\u{0623}', _) => (320, "160 200 m 160 600 l 220 720 m 120 720 l 120 660 l 220 650 l S".to_string()),
            ('\u{0625}', 1) => (320, "160 680 m 160 200 l 320 200 l 220 80 m 120 80 l 120 20 l 220 10 l S".to_string()),
            ('\u{0625}', _) => (320, "160 200 m 160 680 l 220 80 m 120 80 l 120 20 l 220 10 l S".to_string()),
            // Ba / Ta / Tha (distinct isolated, final, initial, medial tooth forms)
            ('\u{0628}', 2) => (380, "300 320 m 300 200 l 0 200 l S 220 80 55 55 re f".to_string()),
            ('\u{0628}', 3) => (380, "0 200 m 380 200 l 190 200 m 190 320 l S 162 80 55 55 re f".to_string()),
            ('\u{0628}', 1) => (580, "80 320 m 80 200 l 580 200 l 500 200 m 500 320 l S 270 80 55 55 re f".to_string()),
            ('\u{0628}', _) => (580, "80 320 m 80 200 l 500 200 l 500 320 l S 270 80 55 55 re f".to_string()),
            ('\u{062A}', 2) => (380, "300 320 m 300 200 l 0 200 l S 190 420 50 50 re f 280 420 50 50 re f".to_string()),
            ('\u{062A}', 3) => (380, "0 200 m 380 200 l 190 200 m 190 320 l S 120 420 50 50 re f 210 420 50 50 re f".to_string()),
            ('\u{062A}', 1) => (580, "80 320 m 80 200 l 580 200 l 500 200 m 500 320 l S 220 420 50 50 re f 310 420 50 50 re f".to_string()),
            ('\u{062A}', _) => (580, "80 320 m 80 200 l 500 200 l 500 320 l S 220 420 50 50 re f 310 420 50 50 re f".to_string()),
            ('\u{062B}', 2) => (380, "300 320 m 300 200 l 0 200 l S 185 400 45 45 re f 285 400 45 45 re f 235 480 45 45 re f".to_string()),
            ('\u{062B}', 3) => (380, "0 200 m 380 200 l 190 200 m 190 320 l S 115 400 45 45 re f 215 400 45 45 re f 165 480 45 45 re f".to_string()),
            ('\u{062B}', 1) => (580, "80 320 m 80 200 l 580 200 l 500 200 m 500 320 l S 210 400 45 45 re f 320 400 45 45 re f 265 480 45 45 re f".to_string()),
            ('\u{062B}', _) => (580, "80 320 m 80 200 l 500 200 l 500 320 l S 210 400 45 45 re f 320 400 45 45 re f 265 480 45 45 re f".to_string()),
            // Jeem / Ha / Kha
            ('\u{062C}', 2) => (480, "180 380 m 400 380 l 260 200 l 0 200 l S 220 80 55 55 re f".to_string()),
            ('\u{062C}', 3) => (480, "140 380 m 360 380 l 220 200 l 0 200 l 220 200 m 480 200 l S 220 80 55 55 re f".to_string()),
            ('\u{062C}', 1) => (560, "120 420 m 420 420 l 180 200 l 160 80 l 440 80 l 180 200 m 560 200 l S 280 120 55 55 re f".to_string()),
            ('\u{062C}', _) => (560, "120 460 m 440 460 l 160 260 l 140 100 l 440 80 l S 280 200 55 55 re f".to_string()),
            ('\u{062D}', 2) => (480, "180 380 m 400 380 l 260 200 l 0 200 l S".to_string()),
            ('\u{062D}', 3) => (480, "140 380 m 360 380 l 220 200 l 0 200 l 220 200 m 480 200 l S".to_string()),
            ('\u{062D}', 1) => (560, "120 420 m 420 420 l 180 200 l 160 80 l 440 80 l 180 200 m 560 200 l S".to_string()),
            ('\u{062D}', _) => (560, "120 460 m 440 460 l 160 260 l 140 100 l 440 80 l S".to_string()),
            ('\u{062E}', 2) => (480, "180 380 m 400 380 l 260 200 l 0 200 l S 260 470 55 55 re f".to_string()),
            ('\u{062E}', 3) => (480, "140 380 m 360 380 l 220 200 l 0 200 l 220 200 m 480 200 l S 220 470 55 55 re f".to_string()),
            ('\u{062E}', 1) => (560, "120 420 m 420 420 l 180 200 l 160 80 l 440 80 l 180 200 m 560 200 l S 260 520 55 55 re f".to_string()),
            ('\u{062E}', _) => (560, "120 460 m 440 460 l 160 260 l 140 100 l 440 80 l S 260 560 55 55 re f".to_string()),
            // Dal / Thal (right-joining only)
            ('\u{062F}', 1) => (440, "120 440 m 340 360 l 340 200 l 120 200 l 340 200 m 440 200 l S".to_string()),
            ('\u{062F}', _) => (440, "120 440 m 340 360 l 340 200 l 120 200 l S".to_string()),
            ('\u{0630}', 1) => (440, "120 440 m 340 360 l 340 200 l 120 200 l 340 200 m 440 200 l S 220 520 55 55 re f".to_string()),
            ('\u{0630}', _) => (440, "120 440 m 340 360 l 340 200 l 120 200 l S 220 520 55 55 re f".to_string()),
            // Ra / Zay (right-joining only; passes directly through (300, 200))
            ('\u{0631}', 1) => (400, "300 360 m 300 200 l 160 60 l 80 40 l 300 200 m 400 200 l S".to_string()),
            ('\u{0631}', _) => (400, "300 360 m 300 200 l 160 60 l 80 40 l S".to_string()),
            ('\u{0632}', 1) => (400, "300 360 m 300 200 l 160 60 l 80 40 l 300 200 m 400 200 l S 240 450 55 55 re f".to_string()),
            ('\u{0632}', _) => (400, "300 360 m 300 200 l 160 60 l 80 40 l S 240 450 55 55 re f".to_string()),
            // Seen / Sheen (initial & medial omit descending bowl and join smoothly on y=200)
            ('\u{0633}', 2) => (520, "460 340 m 460 200 l 320 200 l 320 340 l 320 200 m 180 200 l 180 340 l 180 200 m 0 200 l S".to_string()),
            ('\u{0633}', 3) => (560, "0 200 m 560 200 l 440 200 m 440 340 l 300 200 m 300 340 l 160 200 m 160 340 l S".to_string()),
            ('\u{0633}', 1) => (680, "620 340 m 620 200 l 680 200 l 620 200 m 500 200 l 500 340 l 500 200 m 380 200 l 380 340 l 380 200 m 260 200 l 260 90 l 80 90 l 80 260 l S".to_string()),
            ('\u{0633}', _) => (680, "620 340 m 620 200 l 500 200 l 500 340 l 500 200 m 380 200 l 380 340 l 380 200 m 260 200 l 260 90 l 80 90 l 80 260 l S".to_string()),
            ('\u{0634}', 2) => (520, "460 340 m 460 200 l 320 200 l 320 340 l 320 200 m 180 200 l 180 340 l 180 200 m 0 200 l S 260 420 45 45 re f 360 420 45 45 re f 310 500 45 45 re f".to_string()),
            ('\u{0634}', 3) => (560, "0 200 m 560 200 l 440 200 m 440 340 l 300 200 m 300 340 l 160 200 m 160 340 l S 240 420 45 45 re f 340 420 45 45 re f 290 500 45 45 re f".to_string()),
            ('\u{0634}', 1) => (680, "620 340 m 620 200 l 680 200 l 620 200 m 500 200 l 500 340 l 500 200 m 380 200 l 380 340 l 380 200 m 260 200 l 260 90 l 80 90 l 80 260 l S 420 420 45 45 re f 520 420 45 45 re f 470 500 45 45 re f".to_string()),
            ('\u{0634}', _) => (680, "620 340 m 620 200 l 500 200 l 500 340 l 500 200 m 380 200 l 380 340 l 380 200 m 260 200 l 260 90 l 80 90 l 80 260 l S 420 420 45 45 re f 520 420 45 45 re f 470 500 45 45 re f".to_string()),
            // Sad / Dad
            ('\u{0635}', 2) => (520, "0 200 m 440 200 l 440 360 l 260 380 l 120 200 l S".to_string()),
            ('\u{0635}', 3) => (560, "0 200 m 560 200 l 460 200 m 460 360 l 280 380 l 140 200 l S".to_string()),
            ('\u{0635}', 1) => (660, "260 200 m 660 200 l 580 200 m 580 360 l 400 380 l 260 200 l 260 90 l 80 90 l 80 260 l S".to_string()),
            ('\u{0635}', _) => (660, "260 200 m 580 200 l 580 360 l 400 380 l 260 200 l 260 90 l 80 90 l 80 260 l S".to_string()),
            ('\u{0636}', 2) => (520, "0 200 m 440 200 l 440 360 l 260 380 l 120 200 l S 280 470 55 55 re f".to_string()),
            ('\u{0636}', 3) => (560, "0 200 m 560 200 l 460 200 m 460 360 l 280 380 l 140 200 l S 300 470 55 55 re f".to_string()),
            ('\u{0636}', 1) => (660, "260 200 m 660 200 l 580 200 m 580 360 l 400 380 l 260 200 l 260 90 l 80 90 l 80 260 l S 420 470 55 55 re f".to_string()),
            ('\u{0636}', _) => (660, "260 200 m 580 200 l 580 360 l 400 380 l 260 200 l 260 90 l 80 90 l 80 260 l S 420 470 55 55 re f".to_string()),
            // Ta / Zha (already on y=200 from x=100..500)
            ('\u{0637}', 1) => (580, "100 200 m 580 200 l 500 200 m 500 360 l 300 380 l 100 200 l 280 200 m 280 680 l S".to_string()),
            ('\u{0637}', 2) => (580, "0 200 m 500 200 l 500 360 l 300 380 l 100 200 l 280 200 m 280 680 l S".to_string()),
            ('\u{0637}', 3) => (580, "0 200 m 580 200 l 500 200 m 500 360 l 300 380 l 100 200 l 280 200 m 280 680 l S".to_string()),
            ('\u{0637}', _) => (580, "100 200 m 500 200 l 500 360 l 300 380 l 100 200 l 280 200 m 280 680 l S".to_string()),
            ('\u{0638}', 1) => (580, "100 200 m 580 200 l 500 200 m 500 360 l 300 380 l 100 200 l 280 200 m 280 680 l S 420 500 55 55 re f".to_string()),
            ('\u{0638}', 2) => (580, "0 200 m 500 200 l 500 360 l 300 380 l 100 200 l 280 200 m 280 680 l S 420 500 55 55 re f".to_string()),
            ('\u{0638}', 3) => (580, "0 200 m 580 200 l 500 200 m 500 360 l 300 380 l 100 200 l 280 200 m 280 680 l S 420 500 55 55 re f".to_string()),
            ('\u{0638}', _) => (580, "100 200 m 500 200 l 500 360 l 300 380 l 100 200 l 280 200 m 280 680 l S 420 500 55 55 re f".to_string()),
            // Ain / Ghain
            ('\u{0639}', 2) => (460, "380 420 m 180 420 l 180 200 l 0 200 l S".to_string()),
            ('\u{0639}', 3) => (460, "0 200 m 460 200 l 160 200 m 160 380 l 320 380 l 320 200 l S".to_string()),
            ('\u{0639}', 1) => (520, "360 360 m 200 360 l 200 200 l 140 80 l 440 80 l 200 200 m 520 200 l S".to_string()),
            ('\u{0639}', _) => (520, "420 460 m 200 460 l 180 320 l 400 300 l 140 200 l 140 60 l 440 60 l S".to_string()),
            ('\u{063A}', 2) => (460, "380 420 m 180 420 l 180 200 l 0 200 l S 240 500 55 55 re f".to_string()),
            ('\u{063A}', 3) => (460, "0 200 m 460 200 l 160 200 m 160 380 l 320 380 l 320 200 l S 215 470 55 55 re f".to_string()),
            ('\u{063A}', 1) => (520, "360 360 m 200 360 l 200 200 l 140 80 l 440 80 l 200 200 m 520 200 l S 260 460 55 55 re f".to_string()),
            ('\u{063A}', _) => (520, "420 460 m 200 460 l 180 320 l 400 300 l 140 200 l 140 60 l 440 60 l S 280 560 55 55 re f".to_string()),
            // Fa / Qaf
            ('\u{0641}', 2) => (460, "280 320 110 110 re S 390 320 m 390 200 l 0 200 l S 305 500 55 55 re f".to_string()),
            ('\u{0641}', 3) => (460, "180 320 110 110 re S 0 200 m 460 200 l 235 200 m 235 320 l S 205 500 55 55 re f".to_string()),
            ('\u{0641}', 1) => (580, "420 360 110 110 re S 530 360 m 530 200 l 580 200 l 530 200 m 80 200 l 80 310 l S 445 540 55 55 re f".to_string()),
            ('\u{0641}', _) => (580, "420 360 110 110 re S 530 360 m 530 200 l 80 200 l 80 310 l S 445 540 55 55 re f".to_string()),
            ('\u{0642}', 2) => (460, "280 320 110 110 re S 390 320 m 390 200 l 0 200 l S 270 500 48 48 re f 360 500 48 48 re f".to_string()),
            ('\u{0642}', 3) => (460, "180 320 110 110 re S 0 200 m 460 200 l 235 200 m 235 320 l S 170 500 48 48 re f 260 500 48 48 re f".to_string()),
            ('\u{0642}', 1) => (560, "380 360 110 110 re S 490 360 m 490 100 l 100 100 l 100 280 l 490 200 m 560 200 l S 375 540 48 48 re f 465 540 48 48 re f".to_string()),
            ('\u{0642}', _) => (560, "380 360 110 110 re S 490 360 m 490 100 l 100 100 l 100 280 l S 375 540 48 48 re f 465 540 48 48 re f".to_string()),
            // Kaf
            ('\u{0643}', 2) => (460, "380 560 m 200 420 l 360 300 l 360 200 l 0 200 l S".to_string()),
            ('\u{0643}', 3) => (480, "380 560 m 200 420 l 360 300 l 360 200 l 0 200 l 360 200 m 480 200 l S".to_string()),
            ('\u{0643}', 1) => (560, "460 660 m 460 200 l 560 200 l 460 200 m 100 200 l 100 310 l 240 460 m 340 520 l 260 360 l 360 400 l S".to_string()),
            ('\u{0643}', _) => (560, "460 660 m 460 200 l 100 200 l 100 310 l 240 460 m 340 520 l 260 360 l 360 400 l S".to_string()),
            // Lam
            ('\u{0644}', 2) => (340, "240 680 m 240 200 l 0 200 l S".to_string()),
            ('\u{0644}', 3) => (360, "180 680 m 180 200 l 0 200 m 360 200 l S".to_string()),
            ('\u{0644}', 1) => (420, "320 680 m 320 120 l 100 120 l 100 280 l 320 200 m 420 200 l S".to_string()),
            ('\u{0644}', _) => (420, "320 680 m 320 120 l 100 120 l 100 280 l S".to_string()),
            // Meem
            ('\u{0645}', 2) => (440, "200 200 150 150 re S 200 200 m 0 200 l S".to_string()),
            ('\u{0645}', 3) => (460, "160 200 150 150 re S 0 200 m 460 200 l S".to_string()),
            ('\u{0645}', 1) => (500, "240 200 160 160 re S 240 200 m 120 200 l 120 60 l 400 200 m 500 200 l S".to_string()),
            ('\u{0645}', _) => (500, "240 200 160 160 re S 240 200 m 120 200 l 120 60 l S".to_string()),
            // Noon
            ('\u{0646}', 2) => (380, "300 320 m 300 200 l 0 200 l S 250 420 55 55 re f".to_string()),
            ('\u{0646}', 3) => (380, "0 200 m 380 200 l 190 200 m 190 320 l S 162 420 55 55 re f".to_string()),
            ('\u{0646}', 1) => (520, "440 340 m 440 120 l 100 120 l 100 340 l 440 200 m 520 200 l S 245 310 55 55 re f".to_string()),
            ('\u{0646}', _) => (520, "440 340 m 440 120 l 100 120 l 100 340 l S 245 310 55 55 re f".to_string()),
            // Ha / Ta Marbuta
            ('\u{0647}', 2) => (460, "180 200 200 200 re S 180 200 m 0 200 l S".to_string()),
            ('\u{0647}', 3) => (460, "140 140 180 260 re S 0 200 m 460 200 l S".to_string()),
            ('\u{0647}', 1) => (460, "120 200 220 220 re S 120 310 m 340 310 l 340 200 m 460 200 l S".to_string()),
            ('\u{0647}', _) => (460, "120 200 220 220 re S 120 310 m 340 310 l S".to_string()),
            ('\u{0629}', 1) => (460, "120 200 220 220 re S 340 200 m 460 200 l S 160 510 48 48 re f 250 510 48 48 re f".to_string()),
            ('\u{0629}', _) => (460, "120 200 220 220 re S 160 510 48 48 re f 250 510 48 48 re f".to_string()),
            // Waw / Waw-Hamza (right-joining only)
            ('\u{0648}', 1) => (460, "200 280 150 150 re S 350 280 m 350 200 l 310 120 l 140 60 l 350 200 m 460 200 l S".to_string()),
            ('\u{0648}', _) => (460, "200 280 150 150 re S 350 280 m 350 200 l 310 120 l 140 60 l S".to_string()),
            ('\u{0624}', 1) => (460, "200 280 150 150 re S 350 280 m 350 200 l 310 120 l 140 60 l 350 200 m 460 200 l 240 540 m 180 500 l 260 480 l S".to_string()),
            ('\u{0624}', _) => (460, "200 280 150 150 re S 350 280 m 350 200 l 310 120 l 140 60 l 240 540 m 180 500 l 260 480 l S".to_string()),
            // Alef Maksura / Ya / Ya-Hamza
            ('\u{0649}', 1) => (560, "440 360 m 260 340 l 460 200 l 380 80 l 100 80 l 100 240 l 460 200 m 560 200 l S".to_string()),
            ('\u{0649}', _) => (560, "440 360 m 260 340 l 460 200 l 380 80 l 100 80 l 100 240 l S".to_string()),
            ('\u{064A}', 2) => (380, "300 320 m 300 200 l 0 200 l S 190 80 48 48 re f 270 80 48 48 re f".to_string()),
            ('\u{064A}', 3) => (380, "0 200 m 380 200 l 190 200 m 190 320 l S 125 80 48 48 re f 205 80 48 48 re f".to_string()),
            ('\u{064A}', 1) => (560, "440 360 m 260 340 l 460 200 l 380 80 l 100 80 l 100 240 l 460 200 m 560 200 l S 210 -20 48 48 re f 300 -20 48 48 re f".to_string()),
            ('\u{064A}', _) => (560, "440 360 m 260 340 l 460 200 l 380 80 l 100 80 l 100 240 l S 210 -20 48 48 re f 300 -20 48 48 re f".to_string()),
            ('\u{0626}', 2) => (380, "300 320 m 300 200 l 0 200 l S 260 470 m 180 470 l 180 410 l 280 400 l S".to_string()),
            ('\u{0626}', 3) => (380, "0 200 m 380 200 l 190 200 m 190 320 l S 220 470 m 140 470 l 140 410 l 240 400 l S".to_string()),
            ('\u{0626}', 1) => (560, "440 360 m 260 340 l 460 200 l 380 80 l 100 80 l 100 240 l 460 200 m 560 200 l 260 470 m 180 470 l 180 410 l 280 400 l S".to_string()),
            ('\u{0626}', _) => (560, "440 360 m 260 340 l 460 200 l 380 80 l 100 80 l 100 240 l 260 470 m 180 470 l 180 410 l 280 400 l S".to_string()),
            _ => {
                return Err(Error::InvalidPdf(format!(
                    "overlay character U+{code:04X} is not supported by the built-in vector font; provide a custom TrueType font (--font <file.ttf>)"
                )));
            }
        };
        (w, body)
    } else if matches!(code, 0xFEF5..=0xFEFC) {
        // Lam-Alef ligatures (لا / لأ / لإ / لآ): isolated vs final forms have distinct
        // geometry, width, and baseline right-joining tail (`400 200 -> 560 200`).
        let is_final = matches!(code, 0xFEF6 | 0xFEF8 | 0xFEFA | 0xFEFC);
        let extra = match code {
            0xFEF5 | 0xFEF6 => " 160 720 m 280 760 l 360 710 l S",
            0xFEF7 | 0xFEF8 => " 220 710 m 150 710 l 150 660 l 240 650 l S",
            0xFEF9 | 0xFEFA => " 220 90 m 150 90 l 150 40 l 240 30 l S",
            _ => "",
        };
        if is_final {
            (
                560,
                format!("400 660 m 140 200 l 400 200 l 140 660 l 400 200 m 560 200 l S{extra}"),
            )
        } else {
            (
                520,
                format!("400 660 m 140 200 l 400 200 l 140 660 l S{extra}"),
            )
        }
    } else {
        let w: u16 = if (0x20..=0x7E).contains(&code) {
            HELVETICA_WIDTHS[(code - 0x20) as usize]
        } else if (0x0660..=0x0669).contains(&code) || (0x06F0..=0x06F9).contains(&code) {
            560
        } else {
            500
        };
        let p: &str = match ch {
            // Arabic-Indic digits ٠..٩ (and Eastern Arabic-Indic ۰..۹)
            '\u{0660}' | '\u{06F0}' => "230 330 100 100 re f",
            '\u{0661}' | '\u{06F1}' => "280 80 m 280 680 l S",
            '\u{0662}' | '\u{06F2}' => "140 660 m 280 660 l 280 80 l S",
            '\u{0663}' | '\u{06F3}' => {
                "110 660 m 190 560 l 270 660 l 350 560 l 430 660 l 430 80 l S"
            }
            '\u{0664}' | '\u{06F4}' => "400 660 m 200 580 l 380 460 l 180 340 l 400 120 l S",
            '\u{0665}' | '\u{06F5}' => "280 620 m 440 420 l 280 120 l 120 420 l h S",
            '\u{0666}' | '\u{06F6}' => "420 660 m 240 660 l 240 80 l S",
            '\u{0667}' | '\u{06F7}' => "120 660 m 280 100 l 440 660 l S",
            '\u{0668}' | '\u{06F8}' => "120 100 m 280 660 l 440 100 l S",
            '\u{0669}' | '\u{06F9}' => "400 440 m 220 440 l 220 640 l 400 640 l 400 80 l S",
            // Arabic punctuation & tatweel
            '\u{060C}' => "220 260 m 280 360 l 200 420 l S", // ،
            '\u{061B}' => "220 260 m 280 360 l S 220 100 55 55 re f", // ؛
            '\u{061F}' => "340 460 m 200 540 l 180 380 l 260 280 l S 230 110 55 55 re f", // ؟
            '\u{0640}' => "0 200 m 500 200 l S",             // ـ tatweel
            // Common punctuation & symbols
            '/' => "80 80 m 300 680 l S",
            '\\' => "80 680 m 300 80 l S",
            '-' | '\u{2013}' | '\u{2014}' => "60 360 m 320 360 l S",
            '_' => "40 60 m 480 60 l S",
            '.' => "100 90 70 70 re f",
            ',' => "110 90 m 160 160 l 100 10 l S",
            ':' => "100 90 70 70 re f 100 420 70 70 re f",
            ';' => "100 420 70 70 re f 110 150 m 160 150 l 100 20 l S",
            '!' => "140 240 m 140 680 l S 110 90 65 65 re f",
            '?' => "100 540 m 260 660 l 400 540 l 260 360 l 260 240 l S 230 90 65 65 re f",
            '(' => "240 680 m 120 500 l 120 240 l 240 60 l S",
            ')' => "100 680 m 220 500 l 220 240 l 100 60 l S",
            '[' => "240 680 m 120 680 l 120 60 l 240 60 l S",
            ']' => "100 680 m 220 680 l 220 60 l 100 60 l S",
            '{' => "260 680 m 160 640 l 160 400 l 100 370 l 160 340 l 160 100 l 260 60 l S",
            '}' => "100 680 m 200 640 l 200 400 l 260 370 l 200 340 l 200 100 l 100 60 l S",
            '+' => "80 370 m 460 370 l 270 180 m 270 560 l S",
            '=' => "80 440 m 460 440 l 80 280 m 460 280 l S",
            '*' => "120 240 m 340 500 l 120 500 m 340 240 l 230 200 m 230 540 l S",
            '#' => {
                "140 120 m 200 640 l 340 120 m 400 640 l 80 280 m 460 280 l 100 480 m 480 480 l S"
            }
            '@' => "100 140 360 460 re S 200 240 160 200 re S",
            '%' => "100 100 m 480 660 l S 100 480 110 110 re S 360 120 110 110 re S",
            '&' => "440 100 m 140 500 l 280 640 l 400 520 l 120 240 l 260 100 l 440 300 l S",
            '$' => {
                "420 560 m 120 560 l 120 380 l 420 380 l 420 160 l 120 160 l 270 660 m 270 60 l S"
            }
            '<' => "440 540 m 100 370 l 440 200 l S",
            '>' => "100 540 m 440 370 l 100 200 l S",
            '|' => "140 60 m 140 680 l S",
            '\'' | '`' => "120 500 m 120 680 l S",
            '"' => "100 500 m 100 680 l 220 500 m 220 680 l S",
            '^' => "100 440 m 240 660 l 380 440 l S",
            '~' => "80 360 m 180 440 l 320 300 l 440 380 l S",
            '\u{00B7}' => "200 340 90 90 re f",   // ·
            '\u{00B0}' => "160 520 140 140 re S", // °
            '\u{00A9}' => "80 120 360 520 re S 340 500 m 180 500 l 180 260 l 340 260 l S", // ©
            '\u{00AE}' => {
                "80 120 360 520 re S 180 240 m 180 520 l 320 520 l 320 380 l 180 380 l 340 240 l S"
            } // ®
            // ASCII digits 0..9
            '0' => "100 100 340 560 re S 120 120 m 420 640 l S",
            '1' => "280 100 m 280 660 l 180 560 l S",
            '2' => "100 640 m 440 640 l 440 380 l 100 380 l 100 100 l 440 100 l S",
            '3' => "100 640 m 440 640 l 440 100 l 100 100 l 160 370 m 440 370 l S",
            '4' => "100 660 m 100 360 l 440 360 l 440 660 m 440 100 l S",
            '5' => "440 640 m 100 640 l 100 380 l 440 380 l 440 100 l 100 100 l S",
            '6' => "440 640 m 100 640 l 100 100 l 440 100 l 440 380 l 100 380 l S",
            '7' => "100 640 m 440 640 l 220 100 l S",
            '8' => "100 100 340 270 re S 100 370 340 270 re S",
            '9' => "440 380 m 100 380 l 100 640 l 440 640 l 440 100 l 100 100 l S",
            // ASCII uppercase A..Z
            'A' => "80 100 m 300 660 l 520 100 l 160 300 m 440 300 l S",
            'B' => {
                "100 100 m 100 660 l 420 660 l 420 390 l 100 390 l 460 390 l 460 100 l 100 100 l S"
            }
            'C' => "480 620 m 120 620 l 120 140 l 480 140 l S",
            'D' => "100 100 m 100 660 l 380 660 l 500 520 l 500 240 l 380 100 l h S",
            'E' => "460 660 m 100 660 l 100 100 l 460 100 l 100 380 m 400 380 l S",
            'F' => "460 660 m 100 660 l 100 100 l 100 380 m 380 380 l S",
            'G' => "480 620 m 120 620 l 120 140 l 480 140 l 480 360 l 300 360 l S",
            'H' => "100 100 m 100 660 l 500 100 m 500 660 l 100 380 m 500 380 l S",
            'I' => "140 100 m 140 660 l 60 660 m 220 660 l 60 100 m 220 100 l S",
            'J' => "380 660 m 380 140 l 260 100 l 100 160 l S",
            'K' => "100 100 m 100 660 l 480 660 m 120 360 l 480 100 l S",
            'L' => "100 660 m 100 100 l 440 100 l S",
            'M' => "100 100 m 100 660 l 360 300 l 620 660 l 620 100 l S",
            'N' => "100 100 m 100 660 l 500 100 l 500 660 l S",
            'O' => "120 120 440 520 re S",
            'P' => "100 100 m 100 660 l 440 660 l 440 380 l 100 380 l S",
            'Q' => "120 120 440 520 re S 360 240 m 560 60 l S",
            'R' => "100 100 m 100 660 l 440 660 l 440 380 l 100 380 l 280 380 m 480 100 l S",
            'S' => "480 640 m 120 640 l 120 380 l 480 380 l 480 100 l 120 100 l S",
            'T' => "60 660 m 520 660 l 290 660 m 290 100 l S",
            'U' => "100 660 m 100 120 l 500 120 l 500 660 l S",
            'V' => "80 660 m 300 100 l 520 660 l S",
            'W' => "80 660 m 220 100 l 380 460 l 540 100 l 680 660 l S",
            'X' => "100 660 m 480 100 l 480 660 m 100 100 l S",
            'Y' => "80 660 m 300 360 l 520 660 l 300 360 m 300 100 l S",
            'Z' => "100 660 m 480 660 l 100 100 l 480 100 l S",
            // ASCII lowercase a..z
            'a' => "140 440 m 400 440 l 400 100 l 120 100 l 120 270 l 400 270 l S",
            'b' => "100 660 m 100 100 l 420 100 l 420 440 l 100 440 l S",
            'c' => "420 440 m 120 440 l 120 100 l 420 100 l S",
            'd' => "420 660 m 420 100 l 100 100 l 100 440 l 420 440 l S",
            'e' => "100 280 m 420 280 l 420 440 l 100 440 l 100 100 l 420 100 l S",
            'f' => "300 660 m 160 660 l 160 100 l 80 420 m 280 420 l S",
            'g' => "420 440 m 100 440 l 100 140 l 420 140 l 420 440 m 420 -80 l 120 -80 l S",
            'h' => "100 660 m 100 100 l 100 440 m 420 440 l 420 100 l S",
            'i' => "110 100 m 110 440 l S 80 560 60 60 re f",
            'j' => "140 440 m 140 -60 l 60 -80 l S 110 560 60 60 re f",
            'k' => "100 660 m 100 100 l 400 440 m 120 260 l 400 100 l S",
            'l' => "110 100 m 110 660 l S",
            'm' => "80 100 m 80 440 l 340 440 l 340 100 l 340 440 m 620 440 l 620 100 l S",
            'n' => "100 100 m 100 440 l 420 440 l 420 100 l S",
            'o' => "100 100 320 340 re S",
            'p' => "100 -80 m 100 440 l 420 440 l 420 120 l 100 120 l S",
            'q' => "420 -80 m 420 440 l 100 440 l 100 120 l 420 120 l S",
            'r' => "100 100 m 100 440 l 280 440 l S",
            's' => "400 440 m 100 440 l 100 280 l 400 280 l 400 100 l 100 100 l S",
            't' => "160 600 m 160 100 l 260 100 l 60 440 m 260 440 l S",
            'u' => "100 440 m 100 100 l 420 100 l 420 440 l S",
            'v' => "80 440 m 240 100 l 400 440 l S",
            'w' => "60 440 m 180 100 l 320 360 l 460 100 l 580 440 l S",
            'x' => "80 440 m 400 100 l 400 440 m 80 100 l S",
            'y' => "80 440 m 240 120 l 400 440 l 240 120 m 140 -80 l S",
            'z' => "80 440 m 400 440 l 80 100 l 400 100 l S",
            _ => {
                return Err(Error::InvalidPdf(format!(
                    "overlay character U+{code:04X} is not supported by the built-in vector font; provide a custom TrueType font (--font <file.ttf>)"
                )));
            }
        };
        (w, p.to_string())
    };

    let ops = format!(
        "{width} 0 -30 -140 {} 800 d1\n56 w 1 J 1 j\n{path}\n",
        u32::from(width) + 30
    );
    Ok((width, ops.into_bytes()))
}

/// Pure-Rust TrueType (`ttf`) metric, `cmap`, and OpenType `GSUB` extractor for embedding
/// user-supplied Unicode fonts as shared `/Type0 /Identity-H` + `/CIDFontType2` + `/FontFile2`.
struct ParsedTtf {
    units_per_em: u16,
    ascender: i16,
    descender: i16,
    bbox: [i16; 4],
    cmap: HashMap<u32, u16>,
    /// OpenType GSUB single substitutions per 4-byte feature tag (`b"isol"`, `b"init"`, `b"medi"`, `b"fina"`).
    gsub_single: HashMap<[u8; 4], HashMap<u16, u16>>,
    /// OpenType GSUB ligature substitutions (`rlig`/`liga`): `(first_gid, rest_gids) -> lig_gid`.
    gsub_ligs: HashMap<u16, Vec<(Vec<u16>, u16)>>,
    advance_widths: Vec<u16>,
    last_advance: u16,
}

impl ParsedTtf {
    fn tables(data: &[u8]) -> Result<HashMap<[u8; 4], &[u8]>> {
        if data.len() < 12 {
            return Err(Error::InvalidPdf(
                "TrueType font data too short".to_string(),
            ));
        }
        let sfnt = &data[0..4];
        if sfnt != [0x00, 0x01, 0x00, 0x00] && sfnt != b"true" {
            return Err(Error::InvalidPdf(
                "custom overlay font must be a TrueType (.ttf) sfnt file".to_string(),
            ));
        }
        let num_tables = u16::from_be_bytes([data[4], data[5]]) as usize;
        if data.len() < 12 + num_tables * 16 {
            return Err(Error::InvalidPdf(
                "truncated TrueType table directory".to_string(),
            ));
        }
        let mut tables: HashMap<[u8; 4], &[u8]> = HashMap::new();
        for i in 0..num_tables {
            let rec = 12 + i * 16;
            let tag = [data[rec], data[rec + 1], data[rec + 2], data[rec + 3]];
            let off =
                u32::from_be_bytes([data[rec + 8], data[rec + 9], data[rec + 10], data[rec + 11]])
                    as usize;
            let len = u32::from_be_bytes([
                data[rec + 12],
                data[rec + 13],
                data[rec + 14],
                data[rec + 15],
            ]) as usize;
            let end = off
                .checked_add(len)
                .filter(|&e| e <= data.len())
                .ok_or_else(|| Error::InvalidPdf("TrueType table out of bounds".to_string()))?;
            tables.insert(tag, &data[off..end]);
        }

        Ok(tables)
    }

    fn parse(data: &[u8]) -> Result<Self> {
        let tables = Self::tables(data)?;
        let head = tables
            .get(b"head")
            .copied()
            .filter(|t| t.len() >= 44)
            .ok_or_else(|| Error::InvalidPdf("TrueType missing valid head table".to_string()))?;
        let units_per_em = u16::from_be_bytes([head[18], head[19]]).max(1);
        let bbox = [
            i16::from_be_bytes([head[36], head[37]]),
            i16::from_be_bytes([head[38], head[39]]),
            i16::from_be_bytes([head[40], head[41]]),
            i16::from_be_bytes([head[42], head[43]]),
        ];

        let hhea = tables
            .get(b"hhea")
            .copied()
            .filter(|t| t.len() >= 36)
            .ok_or_else(|| Error::InvalidPdf("TrueType missing valid hhea table".to_string()))?;
        let ascender = i16::from_be_bytes([hhea[4], hhea[5]]);
        let descender = i16::from_be_bytes([hhea[6], hhea[7]]);
        let num_hmetrics = u16::from_be_bytes([hhea[34], hhea[35]]) as usize;

        let hmtx = tables
            .get(b"hmtx")
            .copied()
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

        let cmap_tbl = tables
            .get(b"cmap")
            .copied()
            .filter(|t| t.len() >= 4)
            .ok_or_else(|| Error::InvalidPdf("TrueType missing cmap table".to_string()))?;
        let cmap = parse_ttf_cmap(cmap_tbl)?;

        let (gsub_single, gsub_ligs) = tables
            .get(b"GSUB")
            .copied()
            .map(parse_ttf_gsub)
            .unwrap_or_default();

        Ok(Self {
            units_per_em,
            ascender,
            descender,
            bbox,
            cmap,
            gsub_single,
            gsub_ligs,
            advance_widths,
            last_advance,
        })
    }

    /// Shape logical `text` through OpenType `GSUB` (`isol`/`init`/`medi`/`fina` single
    /// substitutions and general `rlig`/`liga` multi-glyph ligatures) BEFORE visual BiDi
    /// reordering. Never collapses Lam-Alef unless a matching GSUB ligature or Presentation
    /// Form-B glyph actually exists in the font, and never silently drops characters or emits
    /// `.notdef` (GID 0).
    fn shape_and_reorder(&self, text: &str, rtl_hint: bool) -> Result<Vec<(u16, String)>> {
        if text.is_empty() {
            return Ok(Vec::new());
        }
        let has_rtl = text
            .chars()
            .any(|c| matches!(c as u32, 0x0590..=0x08FF | 0xFB1D..=0xFEFC));
        let base_level = if rtl_hint || has_rtl {
            Some(Level::rtl())
        } else {
            Some(Level::ltr())
        };
        let bidi = BidiInfo::new(text, base_level);

        let mut visual_runs: Vec<(&str, bool)> = Vec::new();
        for para in &bidi.paragraphs {
            let (_, runs) = bidi.visual_runs(para, para.range.clone());
            for run in runs {
                let slice = &text[run.clone()];
                if slice.is_empty() {
                    continue;
                }
                let is_rtl = bidi.levels[run.start].is_rtl();
                visual_runs.push((slice, is_rtl));
            }
        }
        if visual_runs.is_empty() {
            visual_runs.push((text, rtl_hint || has_rtl));
        }

        let mut out: Vec<(u16, String)> = Vec::with_capacity(text.chars().count());
        for (run_str, is_rtl) in visual_runs {
            let run_chars: Vec<char> = run_str.chars().collect();
            // Step 1: Resolve each logical character to `(base_gid, shaped_gid, char)`.
            let mut resolved: Vec<(u16, u16, char)> = Vec::with_capacity(run_chars.len());
            for (i, &ch) in run_chars.iter().enumerate() {
                let base_gid = self.cmap.get(&(ch as u32)).copied().unwrap_or(0);
                let mut form_tag: Option<[u8; 4]> = None;
                let mut pres_code: u16 = 0;

                if let Some((iso, fin, init, med)) = arabic_forms(ch) {
                    let prev_joins_left = run_chars[..i]
                        .iter()
                        .rev()
                        .find(|&&c| !is_arabic_transparent(c))
                        .and_then(|&c| arabic_forms(c))
                        .is_some_and(|(_, _, p_init, _)| p_init != 0);
                    let next_joins_right = run_chars[i + 1..]
                        .iter()
                        .find(|&&c| !is_arabic_transparent(c))
                        .and_then(|&c| arabic_forms(c))
                        .is_some_and(|(_, n_fin, _, _)| n_fin != 0);
                    let (tag, code) = match (prev_joins_left, next_joins_right) {
                        (true, true) if med != 0 => (*b"medi", med),
                        (true, _) if fin != 0 => (*b"fina", fin),
                        (false, true) if init != 0 => (*b"init", init),
                        _ => (*b"isol", iso),
                    };
                    form_tag = Some(tag);
                    pres_code = code;
                } else if let Some((base_ch, form)) = arabic_presentation_to_base_and_form(ch) {
                    let tag = match form {
                        1 => *b"fina",
                        2 => *b"init",
                        3 => *b"medi",
                        _ => *b"isol",
                    };
                    form_tag = Some(tag);
                    if base_gid == 0 {
                        // Allow GSUB via base Arabic codepoint when input already used Presentation Form-B
                        let b = self.cmap.get(&(base_ch as u32)).copied().unwrap_or(0);
                        if b != 0 {
                            let shaped = self
                                .gsub_single
                                .get(&tag)
                                .and_then(|m| m.get(&b))
                                .copied()
                                .filter(|&g| g != 0)
                                .unwrap_or(b);
                            resolved.push((b, shaped, ch));
                            continue;
                        }
                    }
                }

                let shaped_from_gsub = if base_gid != 0 {
                    form_tag
                        .and_then(|tag| self.gsub_single.get(&tag))
                        .and_then(|m| m.get(&base_gid))
                        .copied()
                        .filter(|&g| g != 0)
                } else {
                    None
                };

                let shaped_gid = if let Some(g) = shaped_from_gsub {
                    g
                } else if base_gid != 0 {
                    // If the font has NO GSUB single substitutions for this feature, prefer
                    // Presentation Form-B in cmap if present; otherwise keep base_gid.
                    if pres_code != 0 && self.gsub_single.is_empty() {
                        self.cmap
                            .get(&u32::from(pres_code))
                            .copied()
                            .filter(|&g| g != 0)
                            .unwrap_or(base_gid)
                    } else {
                        base_gid
                    }
                } else if pres_code != 0 {
                    self.cmap
                        .get(&u32::from(pres_code))
                        .copied()
                        .filter(|&g| g != 0)
                        .ok_or_else(|| {
                            Error::InvalidPdf(format!(
                                "custom TrueType font is missing a glyph for character U+{:04X}",
                                ch as u32
                            ))
                        })?
                } else {
                    return Err(Error::InvalidPdf(format!(
                        "custom TrueType font is missing a glyph for character U+{:04X}",
                        ch as u32
                    )));
                };

                resolved.push((base_gid, shaped_gid, ch));
            }

            // Step 2: Apply greedy OpenType GSUB ligature substitution (`rlig`/`liga`) across
            // the entire logical glyph sequence (longest match first), checking shaped GIDs first
            // and base GIDs second. Only fall back to Presentation Form-B Lam-Alef if the font
            // actually defines that Presentation Form glyph in `cmap`.
            let mut run_out: Vec<(u16, String)> = Vec::with_capacity(resolved.len());
            let mut i = 0usize;
            while i < resolved.len() {
                let mut matched_lig: Option<(u16, usize)> = None;
                for use_shaped in [true, false] {
                    let first_g = if use_shaped {
                        resolved[i].1
                    } else {
                        resolved[i].0
                    };
                    if first_g == 0 {
                        continue;
                    }
                    if let Some(candidates) = self.gsub_ligs.get(&first_g) {
                        for (rest, lig_gid) in candidates {
                            if *lig_gid == 0 || i + 1 + rest.len() > resolved.len() {
                                continue;
                            }
                            let all_match = rest.iter().enumerate().all(|(k, &expected)| {
                                let actual = if use_shaped {
                                    resolved[i + 1 + k].1
                                } else {
                                    resolved[i + 1 + k].0
                                };
                                actual == expected
                            });
                            // Keep mark outlines separate for explicit positioning, including
                            // fonts with a precomposed shadda/vowel ligature.
                            if all_match
                                && !resolved[i..i + 1 + rest.len()]
                                    .iter()
                                    .any(|&(_, _, ch)| is_arabic_transparent(ch))
                            {
                                matched_lig = Some((*lig_gid, 1 + rest.len()));
                                break;
                            }
                        }
                    }
                    if matched_lig.is_some() {
                        break;
                    }
                }

                if let Some((lig_gid, count)) = matched_lig {
                    let logical: String =
                        resolved[i..i + count].iter().map(|(_, _, c)| *c).collect();
                    run_out.push((lig_gid, logical));
                    i += count;
                    continue;
                }

                // Optional Presentation Form-B Lam-Alef ligature ONLY when the font actually
                // contains the presentation-form glyph in `cmap` (never dropping Alef!).
                if resolved[i].2 == '\u{0644}'
                    && i + 1 < resolved.len()
                    && self.gsub_ligs.is_empty()
                {
                    let next_ch = resolved[i + 1].2;
                    let pres_pair = match next_ch {
                        '\u{0622}' => Some((0xFEF5u32, 0xFEF6u32)),
                        '\u{0623}' => Some((0xFEF7u32, 0xFEF8u32)),
                        '\u{0625}' => Some((0xFEF9u32, 0xFEFAu32)),
                        '\u{0627}' => Some((0xFEFBu32, 0xFEFCu32)),
                        _ => None,
                    };
                    if let Some((iso_cp, fin_cp)) = pres_pair {
                        let prev_joins_left = run_chars[..i]
                            .iter()
                            .rev()
                            .find(|&&c| !is_arabic_transparent(c))
                            .and_then(|&c| arabic_forms(c))
                            .is_some_and(|(_, _, p_init, _)| p_init != 0);
                        let target_cp = if prev_joins_left { fin_cp } else { iso_cp };
                        if let Some(&la_gid) = self.cmap.get(&target_cp).filter(|&&g| g != 0) {
                            let mut logical = String::new();
                            logical.push(resolved[i].2);
                            logical.push(next_ch);
                            run_out.push((la_gid, logical));
                            i += 2;
                            continue;
                        }
                    }
                }

                let (_, gid, ch) = resolved[i];
                run_out.push((gid, ch.to_string()));
                i += 1;
            }

            // Step 3: Reorder whole clusters after GSUB.
            if is_rtl {
                reverse_rtl_clusters(&mut run_out, |(_, text)| {
                    text.starts_with(is_arabic_transparent)
                });
            }
            out.extend(run_out);
        }
        Ok(out)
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

/// Minimal pure-Rust OpenType `GSUB` parser extracting `isol`/`init`/`medi`/`fina` SingleSubst
/// (Format 1 & 2) and `rlig`/`liga` LigatureSubst (Format 1) lookups.
#[allow(clippy::type_complexity)]
fn parse_ttf_gsub(
    gsub: &[u8],
) -> (
    HashMap<[u8; 4], HashMap<u16, u16>>,
    HashMap<u16, Vec<(Vec<u16>, u16)>>,
) {
    let mut single_out: HashMap<[u8; 4], HashMap<u16, u16>> = HashMap::new();
    let mut lig_out: HashMap<u16, Vec<(Vec<u16>, u16)>> = HashMap::new();
    if gsub.len() < 10 {
        return (single_out, lig_out);
    }
    let u16_at = |off: usize| -> Option<u16> {
        gsub.get(off..off + 2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
    };
    let i16_at = |off: usize| -> Option<i16> {
        gsub.get(off..off + 2)
            .map(|b| i16::from_be_bytes([b[0], b[1]]))
    };
    let read_coverage = |cov_off: usize| -> Vec<u16> {
        let mut gids = Vec::new();
        let Some(fmt) = u16_at(cov_off) else {
            return gids;
        };
        let Some(count) = u16_at(cov_off + 2).map(usize::from) else {
            return gids;
        };
        match fmt {
            1 => {
                for i in 0..count.min(16_384) {
                    if let Some(g) = u16_at(cov_off + 4 + i * 2) {
                        gids.push(g);
                    }
                }
            }
            2 => {
                for i in 0..count.min(4_096) {
                    let rec = cov_off + 4 + i * 6;
                    if let (Some(s), Some(e)) = (u16_at(rec), u16_at(rec + 2)) {
                        for g in s..=e {
                            if gids.len() >= 16_384 {
                                break;
                            }
                            gids.push(g);
                        }
                    }
                }
            }
            _ => {}
        }
        gids
    };

    let Some(feat_list_off) = u16_at(6).map(usize::from) else {
        return (single_out, lig_out);
    };
    let Some(lookup_list_off) = u16_at(8).map(usize::from) else {
        return (single_out, lig_out);
    };
    let Some(feat_count) = u16_at(feat_list_off).map(usize::from) else {
        return (single_out, lig_out);
    };
    let Some(lookup_count) = u16_at(lookup_list_off).map(usize::from) else {
        return (single_out, lig_out);
    };

    for fi in 0..feat_count.min(256) {
        let rec = feat_list_off + 2 + fi * 6;
        let Some(tag_slice) = gsub.get(rec..rec + 4) else {
            continue;
        };
        let tag = [tag_slice[0], tag_slice[1], tag_slice[2], tag_slice[3]];
        if !matches!(
            &tag,
            b"isol" | b"init" | b"medi" | b"fina" | b"rlig" | b"liga"
        ) {
            continue;
        }
        let Some(rel_off) = u16_at(rec + 4).map(usize::from) else {
            continue;
        };
        let feat_off = feat_list_off + rel_off;
        let Some(li_count) = u16_at(feat_off + 2).map(usize::from) else {
            continue;
        };
        for li in 0..li_count.min(64) {
            let Some(lidx) = u16_at(feat_off + 4 + li * 2).map(usize::from) else {
                continue;
            };
            if lidx >= lookup_count {
                continue;
            }
            let Some(l_rel) = u16_at(lookup_list_off + 2 + lidx * 2).map(usize::from) else {
                continue;
            };
            let l_off = lookup_list_off + l_rel;
            let Some(l_type) = u16_at(l_off) else {
                continue;
            };
            let Some(st_count) = u16_at(l_off + 4).map(usize::from) else {
                continue;
            };
            for si in 0..st_count.min(64) {
                let Some(st_rel) = u16_at(l_off + 6 + si * 2).map(usize::from) else {
                    continue;
                };
                let st_off = l_off + st_rel;
                match l_type {
                    1 => {
                        // SingleSubst (Format 1 or 2)
                        let Some(fmt) = u16_at(st_off) else { continue };
                        let Some(cov_rel) = u16_at(st_off + 2).map(usize::from) else {
                            continue;
                        };
                        let cov = read_coverage(st_off + cov_rel);
                        let entry = single_out.entry(tag).or_default();
                        if fmt == 1 {
                            if let Some(delta) = i16_at(st_off + 4) {
                                for g in cov {
                                    let mapped =
                                        (i32::from(g) + i32::from(delta)).rem_euclid(65536) as u16;
                                    entry.entry(g).or_insert(mapped);
                                }
                            }
                        } else if fmt == 2 {
                            if let Some(gcnt) = u16_at(st_off + 4).map(usize::from) {
                                for (idx, &g) in cov.iter().take(gcnt).enumerate() {
                                    if let Some(mapped) = u16_at(st_off + 6 + idx * 2) {
                                        entry.entry(g).or_insert(mapped);
                                    }
                                }
                            }
                        }
                    }
                    4 => {
                        // LigatureSubst (Format 1)
                        if u16_at(st_off) != Some(1) {
                            continue;
                        }
                        let Some(cov_rel) = u16_at(st_off + 2).map(usize::from) else {
                            continue;
                        };
                        let Some(set_cnt) = u16_at(st_off + 4).map(usize::from) else {
                            continue;
                        };
                        let cov = read_coverage(st_off + cov_rel);
                        for (idx, &first_g) in cov.iter().take(set_cnt).enumerate() {
                            let Some(set_rel) = u16_at(st_off + 6 + idx * 2).map(usize::from)
                            else {
                                continue;
                            };
                            let set_off = st_off + set_rel;
                            let Some(lcnt) = u16_at(set_off).map(usize::from) else {
                                continue;
                            };
                            for k in 0..lcnt.min(128) {
                                let Some(lig_rel) = u16_at(set_off + 2 + k * 2).map(usize::from)
                                else {
                                    continue;
                                };
                                let lig_off = set_off + lig_rel;
                                let (Some(lig_gid), Some(comp_cnt)) =
                                    (u16_at(lig_off), u16_at(lig_off + 2).map(usize::from))
                                else {
                                    continue;
                                };
                                if (2..=8).contains(&comp_cnt) {
                                    let mut rest = Vec::with_capacity(comp_cnt - 1);
                                    for c in 0..comp_cnt - 1 {
                                        if let Some(cg) = u16_at(lig_off + 4 + c * 2) {
                                            rest.push(cg);
                                        }
                                    }
                                    if rest.len() == comp_cnt - 1 {
                                        lig_out.entry(first_g).or_default().push((rest, lig_gid));
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    // Ensure longest ligature matches are tried first for each starting GID.
    for candidates in lig_out.values_mut() {
        candidates.sort_by_key(|(a, _)| std::cmp::Reverse(a.len()));
    }
    (single_out, lig_out)
}

fn parse_ttf_cmap(cmap: &[u8]) -> Result<HashMap<u32, u16>> {
    let num_sub = u16::from_be_bytes([cmap[2], cmap[3]]) as usize;
    if cmap.len() < 4 + num_sub * 8 {
        return Err(Error::InvalidPdf(
            "truncated TrueType cmap table".to_string(),
        ));
    }
    let mut best_f12: Option<usize> = None;
    let mut best_f4: Option<usize> = None;
    for i in 0..num_sub {
        let rec = 4 + i * 8;
        let platform = u16::from_be_bytes([cmap[rec], cmap[rec + 1]]);
        let encoding = u16::from_be_bytes([cmap[rec + 2], cmap[rec + 3]]);
        let off = u32::from_be_bytes([cmap[rec + 4], cmap[rec + 5], cmap[rec + 6], cmap[rec + 7]])
            as usize;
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
                let start =
                    u32::from_be_bytes([cmap[rec], cmap[rec + 1], cmap[rec + 2], cmap[rec + 3]]);
                let end = u32::from_be_bytes([
                    cmap[rec + 4],
                    cmap[rec + 5],
                    cmap[rec + 6],
                    cmap[rec + 7],
                ]);
                let start_gid = u32::from_be_bytes([
                    cmap[rec + 8],
                    cmap[rec + 9],
                    cmap[rec + 10],
                    cmap[rec + 11],
                ]);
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
                    let end_c =
                        u16::from_be_bytes([cmap[end_base + s * 2], cmap[end_base + s * 2 + 1]]);
                    let start_c = u16::from_be_bytes([
                        cmap[start_base + s * 2],
                        cmap[start_base + s * 2 + 1],
                    ]);
                    let delta = i16::from_be_bytes([
                        cmap[delta_base + s * 2],
                        cmap[delta_base + s * 2 + 1],
                    ]);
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

/// The fonts embedded by one save, each once.
#[derive(Default)]
struct OverlayFonts {
    fonts: Vec<TextFont>,
    slot: usize,
}

impl OverlayFonts {
    /// Prepare a line with `font`, or nothing when the font lacks a letter of it.
    fn write(
        &mut self,
        builder: &mut PdfBuilder,
        font: &[u8],
        text: &str,
        size: f32,
        rtl: bool,
    ) -> Result<Option<PreparedText>> {
        let at = match self.fonts.iter().position(|f| f.is(font)) {
            Some(at) if self.fonts[at].has(text, rtl) => at,
            None if can_write(font, text, rtl)? => {
                self.fonts
                    .push(TextFont::numbered(builder, font, &mut self.slot)?);
                self.fonts.len() - 1
            }
            _ => return Ok(None),
        };
        self.fonts[at].prepare(builder, text, size, rtl).map(Some)
    }

    fn finish(self, builder: &mut PdfBuilder) -> Result<()> {
        self.fonts.into_iter().try_for_each(|f| f.finish(builder))
    }
}

struct EmbeddedFont {
    raw_bytes: Vec<u8>,
    parsed: ParsedTtf,
    font_name: String,
    descriptor_id: u32,
    cid_font_id: u32,
    tounicode_id: u32,
    type0_id: u32,
}

/// Put `ttf_bytes` in the file and reserve the objects that describe it.
fn embed_font(
    ttf_bytes: &[u8],
    builder: &mut PdfBuilder,
    font_slot_seq: &mut usize,
) -> Result<EmbeddedFont> {
    form_text::count_reading();
    let parsed = ParsedTtf::parse(ttf_bytes)?;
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
        (
            b"Ascent".to_vec(),
            PdfVal::Int((f64::from(parsed.ascender) * scale) as i64),
        ),
        (
            b"Descent".to_vec(),
            PdfVal::Int((f64::from(parsed.descender) * scale) as i64),
        ),
        (
            b"CapHeight".to_vec(),
            PdfVal::Int((f64::from(parsed.ascender) * scale * 0.7) as i64),
        ),
        (b"StemV".to_vec(), PdfVal::Int(80)),
        (b"FontFile2".to_vec(), PdfVal::obj_ref(font_file_id)),
    ]))?;
    let cid_font_id = builder.try_alloc_id()?;
    let tounicode_id = builder.try_alloc_id()?;
    let type0_id = builder.try_alloc_id()?;
    *font_slot_seq += 1;
    Ok(EmbeddedFont {
        raw_bytes: ttf_bytes.to_vec(),
        parsed,
        font_name: format!("FT{}", *font_slot_seq),
        descriptor_id,
        cid_font_id,
        tounicode_id,
        type0_id,
    })
}

impl EmbeddedFont {
    fn emit(
        &self,
        builder: &mut PdfBuilder,
        mappings: &[(u16, String)],
        cid_map: PdfVal,
        glyph: impl Fn(u16) -> u16,
    ) {
        let mut w_arr = Vec::new();
        for &(cid, _) in mappings {
            let gid = glyph(cid);
            w_arr.push(PdfVal::Int(i64::from(cid)));
            w_arr.push(PdfVal::Array(vec![PdfVal::Int(i64::from(
                self.parsed.glyph_width_1000(gid),
            ))]));
        }
        builder.set_object(
            self.cid_font_id,
            PdfVal::Dict(vec![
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
                (
                    b"FontDescriptor".to_vec(),
                    PdfVal::obj_ref(self.descriptor_id),
                ),
                (b"CIDToGIDMap".to_vec(), cid_map),
                (b"DW".to_vec(), PdfVal::Int(550)),
                (b"W".to_vec(), PdfVal::Array(w_arr)),
            ]),
        );
        builder.set_object(self.tounicode_id, build_tounicode_cmap(mappings, true));
        builder.set_object(
            self.type0_id,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Font")),
                (b"Subtype".to_vec(), PdfVal::name(b"Type0")),
                (b"BaseFont".to_vec(), PdfVal::name(b"WathaeqEmbeddedTTF")),
                (b"Encoding".to_vec(), PdfVal::name(b"Identity-H")),
                (
                    b"DescendantFonts".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(self.cid_font_id)]),
                ),
                (b"ToUnicode".to_vec(), PdfVal::obj_ref(self.tounicode_id)),
            ]),
        );
    }
}

struct TextSegment {
    font: String,
    token: String,
    // Absolute origin relative to the line, in thousandths of an em.
    x: f64,
    y: f64,
}

struct PreparedText {
    fonts: Vec<(String, u32)>,
    segments: Vec<TextSegment>,
    // What readers find and copy, when the shapes alone do not tell.
    spoken: Option<String>,
    width_pt: f64,
    vertical: [f64; 2],
}

// Both CID and Type3 fonts use the same placement in 1000-unit text space.
// A new text matrix after a mark restores the pen even for nonzero-width marks.
#[derive(Default)]
struct TextLayout {
    segments: Vec<TextSegment>,
    pen: f64,
    center: f64,
    below: f64,
    above: f64,
    bottom: f64,
    top: f64,
    after_mark: bool,
}

impl TextLayout {
    fn push(&mut self, font: &str, hex: &str, logical: &str, width: u16, bounds: [f64; 4]) {
        const GAP: f64 = 80.;
        let [left, bottom, right, top] = bounds;
        let mark = logical
            .chars()
            .next()
            .filter(|&ch| is_arabic_transparent(ch));
        let (x, y) = if let Some(ch) = mark {
            let y = if matches!(
                ch as u32,
                0x064D | 0x0650 | 0x0655 | 0x0656 | 0x065C | 0x065F | 0x06E3 | 0x06EA | 0x06ED
            ) {
                let y = self.below - GAP - top;
                self.below = bottom + y;
                y
            } else {
                let y = self.above + GAP - bottom;
                self.above = top + y;
                y
            };
            (self.center - (left + right) * 0.5, y)
        } else {
            let x = self.pen;
            self.center = x + f64::from(width) * 0.5;
            self.pen += f64::from(width);
            self.below = bottom;
            self.above = top;
            (x, 0.)
        };
        self.bottom = self.bottom.min(y + bottom);
        self.top = self.top.max(y + top);
        if mark.is_some() || self.after_mark || self.segments.last().is_none_or(|s| s.font != font)
        {
            self.segments.push(TextSegment {
                font: font.into(),
                token: String::from("<"),
                x,
                y,
            });
        }
        self.segments.last_mut().unwrap().token.push_str(hex);
        self.after_mark = mark.is_some();
    }

    fn finish(mut self, fonts: Vec<(String, u32)>, font_size: f32) -> PreparedText {
        for segment in &mut self.segments {
            segment.token.push('>');
        }
        PreparedText {
            fonts,
            segments: self.segments,
            spoken: None,
            width_pt: self.pen * f64::from(font_size) / 1000.,
            vertical: [self.bottom / 1000., self.top / 1000.],
        }
    }
}

/// Draw from the current text line origin, preserving the surrounding text matrix orientation.
pub(crate) fn replacement_run(
    builder: &mut PdfBuilder,
    text: &str,
    size: f64,
    mut register: impl FnMut(&mut PdfBuilder, u32) -> Result<String>,
) -> Result<String> {
    let mut font = form_text::TextFont::new(builder, crate::shaping::ARABIC_FONT)?;
    let line = font.prepare(builder, text, size as f32, false)?;
    let mut names = HashMap::new();
    for (local, id) in line.fonts {
        names.insert(local, register(builder, id)?);
    }
    font.finish(builder)?;
    let mut ops = String::from("/Span <</ActualText <FEFF");
    for u in text.encode_utf16() {
        ops.push_str(&format!("{u:04X}"));
    }
    ops.push_str(">>> BDC\n");
    let (mut x, mut y) = (0., 0.);
    for part in line.segments {
        let name = &names[&part.font];
        ops.push_str(&format!("/{name} {size:.6} Tf\n"));
        let (a, b) = (part.x * size / 1000., part.y * size / 1000.);
        let op = if part.token.starts_with('[') {
            "TJ"
        } else {
            "Tj"
        };
        ops.push_str(&format!(
            "{:.6} {:.6} Td {} {op}\n",
            a - x,
            b - y,
            part.token
        ));
        (x, y) = (a, b);
    }
    // Restore the line origin so subsequent relative moves retain their anchor.
    ops.push_str(&format!("{:.6} {:.6} Td\n", -x, -y));
    // The caller restores the original Tf inside the marked span and closes it.
    Ok(ops)
}

impl PreparedText {
    /// Height of the middle of the line over the baseline, in ems.
    fn middle(&self) -> f64 {
        let [bottom, top] = self.vertical;
        if top > bottom {
            (top + bottom) * 0.5
        } else {
            0.35
        }
    }

    /// The size at which a line prepared at size 1 spans a page whose short side is `side`:
    /// two thirds of it for a long text, and no taller than a third of it for a short one.
    /// Repeated text keeps clear of the rows around it.
    fn size_to_span(&self, side: f64, tile: bool) -> f64 {
        let [bottom, top] = self.vertical;
        let tall = if top > bottom { top - bottom } else { 0.72 };
        let room = side * if tile { 0.1 } else { 0.35 };
        (side * 0.64 / self.width_pt.max(0.01)).min(room / tall)
    }

    fn emit_bt_ops(&self, font_size: f32, x_pos: f64, y_pos: f64) -> String {
        let mut out = String::from("BT\n");
        if let Some(text) = &self.spoken {
            out.push_str("/Span <</ActualText <FEFF");
            for unit in text.encode_utf16() {
                out.push_str(&format!("{unit:04X}"));
            }
            out.push_str(">>> BDC\n");
        }
        let scale = f64::from(font_size) / 1000.;
        for segment in &self.segments {
            let x = x_pos + scale * segment.x;
            let y = y_pos + scale * segment.y;
            out.push_str(&format!(
                "1 0 0 1 {x:.3} {y:.3} Tm\n/{} {font_size:.2} Tf\n{} {}\n",
                segment.font,
                segment.token,
                if segment.token.starts_with('[') { "TJ" } else { "Tj" },
            ));
        }
        if self.spoken.is_some() {
            out.push_str("EMC\n");
        }
        out.push_str("ET\n");
        out
    }

    fn push_fonts_into(&self, dst: &mut Vec<(Vec<u8>, PdfVal)>) {
        for (fname, fid) in &self.fonts {
            if !dst.iter().any(|(k, _)| k.as_slice() == fname.as_bytes()) {
                dst.push((fname.as_bytes().to_vec(), PdfVal::obj_ref(*fid)));
            }
        }
    }
}

/// Outlines of the final shapes, which must all be there.
fn glyph_bounds(entry: &EmbeddedFont, shaped: &[(u16, String)]) -> Result<Vec<[f64; 4]>> {
    let tables = ParsedTtf::tables(&entry.raw_bytes)?;
    let malformed = || Error::InvalidPdf("invalid TrueType signature glyph data".into());
    let table = |tag: &[u8; 4]| tables.get(tag).copied().ok_or_else(malformed);
    let word = |data: &[u8], at: usize| -> Result<usize> {
        let bytes = data.get(at..at + 2).ok_or_else(malformed)?;
        Ok(usize::from(u16::from_be_bytes([bytes[0], bytes[1]])))
    };
    let count = word(table(b"maxp")?, 4)?;
    let metrics = word(table(b"hhea")?, 34)?;
    let format = word(table(b"head")?, 50)?;
    if format > 1
        || metrics == 0
        || metrics > count
        || table(b"hmtx")?.len() < 2 * (count + metrics)
    {
        return Err(malformed());
    }
    let loca = table(b"loca")?;
    let glyf = table(b"glyf")?;
    let offset = |gid: usize| -> Result<usize> {
        if format == 0 {
            Ok(2 * word(loca, gid * 2)?)
        } else {
            Ok((word(loca, gid * 4)? << 16) | word(loca, gid * 4 + 2)?)
        }
    };
    let scale = 1000. / f64::from(entry.parsed.units_per_em);
    let mut bounds = Vec::with_capacity(shaped.len());
    for (gid, logical) in shaped {
        let gid = usize::from(*gid);
        if gid == 0 || gid >= count {
            return Err(malformed());
        }
        let outline = glyf
            .get(offset(gid)?..offset(gid + 1)?)
            .ok_or_else(malformed)?;
        if outline.is_empty() && logical.chars().all(char::is_whitespace) {
            bounds.push([0.; 4]);
            continue;
        }
        if outline.len() < 10 {
            return Err(malformed());
        }
        let bbox = [2usize, 4, 6, 8]
            .map(|i| f64::from(i16::from_be_bytes([outline[i], outline[i + 1]])) * scale);
        if bbox[0] > bbox[2] || bbox[1] > bbox[3] {
            return Err(malformed());
        }
        bounds.push(bbox);
    }
    Ok(bounds)
}

/// One line for a signature, with a font of its own.
fn signature_ttf(builder: &mut PdfBuilder, font: &[u8], text: &str) -> Result<PreparedText> {
    let mut face = TextFont::new(builder, font)?;
    let line = face.prepare(builder, text, 1.0, false)?;
    face.finish(builder)?;
    Ok(line)
}

/// Reuse the overlay shaper, glyph preflight, ToUnicode and font emitters for a
/// single self-contained line in a signature appearance.
pub(crate) fn signature_line(
    builder: &mut PdfBuilder,
    text: &str,
    font: Option<&[u8]>,
    width: f64,
    height: f64,
) -> Result<(PdfVal, String)> {
    let latin = if font.is_none() && is_pure_ascii_printable(text) {
        builder.try_add_object(PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Font")),
            (b"Subtype".to_vec(), PdfVal::name(b"Type1")),
            (b"BaseFont".to_vec(), PdfVal::name(b"Helvetica")),
            (b"Encoding".to_vec(), PdfVal::name(b"WinAnsiEncoding")),
        ]))?
    } else {
        0
    };
    let line = if let Some(ttf) = font {
        signature_ttf(builder, ttf, text)?
    } else if is_pure_ascii_printable(text) {
        helvetica_text(latin, text, 1.0)
    } else if can_write(ARABIC_FONT, text, false)? {
        signature_ttf(builder, ARABIC_FONT, text)?
    } else {
        built_in_text(builder, text, 1.0, false, &mut 0)?
    };
    let mut fonts = Vec::new();
    line.push_fonts_into(&mut fonts);
    // Reserve space for ascenders and descenders, extending either side
    // for deeper stacks so the appearance clip cannot cut off the vowel.
    let bottom = line.vertical[0].min(-0.35);
    let top = line.vertical[1].max(if text.chars().any(|c| arabic_forms(c).is_some()) {
        1.15
    } else {
        0.95
    });
    let size = (width * 0.95 / line.width_pt.max(0.01)).min(height * 0.975 / (top - bottom));
    if size < 0.1 {
        return Err(Error::InvalidPdf("signature label does not fit".into()));
    }
    Ok((
        PdfVal::Dict(fonts),
        line.emit_bt_ops(
            size as f32,
            (width - size * line.width_pt) * 0.5,
            (height - size * (top + bottom)) * 0.5,
        ),
    ))
}

/// Prepare `text` with the first of these that has every letter:
/// 1. the chosen TrueType font,
/// 2. Helvetica, which needs no embedding, for plain ASCII,
/// 3. the Arabic font that comes with Wathaeq,
/// 4. the few hand-drawn shapes of [`built_in_text`].
fn prepare_overlay_text(
    builder: &mut PdfBuilder,
    helvetica_id: u32,
    text: &str,
    font_size: f32,
    rtl_hint: bool,
    custom_ttf: Option<&[u8]>,
    fonts: &mut OverlayFonts,
) -> Result<PreparedText> {
    if let Some(ttf) = custom_ttf {
        if let Some(line) = fonts.write(builder, ttf, text, font_size, rtl_hint)? {
            return Ok(line);
        }
    }
    if is_pure_ascii_printable(text) && !rtl_hint {
        return Ok(helvetica_text(helvetica_id, text, font_size));
    }
    if let Some(line) = fonts.write(builder, ARABIC_FONT, text, font_size, rtl_hint)? {
        return Ok(line);
    }
    built_in_text(builder, text, font_size, rtl_hint, &mut fonts.slot)
}

fn helvetica_text(helvetica_id: u32, text: &str, font_size: f32) -> PreparedText {
    PreparedText {
        fonts: vec![("F1".to_string(), helvetica_id)],
        segments: vec![TextSegment {
            font: "F1".into(),
            token: pdf_literal_ascii(text),
            x: 0.,
            y: 0.,
        }],
        spoken: None,
        vertical: [0.; 2],
        width_pt: helvetica_text_width(text, font_size),
    }
}

/// Text in self-contained `/Type3` fonts of simple hand-drawn shapes, split at 255 unique
/// glyphs per font.
fn built_in_text(
    builder: &mut PdfBuilder,
    text: &str,
    font_size: f32,
    rtl_hint: bool,
    font_slot_seq: &mut usize,
) -> Result<PreparedText> {
    // Unicode / Arabic Type3 Font(s): split cleanly into multiple fonts whenever unique glyphs
    // exceed 255 so code 255 is NEVER reused across distinct characters!
    let visual = shape_and_reorder_visual(text, rtl_hint);
    let mut unique_glyphs: Vec<(char, String, u16, u32)> = Vec::new();
    let mut glyph_idx_map: HashMap<(char, String), usize> = HashMap::new();
    let mut run_indices: Vec<usize> = Vec::with_capacity(visual.len());

    for (vis_ch, logical) in visual {
        let key = (vis_ch, logical.clone());
        let g_idx = if let Some(&idx) = glyph_idx_map.get(&key) {
            idx
        } else {
            let (w, ops) = type3_glyph_ops_and_width(vis_ch)?;
            let proc_id = builder.try_add_object(PdfVal::Stream {
                dict: Vec::new(),
                data: ops,
            })?;
            let idx = unique_glyphs.len();
            glyph_idx_map.insert(key, idx);
            unique_glyphs.push((vis_ch, logical, w, proc_id));
            idx
        };
        run_indices.push(g_idx);
    }

    // Emit one Type3 font per chunk of up to 255 unique glyphs.
    let mut fonts: Vec<(String, u32)> = Vec::new();
    for chunk in unique_glyphs.chunks(255) {
        let mut char_procs = Vec::with_capacity(chunk.len());
        let mut diffs = vec![PdfVal::Int(1)];
        let mut widths = Vec::with_capacity(chunk.len());
        let mut cmap_pairs = Vec::with_capacity(chunk.len());
        for (local_idx, (_, logical, w, proc_id)) in chunk.iter().enumerate() {
            let code = (local_idx + 1) as u8;
            let gname = format!("g{code}");
            char_procs.push((gname.as_bytes().to_vec(), PdfVal::obj_ref(*proc_id)));
            diffs.push(PdfVal::name(gname.as_bytes()));
            widths.push(PdfVal::Int(i64::from(*w)));
            cmap_pairs.push((u16::from(code), logical.clone()));
        }
        let last_char = chunk.len().max(1) as i64;
        let tounicode_id = builder.try_add_object(build_tounicode_cmap(&cmap_pairs, false))?;
        let type3_id = builder.try_add_object(PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Font")),
            (b"Subtype".to_vec(), PdfVal::name(b"Type3")),
            (
                b"FontBBox".to_vec(),
                PdfVal::rect(0.0, -200.0, 1000.0, 800.0),
            ),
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
        fonts.push((format!("FU{}", *font_slot_seq), type3_id));
    }

    let mut layout = TextLayout::default();
    for idx in run_indices {
        let (ch, logical, width, _) = &unique_glyphs[idx];
        let code = idx % 255 + 1;
        // The vector mark paths are centered at x=190. Include the round
        // stroke caps in their bounds and leave room for dots on the base.
        let bounds = match *ch {
            '\u{0650}' => [98., -82., 282., 22.],
            '\u{064D}' => [98., -82., 282., 92.],
            ch if is_arabic_transparent(ch) => [88., 638., 292., 782.],
            _ => {
                let top = match logical.as_str() {
                    "ب" | "ت" | "ث" | "م" | "س" | "د" | "ر" => 530.,
                    _ => 800.,
                };
                [0., -140., f64::from(*width), top]
            }
        };
        layout.push(
            &fonts[idx / 255].0,
            &format!("{code:02X}"),
            logical,
            *width,
            bounds,
        );
    }
    Ok(layout.finish(fonts, font_size))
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

pub(crate) fn resolve_val_from_builder_or_base(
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
        .and_then(|v| {
            resolve_val_from_builder_or_base(builder, base_xref, v, max_depth)
                .ok()
                .flatten()
        })
        .and_then(|v| parse_pdf_rect(&v))
        .unwrap_or((0.0, 0.0, 612.0, 792.0));
    let cb_opt = page
        .and_then(|p| p.dict_get(b"CropBox"))
        .and_then(|v| {
            resolve_val_from_builder_or_base(builder, base_xref, v, max_depth)
                .ok()
                .flatten()
        })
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
        .and_then(|v| {
            resolve_val_from_builder_or_base(builder, base_xref, v, max_depth)
                .ok()
                .flatten()
        })
        .and_then(|v| v.as_i64())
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
                    if let Some(w) = attrs
                        .get("width")
                        .and_then(|s| parse_svg_numbers(s).first().copied())
                    {
                        if w > 0.0 {
                            vb_w = w;
                        }
                    }
                    if let Some(h) = attrs
                        .get("height")
                        .and_then(|s| parse_svg_numbers(s).first().copied())
                    {
                        if h > 0.0 {
                            vb_h = h;
                        }
                    }
                }
            }
            "rect" => {
                let x = attrs
                    .get("x")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let y = attrs
                    .get("y")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let w = attrs
                    .get("width")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let h = attrs
                    .get("height")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                if w > 0.0 && h > 0.0 {
                    emit_svg_paint_prefix(&attrs, &mut ops)?;
                    ops.push_str(&format!("{x:.3} {y:.3} {w:.3} {h:.3} re\n"));
                    emit_svg_paint_suffix(&attrs, &mut ops)?;
                }
            }
            "line" => {
                let x1 = attrs
                    .get("x1")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let y1 = attrs
                    .get("y1")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let x2 = attrs
                    .get("x2")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let y2 = attrs
                    .get("y2")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                emit_svg_paint_prefix(&attrs, &mut ops)?;
                ops.push_str(&format!("{x1:.3} {y1:.3} m {x2:.3} {y2:.3} l S\nQ\n"));
            }
            "circle" | "ellipse" => {
                let cx = attrs
                    .get("cx")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let cy = attrs
                    .get("cy")
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let (rx, ry) = if tag_name == "circle" {
                    let r = attrs
                        .get("r")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(0.0);
                    (r, r)
                } else {
                    (
                        attrs
                            .get("rx")
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0),
                        attrs
                            .get("ry")
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0),
                    )
                };
                if rx > 0.0 && ry > 0.0 {
                    let k = 0.5522847498;
                    let kx = rx * k;
                    let ky = ry * k;
                    emit_svg_paint_prefix(&attrs, &mut ops)?;
                    ops.push_str(&format!(
                        "{:.3} {:.3} m\n\
                         {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\n\
                         {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\n\
                         {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\n\
                         {:.3} {:.3} {:.3} {:.3} {:.3} {:.3} c\nh\n",
                        cx + rx,
                        cy,
                        cx + rx,
                        cy + ky,
                        cx + kx,
                        cy + ry,
                        cx,
                        cy + ry,
                        cx - kx,
                        cy + ry,
                        cx - rx,
                        cy + ky,
                        cx - rx,
                        cy,
                        cx - rx,
                        cy - ky,
                        cx - kx,
                        cy - ry,
                        cx,
                        cy - ry,
                        cx + kx,
                        cy - ry,
                        cx + rx,
                        cy - ky,
                        cx + rx,
                        cy,
                    ));
                    emit_svg_paint_suffix(&attrs, &mut ops)?;
                }
            }
            "polygon" | "polyline" => {
                if let Some(pts_s) = attrs.get("points") {
                    let nums = parse_svg_numbers(pts_s);
                    if nums.len() >= 4 {
                        emit_svg_paint_prefix(&attrs, &mut ops)?;
                        ops.push_str(&format!("{:.3} {:.3} m\n", nums[0], nums[1]));
                        for pair in nums[2..].as_chunks::<2>().0 {
                            ops.push_str(&format!("{:.3} {:.3} l\n", pair[0], pair[1]));
                        }
                        if tag_name == "polygon" {
                            ops.push_str("h\n");
                        }
                        emit_svg_paint_suffix(&attrs, &mut ops)?;
                    }
                }
            }
            "path" => {
                if let Some(d) = attrs.get("d") {
                    let path_ops = svg_path_d_to_pdf(d);
                    if !path_ops.is_empty() {
                        emit_svg_paint_prefix(&attrs, &mut ops)?;
                        ops.push_str(&path_ops);
                        emit_svg_paint_suffix(&attrs, &mut ops)?;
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
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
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
                    if v.is_finite() {
                        out.push(v);
                    }
                }
                cur.clear();
            }
            cur.push(ch);
        } else if !cur.is_empty() {
            if let Ok(v) = cur.parse::<f64>() {
                if v.is_finite() {
                    out.push(v);
                }
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        if let Ok(v) = cur.parse::<f64>() {
            if v.is_finite() {
                out.push(v);
            }
        }
    }
    out
}

fn parse_svg_color(val: &str) -> Result<Option<[f64; 3]>> {
    let v = val.trim().to_ascii_lowercase();
    if v == "none" || v == "transparent" {
        return Ok(None);
    }
    if let Some(hex) = v.strip_prefix('#') {
        let b = hex.as_bytes();
        let hex_digit = |c: u8| -> Option<u8> {
            match c {
                b'0'..=b'9' => Some(c - b'0'),
                b'a'..=b'f' => Some(10 + (c - b'a')),
                b'A'..=b'F' => Some(10 + (c - b'A')),
                _ => None,
            }
        };
        if b.len() == 6 && b.iter().all(|c| c.is_ascii_hexdigit()) {
            let r = (hex_digit(b[0]).unwrap() << 4) | hex_digit(b[1]).unwrap();
            let g = (hex_digit(b[2]).unwrap() << 4) | hex_digit(b[3]).unwrap();
            let bl = (hex_digit(b[4]).unwrap() << 4) | hex_digit(b[5]).unwrap();
            return Ok(Some([
                f64::from(r) / 255.0,
                f64::from(g) / 255.0,
                f64::from(bl) / 255.0,
            ]));
        } else if b.len() == 3 && b.iter().all(|c| c.is_ascii_hexdigit()) {
            let r = hex_digit(b[0]).unwrap() * 17;
            let g = hex_digit(b[1]).unwrap() * 17;
            let bl = hex_digit(b[2]).unwrap() * 17;
            return Ok(Some([
                f64::from(r) / 255.0,
                f64::from(g) / 255.0,
                f64::from(bl) / 255.0,
            ]));
        }
        return Err(Error::InvalidPdf(format!(
            "malformed SVG hex color '{val}'"
        )));
    }
    Ok(Some(match v.as_str() {
        "black" => [0.0, 0.0, 0.0],
        "white" => [1.0, 1.0, 1.0],
        "red" => [0.85, 0.1, 0.1],
        "green" => [0.1, 0.6, 0.2],
        "blue" => [0.1, 0.3, 0.85],
        "gray" | "grey" => [0.5, 0.5, 0.5],
        _ => [0.2, 0.2, 0.2],
    }))
}

fn emit_svg_paint_prefix(attrs: &HashMap<String, String>, ops: &mut String) -> Result<()> {
    ops.push_str("q\n");
    let fill = attrs.get("fill").map(String::as_str).unwrap_or("black");
    if let Some([r, g, b]) = parse_svg_color(fill)? {
        ops.push_str(&format!("{r:.3} {g:.3} {b:.3} rg\n"));
    }
    if let Some(stroke) = attrs.get("stroke") {
        if let Some([r, g, b]) = parse_svg_color(stroke)? {
            ops.push_str(&format!("{r:.3} {g:.3} {b:.3} RG\n"));
        }
    }
    if let Some(sw) = attrs
        .get("stroke-width")
        .and_then(|s| s.parse::<f64>().ok())
    {
        if sw.is_finite() && sw > 0.0 {
            ops.push_str(&format!("{sw:.3} w\n"));
        }
    }
    Ok(())
}

fn emit_svg_paint_suffix(attrs: &HashMap<String, String>, ops: &mut String) -> Result<()> {
    let has_fill =
        parse_svg_color(attrs.get("fill").map(String::as_str).unwrap_or("black"))?.is_some();
    let has_stroke = match attrs.get("stroke") {
        Some(s) => parse_svg_color(s)?.is_some(),
        None => false,
    };
    match (has_fill, has_stroke) {
        (true, true) => ops.push_str("B\nQ\n"),
        (true, false) => ops.push_str("f\nQ\n"),
        (false, true) => ops.push_str("S\nQ\n"),
        (false, false) => ops.push_str("n\nQ\n"),
    }
    Ok(())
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
                if cmd == b'm' {
                    cx += x;
                    cy += y;
                } else {
                    cx = x;
                    cy = y;
                }
                sx = cx;
                sy = cy;
                ops.push_str(&format!("{cx:.3} {cy:.3} m\n"));
                cmd = if cmd == b'm' { b'l' } else { b'L' };
            }
            b'L' | b'l' => {
                let Some(x) = read_num(&mut i) else { break };
                let Some(y) = read_num(&mut i) else { break };
                if cmd == b'l' {
                    cx += x;
                    cy += y;
                } else {
                    cx = x;
                    cy = y;
                }
                ops.push_str(&format!("{cx:.3} {cy:.3} l\n"));
            }
            b'H' | b'h' => {
                let Some(x) = read_num(&mut i) else { break };
                if cmd == b'h' {
                    cx += x;
                } else {
                    cx = x;
                }
                ops.push_str(&format!("{cx:.3} {cy:.3} l\n"));
            }
            b'V' | b'v' => {
                let Some(y) = read_num(&mut i) else { break };
                if cmd == b'v' {
                    cy += y;
                } else {
                    cy = y;
                }
                ops.push_str(&format!("{cx:.3} {cy:.3} l\n"));
            }
            b'C' | b'c' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                ) else {
                    break;
                };
                let (ax1, ay1, ax2, ay2, ax, ay) = if cmd == b'c' {
                    (cx + x1, cy + y1, cx + x2, cy + y2, cx + x, cy + y)
                } else {
                    (x1, y1, x2, y2, x, y)
                };
                cx = ax;
                cy = ay;
                ops.push_str(&format!(
                    "{ax1:.3} {ay1:.3} {ax2:.3} {ay2:.3} {ax:.3} {ay:.3} c\n"
                ));
            }
            b'Q' | b'q' => {
                let (Some(qx), Some(qy), Some(x), Some(y)) = (
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                    read_num(&mut i),
                ) else {
                    break;
                };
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
                cx = ax;
                cy = ay;
                ops.push_str(&format!(
                    "{c1x:.3} {c1y:.3} {c2x:.3} {c2y:.3} {ax:.3} {ay:.3} c\n"
                ));
            }
            b'Z' | b'z' => {
                ops.push_str("h\n");
                cx = sx;
                cy = sy;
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
    let view_state = if show_on_screen {
        b"ON".as_slice()
    } else {
        b"OFF".as_slice()
    };
    let print_state = if show_on_print {
        b"ON".as_slice()
    } else {
        b"OFF".as_slice()
    };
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
        (
            b"WathaeqOverlayKind".to_vec(),
            PdfVal::name(kind.pdf_name()),
        ),
    ]))?;
    Ok(CreatedOcg { id, show_on_screen })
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
        (
            b"Category".to_vec(),
            PdfVal::Array(vec![PdfVal::name(b"View")]),
        ),
    ]));
    as_arr.push(PdfVal::Dict(vec![
        (b"Event".to_vec(), PdfVal::name(b"Print")),
        (b"OCGs".to_vec(), PdfVal::Array(new_refs)),
        (
            b"Category".to_vec(),
            PdfVal::Array(vec![PdfVal::name(b"Print")]),
        ),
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
pub(crate) fn ensure_page_resources_dict(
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
            let resolved =
                resolve_val_from_builder_or_base(builder, base_xref, &ref_val, max_depth)?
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
pub(crate) fn ensure_resource_subdict(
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
            if let Some((_, res)) = entries
                .iter_mut()
                .find(|(k, _)| k.as_slice() == b"Resources")
            {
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
    let res = builder
        .get_object(page_id)
        .and_then(|p| p.dict_get(b"Resources"));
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
pub(crate) fn resolve_flat_contents(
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
                            let converted =
                                convert_maybe_ref_preserving(elem, depth + 1, max_depth)?;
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
            if let Some((_, res_val)) = entries
                .iter_mut()
                .find(|(k, _)| k.as_slice() == b"Resources")
            {
                if let Some(res_entries) = res_val.dict_entries_mut() {
                    if let Some((_, xdict)) = res_entries
                        .iter_mut()
                        .find(|(k, _)| k.as_slice() == b"XObject")
                    {
                        xdict.dict_set(xobj_name.as_bytes(), PdfVal::obj_ref(form_id));
                    }
                    if let Some((_, pdict)) = res_entries
                        .iter_mut()
                        .find(|(k, _)| k.as_slice() == b"Properties")
                    {
                        pdict.dict_set(prop_name.as_bytes(), PdfVal::obj_ref(ocg_id));
                    }
                }
            }
        }
    }

    let draw_ops =
        format!("q\n/Artifact BMC\n/OC /{prop_name} BDC\n/{xobj_name} Do\nEMC\nEMC\nQ\n");
    let draw_compressed = miniz_oxide::deflate::compress_to_vec_zlib(draw_ops.as_bytes(), 6);
    let draw_stream_id = builder.try_add_object(PdfVal::Stream {
        dict: vec![
            (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
            (b"WathaeqOverlayStream".to_vec(), PdfVal::Bool(true)),
            (
                b"WathaeqOverlayKind".to_vec(),
                PdfVal::name(kind.pdf_name()),
            ),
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
                (
                    b"WathaeqOverlayKind".to_vec(),
                    PdfVal::name(kind.pdf_name()),
                ),
            ],
            data: prefix_ops.into_bytes(),
        })?;
        let big_q_id = builder.try_add_object(PdfVal::Stream {
            dict: vec![
                (b"WathaeqOverlayStream".to_vec(), PdfVal::Bool(true)),
                (
                    b"WathaeqOverlayKind".to_vec(),
                    PdfVal::name(kind.pdf_name()),
                ),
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
    let mut custom_fonts = OverlayFonts::default();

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
                    let page_num = cfg.start_page_num.wrapping_add(idx);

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
                        (
                            hl_raw,
                            h - f64::from(cfg.margin_y) - f64::from(font_size),
                            0,
                        ),
                        (
                            &cfg.header_center,
                            h - f64::from(cfg.margin_y) - f64::from(font_size),
                            1,
                        ),
                        (
                            hr_raw,
                            h - f64::from(cfg.margin_y) - f64::from(font_size),
                            2,
                        ),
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
                            &mut custom_fonts,
                        )?;
                        prep.push_fonts_into(&mut fonts);
                        let x_pos = match align {
                            0 => f64::from(cfg.margin_x),
                            1 => (w - prep.width_pt) * 0.5,
                            _ => (w - f64::from(cfg.margin_x) - prep.width_pt).max(0.0),
                        };
                        ops.push_str(&prep.emit_bt_ops(font_size, x_pos, y_pos));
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
                    Background,
                    Text,
                    XObj { id: u32, width: f64, height: f64 },
                }

                let asset = match &cfg.content {
                    WatermarkContent::Background { .. } => PreparedWatermarkAsset::Background,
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
                        crate::pages::ensure_not_truncated(&wm_doc, "apply PDF watermark")?;
                        if *page_index >= wm_doc.page_count() {
                            return Err(Error::PageOutOfBounds {
                                page: *page_index,
                                count: wm_doc.page_count(),
                            });
                        }
                        let paper = crate::redact::paper::for_export(&wm_doc, &[*page_index])?;
                        let source = paper.as_ref().map_or(&wm_doc, |paper| paper.doc.as_ref());
                        let mut wm_copier = PdfCopier::new(source.raw_pdf(), limits);
                        wm_copier.mark_source_pages_tree_pruned();
                        let (fid, fw, fh) = crate::export::page_to_form_xobject_opts(
                            source,
                            *page_index,
                            &mut wm_copier,
                            builder,
                            true,
                            false,
                            limits,
                            paper.as_ref(),
                        )?;
                        PreparedWatermarkAsset::XObj {
                            id: fid,
                            width: fw,
                            height: fh,
                        }
                    }
                    WatermarkContent::Svg { bytes } => {
                        let (sw, sh, svg_ops) = svg_to_pdf_ops(bytes, limits)?;
                        let compressed =
                            miniz_oxide::deflate::compress_to_vec_zlib(svg_ops.as_bytes(), 6);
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
                        vec![(
                            w * (0.5 + f64::from(cfg.offset_x)),
                            h * (0.5 - f64::from(cfg.offset_y)),
                        )]
                    };

                    match (&cfg.content, &asset) {
                        (WatermarkContent::Background { color }, _) => {
                            let [r, g, b] = color.map(|v| v.clamp(0., 1.));
                            ops.push_str(&format!(
                                "{r:.5} {g:.5} {b:.5} rg 0 0 {w:.4} {h:.4} re f\n"
                            ));
                        }
                        (
                            WatermarkContent::Text {
                                text,
                                font_size,
                                color,
                            },
                            PreparedWatermarkAsset::Text,
                        ) => {
                            let [r, g, b] = [
                                color[0].clamp(0.0, 1.0),
                                color[1].clamp(0.0, 1.0),
                                color[2].clamp(0.0, 1.0),
                            ];
                            let mut prep = prepare_overlay_text(
                                builder,
                                helvetica_id,
                                text,
                                1.0,
                                false,
                                cfg.font_bytes.as_deref(),
                                &mut custom_fonts,
                            )?;
                            // Letters that climb the page look like lines of their own.
                            if sin_a.abs() > 0.01 {
                                prep.spoken = Some(text.clone());
                            }
                            prep.push_fonts_into(&mut fonts);
                            let fs = if *font_size > 0.0 {
                                (f64::from(*font_size) * scale).clamp(6.0, 240.0)
                            } else {
                                (prep.size_to_span(w.min(h), cfg.tile) * scale).max(1.0)
                            } as f32;
                            ops.push_str(&format!("{r:.3} {g:.3} {b:.3} rg\n"));
                            for (cx, cy) in centers {
                                let ox = -prep.width_pt * f64::from(fs) * 0.5;
                                let oy = -f64::from(fs) * prep.middle();
                                ops.push_str(&format!(
                                    "q\n{cos_a:.5} {sin_a:.5} {neg_sin:.5} {cos_a:.5} {cx:.2} {cy:.2} cm\n{}Q\n",
                                    prep.emit_bt_ops(fs, ox, oy),
                                    neg_sin = -sin_a
                                ));
                            }
                        }
                        (
                            WatermarkContent::Image { .. },
                            PreparedWatermarkAsset::XObj {
                                id,
                                width: iw,
                                height: ih,
                            },
                        ) => {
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
                            PreparedWatermarkAsset::XObj {
                                id,
                                width: fw,
                                height: fh,
                            },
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
                        if matches!(cfg.content, WatermarkContent::Background { .. }) {
                            OverlayPlacement::Behind
                        } else {
                            cfg.placement
                        },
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
                        &mut custom_fonts,
                    )?;
                    let m = f64::from(cfg.margin.max(4.0));
                    let (x_pos, y_pos) = match cfg.position {
                        BatesPosition::TopLeft => (m, h - m - f64::from(font_size)),
                        BatesPosition::TopCenter => {
                            ((w - prep.width_pt) * 0.5, h - m - f64::from(font_size))
                        }
                        BatesPosition::TopRight => (
                            (w - m - prep.width_pt).max(0.0),
                            h - m - f64::from(font_size),
                        ),
                        BatesPosition::BottomLeft => (m, m),
                        BatesPosition::BottomCenter => ((w - prep.width_pt) * 0.5, m),
                        BatesPosition::BottomRight => ((w - m - prep.width_pt).max(0.0), m),
                    };

                    let ops = format!(
                        "q\n{r:.3} {g:.3} {b:.3} rg\n{}Q\n",
                        prep.emit_bt_ops(font_size, x_pos, y_pos)
                    );
                    let mut b_fonts = Vec::new();
                    prep.push_fonts_into(&mut b_fonts);
                    let form_id = build_overlay_form(
                        builder,
                        OverlayKind::Bates,
                        (0.0, 0.0, w, h),
                        geom.vis_to_user,
                        ops.as_bytes(),
                        b_fonts,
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

    custom_fonts.finish(builder)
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
            (
                b"BBox".to_vec(),
                PdfVal::rect(bbox.0, bbox.1, bbox.2, bbox.3),
            ),
            (
                b"Matrix".to_vec(),
                PdfVal::Array(matrix.iter().map(|&v| PdfVal::Real(v)).collect()),
            ),
            (b"Resources".to_vec(), PdfVal::Dict(resources)),
            (b"OC".to_vec(), PdfVal::obj_ref(ocg_id)),
            (
                b"WathaeqOverlayKind".to_vec(),
                PdfVal::name(kind.pdf_name()),
            ),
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
        crate::pages::ensure_not_truncated(doc, "apply Bates batch")?;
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

        let stamped =
            apply_overlays_compact_preserving(doc, &[OverlayLayer::Bates(local_cfg)], limits)?;
        outputs.push(stamped.bytes);

        counter = next_counter;
        log.entries.push(BatesLogEntry {
            document: (*name).to_string(),
            first_bates,
            last_bates,
            stamped_pages: stamped_count,
            unclear: stamped.unclear,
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
pub fn strip_wathaeq_overlays(doc: &Document, kind_filter: Option<OverlayKind>) -> Result<Vec<u8>> {
    strip_wathaeq_overlays_with_options(doc, kind_filter, false)
}

/// Consent-aware variant of [`strip_wathaeq_overlays`] allowing explicit decryption (`allow_decrypt: true`)
/// when stripping overlays from an encrypted PDF into an unencrypted output PDF.
pub fn strip_wathaeq_overlays_with_options(
    doc: &Document,
    kind_filter: Option<OverlayKind>,
    allow_decrypt: bool,
) -> Result<Vec<u8>> {
    strip_wathaeq_overlays_checked(doc, kind_filter, allow_decrypt).map(|new| new.bytes)
}

/// [`strip_wathaeq_overlays_with_options`], and whether something in the file could not be read to
/// its end, so that it may hold content of deleted pages.
pub fn strip_wathaeq_overlays_checked(
    doc: &Document,
    kind_filter: Option<OverlayKind>,
    allow_decrypt: bool,
) -> Result<Written> {
    crate::pages::ensure_not_truncated(doc, "strip overlays")?;
    if !allow_decrypt && doc.security_report().encryption.encrypted {
        return Err(Error::EncryptionUnsupported(
            "cannot strip overlays from encrypted PDF into unencrypted output without allow_decrypt"
                .to_string(),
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
    copier.seed_mapping(xref.root_id(), catalog_id);

    let count = doc.page_count();
    let mut page_ids = Vec::with_capacity(count);
    let mut annots: HashMap<ObjectIdentifier, u32> = HashMap::new();
    for p in 0..count {
        let pid = builder.try_alloc_id()?;
        page_ids.push(pid);
        if let Some(oid) = pdf.pages()[p].raw().obj_id() {
            copier.seed_mapping(oid, pid);
        }
        let list = pdf.pages()[p].raw().get::<HArray<'_>>(b"Annots");
        for annot in list.iter().flat_map(HArray::raw_iter) {
            let Some(id) = annot.as_obj_ref().map(ObjectIdentifier::from) else {
                continue;
            };
            if let std::collections::hash_map::Entry::Vacant(e) = annots.entry(id) {
                let new_id = builder.try_alloc_id()?;
                e.insert(new_id);
                copier.seed_mapping(id, new_id);
            }
        }
    }
    copier.leave_rest(&(0..count).collect(), &annots, true);

    let mut removed_ocg_ids: HashSet<u32> = HashSet::new();
    for (p, &pid) in page_ids.iter().enumerate() {
        copier.import_page_into(p, pid, pages_id, Some(&annots), true, &mut builder)?;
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
        copier.convert_dict(&base_cat, &mut builder, 0, &[b"Pages", b"Outlines"])?
    } else {
        PdfVal::Dict(Vec::new())
    };
    catalog.dict_set(b"Type", PdfVal::name(b"Catalog"));
    catalog.dict_set(b"Pages", PdfVal::obj_ref(pages_id));
    crate::pages::rebuild_outline(
        doc,
        &page_ids,
        &mut copier,
        &mut builder,
        &mut catalog,
        limits,
    )?;

    // Also identify any Wathaeq OCGs matching `kind_filter` inside `/Catalog /OCProperties`
    // and prune ONLY those OCGs while preserving all unrelated document OCGs!
    if let Some(ocp_val) = catalog.dict_remove(b"OCProperties") {
        if let Some(cleaned) =
            prune_oc_properties(&mut builder, ocp_val, kind_filter, &removed_ocg_ids)
        {
            catalog.dict_set(b"OCProperties", cleaned);
        }
    }
    let there: HashSet<u32> = page_ids.iter().copied().collect();
    let partial = copier.is_partial();
    let depth = limits.max_depth;
    crate::pages::drop_lost(&mut builder, &mut catalog, &page_ids, partial, depth)?;
    crate::left_out::clean(&mut builder, &mut catalog, &there, partial, limits.max_depth);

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

    Ok(Written {
        bytes: builder.finish_compact(limits)?,
        unclear: builder.is_unclear(),
    })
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
            if let Some((_, res)) = entries
                .iter_mut()
                .find(|(k, _)| k.as_slice() == b"Resources")
            {
                if let Some(res_entries) = res.dict_entries_mut() {
                    if let Some((_, xdict)) = res_entries
                        .iter_mut()
                        .find(|(k, _)| k.as_slice() == b"XObject")
                    {
                        if let Some(xe) = xdict.dict_entries_mut() {
                            xe.retain(|(k, _)| !remove_xobj_names.contains(k));
                        }
                    }
                    if let Some((_, pdict)) = res_entries
                        .iter_mut()
                        .find(|(k, _)| k.as_slice() == b"Properties")
                    {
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
            PdfVal::Ref(id, _) => builder
                .get_object(id)
                .cloned()
                .unwrap_or_else(|| PdfVal::Dict(Vec::new())),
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
            MaybeRef::Ref(r) => xref.get::<HObject<'_>>(r.into()).and_then(|o| match o {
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
    fn overlay_tokens_without_an_explicit_date_use_only_the_available_clock() {
        let expanded = expand_overlay_tokens(
            "<<Page>>/<<TotalPages>> <<Date>> <<HijriDate>> <<Filename>>",
            2,
            3,
            "File.pdf",
            None,
            false,
        );
        #[cfg(target_arch = "wasm32")]
        assert_eq!(expanded, "2/3 <<Date>> <<HijriDate>> File.pdf");
        #[cfg(not(target_arch = "wasm32"))]
        {
            assert!(expanded.starts_with("2/3 "));
            assert!(expanded.ends_with(" H File.pdf"));
            assert!(!expanded.contains("<<"));
        }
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
    fn combining_marks_stack_independently_without_advancing_the_pen() {
        let mut line = TextLayout::default();
        line.push("F", "01", "م", 500, [0., -100., 500., 400.]);
        for mark in ["\u{0651}", "\u{0650}", "\u{064E}", "\u{064D}"] {
            // A mark may have negative bearings and a nonzero font advance.
            line.push("F", "02", mark, 200, [-100., 60., 40., 180.]);
        }
        line.push("F", "03", "ت", 450, [0., 0., 450., 500.]);
        let run = line.finish(vec![], 1.);
        let s = &run.segments;
        assert_eq!(s.len(), 6);
        assert!(s[1].y + 60. > 400. && s[2].y + 180. < -100.);
        assert!(s[3].y + 60. > s[1].y + 180.);
        assert!(s[4].y + 180. < s[2].y + 60.);
        assert!(s[1..5].iter().all(|m| m.x == 280.));
        assert_eq!((s[5].x, s[5].y), (500., 0.));
    }

    #[test]
    fn headers_watermarks_and_bates_apply_non_destructively_and_strip_cleanly() {
        let raw = make_pdf(&["Body One", "Body Two"]);
        let mut session = EditSession::open(raw, Limits::standalone()).unwrap();

        session
            .add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
                header_left: "CONFIDENTIAL".to_string(),
                footer_center: "Page <<Page>> of <<TotalPages>>".to_string(),
                shrink_to_avoid_overlap: true,
                ..Default::default()
            }))
            .unwrap();

        session
            .add_overlay(OverlayLayer::Watermark(WatermarkConfig {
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
            }))
            .unwrap();

        let png = encode_png(4, 4, &[120u8; 4 * 4 * 4]).unwrap();
        session
            .add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                content: WatermarkContent::Image { bytes: png },
                angle_deg: 45.0,
                opacity: 0.4,
                placement: OverlayPlacement::Above,
                ..Default::default()
            }))
            .unwrap();

        session
            .add_overlay(OverlayLayer::Bates(BatesConfig {
                prefix: "EXH-".to_string(),
                start_number: 100,
                digits: 5,
                ..Default::default()
            }))
            .unwrap();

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
        s1_sess
            .add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                content: WatermarkContent::Text {
                    text: "STAMP-1".to_string(),
                    font_size: 24.0,
                    color: [0.3, 0.3, 0.3],
                },
                angle_deg: 0.0,
                show_on_screen: true,
                show_on_print: true,
                ..Default::default()
            }))
            .unwrap();
        s1_sess
            .add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                content: WatermarkContent::Text {
                    text: "PRINT-ONLY".to_string(),
                    font_size: 24.0,
                    color: [0.3, 0.3, 0.3],
                },
                angle_deg: 0.0,
                show_on_screen: false,
                show_on_print: true,
                ..Default::default()
            }))
            .unwrap();
        let inc1 = s1_sess.save_bytes(SaveMode::Incremental).unwrap();
        assert!(inc1.starts_with(&raw));

        // Second incremental stamp on top of the first! Must NOT collide with WqOv1/WqOc1!
        let mut s2_sess = EditSession::open(inc1.clone(), Limits::standalone()).unwrap();
        s2_sess
            .add_overlay(OverlayLayer::Bates(BatesConfig {
                prefix: "B-".to_string(),
                start_number: 1,
                digits: 3,
                ..Default::default()
            }))
            .unwrap();
        let inc2 = s2_sess.save_bytes(SaveMode::Incremental).unwrap();
        assert!(inc2.starts_with(&inc1));

        let reopened = Document::open(inc2, Limits::standalone()).unwrap();
        let text = reopened.page_text(0).unwrap().text.clone();
        assert!(
            text.contains("Part One Body"),
            "indirect /Resources & /Contents array stream 1 must survive"
        );
        assert!(
            text.contains("Part Two Body"),
            "indirect /Contents array stream 2 must survive"
        );
        assert!(
            text.contains("STAMP-1"),
            "first visible overlay must survive second save without collision"
        );
        assert!(
            !text.contains("PRINT-ONLY"),
            "show_on_screen=false overlay must be hidden in view state (/D /OFF)"
        );
        assert!(text.contains("B-001"), "second overlay must be present");
        assert_eq!(count_wathaeq_overlays(&reopened, 0).unwrap(), 3);

        // Verify existing OCG was preserved, print-only OCG is in /OFF, and /AS rules exist!
        let xref = reopened.raw_pdf().xref();
        let cat = xref.get::<HDict<'_>>(xref.root_id()).unwrap();
        let ocp = cat.get::<HDict<'_>>(b"OCProperties").unwrap();
        let ocgs = ocp.get::<HArray<'_>>(b"OCGs").unwrap();
        assert_eq!(
            ocgs.raw_iter().count(),
            4,
            "existing OCG + 3 new overlay OCGs must all be present"
        );
        let d_dict = ocp.get::<HDict<'_>>(b"D").unwrap();
        assert!(
            d_dict.get::<HArray<'_>>(b"OFF").is_some(),
            "view-hidden OCG must be listed in /OFF"
        );
        assert!(
            d_dict.get::<HArray<'_>>(b"AS").is_some(),
            "View/Print /AS usage rules must be emitted"
        );

        // Stripping Wathaeq overlays must preserve the original unrelated OCG!
        let stripped = strip_wathaeq_overlays(&reopened, None).unwrap();
        let clean = Document::open(stripped, Limits::standalone()).unwrap();
        let clean_cat = clean
            .raw_pdf()
            .xref()
            .get::<HDict<'_>>(clean.raw_pdf().xref().root_id())
            .unwrap();
        let clean_ocp = clean_cat
            .get::<HDict<'_>>(b"OCProperties")
            .expect("unrelated OCG must survive strip");
        assert_eq!(
            clean_ocp
                .get::<HArray<'_>>(b"OCGs")
                .unwrap()
                .raw_iter()
                .count(),
            1
        );
    }

    #[test]
    fn arabic_rtl_overlays_preserve_unicode_and_arabic_indic_digits_without_question_marks() {
        let raw = make_pdf(&["English Body", "Second Page"]);
        let mut session = EditSession::open(raw, Limits::standalone()).unwrap();
        session
            .add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
                header_right: "وثيقة رسمية".to_string(),
                footer_center: "صفحة <<Page>> من <<TotalPages>>".to_string(),
                rtl: true,
                ..Default::default()
            }))
            .unwrap();
        session
            .add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                content: WatermarkContent::Text {
                    text: "سري".to_string(),
                    font_size: 36.0,
                    color: [0.5, 0.1, 0.1],
                },
                angle_deg: 0.0,
                ..Default::default()
            }))
            .unwrap();

        let saved = session.save_bytes(SaveMode::Compact).unwrap();
        let reopened = Document::open(saved, Limits::standalone()).unwrap();
        let text0 = reopened.page_text(0).unwrap().text.clone();
        assert!(
            !text0.contains('?'),
            "Arabic overlay text must NEVER degrade to '?': {text0}"
        );
        assert!(
            text0.contains('١'),
            "RTL page number must preserve Arabic-Indic ١: {text0}"
        );
        assert!(
            text0.contains('٢'),
            "RTL total pages must preserve Arabic-Indic ٢: {text0}"
        );
        assert!(
            text0.contains("وثيقة") || text0.contains("رسمية"),
            "Arabic header must extract cleanly: {text0}"
        );
        assert!(
            text0.contains("سري"),
            "Arabic watermark must extract cleanly: {text0}"
        );
    }

    #[test]
    fn svg_and_pdf_page_watermarks_apply_cleanly() {
        let raw = make_pdf(&["Target Page"]);
        let stamp_pdf = make_pdf(&["STAMP PDF VECTOR"]);
        let svg = br##"<svg viewBox="0 0 100 100"><rect x="10" y="10" width="80" height="80" fill="#aa2222" stroke="black" stroke-width="2"/><circle cx="50" cy="50" r="20" fill="none" stroke="blue"/></svg>"##;

        let mut session = EditSession::open(raw, Limits::standalone()).unwrap();
        session
            .add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                content: WatermarkContent::PdfPage {
                    bytes: stamp_pdf,
                    page_index: 0,
                },
                angle_deg: 0.0,
                opacity: 0.5,
                ..Default::default()
            }))
            .unwrap();
        session
            .add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                content: WatermarkContent::Svg {
                    bytes: svg.to_vec(),
                },
                angle_deg: 15.0,
                opacity: 0.4,
                ..Default::default()
            }))
            .unwrap();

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
        p.catalog(WRef::new(1))
            .pages(WRef::new(2))
            .outlines(WRef::new(7));
        p.pages(WRef::new(2))
            .kids([WRef::new(3), WRef::new(5)])
            .count(2);
        p.type1_font(WRef::new(9)).base_font(Name(b"Helvetica"));
        let mut c1 = Content::new();
        c1.begin_text()
            .set_font(Name(b"F1"), 12.0)
            .next_line(72.0, 700.0)
            .show(Str(b"Doc1P1"))
            .end_text();
        p.stream(WRef::new(4), &c1.finish());
        p.page(WRef::new(3))
            .parent(WRef::new(2))
            .media_box(WRect::new(0.0, 0.0, 612.0, 792.0))
            .contents(WRef::new(4))
            .resources()
            .fonts()
            .pair(Name(b"F1"), WRef::new(9));
        let mut c2 = Content::new();
        c2.begin_text()
            .set_font(Name(b"F1"), 12.0)
            .next_line(72.0, 700.0)
            .show(Str(b"Doc1P2"))
            .end_text();
        p.stream(WRef::new(6), &c2.finish());
        p.page(WRef::new(5))
            .parent(WRef::new(2))
            .media_box(WRect::new(0.0, 0.0, 612.0, 792.0))
            .contents(WRef::new(6))
            .resources()
            .fonts()
            .pair(Name(b"F1"), WRef::new(9));
        p.outline(WRef::new(7))
            .first(WRef::new(8))
            .last(WRef::new(8))
            .count(1);
        p.outline_item(WRef::new(8))
            .parent(WRef::new(7))
            .title(pdf_writer::TextStr("Bookmark Kept"))
            .dest()
            .page(WRef::new(3))
            .fit();
        p.document_info(WRef::new(10))
            .title(pdf_writer::TextStr("Legal Exhibit"));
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
        let (outputs, log) = apply_bates_batch(
            &[(&d1, "Exhibit1.pdf"), (&d2, "Exhibit2.pdf")],
            &cfg,
            Limits::standalone(),
        )
        .expect("bates batch");

        assert_eq!(log.entries[0].stamped_pages, 2);
        assert_eq!(log.entries[0].first_bates, "CASE-0001-A");
        assert_eq!(log.entries[0].last_bates, "CASE-0002-A");
        assert_eq!(log.entries[1].first_bates, "CASE-0003-A");
        assert_eq!(log.entries[1].last_bates, "CASE-0004-A");
        assert_eq!(log.next_number, 5);

        let out1 = Document::open(outputs[0].clone(), Limits::standalone()).unwrap();
        assert_eq!(
            out1.outline().len(),
            1,
            "bates batch must preserve bookmarks"
        );
        assert_eq!(out1.outline()[0].title, "Bookmark Kept");
        assert_eq!(out1.metadata().title.as_deref(), Some("Legal Exhibit"));

        // Counter overflow must return Err(BudgetExceeded)!
        let overflow_cfg = BatesConfig {
            start_number: u64::MAX,
            pages: None,
            ..Default::default()
        };
        assert!(matches!(
            apply_bates_batch(
                &[(&d1, "Overflow.pdf")],
                &overflow_cfg,
                Limits::standalone()
            ),
            Err(Error::BudgetExceeded(_))
        ));
    }

    #[test]
    fn round3_svg_malformed_utf8_color_returns_error_without_panic() {
        let raw = make_pdf(&["Target"]);
        let bad_svg =
            r##"<svg viewBox="0 0 100 100"><rect x="0" y="0" width="50" height="50" fill="#é1"/></svg>"##
                .as_bytes();
        let mut session = EditSession::open(raw, Limits::standalone()).unwrap();
        session
            .add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                content: WatermarkContent::Svg {
                    bytes: bad_svg.to_vec(),
                },
                ..Default::default()
            }))
            .unwrap();
        let err = session.save_bytes(SaveMode::Compact).unwrap_err();
        assert!(
            matches!(err, Error::InvalidPdf(_)),
            "malformed UTF-8 SVG hex color must return InvalidPdf without panicking, got: {err:?}"
        );
    }

    #[test]
    fn round3_type3_splits_over_255_unique_glyphs_and_custom_ttf_uses_gsub_and_dedups_fontfile2() {
        // 1. Build a minimal valid synthetic TrueType font with `cmap` (format 4) containing base
        //    Arabic `س` (U+0633 -> gid 1), `ر` (U+0631 -> gid 2), `ي` (U+064A -> gid 3) plus ASCII
        //    `A` (U+0041 -> gid 4), and a `GSUB` `init` lookup mapping gid 1 -> gid 5 (NO Presentation
        //    Forms-B in cmap!). Must resolve shaped gid 5 via GSUB and embed `/FontFile2` ONCE across 2 pages!
        let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::new();

        // `head` (54 bytes): unitsPerEm = 1000, bbox = [0, -200, 800, 800]
        let mut head = vec![0u8; 54];
        head[18..20].copy_from_slice(&1000u16.to_be_bytes());
        head[36..38].copy_from_slice(&0i16.to_be_bytes());
        head[38..40].copy_from_slice(&(-200i16).to_be_bytes());
        head[40..42].copy_from_slice(&800i16.to_be_bytes());
        head[42..44].copy_from_slice(&800i16.to_be_bytes());
        tables.push((*b"head", head));

        // `hhea` (36 bytes): ascender=800, descender=-200, numHMetrics=6
        let mut hhea = vec![0u8; 36];
        hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
        hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
        hhea[34..36].copy_from_slice(&6u16.to_be_bytes());
        tables.push((*b"hhea", hhea));

        // `hmtx`: 6 * 4 bytes
        let mut hmtx = Vec::new();
        for w in [500u16, 620, 420, 560, 600, 640] {
            hmtx.extend_from_slice(&w.to_be_bytes());
            hmtx.extend_from_slice(&0i16.to_be_bytes());
        }
        tables.push((*b"hmtx", hmtx));

        // `cmap`: platform 3, encoding 1, Format 4 with 5 segments:
        //   0x0041..=0x0041 -> gid 4 (delta = 4 - 0x41)
        //   0x0631..=0x0631 -> gid 2 (delta = 2 - 0x631)
        //   0x0633..=0x0633 -> gid 1 (delta = 1 - 0x633)
        //   0x064A..=0x064A -> gid 3 (delta = 3 - 0x64A)
        //   0xFFFF..=0xFFFF -> delta 1
        let segs: &[(u16, u16, i16)] = &[
            (0x0041, 0x0041, 4i16.wrapping_sub(0x0041)),
            (0x0631, 0x0631, 2i16.wrapping_sub(0x0631)),
            (0x0633, 0x0633, 1i16.wrapping_sub(0x0633)),
            (0x064A, 0x064A, 3i16.wrapping_sub(0x064A)),
            (0xFFFF, 0xFFFF, 1),
        ];
        let seg_count = segs.len() as u16;
        let seg_count_x2 = seg_count * 2;
        let mut fmt4 = Vec::new();
        fmt4.extend_from_slice(&4u16.to_be_bytes()); // format
        let sub_len = (16 + segs.len() * 8) as u16;
        fmt4.extend_from_slice(&sub_len.to_be_bytes());
        fmt4.extend_from_slice(&0u16.to_be_bytes()); // language
        fmt4.extend_from_slice(&seg_count_x2.to_be_bytes());
        fmt4.extend_from_slice(&8u16.to_be_bytes()); // searchRange
        fmt4.extend_from_slice(&2u16.to_be_bytes()); // entrySelector
        fmt4.extend_from_slice(&2u16.to_be_bytes()); // rangeShift
        for &(_, end, _) in segs {
            fmt4.extend_from_slice(&end.to_be_bytes());
        }
        fmt4.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
        for &(start, _, _) in segs {
            fmt4.extend_from_slice(&start.to_be_bytes());
        }
        for &(_, _, delta) in segs {
            fmt4.extend_from_slice(&delta.to_be_bytes());
        }
        for _ in segs {
            fmt4.extend_from_slice(&0u16.to_be_bytes()); // idRangeOffset
        }
        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0u16.to_be_bytes()); // version
        cmap.extend_from_slice(&1u16.to_be_bytes()); // numTables
        cmap.extend_from_slice(&3u16.to_be_bytes()); // platformID = Windows
        cmap.extend_from_slice(&1u16.to_be_bytes()); // encodingID = Unicode BMP
        cmap.extend_from_slice(&12u32.to_be_bytes()); // offset
        cmap.extend_from_slice(&fmt4);
        tables.push((*b"cmap", cmap));

        // `GSUB`: 1 feature `init` -> lookup 0 -> SingleSubst Format 2 mapping gid 1 (`س`) -> gid 5!
        // Header (10 bytes): major=1, minor=0, scriptList=10, featureList=12, lookupList=28
        let mut gsub = Vec::new();
        gsub.extend_from_slice(&1u16.to_be_bytes()); // major
        gsub.extend_from_slice(&0u16.to_be_bytes()); // minor
        gsub.extend_from_slice(&10u16.to_be_bytes()); // scriptListOff
        gsub.extend_from_slice(&12u16.to_be_bytes()); // featureListOff
        gsub.extend_from_slice(&28u16.to_be_bytes()); // lookupListOff
                                                      // ScriptList at 10 (2 bytes): count=0
        gsub.extend_from_slice(&0u16.to_be_bytes());
        // FeatureList at 12 (16 bytes): count=1, record=("init", off=8 -> abs 20), FeatureTable at 20 (8 bytes)
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(b"init");
        gsub.extend_from_slice(&8u16.to_be_bytes());
        // FeatureTable at 20: params=0, lookupCount=1, lookupIndex=0, pad=0
        gsub.extend_from_slice(&0u16.to_be_bytes());
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&0u16.to_be_bytes());
        gsub.extend_from_slice(&0u16.to_be_bytes());
        // LookupList at 28: count=1, lookupOff=4 (-> abs 32)
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&4u16.to_be_bytes());
        // LookupTable at 32: type=1 (SingleSubst), flag=0, subCount=1, subOff=8 (-> abs 40)
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&0u16.to_be_bytes());
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&8u16.to_be_bytes());
        // SingleSubst Format 2 at 40: fmt=2, covOff=8 (-> abs 48), glyphCount=1, subst=[5]
        gsub.extend_from_slice(&2u16.to_be_bytes());
        gsub.extend_from_slice(&8u16.to_be_bytes());
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&5u16.to_be_bytes());
        // Coverage Format 1 at 48: fmt=1, glyphCount=1, glyphs=[1]
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&1u16.to_be_bytes());
        tables.push((*b"GSUB", gsub));

        // Assemble sfnt binary
        let mut ttf = Vec::new();
        ttf.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        ttf.extend_from_slice(&(tables.len() as u16).to_be_bytes());
        ttf.extend_from_slice(&0u16.to_be_bytes());
        ttf.extend_from_slice(&0u16.to_be_bytes());
        ttf.extend_from_slice(&0u16.to_be_bytes());
        let mut offset = 12 + tables.len() * 16;
        for (tag, data) in &tables {
            ttf.extend_from_slice(tag);
            ttf.extend_from_slice(&0u32.to_be_bytes()); // checksum
            ttf.extend_from_slice(&(offset as u32).to_be_bytes());
            ttf.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offset += data.len();
        }
        for (_, data) in &tables {
            ttf.extend_from_slice(data);
        }

        // Verify ParsedTtf shapes `"سري"` via GSUB `init` so `س` resolves to gid 5 (not 0 or 1),
        // visually ordered RTL as `[ي(3), ر(2), س_init(5)]`!
        let parsed = ParsedTtf::parse(&ttf).expect("parse synthetic TTF");
        let shaped = parsed.shape_and_reorder("سري", true).unwrap();
        assert_eq!(
            shaped,
            vec![
                (3u16, "ي".to_string()),
                (2u16, "ر".to_string()),
                (5u16, "س".to_string()),
            ]
        );
        // Missing glyph (e.g. `Z`) MUST return Err instead of silent `.notdef` (gid 0)!
        assert!(parsed.shape_and_reorder("Z", false).is_err());

        // Apply custom TTF header across 2 pages -> `/FontFile2` must be embedded ONCE!
        let raw = make_pdf(&["P1", "P2"]);
        let mut session = EditSession::open(raw, Limits::standalone()).unwrap();
        session
            .add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
                header_right: "سري".to_string(),
                footer_center: String::new(),
                rtl: true,
                font_bytes: Some(ttf),
                ..Default::default()
            }))
            .unwrap();
        let saved = session.save_bytes(SaveMode::Compact).unwrap();
        let reopened = Document::open(saved, Limits::standalone()).unwrap();
        let xref = reopened.raw_pdf().xref();
        let mut type0_ids: HashSet<ObjectIdentifier> = HashSet::new();
        let mut ff2_ids: HashSet<ObjectIdentifier> = HashSet::new();
        for p in 0..2 {
            let page = &reopened.raw_pdf().pages()[p];
            let xobjs = page
                .raw()
                .get::<HDict<'_>>(b"Resources")
                .unwrap()
                .get::<HDict<'_>>(b"XObject")
                .unwrap();
            for (_, v) in xobjs.entries() {
                let MaybeRef::Ref(r) = v else { continue };
                let Some(HObject::Stream(form)) = xref.get::<HObject<'_>>(r.into()) else {
                    continue;
                };
                if form
                    .dict()
                    .get::<HName<'_>>(b"WathaeqOverlayKind")
                    .is_none()
                {
                    continue;
                }
                let fonts = form
                    .dict()
                    .get::<HDict<'_>>(b"Resources")
                    .unwrap()
                    .get::<HDict<'_>>(b"Font")
                    .unwrap();
                for (_, fv) in fonts.entries() {
                    if let MaybeRef::Ref(fr) = fv {
                        let fid: ObjectIdentifier = fr.into();
                        if let Some(fdict) = xref.get::<HDict<'_>>(fid) {
                            if fdict.get::<HName<'_>>(b"Subtype").as_deref() == Some(b"Type0") {
                                type0_ids.insert(fid);
                                if let Some(descs) = fdict.get::<HArray<'_>>(b"DescendantFonts") {
                                    for d in descs.iter::<HDict<'_>>() {
                                        if let Some(fd) = d.get::<HDict<'_>>(b"FontDescriptor") {
                                            if let Some(ff2_ref) = fd.get_ref(b"FontFile2") {
                                                ff2_ids.insert(ff2_ref.into());
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(
            type0_ids.len(),
            1,
            "multi-page custom TTF header must share one Type0 font object, found {type0_ids:?}"
        );
        assert_eq!(
            ff2_ids.len(),
            1,
            "multi-page custom TTF header must share one /FontFile2 stream, found {ff2_ids:?}"
        );

        // 2. Verify Type3 built-in font splits cleanly when >255 unique characters are prepared
        //    (no glyph-code 255 reuse!).
        let mut many = String::new();
        for ch in '\u{0021}'..='\u{007E}' {
            many.push(ch);
        }
        // Add Arabic letters in isolated, initial, medial, final contexts + Arabic-Indic digits + diacritics
        for ch in [
            'ا', 'ب', 'ت', 'ث', 'ج', 'ح', 'خ', 'د', 'ذ', 'ر', 'ز', 'س', 'ش', 'ص', 'ض', 'ط', 'ظ',
            'ع', 'غ', 'ف', 'ق', 'ك', 'ل', 'م', 'ن', 'ه', 'و', 'ي', 'ة', 'ى', 'ئ', 'أ', 'إ', 'آ',
            'ؤ', 'ء',
        ] {
            many.push(' ');
            many.push(ch);
            many.push(' ');
            many.push(ch);
            many.push('ب');
            many.push(' ');
            many.push('ب');
            many.push(ch);
            many.push('ب');
            many.push(' ');
            many.push('ب');
            many.push(ch);
        }
        for d in '\u{0660}'..='\u{0669}' {
            many.push(d);
        }
        for d in '\u{06F0}'..='\u{06F9}' {
            many.push(d);
        }
        for d in '\u{064B}'..='\u{0655}' {
            many.push(d);
        }
        for sym in ['،', '؛', '؟', 'ـ', '·', '°', '©', '®', '–', '—'] {
            many.push(sym);
        }
        // Add isolated & final Lam-Alef ligatures (`لا`, `لأ`, `لإ`, `لآ`) to push well past 255 unique glyphs.
        for lig in [" لا ", " بلا ", " لأ ", " بلأ ", " لإ ", " بلإ ", " لآ ", " بلآ "]
        {
            many.push_str(lig);
        }
        // Also add diacritic combinations on letters to guarantee >255 unique `(vis_ch, logical)` keys.
        let mut b = PdfBuilder::new();
        let prep = built_in_text(&mut b, &many, 12.0, false, &mut 0)
        .expect("prepare >255 unique glyphs");
        assert!(
            prep.fonts.len() >= 2,
            "expected >= 2 Type3 font chunks when unique glyphs > 255, got {}",
            prep.fonts.len()
        );
    }

    #[test]
    fn round4_custom_ttf_preserves_lam_alef_without_ligature_and_applies_general_gsub_ligatures() {
        // Build a synthetic TTF with:
        //   'f' (0x0066) -> gid 1
        //   'i' (0x0069) -> gid 2
        //   'ا' (0x0627) -> gid 3
        //   'ل' (0x0644) -> gid 4
        //   GSUB `liga` lookup: [gid 1 ('f'), gid 2 ('i')] -> gid 5 ('fi' ligature)
        //   NO Lam-Alef ligature and NO Presentation Form-B entries!
        let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::new();
        let mut head = vec![0u8; 54];
        head[18..20].copy_from_slice(&1000u16.to_be_bytes());
        head[36..38].copy_from_slice(&0i16.to_be_bytes());
        head[38..40].copy_from_slice(&(-200i16).to_be_bytes());
        head[40..42].copy_from_slice(&800i16.to_be_bytes());
        head[42..44].copy_from_slice(&800i16.to_be_bytes());
        tables.push((*b"head", head));

        let mut hhea = vec![0u8; 36];
        hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
        hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
        hhea[34..36].copy_from_slice(&6u16.to_be_bytes());
        tables.push((*b"hhea", hhea));

        let mut hmtx = Vec::new();
        for w in [500u16, 400, 300, 320, 440, 620] {
            hmtx.extend_from_slice(&w.to_be_bytes());
            hmtx.extend_from_slice(&0i16.to_be_bytes());
        }
        tables.push((*b"hmtx", hmtx));

        let segs: &[(u16, u16, i16)] = &[
            (0x0066, 0x0066, 1i16.wrapping_sub(0x0066)),
            (0x0069, 0x0069, 2i16.wrapping_sub(0x0069)),
            (0x0627, 0x0627, 3i16.wrapping_sub(0x0627)),
            (0x0644, 0x0644, 4i16.wrapping_sub(0x0644)),
            (0xFFFF, 0xFFFF, 1),
        ];
        let seg_count_x2 = (segs.len() as u16) * 2;
        let mut fmt4 = Vec::new();
        fmt4.extend_from_slice(&4u16.to_be_bytes());
        fmt4.extend_from_slice(&((16 + segs.len() * 8) as u16).to_be_bytes());
        fmt4.extend_from_slice(&0u16.to_be_bytes());
        fmt4.extend_from_slice(&seg_count_x2.to_be_bytes());
        fmt4.extend_from_slice(&8u16.to_be_bytes());
        fmt4.extend_from_slice(&2u16.to_be_bytes());
        fmt4.extend_from_slice(&2u16.to_be_bytes());
        for &(_, end, _) in segs {
            fmt4.extend_from_slice(&end.to_be_bytes());
        }
        fmt4.extend_from_slice(&0u16.to_be_bytes());
        for &(start, _, _) in segs {
            fmt4.extend_from_slice(&start.to_be_bytes());
        }
        for &(_, _, delta) in segs {
            fmt4.extend_from_slice(&delta.to_be_bytes());
        }
        for _ in segs {
            fmt4.extend_from_slice(&0u16.to_be_bytes());
        }
        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&3u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&12u32.to_be_bytes());
        cmap.extend_from_slice(&fmt4);
        tables.push((*b"cmap", cmap));

        // GSUB: 1 feature `liga` -> lookup 0 -> LigatureSubst Format 1: [1, 2] -> 5
        let mut gsub = Vec::new();
        gsub.extend_from_slice(&1u16.to_be_bytes()); // major
        gsub.extend_from_slice(&0u16.to_be_bytes()); // minor
        gsub.extend_from_slice(&10u16.to_be_bytes()); // scriptListOff
        gsub.extend_from_slice(&12u16.to_be_bytes()); // featureListOff
        gsub.extend_from_slice(&28u16.to_be_bytes()); // lookupListOff
                                                      // ScriptList at 10
        gsub.extend_from_slice(&0u16.to_be_bytes());
        // FeatureList at 12: count=1, ("liga", off=8 -> 20)
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(b"liga");
        gsub.extend_from_slice(&8u16.to_be_bytes());
        // FeatureTable at 20: params=0, lookupCount=1, idx=0, pad=0
        gsub.extend_from_slice(&0u16.to_be_bytes());
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&0u16.to_be_bytes());
        gsub.extend_from_slice(&0u16.to_be_bytes());
        // LookupList at 28: count=1, lookupOff=4 (-> 32)
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&4u16.to_be_bytes());
        // LookupTable at 32: type=4 (LigatureSubst), flag=0, subCount=1, subOff=8 (-> 40)
        gsub.extend_from_slice(&4u16.to_be_bytes());
        gsub.extend_from_slice(&0u16.to_be_bytes());
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&8u16.to_be_bytes());
        // LigatureSubst Format 1 at 40: fmt=1, covOff=8 (-> 48), ligSetCount=1, ligSetOff=14 (-> 54)
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&8u16.to_be_bytes());
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&14u16.to_be_bytes());
        // Coverage Format 1 at 48 (6 bytes): fmt=1, count=1, glyph=[1]
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&1u16.to_be_bytes());
        // LigatureSet at 54 (4 bytes): ligCount=1, ligOff=4 (-> 58)
        gsub.extend_from_slice(&1u16.to_be_bytes());
        gsub.extend_from_slice(&4u16.to_be_bytes());
        // Ligature at 58 (6 bytes): ligGlyph=5, compCount=2, components=[2]
        gsub.extend_from_slice(&5u16.to_be_bytes());
        gsub.extend_from_slice(&2u16.to_be_bytes());
        gsub.extend_from_slice(&2u16.to_be_bytes());
        tables.push((*b"GSUB", gsub));

        let mut ttf = Vec::new();
        ttf.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        ttf.extend_from_slice(&(tables.len() as u16).to_be_bytes());
        ttf.extend_from_slice(&0u16.to_be_bytes());
        ttf.extend_from_slice(&0u16.to_be_bytes());
        ttf.extend_from_slice(&0u16.to_be_bytes());
        let mut offset = 12 + tables.len() * 16;
        for (tag, data) in &tables {
            ttf.extend_from_slice(tag);
            ttf.extend_from_slice(&0u32.to_be_bytes());
            ttf.extend_from_slice(&(offset as u32).to_be_bytes());
            ttf.extend_from_slice(&(data.len() as u32).to_be_bytes());
            offset += data.len();
        }
        for (_, data) in &tables {
            ttf.extend_from_slice(data);
        }

        let parsed = ParsedTtf::parse(&ttf).expect("parse synthetic ligature TTF");

        // 1. `"لا"` WITHOUT any Lam-Alef ligature in font MUST emit BOTH Alef (gid 3) and Lam (gid 4)
        //    in visual RTL order — NEVER silently discarding Alef!
        let la_shaped = parsed.shape_and_reorder("لا", true).unwrap();
        assert_eq!(
            la_shaped,
            vec![(3u16, "ا".to_string()), (4u16, "ل".to_string())],
            "Lam-Alef without ligature must emit both glyphs distinctly"
        );

        // 2. General multi-char GSUB `liga` ligature `"fi"` MUST collapse into gid 5 with logical `"fi"`!
        let fi_shaped = parsed.shape_and_reorder("fi", false).unwrap();
        assert_eq!(fi_shaped, vec![(5u16, "fi".to_string())]);

        // 3. End-to-end overlay preparation emits `<00030004>` for `"لا"` and `<0005>` for `"fi"`,
        //    and extracted text preserves `"لا"` cleanly!
        let raw = make_pdf(&["Body"]);
        let mut sess = EditSession::open(raw, Limits::standalone()).unwrap();
        sess.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Text {
                text: "لا".to_string(),
                font_size: 24.0,
                color: [0.0, 0.0, 0.0],
            },
            font_bytes: Some(ttf.clone()),
            angle_deg: 0.0,
            ..Default::default()
        }))
        .unwrap();
        let saved = sess.save_bytes(SaveMode::Compact).unwrap();
        let reopened = Document::open(saved, Limits::standalone()).unwrap();
        let extracted = reopened.page_text(0).unwrap().text.clone();
        assert!(
            extracted.contains('ل') && extracted.contains('ا'),
            "extracted text must retain both Lam and Alef: {extracted}"
        );

        // A font without the letters gives way to the Arabic font that comes with Wathaeq.
        let mut sess = EditSession::open(make_pdf(&["Body"]), Limits::standalone()).unwrap();
        sess.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Text {
                text: "سري".to_string(),
                font_size: 24.0,
                color: [0.0, 0.0, 0.0],
            },
            font_bytes: Some(ttf),
            ..Default::default()
        }))
        .unwrap();
        let saved = sess.save_bytes(SaveMode::Compact).unwrap();
        let reopened = Document::open(saved, Limits::standalone()).unwrap();
        assert!(reopened.page_text(0).unwrap().text.contains("سري"));

        // 4. Built-in Type3 isolated vs final Lam-Alef must have distinct widths and geometry.
        let (iso_w, iso_ops) = type3_glyph_ops_and_width('\u{FEFB}').unwrap();
        let (fin_w, fin_ops) = type3_glyph_ops_and_width('\u{FEFC}').unwrap();
        assert_ne!(
            iso_w, fin_w,
            "isolated vs final Lam-Alef must have distinct widths"
        );
        assert_ne!(
            iso_ops, fin_ops,
            "isolated vs final Lam-Alef must have distinct vector outlines"
        );
    }
}
