// SPDX-License-Identifier: MPL-2.0
//! Review strokes. Keep the path relative to its box so a resize changes both
//! the standard geometry and the normal appearance in exactly the same way.
use super::{
    bounds, color_array, quads_bounds, read_text, Change, EditSession, Error, HDict, HName, Limits,
    MarkId, MarkKind, NewMark, PdfBuilder, PdfVal as V, Result,
};
use std::fmt::Write;

const MAX_POINTS: usize = 32_768;

/// Stroke style and path. Supply PDF user coordinates to [EditSession::add_drawing].
#[derive(Clone, Debug, PartialEq)]
pub struct Drawing {
    /// One stroke, or the two opposite corners / directed endpoints.
    pub points: Vec<[f64; 2]>,
    /// Thickness in user units.
    pub width: f64,
    /// Both stroking and nonstroking alpha, from zero to one.
    pub opacity: f64,
    /// Interior of rectangles and ovals.
    pub fill: Option<[u8; 3]>,
}
packed!(struct Drawing { points, width, opacity, fill });

fn invalid() -> Error {
    Error::InvalidPdf("invalid annotation path or style".into())
}

impl EditSession {
    /// Add one stroke or shape as a single undo step. The path determines the mark's bounds.
    pub fn add_drawing(
        &mut self,
        index: usize,
        mut mark: NewMark,
        mut drawing: Drawing,
    ) -> Result<MarkId> {
        drawing.validate(mark.kind)?;
        let [x, y, r, t] = bounds(drawing.points.iter().map(|p| (p[0], p[1])));
        let pad = drawing.pad(mark.kind);
        let rect = [x - pad, y - pad, r + pad, t + pad];
        drawing.normalize(mark.kind, rect);
        let [x, y, r, t] = rect;
        mark.quads = vec![[x, t, r, t, x, y, r, y]];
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
    if !name.starts_with("wathaeq-draw-") {
        return kind;
    }
    let Some(subtype) = d.get::<HName<'_>>(b"Subtype") else {
        return kind;
    };
    match subtype.as_ref() {
        b"Ink" => MarkKind::Ink,
        b"Line"
            if d.get::<super::HArray<'_>>(b"LE").is_some_and(|a| {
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
impl Drawing {
    fn validate(&self, kind: MarkKind) -> Result<()> {
        if !kind.drawing()
            || !(2..=MAX_POINTS).contains(&self.points.len())
            || (kind != MarkKind::Ink && self.points.len() != 2)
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
    fn pad(&self, kind: MarkKind) -> f64 {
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
        let coord = |a: f64, b: f64, v: f64| (a + b) * 0.5 + (v - 0.5) * (b - a - 2. * pad).max(0.);
        let points: Vec<_> = self
            .points
            .iter()
            .map(|[u, v]| [coord(x, r, *u), coord(y, t, *v)])
            .collect();
        d.dict_set(b"Subtype", V::name(kind.subtype()));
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
        if matches!(kind, MarkKind::Oval | MarkKind::Rectangle) {
            if let Some(fill) = self.fill {
                d.dict_set(b"IC", color_array(fill));
                writeln!(ops, "{} rg", rgb(fill)).unwrap();
            }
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
            ops.push_str(if self.fill.is_some() { "B" } else { "S" });
        } else {
            let path = numbers(points.iter().flatten().copied());
            if kind == MarkKind::Ink {
                d.dict_set(b"InkList", V::Array(vec![path]));
            } else {
                d.dict_set(b"L", path);
                let end: &[u8] = if kind == MarkKind::Arrow {
                    b"ClosedArrow"
                } else {
                    b"None"
                };
                d.dict_set(b"LE", V::Array(vec![V::name(b"None"), V::name(end)]));
            }
            writeln!(ops, "{a:.4} {b:.4} m").unwrap();
            for [u, v] in &points[1..] {
                writeln!(ops, "{u:.4} {v:.4} l").unwrap();
            }
            ops.push('S');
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
    let path = match kind {
        MarkKind::Ink => array(d.dict_get(b"InkList")).and_then(|a| a.first()),
        _ => d.dict_get(b"L"),
    };
    let points = if matches!(kind, MarkKind::Rectangle | MarkKind::Oval) {
        vec![[0., 0.], [1., 1.]]
    } else {
        array(path)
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
            .collect::<Result<_>>()?
    };
    let mut drawing = Drawing {
        points,
        width: d
            .dict_get(b"BS")
            .and_then(|v| v.dict_get(b"W"))
            .and_then(V::as_f64)
            .unwrap_or(1.),
        opacity: d.dict_get(b"CA").and_then(V::as_f64).unwrap_or(1.),
        fill: color(d.dict_get(b"IC")),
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
