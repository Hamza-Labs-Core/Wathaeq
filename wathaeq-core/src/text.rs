// SPDX-License-Identifier: MPL-2.0
//! Bounded logical text extraction with BiDi line reconstruction, `/Rotate`-aware
//! unrotated line grouping, Arabic presentation-form normalization, multi-run
//! `/ActualText` support, cooperative cancellation, hit testing, and O(log N) highlight lookup.

use crate::document::Rect;
use crate::limits::Limits;
use crate::security::decode_pdf_string_bounded;
use hayro_interpret::font::GlyphRun;
use hayro_interpret::hayro_cmap::BfString;
use hayro_interpret::hayro_syntax::object::{Dict, String as PdfString};
use hayro_interpret::hayro_syntax::page::{Page, Rotation};
use hayro_interpret::kurbo::{Affine, BezPath, Point, Rect as KurboRect, Shape};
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

/// Source paint in page order. No display palette enters the document.
#[derive(Clone, Copy, Debug)]
pub enum SourcePaint {
    Text([u8; 3]),
    Type3([u8; 3]),
    Fill([u8; 3]),
    Rule([u8; 3]),
    Image,
}

/// Extracted logical text and per-glyph visual geometry for one PDF page.
#[derive(Clone, Default)]
pub struct PageText {
    /// Bounded paint records for reading mode, in visual page coordinates.
    pub paints: Vec<(Rect, SourcePaint)>,
    pub complex_paint: bool,
    /// Logical UTF-8 text of the page.
    pub text: String,
    /// Per-glyph boxes aligned monotonically to byte ranges in `text`.
    pub glyphs: Vec<GlyphBox>,
    /// Inherent PDF `/Rotate` value in degrees (`0`, `90`, `180`, `270`) used for rotation-aware
    /// caret hit testing and selection rectangle merging.
    pub rotation: u16,
    /// True if extraction hit `Limits::max_page_text_bytes`, `max_page_glyphs`,
    /// `max_ops_per_page`, or was cancelled.
    pub truncated: bool,
}

impl fmt::Debug for PageText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageText")
            .field("text_bytes", &self.text.len())
            .field("glyphs", &self.glyphs.len())
            .field("rotation", &self.rotation)
            .field("truncated", &self.truncated)
            .finish()
    }
}

impl PageText {
    /// Hit-test a rendered page-space point `(x, y)` and return the nearest text caret,
    /// respecting inherent page rotation (`0`, `90`, `180`, `270`).
    pub fn hit(&self, x: f32, y: f32) -> Option<Caret> {
        let rot = self.rotation % 360;
        let vertical_lines = matches!(rot, 90 | 270);

        let mut best: Option<(f32, &GlyphBox)> = None;
        for g in &self.glyphs {
            let cx = g.rect.x + g.rect.w * 0.5;
            let cy = g.rect.y + g.rect.h * 0.5;
            let dy = (y - cy).abs();
            let dx = (x - cx).abs();
            // Weight cross-line distance 4× heavier than along-line distance.
            let dist = if vertical_lines {
                dx * 4.0 + dy
            } else {
                dy * 4.0 + dx
            };
            if best.is_none_or(|(d, _)| dist < d) {
                best = Some((dist, g));
            }
        }
        let (_, g) = best?;
        let is_rtl_glyph = self
            .slice(g.byte_start..g.byte_end)
            .chars()
            .any(|c| matches!(bidi_class(c), BidiClass::R | BidiClass::AL));

        let (byte, cx, cy, height) = match rot {
            90 => {
                // Unrotated +X maps to +Y; cross-line is X.
                let mid_y = g.rect.y + g.rect.h * 0.5;
                let at_start = if is_rtl_glyph { y >= mid_y } else { y <= mid_y };
                let (b, edge_y) = if at_start {
                    (
                        g.byte_start,
                        if is_rtl_glyph {
                            g.rect.y + g.rect.h
                        } else {
                            g.rect.y
                        },
                    )
                } else {
                    (
                        g.byte_end,
                        if is_rtl_glyph {
                            g.rect.y
                        } else {
                            g.rect.y + g.rect.h
                        },
                    )
                };
                (b, g.rect.x, edge_y, g.rect.w.max(8.0))
            }
            180 => {
                // Unrotated +X maps to -X; cross-line is Y.
                let mid_x = g.rect.x + g.rect.w * 0.5;
                let at_start = if is_rtl_glyph { x <= mid_x } else { x >= mid_x };
                let (b, edge_x) = if at_start {
                    (
                        g.byte_start,
                        if is_rtl_glyph {
                            g.rect.x
                        } else {
                            g.rect.x + g.rect.w
                        },
                    )
                } else {
                    (
                        g.byte_end,
                        if is_rtl_glyph {
                            g.rect.x + g.rect.w
                        } else {
                            g.rect.x
                        },
                    )
                };
                (b, edge_x, g.rect.y, g.rect.h.max(8.0))
            }
            270 => {
                // Unrotated +X maps to -Y; cross-line is X.
                let mid_y = g.rect.y + g.rect.h * 0.5;
                let at_start = if is_rtl_glyph { y <= mid_y } else { y >= mid_y };
                let (b, edge_y) = if at_start {
                    (
                        g.byte_start,
                        if is_rtl_glyph {
                            g.rect.y
                        } else {
                            g.rect.y + g.rect.h
                        },
                    )
                } else {
                    (
                        g.byte_end,
                        if is_rtl_glyph {
                            g.rect.y + g.rect.h
                        } else {
                            g.rect.y
                        },
                    )
                };
                (b, g.rect.x, edge_y, g.rect.w.max(8.0))
            }
            _ => {
                let mid_x = g.rect.x + g.rect.w * 0.5;
                let at_start = if is_rtl_glyph { x >= mid_x } else { x <= mid_x };
                let (b, edge_x) = if at_start {
                    (
                        g.byte_start,
                        if is_rtl_glyph {
                            g.rect.x + g.rect.w
                        } else {
                            g.rect.x
                        },
                    )
                } else {
                    (
                        g.byte_end,
                        if is_rtl_glyph {
                            g.rect.x
                        } else {
                            g.rect.x + g.rect.w
                        },
                    )
                };
                (b, edge_x, g.rect.y, g.rect.h.max(8.0))
            }
        };
        Some(Caret {
            byte,
            x: cx,
            y: cy,
            height,
        })
    }

