// SPDX-License-Identifier: MPL-2.0
//! Do two pages look the same, and where not? For pictures and drawings, which have no words to
//! compare. What is drawn has to be at the same place on both pages. That is not so for two scans
//! of one sheet, so of those only [`same`] can be asked.

use crate::{
    compute_region_page_dimensions, region_preflight, render_region, PreflightReport, RegionPx,
    RenderCache, RenderOptions, Rendered, MAX_REGION_SCALE,
};
use std::sync::atomic::{AtomicBool, Ordering};
use wathaeq_core::{Document, Result};

/// Side of the small picture that tells which pages belong together.
const SMALL: usize = 32;
/// For pictures: 200 pixels to the inch.
pub const FINE: f32 = 200.0 / 72.0;
/// For pages where the letters stand at the same places in both files. It is four times as fast.
pub const QUICK: f32 = 100.0 / 72.0;
/// A page with more pixels than this is drawn and compared in strips.
const MOST_PIXELS: usize = 6_000_000;
/// Side of the squares that are added up, in pixels.
const CELL: usize = 4;
/// So many squares beside and below each other are looked at together.
const WINDOW: usize = 3;
/// From here on, what is different in a window is a change.
const CHANGE: f32 = 160.0;
/// The part of it that a square has when it is marked too.
const SHARE: f32 = 10.0;
/// So much between two pixels is noise.
const NOISE: f32 = 8.0;
/// Edges differ a little when a line is not quite at the same place: by this part of the step.
const EDGE: f32 = 0.25;
/// A dot that is further apart than this is not the same, whatever it is. Another program can round
/// the place of a letter to another hundredth of a point, and then no dot is further apart.
const HAIR: u8 = 14;
/// So much comes from rounding the colour of a dot.
const ROUNDED: u8 = 2;
/// Rows drawn around a strip, which its first and last rows are compared with.
const MARGIN: usize = 8;
/// Rows that are compared at once.
const ROWS: usize = 64;
/// More places than this are shown as one.
const MOST_PLACES: usize = 40;

/// A page as a very small picture, to find the one that belongs to it.
#[derive(Clone, Debug, PartialEq)]
pub struct Look([f32; SMALL * SMALL]);

/// A part of a page. The page is 1 wide and 1 high.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

const WHOLE: Place = Place {
    x: 0.0,
    y: 0.0,
    w: 1.0,
    h: 1.0,
};

/// How dark each pixel is, and its colours.
fn pixel(page: &Rendered, x: usize, y: usize) -> [u8; 3] {
    let at = (y * page.width as usize + x) * 4;
    page.rgba
        .get(at..at + 3)
        .map_or([255; 3], |p| [p[0], p[1], p[2]])
}

impl Look {
    pub fn of(page: &Rendered) -> Self {
        let (w, h) = (page.width as usize, page.height as usize);
        let mut sums = [(0f32, 0u32); SMALL * SMALL];
        for y in 0..h {
            for x in 0..w {
                let [r, g, b] = pixel(page, x, y).map(f32::from);
                let cell = &mut sums[y * SMALL / h * SMALL + x * SMALL / w];
                cell.0 += 255.0 - (r + g + b) / 3.0;
                cell.1 += 1;
            }
        }
        Self(sums.map(|(sum, count)| sum / count.max(1) as f32))
    }

    /// From 0 for pages with nothing in common to 1 for the same page.
    pub fn alike(&self, other: &Self) -> f32 {
        let (mut apart, mut all) = (0.0, 0.0);
        for (a, b) in self.0.iter().zip(&other.0) {
            apart += (a - b).abs();
            all += a.max(*b);
        }
        // Two empty pages.
        if all < 1.0 {
            return 1.0;
        }
        1.0 - apart / all
    }
}

/// A page to compare, drawn in strips when it is large.
pub struct Sheet<'a> {
    width: usize,
    height: usize,
    /// No more pixels than this are drawn at once.
    most: usize,
    /// Draws the rows from the first number, as many as the second.
    draw: Box<dyn FnMut(usize, usize) -> Option<Rendered> + 'a>,
    /// The strip that was drawn last, with its first row.
    strip: Option<(usize, Rendered)>,
    partial: bool,
}

