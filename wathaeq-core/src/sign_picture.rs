// SPDX-License-Identifier: MPL-2.0
//! A picture of a signature: drawn, typed or from an image file. It is put on the page as a
//! stamp. It proves nothing about who signed, unlike a certificate signature.

use crate::error::{Error, Result};
use crate::handwriting::{lacks, write_line};
use crate::image_io::{decode_image, DecodedImage, ImageColor};
use crate::limits::Limits;
use crate::writer::{PdfBuilder, PdfVal};
use std::fmt::Write;
use std::sync::Arc;

/// Most points kept of a drawn signature.
const MAX_POINTS: usize = 20_000;
/// Longest typed signature, in characters.
const MAX_TYPED: usize = 200;
/// Letter size of a typed signature, and the room around it.
const TYPED_SIZE: f32 = 100.0;
const MARGIN: f32 = 4.0;
/// Longest side kept of a picture, in pixels. That is sharp in print at any size it has here.
const MAX_SIDE: usize = 1600;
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
        /// How a camera was held, 1 to 8 as in EXIF.
        turn: u8,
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

/// How to turn a photo so that it stands upright: its EXIF orientation, or 1.
fn upright(jpeg: &[u8]) -> u8 {
    fn find(jpeg: &[u8]) -> Option<u8> {
        let mut at = 2;
        loop {
            let head = jpeg.get(at..at + 4)?;
            // Segments up to the picture itself.
            if head[0] != 0xFF || matches!(head[1], 0xD9 | 0xDA) {
                return None;
            }
            let len = usize::from(u16::from_be_bytes([head[2], head[3]]));
            let body = jpeg.get(at + 4..at + 2 + len)?;
            at += 2 + len;
            let Some(tiff) = body.strip_prefix(b"Exif\0\0").filter(|_| head[1] == 0xE1) else {
                continue;
            };
            let big = tiff.starts_with(b"MM");
            let n16 = |at: usize| {
                let b = [*tiff.get(at)?, *tiff.get(at + 1)?];
                Some(if big { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) })
            };
            let (a, b) = (usize::from(n16(4)?), usize::from(n16(6)?));
            let table = if big { (a << 16) | b } else { (b << 16) | a };
            if table > tiff.len() {
                return None;
            }
            return (0..usize::from(n16(table)?))
                .map(|i| table + 2 + i * 12)
                .find(|e| n16(*e) == Some(0x0112))
                .and_then(|e| u8::try_from(n16(e + 8)?).ok());
        }
    }
    find(jpeg).filter(|t| (1..=8).contains(t)).unwrap_or(1)
}

