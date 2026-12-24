// SPDX-License-Identifier: MPL-2.0
//! How high a mark over words has to be, so that no tail and no vowel sign looks out of it.
//!
//! A letter goes as a whole when any of it is in a mark, so the height only changes what is seen,
//! as long as a higher mark never reaches what belongs to the lines beside it.

use super::content::{overlap, place_of, Ink, Place};
use crate::document::{Document, Rect};
use crate::preflight::preflight_page;
use hayro_interpret::font::GlyphRun;
use hayro_interpret::kurbo::{Affine, BezPath, Point, Rect as Area};
use hayro_interpret::{
    interpret_page, BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image,
    ImageDrawProps, InterpreterCache, InterpreterSettings, SoftMask, TransformExt,
};
use hayro_syntax::object::{Array, Dict};

/// So much stays free between a mark and what is beside it, in points.
const FREE: f64 = 0.05;

struct Letter {
    place: Place,
    /// Where it stands.
    at: Point,
    /// Its line runs across the page.
    level: bool,
}

/// What a page shows, as it is seen.
#[derive(Default)]
struct Page {
    letters: Vec<Letter>,
    /// Lines, shapes and pictures.
    drawings: Vec<Area>,
    /// Comments, links and fields.
    notes: Vec<Area>,
}

impl<'a> Device<'a> for Page {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        for glyph in run.glyphs() {
            let place = props.transform * glyph.transform();
            let [a, b, ..] = place.as_coeffs();
            self.letters.push(Letter {
                place: place_of(glyph, props.transform, &props.paint),
                at: place * Point::ZERO,
                level: b.abs() <= a.abs() * 0.01,
            });
        }
    }
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, mode: &DrawMode) {
        let mut ink = Ink::default();
        ink.draw_path(path, props, mode);
        self.drawings.extend(ink.0);
    }
    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        let mut ink = Ink::default();
        ink.draw_image(image, props);
        self.drawings.extend(ink.0);
    }
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

impl Page {
    /// `None` when there is too much on the page.
    fn of(doc: &Document, page: usize) -> Option<Self> {
        let raw = doc.raw_pdf().pages().get(page)?;
        let report = preflight_page(raw, doc.limits(), None).ok()?;
        if report.has_text_violation() {
            return None;
        }
        let turn: Affine = raw.initial_transform(true).to_kurbo();
        let far = 1e7;
        let cache = InterpreterCache::new();
        let mut context = Context::new(
            turn,
            Area::new(-far, -far, far, far),
            &cache,
            raw.xref(),
            InterpreterSettings::default(),
        );
        let mut found = Self::default();
        interpret_page(raw, &mut context, &mut found);
        let notes = raw.raw().get::<Array<'_>>(b"Annots");
        for note in notes.iter().flat_map(|n| n.iter::<Dict<'_>>()) {
            let Some(place) = note.get::<Array<'_>>(b"Rect") else {
                continue;
            };
            let sides: Vec<f64> = place.iter::<f64>().take(4).collect();
            if let [a, b, c, d] = sides[..] {
                let place = Area::from_points((a, b), (c, d));
                found.notes.push(turn.transform_rect_bbox(place));
            }
        }
        Some(found)
    }

    /// The mark over a line of words that reaches as high and as low as they do. `core` is the
    /// least of it, which touches all of them.
    fn mark(&self, line: Area, core: Area) -> Option<Area> {
        let is_own = |l: &Letter| {
            let middle = l.place.cell.center().x;
            (core.x0..=core.x1).contains(&middle) && (core.y0..=core.y1).contains(&l.at.y)
        };
        let mut ink = core;
        let mut is_empty = true;
        let mut near = Beside::default();
        for letter in &self.letters {
            if is_own(letter) {
                if !letter.level {
                    return None;
                }
                is_empty = false;
                ink = ink.union(letter.place.ink.unwrap_or(letter.place.cell));
            } else if !letter.place.is_hit(&[core]) {
                near.add(core, letter.place.cell);
                if let Some(r) = letter.place.ink {
                    near.add(core, r);
                }
            }
        }
        if is_empty {
            return None;
        }
        self.notes.iter().for_each(|r| near.add(core, *r));
        let mut lines = near;
        self.drawings.iter().for_each(|r| lines.add(core, *r));

        // The letters themselves may cross a line below them. The room around them may not.
        let most = line.height();
        let top = (ink.y0.max(line.y0 - most).max(near.top)).min(line.y0.max(lines.top));
        let end = (ink.y1.min(line.y1 + most).min(near.end)).max(line.y1.min(lines.end));
        Some(Area::new(
            core.x0,
            top.min(core.y0),
            core.x1,
            end.max(core.y1),
        ))
    }
}

