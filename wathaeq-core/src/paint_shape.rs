// SPDX-License-Identifier: MPL-2.0
//! The outline of a filled shape on a page, for the dark page: what lies on a rounded box or a
//! circle, and what lies beside it.

use hayro_interpret::kurbo::{flatten, BezPath, PathEl};
use std::{cell::Cell, collections::HashMap, sync::Arc};

/// How far a straight line may be from the curve it stands for, in points.
const FINE: f64 = 0.03;

/// A curve that reaches further than this, in points, would get lines without end.
const FAR: f64 = 1e6;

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
        let curved = |el: &PathEl| matches!(el, PathEl::QuadTo(..) | PathEl::CurveTo(..));
        let area = path.control_box();
        let near = |v: f64| v.abs() <= FAR;
        if path.elements().iter().any(curved)
            && ![area.x0, area.y0, area.x1, area.y1].into_iter().all(near)
        {
            return None;
        }
        let mut contours: Vec<Vec<[f32; 2]>> = Vec::new();
        let count = Cell::new(0);
        let room = || count.get() <= most;
        flatten(path.iter().take_while(|_| room()), FINE, |el| {
            count.set(count.get() + 1);
            if !room() {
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
        if !room() {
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
        self.contains_counted(x, y, &mut 0)
    }

    /// The same, and adds the points it had to look at to `work`.
    pub fn contains_counted(&self, x: f32, y: f32, work: &mut usize) -> bool {
        *work += 1 + self.points();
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
        inside && self.clips.iter().all(|c| c.contains_counted(x, y, work))
    }
}

/// Moves shapes to another place. Many can share a frame, and still do so afterwards.
pub(crate) fn move_all(shapes: &mut [Arc<PaintShape>], place: &impl Fn([f32; 2]) -> [f32; 2]) {
    // By address, so the old ones are kept until the end.
    let mut moved: HashMap<*const PaintShape, (Arc<PaintShape>, Arc<PaintShape>)> = HashMap::new();
    for shape in shapes {
        *shape = move_one(shape, place, &mut moved);
    }
}

fn move_one(
    shape: &Arc<PaintShape>,
    place: &impl Fn([f32; 2]) -> [f32; 2],
    moved: &mut HashMap<*const PaintShape, (Arc<PaintShape>, Arc<PaintShape>)>,
) -> Arc<PaintShape> {
    if let Some((_, there)) = moved.get(&Arc::as_ptr(shape)) {
        return Arc::clone(there);
    }
    let contours = shape.contours.iter();
    let there = Arc::new(PaintShape {
        contours: contours
            .map(|c| c.iter().map(|p| place(*p)).collect())
            .collect(),
        clips: shape
            .clips
            .iter()
            .map(|c| move_one(c, place, moved))
            .collect(),
        ..**shape
    });
    moved.insert(Arc::as_ptr(shape), (Arc::clone(shape), Arc::clone(&there)));
    there
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Document, Limits};
    use pdf_writer::{Pdf, Rect, Ref};

    #[test]
    fn shapes_in_one_frame_still_share_it_on_a_turned_page() {
        let mut pdf = Pdf::new();
        let [root, pages, page, stream] = [1, 2, 3, 4].map(Ref::new);
        pdf.catalog(root).pages(pages);
        pdf.pages(pages).kids([page]).count(1);
        pdf.page(page)
            .parent(pages)
            .media_box(Rect::new(0., 0., 200., 100.))
            .rotate(90)
            .contents(stream);
        let content = b"10 10 m 190 10 l 100 90 l h W n \
                        60 20 m 90 20 l 75 50 l f 110 20 m 140 20 l 125 50 l f";
        pdf.stream(stream, content);
        let doc = Document::open(pdf.finish(), Limits::standalone()).unwrap();
        let shapes = &doc.page_text(0).unwrap().shapes;
        assert_eq!(shapes.len(), 2);
        let [a, b] = [0, 1].map(|i| &shapes[i].clips);
        assert_eq!((a.len(), b.len()), (1, 1));
        assert!(Arc::ptr_eq(&a[0], &b[0]));
        // The page is 100 wide and 200 high now, and the frame turned with it.
        let [l, t, r, b] = bounds(&a[0].contours[0]);
        assert!((r - l - 80.).abs() < 0.1 && (b - t - 180.).abs() < 0.1);
    }

    #[test]
    fn a_path_with_too_many_points_ends_early() {
        let mut path = BezPath::new();
        path.move_to((0., 0.));
        for i in 0..1000 {
            let x = f64::from(i);
            path.curve_to((x, 50.), (x + 1., -50.), (x + 1., 0.));
        }
        assert!(PaintShape::new(&path, false, 100).is_none());
        assert!(PaintShape::new(&path, false, 1_000_000).is_some());
        // This one alone would take for ever.
        let mut path = BezPath::new();
        path.move_to((0., 0.));
        path.curve_to((1e30, 1e30), (-1e30, 1e30), (5., 5.));
        assert!(PaintShape::new(&path, false, 100).is_none());
        // Straight lines may go as far as they like.
        let page = hayro_interpret::kurbo::Rect::new(-1e9, -1e9, 1e9, 1e9);
        let page = hayro_interpret::kurbo::Shape::to_path(&page, 0.1);
        assert!(PaintShape::new(&page, false, 100).is_some());
    }
}
