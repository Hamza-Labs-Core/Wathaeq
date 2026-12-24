// SPDX-License-Identifier: MPL-2.0
//! Whether two versions of a page look the same: everything that is drawn for one has to be drawn
//! for the other, in the same order. What is on a layer that is off is never drawn, so taking it
//! out of the file must not change any of this.

use crate::document::Document;
use hayro_interpret::font::{Glyph, GlyphRun};
use hayro_interpret::kurbo::{Affine, BezPath, PathEl, Point, Rect};
use hayro_interpret::pattern::Pattern;
use hayro_interpret::{
    interpret_page, BlendMode, CacheKey, ClipPath, Context, Device, DrawMode, DrawProps, FillRule,
    Image, ImageDrawProps, InterpreterCache, InterpreterSettings, Paint, SoftMask,
};
use std::collections::HashSet;

/// More than this on one page is not compared.
const MOST: usize = 16_000_000;

/// What is drawn: what it is, and where.
#[derive(Default)]
struct Calls {
    what: Vec<u64>,
    at: Vec<f32>,
    /// Places of letters, which may move a little.
    near: Vec<f32>,
    /// What was noted before each frame or group that is open, and after it.
    open: Vec<([usize; 3], usize)>,
    /// Patterns, masks and letters that were looked into.
    seen: HashSet<u128>,
    full: bool,
    /// Numbers of objects, and how fine pictures are, do not matter.
    loose: bool,
    /// Some pictures are too heavy to be read, so none is.
    unread: bool,
}

const PATH: u64 = 1;
const LETTER: u64 = 2;
const PICTURE: u64 = 3;
const CLIP: u64 = 4;
const GROUP: u64 = 5;
const END: u64 = 6;
const COLOUR: u64 = 7;
const SHADING: u64 = 8;
const TILES: u64 = 9;
const MASK: u64 = 10;

impl Calls {
    fn sizes(&self) -> [usize; 3] {
        [self.what.len(), self.at.len(), self.near.len()]
    }

    fn note(&mut self, what: u64, about: u64) {
        self.full |= self.sizes().iter().sum::<usize>() > MOST;
        if !self.full {
            self.what.extend([what, about]);
        }
    }

    fn points(&mut self, points: impl IntoIterator<Item = Point>) {
        for p in points {
            self.at.extend([p.x as f32, p.y as f32]);
        }
    }

    fn path(&mut self, path: &BezPath, place: Affine) {
        for el in path.elements() {
            if self.full {
                return;
            }
            let (kind, points) = match *el {
                PathEl::MoveTo(a) => (1, vec![a]),
                PathEl::LineTo(a) => (2, vec![a]),
                PathEl::QuadTo(a, b) => (3, vec![a, b]),
                PathEl::CurveTo(a, b, c) => (4, vec![a, b, c]),
                PathEl::ClosePath => (5, vec![]),
            };
            self.note(PATH, kind);
            self.points(points.into_iter().map(|p| place * p));
        }
    }

    /// Where the corners of something with this size are.
    fn corners(&mut self, place: Affine, w: f64, h: f64) {
        let corners = [(0.0, 0.0), (w, 0.0), (0.0, h)];
        self.points(corners.map(|p| place * Point::from(p)));
    }

    fn mode(&mut self, mode: &DrawMode, place: Affine) {
        let rule = |r: &FillRule| 1 + u64::from(*r == FillRule::EvenOdd);
        let (fill, line) = match mode {
            DrawMode::Fill(r) => (rule(r), None),
            DrawMode::Stroke(s) => (0, Some(s)),
            DrawMode::FillAndStroke(r, s) => (rule(r), Some(s)),
            DrawMode::Invisible => (3, None),
        };
        self.note(fill, u64::from(line.is_some()));
        if let Some(line) = line {
            let ends = format!("{:?} {:?}", line.line_cap, line.line_join);
            self.note(line.dash_array.len() as u64, short(ends.as_bytes()));
            let scale = place.determinant().abs().sqrt() as f32;
            self.at.push(line.miter_limit);
            for length in line
                .dash_array
                .iter()
                .chain([&line.line_width, &line.dash_offset])
            {
                self.at.push(length * scale);
            }
        }
    }

    fn paint(&mut self, paint: &Paint<'_>) {
        match paint {
            Paint::Color(c) => {
                self.note(COLOUR, u32::from_be_bytes(c.to_rgba().to_rgba8()).into());
            }
            Paint::Pattern(p) => match &**p {
                Pattern::Shading(p) => {
                    // The key is made from the numbers of objects too.
                    let key = p.shading.cache_key() as u64;
                    self.note(SHADING, if self.loose { 0 } else { key });
                    self.at.push(p.opacity);
                    self.corners(p.matrix, 100.0, 100.0);
                }
                Pattern::Tiling(p) => {
                    self.note(TILES, 0);
                    self.at.extend([p.opacity, p.x_step, p.y_step]);
                    self.corners(p.matrix, 100.0, 100.0);
                }
            },
        }
    }