impl<'a> Sheet<'a> {
    pub fn of<'d: 'a>(
        doc: &'d Document,
        page: usize,
        scale: f32,
        cancel: &'a AtomicBool,
        cache: &'a RenderCache<'d>,
    ) -> Result<Self> {
        Self::drawn(doc, page, scale, cancel, cache, true)
    }

    /// The same. Without `exact`, letters are drawn as on the screen, where each is kept for the
    /// next time and stands at a quarter of a pixel. Only to measure how long that takes.
    #[doc(hidden)]
    pub fn drawn<'d: 'a>(
        doc: &'d Document,
        page: usize,
        scale: f32,
        cancel: &'a AtomicBool,
        cache: &'a RenderCache<'d>,
        exact: bool,
    ) -> Result<Self> {
        let info = doc.page_info(page)?;
        let report: PreflightReport = region_preflight(doc, page, cancel)?;
        let (w, h) = (f64::from(info.width), f64::from(info.height));
        let (width, height, ..) =
            compute_region_page_dimensions(w, h, f64::from(scale), MAX_REGION_SCALE)?;
        let draw = move |top: usize, rows: usize| {
            let region = RegionPx {
                left: 0,
                top: top as u32,
                width,
                height: rows as u32,
                bleed: 0,
            };
            let options = RenderOptions::default();
            render_region(
                doc, page, scale, options, region, &report, cancel, cache, exact,
            )
            .ok()
        };
        Ok(Self {
            width: width as usize,
            height: height as usize,
            most: MOST_PIXELS.min(doc.limits().max_render_pixels),
            draw: Box::new(draw),
            strip: None,
            partial: false,
        })
    }

    /// Something on the page could not be drawn or is left out of the picture.
    pub fn is_partial(&self) -> bool {
        self.partial
    }

    fn strip(&mut self, top: usize, rows: usize) -> Option<()> {
        let here = |(at, s): &(usize, Rendered)| *at == top && s.height as usize == rows;
        if self.strip.as_ref().is_some_and(here) {
            return Some(());
        }
        // Never two at once.
        self.strip = None;
        let drawn = (self.draw)(top, rows)?;
        self.partial |= drawn.partial;
        if (drawn.width as usize, drawn.height as usize) != (self.width, rows) {
            return None;
        }
        self.strip = Some((top, drawn));
        Some(())
    }
}

/// Rows of numbers, one for each pixel. The rows begin at `top` of the page.
struct Plane {
    wide: usize,
    top: isize,
    values: Vec<f32>,
}

impl Plane {
    fn rows(&self) -> usize {
        self.values.len() / self.wide
    }

    fn row(&self, y: isize) -> &[f32] {
        let last = self.rows() as isize - 1;
        let at = (y - self.top).clamp(0, last) as usize * self.wide;
        &self.values[at..at + self.wide]
    }

    /// `rows` rows from `top` on. Beyond the edge the last row goes on. Channel 3 is how light a
    /// pixel is.
    fn of(strip: &(usize, Rendered), top: isize, rows: usize, wide: usize, channel: usize) -> Self {
        let (first, drawn) = strip;
        let line = drawn.width as usize * 4;
        let last = drawn.height as isize - 1;
        let mut values = Vec::with_capacity(rows * wide);
        for y in top..top + rows as isize {
            let at = (y - *first as isize).clamp(0, last) as usize * line;
            let pixels = drawn.rgba[at..at + wide * 4].as_chunks::<4>().0.iter();
            if channel < 3 {
                values.extend(pixels.map(|p| f32::from(p[channel])));
            } else {
                values.extend(
                    pixels.map(|p| (f32::from(p[0]) + f32::from(p[1]) + f32::from(p[2])) / 3.0),
                );
            }
        }
        Self { wide, top, values }
    }

