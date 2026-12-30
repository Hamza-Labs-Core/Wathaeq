// SPDX-License-Identifier: MPL-2.0
//! Review strokes. Keep the path relative to its box so a resize changes both
//! the standard geometry and the normal appearance in exactly the same way.
use super::{
    bounds, color_array, quads_bounds, read_color_at, read_text, Change, EditSession, Error,
    HArray, HDict, HName, Limits, MarkId, MarkKind, NewMark, PdfBuilder, PdfVal as V, Result,
};
use std::fmt::Write;

pub(super) const MAX_POINTS: usize = 32_768;

/// How this app names what it draws, to know it again.
pub(super) const NAME: &str = "wathaeq-draw-";

/// Stroke style and path. Supply PDF user coordinates to [EditSession::add_drawing].
#[derive(Clone, Debug, PartialEq)]
pub struct Drawing {
    /// Every stroke in turn, or the two opposite corners / directed endpoints.
    pub points: Vec<[f64; 2]>,
    /// Thickness in user units.
    pub width: f64,
    /// Both stroking and nonstroking alpha, from zero to one.
    pub opacity: f64,
    /// Interior of rectangles and ovals.
    pub fill: Option<[u8; 3]>,
}

/// A path as it is kept, with what the tools here have no other way to say. Hosts build a
/// [`Drawing`], so that one stays as it is.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct StoredDrawing {
    pub(super) points: Vec<[f64; 2]>,
    pub(super) width: f64,
    pub(super) opacity: f64,
    pub(super) fill: Option<[u8; 3]>,
    /// Where each further stroke of a pen mark begins in `points`.
    pub(super) starts: Vec<usize>,
    /// A path of [`MarkKind::Other`] is a polygon, and not an open polyline.
    pub(super) closed: bool,
}
packed!(struct StoredDrawing { points, width, opacity, fill, starts since 9, closed since 9 });

impl From<Drawing> for StoredDrawing {
    fn from(drawing: Drawing) -> Self {
        Self {
            points: drawing.points,
            width: drawing.width,
            opacity: drawing.opacity,
            fill: drawing.fill,
            starts: Vec::new(),
            closed: false,
        }
    }
}

fn invalid() -> Error {
    Error::InvalidPdf("invalid annotation path or style".into())
}

impl EditSession {
    /// Add one stroke or shape as a single undo step. The path determines the mark's bounds.
    pub fn add_drawing(
        &mut self,
        index: usize,
        mut mark: NewMark,
        drawing: Drawing,
    ) -> Result<MarkId> {
        if !mark.kind.drawing() {
            return Err(invalid());
        }
        let drawing = StoredDrawing::from(drawing).fit(&mut mark)?;
        self.add_any(index, mark, None, None, Some(drawing), None)
    }

    /// Add a pen mark of several strokes in PDF user coordinates as a single undo step.
    pub fn add_ink(
        &mut self,
        index: usize,
        mut mark: NewMark,
        strokes: Vec<Vec<[f64; 2]>>,
        width: f64,
        opacity: f64,
    ) -> Result<MarkId> {
        if mark.kind != MarkKind::Ink {
            return Err(invalid());
        }
        let (points, starts) = join(strokes);
        let drawing = StoredDrawing {
            points,
            width,
            opacity,
            fill: None,
            starts,
            closed: false,
        };
        let drawing = drawing.fit(&mut mark)?;
        self.add_any(index, mark, None, None, Some(drawing), None)
    }
}

pub(super) fn recognize(d: &HDict<'_>, kind: MarkKind, limits: Limits) -> MarkKind {
    if !matches!(kind, MarkKind::Other | MarkKind::TextBox) {
        return kind;
    }
    let name = read_text(d, b"NM", limits);
    if name.starts_with(super::typed::NAME) {
        if d.get::<HName<'_>>(b"Subtype")
            .is_some_and(|s| s.as_ref() == b"Stamp")
        {
            return MarkKind::Stamp;
        }
        if d.get::<HName<'_>>(b"IT")
            .is_some_and(|s| s.as_ref() == b"FreeTextCallout")
        {
            return MarkKind::Callout;
        }
    }
    if !name.starts_with(NAME) {
        return kind;
    }
    let Some(subtype) = d.get::<HName<'_>>(b"Subtype") else {
        return kind;
    };
    match subtype.as_ref() {
        b"Ink" => MarkKind::Ink,
        b"Line"
            if d.get::<HArray<'_>>(b"LE").is_some_and(|a| {
                a.iter::<HName<'_>>()
                    .nth(1)
                    .is_some_and(|s| s.as_ref() == b"ClosedArrow")
            }) =>
        {
            MarkKind::Arrow
        }
        b"Line" => MarkKind::Line,
        b"Square" => MarkKind::Rectangle,
        b"Circle" => MarkKind::Oval,
        _ => kind,
    }
}

