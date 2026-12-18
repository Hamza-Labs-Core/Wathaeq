// SPDX-License-Identifier: MPL-2.0
use super::{budget, invalid, FieldSlot};
use crate::{image_io, overlay, Document, ImageColor, Limits, PdfBuilder, PdfVal as V, Result};
use hayro_syntax::{
    object::{Dict, MaybeRef, Object, ObjectIdentifier},
    xref::XRef,
};
use std::collections::HashSet;
use std::fmt::Write;

/// Optional layers painted from back to front. Ink points are normalized to
/// [0,1] in preview coordinates, with a separate point list for each pen-down.
#[derive(Default)]
pub struct Appearance {
    pub stamp_png: Option<Vec<u8>>,
    pub ink: Vec<Vec<[f64; 2]>>,
    /// A single logical Unicode line. Missing glyphs always fail preflight.
    pub text: String,
    /// Optional trusted, licensed TrueType font. The complete font program
    /// is embedded with a CID map limited to the shaped text.
    pub font_ttf: Option<Vec<u8>>,
}

pub(super) struct Placement {
    pub rect: V,
    w: f64,
    h: f64,
    matrix: V,
}

// Absence is established only at the end of a valid chain. Keep the
// viewer's best-effort inheritance behavior separate from signing.
fn find_inherited_entry_strict<'a>(
    xref: &'a XRef,
    start: &Dict<'a>,
    key: &[u8],
    max_depth: usize,
) -> Result<Option<MaybeRef<Object<'a>>>> {
    let mut visited = HashSet::new();
    let mut current = start.clone();
    loop {
        if current.contains_key(key) {
            return current
                .get_raw::<Object<'_>>(key)
                .map(Some)
                .ok_or_else(|| invalid("invalid inherited attribute"));
        }
        if !current.contains_key(b"Parent") {
            return Ok(None);
        }
        if visited.len() >= max_depth {
            return Err(budget("page inheritance depth exceeded"));
        }
        let id: ObjectIdentifier = current
            .get_ref(b"Parent")
            .ok_or_else(|| invalid("invalid page parent"))?
            .into();
        if !visited.insert(id) {
            return Err(invalid("cyclic page inheritance"));
        }
        current = xref
            .get::<Dict<'a>>(id)
            .ok_or_else(|| invalid("unresolved page parent"))?;
    }
}

pub(super) fn placement(doc: &Document, slot: &FieldSlot) -> Result<Placement> {
    let info = doc.page_info(slot.page)?;
    let page = &doc.raw_pdf().pages()[slot.page];
    let crop = page.intersected_crop_box();
    // The page API normalizes unsupported rotations to zero. Validate the
    // original inheritable number before relying on the normalized rotation.
    let rotation =
        find_inherited_entry_strict(page.xref(), page.raw(), b"Rotate", doc.limits().max_depth)?;
    if let Some(value) = rotation {
        let value = match value {
            MaybeRef::Ref(id) => page.xref().get::<Object<'_>>(id.into()),
            MaybeRef::NotRef(v) => Some(v),
        };
        if !matches!(value, Some(Object::Number(n)) if n.as_f64() % 90. == 0.
            && n.as_f64().rem_euclid(360.) == f64::from(info.rotation))
        {
            return Err(invalid("invalid effective page rotation"));
        }
    }
    let unit = match page.raw().get::<Object<'_>>(b"UserUnit") {
        Some(Object::Number(n)) => n.as_f64(),
        None if !page.raw().contains_key(b"UserUnit") => 1.,
        _ => return Err(invalid("invalid UserUnit")),
    };
    if !unit.is_finite() || !(1.0..=75000.).contains(&unit) {
        return Err(invalid("invalid UserUnit"));
    }
    let r = slot.rect;
    let [x, y, w, h] = [r.x, r.y, r.w, r.h].map(|v| f64::from(v) / unit);
    if ![x, y, w, h].iter().all(|v| v.is_finite()) || x < 0. || y < 0. || w < 0.001 || h < 0.001 {
        return Err(invalid("invalid signature rectangle"));
    }
    let (l, b, right, top) = (crop.x0, crop.y0, crop.x1, crop.y1);
    // Undo page rotation once for the rectangle, and rotate the local form's
    // axes by the same inverse. Its transformed BBox then fits Rect exactly.
    let (bounds, matrix) = match info.rotation {
        0 => (
            [l + x, top - y - h, l + x + w, top - y],
            [1., 0., 0., 1., 0., 0.],
        ),
        90 => (
            [l + y, b + x, l + y + h, b + x + w],
            [0., 1., -1., 0., h, 0.],
        ),
        180 => (
            [right - x - w, b + y, right - x, b + y + h],
            [-1., 0., 0., -1., w, h],
        ),
        270 => (
            [right - y - h, top - x - w, right - y, top - x],
            [0., -1., 1., 0., 0., w],
        ),
        _ => return Err(invalid("invalid page rotation")),
    };
    let [x0, y0, x1, y1] = bounds;
    if !bounds.iter().all(|v| v.is_finite())
        || x0 < l
        || y0 < b
        || x1 > right
        || y1 > top
        || x0 >= x1
        || y0 >= y1
    {
        return Err(invalid("signature outside CropBox"));
    }
    Ok(Placement {
        rect: V::rect(x0, y0, x1, y1),
        w,
        h,
        matrix: V::Array(matrix.map(V::Real).into()),
    })
}

