// SPDX-License-Identifier: MPL-2.0
//! Dimension annotations and rectilinear measure dictionaries (ISO 32000-1, tables 261–263).

use super::{
    bounds, color_array, typed, Document, EditSession, Error, HDict, HName, MarkId, MarkKind,
    NewMark, PdfBuilder, PdfVal as V, Result,
};
use std::fmt::Write;

/// Units used both for the number formats and for the page rulers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Millimetres,
    Centimetres,
    Metres,
    Inches,
    Feet,
    Points,
}
packed!(enum Unit {
    0: Millimetres {}, 1: Centimetres {}, 2: Metres {}, 3: Inches {}, 4: Feet {}, 5: Points {},
});

impl Unit {
    /// Units per 1/72 inch.
    pub fn per_point(self) -> f64 {
        match self {
            Self::Millimetres => 25.4 / 72.,
            Self::Centimetres => 2.54 / 72.,
            Self::Metres => 0.0254 / 72.,
            Self::Inches => 1. / 72.,
            Self::Feet => 1. / 864.,
            Self::Points => 1.,
        }
    }

    pub fn symbol(self, arabic: bool) -> &'static str {
        let (en, ar) = match self {
            Self::Millimetres => ("mm", "مم"),
            Self::Centimetres => ("cm", "سم"),
            Self::Metres => ("m", "م"),
            Self::Inches => ("in", "بوصة"),
            Self::Feet => ("ft", "قدم"),
            Self::Points => ("pt", "نقطة"),
        };
        if arabic {
            ar
        } else {
            en
        }
    }
}

fn decimal_places(value: f64) -> usize {
    if value > 0. && value < 1. {
        (2. - value.log10().floor()).min(14.) as usize
    } else {
        2
    }
}

/// Format a ruler tick or a dimension, without losing small areas to rounding.
pub fn number(value: f64, arabic: bool) -> String {
    let precision = decimal_places(value);
    let formatted = format!("{value:.precision$}");
    let text = formatted.trim_end_matches('0').trim_end_matches('.');
    if !arabic {
        return text.to_owned();
    }
    text.chars()
        .map(|c| match c {
            '.' => '٫',
            '0'..='9' => char::from_u32(0x660 + c as u32 - '0' as u32).unwrap_or(c),
            _ => c,
        })
        .collect()
}

impl Document {
    /// Physical points in one default user space unit on this page.
    pub fn points_per_unit(&self, page: usize) -> Result<f64> {
        self.page_info(page)?;
        let raw = self.raw_pdf().pages()[page].raw();
        let unit = raw.get::<f64>(b"UserUnit").unwrap_or(1.);
        if unit.is_finite() && unit > 0. && unit <= 75000. {
            Ok(unit)
        } else {
            Err(invalid())
        }
    }
}

/// The vertices are in PDF user space. A scale of 100 means a 1:100 plan.
#[derive(Debug, Clone, PartialEq)]
pub struct Measurement {
    pub points: Vec<[f64; 2]>,
    pub unit: Unit,
    pub scale: f64,
    pub points_per_unit: f64,
}
packed!(struct Measurement { points, unit, scale, points_per_unit });

fn invalid() -> Error {
    Error::InvalidPdf("invalid measurement geometry or scale".into())
}

pub(super) fn recognize(dict: &HDict<'_>) -> Option<MarkKind> {
    if !dict.contains_key(b"Measure") {
        return None;
    }
    let subtype = dict.get::<HName<'_>>(b"Subtype")?;
    let intent = dict.get::<HName<'_>>(b"IT")?;
    match (subtype.as_ref(), intent.as_ref()) {
        (b"Line", b"LineDimension") => Some(MarkKind::Distance),
        (b"PolyLine", b"PolyLineDimension") => Some(MarkKind::Perimeter),
        (b"Polygon", b"PolygonDimension") => Some(MarkKind::Area),
        _ => None,
    }
}

impl Measurement {
    fn factor(&self) -> f64 {
        self.unit.per_point() * self.scale * self.points_per_unit
    }