fn numbers(values: impl IntoIterator<Item = f64>) -> V {
    V::Array(values.into_iter().map(V::Real).collect())
}
fn rgb([r, g, b]: [u8; 3]) -> String {
    let [r, g, b] = [r, g, b].map(|v| f64::from(v) / 255.);
    format!("{r:.5} {g:.5} {b:.5}")
}

/// The strokes of a path. `starts` was checked by [`StoredDrawing::validate`].
fn split<'a>(points: &'a [[f64; 2]], starts: &[usize]) -> Vec<&'a [[f64; 2]]> {
    let mut from = 0;
    starts
        .iter()
        .copied()
        .chain([points.len()])
        .map(|next| &points[std::mem::replace(&mut from, next)..next])
        .collect()
}

/// Add a stroke to a path. A dot becomes a line without length. Returns whether a mark may have
/// that many points.
pub(super) fn append(
    points: &mut Vec<[f64; 2]>,
    starts: &mut Vec<usize>,
    mut stroke: Vec<[f64; 2]>,
) -> bool {
    if let [dot] = stroke[..] {
        stroke.push(dot);
    }
    if !points.is_empty() && !stroke.is_empty() {
        starts.push(points.len());
    }
    points.append(&mut stroke);
    points.len() <= MAX_POINTS
}

/// One list of points for several strokes, and where the later ones begin. Reading ends once
/// there are more points than a mark may have.
pub(super) fn join(
    strokes: impl IntoIterator<Item = Vec<[f64; 2]>>,
) -> (Vec<[f64; 2]>, Vec<usize>) {
    let (mut points, mut starts) = (Vec::new(), Vec::new());
    for stroke in strokes {
        if !append(&mut points, &mut starts, stroke) {
            break;
        }
    }
    (points, starts)
}

pub(super) fn pairs(values: &[f64]) -> Vec<[f64; 2]> {
    values.as_chunks::<2>().0.to_vec()
}

/// The corners of a rectangle or an oval inside its box. `inset` lists left, top, right, bottom.
pub(super) fn corners(rect: [f64; 4], inset: Option<Vec<f64>>, width: f64) -> Vec<[f64; 2]> {
    let [left, top, right, bottom] = inset
        .and_then(|v| <[f64; 4]>::try_from(v).ok())
        .unwrap_or([width * 0.5; 4]);
    let side = |low: f64, high: f64, a: f64, b: f64| {
        if low + a < high - b {
            (low + a, high - b)
        } else {
            ((low + high) * 0.5, (low + high) * 0.5)
        }
    };
    let (x, r) = side(rect[0], rect[2], left, right);
    let (y, t) = side(rect[1], rect[3], bottom, top);
    vec![[x, y], [r, t]]
}

/// A line or an arrow, by the names of its ends. An arrowhead at the start turns it around.
pub(super) fn directed(
    mut points: Vec<[f64; 2]>,
    start: &str,
    end: &str,
) -> (MarkKind, Vec<[f64; 2]>) {
    let head = |name: &str| name.ends_with("Arrow");
    if !head(start) && !head(end) {
        return (MarkKind::Line, points);
    }
    if !head(end) {
        points.reverse();
    }
    (MarkKind::Arrow, points)
}