fn stamp(builder: &mut PdfBuilder, png: &[u8], mut limits: Limits) -> Result<u32> {
    if png.len() > limits.max_input_bytes.min(8 * 1024 * 1024) {
        return Err(budget("stamp exceeds input limit"));
    }
    let mut chunks = png
        .strip_prefix(b"\x89PNG\r\n\x1a\n")
        .ok_or_else(|| invalid("expected PNG stamp"))?;
    let mut pixels = 0usize;
    let mut alpha = false;
    let mut first = true;
    let mut data = false;
    loop {
        let Some(header) = chunks.get(..8) else {
            return Err(invalid("truncated PNG stamp"));
        };
        let len = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        let kind = &header[4..8];
        if len > chunks.len().saturating_sub(12)
            || chunks.len() < 12
            || image_io::crc32(&chunks[4..8 + len]).to_be_bytes() != chunks[8 + len..12 + len]
        {
            return Err(invalid("invalid stamp chunk"));
        }
        if first != (kind == b"IHDR") {
            return Err(invalid("invalid stamp header order"));
        }
        match kind {
            b"IHDR" if len == 13 => {
                pixels = 1;
                alpha = matches!(chunks[17], 4 | 6);
                for dim in [&chunks[8..12], &chunks[12..16]] {
                    let length = u32::from_be_bytes(dim.try_into().unwrap()) as usize;
                    pixels = pixels
                        .checked_mul(length)
                        .ok_or_else(|| budget("stamp pixel overflow"))?;
                    if length > 4096 {
                        return Err(budget("stamp dimension exceeds 4096"));
                    }
                }
            }
            b"IDAT" => data = true,
            b"IEND" if len == 0 && chunks.len() == 12 && data => break,
            b"PLTE" if !data => {}
            b"tRNS" if !data => alpha = true,
            b"acTL" | b"tRNS" => return Err(invalid("unsupported stamp chunk")),
            _ if kind[0].is_ascii_uppercase() => {
                return Err(invalid("unknown or misplaced PNG chunk"))
            }
            _ => {}
        }
        first = false;
        chunks = &chunks[12 + len..];
    }
    limits.max_image_pixels = limits.max_image_pixels.min(4_194_304);
    limits.max_stream_bytes = limits.max_stream_bytes.min(32 * 1024 * 1024);
    // Palette expansion happens inside decode_image. Reserve the output
    // planes here, including potential transparency, before any pixel decode.
    let plane_bytes = pixels
        .checked_mul(3 + usize::from(alpha))
        .ok_or_else(|| budget("stamp plane overflow"))?;
    if plane_bytes
        > limits
            .max_stream_bytes
            .min(limits.max_total_decompressed_bytes)
    {
        return Err(budget("stamp RGB and alpha exceed stream budget"));
    }
    let mut image = image_io::decode_image(png, limits)?;
    if image.color == ImageColor::Gray {
        image.pixels = image.pixels.iter().flat_map(|&gray| [gray; 3]).collect();
        image.color = ImageColor::Rgb;
    }
    // Only straight RGB and the optional independent alpha plane are emitted.
    builder.embed_image_with_limits(&image, Some(limits))
}

