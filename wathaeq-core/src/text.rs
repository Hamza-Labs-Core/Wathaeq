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
use hayro_interpret::kurbo::{Affine, BezPath, Point, Rect as KurboRect, Shape};
use hayro_interpret::{
    interpret_page, BlendMode, CacheKey, ClipPath, Context, Device, DrawMode, DrawProps, Image,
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
            .any(|c| matches!(char_class(c), BidiClass::R | BidiClass::AL));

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
    /// `O(log N + K log K)` time (binary lookup plus per-line sort/merge over the `K` selected
    /// glyphs). Glyphs from different logical lines (`'\n'`) are NEVER merged together.
    pub fn selection_rects(&self, range: Range<usize>) -> Vec<Rect> {
        let start = range.start.min(self.text.len());
        let end = range.end.min(self.text.len());
        if start >= end || self.glyphs.is_empty() {
            return Vec::new();
        }
        let vertical_lines = matches!(self.rotation % 360, 90 | 270);
        let mut merged: Vec<Rect> = Vec::new();

        // Split the selected byte range on logical line breaks (`'\n'`) so closely spaced
        // lines NEVER merge into a single cross-line rectangle spanning unselected words.
        let bytes = self.text.as_bytes();
        let mut seg_start = start;
        while seg_start < end {
            let nl_pos = bytes[seg_start..end]
                .iter()
                .position(|&b| b == b'\n')
                .map(|off| seg_start + off)
                .unwrap_or(end);
            let seg_end = nl_pos;
            if seg_start < seg_end {
                let first_idx = self.glyphs.partition_point(|g| g.byte_end <= seg_start);
                let mut raw: Vec<Rect> = Vec::new();
                for g in &self.glyphs[first_idx..] {
                    if g.byte_start >= seg_end {
                        break;
                    }
                    if g.byte_end > seg_start {
                        raw.push(g.rect);
                    }
                }
                if !raw.is_empty() {
                    if vertical_lines {
                        raw.sort_by(|a, b| a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x)));
                    } else {
                        raw.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)));
                    }
                    let line_base = merged.len();
                    for r in raw {
                        if merged.len() > line_base {
                            let last = merged.last_mut().unwrap();
                            let mergeable = if vertical_lines {
                                let same_col = (r.x - last.x).abs() <= last.w.max(r.w) * 0.45;
                                let gap_tol = last.w.max(10.0) * 1.25;
                                let near_y = r.y <= last.y + last.h + gap_tol
                                    && last.y <= r.y + r.h + gap_tol;
                                same_col && near_y
                            } else {
                                let same_line = (r.y - last.y).abs() <= last.h.max(r.h) * 0.45;
                                let gap_tol = last.h.max(10.0) * 1.25;
                                let near_x = r.x <= last.x + last.w + gap_tol
                                    && last.x <= r.x + r.w + gap_tol;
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
                }
            }
            seg_start = nl_pos.saturating_add(1);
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
    char_space: f32,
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
    Space,
}

#[derive(Clone, PartialEq, Eq)]
struct RunSig {
    len: usize,
    first_x: i32,
    first_y: i32,
    last_x: i32,
    last_y: i32,
    glyph_hash: u64,
    mc_id: u64,
    actual_text_hash: u64,
}

struct ActualTextFrame {
    mc_id: u64,
    replacement: Option<String>,
    replacement_hash: u64,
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
        reversed_chars_depth: 0,
        mc_context_seq: 0,
        run_seq: 0,
        last_fill_sig: None,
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
    reversed_chars_depth: usize,
    mc_context_seq: u64,
    run_seq: usize,
    last_fill_sig: Option<RunSig>,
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

