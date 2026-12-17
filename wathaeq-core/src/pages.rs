// SPDX-License-Identifier: MPL-2.0
//! Acrobat-parity page organization, page labels, cropping, merging, splitting,
//! replacement, and command-pattern Undo/Redo editing session for Wathaeq Phase 2.

use crate::document::Document;
use crate::error::{Error, Result};
use crate::image_io::decode_image;
use crate::limits::Limits;
use crate::outline::OutlineItem;
use crate::security::decode_pdf_string_bounded;
use crate::writer::{
    convert_dict_preserving_refs, estimate_prev_xref_size, find_trailer_info_id,
    write_incremental_update, PdfBuilder, PdfCopier, PdfVal, SaveMode,
};
use hayro_syntax::object::{Array as HArray, Dict as HDict, MaybeRef, Name as HName, Object as HObject, ObjectIdentifier};
use hayro_syntax::page::Rotation;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

/// Maximum Undo/Redo history depth retained per `EditSession`.
pub const MAX_UNDO_HISTORY: usize = 100;

/// Standard and custom PDF page sizes in points (`1 pt = 1/72 inch`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PageSize {
    /// US Letter (`612 × 792 pt`, 8.5 × 11 in).
    Letter,
    /// ISO A4 (`595.28 × 841.89 pt`, 210 × 297 mm).
    A4,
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
    Ok(set.into_iter().collect())
}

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
            out.push(parse_one_based(token, page_count)?);
        }
    }
    Ok(out)
}

fn parse_one_based(token: &str, page_count: usize) -> Result<usize> {
    let n = token
        .parse::<usize>()
        .map_err(|_| Error::InvalidPdf(format!("invalid page number '{token}'")))?;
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

/// Format an integer `>= 1` as Roman numerals.
fn to_roman(mut n: u32, upper: bool) -> String {
    const TABLE: &[(u32, &str)] = &[
        (1000, "M"), (900, "CM"), (500, "D"), (400, "CD"),
        (100, "C"), (90, "XC"), (50, "L"), (40, "XL"),
        (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I"),
    ];
    let mut s = String::new();
    for &(val, sym) in TABLE {
        while n >= val {
            s.push_str(sym);
            n -= val;
        }
    }
    if upper { s } else { s.to_ascii_lowercase() }
}

/// Format an integer `>= 1` using ISO 32000-1 Table 159 alphabetic labeling (`A..Z, AA..ZZ`).
fn to_pdf_alpha(n: u32, upper: bool) -> String {
    if n == 0 {
        return String::new();
    }
    let idx = (n - 1) % 26;
    let repeat = ((n - 1) / 26) as usize + 1;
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
    let num = range
        .start_num
        .saturating_add((page_idx - range.start_page) as u32);
    let suffix = match range.style {
        PageLabelStyle::Decimal => num.to_string(),
        PageLabelStyle::UpperRoman => to_roman(num, true),
        PageLabelStyle::LowerRoman => to_roman(num, false),
        PageLabelStyle::UpperAlpha => to_pdf_alpha(num, true),
        PageLabelStyle::LowerAlpha => to_pdf_alpha(num, false),
        PageLabelStyle::ArabicIndic => to_arabic_indic(num),
        PageLabelStyle::None => String::new(),
    };
    format!("{}{}", range.prefix, suffix)
}

/// Read `/PageLabels` from `doc`'s catalog number tree (if present).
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
    collect_page_label_tree(&labels_tree, 0, doc.limits(), &mut out);
    out.sort_by_key(|r| r.start_page);
    out.dedup_by_key(|r| r.start_page);
    out
}

fn collect_page_label_tree(
    node: &HDict<'_>,
    depth: usize,
    limits: Limits,
    out: &mut Vec<PageLabelRange>,
) {
    if depth >= limits.max_depth || out.len() >= limits.max_pages {
        return;
    }
    if let Some(nums) = node.get::<HArray<'_>>(b"Nums") {
        let mut iter = nums.iter::<HObject<'_>>();
        while let (Some(k_obj), Some(v_obj)) = (iter.next(), iter.next()) {
            if out.len() >= limits.max_pages {
                break;
            }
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
                .map(|s| decode_pdf_string_bounded(s.as_bytes(), limits.max_string_bytes))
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
        for kid in kids.filter_iter::<HDict<'_>>() {
            collect_page_label_tree(&kid, depth + 1, limits, out);
        }
    }
}

