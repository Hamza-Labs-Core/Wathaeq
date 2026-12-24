// SPDX-License-Identifier: MPL-2.0
//! Do two pages look the same, and where not? For pages that have no words to compare.

use crate::Rendered;

/// Side of the small picture that tells which pages belong together.
const SMALL: usize = 32;
/// Side of the squares that are compared, in pixels.
const CELL: usize = 8;
/// Edges of letters are drawn a little differently by every program. This much is no change.
const TOLERANCE: u8 = 56;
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

/// Where two pages look different. Nothing when they look the same. A page of another shape is
/// different as a whole.
pub fn differences(old: &Rendered, new: &Rendered) -> Vec<Place> {
    let (w, h) = (
        old.width.min(new.width) as usize,
        old.height.min(new.height) as usize,
    );
    let far = |a: u32, b: u32| a.abs_diff(b) > 2 + a.max(b) / 100;
    if w == 0 || h == 0 || far(old.width, new.width) || far(old.height, new.height) {
        return vec![WHOLE];
    }
    let (wide, high) = (w.div_ceil(CELL), h.div_ceil(CELL));
    let mut cells = vec![0u16; wide * high];
    for y in 0..h {
        for x in 0..w {
            if lone(old, new, x, y, w, h) || lone(new, old, x, y, w, h) {
                cells[y / CELL * wide + x / CELL] += 1;
            }
        }
    }
    let mut left: Vec<bool> = cells.iter().map(|c| *c >= 3).collect();
    let mut found = Vec::new();
    for start in 0..left.len() {
        if !left[start] {
            continue;
        }
        left[start] = false;
        let mut open = vec![start];
        let (mut x0, mut x1, mut y0, mut y1) = (wide, 0, high, 0);
        while let Some(at) = open.pop() {
            let (x, y) = (at % wide, at / wide);
            (x0, x1, y0, y1) = (x0.min(x), x1.max(x), y0.min(y), y1.max(y));
            // What is this close belongs together.
            for ny in y.saturating_sub(2)..(y + 3).min(high) {
                for nx in x.saturating_sub(2)..(x + 3).min(wide) {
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

/// Is there no pixel like this one near the same place on the other page?
fn lone(page: &Rendered, other: &Rendered, x: usize, y: usize, w: usize, h: usize) -> bool {
    let here = pixel(page, x, y);
    let like = |there: [u8; 3]| {
        here.iter()
            .zip(there)
            .all(|(a, b)| a.abs_diff(b) <= TOLERANCE)
    };
    if like(pixel(other, x, y)) {
        return false;
    }
    !(y.saturating_sub(1)..(y + 2).min(h))
        .any(|ny| (x.saturating_sub(1)..(x + 2).min(w)).any(|nx| like(pixel(other, nx, ny))))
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