    /// A polyline follows the path as drawn. Only a polygon implicitly closes.
    pub fn value(&self, kind: MarkKind) -> Result<f64> {
        if !(2..=4096).contains(&self.points.len())
            || self
                .points
                .iter()
                .flatten()
                .any(|v| !v.is_finite() || v.abs() > 1e9)
            || !(0.001..=1e6).contains(&self.scale)
            || !(self.points_per_unit > 0. && self.points_per_unit <= 75000.)
        {
            return Err(invalid());
        }
        let factor = self.factor();
        let value = match kind {
            MarkKind::Area if self.points.len() >= 3 => {
                // Triangulate around a local origin to avoid cancellation on offset crop boxes.
                let [x, y] = self.points[0];
                self.points[1..]
                    .windows(2)
                    .map(|pair| {
                        let ([a, b], [c, d]) = (pair[0], pair[1]);
                        (a - x) * (d - y) - (b - y) * (c - x)
                    })
                    .sum::<f64>()
                    .abs()
                    * 0.5
                    * factor
                    * factor
            }
            MarkKind::Perimeter | MarkKind::Distance
                if kind == MarkKind::Perimeter || self.points.len() == 2 =>
            {
                self.points
                    .windows(2)
                    .map(|pair| {
                        let ([a, b], [c, d]) = (pair[0], pair[1]);
                        (c - a).hypot(d - b)
                    })
                    .sum::<f64>()
                    * factor
            }
            _ => return Err(invalid()),
        };
        if value.is_finite() && value > 0. {
            Ok(value)
        } else {
            Err(invalid())
        }
    }

    pub fn label(&self, kind: MarkKind, arabic: bool) -> Result<String> {
        let amount = number(self.value(kind)?, arabic);
        let unit = self.unit.symbol(arabic);
        let power = if kind == MarkKind::Area { "²" } else { "" };
        Ok(format!("{amount} {unit}{power}"))
    }

    fn dictionary(&self, kind: MarkKind) -> Result<V> {
        let unit = self.unit.symbol(false);
        let value = self.value(kind)?;
        let precision = decimal_places(value).min(9) as u32;
        let format = |symbol: &str, conversion| {
            V::Array(vec![V::Dict(vec![
                (b"Type".to_vec(), V::name(b"NumberFormat")),
                (b"U".to_vec(), V::text_str(symbol)),
                (b"C".to_vec(), V::Real(conversion)),
                (b"F".to_vec(), V::name(b"D")),
                (b"D".to_vec(), V::Int(10i64.pow(precision))),
            ])])
        };
        // D starts in the largest unit of X, A in that unit squared. Applying the
        // plan scale again here would double-scale dimensions in other readers.
        Ok(V::Dict(vec![
            (b"Type".to_vec(), V::name(b"Measure")),
            (b"Subtype".to_vec(), V::name(b"RL")),
            (
                b"R".to_vec(),
                V::text_str(&format!("1 {unit} = {} {unit}", self.scale)),
            ),
            (b"X".to_vec(), format(unit, self.factor())),
            (b"D".to_vec(), format(unit, 1.)),
            (b"A".to_vec(), format(&format!("{unit}²"), 1.)),
        ]))
    }

