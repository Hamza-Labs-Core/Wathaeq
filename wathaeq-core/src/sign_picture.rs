// SPDX-License-Identifier: MPL-2.0
//! A picture of a signature: drawn, typed or from an image file. It is put on the page as a
//! stamp. It proves nothing about who signed, unlike a certificate signature.

use crate::error::{Error, Result};
use crate::image_io::{decode_image, DecodedImage};
use crate::limits::Limits;
use crate::overlay::form_text::TextFont;
use crate::writer::{PdfBuilder, PdfVal};
use std::fmt::Write;
use std::sync::Arc;

/// Most points kept of a drawn signature.
const MAX_POINTS: usize = 20_000;
/// Longest typed signature, in characters.
const MAX_TYPED: usize = 200;
/// First line of a kept signature.
const HEAD: &str = "wathaeq-signature 1 ";

/// What a signature looks like.
#[derive(Debug, Clone)]
pub enum SignPicture {
    /// Pen strokes, in the units of the pad they were drawn on, `y` growing downwards.
    Drawn {
        /// Points of each stroke.
        strokes: Vec<Vec<(f32, f32)>>,
        /// Pen width.
        width: f32,
        /// Ink.
        ink: [u8; 3],
    },
    /// A name written with a handwriting font.
    Typed {
        /// The name.
        text: String,
        /// TrueType font.
        font: Arc<[u8]>,
        /// Ink.
        ink: [u8; 3],
    },
    /// An image, as it is.
    Image {
        /// The file.
        file: Arc<[u8]>,
        /// Its decoded pixels.
        image: Arc<DecodedImage>,
    },
}

impl PartialEq for SignPicture {
    fn eq(&self, other: &Self) -> bool {
        self.to_bytes() == other.to_bytes()
    }
}

/// Drawing operators, resources and size of an appearance.
pub(crate) struct Drawing {
    pub(crate) content: Vec<u8>,
    pub(crate) resources: PdfVal,
    pub(crate) size: (f64, f64),
}

fn nothing() -> Error {
    Error::InvalidPdf("the signature is empty".into())
}

/// Points as a smooth line: curves that meet halfway between the points.
fn smooth(points: &[(f32, f32)], mut put: impl FnMut(&str, &[(f32, f32)])) {
    let half = |a: (f32, f32), b: (f32, f32)| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let Some(&first) = points.first() else { return };
    put("M", &[first]);
    if points.len() < 3 {
        // A dot is a line to itself, which a round pen still shows.
        put("L", &[*points.last().unwrap_or(&first)]);
        return;
    }
    let mut at = first;
    for pair in points[1..].windows(2) {
        let end = half(pair[0], pair[1]);
        let toward = |p: (f32, f32)| {
            let c = pair[0];
            (p.0 + (c.0 - p.0) * 2.0 / 3.0, p.1 + (c.1 - p.1) * 2.0 / 3.0)
        };
        put("C", &[toward(at), toward(end), end]);
        at = end;
    }
    put("L", &[points[points.len() - 1]]);
}

/// Strokes as path commands for the window, in the pad's units.
pub fn stroke_commands(strokes: &[Vec<(f32, f32)>]) -> String {
    let mut out = String::new();
    for stroke in strokes {
        smooth(stroke, |op, points| {
            out.push_str(op);
            for (x, y) in points {
                let _ = write!(out, " {x:.2} {y:.2}");
            }
            out.push(' ');
        });
    }
    out
}

fn bounds(strokes: &[Vec<(f32, f32)>]) -> Option<[f32; 4]> {
    strokes.iter().flatten().fold(None, |b, &(x, y)| {
        let [x0, y0, x1, y1] = b.unwrap_or([x, y, x, y]);
        Some([x0.min(x), y0.min(y), x1.max(x), y1.max(y)])
    })
}

impl SignPicture {
    /// A signature from an image file: PNG, JPEG, WebP or TIFF.
    pub fn image(file: Vec<u8>, limits: Limits) -> Result<Self> {
        let image = Arc::new(decode_image(&file, limits)?);
        Ok(Self::Image {
            file: file.into(),
            image,
        })
    }

    /// The same signature without anything that cannot be drawn, or an error when nothing
    /// is left.
    pub fn checked(self) -> Result<Self> {
        match self {
            Self::Drawn {
                strokes,
                width,
                ink,
            } => {
                let mut left = MAX_POINTS;
                let strokes: Vec<Vec<_>> = strokes
                    .into_iter()
                    .map(|s| {
                        let kept: Vec<_> = s
                            .into_iter()
                            .filter(|(x, y)| x.is_finite() && y.is_finite())
                            .take(left)
                            .collect();
                        left -= kept.len();
                        kept
                    })
                    .filter(|s| !s.is_empty())
                    .collect();
                if strokes.is_empty() || !(width.is_finite() && width > 0.0) {
                    return Err(nothing());
                }
                Ok(Self::Drawn {
                    strokes,
                    width,
                    ink,
                })
            }
            Self::Typed { text, font, ink } => {
                let text: String = text
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .take(MAX_TYPED)
                    .collect();
                let text = text.trim().to_string();
                if text.is_empty() {
                    return Err(nothing());
                }
                let typed = Self::Typed { text, font, ink };
                // Fails when the font lacks a letter.
                typed.size()?;
                Ok(typed)
            }
            image => Ok(image),
        }
    }

    /// Width and height, in units that only mean something to each other.
    pub fn size(&self) -> Result<(f32, f32)> {
        match self {
            Self::Drawn { strokes, width, .. } => {
                let [x0, y0, x1, y1] = bounds(strokes).ok_or_else(nothing)?;
                Ok((x1 - x0 + width * 2.0, y1 - y0 + width * 2.0))
            }
            Self::Image { image, .. } => Ok((image.width as f32, image.height as f32)),
            Self::Typed { .. } => {
                let size = self.draw(&mut PdfBuilder::try_with_start_after(0)?)?.size;
                Ok((size.0 as f32, size.1 as f32))
            }
        }
    }

