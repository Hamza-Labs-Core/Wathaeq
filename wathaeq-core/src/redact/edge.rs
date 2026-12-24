// SPDX-License-Identifier: MPL-2.0
//! Shapes that go on beyond the edge of the page, and frames that end under a mark, are drawn
//! again so that nothing tells where they ended.

use super::content::Op;
use super::tidy::short;
use crate::writer::PdfVal;
use hayro_interpret::kurbo::{
    Affine, BezPath, Line, ParamCurve, PathEl, PathSeg, Point, Rect, Shape,
};

const FAR: f64 = 1e7;

/// The parts of a segment between the four lines of `r`, and whether they are in it.
fn split(seg: PathSeg, r: &Rect) -> Vec<(PathSeg, bool)> {
    let lines = [
        Line::new((r.x0, -FAR), (r.x0, FAR)),
        Line::new((r.x1, -FAR), (r.x1, FAR)),
        Line::new((-FAR, r.y0), (FAR, r.y0)),
        Line::new((-FAR, r.y1), (FAR, r.y1)),
    ];
    let mut at = vec![0.0, 1.0];
    for line in lines {
        let hits = seg.intersect_line(line);
        at.extend(hits.iter().map(|h| h.segment_t.clamp(0.0, 1.0)));
    }
    at.sort_by(f64::total_cmp);
    at.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
    at.windows(2)
        .map(|w| {
            let middle = seg.eval((w[0] + w[1]) / 2.0);
            (seg.subsegment(w[0]..w[1]), r.contains(middle))
        })
        .collect()
}

fn clamp(p: Point, r: &Rect) -> Point {
    Point::new(p.x.clamp(r.x0, r.x1), p.y.clamp(r.y0, r.y1))
}

fn draw(out: &mut BezPath, seg: PathSeg) {
    out.push(seg.as_path_el());
}

/// The surface of a path as far as it is in `r`. What is outside is folded onto the edge.
pub(super) fn surface(path: &BezPath, r: &Rect) -> BezPath {
    let mut path = path.clone();
    path.close_path();
    let mut out = BezPath::new();
    for seg in path.segments() {
        for (part, inside) in split(seg, r) {
            if out.elements().is_empty() {
                out.move_to(clamp(part.start(), r));
            }
            if inside {
                draw(&mut out, part);
            } else {
                out.line_to(clamp(part.end(), r));
            }
        }
    }
    if !out.elements().is_empty() {
        out.close_path();
    }
    out
}

/// The parts of a line that are in `r`.
pub(super) fn line(path: &BezPath, r: &Rect) -> Vec<BezPath> {
    let closed = matches!(path.elements().last(), Some(PathEl::ClosePath));
    let mut parts: Vec<BezPath> = Vec::new();
    let mut going = false;
    let mut all = true;
    let mut first = false;
    for (i, seg) in path.segments().enumerate() {
        for (j, (part, inside)) in split(seg, r).into_iter().enumerate() {
            all &= inside;
            first |= inside && i == 0 && j == 0;
            if inside {
                if !going {
                    let mut new = BezPath::new();
                    new.move_to(part.start());
                    parts.push(new);
                }
                if let Some(last) = parts.last_mut() {
                    draw(last, part);
                }
            }
            going = inside;
        }
    }
    if all {
        return vec![path.clone()];
    }
    // A closed line has no end where it began.
    if closed && first && going && parts.len() > 1 {
        if let Some(mut last) = parts.pop() {
            last.extend(parts[0].elements().iter().skip(1).copied());
            parts[0] = last;
        }
    }
    parts
}

/// The operators that draw a path of the page where things are drawn with `m`.
pub(super) fn ops(path: &BezPath, m: Affine, scale: f64) -> Vec<Op> {
    let back = m.inverse();
    let op = |name: &[u8], points: &[Point]| {
        let args = points
            .iter()
            .flat_map(|p| {
                let p = back * *p;
                [p.x, p.y]
            })
            .map(|v| PdfVal::Real(short(v, scale)))
            .collect();
        Op::new(name, args)
    };
    let mut at = Point::ZERO;
    path.elements()
        .iter()
        .map(|element| match *element {
            PathEl::MoveTo(p) => {
                at = p;
                op(b"m", &[p])
            }
            PathEl::LineTo(p) => {
                at = p;
                op(b"l", &[p])
            }
            PathEl::QuadTo(c, p) => {
                let from = at;
                at = p;
                let a = from + (c - from) * (2.0 / 3.0);
                let b = p + (c - p) * (2.0 / 3.0);
                op(b"c", &[a, b, p])
            }
            PathEl::CurveTo(a, b, p) => {
                at = p;
                op(b"c", &[a, b, p])
            }
            PathEl::ClosePath => op(b"h", &[]),
        })
        .collect()
}

/// The rectangle a path draws, if it is one that stands straight.
pub(super) fn as_rect(path: &BezPath) -> Option<Rect> {
    let mut corners: Vec<Point> = Vec::new();
    for element in path.elements() {
        match element {
            PathEl::MoveTo(p) if corners.is_empty() => corners.push(*p),
            PathEl::LineTo(p) => corners.push(*p),
            PathEl::ClosePath => {}
            _ => return None,
        }
    }
    if corners.len() == 5 && corners[0].distance(corners[4]) < 0.01 {
        corners.pop();
    }
    if corners.len() != 4 {
        return None;
    }
    let turns = |i: usize| {
        let (a, b) = (corners[i], corners[(i + 1) % 4]);
        match ((a.x - b.x).abs() < 0.01, (a.y - b.y).abs() < 0.01) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    };
    let first = turns(0)?;
    let straight = turns(1)? != first && turns(2)? == first && turns(3)? != first;
    straight.then(|| path.bounding_box())
}

