// SPDX-License-Identifier: MPL-2.0
//! Bounded logical text extraction with BiDi line reconstruction, `/Rotate`-aware
//! unrotated line grouping, Arabic presentation-form normalization, multi-run
//! `/ActualText` support, cooperative cancellation, hit testing, and O(log N) highlight lookup.

use crate::document::Rect;
use crate::limits::Limits;
use crate::security::decode_pdf_string_bounded;
use hayro_interpret::font::{Glyph, GlyphRun, PositionedGlyph};
use hayro_interpret::hayro_cmap::BfString;
use hayro_interpret::hayro_syntax::object::{Dict, String as PdfString};
use hayro_interpret::hayro_syntax::page::{Page, Rotation};
use hayro_interpret::kurbo::{Affine, BezPath, Point, Rect as KurboRect};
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
                    let overlap_x = (last.x + last.w).min(r.x + r.w) - last.x.max(r.x);
                    let same_col = (r.x - last.x).abs() <= last.w.max(r.w) * 0.45
                        || overlap_x >= last.w.min(r.w) * 0.5;
                    let near_y = r.y <= last.y + last.h + last.w.max(10.0) * 1.25;
                    same_col && near_y
                } else {
                    let overlap_y = (last.y + last.h).min(r.y + r.h) - last.y.max(r.y);
                    let same_line = (r.y - last.y).abs() <= last.h.max(r.h) * 0.45
                        || overlap_y >= last.h.min(r.h) * 0.5;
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
    run_id: usize,
    is_mark: bool,
    is_actual_text: bool,
    in_reversed_chars: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClusterKind {
    Ltr,
    Rtl,
    Num,
    Neutral,
}

struct ActualTextFrame {
    replacement: Option<String>,
    bounds: Option<(Rect, f32, f32)>,
    is_reversed_chars: bool,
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
        clusters: Vec::new(),
        collected_bytes: 0,
        limits,
        cancel,
        ops: 0,
        truncated: false,
        actual_text_stack: Vec::new(),
        overflow_marked_depth: 0,
        reversed_chars_depth: 0,
        run_seq: 0,
        last_fill_sig: None,
    };

    interpret_page(page, &mut ctx, &mut device);
    while let Some(frame) = device.actual_text_stack.pop() {
        device.flush_actual_text(frame);
    }

    assemble_logical_page_text(
        device.clusters,
        base_w,
        base_h,
        page.rotation(),
        limits,
        device.truncated,
        cancel,
    )
}

struct TextExtractorDevice<'c> {
    clusters: Vec<RawCluster>,
    collected_bytes: usize,
    limits: Limits,
    cancel: Option<&'c AtomicBool>,
    ops: usize,
    truncated: bool,
    actual_text_stack: Vec<ActualTextFrame>,
    overflow_marked_depth: usize,
    reversed_chars_depth: usize,
    run_seq: usize,
    last_fill_sig: Option<(usize, i32, i32, i32, i32)>,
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

    fn push_cluster(
        &mut self,
        piece: &str,
        rect: Rect,
        baseline_y: f32,
        font_size: f32,
        run_id: usize,
        is_actual_text: bool,
    ) {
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
        let is_mark = !is_actual_text && is_pure_combining_mark(&normalized);
        self.clusters.push(RawCluster {
            text: normalized,
            rect,
            baseline_y,
            font_size,
            stream_idx,
            run_id,
            is_mark,
            is_actual_text,
            in_reversed_chars: self.reversed_chars_depth > 0,
        });
    }

    fn flush_actual_text(&mut self, frame: ActualTextFrame) {
        if frame.is_reversed_chars {
            self.reversed_chars_depth = self.reversed_chars_depth.saturating_sub(1);
        }
        if let (Some(replacement), Some((rect, baseline_y, font_size))) =
            (frame.replacement, frame.bounds)
        {
            self.run_seq = self.run_seq.saturating_add(1);
            let run_id = self.run_seq;
            self.push_cluster(&replacement, rect, baseline_y, font_size, run_id, true);
        }
    }
}