/// How far up and down there is nothing else.
#[derive(Clone, Copy)]
struct Beside {
    top: f64,
    end: f64,
}

impl Default for Beside {
    fn default() -> Self {
        Self {
            top: f64::MIN,
            end: f64::MAX,
        }
    }
}

impl Beside {
    fn add(&mut self, core: Area, other: Area) {
        // Beside it, or in it anyway.
        let column = Area::new(core.x0, other.y0, core.x1, other.y1);
        if !overlap(&other, &column) || overlap(&other, &core) {
            return;
        }
        if other.center().y < core.center().y {
            self.top = self.top.max(other.y1 + FREE);
        } else {
            self.end = self.end.min(other.y0 - FREE);
        }
    }
}

/// A bit less than each whole line, which still touches each of its letters: lines that are set
/// close reach into each other.
pub fn text_strips(doc: &Document, page: usize, lines: &[Rect]) -> Vec<Rect> {
    let across = doc
        .page_info(page)
        .is_ok_and(|info| matches!(info.rotation % 360, 0 | 180));
    let strip = |r: &Rect| {
        let less = if across { r.w.min(r.h) * 0.12 } else { 0.0 };
        Rect {
            y: r.y + less,
            h: r.h - 2.0 * less,
            ..*r
        }
    };
    lines.iter().map(strip).collect()
}

/// The marks to black out some lines of words, from
/// [`selection_rects`](crate::PageText::selection_rects). Each is as high as the letters, with
/// their tails and signs, and ends before the lines beside it.
pub fn text_marks(doc: &Document, page: usize, lines: &[Rect]) -> Vec<Rect> {
    let strips = text_strips(doc, page, lines);
    let Some(shown) = Some(lines)
        .filter(|l| !l.is_empty())
        .and_then(|_| Page::of(doc, page))
    else {
        return strips;
    };
    let area = |r: &Rect| {
        let (x, y) = (f64::from(r.x), f64::from(r.y));
        Area::new(x, y, x + f64::from(r.w), y + f64::from(r.h))
    };
    let marks = lines.iter().zip(&strips).map(|(line, strip)| {
        let Some(mark) = shown.mark(area(line), area(strip)) else {
            return *strip;
        };
        Rect {
            y: mark.y0 as f32,
            h: mark.height() as f32,
            ..*strip
        }
    });
    marks.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Limits;

    #[test]
    fn a_mark_covers_the_tails_and_signs_of_its_words() {
        for (lang, words) in [
            ("en", ["deposit", "signing", "Equipment"]),
            ("ar", ["توريد", "العيّنة", "المورّد"]),
        ] {
            let path = format!(
                "{}/../docs/samples/agreement-{lang}.pdf",
                env!("CARGO_MANIFEST_DIR")
            );
            let bytes = std::fs::read(path).unwrap();
            let doc = Document::open(bytes, Limits::standalone()).unwrap();
            let text = doc.page_text(0).unwrap();
            let shown = Page::of(&doc, 0).unwrap();
            let mut seen = 0;
            for word in words {
                for (start, _) in text.text.match_indices(word) {
                    let lines = text.selection_rects(start..start + word.len());
                    let strips = text_strips(&doc, 0, &lines);
                    for (mark, strip) in text_marks(&doc, 0, &lines).iter().zip(strips) {
                        let (top, end) = (f64::from(mark.y), f64::from(mark.y + mark.h));
                        assert!(mark.y <= strip.y && mark.y + mark.h >= strip.y + strip.h - 0.01);
                        assert_eq!((mark.x, mark.w), (strip.x, strip.w));
                        let (x0, x1) = (f64::from(mark.x), f64::from(mark.x + mark.w));
                        for l in &shown.letters {
                            let x = l.place.cell.center().x;
                            let ink = l.place.ink.filter(|i| i.width() > 0.0);
                            if let Some(ink) = ink.filter(|_| {
                                x > x0 && x < x1 && l.at.y > f64::from(strip.y) && l.at.y < end
                            }) {
                                seen += 1;
                                assert!(ink.y0 >= top - 0.01 && ink.y1 <= end + 0.01, "{word}");
                            }
                        }
                    }
                }
            }
            assert!(seen >= 5, "{lang}: {seen}");
        }
    }
}