    /// Each pixel mixed with its neighbours, `x` and `y` of them on either side. One row less at
    /// the top and at the bottom.
    fn mixed(&self, x: f32, y: f32) -> Self {
        let rows = self.rows() - 2;
        let mut values = Vec::with_capacity(rows * self.wide);
        let mut line = vec![0f32; self.wide];
        for at in 0..rows {
            let from = at * self.wide;
            let (a, rest) = self.values[from..].split_at(self.wide);
            let (b, rest) = rest.split_at(self.wide);
            for ((l, (a, b)), c) in line.iter_mut().zip(a.iter().zip(b)).zip(rest) {
                *l = b * (1.0 - 2.0 * y) + (a + c) * y;
            }
            values.push(line[0] * (1.0 - x) + line[1.min(self.wide - 1)] * x);
            values.extend(
                line.windows(3)
                    .map(|w| w[1] * (1.0 - 2.0 * x) + (w[0] + w[2]) * x),
            );
            if self.wide > 1 {
                values.push(line[self.wide - 1] * (1.0 - x) + line[self.wide - 2] * x);
            }
        }
        Self {
            wide: self.wide,
            top: self.top + 1,
            values,
        }
    }

    /// The lowest and the highest value around each pixel of the row `y`, with itself.
    fn around(&self, y: isize) -> Vec<(f32, f32)> {
        let rows = [self.row(y - 1), self.row(y), self.row(y + 1)];
        let both = |a: (f32, f32), b: (f32, f32)| (a.0.min(b.0), a.1.max(b.1));
        let columns: Vec<(f32, f32)> = (0..self.wide)
            .map(|x| rows.map(|r| (r[x], r[x])).into_iter().fold(NOTHING, both))
            .collect();
        (0..self.wide)
            .map(|x| {
                let beside = &columns[x.saturating_sub(1)..(x + 2).min(self.wide)];
                beside.iter().copied().fold(NOTHING, both)
            })
            .collect()
    }
}

/// No value yet.
const NOTHING: (f32, f32) = (f32::MAX, f32::MIN);

/// Blurred a little, so that a thin line does not depend on where the pixels are.
const BLUR: f32 = 0.25;

/// Nothing on the strip has a colour.
fn is_grey(strip: &(usize, Rendered)) -> bool {
    let pixels = strip.1.rgba.as_chunks::<4>().0;
    pixels.iter().all(|p| p[0] == p[1] && p[1] == p[2])
}

/// The pixels of some rows, as far as both pages have them.
fn rows_of(strip: &(usize, Rendered), from: usize, end: usize, wide: usize) -> Vec<&[u8]> {
    let line = strip.1.width as usize * 4;
    (from..end)
        .filter_map(|y| {
            let at = y.checked_sub(strip.0)? * line;
            strip.1.rgba.get(at..at + wide * 4)
        })
        .collect()
}

/// How different the pages are in each square, for the rows from `top` to `end`.
struct Cells {
    wide: usize,
    high: usize,
    sums: Vec<f32>,
}

impl Cells {
    fn add(
        &mut self,
        old: &(usize, Rendered),
        new: &(usize, Rendered),
        (w, h): (usize, usize),
        (top, end): (usize, usize),
        channels: usize,
    ) {
        let rows = end - top;
        let around = (top.saturating_sub(3), (end + 3).min(h));
        if rows_of(old, around.0, around.1, w) == rows_of(new, around.0, around.1, w) {
            return;
        }
        let mut worst = vec![0f32; rows * w];
        let first = top as isize;
        for channel in 0..channels {
            let blurred =
                |strip| Plane::of(strip, first - 2, rows + 4, w, channel).mixed(BLUR, BLUR);
            let (a, b) = (blurred(old), blurred(new));
            for at in 0..rows {
                let y = first + at as isize;
                let (near_a, near_b) = (a.around(y), b.around(y));
                let (a, b) = (a.row(y), b.row(y));
                for (x, worst) in worst[at * w..(at + 1) * w].iter_mut().enumerate() {
                    // What is right beside it on the other page is the same, so that a line that
                    // moved by a hair is no change.
                    let beyond = |v: f32, (low, high): (f32, f32)| (low - v).max(v - high);
                    let off = beyond(a[x], near_b[x]).max(beyond(b[x], near_a[x]));
                    let step = (near_a[x].1 - near_a[x].0).max(near_b[x].1 - near_b[x].0);
                    *worst = worst.max(off - step * EDGE - NOISE);
                }
            }
        }
        for (at, row) in worst.chunks_exact(w).enumerate() {
            let from = (top + at) / CELL * self.wide;
            for (x, off) in row.iter().enumerate() {
                self.sums[from + x / CELL] += off;
            }
        }
    }