    #[allow(clippy::too_many_arguments)]
    fn push_cluster(
        &mut self,
        piece: &str,
        rect: Rect,
        baseline_y: f32,
        font_size: f32,
        char_space: f32,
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
            char_space,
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
            self.push_cluster(&replacement, rect, baseline_y, font_size, 0.0, run_id, true);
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

/// `bidi_class` without its table search for the most common characters.
fn char_class(ch: char) -> BidiClass {
    match ch {
        'a'..='z' | 'A'..='Z' => BidiClass::L,
        '0'..='9' => BidiClass::EN,
        ' ' => BidiClass::WS,
        '\u{0620}'..='\u{064A}' => BidiClass::AL,
        _ => bidi_class(ch),
    }
}

fn classify_cluster(text: &str) -> ClusterKind {
    let mut rtl = 0usize;
    let mut ltr = 0usize;
    let mut num = 0usize;
    for ch in text.chars() {
        match char_class(ch) {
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

fn is_common_numeric_separator(text: &str) -> bool {
    let mut chars = text.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return false;
    }
    matches!(
        ch,
        '.' | ',' | '/' | ':' | '%' | '\u{066A}' | '\u{066B}' | '\u{066C}'
    )
}

fn is_european_numeric_separator(text: &str) -> bool {
    matches!(text, "-" | "+")
}

fn is_url_email_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            ':' | '/'
                | '?'
                | '#'
                | '['
                | ']'
                | '@'
                | '!'
                | '$'
                | '&'
                | '\''
                | '('
                | ')'
                | '*'
                | '+'
                | ','
                | ';'
                | '='
                | '-'
                | '.'
                | '_'
                | '~'
                | '%'
        )
}

fn mirror_rtl_punctuation(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(match ch {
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
        _ => return None,
    })
}

/// Attach combining-mark clusters (Arabic harakat/tashkeel/shadda, Latin accents) to their base
/// glyphs BEFORE visual-X sorting and RTL run reversal so marks stay after their base character
/// in both base-first (Word/LibreOffice/Wathaeq) and mark-first (HarfBuzz/Chrome/Skia) streams.
///
/// Runs in `O(N log N)` worst-case time (linear precomputed neighbors in Pass 1; vertical line
/// buckets with X-sorted binary search and bounded neighbor scan in Pass 2) and checks `cancel`
/// cooperatively inside loops.
fn attach_combining_marks(
    clusters: Vec<RawCluster>,
    cancel: Option<&AtomicBool>,
) -> (Vec<RawCluster>, bool) {
    if !clusters.iter().any(|c| c.is_mark) {
        return (clusters, false);
    }

    // Pass 1: Attach marks within each contiguous glyph run (`run_id`) in O(N) time.
    let mut after_pass1: Vec<RawCluster> = Vec::with_capacity(clusters.len());
    let mut rest = clusters.into_iter().peekable();
    let mut run: Vec<RawCluster> = Vec::new();
    let mut runs = 0usize;
    while let Some(first) = rest.next() {
        if runs.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            return (after_pass1, true);
        }
        runs += 1;
        let run_id = first.run_id;
        run.clear();
        run.push(first);
        while let Some(item) = rest.next_if(|c| c.run_id == run_id) {
            run.push(item);
        }
        if !run.iter().any(|c| c.is_mark) {
            after_pass1.append(&mut run);
            continue;
        }
        let slice = &run[..];

        // Detect whether this glyph run places combining marks BEFORE their base (HarfBuzz
        // visual-LTR reversal of RTL clusters: `[m2, m1, base]`) or AFTER their base (Word,
        // LibreOffice, Wathaeq overlay: `[base, m1, m2]`) in strictly O(slice.len()) time.
        let mark_first = if slice.first().is_some_and(|c| c.is_mark) {
            true
        } else if slice.last().is_some_and(|c| c.is_mark) {
            false
        } else {
            let n = slice.len();
            let mut prev_base: Vec<Option<usize>> = vec![None; n];
            let mut last_b = None;
            for (pos, item) in slice.iter().enumerate() {
                if pos.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
                    return (after_pass1, true);
                }
                if !item.is_mark {
                    last_b = Some(pos);
                } else {
                    prev_base[pos] = last_b;
                }
            }
            let mut next_base: Vec<Option<usize>> = vec![None; n];
            let mut upcoming_b = None;
            for (pos, item) in slice.iter().enumerate().rev() {
                if !item.is_mark {
                    upcoming_b = Some(pos);
                } else {
                    next_base[pos] = upcoming_b;
                }
            }
            let mut votes_before = 0usize;
            let mut votes_after = 0usize;
            for pos in 0..n {
                if !slice[pos].is_mark {
                    continue;
                }
                if let (Some(pbi), Some(nbi)) = (prev_base[pos], next_base[pos]) {
                    let mx = slice[pos].rect.x;
                    let pb = &slice[pbi];
                    let nb = &slice[nbi];
                    let pb_end = pb.rect.x + pb.rect.w;
                    let nb_end = nb.rect.x + nb.rect.w;
                    if (mx > pb_end + 0.1 && mx < nb_end + 0.1)
                        || ((mx - nb.rect.x).abs() <= 0.1
                            && classify_cluster(&nb.text) == ClusterKind::Rtl)
                    {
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
            for (pos, item) in slice.iter().enumerate() {
                if pos.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
                    return (after_pass1, true);
                }
                if item.is_mark {
                    pending.push(item);
                } else {
                    let mut base = item.clone();
                    if !pending.is_empty() {
                        let base_is_rtl = classify_cluster(&base.text) == ClusterKind::Rtl;
                        if base_is_rtl {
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
            for (pos, item) in slice.iter().enumerate() {
                if pos.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
                    return (after_pass1, true);
                }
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
    // `Td`/`Tm` glyph run) to the nearest base glyph on the same visual line in O(N log N) time.
    if !after_pass1.iter().any(|c| c.is_mark) {
        return (after_pass1, false);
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
        return (marks, false);
    }

    // Group bases into horizontal lines by baseline_y, then sort each line's base indices by
    // center X so every mark lookup binary-searches both Y-lines and X-neighbors in O(log N)!
    bases.sort_by(|a, b| {
        a.baseline_y
            .total_cmp(&b.baseline_y)
            .then_with(|| a.stream_idx.cmp(&b.stream_idx))
    });
    struct BaseLine {
        min_y: f32,
        max_y: f32,
        max_fs: f32,
        /// `(center_x, base_index)` sorted ascending by `center_x`.
        entries: Vec<(f32, usize)>,
    }
    let mut base_lines: Vec<BaseLine> = Vec::new();
    for (bi, b) in bases.iter().enumerate() {
        if bi.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            bases.extend(marks);
            return (bases, true);
        }
        let cx = b.rect.x + b.rect.w * 0.5;
        if let Some(last) = base_lines.last_mut() {
            if (b.baseline_y - last.max_y).abs() <= last.max_fs.max(b.font_size) * 0.65 {
                last.min_y = last.min_y.min(b.baseline_y);
                last.max_y = last.max_y.max(b.baseline_y);
                last.max_fs = last.max_fs.max(b.font_size);
                last.entries.push((cx, bi));
                continue;
            }
        }
        base_lines.push(BaseLine {
            min_y: b.baseline_y,
            max_y: b.baseline_y,
            max_fs: b.font_size,
            entries: vec![(cx, bi)],
        });
    }
    for bl in &mut base_lines {
        bl.entries
            .sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    }

    // Bound per-mark neighbor window so even adversarial all-identical-coordinate PDFs stay O(N log N).
    const MAX_X_NEIGHBORS: usize = 32;
    let mut unattached: Vec<RawCluster> = Vec::new();
    let mut last_mark: Option<(usize, usize)> = None;
    for (mi, m) in marks.into_iter().enumerate() {
        if mi.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            bases.extend(unattached);
            return (bases, true);
        }
        let max_dy = m.font_size * 1.35;
        let line_lo = base_lines.partition_point(|bl| bl.max_y + bl.max_fs * 1.35 < m.baseline_y - max_dy);
        let mx = m.rect.x + m.rect.w * 0.5;
        let mut best: Option<(f32, usize)> = None;
        for bl in &base_lines[line_lo..] {
            if bl.min_y - bl.max_fs * 1.35 > m.baseline_y + max_dy {
                break;
            }
            let pos = bl.entries.partition_point(|&(cx, _)| cx < mx);
            let win_start = pos.saturating_sub(MAX_X_NEIGHBORS);
            let win_end = (pos + MAX_X_NEIGHBORS).min(bl.entries.len());
            for &(bx, bi) in &bl.entries[win_start..win_end] {
                let b = &bases[bi];
                let dy = (b.baseline_y - m.baseline_y).abs();
                let tol_y = b.font_size.max(m.font_size) * 1.35;
                if dy > tol_y {
                    continue;
                }
                let pad = b.font_size.max(m.font_size) * 0.45;
                if mx < b.rect.x - pad || mx > b.rect.x + b.rect.w + pad {
                    continue;
                }
                // A mark drawn right after its base, or after another mark of
                // that base, belongs to it: at the same origin in RTL text,
                // and up to its right edge in Latin text.
                let follows = b.stream_idx + 1 == m.stream_idx
                    || last_mark.is_some_and(|(s, i)| s + 1 == m.stream_idx && i == bi);
                let at_base = if classify_cluster(&b.text) == ClusterKind::Ltr {
                    m.rect.x >= b.rect.x - 0.1 && m.rect.x <= b.rect.x + b.rect.w + 0.1
                } else {
                    (m.rect.x - b.rect.x).abs() <= 0.1
                };
                let score = if follows && at_base && dy <= 0.1 {
                    0.0
                } else {
                    (mx - bx).abs() + dy * 0.5
                };
                if best.is_none_or(|(s, _)| score < s) {
                    best = Some((score, bi));
                }
            }
        }
        if let Some((_, bi)) = best {
            bases[bi].text.push_str(&m.text);
            last_mark = Some((m.stream_idx, bi));
        } else {
            unattached.push(m);
        }
    }
    bases.extend(unattached);
    (bases, false)
}

/// Detect consistent logical content-stream direction for a mixed-script line when the stream
/// is NOT marked `/ReversedChars` (visual-LTR) and emits Arabic runs in logical right-to-left
/// order (decreasing X within Arabic runs or strictly decreasing run X across scripts).
fn detect_stream_direction(items_by_x: &[RawCluster]) -> Option<bool> {
    if items_by_x.iter().any(|c| c.in_reversed_chars) {
        return None;
    }
    // Order non-whitespace clusters by original content-stream index.
    let mut by_stream: Vec<&RawCluster> = items_by_x
        .iter()
        .filter(|c| !c.text.trim().is_empty())
        .collect();
    if by_stream.len() < 2 {
        return None;
    }
    by_stream.sort_by_key(|c| c.stream_idx);

    // Collapse contiguous same-run clusters into stream runs with their X span and script kind.
    struct StreamRun {
        kind: ClusterKind,
        min_x: f32,
        max_x: f32,
        first_x: f32,
        last_x: f32,
        count: usize,
    }
    let mut sruns: Vec<StreamRun> = Vec::new();
    let mut prev_run_id: Option<usize> = None;
    for c in &by_stream {
        let k = classify_cluster(&c.text);
        let cx = c.rect.x;
        let cx1 = c.rect.x + c.rect.w;
        if prev_run_id == Some(c.run_id) {
            if let Some(last) = sruns.last_mut() {
                if last.kind == k || k == ClusterKind::Neutral {
                    last.min_x = last.min_x.min(cx);
                    last.max_x = last.max_x.max(cx1);
                    last.last_x = cx;
                    last.count += 1;
                    continue;
                }
            }
        }
        prev_run_id = Some(c.run_id);
        sruns.push(StreamRun {
            kind: k,
            min_x: cx,
            max_x: cx1,
            first_x: cx,
            last_x: cx,
            count: 1,
        });
    }

    // A producer drawing individual glyphs in logical RTL order can
    // still advance to the right inside Latin words.
    if by_stream.first().unwrap().rect.x > by_stream.last().unwrap().rect.x
        && by_stream.windows(2).all(|pair| pair[0].run_id != pair[1].run_id)
        && classify_cluster(&by_stream[0].text) == ClusterKind::Rtl
    {
        return Some(true);
    }

    // Check if Arabic runs are emitted with decreasing X (logical RTL content stream, as in
    // Word / LibreOffice / PyMuPDF Story / Wathaeq) vs increasing X (visual-LTR stream).
    let mut rtl_dec = 0usize;
    let mut rtl_inc = 0usize;
    for sr in &sruns {
        if sr.kind == ClusterKind::Rtl && sr.count >= 2 {
            if sr.first_x > sr.last_x + 0.5 {
                rtl_dec += 1;
            } else if sr.last_x > sr.first_x + 0.5 {
                rtl_inc += 1;
            }
        }
    }
    // Check cross-run progression of strong runs in content-stream order.
    let strong_runs: Vec<&StreamRun> = sruns
        .iter()
        .filter(|r| matches!(r.kind, ClusterKind::Rtl | ClusterKind::Ltr))
        .collect();
    if strong_runs.len() < 2 {
        return None;
    }
    let first = strong_runs[0];
    let all_dec = strong_runs
        .windows(2)
        .all(|w| w[0].min_x > w[1].max_x - 2.0);
    if all_dec {
        // Strictly right-to-left emission across scripts (e.g. `رابط -> https://... -> هنا`,
        // `تقرير -> Annual Report 2026`): unambiguous logical RTL stream!
        return Some(true);
    }
    if rtl_dec > 0 && rtl_inc == 0 {
        // Logical-order producer where Arabic words run right-to-left inside each run:
        // if the very first strong run is LTR at the far left (e.g. `Report: تقرير 2026 المالي`),
        // paragraph direction is LTR; if it starts with RTL at the far right, paragraph is RTL.
        let line_min = strong_runs
            .iter()
            .map(|r| r.min_x)
            .fold(f32::INFINITY, f32::min);
        let line_max = strong_runs
            .iter()
            .map(|r| r.max_x)
            .fold(f32::NEG_INFINITY, f32::max);
        if first.kind == ClusterKind::Ltr && (first.min_x - line_min).abs() <= 4.0 {
            return Some(false);
        }
        if first.kind == ClusterKind::Rtl && (line_max - first.max_x).abs() <= 4.0 {
            return Some(true);
        }
    }
    None
}

/// Units written after their quantity. Names such as "Windows 11" and
/// currencies, which people write on either side, are not listed.
const MEASURE_UNITS: [&str; 25] = [
    "mg", "kg", "mm", "cm", "km", "ml", "lb", "oz", "KB", "MB", "GB", "TB", "Hz", "kHz", "MHz",
    "GHz", "kW", "kWh", "inch", "mAh", "km/h", "mph", "Mbps", "Gbps", "kcal",
];

/// Whether a measurement unit ends at `last` in visually ordered `items`,
/// or "AM" or "PM" stands before a time such as "9:30".
fn ends_with_unit(items: &[RawCluster], last: usize) -> bool {
    let mut word = String::new();
    let mut rest = items[..=last].iter().rev().peekable();
    while let Some(item) =
        rest.next_if(|c| c.text == "/" || classify_cluster(&c.text) == ClusterKind::Ltr)
    {
        // The longest unit has four letters.
        if word.len() > 4 {
            return false;
        }
        word.insert_str(0, &item.text);
    }
    let unit = MEASURE_UNITS.contains(&word.as_str())
        || (matches!(word.as_str(), "AM" | "PM")
            && items[last + 1..]
                .iter()
                .skip_while(|c| c.text.trim().is_empty())
                .find(|c| classify_cluster(&c.text) != ClusterKind::Num)
                .is_some_and(|c| c.text == ":"));
    let before = rest.find(|c| !c.text.trim().is_empty());
    unit && before.is_none_or(|c| classify_cluster(&c.text) != ClusterKind::Ltr)
}

/// Mark drawn strings with at least two words, a number and no Arabic as LTR.
fn keep_separate_ltr_strings(items: &[RawCluster], kinds: &mut [ClusterKind]) {
    let mut start = 0;
    for run in items.chunk_by(|a, b| a.run_id == b.run_id) {
        let span = &mut kinds[start..start + run.len()];
        start += run.len();
        if span.contains(&ClusterKind::Rtl)
            || !span.contains(&ClusterKind::Num)
            || run.iter().any(|c| c.in_reversed_chars || c.is_actual_text)
            || run.windows(2).any(|w| w[0].stream_idx > w[1].stream_idx)
        {
            continue;
        }
        let is_word = |k: &ClusterKind| matches!(k, ClusterKind::Ltr | ClusterKind::Num);
        let words = span.split(|k| *k == ClusterKind::Space).filter(|w| w.iter().any(is_word));
        if words.count() < 2 {
            continue;
        }
        let first = span.iter().position(|k| *k != ClusterKind::Space).unwrap();
        let last = span.iter().rposition(|k| *k != ClusterKind::Space).unwrap();
        span[first..=last].fill(ClusterKind::Ltr);
    }
}

/// Common PDF text runs already contain all spaces and have one script.
/// Mixed scripts, marks, displaced glyphs and ambiguous RTL punctuation
/// need the full line resolver. Never partially reorder a rejected line.
fn plain_run_direction(items: &[RawCluster]) -> Option<bool> {
    let mut rtl = false;
    let mut ltr = false;
    let mut simple_rtl = true;
    for (i, item) in items.iter().enumerate() {
        if item.is_mark || item.is_actual_text || item.in_reversed_chars {
            return None;
        }
        if i > 0 {
            let prev = &items[i - 1];
            if item.run_id != prev.run_id
                || item.rect.x <= prev.rect.x
                || item.rect.x - (prev.rect.x + prev.rect.w) > item.font_size * 0.20
            {
                return None;
            }
        }
        for ch in item.text.chars() {
            match char_class(ch) {
                BidiClass::R | BidiClass::AL => rtl = true,
                BidiClass::L => ltr = true,
                BidiClass::EN | BidiClass::AN if ch.is_ascii_digit() => {}
                BidiClass::WS => {}
                _ if ch == '.' && (i == 0 || !items[i - 1].text.ends_with(|c: char| c.is_ascii_digit())) => {}
                _ => simple_rtl = false,
            }
        }
        if rtl && (ltr || !simple_rtl) {
            return None;
        }
    }
    Some(rtl)
}

fn append_cluster(out: &mut PageText, item: &RawCluster, w: f32, h: f32, rot: Rotation) {
    let byte_start = out.text.len();
    out.text.push_str(&item.text);
    let mut rect = item.rect;
    rect.w = rect.w.max(1.0);
    out.glyphs.push(GlyphBox {
        byte_start,
        byte_end: out.text.len(),
        rect: apply_page_rotation(w, h, rot, rect),
    });
}

/// Stream already ordered, single-run lines directly into the result.
/// The collector has enforced both limits except for inserted newlines.
fn plain_page(
    clusters: &[RawCluster],
    w: f32,
    h: f32,
    rot: Rotation,
    limits: Limits,
    cancel: Option<&AtomicBool>,
) -> Option<PageText> {
    let mut previous: Option<&RawCluster> = None;
    let mut lines = Vec::new();
    for line in clusters.chunk_by(|a, b| a.run_id == b.run_id) {
        let first = &line[0];
        if previous.is_some_and(|prev| {
            first.baseline_y - prev.baseline_y <= first.font_size.max(prev.font_size) * 0.55
        }) || line.iter().any(|c| c.baseline_y != first.baseline_y || c.font_size != first.font_size)
        {
            return None;
        }
        lines.push((line, plain_run_direction(line)?));
        previous = Some(first);
    }
    let mut out = PageText {
        glyphs: Vec::with_capacity(clusters.len()),
        text: String::with_capacity(clusters.len()),
        rotation: rotation_degrees(rot),
        ..Default::default()
    };
    for (line, rtl) in lines {
        if !out.text.is_empty() {
            out.text.push('\n');
        }
        let mut end = line.len();
        while end > 0 {
            if end.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
                return None;
            }
            if !rtl {
                append_cluster(&mut out, &line[line.len() - end], w, h, rot);
                end -= 1;
                continue;
            }
            // Reverse the Arabic line, keeping each decimal run left to right.
            let mut start = end - 1;
            let digit = |i: usize| line[i].text.as_bytes().first().is_some_and(u8::is_ascii_digit);
            if digit(start) {
                while start > 0 && digit(start - 1) {
                    start -= 1;
                }
            }
            for item in &line[start..end] {
                append_cluster(&mut out, item, w, h, rot);
            }
            end = start;
        }
    }
    (out.text.len() <= limits.max_page_text_bytes).then_some(out)
}

/// Group positioned clusters into horizontal lines in O(N log N) time (no quadratic scan),
/// reconstruct visual-to-logical reading order per line (supporting pure RTL, pure LTR,
/// mixed Arabic/English/numbers on both RTL and LTR lines, Lam-Alef ligatures, attached
/// diacritics, URL/email/phone tokens, letter-spacing/Tc compensation, and Bidi-mirrored
/// brackets), preserve any collected prefix even when extraction truncated, and rotate final
/// glyph rectangles into display coordinates.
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

    if let Some(mut out) = plain_page(&clusters, base_w, base_h, page_rot, limits, cancel) {
        out.truncated = collection_truncated || cancel.is_some_and(|f| f.load(Ordering::Relaxed));
        return out;
    }

    // Reuse the recorded advances and Unicode mapping instead of decoding
    // every glyph again to estimate tracking on complex lines.
    let mut clusters = clusters;
    for run in clusters.chunk_by_mut(|a, b| a.run_id == b.run_id) {
        let tracking = estimate_in_run_char_space(run);
        if tracking > 0.0 {
            for item in run {
                item.char_space = tracking;
            }
        }
    }
    let (mut clusters, marks_cancelled) = attach_combining_marks(clusters, cancel);
    if marks_cancelled {
        return PageText {
            rotation: rotation_degrees(page_rot),
            truncated: true,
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
                rotation: rotation_degrees(page_rot),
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

    // Precompute per-line bounds & pure/stream directions so mixed-script lines can use
    // neighboring-line & page-edge alignment before falling back to majority script.
    let mut dir_inputs: Vec<LineDirectionInput> = Vec::with_capacity(lines.len());
    for (line_idx, line) in lines.iter_mut().enumerate() {
        if line_idx.is_multiple_of(64) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            return PageText {
                rotation: rotation_degrees(page_rot),
                truncated: true,
                ..Default::default()
            };
        }
        line.items.sort_by(|a, b| {
            a.rect
                .x
                .total_cmp(&b.rect.x)
                .then_with(|| a.stream_idx.cmp(&b.stream_idx))
        });
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut rtl_strong = 0usize;
        let mut ltr_strong = 0usize;
        let mut leftmost_strong: Option<ClusterKind> = None;
        let mut rightmost_strong: Option<ClusterKind> = None;
        for item in &line.items {
            if !item.text.trim().is_empty() {
                min_x = min_x.min(item.rect.x);
                max_x = max_x.max(item.rect.x + item.rect.w);
            }
            let k = classify_cluster(&item.text);
            if matches!(k, ClusterKind::Rtl | ClusterKind::Ltr) {
                if leftmost_strong.is_none() {
                    leftmost_strong = Some(k);
                }
                rightmost_strong = Some(k);
            }
            for ch in item.text.chars() {
                match char_class(ch) {
                    BidiClass::R | BidiClass::AL => rtl_strong += 1,
                    BidiClass::L => ltr_strong += 1,
                    _ => {}
                }
            }
        }
        let known_rtl = if rtl_strong > 0 && ltr_strong == 0 {
            Some(true)
        } else if ltr_strong > 0 && rtl_strong == 0 {
            Some(false)
        } else if rtl_strong > 0 && ltr_strong > 0 {
            detect_stream_direction(&line.items).or_else(|| {
                // Without direction marks from the producer, a mostly Arabic
                // line that starts with Arabic on the right reads from there,
                // wherever it is placed: "Windows 11 ماظن", "kg 12 نزولا".
                let mostly_arabic = ltr_strong < rtl_strong
                    && leftmost_strong == Some(ClusterKind::Ltr)
                    && rightmost_strong == Some(ClusterKind::Rtl)
                    && !line.items.iter().any(|c| c.in_reversed_chars);
                let leading_stop = line.items[0].text == "."
                    && rightmost_strong == Some(ClusterKind::Rtl);
                (mostly_arabic || leading_stop).then_some(true)
            })
        } else {
            Some(false)
        };
        dir_inputs.push(LineDirectionInput {
            baseline_y: line.baseline_y,
            font_size: line.font_size,
            min_x,
            max_x,
            rtl_strong,
            ltr_strong,
            known_rtl,
            leftmost_strong,
            rightmost_strong,
        });
    }

    let (line_dirs, _dir_steps, dir_cancelled) =
        resolve_line_directions(&dir_inputs, base_w, cancel);
    if dir_cancelled {
        return PageText {
            rotation: rotation_degrees(page_rot),
            truncated: true,
            ..Default::default()
        };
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

        let line_is_rtl = line_dirs[line_idx];
        let base_kind = if line_is_rtl {
            ClusterKind::Rtl
        } else {
            ClusterKind::Ltr
        };
        // Outlined text is drawn twice, filled and then stroked. Keep one copy,
        // or "15/03" would be read as "1155//0033".
        if line_dirs[line_idx] {
            line.items.dedup_by(|b, a| {
                a.run_id != b.run_id && a.text == b.text && a.font_size == b.font_size
                    && (a.rect.x - b.rect.x).abs() <= 0.01
                    && (a.baseline_y - b.baseline_y).abs() <= 0.01
            });
        }
        // Without right-to-left text the visual order is the reading order.
        let ltr_only = dir_inputs[line_idx].rtl_strong == 0;
        let line_has_explicit_spaces = line.items.iter().any(|c| c.text.trim().is_empty());
        // Gaps between whole /ActualText words separate words. They are not
        // letter spacing. The longest ligature, "\u{FDF2}", has four letters.
        let spans_of = |n: usize| {
            line.items.iter().filter(|c| c.is_actual_text && c.text.chars().nth(n).is_some()).count()
        };
        let word_spans = spans_of(4) > 0 || spans_of(1) * 2 >= line.items.len();
        let line_tracking = if word_spans {
            0.0
        } else {
            estimate_line_tracking(&line.items, line.font_size, line_has_explicit_spaces)
        };
        let mut kinds: Vec<ClusterKind> = line
            .items
            .iter()
            .map(|c| {
                if ltr_only {
                    ClusterKind::Ltr
                } else if c.text.trim().is_empty() {
                    ClusterKind::Space
                } else {
                    classify_cluster(&c.text)
                }
            })
            .collect();
        let len = kinds.len();

        // Step 0: Keep contiguous URLs (`https://...`) and email addresses (`a@b.c`) as a single
        // unbroken left-to-right token so query digits/punctuation never split or reverse.
        {
            let mut tok_start = 0usize;
            while tok_start < len {
                if kinds[tok_start] == ClusterKind::Space {
                    tok_start += 1;
                    continue;
                }
                let mut tok_end = tok_start + 1;
                while tok_end < len && kinds[tok_end] != ClusterKind::Space {
                    let prev_r = line.items[tok_end - 1].rect.x + line.items[tok_end - 1].rect.w;
                    let gap = line.items[tok_end].rect.x - prev_r;
                    let fs = line.items[tok_end - 1]
                        .font_size
                        .max(line.items[tok_end].font_size);
                    if gap > fs * 0.25 {
                        break;
                    }
                    tok_end += 1;
                }
                let all_url_chars = (tok_start..tok_end).all(|k| {
                    !line.items[k].text.is_empty()
                        && line.items[k].text.chars().all(is_url_email_char)
                });
                if all_url_chars && tok_end - tok_start >= 4 {
                    let mut combined = String::new();
                    for item in &line.items[tok_start..tok_end] {
                        combined.push_str(&item.text);
                    }
                    let has_ltr = combined.chars().any(|c| c.is_ascii_alphabetic());
                    // A handle such as "@name" is not an address.
                    let has_at = combined.trim_matches('@').contains('@');
                    if has_ltr && (combined.contains("://") || has_at) {
                        // Brackets around the address belong to the sentence.
                        let bracket = |k: usize| classify_bracket_char(&line.items[k].text).is_some();
                        let (mut first, mut last) = (tok_start, tok_end - 1);
                        while first < last && bracket(first) && bracket(last) {
                            first += 1;
                            last -= 1;
                        }
                        kinds[first..=last].fill(ClusterKind::Ltr);
                    }
                }
                tok_start = tok_end;
            }
        }

        // Step 0b: Keep contiguous alphanumeric identifiers containing BOTH Latin letters and
        // digits (`2B`, `3D`, `5G`, `A4`, `7-Zip`, `10th`, `2FA`, `COVID-19`, `12-AB-34`, `v2.4.1`)
        // as a single left-to-right token so digit-first identifiers never reverse on RTL lines.
        {
            let is_alnum_joiner = |s: &str| matches!(s, "-" | "_" | "." | "/" | "\u{2010}" | "\u{2011}");
            let mut tok_start = 0usize;
            while tok_start < len {
                let starts_ok = matches!(kinds[tok_start], ClusterKind::Ltr | ClusterKind::Num);
                if !starts_ok {
                    tok_start += 1;
                    continue;
                }
                let mut tok_end = tok_start + 1;
                while tok_end < len {
                    let k = kinds[tok_end];
                    let ok_kind = matches!(k, ClusterKind::Ltr | ClusterKind::Num)
                        || (k == ClusterKind::Neutral && is_alnum_joiner(&line.items[tok_end].text));
                    if !ok_kind {
                        break;
                    }
                    let prev_r = line.items[tok_end - 1].rect.x + line.items[tok_end - 1].rect.w;
                    let gap = line.items[tok_end].rect.x - prev_r;
                    let fs = line.items[tok_end - 1]
                        .font_size
                        .max(line.items[tok_end].font_size);
                    let same_run = line.items[tok_end - 1].run_id == line.items[tok_end].run_id;
                    let max_gap = if same_run { fs * 0.25 } else { fs * 0.18 };
                    if gap > max_gap {
                        break;
                    }
                    tok_end += 1;
                }
                // Trim trailing punctuation joiners (`-`, `_`, `.`, `/`) so sentence punctuation
                // after an identifier is never swallowed.
                let mut trimmed_end = tok_end;
                while trimmed_end > tok_start
                    && !matches!(kinds[trimmed_end - 1], ClusterKind::Ltr | ClusterKind::Num)
                {
                    trimmed_end -= 1;
                }
                let has_ltr = (tok_start..trimmed_end).any(|i| kinds[i] == ClusterKind::Ltr);
                let has_num = (tok_start..trimmed_end).any(|i| kinds[i] == ClusterKind::Num);
                if has_ltr && has_num {
                    // A logical stream can disambiguate visual "Zip-7":
                    // if it draws 7, then '-', then Zip, retain the numeric
                    // prefix as a separate RTL segment. With visual-only
                    // evidence, preserve the literal identifier.
                    let token = &line.items[tok_start..trimmed_end];
                    let split = token.iter().rposition(|item| item.text == "-").filter(|&i| {
                        line_is_rtl
                            && i > 0
                            && i + 1 < token.len()
                            && token[i + 1..].iter().all(|item| {
                                item.stream_idx < token[i].stream_idx
                                    && classify_cluster(&item.text) == ClusterKind::Num
                            })
                            && token[..i].iter().all(|item| item.stream_idx > token[i].stream_idx)
                    });
                    if let Some(i) = split {
                        kinds[tok_start..tok_start + i].fill(ClusterKind::Ltr);
                        kinds[tok_start + i] = ClusterKind::Rtl;
                    } else {
                        kinds[tok_start..trimmed_end].fill(ClusterKind::Ltr);
                    }
                }
                tok_start = tok_end;
            }
        }

        // Step 0c: A string drawn on its own without any Arabic, such as a
        // reference "LAB / 2026 - 084" or a date "18 / 11 / 2026" in the
        // opposite margin, already reads from left to right.
        if line_is_rtl {
            keep_separate_ltr_strings(&line.items, &mut kinds);
        }

        // Step 1: Numeric separators directly between two `Num` clusters stay part of the
        // numeric run (`2026/12/22`, `1,500.00`, `12:45`, `33:44`).
        // For European separators (`-`, `+`):
        // - On LTR lines: always keep inside `Num` (`+1-212-555-0111`, `11-22`).
        // - On RTL lines: per UAX #9 W2/W4, numbers after Arabic (`AL`) become `AN` and `-`/`+`
        //   resolve to RTL when emitted in separate visual runs (`0111 - 555 - 212 - 1 +`,
        //   `22 - 11`), so only keep `-`/`+` as `Num` when inside the SAME increasing-X `run_id`
        //   (explicit LTR-isolated phone number token).
        for idx in 1..len.saturating_sub(1) {
            if kinds[idx] != ClusterKind::Neutral {
                continue;
            }
            if kinds[idx - 1] == ClusterKind::Num && kinds[idx + 1] == ClusterKind::Num {
                let txt = &line.items[idx].text;
                if is_common_numeric_separator(txt) {
                    kinds[idx] = ClusterKind::Num;
                } else if is_european_numeric_separator(txt) {
                    let same_ltr_run = !line_is_rtl
                        || (line.items[idx].run_id == line.items[idx - 1].run_id
                            && line.items[idx].run_id == line.items[idx + 1].run_id
                            && !line.items[idx].in_reversed_chars);
                    if same_ltr_run {
                        kinds[idx] = ClusterKind::Num;
                    }
                }
            }
        }
        // Leading `+` immediately attached to a same-run LTR phone number on an RTL line stays Num.
        if line_is_rtl {
            for idx in 0..len.saturating_sub(1) {
                if kinds[idx] == ClusterKind::Neutral
                    && line.items[idx].text == "+"
                    && kinds[idx + 1] == ClusterKind::Num
                    && line.items[idx].run_id == line.items[idx + 1].run_id
                    && !line.items[idx].in_reversed_chars
                {
                    kinds[idx] = ClusterKind::Num;
                }
            }
        }

        // Step 1b: UAX #9 Rule N0 — resolve matched paired brackets (`()`, `[]`, `{}`, `«»`,
        // `‹›`, `⟨⟩`, including nested pairs while leaving unclosed brackets as `Neutral`)
        // together BEFORE general neutral resolution so brackets at script boundaries never
        // split onto opposite sides of an embedded LTR/RTL phrase.
        let mut skip_bracket_mirror = vec![false; len];
        resolve_paired_brackets(&line.items, &mut kinds, &mut skip_bracket_mirror, line_is_rtl);

        // Arabic drawn from the right edge towards the left.
        let logical_stream = line_is_rtl
            && line.items[0].stream_idx > line.items[len - 1].stream_idx;
        let marked_spans = line.items.iter().any(|c| c.in_reversed_chars);
        // Words read from left to right unless the drawing order proves
        // otherwise. How they are split into strings proves nothing: Chrome
        // also starts a new string for kerning, bold and colour.
        let drawn_in_order = |a: usize, b: usize| line.items[a].stream_idx < line.items[b].stream_idx;
        if line_is_rtl {
            // A number joins the Latin text on its left when it was also drawn
            // after it ("Windows 11", "LAB / 2026 - 084"), when it bridges two
            // Latin words, or when it finishes a Latin phrase before a
            // mirrored, unmatched bracket.
            let mut latin: Option<usize> = None;
            let mut previous = None;
            let mut i = 0;
            while i < len {
                if kinds[i] == ClusterKind::Num {
                    let start = i;
                    while i < len && kinds[i] == ClusterKind::Num {
                        i += 1;
                    }
                    let drawn_after = latin.is_some_and(|j| {
                        drawn_in_order(j, start)
                            && !line.items[start].in_reversed_chars
                            && (logical_stream || !ends_with_unit(&line.items, j))
                    });
                    let bridges = previous == Some(ClusterKind::Ltr)
                        && (i..len).find(|&j| kinds[j] != ClusterKind::Space).is_some_and(|j| {
                            kinds[j] == ClusterKind::Ltr
                                || classify_bracket_char(&line.items[j].text)
                                    .is_some_and(|(_, open)| !open)
                        });
                    latin = None;
                    if drawn_after || bridges {
                        kinds[start..i].fill(ClusterKind::Ltr);
                        latin = Some(i - 1);
                    }
                    previous = Some(kinds[i - 1]);
                } else {
                    match kinds[i] {
                        ClusterKind::Ltr => latin = Some(i),
                        ClusterKind::Space => {}
                        ClusterKind::Neutral
                            if classify_bracket_char(&line.items[i].text).is_none() => {}
                        _ => latin = None,
                    }
                    if kinds[i] != ClusterKind::Space {
                        previous = Some(kinds[i]);
                    }
                    i += 1;
                }
            }
        }

        // Step 2: O(N) linear neutral-direction resolution via precomputed prev/next non-neutral
        // passes. Explicit whitespace (`ClusterKind::Space`) at script boundaries stays `Space`
        // so it can NEVER be absorbed into an RTL run and reversed away from the boundary!
        let mut prev_non_neutral = vec![None; len];
        let mut last_nn = None;
        for (idx, &k) in kinds.iter().enumerate() {
            if idx.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
                assembly_truncated = true;
                break;
            }
            if !matches!(k, ClusterKind::Neutral | ClusterKind::Space) {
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
            if !matches!(k, ClusterKind::Neutral | ClusterKind::Space) {
                upcoming_nn = Some((idx, k));
            } else {
                next_non_neutral[idx] = upcoming_nn;
            }
        }
        for idx in 0..len {
            if kinds[idx] == ClusterKind::Space {
                // Keep space attached inside homogeneous LTR or RTL runs, but preserve it as a
                // standalone `Space` boundary whenever it separates different kinds (or edges)!
                let ps = prev_non_neutral[idx].map(|(_, k)| k);
                let ns = next_non_neutral[idx].map(|(_, k)| k);
                kinds[idx] = match (ps, ns) {
                    (Some(ClusterKind::Rtl), Some(ClusterKind::Rtl)) => ClusterKind::Rtl,
                    (Some(ClusterKind::Ltr), Some(ClusterKind::Ltr)) => ClusterKind::Ltr,
                    (Some(ClusterKind::Ltr), Some(ClusterKind::Num))
                    | (Some(ClusterKind::Num), Some(ClusterKind::Ltr))
                        if !line_is_rtl
                            || prev_non_neutral[idx].zip(next_non_neutral[idx]).is_some_and(
                                // The drawing order tells "Windows 11" from
                                // "USD 250" with the amount drawn first.
                                |((pi, _), (ni, _))| {
                                    drawn_in_order(pi, ni)
                                        && !(kinds[ni] == ClusterKind::Num
                                            && !logical_stream
                                            && ends_with_unit(&line.items, pi))
                                },
                            ) =>
                    {
                        ClusterKind::Ltr
                    }
                    _ => ClusterKind::Space,
                };
                continue;
            }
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
                (Some(ClusterKind::Ltr | ClusterKind::Rtl), Some(ClusterKind::Ltr | ClusterKind::Rtl)) => {
                    // "C#" and "@name" follow the line direction, like any
                    // punctuation, unless the symbol was drawn as part of
                    // the Latin word it touches.
                    let part_of = |l: usize, r: usize, word: usize| {
                        let (a, b) = (&line.items[l], &line.items[r]);
                        kinds[word] == ClusterKind::Ltr
                            && b.rect.x - (a.rect.x + a.rect.w) <= a.font_size.max(b.font_size) * 0.18
                            && if marked_spans {
                                a.run_id == b.run_id
                            } else {
                                logical_stream && a.stream_idx < b.stream_idx
                            }
                    };
                    if (idx > 0 && part_of(idx - 1, idx, idx - 1))
                        || (idx + 1 < len && part_of(idx, idx + 1, idx + 1))
                    {
                        ClusterKind::Ltr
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
            items: Vec<(RawCluster, bool)>,
            min_x: f32,
            max_x: f32,
            max_fs: f32,
        }
        let mut runs: Vec<Run> = Vec::new();
        for ((item, kind), skip_m) in line
            .items
            .into_iter()
            .zip(kinds)
            .zip(skip_bracket_mirror)
        {
            let ix0 = item.rect.x;
            let ix1 = item.rect.x + item.rect.w;
            let ifs = item.font_size;
            if let Some(last) = runs.last_mut() {
                if last.kind == kind {
                    last.min_x = last.min_x.min(ix0);
                    last.max_x = last.max_x.max(ix1);
                    last.max_fs = last.max_fs.max(ifs);
                    last.items.push((item, skip_m));
                    continue;
                }
            }
            runs.push(Run {
                kind,
                items: vec![(item, skip_m)],
                min_x: ix0,
                max_x: ix1,
                max_fs: ifs,
            });
        }

        // Build ordered emission schedule using 3-level UAX #9 visual-to-logical reconstruction,
        // preserving exact outer island visual edges `[entry_min_x, exit_max_x]` for inter-run
        // spacing at LTR/RTL transitions:
        // - Base RTL (`line_is_rtl`): merge adjacent `Ltr` + `Num` ONLY when they share a single
        //   level-2 run (`run_id`) or directly touch without a `Space` run (so `"Annual Report 2026"`
        //   and `"ABC 123"` stay LTR, while `"المبلغ 1,500.00 USD"` and `"النص الصغير 11 ll"` keep
        //   their UAX #9 separate-run order `"1,500.00 USD"` and `"11 ll"`!).
        // - Base LTR (`!line_is_rtl`): group embedded RTL islands (`Rtl` ... `Num`/`Space`/`Rtl` ... `Rtl`)
        //   and reverse their sub-runs so `"Report: تقرير 2026 المالي"` extracts in exact reading order.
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
                let starts_ltr_seg = r.kind == ClusterKind::Ltr
                    || (r.kind == ClusterKind::Num
                        && iter.peek().is_some_and(|next_r| {
                            next_r.kind == ClusterKind::Ltr
                                && (next_r.min_x - r.max_x) <= r.max_fs.max(next_r.max_fs) * 0.18
                        }));
                if starts_ltr_seg {
                    let mut seg = vec![r];
                    while let Some(next_r) = iter.peek() {
                        if !matches!(next_r.kind, ClusterKind::Ltr | ClusterKind::Num) {
                            break;
                        }
                        let prev_r = seg.last().unwrap();
                        let same_run = prev_r
                            .items
                            .last()
                            .zip(next_r.items.first())
                            .is_some_and(|((a, _), (b, _))| a.run_id == b.run_id);
                        let touching = (next_r.min_x - prev_r.max_x)
                            <= prev_r.max_fs.max(next_r.max_fs) * 0.18;
                        if same_run || touching {
                            seg.push(iter.next().unwrap());
                        } else {
                            break;
                        }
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
                            Some(ClusterKind::Num | ClusterKind::Space) => {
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
            // Explicit spaces are real glyphs, including indentation and
            // repeated separators. Emit their original bytes and geometry.
            let degenerate_zero_span = run.items.len() > 1
                && (run.max_x - run.min_x) < 0.01
                && !run.items.iter().any(|(it, _)| it.in_reversed_chars);
            if run.kind == ClusterKind::Rtl && !degenerate_zero_span {
                run.items.reverse();
                for (item, skip_m) in &mut run.items {
                    if !item.is_actual_text && !*skip_m {
                        if let Some(mirrored) = mirror_rtl_punctuation(&item.text) {
                            item.text = mirrored.to_string();
                        }
                    }
                }
            }

            if let (Some((prev_l, prev_r, prev_fs)), Some((first, _))) =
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

            // Compute run-local and line-level typical letter-spacing (tracking) gap so
            // letter-spaced text (both PDF `Tc` and CSS `letter-spacing` via `Td`) never splits
            // words or short numbers into single characters (`"B I L L 1 1"` -> `"BILL 11"`).
            let typical_tracking = if word_spans {
                0.0
            } else {
                let plain_items: Vec<&RawCluster> = run.items.iter().map(|(it, _)| it).collect();
                estimate_run_tracking(
                    &plain_items,
                    run.kind == ClusterKind::Rtl && !degenerate_zero_span,
                    run.max_fs,
                    line_has_explicit_spaces,
                )
                .max(line_tracking)
            };

            let mut prev_item: Option<(f32, f32, f32, f32)> = None;

            for (item, _) in run.items {
                if out.glyphs.len() >= limits.max_page_glyphs {
                    assembly_truncated = true;
                    break;
                }
                if let Some((pl, pr, pfs, pcs)) = prev_item {
                    let raw_gap = if run.kind == ClusterKind::Rtl && !degenerate_zero_span {
                        pl - (item.rect.x + item.rect.w)
                    } else {
                        item.rect.x - pr
                    };
                    let tracking = pcs.min(item.char_space).max(typical_tracking);
                    let effective_gap = raw_gap - tracking;
                    let space_threshold = pfs.max(item.font_size) * 0.25;
                    if effective_gap > space_threshold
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

                append_cluster(&mut out, &item, base_w, base_h, page_rot);

                prev_item = Some((
                    item.rect.x,
                    item.rect.x + item.rect.w,
                    item.font_size,
                    item.char_space,
                ));
            }

            prev_run_bounds = Some((exit_min_x, exit_max_x, run.max_fs));
        }
    }

    out.rotation = rotation_degrees(page_rot);
    out.truncated = collection_truncated || assembly_truncated;
    out
}

/// Estimate uniform positive intra-word letter-spacing (tracking) across an entire visually
/// sorted line so short runs on a tracked line (e.g. `"11"` in `"BILL 11"`) inherit the line's
/// tracking baseline.
fn estimate_line_tracking(
    items_by_x: &[RawCluster],
    max_fs: f32,
    line_has_explicit_spaces: bool,
) -> f32 {
    if !line_has_explicit_spaces || items_by_x.len() < 3 {
        return 0.0;
    }
    let mut gaps: Vec<f32> = Vec::with_capacity(items_by_x.len());
    for pair in items_by_x.windows(2) {
        let a = &pair[0];
        let b = &pair[1];
        if a.text.trim().is_empty() || b.text.trim().is_empty() {
            continue;
        }
        let raw_gap = b.rect.x - (a.rect.x + a.rect.w);
        let adj = raw_gap - a.char_space.min(b.char_space);
        if adj.is_finite() {
            gaps.push(adj);
        }
    }
    if gaps.len() < 2 {
        return 0.0;
    }
    gaps.sort_by(f32::total_cmp);
    let p35 = gaps[(gaps.len() * 35) / 100];
    if p35 <= 0.5 || p35 > max_fs * 0.45 {
        return 0.0;
    }
    let tol = max_fs * 0.14;
    let clustered = gaps.iter().filter(|&&g| (g - p35).abs() <= tol).count();
    if clustered * 2 >= gaps.len() {
        p35
    } else {
        0.0
    }
}

/// Estimate uniform positive intra-word letter-spacing (tracking) within an ordered `Run`
/// (e.g., CSS `letter-spacing: 0.28em` emitted as per-glyph `Td` jumps) while never suppressing
/// real word spaces on normally tracked lines.
fn estimate_run_tracking(
    items: &[&RawCluster],
    is_rtl: bool,
    max_fs: f32,
    line_has_explicit_spaces: bool,
) -> f32 {
    if items.len() < 3 {
        return 0.0;
    }
    let mut gaps: Vec<f32> = Vec::with_capacity(items.len());
    for pair in items.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if a.text.trim().is_empty() || b.text.trim().is_empty() {
            continue;
        }
        let raw_gap = if is_rtl {
            a.rect.x - (b.rect.x + b.rect.w)
        } else {
            b.rect.x - (a.rect.x + a.rect.w)
        };
        let adj = raw_gap - a.char_space.min(b.char_space);
        if adj.is_finite() {
            gaps.push(adj);
        }
    }
    if gaps.len() < 2 {
        return 0.0;
    }
    gaps.sort_by(f32::total_cmp);
    let p35 = gaps[(gaps.len() * 35) / 100];
    if p35 <= 0.5 || p35 > max_fs * 0.45 {
        return 0.0;
    }
    let tol = max_fs * 0.14;
    let clustered = gaps.iter().filter(|&&g| (g - p35).abs() <= tol).count();
    if line_has_explicit_spaces {
        // Explicit space glyphs mark word breaks; uniform intra-word gaps up to 0.45em are tracking.
        if clustered * 2 >= gaps.len() {
            return p35;
        }
    } else {
        // Without explicit spaces, require a tight intra-word cluster AND larger word gaps above it.
        let has_word_break = gaps.iter().any(|&g| g >= p35 + max_fs * 0.25);
        if clustered * 2 >= gaps.len() && has_word_break {
            return p35;
        }
    }
    0.0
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

    fn shape(&mut self, bounds: KurboRect, props: DrawProps<'_>, mode: &DrawMode, rectangle: bool) {
        if !self.check_budget() || matches!(mode, DrawMode::Invisible) {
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
        self.mc_context_seq = self.mc_context_seq.wrapping_add(1);
        self.last_fill_sig = None;
        let replacement = properties
            .and_then(|d| d.get::<PdfString<'_>>(b"ActualText"))
            .map(|s| decode_pdf_string_bounded(s.as_bytes(), self.limits.max_page_text_bytes));
        // A single span can contain thousands of separate drawing operations.
        let replacement_hash = replacement.as_deref().map_or(0, replacement_hash);
        self.actual_text_stack.push(ActualTextFrame {
            replacement_hash,
            mc_id: self.mc_context_seq,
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
        self.mc_context_seq = self.mc_context_seq.wrapping_add(1);
        self.last_fill_sig = None;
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

        // Deduplicate `TextRenderingMode::FillStroke` (`2 Tr`) faux-bold runs, where
        // `hayro-interpret` invokes `draw_glyph_run` twice back-to-back (Fill then Stroke).
        // Compare font + glyph identity + char_code + Unicode + positions + active `/ActualText`
        // marked-content context so distinct glyphs or distinct `/ActualText` spans at the same
        // origin (e.g. filled `A` then stroked `B`, or two `/ActualText` spans sharing one glyph)
        // are NEVER merged.
        let (active_mc_id, active_hash) = self
            .actual_text_stack
            .iter()
            .rev()
            .find_map(|f| f.replacement.as_ref().map(|_| (f.mc_id, f.replacement_hash)))
            .unwrap_or_default();
        let sig = compute_run_sig(props.transform, glyphs, active_mc_id, active_hash);
        match mode {
            DrawMode::Fill(_) | DrawMode::FillAndStroke(_, _) => {
                self.last_fill_sig = Some(sig);
            }
            DrawMode::Stroke(_) => {
                if self.last_fill_sig.take().as_ref() == Some(&sig) {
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
                    self.push_cluster(
                        s,
                        rect,
                        baseline_y,
                        font_size,
                        0.0,
                        run_id,
                        false,
                    );
                }
                Some(BfString::String(s)) => {
                    self.push_cluster(
                        &s,
                        rect,
                        baseline_y,
                        font_size,
                        0.0,
                        run_id,
                        false,
                    );
                }
                None => {
                    let code = glyph.char_code();
                    if (0x20..=0x7E).contains(&code) {
                        if let Some(ch) = char::from_u32(code) {
                            let mut buf = [0u8; 4];
                            let s = ch.encode_utf8(&mut buf);
                            self.push_cluster(
                                s,
                                rect,
                                baseline_y,
                                font_size,
                                0.0,
                                run_id,
                                false,
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static HASHED_REPLACEMENT_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn replacement_hash(text: &str) -> u64 {
    #[cfg(test)]
    HASHED_REPLACEMENT_BYTES.set(HASHED_REPLACEMENT_BYTES.get() + text.len());
    text_hash(text)
}

fn text_hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf29ce484222325, |h, byte| {
        (h ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

fn compute_run_sig(
    props_transform: Affine,
    glyphs: &[PositionedGlyph<'_>],
    mc_id: u64,
    actual_text_hash: u64,
) -> RunSig {
    let first_p = (props_transform * glyphs[0].transform()) * Point::ZERO;
    let last_p = (props_transform * glyphs[glyphs.len() - 1].transform()) * Point::ZERO;
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut mix = |value: u64| {
        hash = (hash.rotate_left(17) ^ value).wrapping_mul(0x9e3779b185ebca87);
    };
    for g in glyphs {
        let p = (props_transform * g.transform()) * Point::ZERO;
        mix(((p.x * 10.0).round() as i32) as u64);
        mix(((p.y * 10.0).round() as i32) as u64);
        mix(g.char_code() as u64);
        match &**g {
            Glyph::Outline(og) => {
                let id = og.identifier();
                mix(id.font_key() as u64);
                mix((id.font_key() >> 64) as u64);
                mix(id.glyph_key() as u64);
                mix((id.glyph_key() >> 64) as u64);
            }
            Glyph::Type3(t3) => {
                mix(t3.cache_key() as u64);
                mix((t3.cache_key() >> 64) as u64);
            }
        }
        match g.as_unicode() {
            Some(BfString::Char(ch)) => mix((ch as u32) as u64),
            Some(BfString::String(s)) => mix(text_hash(&s)),
            None => mix(u64::MAX),
        }
    }
    RunSig {
        len: glyphs.len(),
        first_x: (first_p.x * 10.0).round() as i32,
        first_y: (first_p.y * 10.0).round() as i32,
        last_x: (last_p.x * 10.0).round() as i32,
        last_y: (last_p.y * 10.0).round() as i32,
        glyph_hash: hash,
        mc_id,
        actual_text_hash,
    }
}

/// Summary metadata for one grouped text line used by [`resolve_line_directions`].
#[derive(Clone, Copy)]
struct LineDirectionInput {
    baseline_y: f32,
    font_size: f32,
    min_x: f32,
    max_x: f32,
    rtl_strong: usize,
    ltr_strong: usize,
    known_rtl: Option<bool>,
    leftmost_strong: Option<ClusterKind>,
    rightmost_strong: Option<ClusterKind>,
}

/// Maximum neighbors checked on each side of an ambiguous line in Y-sorted order.
/// Guarantees strictly O(N) total neighbor comparisons even if thousands of lines share one Y.
const MAX_DIR_NEIGHBORS_PER_SIDE: usize = 32;

/// Decide paragraph direction (`true` = RTL, `false` = LTR) for every line in `O(N log N)` time
/// using Y-sorted bounded neighbor lookup and cooperative cancellation checks.
///
/// Evidence hierarchy:
/// 1. Pure script or consistent logical content-stream direction (`known_rtl`)
/// 2. Matching strong script on both visual outer edges (sandwiched island)
/// 3. Alignment against neighboring lines in the same text block and the page's text edge
/// 4. Majority script (tie-break: rightmost strong character)
///
/// Returns `(line_dirs, neighbor_steps, cancelled)`.
fn resolve_line_directions(
    inputs: &[LineDirectionInput],
    base_w: f32,
    cancel: Option<&AtomicBool>,
) -> (Vec<bool>, usize, bool) {
    let n = inputs.len();
    if n == 0 {
        return (Vec::new(), 0, false);
    }
    if cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
        return (Vec::new(), 0, true);
    }

    // Build Y-sorted index + inverse rank in O(N log N) so neighbor lookup is local.
    let mut y_order: Vec<usize> = (0..n).collect();
    y_order.sort_by(|&a, &b| inputs[a].baseline_y.total_cmp(&inputs[b].baseline_y));
    let mut rank_of = vec![0usize; n];
    let mut max_fs_all = 0.0f32;
    for (rank, &idx) in y_order.iter().enumerate() {
        rank_of[idx] = rank;
        if inputs[idx].font_size.is_finite() {
            max_fs_all = max_fs_all.max(inputs[idx].font_size);
        }
    }

    let mut line_dirs: Vec<bool> = Vec::with_capacity(n);
    let mut steps = 0usize;

    for (idx, meta) in inputs.iter().enumerate() {
        if idx.is_multiple_of(64) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            return (Vec::new(), steps, true);
        }
        if let Some(dir) = meta.known_rtl {
            line_dirs.push(dir);
            continue;
        }
        if meta.leftmost_strong == meta.rightmost_strong {
            if let Some(edge_kind) = meta.leftmost_strong {
                line_dirs.push(edge_kind == ClusterKind::Rtl);
                continue;
            }
        }

        let fs = meta.font_size;
        let y = meta.baseline_y;
        let rank = rank_of[idx];
        let outer_y_limit = max_fs_all.max(fs) * 4.5;

        let mut blk_min = meta.min_x;
        let mut blk_max = meta.max_x;
        let mut nbr_rtl = 0usize;
        let mut nbr_ltr = 0usize;

        // Walk backward in Y-sorted order (bounded by both vertical window and step cap).
        let mut back_checked = 0usize;
        let mut pos = rank;
        while pos > 0 && back_checked < MAX_DIR_NEIGHBORS_PER_SIDE {
            pos -= 1;
            back_checked += 1;
            steps += 1;
            let j = y_order[pos];
            let other = &inputs[j];
            let dy = (y - other.baseline_y).abs();
            if dy > outer_y_limit {
                break;
            }
            if dy <= fs.max(other.font_size) * 4.5 && other.min_x.is_finite() {
                blk_min = blk_min.min(other.min_x);
                blk_max = blk_max.max(other.max_x);
                match other.known_rtl {
                    Some(true) => nbr_rtl += 1,
                    Some(false) => nbr_ltr += 1,
                    None => {}
                }
            }
        }

        // Walk forward in Y-sorted order (bounded by both vertical window and step cap).
        let mut fwd_checked = 0usize;
        let mut pos = rank + 1;
        while pos < n && fwd_checked < MAX_DIR_NEIGHBORS_PER_SIDE {
            fwd_checked += 1;
            steps += 1;
            let j = y_order[pos];
            let other = &inputs[j];
            let dy = (other.baseline_y - y).abs();
            if dy > outer_y_limit {
                break;
            }
            if dy <= fs.max(other.font_size) * 4.5 && other.min_x.is_finite() {
                blk_min = blk_min.min(other.min_x);
                blk_max = blk_max.max(other.max_x);
                match other.known_rtl {
                    Some(true) => nbr_rtl += 1,
                    Some(false) => nbr_ltr += 1,
                    None => {}
                }
            }
            pos += 1;
        }

        let mut aligned_dir: Option<bool> = None;
        if meta.min_x.is_finite() && meta.max_x.is_finite() {
            let flush_right_blk =
                (blk_max - meta.max_x) <= fs * 1.5 && (meta.min_x - blk_min) > fs * 2.0;
            let flush_left_blk =
                (meta.min_x - blk_min) <= fs * 1.5 && (blk_max - meta.max_x) > fs * 2.0;
            if flush_right_blk && !flush_left_blk {
                aligned_dir = Some(true);
            } else if flush_left_blk && !flush_right_blk {
                aligned_dir = Some(false);
            } else {
                let left_margin = meta.min_x.max(0.0);
                let right_margin = (base_w - meta.max_x).max(0.0);
                let line_width = (meta.max_x - meta.min_x).max(0.0);
                if line_width < base_w * 0.80 {
                    if right_margin + fs * 2.0 < left_margin && right_margin <= base_w * 0.25 {
                        aligned_dir = Some(true);
                    } else if left_margin + fs * 2.0 < right_margin && left_margin <= base_w * 0.25
                    {
                        aligned_dir = Some(false);
                    }
                }
            }
        }
        if aligned_dir.is_none() && (nbr_rtl > 0 || nbr_ltr > 0) && nbr_rtl != nbr_ltr {
            aligned_dir = Some(nbr_rtl > nbr_ltr);
        }

        let resolved = aligned_dir.unwrap_or_else(|| {
            if meta.rtl_strong != meta.ltr_strong {
                meta.rtl_strong > meta.ltr_strong
            } else {
                meta.rightmost_strong == Some(ClusterKind::Rtl)
            }
        });
        line_dirs.push(resolved);
    }

    (line_dirs, steps, false)
}

/// Classify a single-character cluster as a UAX #9 paired bracket:
/// returns `Some((pair_id, is_logical_open))` for `()`, `[]`, `{}`, `«»`, `‹›`, `⟨⟩`.
fn classify_bracket_char(text: &str) -> Option<(u8, bool)> {
    let mut chars = text.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    match ch {
        '(' => Some((0, true)),
        ')' => Some((0, false)),
        '[' => Some((1, true)),
        ']' => Some((1, false)),
        '{' => Some((2, true)),
        '}' => Some((2, false)),
        '\u{00AB}' => Some((3, true)),  // «
        '\u{00BB}' => Some((3, false)), // »
        '\u{2039}' => Some((4, true)),  // ‹
        '\u{203A}' => Some((4, false)), // ›
        '\u{27E8}' => Some((5, true)),  // ⟨
        '\u{27E9}' => Some((5, false)), // ⟩
        _ => None,
    }
}

/// UAX #9 Rule N0 paired bracket resolution across visually left-to-right clusters on one line.
///
/// Handles both:
/// - Visual-order brackets (`(` on visual left, `)` on visual right, e.g. Story/Word/LTR Chrome)
/// - RTL logical-`/ActualText` brackets (`)` on visual left, `(` on visual right, e.g. Chrome/Skia)
///
/// Resolves each matched pair `(left, right)` together in logical opening order (nested pairs
/// supported up to the 63-deep stack cap). Sets `skip_mirror[idx] = true` on already-logical RTL bracket pairs so they are
/// never double-mirrored during RTL run reversal.
fn resolve_paired_brackets(
    items: &[RawCluster],
    kinds: &mut [ClusterKind],
    skip_mirror: &mut [bool],
    line_is_rtl: bool,
) {
    const MAX_BRACKET_STACK: usize = 63;
    let len = items.len();
    if len < 2 {
        return;
    }

    let mut pairs: Vec<(usize, usize, bool)> = Vec::new();
    let mut paired = vec![false; len];

    // Pass 1: Match brackets using each cluster's expected visual orientation:
    // - Inside `/ReversedChars` with `/ActualText`, Chrome emits logical `)` at visual left and
    //   logical `(` at visual right (`swapped = true`).
    // - Otherwise, visual left is `(` and visual right is `)` (`swapped = false`).
    {
        let mut stack: Vec<(usize, u8, bool)> = Vec::new();
        for idx in 0..len {
            if kinds[idx] != ClusterKind::Neutral {
                continue;
            }
            let Some((pair_id, is_logical_open)) = classify_bracket_char(&items[idx].text) else {
                continue;
            };
            let swapped = items[idx].is_actual_text && items[idx].in_reversed_chars;
            let acts_as_visual_left = if swapped {
                !is_logical_open
            } else {
                is_logical_open
            };
            if acts_as_visual_left {
                if stack.len() < MAX_BRACKET_STACK {
                    stack.push((idx, pair_id, swapped));
                }
            } else if let Some(pos) = stack.iter().rposition(|&(_, pid, _)| pid == pair_id) {
                let (left_idx, _, left_swapped) = stack[pos];
                stack.truncate(pos);
                paired[left_idx] = true;
                paired[idx] = true;
                pairs.push((left_idx, idx, swapped || left_swapped));
            }
        }
    }

    // A reversed span may contain an ordinary Latin pair, or a producer
    // may write logical RTL brackets without marking the span.
    for swapped in [false, true] {
        if !line_is_rtl {
            break;
        }
        let mut stack: Vec<(usize, u8)> = Vec::new();
        for idx in 0..len {
            if paired[idx] || kinds[idx] != ClusterKind::Neutral {
                continue;
            }
            let Some((pair_id, is_logical_open)) = classify_bracket_char(&items[idx].text) else {
                continue;
            };
            if is_logical_open != swapped {
                if stack.len() < MAX_BRACKET_STACK {
                    stack.push((idx, pair_id));
                }
            } else if let Some(pos) = stack.iter().rposition(|&(_, pid)| pid == pair_id) {
                let (left_idx, _) = stack[pos];
                stack.truncate(pos);
                paired[left_idx] = true;
                paired[idx] = true;
                pairs.push((left_idx, idx, swapped));
            }
        }
    }

    if line_is_rtl {
        // An unmatched visual ')' at the right edge opens the phrase
        // logically. An unmatched '(' at the left stays with Latin text.
        for (idx, item) in items.iter().enumerate() {
            if !paired[idx] && kinds[idx] == ClusterKind::Neutral {
                if let Some((_, open)) = classify_bracket_char(&item.text) {
                    if !open {
                        kinds[idx] = ClusterKind::Rtl;
                    } else if kinds[idx + 1..].iter().find(|&&k| k != ClusterKind::Space)
                        == Some(&ClusterKind::Ltr)
                    {
                        kinds[idx] = ClusterKind::Ltr;
                    }
                }
            }
        }
    }

    if pairs.is_empty() {
        return;
    }

    // Process pairs in logical opening order (UAX #9 N0):
    // - LTR line: ascending `left` index.
    // - RTL line: descending `right` index (rightmost opening bracket first).
    if line_is_rtl {
        pairs.sort_by_key(|a| std::cmp::Reverse(a.1));
    } else {
        pairs.sort_by_key(|a| a.0);
    }

    let strong_for_n0 = |k: ClusterKind| -> Option<ClusterKind> {
        match k {
            ClusterKind::Ltr => Some(ClusterKind::Ltr),
            ClusterKind::Rtl | ClusterKind::Num => Some(ClusterKind::Rtl),
            ClusterKind::Neutral | ClusterKind::Space => None,
        }
    };

    let e = if line_is_rtl {
        ClusterKind::Rtl
    } else {
        ClusterKind::Ltr
    };
    let o = if line_is_rtl {
        ClusterKind::Ltr
    } else {
        ClusterKind::Rtl
    };

    for (left, right, already_logical_rtl) in pairs {
        let mut has_e = false;
        let mut has_o = false;
        let mut inside_has_true_rtl = false;
        for &k in &kinds[left + 1..right] {
            if k == ClusterKind::Rtl {
                inside_has_true_rtl = true;
            }
            if let Some(s) = strong_for_n0(k) {
                if s == e {
                    has_e = true;
                    break;
                } else if s == o {
                    has_o = true;
                }
            }
        }

        // Inside a Latin phrase the preceding word is on the visual left,
        // even on an RTL page. Resolve the inner pair before its brackets
        // can split the phrase into independently reversed runs.
        // The word may end with a number, as in "Nokia 3310 (2017)".
        let word_before = kinds[..left].iter().rposition(|&k| k != ClusterKind::Space).filter(|&i| {
            kinds[..=i].iter().rev().find(|k| !matches!(k, ClusterKind::Space | ClusterKind::Num))
                == Some(&ClusterKind::Ltr)
        });
        let embedded_latin = line_is_rtl
            && !already_logical_rtl
            // Visual "B (A-2)" is "(A-2) B" only when drawn in that order.
            && word_before.is_some_and(|i| items[i].stream_idx < items[left].stream_idx)
            && !kinds[left + 1..right].contains(&ClusterKind::Rtl);
        let resolved = if embedded_latin {
            Some(ClusterKind::Ltr)
        } else if has_e {
            Some(e)
        } else if has_o {
            if line_is_rtl {
                // Logical preceding context on an RTL line is to the visual RIGHT of `right`.
                let prev_logical = kinds[right + 1..len]
                    .iter()
                    .copied()
                    .find_map(strong_for_n0);
                Some(if prev_logical == Some(o) { o } else { e })
            } else {
                // Logical preceding context on an LTR line is to the visual LEFT of `left`.
                let prev_logical = kinds[..left]
                    .iter()
                    .rev()
                    .copied()
                    .find_map(strong_for_n0);
                // When an RTL parenthetical sits inside an embedded RTL island on an LTR line
                // (e.g. `Report: تقرير (مالي) 2026` -> visually `Report: (مالي) تقرير 2026`),
                // the preceding RTL word sits to the visual RIGHT of `right`.
                let next_visual_rtl = inside_has_true_rtl
                    && kinds[right + 1..len]
                        .iter()
                        .copied()
                        .find_map(|k| match k {
                            ClusterKind::Rtl => Some(true),
                            ClusterKind::Ltr => Some(false),
                            _ => None,
                        })
                        == Some(true);
                if prev_logical == Some(ClusterKind::Rtl) || next_visual_rtl {
                    Some(ClusterKind::Rtl)
                } else {
                    Some(ClusterKind::Ltr)
                }
            }
        } else {
            None
        };

        if let Some(dir) = resolved {
            kinds[left] = dir;
            kinds[right] = dir;
            if dir == ClusterKind::Rtl && already_logical_rtl {
                skip_mirror[left] = true;
                skip_mirror[right] = true;
            }
        }
    }
}

/// Measure uniform positive character spacing (`Tc`) inside a single `Tj`/`TJ` glyph run
/// from `(next_x - (x + advance_w))` across consecutive non-whitespace, non-mark pairs.
fn estimate_in_run_char_space(items: &[RawCluster]) -> f32 {
    let mut non_space_pairs = 0usize;
    let mut pos_gaps = Vec::new();
    let mut max_fs: f32 = 12.0;
    for pair in items.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        if a.is_mark || b.is_mark || a.text.trim().is_empty() || b.text.trim().is_empty()
            || (a.baseline_y - b.baseline_y).abs() > a.font_size * 0.45
        {
            continue;
        }
        non_space_pairs += 1;
        max_fs = max_fs.max(a.font_size);
        let dx = b.rect.x - a.rect.x - a.rect.w;
        if dx > 0.5 && dx <= a.font_size * 0.65 {
            pos_gaps.push(dx);
        }
    }

    if non_space_pairs < 2 || pos_gaps.len() * 5 < non_space_pairs * 3 {
        return 0.0;
    }
    pos_gaps.sort_by(f32::total_cmp);
    let min_g = pos_gaps[0];
    let tol = (max_fs * 0.08).max(0.5);
    let near_min = pos_gaps.iter().filter(|&&g| (g - min_g).abs() <= tol).count();
    if near_min * 5 >= non_space_pairs * 3 {
        min_g
    } else {
        0.0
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_replacement_is_hashed_once_for_many_draws() {
        use pdf_writer::{Name, Pdf, Rect as PdfRect, Ref};
        let mut pdf = Pdf::new();
        let [root, pages, page, stream, font] = [1, 2, 3, 4, 5].map(Ref::new);
        pdf.catalog(root).pages(pages);
        pdf.pages(pages).kids([page]).count(1);
        pdf.type1_font(font).base_font(Name(b"Helvetica"));
        pdf.page(page).parent(pages).media_box(PdfRect::new(0., 0., 600., 800.))
            .contents(stream).resources().fonts().pair(Name(b"F"), font);
        let replacement = "a".repeat(4096);
        let draws = "1 0 0 1 10 40 Tm (a) Tj ".repeat(4096);
        pdf.stream(stream, format!("BT /F 8 Tf /Span << /ActualText ({replacement}) >> BDC {draws} EMC ET").as_bytes());
        let doc = crate::Document::open(pdf.finish(), Limits::standalone()).unwrap();
        HASHED_REPLACEMENT_BYTES.set(0);
        assert_eq!(doc.page_text(0).unwrap().text, replacement);
        assert_eq!(HASHED_REPLACEMENT_BYTES.get(), replacement.len());
    }

    #[test]
    fn plain_english_and_arabic_runs_bypass_mixed_script_resolution() {
        for (text, rtl) in [("Plain text 123.45", Some(false)), ("ميلس 123 باتك", Some(true)), ("ميلس Blue", None)] {
            let items: Vec<_> = text.chars().enumerate().map(|(i, ch)| RawCluster {
                text: ch.to_string(),
                rect: Rect { x: i as f32 * 6., y: 0., w: 6., h: 12. },
                baseline_y: 10., font_size: 12., char_space: 0., stream_idx: i,
                run_id: 1, is_mark: false, is_actual_text: false, in_reversed_chars: false,
            }).collect();
            assert_eq!(plain_run_direction(&items), rtl);
        }
    }

    #[test]
    fn paragraph_direction_neighbor_lookup_scales_linearly_by_step_count_and_cancels() {
        let make_ambiguous_lines = |count: usize| -> Vec<LineDirectionInput> {
            (0..count)
                .map(|i| LineDirectionInput {
                    baseline_y: (i as f32) * 14.0,
                    font_size: 12.0,
                    min_x: 72.0,
                    max_x: 520.0,
                    rtl_strong: 4,
                    ltr_strong: 4,
                    known_rtl: None,
                    leftmost_strong: Some(ClusterKind::Ltr),
                    rightmost_strong: Some(ClusterKind::Rtl),
                })
                .collect()
        };

        let n1 = make_ambiguous_lines(2000);
        let n2 = make_ambiguous_lines(4000);
        let n3 = make_ambiguous_lines(8000);

        let (d1, steps1, c1) = resolve_line_directions(&n1, 612.0, None);
        let (d2, steps2, c2) = resolve_line_directions(&n2, 612.0, None);
        let (d3, steps3, c3) = resolve_line_directions(&n3, 612.0, None);
        assert!(!c1 && !c2 && !c3);
        assert_eq!(d1.len(), 2000);
        assert_eq!(d2.len(), 4000);
        assert_eq!(d3.len(), 8000);
        assert!(steps1 > 0);
        // Doubling lines must at most ~double neighbor comparison steps (strictly O(N), never O(N^2)).
        assert!(
            steps2 * 10 <= steps1 * 21,
            "doubling 2000 -> 4000 lines took {steps1} -> {steps2} steps (non-linear)"
        );
        assert!(
            steps3 * 10 <= steps2 * 21,
            "doubling 4000 -> 8000 lines took {steps2} -> {steps3} steps (non-linear)"
        );

        // Even when ALL lines sit on the exact same Y coordinate, step count stays strictly linear!
        let stacked_2k: Vec<LineDirectionInput> = (0..2000)
            .map(|_| LineDirectionInput {
                baseline_y: 100.0,
                font_size: 12.0,
                min_x: 72.0,
                max_x: 520.0,
                rtl_strong: 4,
                ltr_strong: 4,
                known_rtl: None,
                leftmost_strong: Some(ClusterKind::Ltr),
                rightmost_strong: Some(ClusterKind::Rtl),
            })
            .collect();
        let stacked_4k: Vec<LineDirectionInput> = (0..4000)
            .map(|_| stacked_2k[0])
            .collect();
        let (_, s_2k, _) = resolve_line_directions(&stacked_2k, 612.0, None);
        let (_, s_4k, _) = resolve_line_directions(&stacked_4k, 612.0, None);
        assert!(
            s_4k * 10 <= s_2k * 21,
            "same-Y stacked lines must stay linear: 2k={s_2k}, 4k={s_4k}"
        );

        // Cooperative cancellation exits immediately with 0 work.
        let cancel = AtomicBool::new(true);
        let (dc, steps_c, cancelled) = resolve_line_directions(&n3, 612.0, Some(&cancel));
        assert!(cancelled);
        assert!(dc.is_empty());
        assert_eq!(steps_c, 0);
    }
}