/// Build a PDF `/PageLabels` number-tree dictionary from `ranges` (for `page_count` pages).
pub(crate) fn build_page_labels_dict(ranges: &[PageLabelRange], page_count: usize) -> PdfVal {
    let mut sorted: Vec<PageLabelRange> = ranges
        .iter()
        .filter(|r| r.start_page < page_count)
        .cloned()
        .collect();
    sorted.sort_by_key(|r| r.start_page);
    sorted.dedup_by_key(|r| r.start_page);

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

/// Filter and remap `outline` items through `old_to_new_page`, pruning dangling bookmarks whose
/// target page was deleted or omitted.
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
#[derive(Debug, Clone)]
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
    /// Replaced page: visuals from `visual_source` while preserving `/Annots` from `base_page`.
    Replaced {
        /// Visual content/resources source.
        visual_source_idx: usize,
        visual_page_idx: usize,
        /// Original base page whose `/Annots` (links/comments) are preserved.
        annot_source_idx: usize,
        annot_page_idx: usize,
    },
}

/// Logical state of one page in the editable document.
#[derive(Debug, Clone)]
pub(crate) struct PageSlot {
    pub origin: PageOrigin,
    /// Additional permanent clockwise rotation delta applied on top of inherent `/Rotate` (`0, 90, 180, 270`).
    pub rotation_delta: u16,
    /// Optional explicit `/CropBox` override.
    pub crop_override: Option<PdfBox>,
    /// Stable origin index in the base document (if derived from base page `i`) for bookmark remapping.
    pub base_page_index: Option<usize>,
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

/// Complete undoable snapshot of document mutations (cheap to clone: only page slots & metadata).
#[derive(Debug, Clone)]
struct DocumentPatch {
    pages: Vec<PageSlot>,
    page_labels: Option<Vec<PageLabelRange>>,
    overlays: Vec<OverlayLayer>,
    /// True if any structural change occurred beyond in-place base-page rotation/crop/labels/overlays.
    structural_edit: bool,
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

/// High-level editable session over an open PDF `Document`, providing Acrobat-parity page
/// organization, overlays, non-destructive Undo/Redo, and Incremental or Compact/GC saving.
pub struct EditSession {
    sources: Vec<Arc<Document>>,
    base_bytes: Vec<u8>,
    images: Vec<Arc<crate::image_io::DecodedImage>>,
    limits: Limits,
    current: DocumentPatch,
    undo_stack: Vec<DocumentPatch>,
    redo_stack: Vec<DocumentPatch>,
    /// Monotonic edit generation counter; `saved_gen` tracks the last saved state for `is_dirty()`.
    generation: u64,
    saved_gen: u64,
    /// Stack of generations matching `undo_stack` and `redo_stack` so undoing back to saved state clears `dirty`.
    undo_gens: Vec<u64>,
    redo_gens: Vec<u64>,
}

impl EditSession {
    /// Start a new non-destructive editing session from raw PDF bytes under `limits`.
    pub fn open(bytes: Vec<u8>, limits: Limits) -> Result<Self> {
        Self::open_with_password(bytes, "", limits)
    }

    /// Start a new non-destructive editing session from raw PDF bytes with `password`.
    pub fn open_with_password(bytes: Vec<u8>, password: &str, limits: Limits) -> Result<Self> {
        let doc = Arc::new(Document::open_with_password(bytes.clone(), password, limits)?);
        Ok(Self::from_document(doc, bytes))
    }

