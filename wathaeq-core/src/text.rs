// SPDX-License-Identifier: MPL-2.0
//! Bounded logical text extraction with UAX #9 BiDi line reconstruction, Arabic
//! presentation-form normalization, multi-run `/ActualText` support, cooperative
//! cancellation, hit testing, and selection highlight rectangles.

use crate::document::Rect;
use crate::limits::Limits;
use crate::security::decode_pdf_string_bounded;
use hayro_interpret::font::GlyphRun;
use hayro_interpret::hayro_cmap::BfString;
use hayro_interpret::hayro_syntax::object::{Dict, String as PdfString};
use hayro_interpret::hayro_syntax::page::Page;
use hayro_interpret::kurbo::{Affine, BezPath, Point, Rect as KurboRect};
use hayro_interpret::util::TransformExt;
use hayro_interpret::{
    interpret_page, BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image,
    ImageDrawProps, InterpreterCache, InterpreterSettings, SoftMask,
};
use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use unicode_bidi::{bidi_class, BidiClass};
use unicode_normalization::UnicodeNormalization;

/// A single extracted glyph (or ligature cluster) with its UTF-8 byte range in `PageText::text`
/// and its bounding rectangle in top-left rendered page points.
#[derive(Debug, Clone, PartialEq)]
pub struct GlyphBox {
    /// Start byte offset in `PageText::text`.
    pub byte_start: usize,
    /// Exclusive end byte offset in `PageText::text`.
    pub byte_end: usize,
    /// Bounding box in rendered page points (top-left origin).
    pub rect: Rect,
}

/// Caret position returned by `PageText::hit`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Caret {
    /// UTF-8 byte offset in `PageText::text`.
    pub byte: usize,
    /// Visual X coordinate in page points.
    pub x: f32,
    /// Visual Y top coordinate in page points.
    pub y: f32,
    /// Visual line height in page points.
    pub height: f32,
}

/// Extracted logical text and per-glyph visual geometry for one PDF page.
#[derive(Clone, Default)]
pub struct PageText {
    /// Logical UTF-8 text of the page.
    pub text: String,
    /// Per-glyph boxes aligned to byte ranges in `text`.
    pub glyphs: Vec<GlyphBox>,
    /// True if extraction hit `Limits::max_page_text_bytes`, `max_page_glyphs`,
    /// `max_ops_per_page`, or was cancelled.
    pub truncated: bool,
}

impl fmt::Debug for PageText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageText")
            .field("text_bytes", &self.text.len())
            .field("glyphs", &self.glyphs.len())
            .field("truncated", &self.truncated)
            .finish()
    }
}

impl PageText {
    /// Hit-test a page-space point `(x, y)` and return the nearest text caret.
    pub fn hit(&self, x: f32, y: f32) -> Option<Caret> {
        let mut best: Option<(f32, &GlyphBox)> = None;
        for g in &self.glyphs {
            let cx = g.rect.x + g.rect.w * 0.5;
            let cy = g.rect.y + g.rect.h * 0.5;
            let dy = (y - cy).abs();
            let dx = (x - cx).abs();
            // Strongly prefer glyphs on the same horizontal band.
            let dist = dy * 4.0 + dx;
            if best.is_none_or(|(d, _)| dist < d) {
                best = Some((dist, g));
            }
        }
        let (_, g) = best?;
        let mid = g.rect.x + g.rect.w * 0.5;
        let is_rtl_glyph = self
            .slice(g.byte_start..g.byte_end)
            .chars()
            .any(|c| matches!(bidi_class(c), BidiClass::R | BidiClass::AL));
        let (byte, cx) = if is_rtl_glyph {
            // In RTL scripts, the logical start is on the right edge and end on the left edge.
            if x >= mid {
                (g.byte_start, g.rect.x + g.rect.w)
            } else {
                (g.byte_end, g.rect.x)
            }
        } else if x <= mid {
            (g.byte_start, g.rect.x)
        } else {
            (g.byte_end, g.rect.x + g.rect.w)
        };
        Some(Caret {
            byte,
            x: cx,
            y: g.rect.y,
            height: g.rect.h.max(8.0),
        })
    }

