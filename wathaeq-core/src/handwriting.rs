// SPDX-License-Identifier: MPL-2.0
//! One line of handwriting as filled shapes. Handwriting fonts join Arabic letters with rules
//! that only a full text shaper knows, and shapes need no font in the file.

use crate::error::{Error, Result};
use harfrust::{Direction, ShaperData, UnicodeBuffer};
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::{FontRef, GlyphId, MetadataProvider};
use std::fmt::Write;
use unicode_bidi::BidiInfo;

/// Path operators to fill, and the box they cover: left, bottom, right, top.
pub(crate) struct Line {
    pub(crate) path: String,
    pub(crate) bounds: [f32; 4],
}

struct Pen {
    path: String,
    bounds: Option<[f32; 4]>,
    /// Where the letter stands.
    origin: (f32, f32),
    scale: f32,
    last: (f32, f32),
}

impl Pen {
    fn put(&mut self, op: &str, points: &[(f32, f32)]) {
        for &(x, y) in points {
            let (px, py) = (
                (self.origin.0 + x) * self.scale,
                (self.origin.1 + y) * self.scale,
            );
            let _ = write!(self.path, "{px:.3} {py:.3} ");
            let [x0, y0, x1, y1] = self.bounds.unwrap_or([px, py, px, py]);
            self.bounds = Some([x0.min(px), y0.min(py), x1.max(px), y1.max(py)]);
            self.last = (x, y);
        }
        self.path.push_str(op);
        self.path.push('\n');
    }
}

impl OutlinePen for Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.put("m", &[(x, y)]);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.put("l", &[(x, y)]);
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let toward = |p: (f32, f32)| (p.0 + (cx - p.0) * 2.0 / 3.0, p.1 + (cy - p.1) * 2.0 / 3.0);
        self.put("c", &[toward(self.last), toward((x, y)), (x, y)]);
    }

    fn curve_to(&mut self, ax: f32, ay: f32, bx: f32, by: f32, x: f32, y: f32) {
        self.put("c", &[(ax, ay), (bx, by), (x, y)]);
    }

    fn close(&mut self) {
        self.put("h", &[]);
    }
}

fn unusable() -> Error {
    Error::InvalidPdf("the handwriting font cannot be used".into())
}

/// Write `text` on one line, `size` units high. Fails when the font lacks a letter or
/// nothing can be seen.
pub(crate) fn write_line(font: &[u8], text: &str, size: f32) -> Result<Line> {
    write_letters(font, text, size, &mut None)
}

/// The first letter of `text` that `font` does not have.
pub(crate) fn lacks(font: &[u8], text: &str) -> Option<char> {
    let mut missing = None;
    let _ = write_letters(font, text, 1.0, &mut missing);
    missing
}

fn write_letters(
    font: &[u8],
    text: &str,
    size: f32,
    missing: &mut Option<char>,
) -> Result<Line> {
    let face = FontRef::new(font).map_err(|_| unusable())?;
    let data = ShaperData::new(&face);
    let shaper = data.shaper(&face).build();
    let outlines = face.outline_glyphs();
    let mut pen = Pen {
        path: String::new(),
        bounds: None,
        origin: (0.0, 0.0),
        scale: size / shaper.units_per_em().max(1) as f32,
        last: (0.0, 0.0),
    };
    let mut at = 0.0;
    let bidi = BidiInfo::new(text, None);
    for paragraph in &bidi.paragraphs {
        let (levels, runs) = bidi.visual_runs(paragraph, paragraph.range.clone());
        for run in runs {
            let mut buffer = UnicodeBuffer::new();
            buffer.push_str(&text[run.clone()]);
            buffer.set_direction(if levels[run.start].is_rtl() {
                Direction::RightToLeft
            } else {
                Direction::LeftToRight
            });
            buffer.guess_segment_properties();
            let shaped = shaper.shape(buffer, Default::default());
            for (info, pos) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()) {
                if info.glyph_id == 0 {
                    let at = run.start + info.cluster as usize;
                    *missing = text.get(at..).and_then(|rest| rest.chars().next());
                    return Err(Error::InvalidPdf("the font lacks a letter".into()));
                }
                pen.origin = (at + pos.x_offset as f32, pos.y_offset as f32);
                if let Some(letter) = outlines.get(GlyphId::new(info.glyph_id)) {
                    letter
                        .draw(
                            DrawSettings::unhinted(Size::unscaled(), LocationRef::default()),
                            &mut pen,
                        )
                        .map_err(|_| unusable())?;
                }
                at += pos.x_advance as f32;
            }
        }
    }
    match pen.bounds {
        Some(bounds) if bounds[2] > bounds[0] && bounds[3] > bounds[1] => Ok(Line {
            path: pen.path,
            bounds,
        }),
        _ => Err(Error::InvalidPdf("the signature is empty".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HAND: &[u8] = include_bytes!("../../wathaeq-slint/assets/fonts/ArefRuqaa-Regular.ttf");

    fn width(text: &str) -> f32 {
        let [x0, _, x1, _] = write_line(HAND, text, 100.0).unwrap().bounds;
        x1 - x0
    }

    #[test]
    fn arabic_letters_join() {
        for (joined, apart) in [
            ("سا", "س\u{200c}ا"),
            ("حد", "ح\u{200c}د"),
            ("محمد", "م\u{200c}ح\u{200c}م\u{200c}د"),
        ] {
            assert!(width(joined) < width(apart), "{joined} is joined");
        }
    }

    #[test]
    fn a_line_with_both_directions_has_every_letter() {
        let both = write_line(HAND, "Sara سارة", 100.0).unwrap();
        let curves = |line: &Line| line.path.matches("h\n").count();
        let alone = ["Sara", "سارة"].map(|t| curves(&write_line(HAND, t, 100.0).unwrap()));
        assert_eq!(curves(&both), alone[0] + alone[1]);
        assert!(write_line(HAND, "署", 100.0).is_err());
        assert!(write_line(HAND, "  ", 100.0).is_err());
        assert_eq!(lacks(HAND, "Sara سارة"), None);
        assert_eq!(lacks(HAND, "سارة Yağmur"), Some('ğ'));
        assert!(write_line(b"not a font", "a", 100.0).is_err());
    }
}