    /// Start an editing session from an already-open `Arc<Document>` and its raw bytes.
    pub fn from_document(doc: Arc<Document>, base_bytes: Vec<u8>) -> Self {
        let limits = doc.limits();
        let pages = (0..doc.page_count())
            .map(|i| PageSlot {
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
        let page_labels = if existing_labels.is_empty() {
            None
        } else {
            Some(existing_labels)
        };
        Self {
            sources: vec![doc],
            base_bytes,
            images: Vec::new(),
            limits,
            current: DocumentPatch {
                pages,
                page_labels,
                overlays: Vec::new(),
                structural_edit: false,
            },
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            generation: 0,
            saved_gen: 0,
            undo_gens: Vec::new(),
            redo_gens: Vec::new(),
        }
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

    /// True if there are unsaved changes relative to the last `mark_saved()` / initial open.
    pub fn is_dirty(&self) -> bool {
        self.generation != self.saved_gen
    }

    /// Mark the current edit generation as saved to disk.
    pub fn mark_saved(&mut self) {
        self.saved_gen = self.generation;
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
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        let prev_gen = self.undo_gens.pop().unwrap_or(0);
        let cur = std::mem::replace(&mut self.current, prev);
        self.redo_stack.push(cur);
        self.redo_gens.push(self.generation);
        self.generation = prev_gen;
        true
    }

    /// Redo the last undone editing command. Returns `true` if a command was redone.
    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        let next_gen = self.redo_gens.pop().unwrap_or(self.generation + 1);
        let cur = std::mem::replace(&mut self.current, next);
        self.undo_stack.push(cur);
        self.undo_gens.push(self.generation);
        self.generation = next_gen;
        true
    }

    fn push_undo_checkpoint(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.remove(0);
            self.undo_gens.remove(0);
        }
        self.undo_stack.push(self.current.clone());
        self.undo_gens.push(self.generation);
        self.redo_stack.clear();
        self.redo_gens.clear();
        self.generation = self.generation.saturating_add(1);
    }

    /// Return current page summaries (for Organizer Grid UI & tests).
    pub fn page_summaries(&self) -> Vec<EditablePageSummary> {
        let labels = self.current.page_labels.as_deref().unwrap_or(&[]);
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
        if !delta_degrees.is_multiple_of(90) {
            return Err(Error::InvalidPdf(format!(
                "rotation must be a multiple of 90 degrees, got {delta_degrees}"
            )));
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
        let blank = PageSlot {
            origin: PageOrigin::Blank { width, height },
            rotation_delta: 0,
            crop_override: None,
            base_page_index: None,
        };
        for offset in 0..count {
            self.current.pages.insert(pos + offset, blank.clone());
        }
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
            self.current.pages.insert(
                pos + offset,
                PageSlot {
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
        self.current.pages.insert(
            pos,
            PageSlot {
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
        self.current.structural_edit = true;
        Ok(())
    }

    /// Apply `/CropBox` to `selected` pages (clamped strictly to each page's `/MediaBox`).
    pub fn crop_pages(&mut self, selected: &[usize], spec: CropSpec) -> Result<()> {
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
    pub fn replace_pages(
        &mut self,
        target_pages: &[usize],
        replacement_doc: Arc<Document>,
        replacement_pages: &[usize],
    ) -> Result<()> {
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
            let (annot_src, annot_page) = match prev.origin {
                PageOrigin::SourcePage { source_idx, page_idx } => (source_idx, page_idx),
                PageOrigin::Replaced { annot_source_idx, annot_page_idx, .. } => {
                    (annot_source_idx, annot_page_idx)
                }
                _ => (visual_source_idx, rep_idx),
            };
            self.current.pages[target_idx] = PageSlot {
                origin: PageOrigin::Replaced {
                    visual_source_idx,
                    visual_page_idx: rep_idx,
                    annot_source_idx: annot_src,
                    annot_page_idx: annot_page,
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
    pub fn set_page_labels(&mut self, ranges: Vec<PageLabelRange>) -> Result<()> {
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
            None
        } else {
            Some(ranges)
        };
        Ok(())
    }

    /// Current page labels configuration.
    pub fn page_labels(&self) -> &[PageLabelRange] {
        self.current.page_labels.as_deref().unwrap_or(&[])
    }

    /// Attach a non-destructive overlay layer (Header/Footer, Watermark/Background, or Bates).
    pub fn add_overlay(&mut self, layer: OverlayLayer) {
        self.push_undo_checkpoint();
        self.current.overlays.push(layer);
    }

    /// Remove all non-destructive overlays (or only Bates overlays when `bates_only` is `true`).
    pub fn remove_overlays(&mut self, bates_only: bool) {
        let has_any = if bates_only {
            self.current
                .overlays
                .iter()
                .any(|o| matches!(o, OverlayLayer::Bates(_)))
        } else {
            !self.current.overlays.is_empty()
        };
        if !has_any {
            return;
        }
        self.push_undo_checkpoint();
        if bates_only {
            self.current
                .overlays
                .retain(|o| !matches!(o, OverlayLayer::Bates(_)));
        } else {
            self.current.overlays.clear();
        }
    }

    /// Inspect active non-destructive overlays.
    pub fn overlays(&self) -> &[OverlayLayer] {
        &self.current.overlays
    }

    /// Materialize the current edited document to PDF bytes using `SaveMode::Incremental` or
    /// `SaveMode::Compact` (full rewrite + GC).
    #[tracing::instrument(level = "info", skip(self), fields(mode = ?mode, pages = self.current.pages.len()))]
    pub fn save_bytes(&self, mode: SaveMode) -> Result<Vec<u8>> {
        match mode {
            SaveMode::Compact => self.build_compact(),
            SaveMode::Incremental => self.build_incremental(),
        }
    }

    fn build_compact(&self) -> Result<Vec<u8>> {
        let mut builder = PdfBuilder::new();
        let catalog_id = builder.alloc_id();
        let pages_id = builder.alloc_id();

        let mut copiers: Vec<PdfCopier<'_>> = self
            .sources
            .iter()
            .map(|doc| PdfCopier::new(doc.raw_pdf(), self.limits))
            .collect();

        // Pre-embed any inserted images once (deduplicated if referenced multiple times).
        let mut embedded_image_ids: HashMap<usize, u32> = HashMap::new();

        let mut page_ids = Vec::with_capacity(self.current.pages.len());
        let mut base_to_new_page_idx: HashMap<usize, usize> = HashMap::new();

        for (new_idx, slot) in self.current.pages.iter().enumerate() {
            if let Some(base_i) = slot.base_page_index {
                base_to_new_page_idx.entry(base_i).or_insert(new_idx);
            }

            let pid = match slot.origin {
                PageOrigin::SourcePage { source_idx, page_idx } => {
                    let pid = copiers[source_idx].import_page(page_idx, pages_id, &mut builder)?;
                    apply_slot_overrides(&mut builder, pid, slot);
                    pid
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
                    builder.add_object(PdfVal::Dict(dict))
                }
                PageOrigin::Image {
                    image_idx,
                    page_width,
                    page_height,
                    margin,
                } => {
                    let img = &self.images[image_idx];
                    let img_xobj_id = *embedded_image_ids
                        .entry(image_idx)
                        .or_insert_with(|| builder.embed_image_xobject(img));
                    build_image_page(
                        &mut builder,
                        pages_id,
                        img_xobj_id,
                        img.width,
                        img.height,
                        page_width,
                        page_height,
                        margin,
                        slot.rotation_delta,
                        slot.crop_override,
                    )
                }
                PageOrigin::Replaced {
                    visual_source_idx,
                    visual_page_idx,
                    annot_source_idx,
                    annot_page_idx,
                } => {
                    let pid = copiers[visual_source_idx].import_page(
                        visual_page_idx,
                        pages_id,
                        &mut builder,
                    )?;
                    // Replace `/Annots` with those preserved from the original target page!
                    if let Some(p_obj) = builder.get_object_mut(pid) {
                        p_obj.dict_remove(b"Annots");
                    }
                    let orig_raw = self.sources[annot_source_idx].raw_pdf().pages()[annot_page_idx].raw();
                    if let Some(annots_arr) = orig_raw.get::<HArray<'_>>(b"Annots") {
                        let mut preserved = Vec::new();
                        for elem in annots_arr.raw_iter() {
                            let maybe_d = match elem {
                                MaybeRef::Ref(r) => {
                                    self.sources[annot_source_idx].raw_pdf().xref().get::<HDict<'_>>(r.into())
                                }
                                MaybeRef::NotRef(HObject::Dict(d)) => Some(d),
                                _ => None,
                            };
                            if let Some(ad) = maybe_d {
                                let mut converted = copiers[annot_source_idx]
                                    .convert_dict(&ad, &mut builder, 1, &[b"P"])?;
                                converted.dict_set(b"P", PdfVal::obj_ref(pid));
                                let aid = builder.add_object(converted);
                                preserved.push(PdfVal::obj_ref(aid));
                            }
                        }
                        if !preserved.is_empty() {
                            if let Some(p_obj) = builder.get_object_mut(pid) {
                                p_obj.dict_set(b"Annots", PdfVal::Array(preserved));
                            }
                        }
                    }
                    apply_slot_overrides(&mut builder, pid, slot);
                    pid
                }
            };
            page_ids.push(pid);
        }

        // Apply any non-destructive overlay layers (Headers/Footers, Watermarks, Bates) as Form XObjects + OCGs.
        let mut ocg_ids = Vec::new();
        if !self.current.overlays.is_empty() {
            crate::overlay::apply_overlays_to_builder(
                &mut builder,
                &page_ids,
                &self.current.overlays,
                &mut ocg_ids,
                self.limits,
            )?;
        }

        // Write `/Pages` root node.
        let kids: Vec<PdfVal> = page_ids.iter().map(|&id| PdfVal::obj_ref(id)).collect();
        builder.set_object(
            pages_id,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(kids)),
                (b"Count".to_vec(), PdfVal::Int(page_ids.len() as i64)),
            ]),
        );

        // Preserve catalog entries from base document (`/AcroForm`, `/Metadata`, `/ViewerPreferences`, `/Lang`, etc.).
        let base_pdf = self.sources[0].raw_pdf();
        let base_xref = base_pdf.xref();
        let mut catalog = if let Some(base_cat) = base_xref.get::<HDict<'_>>(base_xref.root_id()) {
            copiers[0].convert_dict(
                &base_cat,
                &mut builder,
                0,
                &[b"Pages", b"Outlines", b"PageLabels", b"OCProperties"],
            )?
        } else {
            PdfVal::Dict(Vec::new())
        };
        catalog.dict_set(b"Type", PdfVal::name(b"Catalog"));
        catalog.dict_set(b"Pages", PdfVal::obj_ref(pages_id));

        // Rebuild `/Outlines` remapped to surviving pages (pruning dangling destinations).
        let remapped_bookmarks = remap_outline(self.sources[0].outline(), &base_to_new_page_idx);
        if let Some(outlines_id) = build_outlines(&mut builder, &remapped_bookmarks, &page_ids) {
            catalog.dict_set(b"Outlines", PdfVal::obj_ref(outlines_id));
        }

        // Write `/PageLabels` if configured.
        if let Some(labels) = &self.current.page_labels {
            if !labels.is_empty() {
                let labels_id =
                    builder.add_object(build_page_labels_dict(labels, page_ids.len()));
                catalog.dict_set(b"PageLabels", PdfVal::obj_ref(labels_id));
            }
        }

        // Register `/OCProperties` if overlays created Optional Content Groups.
        if !ocg_ids.is_empty() {
            let ocg_refs: Vec<PdfVal> = ocg_ids.iter().map(|&id| PdfVal::obj_ref(id)).collect();
            let d_dict = PdfVal::Dict(vec![
                (b"Order".to_vec(), PdfVal::Array(ocg_refs.clone())),
                (b"ON".to_vec(), PdfVal::Array(ocg_refs.clone())),
            ]);
            catalog.dict_set(
                b"OCProperties",
                PdfVal::Dict(vec![
                    (b"OCGs".to_vec(), PdfVal::Array(ocg_refs)),
                    (b"D".to_vec(), d_dict),
                ]),
            );
        }

        builder.set_object(catalog_id, catalog);
        builder.set_catalog_id(catalog_id);

        // Preserve `/Info` dictionary if present in the base trailer.
        if let Some(info_num) = find_trailer_info_id(&self.base_bytes) {
            let info_id = ObjectIdentifier::new(info_num, 0);
            if let Some(info_dict) = base_xref.get::<HDict<'_>>(info_id) {
                let copied_info = copiers[0].convert_dict(&info_dict, &mut builder, 0, &[])?;
                let new_info_id = builder.add_object(copied_info);
                builder.set_info_id(Some(new_info_id));
            }
        }

        builder.finish_compact(self.limits)
    }

    fn build_incremental(&self) -> Result<Vec<u8>> {
        let base_doc = &self.sources[0];
        let is_encrypted = base_doc.security_report().encryption.is_some();
        if is_encrypted {
            return Err(Error::EncryptionUnsupported(
                "incremental save is not supported on encrypted PDFs; use compact save".to_string(),
            ));
        }

        let base_pdf = base_doc.raw_pdf();
        let base_xref = base_pdf.xref();
        let root_id = base_xref.root_id().obj_number;
        let info_id = find_trailer_info_id(&self.base_bytes);
        let prev_size = estimate_prev_xref_size(base_pdf);

        let mut builder = PdfBuilder::with_start_id(prev_size);
        let mut updates: BTreeMap<u32, PdfVal> = BTreeMap::new();
        let mut extra_copiers: HashMap<usize, PdfCopier<'_>> = HashMap::new();
        let mut embedded_image_ids: HashMap<usize, u32> = HashMap::new();

        let needs_new_pages_tree = self.current.structural_edit;
        let new_pages_id = if needs_new_pages_tree {
            builder.alloc_id()
        } else {
            0
        };

        let mut page_ids = Vec::with_capacity(self.current.pages.len());
        let mut base_to_new_page_idx: HashMap<usize, usize> = HashMap::new();
        let mut catalog_dirty = needs_new_pages_tree || self.current.page_labels.is_some() || !self.current.overlays.is_empty();

        for (new_idx, slot) in self.current.pages.iter().enumerate() {
            if let Some(base_i) = slot.base_page_index {
                base_to_new_page_idx.entry(base_i).or_insert(new_idx);
            }

            match slot.origin {
                PageOrigin::SourcePage { source_idx: 0, page_idx } => {
                    let raw_page = &base_pdf.pages()[page_idx];
                    let orig_id = raw_page
                        .raw()
                        .obj_id()
                        .map(|o| o.obj_number)
                        .unwrap_or_else(|| builder.alloc_id());

                    let modified = slot.rotation_delta != 0
                        || slot.crop_override.is_some()
                        || needs_new_pages_tree
                        || !self.current.overlays.is_empty();

                    if modified {
                        let mut dict = convert_dict_preserving_refs(
                            raw_page.raw(),
                            self.limits.max_depth,
                            &[],
                        )?;
                        if needs_new_pages_tree {
                            dict.dict_set(b"Parent", PdfVal::obj_ref(new_pages_id));
                            // Ensure inherited MediaBox/Resources are materialized when re-parented.
                            if dict.dict_get(b"MediaBox").is_none() {
                                let mb = raw_page.media_box();
                                dict.dict_set(b"MediaBox", PdfVal::rect(mb.x0, mb.y0, mb.x1, mb.y1));
                            }
                        }
                        // Compute new rotation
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
                        builder.set_object(orig_id, dict);
                    }
                    page_ids.push(orig_id);
                }
                PageOrigin::SourcePage { source_idx, page_idx } => {
                    let copier = extra_copiers
                        .entry(source_idx)
                        .or_insert_with(|| PdfCopier::new(self.sources[source_idx].raw_pdf(), self.limits));
                    let pid = copier.import_page(page_idx, new_pages_id, &mut builder)?;
                    apply_slot_overrides(&mut builder, pid, slot);
                    page_ids.push(pid);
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
                    let pid = builder.add_object(PdfVal::Dict(dict));
                    page_ids.push(pid);
                }
                PageOrigin::Image {
                    image_idx,
                    page_width,
                    page_height,
                    margin,
                } => {
                    let img = &self.images[image_idx];
                    let img_xobj_id = *embedded_image_ids
                        .entry(image_idx)
                        .or_insert_with(|| builder.embed_image_xobject(img));
                    let pid = build_image_page(
                        &mut builder,
                        new_pages_id,
                        img_xobj_id,
                        img.width,
                        img.height,
                        page_width,
                        page_height,
                        margin,
                        slot.rotation_delta,
                        slot.crop_override,
                    );
                    page_ids.push(pid);
                }
                PageOrigin::Replaced {
                    visual_source_idx,
                    visual_page_idx,
                    annot_source_idx,
                    annot_page_idx,
                } => {
                    let copier = extra_copiers
                        .entry(visual_source_idx)
                        .or_insert_with(|| PdfCopier::new(self.sources[visual_source_idx].raw_pdf(), self.limits));
                    let pid = copier.import_page(visual_page_idx, new_pages_id, &mut builder)?;
                    if let Some(p_obj) = builder.get_object_mut(pid) {
                        p_obj.dict_remove(b"Annots");
                    }
                    let orig_raw = self.sources[annot_source_idx].raw_pdf().pages()[annot_page_idx].raw();
                    if let Some(annots_raw) = orig_raw.get_raw::<HObject<'_>>(b"Annots") {
                        if annot_source_idx == 0 {
                            let val = match annots_raw {
                                MaybeRef::Ref(r) => PdfVal::Ref(r.obj_number, r.gen_number as u16),
                                MaybeRef::NotRef(HObject::Array(arr)) => {
                                    let mut items = Vec::new();
                                    for it in arr.raw_iter() {
                                        if let MaybeRef::Ref(r) = it {
                                            items.push(PdfVal::Ref(r.obj_number, r.gen_number as u16));
                                        }
                                    }
                                    PdfVal::Array(items)
                                }
                                _ => PdfVal::Null,
                            };
                            if !matches!(val, PdfVal::Null) {
                                if let Some(p_obj) = builder.get_object_mut(pid) {
                                    p_obj.dict_set(b"Annots", val);
                                }
                            }
                        }
                    }
                    apply_slot_overrides(&mut builder, pid, slot);
                    page_ids.push(pid);
                }
            }
        }

        let mut ocg_ids = Vec::new();
        if !self.current.overlays.is_empty() {
            crate::overlay::apply_overlays_to_builder(
                &mut builder,
                &page_ids,
                &self.current.overlays,
                &mut ocg_ids,
                self.limits,
            )?;
        }

        if needs_new_pages_tree {
            let kids: Vec<PdfVal> = page_ids.iter().map(|&id| PdfVal::obj_ref(id)).collect();
            builder.set_object(
                new_pages_id,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Pages")),
                    (b"Kids".to_vec(), PdfVal::Array(kids)),
                    (b"Count".to_vec(), PdfVal::Int(page_ids.len() as i64)),
                ]),
            );
            catalog_dirty = true;
        }

        if catalog_dirty {
            let mut catalog = if let Some(base_cat) = base_xref.get::<HDict<'_>>(base_xref.root_id()) {
                convert_dict_preserving_refs(&base_cat, self.limits.max_depth, &[])?
            } else {
                PdfVal::Dict(vec![(b"Type".to_vec(), PdfVal::name(b"Catalog"))])
            };
            if needs_new_pages_tree {
                catalog.dict_set(b"Pages", PdfVal::obj_ref(new_pages_id));
                let remapped_bookmarks = remap_outline(base_doc.outline(), &base_to_new_page_idx);
                if let Some(outlines_id) = build_outlines(&mut builder, &remapped_bookmarks, &page_ids) {
                    catalog.dict_set(b"Outlines", PdfVal::obj_ref(outlines_id));
                } else {
                    catalog.dict_remove(b"Outlines");
                }
            }
            if let Some(labels) = &self.current.page_labels {
                if !labels.is_empty() {
                    let lid = builder.add_object(build_page_labels_dict(labels, page_ids.len()));
                    catalog.dict_set(b"PageLabels", PdfVal::obj_ref(lid));
                } else {
                    catalog.dict_remove(b"PageLabels");
                }
            }
            if !ocg_ids.is_empty() {
                let ocg_refs: Vec<PdfVal> = ocg_ids.iter().map(|&id| PdfVal::obj_ref(id)).collect();
                let d_dict = PdfVal::Dict(vec![
                    (b"Order".to_vec(), PdfVal::Array(ocg_refs.clone())),
                    (b"ON".to_vec(), PdfVal::Array(ocg_refs.clone())),
                ]);
                catalog.dict_set(
                    b"OCProperties",
                    PdfVal::Dict(vec![
                        (b"OCGs".to_vec(), PdfVal::Array(ocg_refs)),
                        (b"D".to_vec(), d_dict),
                    ]),
                );
            }
            builder.set_object(root_id, catalog);
        }

