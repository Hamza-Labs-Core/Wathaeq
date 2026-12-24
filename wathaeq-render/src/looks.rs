// SPDX-License-Identifier: MPL-2.0
//! Do two pages look the same, and where not? For scans and drawings, which have no words to
//! compare. The pages are lined up first, to a part of a pixel, so that the same scan a little
//! further down is the same.

use crate::{
    compute_region_page_dimensions, region_preflight, render_region, PreflightReport, RegionPx,
    RenderCache, RenderOptions, Rendered, MAX_REGION_SCALE,
};
use std::sync::atomic::{AtomicBool, Ordering};
use wathaeq_core::{Document, Result};

/// Side of the small picture that tells which pages belong together.
const SMALL: usize = 32;
/// For scans and pictures: 200 pixels to the inch. A line of a small digit is two pixels wide then.
pub const FINE: f32 = 200.0 / 72.0;
/// For pages where the letters stand at the same places in both files. It is four times as fast.
pub const QUICK: f32 = 100.0 / 72.0;
/// A page with more pixels than this is drawn and compared in strips.
const MOST_PIXELS: usize = 6_000_000;
/// Side of the squares that are added up, in pixels.
const CELL: usize = 4;
/// So many squares beside and below each other are looked at together.
const WINDOW: usize = 3;
/// From here on, what is different in a window is a change. In trials the smallest change, one
/// line of a digit of 8 points, came to 640, and the same scan moved or saved again to 45.
const CHANGE: f32 = 160.0;
/// The part of it that a square has when it is marked too.
const SHARE: f32 = 10.0;
/// So much between two pixels is noise.
const NOISE: f32 = 8.0;
/// Edges stay a little different after lining up: this part of the step at the edge.
const EDGE: f32 = 0.25;
/// A page can be moved so many pixels against the other one, which is 4 mm.
const FARTHEST: usize = 32;
/// Rows drawn around a strip, for pages that were moved.
const MARGIN: usize = FARTHEST + 8;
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
            // Steps in an enlarged scan would be at other places on a page that was moved.
            render_region(
                doc, page, scale, options, region, &report, cancel, cache, true,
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

/// Where the new page has what is at a place of the old one: so much further right and down.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Shift {
    x: f32,
    y: f32,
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

    /// What is at the row `y` after `shift`, into `out`.
    fn moved(&self, y: isize, shift: Shift, out: &mut Vec<f32>) {
        let (down, right) = (shift.y.floor(), shift.x.floor());
        let (fy, fx) = (shift.y - down, shift.x - right);
        let (a, b) = (self.row(y + down as isize), self.row(y + down as isize + 1));
        let last = self.wide as isize - 1;
        out.clear();
        out.extend((0..self.wide as isize).map(|x| {
            let at = x + right as isize;
            let (l, r) = (at.clamp(0, last) as usize, (at + 1).clamp(0, last) as usize);
            let upper = a[l] * (1.0 - fx) + a[r] * fx;
            let lower = b[l] * (1.0 - fx) + b[r] * fx;
            upper * (1.0 - fy) + lower * fy
        }));
    }

    /// The largest step between a pixel of the row `y` and those around it.
    fn steps(&self, y: isize, out: &mut Vec<f32>) {
        let rows = [self.row(y - 1), self.row(y), self.row(y + 1)];
        let mut low = vec![f32::MAX; self.wide];
        let mut high = vec![f32::MIN; self.wide];
        for row in rows {
            for (x, v) in row.iter().enumerate() {
                low[x] = low[x].min(*v);
                high[x] = high[x].max(*v);
            }
        }
        out.clear();
        out.extend((0..self.wide).map(|x| {
            let around = x.saturating_sub(1)..(x + 2).min(self.wide);
            let least = low[around.clone()].iter().copied().fold(f32::MAX, f32::min);
            let most = high[around].iter().copied().fold(f32::MIN, f32::max);
            most - least
        }));
    }
}

/// Blurred a little, so that a thin line does not depend on where the pixels are.
const BLUR: f32 = 0.25;

/// How far apart two pages are at `shift`, looking at some of the pixels. One that is very
/// different counts no more than one that is a little different, because it was changed.
fn apart(old: &Plane, new: &Plane, shift: Shift) -> f32 {
    let mut moved = Vec::new();
    let mut sum = 0.0;
    for y in (0..old.rows()).step_by(3) {
        let y = old.top + y as isize;
        new.moved(y, shift, &mut moved);
        for (a, b) in old.row(y).iter().zip(&moved).step_by(2) {
            sum += (a - b).abs().min(24.0);
        }
    }
    sum
}

