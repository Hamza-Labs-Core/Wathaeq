// SPDX-License-Identifier: MPL-2.0
//! Acrobat-parity page organization, page labels, cropping, merging, splitting,
//! replacement, and command-pattern Undo/Redo editing session for Wathaeq Phase 2.

use crate::document::Document;
use crate::error::{Error, Result};
use crate::image_io::decode_image;
use crate::limits::Limits;
use crate::outline::OutlineItem;
use crate::overlay::{apply_overlays_to_builder, merge_oc_properties, CreatedOcg};
use crate::protect::{allows_everything, Protection};
use crate::security::decode_pdf_string_bounded;
use crate::writer::{
    checked_pdf_gen, convert_dict_preserving_refs, convert_maybe_ref_preserving,
    find_inherited_entry, inspect_pdf_base_xref, write_incremental_update, PdfBuilder, PdfCopier,
    PdfVal, SaveMode, SaveOptions, Written,
};
use hayro_syntax::object::{
    Array as HArray, Dict as HDict, MaybeRef, Name as HName, Object as HObject, ObjectIdentifier,
};
use hayro_syntax::page::Rotation;
use hayro_syntax::xref::XRef;
use hayro_syntax::Pdf;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// Maximum Undo/Redo history depth retained per `EditSession`.
pub const MAX_UNDO_HISTORY: usize = 100;

mod resize;
pub use resize::ResizeSpec;

/// Standard and custom PDF page sizes in points (`1 pt = 1/72 inch`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PageSize {
    /// US Letter (`612 × 792 pt`, 8.5 × 11 in).
    Letter,
    /// ISO A4 (`595.28 × 841.89 pt`, 210 × 297 mm).
    A4,
    /// ISO A3 (297 × 420 mm).
    A3,
    /// ISO A5 (148 × 210 mm).
    A5,
    /// US Legal (`612 × 1008 pt`, 8.5 × 14 in).
    Legal,
    /// Custom size `(width_pt, height_pt)`.
    Custom(f32, f32),
}

impl PageSize {
    /// Return `(width_pt, height_pt)` validated against `limits.max_page_dim_pt`.
    pub fn dimensions(self, limits: Limits) -> Result<(f32, f32)> {
        let (w, h) = match self {
            Self::Letter => (612.0, 792.0),
            Self::A4 => (595.28, 841.89),
            Self::A3 => (841.89, 1190.55),
            Self::A5 => (419.53, 595.28),
            Self::Legal => (612.0, 1008.0),
            Self::Custom(w, h) => (w, h),
        };
        if !w.is_finite() || !h.is_finite() || w < 1.0 || h < 1.0 {
            return Err(Error::InvalidPdf(format!(
                "invalid page dimensions ({w}x{h} pt)"
            )));
        }
        if w > limits.max_page_dim_pt || h > limits.max_page_dim_pt {
            return Err(Error::BudgetExceeded(format!(
                "page dimensions ({w}x{h} pt) exceed limit ({} pt)",
                limits.max_page_dim_pt
            )));
        }
        Ok((w, h))
    }
}

/// PDF rectangle `[x0, y0, x1, y1]` in bottom-left PDF user-space points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PdfBox {
    /// Lower-left X.
    pub x0: f64,
    /// Lower-left Y.
    pub y0: f64,
    /// Upper-right X.
    pub x1: f64,
    /// Upper-right Y.
    pub y1: f64,
}

impl PdfBox {
    /// Construct a normalized box (`x0 <= x1`, `y0 <= y1`).
    pub fn new(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        Self {
            x0: x0.min(x1),
            y0: y0.min(y1),
            x1: x0.max(x1),
            y1: y0.max(y1),
        }
    }

    /// Width in points.
    pub fn width(self) -> f64 {
        (self.x1 - self.x0).max(0.0)
    }

    /// Height in points.
    pub fn height(self) -> f64 {
        (self.y1 - self.y0).max(0.0)
    }

    /// Clamp `self` strictly inside `bounds`, returning an error if the resulting box has zero area.
    pub fn clamp_to(self, bounds: PdfBox) -> Result<PdfBox> {
        if !self.x0.is_finite()
            || !self.y0.is_finite()
            || !self.x1.is_finite()
            || !self.y1.is_finite()
        {
            return Err(Error::InvalidPdf("crop box contains non-finite coordinates".to_string()));
        }
        let x0 = self.x0.clamp(bounds.x0, bounds.x1);
        let y0 = self.y0.clamp(bounds.y0, bounds.y1);
        let x1 = self.x1.clamp(bounds.x0, bounds.x1);
        let y1 = self.y1.clamp(bounds.y0, bounds.y1);
        if x1 - x0 < 1.0 || y1 - y0 < 1.0 {
            return Err(Error::InvalidPdf(
                "crop box must have at least 1x1 pt area inside MediaBox".to_string(),
            ));
        }
        Ok(PdfBox { x0, y0, x1, y1 })
    }

    /// Convert to `PdfVal::Array`.
    pub fn to_pdf_val(self) -> PdfVal {
        PdfVal::rect(self.x0, self.y0, self.x1, self.y1)
    }
}

/// All five ISO 32000 page boxes for inspection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageBoxes {
    /// Required `/MediaBox`.
    pub media: PdfBox,
    /// Effective `/CropBox` (defaults to `media`).
    pub crop: PdfBox,
    /// Optional `/TrimBox`.
    pub trim: Option<PdfBox>,
    /// Optional `/BleedBox`.
    pub bleed: Option<PdfBox>,
    /// Optional `/ArtBox`.
    pub art: Option<PdfBox>,
}

/// Crop specification applied to selected pages.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CropSpec {
    /// Explicit PDF-space rectangle `[x0, y0, x1, y1]` (clamped to `/MediaBox`).
    Box(PdfBox),
    /// Margin insets `(left, top, right, bottom)` in points removed from the current `/MediaBox`.
    Margins {
        /// Left margin inset in points.
        left: f64,
        /// Top margin inset in points.
        top: f64,
        /// Right margin inset in points.
        right: f64,
        /// Bottom margin inset in points.
        bottom: f64,
    },
}

impl CropSpec {
    /// Resolve `self` against `media_box`, validating non-negative margins and non-zero result area.
    pub fn resolve(self, media_box: PdfBox) -> Result<PdfBox> {
        match self {
            Self::Box(b) => b.clamp_to(media_box),
            Self::Margins {
                left,
                top,
                right,
                bottom,
            } => {
                if !left.is_finite()
                    || !top.is_finite()
                    || !right.is_finite()
                    || !bottom.is_finite()
                    || left < 0.0
                    || top < 0.0
                    || right < 0.0
                    || bottom < 0.0
                {
                    return Err(Error::InvalidPdf(
                        "crop margins must be finite and non-negative".to_string(),
                    ));
                }
                PdfBox {
                    x0: media_box.x0 + left,
                    y0: media_box.y0 + bottom,
                    x1: media_box.x1 - right,
                    y1: media_box.y1 - top,
                }
                .clamp_to(media_box)
            }
        }
    }
}

/// Inspect all page boxes (`/MediaBox`, `/CropBox`, `/TrimBox`, `/BleedBox`, `/ArtBox`) for `page`.
pub fn page_boxes(doc: &Document, page: usize) -> Result<PageBoxes> {
    let raw_pages = doc.raw_pdf().pages();
    let p = raw_pages.get(page).ok_or(Error::PageOutOfBounds {
        page,
        count: doc.page_count(),
    })?;
    let mb = p.media_box();
    let cb = p.crop_box();
    let read_opt = |key: &[u8]| -> Option<PdfBox> {
        let r = p.raw().get::<hayro_syntax::object::Rect>(key)?;
        Some(PdfBox::new(r.x0, r.y0, r.x1, r.y1))
    };
    Ok(PageBoxes {
        media: PdfBox::new(mb.x0, mb.y0, mb.x1, mb.y1),
        crop: PdfBox::new(cb.x0, cb.y0, cb.x1, cb.y1),
        trim: read_opt(b"TrimBox"),
        bleed: read_opt(b"BleedBox"),
        art: read_opt(b"ArtBox"),
    })
}

// ============================================================================
// Page Selection Parser (`"1-5, 8, 12-15"`, Arabic-Indic digits, Even/Odd)
// ============================================================================

/// Normalize Arabic-Indic (`٠-٩`), Eastern Arabic-Indic (`۰-۹`), and Arabic comma (`،`) into ASCII.
fn normalize_range_input(spec: &str) -> String {
    let mut out = String::with_capacity(spec.len());
    for ch in spec.chars() {
        let mapped = match ch {
            '\u{0660}'..='\u{0669}' => char::from(b'0' + (ch as u32 - 0x0660) as u8),
            '\u{06F0}'..='\u{06F9}' => char::from(b'0' + (ch as u32 - 0x06F0) as u8),
            '\u{060C}' | ';' => ',',
            '\u{2013}' | '\u{2014}' => '-',
            other => other,
        };
        out.push(mapped);
    }
    out
}

/// Parse a 1-based page selection string (e.g. `"1-5, 8, 12-15"` or `"١-٣، ٥"`) into sorted,
/// deduplicated 0-based page indices validated against `page_count`.
pub fn parse_page_selection(spec: &str, page_count: usize) -> Result<Vec<usize>> {
    if page_count == 0 {
        return Err(Error::InvalidPdf("document has no pages".to_string()));
    }
    let norm = normalize_range_input(spec);
    let trimmed = norm.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "all" || lower == "*" {
        return Ok((0..page_count).collect());
    }
    if lower == "even" {
        return Ok(select_even(page_count));
    }
    if lower == "odd" {
        return Ok(select_odd(page_count));
    }

    let mut set = BTreeSet::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        if let Some((a_str, b_str)) = token.split_once('-') {
            let a = parse_one_based(a_str.trim(), page_count)?;
            let b = parse_one_based(b_str.trim(), page_count)?;
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            for idx in lo..=hi {
                set.insert(idx);
            }
        } else {
            let idx = parse_one_based(token, page_count)?;
            set.insert(idx);
        }
    }
    if set.is_empty() {
        return Err(Error::InvalidPdf(
            "page range contains no valid pages".to_string(),
        ));
    }
    Ok(set.into_iter().collect())
}

/// Hard cap on the output length of [`parse_page_list_ordered`] to bound memory/CPU on repeated
/// range expressions like `"1-10000,1-10000,..."`.
const MAX_ORDERED_PAGE_LIST: usize = 100_000;

/// Parse a 1-based page order specification preserving caller order (allowing reordering &
/// explicit order like `"3, 1-2"`).
pub fn parse_page_list_ordered(spec: &str, page_count: usize) -> Result<Vec<usize>> {
    if page_count == 0 {
        return Err(Error::InvalidPdf("document has no pages".to_string()));
    }
    let norm = normalize_range_input(spec);
    let trimmed = norm.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        if let Some((a_str, b_str)) = token.split_once('-') {
            let a = parse_one_based(a_str.trim(), page_count)?;
            let b = parse_one_based(b_str.trim(), page_count)?;
            let range_len = a.abs_diff(b).saturating_add(1);
            if out.len().saturating_add(range_len) > MAX_ORDERED_PAGE_LIST {
                return Err(Error::BudgetExceeded(format!(
                    "ordered page list exceeds maximum ({MAX_ORDERED_PAGE_LIST})"
                )));
            }
            if a <= b {
                for idx in a..=b {
                    out.push(idx);
                }
            } else {
                for idx in (b..=a).rev() {
                    out.push(idx);
                }
            }
        } else {
            if out.len() >= MAX_ORDERED_PAGE_LIST {
                return Err(Error::BudgetExceeded(format!(
                    "ordered page list exceeds maximum ({MAX_ORDERED_PAGE_LIST})"
                )));
            }
            out.push(parse_one_based(token, page_count)?);
        }
    }
    if out.is_empty() {
        return Err(Error::InvalidPdf(
            "page range contains no valid pages".to_string(),
        ));
    }
    Ok(out)
}

fn parse_one_based(token: &str, page_count: usize) -> Result<usize> {
    let n = token.parse::<usize>().map_err(|_| {
        Error::InvalidPdf(
            "invalid page number in range specification (expected 1-based page numbers)"
                .to_string(),
        )
    })?;
    if n == 0 || n > page_count {
        return Err(Error::PageOutOfBounds {
            page: n.saturating_sub(1),
            count: page_count,
        });
    }
    Ok(n - 1)
}

/// Return all 0-based page indices (`0..page_count`).
pub fn select_all(page_count: usize) -> Vec<usize> {
    (0..page_count).collect()
}

/// Return 0-based indices of 1-based even pages (`2, 4, 6, ...` -> `1, 3, 5, ...`).
pub fn select_even(page_count: usize) -> Vec<usize> {
    (0..page_count)
        .filter(|i| (i + 1).is_multiple_of(2))
        .collect()
}

/// Return 0-based indices of 1-based odd pages (`1, 3, 5, ...` -> `0, 2, 4, ...`).
pub fn select_odd(page_count: usize) -> Vec<usize> {
    (0..page_count)
        .filter(|i| !(i + 1).is_multiple_of(2))
        .collect()
}

/// Invert a page selection over `0..page_count`.
pub fn invert_selection(selected: &[usize], page_count: usize) -> Vec<usize> {
    let set: BTreeSet<usize> = selected.iter().copied().collect();
    (0..page_count).filter(|i| !set.contains(i)).collect()
}

// ============================================================================
// Page Labels (`/PageLabels` number tree: Roman, Decimal, Alpha, Arabic-Indic)
// ============================================================================

/// Numbering style for a `/PageLabels` range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageLabelStyle {
    /// Decimal Arabic numerals (`1, 2, 3` -> PDF `/D`).
    Decimal,
    /// Uppercase Roman numerals (`I, II, III` -> PDF `/R`).
    UpperRoman,
    /// Lowercase Roman numerals (`i, ii, iii` -> PDF `/r`).
    LowerRoman,
    /// Uppercase letters (`A, B, ..., Z, AA` -> PDF `/A`).
    UpperAlpha,
    /// Lowercase letters (`a, b, ..., z, aa` -> PDF `/a`).
    LowerAlpha,
    /// Arabic-Indic digits (`١، ٢، ٣` — rendered in UI and encoded cleanly as UTF-16BE `/P`).
    ArabicIndic,
    /// Prefix only, no numbering suffix (PDF: `/S` omitted).
    None,
}

/// A single range entry in `/PageLabels`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageLabelRange {
    /// Zero-based starting physical page index for this labeling range.
    pub start_page: usize,
    /// Numbering style.
    pub style: PageLabelStyle,
    /// Optional label prefix (e.g., `"A-"` or `"ملحق-"`).
    pub prefix: String,
    /// Starting numeric value (default `1`, must be `>= 1`).
    pub start_num: u32,
}

impl PageLabelRange {
    /// Create a range starting at `start_page` with numbering starting at `1`.
    pub fn new(start_page: usize, style: PageLabelStyle, prefix: impl Into<String>, start_num: u32) -> Self {
        Self {
            start_page,
            style,
            prefix: prefix.into(),
            start_num: start_num.max(1),
        }
    }
}

/// Maximum character length emitted for any single formatted page label (prevents memory blowup
/// on adversarial `/PageLabels` `/St` values such as `u32::MAX` under `/A` or `/R`).
const MAX_PAGE_LABEL_LEN: usize = 128;

/// Format an integer `>= 1` as Roman numerals (bounded against adversarial huge `/St`).
fn to_roman(mut n: u32, upper: bool) -> String {
    if n == 0 {
        return String::new();
    }
    if n > 39_999 {
        return n.to_string();
    }
    const TABLE: &[(u32, &str)] = &[
        (1000, "M"), (900, "CM"), (500, "D"), (400, "CD"),
        (100, "C"), (90, "XC"), (50, "L"), (40, "XL"),
        (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I"),
    ];
    let mut s = String::new();
    for &(val, sym) in TABLE {
        while n >= val && s.len() + sym.len() <= MAX_PAGE_LABEL_LEN {
            s.push_str(sym);
            n -= val;
        }
    }
    if upper { s } else { s.to_ascii_lowercase() }
}

/// Format an integer `>= 1` using ISO 32000-1 Table 159 alphabetic labeling (`A..Z, AA..ZZ`),
/// capped to `MAX_PAGE_LABEL_LEN` characters to prevent resource exhaustion on huge `/St`.
fn to_pdf_alpha(n: u32, upper: bool) -> String {
    if n == 0 {
        return String::new();
    }
    let idx = (n - 1) % 26;
    let repeat = (((n - 1) / 26) as usize)
        .saturating_add(1)
        .min(MAX_PAGE_LABEL_LEN);
    let ch = char::from((if upper { b'A' } else { b'a' }) + idx as u8);
    std::iter::repeat_n(ch, repeat).collect()
}

/// Format an integer using Arabic-Indic numerals (`٠١٢٣٤٥٦٧٨٩`).
pub fn to_arabic_indic(n: u32) -> String {
    n.to_string()
        .chars()
        .map(|c| {
            if c.is_ascii_digit() {
                char::from_u32(0x0660 + (c as u32 - b'0' as u32)).unwrap_or(c)
            } else {
                c
            }
        })
        .collect()
}

/// Format the display page label for physical 0-based `page_idx` given sorted `ranges`.
pub fn format_page_label(ranges: &[PageLabelRange], page_idx: usize) -> String {
    let active = ranges
        .iter()
        .filter(|r| r.start_page <= page_idx)
        .max_by_key(|r| r.start_page);
    let Some(range) = active else {
        return (page_idx + 1).to_string();
    };
    let delta = u32::try_from(page_idx.saturating_sub(range.start_page)).unwrap_or(u32::MAX);
    let num = range.start_num.saturating_add(delta);
    let suffix = match range.style {
        PageLabelStyle::Decimal => num.to_string(),
        PageLabelStyle::UpperRoman => to_roman(num, true),
        PageLabelStyle::LowerRoman => to_roman(num, false),
        PageLabelStyle::UpperAlpha => to_pdf_alpha(num, true),
        PageLabelStyle::LowerAlpha => to_pdf_alpha(num, false),
        PageLabelStyle::ArabicIndic => to_arabic_indic(num),
        PageLabelStyle::None => String::new(),
    };
    range
        .prefix
        .chars()
        .chain(suffix.chars())
        .take(MAX_PAGE_LABEL_LEN)
        .collect()
}

/// Read `/PageLabels` from `doc`'s catalog number tree (if present), with cycle detection and
/// strict node/entry/string budgets independent of successfully parsed labels.
pub fn read_page_labels(doc: &Document) -> Vec<PageLabelRange> {
    let pdf = doc.raw_pdf();
    let xref = pdf.xref();
    let Some(catalog) = xref.get::<HDict<'_>>(xref.root_id()) else {
        return Vec::new();
    };
    let Some(labels_tree) = catalog.get::<HDict<'_>>(b"PageLabels") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    if let Some(id) = labels_tree.obj_id() {
        visited.insert(id);
    }
    let mut nodes_visited = 0usize;
    let mut entries_scanned = 0usize;
    collect_page_label_tree(
        xref,
        &labels_tree,
        0,
        doc.limits(),
        &mut visited,
        &mut nodes_visited,
        &mut entries_scanned,
        &mut out,
    );
    out.sort_by_key(|r| r.start_page);
    out.dedup_by_key(|r| r.start_page);
    out
}

#[allow(clippy::too_many_arguments)]
fn collect_page_label_tree(
    xref: &XRef,
    node: &HDict<'_>,
    depth: usize,
    limits: Limits,
    visited: &mut HashSet<ObjectIdentifier>,
    nodes_visited: &mut usize,
    entries_scanned: &mut usize,
    out: &mut Vec<PageLabelRange>,
) {
    if depth >= limits.max_depth
        || *nodes_visited >= limits.max_objects
        || *entries_scanned >= limits.max_objects
        || out.len() >= limits.max_pages
    {
        return;
    }
    *nodes_visited = nodes_visited.saturating_add(1);

    let max_prefix_bytes = limits.max_string_bytes.min(MAX_PAGE_LABEL_LEN * 4);
    if let Some(nums) = node.get::<HArray<'_>>(b"Nums") {
        let mut iter = nums.iter::<HObject<'_>>();
        while let (Some(k_obj), Some(v_obj)) = (iter.next(), iter.next()) {
            if *entries_scanned >= limits.max_objects || out.len() >= limits.max_pages {
                break;
            }
            *entries_scanned = entries_scanned.saturating_add(1);
            let Some(page_num) = k_obj.into_i32().filter(|&n| n >= 0) else {
                continue;
            };
            let Some(dict) = v_obj.into_dict() else {
                continue;
            };
            let style = match dict.get::<HName<'_>>(b"S").as_deref() {
                Some(b"D") => PageLabelStyle::Decimal,
                Some(b"R") => PageLabelStyle::UpperRoman,
                Some(b"r") => PageLabelStyle::LowerRoman,
                Some(b"A") => PageLabelStyle::UpperAlpha,
                Some(b"a") => PageLabelStyle::LowerAlpha,
                _ => PageLabelStyle::None,
            };
            let prefix = dict
                .get::<hayro_syntax::object::String<'_>>(b"P")
                .map(|s| decode_pdf_string_bounded(s.as_bytes(), max_prefix_bytes))
                .unwrap_or_default();
            let start_num = dict
                .get::<i32>(b"St")
                .filter(|&n| n >= 1)
                .map(|n| n as u32)
                .unwrap_or(1);
            out.push(PageLabelRange {
                start_page: page_num as usize,
                style,
                prefix,
                start_num,
            });
        }
    }
    if let Some(kids) = node.get::<HArray<'_>>(b"Kids") {
        for item in kids.raw_iter() {
            if *nodes_visited >= limits.max_objects
                || *entries_scanned >= limits.max_objects
                || out.len() >= limits.max_pages
            {
                break;
            }
            // Charge EVERY raw child entry before duplicate detection or xref resolution
            // so repeated/unresolved/invalid `/Kids` entries cannot bypass traversal budgets.
            *entries_scanned += 1;
            let kid = match item {
                MaybeRef::Ref(r) => {
                    let id: ObjectIdentifier = r.into();
                    if !visited.insert(id) {
                        continue;
                    }
                    let Some(d) = xref.get::<HDict<'_>>(id) else {
                        continue;
                    };
                    d
                }
                MaybeRef::NotRef(HObject::Dict(d)) => d,
                _ => continue,
            };
            collect_page_label_tree(
                xref,
                &kid,
                depth + 1,
                limits,
                visited,
                nodes_visited,
                entries_scanned,
                out,
            );
        }
    }
}

/// Build a PDF `/PageLabels` number-tree dictionary from `ranges` (for `page_count` pages).
/// ISO 32000-1 §12.4.2 requires any nonempty `/PageLabels` tree to include a key for page `0`;
/// if the first range starts after page `0`, a default decimal range starting at `0` is synthesized.
pub(crate) fn build_page_labels_dict(ranges: &[PageLabelRange], page_count: usize) -> PdfVal {
    let mut sorted: Vec<PageLabelRange> = ranges
        .iter()
        .filter(|r| r.start_page < page_count)
        .cloned()
        .collect();
    sorted.sort_by_key(|r| r.start_page);
    sorted.dedup_by_key(|r| r.start_page);
    if !sorted.is_empty() && sorted[0].start_page > 0 {
        sorted.insert(0, PageLabelRange::new(0, PageLabelStyle::Decimal, "", 1));
    }

    let mut nums = Vec::new();
    for (idx, r) in sorted.iter().enumerate() {
        let next_start = sorted
            .get(idx + 1)
            .map(|n| n.start_page)
            .unwrap_or(page_count);
        if r.style == PageLabelStyle::ArabicIndic {
            // PDF 1.7 Table 159 has no native Arabic-Indic `/S` style, so emit explicit
            // per-page UTF-16BE `/P` entries with no `/S` so every PDF viewer displays `١، ٢، ٣`!
            for p in r.start_page..next_start {
                let num = r.start_num.saturating_add((p - r.start_page) as u32);
                let label = format!("{}{}", r.prefix, to_arabic_indic(num));
                nums.push(PdfVal::Int(p as i64));
                nums.push(PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"PageLabel")),
                    (b"P".to_vec(), PdfVal::text_str(&label)),
                ]));
            }
        } else {
            let mut d = vec![(b"Type".to_vec(), PdfVal::name(b"PageLabel"))];
            let s_name: Option<&[u8]> = match r.style {
                PageLabelStyle::Decimal => Some(b"D"),
                PageLabelStyle::UpperRoman => Some(b"R"),
                PageLabelStyle::LowerRoman => Some(b"r"),
                PageLabelStyle::UpperAlpha => Some(b"A"),
                PageLabelStyle::LowerAlpha => Some(b"a"),
                PageLabelStyle::None | PageLabelStyle::ArabicIndic => None,
            };
            if let Some(s) = s_name {
                d.push((b"S".to_vec(), PdfVal::name(s)));
            }
            if !r.prefix.is_empty() {
                d.push((b"P".to_vec(), PdfVal::text_str(&r.prefix)));
            }
            if r.start_num != 1 {
                d.push((b"St".to_vec(), PdfVal::Int(i64::from(r.start_num))));
            }
            nums.push(PdfVal::Int(r.start_page as i64));
            nums.push(PdfVal::Dict(d));
        }
    }
    PdfVal::Dict(vec![(b"Nums".to_vec(), PdfVal::Array(nums))])
}

// ============================================================================
// Outline / Bookmark Tree Builder (preserves hierarchy, prunes dangling dests)
// ============================================================================

/// A structured bookmark entry for constructing `/Outlines` trees in output PDFs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookmarkSpec {
    /// Bookmark title.
    pub title: String,
    /// Target 0-based page index in the output PDF.
    pub page: usize,
    /// Nesting depth (`0` = top-level).
    pub depth: usize,
}

/// Build an `/Outlines` object graph inside `builder` from flattened `bookmarks` pointing to
/// `page_ids`, returning the root `/Outlines` object ID if at least one bookmark is valid.
#[allow(dead_code)]
pub(crate) fn build_outlines(
    builder: &mut PdfBuilder,
    bookmarks: &[BookmarkSpec],
    page_ids: &[u32],
) -> Option<u32> {
    let valid: Vec<&BookmarkSpec> = bookmarks
        .iter()
        .filter(|b| b.page < page_ids.len())
        .collect();
    if valid.is_empty() {
        return None;
    }

    // Build tree nodes using a parent stack by depth.
    struct Node {
        title: String,
        page_id: u32,
        children: Vec<usize>,
        obj_id: u32,
    }

    let mut nodes: Vec<Node> = Vec::with_capacity(valid.len());
    let mut roots: Vec<usize> = Vec::new();
    let mut stack: Vec<(usize, usize)> = Vec::new(); // (depth, node_idx)

    for b in valid {
        let idx = nodes.len();
        nodes.push(Node {
            title: b.title.clone(),
            page_id: page_ids[b.page],
            children: Vec::new(),
            obj_id: builder.alloc_id(),
        });
        while let Some(&(d, _)) = stack.last() {
            if d >= b.depth {
                stack.pop();
            } else {
                break;
            }
        }
        if let Some(&(_, parent_idx)) = stack.last() {
            nodes[parent_idx].children.push(idx);
        } else {
            roots.push(idx);
        }
        stack.push((b.depth, idx));
    }

    let root_id = builder.alloc_id();

    fn write_siblings(
        builder: &mut PdfBuilder,
        nodes: &[Node],
        siblings: &[usize],
        parent_obj_id: u32,
    ) -> i64 {
        let mut total_visible = 0i64;
        for (pos, &node_idx) in siblings.iter().enumerate() {
            let node = &nodes[node_idx];
            let child_count = if node.children.is_empty() {
                0
            } else {
                write_siblings(builder, nodes, &node.children, node.obj_id)
            };
            total_visible += 1 + child_count;

            let mut dict = vec![
                (b"Title".to_vec(), PdfVal::text_str(&node.title)),
                (b"Parent".to_vec(), PdfVal::obj_ref(parent_obj_id)),
                (
                    b"Dest".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(node.page_id), PdfVal::name(b"Fit")]),
                ),
            ];
            if pos > 0 {
                dict.push((b"Prev".to_vec(), PdfVal::obj_ref(nodes[siblings[pos - 1]].obj_id)));
            }
            if pos + 1 < siblings.len() {
                dict.push((b"Next".to_vec(), PdfVal::obj_ref(nodes[siblings[pos + 1]].obj_id)));
            }
            if !node.children.is_empty() {
                dict.push((
                    b"First".to_vec(),
                    PdfVal::obj_ref(nodes[*node.children.first().unwrap()].obj_id),
                ));
                dict.push((
                    b"Last".to_vec(),
                    PdfVal::obj_ref(nodes[*node.children.last().unwrap()].obj_id),
                ));
                dict.push((b"Count".to_vec(), PdfVal::Int(child_count)));
            }
            builder.set_object(node.obj_id, PdfVal::Dict(dict));
        }
        total_visible
    }

    let total = write_siblings(builder, &nodes, &roots, root_id);
    let root_dict = vec![
        (b"Type".to_vec(), PdfVal::name(b"Outlines")),
        (
            b"First".to_vec(),
            PdfVal::obj_ref(nodes[*roots.first().unwrap()].obj_id),
        ),
        (
            b"Last".to_vec(),
            PdfVal::obj_ref(nodes[*roots.last().unwrap()].obj_id),
        ),
        (b"Count".to_vec(), PdfVal::Int(total)),
    ];
    builder.set_object(root_id, PdfVal::Dict(root_dict));
    Some(root_id)
}

/// Hierarchical outline node preserving destination details (`/XYZ`, `/FitH`, `/FitV`, `/FitR`,
/// etc.), external `/A` actions, destinationless containers, colors (`/C`), style flags (`/F`),
/// and collapsed state (`/Count < 0`).
pub(crate) struct OutlineTreeNode {
    /// The title in the file that it comes from.
    pub(crate) id: Option<ObjectIdentifier>,
    pub(crate) title: PdfVal,
    dest: Option<PdfVal>,
    action: Option<PdfVal>,
    color: Option<PdfVal>,
    flags: Option<PdfVal>,
    closed: bool,
    pub(crate) children: Vec<OutlineTreeNode>,
}

impl OutlineTreeNode {
    pub(crate) fn to_place(title: PdfVal, dest: PdfVal) -> Self {
        Self {
            id: None,
            title,
            dest: Some(dest),
            action: None,
            color: None,
            flags: None,
            closed: false,
            children: Vec::new(),
        }
    }
}

/// Write a forest of `OutlineTreeNode`s as a valid PDF `/Outlines` tree inside `builder`.
fn write_outline_forest(
    builder: &mut PdfBuilder,
    roots: &[OutlineTreeNode],
) -> Result<Option<u32>> {
    if roots.is_empty() {
        return Ok(None);
    }

    fn alloc_ids(
        builder: &mut PdfBuilder,
        nodes: &[OutlineTreeNode],
        ids: &mut Vec<u32>,
    ) -> Result<()> {
        for node in nodes {
            ids.push(builder.try_alloc_id()?);
            alloc_ids(builder, &node.children, ids)?;
        }
        Ok(())
    }

    let mut all_ids = Vec::new();
    alloc_ids(builder, roots, &mut all_ids)?;
    let root_id = builder.try_alloc_id()?;

    fn write_level(
        builder: &mut PdfBuilder,
        nodes: &[OutlineTreeNode],
        parent_obj_id: u32,
        all_ids: &[u32],
        cursor: &mut usize,
    ) -> (Vec<u32>, i64) {
        // Reserve this level's object IDs in pre-order first.
        let mut level_ids = Vec::with_capacity(nodes.len());
        let mut child_spans = Vec::with_capacity(nodes.len());
        for node in nodes {
            let my_id = all_ids[*cursor];
            *cursor += 1;
            let child_start = *cursor;
            let (child_ids, visible_children) =
                write_level(builder, &node.children, my_id, all_ids, cursor);
            let _ = child_start;
            level_ids.push(my_id);
            child_spans.push((child_ids, visible_children));
        }

        let mut total_visible = 0i64;
        for (pos, node) in nodes.iter().enumerate() {
            let my_id = level_ids[pos];
            let (child_ids, visible_children) = &child_spans[pos];
            let mut dict = vec![
                (b"Title".to_vec(), node.title.clone()),
                (b"Parent".to_vec(), PdfVal::obj_ref(parent_obj_id)),
            ];
            if let Some(dest) = &node.dest {
                dict.push((b"Dest".to_vec(), dest.clone()));
            }
            if let Some(action) = &node.action {
                dict.push((b"A".to_vec(), action.clone()));
            }
            if let Some(color) = &node.color {
                dict.push((b"C".to_vec(), color.clone()));
            }
            if let Some(flags) = &node.flags {
                dict.push((b"F".to_vec(), flags.clone()));
            }
            if pos > 0 {
                dict.push((b"Prev".to_vec(), PdfVal::obj_ref(level_ids[pos - 1])));
            }
            if pos + 1 < level_ids.len() {
                dict.push((b"Next".to_vec(), PdfVal::obj_ref(level_ids[pos + 1])));
            }
            if !child_ids.is_empty() {
                dict.push((b"First".to_vec(), PdfVal::obj_ref(*child_ids.first().unwrap())));
                dict.push((b"Last".to_vec(), PdfVal::obj_ref(*child_ids.last().unwrap())));
                let signed_count = if node.closed {
                    -*visible_children
                } else {
                    *visible_children
                };
                dict.push((b"Count".to_vec(), PdfVal::Int(signed_count)));
                if !node.closed {
                    total_visible += *visible_children;
                }
            }
            total_visible += 1;
            builder.set_object(my_id, PdfVal::Dict(dict));
        }
        (level_ids, total_visible)
    }

    let mut cursor = 0usize;
    let (top_ids, total_visible) = write_level(builder, roots, root_id, &all_ids, &mut cursor);
    let root_dict = vec![
        (b"Type".to_vec(), PdfVal::name(b"Outlines")),
        (b"First".to_vec(), PdfVal::obj_ref(*top_ids.first().unwrap())),
        (b"Last".to_vec(), PdfVal::obj_ref(*top_ids.last().unwrap())),
        (b"Count".to_vec(), PdfVal::Int(total_visible)),
    ];
    builder.set_object(root_id, PdfVal::Dict(root_dict));
    Ok(Some(root_id))
}

/// Remap a single PDF explicit destination array `[page_ref /XYZ ...]` against `src_page_to_dst`.
/// Returns `Some(remapped_array)` if the target page survived, or `None` if it was deleted.
fn convert_outline_maybe_ref(
    val: MaybeRef<HObject<'_>>,
    copier_builder: &mut Option<(&mut PdfCopier<'_>, &mut PdfBuilder)>,
    max_depth: usize,
) -> Result<PdfVal> {
    if let Some((copier, builder)) = copier_builder.as_mut() {
        copier.convert_maybe_ref(val, builder, 1)
    } else {
        convert_maybe_ref_preserving(val, 1, max_depth)
    }
}

fn convert_outline_dict(
    dict: &HDict<'_>,
    copier_builder: &mut Option<(&mut PdfCopier<'_>, &mut PdfBuilder)>,
    max_depth: usize,
    skip_keys: &[&[u8]],
) -> Result<PdfVal> {
    if let Some((copier, builder)) = copier_builder.as_mut() {
        copier.convert_dict(dict, builder, 1, skip_keys)
    } else {
        convert_dict_preserving_refs(dict, max_depth, skip_keys)
    }
}

fn remap_explicit_dest_array(
    arr: &HArray<'_>,
    src_page_to_dst: &HashMap<ObjectIdentifier, (u32, u16)>,
    old_idx_to_dst: &HashMap<usize, (u32, u16)>,
    copier_builder: &mut Option<(&mut PdfCopier<'_>, &mut PdfBuilder)>,
    max_depth: usize,
) -> Result<Option<PdfVal>> {
    let mut raw = arr.raw_iter();
    let Some(first) = raw.next() else {
        return Ok(None);
    };
    let target_ref = match first {
        MaybeRef::Ref(r) => {
            let id: ObjectIdentifier = r.into();
            match src_page_to_dst.get(&id) {
                Some(&(num, gen)) => PdfVal::Ref(num, gen),
                None => return Ok(None),
            }
        }
        MaybeRef::NotRef(HObject::Number(n)) => {
            let idx = n.as_i64();
            if idx < 0 {
                return Ok(None);
            }
            match old_idx_to_dst.get(&(idx as usize)) {
                Some(&(num, gen)) => PdfVal::Ref(num, gen),
                None => return Ok(None),
            }
        }
        _ => return Ok(None),
    };
    let mut out = vec![target_ref];
    for elem in raw {
        out.push(convert_outline_maybe_ref(elem, copier_builder, max_depth)?);
    }
    Ok(Some(PdfVal::Array(out)))
}

/// Extract and remap the actual `/Outlines` object tree from `src_pdf`, preserving hierarchy,
/// destinationless container headers, external/URI actions, and exact destination view parameters
/// (`/XYZ`, `/FitH`, `/FitV`, `/FitR`, etc.) while pruning bookmarks pointing to deleted pages
/// without ever re-parenting surviving children under unrelated siblings.
///
/// When `copier_builder` is `Some`, indirect references inside `/A` (e.g., `/GoToR` `/F`), `/C`,
/// and destination parameters are copied into the destination PDF via `PdfCopier` instead of
/// keeping raw source object numbers.
fn extract_remapped_outline_forest(
    src_doc: &Document,
    src_page_to_dst: &HashMap<ObjectIdentifier, (u32, u16)>,
    old_idx_to_dst: &HashMap<usize, (u32, u16)>,
    keep_named_dests: bool,
    copier_builder: Option<(&mut PdfCopier<'_>, &mut PdfBuilder)>,
    limits: Limits,
) -> Result<Vec<OutlineTreeNode>> {
    remapped_outline_forest(
        src_doc,
        src_page_to_dst,
        old_idx_to_dst,
        keep_named_dests,
        false,
        copier_builder,
        limits,
    )
}

/// [`extract_remapped_outline_forest`]. With `keep_lost`, a title whose page was never in the file
/// stays, as a title that leads nowhere.
fn remapped_outline_forest(
    src_doc: &Document,
    src_page_to_dst: &HashMap<ObjectIdentifier, (u32, u16)>,
    old_idx_to_dst: &HashMap<usize, (u32, u16)>,
    keep_named_dests: bool,
    keep_lost: bool,
    mut copier_builder: Option<(&mut PdfCopier<'_>, &mut PdfBuilder)>,
    limits: Limits,
) -> Result<Vec<OutlineTreeNode>> {
    let pdf = src_doc.raw_pdf();
    let xref = pdf.xref();
    let Some(catalog) = xref.get::<HDict<'_>>(xref.root_id()) else {
        return Ok(Vec::new());
    };
    let Some(outlines) = catalog.get::<HDict<'_>>(b"Outlines") else {
        return Ok(Vec::new());
    };
    let Some(first_ref) = outlines.get_ref(b"First") else {
        return Ok(Vec::new());
    };

    // Build source named-dest -> source page index lookup so named destinations pointing to
    // deleted pages are pruned cleanly (and rewritten cleanly in cross-document merges).
    let src_page_ids = crate::outline::page_id_map(pdf, src_doc.page_count());
    let (named_dests, dests_truncated) =
        crate::outline::extract_named_dests(pdf, &src_page_ids, src_doc.page_count(), limits);

    let mut visited = HashSet::new();
    let mut total_seen = 0usize;

    #[allow(clippy::too_many_arguments)]
    fn walk_siblings(
        xref: &XRef,
        mut cur: ObjectIdentifier,
        depth: usize,
        src_page_to_dst: &HashMap<ObjectIdentifier, (u32, u16)>,
        old_idx_to_dst: &HashMap<usize, (u32, u16)>,
        src_page_ids: &HashMap<ObjectIdentifier, usize>,
        named_dests: &HashMap<(bool, Vec<u8>), usize>,
        dests_truncated: bool,
        keep_named_dests: bool,
        keep_lost: bool,
        copier_builder: &mut Option<(&mut PdfCopier<'_>, &mut PdfBuilder)>,
        limits: Limits,
        visited: &mut HashSet<ObjectIdentifier>,
        total_seen: &mut usize,
    ) -> Result<Vec<OutlineTreeNode>> {
        if depth >= limits.max_depth {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        loop {
            if *total_seen >= limits.max_outline_items {
                break;
            }
            if !visited.insert(cur) {
                break;
            }
            *total_seen += 1;
            let Some(dict) = xref.get::<HDict<'_>>(cur) else {
                break;
            };

            let children = if let Some(child_ref) = dict.get_ref(b"First") {
                walk_siblings(
                    xref,
                    child_ref.into(),
                    depth + 1,
                    src_page_to_dst,
                    old_idx_to_dst,
                    src_page_ids,
                    named_dests,
                    dests_truncated,
                    keep_named_dests,
                    keep_lost,
                    copier_builder,
                    limits,
                    visited,
                    total_seen,
                )?
            } else {
                Vec::new()
            };

            // Determine destination / action validity.
            enum LinkOutcome {
                /// No `/Dest` and no `/A` (destinationless section header).
                Container,
                /// Valid remapped `/Dest`.
                Dest(PdfVal),
                /// Valid remapped or external `/A`.
                Action(PdfVal),
                /// Dangling internal target whose page was deleted.
                Dangling,
            }

            // Whether the file itself has the page that this one names.
            let was_lost = |dest: Option<HObject<'_>>| match dest {
                Some(HObject::Array(arr)) => match arr.raw_iter().next() {
                    Some(MaybeRef::Ref(r)) => !src_page_ids.contains_key(&r.into()),
                    Some(MaybeRef::NotRef(HObject::Number(n))) => usize::try_from(n.as_i64())
                        .map_or(true, |i| i >= src_page_ids.len()),
                    _ => true,
                },
                Some(HObject::String(s)) => {
                    !named_dests.contains_key(&(false, s.as_bytes().to_vec()))
                }
                Some(HObject::Name(n)) => !named_dests.contains_key(&(true, n.as_ref().to_vec())),
                _ => true,
            };
            let resolve_named = |is_name: bool, name_bytes: &[u8]| -> Result<LinkOutcome> {
                if name_bytes.len() > limits.max_string_bytes {
                    return Err(Error::BudgetExceeded(
                        "outline destination name exceeds max_string_bytes".to_string(),
                    ));
                }
                let key = (is_name, name_bytes.to_vec());
                let Some(&old_p) = named_dests.get(&key) else {
                    if dests_truncated {
                        return Err(Error::BudgetExceeded(
                            "named destination table truncated while remapping outline".to_string(),
                        ));
                    }
                    return Ok(LinkOutcome::Dangling);
                };
                let Some(&(dst_num, dst_gen)) = old_idx_to_dst.get(&old_p) else {
                    return Ok(LinkOutcome::Dangling);
                };
                if keep_named_dests {
                    let raw_val = if is_name {
                        PdfVal::Name(key.1)
                    } else {
                        PdfVal::Str(key.1)
                    };
                    Ok(LinkOutcome::Dest(raw_val))
                } else {
                    Ok(LinkOutcome::Dest(PdfVal::Array(vec![
                        PdfVal::Ref(dst_num, dst_gen),
                        PdfVal::name(b"Fit"),
                    ])))
                }
            };

            let outcome = if let Some(dest_obj) = dict.get::<HObject<'_>>(b"Dest") {
                match dest_obj {
                    HObject::Array(arr) => {
                        match remap_explicit_dest_array(
                            &arr,
                            src_page_to_dst,
                            old_idx_to_dst,
                            copier_builder,
                            limits.max_depth,
                        )? {
                            Some(v) => LinkOutcome::Dest(v),
                            None => LinkOutcome::Dangling,
                        }
                    }
                    HObject::String(s) => resolve_named(false, s.as_bytes())?,
                    HObject::Name(n) => resolve_named(true, n.as_ref())?,
                    _ => LinkOutcome::Dangling,
                }
            } else if let Some(action_dict) = dict.get::<HDict<'_>>(b"A") {
                let is_goto = action_dict
                    .get::<HName<'_>>(b"S")
                    .as_deref()
                    == Some(b"GoTo");
                if is_goto {
                    match action_dict.get::<HObject<'_>>(b"D") {
                        Some(HObject::Array(arr)) => {
                            match remap_explicit_dest_array(
                                &arr,
                                src_page_to_dst,
                                old_idx_to_dst,
                                copier_builder,
                                limits.max_depth,
                            )? {
                                Some(new_d) => {
                                    let mut act = convert_outline_dict(
                                        &action_dict,
                                        copier_builder,
                                        limits.max_depth,
                                        &[b"D"],
                                    )?;
                                    act.dict_set(b"D", new_d);
                                    LinkOutcome::Action(act)
                                }
                                None => LinkOutcome::Dangling,
                            }
                        }
                        Some(HObject::String(s)) => match resolve_named(false, s.as_bytes())? {
                            LinkOutcome::Dest(new_d) => {
                                let mut act = convert_outline_dict(
                                    &action_dict,
                                    copier_builder,
                                    limits.max_depth,
                                    &[b"D"],
                                )?;
                                act.dict_set(b"D", new_d);
                                LinkOutcome::Action(act)
                            }
                            _ => LinkOutcome::Dangling,
                        },
                        Some(HObject::Name(n)) => match resolve_named(true, n.as_ref())? {
                            LinkOutcome::Dest(new_d) => {
                                let mut act = convert_outline_dict(
                                    &action_dict,
                                    copier_builder,
                                    limits.max_depth,
                                    &[b"D"],
                                )?;
                                act.dict_set(b"D", new_d);
                                LinkOutcome::Action(act)
                            }
                            _ => LinkOutcome::Dangling,
                        },
                        _ => LinkOutcome::Dangling,
                    }
                } else {
                    // External action (e.g., `/URI`, `/GoToR`): copy/preserve intact!
                    let act = convert_outline_dict(
                        &action_dict,
                        copier_builder,
                        limits.max_depth,
                        &[],
                    )?;
                    LinkOutcome::Action(act)
                }
            } else {
                LinkOutcome::Container
            };

            let outcome = match outcome {
                LinkOutcome::Dangling
                    if keep_lost
                        && was_lost(dict.get::<HObject<'_>>(b"Dest").or_else(|| {
                            dict.get::<HDict<'_>>(b"A")?.get::<HObject<'_>>(b"D")
                        })) =>
                {
                    LinkOutcome::Container
                }
                other => other,
            };

            let title = dict
                .get::<hayro_syntax::object::String<'_>>(b"Title")
                .map(|s| PdfVal::Str(s.as_bytes().to_vec()))
                .unwrap_or_else(|| PdfVal::text_str("Untitled"));
            let color = dict
                .get_raw::<HObject<'_>>(b"C")
                .map(|v| convert_outline_maybe_ref(v, copier_builder, limits.max_depth))
                .transpose()?;
            let flags = dict.get::<i64>(b"F").map(PdfVal::Int);
            let closed = dict.get::<i64>(b"Count").is_some_and(|c| c < 0);

            // A title over nothing but titles of pages that are gone.
            let had_some = dict
                .get_ref(b"First")
                .is_some_and(|r| xref.get::<HDict<'_>>(r.into()).is_some());
            let all_gone = had_some
                && children.is_empty()
                && depth + 1 < limits.max_depth
                && *total_seen < limits.max_outline_items;

            match outcome {
                LinkOutcome::Container if all_gone => {}
                LinkOutcome::Container => {
                    out.push(OutlineTreeNode {
                        id: Some(cur),
                        title,
                        dest: None,
                        action: None,
                        color,
                        flags,
                        closed,
                        children,
                    });
                }
                LinkOutcome::Dest(dest) => {
                    out.push(OutlineTreeNode {
                        id: Some(cur),
                        title,
                        dest: Some(dest),
                        action: None,
                        color,
                        flags,
                        closed,
                        children,
                    });
                }
                LinkOutcome::Action(action) => {
                    out.push(OutlineTreeNode {
                        id: Some(cur),
                        title,
                        dest: None,
                        action: Some(action),
                        color,
                        flags,
                        closed,
                        children,
                    });
                }
                LinkOutcome::Dangling => {
                    out.extend(children);
                }
            }

            let Some(next_ref) = dict.get_ref(b"Next") else {
                break;
            };
            cur = next_ref.into();
        }
        Ok(out)
    }

    walk_siblings(
        xref,
        first_ref.into(),
        0,
        src_page_to_dst,
        old_idx_to_dst,
        &src_page_ids,
        &named_dests,
        dests_truncated,
        keep_named_dests,
        keep_lost,
        &mut copier_builder,
        limits,
        &mut visited,
        &mut total_seen,
    )
}

/// The titles of the file that the edited document still has, in reading order with their depth.
pub(crate) fn forest_ids(session: &EditSession) -> Result<Vec<(ObjectIdentifier, usize)>> {
    fn walk(nodes: &[OutlineTreeNode], depth: usize, out: &mut Vec<(ObjectIdentifier, usize)>) {
        for node in nodes {
            out.extend(node.id.map(|id| (id, depth)));
            walk(&node.children, depth + 1, out);
        }
    }
    let base = &session.sources[0];
    let pages = base.raw_pdf().pages();
    let (mut by_id, mut by_index) = (HashMap::new(), HashMap::new());
    for index in session.current.pages.iter().filter_map(|s| s.base_page_index) {
        by_index.insert(index, (0, 0));
        if let Some(id) = pages.get(index).and_then(|p| p.raw().obj_id()) {
            by_id.insert(id, (0, 0));
        }
    }
    // A document written again has already lost the titles that led nowhere.
    let keep_lost = session.current.bookmarks.is_some() || session.pages_untouched();
    let forest = remapped_outline_forest(
        base,
        &by_id,
        &by_index,
        true,
        keep_lost,
        None,
        session.limits,
    )?;
    let mut out = Vec::new();
    walk(&forest, 0, &mut out);
    Ok(out)
}

/// Filter and remap `outline` items through `old_to_new_page` (legacy helper kept for compatibility).
#[allow(dead_code)]
pub(crate) fn remap_outline(
    outline: &[OutlineItem],
    old_to_new: &HashMap<usize, usize>,
) -> Vec<BookmarkSpec> {
    let mut out = Vec::new();
    for item in outline {
        if let Some(old_p) = item.page {
            if let Some(&new_p) = old_to_new.get(&old_p) {
                out.push(BookmarkSpec {
                    title: item.title.clone(),
                    page: new_p,
                    depth: item.depth,
                });
            }
        }
    }
    out
}

// ============================================================================
// Page Content Sources & Non-Destructive In-Memory Patch Model + Undo/Redo
// ============================================================================

/// Source specification for a single page inside an `EditSession`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PageOrigin {
    /// Original page from an open `Document` in `EditSession::sources[source_idx]`.
    SourcePage {
        /// Index into `EditSession::sources` (`0` = base document).
        source_idx: usize,
        /// Zero-based page index in that source document.
        page_idx: usize,
    },
    /// Newly inserted blank page.
    Blank {
        /// Width in points.
        width: f32,
        /// Height in points.
        height: f32,
    },
    /// Newly inserted image page (index into `EditSession::images`).
    Image {
        /// Index into `EditSession::images`.
        image_idx: usize,
        /// Target page width in points.
        page_width: f32,
        /// Target page height in points.
        page_height: f32,
        /// Margin in points around the fitted image.
        margin: f32,
    },
    /// Replaced page: visuals from `visual_source` while preserving `/Annots` from `annot_source`
    /// (`None` when the original slot was a Blank or Image page that had no annotations).
    Replaced {
        /// Visual content/resources source.
        visual_source_idx: usize,
        visual_page_idx: usize,
        /// Original page `(source_idx, page_idx)` whose `/Annots` are preserved, if any.
        annot_source: Option<(usize, usize)>,
    },
}

/// Centralized fail-closed truncation guard for document-editing and document-output APIs.
/// Read-only viewing remains allowed on truncated documents, while editing/rewriting/whole-document
/// output refuses to silently drop unexposed pages.
pub(crate) fn ensure_not_truncated(doc: &Document, op: &str) -> Result<()> {
    if doc.has_unexposed_pages() {
        return Err(Error::BudgetExceeded(format!(
            "cannot {op} on a truncated PDF ({} of {} pages exposed); increase max_pages limit",
            doc.page_count(),
            doc.total_pages()
        )));
    }
    Ok(())
}

/// Logical state of one page in the editable document.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PageSlot {
    /// Stable monotonic slot identity preserved across reorder/insert/delete/replace/undo/redo
    /// so explicitly selected overlays stay bound to their intended pages.
    pub slot_id: u64,
    pub origin: PageOrigin,
    /// Additional permanent clockwise rotation delta applied on top of inherent `/Rotate` (`0, 90, 180, 270`).
    pub rotation_delta: u16,
    /// Optional explicit `/CropBox` override.
    pub crop_override: Option<PdfBox>,
    /// Stable origin index in the base document (if derived from base page `i`) for bookmark remapping.
    pub base_page_index: Option<usize>,
}

/// Which page this is and how it lies. Equal places have the same content in the same spots, the
/// same edges and the same rotation, whatever was printed over the page or added to it as comments.
#[derive(Debug, Clone, PartialEq)]
pub struct PagePlace {
    slot: PageSlot,
    geometry_revision: u64,
    /// What makes the content smaller, to leave room for a header, a footer or both.
    shrunk: Vec<Shrunk>,
}

/// Header, footer, margin and font size.
type Shrunk = (bool, bool, f32, f32);

impl PagePlace {
    /// The number of [`EditSession::page_id`].
    pub fn id(&self) -> u64 {
        self.slot.slot_id
    }
}

/// Overlay layer descriptor attached to an `EditSession` (rendered as non-destructive Form XObjects).
#[derive(Debug, Clone, PartialEq)]
pub enum OverlayLayer {
    /// Header and/or footer overlay (see `crate::overlay::HeaderFooterConfig`).
    HeaderFooter(crate::overlay::HeaderFooterConfig),
    /// Watermark or background overlay (see `crate::overlay::WatermarkConfig`).
    Watermark(crate::overlay::WatermarkConfig),
    /// Bates numbering stamp (see `crate::overlay::BatesConfig`).
    Bates(crate::overlay::BatesConfig),
}

/// Tri-state `/PageLabels` patch distinguishing untouched labels from explicit replacement or removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PageLabelsPatch {
    /// Leave `/PageLabels` untouched in incremental saves (retains parsed ranges for UI display).
    Unchanged(Vec<PageLabelRange>),
    /// Explicitly replace `/PageLabels` with these ranges.
    Replace(Vec<PageLabelRange>),
    /// Explicitly remove `/PageLabels` from `/Catalog`.
    Remove,
}

impl PageLabelsPatch {
    fn as_slice(&self) -> &[PageLabelRange] {
        match self {
            Self::Unchanged(v) | Self::Replace(v) => v,
            Self::Remove => &[],
        }
    }
}

/// An input item staged for [`EditSession::insert_sources_atomic`], validated upfront before
/// committing a single undoable edit with automatic top-level bookmarks.
#[derive(Clone)]
pub enum AtomicInsertSource {
    /// Already-open PDF document with optional explicit 0-based page list (`None` = all pages).
    Pdf {
        /// Top-level bookmark title for this inserted document.
        label: String,
        /// Open PDF document.
        doc: Arc<Document>,
        /// Optional ordered page indices.
        pages: Option<Vec<usize>>,
    },
    /// Encoded PNG/JPEG/WebP/TIFF image bytes inserted as a single page.
    Image {
        /// Top-level bookmark title for this inserted image page.
        label: String,
        /// Shared immutable encoded image bytes.
        bytes: Arc<[u8]>,
        /// Target paper size.
        page_size: PageSize,
        /// Page margin in points.
        margin_pt: f32,
    },
}

/// Complete undoable snapshot of document mutations (cheap to clone: only page slots & metadata).
#[derive(Debug, Clone)]
pub(crate) struct DocumentPatch {
    pub(crate) properties: Option<Arc<crate::properties::Fields>>,
    pub(crate) pages: Vec<PageSlot>,
    pub(crate) page_labels: PageLabelsPatch,
    pub(crate) overlays: Vec<OverlayLayer>,
    /// Parallel 1-to-1 with `overlays`: stable `slot_id` targets for overlays that specified
    /// explicit `pages: Some(...)`, or `None` for all-pages overlays.
    pub(crate) overlay_slot_targets: Vec<Option<Vec<u64>>>,
    /// Top-level bookmarks automatically added by ordered merges: `(title, target_slot_id)`.
    pub(crate) added_bookmarks: Vec<(String, u64)>,
    /// The outline when it was changed by hand. Later merges still go to `added_bookmarks`.
    pub(crate) bookmarks: Option<Arc<Vec<crate::bookmarks::Entry>>>,
    /// True if any structural change occurred beyond in-place base-page rotation/crop/labels/overlays.
    pub(crate) structural_edit: bool,
    /// Highlights, notes and other comments added, changed or deleted.
    pub(crate) marks: Arc<crate::marks::Marks>,
    pub(crate) links: Arc<std::collections::BTreeMap<u64, crate::links::PageLinks>>,
}

impl DocumentPatch {
    /// Re-synchronize positional `pages` indices inside `self.overlays` from `overlay_slot_targets`
    /// whenever `self.pages` changes due to reorder, insertion, or deletion.
    fn sync_overlay_positions(&mut self) {
        let pos_by_slot: HashMap<u64, usize> = self
            .pages
            .iter()
            .enumerate()
            .map(|(idx, slot)| (slot.slot_id, idx))
            .collect();
        for (layer, targets) in self.overlays.iter_mut().zip(self.overlay_slot_targets.iter()) {
            let Some(slot_ids) = targets else {
                continue;
            };
            let resolved: Vec<usize> = slot_ids
                .iter()
                .filter_map(|sid| pos_by_slot.get(sid).copied())
                .collect();
            match layer {
                OverlayLayer::HeaderFooter(cfg) => {
                    // The first number stays with the first page that has one, whatever comes or
                    // goes before it.
                    let before = cfg.pages.as_ref().and_then(|p| p.iter().min());
                    if let (Some(&before), Some(&now)) = (before, resolved.iter().min()) {
                        let first = cfg.start_page_num.wrapping_add(before);
                        cfg.start_page_num = first.wrapping_sub(now);
                    }
                    cfg.pages = Some(resolved);
                }
                OverlayLayer::Watermark(cfg) => cfg.pages = Some(resolved),
                OverlayLayer::Bates(cfg) => cfg.pages = Some(resolved),
            }
        }
    }
}

/// Summary of a single logical page inside an `EditSession` (for UI grid cards & CLI inspection).
#[derive(Debug, Clone, PartialEq)]
pub struct EditablePageSummary {
    /// Current 0-based position in the edited document.
    pub index: usize,
    /// Display page label (from `/PageLabels` or 1-based physical number).
    pub label: String,
    /// Effective width in points (after crop and rotation).
    pub width: f32,
    /// Effective height in points (after crop and rotation).
    pub height: f32,
    /// Effective permanent rotation (`0`, `90`, `180`, `270`).
    pub rotation: u16,
    /// Original base page index if this page came unmodified from the base PDF.
    pub base_page: Option<usize>,
}

// Geometry edits establish a new coordinate system for subsequent drawing, comments
// and form edits. Only those steps have to retain the old base, shared by reference.
struct GeometryBase {
    document: Arc<Document>,
    bytes: Arc<Vec<u8>>,
    revisions: Arc<HashMap<u64, u64>>,
}

struct Checkpoint {
    patch: DocumentPatch,
    revision: u64,
    base: Option<GeometryBase>,
}

/// High-level editable session over an open PDF `Document`, providing Acrobat-parity page
/// organization, overlays, non-destructive Undo/Redo, and Incremental or Compact/GC saving.
pub struct EditSession {
    pub(crate) sources: Vec<Arc<Document>>,
    /// Shared, because it can be large and copies of a session are made while someone works.
    pub(crate) base_bytes: Arc<Vec<u8>>,
    pub(crate) images: Vec<Arc<crate::image_io::DecodedImage>>,
    pub(crate) limits: Limits,
    pub(crate) current: DocumentPatch,
    undo_stack: Vec<Checkpoint>,
    redo_stack: Vec<Checkpoint>,
    /// Next unique monotonic `PageSlot::slot_id`.
    pub(crate) next_slot_id: u64,
    /// Unique monotonic revision ID of the current state (never reused after undo + branch).
    pub(crate) revision: u64,
    /// Next unique revision ID to allocate on any new edit.
    pub(crate) next_revision: u64,
    /// Revision ID of the last persisted state (`is_dirty()` compares `revision != saved_revision`).
    pub(crate) saved_revision: u64,
    geometry_revisions: Arc<HashMap<u64, u64>>,
    pub(crate) next_mark_id: u64,
    /// A source had to be rebuilt before comments could be added.
    pub(crate) repaired: bool,
    /// Passwords for the files saved from here on, and those of the last one that was saved.
    pub(crate) protection: Option<Arc<Protection>>,
    saved_protection: Option<Arc<Protection>>,
    /// Marks of a window that nothing was done with yet. They change nothing in the document, and
    /// are here only on the way into a copy of unsaved changes and back.
    pub(crate) to_black_out: crate::redact::PendingMarks,
}

impl EditSession {
    /// Start a new non-destructive editing session from raw PDF bytes under `limits`.
    pub fn open(bytes: Vec<u8>, limits: Limits) -> Result<Self> {
        let doc = Arc::new(Document::open(bytes.clone(), limits)?);
        Self::try_from_document(doc, bytes)
    }

    /// Start a new non-destructive editing session from raw PDF bytes with `password`.
    /// Rejects documents truncated by `limits.max_pages` so pages can never be silently dropped.
    pub fn open_with_password(bytes: Vec<u8>, password: &str, limits: Limits) -> Result<Self> {
        let doc = Arc::new(Document::open_with_password(bytes.clone(), password, limits)?);
        Self::try_from_document(doc, bytes)
    }

    /// Fallible constructor starting an editing session from an already-open `Arc<Document>`,
    /// rejecting documents truncated by `limits.max_pages`.
    pub fn try_from_document(doc: Arc<Document>, base_bytes: Vec<u8>) -> Result<Self> {
        ensure_not_truncated(&doc, "open for editing")?;
        Ok(Self::from_document(doc, base_bytes))
    }

    /// Start an editing session from an already-open `Arc<Document>` and its raw bytes.
    /// (Read-only hosts such as `Session::open` use this to support viewing truncated documents;
    /// every mutating and save operation enforces `ensure_not_truncated` before modifying/saving.)
    pub fn from_document(doc: Arc<Document>, base_bytes: Vec<u8>) -> Self {
        let limits = doc.limits();
        let page_count = doc.page_count();
        let pages = (0..page_count)
            .map(|i| PageSlot {
                slot_id: (i as u64) + 1,
                origin: PageOrigin::SourcePage {
                    source_idx: 0,
                    page_idx: i,
                },
                rotation_delta: 0,
                crop_override: None,
                base_page_index: Some(i),
            })
            .collect();
        let existing_labels = read_page_labels(&doc);
        Self {
            sources: vec![doc],
            base_bytes: Arc::new(base_bytes),
            images: Vec::new(),
            limits,
            current: DocumentPatch {
                properties: None,
                pages,
                page_labels: PageLabelsPatch::Unchanged(existing_labels),
                overlays: Vec::new(),
                overlay_slot_targets: Vec::new(),
                added_bookmarks: Vec::new(),
                bookmarks: None,
                structural_edit: false,
                marks: Arc::default(),
                links: Arc::default(),
            },
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            next_slot_id: (page_count as u64) + 1,
            revision: 0,
            next_revision: 1,
            saved_revision: 0,
            geometry_revisions: Arc::default(),
            next_mark_id: 1,
            repaired: false,
            protection: None,
            saved_protection: None,
            to_black_out: Default::default(),
        }
    }

    /// The current state over the same sources with other marks and no history.
    pub(crate) fn with_marks(&self, marks: Arc<crate::marks::Marks>) -> Self {
        let mut current = self.current.clone();
        current.marks = marks;
        Self {
            sources: self.sources.clone(),
            base_bytes: Arc::clone(&self.base_bytes),
            images: self.images.clone(),
            limits: self.limits,
            current,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            next_slot_id: self.next_slot_id,
            revision: self.revision,
            next_revision: self.next_revision,
            saved_revision: self.saved_revision,
            geometry_revisions: self.geometry_revisions.clone(),
            next_mark_id: self.next_mark_id,
            repaired: self.repaired,
            protection: None,
            saved_protection: None,
            to_black_out: Default::default(),
        }
    }

    fn alloc_slot_id(&mut self) -> u64 {
        let id = self.next_slot_id;
        self.next_slot_id = self.next_slot_id.saturating_add(1);
        id
    }

    pub(crate) fn ensure_base_editable(&self, op: &str) -> Result<()> {
        ensure_not_truncated(&self.sources[0], op)
    }

    /// Indices into `self.sources` that are actively referenced by the current patch (always
    /// includes base index `0` plus any source referenced by current page origins or annotations).
    pub(crate) fn active_source_indices(&self) -> BTreeSet<usize> {
        let mut active = BTreeSet::new();
        active.insert(0usize);
        for slot in &self.current.pages {
            match slot.origin {
                PageOrigin::SourcePage { source_idx, .. } => {
                    active.insert(source_idx);
                }
                PageOrigin::Replaced {
                    visual_source_idx,
                    annot_source,
                    ..
                } => {
                    active.insert(visual_source_idx);
                    if let Some((asrc, _)) = annot_source {
                        active.insert(asrc);
                    }
                }
                PageOrigin::Blank { .. } | PageOrigin::Image { .. } => {}
            }
        }
        active
    }

    /// True if saving the current edited state requires explicit decryption consent (`allow_decrypt`),
    /// derived strictly from active edit sources and active PDF watermark sources (independent of
    /// any temporary unencrypted reader snapshot!).
    pub fn requires_decrypt_consent(&self) -> bool {
        if self
            .active_source_indices()
            .into_iter()
            .any(|idx| self.sources[idx].security_report().encryption.encrypted)
        {
            return true;
        }
        for layer in &self.current.overlays {
            if let OverlayLayer::Watermark(cfg) = layer {
                if let crate::overlay::WatermarkContent::PdfPage { bytes, .. } = &cfg.content {
                    if let Ok(wm_doc) = Document::open(bytes.clone(), self.limits) {
                        if wm_doc.security_report().encryption.encrypted {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// Base document (index 0).
    pub fn base_document(&self) -> &Arc<Document> {
        &self.sources[0]
    }

    /// Active resource limits.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Current logical page count.
    pub fn page_count(&self) -> usize {
        self.current.pages.len()
    }

    /// Monotonic edit revision ID (changes on every edit, undo, or redo).
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Treat the initial revision of a newly created document as unsaved, without adding an undo step.
    pub fn mark_new(&mut self) {
        self.saved_revision = self.next_revision;
        self.next_revision = self.next_revision.saturating_add(1);
    }

    /// True if there are unsaved changes relative to the last `mark_saved()` / initial open.
    pub fn is_dirty(&self) -> bool {
        self.revision != self.saved_revision || self.protection != self.saved_protection
    }

    /// Mark the current edit revision as saved to disk (call ONLY after persistence succeeds).
    pub fn mark_saved(&mut self) {
        self.saved_revision = self.revision;
        self.saved_protection.clone_from(&self.protection);
    }

    /// Whether files saved from here may get passwords. Not when the author of one that is in
    /// use keeps something back: a new password would lift that.
    pub fn can_protect(&self) -> bool {
        self.active_source_indices()
            .into_iter()
            .all(|idx| !self.is_restricted(idx))
    }

    /// Verify the original PDF's owner entry without granting access to imported sources.
    pub fn authorize_owner(&mut self, password: &str) -> bool {
        if !self.is_restricted(0)
            || self
                .active_source_indices()
                .into_iter()
                .any(|i| i != 0 && self.is_restricted(i))
        {
            return false;
        }
        let verified = self.sources[0].authorized_copy(password);
        tracing::debug!(authorized = verified.is_some(), "checked PDF permissions");
        if let Some(doc) = verified {
            self.sources[0] = Arc::new(doc);
            true
        } else {
            false
        }
    }

    pub(crate) fn is_restricted(&self, source: usize) -> bool {
        let encryption = &self.sources[source].security_report().encryption;
        !allows_everything(encryption.binding())
    }

    /// Lock every file saved from here on, or stop doing so. Undo leaves this alone.
    pub fn protect(&mut self, protection: Option<Protection>) -> Result<()> {
        if protection.is_some() && !self.can_protect() {
            return Err(Error::EncryptionUnsupported(
                "the author of this file limits what may be done with it".into(),
            ));
        }
        self.protection = protection.map(Arc::new);
        Ok(())
    }

    /// The passwords the next saved file gets.
    pub fn protection(&self) -> Option<&Protection> {
        self.protection.as_deref()
    }

    /// True if `undo()` can revert an operation.
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    /// True if `redo()` can re-apply an undone operation.
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    /// Undo the last editing command. Returns `true` if a command was undone.
    pub fn undo(&mut self) -> bool {
        let Some(mut step) = self.undo_stack.pop() else {
            return false;
        };
        self.exchange(&mut step);
        self.redo_stack.push(step);
        true
    }

    /// Redo the last undone editing command.
    pub fn redo(&mut self) -> bool {
        let Some(mut step) = self.redo_stack.pop() else {
            return false;
        };
        self.exchange(&mut step);
        self.undo_stack.push(step);
        true
    }

    fn exchange(&mut self, step: &mut Checkpoint) {
        std::mem::swap(&mut self.current, &mut step.patch);
        std::mem::swap(&mut self.revision, &mut step.revision);
        if let Some(base) = &mut step.base {
            std::mem::swap(&mut self.sources[0], &mut base.document);
            std::mem::swap(&mut self.base_bytes, &mut base.bytes);
            std::mem::swap(&mut self.geometry_revisions, &mut base.revisions);
        }
    }

    pub(crate) fn push_undo_checkpoint(&mut self) {
        self.checkpoint(false);
    }

    fn checkpoint(&mut self, geometry: bool) {
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(Checkpoint {
            patch: self.current.clone(),
            revision: self.revision,
            base: geometry.then(|| GeometryBase {
                document: self.sources[0].clone(),
                bytes: self.base_bytes.clone(),
                revisions: self.geometry_revisions.clone(),
            }),
        });
        self.redo_stack.clear();
        self.revision = self.next_revision;
        self.next_revision = self.next_revision.saturating_add(1);
    }

    /// A staging session never needs to keep its intermediate page snapshots.
    pub(crate) fn discard_history(&mut self) {
        self.undo_stack.clear();
    }

    /// A number that stays with this page when pages are moved, added or deleted.
    pub fn page_id(&self, page: usize) -> Option<u64> {
        self.current.pages.get(page).map(|slot| slot.slot_id)
    }

    /// Every page as it lies now, to tell later which of them are still the same.
    pub fn page_places(&self) -> Vec<PagePlace> {
        let mut places: Vec<PagePlace> = self
            .current
            .pages
            .iter()
            .map(|slot| PagePlace {
                slot: slot.clone(),
                geometry_revision: self
                    .geometry_revisions
                    .get(&slot.slot_id)
                    .copied()
                    .unwrap_or_default(),
                shrunk: Vec::new(),
            })
            .collect();
        for layer in &self.current.overlays {
            let OverlayLayer::HeaderFooter(cfg) = layer else {
                continue;
            };
            let any = |texts: [&String; 3]| texts.iter().any(|t| !t.trim().is_empty());
            let header = any([&cfg.header_left, &cfg.header_center, &cfg.header_right]);
            let footer = any([&cfg.footer_left, &cfg.footer_center, &cfg.footer_right]);
            if !cfg.shrink_to_avoid_overlap || !(header || footer) {
                continue;
            }
            let shrunk = (header, footer, cfg.margin_y, cfg.font_size);
            let on: Vec<usize> = match &cfg.pages {
                Some(pages) => pages.clone(),
                None => (0..places.len()).collect(),
            };
            for page in on {
                if let Some(place) = places.get_mut(page) {
                    place.shrunk.push(shrunk);
                }
            }
        }
        places
    }

    /// Where the page with this id is now.
    pub fn page_with_id(&self, id: u64) -> Option<usize> {
        self.current.pages.iter().position(|slot| slot.slot_id == id)
    }

    /// Return current page summaries (for Organizer Grid UI & tests).
    pub fn page_summaries(&self) -> Vec<EditablePageSummary> {
        let labels = self.current.page_labels.as_slice();
        self.current
            .pages
            .iter()
            .enumerate()
            .map(|(idx, slot)| {
                let (base_w, base_h, base_rot) = self.slot_geometry(slot);
                let eff_rot = (base_rot + slot.rotation_delta) % 360;
                let (w, h) = if matches!(slot.rotation_delta % 360, 90 | 270) {
                    (base_h, base_w)
                } else {
                    (base_w, base_h)
                };
                EditablePageSummary {
                    index: idx,
                    label: format_page_label(labels, idx),
                    width: w,
                    height: h,
                    rotation: eff_rot,
                    base_page: slot.base_page_index,
                }
            })
            .collect()
    }

    fn slot_geometry(&self, slot: &PageSlot) -> (f32, f32, u16) {
        if let Some(crop) = slot.crop_override {
            let rot = match slot.origin {
                PageOrigin::SourcePage { source_idx, page_idx } => self.sources[source_idx]
                    .page_info(page_idx)
                    .map(|p| p.rotation)
                    .unwrap_or(0),
                PageOrigin::Replaced { visual_source_idx, visual_page_idx, .. } => self.sources
                    [visual_source_idx]
                    .page_info(visual_page_idx)
                    .map(|p| p.rotation)
                    .unwrap_or(0),
                _ => 0,
            };
            let (cw, ch) = (crop.width() as f32, crop.height() as f32);
            let (w, h) = if matches!(rot % 360, 90 | 270) {
                (ch, cw)
            } else {
                (cw, ch)
            };
            return (w.max(1.0), h.max(1.0), rot);
        }
        match slot.origin {
            PageOrigin::SourcePage { source_idx, page_idx } => self.sources[source_idx]
                .page_info(page_idx)
                .map(|p| (p.width, p.height, p.rotation))
                .unwrap_or((612.0, 792.0, 0)),
            PageOrigin::Blank { width, height } => (width, height, 0),
            PageOrigin::Image { page_width, page_height, .. } => (page_width, page_height, 0),
            PageOrigin::Replaced { visual_source_idx, visual_page_idx, .. } => self.sources
                [visual_source_idx]
                .page_info(visual_page_idx)
                .map(|p| (p.width, p.height, p.rotation))
                .unwrap_or((612.0, 792.0, 0)),
        }
    }

    /// Permanently rotate `selected` pages by `delta_degrees` (must be a multiple of 90, e.g. `90`, `-90`, `180`, `270`).
    #[tracing::instrument(level = "debug", skip(self, selected), fields(count = selected.len(), delta_degrees))]
    pub fn rotate_pages(&mut self, selected: &[usize], delta_degrees: i32) -> Result<()> {
        self.ensure_base_editable("rotate pages")?;
        if delta_degrees % 90 != 0 {
            return Err(Error::InvalidPdf(
                "rotation must be a multiple of 90 degrees".to_string(),
            ));
        }
        let norm = delta_degrees.rem_euclid(360) as u16;
        if selected.is_empty() || norm == 0 {
            return Ok(());
        }
        let n = self.current.pages.len();
        for &idx in selected {
            if idx >= n {
                return Err(Error::PageOutOfBounds { page: idx, count: n });
            }
        }
        self.push_undo_checkpoint();
        let unique: BTreeSet<usize> = selected.iter().copied().collect();
        for idx in unique {
            let slot = &mut self.current.pages[idx];
            slot.rotation_delta = (slot.rotation_delta + norm) % 360;
        }
        Ok(())
    }

    /// Reorder pages according to a complete permutation `new_order` of `0..page_count()`.
    #[tracing::instrument(level = "debug", skip(self, new_order), fields(len = new_order.len()))]
    pub fn reorder_pages(&mut self, new_order: &[usize]) -> Result<()> {
        self.ensure_base_editable("reorder pages")?;
        let n = self.current.pages.len();
        if new_order.len() != n {
            return Err(Error::InvalidPdf(format!(
                "reorder permutation length {} does not match page count {n}",
                new_order.len()
            )));
        }
        let mut seen = vec![false; n];
        for &idx in new_order {
            if idx >= n {
                return Err(Error::PageOutOfBounds { page: idx, count: n });
            }
            if seen[idx] {
                return Err(Error::InvalidPdf(format!(
                    "duplicate page index {idx} in reorder permutation"
                )));
            }
            seen[idx] = true;
        }
        self.push_undo_checkpoint();
        let old = self.current.pages.clone();
        self.current.pages = new_order.iter().map(|&i| old[i].clone()).collect();
        self.current.sync_overlay_positions();
        self.current.structural_edit = true;
        Ok(())
    }

    /// Reverse the selected positions in document order. An empty selection means all pages.
    #[tracing::instrument(level = "debug", skip_all, fields(count = selected.len()))]
    pub fn reverse_pages(&mut self, selected: &[usize]) -> Result<()> {
        let n = self.page_count();
        let mut order: Vec<_> = (0..n).collect();
        if selected.is_empty() {
            order.reverse();
        } else {
            let positions: BTreeSet<_> = selected.iter().copied().collect();
            for (&at, &from) in positions.iter().zip(positions.iter().rev()) {
                if at >= n {
                    return Err(Error::PageOutOfBounds { page: at, count: n });
                }
                order[at] = from;
            }
        }
        if order.iter().copied().eq(0..n) {
            return Ok(());
        }
        self.reorder_pages(&order)
    }

    /// Copy selected pages as a block after the last selection, in document order.
    #[tracing::instrument(level = "debug", skip_all, fields(count = selected.len()))]
    pub fn duplicate_pages(&mut self, selected: &[usize]) -> Result<()> {
        self.ensure_base_editable("duplicate pages")?;
        let selected: BTreeSet<_> = selected.iter().copied().collect();
        let Some(&last) = selected.last() else {
            return Ok(());
        };
        let count = self.page_count();
        if last >= count {
            return Err(Error::PageOutOfBounds { page: last, count });
        }
        if count.saturating_add(selected.len()) > self.limits.max_pages {
            return Err(Error::BudgetExceeded(
                "duplicating pages exceeds max_pages".into(),
            ));
        }

        // A separate copier per contributing document gives copies their own page and
        // annotation objects even in incremental saves. Freeze pending comments on the copy.
        let marked = (!self.current.marks.is_empty())
            .then(|| self.materialize_marks())
            .transpose()?;
        let mut sources = HashMap::new();
        let mut copies = Vec::with_capacity(selected.len());
        let mut ids = HashMap::new();
        self.push_undo_checkpoint();
        for page in selected {
            let mut copy = self.current.pages[page].clone();
            let original = copy.slot_id;
            copy.slot_id = self.alloc_slot_id();
            copy.base_page_index = None;
            ids.insert(original, copy.slot_id);
            if let Some(links) = self.current.links.get(&original).cloned() {
                Arc::make_mut(&mut self.current.links).insert(copy.slot_id, links);
            }
            let mut import = |index: &mut usize| {
                *index = *sources.entry(*index).or_insert_with(|| {
                    let source = marked.as_ref().unwrap_or(self).sources[*index].clone();
                    self.sources.push(source);
                    self.sources.len() - 1
                });
            };
            match &mut copy.origin {
                PageOrigin::SourcePage { source_idx, .. } => import(source_idx),
                PageOrigin::Replaced {
                    visual_source_idx,
                    annot_source,
                    ..
                } => {
                    import(visual_source_idx);
                    if let Some((source, _)) = annot_source {
                        import(source);
                    }
                }
                PageOrigin::Blank { .. } | PageOrigin::Image { .. } => {}
            }
            copies.push(copy);
        }
        for targets in self.current.overlay_slot_targets.iter_mut().flatten() {
            let extra: Vec<_> = targets
                .iter()
                .filter_map(|id| ids.get(id).copied())
                .collect();
            targets.extend(extra);
        }
        let at = last + 1;
        self.current.pages.splice(at..at, copies);
        self.current.sync_overlay_positions();
        self.current.structural_edit = true;
        Ok(())
    }

    /// Move `selected` pages so they appear starting at `target_index` (preserving their relative order).
    pub fn move_pages(&mut self, selected: &[usize], target_index: usize) -> Result<()> {
        let n = self.current.pages.len();
        if selected.is_empty() {
            return Ok(());
        }
        let sel_set: BTreeSet<usize> = selected.iter().copied().collect();
        for &idx in &sel_set {
            if idx >= n {
                return Err(Error::PageOutOfBounds { page: idx, count: n });
            }
        }
        let remaining: Vec<usize> = (0..n).filter(|i| !sel_set.contains(i)).collect();
        let moved: Vec<usize> = sel_set.into_iter().collect();
        let insert_at = target_index.min(remaining.len());
        let mut perm = Vec::with_capacity(n);
        perm.extend_from_slice(&remaining[..insert_at]);
        perm.extend_from_slice(&moved);
        perm.extend_from_slice(&remaining[insert_at..]);
        self.reorder_pages(&perm)
    }

    /// Delete `selected` pages (must leave at least 1 page remaining).
    #[tracing::instrument(level = "debug", skip(self, selected), fields(count = selected.len()))]
    pub fn delete_pages(&mut self, selected: &[usize]) -> Result<()> {
        self.ensure_base_editable("delete pages")?;
        let n = self.current.pages.len();
        if selected.is_empty() {
            return Ok(());
        }
        let del_set: BTreeSet<usize> = selected.iter().copied().collect();
        for &idx in &del_set {
            if idx >= n {
                return Err(Error::PageOutOfBounds { page: idx, count: n });
            }
        }
        if del_set.len() >= n {
            return Err(Error::InvalidPdf(
                "cannot delete all pages; a PDF must contain at least one page".to_string(),
            ));
        }
        self.push_undo_checkpoint();
        self.current.pages = self
            .current
            .pages
            .iter()
            .enumerate()
            .filter(|(i, _)| !del_set.contains(i))
            .map(|(_, s)| s.clone())
            .collect();
        self.current.sync_overlay_positions();
        self.current.structural_edit = true;
        Ok(())
    }

    /// Insert `count` blank pages of `size` at `insert_at` (0-based insertion position, clamped to `page_count()`).
    pub fn insert_blank_pages(
        &mut self,
        insert_at: usize,
        count: usize,
        size: PageSize,
    ) -> Result<()> {
        self.ensure_base_editable("insert blank pages")?;
        if count == 0 {
            return Ok(());
        }
        let (width, height) = size.dimensions(self.limits)?;
        if self.current.pages.len().saturating_add(count) > self.limits.max_pages {
            return Err(Error::BudgetExceeded(format!(
                "inserting {count} pages exceeds max_pages ({})",
                self.limits.max_pages
            )));
        }
        let pos = insert_at.min(self.current.pages.len());
        self.push_undo_checkpoint();
        for offset in 0..count {
            let slot_id = self.alloc_slot_id();
            self.current.pages.insert(
                pos + offset,
                PageSlot {
                    slot_id,
                    origin: PageOrigin::Blank { width, height },
                    rotation_delta: 0,
                    crop_override: None,
                    base_page_index: None,
                },
            );
        }
        self.current.sync_overlay_positions();
        self.current.structural_edit = true;
        Ok(())
    }

    /// Insert selected pages (or all pages if `page_indices` is `None`) from another open `Document`
    /// at `insert_at`.
    pub fn insert_from_document(
        &mut self,
        insert_at: usize,
        other: Arc<Document>,
        page_indices: Option<&[usize]>,
    ) -> Result<()> {
        self.ensure_base_editable("insert pages")?;
        ensure_not_truncated(&other, "insert pages from source PDF")?;
        let indices: Vec<usize> = match page_indices {
            Some(list) => {
                for &idx in list {
                    if idx >= other.page_count() {
                        return Err(Error::PageOutOfBounds {
                            page: idx,
                            count: other.page_count(),
                        });
                    }
                }
                list.to_vec()
            }
            None => (0..other.page_count()).collect(),
        };
        if indices.is_empty() {
            return Ok(());
        }
        if self.current.pages.len().saturating_add(indices.len()) > self.limits.max_pages {
            return Err(Error::BudgetExceeded(format!(
                "inserting {} pages exceeds max_pages ({})",
                indices.len(),
                self.limits.max_pages
            )));
        }
        let source_idx = self.sources.len();
        self.sources.push(other);
        let pos = insert_at.min(self.current.pages.len());
        self.push_undo_checkpoint();
        for (offset, page_idx) in indices.into_iter().enumerate() {
            let slot_id = self.alloc_slot_id();
            self.current.pages.insert(
                pos + offset,
                PageSlot {
                    slot_id,
                    origin: PageOrigin::SourcePage {
                        source_idx,
                        page_idx,
                    },
                    rotation_delta: 0,
                    crop_override: None,
                    base_page_index: None,
                },
            );
        }
        self.current.sync_overlay_positions();
        self.current.structural_edit = true;
        Ok(())
    }

    /// Insert an image (PNG, JPEG, WebP, or TIFF) as a new page scaled to fit `size` with `margin_pt`.
    pub fn insert_image_page(
        &mut self,
        insert_at: usize,
        image_bytes: &[u8],
        size: PageSize,
        margin_pt: f32,
    ) -> Result<()> {
        self.ensure_base_editable("insert image page")?;
        if self.current.pages.len().saturating_add(1) > self.limits.max_pages {
            return Err(Error::BudgetExceeded(format!(
                "inserting image page exceeds max_pages ({})",
                self.limits.max_pages
            )));
        }
        let (page_width, page_height) = size.dimensions(self.limits)?;
        if !margin_pt.is_finite() || margin_pt < 0.0 || margin_pt * 2.0 >= page_width.min(page_height) {
            return Err(Error::InvalidPdf(
                "image page margin must be non-negative and smaller than half the page dimension"
                    .to_string(),
            ));
        }
        let decoded = Arc::new(decode_image(image_bytes, self.limits)?);
        let image_idx = self.images.len();
        self.images.push(decoded);
        let pos = insert_at.min(self.current.pages.len());
        self.push_undo_checkpoint();
        let slot_id = self.alloc_slot_id();
        self.current.pages.insert(
            pos,
            PageSlot {
                slot_id,
                origin: PageOrigin::Image {
                    image_idx,
                    page_width,
                    page_height,
                    margin: margin_pt,
                },
                rotation_delta: 0,
                crop_override: None,
                base_page_index: None,
            },
        );
        self.current.sync_overlay_positions();
        self.current.structural_edit = true;
        Ok(())
    }

    /// Atomically validate and insert an ordered list of external PDFs and/or raster images at
    /// `at`, pushing ONE single undo checkpoint and recording automatic top-level bookmarks for
    /// each non-empty label. If any source fails validation/decoding, zero state is modified.
    pub fn insert_sources_atomic(
        &mut self,
        at: usize,
        items: Vec<AtomicInsertSource>,
    ) -> Result<usize> {
        self.ensure_base_editable("merge documents")?;
        if items.is_empty() {
            return Ok(0);
        }
        if at > self.current.pages.len() {
            return Err(Error::PageOutOfBounds {
                page: at,
                count: self.current.pages.len(),
            });
        }

        enum PreparedItem {
            Pdf {
                label: String,
                doc: Arc<Document>,
                pages: Vec<usize>,
            },
            Image {
                label: String,
                decoded: Arc<crate::image_io::DecodedImage>,
                page_width: f32,
                page_height: f32,
                margin: f32,
            },
        }

        // Phase 0: pre-validate page selections and enforce `max_pages` BEFORE decoding any images!
        let mut total_new_pages = 0usize;
        for item in &items {
            match item {
                AtomicInsertSource::Pdf { doc, pages, .. } => {
                    ensure_not_truncated(doc, "merge source PDF")?;
                    let src_count = doc.page_count();
                    let add_n = match pages {
                        Some(sel) => {
                            if sel.is_empty() {
                                return Err(Error::InvalidPdf(
                                    "page selection cannot be empty".to_string(),
                                ));
                            }
                            for &p in sel {
                                if p >= src_count {
                                    return Err(Error::PageOutOfBounds {
                                        page: p,
                                        count: src_count,
                                    });
                                }
                            }
                            sel.len()
                        }
                        None => src_count,
                    };
                    total_new_pages = total_new_pages.saturating_add(add_n);
                }
                AtomicInsertSource::Image { page_size, .. } => {
                    let _ = page_size.dimensions(self.limits)?;
                    total_new_pages = total_new_pages.saturating_add(1);
                }
            }
        }
        if total_new_pages == 0 {
            return Ok(0);
        }
        if self.current.pages.len().saturating_add(total_new_pages) > self.limits.max_pages {
            return Err(Error::BudgetExceeded(format!(
                "merged page count exceeds max_pages ({})",
                self.limits.max_pages
            )));
        }

        // Phase 1: strictly decode every image under an aggregate decoded-pixel memory budget
        // BEFORE mutating any session state.
        let mut prepared = Vec::with_capacity(items.len());
        let mut total_decoded_image_bytes: u64 = 0;
        let max_image_bytes = self.limits.max_total_decompressed_bytes as u64;
        for item in items {
            match item {
                AtomicInsertSource::Pdf { label, doc, pages } => {
                    let src_count = doc.page_count();
                    let list: Vec<usize> = match pages {
                        Some(sel) => sel,
                        None => (0..src_count).collect(),
                    };
                    if list.is_empty() {
                        continue;
                    }
                    prepared.push(PreparedItem::Pdf {
                        label,
                        doc,
                        pages: list,
                    });
                }
                AtomicInsertSource::Image {
                    label,
                    bytes,
                    page_size,
                    margin_pt,
                } => {
                    let (pw, ph) = page_size.dimensions(self.limits)?;
                    let decoded = Arc::new(decode_image(&bytes, self.limits)?);
                    let img_bytes = u64::from(decoded.width)
                        .saturating_mul(u64::from(decoded.height))
                        .saturating_mul(4);
                    total_decoded_image_bytes =
                        total_decoded_image_bytes.saturating_add(img_bytes);
                    if total_decoded_image_bytes > max_image_bytes {
                        return Err(Error::BudgetExceeded(format!(
                            "batch decoded image bytes ({total_decoded_image_bytes}) exceed budget ({max_image_bytes})"
                        )));
                    }
                    prepared.push(PreparedItem::Image {
                        label,
                        decoded,
                        page_width: pw,
                        page_height: ph,
                        margin: margin_pt.max(0.0),
                    });
                }
            }
        }

        // Phase 2: commit atomically under ONE undo checkpoint!
        self.push_undo_checkpoint();
        let mut cursor = at;
        for item in prepared {
            match item {
                PreparedItem::Pdf { label, doc, pages } => {
                    let src_idx = self.sources.len();
                    self.sources.push(doc);
                    let mut first_sid: Option<u64> = None;
                    for p in pages {
                        let sid = self.alloc_slot_id();
                        if first_sid.is_none() {
                            first_sid = Some(sid);
                        }
                        self.current.pages.insert(
                            cursor,
                            PageSlot {
                                slot_id: sid,
                                origin: PageOrigin::SourcePage {
                                    source_idx: src_idx,
                                    page_idx: p,
                                },
                                rotation_delta: 0,
                                crop_override: None,
                                base_page_index: None,
                            },
                        );
                        cursor += 1;
                    }
                    if let Some(sid) = first_sid {
                        if !label.trim().is_empty() {
                            self.current.added_bookmarks.push((label, sid));
                        }
                    }
                }
                PreparedItem::Image {
                    label,
                    decoded,
                    page_width,
                    page_height,
                    margin,
                } => {
                    let image_idx = self.images.len();
                    self.images.push(decoded);
                    let sid = self.alloc_slot_id();
                    self.current.pages.insert(
                        cursor,
                        PageSlot {
                            slot_id: sid,
                            origin: PageOrigin::Image {
                                image_idx,
                                page_width,
                                page_height,
                                margin,
                            },
                            rotation_delta: 0,
                            crop_override: None,
                            base_page_index: None,
                        },
                    );
                    cursor += 1;
                    if !label.trim().is_empty() {
                        self.current.added_bookmarks.push((label, sid));
                    }
                }
            }
        }
        self.current.structural_edit = true;
        self.current.sync_overlay_positions();
        Ok(total_new_pages)
    }

    /// Apply `/CropBox` to `selected` pages (clamped strictly to each page's `/MediaBox`).
    pub fn crop_pages(&mut self, selected: &[usize], spec: CropSpec) -> Result<()> {
        self.ensure_base_editable("crop pages")?;
        let n = self.current.pages.len();
        if selected.is_empty() {
            return Ok(());
        }
        // Validate every target page's resolved crop box BEFORE mutating state.
        let unique: BTreeSet<usize> = selected.iter().copied().collect();
        let mut resolved = Vec::with_capacity(unique.len());
        for idx in unique {
            if idx >= n {
                return Err(Error::PageOutOfBounds { page: idx, count: n });
            }
            let media = self.slot_media_box(&self.current.pages[idx]);
            let crop = spec.resolve(media)?;
            resolved.push((idx, crop));
        }
        self.push_undo_checkpoint();
        for (idx, crop) in resolved {
            self.current.pages[idx].crop_override = Some(crop);
        }
        Ok(())
    }

    /// Apply a visual 4-edge crop rectangle `(left, top, right, bottom)` in normalized top-left
    /// display coordinates (`0.0..=1.0`, `left < right`, `top < bottom`), performing exact inverse
    /// mapping through each page's active visible box (including inherited/source `/CropBox`) and
    /// effective rotation (`base_rot + slot.rotation_delta + view_rotation`) into PDF user space.
    pub fn crop_pages_visual(
        &mut self,
        selected: &[usize],
        left: f64,
        top: f64,
        right: f64,
        bottom: f64,
        view_rotation: u16,
    ) -> Result<()> {
        self.ensure_base_editable("crop pages visually")?;
        if !left.is_finite()
            || !top.is_finite()
            || !right.is_finite()
            || !bottom.is_finite()
            || left < 0.0
            || top < 0.0
            || right > 1.0
            || bottom > 1.0
            || left >= right
            || top >= bottom
        {
            return Err(Error::InvalidPdf(
                "visual crop rectangle must satisfy 0 <= left < right <= 1 and 0 <= top < bottom <= 1"
                    .to_string(),
            ));
        }
        let n = self.current.pages.len();
        if selected.is_empty() {
            return Ok(());
        }
        let unique: BTreeSet<usize> = selected.iter().copied().collect();
        let mut resolved = Vec::with_capacity(unique.len());
        let view_rot = view_rotation % 360;
        for idx in unique {
            if idx >= n {
                return Err(Error::PageOutOfBounds { page: idx, count: n });
            }
            let slot = &self.current.pages[idx];
            let media = self.slot_media_box(slot);
            let ref_box = self.slot_visible_box(slot);
            let (_, _, base_rot) = self.slot_geometry(slot);
            let eff_rot = (base_rot + slot.rotation_delta + view_rot) % 360;
            // Inverse-map top-left visual [left..right] x [top..bottom] into bottom-left unrotated [ux0..ux1] x [uy0..uy1].
            let (ux0, ux1, uy0, uy1) = match eff_rot {
                90 => (top, bottom, left, right),
                180 => (1.0 - right, 1.0 - left, top, bottom),
                270 => (1.0 - bottom, 1.0 - top, 1.0 - right, 1.0 - left),
                _ => (left, right, 1.0 - bottom, 1.0 - top),
            };
            let rw = ref_box.width();
            let rh = ref_box.height();
            let candidate = PdfBox::new(
                ref_box.x0 + ux0 * rw,
                ref_box.y0 + uy0 * rh,
                ref_box.x0 + ux1 * rw,
                ref_box.y0 + uy1 * rh,
            );
            let crop = candidate.clamp_to(media)?;
            resolved.push((idx, crop));
        }
        self.push_undo_checkpoint();
        for (idx, crop) in resolved {
            self.current.pages[idx].crop_override = Some(crop);
        }
        Ok(())
    }

    fn slot_visible_box(&self, slot: &PageSlot) -> PdfBox {
        if let Some(crop) = slot.crop_override {
            return crop;
        }
        match slot.origin {
            PageOrigin::SourcePage { source_idx, page_idx } => {
                let r = self.sources[source_idx].raw_pdf().pages()[page_idx].intersected_crop_box();
                PdfBox::new(r.x0, r.y0, r.x1, r.y1)
            }
            PageOrigin::Replaced { visual_source_idx, visual_page_idx, .. } => {
                let r = self.sources[visual_source_idx].raw_pdf().pages()[visual_page_idx]
                    .intersected_crop_box();
                PdfBox::new(r.x0, r.y0, r.x1, r.y1)
            }
            _ => self.slot_media_box(slot),
        }
    }

    fn slot_media_box(&self, slot: &PageSlot) -> PdfBox {
        match slot.origin {
            PageOrigin::SourcePage { source_idx, page_idx } => {
                let r = self.sources[source_idx].raw_pdf().pages()[page_idx].media_box();
                PdfBox::new(r.x0, r.y0, r.x1, r.y1)
            }
            PageOrigin::Blank { width, height } => PdfBox::new(0.0, 0.0, width as f64, height as f64),
            PageOrigin::Image { page_width, page_height, .. } => {
                PdfBox::new(0.0, 0.0, page_width as f64, page_height as f64)
            }
            PageOrigin::Replaced { visual_source_idx, visual_page_idx, .. } => {
                let r = self.sources[visual_source_idx].raw_pdf().pages()[visual_page_idx].media_box();
                PdfBox::new(r.x0, r.y0, r.x1, r.y1)
            }
        }
    }

    /// Replace visual content/resources/boxes of `target_pages` with `replacement_pages` from
    /// `replacement_doc` while **preserving** the original pages' `/Annots` (links/comments) and
    /// `/Outlines` bookmarks!
    #[tracing::instrument(level = "debug", skip_all, fields(count = target_pages.len()))]
    pub fn replace_pages(
        &mut self,
        target_pages: &[usize],
        replacement_doc: Arc<Document>,
        replacement_pages: &[usize],
    ) -> Result<()> {
        self.ensure_base_editable("replace pages")?;
        ensure_not_truncated(&replacement_doc, "replace pages from source PDF")?;
        if target_pages.len() != replacement_pages.len() {
            return Err(Error::InvalidPdf(format!(
                "replace_pages count mismatch: {} target pages vs {} replacement pages",
                target_pages.len(),
                replacement_pages.len()
            )));
        }
        if target_pages.is_empty() {
            return Ok(());
        }
        let n = self.current.pages.len();
        for &t in target_pages {
            if t >= n {
                return Err(Error::PageOutOfBounds { page: t, count: n });
            }
        }
        for &r in replacement_pages {
            if r >= replacement_doc.page_count() {
                return Err(Error::PageOutOfBounds {
                    page: r,
                    count: replacement_doc.page_count(),
                });
            }
        }

        let visual_source_idx = self.sources.len();
        self.sources.push(replacement_doc);
        self.push_undo_checkpoint();

        for (&target_idx, &rep_idx) in target_pages.iter().zip(replacement_pages.iter()) {
            let prev = self.current.pages[target_idx].clone();
            let annot_source = match prev.origin {
                PageOrigin::SourcePage { source_idx, page_idx } => Some((source_idx, page_idx)),
                PageOrigin::Replaced { annot_source, .. } => annot_source,
                PageOrigin::Blank { .. } | PageOrigin::Image { .. } => None,
            };
            self.current.pages[target_idx] = PageSlot {
                slot_id: prev.slot_id,
                origin: PageOrigin::Replaced {
                    visual_source_idx,
                    visual_page_idx: rep_idx,
                    annot_source,
                },
                rotation_delta: 0,
                crop_override: None,
                base_page_index: prev.base_page_index,
            };
        }
        self.current.structural_edit = true;
        Ok(())
    }

    /// Set custom `/PageLabels` ranges (e.g., `i, ii, iii` followed by `1, 2, 3` or Arabic-Indic).
    /// Passing an empty `Vec` explicitly removes `/PageLabels` from the saved catalog.
    pub fn set_page_labels(&mut self, ranges: Vec<PageLabelRange>) -> Result<()> {
        self.ensure_base_editable("set page labels")?;
        for r in &ranges {
            if r.start_page >= self.current.pages.len() {
                return Err(Error::PageOutOfBounds {
                    page: r.start_page,
                    count: self.current.pages.len(),
                });
            }
        }
        self.push_undo_checkpoint();
        self.current.page_labels = if ranges.is_empty() {
            PageLabelsPatch::Remove
        } else {
            PageLabelsPatch::Replace(ranges)
        };
        Ok(())
    }

    /// Insert or update a single `/PageLabels` range starting at `range.start_page`, preserving
    /// any preceding ranges (and synthesizing a page-0 decimal range if none existed before it).
    pub fn upsert_page_label_range(&mut self, range: PageLabelRange) -> Result<()> {
        self.ensure_base_editable("set page labels")?;
        if range.start_page >= self.current.pages.len() {
            return Err(Error::PageOutOfBounds {
                page: range.start_page,
                count: self.current.pages.len(),
            });
        }
        let mut ranges: Vec<PageLabelRange> = self
            .current
            .page_labels
            .as_slice()
            .iter()
            .filter(|r| r.start_page != range.start_page && r.start_page < self.current.pages.len())
            .cloned()
            .collect();
        ranges.push(range);
        ranges.sort_by_key(|r| r.start_page);
        if !ranges.is_empty() && ranges[0].start_page > 0 {
            ranges.insert(0, PageLabelRange::new(0, PageLabelStyle::Decimal, "", 1));
        }
        self.set_page_labels(ranges)
    }

    /// Current page labels configuration.
    pub fn page_labels(&self) -> &[PageLabelRange] {
        self.current.page_labels.as_slice()
    }

    /// Attach a non-destructive overlay layer (Header/Footer, Watermark/Background, or Bates).
    /// Explicitly selected page indices are bound to stable page slot identities so subsequent
    /// page insertions, reorders, or deletions keep overlays attached to their intended pages.
    /// Without the `write-text` feature, text that needs a font is refused before anything changes.
    pub fn add_overlay(&mut self, mut layer: OverlayLayer) -> Result<()> {
        self.ensure_base_editable("add overlay")?;
        crate::overlay::check_text(&layer)?;
        self.push_undo_checkpoint();
        let target_slots = {
            let pages_opt = match &layer {
                OverlayLayer::HeaderFooter(cfg) => cfg.pages.as_deref(),
                OverlayLayer::Watermark(cfg) => cfg.pages.as_deref(),
                OverlayLayer::Bates(cfg) => cfg.pages.as_deref(),
            };
            pages_opt.map(|indices| {
                indices
                    .iter()
                    .filter_map(|&idx| self.current.pages.get(idx).map(|s| s.slot_id))
                    .collect::<Vec<u64>>()
            })
        };
        // Normalize layer's initial positional indices to valid in-bounds indices.
        if let Some(ref sids) = target_slots {
            let pos_by_slot: HashMap<u64, usize> = self
                .current
                .pages
                .iter()
                .enumerate()
                .map(|(i, s)| (s.slot_id, i))
                .collect();
            let resolved: Vec<usize> = sids
                .iter()
                .filter_map(|sid| pos_by_slot.get(sid).copied())
                .collect();
            match &mut layer {
                OverlayLayer::HeaderFooter(cfg) => cfg.pages = Some(resolved),
                OverlayLayer::Watermark(cfg) => cfg.pages = Some(resolved),
                OverlayLayer::Bates(cfg) => cfg.pages = Some(resolved),
            }
        }
        self.current.overlays.push(layer);
        self.current.overlay_slot_targets.push(target_slots);
        Ok(())
    }

    /// Remove all non-destructive overlays (or only Bates overlays when `bates_only` is `true`).
    pub fn remove_overlays(&mut self, bates_only: bool) -> Result<()> {
        self.ensure_base_editable("remove overlays")?;
        let has_any = if bates_only {
            self.current
                .overlays
                .iter()
                .any(|o| matches!(o, OverlayLayer::Bates(_)))
        } else {
            !self.current.overlays.is_empty()
        };
        if !has_any {
            return Ok(());
        }
        self.push_undo_checkpoint();
        if bates_only {
            let mut kept_layers = Vec::new();
            let mut kept_targets = Vec::new();
            for (layer, target) in self
                .current
                .overlays
                .drain(..)
                .zip(self.current.overlay_slot_targets.drain(..))
            {
                if !matches!(layer, OverlayLayer::Bates(_)) {
                    kept_layers.push(layer);
                    kept_targets.push(target);
                }
            }
            self.current.overlays = kept_layers;
            self.current.overlay_slot_targets = kept_targets;
        } else {
            self.current.overlays.clear();
            self.current.overlay_slot_targets.clear();
        }
        Ok(())
    }

    /// Inspect active non-destructive overlays.
    pub fn overlays(&self) -> &[OverlayLayer] {
        &self.current.overlays
    }

    /// Materialize the current edited document to PDF bytes using `SaveMode::Incremental` or
    /// `SaveMode::Compact` (full rewrite + GC). Refuses to silently write decrypted output for
    /// encrypted source documents (use [`Self::save_bytes_with_options`] with `allow_decrypt: true`).
    #[tracing::instrument(level = "info", skip(self), fields(mode = ?mode, pages = self.current.pages.len()))]
    pub fn save_bytes(&self, mode: SaveMode) -> Result<Vec<u8>> {
        self.save_bytes_with_options(SaveOptions {
            mode,
            allow_decrypt: false,
        })
    }

    /// Materialize the current edited document to PDF bytes using explicit [`SaveOptions`].
    #[tracing::instrument(level = "info", skip(self), fields(mode = ?options.mode, allow_decrypt = options.allow_decrypt, pages = self.current.pages.len()))]
    ///
    /// With a [`Protection`] the file is always written anew, whatever `options` says.
    pub fn save_bytes_with_options(&self, options: SaveOptions) -> Result<Vec<u8>> {
        self.save_locked(options, self.protection())
    }

    /// [`Self::save_bytes_with_options`], and whether something in the file could not be read to
    /// its end, so that it may hold content of other pages.
    pub fn save_checked(&self, options: SaveOptions) -> Result<Written> {
        let mut unclear = false;
        let bytes = self.save_changed(options, self.protection(), &mut |builder| {
            unclear = builder.is_unclear();
            Ok(())
        })?;
        Ok(Written { bytes, unclear })
    }

    /// The document as it is now, without the passwords the saved file gets.
    pub(crate) fn save_open(&self, options: SaveOptions) -> Result<Vec<u8>> {
        self.save_locked(options, None)
    }

    pub(crate) fn save_locked(
        &self,
        options: SaveOptions,
        protection: Option<&Protection>,
    ) -> Result<Vec<u8>> {
        self.save_changed(options, protection, &mut |_| Ok(()))
    }

    /// Save after `change` had a look at everything that is written new.
    pub(crate) fn save_changed(
        &self,
        options: SaveOptions,
        protection: Option<&Protection>,
        change: &mut dyn FnMut(&mut PdfBuilder) -> Result<()>,
    ) -> Result<Vec<u8>> {
        self.save_with(options, protection, change, &|builder| match protection {
            Some(protection) => builder.finish_protected(protection, self.limits),
            None => builder.finish_compact(self.limits),
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn export_copy(
        &self,
        allow_decrypt: bool,
        finish: &dyn Fn(&mut PdfBuilder) -> Result<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        if !self.can_protect()
            || !self.may_copy()
            || (self.protection().is_some() && !allow_decrypt)
        {
            return Err(Error::EncryptionUnsupported(
                "export would remove protection".into(),
            ));
        }
        self.save_with(
            SaveOptions {
                mode: SaveMode::Compact,
                allow_decrypt,
            },
            None,
            &mut |_| Ok(()),
            &|builder| {
                if builder.is_unclear() {
                    return Err(Error::InvalidPdf("incomplete copy".into()));
                }
                finish(builder)
            },
        )
    }

    fn save_with(
        &self,
        mut options: SaveOptions,
        protection: Option<&Protection>,
        change: &mut dyn FnMut(&mut PdfBuilder) -> Result<()>,
        finish: &dyn Fn(&mut PdfBuilder) -> Result<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        if protection.is_some() {
            options.mode = SaveMode::Compact;
        }
        let active_sources = self.active_source_indices();
        for &idx in &active_sources {
            ensure_not_truncated(&self.sources[idx], "save edited PDF")?;
        }
        // Validate every contributing PDF watermark source (truncation, page bounds, AND
        // encryption consent) BEFORE dispatching either save mode and independently of `allow_decrypt`!
        for layer in &self.current.overlays {
            if let OverlayLayer::Watermark(cfg) = layer {
                if let crate::overlay::WatermarkContent::PdfPage { bytes, page_index } =
                    &cfg.content
                {
                    let wm_doc = Document::open(bytes.clone(), self.limits)?;
                    ensure_not_truncated(&wm_doc, "apply PDF watermark")?;
                    if *page_index >= wm_doc.page_count() {
                        return Err(Error::PageOutOfBounds {
                            page: *page_index,
                            count: wm_doc.page_count(),
                        });
                    }
                    if !options.allow_decrypt && wm_doc.security_report().encryption.encrypted {
                        return Err(Error::EncryptionUnsupported(
                            "watermark source PDF is encrypted; confirm explicitly with allow_decrypt / --allow-decrypt"
                                .to_string(),
                        ));
                    }
                }
            }
        }
        // Validate encryption across all actively referenced sources (base + currently active
        // insert/replace sources — historical sources undone via undo() do NOT block saves!).
        let base_encrypted = self.sources[0].security_report().encryption.encrypted;
        if options.mode == SaveMode::Incremental && base_encrypted {
            return Err(Error::EncryptionUnsupported(
                "incremental save is not supported on encrypted PDFs; use compact save with allow_decrypt"
                    .to_string(),
            ));
        }
        if !options.allow_decrypt
            && active_sources
                .iter()
                .any(|&idx| match protection {
                    // What was locked stays locked, and does not open for everyone.
                    Some(protection) => {
                        self.is_restricted(idx)
                            || !protection.asks_to_open()
                                && self.sources[idx].security_report().encryption.encrypted
                    }
                    None => self.sources[idx].security_report().encryption.encrypted,
                })
        {
            return Err(Error::EncryptionUnsupported(
                "source PDF is encrypted; saving would write decrypted content — confirm explicitly with allow_decrypt / --allow-decrypt"
                    .to_string(),
            ));
        }
        if !self.current.marks.is_empty() {
            let view = self.materialize_marks()?;
            if options.mode == SaveMode::Incremental {
                if let Some(bytes) = self.marks_only_bytes(&view) {
                    return Ok(bytes);
                }
            }
            return view.save_with(options, protection, change, finish);
        }
        match options.mode {
            SaveMode::Compact => {
                let mut builder = self.build_whole()?;
                change(&mut builder)?;
                finish(&mut builder)
            }
            SaveMode::Incremental => self.build_incremental(change),
        }
    }

    pub(crate) fn build_compact(&self) -> Result<Vec<u8>> {
        self.build_whole()?.finish_compact(self.limits)
    }

    pub(crate) fn build_whole(&self) -> Result<PdfBuilder> {
        let mut builder = PdfBuilder::new();
        let catalog_id = builder.try_alloc_id()?;
        let pages_id = builder.try_alloc_id()?;

        let mut copiers: Vec<PdfCopier<'_>> = self
            .sources
            .iter()
            .map(|doc| PdfCopier::new(doc.raw_pdf(), self.limits))
            .collect();
        for copier in &mut copiers {
            copier.mark_source_pages_tree_pruned();
        }

        let base_pdf = self.sources[0].raw_pdf();
        let base_xref = base_pdf.xref();
        copiers[0].seed_mapping(base_xref.root_id(), catalog_id);

        // Phase 1: Preallocate target page IDs and seed surviving pages + indirect annotations
        // across EVERY contributing source BEFORE importing any page dictionaries so both
        // base-document AND cross-document forward links resolve cleanly into the final page tree
        // and excluded source pages can NEVER be dragged in as detached page objects.
        let mut slot_page_ids: Vec<u32> = Vec::with_capacity(self.current.pages.len());
        let mut preallocated_annots_per_src: Vec<HashMap<ObjectIdentifier, u32>> =
            vec![HashMap::new(); self.sources.len()];
        let mut annot_contributing_srcs: Vec<bool> = vec![false; self.sources.len()];
        let mut taken: Vec<HashSet<usize>> = vec![HashSet::new(); self.sources.len()];
        let mut base_src_id_to_dst_ref: HashMap<ObjectIdentifier, (u32, u16)> = HashMap::new();
        let mut base_idx_to_dst_ref: HashMap<usize, (u32, u16)> = HashMap::new();

        for slot in &self.current.pages {
            let pid = builder.try_alloc_id()?;
            slot_page_ids.push(pid);

            if let Some(base_i) = slot.base_page_index {
                base_idx_to_dst_ref.entry(base_i).or_insert((pid, 0));
                if let Some(base_raw_page) = base_pdf.pages().get(base_i) {
                    if let Some(src_oid) = base_raw_page.raw().obj_id() {
                        base_src_id_to_dst_ref.entry(src_oid).or_insert((pid, 0));
                        if copiers[0].mapped_id(src_oid).is_none() {
                            copiers[0].seed_mapping(src_oid, pid);
                        }
                    }
                }
            }

            let mut seed_src_page = |src_idx: usize, page_idx: usize| {
                taken[src_idx].insert(page_idx);
                if let Some(raw_page) = self.sources[src_idx].raw_pdf().pages().get(page_idx) {
                    if let Some(src_oid) = raw_page.raw().obj_id() {
                        if copiers[src_idx].mapped_id(src_oid).is_none() {
                            copiers[src_idx].seed_mapping(src_oid, pid);
                        }
                    }
                }
            };
            match slot.origin {
                PageOrigin::SourcePage { source_idx, page_idx } => {
                    seed_src_page(source_idx, page_idx);
                }
                PageOrigin::Replaced {
                    visual_source_idx,
                    visual_page_idx,
                    annot_source,
                } => {
                    seed_src_page(visual_source_idx, visual_page_idx);
                    if let Some((asrc, apage)) = annot_source {
                        seed_src_page(asrc, apage);
                    }
                }
                _ => {}
            }

            // Preallocate indirect annotations for every contributing source page.
            let annot_src_page = match slot.origin {
                PageOrigin::SourcePage { source_idx, page_idx } => Some((source_idx, page_idx)),
                PageOrigin::Replaced { annot_source: Some((src_idx, page_idx)), .. } => {
                    Some((src_idx, page_idx))
                }
                _ => None,
            };
            if let Some((asrc, apage)) = annot_src_page {
                annot_contributing_srcs[asrc] = true;
                if let Some(raw_page) = self.sources[asrc].raw_pdf().pages().get(apage) {
                    if let Some(annots_arr) = raw_page.raw().get::<HArray<'_>>(b"Annots") {
                        for elem in annots_arr.raw_iter() {
                            if let MaybeRef::Ref(r) = elem {
                                let aid: ObjectIdentifier = r.into();
                                if let std::collections::hash_map::Entry::Vacant(e) =
                                    preallocated_annots_per_src[asrc].entry(aid)
                                {
                                    let new_aid = builder.try_alloc_id()?;
                                    e.insert(new_aid);
                                    copiers[asrc].seed_mapping(aid, new_aid);
                                }
                            }
                        }
                    }
                }
            }
        }

        // Prune excluded pages, ALL unallocated indirect annotations (including annotations on
        // visual-only replacement pages whose `/Annots` were deliberately excluded!) and what
        // belongs only to them, across EVERY source.
        for (src_idx, copier) in copiers.iter_mut().enumerate() {
            let annots = &preallocated_annots_per_src[src_idx];
            copier.leave_rest(&taken[src_idx], annots, src_idx == 0);
        }

        // Pre-embed any inserted images once (deduplicated if referenced multiple times).
        let mut embedded_image_ids: HashMap<usize, u32> = HashMap::new();

        for (slot_idx, slot) in self.current.pages.iter().enumerate() {
            let pid = slot_page_ids[slot_idx];

            match slot.origin {
                PageOrigin::SourcePage { source_idx, page_idx } => {
                    let pre = Some(&preallocated_annots_per_src[source_idx]);
                    copiers[source_idx]
                        .import_page_into(page_idx, pid, pages_id, pre, true, &mut builder)?;
                    apply_slot_overrides(&mut builder, pid, slot);
                }
                PageOrigin::Blank { width, height } => {
                    let mut dict = vec![
                        (b"Type".to_vec(), PdfVal::name(b"Page")),
                        (b"Parent".to_vec(), PdfVal::obj_ref(pages_id)),
                        (
                            b"MediaBox".to_vec(),
                            PdfVal::rect(0.0, 0.0, f64::from(width), f64::from(height)),
                        ),
                        (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
                    ];
                    if slot.rotation_delta != 0 {
                        dict.push((b"Rotate".to_vec(), PdfVal::Int(i64::from(slot.rotation_delta))));
                    }
                    if let Some(crop) = slot.crop_override {
                        dict.push((b"CropBox".to_vec(), crop.to_pdf_val()));
                    }
                    builder.set_object(pid, PdfVal::Dict(dict));
                }
                PageOrigin::Image {
                    image_idx,
                    page_width,
                    page_height,
                    margin,
                } => {
                    let img = &self.images[image_idx];
                    let img_xobj_id = match embedded_image_ids.get(&image_idx) {
                        Some(&id) => id,
                        None => {
                            let id = builder.try_embed_image_xobject(img)?;
                            embedded_image_ids.insert(image_idx, id);
                            id
                        }
                    };
                    build_image_page_into(
                        &mut builder,
                        pid,
                        pages_id,
                        img_xobj_id,
                        img.width,
                        img.height,
                        page_width,
                        page_height,
                        margin,
                        slot.rotation_delta,
                        slot.crop_override,
                    )?;
                }
                PageOrigin::Replaced {
                    visual_source_idx,
                    visual_page_idx,
                    annot_source,
                } => {
                    copiers[visual_source_idx].import_page_into(
                        visual_page_idx,
                        pid,
                        pages_id,
                        None,
                        false,
                        &mut builder,
                    )?;
                    if let Some((annot_src_idx, annot_page_idx)) = annot_source {
                        let pre = Some(&preallocated_annots_per_src[annot_src_idx]);
                        let preserved = copy_page_annots_compact(
                            self.sources[annot_src_idx].raw_pdf(),
                            annot_page_idx,
                            &mut copiers[annot_src_idx],
                            pid,
                            pre,
                            &mut builder,
                        )?;
                        if !preserved.is_empty() {
                            if let Some(p_obj) = builder.get_object_mut(pid) {
                                p_obj.dict_set(b"Annots", PdfVal::Array(preserved));
                            }
                        }
                    }
                    apply_slot_overrides(&mut builder, pid, slot);
                }
            }
        }

        // Resolve named destinations on annotations imported from secondary sources (`source_idx > 0`)
        // against their OWN source's `/Dests` and `/Names /Dests` BEFORE base-catalog cleanup so
        // they never accidentally alias base-document names or get dropped when valid.
        for (slot_idx, slot) in self.current.pages.iter().enumerate() {
            let annot_src = match slot.origin {
                PageOrigin::SourcePage { source_idx, .. } if source_idx > 0 => Some(source_idx),
                PageOrigin::Replaced {
                    annot_source: Some((asrc, _)),
                    ..
                } if asrc > 0 => Some(asrc),
                _ => None,
            };
            if let Some(src_idx) = annot_src {
                resolve_secondary_named_dests_on_page(
                    self.sources[src_idx].raw_pdf(),
                    &mut copiers[src_idx],
                    slot_page_ids[slot_idx],
                    &mut builder,
                    self.limits.max_depth,
                )?;
            }
        }

        self.write_links(&mut builder, slot_page_ids.iter().map(|&id| (id, 0)), None)?;
        // Apply any non-destructive overlay layers (Headers/Footers, Watermarks, Bates) as Form XObjects + OCGs.
        let mut created_ocgs: Vec<CreatedOcg> = Vec::new();
        if !self.current.overlays.is_empty() {
            apply_overlays_to_builder(
                &mut builder,
                &slot_page_ids,
                &self.current.overlays,
                &mut created_ocgs,
                None,
                self.limits,
            )?;
        }

        // Write `/Pages` root node.
        let kids: Vec<PdfVal> = slot_page_ids.iter().map(|&id| PdfVal::obj_ref(id)).collect();
        builder.set_object(
            pages_id,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(kids)),
                (b"Count".to_vec(), PdfVal::Int(slot_page_ids.len() as i64)),
            ]),
        );

        // Preserve catalog entries from base document (`/AcroForm`, `/Metadata`, `/ViewerPreferences`,
        // `/Lang`, `/OCProperties`, etc.) without dropping existing OCGs!
        let mut catalog = if let Some(base_cat) = base_xref.get::<HDict<'_>>(base_xref.root_id()) {
            copiers[0].convert_dict(
                &base_cat,
                &mut builder,
                0,
                &[b"Pages", b"Outlines", b"PageLabels"],
            )?
        } else {
            PdfVal::Dict(Vec::new())
        };
        catalog.dict_set(b"Type", PdfVal::name(b"Catalog"));
        catalog.dict_set(b"Pages", PdfVal::obj_ref(pages_id));

        // Merge `/AcroForm` fields ONLY from secondary sources that actually contributed annotations
        // (never from visual-only replacement sources whose widgets were deliberately excluded).
        merge_secondary_acroforms(
            &self.sources,
            &annot_contributing_srcs,
            &mut copiers,
            &mut catalog,
            &mut builder,
            self.limits.max_depth,
        )?;

        // Semantically clean deleted-page destinations (`/Dest`, `/A /GoTo`, `/OpenAction`,
        // `/Dests`, `/Names /Dests`) and recursively prune indirect/direct `/AcroForm /Fields` & `/Kids`.
        let surviving_dst_pages: HashSet<u32> = slot_page_ids.iter().copied().collect();
        let empty_deleted: HashSet<u32> = HashSet::new();
        clean_deleted_page_refs_and_acroform(
            &mut builder,
            &slot_page_ids,
            &mut catalog,
            &surviving_dst_pages,
            &empty_deleted,
            None,
            None,
            self.limits.max_depth,
        )?;
        crate::left_out::clean(
            &mut builder,
            &mut catalog,
            &surviving_dst_pages,
            copiers[0].is_partial(),
            self.limits.max_depth,
        );
        let mut dup_annots = Vec::new();
        for copier in &mut copiers {
            dup_annots.extend(copier.take_duplicated_annots());
        }
        if !dup_annots.is_empty() {
            register_duplicated_acroform_widgets(
                &mut builder,
                &mut catalog,
                &dup_annots,
                self.limits.max_depth,
            )?;
        }

        // Rebuild `/Outlines` preserving hierarchy, destinationless headers, external actions,
        // and explicit view parameters (`/XYZ`, `/FitH`, etc.), copying indirect action objects
        // through `copiers[0]` so cross-document / compact object IDs are always remapped.
        let mut outline_forest = remapped_outline_forest(
            &self.sources[0],
            &base_src_id_to_dst_ref,
            &base_idx_to_dst_ref,
            true,
            self.current.bookmarks.is_some(),
            Some((&mut copiers[0], &mut builder)),
            self.limits,
        )?;
        if let Some(entries) = &self.current.bookmarks {
            let slots = self.current.pages.iter().map(|s| s.slot_id);
            let pages: HashMap<u64, u32> = slots.zip(slot_page_ids.iter().copied()).collect();
            outline_forest = crate::bookmarks::arrange(outline_forest, entries, |slot| {
                pages.get(&slot).map(|id| (*id, 0))
            });
        }
        if !self.current.added_bookmarks.is_empty() {
            let slot_to_page_id: HashMap<u64, u32> = self
                .current
                .pages
                .iter()
                .zip(slot_page_ids.iter().copied())
                .map(|(s, pid)| (s.slot_id, pid))
                .collect();
            for (title, sid) in &self.current.added_bookmarks {
                if let Some(&pid) = slot_to_page_id.get(sid) {
                    outline_forest.push(OutlineTreeNode {
                        id: None,
                        title: PdfVal::text_str(title),
                        dest: Some(PdfVal::Array(vec![
                            PdfVal::obj_ref(pid),
                            PdfVal::name(b"Fit"),
                        ])),
                        action: None,
                        color: None,
                        flags: None,
                        closed: false,
                        children: Vec::new(),
                    });
                }
            }
        }
        if let Some(outlines_id) = write_outline_forest(&mut builder, &outline_forest)? {
            catalog.dict_set(b"Outlines", PdfVal::obj_ref(outlines_id));
        }

        // Write `/PageLabels` according to tri-state patch.
        match &self.current.page_labels {
            PageLabelsPatch::Unchanged(labels) | PageLabelsPatch::Replace(labels) => {
                if !labels.is_empty() {
                    let labels_id =
                        builder.try_add_object(build_page_labels_dict(labels, slot_page_ids.len()))?;
                    catalog.dict_set(b"PageLabels", PdfVal::obj_ref(labels_id));
                }
            }
            PageLabelsPatch::Remove => {}
        }

        // Merge newly created overlay OCGs into any existing `/OCProperties` (preserving existing OCGs!).
        if !created_ocgs.is_empty() {
            let existing_ocp = catalog.dict_remove(b"OCProperties");
            let merged_ocp = merge_oc_properties(
                existing_ocp,
                &created_ocgs,
                &mut builder,
                None,
                self.limits.max_depth,
            )?;
            catalog.dict_set(b"OCProperties", merged_ocp);
        }

        crate::layers::keep(&mut builder, &mut catalog, None, self.limits.max_depth)?;
        builder.set_object(catalog_id, catalog);
        builder.set_catalog_id(catalog_id);

        // Preserve `/Info` dictionary using structured trailer inspection (preserving nonzero gen).
        if let Ok(base_info) = inspect_pdf_base_xref(base_pdf, self.limits) {
            if let Some(info_oid) = base_info.info_ref {
                if let Some(info_dict) = base_xref.get::<HDict<'_>>(info_oid) {
                    let copied_info = copiers[0].convert_dict(&info_dict, &mut builder, 0, &[])?;
                    let new_info_id = builder.try_add_object(copied_info)?;
                    builder.set_info_id(Some(new_info_id));
                }
            }
        }

        if let Some(fields) = &self.current.properties {
            let info = builder
                .info_id()
                .and_then(|id| builder.get_object(id))
                .cloned();
            let id = self.write_properties(&mut builder, catalog_id, info, fields)?;
            builder.set_info_id(Some(id));
        }
        if self.current.structural_edit {
            crate::overlay::contents::refresh(&mut builder, &slot_page_ids)?;
        }
        Ok(builder)
    }

    /// `change` has a look at what is added.
    fn build_incremental(
        &self,
        change: &mut dyn FnMut(&mut PdfBuilder) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let base_doc = &self.sources[0];
        let is_encrypted = base_doc.security_report().encryption.encrypted;
        if is_encrypted {
            return Err(Error::EncryptionUnsupported(
                "incremental save is not supported on encrypted PDFs; use compact save with allow_decrypt"
                    .to_string(),
            ));
        }

        let base_pdf = base_doc.raw_pdf();
        let base_xref = base_pdf.xref();
        let base_info = inspect_pdf_base_xref(base_pdf, self.limits)?;
        let root_oid = base_xref.root_id();
        let root_gen = match base_info.obj_gens.get(&root_oid.obj_number).copied() {
            Some(g) => g,
            None => checked_pdf_gen(root_oid.gen_number)?,
        };
        let root_ref = (root_oid.obj_number, root_gen);
        let mut info_ref = match base_info.info_ref {
            Some(r) => Some((r.obj_number, checked_pdf_gen(r.gen_number)?)),
            None => None,
        };

        let mut builder = PdfBuilder::try_with_start_after(base_info.max_obj_id)?;
        let mut updates: BTreeMap<u32, PdfVal> = BTreeMap::new();
        let mut extra_copiers: HashMap<usize, PdfCopier<'_>> = HashMap::new();
        let mut extra_preallocated_annots: HashMap<usize, HashMap<ObjectIdentifier, u32>> =
            HashMap::new();
        let mut extra_taken: HashMap<usize, HashSet<usize>> = HashMap::new();
        let mut embedded_image_ids: HashMap<usize, u32> = HashMap::new();

        let needs_new_pages_tree = self.current.structural_edit;
        let new_pages_id = if needs_new_pages_tree {
            builder.try_alloc_id()?
        } else {
            0
        };

        // Preallocate destination page refs & cross-document page/annotation mappings BEFORE
        // importing any page dictionaries so cross-document forward links resolve cleanly to the
        // actual destination page tree and excluded secondary pages are pruned.
        let mut planned_slot_refs: Vec<(u32, u16)> = Vec::with_capacity(self.current.pages.len());
        for slot in &self.current.pages {
            let (pid, pgen) = match slot.origin {
                PageOrigin::SourcePage { source_idx: 0, page_idx } => {
                    let raw_page = &base_pdf.pages()[page_idx];
                    match raw_page.raw().obj_id() {
                        Some(o) => {
                            let g = match base_info.obj_gens.get(&o.obj_number).copied() {
                                Some(g) => g,
                                None => checked_pdf_gen(o.gen_number)?,
                            };
                            (o.obj_number, g)
                        }
                        None => (builder.try_alloc_id()?, 0),
                    }
                }
                PageOrigin::SourcePage { source_idx, page_idx } => {
                    let pid = builder.try_alloc_id()?;
                    let copier = extra_copiers.entry(source_idx).or_insert_with(|| {
                        let mut c = PdfCopier::new(self.sources[source_idx].raw_pdf(), self.limits);
                        c.mark_source_pages_tree_pruned();
                        c
                    });
                    if let Some(raw_page) = self.sources[source_idx].raw_pdf().pages().get(page_idx)
                    {
                        if let Some(src_oid) = raw_page.raw().obj_id() {
                            extra_taken.entry(source_idx).or_default().insert(page_idx);
                            if copier.mapped_id(src_oid).is_none() {
                                copier.seed_mapping(src_oid, pid);
                            }
                        }
                        let pre = extra_preallocated_annots.entry(source_idx).or_default();
                        if let Some(annots_arr) = raw_page.raw().get::<HArray<'_>>(b"Annots") {
                            for elem in annots_arr.raw_iter() {
                                if let MaybeRef::Ref(r) = elem {
                                    let aid: ObjectIdentifier = r.into();
                                    if let std::collections::hash_map::Entry::Vacant(e) =
                                        pre.entry(aid)
                                    {
                                        let new_aid = builder.try_alloc_id()?;
                                        e.insert(new_aid);
                                        copier.seed_mapping(aid, new_aid);
                                    }
                                }
                            }
                        }
                    }
                    (pid, 0)
                }
                PageOrigin::Replaced {
                    visual_source_idx,
                    visual_page_idx,
                    annot_source,
                } => {
                    let (pid, pgen) = match slot
                        .base_page_index
                        .and_then(|bi| base_pdf.pages().get(bi))
                        .and_then(|rp| rp.raw().obj_id())
                    {
                        Some(orig_oid) => {
                            let g = match base_info.obj_gens.get(&orig_oid.obj_number).copied() {
                                Some(g) => g,
                                None => checked_pdf_gen(orig_oid.gen_number)?,
                            };
                            (orig_oid.obj_number, g)
                        }
                        None => (builder.try_alloc_id()?, 0),
                    };
                    if visual_source_idx > 0 {
                        let copier = extra_copiers.entry(visual_source_idx).or_insert_with(|| {
                            let mut c = PdfCopier::new(
                                self.sources[visual_source_idx].raw_pdf(),
                                self.limits,
                            );
                            c.mark_source_pages_tree_pruned();
                            c
                        });
                        if let Some(raw_page) = self.sources[visual_source_idx]
                            .raw_pdf()
                            .pages()
                            .get(visual_page_idx)
                        {
                            if let Some(src_oid) = raw_page.raw().obj_id() {
                                extra_taken.entry(visual_source_idx).or_default().insert(visual_page_idx);
                                if copier.mapped_id(src_oid).is_none() {
                                    copier.seed_mapping(src_oid, pid);
                                }
                            }
                        }
                    }
                    if let Some((asrc, apage)) = annot_source {
                        if asrc > 0 {
                            let acopier = extra_copiers.entry(asrc).or_insert_with(|| {
                                let mut c =
                                    PdfCopier::new(self.sources[asrc].raw_pdf(), self.limits);
                                c.mark_source_pages_tree_pruned();
                                c
                            });
                            if let Some(raw_page) =
                                self.sources[asrc].raw_pdf().pages().get(apage)
                            {
                                if let Some(src_oid) = raw_page.raw().obj_id() {
                                    extra_taken.entry(asrc).or_default().insert(apage);
                                    if acopier.mapped_id(src_oid).is_none() {
                                        acopier.seed_mapping(src_oid, pid);
                                    }
                                }
                                let pre = extra_preallocated_annots.entry(asrc).or_default();
                                if let Some(annots_arr) =
                                    raw_page.raw().get::<HArray<'_>>(b"Annots")
                                {
                                    for elem in annots_arr.raw_iter() {
                                        if let MaybeRef::Ref(r) = elem {
                                            let aid: ObjectIdentifier = r.into();
                                            if let std::collections::hash_map::Entry::Vacant(e) =
                                                pre.entry(aid)
                                            {
                                                let new_aid = builder.try_alloc_id()?;
                                                e.insert(new_aid);
                                                acopier.seed_mapping(aid, new_aid);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    (pid, pgen)
                }
                PageOrigin::Blank { .. } | PageOrigin::Image { .. } => {
                    (builder.try_alloc_id()?, 0)
                }
            };
            planned_slot_refs.push((pid, pgen));
        }
        // Prune excluded pages/annots for every secondary source used in incremental updates.
        let none = HashMap::new();
        for (src_idx, copier) in &mut extra_copiers {
            let pages = extra_taken.get(src_idx).cloned().unwrap_or_default();
            let annots = extra_preallocated_annots.get(src_idx).unwrap_or(&none);
            copier.leave_rest(&pages, annots, false);
        }

        let mut page_refs: Vec<(u32, u16)> = Vec::with_capacity(self.current.pages.len());
        let mut page_ids: Vec<u32> = Vec::with_capacity(self.current.pages.len());
        let mut base_src_id_to_dst_ref: HashMap<ObjectIdentifier, (u32, u16)> = HashMap::new();
        let mut base_idx_to_dst_ref: HashMap<usize, (u32, u16)> = HashMap::new();
        let labels_dirty = !matches!(self.current.page_labels, PageLabelsPatch::Unchanged(_));
        let mut catalog_dirty = needs_new_pages_tree
            || labels_dirty
            || !self.current.overlays.is_empty()
            || !self.current.added_bookmarks.is_empty()
            || self.current.bookmarks.is_some();

        for (slot_idx, slot) in self.current.pages.iter().enumerate() {
            let (planned_pid, planned_gen) = planned_slot_refs[slot_idx];
            let (pid, pgen) = match slot.origin {
                PageOrigin::SourcePage { source_idx: 0, page_idx } => {
                    let raw_page = &base_pdf.pages()[page_idx];
                    let (orig_id, orig_gen) = (planned_pid, planned_gen);

                    let modified = self.current.links.contains_key(&slot.slot_id)
                        || slot.rotation_delta != 0
                        || slot.crop_override.is_some()
                        || needs_new_pages_tree
                        || !self.current.overlays.is_empty();

                    if modified {
                        let mut dict = convert_dict_preserving_refs(
                            raw_page.raw(),
                            self.limits.max_depth,
                            &[],
                        )?;
                        // Materialize ALL inheritable attributes (`/MediaBox`, `/CropBox`, `/Rotate`,
                        // `/Resources`) when reparenting or applying overlays so nothing disappears!
                        if needs_new_pages_tree || !self.current.overlays.is_empty() {
                            materialize_inherited_page_attrs_preserving(
                                base_xref,
                                raw_page,
                                &mut dict,
                                self.limits.max_depth,
                            )?;
                        }
                        if needs_new_pages_tree {
                            dict.dict_set(b"Parent", PdfVal::obj_ref(new_pages_id));
                        }
                        if slot.rotation_delta != 0 {
                            let base_rot = match raw_page.rotation() {
                                Rotation::None => 0i64,
                                Rotation::Horizontal => 90,
                                Rotation::Flipped => 180,
                                Rotation::FlippedHorizontal => 270,
                            };
                            let eff = (base_rot + i64::from(slot.rotation_delta)).rem_euclid(360);
                            dict.dict_set(b"Rotate", PdfVal::Int(eff));
                        }
                        if let Some(crop) = slot.crop_override {
                            dict.dict_set(b"CropBox", crop.to_pdf_val());
                        }
                        builder.set_object_with_gen(orig_id, orig_gen, dict);
                    }
                    (orig_id, orig_gen)
                }
                PageOrigin::SourcePage { source_idx, page_idx } => {
                    let copier = extra_copiers.get_mut(&source_idx).unwrap();
                    let pre = extra_preallocated_annots.get(&source_idx);
                    copier.import_page_into(
                        page_idx,
                        planned_pid,
                        new_pages_id,
                        pre,
                        true,
                        &mut builder,
                    )?;
                    apply_slot_overrides(&mut builder, planned_pid, slot);
                    (planned_pid, 0)
                }
                PageOrigin::Blank { width, height } => {
                    let mut dict = vec![
                        (b"Type".to_vec(), PdfVal::name(b"Page")),
                        (b"Parent".to_vec(), PdfVal::obj_ref(new_pages_id)),
                        (
                            b"MediaBox".to_vec(),
                            PdfVal::rect(0.0, 0.0, f64::from(width), f64::from(height)),
                        ),
                        (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
                    ];
                    if slot.rotation_delta != 0 {
                        dict.push((b"Rotate".to_vec(), PdfVal::Int(i64::from(slot.rotation_delta))));
                    }
                    if let Some(crop) = slot.crop_override {
                        dict.push((b"CropBox".to_vec(), crop.to_pdf_val()));
                    }
                    builder.set_object(planned_pid, PdfVal::Dict(dict));
                    (planned_pid, 0)
                }
                PageOrigin::Image {
                    image_idx,
                    page_width,
                    page_height,
                    margin,
                } => {
                    let img = &self.images[image_idx];
                    let img_xobj_id = match embedded_image_ids.get(&image_idx) {
                        Some(&id) => id,
                        None => {
                            let id = builder.try_embed_image_xobject(img)?;
                            embedded_image_ids.insert(image_idx, id);
                            id
                        }
                    };
                    build_image_page_into(
                        &mut builder,
                        planned_pid,
                        new_pages_id,
                        img_xobj_id,
                        img.width,
                        img.height,
                        page_width,
                        page_height,
                        margin,
                        slot.rotation_delta,
                        slot.crop_override,
                    )?;
                    (planned_pid, 0)
                }
                PageOrigin::Replaced {
                    visual_source_idx,
                    visual_page_idx,
                    annot_source,
                } => {
                    let (pid, pgen) = (planned_pid, planned_gen);
                    let copier = extra_copiers.entry(visual_source_idx).or_insert_with(|| {
                        let mut c =
                            PdfCopier::new(self.sources[visual_source_idx].raw_pdf(), self.limits);
                        c.mark_source_pages_tree_pruned();
                        c
                    });
                    copier.import_page_into(
                        visual_page_idx,
                        pid,
                        new_pages_id,
                        None,
                        false,
                        &mut builder,
                    )?;
                    if let Some((annot_src_idx, annot_page_idx)) = annot_source {
                        let preserved = if annot_src_idx == 0 {
                            copy_base_annots_incremental(
                                base_pdf,
                                annot_page_idx,
                                (pid, pgen),
                                &base_info.obj_gens,
                                self.limits.max_depth,
                                &mut builder,
                            )?
                        } else {
                            let acopier = extra_copiers.entry(annot_src_idx).or_insert_with(|| {
                                let mut c = PdfCopier::new(
                                    self.sources[annot_src_idx].raw_pdf(),
                                    self.limits,
                                );
                                c.mark_source_pages_tree_pruned();
                                c
                            });
                            let pre = extra_preallocated_annots.get(&annot_src_idx);
                            copy_page_annots_compact(
                                self.sources[annot_src_idx].raw_pdf(),
                                annot_page_idx,
                                acopier,
                                pid,
                                pre,
                                &mut builder,
                            )?
                        };
                        if !preserved.is_empty() {
                            if let Some(p_obj) = builder.get_object_mut(pid) {
                                p_obj.dict_set(b"Annots", PdfVal::Array(preserved));
                            }
                        }
                    }
                    apply_slot_overrides(&mut builder, pid, slot);
                    if pgen != 0 {
                        if let Some(p_obj) = builder.get_object(pid).cloned() {
                            builder.set_object_with_gen(pid, pgen, p_obj);
                        }
                    }
                    (pid, pgen)
                }
            };

            if let Some(base_i) = slot.base_page_index {
                base_idx_to_dst_ref.entry(base_i).or_insert((pid, pgen));
                if let Some(base_raw_page) = base_pdf.pages().get(base_i) {
                    if let Some(src_oid) = base_raw_page.raw().obj_id() {
                        base_src_id_to_dst_ref.entry(src_oid).or_insert((pid, pgen));
                    }
                }
            }
            page_refs.push((pid, pgen));
            page_ids.push(pid);
        }

        // Resolve named destinations on annotations imported from secondary sources (`source_idx > 0`)
        // against their OWN source's `/Dests` and `/Names /Dests` BEFORE base-catalog cleanup.
        for (slot_idx, slot) in self.current.pages.iter().enumerate() {
            let annot_src = match slot.origin {
                PageOrigin::SourcePage { source_idx, .. } if source_idx > 0 => Some(source_idx),
                PageOrigin::Replaced {
                    annot_source: Some((asrc, _)),
                    ..
                } if asrc > 0 => Some(asrc),
                _ => None,
            };
            if let Some(src_idx) = annot_src {
                if let Some(copier) = extra_copiers.get_mut(&src_idx) {
                    resolve_secondary_named_dests_on_page(
                        self.sources[src_idx].raw_pdf(),
                        copier,
                        page_ids[slot_idx],
                        &mut builder,
                        self.limits.max_depth,
                    )?;
                }
            }
        }

        self.write_links(&mut builder, page_refs.iter().copied(), Some(base_xref))?;
        let mut created_ocgs: Vec<CreatedOcg> = Vec::new();
        if !self.current.overlays.is_empty() {
            apply_overlays_to_builder(
                &mut builder,
                &page_ids,
                &self.current.overlays,
                &mut created_ocgs,
                Some(base_xref),
                self.limits,
            )?;
        }

        if needs_new_pages_tree {
            let kids: Vec<PdfVal> = page_refs
                .iter()
                .map(|&(id, gen)| PdfVal::Ref(id, gen))
                .collect();
            builder.set_object(
                new_pages_id,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Pages")),
                    (b"Kids".to_vec(), PdfVal::Array(kids)),
                    (b"Count".to_vec(), PdfVal::Int(page_refs.len() as i64)),
                ]),
            );
            catalog_dirty = true;
        }

        catalog_dirty |= !builder.layers().is_empty() || self.current.properties.is_some();
        if catalog_dirty {
            let mut catalog = if let Some(base_cat) = base_xref.get::<HDict<'_>>(root_oid) {
                convert_dict_preserving_refs(&base_cat, self.limits.max_depth, &[])?
            } else {
                PdfVal::Dict(vec![(b"Type".to_vec(), PdfVal::name(b"Catalog"))])
            };
            if needs_new_pages_tree || self.current.bookmarks.is_some() {
                let mut outline_forest = remapped_outline_forest(
                    base_doc,
                    &base_src_id_to_dst_ref,
                    &base_idx_to_dst_ref,
                    true,
                    self.current.bookmarks.is_some(),
                    None,
                    self.limits,
                )?;
                if let Some(entries) = &self.current.bookmarks {
                    let slots = self.current.pages.iter().map(|s| s.slot_id);
                    let pages: HashMap<u64, (u32, u16)> =
                        slots.zip(page_refs.iter().copied()).collect();
                    outline_forest = crate::bookmarks::arrange(outline_forest, entries, |slot| {
                        pages.get(&slot).copied()
                    });
                }
                if !self.current.added_bookmarks.is_empty() {
                    let slot_to_page_ref: HashMap<u64, (u32, u16)> = self
                        .current
                        .pages
                        .iter()
                        .zip(page_refs.iter().copied())
                        .map(|(s, pr)| (s.slot_id, pr))
                        .collect();
                    for (title, sid) in &self.current.added_bookmarks {
                        if let Some(&(pid, pgen)) = slot_to_page_ref.get(sid) {
                            outline_forest.push(OutlineTreeNode {
                                id: None,
                                title: PdfVal::text_str(title),
                                dest: Some(PdfVal::Array(vec![
                                    PdfVal::Ref(pid, pgen),
                                    PdfVal::name(b"Fit"),
                                ])),
                                action: None,
                                color: None,
                                flags: None,
                                closed: false,
                                children: Vec::new(),
                            });
                        }
                    }
                }
                if let Some(outlines_id) = write_outline_forest(&mut builder, &outline_forest)? {
                    catalog.dict_set(b"Outlines", PdfVal::obj_ref(outlines_id));
                } else {
                    catalog.dict_remove(b"Outlines");
                }
            }
            if needs_new_pages_tree {
                catalog.dict_set(b"Pages", PdfVal::obj_ref(new_pages_id));

                // If any base pages were deleted, clean dangling destinations & AcroForm widgets
                // pointing to deleted base pages incrementally too!
                let surviving_dst_pages: HashSet<u32> = page_ids.iter().copied().collect();
                let mut deleted_annot_ids: HashSet<u32> = HashSet::new();
                let mut any_base_deleted = false;
                for raw_page in base_pdf.pages().iter() {
                    if let Some(src_oid) = raw_page.raw().obj_id() {
                        if !base_src_id_to_dst_ref.contains_key(&src_oid) {
                            any_base_deleted = true;
                            if let Some(annots_arr) = raw_page.raw().get::<HArray<'_>>(b"Annots") {
                                for elem in annots_arr.raw_iter() {
                                    if let MaybeRef::Ref(r) = elem {
                                        deleted_annot_ids.insert(r.obj_number);
                                    }
                                }
                            }
                        }
                    }
                }
                if any_base_deleted || !extra_copiers.is_empty() {
                    clean_deleted_page_refs_and_acroform(
                        &mut builder,
                        &page_ids,
                        &mut catalog,
                        &surviving_dst_pages,
                        &deleted_annot_ids,
                        Some(base_xref),
                        Some(&base_info.obj_gens),
                        self.limits.max_depth,
                    )?;
                }
                if any_base_deleted {
                    drop_second_values(
                        &mut builder,
                        &mut catalog,
                        base_xref,
                        &base_info.obj_gens,
                        self.limits.max_depth,
                    )?;
                }
            }
            match &self.current.page_labels {
                PageLabelsPatch::Unchanged(_) => {}
                PageLabelsPatch::Replace(labels) => {
                    let lid =
                        builder.try_add_object(build_page_labels_dict(labels, page_ids.len()))?;
                    catalog.dict_set(b"PageLabels", PdfVal::obj_ref(lid));
                }
                PageLabelsPatch::Remove => {
                    catalog.dict_remove(b"PageLabels");
                }
            }
            if !created_ocgs.is_empty() {
                let existing_ocp = catalog.dict_remove(b"OCProperties");
                let merged_ocp = merge_oc_properties(
                    existing_ocp,
                    &created_ocgs,
                    &mut builder,
                    Some(base_xref),
                    self.limits.max_depth,
                )?;
                catalog.dict_set(b"OCProperties", merged_ocp);
            }
            crate::layers::keep(
                &mut builder,
                &mut catalog,
                Some(base_xref),
                self.limits.max_depth,
            )?;
            builder.set_object_with_gen(root_ref.0, root_ref.1, catalog);
        }

        if let Some(fields) = &self.current.properties {
            let info = base_info
                .info_ref
                .and_then(|r| base_xref.get::<HDict<'_>>(r))
                .map(|dict| convert_dict_preserving_refs(&dict, self.limits.max_depth, &[]))
                .transpose()?;
            info_ref = Some((
                self.write_properties(&mut builder, root_ref.0, info, fields)?,
                0,
            ));
        }
        if needs_new_pages_tree {
            crate::overlay::contents::refresh(&mut builder, &page_ids)?;
        }
        change(&mut builder)?;
        for (&id, val) in builder.objects() {
            updates.insert(id, val.clone());
        }

        if updates.is_empty() {
            // No modifications at all — return verbatim bytes!
            return Ok(self.base_bytes.to_vec());
        }

        let mut obj_gens = base_info.obj_gens;
        for (&id, &gen) in builder.generations() {
            obj_gens.insert(id, gen);
        }

        write_incremental_update(
            &self.base_bytes,
            false,
            &updates,
            &obj_gens,
            root_ref,
            info_ref,
            base_info.max_obj_id,
            base_info.startxref_offset,
            base_info.uses_xref_stream,
        )
    }
}

/// Take the second copy of all values (`/XFA`) out of a form that lost pages. It has the values of
/// the deleted ones too, and a later compact save could not tell.
fn drop_second_values(
    builder: &mut PdfBuilder,
    catalog: &mut PdfVal,
    base_xref: &XRef,
    base_gens: &HashMap<u32, u16>,
    max_depth: usize,
) -> Result<()> {
    let Some(form) = catalog.dict_get(b"AcroForm").cloned() else {
        return Ok(());
    };
    let Some((id, mut form)) = resolve_pdf_val(builder, Some(base_xref), &form, max_depth)? else {
        return Ok(());
    };
    if form.dict_remove(b"XFA").is_none() {
        return Ok(());
    }
    catalog.dict_remove(b"NeedsRendering");
    match id {
        Some((id, gen)) => {
            let gen = base_gens.get(&id).copied().unwrap_or(gen);
            builder.set_object_with_gen(id, gen, form);
        }
        None => catalog.dict_set(b"AcroForm", form),
    }
    Ok(())
}

/// Materialize all four ISO 32000-1 Table 30 inheritable page attributes (`/MediaBox`, `/CropBox`,
/// `/Rotate`, `/Resources`) onto `dict` preserving indirect base references.
fn materialize_inherited_page_attrs_preserving(
    xref: &XRef,
    raw_page: &hayro_syntax::page::Page<'_>,
    dict: &mut PdfVal,
    max_depth: usize,
) -> Result<()> {
    let raw_dict = raw_page.raw();
    if dict.dict_get(b"MediaBox").is_none() {
        if let Some(inherited) = find_inherited_entry(xref, raw_dict, b"MediaBox", max_depth) {
            dict.dict_set(b"MediaBox", convert_maybe_ref_preserving(inherited, 1, max_depth)?);
        } else {
            let mb = raw_page.media_box();
            dict.dict_set(b"MediaBox", PdfVal::rect(mb.x0, mb.y0, mb.x1, mb.y1));
        }
    }
    if dict.dict_get(b"CropBox").is_none() {
        if let Some(inherited) = find_inherited_entry(xref, raw_dict, b"CropBox", max_depth) {
            dict.dict_set(b"CropBox", convert_maybe_ref_preserving(inherited, 1, max_depth)?);
        }
    }
    if dict.dict_get(b"Rotate").is_none() {
        if let Some(inherited) = find_inherited_entry(xref, raw_dict, b"Rotate", max_depth) {
            dict.dict_set(b"Rotate", convert_maybe_ref_preserving(inherited, 1, max_depth)?);
        }
    }
    if dict.dict_get(b"Resources").is_none() {
        if let Some(inherited) = find_inherited_entry(xref, raw_dict, b"Resources", max_depth) {
            dict.dict_set(b"Resources", convert_maybe_ref_preserving(inherited, 1, max_depth)?);
        } else {
            dict.dict_set(b"Resources", PdfVal::Dict(Vec::new()));
        }
    }
    Ok(())
}

/// Shared compact-mode annotation copy helper for `PageOrigin::Replaced` (preserves both indirect
/// and direct annotation dicts, rewrites `/P`, and reuses preallocated IDs when provided).
fn copy_page_annots_compact(
    src_pdf: &Pdf,
    annot_page_idx: usize,
    copier: &mut PdfCopier<'_>,
    target_page_id: u32,
    preallocated: Option<&HashMap<ObjectIdentifier, u32>>,
    builder: &mut PdfBuilder,
) -> Result<Vec<PdfVal>> {
    let orig_raw = src_pdf.pages()[annot_page_idx].raw();
    let Some(annots_arr) = orig_raw.get::<HArray<'_>>(b"Annots") else {
        return Ok(Vec::new());
    };
    let mut preserved = Vec::new();
    for elem in annots_arr.raw_iter() {
        let (src_id, maybe_d) = match elem {
            MaybeRef::Ref(r) => {
                let id: ObjectIdentifier = r.into();
                (Some(id), src_pdf.xref().get::<HDict<'_>>(id))
            }
            MaybeRef::NotRef(HObject::Dict(d)) => (None, Some(d)),
            _ => (None, None),
        };
        if let Some(ad) = maybe_d {
            let aid = if let Some(sid) = src_id {
                if let Some(&pre) = preallocated.and_then(|m| m.get(&sid)) {
                    copier.seed_mapping(sid, pre);
                    pre
                } else {
                    let fresh = builder.try_alloc_id()?;
                    if copier.mapped_id(sid).is_none() {
                        copier.seed_mapping(sid, fresh);
                    }
                    fresh
                }
            } else {
                builder.try_alloc_id()?
            };
            let mut converted = copier.convert_dict(&ad, builder, 1, &[b"P"])?;
            converted.dict_set(b"P", PdfVal::obj_ref(target_page_id));
            builder.set_object(aid, converted);
            preserved.push(PdfVal::obj_ref(aid));
        }
    }
    Ok(preserved)
}

/// Incremental-mode annotation preservation for base pages: preserves BOTH indirect and direct
/// annotation dicts, updates indirect base annotations in-place (preserving their generation and
/// keeping `/AcroForm /Fields` connected), and rewrites `/P` to `target_page_ref`.
fn copy_base_annots_incremental(
    base_pdf: &Pdf,
    annot_page_idx: usize,
    target_page_ref: (u32, u16),
    obj_gens: &HashMap<u32, u16>,
    max_depth: usize,
    builder: &mut PdfBuilder,
) -> Result<Vec<PdfVal>> {
    let orig_raw = base_pdf.pages()[annot_page_idx].raw();
    let Some(annots_arr) = orig_raw.get::<HArray<'_>>(b"Annots") else {
        return Ok(Vec::new());
    };
    let mut preserved = Vec::new();
    for elem in annots_arr.raw_iter() {
        match elem {
            MaybeRef::Ref(r) => {
                let oid: ObjectIdentifier = r.into();
                if let Some(ad) = base_pdf.xref().get::<HDict<'_>>(oid) {
                    let mut converted = convert_dict_preserving_refs(&ad, max_depth, &[b"P"])?;
                    converted.dict_set(b"P", PdfVal::Ref(target_page_ref.0, target_page_ref.1));
                    let gen = match obj_gens.get(&oid.obj_number).copied() {
                        Some(g) => g,
                        None => checked_pdf_gen(oid.gen_number)?,
                    };
                    builder.set_object_with_gen(oid.obj_number, gen, converted);
                    preserved.push(PdfVal::Ref(oid.obj_number, gen));
                }
            }
            MaybeRef::NotRef(HObject::Dict(ad)) => {
                let mut converted = convert_dict_preserving_refs(&ad, max_depth, &[b"P"])?;
                converted.dict_set(b"P", PdfVal::Ref(target_page_ref.0, target_page_ref.1));
                let aid = builder.try_add_object(converted)?;
                preserved.push(PdfVal::obj_ref(aid));
            }
            _ => {}
        }
    }
    Ok(preserved)
}

type ResolvedPdfObj = (Option<(u32, u16)>, PdfVal);

/// Resolve a `PdfVal` that may be an indirect reference from either `builder` or `base_xref`.
pub(crate) fn resolve_pdf_val(
    builder: &PdfBuilder,
    base_xref: Option<&XRef>,
    val: &PdfVal,
    max_depth: usize,
) -> Result<Option<ResolvedPdfObj>> {
    match val {
        PdfVal::Ref(id, gen) => {
            if let Some(obj) = builder.get_object(*id) {
                return Ok(Some((Some((*id, builder.object_gen(*id))), obj.clone())));
            }
            if let Some(xref) = base_xref {
                let oid = ObjectIdentifier::new(*id, i32::from(*gen));
                if let Some(raw) = xref.get::<HObject<'_>>(oid) {
                    let converted =
                        convert_maybe_ref_preserving(MaybeRef::NotRef(raw), 0, max_depth)?;
                    return Ok(Some((Some((*id, *gen)), converted)));
                }
            }
            Ok(None)
        }
        other => Ok(Some((None, other.clone()))),
    }
}

/// True if a PDF explicit destination array `[page_ref /Fit ...]` targets a deleted/null page.
fn dest_array_is_dangling(val: &PdfVal, surviving_pages: &HashSet<u32>) -> bool {
    let PdfVal::Array(items) = val else {
        return false;
    };
    match items.first() {
        Some(PdfVal::Null) => true,
        Some(PdfVal::Ref(id, _)) => !surviving_pages.contains(id),
        _ => false,
    }
}

/// True if a PDF destination (explicit array, dictionary-wrapped `/D`, or named destination)
/// targets a deleted/null page or a vanished named destination.
fn dest_target_is_dangling(
    builder: &PdfBuilder,
    base_xref: Option<&XRef>,
    val: &PdfVal,
    surviving_pages: &HashSet<u32>,
    surviving_named_dests: Option<&HashSet<(bool, Vec<u8>)>>,
    max_depth: usize,
) -> Result<bool> {
    let Some((_, resolved)) = resolve_pdf_val(builder, base_xref, val, max_depth)? else {
        return Ok(false);
    };
    match &resolved {
        PdfVal::Array(_) => Ok(dest_array_is_dangling(&resolved, surviving_pages)),
        PdfVal::Dict(_) => {
            let Some(dv) = resolved.dict_get(b"D") else {
                return Ok(false);
            };
            let Some((_, d_res)) = resolve_pdf_val(builder, base_xref, dv, max_depth)? else {
                return Ok(false);
            };
            Ok(dest_array_is_dangling(&d_res, surviving_pages))
        }
        PdfVal::Name(n) => Ok(surviving_named_dests
            .is_some_and(|valid| !valid.contains(&(true, n.clone())))),
        PdfVal::Str(n) => Ok(surviving_named_dests
            .is_some_and(|valid| !valid.contains(&(false, n.clone())))),
        _ => Ok(false),
    }
}

/// Resolve `/S` (direct or indirect) on an action dictionary and return `true` iff it is `/GoTo`.
fn is_goto_action(
    builder: &PdfBuilder,
    base_xref: Option<&XRef>,
    action_dict: &PdfVal,
    max_depth: usize,
) -> Result<bool> {
    let Some(s_raw) = action_dict.dict_get(b"S") else {
        return Ok(false);
    };
    Ok(matches!(
        resolve_pdf_val(builder, base_xref, s_raw, max_depth)?,
        Some((_, PdfVal::Name(n))) if n.as_slice() == b"GoTo"
    ))
}

/// True if an action dictionary (`/S /GoTo` with `/D [...]`, `/D << /D [...] >>`, or named `/D`)
/// targets a deleted/null page or vanished named destination.
fn action_is_dangling_goto(
    builder: &PdfBuilder,
    base_xref: Option<&XRef>,
    action_val: &PdfVal,
    surviving_pages: &HashSet<u32>,
    surviving_named_dests: Option<&HashSet<(bool, Vec<u8>)>>,
    max_depth: usize,
) -> Result<bool> {
    let Some((_, resolved)) = resolve_pdf_val(builder, base_xref, action_val, max_depth)? else {
        return Ok(false);
    };
    if !is_goto_action(builder, base_xref, &resolved, max_depth)? {
        return Ok(false);
    }
    let Some(d_val) = resolved.dict_get(b"D") else {
        return Ok(false);
    };
    dest_target_is_dangling(
        builder,
        base_xref,
        d_val,
        surviving_pages,
        surviving_named_dests,
        max_depth,
    )
}

/// Look up a named destination `name` inside `src_pdf` following ISO 32000-1 §12.3.2.3:
/// - PDF Name destinations (`is_name == true`) resolve ONLY in legacy `/Catalog /Dests`.
/// - PDF String destinations (`is_name == false`) resolve ONLY in `/Catalog /Names /Dests`.
///
/// Converts the target destination array via `copier` (so surviving page refs map to destination
/// page IDs and excluded page refs become `PdfVal::Null`).
fn lookup_and_convert_source_named_dest(
    src_pdf: &Pdf,
    copier: &mut PdfCopier<'_>,
    name: &[u8],
    is_name: bool,
    builder: &mut PdfBuilder,
    max_depth: usize,
) -> Result<Option<PdfVal>> {
    fn walk_name_tree<'a>(
        node: &HDict<'a>,
        name: &[u8],
        depth: usize,
        max_depth: usize,
        visited: &mut HashSet<ObjectIdentifier>,
    ) -> Option<HObject<'a>> {
        if depth >= max_depth {
            return None;
        }
        if let Some(oid) = node.obj_id() {
            if !visited.insert(oid) {
                return None;
            }
        }
        if let Some(names_arr) = node.get::<HArray<'a>>(b"Names") {
            let mut iter = names_arr.iter::<HObject<'a>>();
            while let Some(k) = iter.next() {
                let Some(v) = iter.next() else {
                    break;
                };
                let matches = match k {
                    HObject::String(s) => s.as_bytes() == name,
                    HObject::Name(n) => n.as_ref() == name,
                    _ => false,
                };
                if matches {
                    return Some(v);
                }
            }
        }
        if let Some(kids_arr) = node.get::<HArray<'a>>(b"Kids") {
            for kid in kids_arr.iter::<HDict<'a>>() {
                if let Some(found) = walk_name_tree(&kid, name, depth + 1, max_depth, visited) {
                    return Some(found);
                }
            }
        }
        None
    }

    let Some(cat) = src_pdf.xref().get::<HDict<'_>>(src_pdf.xref().root_id()) else {
        return Ok(None);
    };
    let found = if is_name {
        cat.get::<HDict<'_>>(b"Dests")
            .and_then(|d| d.get::<HObject<'_>>(name))
    } else {
        cat.get::<HDict<'_>>(b"Names")
            .and_then(|names| names.get::<HDict<'_>>(b"Dests"))
            .and_then(|dests_tree| {
                let mut visited = HashSet::new();
                walk_name_tree(&dests_tree, name, 0, max_depth, &mut visited)
            })
    };
    let Some(obj) = found else {
        return Ok(None);
    };
    match obj {
        HObject::Array(arr) => Ok(Some(copier.convert_array(&arr, builder, 0)?)),
        HObject::Dict(d) => {
            if let Some(arr) = d.get::<HArray<'_>>(b"D") {
                Ok(Some(copier.convert_array(&arr, builder, 0)?))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

/// Resolve named `/Dest` and `/A /GoTo /D` annotations on a page imported from a secondary source
/// against that secondary source's own `/Dests` / `/Names /Dests` registry, converting surviving
/// targets into explicit destination arrays and stripping unresolved/dangling ones.
fn resolve_secondary_named_dests_on_page(
    src_pdf: &Pdf,
    copier: &mut PdfCopier<'_>,
    page_id: u32,
    builder: &mut PdfBuilder,
    max_depth: usize,
) -> Result<()> {
    let Some(page_obj) = builder.get_object(page_id).cloned() else {
        return Ok(());
    };
    let Some(annots_val) = page_obj.dict_get(b"Annots").cloned() else {
        return Ok(());
    };
    let Some((annots_ref_info, PdfVal::Array(mut annots_items))) =
        resolve_pdf_val(builder, None, &annots_val, max_depth)?
    else {
        return Ok(());
    };
    let mut annots_changed = false;
    let mut updated_annots = Vec::with_capacity(annots_items.len());
    for item in annots_items.drain(..) {
        if let Some((ref_info, mut adict)) = resolve_pdf_val(builder, None, &item, max_depth)? {
            let mut modified = false;
            if let Some(dest_raw) = adict.dict_get(b"Dest").cloned() {
                let resolved_named = match resolve_pdf_val(builder, None, &dest_raw, max_depth)? {
                    Some((_, PdfVal::Name(name))) => Some((name, true)),
                    Some((_, PdfVal::Str(name))) => Some((name, false)),
                    _ => None,
                };
                if let Some((name, is_name)) = resolved_named {
                    match lookup_and_convert_source_named_dest(
                        src_pdf, copier, &name, is_name, builder, max_depth,
                    )? {
                        Some(PdfVal::Array(arr)) if matches!(arr.first(), Some(PdfVal::Ref(..))) => {
                            adict.dict_set(b"Dest", PdfVal::Array(arr));
                        }
                        _ => {
                            adict.dict_remove(b"Dest");
                        }
                    }
                    modified = true;
                }
            }
            if let Some(a_val) = adict.dict_get(b"A").cloned() {
                if let Some((a_ref, mut a_dict)) =
                    resolve_pdf_val(builder, None, &a_val, max_depth)?
                {
                    if is_goto_action(builder, None, &a_dict, max_depth)? {
                        if let Some(d_raw) = a_dict.dict_get(b"D").cloned() {
                            let resolved_named =
                                match resolve_pdf_val(builder, None, &d_raw, max_depth)? {
                                    Some((_, PdfVal::Name(name))) => Some((name, true)),
                                    Some((_, PdfVal::Str(name))) => Some((name, false)),
                                    _ => None,
                                };
                            if let Some((name, is_name)) = resolved_named {
                                match lookup_and_convert_source_named_dest(
                                    src_pdf, copier, &name, is_name, builder, max_depth,
                                )? {
                                    Some(PdfVal::Array(arr))
                                        if matches!(arr.first(), Some(PdfVal::Ref(..))) =>
                                    {
                                        a_dict.dict_set(b"D", PdfVal::Array(arr));
                                        if let Some((aid, agen)) = a_ref {
                                            builder.set_object_with_gen(aid, agen, a_dict);
                                        } else {
                                            adict.dict_set(b"A", a_dict);
                                            modified = true;
                                        }
                                    }
                                    _ => {
                                        adict.dict_remove(b"A");
                                        modified = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if modified {
                if let Some((aid, agen)) = ref_info {
                    builder.set_object_with_gen(aid, agen, adict);
                    updated_annots.push(item);
                } else {
                    updated_annots.push(adict);
                    annots_changed = true;
                }
            } else {
                updated_annots.push(item);
            }
        } else {
            updated_annots.push(item);
        }
    }
    if annots_changed {
        if let Some((aid, agen)) = annots_ref_info {
            builder.set_object_with_gen(aid, agen, PdfVal::Array(updated_annots));
        } else if let Some(p_obj) = builder.get_object_mut(page_id) {
            p_obj.dict_set(b"Annots", PdfVal::Array(updated_annots));
        }
    }
    Ok(())
}

/// Merge `/AcroForm` fields from any contributing secondary sources (`source_idx > 0`) into the
/// compact output catalog's `/AcroForm` dictionary so imported form widgets remain live even when
/// the base document had no `/AcroForm`.
fn merge_secondary_acroforms(
    sources: &[Arc<Document>],
    annot_contributing_srcs: &[bool],
    copiers: &mut [PdfCopier<'_>],
    catalog: &mut PdfVal,
    builder: &mut PdfBuilder,
    max_depth: usize,
) -> Result<()> {
    for src_idx in 1..sources.len() {
        if !annot_contributing_srcs[src_idx] {
            continue;
        }
        let src_xref = sources[src_idx].raw_pdf().xref();
        let Some(src_cat) = src_xref.get::<HDict<'_>>(src_xref.root_id()) else {
            continue;
        };
        let Some(raw_af) = src_cat.get_raw::<HObject<'_>>(b"AcroForm") else {
            continue;
        };
        let sec_af_val = copiers[src_idx].convert_maybe_ref(raw_af, builder, 1)?;
        if catalog.dict_get(b"AcroForm").is_none() {
            catalog.dict_set(b"AcroForm", sec_af_val);
            continue;
        }
        let Some((_, sec_af_dict)) = resolve_pdf_val(builder, None, &sec_af_val, max_depth)? else {
            continue;
        };
        let Some(sec_fields_val) = sec_af_dict.dict_get(b"Fields").cloned() else {
            continue;
        };
        let Some((_, PdfVal::Array(sec_fields))) =
            resolve_pdf_val(builder, None, &sec_fields_val, max_depth)?
        else {
            continue;
        };
        if sec_fields.is_empty() {
            continue;
        }
        let base_af_val = catalog.dict_get(b"AcroForm").cloned().unwrap();
        if let Some((base_af_ref, mut base_af_dict)) =
            resolve_pdf_val(builder, None, &base_af_val, max_depth)?
        {
            if let Some(bf_val) = base_af_dict.dict_get(b"Fields").cloned() {
                if let Some((bf_ref, PdfVal::Array(mut bf_arr))) =
                    resolve_pdf_val(builder, None, &bf_val, max_depth)?
                {
                    bf_arr.extend(sec_fields);
                    if let Some((fid, fgen)) = bf_ref {
                        builder.set_object_with_gen(fid, fgen, PdfVal::Array(bf_arr));
                    } else {
                        base_af_dict.dict_set(b"Fields", PdfVal::Array(bf_arr));
                        if let Some((afid, afgen)) = base_af_ref {
                            builder.set_object_with_gen(afid, afgen, base_af_dict);
                        } else {
                            catalog.dict_set(b"AcroForm", base_af_dict);
                        }
                    }
                }
            } else {
                base_af_dict.dict_set(b"Fields", PdfVal::Array(sec_fields));
                if let Some((afid, afgen)) = base_af_ref {
                    builder.set_object_with_gen(afid, afgen, base_af_dict);
                } else {
                    catalog.dict_set(b"AcroForm", base_af_dict);
                }
            }
        }
    }
    Ok(())
}

/// Clean dangling destination entries inside a PDF `/Names /Dests` name tree (handling direct AND
/// indirect `/Names` and `/Kids` arrays, direct AND indirect child dicts, indirect destination
/// arrays, and dict-wrapped `/D`), pruning empty child branches, recomputing `/Limits` per
/// ISO 32000-1 Table 36, and collecting all surviving destination names into `surviving_named_dests`.
#[allow(clippy::too_many_arguments)]
fn clean_dests_tree(
    builder: &mut PdfBuilder,
    base_xref: Option<&XRef>,
    base_gens: Option<&HashMap<u32, u16>>,
    val: &mut PdfVal,
    surviving_pages: &HashSet<u32>,
    surviving_named_dests: &mut HashSet<(bool, Vec<u8>)>,
    depth: usize,
    max_depth: usize,
    visited: &mut HashSet<u32>,
) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    if depth >= max_depth {
        return Ok(None);
    }
    let mut min_key: Option<Vec<u8>> = None;
    let mut max_key: Option<Vec<u8>> = None;
    let mut observe_key = |k: &[u8]| {
        if min_key.as_ref().is_none_or(|cur| k < cur.as_slice()) {
            min_key = Some(k.to_vec());
        }
        if max_key.as_ref().is_none_or(|cur| k > cur.as_slice()) {
            max_key = Some(k.to_vec());
        }
    };

    if val.dict_entries_mut().is_some() {
        // 1. Handle `/Names [k1 v1 k2 v2 ...]` name-tree leaf array (direct or indirect).
        if let Some(names_raw) = val.dict_get(b"Names").cloned() {
            if let Some((ref_info, PdfVal::Array(arr))) =
                resolve_pdf_val(builder, base_xref, &names_raw, max_depth)?
            {
                let mut filtered = Vec::with_capacity(arr.len());
                let mut changed = false;
                let mut i = 0usize;
                while i + 1 < arr.len() {
                    let k = &arr[i];
                    let v = &arr[i + 1];
                    let dangling = dest_target_is_dangling(
                        builder,
                        base_xref,
                        v,
                        surviving_pages,
                        None,
                        max_depth,
                    )?;
                    if dangling {
                        changed = true;
                    } else {
                        if let Some((_, PdfVal::Str(name_bytes) | PdfVal::Name(name_bytes))) =
                            resolve_pdf_val(builder, base_xref, k, max_depth)?
                        {
                            surviving_named_dests.insert((false, name_bytes.clone()));
                            observe_key(&name_bytes);
                        }
                        filtered.push(k.clone());
                        filtered.push(v.clone());
                    }
                    i += 2;
                }
                if changed {
                    if filtered.is_empty() {
                        val.dict_remove(b"Names");
                    } else if let Some((oid, mut gen)) = ref_info {
                        if let Some(gens) = base_gens {
                            if let Some(&g) = gens.get(&oid) {
                                gen = g;
                            }
                        }
                        builder.set_object_with_gen(oid, gen, PdfVal::Array(filtered));
                    } else {
                        val.dict_set(b"Names", PdfVal::Array(filtered));
                    }
                }
            }
        }

        // 2. Handle `/Kids [...]` name-tree intermediate nodes (both indirect AND direct child dicts!).
        if let Some(kids_raw) = val.dict_get(b"Kids").cloned() {
            if let Some((kids_ref_info, PdfVal::Array(kid_refs))) =
                resolve_pdf_val(builder, base_xref, &kids_raw, max_depth)?
            {
                let mut kept_kids = Vec::with_capacity(kid_refs.len());
                let mut kids_changed = false;
                for kr in kid_refs {
                    match resolve_pdf_val(builder, base_xref, &kr, max_depth)? {
                        Some((Some((kid_id, mut kid_gen)), mut kid_obj)) => {
                            if visited.insert(kid_id) {
                                if let Some((kmin, kmax)) = clean_dests_tree(
                                    builder,
                                    base_xref,
                                    base_gens,
                                    &mut kid_obj,
                                    surviving_pages,
                                    surviving_named_dests,
                                    depth + 1,
                                    max_depth,
                                    visited,
                                )? {
                                    observe_key(&kmin);
                                    observe_key(&kmax);
                                    if let Some(gens) = base_gens {
                                        if let Some(&g) = gens.get(&kid_id) {
                                            kid_gen = g;
                                        }
                                    }
                                    builder.set_object_with_gen(kid_id, kid_gen, kid_obj);
                                    kept_kids.push(kr);
                                } else {
                                    kids_changed = true;
                                }
                            }
                        }
                        Some((None, mut kid_obj)) => {
                            if let Some((kmin, kmax)) = clean_dests_tree(
                                builder,
                                base_xref,
                                base_gens,
                                &mut kid_obj,
                                surviving_pages,
                                surviving_named_dests,
                                depth + 1,
                                max_depth,
                                visited,
                            )? {
                                observe_key(&kmin);
                                observe_key(&kmax);
                                kept_kids.push(kid_obj);
                                kids_changed = true;
                            } else {
                                kids_changed = true;
                            }
                        }
                        None => {
                            kids_changed = true;
                        }
                    }
                }
                if kids_changed {
                    if kept_kids.is_empty() {
                        val.dict_remove(b"Kids");
                    } else if let Some((oid, mut gen)) = kids_ref_info {
                        if let Some(gens) = base_gens {
                            if let Some(&g) = gens.get(&oid) {
                                gen = g;
                            }
                        }
                        builder.set_object_with_gen(oid, gen, PdfVal::Array(kept_kids));
                    } else {
                        val.dict_set(b"Kids", PdfVal::Array(kept_kids));
                    }
                }
            }
        }

        // 3. Recompute `/Limits` per ISO 32000-1 Table 36 (non-root non-empty nodes get exact
        //    `[min, max]`; root nodes and empty nodes carry no `/Limits`).
        if depth > 0 {
            if let (Some(lo), Some(hi)) = (&min_key, &max_key) {
                val.dict_set(
                    b"Limits",
                    PdfVal::Array(vec![PdfVal::Str(lo.clone()), PdfVal::Str(hi.clone())]),
                );
            } else {
                val.dict_remove(b"Limits");
            }
        } else {
            val.dict_remove(b"Limits");
        }
    }

    Ok(min_key.zip(max_key))
}

/// Write the bookmarks of `doc` anew for a file with all of its pages, which are `page_ids` there.
/// Those of pages that the file no longer shows stay behind.
pub(crate) fn rebuild_outline(
    doc: &Document,
    page_ids: &[u32],
    copier: &mut PdfCopier<'_>,
    builder: &mut PdfBuilder,
    catalog: &mut PdfVal,
    limits: Limits,
) -> Result<()> {
    let mut by_id = HashMap::new();
    let mut by_index = HashMap::new();
    for (index, (page, &new)) in doc.raw_pdf().pages().iter().zip(page_ids).enumerate() {
        by_index.insert(index, (new, 0));
        by_id.extend(page.raw().obj_id().map(|old| (old, (new, 0))));
    }
    let into = Some((&mut *copier, &mut *builder));
    let forest = extract_remapped_outline_forest(doc, &by_id, &by_index, true, into, limits)?;
    if let Some(id) = write_outline_forest(builder, &forest)? {
        catalog.dict_set(b"Outlines", PdfVal::obj_ref(id));
    }
    Ok(())
}

/// Take out of the form, and of the places that links go to, what was on pages that are gone.
/// A form without fields stays, unless pages are missing (`partial`).
pub(crate) fn drop_lost(
    builder: &mut PdfBuilder,
    catalog: &mut PdfVal,
    page_ids: &[u32],
    partial: bool,
    max_depth: usize,
) -> Result<()> {
    let form = catalog.dict_get(b"AcroForm").filter(|_| !partial).cloned();
    let pages: HashSet<u32> = page_ids.iter().copied().collect();
    let none = HashSet::new();
    clean_deleted_page_refs_and_acroform(
        builder, page_ids, catalog, &pages, &none, None, None, max_depth,
    )?;
    if let Some(form) = form.filter(|_| catalog.dict_get(b"AcroForm").is_none()) {
        catalog.dict_set(b"AcroForm", form);
    }
    Ok(())
}

/// Semantically clean dangling deleted-page destinations (explicit AND named!) on `/Catalog`
/// (`/Dests`, `/Names /Dests`, `/OpenAction`) and surviving pages' annotations, and recursively
/// clean both direct and indirect `/AcroForm /Fields` and field `/Kids` arrays (dropping empty
/// non-widget branches and removing `/AcroForm` if no fields remain).
#[allow(clippy::too_many_arguments)]
fn clean_deleted_page_refs_and_acroform(
    builder: &mut PdfBuilder,
    page_ids: &[u32],
    catalog: &mut PdfVal,
    surviving_pages: &HashSet<u32>,
    deleted_annot_ids: &HashSet<u32>,
    base_xref: Option<&XRef>,
    base_gens: Option<&HashMap<u32, u16>>,
    max_depth: usize,
) -> Result<()> {
    // 1. Clean `/Catalog /Dests` dict (`is_name = true`) and `/Catalog /Names /Dests` name tree
    //    (`is_name = false`) FIRST so we know the exact per-registry set of surviving destinations.
    let mut surviving_named_dests: HashSet<(bool, Vec<u8>)> = HashSet::new();
    if let Some(dests_v) = catalog.dict_get(b"Dests").cloned() {
        if let Some((ref_info, mut d_obj)) =
            resolve_pdf_val(builder, base_xref, &dests_v, max_depth)?
        {
            if let Some(entries) = d_obj.dict_entries_mut() {
                let mut kept = Vec::with_capacity(entries.len());
                let mut changed = false;
                for (k, v) in std::mem::take(entries) {
                    if dest_target_is_dangling(
                        builder,
                        base_xref,
                        &v,
                        surviving_pages,
                        None,
                        max_depth,
                    )? {
                        changed = true;
                    } else {
                        surviving_named_dests.insert((true, k.clone()));
                        kept.push((k, v));
                    }
                }
                *entries = kept;
                if changed {
                    if let Some((did, mut dgen)) = ref_info {
                        if let Some(gens) = base_gens {
                            if let Some(&g) = gens.get(&did) {
                                dgen = g;
                            }
                        }
                        builder.set_object_with_gen(did, dgen, d_obj);
                    } else {
                        catalog.dict_set(b"Dests", d_obj);
                    }
                }
            }
        }
    }
    if let Some(names_v) = catalog.dict_get(b"Names").cloned() {
        if let Some((names_ref, mut names_obj)) =
            resolve_pdf_val(builder, base_xref, &names_v, max_depth)?
        {
            if let Some(dests_tree_v) = names_obj.dict_get(b"Dests").cloned() {
                if let Some((dt_ref, mut dt_obj)) =
                    resolve_pdf_val(builder, base_xref, &dests_tree_v, max_depth)?
                {
                    let mut visited = HashSet::new();
                    let _ = clean_dests_tree(
                        builder,
                        base_xref,
                        base_gens,
                        &mut dt_obj,
                        surviving_pages,
                        &mut surviving_named_dests,
                        0,
                        max_depth,
                        &mut visited,
                    )?;
                    if let Some((dt_id, mut dt_gen)) = dt_ref {
                        if let Some(gens) = base_gens {
                            if let Some(&g) = gens.get(&dt_id) {
                                dt_gen = g;
                            }
                        }
                        builder.set_object_with_gen(dt_id, dt_gen, dt_obj);
                    } else {
                        names_obj.dict_set(b"Dests", dt_obj);
                        if let Some((nid, mut ngen)) = names_ref {
                            if let Some(gens) = base_gens {
                                if let Some(&g) = gens.get(&nid) {
                                    ngen = g;
                                }
                            }
                            builder.set_object_with_gen(nid, ngen, names_obj);
                        } else {
                            catalog.dict_set(b"Names", names_obj);
                        }
                    }
                }
            }
        }
    }

    // 2. Clean dangling `/Dest` and `/A /GoTo` targets (explicit AND named!) on every surviving page's annotations.
    for &pid in page_ids {
        let Some(page_obj) = builder.get_object(pid).cloned() else {
            continue;
        };
        let Some(annots_val) = page_obj.dict_get(b"Annots").cloned() else {
            continue;
        };
        let Some((annots_ref_info, PdfVal::Array(mut annots_items))) =
            resolve_pdf_val(builder, base_xref, &annots_val, max_depth)?
        else {
            continue;
        };
        let mut annots_changed = false;
        let mut cleaned_annots = Vec::with_capacity(annots_items.len());
        for item in annots_items.drain(..) {
            if matches!(item, PdfVal::Null) {
                annots_changed = true;
                continue;
            }
            if let Some((ref_info, mut adict)) =
                resolve_pdf_val(builder, base_xref, &item, max_depth)?
            {
                let mut modified = false;
                if let Some(dest_v) = adict.dict_get(b"Dest").cloned() {
                    if dest_target_is_dangling(
                        builder,
                        base_xref,
                        &dest_v,
                        surviving_pages,
                        Some(&surviving_named_dests),
                        max_depth,
                    )? {
                        adict.dict_remove(b"Dest");
                        modified = true;
                    }
                }
                if let Some(act_v) = adict.dict_get(b"A").cloned() {
                    if action_is_dangling_goto(
                        builder,
                        base_xref,
                        &act_v,
                        surviving_pages,
                        Some(&surviving_named_dests),
                        max_depth,
                    )? {
                        adict.dict_remove(b"A");
                        modified = true;
                    }
                }
                if modified {
                    if let Some((aid, mut agen)) = ref_info {
                        if let Some(gens) = base_gens {
                            if let Some(&g) = gens.get(&aid) {
                                agen = g;
                            }
                        }
                        builder.set_object_with_gen(aid, agen, adict);
                        cleaned_annots.push(PdfVal::Ref(aid, agen));
                    } else {
                        cleaned_annots.push(adict);
                        annots_changed = true;
                    }
                } else {
                    cleaned_annots.push(item);
                }
            } else {
                cleaned_annots.push(item);
            }
        }
        if annots_changed {
            if let Some((arr_id, arr_gen)) = annots_ref_info {
                builder.set_object_with_gen(arr_id, arr_gen, PdfVal::Array(cleaned_annots));
            } else if let Some(p_mut) = builder.get_object_mut(pid) {
                p_mut.dict_set(b"Annots", PdfVal::Array(cleaned_annots));
            }
        }
    }

    // 3. Clean `/Catalog /OpenAction` if it points to a deleted page or vanished named destination.
    if let Some(oa) = catalog.dict_get(b"OpenAction").cloned() {
        let oa_dangling = dest_target_is_dangling(
            builder,
            base_xref,
            &oa,
            surviving_pages,
            Some(&surviving_named_dests),
            max_depth,
        )? || action_is_dangling_goto(
            builder,
            base_xref,
            &oa,
            surviving_pages,
            Some(&surviving_named_dests),
            max_depth,
        )?;
        if oa_dangling {
            catalog.dict_remove(b"OpenAction");
        }
    }

    // 4. Recursively clean `/AcroForm /Fields` and field `/Kids` (BOTH direct and indirect arrays!),
    // dropping `Null`, deleted widgets, empty non-widget branches, and empty `/AcroForm`.
    #[allow(clippy::too_many_arguments)]
    fn clean_field_list(
        builder: &mut PdfBuilder,
        base_xref: Option<&XRef>,
        base_gens: Option<&HashMap<u32, u16>>,
        parent_dict: &mut PdfVal,
        key: &[u8],
        surviving_pages: &HashSet<u32>,
        deleted_annot_ids: &HashSet<u32>,
        depth: usize,
        max_depth: usize,
        visited: &mut HashSet<u32>,
    ) -> Result<(bool, usize)> {
        if depth >= max_depth {
            return Ok((false, 0));
        }
        let Some(arr_val) = parent_dict.dict_get(key).cloned() else {
            return Ok((false, 0));
        };
        let Some((arr_ref_info, PdfVal::Array(items))) =
            resolve_pdf_val(builder, base_xref, &arr_val, max_depth)?
        else {
            return Ok((false, 0));
        };

        let mut kept = Vec::with_capacity(items.len());
        let mut changed = false;

        for item in items {
            if matches!(item, PdfVal::Null) {
                changed = true;
                continue;
            }
            if let PdfVal::Ref(fid, _) = item {
                if deleted_annot_ids.contains(&fid) {
                    changed = true;
                    continue;
                }
            }
            let Some((f_ref_info, mut f_obj)) =
                resolve_pdf_val(builder, base_xref, &item, max_depth)?
            else {
                changed = true;
                continue;
            };
            // Check if this widget's `/P` page reference points to null or a deleted page.
            if let Some(p_val) = f_obj.dict_get(b"P") {
                let p_dead = match p_val {
                    PdfVal::Null => true,
                    PdfVal::Ref(pid, _) => !surviving_pages.contains(pid),
                    _ => false,
                };
                if p_dead {
                    changed = true;
                    continue;
                }
            }
            let had_kids = f_obj.dict_get(b"Kids").is_some();
            let has_own_rect = f_obj.dict_get(b"Rect").is_some();
            let mut obj_changed = false;
            let mut surviving_kids = 0usize;
            if had_kids {
                let can_recurse = match f_ref_info {
                    Some((fid, _)) => visited.insert(fid),
                    None => true,
                };
                if can_recurse {
                    let (kc, count) = clean_field_list(
                        builder,
                        base_xref,
                        base_gens,
                        &mut f_obj,
                        b"Kids",
                        surviving_pages,
                        deleted_annot_ids,
                        depth + 1,
                        max_depth,
                        visited,
                    )?;
                    obj_changed |= kc;
                    surviving_kids = count;
                } else {
                    surviving_kids = 1;
                }
            }
            // Drop non-widget container branches whose `/Kids` all vanished.
            if had_kids && surviving_kids == 0 && !has_own_rect {
                changed = true;
                continue;
            }
            if obj_changed {
                if let Some((fid, mut fgen)) = f_ref_info {
                    if let Some(gens) = base_gens {
                        if let Some(&g) = gens.get(&fid) {
                            fgen = g;
                        }
                    }
                    builder.set_object_with_gen(fid, fgen, f_obj);
                    kept.push(PdfVal::Ref(fid, fgen));
                } else {
                    kept.push(f_obj);
                    changed = true;
                }
            } else {
                kept.push(item);
            }
        }

        let remaining = kept.len();
        if changed {
            if let Some((aid, mut agen)) = arr_ref_info {
                if let Some(gens) = base_gens {
                    if let Some(&g) = gens.get(&aid) {
                        agen = g;
                    }
                }
                builder.set_object_with_gen(aid, agen, PdfVal::Array(kept));
            } else {
                parent_dict.dict_set(key, PdfVal::Array(kept));
            }
        }
        Ok((changed, remaining))
    }

    if let Some(af_val) = catalog.dict_get(b"AcroForm").cloned() {
        if let Some((af_ref_info, mut af_obj)) =
            resolve_pdf_val(builder, base_xref, &af_val, max_depth)?
        {
            let mut visited = HashSet::new();
            let (changed, remaining) = clean_field_list(
                builder,
                base_xref,
                base_gens,
                &mut af_obj,
                b"Fields",
                surviving_pages,
                deleted_annot_ids,
                0,
                max_depth,
                &mut visited,
            )?;
            if remaining == 0 && af_obj.dict_get(b"Fields").is_some() {
                catalog.dict_remove(b"AcroForm");
            } else if changed {
                if let Some((af_id, mut af_gen)) = af_ref_info {
                    if let Some(gens) = base_gens {
                        if let Some(&g) = gens.get(&af_id) {
                            af_gen = g;
                        }
                    }
                    builder.set_object_with_gen(af_id, af_gen, af_obj);
                } else {
                    catalog.dict_set(b"AcroForm", af_obj);
                }
            }
        }
    }

    Ok(())
}

/// Register duplicated annotation widgets created during duplicate page extraction/compaction into
/// `/AcroForm` (`/Fields` for top-level merged field+widgets, or parent field `/Kids` for child
/// widgets) so every duplicated widget stays reachable in the form field hierarchy with valid `/P`.
fn register_duplicated_acroform_widgets(
    builder: &mut PdfBuilder,
    catalog: &mut PdfVal,
    dup_pairs: &[(u32, u32)],
    max_depth: usize,
) -> Result<()> {
    let mut dup_map: HashMap<u32, Vec<u32>> = HashMap::new();
    for &(canon_id, dup_id) in dup_pairs {
        dup_map.entry(canon_id).or_default().push(dup_id);
    }
    let Some(af_val) = catalog.dict_get(b"AcroForm").cloned() else {
        return Ok(());
    };
    let Some((af_ref_info, mut af_obj)) = resolve_pdf_val(builder, None, &af_val, max_depth)? else {
        return Ok(());
    };

    #[allow(clippy::too_many_arguments)]
    fn walk_array(
        builder: &mut PdfBuilder,
        parent_dict: &mut PdfVal,
        key: &[u8],
        is_root_fields: bool,
        dup_map: &HashMap<u32, Vec<u32>>,
        depth: usize,
        max_depth: usize,
        visited: &mut HashSet<u32>,
    ) -> Result<bool> {
        if depth >= max_depth {
            return Ok(false);
        }
        let Some(arr_val) = parent_dict.dict_get(key).cloned() else {
            return Ok(false);
        };
        let Some((arr_ref_info, PdfVal::Array(items))) =
            resolve_pdf_val(builder, None, &arr_val, max_depth)?
        else {
            return Ok(false);
        };

        let mut updated = Vec::with_capacity(items.len());
        let mut changed = false;

        for item in items {
            updated.push(item.clone());
            if let PdfVal::Ref(fid, _) = item {
                if let Some(dups) = dup_map.get(&fid) {
                    for (k, &dup_id) in dups.iter().enumerate() {
                        if is_root_fields {
                            // Top-level merged field+widget: assign distinct `/T` suffix so each
                            // duplicated page's field is an independent valid AcroForm field.
                            if let Some(dup_obj) = builder.get_object_mut(dup_id) {
                                if let Some(PdfVal::Str(orig_t)) = dup_obj.dict_get(b"T").cloned() {
                                    let suffix = format!("_copy{}", k + 1);
                                    let mut renamed = orig_t;
                                    if renamed.starts_with(&[0xFE, 0xFF]) {
                                        for u in suffix.encode_utf16() {
                                            renamed.extend_from_slice(&u.to_be_bytes());
                                        }
                                    } else {
                                        renamed.extend_from_slice(suffix.as_bytes());
                                    }
                                    dup_obj.dict_set(b"T", PdfVal::Str(renamed));
                                }
                            }
                        }
                        updated.push(PdfVal::obj_ref(dup_id));
                        changed = true;
                    }
                }
                if visited.insert(fid) {
                    if let Some(mut child_obj) = builder.get_object(fid).cloned() {
                        if child_obj.dict_get(b"Kids").is_some()
                            && walk_array(
                                builder,
                                &mut child_obj,
                                b"Kids",
                                false,
                                dup_map,
                                depth + 1,
                                max_depth,
                                visited,
                            )?
                        {
                            builder.set_object(fid, child_obj);
                        }
                    }
                }
            }
        }

        if changed {
            if let Some((aid, agen)) = arr_ref_info {
                builder.set_object_with_gen(aid, agen, PdfVal::Array(updated));
            } else {
                parent_dict.dict_set(key, PdfVal::Array(updated));
            }
        }
        Ok(changed)
    }

    let mut visited = HashSet::new();
    if walk_array(
        builder,
        &mut af_obj,
        b"Fields",
        true,
        &dup_map,
        0,
        max_depth,
        &mut visited,
    )? {
        if let Some((af_id, af_gen)) = af_ref_info {
            builder.set_object_with_gen(af_id, af_gen, af_obj);
        } else {
            catalog.dict_set(b"AcroForm", af_obj);
        }
    }
    Ok(())
}

fn apply_slot_overrides(builder: &mut PdfBuilder, pid: u32, slot: &PageSlot) {
    if slot.rotation_delta != 0 {
        let cur = builder
            .get_object(pid)
            .and_then(|p| p.dict_get(b"Rotate"))
            .and_then(|v| match v {
                PdfVal::Ref(rid, _) => builder.get_object(*rid).and_then(PdfVal::as_i64),
                other => other.as_i64(),
            })
            .unwrap_or(0);
        let eff = (cur + i64::from(slot.rotation_delta)).rem_euclid(360);
        if let Some(page_val) = builder.get_object_mut(pid) {
            page_val.dict_set(b"Rotate", PdfVal::Int(eff));
        }
    }
    if let Some(crop) = slot.crop_override {
        if let Some(page_val) = builder.get_object_mut(pid) {
            page_val.dict_set(b"CropBox", crop.to_pdf_val());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_image_page_into(
    builder: &mut PdfBuilder,
    target_page_id: u32,
    pages_id: u32,
    img_xobj_id: u32,
    img_w: u32,
    img_h: u32,
    page_w: f32,
    page_h: f32,
    margin: f32,
    rotation: u16,
    crop_override: Option<PdfBox>,
) -> Result<()> {
    let avail_w = (f64::from(page_w) - 2.0 * f64::from(margin)).max(1.0);
    let avail_h = (f64::from(page_h) - 2.0 * f64::from(margin)).max(1.0);
    let scale = (avail_w / f64::from(img_w)).min(avail_h / f64::from(img_h));
    let draw_w = f64::from(img_w) * scale;
    let draw_h = f64::from(img_h) * scale;
    let dx = (f64::from(page_w) - draw_w) * 0.5;
    let dy = (f64::from(page_h) - draw_h) * 0.5;

    let stream_ops = format!("q\n{draw_w:.4} 0 0 {draw_h:.4} {dx:.4} {dy:.4} cm\n/Im0 Do\nQ\n");
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(stream_ops.as_bytes(), 6);
    let content_id = builder.try_add_object(PdfVal::Stream {
        dict: vec![(b"Filter".to_vec(), PdfVal::name(b"FlateDecode"))],
        data: compressed,
    })?;

    let mut page_dict = vec![
        (b"Type".to_vec(), PdfVal::name(b"Page")),
        (b"Parent".to_vec(), PdfVal::obj_ref(pages_id)),
        (
            b"MediaBox".to_vec(),
            PdfVal::rect(0.0, 0.0, f64::from(page_w), f64::from(page_h)),
        ),
        (b"Contents".to_vec(), PdfVal::obj_ref(content_id)),
        (
            b"Resources".to_vec(),
            PdfVal::Dict(vec![(
                b"XObject".to_vec(),
                PdfVal::Dict(vec![(b"Im0".to_vec(), PdfVal::obj_ref(img_xobj_id))]),
            )]),
        ),
    ];
    if rotation != 0 {
        page_dict.push((b"Rotate".to_vec(), PdfVal::Int(i64::from(rotation % 360))));
    }
    if let Some(crop) = crop_override {
        page_dict.push((b"CropBox".to_vec(), crop.to_pdf_val()));
    }
    builder.set_object(target_page_id, PdfVal::Dict(page_dict));
    Ok(())
}

// ============================================================================
// Standalone Extract, Merge (PDFs + Images + Auto Bookmarks), and Split APIs
// ============================================================================

/// Materialize `doc` with `overlays` applied into a compact PDF while preserving all bookmarks
/// (`/Outlines`), `/AcroForm`, `/Metadata`, `/PageLabels`, `/Info`, and existing `/OCProperties`.
pub(crate) fn apply_overlays_compact_preserving(
    doc: &Document,
    overlays: &[OverlayLayer],
    limits: Limits,
) -> Result<Written> {
    if doc.has_unexposed_pages() {
        return Err(Error::BudgetExceeded(format!(
            "cannot stamp truncated PDF ({} of {} pages exposed); increase max_pages limit",
            doc.page_count(),
            doc.total_pages()
        )));
    }
    if doc.security_report().encryption.encrypted {
        return Err(Error::EncryptionUnsupported(
            "cannot stamp encrypted PDF into unencrypted batch output without explicit decryption consent"
                .to_string(),
        ));
    }

    let limits = limits.clamped();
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
    let mut preallocated_annots: HashMap<ObjectIdentifier, u32> = HashMap::new();

    for p in 0..count {
        let pid = builder.try_alloc_id()?;
        page_ids.push(pid);
        let raw_page = &pdf.pages()[p];
        if let Some(oid) = raw_page.raw().obj_id() {
            copier.seed_mapping(oid, pid);
        }
        if let Some(annots_arr) = raw_page.raw().get::<HArray<'_>>(b"Annots") {
            for elem in annots_arr.raw_iter() {
                if let MaybeRef::Ref(r) = elem {
                    let aid: ObjectIdentifier = r.into();
                    if let std::collections::hash_map::Entry::Vacant(e) =
                        preallocated_annots.entry(aid)
                    {
                        let new_aid = builder.try_alloc_id()?;
                        e.insert(new_aid);
                        copier.seed_mapping(aid, new_aid);
                    }
                }
            }
        }
    }

    copier.leave_rest(&(0..count).collect(), &preallocated_annots, true);

    for (pos, &pid) in page_ids.iter().enumerate() {
        copier.import_page_into(pos, pid, pages_id, Some(&preallocated_annots), true, &mut builder)?;
    }

    let mut created_ocgs = Vec::new();
    if !overlays.is_empty() {
        apply_overlays_to_builder(&mut builder, &page_ids, overlays, &mut created_ocgs, None, limits)?;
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

    rebuild_outline(doc, &page_ids, &mut copier, &mut builder, &mut catalog, limits)?;

    if !created_ocgs.is_empty() {
        let existing_ocp = catalog.dict_remove(b"OCProperties");
        let merged_ocp = merge_oc_properties(
            existing_ocp,
            &created_ocgs,
            &mut builder,
            None,
            limits.max_depth,
        )?;
        catalog.dict_set(b"OCProperties", merged_ocp);
    }
    let there: HashSet<u32> = page_ids.iter().copied().collect();
    let partial = copier.is_partial();
    drop_lost(&mut builder, &mut catalog, &page_ids, partial, limits.max_depth)?;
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

/// Extract `selected` (0-based) pages from `doc` into a brand-new, compact standalone PDF,
/// preserving bookmarks pointing to extracted pages (with full hierarchy & destinations) and
/// pruning deleted pages and dangling destinations cleanly.
#[tracing::instrument(level = "info", skip(doc, selected), fields(count = selected.len()))]
pub fn extract_pages(doc: &Document, selected: &[usize]) -> Result<Vec<u8>> {
    extract_pages_checked(doc, selected).map(|new| new.bytes)
}

/// [`extract_pages`], and whether something on these pages could not be read to its end, so that
/// the new file may hold content of other pages.
pub fn extract_pages_checked(doc: &Document, selected: &[usize]) -> Result<Written> {
    extract_with(doc, selected, |_, _| Ok(()))
}

pub(crate) fn extract_with(
    doc: &Document,
    selected: &[usize],
    change: impl FnOnce(&mut PdfBuilder, u32) -> Result<()>,
) -> Result<Written> {
    ensure_not_truncated(doc, "extract pages")?;
    if selected.is_empty() {
        return Err(Error::InvalidPdf("extract_pages requires at least one page".to_string()));
    }
    let limits = doc.limits();
    let count = doc.page_count();
    for &idx in selected {
        if idx >= count {
            return Err(Error::PageOutOfBounds { page: idx, count });
        }
    }

    let mut builder = PdfBuilder::new();
    let catalog_id = builder.try_alloc_id()?;
    let pages_id = builder.try_alloc_id()?;
    let src_pdf = doc.raw_pdf();
    let mut copier = PdfCopier::new(src_pdf, limits);
    copier.mark_source_pages_tree_pruned();
    copier.seed_mapping(src_pdf.xref().root_id(), catalog_id);

    let mut page_ids = Vec::with_capacity(selected.len());
    let mut preallocated_annots: HashMap<ObjectIdentifier, u32> = HashMap::new();
    let mut src_id_to_dst: HashMap<ObjectIdentifier, (u32, u16)> = HashMap::new();
    let mut old_idx_to_dst: HashMap<usize, (u32, u16)> = HashMap::new();

    for &old_idx in selected {
        let pid = builder.try_alloc_id()?;
        page_ids.push(pid);
        old_idx_to_dst.entry(old_idx).or_insert((pid, 0));
        let raw_page = &src_pdf.pages()[old_idx];
        if let Some(oid) = raw_page.raw().obj_id() {
            src_id_to_dst.entry(oid).or_insert((pid, 0));
            if copier.mapped_id(oid).is_none() {
                copier.seed_mapping(oid, pid);
            }
        }
        if let Some(annots_arr) = raw_page.raw().get::<HArray<'_>>(b"Annots") {
            for elem in annots_arr.raw_iter() {
                if let MaybeRef::Ref(r) = elem {
                    let aid: ObjectIdentifier = r.into();
                    if let std::collections::hash_map::Entry::Vacant(e) =
                        preallocated_annots.entry(aid)
                    {
                        let new_aid = builder.try_alloc_id()?;
                        e.insert(new_aid);
                        copier.seed_mapping(aid, new_aid);
                    }
                }
            }
        }
    }
    copier.leave_rest(&selected.iter().copied().collect(), &preallocated_annots, false);

    for (pos, &old_idx) in selected.iter().enumerate() {
        copier.import_page_into(
            old_idx,
            page_ids[pos],
            pages_id,
            Some(&preallocated_annots),
            true,
            &mut builder,
        )?;
    }
    change(&mut builder, page_ids[0])?;

    let kids: Vec<PdfVal> = page_ids.iter().map(|&id| PdfVal::obj_ref(id)).collect();
    builder.set_object(
        pages_id,
        PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Pages")),
            (b"Kids".to_vec(), PdfVal::Array(kids)),
            (b"Count".to_vec(), PdfVal::Int(page_ids.len() as i64)),
        ]),
    );

    let mut catalog = PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"Catalog")),
        (b"Pages".to_vec(), PdfVal::obj_ref(pages_id)),
    ]);

    // Preserve filtered `/AcroForm`, legacy `/Dests`, `/Names /Dests`, and `/OpenAction` on
    // extracted documents so form widgets, opening actions, and named destinations targeting
    // extracted pages remain functional while targets on excluded pages are cleanly pruned!
    if let Some(src_cat) = src_pdf.xref().get::<HDict<'_>>(src_pdf.xref().root_id()) {
        if let Some(raw_af) = src_cat.get_raw::<HObject<'_>>(b"AcroForm") {
            let af_val = copier.convert_maybe_ref(raw_af, &mut builder, 1)?;
            catalog.dict_set(b"AcroForm", af_val);
        }
        if let Some(raw_dests) = src_cat.get_raw::<HObject<'_>>(b"Dests") {
            let dests_val = copier.convert_maybe_ref(raw_dests, &mut builder, 1)?;
            catalog.dict_set(b"Dests", dests_val);
        }
        if let Some(src_names) = src_cat.get::<HDict<'_>>(b"Names") {
            if let Some(raw_nd) = src_names.get_raw::<HObject<'_>>(b"Dests") {
                let nd_val = copier.convert_maybe_ref(raw_nd, &mut builder, 1)?;
                catalog.dict_set(b"Names", PdfVal::Dict(vec![(b"Dests".to_vec(), nd_val)]));
            }
        }
        if let Some(raw_oa) = src_cat.get_raw::<HObject<'_>>(b"OpenAction") {
            let oa_val = copier.convert_maybe_ref(raw_oa, &mut builder, 1)?;
            catalog.dict_set(b"OpenAction", oa_val);
        }
    }

    let surviving_dst_pages: HashSet<u32> = page_ids.iter().copied().collect();
    let empty_deleted: HashSet<u32> = HashSet::new();
    clean_deleted_page_refs_and_acroform(
        &mut builder,
        &page_ids,
        &mut catalog,
        &surviving_dst_pages,
        &empty_deleted,
        None,
        None,
        limits.max_depth,
    )?;
    let dup_annots = copier.take_duplicated_annots();
    if !dup_annots.is_empty() {
        register_duplicated_acroform_widgets(
            &mut builder,
            &mut catalog,
            &dup_annots,
            limits.max_depth,
        )?;
    }

    let outline_forest = extract_remapped_outline_forest(
        doc,
        &src_id_to_dst,
        &old_idx_to_dst,
        true,
        Some((&mut copier, &mut builder)),
        limits,
    )?;
    if let Some(outlines_id) = write_outline_forest(&mut builder, &outline_forest)? {
        catalog.dict_set(b"Outlines", PdfVal::obj_ref(outlines_id));
    }

    crate::layers::keep(&mut builder, &mut catalog, None, limits.max_depth)?;
    builder.set_object(catalog_id, catalog);
    builder.set_catalog_id(catalog_id);
    Ok(Written {
        bytes: builder.finish_compact(limits)?,
        unclear: builder.is_unclear(),
    })
}

/// An input item for [`merge_sources`].
pub enum MergeInput<'a> {
    /// A PDF document (with optional 0-based page selection; `None` = all pages) and bookmark title.
    Pdf {
        /// Open PDF document.
        doc: &'a Document,
        /// Optional subset/order of 0-based page indices (`None` includes all pages).
        pages: Option<&'a [usize]>,
        /// Top-level bookmark title generated for this merged file (if non-empty).
        bookmark_title: String,
    },
    /// A raster image (PNG, JPEG, WebP, or TIFF) embedded as a single page with top-level bookmark.
    Image {
        /// Encoded image bytes.
        bytes: &'a [u8],
        /// Page size for the generated image page.
        page_size: PageSize,
        /// Margin in points around the image.
        margin_pt: f32,
        /// Top-level bookmark title generated for this image (if non-empty).
        bookmark_title: String,
    },
}

/// Merge multiple PDFs and/or images into one compact PDF, automatically creating a top-level
/// `/Outlines` bookmark for each merged source and nesting each source PDF's existing bookmarks
/// cleanly underneath it.
#[tracing::instrument(level = "info", skip(inputs), fields(sources = inputs.len()))]
pub fn merge_sources(inputs: &[MergeInput<'_>], limits: Limits) -> Result<Vec<u8>> {
    merge_sources_checked(inputs, limits).map(|new| new.bytes)
}

/// [`merge_sources`], and whether something on the pages could not be read to its end, so that
/// the new file may hold content of pages that were not chosen.
pub fn merge_sources_checked(inputs: &[MergeInput<'_>], limits: Limits) -> Result<Written> {
    let limits = limits.clamped();
    if inputs.is_empty() {
        return Err(Error::InvalidPdf("merge_sources requires at least one input".to_string()));
    }

    let mut builder = PdfBuilder::new();
    let catalog_id = builder.try_alloc_id()?;
    let pages_id = builder.try_alloc_id()?;
    let mut page_ids: Vec<u32> = Vec::new();
    let mut outline_roots: Vec<OutlineTreeNode> = Vec::new();

    for input in inputs {
        let start_page_pos = page_ids.len();
        match input {
            MergeInput::Pdf {
                doc,
                pages,
                bookmark_title,
            } => {
                ensure_not_truncated(doc, "merge PDF")?;
                let selected: Vec<usize> = match pages {
                    Some(list) => {
                        for &p in *list {
                            if p >= doc.page_count() {
                                return Err(Error::PageOutOfBounds {
                                    page: p,
                                    count: doc.page_count(),
                                });
                            }
                        }
                        list.to_vec()
                    }
                    None => (0..doc.page_count()).collect(),
                };
                if selected.is_empty() {
                    continue;
                }
                if page_ids.len().saturating_add(selected.len()) > limits.max_pages {
                    return Err(Error::BudgetExceeded(format!(
                        "merged document exceeds max_pages ({})",
                        limits.max_pages
                    )));
                }
                let src_pdf = doc.raw_pdf();
                let mut copier = PdfCopier::new(src_pdf, limits);
                copier.mark_source_pages_tree_pruned();

                let mut local_pids = Vec::with_capacity(selected.len());
                let mut annots: HashMap<ObjectIdentifier, u32> = HashMap::new();
                let mut src_id_to_dst: HashMap<ObjectIdentifier, (u32, u16)> = HashMap::new();
                let mut old_idx_to_dst: HashMap<usize, (u32, u16)> = HashMap::new();
                for &p in &selected {
                    let pid = builder.try_alloc_id()?;
                    local_pids.push(pid);
                    old_idx_to_dst.entry(p).or_insert((pid, 0));
                    if let Some(oid) = src_pdf.pages()[p].raw().obj_id() {
                        src_id_to_dst.entry(oid).or_insert((pid, 0));
                        if copier.mapped_id(oid).is_none() {
                            copier.seed_mapping(oid, pid);
                        }
                    }
                }
                for &p in &selected {
                    let list = src_pdf.pages()[p].raw().get::<HArray<'_>>(b"Annots");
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
                copier.leave_rest(&selected.iter().copied().collect(), &annots, false);
                for (pos, &p) in selected.iter().enumerate() {
                    copier.import_page_into(
                        p,
                        local_pids[pos],
                        pages_id,
                        Some(&annots),
                        true,
                        &mut builder,
                    )?;
                    page_ids.push(local_pids[pos]);
                }

                let child_forest = extract_remapped_outline_forest(
                    doc,
                    &src_id_to_dst,
                    &old_idx_to_dst,
                    false,
                    Some((&mut copier, &mut builder)),
                    limits,
                )?;
                if !bookmark_title.trim().is_empty() {
                    let first_pid = page_ids[start_page_pos];
                    outline_roots.push(OutlineTreeNode {
                        id: None,
                        title: PdfVal::text_str(bookmark_title),
                        dest: Some(PdfVal::Array(vec![
                            PdfVal::obj_ref(first_pid),
                            PdfVal::name(b"Fit"),
                        ])),
                        action: None,
                        color: None,
                        flags: None,
                        closed: false,
                        children: child_forest,
                    });
                } else {
                    outline_roots.extend(child_forest);
                }
            }
            MergeInput::Image {
                bytes,
                page_size,
                margin_pt,
                bookmark_title,
            } => {
                if page_ids.len().saturating_add(1) > limits.max_pages {
                    return Err(Error::BudgetExceeded(format!(
                        "merged document exceeds max_pages ({})",
                        limits.max_pages
                    )));
                }
                let (pw, ph) = page_size.dimensions(limits)?;
                let decoded = decode_image(bytes, limits)?;
                let img_xobj_id = builder.try_embed_image_xobject(&decoded)?;
                let pid = builder.try_alloc_id()?;
                build_image_page_into(
                    &mut builder,
                    pid,
                    pages_id,
                    img_xobj_id,
                    decoded.width,
                    decoded.height,
                    pw,
                    ph,
                    *margin_pt,
                    0,
                    None,
                )?;
                page_ids.push(pid);
                if !bookmark_title.trim().is_empty() {
                    outline_roots.push(OutlineTreeNode {
                        id: None,
                        title: PdfVal::text_str(bookmark_title),
                        dest: Some(PdfVal::Array(vec![
                            PdfVal::obj_ref(pid),
                            PdfVal::name(b"Fit"),
                        ])),
                        action: None,
                        color: None,
                        flags: None,
                        closed: false,
                        children: Vec::new(),
                    });
                }
            }
        }
    }

    if page_ids.is_empty() {
        return Err(Error::InvalidPdf("merged document contains no pages".to_string()));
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

    let mut catalog = PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"Catalog")),
        (b"Pages".to_vec(), PdfVal::obj_ref(pages_id)),
    ]);
    if let Some(outlines_id) = write_outline_forest(&mut builder, &outline_roots)? {
        catalog.dict_set(b"Outlines", PdfVal::obj_ref(outlines_id));
    }

    crate::layers::keep(&mut builder, &mut catalog, None, limits.max_depth)?;
    builder.set_object(catalog_id, catalog);
    builder.set_catalog_id(catalog_id);
    Ok(Written {
        bytes: builder.finish_compact(limits)?,
        unclear: builder.is_unclear(),
    })
}

/// Split `doc` into chunks of at most `pages_per_part` consecutive pages.
pub fn split_every_n(doc: &Document, pages_per_part: usize) -> Result<Vec<Vec<u8>>> {
    if doc.has_unexposed_pages() {
        return Err(Error::BudgetExceeded(format!(
            "cannot split truncated PDF ({} of {} pages exposed); increase max_pages limit",
            doc.page_count(),
            doc.total_pages()
        )));
    }
    if pages_per_part == 0 {
        return Err(Error::InvalidPdf("split chunk size must be >= 1".to_string()));
    }
    let total = doc.page_count();
    let mut parts = Vec::new();
    let mut start = 0usize;
    while start < total {
        let end = (start + pages_per_part).min(total);
        let range: Vec<usize> = (start..end).collect();
        parts.push(extract_pages(doc, &range)?);
        start = end;
    }
    Ok(parts)
}

/// Split `doc` into parts whose serialized byte sizes stay within `max_bytes_per_part` whenever
/// possible (a single page larger than `max_bytes_per_part` is emitted as its own 1-page part).
pub fn split_by_size(doc: &Document, max_bytes_per_part: usize) -> Result<Vec<Vec<u8>>> {
    if doc.has_unexposed_pages() {
        return Err(Error::BudgetExceeded(format!(
            "cannot split truncated PDF ({} of {} pages exposed); increase max_pages limit",
            doc.page_count(),
            doc.total_pages()
        )));
    }
    if max_bytes_per_part < 512 {
        return Err(Error::InvalidPdf(
            "split_by_size budget must be at least 512 bytes".to_string(),
        ));
    }
    let total = doc.page_count();
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let mut cur_indices: Vec<usize> = Vec::new();
    let mut cur_bytes: Option<Vec<u8>> = None;

    for p in 0..total {
        let mut trial = cur_indices.clone();
        trial.push(p);
        let candidate = extract_pages(doc, &trial)?;
        if candidate.len() <= max_bytes_per_part || cur_indices.is_empty() {
            cur_indices = trial;
            cur_bytes = Some(candidate);
        } else {
            if let Some(done) = cur_bytes.take() {
                parts.push(done);
            }
            cur_indices = vec![p];
            cur_bytes = Some(extract_pages(doc, &cur_indices)?);
        }
    }
    if let Some(done) = cur_bytes {
        parts.push(done);
    }
    Ok(parts)
}

/// Split `doc` at top-level (`depth == 0`) `/Outlines` bookmark boundaries, returning
/// `(section_title, pdf_bytes)` pairs. Falls back to returning the entire document as a single
/// part if no top-level bookmarks resolve to distinct pages.
pub fn split_by_bookmarks(doc: &Document) -> Result<Vec<(String, Vec<u8>)>> {
    if doc.has_unexposed_pages() {
        return Err(Error::BudgetExceeded(format!(
            "cannot split truncated PDF ({} of {} pages exposed); increase max_pages limit",
            doc.page_count(),
            doc.total_pages()
        )));
    }
    let total = doc.page_count();
    let mut starts: Vec<(usize, String)> = Vec::new();
    for item in doc.outline() {
        if item.depth == 0 {
            if let Some(p) = item.page {
                if p < total && !starts.iter().any(|(sp, _)| *sp == p) {
                    starts.push((p, item.title.clone()));
                }
            }
        }
    }
    starts.sort_by_key(|(p, _)| *p);
    if starts.is_empty() {
        let all: Vec<usize> = (0..total).collect();
        return Ok(vec![("Document".to_string(), extract_pages(doc, &all)?)]);
    }
    // If first bookmark starts after page 0, emit leading cover pages first.
    let mut sections: Vec<(String, Vec<usize>)> = Vec::new();
    if starts[0].0 > 0 {
        sections.push(("Front Matter".to_string(), (0..starts[0].0).collect()));
    }
    for (i, (sp, title)) in starts.iter().enumerate() {
        let end = starts.get(i + 1).map(|(np, _)| *np).unwrap_or(total);
        if *sp < end {
            sections.push((title.clone(), (*sp..end).collect()));
        }
    }
    let mut out = Vec::with_capacity(sections.len());
    for (title, pages) in sections {
        out.push((title, extract_pages(doc, &pages)?));
    }
    Ok(out)
}

/// Split `doc` according to explicit 1-based range strings (e.g. `["1-3", "4-6", "7"]`).
pub fn split_by_ranges(doc: &Document, range_specs: &[&str]) -> Result<Vec<Vec<u8>>> {
    ensure_not_truncated(doc, "split PDF by ranges")?;
    if range_specs.is_empty() {
        return Err(Error::InvalidPdf("split_by_ranges requires at least one range".to_string()));
    }
    let mut parts = Vec::with_capacity(range_specs.len());
    for spec in range_specs {
        let indices = parse_page_list_ordered(spec, doc.page_count())?;
        if indices.is_empty() {
            return Err(Error::InvalidPdf(format!("empty split range '{spec}'")));
        }
        parts.push(extract_pages(doc, &indices)?);
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_io::encode_png;
    use pdf_writer::{Content, Name, Pdf as WPdf, Rect as WRect, Ref as WRef, Str, TextStr};

    #[test]
    fn change_one_run_and_keep_history_and_other_pages() {
        use crate::content::{Change, Item};
        let bytes = make_labeled_multi_page_pdf(&["Before", "Before"], false);
        let mut edit = EditSession::open(bytes.clone(), Limits::default()).unwrap();
        assert!(edit.change_item(0, 1, Change::Remove).is_err());
        assert!(!edit.is_dirty());
        assert!(!edit.change_item(0, 0, Change::Text("After (1)")).unwrap());
        assert!(edit.undo());
        assert_eq!(edit.page_items(0).unwrap(), [Item::Text("Before".into())]);
        assert!(edit.redo());
        for mode in [SaveMode::Incremental, SaveMode::Compact] {
            let out = edit.save_bytes(mode).unwrap();
            if mode == SaveMode::Incremental {
                assert!(out.starts_with(&bytes));
            }
            let mut again = EditSession::open(out, Limits::default()).unwrap();
            assert_eq!(
                again.page_items(0).unwrap(),
                [Item::Text("After (1)".into())]
            );
            assert_eq!(again.page_items(1).unwrap(), [Item::Text("Before".into())]);
            again.change_item(0, 0, Change::Remove).unwrap();
            assert!(again.page_items(0).unwrap().is_empty());
        }
    }

    #[cfg(feature = "write-text")]
    #[test]
    fn arabic_change_reports_font_and_writes_logical_text() {
        let bytes = make_labeled_multi_page_pdf(&["Before"], false);
        let mut edit = EditSession::open(bytes, Limits::default()).unwrap();
        assert!(edit
            .change_item(
                0,
                0,
                crate::content::Change::Text("\u{633}\u{644}\u{627}\u{645}")
            )
            .unwrap());
        let out = edit.save_bytes(SaveMode::Compact).unwrap();
        let doc = Document::open(out, Limits::default()).unwrap();
        let stream = doc.raw_pdf().pages()[0].page_stream().unwrap();
        assert!(String::from_utf8_lossy(stream).contains("FEFF0633064406270645"));
        assert_eq!(edit.page_items(0).unwrap(), [crate::content::Item::Text("سلام".into())]);
        edit.change_item(0, 0, crate::content::Change::Remove).unwrap();
        assert!(edit.page_items(0).unwrap().is_empty());
    }

    #[test]
    fn repeated_picture_edits_are_local_and_atomic() {
        use crate::content::{Change, Item};
        let limits = Limits::standalone();
        let png = encode_png(4, 4, &[255; 64]).unwrap();
        let bytes = merge_sources(
            &[MergeInput::Image {
                bytes: &png,
                page_size: PageSize::A4,
                margin_pt: 24.,
                bookmark_title: "Photo".into(),
            }],
            limits,
        )
        .unwrap();
        let doc = Document::open(bytes, limits).unwrap();
        let pair = extract_with(&doc, &[0], |b, p| {
            let id = b.try_add_object(PdfVal::Stream {
                dict: vec![],
                data: b"q 40 0 0 40 10 10 cm /Im0 Do Q\nq 40 0 0 40 100 100 cm /Im0 Do Q".to_vec(),
            })?;
            b.get_object_mut(p)
                .unwrap()
                .dict_set(b"Contents", PdfVal::obj_ref(id));
            Ok(())
        })
        .unwrap();
        let mut edit = EditSession::open(pair.bytes, limits).unwrap();
        assert_eq!(edit.page_items(0).unwrap(), [Item::Picture, Item::Picture]);
        assert!(edit.change_item(0, 1, Change::Picture(b"bad")).is_err());
        assert!(edit.change_item(0, 1, Change::Move(f64::NAN, 0.)).is_err());
        assert!(!edit.is_dirty());
        let new = encode_png(2, 2, &[255; 16]).unwrap();
        edit.change_item(0, 1, Change::Picture(&new)).unwrap();
        edit.change_item(0, 1, Change::Move(-0.25, 0.5)).unwrap();
        for mode in [SaveMode::Compact, SaveMode::Incremental] {
            let saved = edit.save_bytes(mode).unwrap();
            let doc = Document::open(saved, limits).unwrap();
            let stream = doc.raw_pdf().pages()[0].page_stream().unwrap();
            let ops = String::from_utf8_lossy(stream);
            assert!(ops.starts_with("q 40 0 0 40 10 10 cm /Im0 Do Q"));
            assert!(ops.contains("-0.250000 0.500000 cm"));
            assert!(ops.contains("/WEdit0 Do"));
        }
        edit.change_item(0, 1, Change::Remove).unwrap();
        assert_eq!(edit.page_items(0).unwrap(), [Item::Picture]);
        assert!(edit.undo());
        assert_eq!(edit.page_items(0).unwrap().len(), 2);
    }

    fn make_labeled_multi_page_pdf(page_texts: &[&str], with_bookmarks: bool) -> Vec<u8> {
        let mut pdf = WPdf::new();
        let catalog_id = WRef::new(1);
        let pages_id = WRef::new(2);
        let font_id = WRef::new(3);
        let mut next = 4i32;

        let mut page_refs = Vec::new();
        let mut content_refs = Vec::new();
        for _ in page_texts {
            page_refs.push(WRef::new(next));
            next += 1;
            content_refs.push(WRef::new(next));
            next += 1;
        }

        let outline_id = if with_bookmarks && !page_texts.is_empty() {
            let id = WRef::new(next);
            next += 1;
            Some(id)
        } else {
            None
        };

        {
            let mut cat = pdf.catalog(catalog_id);
            cat.pages(pages_id);
            if let Some(oid) = outline_id {
                cat.outlines(oid);
            }
        }
        pdf.pages(pages_id)
            .kids(page_refs.iter().copied())
            .count(page_refs.len() as i32);
        pdf.type1_font(font_id).base_font(Name(b"Helvetica"));

        for (i, text) in page_texts.iter().enumerate() {
            let mut c = Content::new();
            c.begin_text();
            c.set_font(Name(b"F1"), 14.0);
            c.next_line(72.0, 720.0);
            c.show(Str(text.as_bytes()));
            c.end_text();
            let raw = c.finish();
            pdf.stream(content_refs[i], &raw);
            pdf.page(page_refs[i])
                .parent(pages_id)
                .media_box(WRect::new(0.0, 0.0, 612.0, 792.0))
                .contents(content_refs[i])
                .resources()
                .fonts()
                .pair(Name(b"F1"), font_id);
        }

        if let Some(oid) = outline_id {
            let mut item_ids = Vec::new();
            for _ in page_texts {
                item_ids.push(WRef::new(next));
                next += 1;
            }
            pdf.outline(oid)
                .first(item_ids[0])
                .last(*item_ids.last().unwrap())
                .count(item_ids.len() as i32);
            for (i, &iid) in item_ids.iter().enumerate() {
                let mut item = pdf.outline_item(iid);
                item.parent(oid);
                item.title(TextStr(&format!("Chapter {}", i + 1)));
                item.dest().page(page_refs[i]).fit();
                if i > 0 {
                    item.prev(item_ids[i - 1]);
                }
                if i + 1 < item_ids.len() {
                    item.next(item_ids[i + 1]);
                }
            }
        }

        pdf.finish()
    }

    #[test]
    fn page_selection_parser_handles_ranges_even_odd_and_arabic_indic_digits() {
        assert_eq!(parse_page_selection("1-3, 5, 8-10", 12).unwrap(), vec![0, 1, 2, 4, 7, 8, 9]);
        assert_eq!(parse_page_selection("١-٣، ٥", 6).unwrap(), vec![0, 1, 2, 4]);
        assert_eq!(parse_page_selection("even", 6).unwrap(), vec![1, 3, 5]);
        assert_eq!(parse_page_selection("odd", 6).unwrap(), vec![0, 2, 4]);
        assert_eq!(invert_selection(&[0, 2], 4), vec![1, 3]);
        assert!(parse_page_selection("0", 5).is_err());
        assert!(parse_page_selection("99", 5).is_err());
    }

    #[test]
    fn edit_session_reorder_rotate_delete_crop_labels_and_undo_redo() {
        let raw = make_labeled_multi_page_pdf(&["Alpha", "Beta", "Gamma", "Delta"], true);
        let mut session = EditSession::open(raw.clone(), Limits::standalone()).expect("open");
        assert!(!session.is_dirty());
        assert_eq!(session.page_count(), 4);

        // Rotate page 1 (Beta) by 90 CW
        session.rotate_pages(&[1], 90).expect("rotate");
        assert!(session.is_dirty());
        assert_eq!(session.page_summaries()[1].rotation, 90);

        // Incremental save preserves original bytes verbatim!
        let inc = session.save_bytes(SaveMode::Incremental).expect("inc save");
        assert!(inc.starts_with(&raw));
        let reopened_inc = Document::open(inc, Limits::standalone()).expect("reopen inc");
        assert_eq!(reopened_inc.page_info(1).unwrap().rotation, 90);

        // Reorder: move Delta to front [3, 0, 1, 2]
        session.reorder_pages(&[3, 0, 1, 2]).expect("reorder");
        // Delete Gamma (now at index 3)
        session.delete_pages(&[3]).expect("delete");
        assert_eq!(session.page_count(), 3);

        // Crop page 0 by margins
        session
            .crop_pages(
                &[0],
                CropSpec::Margins {
                    left: 36.0,
                    top: 36.0,
                    right: 36.0,
                    bottom: 36.0,
                },
            )
            .expect("crop");

        // Page Labels: i, ii then 1
        session
            .set_page_labels(vec![
                PageLabelRange::new(0, PageLabelStyle::LowerRoman, "", 1),
                PageLabelRange::new(2, PageLabelStyle::Decimal, "P-", 1),
            ])
            .expect("page labels");
        let summaries = session.page_summaries();
        assert_eq!(summaries[0].label, "i");
        assert_eq!(summaries[1].label, "ii");
        assert_eq!(summaries[2].label, "P-1");

        // Compact save and verify full round-trip + bookmark pruning
        let compact = session.save_bytes(SaveMode::Compact).expect("compact save");
        let reopened = Document::open(compact, Limits::standalone()).expect("reopen compact");
        assert_eq!(reopened.page_count(), 3);
        assert!(reopened.page_text(0).unwrap().text.contains("Delta"));
        assert!(reopened.page_text(1).unwrap().text.contains("Alpha"));
        assert!(reopened.page_text(2).unwrap().text.contains("Beta"));
        assert_eq!(reopened.page_info(2).unwrap().rotation, 90);
        // Cropped width = 612 - 72 = 540, height = 792 - 72 = 720
        assert!((reopened.page_info(0).unwrap().width - 540.0).abs() < 1.0);
        assert!((reopened.page_info(0).unwrap().height - 720.0).abs() < 1.0);
        // Deleted Chapter 3 ("Gamma") bookmark was pruned!
        assert_eq!(reopened.outline().len(), 3);
        let labels_read = read_page_labels(&reopened);
        assert_eq!(format_page_label(&labels_read, 0), "i");
        assert_eq!(format_page_label(&labels_read, 2), "P-1");

        // Undo everything back to clean initial state!
        while session.can_undo() {
            assert!(session.undo());
        }
        assert!(!session.is_dirty());
        assert_eq!(session.page_count(), 4);
        assert_eq!(session.page_summaries()[1].rotation, 0);

        // Redo 1 step restores rotation
        assert!(session.redo());
        assert!(session.is_dirty());
        assert_eq!(session.page_summaries()[1].rotation, 90);
    }

    #[test]
    fn extract_merge_and_split_modes_work_with_images_and_bookmarks() {
        let pdf_a = make_labeled_multi_page_pdf(&["A1", "A2", "A3"], true);
        let pdf_b = make_labeled_multi_page_pdf(&["B1", "B2"], true);
        let doc_a = Document::open(pdf_a, Limits::standalone()).unwrap();
        let doc_b = Document::open(pdf_b, Limits::standalone()).unwrap();

        // Extract pages 0 and 2 -> preserves Chapters 1 and 3, prunes Chapter 2
        let extracted = extract_pages(&doc_a, &[0, 2]).expect("extract");
        let ext_doc = Document::open(extracted, Limits::standalone()).unwrap();
        assert_eq!(ext_doc.page_count(), 2);
        assert_eq!(ext_doc.outline().len(), 2);
        assert_eq!(ext_doc.outline()[0].title, "Chapter 1");
        assert_eq!(ext_doc.outline()[0].page, Some(0));
        assert_eq!(ext_doc.outline()[1].title, "Chapter 3");
        assert_eq!(ext_doc.outline()[1].page, Some(1));

        // Merge PDF A + PNG image + PDF B
        let png = encode_png(4, 4, &[200u8; 4 * 4 * 4]).unwrap();
        let merged = merge_sources(
            &[
                MergeInput::Pdf {
                    doc: &doc_a,
                    pages: None,
                    bookmark_title: "Part A".to_string(),
                },
                MergeInput::Image {
                    bytes: &png,
                    page_size: PageSize::A4,
                    margin_pt: 24.0,
                    bookmark_title: "Cover Scan".to_string(),
                },
                MergeInput::Pdf {
                    doc: &doc_b,
                    pages: None,
                    bookmark_title: "Part B".to_string(),
                },
            ],
            Limits::standalone(),
        )
        .expect("merge");
        let mdoc = Document::open(merged, Limits::standalone()).unwrap();
        assert_eq!(mdoc.page_count(), 6);
        let top_bms: Vec<&str> = mdoc
            .outline()
            .iter()
            .filter(|b| b.depth == 0)
            .map(|b| b.title.as_str())
            .collect();
        assert_eq!(top_bms, vec!["Part A", "Cover Scan", "Part B"]);

        // Split every 2 pages -> 3 parts of 2 pages each
        let every2 = split_every_n(&mdoc, 2).expect("split every 2");
        assert_eq!(every2.len(), 3);
        for p in every2 {
            assert_eq!(Document::open(p, Limits::standalone()).unwrap().page_count(), 2);
        }

        // Split by bookmarks -> 3 sections ("Part A" = 3p, "Cover Scan" = 1p, "Part B" = 2p)
        let by_bm = split_by_bookmarks(&mdoc).expect("split by bookmarks");
        assert_eq!(by_bm.len(), 3);
        assert_eq!(by_bm[0].0, "Part A");
        assert_eq!(Document::open(by_bm[0].1.clone(), Limits::standalone()).unwrap().page_count(), 3);
        assert_eq!(by_bm[1].0, "Cover Scan");
        assert_eq!(Document::open(by_bm[1].1.clone(), Limits::standalone()).unwrap().page_count(), 1);
        assert_eq!(by_bm[2].0, "Part B");
        assert_eq!(Document::open(by_bm[2].1.clone(), Limits::standalone()).unwrap().page_count(), 2);

        // Split by custom ranges
        let by_ranges = split_by_ranges(&mdoc, &["1-2", "5-6"]).expect("split ranges");
        assert_eq!(by_ranges.len(), 2);

        // Split by size budget
        let by_size = split_by_size(&mdoc, 3_000).expect("split by size");
        assert!(!by_size.is_empty());
        let total_pages_back: usize = by_size
            .into_iter()
            .map(|b| Document::open(b, Limits::standalone()).unwrap().page_count())
            .sum();
        assert_eq!(total_pages_back, 6);
    }

    #[test]
    fn organizer_edits_keep_original_destinations_and_distinct_copies() {
        let limits = Limits::standalone();
        let mut base =
            EditSession::open(make_labeled_multi_page_pdf(&["A", "B", "C"], true), limits).unwrap();
        base.add_link(
            0,
            crate::Rect {
                x: 10.,
                y: 10.,
                w: 40.,
                h: 20.,
            },
            crate::LinkTarget::InternalPage(1),
        )
        .unwrap();
        let mut edit =
            EditSession::open(base.save_bytes(SaveMode::Compact).unwrap(), limits).unwrap();
        let source = Arc::new(
            Document::open(make_labeled_multi_page_pdf(&["X", "Y"], false), limits).unwrap(),
        );
        let id = edit.page_id(1);
        assert!(edit.replace_pages(&[1], source.clone(), &[0, 1]).is_err());
        assert!(edit.duplicate_pages(&[0, 3]).is_err());
        assert!(edit.reverse_pages(&[3, 1]).is_err());
        assert!(!edit.undo());
        edit.replace_pages(&[1], source, &[1]).unwrap();
        assert_eq!(edit.page_id(1), id);
        assert!(edit.undo());
        assert!(!edit.undo());
        assert!(edit.redo());
        edit.duplicate_pages(&[1, 2]).unwrap();
        assert_eq!(edit.page_count(), 5);
        assert_ne!(edit.page_id(3), id);
        assert!(edit.undo());
        assert_eq!(edit.page_count(), 3);
        assert!(edit.redo());
        edit.reverse_pages(&[0, 1, 2, 4]).unwrap();
        assert!(edit.undo());
        assert_eq!(edit.page_id(1), id);
        assert!(edit.redo());
        for mode in [SaveMode::Compact, SaveMode::Incremental] {
            let doc = Document::open(edit.save_bytes(mode).unwrap(), limits).unwrap();
            assert_eq!(doc.page_count(), 5);
            for (i, word) in ["C", "C", "Y", "Y", "A"].iter().enumerate() {
                assert!(doc.page_text(i).unwrap().text.contains(*word));
            }
            assert_eq!(doc.outline()[1].page, Some(2));
            assert_eq!(
                doc.page_links(4).unwrap()[0].target,
                crate::LinkTarget::InternalPage(2)
            );
            assert_ne!(
                doc.raw_pdf().pages()[2].raw().obj_id(),
                doc.raw_pdf().pages()[3].raw().obj_id()
            );
        }
    }

    #[test]
    fn duplicate_budget_and_trivial_reversal_leave_history_clean() {
        let mut limits = Limits::standalone();
        limits.max_pages = 2;
        let mut edit =
            EditSession::open(make_labeled_multi_page_pdf(&["one", "two"], false), limits).unwrap();
        assert!(matches!(
            edit.duplicate_pages(&[0]),
            Err(Error::BudgetExceeded(_))
        ));
        edit.duplicate_pages(&[]).unwrap();
        edit.reverse_pages(&[1]).unwrap();
        assert!(!edit.undo());
    }

    #[test]
    fn replace_pages_swaps_visuals_while_preserving_link_annotations() {
        // Base PDF with a link annotation on page 0.
        let mut base = WPdf::new();
        base.catalog(WRef::new(1)).pages(WRef::new(2));
        base.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        base.type1_font(WRef::new(4)).base_font(Name(b"Helvetica"));
        let mut c = Content::new();
        c.begin_text();
        c.set_font(Name(b"F1"), 12.0);
        c.next_line(72.0, 720.0);
        c.show(Str(b"Old Visual"));
        c.end_text();
        base.stream(WRef::new(5), &c.finish());
        {
            let mut annot = base.annotation(WRef::new(6));
            annot.subtype(pdf_writer::types::AnnotationType::Link);
            annot.rect(WRect::new(50.0, 700.0, 200.0, 740.0));
            annot
                .action()
                .action_type(pdf_writer::types::ActionType::Uri)
                .uri(Str(b"https://example.org/preserved"));
        }
        {
            let mut page = base.page(WRef::new(3));
            page.parent(WRef::new(2))
                .media_box(WRect::new(0.0, 0.0, 612.0, 792.0))
                .contents(WRef::new(5))
                .annotations([WRef::new(6)])
                .resources()
                .fonts()
                .pair(Name(b"F1"), WRef::new(4));
        }
        let base_bytes = base.finish();

        let rep_bytes = make_labeled_multi_page_pdf(&["New Visual Content"], false);
        let rep_doc = Arc::new(Document::open(rep_bytes, Limits::standalone()).unwrap());

        let mut session = EditSession::open(base_bytes, Limits::standalone()).unwrap();
        session.replace_pages(&[0], rep_doc, &[0]).expect("replace");
        let saved = session.save_bytes(SaveMode::Compact).expect("save");

        let reopened = Document::open(saved, Limits::standalone()).unwrap();
        assert!(reopened.page_text(0).unwrap().text.contains("New Visual Content"));
        assert!(!reopened.page_text(0).unwrap().text.contains("Old Visual"));
        let links = reopened.page_links(0).unwrap();
        assert_eq!(links.len(), 1, "original link annotation must be preserved!");
    }

    #[test]
    fn arabic_indic_page_labels_format_and_round_trip() {
        let raw = make_labeled_multi_page_pdf(&["One", "Two", "Three"], false);
        let mut session = EditSession::open(raw, Limits::standalone()).unwrap();
        session
            .set_page_labels(vec![PageLabelRange::new(0, PageLabelStyle::ArabicIndic, "ص-", 1)])
            .unwrap();
        let summaries = session.page_summaries();
        assert_eq!(summaries[0].label, "ص-١");
        assert_eq!(summaries[1].label, "ص-٢");
        assert_eq!(summaries[2].label, "ص-٣");

        let saved = session.save_bytes(SaveMode::Compact).unwrap();
        let reopened = Document::open(saved, Limits::standalone()).unwrap();
        let read = read_page_labels(&reopened);
        assert_eq!(format_page_label(&read, 0), "ص-١");
        assert_eq!(format_page_label(&read, 2), "ص-٣");
    }

    #[test]
    fn incremental_structural_edit_materializes_all_inherited_page_attributes() {
        // Build a PDF where `/MediaBox`, `/CropBox`, `/Rotate`, and `/Resources` are ALL inherited
        // from `/Pages` rather than declared directly on the individual page dictionaries!
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = raw.len();
        raw.extend_from_slice(
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 /MediaBox [0 0 612 792] /CropBox [36 36 576 756] /Rotate 90 /Resources << /Font << /F1 7 0 R >> >> >>\nendobj\n",
        );
        let off3 = raw.len();
        raw.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>\nendobj\n");
        let s1 = b"BT /F1 14 Tf 72 700 Td (Inherited One) Tj ET";
        let off4 = raw.len();
        raw.extend_from_slice(
            format!("4 0 obj\n<< /Length {} >>\nstream\n", s1.len()).as_bytes(),
        );
        raw.extend_from_slice(s1);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off5 = raw.len();
        raw.extend_from_slice(b"5 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 6 0 R >>\nendobj\n");
        let s2 = b"BT /F1 14 Tf 72 700 Td (Inherited Two) Tj ET";
        let off6 = raw.len();
        raw.extend_from_slice(
            format!("6 0 obj\n<< /Length {} >>\nstream\n", s2.len()).as_bytes(),
        );
        raw.extend_from_slice(s2);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off7 = raw.len();
        raw.extend_from_slice(
            b"7 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
        );
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 8\n");
        raw.extend_from_slice(b"0000000000 65535 f \n");
        for off in [off1, off2, off3, off4, off5, off6, off7] {
            raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        raw.extend_from_slice(b"trailer\n<< /Size 8 /Root 1 0 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        let mut session = EditSession::open(raw.clone(), Limits::standalone()).unwrap();
        // Reorder forces new `/Pages` parent tree in incremental save!
        session.reorder_pages(&[1, 0]).unwrap();
        let inc = session.save_bytes(SaveMode::Incremental).unwrap();
        assert!(inc.starts_with(&raw));

        let reopened = Document::open(inc, Limits::standalone()).unwrap();
        assert_eq!(reopened.page_count(), 2);
        assert!(reopened.page_text(0).unwrap().text.contains("Inherited Two"));
        assert!(reopened.page_text(1).unwrap().text.contains("Inherited One"));
        // Inherited rotation (90) and crop box (540x720 -> rotated 720x540) must survive!
        assert_eq!(reopened.page_info(0).unwrap().rotation, 90);
        assert!((reopened.page_info(0).unwrap().width - 720.0).abs() < 1.0);
        assert!((reopened.page_info(0).unwrap().height - 540.0).abs() < 1.0);
    }

    #[test]
    fn compact_gc_prunes_deleted_page_and_keeps_acroform_widgets_connected() {
        // Two-page PDF with AcroForm widgets on both pages (obj 8 on p0, obj 9 on p1).
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [8 0 R 9 0 R] >> >>\nendobj\n",
        );
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Annots [8 0 R] /Resources << /Font << /F1 7 0 R >> >> >>\nendobj\n",
        );
        let s1 = b"BT /F1 12 Tf 72 700 Td (SECRET_DELETED_PAGE) Tj ET";
        let off4 = raw.len();
        raw.extend_from_slice(format!("4 0 obj\n<< /Length {} >>\nstream\n", s1.len()).as_bytes());
        raw.extend_from_slice(s1);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off5 = raw.len();
        raw.extend_from_slice(
            b"5 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 6 0 R /Annots [9 0 R] /Resources << /Font << /F1 7 0 R >> >> >>\nendobj\n",
        );
        let s2 = b"BT /F1 12 Tf 72 700 Td (KEPT_PAGE_TWO) Tj ET";
        let off6 = raw.len();
        raw.extend_from_slice(format!("6 0 obj\n<< /Length {} >>\nstream\n", s2.len()).as_bytes());
        raw.extend_from_slice(s2);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off7 = raw.len();
        raw.extend_from_slice(
            b"7 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
        );
        let off8 = raw.len();
        raw.extend_from_slice(
            b"8 0 obj\n<< /Type /Annot /Subtype /Widget /FT /Tx /T (DeletedField) /Rect [10 10 100 30] /P 3 0 R >>\nendobj\n",
        );
        let off9 = raw.len();
        raw.extend_from_slice(
            b"9 0 obj\n<< /Type /Annot /Subtype /Widget /FT /Tx /T (KeptField) /Rect [10 10 100 30] /P 5 0 R >>\nendobj\n",
        );
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 10\n");
        raw.extend_from_slice(b"0000000000 65535 f \n");
        for off in [off1, off2, off3, off4, off5, off6, off7, off8, off9] {
            raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        raw.extend_from_slice(b"trailer\n<< /Size 10 /Root 1 0 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        let mut session = EditSession::open(raw, Limits::standalone()).unwrap();
        session.delete_pages(&[0]).unwrap();
        let compact = session.save_bytes(SaveMode::Compact).unwrap();
        assert!(
            !compact
                .windows(b"SECRET_DELETED_PAGE".len())
                .any(|w| w == b"SECRET_DELETED_PAGE"),
            "deleted page content must NOT be retained via /AcroForm or /Parent refs"
        );

        let reopened = Document::open(compact, Limits::standalone()).unwrap();
        assert_eq!(reopened.page_count(), 1);
        assert!(reopened.page_text(0).unwrap().text.contains("KEPT_PAGE_TWO"));

        // Verify /AcroForm /Fields contains ONLY the surviving widget and points to the EXACT same
        // object as Page 0's /Annots[0], with /P pointing to Page 0!
        let xref = reopened.raw_pdf().xref();
        let cat = xref.get::<HDict<'_>>(xref.root_id()).unwrap();
        let acro = cat.get::<HDict<'_>>(b"AcroForm").unwrap();
        let fields = acro.get::<HArray<'_>>(b"Fields").unwrap();
        let field_refs: Vec<ObjectIdentifier> = fields
            .raw_iter()
            .filter_map(|e| match e {
                MaybeRef::Ref(r) => Some(r.into()),
                _ => None,
            })
            .collect();
        assert_eq!(field_refs.len(), 1, "deleted widget must be pruned from /Fields");
        let page0 = &reopened.raw_pdf().pages()[0];
        let page0_id = page0.raw().obj_id().unwrap();
        let annots = page0.raw().get::<HArray<'_>>(b"Annots").unwrap();
        let annot_refs: Vec<ObjectIdentifier> = annots
            .raw_iter()
            .filter_map(|e| match e {
                MaybeRef::Ref(r) => Some(r.into()),
                _ => None,
            })
            .collect();
        assert_eq!(
            field_refs, annot_refs,
            "surviving AcroForm widget must not be duplicated/disconnected from page /Annots"
        );
        let widget_dict = xref.get::<HDict<'_>>(field_refs[0]).unwrap();
        let widget_p: ObjectIdentifier = widget_dict.get_ref(b"P").unwrap().into();
        assert_eq!(widget_p, page0_id, "widget /P must target surviving page");
    }

    #[test]
    fn replace_pages_incremental_preserves_direct_and_indirect_annots_and_blank_gets_none() {
        // Base page with ONE indirect link annotation and ONE direct inline link annotation.
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> /Annots [6 0 R << /Type /Annot /Subtype /Link /Rect [220 700 320 740] /A << /S /URI /URI (https://example.org/direct) >> >>] >>\nendobj\n",
        );
        let s1 = b"BT /F1 12 Tf 72 700 Td (Old Base) Tj ET";
        let off4 = raw.len();
        raw.extend_from_slice(format!("4 0 obj\n<< /Length {} >>\nstream\n", s1.len()).as_bytes());
        raw.extend_from_slice(s1);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off5 = raw.len();
        raw.extend_from_slice(
            b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
        );
        let off6 = raw.len();
        raw.extend_from_slice(
            b"6 0 obj\n<< /Type /Annot /Subtype /Link /Rect [50 700 180 740] /P 3 0 R /A << /S /URI /URI (https://example.org/indirect) >> >>\nendobj\n",
        );
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 7\n");
        raw.extend_from_slice(b"0000000000 65535 f \n");
        for off in [off1, off2, off3, off4, off5, off6] {
            raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        raw.extend_from_slice(b"trailer\n<< /Size 7 /Root 1 0 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        // Replacement PDF that itself has an annotation (which MUST NOT leak onto a replaced Blank page!).
        let mut rep = WPdf::new();
        rep.catalog(WRef::new(1)).pages(WRef::new(2));
        rep.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        rep.type1_font(WRef::new(4)).base_font(Name(b"Helvetica"));
        let mut rc = Content::new();
        rc.begin_text();
        rc.set_font(Name(b"F1"), 12.0);
        rc.next_line(72.0, 720.0);
        rc.show(Str(b"Replacement Visual"));
        rc.end_text();
        rep.stream(WRef::new(5), &rc.finish());
        {
            let mut a = rep.annotation(WRef::new(6));
            a.subtype(pdf_writer::types::AnnotationType::Link);
            a.rect(WRect::new(10.0, 10.0, 90.0, 30.0));
            a.action()
                .action_type(pdf_writer::types::ActionType::Uri)
                .uri(Str(b"https://example.org/rep-only"));
        }
        rep.page(WRef::new(3))
            .parent(WRef::new(2))
            .media_box(WRect::new(0.0, 0.0, 612.0, 792.0))
            .contents(WRef::new(5))
            .annotations([WRef::new(6)])
            .resources()
            .fonts()
            .pair(Name(b"F1"), WRef::new(4));
        let rep_doc = Arc::new(Document::open(rep.finish(), Limits::standalone()).unwrap());

        let mut session = EditSession::open(raw.clone(), Limits::standalone()).unwrap();
        // Insert a blank page at index 1, then replace BOTH page 0 and blank page 1!
        session.insert_blank_pages(1, 1, PageSize::Letter).unwrap();
        session.replace_pages(&[0, 1], rep_doc, &[0, 0]).unwrap();

        let inc = session.save_bytes(SaveMode::Incremental).unwrap();
        assert!(inc.starts_with(&raw));
        let reopened = Document::open(inc, Limits::standalone()).unwrap();
        assert!(reopened.page_text(0).unwrap().text.contains("Replacement Visual"));
        assert_eq!(
            reopened.page_links(0).unwrap().len(),
            2,
            "both indirect and direct annotations must survive incremental replace"
        );
        assert_eq!(
            reopened.page_links(1).unwrap().len(),
            0,
            "replacing a Blank page must NOT inherit replacement page's annotations"
        );
    }

    #[test]
    fn truncated_document_blocks_whole_document_saves_and_splits() {
        let raw = make_labeled_multi_page_pdf(&["P1", "P2", "P3"], false);
        let mut limits = Limits::standalone();
        limits.max_pages = 2;
        let doc = Arc::new(Document::open(raw.clone(), limits).unwrap());
        assert!(doc.has_unexposed_pages());
        assert_eq!(doc.page_count(), 2);
        assert_eq!(doc.total_pages(), 3);

        // Opening directly for editing fails closed.
        assert!(matches!(
            EditSession::open(raw.clone(), limits),
            Err(Error::BudgetExceeded(_))
        ));
        // Even if constructed from an open read-only Document, saving fails closed.
        let session = EditSession::from_document(doc.clone(), raw);
        assert!(matches!(
            session.save_bytes(SaveMode::Incremental),
            Err(Error::BudgetExceeded(_))
        ));
        assert!(matches!(
            session.save_bytes(SaveMode::Compact),
            Err(Error::BudgetExceeded(_))
        ));
        assert!(matches!(split_every_n(&doc, 1), Err(Error::BudgetExceeded(_))));
        assert!(matches!(split_by_size(&doc, 4096), Err(Error::BudgetExceeded(_))));
        assert!(matches!(split_by_bookmarks(&doc), Err(Error::BudgetExceeded(_))));
        assert!(matches!(
            merge_sources(
                &[MergeInput::Pdf {
                    doc: &doc,
                    pages: None,
                    bookmark_title: "All".to_string(),
                }],
                limits,
            ),
            Err(Error::BudgetExceeded(_))
        ));
    }

    #[test]
    fn page_labels_bounds_huge_st_cyclic_kids_and_supports_incremental_removal() {
        // Huge /St under /A and /R must stay bounded to <= MAX_PAGE_LABEL_LEN chars.
        let huge_alpha = format_page_label(
            &[PageLabelRange::new(0, PageLabelStyle::UpperAlpha, "", u32::MAX - 10)],
            0,
        );
        assert!(huge_alpha.len() <= MAX_PAGE_LABEL_LEN);
        let huge_roman = format_page_label(
            &[PageLabelRange::new(0, PageLabelStyle::UpperRoman, "", u32::MAX - 10)],
            0,
        );
        assert!(huge_roman.len() <= MAX_PAGE_LABEL_LEN);

        // Cyclic `/PageLabels /Kids` tree must terminate safely without infinite recursion.
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /PageLabels 4 0 R >>\nendobj\n");
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n");
        let off4 = raw.len();
        raw.extend_from_slice(
            b"4 0 obj\n<< /Nums [0 << /S /r >>] /Kids [4 0 R] >>\nendobj\n",
        );
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 5\n");
        raw.extend_from_slice(b"0000000000 65535 f \n");
        for off in [off1, off2, off3, off4] {
            raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        raw.extend_from_slice(b"trailer\n<< /Size 5 /Root 1 0 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        let doc = Document::open(raw.clone(), Limits::standalone()).unwrap();
        let labels = read_page_labels(&doc);
        assert_eq!(labels.len(), 1);
        assert_eq!(format_page_label(&labels, 0), "i");

        // Untouched labels must NOT trigger an incremental write on no-op save.
        let mut session = EditSession::open(raw.clone(), Limits::standalone()).unwrap();
        let noop_inc = session.save_bytes(SaveMode::Incremental).unwrap();
        assert_eq!(noop_inc, raw, "untouched existing page labels must not dirty catalog");

        // Explicit removal (`set_page_labels(vec![])`) MUST remove `/PageLabels` incrementally!
        session.set_page_labels(Vec::new()).unwrap();
        let removed_inc = session.save_bytes(SaveMode::Incremental).unwrap();
        assert!(removed_inc.starts_with(&raw));
        let reopened = Document::open(removed_inc, Limits::standalone()).unwrap();
        assert!(read_page_labels(&reopened).is_empty());
    }

    #[test]
    fn dirty_state_stays_dirty_after_save_undo_and_branch_edit() {
        let raw = make_labeled_multi_page_pdf(&["One", "Two"], false);
        let mut session = EditSession::open(raw, Limits::standalone()).unwrap();
        assert!(!session.is_dirty());
        session.rotate_pages(&[0], 90).unwrap();
        assert!(session.is_dirty());
        session.mark_saved();
        assert!(!session.is_dirty());

        // Undo back to original, then make a DIFFERENT edit (rotate 180): must be dirty!
        assert!(session.undo());
        assert!(session.is_dirty());
        session.rotate_pages(&[0], 180).unwrap();
        assert!(
            session.is_dirty(),
            "branching after undo must NEVER collide with saved_revision"
        );
    }

    #[test]
    fn outline_remapping_preserves_destinationless_parents_uri_actions_xyz_and_hierarchy() {
        // Outlines:
        // - "Part I" (destinationless parent)
        //   - "Sec 1" -> page 0 with /XYZ 0 700 1.5
        // - "Deleted Parent" -> page 1 (deleted!)
        //   - "Surviving Child" -> page 2
        // - "External" -> /URI https://example.org
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Outlines 10 0 R >>\nendobj\n");
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n");
        let off4 = raw.len();
        raw.extend_from_slice(b"4 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n");
        let off5 = raw.len();
        raw.extend_from_slice(b"5 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n");
        let off10 = raw.len();
        raw.extend_from_slice(b"10 0 obj\n<< /Type /Outlines /First 11 0 R /Last 15 0 R /Count 5 >>\nendobj\n");
        let off11 = raw.len();
        raw.extend_from_slice(b"11 0 obj\n<< /Title (Part I) /Parent 10 0 R /Next 13 0 R /First 12 0 R /Last 12 0 R /Count 1 >>\nendobj\n");
        let off12 = raw.len();
        raw.extend_from_slice(b"12 0 obj\n<< /Title (Sec 1) /Parent 11 0 R /Dest [3 0 R /XYZ 0 700 1.5] >>\nendobj\n");
        let off13 = raw.len();
        raw.extend_from_slice(b"13 0 obj\n<< /Title (Deleted Parent) /Parent 10 0 R /Prev 11 0 R /Next 15 0 R /Dest [4 0 R /Fit] /First 14 0 R /Last 14 0 R /Count 1 >>\nendobj\n");
        let off14 = raw.len();
        raw.extend_from_slice(b"14 0 obj\n<< /Title (Surviving Child) /Parent 13 0 R /Dest [5 0 R /FitH 500] >>\nendobj\n");
        let off15 = raw.len();
        raw.extend_from_slice(b"15 0 obj\n<< /Title (External) /Parent 10 0 R /Prev 13 0 R /A << /S /URI /URI (https://example.org) >> >>\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 16\n");
        raw.extend_from_slice(b"0000000000 65535 f \n");
        let offs = [
            (1, off1), (2, off2), (3, off3), (4, off4), (5, off5),
            (10, off10), (11, off11), (12, off12), (13, off13), (14, off14), (15, off15),
        ];
        for id in 1..16 {
            if let Some((_, o)) = offs.iter().find(|&&(k, _)| k == id) {
                raw.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
            } else {
                raw.extend_from_slice(b"0000000000 65535 f \n");
            }
        }
        raw.extend_from_slice(b"trailer\n<< /Size 16 /Root 1 0 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        let mut session = EditSession::open(raw, Limits::standalone()).unwrap();
        session.delete_pages(&[1]).unwrap();
        let saved = session.save_bytes(SaveMode::Compact).unwrap();
        let reopened = Document::open(saved, Limits::standalone()).unwrap();
        let titles: Vec<(&str, usize, Option<usize>)> = reopened
            .outline()
            .iter()
            .map(|o| (o.title.as_str(), o.depth, o.page))
            .collect();
        // Part I (depth 0, None), Sec 1 (depth 1, Some(0)), Surviving Child promoted to depth 0 (Some(1)), External (depth 0, None)
        assert_eq!(
            titles,
            vec![
                ("Part I", 0, None),
                ("Sec 1", 1, Some(0)),
                ("Surviving Child", 0, Some(1)),
                ("External", 0, None),
            ]
        );
        // Verify /XYZ was preserved (not flattened to /Fit)!
        let xref = reopened.raw_pdf().xref();
        let cat = xref.get::<HDict<'_>>(xref.root_id()).unwrap();
        let ol = cat.get::<HDict<'_>>(b"Outlines").unwrap();
        let part1 = ol.get::<HDict<'_>>(b"First").unwrap();
        let sec1 = part1.get::<HDict<'_>>(b"First").unwrap();
        let dest = sec1.get::<HArray<'_>>(b"Dest").unwrap();
        let dest_items: Vec<HObject<'_>> = dest.iter::<HObject<'_>>().collect();
        assert_eq!(dest_items.len(), 5, "/XYZ [page /XYZ 0 700 1.5] must stay intact");
        assert!(matches!(dest_items[1], HObject::Name(ref n) if n.as_ref() == b"XYZ"));
    }

    #[test]
    fn round2_incremental_replace_preserves_incoming_links_and_overlay_follows_moved_slot() {
        // 3-page PDF where page 1 has a link targeting page 2 (`4 0 R`).
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /Annots [6 0 R] >>\nendobj\n",
        );
        let off4 = raw.len();
        raw.extend_from_slice(
            b"4 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] >>\nendobj\n",
        );
        let off5 = raw.len();
        raw.extend_from_slice(
            b"5 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] >>\nendobj\n",
        );
        let off6 = raw.len();
        raw.extend_from_slice(
            b"6 0 obj\n<< /Type /Annot /Subtype /Link /Rect [10 10 100 50] /Dest [4 0 R /Fit] >>\nendobj\n",
        );
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 7\n0000000000 65535 f \n");
        for off in [off1, off2, off3, off4, off5, off6] {
            raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        raw.extend_from_slice(b"trailer\n<< /Size 7 /Root 1 0 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        // Replacement source PDF
        let rep_raw = make_labeled_multi_page_pdf(&["NEW PAGE TWO"], false);
        let rep_doc = Arc::new(Document::open(rep_raw, Limits::standalone()).unwrap());

        // P1-02: Replace page 2 (index 1) and save incrementally -> link on page 1 must STILL jump to page 2!
        let mut session = EditSession::open(raw.clone(), Limits::standalone()).unwrap();
        session.replace_pages(&[1], rep_doc, &[0]).unwrap();
        let inc = session.save_bytes(SaveMode::Incremental).unwrap();
        let reopened = Document::open(inc, Limits::standalone()).unwrap();
        assert!(reopened.page_text(1).unwrap().text.contains("NEW PAGE TWO"));
        let link = reopened
            .link_at(0, 50.0, 370.0)
            .unwrap()
            .expect("incoming link on page 1 must survive incremental replacement");
        assert_eq!(link.target, crate::security::LinkTarget::InternalPage(1));

        // P1-10: Apply Bates to page index 1, then move page index 1 to index 0 -> Bates must follow it to index 0!
        let mut sess2 = EditSession::open(raw, Limits::standalone()).unwrap();
        sess2
            .add_overlay(OverlayLayer::Bates(crate::overlay::BatesConfig {
                prefix: "FOLLOW-".to_string(),
                start_number: 1,
                digits: 2,
                pages: Some(vec![1]),
                ..Default::default()
            }))
            .unwrap();
        sess2.move_pages(&[1], 0).unwrap();
        let moved_bytes = sess2.save_bytes(SaveMode::Compact).unwrap();
        let moved_doc = Document::open(moved_bytes, Limits::standalone()).unwrap();
        assert!(
            moved_doc.page_text(0).unwrap().text.contains("FOLLOW-01"),
            "overlay must follow moved page to index 0"
        );
        assert!(
            !moved_doc.page_text(1).unwrap().text.contains("FOLLOW-01"),
            "unselected page shifted to index 1 must NOT receive the overlay"
        );
        // Undo restores original page order AND overlay binding to index 1!
        assert!(sess2.undo());
        let undone_bytes = sess2.save_bytes(SaveMode::Compact).unwrap();
        let undone_doc = Document::open(undone_bytes, Limits::standalone()).unwrap();
        assert!(undone_doc.page_text(1).unwrap().text.contains("FOLLOW-01"));
        assert!(!undone_doc.page_text(0).unwrap().text.contains("FOLLOW-01"));
    }

    #[test]
    fn round2_delete_cleans_dangling_dest_and_indirect_acroform_and_duplicate_extract_splits_annots() {
        // 2-page PDF:
        // - page 1 has link `/Dest [4 0 R /XYZ null null null]` targeting page 2 + widget 7
        // - page 2 has widget 8
        // - `/AcroForm /Fields` is an INDIRECT array `10 0 R` -> `[7 0 R 8 0 R]`
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /AcroForm 9 0 R >>\nendobj\n");
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /Annots [6 0 R 7 0 R] >>\nendobj\n",
        );
        let off4 = raw.len();
        raw.extend_from_slice(
            b"4 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /Annots [8 0 R] >>\nendobj\n",
        );
        let off6 = raw.len();
        raw.extend_from_slice(
            b"6 0 obj\n<< /Type /Annot /Subtype /Link /Rect [10 10 100 50] /Dest [4 0 R /XYZ null null null] >>\nendobj\n",
        );
        let off7 = raw.len();
        raw.extend_from_slice(
            b"7 0 obj\n<< /Type /Annot /Subtype /Widget /FT /Tx /T (KeepField) /Rect [10 60 100 90] /P 3 0 R >>\nendobj\n",
        );
        let off8 = raw.len();
        raw.extend_from_slice(
            b"8 0 obj\n<< /Type /Annot /Subtype /Widget /FT /Tx /T (DropField) /Rect [10 60 100 90] /P 4 0 R >>\nendobj\n",
        );
        let off9 = raw.len();
        raw.extend_from_slice(b"9 0 obj\n<< /Fields 10 0 R >>\nendobj\n");
        let off10 = raw.len();
        raw.extend_from_slice(b"10 0 obj\n[7 0 R 8 0 R]\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 11\n0000000000 65535 f \n");
        let offs = [
            (1, off1), (2, off2), (3, off3), (4, off4),
            (6, off6), (7, off7), (8, off8), (9, off9), (10, off10),
        ];
        for id in 1..11 {
            if let Some((_, o)) = offs.iter().find(|&&(k, _)| k == id) {
                raw.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
            } else {
                raw.extend_from_slice(b"0000000000 65535 f \n");
            }
        }
        raw.extend_from_slice(b"trailer\n<< /Size 11 /Root 1 0 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        // P1-03: Delete page 2 in Compact mode -> no `[null /XYZ ...]`, indirect /Fields has only KeepField!
        let mut sess = EditSession::open(raw.clone(), Limits::standalone()).unwrap();
        sess.delete_pages(&[1]).unwrap();
        let compact = sess.save_bytes(SaveMode::Compact).unwrap();
        let cdoc = Document::open(compact, Limits::standalone()).unwrap();
        let cxref = cdoc.raw_pdf().xref();
        let p0_annots = cdoc.raw_pdf().pages()[0].raw().get::<HArray<'_>>(b"Annots").unwrap();
        for a in p0_annots.iter::<HDict<'_>>() {
            assert!(
                a.get::<HArray<'_>>(b"Dest").is_none(),
                "dangling [null /XYZ ...] destination must be stripped cleanly"
            );
        }
        let ccat = cxref.get::<HDict<'_>>(cxref.root_id()).unwrap();
        let caf = ccat.get::<HDict<'_>>(b"AcroForm").unwrap();
        let cfields = caf.get::<HArray<'_>>(b"Fields").unwrap();
        assert_eq!(cfields.raw_iter().count(), 1, "indirect /Fields must drop pruned widget");

        // P1-03 + P2-04: Extract `--pages 1,1` preserves /AcroForm AND allocates distinct annotation IDs!
        let src_doc = Document::open(raw, Limits::standalone()).unwrap();
        let dup = extract_pages(&src_doc, &[0, 0]).unwrap();
        let ddoc = Document::open(dup, Limits::standalone()).unwrap();
        let dxref = ddoc.raw_pdf().xref();
        assert!(
            dxref
                .get::<HDict<'_>>(dxref.root_id())
                .unwrap()
                .get::<HDict<'_>>(b"AcroForm")
                .is_some(),
            "extract_pages must preserve filtered /AcroForm"
        );
        let a0: Vec<ObjectIdentifier> = ddoc.raw_pdf().pages()[0]
            .raw()
            .get::<HArray<'_>>(b"Annots")
            .unwrap()
            .raw_iter()
            .filter_map(|e| match e {
                MaybeRef::Ref(r) => Some(r.into()),
                _ => None,
            })
            .collect();
        let a1: Vec<ObjectIdentifier> = ddoc.raw_pdf().pages()[1]
            .raw()
            .get::<HArray<'_>>(b"Annots")
            .unwrap()
            .raw_iter()
            .filter_map(|e| match e {
                MaybeRef::Ref(r) => Some(r.into()),
                _ => None,
            })
            .collect();
        assert_eq!(a0.len(), 2);
        assert_eq!(a1.len(), 2);
        for id in &a0 {
            assert!(!a1.contains(id), "duplicated extracted pages must not share annotation objects");
        }

        // P2-10: upsert_page_label_range starting after page 0 synthesizes page 0 decimal range!
        let multi = make_labeled_multi_page_pdf(&["A", "B", "C", "D"], false);
        let mut lsess = EditSession::open(multi, Limits::standalone()).unwrap();
        lsess
            .upsert_page_label_range(PageLabelRange::new(2, PageLabelStyle::LowerRoman, "", 1))
            .unwrap();
        let lbytes = lsess.save_bytes(SaveMode::Compact).unwrap();
        let ldoc = Document::open(lbytes, Limits::standalone()).unwrap();
        let labels = read_page_labels(&ldoc);
        assert_eq!(labels[0].start_page, 0, "/PageLabels tree must start at page 0");
        assert_eq!(format_page_label(&labels, 0), "1");
        assert_eq!(format_page_label(&labels, 2), "i");
    }

    #[test]
    fn round4_named_dests_cross_doc_forward_links_dup_widgets_watermark_truncation_and_atomic_merge() {
        // 1. Named destinations: delete page 2 removes named dest + dangling named link;
        //    extract both pages preserves named dest & link; duplicate extract registers widgets!
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Names << /Dests 8 0 R >> /AcroForm << /Fields [10 0 R] >> >>\nendobj\n",
        );
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 800] /CropBox [100 100 500 700] /Annots [5 0 R 6 0 R] >>\nendobj\n",
        );
        let off4 = raw.len();
        raw.extend_from_slice(
            b"4 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 800] >>\nendobj\n",
        );
        // Link 5 targets named dest (TargetP2) via /A /GoTo /D
        let off5 = raw.len();
        raw.extend_from_slice(
            b"5 0 obj\n<< /Type /Annot /Subtype /Link /Rect [10 10 50 30] /A << /S /GoTo /D (TargetP2) >> /P 3 0 R >>\nendobj\n",
        );
        // Widget 6 is a child of parent field 10
        let off6 = raw.len();
        raw.extend_from_slice(
            b"6 0 obj\n<< /Type /Annot /Subtype /Widget /Rect [60 10 120 30] /Parent 10 0 R /P 3 0 R >>\nendobj\n",
        );
        // Indirect /Kids array for /Names /Dests tree (object 7 -> [9 0 R])
        let off7 = raw.len();
        raw.extend_from_slice(b"7 0 obj\n[9 0 R]\nendobj\n");
        let off8 = raw.len();
        raw.extend_from_slice(b"8 0 obj\n<< /Kids 7 0 R >>\nendobj\n");
        let off9 = raw.len();
        raw.extend_from_slice(
            b"9 0 obj\n<< /Names [(TargetP2) << /D [4 0 R /Fit] >> (TargetP1) [3 0 R /Fit]] >>\nendobj\n",
        );
        let off10 = raw.len();
        raw.extend_from_slice(
            b"10 0 obj\n<< /FT /Tx /T (SharedField) /Kids [6 0 R] >>\nendobj\n",
        );
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 11\n0000000000 65535 f \n");
        for off in [off1, off2, off3, off4, off5, off6, off7, off8, off9, off10] {
            raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        raw.extend_from_slice(b"trailer\n<< /Size 11 /Root 1 0 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        // Delete page 2 -> named link 5's `/A` must be stripped cleanly!
        let mut del_s = EditSession::open(raw.clone(), Limits::standalone()).unwrap();
        del_s.delete_pages(&[1]).unwrap();
        let del_bytes = del_s.save_bytes(SaveMode::Compact).unwrap();
        let del_doc = Document::open(del_bytes, Limits::standalone()).unwrap();
        let p0_annots = del_doc.raw_pdf().pages()[0]
            .raw()
            .get::<HArray<'_>>(b"Annots")
            .unwrap();
        let link0 = p0_annots.iter::<HDict<'_>>().next().unwrap();
        assert!(
            !link0.contains_key(b"A"),
            "named /GoTo link targeting deleted page must have /A stripped"
        );

        // Extract BOTH pages `[0, 1]` -> named dest `(TargetP2)` and link `/A` MUST survive!
        let base_doc = Document::open(raw.clone(), Limits::standalone()).unwrap();
        let ext_both = extract_pages(&base_doc, &[0, 1]).unwrap();
        let eb_doc = Document::open(ext_both, Limits::standalone()).unwrap();
        let eb_p0 = eb_doc.raw_pdf().pages()[0]
            .raw()
            .get::<HArray<'_>>(b"Annots")
            .unwrap();
        assert!(
            eb_p0.iter::<HDict<'_>>().next().unwrap().contains_key(b"A"),
            "extract_pages keeping target page must preserve named /GoTo link and /Names /Dests"
        );

        // Duplicate extract `[0, 0]` -> BOTH duplicated widgets must be registered in parent field's `/Kids`!
        let ext_dup = extract_pages(&base_doc, &[0, 0]).unwrap();
        let ed_doc = Document::open(ext_dup, Limits::standalone()).unwrap();
        let ed_xref = ed_doc.raw_pdf().xref();
        let ed_cat = ed_xref.get::<HDict<'_>>(ed_xref.root_id()).unwrap();
        let ed_af = ed_cat.get::<HDict<'_>>(b"AcroForm").unwrap();
        let ed_fields = ed_af.get::<HArray<'_>>(b"Fields").unwrap();
        let parent_field = ed_fields.iter::<HDict<'_>>().next().unwrap();
        let kids = parent_field.get::<HArray<'_>>(b"Kids").unwrap();
        assert_eq!(
            kids.raw_iter().count(),
            2,
            "duplicate page extraction must register both page widgets under parent field /Kids"
        );

        // 2. Visual crop respects existing source CropBox `[100 100 500 700]` (width 400):
        //    left 25% of visible page -> x0 = 100 + 0.25*400 = 200 (NOT 150)!
        let mut crop_s = EditSession::open(raw.clone(), Limits::standalone()).unwrap();
        crop_s.crop_pages_visual(&[0], 0.25, 0.0, 1.0, 1.0, 0).unwrap();
        let cb_doc = Document::open(crop_s.save_bytes(SaveMode::Compact).unwrap(), Limits::standalone()).unwrap();
        let cb = cb_doc.raw_pdf().pages()[0].intersected_crop_box();
        assert!((cb.x0 - 200.0).abs() < 1.0, "expected x0=200 from source CropBox, got {}", cb.x0);

        // 3. Cross-document forward link: insert 2-page PDF whose page 0 links to page 1;
        //    link must target actual destination page object in BOTH Incremental and Compact!
        let mut fwd = WPdf::new();
        fwd.catalog(WRef::new(1)).pages(WRef::new(2));
        fwd.pages(WRef::new(2)).kids([WRef::new(3), WRef::new(4)]).count(2);
        {
            let mut a = fwd.annotation(WRef::new(5));
            a.subtype(pdf_writer::types::AnnotationType::Link)
                .rect(WRect::new(10.0, 10.0, 100.0, 50.0));
            a.action()
                .action_type(pdf_writer::types::ActionType::GoTo)
                .destination()
                .page(WRef::new(4))
                .fit();
        }
        fwd.page(WRef::new(3))
            .parent(WRef::new(2))
            .media_box(WRect::new(0.0, 0.0, 300.0, 300.0))
            .annotations([WRef::new(5)]);
        fwd.page(WRef::new(4))
            .parent(WRef::new(2))
            .media_box(WRect::new(0.0, 0.0, 300.0, 300.0));
        let fwd_doc = Arc::new(Document::open(fwd.finish(), Limits::standalone()).unwrap());

        let base_simple = make_labeled_multi_page_pdf(&["Base"], false);
        let mut ins_s = EditSession::open(base_simple.clone(), Limits::standalone()).unwrap();
        ins_s.insert_from_document(1, fwd_doc, None).unwrap();
        assert_eq!(ins_s.active_source_indices().len(), 2);
        for mode in [SaveMode::Incremental, SaveMode::Compact] {
            let out_doc = Document::open(ins_s.save_bytes(mode).unwrap(), Limits::standalone()).unwrap();
            assert_eq!(out_doc.page_count(), 3);
            let target_p2_oid = out_doc.raw_pdf().pages()[2].raw().obj_id().unwrap();
            let link = out_doc.raw_pdf().pages()[1]
                .raw()
                .get::<HArray<'_>>(b"Annots")
                .unwrap()
                .iter::<HDict<'_>>()
                .next()
                .unwrap();
            let dest_arr = link
                .get::<HDict<'_>>(b"A")
                .unwrap()
                .get::<HArray<'_>>(b"D")
                .unwrap();
            let first_ref = match dest_arr.raw_iter().next().unwrap() {
                MaybeRef::Ref(r) => ObjectIdentifier::from(r),
                _ => panic!("expected page ref in /GoTo /D"),
            };
            assert_eq!(
                first_ref, target_p2_oid,
                "cross-document forward link must target destination page object in {mode:?}"
            );
        }
        // Undoing the insert drops the secondary source from active_source_indices()!
        assert!(ins_s.undo());
        assert_eq!(ins_s.active_source_indices().len(), 1);

        // 4. Truncated PDF rejects overlay mutations (add_overlay / remove_overlays), AND
        //    PDF watermark truncation check runs independently of allow_decrypt!
        let three_pg = make_labeled_multi_page_pdf(&["P1", "P2", "P3"], false);
        let mut lim2 = Limits::standalone();
        lim2.max_pages = 2;
        let trunc_doc = Arc::new(Document::open(three_pg.clone(), lim2).unwrap());
        let mut trunc_edit = EditSession::from_document(trunc_doc, three_pg.clone());
        assert!(matches!(
            trunc_edit.add_overlay(OverlayLayer::Bates(crate::overlay::BatesConfig::default())),
            Err(Error::BudgetExceeded(_))
        ));
        assert!(matches!(
            trunc_edit.remove_overlays(false),
            Err(Error::BudgetExceeded(_))
        ));

        let mut wm_sess = EditSession::open(base_simple.clone(), lim2).unwrap();
        wm_sess
            .add_overlay(OverlayLayer::Watermark(crate::overlay::WatermarkConfig {
                content: crate::overlay::WatermarkContent::PdfPage {
                    bytes: three_pg,
                    page_index: 0,
                },
                ..Default::default()
            }))
            .unwrap();
        assert!(
            matches!(
                wm_sess.save_bytes_with_options(SaveOptions {
                    mode: SaveMode::Compact,
                    allow_decrypt: true,
                }),
                Err(Error::BudgetExceeded(_))
            ),
            "truncated PDF watermark source must fail even with allow_decrypt: true"
        );

        // 5. Atomic merge rolls back completely on failure and emits top-level bookmarks on success!
        let mut merge_s = EditSession::open(base_simple, Limits::standalone()).unwrap();
        let extra = Arc::new(
            Document::open(make_labeled_multi_page_pdf(&["M1", "M2"], false), Limits::standalone())
                .unwrap(),
        );
        let fail_res = merge_s.insert_sources_atomic(
            1,
            vec![
                AtomicInsertSource::Pdf {
                    label: "GoodDoc".to_string(),
                    doc: Arc::clone(&extra),
                    pages: Some(vec![0]),
                },
                AtomicInsertSource::Image {
                    label: "BrokenImg".to_string(),
                    bytes: Arc::from(b"not-an-image".as_slice()),
                    page_size: PageSize::A4,
                    margin_pt: 0.0,
                },
            ],
        );
        assert!(fail_res.is_err());
        assert_eq!(merge_s.page_count(), 1, "failed atomic merge must leave zero partial edits");
        let added = merge_s
            .insert_sources_atomic(
                1,
                vec![AtomicInsertSource::Pdf {
                    label: "MergedChapter".to_string(),
                    doc: extra,
                    pages: Some(vec![1]),
                }],
            )
            .unwrap();
        assert_eq!(added, 1);
        let merged_doc =
            Document::open(merge_s.save_bytes(SaveMode::Compact).unwrap(), Limits::standalone())
                .unwrap();
        assert_eq!(merged_doc.page_count(), 2);
        assert!(
            merged_doc.outline().iter().any(|o| o.title == "MergedChapter" && o.page == Some(1)),
            "atomic merge must create automatic top-level bookmark pointing to first inserted page"
        );
    }

    #[test]
    fn round5_dests_tree_secondary_sources_acroform_and_budgets() {
        // 1. P2-09 & P2-13: comma-only ranges fail; repeated ranges respect MAX_ORDERED_PAGE_LIST;
        //    empty explicit page selection fails; pre-decode max_pages & decoded image byte budgets hold.
        assert!(parse_page_selection(",,,", 5).is_err());
        assert!(parse_page_list_ordered(", , ,", 5).is_err());
        let bomb_spec = std::iter::repeat_n("1-1000", 120).collect::<Vec<_>>().join(",");
        assert!(matches!(
            parse_page_list_ordered(&bomb_spec, 1000),
            Err(Error::BudgetExceeded(_))
        ));

        let base_bytes = make_labeled_multi_page_pdf(&["B1", "B2"], false);
        let base_doc = Arc::new(Document::open(base_bytes.clone(), Limits::standalone()).unwrap());
        let mut tiny_limits = Limits::standalone();
        tiny_limits.max_pages = 2;
        let mut sess_cap = EditSession::open(base_bytes.clone(), tiny_limits).unwrap();
        // Empty explicit selection must fail:
        assert!(matches!(
            sess_cap.insert_sources_atomic(
                2,
                vec![AtomicInsertSource::Pdf {
                    label: "Empty".to_string(),
                    doc: Arc::clone(&base_doc),
                    pages: Some(Vec::new()),
                }]
            ),
            Err(Error::InvalidPdf(_))
        ));
        // Over-max_pages must reject BEFORE attempting to decode invalid image bytes:
        assert!(matches!(
            sess_cap.insert_sources_atomic(
                2,
                vec![AtomicInsertSource::Image {
                    label: "BadImg".to_string(),
                    bytes: Arc::from(b"corrupt-image".as_slice()),
                    page_size: PageSize::A4,
                    margin_pt: 0.0,
                }]
            ),
            Err(Error::BudgetExceeded(_))
        ));

        // P3-01: rotate_pages error must NOT echo raw delta_degrees!
        let rot_err = sess_cap.rotate_pages(&[0], 45).unwrap_err().to_string();
        assert!(!rot_err.contains("45"), "rotate_pages error echoed raw input: {rot_err}");

        // 2. P1-02: extract_pages preserves `/OpenAction`, keeps named bookmark `/XYZ` view params,
        //    and `clean_dests_tree` cleans direct `/Kids`, drops empty branches, & recomputes `/Limits`.
        let mut b = PdfBuilder::new();
        let cat = b.alloc_id();
        let pages = b.alloc_id();
        let p0 = b.alloc_id();
        let p1 = b.alloc_id();
        let p2 = b.alloc_id();
        let outlines = b.alloc_id();
        let o0 = b.alloc_id();
        for &pid in &[p0, p1, p2] {
            b.set_object(
                pid,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Page")),
                    (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
                    (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                    (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
                ]),
            );
        }
        b.set_object(
            pages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (
                    b"Kids".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(p0), PdfVal::obj_ref(p1), PdfVal::obj_ref(p2)]),
                ),
                (b"Count".to_vec(), PdfVal::Int(3)),
            ]),
        );
        b.set_object(
            o0,
            PdfVal::Dict(vec![
                (b"Title".to_vec(), PdfVal::text_str("NamedXYZ")),
                (b"Parent".to_vec(), PdfVal::obj_ref(outlines)),
                (b"Dest".to_vec(), PdfVal::Str(b"b_keep".to_vec())),
            ]),
        );
        b.set_object(
            outlines,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Outlines")),
                (b"First".to_vec(), PdfVal::obj_ref(o0)),
                (b"Last".to_vec(), PdfVal::obj_ref(o0)),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        // Direct `/Kids` child nodes: kid1 has deleted `a_del` + surviving `b_keep`; kid2 has only deleted `c_del`!
        let direct_kid1 = PdfVal::Dict(vec![
            (
                b"Limits".to_vec(),
                PdfVal::Array(vec![
                    PdfVal::Str(b"a_del".to_vec()),
                    PdfVal::Str(b"b_keep".to_vec()),
                ]),
            ),
            (
                b"Names".to_vec(),
                PdfVal::Array(vec![
                    PdfVal::Str(b"a_del".to_vec()),
                    PdfVal::Array(vec![PdfVal::obj_ref(p0), PdfVal::name(b"Fit")]),
                    PdfVal::Str(b"b_keep".to_vec()),
                    PdfVal::Array(vec![
                        PdfVal::obj_ref(p1),
                        PdfVal::name(b"XYZ"),
                        PdfVal::Int(72),
                        PdfVal::Int(700),
                        PdfVal::Real(1.5),
                    ]),
                ]),
            ),
        ]);
        let direct_kid2 = PdfVal::Dict(vec![
            (
                b"Limits".to_vec(),
                PdfVal::Array(vec![
                    PdfVal::Str(b"c_del".to_vec()),
                    PdfVal::Str(b"c_del".to_vec()),
                ]),
            ),
            (
                b"Names".to_vec(),
                PdfVal::Array(vec![
                    PdfVal::Str(b"c_del".to_vec()),
                    PdfVal::Array(vec![PdfVal::obj_ref(p2), PdfVal::name(b"Fit")]),
                ]),
            ),
        ]);
        b.set_object(
            cat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(pages)),
                (b"Outlines".to_vec(), PdfVal::obj_ref(outlines)),
                (
                    b"OpenAction".to_vec(),
                    PdfVal::Array(vec![
                        PdfVal::obj_ref(p1),
                        PdfVal::name(b"XYZ"),
                        PdfVal::Int(10),
                        PdfVal::Int(20),
                        PdfVal::Real(2.0),
                    ]),
                ),
                (
                    b"Names".to_vec(),
                    PdfVal::Dict(vec![(
                        b"Dests".to_vec(),
                        PdfVal::Dict(vec![(
                            b"Kids".to_vec(),
                            PdfVal::Array(vec![direct_kid1, direct_kid2]),
                        )]),
                    )]),
                ),
            ]),
        );
        b.set_catalog_id(cat);
        let src_doc = Document::open(b.finish_compact(Limits::standalone()).unwrap(), Limits::standalone()).unwrap();
        let extracted = extract_pages(&src_doc, &[1]).unwrap();
        let ex_doc = Document::open(extracted.clone(), Limits::standalone()).unwrap();
        let ex_cat = ex_doc
            .raw_pdf()
            .xref()
            .get::<HDict<'_>>(ex_doc.raw_pdf().xref().root_id())
            .unwrap();
        assert!(ex_cat.get::<HArray<'_>>(b"OpenAction").is_some(), "surviving /OpenAction must be preserved");
        let ex_kids = ex_cat
            .get::<HDict<'_>>(b"Names")
            .unwrap()
            .get::<HDict<'_>>(b"Dests")
            .unwrap()
            .get::<HArray<'_>>(b"Kids")
            .unwrap();
        let kid_dicts: Vec<HDict<'_>> = ex_kids.iter::<HDict<'_>>().collect();
        assert_eq!(kid_dicts.len(), 1, "empty direct /Kids branch must be dropped");
        let limits_arr: Vec<String> = kid_dicts[0]
            .get::<HArray<'_>>(b"Limits")
            .unwrap()
            .iter::<HObject<'_>>()
            .filter_map(|o| match o {
                HObject::String(s) => Some(String::from_utf8_lossy(s.as_bytes()).into_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(limits_arr, vec!["b_keep", "b_keep"], "/Limits must be recomputed to surviving range");
        // Verify parsed `/Names` array keeps ONLY `b_keep` with its `/XYZ 72 700 1.5` view parameters,
        // and the outline entry still references named dest `b_keep` (not flattened to `/Fit`)!
        let kept_names_objs: Vec<HObject<'_>> = kid_dicts[0]
            .get::<HArray<'_>>(b"Names")
            .unwrap()
            .iter::<HObject<'_>>()
            .collect();
        assert_eq!(kept_names_objs.len(), 2, "deleted named dests must be pruned");
        match &kept_names_objs[0] {
            HObject::String(s) => assert_eq!(s.as_bytes(), b"b_keep"),
            other => panic!("expected string key b_keep, got {other:?}"),
        }
        match &kept_names_objs[1] {
            HObject::Array(dest_arr) => {
                let elems: Vec<HObject<'_>> = dest_arr.iter::<HObject<'_>>().collect();
                assert_eq!(elems.len(), 5, "expected [page /XYZ 72 700 1.5]");
                assert!(matches!(&elems[1], HObject::Name(n) if n.as_ref() == b"XYZ"));
            }
            other => panic!("expected destination array, got {other:?}"),
        }
        let ex_outlines = ex_cat.get::<HDict<'_>>(b"Outlines").unwrap();
        let ex_first = ex_outlines.get::<HDict<'_>>(b"First").unwrap();
        assert!(
            matches!(ex_first.get::<HObject<'_>>(b"Dest"), Some(HObject::String(s)) if s.as_bytes() == b"b_keep"),
            "extracted outline must keep named dest `b_keep` instead of flattening to /Fit"
        );

        // 3. P2-05: Secondary AcroForm merged when base lacks `/AcroForm` + UTF-16BE `/T` duplicate rename!
        let mut fb = PdfBuilder::new();
        let fcat = fb.alloc_id();
        let fpages = fb.alloc_id();
        let fp0 = fb.alloc_id();
        let fw = fb.alloc_id();
        // UTF-16BE BOM + "Hi":
        let utf16_name = vec![0xFE, 0xFF, 0x00, b'H', 0x00, b'i'];
        fb.set_object(
            fw,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Annot")),
                (b"Subtype".to_vec(), PdfVal::name(b"Widget")),
                (b"FT".to_vec(), PdfVal::name(b"Tx")),
                (b"T".to_vec(), PdfVal::Str(utf16_name)),
                (b"Rect".to_vec(), PdfVal::rect(10.0, 10.0, 100.0, 30.0)),
                (b"P".to_vec(), PdfVal::obj_ref(fp0)),
            ]),
        );
        fb.set_object(
            fp0,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(fpages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
                (b"Annots".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(fw)])),
            ]),
        );
        fb.set_object(
            fpages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(fp0)])),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        fb.set_object(
            fcat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(fpages)),
                (
                    b"AcroForm".to_vec(),
                    PdfVal::Dict(vec![(
                        b"Fields".to_vec(),
                        PdfVal::Array(vec![PdfVal::obj_ref(fw)]),
                    )]),
                ),
            ]),
        );
        fb.set_catalog_id(fcat);
        let sec_form_doc =
            Arc::new(Document::open(fb.finish_compact(Limits::standalone()).unwrap(), Limits::standalone()).unwrap());

        let mut s_form = EditSession::open(base_bytes.clone(), Limits::standalone()).unwrap();
        // Insert secondary form page TWICE so both secondary AcroForm adoption AND UTF-16BE duplicate rename run!
        s_form
            .insert_from_document(1, sec_form_doc, Some(&[0, 0]))
            .unwrap();
        let saved_form = s_form.save_bytes(SaveMode::Compact).unwrap();
        let form_reopen = Document::open(saved_form, Limits::standalone()).unwrap();
        let rcat = form_reopen
            .raw_pdf()
            .xref()
            .get::<HDict<'_>>(form_reopen.raw_pdf().xref().root_id())
            .unwrap();
        let fields_arr = rcat
            .get::<HDict<'_>>(b"AcroForm")
            .expect("secondary /AcroForm must be adopted into base without /AcroForm")
            .get::<HArray<'_>>(b"Fields")
            .unwrap();
        let field_names: Vec<String> = fields_arr
            .iter::<HDict<'_>>()
            .filter_map(|f| {
                f.get::<HObject<'_>>(b"T").map(|o| match o {
                    HObject::String(s) => decode_pdf_string_bounded(s.as_bytes(), 256),
                    _ => String::new(),
                })
            })
            .collect();
        assert_eq!(
            field_names,
            vec!["Hi", "Hi_copy1"],
            "UTF-16BE field name must receive valid UTF-16BE `_copy1` suffix"
        );

        // 4. P1-06: Secondary named `/Dest` resolves against its OWN source (not base) & survives!
        let mut sb = PdfBuilder::new();
        let scat = sb.alloc_id();
        let spages = sb.alloc_id();
        let sp0 = sb.alloc_id();
        let sp1 = sb.alloc_id();
        let slink_keep = sb.alloc_id();
        let slink_drop = sb.alloc_id();
        sb.set_object(
            slink_keep,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Annot")),
                (b"Subtype".to_vec(), PdfVal::name(b"Link")),
                (b"Rect".to_vec(), PdfVal::rect(0.0, 0.0, 50.0, 20.0)),
                (b"Dest".to_vec(), PdfVal::name(b"sec_target")),
            ]),
        );
        sb.set_object(
            slink_drop,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Annot")),
                (b"Subtype".to_vec(), PdfVal::name(b"Link")),
                (b"Rect".to_vec(), PdfVal::rect(0.0, 30.0, 50.0, 50.0)),
                (b"Dest".to_vec(), PdfVal::name(b"sec_excluded")),
            ]),
        );
        sb.set_object(
            sp0,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(spages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
                (
                    b"Annots".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(slink_keep), PdfVal::obj_ref(slink_drop)]),
                ),
            ]),
        );
        sb.set_object(
            sp1,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(spages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
            ]),
        );
        sb.set_object(
            spages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(sp0), PdfVal::obj_ref(sp1)])),
                (b"Count".to_vec(), PdfVal::Int(2)),
            ]),
        );
        sb.set_object(
            scat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(spages)),
                (
                    b"Dests".to_vec(),
                    PdfVal::Dict(vec![
                        (
                            b"sec_target".to_vec(),
                            PdfVal::Array(vec![PdfVal::obj_ref(sp0), PdfVal::name(b"Fit")]),
                        ),
                        (
                            b"sec_excluded".to_vec(),
                            PdfVal::Array(vec![PdfVal::obj_ref(sp1), PdfVal::name(b"Fit")]),
                        ),
                    ]),
                ),
            ]),
        );
        sb.set_catalog_id(scat);
        let sec_link_doc =
            Arc::new(Document::open(sb.finish_compact(Limits::standalone()).unwrap(), Limits::standalone()).unwrap());

        for mode in [SaveMode::Compact, SaveMode::Incremental] {
            let mut s_link = EditSession::open(base_bytes.clone(), Limits::standalone()).unwrap();
            // Import only page 0 of secondary doc (`sp0` survives, `sp1` is excluded)!
            s_link
                .insert_from_document(1, Arc::clone(&sec_link_doc), Some(&[0]))
                .unwrap();
            let out_bytes = s_link.save_bytes(mode).unwrap();
            let out_doc = Document::open(out_bytes, Limits::standalone()).unwrap();
            let imported_page = &out_doc.raw_pdf().pages()[1];
            let annots: Vec<HDict<'_>> = imported_page
                .raw()
                .get::<HArray<'_>>(b"Annots")
                .unwrap()
                .iter::<HDict<'_>>()
                .collect();
            assert_eq!(annots.len(), 2);
            assert!(
                annots[0].get::<HArray<'_>>(b"Dest").is_some(),
                "surviving secondary named dest must resolve to explicit array in {mode:?}"
            );
            assert!(
                annots[1].get::<HObject<'_>>(b"Dest").is_none(),
                "excluded secondary named dest must be stripped in {mode:?}"
            );
        }
    }

    #[test]
    fn round6_indirect_keys_indirect_secondary_dests_and_visual_only_replacement_acroform() {
        // 1. P1-02: `/Names /Dests /Kids` leaf whose ONLY surviving key is an INDIRECT string ref
        //    must survive extraction with recomputed `/Limits`.
        let mut b = PdfBuilder::new();
        let cat = b.alloc_id();
        let pages = b.alloc_id();
        let p0 = b.alloc_id();
        let p1 = b.alloc_id();
        let ind_key = b.alloc_id();
        let kid_id = b.alloc_id();
        b.set_object(ind_key, PdfVal::Str(b"k_indirect".to_vec()));
        for &pid in &[p0, p1] {
            b.set_object(
                pid,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Page")),
                    (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
                    (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                    (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
                ]),
            );
        }
        b.set_object(
            kid_id,
            PdfVal::Dict(vec![
                (
                    b"Limits".to_vec(),
                    PdfVal::Array(vec![
                        PdfVal::Str(b"a_drop".to_vec()),
                        PdfVal::Str(b"k_indirect".to_vec()),
                    ]),
                ),
                (
                    b"Names".to_vec(),
                    PdfVal::Array(vec![
                        PdfVal::Str(b"a_drop".to_vec()),
                        PdfVal::Array(vec![PdfVal::obj_ref(p0), PdfVal::name(b"Fit")]),
                        PdfVal::obj_ref(ind_key),
                        PdfVal::Array(vec![PdfVal::obj_ref(p1), PdfVal::name(b"Fit")]),
                    ]),
                ),
            ]),
        );
        b.set_object(
            pages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (
                    b"Kids".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(p0), PdfVal::obj_ref(p1)]),
                ),
                (b"Count".to_vec(), PdfVal::Int(2)),
            ]),
        );
        b.set_object(
            cat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(pages)),
                (
                    b"Names".to_vec(),
                    PdfVal::Dict(vec![(
                        b"Dests".to_vec(),
                        PdfVal::Dict(vec![(
                            b"Kids".to_vec(),
                            PdfVal::Array(vec![PdfVal::obj_ref(kid_id)]),
                        )]),
                    )]),
                ),
            ]),
        );
        b.set_catalog_id(cat);
        let src = Document::open(b.finish_compact(Limits::standalone()).unwrap(), Limits::standalone()).unwrap();
        let ex = Document::open(extract_pages(&src, &[1]).unwrap(), Limits::standalone()).unwrap();
        let ex_cat = ex.raw_pdf().xref().get::<HDict<'_>>(ex.raw_pdf().xref().root_id()).unwrap();
        let ex_kids: Vec<HDict<'_>> = ex_cat
            .get::<HDict<'_>>(b"Names")
            .unwrap()
            .get::<HDict<'_>>(b"Dests")
            .unwrap()
            .get::<HArray<'_>>(b"Kids")
            .expect("branch with indirect surviving key must NOT be dropped")
            .iter::<HDict<'_>>()
            .collect();
        assert_eq!(ex_kids.len(), 1);
        let lims: Vec<String> = ex_kids[0]
            .get::<HArray<'_>>(b"Limits")
            .unwrap()
            .iter::<HObject<'_>>()
            .filter_map(|o| match o {
                HObject::String(s) => Some(String::from_utf8_lossy(s.as_bytes()).into_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(lims, vec!["k_indirect", "k_indirect"]);

        // 2. P1-06 + Round 7: Indirect secondary `/Dest` (String -> `/Names /Dests` ONLY),
        //    indirect `/A /S` (`/GoTo` as indirect ref!) + indirect `/D` (String -> `/Names /Dests` ONLY),
        //    with conflicting legacy `/Dests` entries pointing to opposite pages to verify strict
        //    Name-vs-String registry separation!
        let base_bytes = make_labeled_multi_page_pdf(&["Base0"], false);
        let mut sb = PdfBuilder::new();
        let scat = sb.alloc_id();
        let spages = sb.alloc_id();
        let sp0 = sb.alloc_id();
        let sp1 = sb.alloc_id();
        let s_dest_keep = sb.alloc_id();
        let s_dest_drop = sb.alloc_id();
        let s_goto_name = sb.alloc_id();
        let slink_ind_dest = sb.alloc_id();
        let slink_ind_goto = sb.alloc_id();
        sb.set_object(s_dest_keep, PdfVal::Str(b"ind_keep".to_vec()));
        sb.set_object(s_dest_drop, PdfVal::Str(b"ind_drop".to_vec()));
        sb.set_object(s_goto_name, PdfVal::name(b"GoTo"));
        sb.set_object(
            slink_ind_dest,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Annot")),
                (b"Subtype".to_vec(), PdfVal::name(b"Link")),
                (b"Rect".to_vec(), PdfVal::rect(0.0, 0.0, 40.0, 20.0)),
                (b"Dest".to_vec(), PdfVal::obj_ref(s_dest_keep)),
            ]),
        );
        sb.set_object(
            slink_ind_goto,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Annot")),
                (b"Subtype".to_vec(), PdfVal::name(b"Link")),
                (b"Rect".to_vec(), PdfVal::rect(0.0, 30.0, 40.0, 50.0)),
                (
                    b"A".to_vec(),
                    PdfVal::Dict(vec![
                        (b"S".to_vec(), PdfVal::obj_ref(s_goto_name)),
                        (b"D".to_vec(), PdfVal::obj_ref(s_dest_drop)),
                    ]),
                ),
            ]),
        );
        sb.set_object(
            sp0,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(spages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
                (
                    b"Annots".to_vec(),
                    PdfVal::Array(vec![
                        PdfVal::obj_ref(slink_ind_dest),
                        PdfVal::obj_ref(slink_ind_goto),
                    ]),
                ),
            ]),
        );
        sb.set_object(
            sp1,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(spages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
            ]),
        );
        sb.set_object(
            spages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (
                    b"Kids".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(sp0), PdfVal::obj_ref(sp1)]),
                ),
                (b"Count".to_vec(), PdfVal::Int(2)),
            ]),
        );
        sb.set_object(
            scat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(spages)),
                // Conflicting legacy `/Dests` maps opposite pages so String lookup MUST hit `/Names /Dests`!
                (
                    b"Dests".to_vec(),
                    PdfVal::Dict(vec![
                        (
                            b"ind_keep".to_vec(),
                            PdfVal::Array(vec![PdfVal::obj_ref(sp1), PdfVal::name(b"Fit")]),
                        ),
                        (
                            b"ind_drop".to_vec(),
                            PdfVal::Array(vec![PdfVal::obj_ref(sp0), PdfVal::name(b"Fit")]),
                        ),
                    ]),
                ),
                (
                    b"Names".to_vec(),
                    PdfVal::Dict(vec![(
                        b"Dests".to_vec(),
                        PdfVal::Dict(vec![(
                            b"Names".to_vec(),
                            PdfVal::Array(vec![
                                PdfVal::Str(b"ind_drop".to_vec()),
                                PdfVal::Array(vec![PdfVal::obj_ref(sp1), PdfVal::name(b"Fit")]),
                                PdfVal::Str(b"ind_keep".to_vec()),
                                PdfVal::Array(vec![PdfVal::obj_ref(sp0), PdfVal::name(b"Fit")]),
                            ]),
                        )]),
                    )]),
                ),
            ]),
        );
        sb.set_catalog_id(scat);
        let sec_ind =
            Arc::new(Document::open(sb.finish_compact(Limits::standalone()).unwrap(), Limits::standalone()).unwrap());
        for mode in [SaveMode::Compact, SaveMode::Incremental] {
            let mut sess = EditSession::open(base_bytes.clone(), Limits::standalone()).unwrap();
            sess.insert_from_document(1, Arc::clone(&sec_ind), Some(&[0])).unwrap();
            let out_doc = Document::open(sess.save_bytes(mode).unwrap(), Limits::standalone()).unwrap();
            let annots: Vec<HDict<'_>> = out_doc.raw_pdf().pages()[1]
                .raw()
                .get::<HArray<'_>>(b"Annots")
                .unwrap()
                .iter::<HDict<'_>>()
                .collect();
            assert!(
                annots[0].get::<HArray<'_>>(b"Dest").is_some(),
                "indirect secondary /Dest must resolve to explicit array in {mode:?}"
            );
            assert!(
                annots[1].get::<HDict<'_>>(b"A").is_none(),
                "indirect secondary /A /GoTo targeting excluded page must be stripped in {mode:?}"
            );
        }

        // 3. P2-05: Visual-only replacement source with `/AcroForm` MUST NOT introduce orphan widgets!
        let mut vb = PdfBuilder::new();
        let vcat = vb.alloc_id();
        let vpages = vb.alloc_id();
        let vp0 = vb.alloc_id();
        let vw = vb.alloc_id();
        vb.set_object(
            vw,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Annot")),
                (b"Subtype".to_vec(), PdfVal::name(b"Widget")),
                (b"FT".to_vec(), PdfVal::name(b"Tx")),
                (b"T".to_vec(), PdfVal::Str(b"OrphanWidget".to_vec())),
                (b"Rect".to_vec(), PdfVal::rect(0.0, 0.0, 80.0, 20.0)),
                (b"P".to_vec(), PdfVal::obj_ref(vp0)),
            ]),
        );
        vb.set_object(
            vp0,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(vpages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
                (b"Annots".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(vw)])),
            ]),
        );
        vb.set_object(
            vpages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(vp0)])),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        vb.set_object(
            vcat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(vpages)),
                (
                    b"AcroForm".to_vec(),
                    PdfVal::Dict(vec![(
                        b"Fields".to_vec(),
                        PdfVal::Array(vec![PdfVal::obj_ref(vw)]),
                    )]),
                ),
            ]),
        );
        vb.set_catalog_id(vcat);
        let visual_src =
            Arc::new(Document::open(vb.finish_compact(Limits::standalone()).unwrap(), Limits::standalone()).unwrap());
        let mut s_rep = EditSession::open(base_bytes, Limits::standalone()).unwrap();
        s_rep
            .replace_pages(&[0], visual_src, &[0])
            .unwrap();
        let rep_doc = Document::open(s_rep.save_bytes(SaveMode::Compact).unwrap(), Limits::standalone()).unwrap();
        let rep_cat = rep_doc
            .raw_pdf()
            .xref()
            .get::<HDict<'_>>(rep_doc.raw_pdf().xref().root_id())
            .unwrap();
        assert!(
            rep_cat.get::<HDict<'_>>(b"AcroForm").is_none(),
            "visual-only replacement source must NOT adopt orphan /AcroForm widgets"
        );

        // 4. Round 8 (P2): Base-document cleanup tracks `/Dests` (Name) and `/Names /Dests` (Str)
        //    separately so a surviving legacy `/Dests /foo` never masks a deleted `(foo)` target!
        let mut bb = PdfBuilder::new();
        let bcat = bb.alloc_id();
        let bpages = bb.alloc_id();
        let bp0 = bb.alloc_id();
        let bp1 = bb.alloc_id();
        let blink_name = bb.alloc_id();
        let blink_str = bb.alloc_id();
        bb.set_object(
            blink_name,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Annot")),
                (b"Subtype".to_vec(), PdfVal::name(b"Link")),
                (b"Rect".to_vec(), PdfVal::rect(0.0, 0.0, 40.0, 20.0)),
                (b"Dest".to_vec(), PdfVal::name(b"foo")),
            ]),
        );
        bb.set_object(
            blink_str,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Annot")),
                (b"Subtype".to_vec(), PdfVal::name(b"Link")),
                (b"Rect".to_vec(), PdfVal::rect(0.0, 30.0, 40.0, 50.0)),
                (b"Dest".to_vec(), PdfVal::Str(b"foo".to_vec())),
            ]),
        );
        bb.set_object(
            bp0,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(bpages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
                (
                    b"Annots".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(blink_name), PdfVal::obj_ref(blink_str)]),
                ),
            ]),
        );
        bb.set_object(
            bp1,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(bpages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
            ]),
        );
        bb.set_object(
            bpages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (
                    b"Kids".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(bp0), PdfVal::obj_ref(bp1)]),
                ),
                (b"Count".to_vec(), PdfVal::Int(2)),
            ]),
        );
        bb.set_object(
            bcat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(bpages)),
                (
                    b"Dests".to_vec(),
                    PdfVal::Dict(vec![(
                        b"foo".to_vec(),
                        PdfVal::Array(vec![PdfVal::obj_ref(bp0), PdfVal::name(b"Fit")]),
                    )]),
                ),
                (
                    b"Names".to_vec(),
                    PdfVal::Dict(vec![(
                        b"Dests".to_vec(),
                        PdfVal::Dict(vec![(
                            b"Names".to_vec(),
                            PdfVal::Array(vec![
                                PdfVal::Str(b"foo".to_vec()),
                                PdfVal::Array(vec![PdfVal::obj_ref(bp1), PdfVal::name(b"Fit")]),
                            ]),
                        )]),
                    )]),
                ),
            ]),
        );
        bb.set_catalog_id(bcat);
        let base_reg_bytes = bb.finish_compact(Limits::standalone()).unwrap();
        for mode in [SaveMode::Compact, SaveMode::Incremental] {
            let mut s_reg = EditSession::open(base_reg_bytes.clone(), Limits::standalone()).unwrap();
            s_reg.delete_pages(&[1]).unwrap();
            let out = Document::open(s_reg.save_bytes(mode).unwrap(), Limits::standalone()).unwrap();
            let annots: Vec<HDict<'_>> = out.raw_pdf().pages()[0]
                .raw()
                .get::<HArray<'_>>(b"Annots")
                .unwrap()
                .iter::<HDict<'_>>()
                .collect();
            assert!(
                matches!(annots[0].get::<HObject<'_>>(b"Dest"), Some(HObject::Name(n)) if n.as_ref() == b"foo"),
                "surviving legacy /Dests /foo must remain intact in {mode:?}"
            );
            assert!(
                annots[1].get::<HObject<'_>>(b"Dest").is_none(),
                "deleted /Names /Dests (foo) must be stripped even when legacy /Dests /foo survives in {mode:?}"
            );
        }

        // 5. Round 9 (P2): Bookmark destination remapping & outline extraction track legacy
        //    `/Dests` (Name) and `/Names /Dests` (String) separately in both save modes.
        let mut ob = PdfBuilder::new();
        let ocat = ob.alloc_id();
        let opages = ob.alloc_id();
        let op0 = ob.alloc_id();
        let op1 = ob.alloc_id();
        let outlines_root = ob.alloc_id();
        let bm_foo_name = ob.alloc_id();
        let bm_foo_str = ob.alloc_id();
        let bm_foo_goto_name = ob.alloc_id();
        let bm_foo_goto_str = ob.alloc_id();
        let bm_bar_name = ob.alloc_id();
        let bm_bar_str = ob.alloc_id();
        let bm_bar_goto_name = ob.alloc_id();
        let bm_bar_goto_str = ob.alloc_id();
        ob.set_object(
            op0,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(opages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
            ]),
        );
        ob.set_object(
            op1,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(opages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
            ]),
        );
        ob.set_object(
            opages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (
                    b"Kids".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(op0), PdfVal::obj_ref(op1)]),
                ),
                (b"Count".to_vec(), PdfVal::Int(2)),
            ]),
        );
        // 6 sibling bookmarks covering /Dest and /A /GoTo /D for both collision directions:
        // - legacy /foo -> op0 (survives), name-tree (foo) -> op1 (deleted)
        // - legacy /bar -> op1 (deleted),  name-tree (bar) -> op0 (survives)
        ob.set_object(
            bm_foo_name,
            PdfVal::Dict(vec![
                (b"Title".to_vec(), PdfVal::text_str("FooNameKeep")),
                (b"Parent".to_vec(), PdfVal::obj_ref(outlines_root)),
                (b"Next".to_vec(), PdfVal::obj_ref(bm_foo_str)),
                (b"Dest".to_vec(), PdfVal::name(b"foo")),
            ]),
        );
        ob.set_object(
            bm_foo_str,
            PdfVal::Dict(vec![
                (b"Title".to_vec(), PdfVal::text_str("FooStrDrop")),
                (b"Parent".to_vec(), PdfVal::obj_ref(outlines_root)),
                (b"Prev".to_vec(), PdfVal::obj_ref(bm_foo_name)),
                (b"Next".to_vec(), PdfVal::obj_ref(bm_foo_goto_name)),
                (b"Dest".to_vec(), PdfVal::Str(b"foo".to_vec())),
            ]),
        );
        ob.set_object(
            bm_foo_goto_name,
            PdfVal::Dict(vec![
                (b"Title".to_vec(), PdfVal::text_str("FooGotoNameKeep")),
                (b"Parent".to_vec(), PdfVal::obj_ref(outlines_root)),
                (b"Prev".to_vec(), PdfVal::obj_ref(bm_foo_str)),
                (b"Next".to_vec(), PdfVal::obj_ref(bm_foo_goto_str)),
                (
                    b"A".to_vec(),
                    PdfVal::Dict(vec![
                        (b"S".to_vec(), PdfVal::name(b"GoTo")),
                        (b"D".to_vec(), PdfVal::name(b"foo")),
                    ]),
                ),
            ]),
        );
        ob.set_object(
            bm_foo_goto_str,
            PdfVal::Dict(vec![
                (b"Title".to_vec(), PdfVal::text_str("FooGotoStrDrop")),
                (b"Parent".to_vec(), PdfVal::obj_ref(outlines_root)),
                (b"Prev".to_vec(), PdfVal::obj_ref(bm_foo_goto_name)),
                (b"Next".to_vec(), PdfVal::obj_ref(bm_bar_name)),
                (
                    b"A".to_vec(),
                    PdfVal::Dict(vec![
                        (b"S".to_vec(), PdfVal::name(b"GoTo")),
                        (b"D".to_vec(), PdfVal::Str(b"foo".to_vec())),
                    ]),
                ),
            ]),
        );
        ob.set_object(
            bm_bar_name,
            PdfVal::Dict(vec![
                (b"Title".to_vec(), PdfVal::text_str("BarNameDrop")),
                (b"Parent".to_vec(), PdfVal::obj_ref(outlines_root)),
                (b"Prev".to_vec(), PdfVal::obj_ref(bm_foo_goto_str)),
                (b"Next".to_vec(), PdfVal::obj_ref(bm_bar_str)),
                (b"Dest".to_vec(), PdfVal::name(b"bar")),
            ]),
        );
        ob.set_object(
            bm_bar_str,
            PdfVal::Dict(vec![
                (b"Title".to_vec(), PdfVal::text_str("BarStrKeep")),
                (b"Parent".to_vec(), PdfVal::obj_ref(outlines_root)),
                (b"Prev".to_vec(), PdfVal::obj_ref(bm_bar_name)),
                (b"Next".to_vec(), PdfVal::obj_ref(bm_bar_goto_name)),
                (b"Dest".to_vec(), PdfVal::Str(b"bar".to_vec())),
            ]),
        );
        ob.set_object(
            bm_bar_goto_name,
            PdfVal::Dict(vec![
                (b"Title".to_vec(), PdfVal::text_str("BarGotoNameDrop")),
                (b"Parent".to_vec(), PdfVal::obj_ref(outlines_root)),
                (b"Prev".to_vec(), PdfVal::obj_ref(bm_bar_str)),
                (b"Next".to_vec(), PdfVal::obj_ref(bm_bar_goto_str)),
                (
                    b"A".to_vec(),
                    PdfVal::Dict(vec![
                        (b"S".to_vec(), PdfVal::name(b"GoTo")),
                        (b"D".to_vec(), PdfVal::name(b"bar")),
                    ]),
                ),
            ]),
        );
        ob.set_object(
            bm_bar_goto_str,
            PdfVal::Dict(vec![
                (b"Title".to_vec(), PdfVal::text_str("BarGotoStrKeep")),
                (b"Parent".to_vec(), PdfVal::obj_ref(outlines_root)),
                (b"Prev".to_vec(), PdfVal::obj_ref(bm_bar_goto_name)),
                (
                    b"A".to_vec(),
                    PdfVal::Dict(vec![
                        (b"S".to_vec(), PdfVal::name(b"GoTo")),
                        (b"D".to_vec(), PdfVal::Str(b"bar".to_vec())),
                    ]),
                ),
            ]),
        );
        ob.set_object(
            outlines_root,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Outlines")),
                (b"First".to_vec(), PdfVal::obj_ref(bm_foo_name)),
                (b"Last".to_vec(), PdfVal::obj_ref(bm_bar_goto_str)),
                (b"Count".to_vec(), PdfVal::Int(8)),
            ]),
        );
        ob.set_object(
            ocat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(opages)),
                (b"Outlines".to_vec(), PdfVal::obj_ref(outlines_root)),
                (
                    b"Dests".to_vec(),
                    PdfVal::Dict(vec![
                        (
                            b"foo".to_vec(),
                            PdfVal::Array(vec![PdfVal::obj_ref(op0), PdfVal::name(b"Fit")]),
                        ),
                        (
                            b"bar".to_vec(),
                            PdfVal::Array(vec![PdfVal::obj_ref(op1), PdfVal::name(b"Fit")]),
                        ),
                    ]),
                ),
                (
                    b"Names".to_vec(),
                    PdfVal::Dict(vec![(
                        b"Dests".to_vec(),
                        PdfVal::Dict(vec![(
                            b"Names".to_vec(),
                            PdfVal::Array(vec![
                                PdfVal::Str(b"bar".to_vec()),
                                PdfVal::Array(vec![PdfVal::obj_ref(op0), PdfVal::name(b"Fit")]),
                                PdfVal::Str(b"foo".to_vec()),
                                PdfVal::Array(vec![PdfVal::obj_ref(op1), PdfVal::name(b"Fit")]),
                            ]),
                        )]),
                    )]),
                ),
            ]),
        );
        ob.set_catalog_id(ocat);
        let bm_reg_bytes = ob.finish_compact(Limits::standalone()).unwrap();
        // Read-only outline resolution must already separate Name vs String registries.
        let bm_orig = Document::open(bm_reg_bytes.clone(), Limits::standalone()).unwrap();
        let orig_pages: Vec<(&str, Option<usize>)> = bm_orig
            .outline()
            .iter()
            .map(|o| (o.title.as_str(), o.page))
            .collect();
        assert_eq!(
            orig_pages,
            vec![
                ("FooNameKeep", Some(0)),
                ("FooStrDrop", Some(1)),
                ("FooGotoNameKeep", Some(0)),
                ("FooGotoStrDrop", Some(1)),
                ("BarNameDrop", Some(1)),
                ("BarStrKeep", Some(0)),
                ("BarGotoNameDrop", Some(1)),
                ("BarGotoStrKeep", Some(0)),
            ]
        );
        // Deleting page 1 must preserve the 4 page-0 bookmarks and prune the 4 page-1 bookmarks
        // in both Compact and Incremental save modes.
        for mode in [SaveMode::Compact, SaveMode::Incremental] {
            let mut s_bm = EditSession::open(bm_reg_bytes.clone(), Limits::standalone()).unwrap();
            s_bm.delete_pages(&[1]).unwrap();
            let out = Document::open(s_bm.save_bytes(mode).unwrap(), Limits::standalone()).unwrap();
            let kept: Vec<(&str, Option<usize>)> = out
                .outline()
                .iter()
                .map(|o| (o.title.as_str(), o.page))
                .collect();
            assert_eq!(
                kept,
                vec![
                    ("FooNameKeep", Some(0)),
                    ("FooGotoNameKeep", Some(0)),
                    ("BarStrKeep", Some(0)),
                    ("BarGotoStrKeep", Some(0)),
                ],
                "bookmark registry collision remapping must separate /Dests (Name) and /Names /Dests (String) in {mode:?}"
            );
        }

        // 6. Round 10 (P2): Oversized outline destination names and truncated named-dest tables
        //    must fail closed with `Error::BudgetExceeded` rather than silently dropping bookmarks.
        let tight = Limits {
            max_string_bytes: 16,
            ..Limits::standalone()
        };
        let mut lb = PdfBuilder::new();
        let lcat = lb.alloc_id();
        let lpages = lb.alloc_id();
        let lp0 = lb.alloc_id();
        let lp1 = lb.alloc_id();
        let lout = lb.alloc_id();
        let lbm = lb.alloc_id();
        lb.set_object(
            lp0,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(lpages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
            ]),
        );
        lb.set_object(
            lp1,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(lpages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
            ]),
        );
        lb.set_object(
            lpages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (
                    b"Kids".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(lp0), PdfVal::obj_ref(lp1)]),
                ),
                (b"Count".to_vec(), PdfVal::Int(2)),
            ]),
        );
        // Bookmark references a 32-byte key (> tight.max_string_bytes == 16) while `/Dests` itself
        // only has a short key so `EditSession::open(..., tight)` succeeds and `save_bytes` hits
        // the `resolve_named` length guard.
        lb.set_object(
            lbm,
            PdfVal::Dict(vec![
                (b"Title".to_vec(), PdfVal::text_str("LongDestBm")),
                (b"Parent".to_vec(), PdfVal::obj_ref(lout)),
                (b"Dest".to_vec(), PdfVal::Str(vec![b'x'; 32])),
            ]),
        );
        lb.set_object(
            lout,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Outlines")),
                (b"First".to_vec(), PdfVal::obj_ref(lbm)),
                (b"Last".to_vec(), PdfVal::obj_ref(lbm)),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        lb.set_object(
            lcat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(lpages)),
                (b"Outlines".to_vec(), PdfVal::obj_ref(lout)),
                (
                    b"Dests".to_vec(),
                    PdfVal::Dict(vec![(
                        b"short".to_vec(),
                        PdfVal::Array(vec![PdfVal::obj_ref(lp0), PdfVal::name(b"Fit")]),
                    )]),
                ),
            ]),
        );
        lb.set_catalog_id(lcat);
        let long_bm_bytes = lb.finish_compact(Limits::standalone()).unwrap();
        for mode in [SaveMode::Compact, SaveMode::Incremental] {
            let mut s_long = EditSession::open(long_bm_bytes.clone(), tight).unwrap();
            s_long.delete_pages(&[1]).unwrap();
            let err = s_long
                .save_bytes(mode)
                .expect_err("oversized outline destination name must fail closed with BudgetExceeded");
            assert!(
                matches!(err, Error::BudgetExceeded(_)),
                "expected BudgetExceeded for oversized outline dest in {mode:?}, got {err:?}"
            );
        }

        // Also verify `dests_truncated` fails closed when a bookmark targets a missing entry
        // in a truncated `/Names /Dests` table (e.g., another entry exceeded `max_string_bytes`).
        let mut tb = PdfBuilder::new();
        let tcat = tb.alloc_id();
        let tpages = tb.alloc_id();
        let tp0 = tb.alloc_id();
        let tout = tb.alloc_id();
        let tbm = tb.alloc_id();
        tb.set_object(
            tp0,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(tpages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 612.0, 792.0)),
                (b"Resources".to_vec(), PdfVal::Dict(Vec::new())),
            ]),
        );
        tb.set_object(
            tpages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(tp0)])),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        tb.set_object(
            tbm,
            PdfVal::Dict(vec![
                (b"Title".to_vec(), PdfVal::text_str("ShortMissing")),
                (b"Parent".to_vec(), PdfVal::obj_ref(tout)),
                (b"Dest".to_vec(), PdfVal::Str(b"missing".to_vec())),
            ]),
        );
        tb.set_object(
            tout,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Outlines")),
                (b"First".to_vec(), PdfVal::obj_ref(tbm)),
                (b"Last".to_vec(), PdfVal::obj_ref(tbm)),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        tb.set_object(
            tcat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(tpages)),
                (b"Outlines".to_vec(), PdfVal::obj_ref(tout)),
                (
                    b"Names".to_vec(),
                    PdfVal::Dict(vec![(
                        b"Dests".to_vec(),
                        PdfVal::Dict(vec![(
                            b"Names".to_vec(),
                            PdfVal::Array(vec![
                                PdfVal::Str(vec![b'z'; 32]),
                                PdfVal::Array(vec![PdfVal::obj_ref(tp0), PdfVal::name(b"Fit")]),
                            ]),
                        )]),
                    )]),
                ),
            ]),
        );
        tb.set_catalog_id(tcat);
        let trunc_doc =
            Document::open(tb.finish_compact(Limits::standalone()).unwrap(), Limits::standalone())
                .unwrap();
        let mut idx_map = HashMap::new();
        idx_map.insert(0usize, (tp0, 0u16));
        let Err(err) = extract_remapped_outline_forest(
            &trunc_doc,
            &HashMap::new(),
            &idx_map,
            true,
            None,
            tight,
        ) else {
            panic!("truncated named destination table must fail closed with BudgetExceeded");
        };
        assert!(
            matches!(err, Error::BudgetExceeded(_)),
            "expected BudgetExceeded on truncated dests table, got {err:?}"
        );
    }
}