fn is_combining_mark_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{0610}'..='\u{061A}'
            | '\u{064B}'..='\u{065F}'
            | '\u{0670}'
            | '\u{06D6}'..='\u{06DC}'
            | '\u{06DF}'..='\u{06E4}'
            | '\u{06E7}'..='\u{06E8}'
            | '\u{06EA}'..='\u{06ED}'
    )
}

fn is_pure_combining_mark(s: &str) -> bool {
    !s.is_empty() && s.chars().all(is_combining_mark_char)
}

fn normalize_extracted_piece(piece: &str) -> String {
    let needs_norm = piece
        .chars()
        .any(|c| matches!(c, '\u{FB50}'..='\u{FDFF}' | '\u{FE70}'..='\u{FEFF}'));
    if !needs_norm {
        return piece.to_string();
    }
    let mut out = String::with_capacity(piece.len());
    for ch in piece.chars() {
        match ch {
            // Strip BOM / ZWNBSP
            '\u{FEFF}' => {}
            // Arabic Presentation Forms-B diacritics: map directly to combining marks
            // without NFKC's compatibility leading space or tatweel.
            '\u{FE70}' | '\u{FE71}' => out.push('\u{064B}'),
            '\u{FE72}' => out.push('\u{064C}'),
            '\u{FE74}' => out.push('\u{064D}'),
            '\u{FE76}' | '\u{FE77}' => out.push('\u{064E}'),
            '\u{FE78}' | '\u{FE79}' => out.push('\u{064F}'),
            '\u{FE7A}' | '\u{FE7B}' => out.push('\u{0650}'),
            '\u{FE7C}' | '\u{FE7D}' => out.push('\u{0651}'),
            '\u{FE7E}' | '\u{FE7F}' => out.push('\u{0652}'),
            // Arabic Presentation Forms-A Shadda + Haraka ligatures (canonical Shadda-first order).
            '\u{FC5E}' => out.push_str("\u{0651}\u{064C}"),
            '\u{FC5F}' => out.push_str("\u{0651}\u{064D}"),
            '\u{FC60}' => out.push_str("\u{0651}\u{064E}"),
            '\u{FC61}' => out.push_str("\u{0651}\u{064F}"),
            '\u{FC62}' => out.push_str("\u{0651}\u{0650}"),
            '\u{FC63}' => out.push_str("\u{0651}\u{0670}"),
            '\u{FB50}'..='\u{FDFF}' | '\u{FE80}'..='\u{FEFC}' => {
                let mut buf = [0u8; 4];
                let s = ch.encode_utf8(&mut buf);
                for c in s.nfkc() {
                    out.push(c);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn classify_cluster(text: &str) -> ClusterKind {
    let mut rtl = 0usize;
    let mut ltr = 0usize;
    let mut num = 0usize;
    for ch in text.chars() {
        match bidi_class(ch) {
            BidiClass::R | BidiClass::AL => rtl += 1,
            BidiClass::L => ltr += 1,
            BidiClass::EN | BidiClass::AN => num += 1,
            _ => {}
        }
    }
    if rtl > 0 && rtl >= ltr {
        ClusterKind::Rtl
    } else if ltr > 0 {
        ClusterKind::Ltr
    } else if num > 0 {
        ClusterKind::Num
    } else {
        ClusterKind::Neutral
    }
}

fn is_numeric_separator(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return false;
    }
    matches!(
        ch,
        '.' | ',' | '/' | ':' | '-' | '+' | '%' | '\u{066A}' | '\u{066B}' | '\u{066C}'
    )
}

fn mirror_rtl_punctuation(text: &str) -> String {
    let mut chars = text.chars();
    let Some(ch) = chars.next() else {
        return String::new();
    };
    if chars.next().is_some() {
        return text.to_string();
    }
    let mirrored = match ch {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '\u{00AB}' => '\u{00BB}', // « <-> »
        '\u{00BB}' => '\u{00AB}',
        '\u{2039}' => '\u{203A}', // ‹ <-> ›
        '\u{203A}' => '\u{2039}',
        '\u{27E8}' => '\u{27E9}', // ⟨ <-> ⟩
        '\u{27E9}' => '\u{27E8}',
        other => other,
    };
    mirrored.to_string()
}

/// Attach combining-mark clusters (Arabic harakat/tashkeel/shadda, Latin accents) to their base
/// glyphs BEFORE visual-X sorting and RTL run reversal so marks stay after their base character
/// in both base-first (Word/LibreOffice/Wathaeq) and mark-first (HarfBuzz/Chrome/Skia) streams.
fn attach_combining_marks(clusters: Vec<RawCluster>) -> Vec<RawCluster> {
    if !clusters.iter().any(|c| c.is_mark) {
        return clusters;
    }

    // Pass 1: Attach marks within each contiguous glyph run (`run_id`).
    let mut after_pass1: Vec<RawCluster> = Vec::with_capacity(clusters.len());
    let mut idx = 0usize;
    while idx < clusters.len() {
        let run_id = clusters[idx].run_id;
        let start = idx;
        while idx < clusters.len() && clusters[idx].run_id == run_id {
            idx += 1;
        }
        let slice = &clusters[start..idx];
        if !slice.iter().any(|c| c.is_mark) {
            after_pass1.extend_from_slice(slice);
            continue;
        }

        // Detect whether this glyph run places combining marks BEFORE their base (HarfBuzz
        // visual-LTR reversal of RTL clusters: `[m2, m1, base]`) or AFTER their base (Word,
        // LibreOffice, Wathaeq overlay: `[base, m1, m2]`).
        let mark_first = if slice.first().is_some_and(|c| c.is_mark) {
            true
        } else if slice.last().is_some_and(|c| c.is_mark) {
            false
        } else {
            let mut votes_before = 0usize;
            let mut votes_after = 0usize;
            for pos in 0..slice.len() {
                if !slice[pos].is_mark {
                    continue;
                }
                let mx = slice[pos].rect.x;
                let prev_base = slice[..pos].iter().rev().find(|c| !c.is_mark);
                let next_base = slice[pos + 1..].iter().find(|c| !c.is_mark);
                if let (Some(pb), Some(nb)) = (prev_base, next_base) {
                    let pb_end = pb.rect.x + pb.rect.w;
                    let nb_end = nb.rect.x + nb.rect.w;
                    if mx > pb_end + 0.1 && mx < nb_end + 0.1 {
                        votes_before += 1;
                    } else if mx < pb_end - 0.1 && mx >= pb.rect.x - 0.1 {
                        votes_after += 1;
                    }
                }
            }
            votes_before > votes_after
        };

        if mark_first {
            let mut pending: Vec<&RawCluster> = Vec::new();
            for item in slice {
                if item.is_mark {
                    pending.push(item);
                } else {
                    let mut base = item.clone();
                    if !pending.is_empty() {
                        let base_is_rtl = classify_cluster(&base.text) == ClusterKind::Rtl;
                        if base_is_rtl {
                            // HarfBuzz reversed `[base, m1, m2]` into `[m2, m1, base]`; restore
                            // logical mark order (`m1` then `m2`, e.g., Shadda before Fatha).
                            for m in pending.iter().rev() {
                                base.text.push_str(&m.text);
                            }
                        } else {
                            for m in &pending {
                                base.text.push_str(&m.text);
                            }
                        }
                        pending.clear();
                    }
                    after_pass1.push(base);
                }
            }
            for orphan in pending {
                after_pass1.push(orphan.clone());
            }
        } else {
            let mut last_base_out: Option<usize> = None;
            for item in slice {
                if item.is_mark {
                    if let Some(bi) = last_base_out {
                        let base = &mut after_pass1[bi];
                        let dy = (item.baseline_y - base.baseline_y).abs();
                        if dy <= base.font_size.max(item.font_size) * 1.35 {
                            base.text.push_str(&item.text);
                            continue;
                        }
                    }
                    after_pass1.push(item.clone());
                } else {
                    last_base_out = Some(after_pass1.len());
                    after_pass1.push(item.clone());
                }
            }
        }
    }

    // Pass 2: Attach any remaining standalone marks (e.g., GPOS marks emitted in a separate
    // `Td`/`Tm` glyph run) to the nearest base glyph on the same visual line.
    if !after_pass1.iter().any(|c| c.is_mark) {
        return after_pass1;
    }
    let mut bases: Vec<RawCluster> = Vec::with_capacity(after_pass1.len());
    let mut marks: Vec<RawCluster> = Vec::new();
    for c in after_pass1 {
        if c.is_mark {
            marks.push(c);
        } else {
            bases.push(c);
        }
    }
    if bases.is_empty() {
        return marks;
    }
    // Sort bases by baseline_y so mark lookup can binary-search a narrow vertical window.
    bases.sort_by(|a, b| {
        a.baseline_y
            .total_cmp(&b.baseline_y)
            .then_with(|| a.stream_idx.cmp(&b.stream_idx))
    });
    let mut unattached: Vec<RawCluster> = Vec::new();
    for m in marks {
        let max_dy = m.font_size * 1.35;
        let lo = bases.partition_point(|b| b.baseline_y < m.baseline_y - max_dy);
        let hi = bases.partition_point(|b| b.baseline_y <= m.baseline_y + max_dy);
        let mx = m.rect.x + m.rect.w * 0.5;
        let mut best: Option<(f32, usize)> = None;
        for (offset, b) in bases[lo..hi].iter().enumerate() {
            let dy = (b.baseline_y - m.baseline_y).abs();
            let tol_y = b.font_size.max(m.font_size) * 1.35;
            if dy > tol_y {
                continue;
            }
            let pad = b.font_size.max(m.font_size) * 0.45;
            if mx < b.rect.x - pad || mx > b.rect.x + b.rect.w + pad {
                continue;
            }
            let bx = b.rect.x + b.rect.w * 0.5;
            let score = (mx - bx).abs() + dy * 0.5;
            if best.is_none_or(|(s, _)| score < s) {
                best = Some((score, lo + offset));
            }
        }
        if let Some((_, bi)) = best {
            bases[bi].text.push_str(&m.text);
        } else {
            unattached.push(m);
        }
    }
    bases.extend(unattached);
    bases
}

/// Group positioned clusters into horizontal lines in O(N log N) time (no quadratic scan),
/// reconstruct visual-to-logical reading order per line (supporting pure RTL, pure LTR,
/// mixed Arabic/English/numbers on both RTL and LTR lines, Lam-Alef ligatures, attached
/// diacritics, and Bidi-mirrored brackets), preserve any collected prefix even when extraction
/// truncated, and rotate final glyph rectangles into display coordinates.
fn assemble_logical_page_text(
    clusters: Vec<RawCluster>,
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

    let mut clusters = attach_combining_marks(clusters);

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

        line.items.sort_by(|a, b| {
            a.rect
                .x
                .total_cmp(&b.rect.x)
                .then_with(|| a.stream_idx.cmp(&b.stream_idx))
        });

        let line_is_rtl = if rtl_strong != ltr_strong {
            rtl_strong > ltr_strong
        } else if rtl_strong > 0 {
            line.items
                .iter()
                .rev()
                .map(|c| classify_cluster(&c.text))
                .find(|&k| matches!(k, ClusterKind::Rtl | ClusterKind::Ltr))
                == Some(ClusterKind::Rtl)
        } else {
            false
        };

        let base_kind = if line_is_rtl {
            ClusterKind::Rtl
        } else {
            ClusterKind::Ltr
        };
        let mut kinds: Vec<ClusterKind> =
            line.items.iter().map(|c| classify_cluster(&c.text)).collect();
        let len = kinds.len();

        // Step 1: Numeric separators (`.`, `,`, `/`, `:`, `-`, `%`) directly between two `Num`s
        // stay part of the numeric run (`2026/12/22`, `1,500.00`).
        for idx in 1..len.saturating_sub(1) {
            if kinds[idx] == ClusterKind::Neutral
                && kinds[idx - 1] == ClusterKind::Num
                && kinds[idx + 1] == ClusterKind::Num
                && is_numeric_separator(&line.items[idx].text)
            {
                kinds[idx] = ClusterKind::Num;
            }
        }

        // Step 2: O(N) linear neutral-direction resolution via precomputed prev/next non-neutral
        // passes, respecting embedded numbers and visual proximity at LTR/RTL boundaries.
        let mut prev_non_neutral = vec![None; len];
        let mut last_nn = None;
        for (idx, &k) in kinds.iter().enumerate() {
            if idx.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
                assembly_truncated = true;
                break;
            }
            if k != ClusterKind::Neutral {
                last_nn = Some((idx, k));
            } else {
                prev_non_neutral[idx] = last_nn;
            }
        }
        if assembly_truncated {
            break;
        }
        let mut next_non_neutral = vec![None; len];
        let mut upcoming_nn = None;
        for (idx, &k) in kinds.iter().enumerate().rev() {
            if k != ClusterKind::Neutral {
                upcoming_nn = Some((idx, k));
            } else {
                next_non_neutral[idx] = upcoming_nn;
            }
        }
        for idx in 0..len {
            if kinds[idx] != ClusterKind::Neutral {
                continue;
            }
            let ps = prev_non_neutral[idx];
            let ns = next_non_neutral[idx];
            let resolved = match (ps.map(|(_, k)| k), ns.map(|(_, k)| k)) {
                (Some(ClusterKind::Rtl), Some(ClusterKind::Rtl)) => ClusterKind::Rtl,
                (Some(ClusterKind::Ltr), Some(ClusterKind::Ltr)) => ClusterKind::Ltr,
                (Some(ClusterKind::Ltr), Some(ClusterKind::Num))
                | (Some(ClusterKind::Num), Some(ClusterKind::Ltr)) => ClusterKind::Ltr,
                (Some(ClusterKind::Num), Some(ClusterKind::Num)) => base_kind,
                (Some(ClusterKind::Rtl), Some(ClusterKind::Num))
                | (Some(ClusterKind::Num), Some(ClusterKind::Rtl)) => ClusterKind::Rtl,
                (Some(a), Some(b)) if a != b => {
                    // For non-whitespace punctuation sitting tight against one side with a space
                    // on the other (e.g. `"Report: تقرير"`), attach to the touching side.
                    let txt = &line.items[idx].text;
                    if !txt.trim().is_empty() {
                        let gap_l = if idx > 0 {
                            line.items[idx].rect.x
                                - (line.items[idx - 1].rect.x + line.items[idx - 1].rect.w)
                        } else {
                            f32::INFINITY
                        };
                        let gap_r = if idx + 1 < len {
                            line.items[idx + 1].rect.x
                                - (line.items[idx].rect.x + line.items[idx].rect.w)
                        } else {
                            f32::INFINITY
                        };
                        let fs = line.items[idx].font_size;
                        let touches_l = gap_l <= fs * 0.18
                            && idx > 0
                            && !line.items[idx - 1].text.ends_with(char::is_whitespace);
                        let touches_r = gap_r <= fs * 0.18
                            && idx + 1 < len
                            && !line.items[idx + 1].text.starts_with(char::is_whitespace);
                        match (touches_l, touches_r) {
                            (true, false) => a,
                            (false, true) => b,
                            _ => base_kind,
                        }
                    } else {
                        base_kind
                    }
                }
                _ => base_kind,
            };
            kinds[idx] = resolved;
        }

        struct Run {
            kind: ClusterKind,
            items: Vec<RawCluster>,
            min_x: f32,
            max_x: f32,
            max_fs: f32,
        }
        let mut runs: Vec<Run> = Vec::new();
        for (item, kind) in line.items.into_iter().zip(kinds) {
            let ix0 = item.rect.x;
            let ix1 = item.rect.x + item.rect.w;
            let ifs = item.font_size;
            if let Some(last) = runs.last_mut() {
                if last.kind == kind {
                    last.min_x = last.min_x.min(ix0);
                    last.max_x = last.max_x.max(ix1);
                    last.max_fs = last.max_fs.max(ifs);
                    last.items.push(item);
                    continue;
                }
            }
            runs.push(Run {
                kind,
                items: vec![item],
                min_x: ix0,
                max_x: ix1,
                max_fs: ifs,
            });
        }

        // Build ordered emission schedule using 3-level UAX #9 visual-to-logical reconstruction,
        // preserving exact outer island visual edges `[entry_min_x, exit_max_x]` for inter-run
        // spacing at LTR/RTL transitions:
        // - Base RTL (`line_is_rtl`): merge adjacent LTR+Num runs starting with LTR into level-2
        //   LTR islands (keeping `"Wathaeq 2026"` LTR), then reverse top-level segments.
        // - Base LTR (`!line_is_rtl`): group embedded RTL islands (`Rtl` ... `Num`/`Rtl` ... `Rtl`)
        //   and reverse their sub-runs (keeping `Num` internal order LTR) so `"Report: تقرير 2026 المالي"`
        //   extracts in exact reading order even on LTR-dominant lines.
        struct ScheduledRun {
            run: Run,
            step_is_rtl: bool,
            entry_min_x: f32,
            entry_max_x: f32,
            exit_min_x: f32,
            exit_max_x: f32,
        }
        let mut ordered_runs: Vec<ScheduledRun> = Vec::with_capacity(runs.len());
        if line_is_rtl {
            let mut segments: Vec<Vec<Run>> = Vec::new();
            let mut iter = runs.into_iter().peekable();
            while let Some(r) = iter.next() {
                if r.kind == ClusterKind::Ltr {
                    let mut seg = vec![r];
                    while iter
                        .peek()
                        .is_some_and(|n| matches!(n.kind, ClusterKind::Ltr | ClusterKind::Num))
                    {
                        seg.push(iter.next().unwrap());
                    }
                    segments.push(seg);
                } else {
                    segments.push(vec![r]);
                }
            }
            segments.reverse();
            for seg in segments {
                let seg_min_x = seg.iter().map(|r| r.min_x).fold(f32::INFINITY, f32::min);
                let seg_max_x = seg.iter().map(|r| r.max_x).fold(f32::NEG_INFINITY, f32::max);
                let seg_len = seg.len();
                for (sub_idx, r) in seg.into_iter().enumerate() {
                    let is_first = sub_idx == 0;
                    let is_last = sub_idx + 1 == seg_len;
                    ordered_runs.push(ScheduledRun {
                        entry_min_x: if is_first { seg_min_x } else { r.min_x },
                        entry_max_x: if is_first { seg_max_x } else { r.max_x },
                        exit_min_x: if is_last { seg_min_x } else { r.min_x },
                        exit_max_x: if is_last { seg_max_x } else { r.max_x },
                        step_is_rtl: is_first,
                        run: r,
                    });
                }
            }
        } else {
            let mut i = 0usize;
            let mut opt_runs: Vec<Option<Run>> = runs.into_iter().map(Some).collect();
            while i < opt_runs.len() {
                let is_rtl = opt_runs[i]
                    .as_ref()
                    .is_some_and(|r| r.kind == ClusterKind::Rtl);
                if is_rtl {
                    let mut last_rtl = i;
                    let mut j = i + 1;
                    while j < opt_runs.len() {
                        match opt_runs[j].as_ref().map(|r| r.kind) {
                            Some(ClusterKind::Rtl) => {
                                last_rtl = j;
                                j += 1;
                            }
                            Some(ClusterKind::Num) => {
                                j += 1;
                            }
                            _ => break,
                        }
                    }
                    let island_min_x = opt_runs[i..=last_rtl]
                        .iter()
                        .flatten()
                        .map(|r| r.min_x)
                        .fold(f32::INFINITY, f32::min);
                    let island_max_x = opt_runs[i..=last_rtl]
                        .iter()
                        .flatten()
                        .map(|r| r.max_x)
                        .fold(f32::NEG_INFINITY, f32::max);
                    let island_len = last_rtl - i + 1;
                    for (pos, k) in (i..=last_rtl).rev().enumerate() {
                        if let Some(r) = opt_runs[k].take() {
                            let is_first = pos == 0;
                            let is_last = pos + 1 == island_len;
                            ordered_runs.push(ScheduledRun {
                                entry_min_x: if is_first { island_min_x } else { r.min_x },
                                entry_max_x: if is_first { island_max_x } else { r.max_x },
                                exit_min_x: if is_last { island_min_x } else { r.min_x },
                                exit_max_x: if is_last { island_max_x } else { r.max_x },
                                step_is_rtl: !is_first,
                                run: r,
                            });
                        }
                    }
                    i = last_rtl + 1;
                } else {
                    if let Some(r) = opt_runs[i].take() {
                        let (min_x, max_x) = (r.min_x, r.max_x);
                        ordered_runs.push(ScheduledRun {
                            run: r,
                            step_is_rtl: false,
                            entry_min_x: min_x,
                            entry_max_x: max_x,
                            exit_min_x: min_x,
                            exit_max_x: max_x,
                        });
                    }
                    i += 1;
                }
            }
        }

        let mut prev_run_bounds: Option<(f32, f32, f32)> = None;

        for sched in ordered_runs {
            let ScheduledRun {
                mut run,
                step_is_rtl,
                entry_min_x,
                entry_max_x,
                exit_min_x,
                exit_max_x,
            } = sched;
            if assembly_truncated {
                break;
            }
            let degenerate_zero_span = run.items.len() > 1
                && (run.max_x - run.min_x) < 0.01
                && !run.items.iter().any(|it| it.in_reversed_chars);
            if run.kind == ClusterKind::Rtl && !degenerate_zero_span {
                run.items.reverse();
                for item in &mut run.items {
                    if !item.is_actual_text {
                        let mirrored = mirror_rtl_punctuation(&item.text);
                        if mirrored != item.text {
                            item.text = mirrored;
                        }
                    }
                }
            }

            if let (Some((prev_l, prev_r, prev_fs)), Some(first)) =
                (prev_run_bounds, run.items.first())
            {
                let visual_gap = if step_is_rtl {
                    prev_l - entry_max_x
                } else {
                    entry_min_x - prev_r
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
                    let gap = if run.kind == ClusterKind::Rtl && !degenerate_zero_span {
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
                let mut glyph_rect = item.rect;
                if glyph_rect.w < 1.0 {
                    glyph_rect.w = 1.0;
                }
                let display_rect = apply_page_rotation(base_w, base_h, page_rot, glyph_rect);
                out.glyphs.push(GlyphBox {
                    byte_start,
                    byte_end,
                    rect: display_rect,
                });

                prev_item = Some((item.rect.x, item.rect.x + item.rect.w, item.font_size));
            }

            prev_run_bounds = Some((exit_min_x, exit_max_x, run.max_fs));
        }
    }

    out.rotation = rotation_degrees(page_rot);
    out.truncated = collection_truncated || assembly_truncated;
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

    fn begin_marked_content(&mut self, tag: &[u8], properties: Option<&Dict<'_>>) {
        if self.actual_text_stack.len() >= self.limits.max_marked_content_depth {
            self.overflow_marked_depth = self.overflow_marked_depth.saturating_add(1);
            self.truncated = true;
            return;
        }
        let is_reversed_chars = tag == b"ReversedChars";
        if is_reversed_chars {
            self.reversed_chars_depth = self.reversed_chars_depth.saturating_add(1);
        }
        let replacement = properties
            .and_then(|d| d.get::<PdfString<'_>>(b"ActualText"))
            .map(|s| decode_pdf_string_bounded(s.as_bytes(), self.limits.max_page_text_bytes));
        self.actual_text_stack.push(ActualTextFrame {
            replacement,
            bounds: None,
            is_reversed_chars,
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
        draw_mode: &DrawMode,
    ) {
        if !self.check_budget() {
            return;
        }
        let glyphs = glyph_run.glyphs();
        if glyphs.is_empty() {
            return;
        }

        // Deduplicate `TextRenderingMode::FillStroke` (`2 Tr`) faux-bold runs, where
        // `hayro-interpret` invokes `draw_glyph_run` twice back-to-back (Fill then Stroke).
        let first_p = (props.transform * glyphs[0].transform()) * Point::ZERO;
        let last_p = (props.transform * glyphs[glyphs.len() - 1].transform()) * Point::ZERO;
        let sig = (
            glyphs.len(),
            (first_p.x * 10.0).round() as i32,
            (first_p.y * 10.0).round() as i32,
            (last_p.x * 10.0).round() as i32,
            (last_p.y * 10.0).round() as i32,
        );
        match draw_mode {
            DrawMode::Fill(_) | DrawMode::FillAndStroke(_, _) => {
                self.last_fill_sig = Some(sig);
            }
            DrawMode::Stroke(_) => {
                if self.last_fill_sig.take() == Some(sig) {
                    return;
                }
            }
            DrawMode::Invisible => {
                self.last_fill_sig = None;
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

        self.run_seq = self.run_seq.saturating_add(1);
        let run_id = self.run_seq;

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
            let adv_w = glyph_advance_pt(glyph, transform);
            let est_w = match adv_w {
                Some(w) if w.is_finite() && w >= 0.0 => w,
                _ => match next_pos {
                    Some((nx, ny))
                        if (ny - baseline_y).abs() < font_size * 0.55
                            && (nx - x).abs() > 0.5
                            && (nx - x).abs() < font_size * 0.95 =>
                    {
                        (nx - x).abs()
                    }
                    _ => font_size * 0.55,
                },
            };
            let rect = Rect {
                x,
                y: (baseline_y - font_size * 0.85).max(0.0),
                w: est_w.max(0.0),
                h: (font_size * 1.15).max(4.0),
            };

            match glyph.as_unicode() {
                Some(BfString::Char(ch)) => {
                    let mut buf = [0u8; 4];
                    let s = ch.encode_utf8(&mut buf);
                    self.push_cluster(s, rect, baseline_y, font_size, run_id, false);
                }
                Some(BfString::String(s)) => {
                    self.push_cluster(&s, rect, baseline_y, font_size, run_id, false);
                }
                None => {
                    let code = glyph.char_code();
                    if (0x20..=0x7E).contains(&code) {
                        if let Some(ch) = char::from_u32(code) {
                            let mut buf = [0u8; 4];
                            let s = ch.encode_utf8(&mut buf);
                            self.push_cluster(s, rect, baseline_y, font_size, run_id, false);
                        }
                    }
                }
            }
        }
    }
}

fn glyph_advance_pt(glyph: &PositionedGlyph<'_>, transform: Affine) -> Option<f32> {
    let adv_units = match &**glyph {
        Glyph::Outline(g) => g.advance_width(),
        Glyph::Type3(g) => g.advance_width(),
    }?;
    if !adv_units.is_finite() || adv_units < 0.0 {
        return None;
    }
    let origin = transform * Point::ZERO;
    let end = transform * Point::new(f64::from(adv_units), 0.0);
    let dx = end.x - origin.x;
    let dy = end.y - origin.y;
    Some((dx * dx + dy * dy).sqrt() as f32)
}

fn run_bounds(
    props_transform: Affine,
    glyphs: &[PositionedGlyph<'_>],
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
        let adv_w = glyph_advance_pt(g, t).unwrap_or(font_size * 0.55);
        min_x = min_x.min(x);
        max_x = max_x.max(x + adv_w);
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