    /// Compute merged visual highlight rectangles for a UTF-8 byte range in `self.text` in
    /// `O(log N + K log K)` time (binary lookup plus sort/merge over the `K` selected glyphs).
    pub fn selection_rects(&self, range: Range<usize>) -> Vec<Rect> {
        if range.start >= range.end || self.glyphs.is_empty() {
            return Vec::new();
        }
        // `self.glyphs` is monotonically ordered by `byte_start` / `byte_end`.
        let first_idx = self.glyphs.partition_point(|g| g.byte_end <= range.start);
        let mut raw: Vec<Rect> = Vec::new();
        for g in &self.glyphs[first_idx..] {
            if g.byte_start >= range.end {
                break;
            }
            if g.byte_end > range.start {
                raw.push(g.rect);
            }
        }
        if raw.is_empty() {
            return raw;
        }
        let vertical_lines = matches!(self.rotation % 360, 90 | 270);
        if vertical_lines {
            raw.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)));
        } else {
            raw.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));
        }
        let mut merged: Vec<Rect> = Vec::new();
        for r in raw {
            if let Some(last) = merged.last_mut() {
                let mergeable = if vertical_lines {
                    let same_col = (r.x - last.x).abs() <= last.w.max(r.w) * 0.45;
                    let near_y = r.y <= last.y + last.h + last.w.max(10.0) * 1.25;
                    same_col && near_y
                } else {
                    let same_line = (r.y - last.y).abs() <= last.h.max(r.h) * 0.45;
                    let near_x = r.x <= last.x + last.w + last.h.max(10.0) * 1.25;
                    same_line && near_x
                };
                if mergeable {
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

/// Transform a rectangle from unrotated top-left page coordinates into rendered page coordinates
/// matching `page.rotation()`.
fn apply_page_rotation(base_w: f32, base_h: f32, rot: Rotation, r: Rect) -> Rect {
    match rot {
        Rotation::None => r,
        Rotation::Horizontal => Rect {
            x: (base_h - (r.y + r.h)).max(0.0),
            y: r.x.max(0.0),
            w: r.h,
            h: r.w,
        },
        Rotation::Flipped => Rect {
            x: (base_w - (r.x + r.w)).max(0.0),
            y: (base_h - (r.y + r.h)).max(0.0),
            w: r.w,
            h: r.h,
        },
        Rotation::FlippedHorizontal => Rect {
            x: r.y.max(0.0),
            y: (base_w - (r.x + r.w)).max(0.0),
            w: r.h,
            h: r.w,
        },
    }
}

fn rotation_degrees(rot: Rotation) -> u16 {
    match rot {
        Rotation::None => 0,
        Rotation::Horizontal => 90,
        Rotation::Flipped => 180,
        Rotation::FlippedHorizontal => 270,
    }
}

/// Extract text and glyph geometry from a single `hayro_syntax::page::Page` under `Limits`,
/// checking an optional cooperative cancellation flag and running bounded streaming pre-flight
/// before invoking `hayro-interpret`.
///
/// Interprets glyphs in unrotated page space so pages with built-in `/Rotate 90/180/270`
/// group lines and order reading direction accurately, then rotates final glyph boxes into
/// rendered display coordinates.
#[tracing::instrument(level = "debug", skip(page, cancel), fields(max_bytes = limits.max_page_text_bytes))]
pub(crate) fn extract_page_text(
    page: &Page<'_>,
    limits: Limits,
    cancel: Option<&AtomicBool>,
) -> PageText {
    let rot_deg = rotation_degrees(page.rotation());
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return PageText {
            rotation: rot_deg,
            truncated: true,
            ..Default::default()
        };
    }

    // Run bounded streaming-decompression & op/depth pre-flight BEFORE `interpret_page` so
    // decompression bombs, excessive Form XObject op amplification, or cancelled searches never
    // freeze the caller or OOM inside `hayro`.
    match crate::preflight::preflight_page(page, limits, cancel) {
        Ok(report) if report.has_text_violation() => {
            return PageText {
                rotation: rot_deg,
                truncated: true,
                ..Default::default()
            };
        }
        Err(_) => {
            return PageText {
                rotation: rot_deg,
                truncated: true,
                ..Default::default()
            };
        }
        Ok(_) => {}
    }

    let (base_w, base_h) = page.base_dimensions();
    let base_w = if base_w.is_finite() && base_w > 0.0 {
        base_w.min(limits.max_page_dim_pt)
    } else {
        612.0
    };
    let base_h = if base_h.is_finite() && base_h > 0.0 {
        base_h.min(limits.max_page_dim_pt)
    } else {
        792.0
    };
    let crop = page.intersected_crop_box();
    // Unrotated top-left coordinate transform: flip Y within `base_h` and shift by `-crop.origin`.
    let unrotated = Affine::new([1.0, 0.0, 0.0, -1.0, 0.0, base_h as f64])
        * Affine::translate((-crop.x0, -crop.y0));

    let cache = InterpreterCache::new();
    let settings = InterpreterSettings::default();
    let mut ctx = Context::new(
        unrotated,
        KurboRect::new(0.0, 0.0, base_w as f64, base_h as f64),
        &cache,
        page.xref(),
        settings,
    );

    let mut device = TextExtractorDevice {
        paints: Vec::new(),
        complex_paint: false,
        clusters: Vec::new(),
        collected_bytes: 0,
        limits,
        cancel,
        ops: 0,
        truncated: false,
        actual_text_stack: Vec::new(),
        overflow_marked_depth: 0,
    };

    interpret_page(page, &mut ctx, &mut device);
    while let Some(frame) = device.actual_text_stack.pop() {
        device.flush_actual_text(frame);
    }

    let mut result = assemble_logical_page_text(
        device.clusters,
        base_w,
        base_h,
        page.rotation(),
        limits,
        device.truncated,
        cancel,
    );
    result.paints = device.paints;
    for (r, _) in &mut result.paints {
        *r = apply_page_rotation(base_w, base_h, page.rotation(), *r);
    }
    result.complex_paint = device.complex_paint;
    result
}

struct TextExtractorDevice<'c> {
    paints: Vec<(Rect, SourcePaint)>,
    complex_paint: bool,
    clusters: Vec<RawCluster>,
    collected_bytes: usize,
    limits: Limits,
    cancel: Option<&'c AtomicBool>,
    ops: usize,
    truncated: bool,
    actual_text_stack: Vec<ActualTextFrame>,
    overflow_marked_depth: usize,
}

impl TextExtractorDevice<'_> {
    fn check_budget(&mut self) -> bool {
        if self.truncated {
            return false;
        }
        self.ops = self.ops.saturating_add(1);
        if self.ops > self.limits.max_ops_per_page
            || self.clusters.len() >= self.limits.max_page_glyphs
            || self.collected_bytes >= self.limits.max_page_text_bytes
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
        if self.collected_bytes.saturating_add(normalized.len()) > self.limits.max_page_text_bytes {
            self.truncated = true;
            return;
        }
        self.collected_bytes += normalized.len();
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

/// Group positioned clusters into horizontal lines in O(N log N) time (no quadratic scan),
/// reconstruct visual-to-logical reading order per line, preserve any collected prefix even
/// when extraction truncated, and rotate final glyph rectangles into display coordinates.
fn assemble_logical_page_text(
    mut clusters: Vec<RawCluster>,
    base_w: f32,
    base_h: f32,
    page_rot: Rotation,
    limits: Limits,
    collection_truncated: bool,
    cancel: Option<&AtomicBool>,
) -> PageText {
    if clusters.is_empty() {
        return PageText {
            rotation: rotation_degrees(page_rot),
            truncated: collection_truncated,
            ..Default::default()
        };
    }

    // Sort by baseline Y first so line grouping runs in a single O(N) linear pass!
    clusters.sort_by(|a, b| {
        a.baseline_y
            .total_cmp(&b.baseline_y)
            .then_with(|| a.stream_idx.cmp(&b.stream_idx))
    });

    struct Line {
        baseline_y: f32,
        font_size: f32,
        items: Vec<RawCluster>,
    }

    let mut lines: Vec<Line> = Vec::new();
    for (idx, c) in clusters.into_iter().enumerate() {
        if idx.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            return PageText {
                truncated: true,
                ..Default::default()
            };
        }
        if let Some(last) = lines.last_mut() {
            if (c.baseline_y - last.baseline_y).abs() <= last.font_size.max(c.font_size) * 0.55 {
                let n = last.items.len() as f32;
                last.baseline_y = (last.baseline_y * n + c.baseline_y) / (n + 1.0);
                last.font_size = last.font_size.max(c.font_size);
                last.items.push(c);
                continue;
            }
        }
        lines.push(Line {
            baseline_y: c.baseline_y,
            font_size: c.font_size,
            items: vec![c],
        });
    }

    let mut out = PageText::default();
    let mut assembly_truncated = false;

    for (line_idx, mut line) in lines.into_iter().enumerate() {
        if assembly_truncated {
            break;
        }
        if line_idx.is_multiple_of(64) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            assembly_truncated = true;
            break;
        }
        if line_idx > 0 && !out.text.is_empty() && !out.text.ends_with('\n') {
            if out.text.len() + 1 > limits.max_page_text_bytes {
                assembly_truncated = true;
                break;
            }
            out.text.push('\n');
        }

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

        line.items.sort_by(|a, b| {
            a.rect
                .x
                .total_cmp(&b.rect.x)
                .then_with(|| a.stream_idx.cmp(&b.stream_idx))
        });

        let base_dir = if line_is_rtl {
            ClusterDir::Rtl
        } else {
            ClusterDir::Ltr
        };
        let mut dirs: Vec<ClusterDir> = line.items.iter().map(|c| classify_cluster(&c.text)).collect();
        // O(N) linear neutral-direction resolution via precomputed prev/next strong passes
        // (prevents quadratic O(N^2) slowdown on long runs of neutral glyphs/punctuation).
        let len = dirs.len();
        let mut prev_strong = vec![None; len];
        let mut last_strong = None;
        for (idx, &d) in dirs.iter().enumerate() {
            if idx.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
                assembly_truncated = true;
                break;
            }
            if d != ClusterDir::Neutral {
                last_strong = Some(d);
            } else {
                prev_strong[idx] = last_strong;
            }
        }
        if assembly_truncated {
            break;
        }
        let mut next_strong = vec![None; len];
        let mut upcoming_strong = None;
        for (&d, slot) in dirs.iter().zip(next_strong.iter_mut()).rev() {
            if d != ClusterDir::Neutral {
                upcoming_strong = Some(d);
            } else {
                *slot = upcoming_strong;
            }
        }
        for ((d, &ps), &ns) in dirs.iter_mut().zip(&prev_strong).zip(&next_strong) {
            if *d == ClusterDir::Neutral {
                *d = match (ps, ns) {
                    (Some(a), Some(b)) if a == b => a,
                    _ => base_dir,
                };
            }
        }

        struct Run {
            dir: ClusterDir,
            items: Vec<RawCluster>,
            min_x: f32,
            max_x: f32,
            max_fs: f32,
        }
        let mut runs: Vec<Run> = Vec::new();
        for (item, dir) in line.items.into_iter().zip(dirs) {
            let ix0 = item.rect.x;
            let ix1 = item.rect.x + item.rect.w;
            let ifs = item.font_size;
            if let Some(last) = runs.last_mut() {
                if last.dir == dir {
                    last.min_x = last.min_x.min(ix0);
                    last.max_x = last.max_x.max(ix1);
                    last.max_fs = last.max_fs.max(ifs);
                    last.items.push(item);
                    continue;
                }
            }
            runs.push(Run {
                dir,
                items: vec![item],
                min_x: ix0,
                max_x: ix1,
                max_fs: ifs,
            });
        }

        if line_is_rtl {
            runs.reverse();
        }

        let mut prev_run_bounds: Option<(f32, f32, f32)> = None;

        for mut run in runs {
            if assembly_truncated {
                break;
            }
            if run.dir == ClusterDir::Rtl {
                run.items.reverse();
            }

            // Compute inter-run gap using true visual run edges `[min_x, max_x]` so RTL/LTR boundaries
            // never measure from the opposite end of the run.
            if let (Some((prev_l, prev_r, prev_fs)), Some(first)) =
                (prev_run_bounds, run.items.first())
            {
                let visual_gap = if line_is_rtl {
                    prev_l - run.max_x
                } else {
                    run.min_x - prev_r
                };
                if visual_gap > prev_fs.max(run.max_fs) * 0.20
                    && !out.text.is_empty()
                    && !out.text.ends_with(char::is_whitespace)
                    && !first.text.starts_with(char::is_whitespace)
                {
                    if out.text.len() + 1 > limits.max_page_text_bytes {
                        assembly_truncated = true;
                        break;
                    }
                    out.text.push(' ');
                }
            }

            let mut prev_item: Option<(f32, f32, f32)> = None;

            for item in run.items {
                if out.glyphs.len() >= limits.max_page_glyphs {
                    assembly_truncated = true;
                    break;
                }
                if let Some((pl, pr, pfs)) = prev_item {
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
                            assembly_truncated = true;
                            break;
                        }
                        out.text.push(' ');
                    }
                }

                if out.text.len() + item.text.len() > limits.max_page_text_bytes {
                    assembly_truncated = true;
                    break;
                }

                let byte_start = out.text.len();
                out.text.push_str(&item.text);
                let byte_end = out.text.len();
                let display_rect = apply_page_rotation(base_w, base_h, page_rot, item.rect);
                out.glyphs.push(GlyphBox {
                    byte_start,
                    byte_end,
                    rect: display_rect,
                });

                prev_item = Some((item.rect.x, item.rect.x + item.rect.w, item.font_size));
            }

            prev_run_bounds = Some((run.min_x, run.max_x, run.max_fs));
        }
    }

    out.rotation = rotation_degrees(page_rot);
    out.truncated = collection_truncated || assembly_truncated;
    out
}