    /// What a pattern and a mask draw themselves.
    fn inside<'a>(&mut self, paint: Option<&Paint<'a>>, mask: Option<&SoftMask<'a>>) {
        if let Some(Paint::Pattern(p)) = paint {
            if let Pattern::Tiling(tiles) = &**p {
                if !self.full && self.seen.insert(p.cache_key()) {
                    tiles.interpret(self, Affine::IDENTITY);
                }
            }
        }
        if let Some(mask) = mask {
            self.note(MASK, 0);
            if !self.full && self.seen.insert(mask.cache_key()) {
                mask.interpret(self);
            }
        }
    }

    fn begin(&mut self, before: [usize; 3]) {
        self.open.push((before, self.what.len()));
    }

    /// One that nothing was drawn in does nothing.
    fn end(&mut self) {
        match self.open.pop() {
            Some(([what, at, near], after)) if after == self.what.len() => {
                self.what.truncate(what);
                self.at.truncate(at);
                self.near.truncate(near);
            }
            _ => self.note(END, 0),
        }
    }

    fn is_like(&self, other: &Self) -> bool {
        let like = |a: &[f32], b: &[f32], most: f32| {
            let mut pairs = a.iter().zip(b);
            a.len() == b.len()
                && pairs.all(|(a, b)| {
                    a.to_bits() == b.to_bits() || (a - b).abs() <= most + a.abs() * 1e-5
                })
        };
        self.what == other.what
            && like(&self.at, &other.at, 0.05)
            && like(&self.near, &other.near, 0.6)
    }
}

/// A number for some bytes that is the same in both versions.
fn short(bytes: &[u8]) -> u64 {
    let step = |n: u64, b: &u8| (n ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, step)
}

impl<'a> Device<'a> for Calls {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, mode: &DrawMode) {
        self.note(PATH, props.blend_mode as u64);
        self.mode(mode, props.transform);
        self.paint(&props.paint);
        self.path(path, props.transform);
        self.inside(Some(&props.paint), props.soft_mask.as_ref());
    }

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, mode: &DrawMode) {
        for glyph in run.glyphs() {
            self.note(LETTER, glyph.char_code().into());
            self.note(LETTER, props.blend_mode as u64);
            self.mode(mode, props.transform);
            self.paint(&props.paint);
            let place = props.transform * glyph.transform();
            for (x, y) in [(0.0, 0.0), (1000.0, 0.0), (0.0, 1000.0)] {
                let p = place * Point::new(x, y);
                self.near.extend([p.x as f32, p.y as f32]);
            }
            if let Glyph::Type3(g) = &**glyph {
                if !self.full && self.seen.insert(g.cache_key()) {
                    g.interpret(self, Affine::IDENTITY, Affine::IDENTITY, &props.paint);
                }
            }
        }
        self.inside(Some(&props.paint), props.soft_mask.as_ref());
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        let (stream, paint) = match &image {
            Image::Stencil(s) => {
                let mut paint = None;
                if !self.unread {
                    // The smallest size: only the colour matters.
                    s.with_stencil(|_, p| paint = Some(p.clone()), Some((1, 1)));
                }
                (s.stream(), paint)
            }
            Image::Raster(r) => (r.stream(), None),
        };
        // One that is written in the page has no number.
        let id = stream.dict().obj_id().map_or(0, |id| id.obj_number);
        self.note(PICTURE, if self.loose { 0 } else { id as u64 });
        self.note(props.blend_mode as u64, u64::from(paint.is_some()));
        let (w, h) = (image.width(), image.height());
        if !self.loose {
            self.note(w.into(), h.into());
        }
        self.corners(props.transform, w.into(), h.into());
        if let Some(paint) = &paint {
            self.paint(paint);
        }
        self.inside(paint.as_ref(), props.soft_mask.as_ref());
    }

    fn push_clip_path(&mut self, clip: &ClipPath) {
        let before = self.sizes();
        self.note(CLIP, u64::from(clip.fill == FillRule::EvenOdd));
        self.path(&clip.path, Affine::IDENTITY);
        self.begin(before);
    }

    fn push_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'a>>,
        blend: BlendMode,
        isolated: bool,
        knockout: bool,
    ) {
        let before = self.sizes();
        let kind = u64::from(isolated) + 2 * u64::from(knockout);
        self.note(GROUP, kind + 4 * blend as u64);
        self.at.push(opacity);
        self.inside(None, mask.as_ref());
        self.begin(before);
    }

    fn pop_clip(&mut self) {
        self.end();
    }

    fn pop_transparency_group(&mut self) {
        self.end();
    }
}

fn of(doc: &Document, page: usize, loose: bool, unread: bool) -> Option<Calls> {
    let pages = doc.raw_pdf().pages();
    let page = pages.get(page)?;
    let far = 1e7;
    let mut context = Context::new(
        Affine::IDENTITY,
        Rect::new(-far, -far, far, far),
        &InterpreterCache::new(),
        page.xref(),
        InterpreterSettings::default(),
    );
    let mut calls = Calls {
        loose,
        unread,
        ..Calls::default()
    };
    interpret_page(page, &mut context, &mut calls);
    Some(calls)
}

/// Whether this app shows the same on a page of both files, with its comments and fields.
pub(super) fn same_on(old: &Document, new: &Document, page: usize) -> bool {
    match (of(old, page, false, false), of(new, page, false, false)) {
        (Some(old), Some(new)) => !old.full && !new.full && old.is_like(&new),
        _ => false,
    }
}

/// The same for a file that was written anew, where objects have other numbers and pictures can
/// be less fine. Of a page with very much on it, this compares as much as fits. `unread` when a
/// picture on it is too heavy to be read.
pub(crate) fn alike_on(old: &Document, new: &Document, page: usize, unread: bool) -> bool {
    match (of(old, page, true, unread), of(new, page, true, unread)) {
        (Some(old), Some(new)) => old.full == new.full && old.is_like(&new),
        _ => false,
    }
}