    /// The squares where something changed.
    fn changed(&self) -> Vec<bool> {
        let mut found = vec![false; self.sums.len()];
        for y in 0..self.high {
            for x in 0..self.wide {
                let window = || {
                    (y..(y + WINDOW).min(self.high)).flat_map(move |y| {
                        (x..(x + WINDOW).min(self.wide)).map(move |x| y * self.wide + x)
                    })
                };
                if window().map(|at| self.sums[at]).sum::<f32>() > CHANGE {
                    for at in window().filter(|at| self.sums[*at] > SHARE) {
                        found[at] = true;
                    }
                }
            }
        }
        found
    }
}

/// The rows to draw at once.
fn strips(old: &Sheet<'_>, new: &Sheet<'_>, h: usize) -> Vec<(usize, usize)> {
    let most = old.most.min(new.most) / old.width.max(new.width).max(1);
    let tall = if old.height.max(new.height) <= most {
        h.max(1)
    } else {
        most.saturating_sub(2 * MARGIN).max(ROWS)
    };
    let strips = (0..h).step_by(tall).map(|top| (top, (top + tall).min(h)));
    strips.collect()
}

fn draw(old: &mut Sheet<'_>, new: &mut Sheet<'_>, (top, end): (usize, usize)) -> Option<()> {
    let from = top.saturating_sub(MARGIN);
    old.strip(from, (end + MARGIN).min(old.height) - from)?;
    new.strip(from, (end + MARGIN).min(new.height) - from)
}

/// The middle of a pixel or a square, on a page that is 1 wide and 1 high.
fn middle(at: usize, size: usize, all: usize) -> f32 {
    (at as f32 + 0.5) * size as f32 / all as f32
}

/// Whether a dot of the rows that were drawn last is not the same, where it counts.
fn has_other_dot(
    old: &Sheet<'_>,
    new: &Sheet<'_>,
    (top, end): (usize, usize),
    counts: impl Fn(f32, f32) -> bool,
) -> Option<bool> {
    let (w, h) = (old.width.min(new.width), old.height.min(new.height));
    let rows = |strip| rows_of(strip, top, end, w);
    let (a, b) = (rows(old.strip.as_ref()?), rows(new.strip.as_ref()?));
    Some(a.into_iter().zip(b).enumerate().any(|(y, (a, b))| {
        let y = middle(top + y, 1, h);
        let mut dots = a.chunks(4).zip(b.chunks(4)).enumerate();
        a != b && dots.any(|(x, (a, b))| a != b && counts(middle(x, 1, w), y))
    }))
}

/// What is noted of a square.
const FAINT: u8 = 1;
const PLAIN: u8 = 2;

/// Mark the squares that have a dot further apart than a hair where it counts, or by less, and tell
/// whether there is any, of the rows that were drawn last.
fn note(
    old: &Sheet<'_>,
    new: &Sheet<'_>,
    (top, end): (usize, usize),
    counts: impl Fn(f32, f32) -> bool,
    noted: &mut [u8],
) -> Option<bool> {
    let (w, h) = (old.width.min(new.width), old.height.min(new.height));
    let rows = |strip| rows_of(strip, top, end, w);
    let (a, b) = (rows(old.strip.as_ref()?), rows(new.strip.as_ref()?));
    let mut other = false;
    for (y, (a, b)) in (top..).zip(a.into_iter().zip(b)) {
        if a == b {
            continue;
        }
        for (x, (a, b)) in a.chunks(4).zip(b.chunks(4)).enumerate() {
            let apart = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max();
            let apart = apart.unwrap_or(0);
            if apart > ROUNDED && counts(middle(x, 1, w), middle(y, 1, h)) {
                other = true;
                let square = &mut noted[y / CELL * w.div_ceil(CELL) + x / CELL];
                *square = (*square).max(if apart > HAIR { PLAIN } else { FAINT });
            }
        }
    }
    Some(other)
}

