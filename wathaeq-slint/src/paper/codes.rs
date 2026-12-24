// SPDX-License-Identifier: MPL-2.0
//! QR codes and barcodes that a page draws from small boxes. A phone reads them dark on light,
//! so they keep their real colours, with the light surround they need.
use super::{is_dark, Rgb, WHITE};
use std::sync::atomic::{AtomicBool, Ordering};
use wathaeq_core::{
    paint_bounds,
    text::{PageText, SourcePaint},
    Rect,
};

/// Left, top, right and bottom in points.
type Zone = [f32; 4];

fn zone(r: Rect) -> Zone {
    [r.x, r.y, r.x + r.w, r.y + r.h]
}

fn around(all: impl Iterator<Item = Zone>) -> Zone {
    let start = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
    all.fold(start, |a, b| {
        [
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[2].max(b[2]),
            a[3].max(b[3]),
        ]
    })
}

/// One box or shape in the order it was painted.
#[derive(Clone, Copy)]
struct Piece {
    at: Zone,
    dark: bool,
    shape: Option<u32>,
}

/// Looks at one place take time. This many are enough for a page.
const MOST: usize = 30_000_000;

struct Look<'a> {
    text: &'a PageText,
    left: usize,
    cancel: &'a AtomicBool,
}

impl Look<'_> {
    /// Whether the code is dark at this place.
    fn dark(&mut self, pieces: &[Piece], x: f32, y: f32) -> bool {
        for piece in pieces.iter().rev() {
            self.left = self.left.saturating_sub(1);
            let [l, t, r, b] = piece.at;
            if !(l <= x && x < r && t <= y && y < b) {
                continue;
            }
            if let Some(shape) = piece.shape {
                let shape = &self.text.shapes[shape as usize];
                let mut points = 0;
                let inside = shape.contains_counted(x, y, &mut points);
                self.left = self.left.saturating_sub(points);
                if !inside {
                    continue;
                }
            }
            return piece.dark;
        }
        false
    }

    /// The size of the modules when three corners have the marks of a QR code.
    fn qr(&mut self, pieces: &[Piece], [l, t, r, b]: Zone) -> Option<f32> {
        let side = r - l;
        if side < 15. || (side - (b - t)).abs() > side * 0.02 {
            return None;
        }
        (21..=177).step_by(4).find_map(|n| {
            let size = side / n as f32;
            let far = n - 8;
            let corners = [(0, 0), (far, 0), (0, far)];
            if self.cancel.load(Ordering::Relaxed) {
                return None;
            }
            let fits = corners.iter().all(|&(left, top)| {
                (0..8).all(|y| {
                    (0..8).all(|x| {
                        // The mark is 7 modules, with one light one between it and the rest.
                        let mx = if left == 0 { x } else { x - 1 };
                        let my = if top == 0 { y } else { y - 1 };
                        let ring = [mx, my].iter().all(|m| (0..7).contains(m));
                        let edge = [mx, my].iter().any(|m| *m == 0 || *m == 6);
                        let heart = [mx, my].iter().all(|m| (2..5).contains(m));
                        let dark = ring && (edge || heart);
                        let place = |at: i32| (at as f32 + 0.5) * size;
                        self.left > 0
                            && self.dark(pieces, l + place(left + x), t + place(top + y)) == dark
                    })
                })
            });
            fits.then_some(size)
        })
    }
}

/// The width of the narrowest bar when the pieces are the bars of a barcode.
fn bars(text: &PageText, pieces: &[Piece], [_, t, _, b]: Zone) -> Option<f32> {
    let bars: Vec<_> = pieces.iter().filter(|p| p.dark).map(|p| p.at).collect();
    // Some codes have a few longer bars.
    let full = |z: &Zone| (z[1] - t).abs() < 0.5 && b - z[3] < (b - t) * 0.2;
    let width = |z: &Zone| z[2] - z[0];
    let narrow = bars.iter().map(width).fold(f32::MAX, f32::min);
    let wide = bars.iter().map(width).fold(0., f32::max);
    let fits = bars.len() >= 12
        && bars.iter().all(full)
        && narrow > 0.
        && narrow <= 4.
        && (1.5..=9.).contains(&(wide / narrow))
        && b - t >= 5. * narrow;
    // The dark cells of a table have words on them, the bars of a code never do.
    let written = || {
        text.paints.iter().any(|(r, paint)| {
            let (x, y) = (r.x + r.w / 2., r.y + r.h / 2.);
            let on = |z: &Zone| z[0] <= x && x < z[2] && z[1] <= y && y < z[3];
            matches!(paint, SourcePaint::Text(_) | SourcePaint::Type3(_)) && bars.iter().any(on)
        })
    };
    (fits && !written()).then_some(narrow)
}