/// The path of a comment made by any app, as far as the tools here can draw it.
pub(super) fn read(d: &HDict<'_>) -> Option<(MarkKind, StoredDrawing)> {
    if d.contains_key(b"Measure") {
        return None;
    }
    let list = |a: HArray<'_>| -> Vec<f64> { a.iter::<f64>().take(2 * MAX_POINTS + 2).collect() };
    let values = |key: &[u8]| d.get::<HArray<'_>>(key).map(list);
    let width = d
        .get::<HDict<'_>>(b"BS")
        .and_then(|b| b.get::<f64>(b"W"))
        .or_else(|| values(b"Border")?.get(2).copied())
        .unwrap_or(1.);
    let subtype = d.get::<HName<'_>>(b"Subtype")?;
    let (mut starts, mut closed) = (Vec::new(), false);
    let (kind, points) = match subtype.as_ref() {
        b"Ink" => {
            let strokes = d.get::<HArray<'_>>(b"InkList")?;
            let (points, further) = join(
                strokes
                    .iter::<HArray<'_>>()
                    .take(MAX_POINTS + 1)
                    .map(|s| pairs(&list(s))),
            );
            starts = further;
            (MarkKind::Ink, points)
        }
        b"Line" => {
            let ends: Vec<HName<'_>> = d
                .get::<HArray<'_>>(b"LE")
                .map(|a| a.iter::<HName<'_>>().take(2).collect())
                .unwrap_or_default();
            let end = |i: usize| ends.get(i).map_or("", |n| n.as_str());
            directed(pairs(&values(b"L")?), end(0), end(1))
        }
        b"Square" | b"Circle" => {
            let r = d.get::<hayro_syntax::object::Rect>(b"Rect")?;
            let rect = [
                r.x0.min(r.x1),
                r.y0.min(r.y1),
                r.x0.max(r.x1),
                r.y0.max(r.y1),
            ];
            let kind = if subtype.as_ref() == b"Square" {
                MarkKind::Rectangle
            } else {
                MarkKind::Oval
            };
            (kind, corners(rect, values(b"RD"), width))
        }
        b"Polygon" | b"PolyLine" => {
            closed = subtype.as_ref() == b"Polygon";
            (MarkKind::Other, pairs(&values(b"Vertices")?))
        }
        _ => return None,
    };
    let drawing = StoredDrawing {
        points,
        width,
        opacity: d.get::<f64>(b"CA").unwrap_or(1.),
        fill: read_color_at(d, b"IC"),
        starts,
        closed,
    };
    drawing.usable(kind).map(|drawing| (kind, drawing))
}

impl StoredDrawing {
    /// With a style that can be drawn here, unless the path itself cannot be.
    pub(super) fn usable(mut self, kind: MarkKind) -> Option<Self> {
        self.width = self.width.clamp(0.1, 100.);
        self.opacity = self.opacity.clamp(0., 1.);
        if !self.fills(kind) {
            self.fill = None;
        }
        self.validate(kind).is_ok().then_some(self)
    }

    fn fills(&self, kind: MarkKind) -> bool {
        matches!(kind, MarkKind::Rectangle | MarkKind::Oval)
            || (kind == MarkKind::Other && self.closed)
    }

    pub(super) fn strokes(&self) -> Vec<&[[f64; 2]]> {
        split(&self.points, &self.starts)
    }

    /// The box around a path in page coordinates, with the width of its line.
    pub(super) fn frame(&self, kind: MarkKind) -> [f64; 4] {
        let [x, y, r, t] = bounds(self.points.iter().map(|p| (p[0], p[1])));
        let pad = self.pad(kind);
        [x - pad, y - pad, r + pad, t + pad]
    }

    /// Put the box of `mark` around the path, and make the path relative to it.
    pub(super) fn fit(mut self, mark: &mut NewMark) -> Result<Self> {
        self.validate(mark.kind)?;
        let rect = self.frame(mark.kind);
        self.normalize(mark.kind, rect);
        let [x, y, r, t] = rect;
        mark.quads = vec![[x, t, r, t, x, y, r, y]];
        Ok(self)
    }

    /// A path in page coordinates, moved and resized with its box.
    pub(super) fn moved(mut self, kind: MarkKind, from: [f64; 4], to: [f64; 4]) -> Self {
        self.normalize(kind, from);
        self.points = self.placed(kind, to);
        self
    }

    /// The page coordinates of a path that is relative to this box.
    pub(super) fn placed(&self, kind: MarkKind, [x, y, r, t]: [f64; 4]) -> Vec<[f64; 2]> {
        let pad = self.pad(kind);
        let coord = |a: f64, b: f64, v: f64| (a + b) * 0.5 + (v - 0.5) * (b - a - 2. * pad).max(0.);
        self.points
            .iter()
            .map(|[u, v]| [coord(x, r, *u), coord(y, t, *v)])
            .collect()
    }

    pub(super) fn validate(&self, kind: MarkKind) -> Result<()> {
        let count = self.points.len();
        let shaped = match kind {
            // Every stroke has two points or more.
            MarkKind::Ink => {
                let mut from = 0;
                self.starts
                    .iter()
                    .chain([&count])
                    .all(|&next| next >= std::mem::replace(&mut from, next).saturating_add(2))
            }
            MarkKind::Other => self.starts.is_empty() && count >= if self.closed { 3 } else { 2 },
            _ => kind.drawing() && self.starts.is_empty() && count == 2,
        };
        if !shaped
            || !(2..=MAX_POINTS).contains(&count)
            || self
                .points
                .iter()
                .flatten()
                .any(|v| !v.is_finite() || v.abs() > 1e9)
            || !(0.1..=100.).contains(&self.width)
            || !(0.0..=1.).contains(&self.opacity)
        {
            return Err(invalid());
        }
        Ok(())
    }
    pub(super) fn pad(&self, kind: MarkKind) -> f64 {
        self.width * if kind == MarkKind::Arrow { 3. } else { 0.5 }
    }
    fn normalize(&mut self, kind: MarkKind, [x, y, r, t]: [f64; 4]) {
        let p = self.pad(kind);
        for point in &mut self.points {
            point[0] = if r - x > 2. * p + 0.0001 {
                (point[0] - x - p) / (r - x - 2. * p)
            } else {
                0.5
            };
            point[1] = if t - y > 2. * p + 0.0001 {
                (point[1] - y - p) / (t - y - 2. * p)
            } else {
                0.5
            };
        }
    }

    pub(super) fn show(
        &self,
        d: &mut V,
        kind: MarkKind,
        color: [u8; 3],
        rect: [f64; 4],
        builder: &mut PdfBuilder,
    ) -> Result<()> {
        self.validate(kind)?;
        let [x, y, r, t] = rect;
        let pad = self.pad(kind);
        let w = self.width;
        let points = self.placed(kind, rect);
        let subtype: &[u8] = match kind {
            MarkKind::Other if self.closed => b"Polygon",
            MarkKind::Other => b"PolyLine",
            _ => kind.subtype(),
        };
        d.dict_set(b"Subtype", V::name(subtype));
        d.dict_set(b"Rect", V::rect(x, y, r, t));
        d.dict_set(b"C", color_array(color));
        d.dict_set(b"CA", V::Real(self.opacity));
        d.dict_set(
            b"BS",
            V::Dict(vec![
                (b"W".to_vec(), V::Real(w)),
                (b"S".to_vec(), V::name(b"S")),
            ]),
        );
        let mut ops = format!("q /G gs {} RG {w:.4} w 1 J 1 j\n", rgb(color));
        let [a, b] = points[0];
        let [c, e] = points[1];
        let fill = self.fill.filter(|_| self.fills(kind));
        if let Some(fill) = fill {
            d.dict_set(b"IC", color_array(fill));
            writeln!(ops, "{} rg", rgb(fill)).unwrap();
        }
        let paint = if fill.is_some() { "B" } else { "S" };
        if matches!(kind, MarkKind::Oval | MarkKind::Rectangle) {
            d.dict_set(b"RD", numbers([pad; 4]));
            let (l, b, r, t) = (x + pad, y + pad, r - pad, t - pad);
            if kind == MarkKind::Rectangle {
                writeln!(ops, "{l:.4} {b:.4} {:.4} {:.4} re", r - l, t - b).unwrap();
            } else {
                let (cx, cy) = ((l + r) * 0.5, (b + t) * 0.5);
                let (dx, dy) = ((r - l) * 0.276142375, (t - b) * 0.276142375);
                writeln!(ops, "{r:.4} {cy:.4} m").unwrap();
                for [u, v, i, j, k, h] in [
                    [r, cy + dy, cx + dx, t, cx, t],
                    [cx - dx, t, l, cy + dy, l, cy],
                    [l, cy - dy, cx - dx, b, cx, b],
                    [cx + dx, b, r, cy - dy, r, cy],
                ] {
                    writeln!(ops, "{u:.4} {v:.4} {i:.4} {j:.4} {k:.4} {h:.4} c").unwrap();
                }
                ops.push_str("h ");
            }
            ops.push_str(paint);
        } else {
            let strokes = split(&points, &self.starts);
            let flat = |stroke: &[[f64; 2]]| numbers(stroke.iter().flatten().copied());
            if kind == MarkKind::Ink {
                let list = strokes.iter().map(|stroke| flat(stroke)).collect();
                d.dict_set(b"InkList", V::Array(list));
            } else if kind == MarkKind::Other {
                d.dict_set(b"Vertices", flat(&points));
            } else {
                d.dict_set(b"L", flat(&points));
                let end: &[u8] = if kind == MarkKind::Arrow {
                    b"ClosedArrow"
                } else {
                    b"None"
                };
                d.dict_set(b"LE", V::Array(vec![V::name(b"None"), V::name(end)]));
            }
            for stroke in strokes {
                for (i, [u, v]) in stroke.iter().enumerate() {
                    writeln!(ops, "{u:.4} {v:.4} {}", if i == 0 { "m" } else { "l" }).unwrap();
                }
            }
            if kind == MarkKind::Other && self.closed {
                ops.push_str("h ");
            }
            ops.push_str(paint);
            if kind == MarkKind::Arrow {
                let length = (c - a).hypot(e - b).max(0.001);
                let scale = (5. * w).min(length) / length;
                let (dx, dy) = ((c - a) * scale, (e - b) * scale);
                d.dict_set(b"IC", color_array(color));
                write!(
                    ops,
                    " {} rg {c:.4} {e:.4} m {:.4} {:.4} l {:.4} {:.4} l h f",
                    rgb(color),
                    c - dx + dy * 0.45,
                    e - dy - dx * 0.45,
                    c - dx - dy * 0.45,
                    e - dy + dx * 0.45
                )
                .unwrap();
            }
        }
        ops.push_str(" Q");
        let state = V::Dict(vec![
            (b"CA".to_vec(), V::Real(self.opacity)),
            (b"ca".to_vec(), V::Real(self.opacity)),
        ]);
        let resources = V::Dict(vec![(
            b"ExtGState".to_vec(),
            V::Dict(vec![(b"G".to_vec(), state)]),
        )]);
        let ap = builder.try_add_object(V::Stream {
            dict: vec![
                (b"Type".to_vec(), V::name(b"XObject")),
                (b"Subtype".to_vec(), V::name(b"Form")),
                (b"BBox".to_vec(), V::rect(x, y, r, t)),
                (b"Resources".to_vec(), resources),
            ],
            data: ops.into_bytes(),
        })?;
        d.dict_set(b"AP", V::Dict(vec![(b"N".to_vec(), V::obj_ref(ap))]));
        Ok(())
    }
}

fn array(v: Option<&V>) -> Option<&[V]> {
    if let Some(V::Array(items)) = v {
        Some(items)
    } else {
        None
    }
}
fn color(v: Option<&V>) -> Option<[u8; 3]> {
    let values: &[V; 3] = array(v)?.try_into().ok()?;
    Some(std::array::from_fn(|i| {
        (values[i].as_f64().unwrap_or_default() * 255.).round() as u8
    }))
}

/// Reconstruct from the standard keys, including the directed ends after reopening.
pub(super) fn redraw(d: &mut V, change: &Change, builder: &mut PdfBuilder) -> Result<bool> {
    let Some(V::Name(subtype)) = d.dict_get(b"Subtype") else {
        return Ok(false);
    };
    let kind = match subtype.as_slice() {
        b"Ink" => MarkKind::Ink,
        b"Line"
            if array(d.dict_get(b"LE")).and_then(|a| a.last())
                == Some(&V::name(b"ClosedArrow")) =>
        {
            MarkKind::Arrow
        }
        b"Line" => MarkKind::Line,
        b"Square" => MarkKind::Rectangle,
        b"Circle" => MarkKind::Oval,
        _ => return Ok(false),
    };
    let [x, y, r, t]: &[V; 4] = array(d.dict_get(b"Rect"))
        .and_then(|a| a.try_into().ok())
        .ok_or_else(invalid)?;
    let rect = [x, y, r, t].map(|v| v.as_f64().unwrap_or_default());
    let path = |v: Option<&V>| -> Result<Vec<[f64; 2]>> {
        array(v)
            .ok_or_else(invalid)?
            .as_chunks::<2>()
            .0
            .iter()
            .take(MAX_POINTS + 1)
            .map(|[x, y]| {
                Ok([
                    x.as_f64().ok_or_else(invalid)?,
                    y.as_f64().ok_or_else(invalid)?,
                ])
            })
            .collect()
    };
    let (points, starts) = match kind {
        MarkKind::Rectangle | MarkKind::Oval => (vec![[0., 0.], [1., 1.]], Vec::new()),
        MarkKind::Ink => {
            let strokes = array(d.dict_get(b"InkList")).ok_or_else(invalid)?;
            let strokes = strokes.iter().map(|stroke| path(Some(stroke)));
            join(strokes.collect::<Result<Vec<_>>>()?)
        }
        _ => (path(d.dict_get(b"L"))?, Vec::new()),
    };
    let mut drawing = StoredDrawing {
        points,
        width: d
            .dict_get(b"BS")
            .and_then(|v| v.dict_get(b"W"))
            .and_then(V::as_f64)
            .unwrap_or(1.),
        opacity: d.dict_get(b"CA").and_then(V::as_f64).unwrap_or(1.),
        fill: color(d.dict_get(b"IC")),
        starts,
        closed: false,
    };
    drawing.validate(kind)?;
    if !matches!(kind, MarkKind::Rectangle | MarkKind::Oval) {
        drawing.normalize(kind, rect);
    }
    let ink = change
        .color
        .or_else(|| color(d.dict_get(b"C")))
        .unwrap_or_default();
    drawing.show(
        d,
        kind,
        ink,
        change.quad.map_or(rect, |q| quads_bounds(&[q])),
        builder,
    )?;
    Ok(true)
}