/// Whether two pages are the same in every dot, but for the places that don't count. `None` when a
/// page can't be drawn, or when `cancel` was set.
pub fn same(
    old: &mut Sheet<'_>,
    new: &mut Sheet<'_>,
    counts: impl Fn(f32, f32) -> bool,
    cancel: &AtomicBool,
) -> Option<bool> {
    if (old.width, old.height) != (new.width, new.height) {
        return Some(false);
    }
    for strip in strips(old, new, old.height) {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        draw(old, new, strip)?;
        if has_other_dot(old, new, strip, &counts)? {
            return Some(false);
        }
    }
    Some(true)
}

/// How two pages differ.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Difference {
    /// What is certain. Nothing is here because of a line that is a pixel further.
    pub places: Vec<Place>,
    /// Something is not the same besides, away from `places`.
    pub more: bool,
    /// Some dot is not the same, in `places` or not, and be it by a hair.
    pub dots: bool,
    /// The squares away from `places` where a dot is not the same, but only by a hair. It can be a
    /// pale line, or a letter whose place was rounded.
    pub faint: Vec<(f32, f32)>,
}

/// Where two pages look different. Only places that count, by the first function, are listed. A
/// dot that is not the same is noted where the second function says so. A page of another shape is
/// different as a whole. `None` when a page can't be drawn, or when `cancel` was set.
pub fn differences(
    old: &mut Sheet<'_>,
    new: &mut Sheet<'_>,
    listed: impl Fn(f32, f32) -> bool,
    noted: impl Fn(f32, f32) -> bool,
    cancel: &AtomicBool,
) -> Option<Difference> {
    let (w, h) = (old.width.min(new.width), old.height.min(new.height));
    let far = |a: usize, b: usize| a.abs_diff(b) > 2 + a.max(b) / 100;
    if w < 8 || h < 8 || far(old.width, new.width) || far(old.height, new.height) {
        return Some(Difference {
            places: vec![WHOLE],
            more: false,
            dots: true,
            faint: Vec::new(),
        });
    }
    let (wide, high) = (w.div_ceil(CELL), h.div_ceil(CELL));
    let mut cells = Cells {
        wide,
        high,
        sums: vec![0.0; wide * high],
    };
    let mut noted_at = vec![0; wide * high];
    let mut dots = false;
    for strip in strips(old, new, h) {
        draw(old, new, strip)?;
        dots |= note(old, new, strip, &noted, &mut noted_at)?;
        let (a, b) = (old.strip.as_ref()?, new.strip.as_ref()?);
        let channels = if is_grey(a) && is_grey(b) { 1 } else { 3 };
        for top in (strip.0..strip.1).step_by(ROWS) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let rows = (top, (top + ROWS).min(strip.1));
            cells.add(a, b, (w, h), rows, channels);
        }
    }
    for (at, sum) in cells.sums.iter_mut().enumerate() {
        if *sum > 0.0 && !listed(middle(at % wide, CELL, w), middle(at / wide, CELL, h)) {
            *sum = 0.0;
        }
    }
    let places = places(cells.changed(), (wide, high), (w, h));
    // A dot this close to a place belongs to it.
    let (near_x, near_y) = ((4 * CELL) as f32 / w as f32, (4 * CELL) as f32 / h as f32);
    let point = |at: usize| (middle(at % wide, CELL, w), middle(at / wide, CELL, h));
    let is_listed = |at: usize| {
        let (x, y) = point(at);
        places.iter().any(|p| {
            let (across, down) = (
                p.x - near_x..=p.x + p.w + near_x,
                p.y - near_y..=p.y + p.h + near_y,
            );
            across.contains(&x) && down.contains(&y)
        })
    };
    let mut more = false;
    let mut faint = Vec::new();
    for (at, what) in noted_at.iter().enumerate() {
        match *what {
            PLAIN => more |= !is_listed(at),
            FAINT if !is_listed(at) => faint.push(point(at)),
            _ => {}
        }
    }
    Some(Difference {
        places,
        more,
        dots,
        faint,
    })
}

