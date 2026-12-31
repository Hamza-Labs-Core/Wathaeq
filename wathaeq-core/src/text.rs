// SPDX-License-Identifier: MPL-2.0
//! Bounded logical text extraction with BiDi line reconstruction, `/Rotate`-aware
//! unrotated line grouping, Arabic presentation-form normalization, multi-run
//! `/ActualText` support, cooperative cancellation, hit testing, and O(log N) highlight lookup.

use crate::document::Rect;
use crate::limits::Limits;
use crate::paint_shape::{move_all, PaintShape};
use crate::security::decode_pdf_string_bounded;
use hayro_interpret::font::{
    FontData, Glyph, GlyphId, GlyphRun, PositionedGlyph, StandardFont,
};
use hayro_interpret::hayro_cmap::BfString;
use hayro_interpret::hayro_syntax::object::{Dict, String as PdfString};
use hayro_interpret::hayro_syntax::page::{Page, Rotation};
use hayro_interpret::kurbo::{Affine, BezPath, Point, Rect as KurboRect, Shape};
use hayro_interpret::{
    interpret_page, BlendMode, CacheKey, ClipPath, Context, Device, DrawMode, DrawProps, FillRule,
    Image, ImageDrawProps, InterpreterCache, InterpreterSettings, RenderContent, SoftMask,
};
use std::collections::HashSet;
use std::fmt;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use unicode_bidi::{bidi_class, BidiClass, BidiInfo, Level};
use unicode_normalization::UnicodeNormalization;

mod columns;
mod over;
mod phrases;

pub use over::covers;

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
    /// An upright rectangle.
    Fill([u8; 3]),
    /// Any other filled shape, with its number in `PageText::shapes`.
    Shape([u8; 3], u32),
    /// A filled shape that is hardly more than a line.
    Thin([u8; 3]),
    /// A line, or the outline of a shape.
    Rule([u8; 3]),
    Image,
}

/// More points than this on one page are not kept. The shapes after that count as lines.
const MOST_POINTS: usize = 100_000;

/// Looking at more points than this for the highlights of one page takes too long.
const MOST_LOOKED: usize = 50_000_000;

/// What limits the drawing: its bounds, and its outline when that is no upright rectangle.
struct Frame {
    bounds: KurboRect,
    outline: Option<Arc<PaintShape>>,
}

/// Extracted logical text and per-glyph visual geometry for one PDF page.
#[derive(Clone, Default)]
pub struct PageText {
    /// Bounded paint records for reading mode, in visual page coordinates.
    pub paints: Vec<(Rect, SourcePaint)>,
    /// The filled shapes that are no upright rectangles.
    pub shapes: Vec<Arc<PaintShape>>,
    pub complex_paint: bool,
    /// Logical UTF-8 text of the page.
    pub text: String,
    /// Per-glyph boxes aligned monotonically to byte ranges in `text`: one for each range.
    pub glyphs: Vec<GlyphBox>,
    /// Where a letter or a replaced text of `glyphs` really is, when one box around all of it would
    /// cover more than that. Several boxes have the same range here.
    pub parts: Vec<GlyphBox>,
    /// Inherent PDF `/Rotate` value in degrees (`0`, `90`, `180`, `270`) used for rotation-aware
    /// caret hit testing and selection rectangle merging.
    pub rotation: u16,
    /// True if extraction hit `Limits::max_page_text_bytes`, `max_page_glyphs`,
    /// `max_ops_per_page`, or was cancelled.
    pub truncated: bool,
    /// True if a letter was left out or guessed, because the file does not say which one it is.
    pub unknown_letters: bool,
    /// True if some of these letters are in the text as a guess, so they can be wrong.
    pub guessed_letters: bool,
    /// Someone has to look at the page to be sure that no word on it is missed: text lies over
    /// other text, is mixed with it, or does not run straight across the page.
    pub over: bool,
    /// Letters that nobody can read stand together or are part of a word.
    pub unread: bool,
    /// The page is a picture, with hardly a letter on it.
    pub picture: bool,
    /// The page read in another way, without its paints: string by string in the order of the file
    /// when a line of `text` mixes what was drawn apart, laid level when it is turned, and with the
    /// letters that are drawn where the file says that they read otherwise. That one can have
    /// another in turn.
    pub apart: Option<Box<PageText>>,
}

impl fmt::Debug for PageText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageText")
            .field("text_bytes", &self.text.len())
            .field("glyphs", &self.glyphs.len())
            .field("rotation", &self.rotation)
            .field("truncated", &self.truncated)
            .field("unknown_letters", &self.unknown_letters)
            .field("guessed_letters", &self.guessed_letters)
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
                        match self.parts_of(g) {
                            [] => raw.push(g.rect),
                            parts => raw.extend(parts.iter().map(|part| part.rect)),
                        }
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

    /// The boxes of a letter that has several.
    fn parts_of(&self, glyph: &GlyphBox) -> &[GlyphBox] {
        if self.parts.is_empty() {
            return &[];
        }
        let first = self.parts.partition_point(|p| p.byte_start < glyph.byte_start);
        let rest = &self.parts[first..];
        &rest[..rest.partition_point(|p| p.byte_start == glyph.byte_start)]
    }

    /// This reading of the page and the others.
    pub(crate) fn readings(&self) -> impl Iterator<Item = &PageText> {
        std::iter::successors(Some(self), |text| text.apart.as_deref())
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
    /// Font and colour, to compare with other glyphs.
    style: u64,
    /// The way the line runs, in unrotated page space.
    turn: [f32; 2],
    /// Strings that go on where the one before ended have the same number.
    piece: usize,
    /// Where it is on the page, if its own box does not say so.
    place: Option<over::Place>,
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
    drawn: Option<over::Drawn>,
    /// The letters that are drawn, and how many more nobody knows.
    letters: Vec<RawCluster>,
    unknown: usize,
    /// Only vowel marks were drawn so far.
    only_marks: bool,
    is_reversed_chars: bool,
}

/// Transform a rectangle from unrotated top-left page coordinates into rendered page coordinates
/// matching `page.rotation()`.
fn apply_page_rotation(base_w: f32, base_h: f32, rot: Rotation, r: Rect) -> Rect {
    // What lies wholly beside a cropped page must not end up on its edge.
    let beside = r.x >= base_w || r.y >= base_h || r.x + r.w <= 0.0 || r.y + r.h <= 0.0;
    let least = if beside { f32::NEG_INFINITY } else { 0.0 };
    match rot {
        Rotation::None => r,
        Rotation::Horizontal => Rect {
            x: (base_h - (r.y + r.h)).max(least),
            y: r.x.max(least),
            w: r.h,
            h: r.w,
        },
        Rotation::Flipped => Rect {
            x: (base_w - (r.x + r.w)).max(least),
            y: (base_h - (r.y + r.h)).max(least),
            w: r.w,
            h: r.h,
        },
        Rotation::FlippedHorizontal => Rect {
            x: r.y.max(least),
            y: (base_w - (r.x + r.w)).max(least),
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
///
/// What an annotation writes inside one of the areas `without` (in rendered page points) is
/// left out. The text of the page itself is not, wherever it is.
#[tracing::instrument(level = "debug", skip(page, cancel, without), fields(max_bytes = limits.max_page_text_bytes))]
pub(crate) fn extract_page_text(
    page: &Page<'_>,
    limits: Limits,
    cancel: Option<&AtomicBool>,
    without: &[Rect],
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
    let context = |render_content| {
        Context::new(
            unrotated,
            KurboRect::new(0.0, 0.0, base_w as f64, base_h as f64),
            &cache,
            page.xref(),
            InterpreterSettings {
                render_content,
                ..InterpreterSettings::default()
            },
        )
    };

    let mut device = TextExtractorDevice {
        paints: Vec::new(),
        shapes: Vec::new(),
        points: 0,
        looked: 0,
        frames: Vec::new(),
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
        style: 0,
        turn: [1.0, 0.0],
        unknown_letters: false,
        guessed_letters: false,
        unread: false,
        last: None,
        instead: Vec::new(),
        kept: 0,
        hides: false,
        paper: (base_w, base_h),
        without: Vec::new(),
    };

    if without.is_empty() {
        interpret_page(page, &mut context(RenderContent::all()), &mut device);
    } else {
        interpret_page(page, &mut context(RenderContent::PAGE), &mut device);
        // Drawing knows nothing of the page's own turn.
        let (w, h, back) = match page.rotation() {
            Rotation::None => (base_w, base_h, Rotation::None),
            Rotation::Horizontal => (base_h, base_w, Rotation::FlippedHorizontal),
            Rotation::Flipped => (base_w, base_h, Rotation::Flipped),
            Rotation::FlippedHorizontal => (base_h, base_w, Rotation::Horizontal),
        };
        device.without = without
            .iter()
            .map(|r| apply_page_rotation(w, h, back, *r))
            .collect();
        interpret_page(page, &mut context(RenderContent::ANNOTATIONS), &mut device);
    }
    while let Some(frame) = device.actual_text_stack.pop() {
        device.flush_actual_text(frame);
    }

    let sheet = (base_w, base_h, page.rotation());
    let drawn =
        (!device.instead.is_empty()).then(|| over::as_drawn(&device.clusters, device.instead));
    let mut result = read_page(
        device.clusters,
        sheet,
        limits,
        device.truncated,
        cancel,
        &device.paints,
    );
    if let Some(drawn) = drawn {
        let other = read_page(drawn, sheet, limits, false, cancel, &device.paints);
        // Letters that the first reading knows nothing of can lie over others as well.
        result.over |= device.hides && other.over;
        over::add_reading(&mut result.apart, Box::new(other));
    }
    result.unread = device.unread;
    result.picture = over::is_picture(&result, &device.paints, (base_w, base_h));
    result.paints = device.paints;
    for (r, _) in &mut result.paints {
        *r = apply_page_rotation(base_w, base_h, page.rotation(), *r);
    }
    result.shapes = device.shapes;
    if !matches!(page.rotation(), Rotation::None) {
        let place = |[x, y]: [f32; 2]| {
            let (w, h) = (0., 0.);
            let r = apply_page_rotation(base_w, base_h, page.rotation(), Rect { x, y, w, h });
            [r.x, r.y]
        };
        move_all(&mut result.shapes, &place);
    }
    result.complex_paint = device.complex_paint;
    result.unknown_letters = device.unknown_letters;
    result.guessed_letters = device.guessed_letters;
    result
}

/// Put the letters of a page in order, and read it in other ways too where one is not enough.
fn read_page(
    mut clusters: Vec<RawCluster>,
    (w, h, rot): (f32, f32, Rotation),
    limits: Limits,
    truncated: bool,
    cancel: Option<&AtomicBool>,
    paints: &[(Rect, SourcePaint)],
) -> PageText {
    let common = over::common_turn(&clusters);
    let mut unsure = over::find_pieces(&mut clusters, (w, h), common.is_some());
    let turned = if let Some(turn) = common {
        // Such a page is read like any other once it is laid level.
        let level = over::laid_level(&clusters, turn, (w, h));
        let mut all = assemble_logical_page_text(level, (w, h, rot), limits, false, cancel, &[]);
        unsure |= all.over;
        // The way its lines run on the page as it is shown.
        all.rotation = (rotation_degrees(rot) + over::degrees(turn)) % 360;
        if let Some(strings) = &mut all.apart {
            strings.rotation = all.rotation;
        }
        Some(Box::new(all))
    } else {
        over::has_turned(&clusters)
            .then(|| Box::new(over::read_apart(clusters.iter(), (w, h, rot), limits, cancel)))
    };
    let mut result =
        assemble_logical_page_text(clusters, (w, h, rot), limits, truncated, cancel, paints);
    // The lines of a turned page say nothing when they are read as if it were level.
    result.over = unsure || result.over && common.is_none();
    if turned.is_some() {
        result.apart = turned;
    }
    result
}

struct TextExtractorDevice<'c> {
    paints: Vec<(Rect, SourcePaint)>,
    shapes: Vec<Arc<PaintShape>>,
    points: usize,
    /// Points looked at to find what lies beneath highlights.
    looked: usize,
    frames: Vec<Frame>,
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
    /// The style of the string being drawn.
    style: u64,
    /// The way the string being drawn runs.
    turn: [f32; 2],
    /// A letter was left out or guessed.
    unknown_letters: bool,
    /// A letter was guessed.
    guessed_letters: bool,
    /// Such letters stand together, or beside a letter that is known.
    unread: bool,
    /// The letter that was drawn last.
    last: Option<over::Drawing>,
    /// Which clusters are a replaced text that reads otherwise than the letters drawn there, and
    /// those letters.
    instead: Vec<(Range<usize>, Vec<RawCluster>)>,
    /// How many letters of replaced texts were kept.
    kept: usize,
    /// Drawn letters are replaced by nothing.
    hides: bool,
    /// Width and height of the page that is shown, before its own turn.
    paper: (f32, f32),
    /// Areas whose text is left out from now on.
    without: Vec<Rect>,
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
            style: self.style,
            turn: self.turn,
            piece: 0,
            place: None,
        });
    }

    fn flush_actual_text(&mut self, frame: ActualTextFrame) {
        if frame.is_reversed_chars {
            self.reversed_chars_depth = self.reversed_chars_depth.saturating_sub(1);
        }
        if let (Some(replacement), Some((rect, baseline_y, font_size))) =
            (frame.replacement, frame.bounds)
        {
            let is_blank = replacement.trim().is_empty();
            self.unread |= is_blank && frame.unknown > 1;
            self.run_seq = self.run_seq.saturating_add(1);
            let run_id = self.run_seq;
            let before = self.clusters.len();
            self.push_cluster(&replacement, rect, baseline_y, font_size, 0.0, run_id, true);
            let place = frame.drawn.and_then(|drawn| drawn.place());
            if let (Some(new), Some((turn, place))) = (self.clusters.get_mut(before), place) {
                (new.turn, new.place) = (turn, Some(place));
            }
            if over::reads_otherwise(&replacement, &frame.letters, frame.unknown > 0) {
                self.hides |= is_blank;
                self.instead.push((before..self.clusters.len(), frame.letters));
            }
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
    // The glyph drawn after each mark and the marks that follow it.
    let mut drawn_next = vec![0usize; marks.len()];
    for i in (0..marks.len()).rev() {
        let next = marks[i].stream_idx + 1;
        drawn_next[i] = match marks.get(i + 1) {
            Some(m) if m.stream_idx == next => drawn_next[i + 1],
            _ => next,
        };
    }
    for (mi, m) in marks.into_iter().enumerate() {
        if mi.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            bases.extend(unattached);
            return (bases, true);
        }
        let max_dy = m.font_size * 1.35;
        let line_lo = base_lines.partition_point(|bl| bl.max_y + bl.max_fs * 1.35 < m.baseline_y - max_dy);
        let mx = m.rect.x + m.rect.w * 0.5;
        let mut best: Option<(f32, usize)> = None;
        let mut before_base = false;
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
                // Word draws reversed text from left to right, each mark right
                // before its letter and next to the origin of that letter.
                let precedes = b.stream_idx == drawn_next[mi]
                    && classify_cluster(&b.text) == ClusterKind::Rtl
                    && (m.rect.x - b.rect.x).abs() <= m.font_size * 0.15
                    && dy <= m.font_size * 0.15;
                let score = if follows && at_base && dy <= 0.1 {
                    0.0
                } else if precedes {
                    0.01
                } else {
                    (mx - bx).abs() + dy * 0.5
                };
                if best.is_none_or(|(s, _)| score < s) {
                    best = Some((score, bi));
                    before_base = precedes && score > 0.0;
                }
            }
        }
        if let Some((_, bi)) = best {
            let base = &mut bases[bi].text;
            if before_base {
                // Drawn in reverse, the last of several marks comes first.
                let letters = base
                    .char_indices()
                    .find(|&(_, c)| char_class(c) == BidiClass::NSM)
                    .map_or(base.len(), |(at, _)| at);
                base.insert_str(letters, &m.text);
            } else {
                base.push_str(&m.text);
            }
            last_mark = Some((m.stream_idx, bi));
        } else {
            unattached.push(m);
        }
    }
    bases.extend(unattached);
    (bases, false)
}