        for (&id, val) in builder.objects() {
            updates.insert(id, val.clone());
        }

        if updates.is_empty() {
            // No modifications at all — return verbatim bytes!
            return Ok(self.base_bytes.clone());
        }

        write_incremental_update(&self.base_bytes, false, &updates, root_id, info_id, prev_size)
    }
}

fn apply_slot_overrides(builder: &mut PdfBuilder, pid: u32, slot: &PageSlot) {
    let Some(page_val) = builder.get_object_mut(pid) else {
        return;
    };
    if slot.rotation_delta != 0 {
        let cur = page_val
            .dict_get(b"Rotate")
            .and_then(PdfVal::as_i64)
            .unwrap_or(0);
        let eff = (cur + i64::from(slot.rotation_delta)).rem_euclid(360);
        page_val.dict_set(b"Rotate", PdfVal::Int(eff));
    }
    if let Some(crop) = slot.crop_override {
        page_val.dict_set(b"CropBox", crop.to_pdf_val());
    }
}

#[allow(clippy::too_many_arguments)]
fn build_image_page(
    builder: &mut PdfBuilder,
    pages_id: u32,
    img_xobj_id: u32,
    img_w: u32,
    img_h: u32,
    page_w: f32,
    page_h: f32,
    margin: f32,
    rotation: u16,
    crop_override: Option<PdfBox>,
) -> u32 {
    let avail_w = (f64::from(page_w) - 2.0 * f64::from(margin)).max(1.0);
    let avail_h = (f64::from(page_h) - 2.0 * f64::from(margin)).max(1.0);
    let scale = (avail_w / f64::from(img_w)).min(avail_h / f64::from(img_h));
    let draw_w = f64::from(img_w) * scale;
    let draw_h = f64::from(img_h) * scale;
    let dx = (f64::from(page_w) - draw_w) * 0.5;
    let dy = (f64::from(page_h) - draw_h) * 0.5;

    let stream_ops = format!("q\n{draw_w:.4} 0 0 {draw_h:.4} {dx:.4} {dy:.4} cm\n/Im0 Do\nQ\n");
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(stream_ops.as_bytes(), 6);
    let content_id = builder.add_object(PdfVal::Stream {
        dict: vec![(b"Filter".to_vec(), PdfVal::name(b"FlateDecode"))],
        data: compressed,
    });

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
    builder.add_object(PdfVal::Dict(page_dict))
}

// ============================================================================
// Standalone Extract, Merge (PDFs + Images + Auto Bookmarks), and Split APIs
// ============================================================================

/// Extract `selected` (0-based) pages from `doc` into a brand-new, compact standalone PDF,
/// preserving bookmarks pointing to extracted pages and pruning dangling destinations.
#[tracing::instrument(level = "info", skip(doc, selected), fields(count = selected.len()))]
pub fn extract_pages(doc: &Document, selected: &[usize]) -> Result<Vec<u8>> {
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
    let catalog_id = builder.alloc_id();
    let pages_id = builder.alloc_id();
    let mut copier = PdfCopier::new(doc.raw_pdf(), limits);

    let mut page_ids = Vec::with_capacity(selected.len());
    let mut old_to_new: HashMap<usize, usize> = HashMap::new();
    for (new_idx, &old_idx) in selected.iter().enumerate() {
        old_to_new.entry(old_idx).or_insert(new_idx);
        let pid = copier.import_page(old_idx, pages_id, &mut builder)?;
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

    let mut catalog = PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"Catalog")),
        (b"Pages".to_vec(), PdfVal::obj_ref(pages_id)),
    ]);

    let remapped = remap_outline(doc.outline(), &old_to_new);
    if let Some(outlines_id) = build_outlines(&mut builder, &remapped, &page_ids) {
        catalog.dict_set(b"Outlines", PdfVal::obj_ref(outlines_id));
    }

    builder.set_object(catalog_id, catalog);
    builder.set_catalog_id(catalog_id);
    builder.finish_compact(limits)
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
    let limits = limits.clamped();
    if inputs.is_empty() {
        return Err(Error::InvalidPdf("merge_sources requires at least one input".to_string()));
    }

    let mut builder = PdfBuilder::new();
    let catalog_id = builder.alloc_id();
    let pages_id = builder.alloc_id();
    let mut page_ids: Vec<u32> = Vec::new();
    let mut bookmarks: Vec<BookmarkSpec> = Vec::new();

    for input in inputs {
        let start_page = page_ids.len();
        match input {
            MergeInput::Pdf {
                doc,
                pages,
                bookmark_title,
            } => {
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
                let mut copier = PdfCopier::new(doc.raw_pdf(), limits);
                let mut local_map: HashMap<usize, usize> = HashMap::new();
                for &p in &selected {
                    let dst_idx = page_ids.len();
                    local_map.entry(p).or_insert(dst_idx);
                    let pid = copier.import_page(p, pages_id, &mut builder)?;
                    page_ids.push(pid);
                }
                let has_parent_bm = !bookmark_title.trim().is_empty();
                if has_parent_bm {
                    bookmarks.push(BookmarkSpec {
                        title: bookmark_title.clone(),
                        page: start_page,
                        depth: 0,
                    });
                }
                for item in doc.outline() {
                    if let Some(old_p) = item.page {
                        if let Some(&new_p) = local_map.get(&old_p) {
                            bookmarks.push(BookmarkSpec {
                                title: item.title.clone(),
                                page: new_p,
                                depth: item.depth + usize::from(has_parent_bm),
                            });
                        }
                    }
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
                let img_xobj_id = builder.embed_image_xobject(&decoded);
                let pid = build_image_page(
                    &mut builder,
                    pages_id,
                    img_xobj_id,
                    decoded.width,
                    decoded.height,
                    pw,
                    ph,
                    *margin_pt,
                    0,
                    None,
                );
                page_ids.push(pid);
                if !bookmark_title.trim().is_empty() {
                    bookmarks.push(BookmarkSpec {
                        title: bookmark_title.clone(),
                        page: start_page,
                        depth: 0,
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
    if let Some(outlines_id) = build_outlines(&mut builder, &bookmarks, &page_ids) {
        catalog.dict_set(b"Outlines", PdfVal::obj_ref(outlines_id));
    }

    builder.set_object(catalog_id, catalog);
    builder.set_catalog_id(catalog_id);
    builder.finish_compact(limits)
}

/// Split `doc` into chunks of at most `pages_per_part` consecutive pages.
pub fn split_every_n(doc: &Document, pages_per_part: usize) -> Result<Vec<Vec<u8>>> {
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
    use pdf_writer::{Content, Finish, Name, Pdf as WPdf, Rect as WRect, Ref as WRef, Str, TextStr};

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
}