fn draw_ink(
    out: &mut String,
    strokes: &[Vec<[f64; 2]>],
    w: f64,
    h: f64,
    limits: Limits,
) -> Result<()> {
    if strokes.is_empty() {
        return Ok(());
    }
    let mut remaining = limits.max_ops_per_page.min(8192);
    if strokes.len() > 256 {
        return Err(budget("too many ink strokes"));
    }
    writeln!(out, "1 J 1 j {:.6} w", (h / 30.).min(2.)).unwrap();
    for stroke in strokes {
        remaining = remaining
            .checked_sub(stroke.len())
            .ok_or_else(|| budget("ink point budget"))?;
        if stroke.len() < 2 || stroke.iter().flatten().any(|v| !(0.0..=1.0).contains(v)) {
            return Err(invalid("invalid ink stroke"));
        }
        let at = |i: usize| {
            let [x, y] = stroke[i.min(stroke.len() - 1)];
            [x * w, (1. - y) * h]
        };
        let [x, y] = at(0);
        writeln!(out, "{x:.6} {y:.6} m").unwrap();
        // Catmull-Rom tangents converted to cubic controls, clipped to the local box.
        for i in 0..stroke.len() - 1 {
            let (p, a, b, q) = (at(i.saturating_sub(1)), at(i), at(i + 1), at(i + 2));
            let controls = |k: usize, max: f64| {
                (
                    (a[k] + (b[k] - p[k]) / 6.).clamp(0., max),
                    (b[k] - (q[k] - a[k]) / 6.).clamp(0., max),
                )
            };
            let (x1, x2) = controls(0, w);
            let (y1, y2) = controls(1, h);
            writeln!(
                out,
                "{x1:.6} {y1:.6} {x2:.6} {y2:.6} {:.6} {:.6} c",
                b[0], b[1]
            )
            .unwrap();
        }
        out.push_str("S\n");
    }
    Ok(())
}

#[tracing::instrument(name="pdf.appearance",skip_all,fields(outcome=tracing::field::Empty))]
pub(super) fn form(
    builder: &mut PdfBuilder,
    placement: Placement,
    layers: &Appearance,
    limits: Limits,
) -> Result<u32> {
    let Placement { w, h, matrix, .. } = placement;
    let mut resources = V::Dict(Vec::new());
    let mut ops = format!("q\n0 0 {w:.6} {h:.6} re W n\n");
    if let Some(png) = &layers.stamp_png {
        let id = stamp(builder, png, limits)?;
        resources.dict_set(
            b"XObject",
            V::Dict(vec![(b"Stamp".to_vec(), V::obj_ref(id))]),
        );
        writeln!(ops, "q {w:.6} 0 0 {h:.6} 0 0 cm /Stamp Do Q").unwrap();
    }
    draw_ink(&mut ops, &layers.ink, w, h, limits)?;
    let text = &layers.text;
    if !text.is_empty() {
        if text.len() > limits.max_string_bytes.min(2048)
            || text.chars().count() > limits.max_page_glyphs.min(512)
            || layers
                .font_ttf
                .as_ref()
                .is_some_and(|f| f.len() > limits.max_stream_bytes.min(8 * 1024 * 1024))
        {
            return Err(budget("signature text or font exceeds budget"));
        }
        if text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}'))
        {
            return Err(invalid("invalid signature text control"));
        }
        let (fonts, line) =
            overlay::signature_line(builder, text, layers.font_ttf.as_deref(), w, h)?;
        resources.dict_set(b"Font", fonts);
        ops.push_str("/Span << /ActualText <FEFF");
        for code in text.encode_utf16() {
            write!(ops, "{code:04X}").unwrap();
        }
        ops.push_str("> >> BDC\n");
        ops.push_str(&line);
        ops.push_str("EMC\n");
    }
    ops.push_str("Q\n");
    if ops.len() > limits.max_stream_bytes {
        return Err(budget("appearance stream exceeds budget"));
    }
    let id = builder.try_add_object(V::Stream {
        dict: vec![
            (b"Type".to_vec(), V::name(b"XObject")),
            (b"Subtype".to_vec(), V::name(b"Form")),
            (b"BBox".to_vec(), V::rect(0., 0., w, h)),
            (b"Matrix".to_vec(), matrix),
            (b"Resources".to_vec(), resources),
        ],
        data: ops.into_bytes(),
    })?;
    tracing::Span::current().record("outcome", "ok");
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_planes_are_straight_rgb_and_same_size_alpha() {
        let mut builder = PdfBuilder::new();
        let png = image_io::encode_png(2, 1, &[245, 100, 0, 64, 1, 2, 3, 0]).unwrap();
        let rgb = stamp(&mut builder, &png, Limits::attachment()).unwrap();
        let mask = builder
            .get_object(rgb)
            .unwrap()
            .dict_get(b"SMask")
            .unwrap()
            .as_ref_num()
            .unwrap();
        for (id, expected) in [(rgb, &[245, 100, 0, 1, 2, 3][..]), (mask, &[64, 0][..])] {
            let image = builder.get_object(id).unwrap();
            assert_eq!(image.dict_get(b"Width"), Some(&V::Int(2)));
            assert_eq!(image.dict_get(b"Height"), Some(&V::Int(1)));
            assert_eq!(image.dict_get(b"BitsPerComponent"), Some(&V::Int(8)));
            let V::Stream { data, .. } = image else {
                panic!("expected image stream")
            };
            let pixels = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(data, 6).unwrap();
            assert_eq!(pixels, expected);
        }
    }
}