    /// Compute merged visual highlight rectangles for a UTF-8 byte range in `self.text`.
    pub fn selection_rects(&self, range: Range<usize>) -> Vec<Rect> {
        if range.start >= range.end {
            return Vec::new();
        }
        let mut raw: Vec<Rect> = self
            .glyphs
            .iter()
            .filter(|g| g.byte_end > range.start && g.byte_start < range.end)
            .map(|g| g.rect)
            .collect();
        if raw.is_empty() {
            return raw;
        }
        raw.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));
        let mut merged: Vec<Rect> = Vec::new();
        for r in raw {
            if let Some(last) = merged.last_mut() {
                let same_line = (r.y - last.y).abs() <= last.h.max(r.h) * 0.45;
                let near_x = r.x <= last.x + last.w + last.h.max(10.0) * 1.25;
                if same_line && near_x {
                    let min_x = last.x.min(r.x);
                    let min_y = last.y.min(r.y);
                    let max_x = (last.x + last.w).max(r.x + r.w);
                    let max_y = (last.y + last.h).max(r.y + r.h);
                    *last = Rect {
                        x: min_x,
                        y: min_y,
                        w: max_x - min_x,
                        h: max_y - min_y,
                    };
                    continue;
                }
            }
            merged.push(r);
        }
        merged
    }

    /// Slice the selected logical text safely on UTF-8 boundaries.
    pub fn slice(&self, range: Range<usize>) -> &str {
        let start = range.start.min(self.text.len());
        let end = range.end.min(self.text.len());
        if start >= end || !self.text.is_char_boundary(start) || !self.text.is_char_boundary(end) {
            return "";
        }
        &self.text[start..end]
    }
}

#[derive(Clone)]
struct RawCluster {
    text: String,
    rect: Rect,
    baseline_y: f32,
    font_size: f32,
    stream_idx: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClusterDir {
    Ltr,
    Rtl,
    Neutral,
}

struct ActualTextFrame {
    replacement: Option<String>,
    bounds: Option<(Rect, f32, f32)>,
}

/// Extract text and glyph geometry from a single `hayro_syntax::page::Page` under `Limits`,
/// checking an optional cooperative cancellation flag.
#[tracing::instrument(level = "debug", skip(page, cancel), fields(max_bytes = limits.max_page_text_bytes))]
pub(crate) fn extract_page_text(
    page: &Page<'_>,
    limits: Limits,
    cancel: Option<&AtomicBool>,
) -> PageText {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return PageText {
            truncated: true,
            ..Default::default()
        };
    }

    let (w, h) = page.render_dimensions();
    let w = if w.is_finite() && w > 0.0 {
        w.min(limits.max_page_dim_pt)
    } else {
        612.0
    };
    let h = if h.is_finite() && h > 0.0 {
        h.min(limits.max_page_dim_pt)
    } else {
        792.0
    };
    let initial = page.initial_transform(true).to_kurbo();
    let cache = InterpreterCache::new();
    let settings = InterpreterSettings::default();
    let mut ctx = Context::new(
        initial,
        KurboRect::new(0.0, 0.0, w as f64, h as f64),
        &cache,
        page.xref(),
        settings,
    );

    let mut device = TextExtractorDevice {
        clusters: Vec::new(),
        limits,
        cancel,
        ops: 0,
        truncated: false,
        actual_text_stack: Vec::new(),
    };

    interpret_page(page, &mut ctx, &mut device);
    // Flush any unclosed /ActualText frames safely.
    while let Some(frame) = device.actual_text_stack.pop() {
        device.flush_actual_text(frame);
    }

    assemble_logical_page_text(device.clusters, limits, device.truncated)
}