impl TextExtractorDevice<'_> {
    fn record(&mut self, bounds: Rect, paint: SourcePaint) {
        if self.paints.len() < 8192 {
            self.paints.push((bounds, paint));
        } else {
            self.complex_paint = true;
        }
    }

    fn solid(&mut self, props: &DrawProps<'_>) -> Option<[u8; 3]> {
        if props.soft_mask.is_none() && matches!(props.blend_mode, BlendMode::Normal) {
            if let hayro_interpret::Paint::Color(c) = &props.paint {
                if let [r, g, b, 255] = c.to_rgba().to_rgba8() {
                    return Some([r, g, b]);
                }
            }
        }
        self.complex_paint = true;
        None
    }

    /// A highlighter band multiplied over finished text looks exactly like the same band
    /// painted beneath it, so record it there and keep the page mappable.
    fn highlight(&mut self, bounds: KurboRect, props: &DrawProps<'_>) -> bool {
        if props.soft_mask.is_some() || !matches!(props.blend_mode, BlendMode::Multiply) {
            return false;
        }
        let hayro_interpret::Paint::Color(c) = &props.paint else {
            return false;
        };
        let [r, g, b, 255] = c.to_rgba().to_rgba8() else {
            return false;
        };
        if self.paints.len() >= 8192 {
            return false;
        }
        let area = props.transform.transform_rect_bbox(bounds);
        let area = Rect {
            x: area.x0 as f32,
            y: area.y0 as f32,
            w: area.width() as f32,
            h: area.height() as f32,
        };
        // Over a picture or another fill the colours mix. Leave such pages as they are.
        let mixes = self.paints.iter().any(|(t, paint)| {
            let coloured = match paint {
                SourcePaint::Image => true,
                SourcePaint::Fill(c) => *c != [255; 3],
                _ => false,
            };
            coloured
                && t.x < area.x + area.w
                && area.x < t.x + t.w
                && t.y < area.y + area.h
                && area.y < t.y + t.h
        });
        if mixes {
            return false;
        }
        let under = self.paints.iter().position(|(t, paint)| {
            matches!(paint, SourcePaint::Text(_) | SourcePaint::Type3(_))
                && area.contains(t.x + t.w / 2., t.y + t.h / 2.)
        });
        let at = under.unwrap_or(self.paints.len());
        self.paints.insert(at, (area, SourcePaint::Fill([r, g, b])));
        true
    }

    fn shape(&mut self, bounds: KurboRect, props: DrawProps<'_>, mode: &DrawMode, rectangle: bool) {
        if !self.check_budget() || matches!(mode, DrawMode::Invisible) {
            return;
        }
        if rectangle && matches!(mode, DrawMode::Fill(_)) && self.highlight(bounds, &props) {
            return;
        }
        if let Some(rgb) = self.solid(&props) {
            let r = props.transform.transform_rect_bbox(bounds);
            let area = Rect {
                x: r.x0 as f32,
                y: r.y0 as f32,
                w: r.width() as f32,
                h: r.height() as f32,
            };
            let fill = rectangle && matches!(mode, DrawMode::Fill(_)) && area.w.min(area.h) > 2.;
            self.record(
                area,
                if fill {
                    SourcePaint::Fill(rgb)
                } else {
                    SourcePaint::Rule(rgb)
                },
            );
        }
    }
}