    /// Draw the signature on a box from the origin up to the returned size.
    pub(crate) fn draw(&self, builder: &mut PdfBuilder) -> Result<Drawing> {
        let color = |[r, g, b]: [u8; 3]| {
            [r, g, b]
                .map(|c| format!("{:.4}", f64::from(c) / 255.0))
                .join(" ")
        };
        match self {
            Self::Drawn {
                strokes,
                width,
                ink,
            } => {
                let [x0, _, _, y1] = bounds(strokes).ok_or_else(nothing)?;
                let (w, h) = self.size()?;
                let mut out = format!("q\n{} RG {width:.3} w 1 J 1 j\n", color(*ink));
                for stroke in strokes {
                    smooth(stroke, |op, points| {
                        for (x, y) in points {
                            let _ = write!(out, "{:.3} {:.3} ", x - x0 + width, y1 - y + width);
                        }
                        out.push_str(match op {
                            "M" => "m\n",
                            "L" => "l\n",
                            _ => "c\n",
                        });
                    });
                    out.push_str("S\n");
                }
                out.push('Q');
                Ok(Drawing {
                    content: out.into_bytes(),
                    resources: PdfVal::Dict(Vec::new()),
                    size: (f64::from(w), f64::from(h)),
                })
            }
            Self::Typed { text, font, ink } => {
                const SIZE: f64 = 100.0;
                const MARGIN: f64 = 4.0;
                let mut pen = TextFont::new(builder, font)?;
                let [x0, y0, x1, y1] = pen.extent(text)?.map(|v| v * SIZE);
                if !(x1 > x0 && y1 > y0) {
                    return Err(nothing());
                }
                let ops = pen.line(text, SIZE, MARGIN - x0, MARGIN - y0)?;
                let (name, font) = pen.resource();
                let fonts = PdfVal::Dict(vec![(name.as_bytes().to_vec(), PdfVal::obj_ref(font))]);
                pen.finish(builder)?;
                Ok(Drawing {
                    content: format!("q\n{} rg\n{ops}\nQ", color(*ink)).into_bytes(),
                    resources: PdfVal::Dict(vec![(b"Font".to_vec(), fonts)]),
                    size: (x1 - x0 + 2.0 * MARGIN, y1 - y0 + 2.0 * MARGIN),
                })
            }
            Self::Image { image, .. } => {
                let id = builder.try_embed_image_xobject(image)?;
                let (w, h) = (f64::from(image.width), f64::from(image.height));
                let images = PdfVal::Dict(vec![(b"Im0".to_vec(), PdfVal::obj_ref(id))]);
                Ok(Drawing {
                    content: format!("q\n{w} 0 0 {h} 0 0 cm\n/Im0 Do\nQ").into_bytes(),
                    resources: PdfVal::Dict(vec![(b"XObject".to_vec(), images)]),
                    size: (w, h),
                })
            }
        }
    }

    /// The signature as a file to keep.
    pub fn to_bytes(&self) -> Vec<u8> {
        let hue = |[r, g, b]: [u8; 3]| format!("{r} {g} {b}");
        match self {
            Self::Drawn {
                strokes,
                width,
                ink,
            } => {
                let mut out = format!("{HEAD}drawn {} {width}\n", hue(*ink));
                for stroke in strokes {
                    for (x, y) in stroke {
                        let _ = write!(out, "{x:.2} {y:.2} ");
                    }
                    out.push('\n');
                }
                out.into_bytes()
            }
            Self::Typed { text, ink, .. } => {
                format!("{HEAD}typed {}\n{text}", hue(*ink)).into_bytes()
            }
            Self::Image { file, .. } => {
                let mut out = format!("{HEAD}image\n").into_bytes();
                out.extend_from_slice(file);
                out
            }
        }
    }

    /// Read a kept signature. `font` is the handwriting font for a typed one.
    pub fn from_bytes(bytes: &[u8], font: &Arc<[u8]>, limits: Limits) -> Result<Self> {
        let broken = || Error::InvalidPdf("the kept signature cannot be read".into());
        let end = bytes.iter().position(|b| *b == b'\n').ok_or_else(broken)?;
        let head = std::str::from_utf8(&bytes[..end]).map_err(|_| broken())?;
        let rest = &bytes[end + 1..];
        let mut words = head.strip_prefix(HEAD).ok_or_else(broken)?.split(' ');
        let kind = words.next().ok_or_else(broken)?;
        if kind == "image" {
            return Self::image(rest.to_vec(), limits);
        }
        let mut ink = [0u8; 3];
        for c in &mut ink {
            *c = words.next().and_then(|w| w.parse().ok()).ok_or_else(broken)?;
        }
        let text = std::str::from_utf8(rest).map_err(|_| broken())?;
        match kind {
            "typed" => Self::Typed {
                text: text.into(),
                font: Arc::clone(font),
                ink,
            },
            "drawn" => {
                let width = words.next().and_then(|w| w.parse().ok()).ok_or_else(broken)?;
                let strokes = text
                    .lines()
                    .map(|line| {
                        let values = line
                            .split_whitespace()
                            .map(str::parse)
                            .collect::<std::result::Result<Vec<f32>, _>>()
                            .map_err(|_| broken())?;
                        Ok(values.as_chunks::<2>().0.iter().map(|&[x, y]| (x, y)).collect())
                    })
                    .collect::<Result<_>>()?;
                Self::Drawn {
                    strokes,
                    width,
                    ink,
                }
            }
            _ => return Err(broken()),
        }
        .checked()
    }
}