/// How much two pages are moved against each other, from a strip of both.
fn shift_between(old: &(usize, Rendered), new: &(usize, Rendered), wide: usize) -> Shift {
    let rows = old.1.height.min(new.1.height) as usize;
    let light = |strip: &(usize, Rendered)| {
        Plane::of(strip, strip.0 as isize - 1, rows + 2, wide, 3).mixed(BLUR, BLUR)
    };
    let (a, b) = (light(old), light(new));
    // How light each row and each column is, all together.
    let sums = |p: &Plane| {
        let mut columns = vec![0f64; wide];
        let mut lines = Vec::with_capacity(p.rows());
        for row in p.values.chunks_exact(wide) {
            let mut sum = 0.0;
            for (c, v) in columns.iter_mut().zip(row) {
                *c += f64::from(*v);
                sum += f64::from(*v);
            }
            lines.push(sum);
        }
        (columns, lines)
    };
    let ((ax, ay), (bx, by)) = (sums(&a), sums(&b));
    let none = Shift::default();
    let mut best = (apart(&a, &b, none), none);
    if best.0 == 0.0 {
        return none;
    }
    // Lines of text look much like the lines after them, so a few places are tried.
    for y in best_steps(&ay, &by) {
        for x in best_steps(&ax, &bx) {
            let shift = Shift {
                x: x as f32,
                y: y as f32,
            };
            let far = apart(&a, &b, shift);
            if far < best.0 {
                best = (far, shift);
            }
        }
    }
    let fine = refined(&a, &b, best.1);
    if apart(&a, &b, fine) < best.0 {
        best.1 = fine;
    }
    let mut found = best.1;
    // As good as a whole pixel.
    for v in [&mut found.x, &mut found.y] {
        if (*v - v.round()).abs() < 0.02 {
            *v = v.round();
        }
    }
    found
}

/// The steps at which two rows of numbers fit best, and none at all.
fn best_steps(a: &[f64], b: &[f64]) -> Vec<isize> {
    let count = a.len().min(b.len());
    let most = FARTHEST.min(count / 4) as isize;
    let far = |step: isize| {
        let from = (-step).max(0) as usize;
        let to = count - step.max(0) as usize;
        let sum: f64 = (from..to)
            .map(|i| (a[i] - b[(i as isize + step) as usize]).abs())
            .sum();
        sum / (to - from) as f64
    };
    let all: Vec<(f64, isize)> = (-most..=most).map(|step| (far(step), step)).collect();
    // Only those that fit better than the steps beside them.
    let mut found: Vec<(f64, isize)> = (0..all.len())
        .filter(|&i| {
            let beside = |j: usize| all.get(j).is_none_or(|b| all[i].0 <= b.0);
            beside(i.wrapping_sub(1)) && beside(i + 1)
        })
        .map(|i| all[i])
        .collect();
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    found.truncate(4);
    let mut steps: Vec<isize> = found.into_iter().map(|f| f.1).collect();
    if !steps.contains(&0) {
        steps.push(0);
    }
    steps
}

/// Follow the slopes of the picture to the place where the pages fit, at most one and a half
/// pixels away.
fn refined(old: &Plane, new: &Plane, start: Shift) -> Shift {
    let mut at = start;
    for _ in 0..4 {
        let (mut xx, mut xy, mut yy, mut ex, mut ey) = (1f64, 0f64, 1f64, 0f64, 0f64);
        let (mut above, mut here, mut below) = (Vec::new(), Vec::new(), Vec::new());
        for y in (1..old.rows().saturating_sub(1)).step_by(2) {
            let y = old.top + y as isize;
            new.moved(y - 1, at, &mut above);
            new.moved(y, at, &mut here);
            new.moved(y + 1, at, &mut below);
            let row = old.row(y);
            let slopes = here.windows(3).zip(above.iter().zip(&below).skip(1));
            for (light, (here, (above, below))) in row.iter().skip(1).zip(slopes) {
                let off = f64::from(light - here[1]);
                let gx = f64::from(here[2] - here[0]) / 2.0;
                let gy = f64::from(below - above) / 2.0;
                xx += gx * gx;
                xy += gx * gy;
                yy += gy * gy;
                ex += gx * off;
                ey += gy * off;
            }
        }
        let size = xx * yy - xy * xy;
        if size <= f64::EPSILON * xx * yy {
            break;
        }
        let (dx, dy) = ((ex * yy - ey * xy) / size, (ey * xx - ex * xy) / size);
        let near = |v: f32, by: f64, from: f32| (v + by as f32).clamp(from - 1.5, from + 1.5);
        at = Shift {
            x: near(at.x, dx, start.x),
            y: near(at.y, dy, start.y),
        };
        if dx.abs() < 0.005 && dy.abs() < 0.005 {
            break;
        }
    }
    at
}