/// Splits pieces that are far from each other.
fn groups(mut pieces: Vec<Piece>, axis: usize, tries: usize, out: &mut Vec<Vec<Piece>>) {
    if tries == 0 {
        out.push(pieces);
        return;
    }
    let side = |p: &Piece| (p.at[2] - p.at[0]).min(p.at[3] - p.at[1]);
    let mut sides: Vec<_> = pieces.iter().map(side).collect();
    sides.sort_by(f32::total_cmp);
    let gap = 6. * sides[sides.len() / 2];
    let mut order: Vec<_> = pieces
        .iter()
        .map(|p| (p.at[axis], p.at[axis + 2]))
        .collect();
    order.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut end = order[0].1;
    let mut cuts = Vec::new();
    for (from, to) in order {
        if from - end > gap {
            cuts.push(from);
        }
        end = end.max(to);
    }
    for cut in cuts.into_iter().rev() {
        let (before, after) = pieces.into_iter().partition(|p| p.at[axis] < cut);
        pieces = before;
        groups(after, 1 - axis, tries - 1, out);
    }
    groups(pieces, 1 - axis, tries - 1, out);
}

/// The codes of a page with the light surround they need.
pub(super) fn find(text: &PageText, cancel: &AtomicBool) -> Vec<Rect> {
    let mut runs: Vec<Vec<Piece>> = Vec::new();
    let mut colour: Option<Rgb> = None;
    for &(r, paint) in &text.paints {
        let (rgb, shape) = match paint {
            SourcePaint::Fill(c) | SourcePaint::Thin(c) => (c, None),
            SourcePaint::Shape(c, n) => (c, Some(n)),
            _ => {
                colour = None;
                continue;
            }
        };
        let dark = is_dark(rgb);
        if !dark && rgb != WHITE {
            colour = None;
            continue;
        }
        if dark && colour != Some(rgb) {
            colour = Some(rgb);
            runs.push(Vec::new());
        }
        let (Some(run), Some(_)) = (runs.last_mut(), colour) else {
            continue;
        };
        let contours = shape.map(|n| &text.shapes[n as usize]);
        match contours.filter(|s| s.boxes && s.clips.is_empty() && !s.even_odd) {
            // Several boxes filled at once. A box within a box is a ring, so ask the shape.
            Some(s) if s.contours.len() >= 12 => {
                run.extend(s.contours.iter().map(|c| Piece {
                    at: paint_bounds(c),
                    dark,
                    shape,
                }));
            }
            _ => run.push(Piece {
                at: zone(r),
                dark,
                shape,
            }),
        }
    }
    let mut look = Look {
        text,
        left: MOST,
        cancel,
    };
    let mut codes = Vec::new();
    for run in runs {
        if cancel.load(Ordering::Relaxed) {
            return codes;
        }
        // White around the code is no part of it.
        let first = run.iter().position(|p| p.dark).unwrap_or(0);
        let mut parts = Vec::new();
        groups(run[first..].to_vec(), 0, 6, &mut parts);
        for part in parts {
            let code = around(part.iter().filter(|p| p.dark).map(|p| p.at));
            let quiet = if let Some(size) = look.qr(&part, code) {
                [4. * size; 2]
            } else if let Some(narrow) = bars(text, &part, code) {
                [10. * narrow, 2. * narrow]
            } else {
                continue;
            };
            codes.push(surround(text, code, quiet));
        }
    }
    codes
}

/// The number below a barcode belongs to it. Other text keeps its own ground.
fn surround(text: &PageText, code: Zone, [side, end]: [f32; 2]) -> Rect {
    let mut all = [code[0] - side, code[1] - end, code[2] + side, code[3] + end];
    let words = text.paints.iter().filter_map(|(r, paint)| match paint {
        SourcePaint::Text(_) | SourcePaint::Type3(_) => Some(zone(*r)),
        _ => None,
    });
    for [l, t, r, b] in words {
        if l >= all[2] || r <= all[0] || t >= all[3] || b <= all[1] {
            continue;
        }
        let middle = (l + r) / 2.;
        if t < code[3] && b > code[1] && l < code[2] && r > code[0] {
            all = around([all, [l, t, r, b]].into_iter());
        } else if code[0] <= middle && middle <= code[2] {
            // Above or below the code: the whole letter with it.
            all = [all[0], all[1].min(t - 1.), all[2], all[3].max(b + 1.)];
        } else if middle < code[0] {
            all[0] = all[0].max(r.min(code[0]));
        } else {
            all[2] = all[2].min(l.max(code[2]));
        }
    }
    Rect {
        x: all[0],
        y: all[1],
        w: all[2] - all[0],
        h: all[3] - all[1],
    }
}