/// A space between Latin and Arabic text follows the direction of the line, so
/// a producer that marks reversed spans draws it with the Arabic string on a
/// right-to-left line and with the Latin string on a left-to-right one. A
/// reversed space between two Latin words also needs a right-to-left line.
/// Counts the spaces that speak for each direction, right to left first.
fn count_space_sides(items: &[RawCluster]) -> (usize, usize) {
    let (mut rtl, mut ltr) = (0, 0);
    let mut before: Option<(usize, ClusterKind)> = None;
    for (i, item) in items.iter().enumerate() {
        let kind = classify_cluster(&item.text);
        if kind == ClusterKind::Neutral {
            continue;
        }
        if let Some((b, side)) = before {
            let mut spaces = items[b + 1..i].iter().filter(|c| c.text.trim().is_empty());
            let latin = |k| matches!(k, ClusterKind::Ltr | ClusterKind::Num);
            if latin(kind) && latin(side) {
                rtl += usize::from(spaces.any(|c| c.in_reversed_chars));
            } else if kind != side && kind != ClusterKind::Num && side != ClusterKind::Num {
                let word = if kind == ClusterKind::Ltr { item } else { &items[b] };
                for space in spaces {
                    if space.in_reversed_chars {
                        rtl += 1;
                    } else if space.run_id == word.run_id {
                        ltr += 1;
                    }
                }
            }
        }
        before = Some((i, kind));
    }
    (rtl, ltr)
}

/// Whether a space or symbol was drawn as reversed text right beside a Latin word, as in
/// "= 86" after "PowerPoint = 86" and before Arabic. On a left-to-right line what stands
/// between the two follows the line and is not reversed.
fn must_read_from_right(items: &[RawCluster]) -> bool {
    let kind = |c: &RawCluster| classify_cluster(&c.text);
    let reversed = |c: &RawCluster| c.in_reversed_chars && kind(c) == ClusterKind::Neutral;
    let mut end = 0;
    items.chunk_by(|a, b| a.run_id == b.run_id).any(|string| {
        let start = end;
        end += string.len();
        string.iter().all(|c| !c.in_reversed_chars && kind(c) != ClusterKind::Rtl)
            && string.iter().any(|c| kind(c) == ClusterKind::Ltr)
            && ((kind(&string[0]) == ClusterKind::Ltr && start > 0 && reversed(&items[start - 1]))
                || (kind(&string[string.len() - 1]) != ClusterKind::Neutral
                    && items.get(end).is_some_and(reversed)))
    })
}

/// Whether a number drawn after a Latin word may belong to it or to the Arabic
/// text: "Vue.js - 25 -", or the ratio of "Vue.js 3/4". The spaces do not tell which.
fn has_unclear_number(items: &[RawCluster]) -> bool {
    const GAP: usize = 4;
    let kind = |i: usize| classify_cluster(&items[i].text);
    if !items.iter().any(|c| c.in_reversed_chars) {
        return false;
    }
    let mut strong: Vec<ClusterKind> = (0..items.len())
        .map(kind)
        .filter(|k| matches!(k, ClusterKind::Ltr | ClusterKind::Rtl))
        .collect();
    strong.dedup();
    if strong.len() != 2 {
        return false;
    }
    let blank = |i: usize| items[i].text.trim().is_empty();
    (1..items.len()).any(|at| {
        if kind(at) != ClusterKind::Num || kind(at - 1) == ClusterKind::Num {
            return false;
        }
        let Some(word) = (at.saturating_sub(GAP)..at).rev().find(|&i| kind(i) != ClusterKind::Neutral)
        else {
            return false;
        };
        // "S24" is a word too.
        let in_word = (word.saturating_sub(GAP)..=word)
            .rev()
            .take_while(|&i| !blank(i) && items[i].run_id == items[word].run_id)
            .any(|i| kind(i) == ClusterKind::Ltr);
        let between = word + 1..at;
        if !in_word
            || !between.clone().any(blank)
            || items[word].run_id == items[at].run_id
        {
            return false;
        }
        let marked = between.clone().any(|i| items[i].in_reversed_chars);
        let own_space = items[word + 1].run_id != items[word].run_id && blank(word + 1);
        let dash = blank(at - 1)
            && between.clone().any(|i| !blank(i) && items[i].text != ":")
            && between.clone().all(|i| items[i].run_id == items[word].run_id);
        // Kerning can split the ratio itself into several strings.
        let ratio = || {
            let slash = (at..items.len()).find(|&i| kind(i) != ClusterKind::Num);
            slash.is_some_and(|i| {
                items[i].text == "/" && i + 1 < items.len() && kind(i + 1) == ClusterKind::Num
            })
        };
        !marked && (dash || own_space && ratio())
    })
}

