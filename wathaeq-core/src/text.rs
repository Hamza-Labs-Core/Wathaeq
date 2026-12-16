// SPDX-License-Identifier: MPL-2.0
//! Bounded logical text extraction, Arabic presentation-form normalization,
//! hit testing, and selection highlight rectangles.

use crate::document::Rect;
use crate::limits::Limits;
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
use std::ops::Range;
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
#[derive(Debug, Clone, Default)]
pub struct PageText {
    /// Logical UTF-8 text of the page.
    pub text: String,
    /// Per-glyph boxes aligned to byte ranges in `text`.
    pub glyphs: Vec<GlyphBox>,
    /// True if extraction hit `Limits::max_page_text_bytes` or `Limits::max_page_glyphs`.
    pub truncated: bool,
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
        let (byte, cx) = if x <= mid {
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
        // Merge adjacent glyphs on the same visual line into clean highlight boxes.
        raw.sort_by(|a, b| {
            a.y.total_cmp(&b.y)
                .then_with(|| a.x.total_cmp(&b.x))
        });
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

/// Extract text and glyph geometry from a single `hayro_syntax::page::Page` under `Limits`.
#[tracing::instrument(level = "debug", skip(page), fields(max_bytes = limits.max_page_text_bytes))]
pub(crate) fn extract_page_text(page: &Page<'_>, limits: Limits) -> PageText {
    let (w, h) = page.render_dimensions();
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
        out: PageText::default(),
        limits,
        last_baseline_y: None,
        last_right_x: None,
        last_font_size: 12.0,
        actual_text_stack: Vec::new(),
    };

    interpret_page(page, &mut ctx, &mut device);
    device.out
}

struct ActualTextFrame {
    replacement: Option<String>,
    emitted: bool,
}

struct TextExtractorDevice {
    out: PageText,
    limits: Limits,
    last_baseline_y: Option<f32>,
    last_right_x: Option<f32>,
    last_font_size: f32,
    actual_text_stack: Vec<ActualTextFrame>,
}

impl TextExtractorDevice {
    fn push_piece(&mut self, piece: &str, rect: Rect, baseline_y: f32, font_size: f32) {
        if self.out.truncated {
            return;
        }
        if self.out.glyphs.len() >= self.limits.max_page_glyphs
            || self.out.text.len() + piece.len() > self.limits.max_page_text_bytes
        {
            self.out.truncated = true;
            return;
        }

        // Insert synthetic line break or word space when geometry jumps between runs.
        if let (Some(prev_y), Some(prev_r)) = (self.last_baseline_y, self.last_right_x) {
            let line_jump = (baseline_y - prev_y).abs() > self.last_font_size.max(font_size) * 0.55;
            if line_jump {
                if !self.out.text.ends_with('\n') && !self.out.text.is_empty() {
                    self.out.text.push('\n');
                }
            } else {
                let gap = (rect.x - prev_r).abs();
                let space_threshold = font_size * 0.25;
                if gap > space_threshold
                    && !self.out.text.ends_with(char::is_whitespace)
                    && !piece.starts_with(char::is_whitespace)
                {
                    self.out.text.push(' ');
                }
            }
        }

        let normalized = normalize_extracted_piece(piece);
        if normalized.is_empty() {
            return;
        }
        if self.out.text.len() + normalized.len() > self.limits.max_page_text_bytes {
            self.out.truncated = true;
            return;
        }

        let byte_start = self.out.text.len();
        self.out.text.push_str(&normalized);
        let byte_end = self.out.text.len();
        self.out.glyphs.push(GlyphBox {
            byte_start,
            byte_end,
            rect,
        });
        self.last_baseline_y = Some(baseline_y);
        self.last_right_x = Some(rect.x + rect.w);
        self.last_font_size = font_size;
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

impl Device<'_> for TextExtractorDevice {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {}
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
    fn draw_image(&mut self, _: Image<'_, '_>, _: ImageDrawProps<'_>) {}

    fn begin_marked_content(&mut self, _tag: &[u8], properties: Option<&Dict<'_>>) {
        let replacement = properties
            .and_then(|d| d.get::<PdfString<'_>>(b"ActualText"))
            .map(|s| crate::security::decode_pdf_string(s.as_bytes()));
        self.actual_text_stack.push(ActualTextFrame {
            replacement,
            emitted: false,
        });
    }

    fn end_marked_content(&mut self) {
        self.actual_text_stack.pop();
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, '_>,
        props: DrawProps<'_>,
        _: &DrawMode,
    ) {
        if self.out.truncated {
            return;
        }
        let glyphs = glyph_run.glyphs();
        if glyphs.is_empty() {
            return;
        }

        // If an enclosing marked-content sequence supplied /ActualText, emit it once
        // using the combined run bounding box.
        if let Some(frame) = self
            .actual_text_stack
            .iter_mut()
            .rev()
            .find(|f| f.replacement.is_some())
        {
            if frame.emitted {
                return;
            }
            if let Some(replacement) = frame.replacement.clone() {
                frame.emitted = true;
                let (rect, baseline_y, font_size) = run_bounds(props.transform, glyphs);
                self.push_piece(&replacement, rect, baseline_y, font_size);
                return;
            }
        }

        for (idx, glyph) in glyphs.iter().enumerate() {
            let transform = props.transform * glyph.transform();
            let [a, b, c, d, _, _] = transform.as_coeffs();
            // `hayro-interpret` scales `glyph.transform()` by `1 / UNITS_PER_EM` (1 / 1000).
            const UNITS_PER_EM: f64 = 1000.0;
            let font_size = (((c * c + d * d).sqrt() * UNITS_PER_EM) as f32)
                .max(((a * a + b * b).sqrt() * UNITS_PER_EM) as f32)
                .clamp(4.0, 240.0);
            let origin = transform * Point::ZERO;
            let next_x = glyphs.get(idx + 1).map(|next| {
                let nt = props.transform * next.transform();
                (nt * Point::ZERO).x as f32
            });
            let x = origin.x as f32;
            let baseline_y = origin.y as f32;
            let est_w = match next_x {
                Some(nx) if (nx - x).abs() > 0.5 && (nx - x).abs() < font_size * 2.2 => {
                    (nx - x).abs()
                }
                _ => font_size * 0.55,
            };
            let rect = Rect {
                x: if let Some(nx) = next_x {
                    if nx < x && (x - nx) < font_size * 2.2 {
                        nx
                    } else {
                        x
                    }
                } else {
                    x
                },
                y: (baseline_y - font_size * 0.85).max(0.0),
                w: est_w.max(1.0),
                h: (font_size * 1.15).max(4.0),
            };

            match glyph.as_unicode() {
                Some(BfString::Char(ch)) => {
                    let mut buf = [0u8; 4];
                    let s = ch.encode_utf8(&mut buf);
                    self.push_piece(s, rect, baseline_y, font_size);
                }
                Some(BfString::String(s)) => {
                    self.push_piece(&s, rect, baseline_y, font_size);
                }
                None => {
                    let code = glyph.char_code();
                    if (0x20..=0x7E).contains(&code) {
                        if let Some(ch) = char::from_u32(code) {
                            let mut buf = [0u8; 4];
                            let s = ch.encode_utf8(&mut buf);
                            self.push_piece(s, rect, baseline_y, font_size);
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
                w: 0.0,
                h: 0.0,
            },
            0.0,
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