/// Squares that lie close to each other, as parts of the page.
fn places(mut left: Vec<bool>, (wide, high): (usize, usize), (w, h): (usize, usize)) -> Vec<Place> {
    let mut found = Vec::new();
    for start in 0..left.len() {
        if !std::mem::take(&mut left[start]) {
            continue;
        }
        let mut open = vec![start];
        let (mut x0, mut x1, mut y0, mut y1) = (wide, 0, high, 0);
        while let Some(at) = open.pop() {
            let (x, y) = (at % wide, at / wide);
            (x0, x1, y0, y1) = (x0.min(x), x1.max(x), y0.min(y), y1.max(y));
            // What is this close belongs together.
            for ny in y.saturating_sub(4)..(y + 5).min(high) {
                for nx in x.saturating_sub(4)..(x + 5).min(wide) {
                    if std::mem::take(&mut left[ny * wide + nx]) {
                        open.push(ny * wide + nx);
                    }
                }
            }
        }
        found.push((x0, x1, y0, y1));
    }
    if found.len() > MOST_PLACES {
        let all = found.iter().fold((wide, 0, high, 0), |a, b| {
            (a.0.min(b.0), a.1.max(b.1), a.2.min(b.2), a.3.max(b.3))
        });
        found = vec![all];
    }
    let part = |from: usize, to: usize, all: usize| {
        let (from, to) = (from * CELL, ((to + 1) * CELL).min(all));
        (from as f32 / all as f32, (to - from) as f32 / all as f32)
    };
    found
        .into_iter()
        .map(|(x0, x1, y0, y1)| {
            let ((x, w), (y, h)) = (part(x0, x1, w), part(y0, y1, h));
            Place { x, y, w, h }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A white page with dark boxes at (x, y, w, h).
    fn page(width: u32, height: u32, boxes: &[(u32, u32, u32, u32)]) -> Rendered {
        let mut rgba = vec![255; (width * height * 4) as usize];
        for (x, y, w, h) in boxes {
            for row in *y..y + h {
                for column in *x..x + w {
                    let at = ((row * width + column) * 4) as usize;
                    rgba[at..at + 3].fill(20);
                }
            }
        }
        Rendered {
            width,
            height,
            rgba,
            partial: false,
            resolution_clamped: false,
            reasons: Vec::new(),
        }
    }

    fn sheet(page: &Rendered, most: usize) -> Sheet<'_> {
        let line = page.width as usize * 4;
        Sheet {
            width: page.width as usize,
            height: page.height as usize,
            most,
            draw: Box::new(move |top, rows| {
                assert!(rows * page.width as usize <= most);
                Some(Rendered {
                    height: rows as u32,
                    rgba: page.rgba[top * line..(top + rows) * line].to_vec(),
                    ..page.clone()
                })
            }),
            strip: None,
            partial: false,
        }
    }

    fn noted(old: &Rendered, new: &Rendered, most: usize) -> Difference {
        let never = AtomicBool::new(false);
        let all = |_: f32, _: f32| true;
        let (mut old, mut new) = (sheet(old, most), sheet(new, most));
        super::differences(&mut old, &mut new, all, all, &never).unwrap()
    }

    fn differences(old: &Rendered, new: &Rendered) -> Vec<Place> {
        let found = |most: usize| noted(old, new, most).places;
        let whole = found(MOST_PIXELS);
        // The same in strips.
        assert_eq!(whole.len(), found(401 * 300).len());
        whole
    }

    /// Lines of the size of small letters, all over the page.
    fn written(wide: u32, high: u32) -> Vec<(u32, u32, u32, u32)> {
        let mut boxes = Vec::new();
        let mut seed = 1u32;
        for y in (30..high - 40).step_by(24) {
            for x in (30..wide - 40).step_by(11) {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                match (seed >> 16) % 4 {
                    0 => boxes.push((x, y, 2, 14)),
                    1 => boxes.push((x, y, 7, 2)),
                    2 => boxes.extend([(x, y + 6, 7, 2), (x + 5, y, 2, 14)]),
                    _ => {}
                }
            }
        }
        boxes
    }

    #[test]
    fn one_line_of_a_small_letter_counts() {
        let all = written(400, 600);
        let a = page(400, 600, &all);
        // A stroke, two pixels wide, is gone.
        let gone = all[all.len() / 2];
        let less: Vec<_> = all.iter().filter(|b| **b != gone).copied().collect();
        let b = page(400, 600, &less);
        for found in [differences(&a, &b), differences(&b, &a)] {
            assert_eq!(found.len(), 1);
            let Place { x, y, w, h } = found[0];
            let (cx, cy) = (gone.0 as f32 + 1.0, gone.1 as f32 + 1.0);
            assert!(x * 400.0 <= cx && (x + w) * 400.0 >= cx);
            assert!(y * 600.0 <= cy && (y + h) * 600.0 >= cy);
        }
    }

    #[test]
    fn a_line_of_letters_drawn_one_pixel_further_is_the_same() {
        let all = written(400, 600);
        let further = |b: &(u32, u32, u32, u32)| {
            let by = u32::from((190..310).contains(&b.1));
            (b.0, b.1 + by, b.2, b.3)
        };
        let moved: Vec<_> = all.iter().map(further).collect();
        let (a, b) = (page(400, 600, &all), page(400, 600, &moved));
        assert_eq!(differences(&a, &b), []);
        assert_eq!(differences(&b, &a), []);
        // But nobody says that the pages are the same.
        assert!(noted(&a, &b, MOST_PIXELS).more && noted(&b, &a, 401 * 300).more);
        assert_eq!(noted(&a, &a, MOST_PIXELS), Difference::default());
    }

    #[test]
    fn a_pale_line_is_noted() {
        let a = page(400, 600, &written(400, 600));
        let mut b = a.clone();
        for x in 50..350 {
            b.rgba[(570 * 400 + x) * 4..][..3].fill(240);
        }
        for most in [MOST_PIXELS, 401 * 300] {
            assert!(noted(&a, &b, most).more && noted(&b, &a, most).more);
        }
        // Beside a change that is listed too, but not for the change alone.
        let mut boxes = written(400, 600);
        boxes.push((100, 566, 60, 12));
        let mut both = page(400, 600, &boxes);
        let alone = noted(&a, &both, MOST_PIXELS);
        assert!(alone.places.len() == 1 && !alone.more && alone.dots);
        for x in 250..350 {
            both.rgba[(590 * 400 + x) * 4..][..3].fill(240);
        }
        let found = noted(&a, &both, MOST_PIXELS);
        assert!(found.places.len() == 1 && found.more && found.faint.is_empty());
        // A paler one.
        for x in 250..350 {
            both.rgba[(590 * 400 + x) * 4..][..3].fill(247);
        }
        let found = noted(&a, &both, MOST_PIXELS);
        assert!(found.places.len() == 1 && !found.more);
        let is_there = |(x, y): &(f32, f32)| (0.6..0.9).contains(x) && (0.97..1.0).contains(y);
        assert!(!found.faint.is_empty() && found.faint.iter().all(is_there));
    }

    #[test]
    fn some_places_do_not_count() {
        let a = page(400, 600, &[(40, 40, 100, 20)]);
        let b = page(400, 600, &[(40, 40, 100, 20), (200, 480, 40, 16)]);
        let never = AtomicBool::new(false);
        for most in [MOST_PIXELS, 401 * 300] {
            let mut pair = (sheet(&a, most), sheet(&b, most));
            for (from, equal) in [(1.0, false), (0.75, true)] {
                let counts = |_: f32, y: f32| y < from;
                let is = super::same(&mut pair.0, &mut pair.1, counts, &never);
                assert_eq!(is, Some(equal));
                let found = super::differences(&mut pair.0, &mut pair.1, counts, counts, &never);
                assert_eq!(found.unwrap() == Difference::default(), equal);
            }
            let is = super::same(
                &mut sheet(&a, most),
                &mut sheet(&a, most),
                |_, _| true,
                &never,
            );
            assert_eq!(is, Some(true));
        }
        // One dot is enough, and another shape is never the same.
        let mut dot = a.clone();
        dot.rgba[4 * 100_000] = 254;
        for other in [dot, page(401, 600, &[(40, 40, 100, 20)])] {
            let (mut x, mut y) = (sheet(&a, MOST_PIXELS), sheet(&other, MOST_PIXELS));
            let is = super::same(&mut x, &mut y, |_, _| true, &never);
            assert_eq!(is, Some(false));
        }
    }

    #[test]
    fn a_pale_field_counts_and_noise_does_not() {
        let a = page(400, 600, &written(400, 600));
        let mut pale = a.clone();
        let mut noisy = a.clone();
        let mut seed = 7u32;
        for y in 0..600usize {
            for x in 0..400usize {
                let at = (y * 400 + x) * 4;
                if (100..160).contains(&x) && (556..580).contains(&y) {
                    pale.rgba[at..at + 3].fill(238);
                }
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let by = (seed >> 16) as i32 % 13 - 6;
                for c in &mut noisy.rgba[at..at + 3] {
                    *c = (i32::from(*c) + by).clamp(0, 255) as u8;
                }
            }
        }
        assert_eq!(differences(&a, &pale).len(), 1);
        assert_eq!(differences(&a, &noisy), []);
        // Another colour that is as light.
        let mut red = a.clone();
        let mut green = a.clone();
        for y in 556..580usize {
            for x in 100..160usize {
                let at = (y * 400 + x) * 4;
                red.rgba[at..at + 3].copy_from_slice(&[240, 200, 200]);
                green.rgba[at..at + 3].copy_from_slice(&[200, 240, 200]);
            }
        }
        assert_eq!(differences(&red, &green).len(), 1);
    }

    #[test]
    fn a_page_that_cannot_be_drawn_is_no_result() {
        let a = page(400, 600, &[]);
        let never = AtomicBool::new(false);
        let mut broken = sheet(&a, MOST_PIXELS);
        broken.draw = Box::new(|_, _| None);
        let all = |_: f32, _: f32| true;
        let mut whole = sheet(&a, MOST_PIXELS);
        assert!(super::differences(&mut whole, &mut broken, all, all, &never).is_none());
        assert!(super::same(&mut whole, &mut broken, all, &never).is_none());
        never.store(true, Ordering::Relaxed);
        let (mut x, mut y) = (sheet(&a, MOST_PIXELS), sheet(&a, MOST_PIXELS));
        assert!(super::differences(&mut x, &mut y, all, all, &never).is_none());
        assert!(super::same(&mut x, &mut y, all, &never).is_none());
    }

    #[test]
    fn the_same_page_moved_by_a_pixel_is_the_same() {
        let a = page(400, 600, &[(40, 40, 100, 20)]);
        assert_eq!(differences(&a, &a), []);
        assert_eq!(differences(&a, &page(400, 600, &[(41, 40, 100, 20)])), []);
        assert_eq!(differences(&a, &page(401, 600, &[(40, 40, 100, 20)])), []);
    }

    #[test]
    fn a_change_is_found_where_it_is() {
        let a = page(400, 600, &[(40, 40, 100, 20)]);
        let b = page(400, 600, &[(40, 40, 100, 20), (200, 480, 40, 16)]);
        for found in [differences(&a, &b), differences(&b, &a)] {
            assert_eq!(found.len(), 1);
            let Place { x, y, w, h } = found[0];
            assert!(x <= 0.5 && x + w >= 0.6 && w < 0.13);
            assert!(y <= 0.8 && y + h >= 0.826 && h < 0.05);
        }
    }

    #[test]
    fn a_page_of_another_shape_is_different_as_a_whole() {
        let (a, b) = (page(400, 600, &[]), page(600, 400, &[]));
        assert_eq!(differences(&a, &b), [WHOLE]);
        let none = page(0, 0, &[]);
        assert_eq!(differences(&a, &none), [WHOLE]);
        Look::of(&none);
    }

    #[test]
    fn pages_that_belong_together_are_alike() {
        let a = page(400, 600, &[(40, 40, 300, 200)]);
        let near = page(400, 600, &[(40, 40, 300, 200), (300, 500, 30, 30)]);
        let far = page(400, 600, &[(40, 400, 300, 150)]);
        let look = Look::of(&a);
        assert!(look.alike(&look) > 0.999);
        assert!(look.alike(&Look::of(&near)) > 0.9);
        assert!(look.alike(&Look::of(&far)) < 0.2);
        let empty = Look::of(&page(40, 60, &[]));
        assert_eq!(empty.alike(&empty), 1.0);
        assert!(empty.alike(&look) < 0.1);
    }
}