struct TextExtractorDevice<'c> {
    clusters: Vec<RawCluster>,
    limits: Limits,
    cancel: Option<&'c AtomicBool>,
    ops: usize,
    truncated: bool,
    actual_text_stack: Vec<ActualTextFrame>,
}

impl TextExtractorDevice<'_> {
    fn check_budget(&mut self) -> bool {
        if self.truncated {
            return false;
        }
        self.ops = self.ops.saturating_add(1);
        if self.ops > self.limits.max_ops_per_page
            || self.clusters.len() >= self.limits.max_page_glyphs
            || self.cancel.is_some_and(|c| c.load(Ordering::Relaxed))
        {
            self.truncated = true;
            return false;
        }
        true
    }

    fn push_cluster(&mut self, piece: &str, rect: Rect, baseline_y: f32, font_size: f32) {
        if self.truncated || self.clusters.len() >= self.limits.max_page_glyphs {
            self.truncated = true;
            return;
        }
        let normalized = normalize_extracted_piece(piece);
        if normalized.is_empty() {
            return;
        }
        let stream_idx = self.clusters.len();
        self.clusters.push(RawCluster {
            text: normalized,
            rect,
            baseline_y,
            font_size,
            stream_idx,
        });
    }

    fn flush_actual_text(&mut self, frame: ActualTextFrame) {
        if let (Some(replacement), Some((rect, baseline_y, font_size))) =
            (frame.replacement, frame.bounds)
        {
            self.push_cluster(&replacement, rect, baseline_y, font_size);
        }
    }
}

/// Normalize Arabic Presentation Forms (FB50..FDFF / FE70..FEFF) back to canonical logical Arabic
/// codepoints so extracted text is clean, copyable, and searchable.
fn normalize_extracted_piece(piece: &str) -> String {
    let has_presentation = piece
        .chars()
        .any(|c| matches!(c, '\u{FB50}'..='\u{FDFF}' | '\u{FE70}'..='\u{FEFF}'));
    if has_presentation {
        piece.nfkc().collect()
    } else {
        piece.to_string()
    }
}

fn classify_cluster(text: &str) -> ClusterDir {
    let mut rtl = 0usize;
    let mut ltr = 0usize;
    for ch in text.chars() {
        match bidi_class(ch) {
            BidiClass::R | BidiClass::AL => rtl += 1,
            BidiClass::L | BidiClass::EN | BidiClass::AN => ltr += 1,
            _ => {}
        }
    }
    if rtl > 0 && rtl >= ltr {
        ClusterDir::Rtl
    } else if ltr > 0 {
        ClusterDir::Ltr
    } else {
        ClusterDir::Neutral
    }
}