/// Detect consistent logical content-stream direction for a mixed-script line when the stream
/// is NOT marked `/ReversedChars` (visual-LTR) and emits Arabic runs in logical right-to-left
/// order (decreasing X within Arabic runs or strictly decreasing run X across scripts).
fn detect_stream_direction(items_by_x: &[RawCluster], mostly_arabic: bool) -> Option<bool> {
    if items_by_x.iter().any(|c| c.in_reversed_chars) {
        if must_read_from_right(items_by_x)
            || number_first(items_by_x, false).contains(&true)
        {
            return Some(true);
        }
        if !mostly_arabic && has_unclear_number(items_by_x) {
            return Some(false);
        }
        return match count_space_sides(items_by_x) {
            (0, 0) => None,
            (rtl, ltr) if rtl > ltr => Some(true),
            // "Mr. عبدالله signed on ..." is mostly Arabic, but starts and ends
            // with Latin words. "Open", Arabic, "or", Arabic is as clear.
            (0, votes) if mostly_arabic => {
                let mut strong: Vec<ClusterKind> = items_by_x
                    .iter()
                    .map(|c| classify_cluster(&c.text))
                    .filter(|k| matches!(k, ClusterKind::Ltr | ClusterKind::Rtl))
                    .collect();
                strong.dedup();
                (strong.first() == Some(&ClusterKind::Ltr)
                    && (strong.last() == Some(&ClusterKind::Ltr)
                        || (strong.len() > 3 && votes * 2 >= strong.len() && table_cells(items_by_x).last() == Some(&0))))
                .then_some(false)
            }
            (rtl, ltr) => Some(rtl == ltr && mostly_arabic),
        };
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

    // Text drawn in reading order starts at the edge where the line starts.
    let first_run: Vec<_> = by_stream.iter().take_while(|c| c.run_id == by_stream[0].run_id).collect();
    let left = |c: &RawCluster| c.rect.x;
    let right = |c: &RawCluster| c.rect.x + c.rect.w;
    let goes_back = by_stream
        .windows(2)
        .any(|w| w[0].run_id != w[1].run_id && left(w[1]) + 0.5 < left(w[0]));
    if goes_back {
        let min = by_stream.iter().map(|c| left(c)).fold(f32::INFINITY, f32::min);
        let max = by_stream.iter().map(|c| right(c)).fold(f32::NEG_INFINITY, f32::max);
        let at_left = first_run.iter().any(|c| left(c) <= min + 0.5);
        let at_right = first_run.iter().any(|c| right(c) >= max - 0.5);
        if at_left != at_right
            && (at_right
                || !mostly_arabic
                || (classify_cluster(&by_stream[0].text) == ClusterKind::Ltr
                    && table_cells(items_by_x).last() == Some(&0)))
        {
            return Some(at_right);
        }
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

/// Whether the line is drawn from left to right as several strings, some of
/// them without Arabic, and without direction marks.
fn drawn_left_to_right(items: &[RawCluster]) -> bool {
    let mut previous: Option<&RawCluster> = None;
    let mut strings = 0;
    for item in items.iter().filter(|c| !c.text.trim().is_empty()) {
        if item.in_reversed_chars {
            return false;
        }
        if previous.is_none_or(|p| p.run_id != item.run_id) {
            strings += 1;
            if previous.is_some_and(|p| p.stream_idx > item.stream_idx) {
                return false;
            }
        }
        previous = Some(item);
    }
    strings > 1
}

/// Word ends each line with a space, a string of its own and the last one drawn.
/// On the right it ends a left-to-right line.
fn ends_on_the_right(items: &[RawCluster]) -> bool {
    items.split_last().is_some_and(|(space, text)| {
        space.text.trim().is_empty()
            && !space.in_reversed_chars
            && text.iter().all(|c| {
                c.stream_idx < space.stream_idx && c.run_id != space.run_id && !c.in_reversed_chars
            })
    })
}

/// Whether the symbol or space at `at` of a left-to-right line was drawn between
/// the Arabic text on its right and, later, the number on its left.
fn follows_arabic(items: &[RawCluster], kinds: &[ClusterKind], at: usize, line_is_rtl: bool) -> bool {
    const NEIGHBORS: usize = 4;
    let neutral = |k: ClusterKind| matches!(k, ClusterKind::Neutral | ClusterKind::Space);
    // Symbols on the left are marked already.
    let left = (at.saturating_sub(NEIGHBORS)..at).rev().find(|&i| {
        !neutral(kinds[i]) && classify_cluster(&items[i].text) != ClusterKind::Neutral
    });
    let right = (at + 1..items.len().min(at + 1 + NEIGHBORS)).find(|&i| !neutral(kinds[i]));
    !line_is_rtl
        && left.zip(right).is_some_and(|(l, r)| {
            kinds[l] == ClusterKind::Num
                && kinds[r] == ClusterKind::Rtl
                && items[r].stream_idx < items[at].stream_idx
                && items[at].stream_idx < items[l].stream_idx
        })
}

/// A right-to-left line shows "7. WhatsApp" as "WhatsApp .7". Returns where the
/// number at its right edge starts.
fn shown_list_number(items: &[RawCluster]) -> Option<usize> {
    let digits = items
        .iter()
        .rev()
        .take_while(|c| classify_cluster(&c.text) == ClusterKind::Num)
        .count();
    let number = items.len() - digits;
    (digits > 0
        && number > 2
        && items[number - 1].text == "."
        && items[number - 2].text.trim().is_empty()
        && items.iter().any(|c| c.in_reversed_chars))
    .then_some(number)
}

/// Whether the first and the last word of the line are Latin.
fn has_latin_edges(items: &[RawCluster]) -> bool {
    let strong = |c: &&RawCluster| {
        matches!(classify_cluster(&c.text), ClusterKind::Ltr | ClusterKind::Rtl)
    };
    let latin = |c: Option<&RawCluster>| {
        c.is_some_and(|c| classify_cluster(&c.text) == ClusterKind::Ltr)
    };
    latin(items.iter().find(strong)) && latin(items.iter().rev().find(strong))
}

/// Whether the number before `end` is a string of its own, after a string that
/// ends with a space: "Hotel " and then "5". In "Windows 11" the space is in one
/// string with the number, or a string of its own.
fn drawn_after_latin(items: &[RawCluster], end: usize) -> bool {
    let blank = |c: &RawCluster| c.text.trim().is_empty();
    let number = items[..end].iter().rev().take_while(|c| !blank(c)).count();
    let start = end - number;
    number > 0
        && start > 1
        && !items[start - 1].in_reversed_chars
        && !blank(&items[start - 2])
        && (items[start - 2].text == ":"
            || (items[start - 1].run_id == items[start - 2].run_id
                && items[start - 1].run_id != items[start].run_id))
}

/// Whether the visual left edge holds Latin words closed by a colon. In a
/// right-to-left line the colon would be shown on their other side.
fn starts_with_latin_label(items: &[RawCluster]) -> bool {
    let label = items
        .iter()
        .take_while(|c| c.text.trim().is_empty() || matches!(classify_cluster(&c.text), ClusterKind::Ltr | ClusterKind::Num))
        .count();
    let gap = |i: usize| items[i].rect.x - (items[i - 1].rect.x + items[i - 1].rect.w);
    label > 0
        && classify_cluster(&items[0].text) == ClusterKind::Ltr
        && items.get(label).is_some_and(|c| c.text == ":")
        && !items[label - 1].text.trim().is_empty()
        && gap(label) <= items[label].font_size * 0.18
        && items.get(label + 1).is_some_and(|c| {
            c.text.trim().is_empty() || gap(label + 1) > c.font_size * 0.18
        })
}

/// Word draws the dots of some Arabic letters as glyphs of their own and calls
/// them spaces. Unlike a real space they stand above or below the text around
/// them. Left in, they would split "سريع" into "سري ع".
fn drop_letter_dots(clusters: &mut Vec<RawCluster>) {
    const NEIGHBORS: usize = 4;
    let mut dots = vec![false; clusters.len()];
    for (i, dot) in dots.iter_mut().enumerate() {
        let item = &clusters[i];
        if item.text != " " {
            continue;
        }
        let height = |c: &RawCluster| (c.baseline_y - item.baseline_y).abs() / item.font_size;
        let near = |side: &[RawCluster]| {
            side.iter().any(|c| c.text != " " && height(c) > 0.03 && height(c) < 0.6)
        };
        let before = &clusters[i.saturating_sub(NEIGHBORS)..i];
        let after = &clusters[i + 1..clusters.len().min(i + 1 + NEIGHBORS)];
        // Vowel marks are raised too, so look past them for a letter on the
        // same height as the space.
        *dot = near(before)
            && near(after)
            && !before.iter().chain(after).any(|c| c.text != " " && height(c) <= 0.03);
    }
    if !dots.contains(&true) {
        return;
    }
    let mut dot = dots.into_iter();
    clusters.retain(|_| !dot.next().unwrap_or(false));
    for (i, cluster) in clusters.iter_mut().enumerate() {
        cluster.stream_idx = i;
    }
}

/// Whether a space was drawn just before an Arabic letter, in the same place.
fn on_top_of(space: &RawCluster, letter: &RawCluster) -> bool {
    space.text.trim().is_empty()
        && letter.run_id == space.run_id
        && letter.stream_idx == space.stream_idx + 1
        && (letter.rect.x - space.rect.x).abs() < letter.font_size * 0.05
        && may_cover_a_space(letter)
}

/// Whether Word may draw an extra space on this glyph: an Arabic letter, or a
/// symbol such as the dash of "86 - 25" in Arabic text.
fn may_cover_a_space(c: &RawCluster) -> bool {
    match classify_cluster(&c.text) {
        ClusterKind::Rtl => true,
        ClusterKind::Neutral => {
            !c.text.trim().is_empty() && c.text != "/" && classify_bracket_char(&c.text).is_none()
        }
        _ => false,
    }
}

/// Separators that can have a space on both sides, unlike a comma,
/// percent sign or closing quote attached to the preceding word.
fn spaced_symbol(c: &RawCluster) -> bool {
    matches!(c.text.as_str(), "*" | "•" | "·" | "×" | "÷" | "=" | "±")
}

/// Word draws some glyphs of an Arabic string in one place: the letters of "\u{644}\u{627}",
/// and a space with the last letter of a word. By position alone their order is a
/// coin toss; the drawing order, from left to right, settles it. The real space is
/// drawn apart, so that space is one too many beside it or beside touching text.
/// On a symbol, as before the last star of "* \u{628} *", it can be the only space there is.
/// The two dots of a yeh can be spaces as well, far narrower than a real one.
fn order_overlapping_glyphs(items: &mut Vec<RawCluster>) {
    let blank = |c: &RawCluster| c.text.trim().is_empty();
    let arabic = |c: &RawCluster| classify_cluster(&c.text) == ClusterKind::Rtl;
    // Whether the space on a symbol is the one that is seen between it and the word on its right.
    let only = |symbol: &RawCluster, after: Option<&RawCluster>| {
        !arabic(symbol)
            && after.is_some_and(|c| {
                !blank(c)
                    && (spaced_symbol(symbol)
                        || arabic(c)
                            && c.rect.x - (symbol.rect.x + symbol.rect.w) > symbol.font_size * 0.1)
            })
    };
    for i in 1..items.len() {
        let (a, b) = (&items[i - 1], &items[i]);
        // "\u{634}\u{631}" can be one shape, with a letter of no width inside the other.
        if b.rect.w < b.font_size * 0.01
            && a.stream_idx == b.stream_idx + 1
            && !a.in_reversed_chars
            && b.rect.x < a.rect.x + a.rect.w
            && arabic(a)
            && arabic(b)
        {
            items[i].rect.x = items[i - 1].rect.x;
            items.swap(i - 1, i);
            continue;
        }
        // The letters of one shape, such as "\u{646}\u{649}", can start in one place and be drawn
        // as strings of their own. Only rounding tells their positions apart.
        if a.stream_idx == b.stream_idx + 1
            && !a.in_reversed_chars
            && b.rect.x - a.rect.x < a.font_size * 0.001
            && arabic(a)
            && arabic(b)
        {
            items.swap(i - 1, i);
            continue;
        }
        if on_top_of(a, b) && only(b, items.get(i + 1)) {
            items.swap(i - 1, i);
            continue;
        }
        if a.run_id == b.run_id
            && a.stream_idx == b.stream_idx + 1
            && !a.in_reversed_chars
            && b.rect.x - a.rect.x < a.font_size * 0.05
            && may_cover_a_space(a)
            && ((b.text == " " && !only(a, items.get(i + 1)))
                || (a.text.starts_with('\u{644}')
                    && b.text.starts_with(['\u{622}', '\u{623}', '\u{625}', '\u{627}'])))
        {
            items.swap(i - 1, i);
        }
    }
    let extra: Vec<bool> = (0..items.len())
        .map(|i| {
            let (true, Some(next)) = (blank(&items[i]), items.get(i + 1)) else {
                return false;
            };
            // A second space makes the one on the symbol redundant,
            // even at the very left edge of the line.
            if spaced_symbol(next)
                && on_top_of(&items[i], next)
                && items.get(i + 2).is_some_and(blank)
            {
                return true;
            }
            if i == 0 {
                return false;
            }
            let (left, space) = (&items[i - 1], &items[i]);
            let size = next.font_size;
            let dot = space.rect.w < size * 0.1
                && next.rect.x - space.rect.x < size * 0.15
                && left.run_id == space.run_id
                && [left, next]
                    .iter()
                    .all(|c| blank(c) || classify_cluster(&c.text) == ClusterKind::Rtl);
            let on_letter = on_top_of(space, next)
                && (blank(left) || next.rect.x - (left.rect.x + left.rect.w) < size * 0.1);
            // The same space drawn twice, or one inside the letter before it.
            let twice = blank(left) && left.run_id == space.run_id && space.rect.x - left.rect.x < size * 0.05;
            let inside = left.run_id == space.run_id
                && left.stream_idx == space.stream_idx + 1
                && !left.in_reversed_chars
                && space.rect.x + space.rect.w <= left.rect.x + left.rect.w
                && arabic(left)
                && arabic(next);
            let decimal = left.text == "."
                && left.run_id == space.run_id
                && (left.rect.x - space.rect.x).abs() < size * 0.05
                && i >= 2
                && classify_cluster(&items[i - 2].text) == ClusterKind::Num
                && classify_cluster(&next.text) == ClusterKind::Num;
            twice || decimal || (next.run_id == space.run_id && (dot || on_letter || inside))
        })
        .collect();
    if extra.contains(&true) {
        let mut extra = extra.into_iter();
        items.retain(|_| !extra.next().unwrap_or(false));
    }
}

/// Word swaps the spaces around a Latin word in Arabic text: "35 cm" looks like
/// " cm35", and "21.5°C " like "°C 21.5". Put each space back where it was drawn
/// in the text: the one drawn before the word on its right, and the one drawn
/// with the word on its left.
fn restore_drawn_spaces(items: &mut [RawCluster]) {
    if items.first().map(|c| c.stream_idx) <= items.last().map(|c| c.stream_idx) {
        return;
    }
    let blank = |c: &RawCluster| c.text.trim().is_empty();
    let mut at = 0;
    while at < items.len() {
        let mut end = at + 1;
        while end < items.len()
            && items[end].stream_idx == items[end - 1].stream_idx + 1
            && classify_cluster(&items[end].text) != ClusterKind::Rtl
        {
            end += 1;
        }
        let lone = usize::from(
            blank(&items[at]) && end > at + 1 && items[at].run_id != items[at + 1].run_id,
        );
        let latin = items[at + lone..end]
            .iter()
            .any(|c| matches!(classify_cluster(&c.text), ClusterKind::Ltr | ClusterKind::Num));
        // The last symbol of "* word *" can also have its space
        // drawn separately, just outside it, with a final line space.
        if lone == 1
            && end == at + 2
            && spaced_symbol(&items[at + 1])
            && items.get(end).is_some_and(|c| {
                classify_cluster(&c.text) == ClusterKind::Rtl
                    || items.get(end + 1).is_some_and(|next| on_top_of(c, next))
            })
            && (at == 0 || blank(&items[at - 1]))
        {
            items.swap(at, at + 1);
        }
        // The first word of the line has nothing on its right.
        if end == items.len()
            && end - at > 1
            && at > 0
            && blank(&items[end - 1])
            && items[at - 1].stream_idx > items[end - 1].stream_idx
            && !blank(&items[at - 1])
            && !blank(&items[at])
            && latin
            && items[at].rect.x - (items[at - 1].rect.x + items[at - 1].rect.w)
                <= items[at].font_size * 0.2
        {
            items[at..end].rotate_right(1);
        }
        if end < items.len()
            && items[end].stream_idx < items[at].stream_idx
            && latin
        {
            let trailing = usize::from(blank(&items[end - 1]));
            let (last, next) = (&items[end - 1], &items[end]);
            let near = next.rect.x - (last.rect.x + last.rect.w)
                <= last.font_size.max(next.font_size) * 0.2;
            // A space on top of a letter is no space between the two.
            let on_letter = items.get(end + 1).is_some_and(|c| on_top_of(next, c));
            let touching = near && (!blank(next) || on_letter);
            if lone == 1 && trailing == 1 {
                items.swap(at, end - 1);
            } else if lone == 1 && touching {
                // Close the hole the space leaves, or it would count as a gap.
                let edge = items[at].rect.x;
                let letter = &mut items[at + 1].rect;
                letter.w += (letter.x - edge).max(0.0);
                letter.x = letter.x.min(edge);
                items[at..end].rotate_left(1);
            } else if trailing == 1 && near && at > 0 && !blank(&items[at - 1]) {
                // Close the hole the space leaves, or it would count as a gap.
                let edge = items[end - 1].rect.x + items[end - 1].rect.w;
                if end - at > 1 {
                    let letter = &mut items[end - 2].rect;
                    letter.w = letter.w.max(edge - letter.x);
                }
                items[at..end].rotate_right(1);
            }
        }
        at = end;
    }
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

/// Mark what the producer drew as one left-to-right string, symbols included.
/// A producer that marks its reversed spans never draws "@name" as one string
/// when the sign belongs to the Arabic side.
fn keep_whole_ltr_strings(items: &[RawCluster], kinds: &mut [ClusterKind]) {
    let own: Vec<ClusterKind> = items
        .iter()
        .map(|c| if c.text.trim().is_empty() { ClusterKind::Space } else { classify_cluster(&c.text) })
        .collect();
    let mut whole = own.clone();
    keep_separate_ltr_strings(items, &mut whole);
    for i in 0..items.len() {
        if whole[i] != own[i] {
            kinds[i] = ClusterKind::Ltr;
        }
    }
    if !items.iter().any(|c| c.in_reversed_chars) {
        return;
    }
    let mut start = 0;
    for run in items.chunk_by(|a, b| a.run_id == b.run_id) {
        let span = &own[start..start + run.len()];
        let latin = |k: &ClusterKind| matches!(k, ClusterKind::Ltr | ClusterKind::Num);
        if !run[0].in_reversed_chars && !span.contains(&ClusterKind::Rtl) {
            if let (Some(_), Some(first), Some(last)) = (
                span.iter().position(latin),
                span.iter().position(|k| *k != ClusterKind::Space),
                span.iter().rposition(|k| *k != ClusterKind::Space),
            ) {
                kinds[start + first..=start + last].fill(ClusterKind::Ltr);
            }
        }
        start += run.len();
    }
}

/// Word draws "- iPhone 15" in Arabic text from left to right as several strings,
/// one after the other, and so the text reads. The same goes for "2,450) " at the
/// start of the line, where the space on the right shows the direction, and for "(18%)".
fn keep_ltr_sequences(items: &[RawCluster], kinds: &mut [ClusterKind]) {
    let mut start = 0;
    let arabic = |c: &RawCluster| classify_cluster(&c.text) == ClusterKind::Rtl;
    for run in items.chunk_by(|a, b| b.stream_idx == a.stream_idx + 1 && !arabic(a) && !arabic(b)) {
        let from = start;
        start += run.len();
        if run.iter().any(|c| arabic(c) || c.in_reversed_chars || c.is_actual_text) {
            continue;
        }
        let blank = |c: &RawCluster| c.text.trim().is_empty();
        let has = |kind| run.iter().any(|c| classify_cluster(&c.text) == kind);
        // That space may have been moved to the other side already.
        let end = &run[run.len() - 1];
        let numbered = start == items.len()
            && from > 0
            && (blank(end)
                || (blank(&items[from - 1])
                    && items[from - 1].run_id == end.run_id
                    && items[from - 1].stream_idx == end.stream_idx + 1))
            && classify_cluster(&run[0].text) == ClusterKind::Num;
        let signed = has(ClusterKind::Num)
            && run.iter().any(|c| !blank(c) && classify_cluster(&c.text) == ClusterKind::Neutral);
        if !has(ClusterKind::Ltr) && !numbered && !signed {
            continue;
        }
        // "GB 256" was drawn as it looks, not as it reads.
        let text: String = run.iter().map(|c| c.text.as_str()).collect();
        if units_before_numbers(&text) > 0 {
            continue;
        }
        let first = run.iter().position(|c| !blank(c)).unwrap_or(0);
        let last = run.iter().rposition(|c| !blank(c)).unwrap_or(0);
        kinds[from + first..=from + last].fill(ClusterKind::Ltr);
    }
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
    let byte_end = out.text.len();
    let boxes = over::boxes(item).unwrap_or_default();
    if boxes.len() > 1 {
        out.parts.extend(boxes.iter().map(|r| GlyphBox {
            byte_start,
            byte_end,
            rect: apply_page_rotation(w, h, rot, *r),
        }));
    }
    if let Some(rect) = over::around(&boxes) {
        let rect = apply_page_rotation(w, h, rot, rect);
        out.glyphs.push(GlyphBox { byte_start, byte_end, rect });
        return;
    }
    let mut rect = item.rect;
    rect.w = rect.w.max(1.0);
    // Letters above the page were put on its edge when they were read.
    if rect.y <= 0.0 && item.baseline_y + item.font_size * 0.3 <= 0.0 {
        rect.y = item.baseline_y - item.font_size * 0.85;
    }
    out.glyphs.push(GlyphBox {
        byte_start,
        byte_end,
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

/// Adjacent clusters of one kind on a visually sorted line.
struct Run {
    kind: ClusterKind,
    items: Range<usize>,
    min_x: f32,
    max_x: f32,
    max_fs: f32,
}

struct ScheduledRun {
    run: Run,
    step_is_rtl: bool,
    entry_min_x: f32,
    entry_max_x: f32,
    exit_min_x: f32,
    exit_max_x: f32,
}

impl ScheduledRun {
    /// Glyphs stacked on one spot have no visual order to reverse.
    fn is_reversed(&self, items: &[RawCluster]) -> bool {
        let run = &self.run;
        run.kind == ClusterKind::Rtl
            && !(run.items.len() > 1
                && (run.max_x - run.min_x) < 0.01
                && !items[run.items.clone()].iter().any(|c| c.in_reversed_chars))
    }

    /// The items of the run in reading order.
    fn order(&self, items: &[RawCluster]) -> Vec<usize> {
        let mut order: Vec<usize> = self.run.items.clone().collect();
        if self.is_reversed(items) {
            order.reverse();
        }
        order
    }
}

/// Build ordered emission schedule using 3-level UAX #9 visual-to-logical reconstruction,
/// preserving exact outer island visual edges `[entry_min_x, exit_max_x]` for inter-run
/// spacing at LTR/RTL transitions:
/// - Base RTL (`line_is_rtl`): merge adjacent `Ltr` + `Num` ONLY when they share a single
///   level-2 run (`run_id`) or directly touch without a `Space` run (so `"Annual Report 2026"`
///   and `"ABC 123"` stay LTR, while `"المبلغ 1,500.00 USD"` and `"النص الصغير 11 ll"` keep
///   their UAX #9 separate-run order `"1,500.00 USD"` and `"11 ll"`!).
/// - Base LTR (`!line_is_rtl`): group embedded RTL islands (`Rtl` ... `Num`/`Space`/`Rtl` ... `Rtl`)
///   and reverse their sub-runs so `"Report: تقرير 2026 المالي"` extracts in exact reading order.
fn schedule_runs(
    items: &[RawCluster],
    kinds: &[ClusterKind],
    breaks: &[bool],
    line_is_rtl: bool,
) -> Vec<ScheduledRun> {
    let mut runs: Vec<Run> = Vec::new();
    for (idx, (item, &kind)) in items.iter().zip(kinds).enumerate() {
        let (x0, x1) = (item.rect.x, item.rect.x + item.rect.w);
        match runs.last_mut() {
            Some(last) if last.kind == kind && !breaks[idx] => {
                last.items.end = idx + 1;
                last.min_x = last.min_x.min(x0);
                last.max_x = last.max_x.max(x1);
                last.max_fs = last.max_fs.max(item.font_size);
            }
            _ => runs.push(Run {
                kind,
                items: idx..idx + 1,
                min_x: x0,
                max_x: x1,
                max_fs: item.font_size,
            }),
        }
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
                    if !matches!(next_r.kind, ClusterKind::Ltr | ClusterKind::Num)
                        || breaks[next_r.items.start]
                    {
                        break;
                    }
                    let prev_r = seg.last().unwrap();
                    let same_run =
                        items[next_r.items.start - 1].run_id == items[next_r.items.start].run_id;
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
        let marked_spans = items.iter().any(|c| c.in_reversed_chars);
        let reads_from_left = starts_with_latin_label(items) || has_latin_edges(items);
        let phone = phrases::contact_phone(items).map(|range| range.start);
        let mut opt_runs: Vec<Option<Run>> = runs.into_iter().map(Some).collect();
        // Where the numbers and spaces after a number end. The next number is often one of them.
        let mut word = 0usize;
        while i < opt_runs.len() {
            let kind_of = |i: usize| opt_runs.get(i).and_then(Option::as_ref).map(|r| r.kind);
            // A mark on the left of an Arabic word was read right to left only because
            // the text after it was too: the number of "to 3 :\u{647}\u{62F}\u{649} kg".
            // "Windows 11" is one string, so its number is not.
            let own_string = kind_of(i) == Some(ClusterKind::Num)
                && opt_runs[i].as_ref().is_some_and(|r| {
                    let start = r.items.start;
                    start == 0 || items[start - 1].run_id != items[start].run_id
                });
            let scan = own_string && word <= i + 1;
            if scan {
                word = i + 1;
            }
            while scan && kind_of(word).is_some() {
                let blank = kind_of(word) == Some(ClusterKind::Space);
                if blank && kind_of(word + 1) == Some(ClusterKind::Rtl) {
                    word += 1;
                    break;
                }
                // The groups of a telephone number, in reversed order.
                let group = kind_of(word) == Some(ClusterKind::Num)
                    || (blank
                        && opt_runs[word].as_ref().is_some_and(|r| {
                            let (first, last) = (r.items.start, r.items.end - 1);
                            items[r.items.clone()].iter().all(|c| c.in_reversed_chars)
                                || (items[first].run_id != items[first - 1].run_id
                                    && items.get(last + 1).is_some_and(|c| c.run_id != items[last].run_id))
                        }));
                if !group {
                    break;
                }
                word += 1;
            }
            let after_mark = own_string
                && kind_of(word) == Some(ClusterKind::Rtl)
                && opt_runs[word].as_ref().is_some_and(|r| {
                    items[r.items.clone()].iter().find(|c| !c.text.trim().is_empty()).is_some_and(|c| {
                        c.in_reversed_chars
                            && classify_cluster(&c.text) == ClusterKind::Neutral
                            && classify_bracket_char(&c.text).is_none()
                    })
                });
            // The number of "Name: 25 ,\u{647}\u{62F}\u{649}" was drawn after that comma.
            let ends_arabic = kind_of(i) == Some(ClusterKind::Num)
                && kind_of(i + 1) == Some(ClusterKind::Rtl)
                && opt_runs[i + 1].as_ref().is_some_and(|r| {
                    let symbol = &items[r.items.start];
                    classify_cluster(&symbol.text) == ClusterKind::Neutral
                        // Marked symbols look the same in "25 mm :\u{647}\u{62F}\u{649}".
                        && (!marked_spans
                            || (reads_from_left && drawn_after_latin(items, r.items.start)))
                });
            let phone_start =
                phone.is_some_and(|p| opt_runs[i].as_ref().is_some_and(|r| r.items.start == p));
            let is_rtl =
                kind_of(i) == Some(ClusterKind::Rtl) || after_mark || ends_arabic || phone_start;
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
    ordered_runs
}

/// The kinds a line gets without looking at the rest of it: numbers count as Latin,
/// and symbols and spaces between two directions follow the line.
fn plain_kinds(items: &[RawCluster], line_is_rtl: bool) -> Vec<ClusterKind> {
    let base = if line_is_rtl { ClusterKind::Rtl } else { ClusterKind::Ltr };
    let mut kinds: Vec<ClusterKind> = items
        .iter()
        .map(|c| match classify_cluster(&c.text) {
            ClusterKind::Num => ClusterKind::Ltr,
            kind => kind,
        })
        .collect();
    if line_is_rtl {
        keep_whole_ltr_strings(items, &mut kinds);
    }
    let mut previous = None;
    let mut i = 0;
    while i < kinds.len() {
        if kinds[i] != ClusterKind::Neutral {
            previous = Some(kinds[i]);
            i += 1;
            continue;
        }
        let end = (i..kinds.len()).find(|&j| kinds[j] != ClusterKind::Neutral).unwrap_or(kinds.len());
        let next = kinds.get(end).copied();
        kinds[i..end].fill(match previous {
            Some(kind) if next == previous => kind,
            _ => base,
        });
        i = end;
    }
    kinds
}

/// Brackets without a partner, and brackets turned away from their text.
fn bracket_faults(text: &[char]) -> (usize, usize) {
    let mut open: Vec<(u8, bool)> = Vec::new();
    let (mut single, mut turned) = (0, 0);
    let blank = |c: Option<&char>| c.is_none_or(|c| c.is_whitespace());
    for (i, ch) in text.iter().enumerate() {
        // The brackets of ":)" and ":(" have no partner and face either way.
        if matches!(ch, '(' | ')') && i > 0 && matches!(text[i - 1], ':' | ';') {
            continue;
        }
        match classify_bracket_char(ch.encode_utf8(&mut [0; 4])) {
            Some((pair, true)) => {
                // "(1" with no partner is as likely to be the list number "1)".
                let digits = text[i + 1..].iter().take_while(|c| c.is_numeric()).count();
                let number = (1..=3).contains(&digits) && blank(text.get(i + 1 + digits));
                let away = blank(text.get(i + 1));
                turned += usize::from(away);
                open.push((pair, number && !away));
            }
            Some((pair, false)) => {
                turned += usize::from(blank(i.checked_sub(1).and_then(|i| text.get(i))));
                if open.last().is_some_and(|&(last, _)| last == pair) {
                    open.pop();
                } else {
                    single += 1;
                }
            }
            None => {}
        }
    }
    turned += open.iter().filter(|&&(_, number)| number).count();
    (single + open.len(), turned)
}

/// Count the units that stand before their number, as in "kg 12".
fn units_before_numbers(text: &str) -> usize {
    // Without the mark that opens a quotation or bracket, as in "\"4 ml\"".
    let opens = ['(', '[', '{', '~', '\u{b1}', '"', '\'', '\u{ab}', '\u{bb}', '\u{201c}', '\u{201d}', '\u{2018}', '\u{2019}'];
    let words: Vec<&str> =
        text.split_whitespace().map(|w| w.trim_start_matches(opens)).collect();
    let number = |w: &str| w.chars().next().is_some_and(|c| char_class(c) == BidiClass::EN);
    (1..words.len())
        .filter(|&i| {
            (MEASURE_UNITS.contains(&words[i - 1])
                || (matches!(words[i - 1], "AM" | "PM") && words[i].contains(':')))
                && number(words[i])
                && !(i > 1 && number(words[i - 2]))
        })
        .count()
}

/// One possible reading of a line, judged against what the page shows.
struct Reading {
    order: Vec<usize>,
    /// Brackets in reversed text that are stored as drawn and need turning.
    mirror: Vec<bool>,
    faults: (usize, usize),
    text: String,
    starts: Vec<usize>,
    /// Whether a space stands in the text for the gap before an item.
    gap_before: Vec<bool>,
}

impl Reading {
    fn new(
        items: &[RawCluster],
        kinds: &[ClusterKind],
        skip: &[bool],
        cells: &[usize],
        breaks: &[bool],
        line_tracking: f32,
        line_is_rtl: bool,
    ) -> Self {
        let mut order: Vec<usize> = Vec::with_capacity(items.len());
        let mut can_turn = vec![false; items.len()];
        let mut gap_before = Vec::with_capacity(items.len());
        let mut previous: Option<(f32, f32, f32)> = None;
        for run in schedule_runs(items, kinds, breaks, line_is_rtl) {
            let reversed = run.is_reversed(items);
            for (at, i) in run.order(items).into_iter().enumerate() {
                let item = &items[i];
                let gap = match order.last().map(|&p| &items[p]) {
                    Some(p) if at > 0 => {
                        let (l, r) = if reversed { (item, p) } else { (p, item) };
                        let tracking = p.char_space.min(item.char_space).max(line_tracking);
                        r.rect.x - (l.rect.x + l.rect.w) - tracking
                            > p.font_size.max(item.font_size) * 0.25
                    }
                    _ => previous.is_some_and(|(l, r, fs)| {
                        let gap =
                            if run.step_is_rtl { l - run.entry_max_x } else { run.entry_min_x - r };
                        gap > fs.max(run.run.max_fs) * 0.20
                    }),
                };
                let blank = |c: &RawCluster| c.text.trim().is_empty();
                gap_before
                    .push(gap && !blank(item) && !order.last().is_some_and(|&p| blank(&items[p])));
                can_turn[i] = reversed
                    && !item.is_actual_text
                    && mirror_rtl_punctuation(&item.text).is_some();
                order.push(i);
            }
            previous = Some((run.exit_min_x, run.exit_max_x, run.run.max_fs));
        }
        let read = |mirror: Vec<bool>| {
            let mut text = String::new();
            let mut starts = Vec::with_capacity(order.len());
            for (at, &i) in order.iter().enumerate() {
                if at > 0 && cells[order[at - 1]] != cells[i] {
                    text.push('\n');
                } else if gap_before[at] {
                    text.push(' ');
                }
                starts.push(text.len());
                match mirror_rtl_punctuation(&items[i].text) {
                    Some(ch) if mirror[i] => text.push(ch),
                    _ => text.push_str(&items[i].text),
                }
            }
            let faults = bracket_faults(&text.chars().collect::<Vec<_>>());
            (faults, mirror, text, starts)
        };
        let mut best = read(vec![false; items.len()]);
        if can_turn.contains(&true) {
            let skipped = can_turn.iter().zip(skip).map(|(&turn, &skip)| turn && !skip).collect();
            let choices = [vec![false; items.len()], skipped, can_turn];
            for mirror in &choices[1..] {
                let other = read(mirror.clone());
                if other.0 < best.0 {
                    best = other;
                }
            }
            // Word stores "(" as it is written and "[" as it is drawn, so each
            // kind of bracket may need its own choice.
            let pair_of = |i: usize| classify_bracket_char(&items[i].text).map(|(pair, _)| pair);
            let mut pairs: Vec<u8> =
                (0..items.len()).filter(|&i| choices[2][i]).filter_map(pair_of).collect();
            pairs.sort_unstable();
            pairs.dedup();
            if pairs.len() > 1 {
                for pair in pairs {
                    for choice in &choices {
                        if best.0 == (0, 0) {
                            break;
                        }
                        let mut mirror = best.1.clone();
                        for i in (0..items.len()).filter(|&i| pair_of(i) == Some(pair)) {
                            mirror[i] = choice[i];
                        }
                        let other = read(mirror);
                        if other.0 < best.0 {
                            best = other;
                        }
                    }
                }
            }
        }
        let (faults, mirror, text, starts) = best;
        Self { order, mirror, faults, text, starts, gap_before }
    }

    /// How far showing this text again would be from the page. Each table
    /// cell is shown on its own.
    fn display_faults(&self, items: &[RawCluster], line_is_rtl: bool) -> usize {
        let base = if line_is_rtl { Level::rtl() } else { Level::ltr() };
        let info = BidiInfo::new(&self.text, Some(base));
        let visible = |i: &usize| !items[*i].text.trim().is_empty();
        // Position of each visible cluster among the visible ones.
        let mut place = vec![0usize; items.len()];
        for (at, i) in (0..items.len()).filter(visible).enumerate() {
            place[i] = at;
        }
        let mut faults = info.paragraphs.len();
        let mut at = 0;
        for paragraph in &info.paragraphs {
            let first = at;
            while at < self.starts.len() && self.starts[at] < paragraph.range.end {
                at += 1;
            }
            // A space standing for a gap takes part too: it keeps the text on
            // its two sides apart.
            let mut shown: Vec<(Option<usize>, u8)> = Vec::with_capacity(at - first);
            for i in first..at {
                let start = self.starts[i];
                if i > first && self.gap_before[i] {
                    shown.push((None, info.levels[start - 1].number()));
                }
                shown.push((Some(self.order[i]), info.levels[start].number()));
            }
            for level in (1..=shown.iter().map(|&(_, l)| l).max().unwrap_or(0)).rev() {
                for run in shown.chunk_by_mut(|a, b| (a.1 >= level) == (b.1 >= level)) {
                    if run[0].1 >= level {
                        run.reverse();
                    }
                }
            }
            let places: Vec<usize> =
                shown.into_iter().filter_map(|(i, _)| i).filter(visible).map(|i| place[i]).collect();
            faults += places.windows(2).filter(|w| w[0] + 1 != w[1]).count();
        }
        faults
    }

    /// Table cells read against the direction of the line.
    fn cell_faults(&self, cells: &[usize], line_is_rtl: bool) -> usize {
        self.order
            .windows(2)
            .map(|w| (cells[w[0]], cells[w[1]]))
            .filter(|(a, b)| if line_is_rtl { a < b } else { a > b })
            .count()
    }

    /// Numbers that this reading puts after the Latin text they come before.
    fn number_faults(&self, number_first: &[bool]) -> usize {
        self.order
            .windows(2)
            .filter(|w| w[0] + 1 == w[1] && number_first[w[1]] && !number_first[w[0]])
            .count()
    }

    fn unit_faults(&self) -> usize {
        units_before_numbers(&self.text)
    }
}

/// Find the steps back in the drawing order, as pairs of drawing positions. A word
/// may be drawn with its Arabic letters from left to right, and Word draws spaces
/// out of order, so neither counts. Inside a `visual` table cell the order proves nothing.
fn steps_back<'a>(
    items: impl Iterator<Item = (&'a RawCluster, usize)>,
    arabic_runs: &HashSet<usize>,
    visual: &[bool],
) -> HashSet<(usize, usize)> {
    let mut last: Option<(&RawCluster, usize)> = None;
    items
        .filter(|(c, _)| !c.text.trim().is_empty())
        .filter_map(|(c, cell)| {
            last.replace((c, cell)).filter(|&(last, last_cell)| {
                // A letter can carry marks, which come between two letters.
                let same_word = last.stream_idx - c.stream_idx.min(last.stream_idx) <= 4
                    && classify_cluster(&last.text) == ClusterKind::Rtl
                    && classify_cluster(&c.text) == ClusterKind::Rtl;
                last.stream_idx > c.stream_idx
                    && !same_word
                    && (cell != last_cell || !visual[cell])
                    && !(last.run_id == c.run_id && arabic_runs.contains(&c.run_id))
            })
            .map(|(last, _)| (last.stream_idx, c.stream_idx))
        })
        .collect()
}

/// Currency codes that a price in a table cell can end with.
const CURRENCY_CODES: [&str; 12] = [
    "SAR", "USD", "EUR", "GBP", "AED", "EGP", "KWD", "QAR", "BHD", "OMR", "JOD", "MAD",
];

/// The spaces and symbols between Latin text and a number that is read before it, as
/// in "250 SAR", "12 King St" and "100\u{b0}C", which Arabic text shows as "SAR 250",
/// "King St 12" and "C\u{b0}100". A producer that marks its reversed spans draws what
/// is between them on its own, and "Windows 11" as one string. Their strings can be
/// split for other reasons too, so all must have one font and colour, and stand between
/// marked Arabic strings: a producer that draws every word or letter apart leaves the
/// spaces around them unmarked. With `in_cells`, a price can also fill a table cell.
fn number_first(items: &[RawCluster], in_cells: bool) -> Vec<bool> {
    let mut found = vec![false; items.len()];
    let blank = |c: &RawCluster| c.text.trim().is_empty();
    let kind = |c: &RawCluster| classify_cluster(&c.text);
    // Drawn word by word: the space beside Arabic text is not marked.
    let by_word = items.windows(2).any(|w| {
        let lone = |a: &RawCluster, b: &RawCluster| {
            blank(a) && !a.in_reversed_chars && b.in_reversed_chars && !blank(b)
        };
        lone(&w[0], &w[1]) || lone(&w[1], &w[0])
    });
    let far = |a: &RawCluster, b: &RawCluster| {
        b.rect.x - (a.rect.x + a.rect.w) > a.font_size.max(b.font_size)
    };
    let marked = |c: Option<&RawCluster>| c.is_some_and(|c| c.in_reversed_chars);
    // A bracket, quotation mark or sign around the words can be unmarked.
    let sign = |c: Option<&RawCluster>| {
        c.is_some_and(|c| {
            classify_bracket_char(&c.text).is_some()
                || matches!(c.text.as_str(), "\"" | "\u{201c}" | "\u{201d}" | "~" | "\u{b1}")
        })
    };
    let mut strings: Vec<std::ops::Range<usize>> = Vec::new();
    for run in items.chunk_by(|a, b| a.run_id == b.run_id) {
        let start = strings.last().map_or(0, |r| r.end);
        strings.push(start..start + run.len());
    }
    for (n, number) in strings.iter().enumerate() {
        let digits = &items[number.clone()];
        let whole = digits.iter().all(|c| {
            !c.in_reversed_chars
                && (kind(c) == ClusterKind::Num || is_common_numeric_separator(&c.text))
        });
        if !whole || kind(&digits[0]) != ClusterKind::Num {
            continue;
        }
        // The decimal point of "6.25" can be a string of its own.
        let mut end = number.end;
        let mut digit_by_digit = false;
        for next in strings[n + 1..].iter().take(8) {
            let part = &items[next.clone()];
            if far(&items[next.start - 1], &part[0]) {
                break;
            }
            if !part.iter().all(|c| {
                !c.in_reversed_chars
                    && (kind(c) == ClusterKind::Num || is_common_numeric_separator(&c.text))
            }) || next.len() > 8
            {
                break;
            }
            digit_by_digit |= kind(&items[next.start - 1]) == ClusterKind::Num
                && kind(&part[0]) == ClusterKind::Num;
            if kind(&part[part.len() - 1]) == ClusterKind::Num {
                end = next.end;
            }
        }
        if digit_by_digit {
            continue;
        }
        // Up to two strings of spaces and symbols, then the Latin one.
        let between = strings[..n]
            .iter()
            .rev()
            .take(3)
            .take_while(|r| {
                items[(*r).clone()].iter().all(|c| {
                    kind(c) == ClusterKind::Neutral && classify_bracket_char(&c.text).is_none()
                })
            })
            .count();
        if !matches!(between, 1 | 2) || between == n {
            continue;
        }
        let mut first = n - between - 1;
        let word = &items[strings[first].clone()];
        let middle = strings[first].end..number.start;
        let price = middle.start.checked_sub(3).filter(|&at| {
            let code: String = items[at..middle.start].iter().map(|c| c.text.as_str()).collect();
            CURRENCY_CODES.contains(&code.as_str())
                && items[middle.clone()].iter().all(blank)
                && items[at..middle.start].windows(2).any(|w| w[0].run_id == w[1].run_id)
        });
        let latin = word.iter().all(|c| !c.in_reversed_chars && kind(c) != ClusterKind::Rtl)
            && word.iter().any(|c| kind(c) == ClusterKind::Ltr);
        // Kerning splits a word: "V", "ue.js".
        let mut word_start = first;
        while word_start > 0 && first - word_start < 8 {
            let before = &items[strings[word_start - 1].clone()];
            let joined = !blank(&before[before.len() - 1])
                && !far(&before[before.len() - 1], &items[strings[word_start].start])
                && before.iter().any(|c| kind(c) != ClusterKind::Neutral)
                && !before.iter().any(|c| c.in_reversed_chars || kind(c) == ClusterKind::Rtl);
            if !joined {
                break;
            }
            word_start -= 1;
        }
        // Letters drawn one by one: "A", " ", "5".
        let letter = strings[word_start..=first].iter().all(|r| r.len() == 1)
            && !(word_start == first
                && matches!(word[0].text.as_str(), "m" | "g" | "C" | "F"));
        let last = &word[word.len() - 1];
        // "VPN\u{60c} 9", ".", "75" is one number.
        let decimal =
            kind(last) == ClusterKind::Num && !items[middle.clone()].iter().any(blank);
        if price.is_none() && (!latin || letter || blank(last) || decimal) {
            continue;
        }
        first = word_start;
        // Justified text starts a new string after each space.
        for _ in 0..8 {
            let joined = first > 0 && {
                let before = &items[strings[first - 1].clone()];
                before.len() > 1
                    && blank(&before[before.len() - 1])
                    && !before.iter().any(|c| c.in_reversed_chars || kind(c) == ClusterKind::Rtl)
            };
            if !joined {
                break;
            }
            first -= 1;
        }
        let start = price.unwrap_or(strings[first].start);
        // A hyphenated product name and its generation are one Latin
        // phrase even when Chrome draws the space as a separate string.
        if items[start..middle.start].windows(3).any(|w| {
            w[1].text == "-" && kind(&w[0]) == ClusterKind::Ltr && kind(&w[2]) == ClusterKind::Ltr
        }) && items[number.clone()]
            .iter()
            .all(|c| kind(c) == ClusterKind::Num)
        {
            continue;
        }
        let before = start.checked_sub(1).map(|i| &items[i]);
        let after = items.get(end);
        let cell_starts = before.is_none_or(|c| far(c, &items[start]));
        let cell_ends = after.is_none_or(|c| far(&items[end - 1], c));
        let one_style =
            items[start..end].iter().all(|c| c.style == items[number.start].style);
        found[middle].fill(
            (in_cells && price.is_some() && cell_starts && cell_ends && after.is_some())
                || (one_style
                    && !by_word
                    && (marked(before) || marked(after))
                    && (marked(before) || cell_starts || sign(before))
                    && (marked(after) || cell_ends || sign(after))),
        );
    }
    found
}

/// Number the table cells of a line: text a full letter height apart.
fn table_cells(items: &[RawCluster]) -> Vec<usize> {
    let mut cell = 0;
    let mut cells = vec![0; items.len()];
    for i in 1..items.len() {
        let (a, b) = (&items[i - 1], &items[i]);
        let gap = b.rect.x - (a.rect.x + a.rect.w);
        if gap > a.font_size.max(b.font_size) && !a.text.trim().is_empty() && !b.text.trim().is_empty() {
            cell += 1;
        }
        cells[i] = cell;
    }
    cells
}

/// Where a right-to-left line moves on to the text on the left, because that was
/// drawn later: at the next table cell and, for `strings`, at the next string
/// without Arabic.
fn drawn_breaks(
    items: &[RawCluster],
    kinds: &[ClusterKind],
    cells: &[usize],
    line_is_rtl: bool,
    strings: bool,
) -> Vec<bool> {
    let latin = |k: ClusterKind| matches!(k, ClusterKind::Ltr | ClusterKind::Num);
    (0..items.len())
        .map(|i| {
            line_is_rtl && i > 0 && {
                let (a, b) = (&items[i - 1], &items[i]);
                b.stream_idx < a.stream_idx
                    && (cells[i - 1] != cells[i]
                        || (strings
                            && a.run_id != b.run_id
                            && latin(kinds[i - 1])
                            && latin(kinds[i])
                            && !a.in_reversed_chars))
            }
        })
        .collect()
}

/// The symbols and spaces that the producer marked as part of the text that reads
/// from right to left. In a right-to-left line only a symbol drawn with its space
/// is certain, such as the ". " of a list number: bold text splits strings too.
fn reversed_symbols(items: &[RawCluster], line_is_rtl: bool) -> Vec<bool> {
    let neutral = |c: &RawCluster| classify_cluster(&c.text) == ClusterKind::Neutral;
    let bracket = |c: &RawCluster| classify_bracket_char(&c.text).is_some();
    let blank = |c: &RawCluster| c.text.trim().is_empty();
    let mut marked = Vec::with_capacity(items.len());
    for run in items.chunk_by(|a, b| a.run_id == b.run_id) {
        let certain = !line_is_rtl
            || (run.iter().all(|c| neutral(c) && !bracket(c))
                && run.iter().any(blank)
                && !run.iter().all(blank));
        marked.extend(
            run.iter().map(|c| certain && c.in_reversed_chars && neutral(c) && !bracket(c)),
        );
    }
    // The space between a word or a number and Arabic text stays between them.
    if !line_is_rtl {
        let from_left = starts_with_latin_label(items) || has_latin_edges(items);
        for i in 1..items.len() {
            if marked[i]
                && blank(&items[i])
                && !neutral(&items[i - 1])
                && !(from_left && drawn_after_latin(items, i))
            {
                marked[i] = false;
            }
        }
    }
    marked
}

/// Longest line whose readings are compared. Longer ones keep the plain one.
const MAX_COMPARED_CLUSTERS: usize = 2_000;

/// Keep the resolved `kinds` only when something shows that they are right:
/// the drawing order, showing the text again, or a unit after its number.
/// Otherwise the line keeps the plain reading. Returns which items show a
/// mirrored bracket and where a run must end.
fn choose_reading(
    items: &[RawCluster],
    kinds: &mut Vec<ClusterKind>,
    skip: &[bool],
    cells: &[usize],
    number_first: &[bool],
    line_tracking: f32,
    line_is_rtl: bool,
) -> (Vec<bool>, Vec<bool>) {
    let plain = plain_kinds(items, line_is_rtl);
    let plain_breaks = drawn_breaks(items, &plain, cells, line_is_rtl, false);
    if items.len() > MAX_COMPARED_CLUSTERS || (!line_is_rtl && has_unclear_number(items)) {
        *kinds = plain;
        return (vec![false; items.len()], plain_breaks);
    }
    let breaks = drawn_breaks(items, kinds, cells, line_is_rtl, true);
    let new = Reading::new(items, kinds, skip, cells, &breaks, line_tracking, line_is_rtl);
    if *kinds == plain && breaks == plain_breaks {
        return (new.mirror, breaks);
    }
    let old =
        Reading::new(items, &plain, skip, cells, &plain_breaks, line_tracking, line_is_rtl);
    if new.order == old.order {
        return (new.mirror, breaks);
    }
    // Strings that may be drawn against their reading order: those with Arabic
    // letters, and those with nothing but symbols.
    let kind_runs = |wanted: fn(ClusterKind) -> bool| -> HashSet<usize> {
        items.iter().filter(|c| wanted(classify_cluster(&c.text))).map(|c| c.run_id).collect()
    };
    let latin_runs = kind_runs(|k| matches!(k, ClusterKind::Ltr | ClusterKind::Num));
    let mut arabic_runs = kind_runs(|k| k == ClusterKind::Rtl);
    arabic_runs.extend(items.iter().map(|c| c.run_id).filter(|id| !latin_runs.contains(id)));
    let marked_spans = items.iter().any(|c| c.in_reversed_chars);
    // A producer that marks its reversed spans may draw every cell from left to
    // right. Only the order of the cells is evidence then.
    let mut visual = vec![marked_spans; cells.last().map_or(0, |c| c + 1)];
    let mut last: Option<(usize, usize)> = None;
    for (item, &cell) in items.iter().zip(cells).filter(|(c, _)| !c.text.trim().is_empty()) {
        if last.replace((cell, item.stream_idx)).is_some_and(|(c, s)| c == cell && s > item.stream_idx) {
            visual[cell] = false;
        }
    }
    let steps = |order: &mut dyn Iterator<Item = usize>| {
        steps_back(order.map(|i| (&items[i], cells[i])), &arabic_runs, &visual)
    };
    let new_steps = steps(&mut new.order.iter().copied());
    let old_steps = steps(&mut old.order.iter().copied());
    // Drawn strictly from left to right, the order holds no evidence.
    let by_stream = if !steps(&mut (0..items.len())).is_empty() {
        old_steps.len().cmp(&new_steps.len())
    } else {
        std::cmp::Ordering::Equal
    };
    let (old_shown, new_shown) =
        (old.display_faults(items, line_is_rtl), new.display_faults(items, line_is_rtl));
    let exact = cells.last().map_or(1, |c| c + 1);
    // "Open", Arabic, "now", Arabic, each a string of its own drawn from left to
    // right: even the direction of such a line is a guess.
    let left_to_right = drawn_left_to_right(items)
        || (marked_spans && exact == 1 && matches!(count_space_sides(items), (0, 1..)));
    let marked = reversed_symbols(items, line_is_rtl);
    let mark_faults = |kinds: &[ClusterKind]| {
        marked.iter().zip(kinds).filter(|&(&m, k)| m && *k != ClusterKind::Rtl).count()
    };
    let doubtful = line_is_rtl && left_to_right && new.unit_faults() >= old.unit_faults() && {
        let mut strong = items
            .iter()
            .map(|c| classify_cluster(&c.text))
            .filter(|k| matches!(k, ClusterKind::Ltr | ClusterKind::Rtl))
            .collect::<Vec<_>>();
        strong.dedup();
        strong.len() > 3 && strong[0] == ClusterKind::Ltr
    };
    let list_number = shown_list_number(items).filter(|_| line_is_rtl);
    let misses_number = |reading: &Reading| {
        list_number.is_some()
            && reading.order.iter().find(|&&i| !items[i].text.trim().is_empty())
                != list_number.as_ref()
    };
    let balanced = new.faults.0 < old.faults.0;
    if doubtful {
        *kinds = plain;
        return (vec![false; items.len()], plain_breaks);
    }
    let better = match by_stream {
        std::cmp::Ordering::Greater
            if new_shown <= old_shown || new_steps.is_subset(&old_steps) => by_stream,
        std::cmp::Ordering::Equal if balanced => std::cmp::Ordering::Greater,
        std::cmp::Ordering::Equal if new.faults > old.faults => std::cmp::Ordering::Less,
        std::cmp::Ordering::Equal if new_shown == exact || new_shown == old_shown => old_shown
            .cmp(&new_shown)
            .then_with(|| old.faults.0.cmp(&new.faults.0))
            .then_with(|| misses_number(&old).cmp(&misses_number(&new)))
            .then_with(|| mark_faults(&plain).cmp(&mark_faults(kinds)))
            .then_with(|| {
                old.number_faults(number_first).cmp(&new.number_faults(number_first))
            })
            .then_with(|| old.unit_faults().cmp(&new.unit_faults()))
            .then_with(|| {
                old.cell_faults(cells, line_is_rtl).cmp(&new.cell_faults(cells, line_is_rtl))
            }),
        _ => std::cmp::Ordering::Less,
    };
    if better.is_gt() {
        (new.mirror, breaks)
    } else {
        *kinds = plain;
        (old.mirror, plain_breaks)
    }
}

struct Line {
    baseline_y: f32,
    font_size: f32,
    items: Vec<RawCluster>,
    table: bool,
    same_row: bool,
}

/// Group positioned clusters into horizontal lines in O(N log N) time (no quadratic scan),
/// reconstruct visual-to-logical reading order per line (supporting pure RTL, pure LTR,
/// mixed Arabic/English/numbers on both RTL and LTR lines, Lam-Alef ligatures, attached
/// diacritics, URL/email/phone tokens, letter-spacing/Tc compensation, and Bidi-mirrored
/// brackets), preserve any collected prefix even when extraction truncated, and rotate final
/// glyph rectangles into display coordinates.
fn assemble_logical_page_text(
    clusters: Vec<RawCluster>,
    (base_w, base_h, page_rot): (f32, f32, Rotation),
    limits: Limits,
    collection_truncated: bool,
    cancel: Option<&AtomicBool>,
    paints: &[(Rect, SourcePaint)],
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

    let mut clusters = clusters;
    drop_letter_dots(&mut clusters);
    // Reuse the recorded advances and Unicode mapping instead of decoding
    // every glyph again to estimate tracking on complex lines.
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
            table: false,
            same_row: false,
        });
    }

    // A piece can extend across a gutter or several cells on one baseline.
    // Look for overlaps on the physical lines, before rearranging or
    // trimming them for reading. Keep the original glyphs for any
    // alternate reading too.
    let mut torn = over::Torn::default();
    for (idx, line) in lines.iter_mut().enumerate() {
        if idx.is_multiple_of(64) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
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
        torn.look(&line.items);
    }
    let apart = torn.found().then(|| {
        let items = lines.iter().flat_map(|line| &line.items);
        Box::new(over::read_apart(
            items,
            (base_w, base_h, page_rot),
            limits,
            cancel,
        ))
    });

    let lines = columns::arrange(lines, paints);

    // Precompute per-line bounds & pure/stream directions so mixed-script lines can use
    // neighboring-line & page-edge alignment before falling back to majority script.
    let mut dir_inputs: Vec<LineDirectionInput> = Vec::with_capacity(lines.len());
    for (line_idx, line) in lines.iter().enumerate() {
        if line_idx.is_multiple_of(64) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            return PageText {
                rotation: rotation_degrees(page_rot),
                truncated: true,
                ..Default::default()
            };
        }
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
        let known_rtl = if rtl_strong > 0
            && (ltr_strong == 0 || line.table || phrases::rtl_start(&line.items))
        {
            Some(true)
        } else if ltr_strong > 0 && rtl_strong == 0 {
            Some(false)
        } else if rtl_strong > 0 && ltr_strong > 0 {
            let left_to_right = ends_on_the_right(&line.items).then_some(false);
            let drawn = || detect_stream_direction(&line.items, rtl_strong > ltr_strong);
            left_to_right.or_else(drawn).or_else(|| {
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
            latin_label: known_rtl.is_none() && starts_with_latin_label(&line.items),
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
            out.text.push(if line.same_row { ' ' } else { '\n' });
        }

        // Outlined text is drawn twice, filled and then stroked. Keep one copy,
        // or "15/03" would be read as "1155//0033".
        if line_dirs[line_idx] {
            line.items.dedup_by(|b, a| {
                a.run_id != b.run_id && a.text == b.text && a.font_size == b.font_size
                    && (a.rect.x - b.rect.x).abs() <= 0.01
                    && (a.baseline_y - b.baseline_y).abs() <= 0.01
            });
            restore_drawn_spaces(&mut line.items);
        }
        order_overlapping_glyphs(&mut line.items);
        let quantity = if line.table {
            phrases::table_quantity(&line.items)
        } else {
            None
        };
        let line_is_rtl = line_dirs[line_idx] || quantity.is_some();
        let base_kind = if line_is_rtl {
            ClusterKind::Rtl
        } else {
            ClusterKind::Ltr
        };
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
        // Arabic drawn from the right edge towards the left.
        let logical_stream = line_is_rtl
            && line.items[0].stream_idx > line.items[len - 1].stream_idx;
        if logical_stream {
            // "M Sport)" or ": Xy$9!kQ", drawn as one string from left to
            // right among Arabic drawn from right to left, stays as it is.
            let mut start = 0;
            for run in line.items.chunk_by(|a, b| a.run_id == b.run_id) {
                let span = &mut kinds[start..start + run.len()];
                start += run.len();
                let blank = |c: &RawCluster| c.text.trim().is_empty();
                if span.contains(&ClusterKind::Ltr)
                    && !span.contains(&ClusterKind::Rtl)
                    && !run.iter().any(|c| c.in_reversed_chars || c.is_actual_text)
                    && run
                        .iter()
                        .filter(|c| !blank(c))
                        .map(|c| c.stream_idx)
                        .is_sorted()
                {
                    let first = run.iter().position(|c| !blank(c)).unwrap_or(0);
                    let last = run.iter().rposition(|c| !blank(c)).unwrap_or(0);
                    span[first..=last].fill(ClusterKind::Ltr);
                }
            }
        }
        let marked_spans = line.items.iter().any(|c| c.in_reversed_chars);
        if logical_stream && line_is_rtl && !marked_spans {
            keep_ltr_sequences(&line.items, &mut kinds);
        }
        resolve_paired_brackets(&line.items, &mut kinds, &mut skip_bracket_mirror, line_is_rtl);

        // A comma or space that the producer marked as reversed, or drew after
        // the Arabic text on its right and before the number on its left,
        // belongs to that text: "Name: 25 ,\u{647}\u{62F}\u{649}".
        let marked = reversed_symbols(&line.items, line_is_rtl);
        for idx in 0..len {
            if matches!(kinds[idx], ClusterKind::Neutral | ClusterKind::Space)
                && classify_bracket_char(&line.items[idx].text).is_none()
                && (marked[idx] || follows_arabic(&line.items, &kinds, idx, line_is_rtl))
            {
                kinds[idx] = ClusterKind::Rtl;
            }
        }

        let number_first = if marked_spans && line_is_rtl {
            number_first(&line.items, true)
        } else {
            vec![false; len]
        };
        for idx in 0..len {
            // The symbol, with its spaces, stays between the number and the word.
            if number_first[idx] && kinds[idx] == ClusterKind::Neutral {
                let part = |i: &usize| number_first[*i] && kinds[*i] != ClusterKind::Rtl;
                let start = (0..idx).rev().take_while(part).last().unwrap_or(idx);
                let end = (idx..len).take_while(part).last().unwrap_or(idx);
                kinds[start..=end].fill(ClusterKind::Rtl);
            }
        }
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
                    let apart = start > 0 && number_first[start - 1];
                    let drawn_after = latin.is_some_and(|j| {
                        drawn_in_order(j, start)
                            && !line.items[start].in_reversed_chars
                            && (logical_stream || !ends_with_unit(&line.items, j))
                            && !apart
                            && !(marked_spans && i == len && line.items[start - 1].text == ".")
                    });
                    let bridges = previous == Some(ClusterKind::Ltr)
                        && !apart
                        && (i..len).find(|&j| kinds[j] != ClusterKind::Space).is_some_and(|j| {
                            kinds[j] == ClusterKind::Ltr
                                || (classify_bracket_char(&line.items[j].text)
                                    .is_some_and(|(_, open)| !open)
                                    && !latin.is_some_and(|j| ends_with_unit(&line.items, j)))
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
            if let Some(number) = shown_list_number(&line.items) {
                kinds[number - 2] = ClusterKind::Space;
                kinds[number - 1] = ClusterKind::Rtl;
                kinds[number..].fill(ClusterKind::Num);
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
        // "Netflix، Disney+" in Arabic text shows "Disney+ ،Netflix". The word
        // on the right was drawn first, so the words are not one phrase.
        let listed = |idx: usize| {
            logical_stream
                && prev_non_neutral[idx].zip(next_non_neutral[idx]).is_some_and(
                    |((pi, _), (ni, _))| line.items[pi].stream_idx > line.items[ni].stream_idx,
                )
        };
        // A gap can hold thousands of spaces after the same word.
        let mut unit_at: Option<(usize, bool)> = None;
        for idx in 0..len {
            if idx.is_multiple_of(1024) && cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
                assembly_truncated = true;
                break;
            }
            if kinds[idx] == ClusterKind::Space {
                // Keep space attached inside homogeneous LTR or RTL runs, but preserve it as a
                // standalone `Space` boundary whenever it separates different kinds (or edges)!
                let ps = prev_non_neutral[idx].map(|(_, k)| k);
                let ns = next_non_neutral[idx].map(|(_, k)| k);
                kinds[idx] = match (ps, ns) {
                    (Some(ClusterKind::Rtl), Some(ClusterKind::Rtl)) => ClusterKind::Rtl,
                    (Some(ClusterKind::Ltr), Some(ClusterKind::Ltr)) if !listed(idx) => {
                        ClusterKind::Ltr
                    }
                    (Some(ClusterKind::Ltr), Some(ClusterKind::Num))
                    | (Some(ClusterKind::Num), Some(ClusterKind::Ltr))
                        if !line_is_rtl
                            || prev_non_neutral[idx].zip(next_non_neutral[idx]).is_some_and(
                                // The drawing order tells "Windows 11" from
                                // "USD 250" with the amount drawn first.
                                |((pi, _), (ni, _))| {
                                    drawn_in_order(pi, ni)
                                        && !number_first[idx]
                                        && !(kinds[ni] == ClusterKind::Num
                                            && !logical_stream
                                            && match unit_at {
                                                Some((at, unit)) if at == pi => unit,
                                                _ => {
                                                    let unit = ends_with_unit(&line.items, pi);
                                                    unit_at = Some((pi, unit));
                                                    unit
                                                }
                                            })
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
            // "C#" and "@name" follow the line direction, like any punctuation,
            // unless the symbol was drawn as part of the word it touches.
            let part_of = |l: usize, r: usize| {
                let (a, b) = (&line.items[l], &line.items[r]);
                b.rect.x - (a.rect.x + a.rect.w) <= a.font_size.max(b.font_size) * 0.18
                    && if marked_spans {
                        a.run_id == b.run_id
                    } else {
                        logical_stream && a.stream_idx < b.stream_idx
                    }
            };
            let word = |i: usize| Some(kinds[i]).filter(|k| matches!(k, ClusterKind::Ltr | ClusterKind::Num));
            let own = (idx > 0 && part_of(idx - 1, idx))
                .then(|| word(idx - 1))
                .flatten()
                .or_else(|| (idx + 1 < len && part_of(idx, idx + 1)).then(|| word(idx + 1)).flatten());
            if let Some(kind) = own {
                kinds[idx] = kind;
                continue;
            }
            let resolved = match (ps.map(|(_, k)| k), ns.map(|(_, k)| k)) {
                (Some(ClusterKind::Rtl), Some(ClusterKind::Rtl)) => ClusterKind::Rtl,
                (Some(ClusterKind::Ltr), Some(ClusterKind::Ltr)) if !listed(idx) => ClusterKind::Ltr,
                (Some(ClusterKind::Ltr), Some(ClusterKind::Num))
                | (Some(ClusterKind::Num), Some(ClusterKind::Ltr)) => ClusterKind::Ltr,
                (Some(ClusterKind::Num), Some(ClusterKind::Num)) => base_kind,
                (Some(ClusterKind::Rtl), Some(ClusterKind::Num))
                | (Some(ClusterKind::Num), Some(ClusterKind::Rtl)) => ClusterKind::Rtl,
                _ => base_kind,
            };
            kinds[idx] = resolved;
        }

        if assembly_truncated {
            break;
        }
        // The plain order is the safe reading. Leave it only on evidence.
        let (mirror, breaks) = if ltr_only {
            (vec![false; len], vec![false; len])
        } else {
            let cells = table_cells(&line.items);
            choose_reading(
                &line.items,
                &mut kinds,
                &skip_bracket_mirror,
                &cells,
                &number_first,
                line_tracking,
                line_is_rtl,
            )
        };
        if let Some(number) = quantity {
            kinds[..number.start].fill(ClusterKind::Ltr);
            if number.start > 0 {
                kinds[number.start - 1] = ClusterKind::Space;
            }
            kinds[number.clone()].fill(ClusterKind::Num);
            kinds[number.end..].fill(ClusterKind::Rtl);
        } else {
            phrases::resolve(&line.items, &mut kinds, line_is_rtl);
        }
        let ordered_runs = schedule_runs(&line.items, &kinds, &breaks, line_is_rtl);

        let mut prev_run_bounds: Option<(f32, f32, f32)> = None;

        for sched in ordered_runs {
            let reversed = sched.is_reversed(&line.items);
            let order = sched.order(&line.items);
            let ScheduledRun {
                run,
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
            for &i in order.iter().filter(|&&i| mirror[i]) {
                let item = &mut line.items[i];
                if let Some(mirrored) = mirror_rtl_punctuation(&item.text) {
                    item.text = mirrored.to_string();
                }
            }

            let first = &line.items[order[0]];
            if let Some((prev_l, prev_r, prev_fs)) = prev_run_bounds {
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
                let plain_items: Vec<&RawCluster> = order.iter().map(|&i| &line.items[i]).collect();
                estimate_run_tracking(
                    &plain_items,
                    reversed,
                    run.max_fs,
                    line_has_explicit_spaces,
                )
                .max(line_tracking)
            };

            let mut prev_item: Option<(f32, f32, f32, f32)> = None;

            for &i in &order {
                let item = &line.items[i];
                if out.glyphs.len() >= limits.max_page_glyphs {
                    assembly_truncated = true;
                    break;
                }
                if let Some((pl, pr, pfs, pcs)) = prev_item {
                    let raw_gap = if reversed {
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

                append_cluster(&mut out, item, base_w, base_h, page_rot);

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
    out.over = torn.unsure;
    out.apart = apart;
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
        // Over another fill the colours mix, so each of them gets a part of the band. Over a
        // picture nobody can say what comes out. Leave such pages as they are.
        let mut parts = Vec::new();
        let mut looked = self.looked + self.paints.len();
        for (i, (t, paint)) in self.paints.iter().enumerate() {
            if looked > MOST_LOOKED {
                self.looked = looked;
                return false;
            }
            let (x, y) = (t.x.max(area.x), t.y.max(area.y));
            let (w, h) = (
                (t.x + t.w).min(area.x + area.w) - x,
                (t.y + t.h).min(area.y + area.h) - y,
            );
            if w <= 0. || h <= 0. {
                continue;
            }
            let c = match *paint {
                SourcePaint::Image => return false,
                SourcePaint::Fill(c) => c,
                SourcePaint::Shape(c, n) => {
                    let xs = [area.x + 0.1, area.x + area.w - 0.1];
                    let ys = [area.y + 0.1, area.y + area.h - 0.1];
                    let shape = &self.shapes[n as usize];
                    let mut has = |x, y| shape.contains_counted(x, y, &mut looked);
                    if !xs.iter().all(|x| ys.iter().all(|y| has(*x, *y))) {
                        continue;
                    }
                    c
                }
                _ => continue,
            };
            let mix = |a: u8, b: u8| ((u16::from(a) * u16::from(b) + 127) / 255) as u8;
            let c = [mix(c[0], r), mix(c[1], g), mix(c[2], b)];
            parts.push((i, (Rect { x, y, w, h }, SourcePaint::Fill(c))));
        }
        self.looked = looked;
        if self.paints.len() + parts.len() >= 8192 {
            return false;
        }
        let under = self.paints.iter().position(|(t, paint)| {
            matches!(paint, SourcePaint::Text(_) | SourcePaint::Type3(_))
                && area.contains(t.x + t.w / 2., t.y + t.h / 2.)
        });
        let first = parts.first().map(|(i, _)| *i);
        let at = under.into_iter().chain(first).min();
        // From the last one, so that the places before it stay right.
        for (i, part) in parts.into_iter().rev() {
            self.paints.insert(i + 1, part);
        }
        let at = at.unwrap_or(self.paints.len());
        self.paints.insert(at, (area, SourcePaint::Fill([r, g, b])));
        true
    }

    /// Keeps the outline of a filled shape, if there is room for it.
    fn outline(&mut self, path: &BezPath, rule: FillRule) -> Option<PaintShape> {
        let most = MOST_POINTS.saturating_sub(self.points);
        let shape = PaintShape::new(path, rule == FillRule::EvenOdd, most)?;
        self.points += shape.points();
        Some(shape)
    }

    /// Records something filled as far as the frames around it leave it.
    fn fill(&mut self, path: &BezPath, rule: FillRule, rgb: [u8; 3]) {
        let bounds = path.bounding_box();
        let frame = self.frames.last().map_or(bounds, |f| f.bounds);
        let r = bounds.intersect(frame);
        let area = Rect {
            x: r.x0 as f32,
            y: r.y0 as f32,
            w: r.width() as f32,
            h: r.height() as f32,
        };
        if area.w.min(area.h) <= 2. {
            // Also nothing at all: a frame without room, or a line that was filled.
            if r.width() > 0. || r.height() > 0. {
                self.record(area, SourcePaint::Thin(rgb));
            }
            return;
        }
        // Without its outline nobody can say what lies on it.
        let Some(mut shape) = self.outline(path, rule) else {
            self.complex_paint = true;
            self.record(area, SourcePaint::Rule(rgb));
            return;
        };
        let outlines = self.frames.iter().filter_map(|f| f.outline.as_ref());
        shape.clips = outlines.cloned().collect();
        if shape.is_one_box() && shape.clips.is_empty() {
            self.record(area, SourcePaint::Fill(rgb));
            return;
        }
        let number = self.shapes.len() as u32;
        self.shapes.push(shape.into());
        self.record(area, SourcePaint::Shape(rgb, number));
    }

    fn shape(&mut self, path: &BezPath, props: DrawProps<'_>, mode: &DrawMode, rectangle: bool) {
        let bounds = path.bounding_box();
        if !self.check_budget() || matches!(mode, DrawMode::Invisible) {
            return;
        }
        if rectangle && matches!(mode, DrawMode::Fill(_)) && self.highlight(bounds, &props) {
            return;
        }
        if let Some(rgb) = self.solid(&props) {
            if let DrawMode::Fill(rule) = mode {
                self.fill(&(props.transform * path.clone()), *rule, rgb);
                return;
            }
            let r = props.transform.transform_rect_bbox(bounds);
            let area = Rect {
                x: r.x0 as f32,
                y: r.y0 as f32,
                w: r.width() as f32,
                h: r.height() as f32,
            };
            self.record(area, SourcePaint::Rule(rgb));
        }
    }
}

impl Device<'_> for TextExtractorDevice<'_> {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'_>, mode: &DrawMode) {
        self.shape(path, props, mode, false);
    }
    fn draw_rect(&mut self, rect: &KurboRect, props: DrawProps<'_>, mode: &DrawMode) {
        self.shape(&rect.to_path(0.1), props, mode, true);
    }
    fn push_clip_path(&mut self, clip: &ClipPath) {
        let mut bounds = clip.path.bounding_box();
        if let Some(around) = self.frames.last() {
            bounds = bounds.intersect(around.bounds);
        }
        let outline = self.outline(&clip.path, clip.fill);
        self.complex_paint |= outline.is_none();
        let outline = outline.filter(|o| !o.is_one_box()).map(Arc::new);
        self.frames.push(Frame { bounds, outline });
    }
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
    fn pop_clip(&mut self) {
        self.frames.pop();
    }
    fn pop_transparency_group(&mut self) {}
    fn draw_image(&mut self, image: Image<'_, '_>, props: ImageDrawProps<'_>) {
        // The interpreter's transform maps image pixels, not the PDF unit square.
        let r = props.transform.transform_rect_bbox(KurboRect::new(
            0.,
            0.,
            f64::from(image.width()),
            f64::from(image.height()),
        ));
        // Only the part that the frames around it leave can be seen. Of a frame that is no box this
        // takes the box around it, so the place can be larger than what is seen, and never smaller.
        let r = self.frames.last().map_or(r, |f| r.intersect(f.bounds));
        if r.width() > 0. && r.height() > 0. {
            self.record(
                Rect {
                    x: r.x0 as f32,
                    y: r.y0 as f32,
                    w: r.width() as f32,
                    h: r.height() as f32,
                },
                SourcePaint::Image,
            );
        }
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
            drawn: None,
            letters: Vec::new(),
            unknown: 0,
            only_marks: false,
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
        if !self.without.is_empty() {
            let r = run_bounds(props.transform, glyphs).0;
            let (x, y) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
            if self.without.iter().any(|area| area.contains(x, y)) {
                return;
            }
        }
        let colour = self.solid(&props);
        self.style = run_style(&glyphs[0], colour);
        let [a, b, ..] = (props.transform * glyphs[0].transform()).as_coeffs();
        let length = a.hypot(b);
        self.turn = if length.is_normal() {
            [(a / length) as f32, (b / length) as f32]
        } else {
            [1.0, 0.0]
        };
        if !matches!(mode, DrawMode::Invisible) {
            if let Some(rgb) = colour {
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
            // A raised vowel mark can be drawn before its letter: the letter
            // says which line the text is on.
            let marks = glyphs.iter().all(|g| is_mark_glyph(g));
            if marks && frame.bounds.is_some() && !frame.only_marks {
                return;
            }
            let previous = frame.bounds.filter(|_| marks || !frame.only_marks);
            if previous.is_none() {
                frame.drawn = None;
            }
            let letters = glyphs.iter().map(|g| {
                let place = props.transform * g.transform();
                let [_, _, c, d, _, _] = place.as_coeffs();
                let size = ((c.hypot(d) * 1000.0) as f32).clamp(4.0, 240.0);
                let at = place * Point::ZERO;
                let width = glyph_advance_pt(g, place).unwrap_or(size * 0.55);
                ([at.x as f32, at.y as f32], width, size)
            });
            over::Drawn::add(&mut frame.drawn, self.turn, letters);
            // What is drawn is kept as well: the file can say that it reads otherwise.
            self.run_seq = self.run_seq.saturating_add(1);
            let hides = frame.replacement.as_deref().is_some_and(|said| said.trim().is_empty());
            let mut two_byte = None;
            for g in glyphs {
                let text = match g.as_unicode() {
                    said if over::is_unknown(said.as_ref()) => {
                        let is_letter = !hides
                            || !is_blank(g, *two_byte.get_or_insert_with(|| has_two_byte_font(g)));
                        frame.unknown += usize::from(is_letter);
                        continue;
                    }
                    Some(BfString::Char(ch)) => normalize_extracted_piece(ch.encode_utf8(&mut [0; 4])),
                    Some(BfString::String(s)) => normalize_extracted_piece(&s),
                    None => continue,
                };
                if text.is_empty() {
                    continue;
                }
                if self.kept >= self.limits.max_page_glyphs {
                    self.unread = true;
                    break;
                }
                self.kept += 1;
                let place = props.transform * g.transform();
                let [_, _, c, d, _, _] = place.as_coeffs();
                let size = ((c.hypot(d) * 1000.0) as f32).clamp(4.0, 240.0);
                let at = place * Point::ZERO;
                frame.letters.push(RawCluster {
                    rect: Rect {
                        x: at.x as f32,
                        y: (at.y as f32 - size * 0.85).max(0.0),
                        w: glyph_advance_pt(g, place).unwrap_or(size * 0.55).max(0.0),
                        h: size * 1.15,
                    },
                    baseline_y: at.y as f32,
                    font_size: size,
                    char_space: 0.0,
                    stream_idx: 0,
                    run_id: self.run_seq,
                    is_mark: is_pure_combining_mark(&text),
                    text,
                    is_actual_text: false,
                    in_reversed_chars: self.reversed_chars_depth > 0,
                    style: self.style,
                    turn: self.turn,
                    piece: 0,
                    place: None,
                });
            }
            frame.only_marks = marks;
            frame.bounds = Some(match previous {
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
        // All the letters of a run have the same font.
        let mut two_byte = None;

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

            // Nobody misses a letter that a cropped page hides.
            let seen = rect.x < self.paper.0
                && rect.x + rect.w > 0.0
                && rect.y < self.paper.1
                && baseline_y + font_size * 0.3 > 0.0;
            let known = glyph.as_unicode();
            if matches!(known, None | Some(BfString::Char('\0' | '\u{FFFD}'))) {
                let two_byte = *two_byte.get_or_insert_with(|| has_two_byte_font(glyph));
                let unknown = seen && !is_blank(glyph, two_byte);
                self.unknown_letters |= unknown;
                if unknown {
                    let new = over::Drawing::new([x, baseline_y], self.turn, est_w, None);
                    self.unread |= new.is_part_of_a_word(self.last.as_ref(), font_size);
                    self.last = Some(new);
                }
            } else {
                // `None` for a sign that only this font knows.
                let is_own = over::is_unknown(known.as_ref())
                    && !is_blank(glyph, *two_byte.get_or_insert_with(|| has_two_byte_font(glyph)));
                let is_letter = (!is_own).then(|| match &known {
                    Some(BfString::Char(ch)) => ch.is_alphanumeric(),
                    Some(BfString::String(s)) => s.chars().any(char::is_alphanumeric),
                    None => false,
                });
                let new = over::Drawing::new([x, baseline_y], self.turn, est_w, is_letter);
                self.unread |= seen && new.is_part_of_a_word(self.last.as_ref(), font_size);
                self.last = Some(new);
            }
            match known {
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
                    // Most fonts with one byte for each letter keep to ASCII. With two bytes the
                    // code is often only the letter's place in the font.
                    let code = glyph.char_code();
                    if two_byte == Some(false) && (0x20..=0x7E).contains(&code) {
                        if let Some(ch) = char::from_u32(code) {
                            self.guessed_letters |= seen && !is_blank(glyph, false);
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

/// Whether the font can have more than one byte for each letter (`/Type0`).
///
/// The font library knows this, but says it only when asked to describe a letter.
fn has_two_byte_font(glyph: &Glyph<'_>) -> bool {
    /// Keeps the start of a description. The rest can be the whole font.
    struct Start(String);
    impl fmt::Write for Start {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.0.push_str(s);
            let named = ["font: Type0", "font: Type1", "font: TrueType"];
            let done = self.0.len() > 256 || named.iter().any(|kind| self.0.contains(kind));
            if done { Err(fmt::Error) } else { Ok(()) }
        }
    }
    let Glyph::Outline(glyph) = glyph else {
        return false;
    };
    let mut start = Start(String::new());
    let _ = fmt::Write::write_fmt(&mut start, format_args!("{glyph:?}"));
    !start.0.contains("font: Type1") && !start.0.contains("font: TrueType")
}

/// Whether nobody misses this letter, because it shows nothing: a space or the end of a line.
fn is_blank(glyph: &Glyph<'_>, two_byte: bool) -> bool {
    let Glyph::Outline(outline) = glyph else {
        return false;
    };
    let space = !two_byte && matches!(glyph.char_code(), 0x09 | 0x0A | 0x0D | 0x20);
    // A letter that is missing from the font shows nothing either, but it was meant to be read. So
    // was one in a two-byte font that is not in the file: the font that stands in for it has other
    // letters in other places.
    if two_byte && outline.font_data().is_none_or(|font| is_stand_in(&font.data)) {
        return false;
    }
    (space || outline.glyph_id() != GlyphId::NOTDEF) && outline.outline().elements().is_empty()
}

/// Whether this is one of the fonts that are used in place of a font that is not in the file.
fn is_stand_in(font: &FontData) -> bool {
    use StandardFont::*;
    let fonts = [
        Helvetica,
        HelveticaBold,
        HelveticaOblique,
        HelveticaBoldOblique,
        Courier,
        CourierBold,
        CourierOblique,
        CourierBoldOblique,
        TimesRoman,
        TimesBold,
        TimesItalic,
        TimesBoldItalic,
        ZapfDingBats,
        Symbol,
    ];
    let font: &[u8] = (**font).as_ref();
    fonts.iter().any(|stand_in| {
        let (data, _) = stand_in.get_font_data();
        (*data).as_ref() == font
    })
}

fn is_mark_glyph(glyph: &Glyph<'_>) -> bool {
    match glyph.as_unicode() {
        Some(BfString::Char(ch)) => {
            is_pure_combining_mark(&normalize_extracted_piece(ch.encode_utf8(&mut [0; 4])))
        }
        Some(BfString::String(s)) => is_pure_combining_mark(&normalize_extracted_piece(&s)),
        None => false,
    }
}

/// A number that differs between two fonts or two colours.
fn run_style(glyph: &Glyph<'_>, colour: Option<[u8; 3]>) -> u64 {
    let font = match glyph {
        Glyph::Outline(glyph) => {
            let key = glyph.identifier().font_key();
            (key as u64) ^ ((key >> 64) as u64)
        }
        Glyph::Type3(_) => 0,
    };
    let colour = colour.map_or(u64::MAX, |[r, g, b]| u64::from(u32::from_be_bytes([0, r, g, b])));
    font.rotate_left(17) ^ colour.wrapping_mul(0x9e3779b185ebca87)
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
    /// The line starts with a Latin label such as "Report:".
    latin_label: bool,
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
        // A line that starts with "Contact:" reads from the left, and a mostly
        // Arabic one from the right, wherever they are placed.
        if meta.latin_label || meta.rtl_strong > meta.ltr_strong {
            line_dirs.push(!meta.latin_label);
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
                run_id: 1, is_mark: false, is_actual_text: false, in_reversed_chars: false, style: 0,
                turn: [1., 0.], piece: 0, place: None,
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
                    latin_label: false,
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
                latin_label: false,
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