    pub(super) fn annotation(
        &self,
        mark: &NewMark,
        name: &str,
        page: (u32, u16),
        builder: &mut PdfBuilder,
        writer: &mut typed::Writer,
    ) -> Result<V> {
        let dictionary = self.dictionary(mark.kind)?;
        let (intent, subject): (&[u8], _) = match mark.kind {
            MarkKind::Distance => (b"LineDimension", "Distance"),
            MarkKind::Perimeter => (b"PolyLineDimension", "Perimeter"),
            MarkKind::Area => (b"PolygonDimension", "Area"),
            _ => return Err(invalid()),
        };
        let [r, g, b] = mark.color.map(|c| f64::from(c) / 255.);
        let mut ops = format!("q {r:.4} {g:.4} {b:.4} RG 1.35 w 1 J 1 j\n");
        for (i, [x, y]) in self.points.iter().enumerate() {
            writeln!(ops, "{x:.5} {y:.5} {}", if i == 0 { "m" } else { "l" }).unwrap();
        }
        if mark.kind == MarkKind::Area {
            ops.push_str("h ");
        }
        ops.push_str("S\n");
        for [x, y] in &self.points {
            writeln!(ops, "{:.5} {:.5} 3 3 re S", x - 1.5, y - 1.5).unwrap();
        }
        let [x, y, right, top] = bounds(self.points.iter().map(|p| (p[0], p[1])));
        let mut rect = [x - 3., y - 3., right + 3., top + 3.];
        let mut resources = V::Dict(Vec::new());
        if cfg!(feature = "write-text") {
            let font = writer.font(builder)?;
            let width = font.width(&mark.text)? * 10.;
            let left = (x + right - width) * 0.5;
            let base = (y + top) * 0.5 + 5.;
            rect[0] = rect[0].min(left - 3.);
            rect[2] = rect[2].max(left + width + 3.);
            rect[3] = rect[3].max(base + 13.);
            writeln!(
                ops,
                "1 g {:.5} {:.5} {:.5} 16 re f 0.1 g",
                left - 2.,
                base - 4.,
                width + 4.
            )
            .unwrap();
            ops.push_str(&font.line(builder, &mark.text, 10., left, base)?);
            resources.dict_set(b"Font", font.resources());
        }
        ops.push_str("\nQ");
        let rect = V::rect(rect[0], rect[1], rect[2], rect[3]);
        let ap = builder.try_add_object(V::Stream {
            dict: vec![
                (b"Type".to_vec(), V::name(b"XObject")),
                (b"Subtype".to_vec(), V::name(b"Form")),
                (b"BBox".to_vec(), rect.clone()),
                (b"Resources".to_vec(), resources),
            ],
            data: ops.into_bytes(),
        })?;
        let mut d = V::Dict(Vec::new());
        d.dict_set(b"Type", V::name(b"Annot"));
        d.dict_set(b"Subtype", V::name(mark.kind.subtype()));
        d.dict_set(b"IT", V::name(intent));
        d.dict_set(b"Subj", V::text_str(subject));
        d.dict_set(b"Measure", dictionary);
        d.dict_set(
            if mark.kind == MarkKind::Distance {
                b"L"
            } else {
                b"Vertices"
            },
            V::Array(self.points.iter().flatten().copied().map(V::Real).collect()),
        );
        if mark.kind == MarkKind::Distance {
            d.dict_set(b"Cap", V::Bool(true));
            d.dict_set(b"CP", V::name(b"Top"));
        }
        d.dict_set(b"Rect", rect);
        d.dict_set(b"C", color_array(mark.color));
        d.dict_set(b"F", V::Int(4));
        d.dict_set(b"P", V::Ref(page.0, page.1));
        d.dict_set(b"NM", V::text_str(name));
        d.dict_set(b"T", V::text_str(&mark.author));
        d.dict_set(b"M", V::text_str(&mark.date));
        d.dict_set(b"CreationDate", V::text_str(&mark.date));
        d.dict_set(b"Contents", V::text_str(&mark.text));
        d.dict_set(b"AP", V::Dict(vec![(b"N".to_vec(), V::obj_ref(ap))]));
        Ok(d)
    }
}

impl EditSession {
    /// Add the path and its scale to the same undo checkpoint.
    #[tracing::instrument(level="debug",skip_all,fields(page=index,kind=?mark.kind,vertices=measurement.points.len(),scale=measurement.scale,unit=?measurement.unit))]
    pub fn add_measurement(
        &mut self,
        index: usize,
        mut mark: NewMark,
        measurement: Measurement,
        arabic: bool,
    ) -> Result<MarkId> {
        mark.text = measurement.label(mark.kind, arabic)?;
        let [x, y, r, t] = bounds(measurement.points.iter().map(|p| (p[0], p[1])));
        mark.quads = vec![[
            x - 3.,
            t + 3.,
            r + 3.,
            t + 3.,
            x - 3.,
            y - 3.,
            r + 3.,
            y - 3.,
        ]];
        self.add_any(index, mark, None, None, None, Some(measurement))
    }
}