/// Group positioned clusters into horizontal lines, reconstruct UAX #9 visual-to-logical order
/// (handling both visual-order and logical-order Arabic/mixed-direction lines), and emit
/// exact UTF-8 byte offsets per cluster.
fn assemble_logical_page_text(
    clusters: Vec<RawCluster>,
    limits: Limits,
    mut truncated: bool,
) -> PageText {
    if clusters.is_empty() {
        return PageText {
            truncated,
            ..Default::default()
        };
    }

    // Group clusters into horizontal lines by baseline Y proximity.
    struct Line {
        baseline_y: f32,
        font_size: f32,
        items: Vec<RawCluster>,
    }

    let mut lines: Vec<Line> = Vec::new();
    for c in clusters {
        if let Some(line) = lines.iter_mut().rev().find(|l| {
            (c.baseline_y - l.baseline_y).abs() <= l.font_size.max(c.font_size) * 0.55
        }) {
            let n = line.items.len() as f32;
            line.baseline_y = (line.baseline_y * n + c.baseline_y) / (n + 1.0);
            line.font_size = line.font_size.max(c.font_size);
            line.items.push(c);
        } else {
            lines.push(Line {
                baseline_y: c.baseline_y,
                font_size: c.font_size,
                items: vec![c],
            });
        }
    }

    lines.sort_by(|a, b| a.baseline_y.total_cmp(&b.baseline_y));

    let mut out = PageText {
        truncated,
        ..Default::default()
    };

    for (line_idx, mut line) in lines.into_iter().enumerate() {
        if out.truncated {
            break;
        }
        if line_idx > 0 && !out.text.is_empty() && !out.text.ends_with('\n') {
            if out.text.len() + 1 > limits.max_page_text_bytes {
                out.truncated = true;
                break;
            }
            out.text.push('\n');
        }

        // Determine dominant line base direction from strong characters.
        let mut rtl_strong = 0usize;
        let mut ltr_strong = 0usize;
        for item in &line.items {
            for ch in item.text.chars() {
                match bidi_class(ch) {
                    BidiClass::R | BidiClass::AL => rtl_strong += 1,
                    BidiClass::L => ltr_strong += 1,
                    _ => {}
                }
            }
        }
        let line_is_rtl = rtl_strong > ltr_strong;

        // Sort visually left-to-right first so we can segment directional runs reliably.
        line.items.sort_by(|a, b| {
            a.rect
                .x
                .total_cmp(&b.rect.x)
                .then_with(|| a.stream_idx.cmp(&b.stream_idx))
        });

        // Resolve neutral clusters to the adjacent strong run or line base direction.
        let base_dir = if line_is_rtl {
            ClusterDir::Rtl
        } else {
            ClusterDir::Ltr
        };
        let mut dirs: Vec<ClusterDir> = line.items.iter().map(|c| classify_cluster(&c.text)).collect();
        for idx in 0..dirs.len() {
            if dirs[idx] == ClusterDir::Neutral {
                let prev_strong = dirs[..idx].iter().rev().find(|&&d| d != ClusterDir::Neutral).copied();
                let next_strong = dirs[idx + 1..].iter().find(|&&d| d != ClusterDir::Neutral).copied();
                dirs[idx] = match (prev_strong, next_strong) {
                    (Some(a), Some(b)) if a == b => a,
                    _ => base_dir,
                };
            }
        }

        // Partition into contiguous visual runs of identical direction.
        struct Run {
            dir: ClusterDir,
            items: Vec<RawCluster>,
        }
        let mut runs: Vec<Run> = Vec::new();
        for (item, dir) in line.items.into_iter().zip(dirs) {
            if let Some(last) = runs.last_mut() {
                if last.dir == dir {
                    last.items.push(item);
                    continue;
                }
            }
            runs.push(Run {
                dir,
                items: vec![item],
            });
        }

        // Order runs in logical reading order (RTL lines read rightmost run first).
        if line_is_rtl {
            runs.reverse();
        }

        let mut prev_run_bounds: Option<(f32, f32, f32)> = None; // (left, right, font_size)

        for mut run in runs {
            if out.truncated {
                break;
            }
            // Within an RTL run, logical order is right-to-left (highest X first).
            // Within an LTR run, logical order is left-to-right (lowest X first).
            if run.dir == ClusterDir::Rtl {
                run.items.reverse();
            }

            // Insert a word space between adjacent runs if separated visually.
            if let (Some((prev_l, prev_r, prev_fs)), Some(first)) =
                (prev_run_bounds, run.items.first())
            {
                let visual_gap = if line_is_rtl {
                    prev_l - (first.rect.x + first.rect.w)
                } else {
                    first.rect.x - prev_r
                };
                if visual_gap > prev_fs.max(first.font_size) * 0.20
                    && !out.text.is_empty()
                    && !out.text.ends_with(char::is_whitespace)
                    && !first.text.starts_with(char::is_whitespace)
                {
                    if out.text.len() + 1 > limits.max_page_text_bytes {
                        out.truncated = true;
                        break;
                    }
                    out.text.push(' ');
                }
            }

            let mut prev_item: Option<(f32, f32, f32)> = None;
            let mut run_min_x = f32::INFINITY;
            let mut run_max_x = f32::NEG_INFINITY;
            let mut run_fs = 12.0f32;

            for item in run.items {
                if out.glyphs.len() >= limits.max_page_glyphs {
                    truncated = true;
                    out.truncated = true;
                    break;
                }
                if let Some((pl, pr, pfs)) = prev_item {
                    // Signed gap in reading direction: prevents false spaces in RTL Arabic.
                    let gap = if run.dir == ClusterDir::Rtl {
                        pl - (item.rect.x + item.rect.w)
                    } else {
                        item.rect.x - pr
                    };
                    let space_threshold = pfs.max(item.font_size) * 0.25;
                    if gap > space_threshold
                        && !out.text.ends_with(char::is_whitespace)
                        && !item.text.starts_with(char::is_whitespace)
                    {
                        if out.text.len() + 1 > limits.max_page_text_bytes {
                            out.truncated = true;
                            break;
                        }
                        out.text.push(' ');
                    }
                }

                if out.text.len() + item.text.len() > limits.max_page_text_bytes {
                    out.truncated = true;
                    break;
                }

                let byte_start = out.text.len();
                out.text.push_str(&item.text);
                let byte_end = out.text.len();
                out.glyphs.push(GlyphBox {
                    byte_start,
                    byte_end,
                    rect: item.rect,
                });

                run_min_x = run_min_x.min(item.rect.x);
                run_max_x = run_max_x.max(item.rect.x + item.rect.w);
                run_fs = run_fs.max(item.font_size);
                prev_item = Some((item.rect.x, item.rect.x + item.rect.w, item.font_size));
            }

            if run_min_x.is_finite() {
                prev_run_bounds = Some((run_min_x, run_max_x, run_fs));
            }
        }
    }

    if truncated {
        out.truncated = true;
    }
    out
}