/// A frame whose sides that are wholly under marks go on to the far edge of the mark. What can
/// be seen beside the marks stays the same. The areas end on whole points.
pub(super) fn frame(r: Rect, areas: &[Rect]) -> Rect {
    const NEAR: f64 = 0.3;
    // Where a side goes that is at `at`, from `low` to `high`. Each area as: from and to across
    // the side, then along it.
    let side = |at: f64, low: f64, high: f64, up: bool, across: &dyn Fn(&Rect) -> [f64; 4]| {
        let mut over: Vec<[f64; 4]> = areas
            .iter()
            .map(across)
            .filter(|a| a[0] < at - NEAR && a[1] > at + NEAR && a[3] > low && a[2] < high)
            .collect();
        over.sort_by(|a, b| a[2].total_cmp(&b[2]));
        let mut covered = low;
        for a in &over {
            if a[2] <= covered + NEAR {
                covered = covered.max(a[3]);
            }
        }
        if over.is_empty() || covered < high - NEAR {
            return at;
        }
        if up {
            over.iter().map(|a| a[1]).fold(f64::INFINITY, f64::min)
        } else {
            over.iter().map(|a| a[0]).fold(f64::NEG_INFINITY, f64::max)
        }
    };
    let xs = |a: &Rect| [a.x0, a.x1, a.y0, a.y1];
    let ys = |a: &Rect| [a.y0, a.y1, a.x0, a.x1];
    Rect::new(
        side(r.x0, r.y0, r.y1, false, &xs),
        side(r.y0, r.x0, r.x1, false, &ys),
        side(r.x1, r.y0, r.y1, true, &xs),
        side(r.y1, r.x0, r.x1, true, &ys),
    )
}

/// What lies around `r`, as four areas.
pub(super) fn around(r: &Rect) -> [Rect; 4] {
    [
        Rect::new(-FAR, -FAR, FAR, r.y0),
        Rect::new(-FAR, r.y1, FAR, FAR),
        Rect::new(-FAR, r.y0, r.x0, r.y1),
        Rect::new(r.x1, r.y0, FAR, r.y1),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(points: &[(f64, f64)]) -> BezPath {
        let mut path = BezPath::new();
        path.move_to(points[0]);
        for p in &points[1..] {
            path.line_to(*p);
        }
        path
    }

    #[test]
    fn a_surface_ends_at_the_edge_and_covers_the_same_inside() {
        let r = Rect::new(0.0, 0.0, 10.0, 10.0);
        for points in [
            // Over a corner, around a corner, and with nothing in it but a corner of the page.
            vec![(5.0, 5.0), (25.0, 5.0), (25.0, 30.0), (5.0, 30.0)],
            vec![(-5.0, 5.0), (5.0, 15.0), (-20.0, 40.0)],
            vec![(-50.0, -50.0), (50.0, -50.0), (50.0, 50.0), (-50.0, 50.0)],
            vec![(2.0, -7.0), (17.0, 8.0), (3.0, 4.0)],
        ] {
            let mut old = path(&points);
            old.close_path();
            let new = surface(&old, &r);
            let bounds = new.bounding_box();
            assert!(bounds.x0 >= 0.0 && bounds.x1 <= 10.0 && bounds.y1 <= 10.0);
            for x in 0..20 {
                for y in 0..20 {
                    let p = Point::new(f64::from(x) / 2.0 + 0.21, f64::from(y) / 2.0 + 0.23);
                    assert_eq!(old.contains(p), new.contains(p), "{points:?} {p:?}");
                }
            }
        }
    }

    #[test]
    fn a_line_keeps_only_what_is_inside() {
        let r = Rect::new(0.0, 0.0, 10.0, 10.0);
        let parts = line(
            &path(&[(5.0, 5.0), (15.0, 5.0), (15.0, 8.0), (5.0, 8.0)]),
            &r,
        );
        assert_eq!(parts.len(), 2);
        assert!(parts.iter().all(|p| p.bounding_box().x1 <= 10.0));
        // A closed one that begins inside is one line again, not two that end in the middle.
        let mut closed = path(&[(5.0, 5.0), (15.0, 5.0), (15.0, 8.0), (5.0, 8.0)]);
        closed.close_path();
        assert_eq!(line(&closed, &r).len(), 1);
        let inside = path(&[(1.0, 1.0), (2.0, 5.0)]);
        assert_eq!(line(&inside, &r), [inside]);
    }

    #[test]
    fn a_frame_that_ends_under_a_mark_goes_on_to_its_edge() {
        let mark = Rect::new(20.0, 0.0, 60.0, 10.0);
        // Its right side is hidden, so nothing may tell where it was.
        let one = frame(Rect::new(5.0, 2.0, 43.0, 8.0), &[mark]);
        assert_eq!(one, Rect::new(5.0, 2.0, 60.0, 8.0));
        // This side can be seen above the mark.
        let tall = Rect::new(5.0, 2.0, 43.0, 30.0);
        assert_eq!(frame(tall, &[mark]), tall);
        // Two marks that hide it together.
        let upper = Rect::new(20.0, 10.0, 50.0, 40.0);
        assert_eq!(frame(tall, &[mark, upper]).x1, 50.0);
    }

    #[test]
    fn only_straight_rectangles_are_frames() {
        let mut r = path(&[(0.0, 0.0), (0.0, 5.0), (8.0, 5.0), (8.0, 0.0)]);
        r.close_path();
        assert_eq!(as_rect(&r), Some(Rect::new(0.0, 0.0, 8.0, 5.0)));
        assert_eq!(
            as_rect(&path(&[(0.0, 0.0), (1.0, 5.0), (8.0, 5.0), (8.0, 0.0)])),
            None
        );
    }
}
