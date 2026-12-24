// SPDX-License-Identifier: MPL-2.0
//! Which pixels a filled shape covers, row by row.
use wathaeq_core::PaintShape;

/// Half-open ranges of pixels.
pub(super) type Runs = Vec<(usize, usize)>;

#[derive(Default)]
pub(super) struct Row {
    /// Pixels whose middle lies inside the shape.
    pub core: Runs,
    /// Pixels its outline goes through.
    pub edge: Runs,
}

/// More work than this for one page is too much.
const MOST: usize = 40_000_000;

/// The rows from `top` to `bottom` of a page that is `width` pixels wide. `place` gives the
/// place of a point in pixels. `None` when the shapes of this page take too long.
pub(super) fn rows(
    shape: &PaintShape,
    place: &impl Fn([f32; 2]) -> [f32; 2],
    (width, top, bottom): (usize, usize, usize),
    work: &mut usize,
) -> Option<Vec<Row>> {
    let mut rows: Vec<Row> = Vec::new();
    rows.resize_with(bottom - top, Row::default);
    let mut crossings: Vec<Vec<(f32, i32)>> = vec![Vec::new(); bottom - top];
    let (first, last) = (top as f32, bottom as f32);
    let column = |x: f32| x.clamp(0., width as f32) as usize;
    *work += rows.len();
    for line in &shape.contours {
        let next = line.iter().cycle().skip(1);
        for (a, b) in line.iter().zip(next) {
            let (a, b) = (place(*a), place(*b));
            let turn = if b[1] > a[1] { 1 } else { -1 };
            let (a, b) = if turn > 0 { (a, b) } else { (b, a) };
            *work += 1;
            if !(a[1] < last && b[1] >= first) {
                continue;
            }
            let from = (a[1].max(first) - 0.1).floor().max(first) as usize;
            let to = ((b[1].min(last) + 0.1).ceil() as usize).min(bottom);
            *work += to.saturating_sub(from);
            if *work > MOST {
                return None;
            }
            let slope = (b[0] - a[0]) / (b[1] - a[1]);
            for y in from..to {
                let at = |y: f32| {
                    if a[1] == b[1] {
                        a[0]
                    } else {
                        a[0] + (y.clamp(a[1], b[1]) - a[1]) * slope
                    }
                };
                let middle = y as f32 + 0.5;
                if a[1] <= middle && middle < b[1] {
                    crossings[y - top].push((at(middle), turn));
                }
                let (l, r) = if a[1] == b[1] {
                    (a[0], b[0])
                } else {
                    (at(y as f32 - 0.1), at(y as f32 + 1.1))
                };
                let run = (column(l.min(r) - 0.1), column((l.max(r) + 0.1).ceil()));
                if run.0 < run.1 {
                    rows[y - top].edge.push(run);
                }
            }
        }
    }
    for (row, crossings) in rows.iter_mut().zip(&mut crossings) {
        crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
        *work += crossings.len();
        let mut winding = 0;
        for pair in crossings.windows(2) {
            winding += pair[0].1;
            let inside = if shape.even_odd {
                winding % 2 != 0
            } else {
                winding != 0
            };
            let run = (
                column((pair[0].0 - 0.5).ceil()),
                column((pair[1].0 - 0.5).ceil()),
            );
            if inside && run.0 < run.1 {
                match row.core.last_mut() {
                    Some(last) if last.1 == run.0 => last.1 = run.1,
                    _ => row.core.push(run),
                }
            }
        }
    }
    for clip in &shape.clips {
        let frame = self::rows(clip, place, (width, top, bottom), work)?;
        for (row, frame) in rows.iter_mut().zip(frame) {
            *work += row.core.len() + frame.core.len();
            row.core = both(&row.core, &frame.core);
            row.edge.extend(frame.edge);
        }
    }
    (*work <= MOST).then_some(rows)
}

/// What lies in both. The runs of each are in order.
fn both(a: &[(usize, usize)], b: &[(usize, usize)]) -> Runs {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() && j < b.len() {
        let run = (a[i].0.max(b[j].0), a[i].1.min(b[j].1));
        if run.0 < run.1 {
            out.push(run);
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ring_in_a_frame_covers_only_its_own_pixels() {
        let square = |a: f32, b: f32| vec![[a, a], [b, a], [b, b], [a, b]];
        let frame = PaintShape {
            contours: vec![vec![[0., 0.], [5., 0.], [5., 10.], [0., 10.]]],
            ..Default::default()
        };
        let ring = PaintShape {
            contours: vec![square(1., 9.), square(3., 7.)],
            even_odd: true,
            clips: vec![frame.into()],
            ..Default::default()
        };
        let mut work = 0;
        let rows = rows(&ring, &|p| p, (10, 0, 10), &mut work).unwrap();
        assert!(rows[0].core.is_empty());
        assert_eq!(rows[2].core, [(1, 5)]);
        assert_eq!(rows[5].core, [(1, 3)]);
        assert!(rows[9].core.is_empty());
        assert!(ring.contains(2., 5.) && !ring.contains(4., 5.) && !ring.contains(8., 5.));
    }
}
