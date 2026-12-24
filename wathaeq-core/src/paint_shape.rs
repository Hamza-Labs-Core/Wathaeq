// SPDX-License-Identifier: MPL-2.0
//! The outline of a filled shape on a page, for the dark page: what lies on a rounded box or a
//! circle, and what lies beside it.

use hayro_interpret::kurbo::{flatten, BezPath, PathEl};
use std::sync::Arc;

/// How far a straight line may be from the curve it stands for, in points.
const FINE: f64 = 0.03;

/// A filled shape in page coordinates, with the frames that cut it.
#[derive(Clone, Debug, Default)]
pub struct PaintShape {
    /// Closed lines.
    pub contours: Vec<Vec<[f32; 2]>>,
    pub even_odd: bool,
    /// Every line is an upright rectangle.
    pub boxes: bool,
    /// It has as few parts as a box, a circle or a slice of a pie. Letters and most drawings
    /// have more.
    pub plain: bool,
    /// Only what is inside all of these is painted.
    pub clips: Vec<Arc<PaintShape>>,
}

/// `[left, top, right, bottom]` of some points.
pub fn bounds(points: &[[f32; 2]]) -> [f32; 4] {
    let start = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
    points.iter().fold(start, |[l, t, r, b], [x, y]| {
        [l.min(*x), t.min(*y), r.max(*x), b.max(*y)]
    })
}

/// Whether the points go around an upright rectangle.
fn is_box(points: &[[f32; 2]]) -> bool {
    let mut points = points;
    if let [first, rest @ .., last] = points {
        if first == last && !rest.is_empty() {
            points = &points[..points.len() - 1];
        }
    }
    let same = |a: f32, b: f32| (a - b).abs() < 0.01;
    match points {
        [a, b, c, d] => {
            same(a[0], b[0]) && same(b[1], c[1]) && same(c[0], d[0]) && same(d[1], a[1])
                || same(a[1], b[1]) && same(b[0], c[0]) && same(c[1], d[1]) && same(d[0], a[0])
        }
        _ => false,
    }
}

impl PaintShape {
    /// `None` when it has more than `most` points.
    pub(crate) fn new(path: &BezPath, even_odd: bool, most: usize) -> Option<Self> {
        let mut contours: Vec<Vec<[f32; 2]>> = Vec::new();
        let mut count = 0;
        flatten(path.iter(), FINE, |el| {
            count += 1;
            if count > most {
                return;
            }
            match el {
                PathEl::MoveTo(p) => contours.push(vec![[p.x as f32, p.y as f32]]),
                PathEl::LineTo(p) => {
                    if let Some(line) = contours.last_mut() {
                        line.push([p.x as f32, p.y as f32]);
                    }
                }
                _ => {}
            }
        });
        if count > most {
            return None;
        }
        contours.retain(|c| c.len() > 2);
        Some(Self {
            boxes: contours.iter().all(|c| is_box(c)),
            plain: contours.len() < 2 && path.elements().len() <= 10,
            contours,
            even_odd,
            clips: Vec::new(),
        })
    }

    pub(crate) fn points(&self) -> usize {
        self.contours.iter().map(Vec::len).sum()
    }

    /// It is one upright rectangle, so its bounds say all.
    pub(crate) fn is_one_box(&self) -> bool {
        self.contours.len() == 1 && self.boxes
    }

    /// The shorter side of its largest part.
    pub fn grain(&self) -> f32 {
        let sides = self.contours.iter().map(|c| {
            let [l, t, r, b] = bounds(c);
            (r - l).min(b - t)
        });
        sides.fold(0., f32::max)
    }

    /// Whether this place is painted.
    pub fn contains(&self, x: f32, y: f32) -> bool {
        let mut winding = 0;
        for line in &self.contours {
            let next = line.iter().cycle().skip(1);
            for (a, b) in line.iter().zip(next) {
                if (a[1] <= y) != (b[1] <= y) {
                    let at = a[0] + (y - a[1]) * (b[0] - a[0]) / (b[1] - a[1]);
                    if at <= x {
                        winding += if b[1] > a[1] { 1 } else { -1 };
                    }
                }
            }
        }
        let inside = if self.even_odd {
            winding % 2 != 0
        } else {
            winding != 0
        };
        inside && self.clips.iter().all(|c| c.contains(x, y))
    }

    /// The same shape somewhere else.
    pub(crate) fn map(&self, place: &impl Fn([f32; 2]) -> [f32; 2]) -> Self {
        let contours = self.contours.iter();
        Self {
            contours: contours
                .map(|c| c.iter().map(|p| place(*p)).collect())
                .collect(),
            clips: self.clips.iter().map(|c| c.map(place).into()).collect(),
            ..*self
        }
    }
}