/// Fewer pixels and shades for a signature: large pictures are scaled down, and what cannot
/// be seen has no colour.
fn lighter(mut image: DecodedImage) -> DecodedImage {
    let channels = image.color.channels();
    let (w, h) = (image.width as usize, image.height as usize);
    if image.raw_jpeg.is_some() || image.pixels.len() != w * h * channels {
        return image;
    }
    let step = w.max(h).div_ceil(MAX_SIDE);
    if step > 1 {
        let (nw, nh) = (w.div_ceil(step), h.div_ceil(step));
        let mut pixels = Vec::with_capacity(nw * nh * channels);
        let mut alpha = image.alpha.as_ref().map(|_| Vec::with_capacity(nw * nh));
        for y in 0..nh {
            for x in 0..nw {
                let (mut sum, mut seen, mut count) = ([0u64; 4], 0u64, 0u64);
                for at in (y * step..((y + 1) * step).min(h))
                    .flat_map(|y| (x * step..((x + 1) * step).min(w)).map(move |x| y * w + x))
                {
                    let a = image.alpha.as_ref().map_or(255, |a| u64::from(a[at]));
                    for (total, v) in sum.iter_mut().zip(&image.pixels[at * channels..][..channels]) {
                        *total += u64::from(*v) * a;
                    }
                    seen += a;
                    count += 1;
                }
                pixels.extend(sum[..channels].iter().map(|v| (v / seen.max(1)) as u8));
                if let Some(alpha) = &mut alpha {
                    alpha.push((seen / count.max(1)) as u8);
                }
            }
        }
        image.width = nw as u32;
        image.height = nh as u32;
        image.pixels = pixels;
        image.alpha = alpha;
    }
    if let Some(alpha) = &image.alpha {
        for (pixel, a) in image.pixels.chunks_exact_mut(channels).zip(alpha) {
            if *a == 0 {
                pixel.fill(0);
            }
        }
    }
    let grey = image.color == ImageColor::Rgb
        && image.pixels.as_chunks::<3>().0.iter().all(|[r, g, b]| r == g && g == b);
    if grey {
        image.pixels = image.pixels.iter().step_by(3).copied().collect();
        image.color = ImageColor::Gray;
    }
    image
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
        let image = Arc::new(lighter(decode_image(&file, limits)?));
        let turn = if image.raw_jpeg.is_some() { upright(&file) } else { 1 };
        Ok(Self::Image {
            file: file.into(),
            image,
            turn,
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

    /// The first letter of a typed signature that its font does not have.
    pub fn missing_letter(&self) -> Option<char> {
        match self {
            Self::Typed { text, font, .. } => lacks(font, text),
            _ => None,
        }
    }

    /// Width and height, in units that only mean something to each other.
    pub fn size(&self) -> Result<(f32, f32)> {
        match self {
            Self::Drawn { strokes, width, .. } => {
                let [x0, y0, x1, y1] = bounds(strokes).ok_or_else(nothing)?;
                Ok((x1 - x0 + width * 2.0, y1 - y0 + width * 2.0))
            }
            Self::Image { image, turn, .. } => {
                let (w, h) = (image.width as f32, image.height as f32);
                Ok(if *turn > 4 { (h, w) } else { (w, h) })
            }
            Self::Typed { text, font, .. } => {
                let [x0, y0, x1, y1] = write_line(font, text, TYPED_SIZE)?.bounds;
                Ok((x1 - x0 + 2.0 * MARGIN, y1 - y0 + 2.0 * MARGIN))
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
                let line = write_line(font, text, TYPED_SIZE)?;
                let [x0, y0, x1, y1] = line.bounds;
                let (x, y) = (MARGIN - x0, MARGIN - y0);
                let content = format!(
                    "q\n1 0 0 1 {x:.3} {y:.3} cm\n{} rg\n{}f\nQ",
                    color(*ink),
                    line.path
                );
                Ok(Drawing {
                    content: content.into_bytes(),
                    resources: PdfVal::Dict(Vec::new()),
                    size: (
                        f64::from(x1 - x0 + 2.0 * MARGIN),
                        f64::from(y1 - y0 + 2.0 * MARGIN),
                    ),
                })
            }
            Self::Image { image, turn, .. } => {
                let id = builder.embed_image_with_limits(image, Limits::attachment())?;
                let (w, h) = self.size()?;
                let cm = match turn {
                    2 => [-w, 0., 0., h, w, 0.],
                    3 => [-w, 0., 0., -h, w, h],
                    4 => [w, 0., 0., -h, 0., h],
                    5 => [0., -h, -w, 0., w, h],
                    6 => [0., -h, w, 0., 0., h],
                    7 => [0., h, w, 0., 0., 0.],
                    8 => [0., h, -w, 0., w, 0.],
                    _ => [w, 0., 0., h, 0., 0.],
                }
                .map(|v| v.to_string())
                .join(" ");
                let images = PdfVal::Dict(vec![(b"Im0".to_vec(), PdfVal::obj_ref(id))]);
                Ok(Drawing {
                    content: format!("q\n{cm} cm\n/Im0 Do\nQ").into_bytes(),
                    resources: PdfVal::Dict(vec![(b"XObject".to_vec(), images)]),
                    size: (f64::from(w), f64::from(h)),
                })
            }
        }
    }

    /// A PDF of one page that is just the signature, to look at before it is placed.
    pub fn page(&self, limits: Limits) -> Result<Vec<u8>> {
        let mut pdf = PdfBuilder::new();
        let drawing = self.draw(&mut pdf)?;
        let content = pdf.try_add_object(PdfVal::Stream {
            dict: Vec::new(),
            data: drawing.content,
        })?;
        let pages = pdf.try_alloc_id()?;
        let page = pdf.try_add_object(PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Page")),
            (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
            (
                b"MediaBox".to_vec(),
                PdfVal::rect(0.0, 0.0, drawing.size.0, drawing.size.1),
            ),
            (b"Resources".to_vec(), drawing.resources),
            (b"Contents".to_vec(), PdfVal::obj_ref(content)),
        ]))?;
        pdf.set_object(
            pages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(page)])),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        let root = pdf.try_add_object(PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Catalog")),
            (b"Pages".to_vec(), PdfVal::obj_ref(pages)),
        ]))?;
        pdf.set_catalog_id(root);
        pdf.finish_compact(limits)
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