impl Device<'_> for TextExtractorDevice<'_> {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {
        self.check_budget();
    }
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'_>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
    fn draw_image(&mut self, _: Image<'_, '_>, _: ImageDrawProps<'_>) {
        self.check_budget();
    }

    fn begin_marked_content(&mut self, _tag: &[u8], properties: Option<&Dict<'_>>) {
        if self.actual_text_stack.len() >= self.limits.max_marked_content_depth {
            self.truncated = true;
            return;
        }
        let replacement = properties
            .and_then(|d| d.get::<PdfString<'_>>(b"ActualText"))
            .map(|s| decode_pdf_string_bounded(s.as_bytes(), self.limits.max_page_text_bytes));
        self.actual_text_stack.push(ActualTextFrame {
            replacement,
            bounds: None,
        });
    }

    fn end_marked_content(&mut self) {
        if let Some(frame) = self.actual_text_stack.pop() {
            self.flush_actual_text(frame);
        }
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, '_>,
        props: DrawProps<'_>,
        _: &DrawMode,
    ) {
        if !self.check_budget() {
            return;
        }
        let glyphs = glyph_run.glyphs();
        if glyphs.is_empty() {
            return;
        }

        // If an enclosing marked-content sequence supplied /ActualText, accumulate the
        // union bounding box across ALL glyph runs in the frame and emit on `end_marked_content`.
        if let Some(frame) = self
            .actual_text_stack
            .iter_mut()
            .rev()
            .find(|f| f.replacement.is_some())
        {
            let (rect, baseline_y, font_size) = run_bounds(props.transform, glyphs);
            frame.bounds = Some(match frame.bounds {
                None => (rect, baseline_y, font_size),
                Some((prev, prev_by, prev_fs)) => {
                    let min_x = prev.x.min(rect.x);
                    let min_y = prev.y.min(rect.y);
                    let max_x = (prev.x + prev.w).max(rect.x + rect.w);
                    let max_y = (prev.y + prev.h).max(rect.y + rect.h);
                    (
                        Rect {
                            x: min_x,
                            y: min_y,
                            w: (max_x - min_x).max(1.0),
                            h: (max_y - min_y).max(4.0),
                        },
                        prev_by,
                        prev_fs.max(font_size),
                    )
                }
            });
            return;
        }

        for (idx, glyph) in glyphs.iter().enumerate() {
            if self.truncated {
                return;
            }
            let transform = props.transform * glyph.transform();
            let [a, b, c, d, _, _] = transform.as_coeffs();
            // `hayro-interpret` scales `glyph.transform()` by `1 / UNITS_PER_EM` (1 / 1000).
            const UNITS_PER_EM: f64 = 1000.0;
            let font_size = (((c * c + d * d).sqrt() * UNITS_PER_EM) as f32)
                .max(((a * a + b * b).sqrt() * UNITS_PER_EM) as f32)
                .clamp(4.0, 240.0);
            let origin = transform * Point::ZERO;
            let next_pos = glyphs.get(idx + 1).map(|next| {
                let nt = props.transform * next.transform();
                let p = nt * Point::ZERO;
                (p.x as f32, p.y as f32)
            });
            let x = origin.x as f32;
            let baseline_y = origin.y as f32;
            let est_w = match next_pos {
                Some((nx, ny))
                    if (ny - baseline_y).abs() < font_size * 0.55
                        && (nx - x).abs() > 0.5
                        && (nx - x).abs() < font_size * 2.2 =>
                {
                    (nx - x).abs()
                }
                _ => font_size * 0.55,
            };
            // Always anchor each glyph at its own origin `x` (never steal the next glyph's box).
            let rect = Rect {
                x,
                y: (baseline_y - font_size * 0.85).max(0.0),
                w: est_w.max(1.0),
                h: (font_size * 1.15).max(4.0),
            };

            match glyph.as_unicode() {
                Some(BfString::Char(ch)) => {
                    let mut buf = [0u8; 4];
                    let s = ch.encode_utf8(&mut buf);
                    self.push_cluster(s, rect, baseline_y, font_size);
                }
                Some(BfString::String(s)) => {
                    self.push_cluster(&s, rect, baseline_y, font_size);
                }
                None => {
                    let code = glyph.char_code();
                    if (0x20..=0x7E).contains(&code) {
                        if let Some(ch) = char::from_u32(code) {
                            let mut buf = [0u8; 4];
                            let s = ch.encode_utf8(&mut buf);
                            self.push_cluster(s, rect, baseline_y, font_size);
                        }
                    }
                }
            }
        }
    }
}

fn run_bounds(
    props_transform: Affine,
    glyphs: &[hayro_interpret::font::PositionedGlyph<'_>],
) -> (Rect, f32, f32) {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut font_size = 12.0f32;
    let mut baseline_y = 0.0f32;
    for g in glyphs {
        let t = props_transform * g.transform();
        let [a, b, c, d, _, _] = t.as_coeffs();
        const UNITS_PER_EM: f64 = 1000.0;
        font_size = (((c * c + d * d).sqrt() * UNITS_PER_EM) as f32)
            .max(((a * a + b * b).sqrt() * UNITS_PER_EM) as f32)
            .clamp(4.0, 240.0);
        let p = t * Point::ZERO;
        let x = p.x as f32;
        baseline_y = p.y as f32;
        min_x = min_x.min(x);
        max_x = max_x.max(x + font_size * 0.55);
        min_y = min_y.min((baseline_y - font_size * 0.85).max(0.0));
        max_y = max_y.max(baseline_y + font_size * 0.3);
    }
    if !min_x.is_finite() {
        return (
            Rect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 10.0,
            },
            10.0,
            12.0,
        );
    }
    (
        Rect {
            x: min_x,
            y: min_y,
            w: (max_x - min_x).max(1.0),
            h: (max_y - min_y).max(4.0),
        },
        baseline_y,
        font_size,
    )
}