impl Device<'_> for TextExtractorDevice<'_> {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'_>, mode: &DrawMode) {
        self.shape(path.bounding_box(), props, mode, false);
    }
    fn draw_rect(&mut self, rect: &KurboRect, props: DrawProps<'_>, mode: &DrawMode) {
        self.shape(*rect, props, mode, true);
    }
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'_>>,
        blend: BlendMode,
        _: bool,
        knockout: bool,
    ) {
        self.complex_paint |=
            opacity != 1. || mask.is_some() || !matches!(blend, BlendMode::Normal) || knockout;
    }
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
    fn draw_image(&mut self, image: Image<'_, '_>, props: ImageDrawProps<'_>) {
        // The interpreter's transform maps image pixels, not the PDF unit square.
        let r = props.transform.transform_rect_bbox(KurboRect::new(
            0.,
            0.,
            f64::from(image.width()),
            f64::from(image.height()),
        ));
        self.record(
            Rect {
                x: r.x0 as f32,
                y: r.y0 as f32,
                w: r.width() as f32,
                h: r.height() as f32,
            },
            SourcePaint::Image,
        );
        self.check_budget();
    }

    fn begin_marked_content(&mut self, _tag: &[u8], properties: Option<&Dict<'_>>) {
        if self.actual_text_stack.len() >= self.limits.max_marked_content_depth {
            self.overflow_marked_depth = self.overflow_marked_depth.saturating_add(1);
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
        if self.overflow_marked_depth > 0 {
            self.overflow_marked_depth -= 1;
            return;
        }
        if let Some(frame) = self.actual_text_stack.pop() {
            self.flush_actual_text(frame);
        }
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, '_>,
        props: DrawProps<'_>,
        mode: &DrawMode,
    ) {
        if !self.check_budget() {
            return;
        }
        let glyphs = glyph_run.glyphs();
        if glyphs.is_empty() {
            return;
        }
        if !matches!(mode, DrawMode::Invisible) {
            if let Some(rgb) = self.solid(&props) {
                let (mut bounds, _, em) = run_bounds(props.transform, glyphs);
                bounds.x -= em * 0.25;
                bounds.w += em;
                bounds.y -= em * 0.2;
                bounds.h += em * 0.3;
                let paint = if matches!(&*glyphs[0], hayro_interpret::font::Glyph::Type3(_)) {
                    SourcePaint::Type3(rgb)
                } else {
                    SourcePaint::Text(rgb)
                };
                self.record(bounds, paint);
            }
        }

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