/// How much is drawn on a strip: the steps between pixels beside each other.
fn ink(strip: &(usize, Rendered)) -> u64 {
    let line = strip.1.width as usize * 4;
    let rows = strip.1.rgba.chunks_exact(line.max(1)).step_by(4);
    rows.map(|row| {
        let greens = row.iter().skip(1).step_by(4);
        let next = greens.clone().skip(1);
        let steps = greens.zip(next).map(|(a, b)| u64::from(a.abs_diff(*b)));
        steps.sum::<u64>()
    })
    .sum()
}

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
        shift: Shift,
        channels: usize,
    ) {
        let rows = end - top;
        let around = (top.saturating_sub(3), (end + 3).min(h));
        let (a, b) = (
            rows_of(old, around.0, around.1, w),
            rows_of(new, around.0, around.1, w),
        );
        if shift == Shift::default() && a == b {
            return;
        }
        let mut worst = vec![0f32; rows * w];
        let (first, down) = (top as isize, shift.y.floor() as isize);
        let part = |v: f32| {
            let f = v - v.floor();
            f * (1.0 - f) / 2.0
        };
        let (px, py) = (part(shift.x), part(shift.y));
        // Beyond the other page there is nothing to compare with.
        let inside = |at: f32, all: usize| at >= 0.0 && at <= (all - 1) as f32;
        let (mut line, mut steps_a, mut steps_b) = (Vec::new(), Vec::new(), Vec::new());
        for channel in 0..channels {
            let mut a = Plane::of(old, first - 3, rows + 6, w, channel).mixed(BLUR, BLUR);
            if px > 0.0 || py > 0.0 {
                // Between two pixels the new page is a little softer. The old one is made as soft.
                a = a.mixed(px, py);
            }
            let b = Plane::of(new, first - 2 + down, rows + 5, w, channel).mixed(BLUR, BLUR);
            let mut moved = Plane {
                wide: w,
                top: first - 1,
                values: Vec::with_capacity((rows + 2) * w),
            };
            for y in first - 1..=end as isize {
                b.moved(y, shift, &mut line);
                moved.values.extend_from_slice(&line);
            }
            for at in 0..rows {
                let y = first + at as isize;
                if !inside(y as f32 + shift.y, h) {
                    continue;
                }
                a.steps(y, &mut steps_a);
                moved.steps(y, &mut steps_b);
                let (a, b) = (a.row(y), moved.row(y));
                for (x, worst) in worst[at * w..(at + 1) * w].iter_mut().enumerate() {
                    let edge = steps_a[x].max(steps_b[x]) * EDGE;
                    let off = (a[x] - b[x]).abs() - edge - NOISE;
                    if off > *worst && inside(x as f32 + shift.x, w) {
                        *worst = off;
                    }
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

/// Where two pages look different. Nothing when they look the same. A page of another shape is
/// different as a whole. `None` when a page can't be drawn, or when `cancel` was set.
pub fn differences(
    old: &mut Sheet<'_>,
    new: &mut Sheet<'_>,
    cancel: &AtomicBool,
) -> Option<Vec<Place>> {
    let (w, h) = (old.width.min(new.width), old.height.min(new.height));
    let far = |a: usize, b: usize| a.abs_diff(b) > 2 + a.max(b) / 100;
    if w < 8 || h < 8 || far(old.width, new.width) || far(old.height, new.height) {
        return Some(vec![WHOLE]);
    }
    let most = old.most.min(new.most) / old.width.max(new.width);
    let tall = if old.height.max(new.height) <= most {
        h
    } else {
        most.saturating_sub(2 * MARGIN).max(ROWS)
    };
    let strips = (0..h).step_by(tall).map(|top| (top, (top + tall).min(h)));
    let strips: Vec<(usize, usize)> = strips.collect();
    let draw = |old: &mut Sheet<'_>, new: &mut Sheet<'_>, (top, end): (usize, usize)| {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let from = top.saturating_sub(MARGIN);
        old.strip(from, (end + MARGIN).min(old.height) - from)?;
        new.strip(from, (end + MARGIN).min(new.height) - from)
    };
    // The part with most on it says how the pages lie.
    let mut best = (0, strips[0]);
    if strips.len() > 1 {
        for strip in &strips {
            draw(old, new, *strip)?;
            let much = ink(old.strip.as_ref()?).min(ink(new.strip.as_ref()?));
            if much > best.0 {
                best = (much, *strip);
            }
        }
    }
    draw(old, new, best.1)?;
    let shift = shift_between(old.strip.as_ref()?, new.strip.as_ref()?, w);

    let (wide, high) = (w.div_ceil(CELL), h.div_ceil(CELL));
    let mut cells = Cells {
        wide,
        high,
        sums: vec![0.0; wide * high],
    };
    for strip in strips {
        draw(old, new, strip)?;
        let grey = is_grey(old.strip.as_ref()?) && is_grey(new.strip.as_ref()?);
        let channels = if grey { 1 } else { 3 };
        for top in (strip.0..strip.1).step_by(ROWS) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let rows = (top, (top + ROWS).min(strip.1));
            cells.add(
                old.strip.as_ref()?,
                new.strip.as_ref()?,
                (w, h),
                rows,
                shift,
                channels,
            );
        }
    }
    Some(places(cells.changed(), (wide, high), (w, h)))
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

    fn differences(old: &Rendered, new: &Rendered) -> Vec<Place> {
        let never = AtomicBool::new(false);
        let found = |most: usize| {
            super::differences(&mut sheet(old, most), &mut sheet(new, most), &never).unwrap()
        };
        let whole = found(MOST_PIXELS);
        // The same in strips.
        assert_eq!(whole.len(), found(401 * 300).len());
        whole
    }

    /// The page as another program would draw it, moved by a part of a pixel.
    fn moved(page: &Rendered, x: f32, y: f32) -> Rendered {
        let (w, h) = (page.width as usize, page.height as usize);
        let mut out = page.clone();
        for channel in 0..3 {
            let strip = (0, page.clone());
            let plane = Plane::of(&strip, 0, h, w, channel);
            let mut line = Vec::new();
            for row in 0..h {
                plane.moved(row as isize, Shift { x: -x, y: -y }, &mut line);
                for (at, v) in line.iter().enumerate() {
                    out.rgba[(row * w + at) * 4 + channel] = v.round() as u8;
                }
            }
        }
        out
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
    fn pages_are_lined_up_to_a_part_of_a_pixel() {
        let a = page(400, 600, &written(400, 600));
        for (x, y) in [(0.5, 0.5), (3.4, -2.6), (-7.0, 21.3)] {
            let b = moved(&a, x, y);
            let found = shift_between(&(0, a.clone()), &(0, b.clone()), 400);
            let off = (found.x - x).abs().max((found.y - y).abs());
            assert!(off < 0.1, "{found:?} for {x} {y}");
            assert_eq!(differences(&a, &b), [], "{x} {y}");
        }
    }

    #[test]
    fn one_line_of_a_small_letter_counts_also_on_a_moved_page() {
        let all = written(400, 600);
        let a = page(400, 600, &all);
        // A stroke, two pixels wide, is gone.
        let less: Vec<_> = (all.iter().enumerate())
            .filter(|(n, _)| *n != all.len() / 2)
            .map(|(_, b)| *b)
            .collect();
        let gone = all[all.len() / 2];
        for (x, y) in [(0.0, 0.0), (0.4, 0.5), (3.4, -2.6)] {
            let b = moved(&page(400, 600, &less), x, y);
            for (found, x, y) in [(differences(&a, &b), 0.0, 0.0), (differences(&b, &a), x, y)] {
                assert_eq!(found.len(), 1, "{x} {y}");
                let place = found[0];
                let (cx, cy) = (gone.0 as f32 + x + 1.0, gone.1 as f32 + y + 1.0);
                assert!(place.x * 400.0 <= cx && (place.x + place.w) * 400.0 >= cx);
                assert!(place.y * 600.0 <= cy && (place.y + place.h) * 600.0 >= cy);
            }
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
        assert!(super::differences(&mut sheet(&a, MOST_PIXELS), &mut broken, &never).is_none());
        never.store(true, Ordering::Relaxed);
        let (mut x, mut y) = (sheet(&a, MOST_PIXELS), sheet(&a, MOST_PIXELS));
        assert!(super::differences(&mut x, &mut y, &never).is_none());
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
