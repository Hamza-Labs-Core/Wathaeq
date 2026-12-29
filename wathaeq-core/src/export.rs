// SPDX-License-Identifier: MPL-2.0
//! Text export (streaming UTF-8 logical BiDi, Markdown, HTML), bounded embedded-image extraction
//! (lossless JPEG passthrough + 1/2/4/8/16-bit/Indexed/Decode/SMask PNG decoding), and
//! vector-preserving Print / N-up / Saddle-Stitch Booklet imposition for Wathaeq Phase 2.

mod office;
pub use office::epub::export_epub;
pub use office::{export_office, OfficeFormat};

use crate::document::Document;
use crate::error::{Error, Result};
use crate::image_io::{encode_png, ImageFormat};
use crate::limits::Limits;
use crate::pages::PageSize;
use crate::preflight::{
    decode_stream_bounded, drawing_data, preflight_page, preflight_paper, StreamDecodeErr,
};
use crate::redact::needed::{self, Names};
use crate::writer::{find_inherited_entry, PdfBuilder, PdfCopier, PdfVal, Written};
use hayro_syntax::object::stream::ImageDecodeParams;
use hayro_syntax::object::{
    Array as HArray, Dict as HDict, MaybeRef, Name as HName, Object as HObject, ObjectIdentifier,
    Rect as HRect, Stream as HStream,
};
use hayro_syntax::page::Rotation;
use std::collections::HashSet;
use std::io::Write;
use unicode_bidi::{bidi_class, BidiClass};

// ============================================================================
// Text Export (Streaming UTF-8 PlainText, Markdown, HTML with BiDi/RTL)
// ============================================================================

/// Output format for [`export_text`] and [`export_text_to_writer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextExportFormat {
    /// Logical UTF-8 plain text (blank separator between pages).
    #[default]
    PlainText,
    /// Structured Markdown with per-page headings and clean paragraph breaks.
    Markdown,
    /// Standalone semantic UTF-8 HTML5 document with automatic `dir="rtl"` for Arabic-dominant text.
    Html,
}

/// Stream logical UTF-8 text (respecting BiDi reconstruction) from `pages` (or all pages if `None`)
/// directly into `writer` one page at a time so large documents never accumulate in RAM.
#[tracing::instrument(level = "debug", skip(doc, pages, writer), fields(format = ?format))]
pub fn export_text_to_writer<W: Write>(
    doc: &Document,
    pages: Option<&[usize]>,
    format: TextExportFormat,
    writer: &mut W,
) -> Result<()> {
    tracing::info!(
        operation = "export",
        format = ?format,
        pages = doc.page_count(),
        "text export started"
    );
    let total = doc.page_count();
    let indices: Vec<usize> = match pages {
        Some(list) => {
            for &p in list {
                if p >= total {
                    return Err(Error::PageOutOfBounds {
                        page: p,
                        count: total,
                    });
                }
            }
            list.to_vec()
        }
        None => {
            crate::pages::ensure_not_truncated(doc, "export whole PDF text")?;
            (0..total).collect()
        }
    };

    let export = doc.layer_snapshot(crate::LayerIntent::Export, &[])?;
    let doc = export.as_ref().unwrap_or(doc);
    let map_io = |e: std::io::Error| Error::InvalidPdf(format!("text export write failed: {e}"));

    match format {
        TextExportFormat::PlainText => {
            for (i, p) in indices.into_iter().enumerate() {
                let pt = doc.page_text(p)?;
                if i > 0 {
                    writer.write_all(b"\n\n").map_err(map_io)?;
                }
                writer
                    .write_all(pt.text.trim_end().as_bytes())
                    .map_err(map_io)?;
            }
            Ok(())
        }
        TextExportFormat::Markdown => {
            if let Some(title) = doc
                .metadata()
                .title
                .as_deref()
                .filter(|t| !t.trim().is_empty())
            {
                write!(writer, "# {}\n\n", title.trim()).map_err(map_io)?;
            }
            for (i, page_idx) in indices.into_iter().enumerate() {
                let pt = doc.page_text(page_idx)?;
                if i > 0 {
                    writer.write_all(b"\n---\n\n").map_err(map_io)?;
                }
                write!(writer, "## Page {}\n\n", page_idx + 1).map_err(map_io)?;
                for line in pt.text.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        write!(writer, "{trimmed}\n\n").map_err(map_io)?;
                    }
                }
            }
            Ok(())
        }
        TextExportFormat::Html => {
            // Sample up to the first 3 pages (bounded) to determine document base direction without
            // buffering the entire document in memory.
            let mut rtl_chars = 0usize;
            let mut ltr_chars = 0usize;
            for &p in indices.iter().take(3) {
                let pt = doc.page_text(p)?;
                for ch in pt.text.chars().take(4096) {
                    match bidi_class(ch) {
                        BidiClass::R | BidiClass::AL => rtl_chars += 1,
                        BidiClass::L => ltr_chars += 1,
                        _ => {}
                    }
                }
                if rtl_chars + ltr_chars >= 256 {
                    break;
                }
            }
            let rtl = rtl_chars > ltr_chars;
            let dir = if rtl { "rtl" } else { "ltr" };
            let lang = if rtl { "ar" } else { "en" };
            let title = doc
                .metadata()
                .title
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or("Wathaeq Export");

            write!(
                writer,
                "<!DOCTYPE html>\n<html lang=\"{lang}\" dir=\"{dir}\">\n<head>\n<meta charset=\"UTF-8\">\n<title>{}</title>\n</head>\n<body>\n",
                escape_html(title)
            )
            .map_err(map_io)?;

            for page_idx in indices {
                let pt = doc.page_text(page_idx)?;
                writeln!(writer, "<section data-page=\"{}\">", page_idx + 1).map_err(map_io)?;
                for line in pt.text.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        writeln!(writer, "<p>{}</p>", escape_html(trimmed)).map_err(map_io)?;
                    }
                }
                writer.write_all(b"</section>\n").map_err(map_io)?;
            }
            writer.write_all(b"</body>\n</html>\n").map_err(map_io)?;
            Ok(())
        }
    }
}

/// Export logical UTF-8 text (respecting BiDi reconstruction) from `pages` (or all pages if `None`).
#[tracing::instrument(level = "debug", skip(doc, pages), fields(format = ?format))]
pub fn export_text(
    doc: &Document,
    pages: Option<&[usize]>,
    format: TextExportFormat,
) -> Result<String> {
    let mut buf = Vec::with_capacity(1024);
    export_text_to_writer(doc, pages, format, &mut buf)?;
    String::from_utf8(buf)
        .map_err(|e| Error::InvalidPdf(format!("exported text was not valid UTF-8: {e}")))
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

// ============================================================================
// Bounded Embedded Image Extraction (JPEG passthrough or decoded PNG)
// ============================================================================

/// An embedded raster image extracted from a PDF page.
#[derive(Debug, Clone)]
pub struct ExtractedImage {
    /// Zero-based page index where the image was first encountered.
    pub page: usize,
    /// Resource name (e.g., `"Im0"`).
    pub name: String,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Output format (`Jpeg` for lossless `/DCTDecode` passthrough, `Png` otherwise).
    pub format: ImageFormat,
    /// Encoded image file bytes ready to write to disk.
    pub bytes: Vec<u8>,
}

/// Extract all embedded Image XObjects from `pages` (or all pages if `None`), enforcing Phase 1
/// bounded streaming decompression budgets (`max_image_pixels`, `max_stream_bytes`,
/// `max_total_decompressed_bytes`, `max_xobject_depth`) on EVERY image and `/SMask` stream —
/// including unused resources that page content streams do not invoke.
///
/// Supports inherited `/Resources`, lossless `/DCTDecode` JPEG passthrough, `1/2/4/8/16`-bit
/// Gray/RGB/CMYK/ICCBased/`Indexed` images, `/Decode` arrays, and `/SMask` alpha (including
/// dimension resampling and non-8-bit masks).
#[tracing::instrument(level = "info", skip(doc, pages))]
pub fn extract_embedded_images(
    doc: &Document,
    pages: Option<&[usize]>,
) -> Result<Vec<ExtractedImage>> {
    let limits = doc.limits();
    let total = doc.page_count();
    let indices: Vec<usize> = match pages {
        Some(list) => {
            for &p in list {
                if p >= total {
                    return Err(Error::PageOutOfBounds {
                        page: p,
                        count: total,
                    });
                }
            }
            list.to_vec()
        }
        None => {
            crate::pages::ensure_not_truncated(doc, "extract embedded images from whole PDF")?;
            (0..total).collect()
        }
    };

    let pdf = doc.raw_pdf();
    let xref = pdf.xref();
    let mut extracted = Vec::new();
    let mut seen_ids: HashSet<ObjectIdentifier> = HashSet::new();
    let mut total_decoded_bytes = 0usize;

    for page_idx in indices {
        let raw_page = &pdf.pages()[page_idx];
        let pf = preflight_page(raw_page, limits, None)?;
        if pf.has_render_violation() {
            tracing::warn!(
                page = page_idx,
                "skipping image extraction on page exceeding preflight budget"
            );
            continue;
        }
        // Walk inherited `/Resources` if absent directly on the page dictionary!
        let res_dict: Option<HDict<'_>> =
            raw_page.raw().get::<HDict<'_>>(b"Resources").or_else(|| {
                let inh =
                    find_inherited_entry(xref, raw_page.raw(), b"Resources", limits.max_depth)?;
                match inh {
                    MaybeRef::Ref(r) => xref.get::<HDict<'_>>(r.into()),
                    MaybeRef::NotRef(HObject::Dict(d)) => Some(d),
                    _ => None,
                }
            });
        if let Some(res) = res_dict {
            collect_images_from_resources(
                pdf,
                &res,
                page_idx,
                0,
                limits,
                &mut total_decoded_bytes,
                &mut seen_ids,
                &mut extracted,
            )?;
        }
    }

    Ok(extracted)
}

#[allow(clippy::too_many_arguments)]
fn collect_images_from_resources(
    pdf: &hayro_syntax::Pdf,
    resources: &HDict<'_>,
    page_idx: usize,
    depth: usize,
    limits: Limits,
    total_decoded_bytes: &mut usize,
    seen_ids: &mut HashSet<ObjectIdentifier>,
    out: &mut Vec<ExtractedImage>,
) -> Result<()> {
    if depth > limits.max_xobject_depth || out.len() >= limits.max_objects {
        return Ok(());
    }
    let Some(xobjects) = resources.get::<HDict<'_>>(b"XObject") else {
        return Ok(());
    };
    let xref = pdf.xref();

    for (name, val) in xobjects.entries() {
        let Some(stream) = (match val {
            MaybeRef::Ref(r) => {
                let id: ObjectIdentifier = r.into();
                if !seen_ids.insert(id) {
                    continue;
                }
                xref.get::<HStream<'_>>(id)
            }
            MaybeRef::NotRef(HObject::Stream(s)) => Some(s),
            _ => None,
        }) else {
            continue;
        };

        let dict = stream.dict();
        match dict.get::<HName<'_>>(b"Subtype").as_deref() {
            Some(b"Image") => {
                if let Some(img) = decode_pdf_image_stream(
                    &stream,
                    page_idx,
                    name.as_str(),
                    limits,
                    total_decoded_bytes,
                )? {
                    out.push(img);
                }
            }
            Some(b"Form") => {
                if let Some(form_res) = dict.get::<HDict<'_>>(b"Resources") {
                    collect_images_from_resources(
                        pdf,
                        &form_res,
                        page_idx,
                        depth + 1,
                        limits,
                        total_decoded_bytes,
                        seen_ids,
                        out,
                    )?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

enum ResolvedColorSpace {
    Gray,
    Rgb,
    Cmyk,
    Indexed {
        base_channels: usize,
        hival: usize,
        palette: Vec<u8>,
    },
}

impl ResolvedColorSpace {
    const fn sample_channels(&self) -> usize {
        match self {
            Self::Gray | Self::Indexed { .. } => 1,
            Self::Rgb => 3,
            Self::Cmyk => 4,
        }
    }
}

fn resolve_base_cs_channels(obj: &HObject<'_>) -> usize {
    match obj {
        HObject::Name(n) => match n.as_ref() {
            b"DeviceGray" | b"G" | b"CalGray" => 1,
            b"DeviceCMYK" | b"CMYK" => 4,
            _ => 3,
        },
        HObject::Array(arr) => {
            let mut iter = arr.iter::<HObject<'_>>();
            let Some(HObject::Name(first)) = iter.next() else {
                return 3;
            };
            match first.as_ref() {
                b"DeviceGray" | b"CalGray" => 1,
                b"DeviceCMYK" => 4,
                b"ICCBased" => {
                    if let Some(HObject::Stream(s)) = iter.next() {
                        match s.dict().get::<i32>(b"N") {
                            Some(1) => 1,
                            Some(4) => 4,
                            _ => 3,
                        }
                    } else {
                        3
                    }
                }
                _ => 3,
            }
        }
        _ => 3,
    }
}

fn resolve_image_color_space(
    dict: &HDict<'_>,
    limits: Limits,
    total_decoded_bytes: &mut usize,
) -> Result<ResolvedColorSpace> {
    if let Some(name) = dict
        .get::<HName<'_>>(b"ColorSpace")
        .or_else(|| dict.get::<HName<'_>>(b"CS"))
    {
        return Ok(match name.as_ref() {
            b"DeviceGray" | b"G" => ResolvedColorSpace::Gray,
            b"DeviceCMYK" | b"CMYK" => ResolvedColorSpace::Cmyk,
            _ => ResolvedColorSpace::Rgb,
        });
    }
    if let Some(arr) = dict
        .get::<HArray<'_>>(b"ColorSpace")
        .or_else(|| dict.get::<HArray<'_>>(b"CS"))
    {
        let items: Vec<HObject<'_>> = arr.iter::<HObject<'_>>().collect();
        let Some(HObject::Name(first)) = items.first() else {
            return Ok(ResolvedColorSpace::Rgb);
        };
        return match first.as_ref() {
            b"CalGray" | b"DeviceGray" => Ok(ResolvedColorSpace::Gray),
            b"DeviceCMYK" => Ok(ResolvedColorSpace::Cmyk),
            b"ICCBased" => {
                let n = items
                    .get(1)
                    .and_then(|o| match o {
                        HObject::Stream(s) => s.dict().get::<i32>(b"N"),
                        _ => None,
                    })
                    .unwrap_or(3);
                Ok(match n {
                    1 => ResolvedColorSpace::Gray,
                    4 => ResolvedColorSpace::Cmyk,
                    _ => ResolvedColorSpace::Rgb,
                })
            }
            b"Indexed" | b"I" => {
                if items.len() < 4 {
                    return Ok(ResolvedColorSpace::Rgb);
                }
                let base_channels = resolve_base_cs_channels(&items[1]);
                let hival = match &items[2] {
                    HObject::Number(n) => n.as_i64().clamp(0, 255) as usize,
                    _ => 255,
                };
                let palette = match &items[3] {
                    HObject::String(s) => s.as_bytes().to_vec(),
                    HObject::Stream(s) => {
                        let remaining = limits
                            .max_total_decompressed_bytes
                            .saturating_sub(*total_decoded_bytes);
                        let (bytes_opt, decoded_len) = decode_stream_bounded(
                            s, limits, remaining, None, true, None,
                        )
                        .map_err(|e| match e {
                            StreamDecodeErr::Cancelled => Error::Cancelled,
                            _ => Error::BudgetExceeded(
                                "Indexed color space palette exceeded decode budget".to_string(),
                            ),
                        })?;
                        *total_decoded_bytes = total_decoded_bytes.saturating_add(decoded_len);
                        if *total_decoded_bytes > limits.max_total_decompressed_bytes {
                            return Err(Error::BudgetExceeded(
                                "image extraction exceeded total decompression budget".to_string(),
                            ));
                        }
                        bytes_opt.unwrap_or_default()
                    }
                    _ => Vec::new(),
                };
                Ok(ResolvedColorSpace::Indexed {
                    base_channels,
                    hival,
                    palette,
                })
            }
            _ => Ok(ResolvedColorSpace::Rgb),
        };
    }
    Ok(ResolvedColorSpace::Rgb)
}

fn read_decode_array(dict: &HDict<'_>, expected_len: usize) -> Option<Vec<f64>> {
    let arr = dict
        .get::<HArray<'_>>(b"Decode")
        .or_else(|| dict.get::<HArray<'_>>(b"D"))?;
    let vals: Vec<f64> = arr
        .iter::<HObject<'_>>()
        .filter_map(|o| match o {
            HObject::Number(n) => {
                let f = n.as_f64();
                f.is_finite().then_some(f)
            }
            _ => None,
        })
        .collect();
    if vals.len() >= expected_len {
        Some(vals)
    } else {
        None
    }
}

/// Unpack `width * height * channels` samples of `bpc` bits (`1, 2, 4, 8, 16`) with PDF row-end
/// byte padding (ISO 32000-1 §8.9.3) into raw unsigned integer sample values `0..=(2^bpc - 1)`.
fn unpack_pdf_samples(
    data: &[u8],
    width: usize,
    height: usize,
    channels: usize,
    bpc: u8,
) -> Option<Vec<u16>> {
    let row_bits = width.checked_mul(channels)?.checked_mul(usize::from(bpc))?;
    let row_bytes = row_bits.div_ceil(8);
    let total_bytes = row_bytes.checked_mul(height)?;
    if data.len() < total_bytes {
        return None;
    }
    let total_samples = width.checked_mul(height)?.checked_mul(channels)?;
    let mut out = Vec::with_capacity(total_samples);
    let samples_per_row = width * channels;
    let mask = ((1u32 << bpc) - 1) as u16;

    for y in 0..height {
        let row = &data[y * row_bytes..(y + 1) * row_bytes];
        match bpc {
            8 => {
                for &b in &row[..samples_per_row] {
                    out.push(u16::from(b));
                }
            }
            16 => {
                for pair in row[..samples_per_row * 2].as_chunks::<2>().0 {
                    out.push(u16::from_be_bytes(*pair));
                }
            }
            1 | 2 | 4 => {
                let mut bit_pos = 0usize;
                for _ in 0..samples_per_row {
                    let byte_idx = bit_pos / 8;
                    let shift = 8 - usize::from(bpc) - (bit_pos % 8);
                    let val = (u16::from(row[byte_idx]) >> shift) & mask;
                    out.push(val);
                    bit_pos += usize::from(bpc);
                }
            }
            _ => return None,
        }
    }
    Some(out)
}

fn cmyk_to_rgb(c: f64, m: f64, y: f64, k: f64) -> (u8, u8, u8) {
    let r = ((1.0 - c) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
    let g = ((1.0 - m) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
    let b = ((1.0 - y) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
    (r, g, b)
}

fn decode_pdf_image_stream(
    stream: &HStream<'_>,
    page_idx: usize,
    name: &str,
    limits: Limits,
    total_decoded_bytes: &mut usize,
) -> Result<Option<ExtractedImage>> {
    let dict = stream.dict();
    let width = dict
        .get::<i32>(b"Width")
        .or_else(|| dict.get::<i32>(b"W"))
        .filter(|&v| v > 0)
        .map(|v| v as u32);
    let height = dict
        .get::<i32>(b"Height")
        .or_else(|| dict.get::<i32>(b"H"))
        .filter(|&v| v > 0)
        .map(|v| v as u32);
    let (Some(width), Some(height)) = (width, height) else {
        return Ok(None);
    };
    let pixels = (width as u64).saturating_mul(height as u64);
    if pixels > limits.max_image_pixels as u64 {
        return Err(Error::BudgetExceeded(format!(
            "embedded image '{name}' ({width}x{height}) exceeds max_image_pixels ({})",
            limits.max_image_pixels
        )));
    }

    // Lossless JPEG passthrough ONLY when the stream's sole filter is `/DCTDecode`, has no `/SMask`
    // or `/Mask`, and requires no non-default `/Decode` transformation!
    let has_smask = dict.contains_key(b"SMask")
        && !matches!(dict.get::<HName<'_>>(b"SMask").as_deref(), Some(b"None"))
        && !matches!(dict.get::<HObject<'_>>(b"SMask"), Some(HObject::Null(_)));
    let has_mask = dict
        .get::<HObject<'_>>(b"Mask")
        .is_some_and(|o| !matches!(o, HObject::Null(_)));
    let has_custom_decode = dict.contains_key(b"Decode") || dict.contains_key(b"D");
    if is_sole_dct_decode(dict) && !has_smask && !has_mask && !has_custom_decode {
        let raw = stream.raw_data();
        if raw.len() > limits.max_stream_bytes {
            return Err(Error::BudgetExceeded(
                "embedded JPEG stream exceeds max_stream_bytes".to_string(),
            ));
        }
        *total_decoded_bytes = total_decoded_bytes.saturating_add(raw.len());
        if *total_decoded_bytes > limits.max_total_decompressed_bytes {
            return Err(Error::BudgetExceeded(
                "embedded image extraction exceeded total byte budget".to_string(),
            ));
        }
        if raw.starts_with(&[0xFF, 0xD8]) {
            return Ok(Some(ExtractedImage {
                page: page_idx,
                name: name.to_string(),
                width,
                height,
                format: ImageFormat::Jpeg,
                bytes: raw.into_owned(),
            }));
        }
    }

    let bpc_i32 = dict
        .get::<i32>(b"BitsPerComponent")
        .or_else(|| dict.get::<i32>(b"BPC"))
        .unwrap_or(8);
    if !matches!(bpc_i32, 1 | 2 | 4 | 8 | 16) {
        return Ok(None);
    }
    let bpc = bpc_i32 as u8;

    let color_space = resolve_image_color_space(dict, limits, total_decoded_bytes)?;
    let channels = color_space.sample_channels();
    let row_bytes = (width as usize)
        .checked_mul(channels)
        .and_then(|v| v.checked_mul(usize::from(bpc)))
        .map(|bits| bits.div_ceil(8))
        .ok_or_else(|| Error::BudgetExceeded("image row size overflow".to_string()))?;
    let expected = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| Error::BudgetExceeded("image buffer size overflow".to_string()))?;
    if expected > limits.max_stream_bytes {
        return Err(Error::BudgetExceeded(
            "embedded image sample buffer exceeds max_stream_bytes".to_string(),
        ));
    }

    // Strictly bounded streaming decompression charging `total_decoded_bytes` BEFORE allocation!
    let remaining = limits
        .max_total_decompressed_bytes
        .saturating_sub(*total_decoded_bytes);
    let (decoded_opt, decoded_len) = decode_stream_bounded(
        stream,
        limits,
        remaining,
        None,
        true,
        Some((u64::from(width), u64::from(height))),
    )
    .map_err(|e| match e {
        StreamDecodeErr::Cancelled => Error::Cancelled,
        StreamDecodeErr::ImageTooLarge => {
            Error::BudgetExceeded(format!("embedded image '{name}' exceeds max_image_pixels"))
        }
        StreamDecodeErr::BudgetExceeded | StreamDecodeErr::Malformed => Error::BudgetExceeded(
            format!("embedded image '{name}' exceeded decompression budget or failed decode"),
        ),
    })?;
    *total_decoded_bytes = total_decoded_bytes.saturating_add(decoded_len);
    if *total_decoded_bytes > limits.max_total_decompressed_bytes {
        return Err(Error::BudgetExceeded(
            "image extraction exceeded max_total_decompressed_bytes".to_string(),
        ));
    }
    let decoded = match decoded_opt {
        Some(buf) => buf,
        None => {
            // Bounded codec fallback (e.g. masked `/DCTDecode`, `/CCITTFaxDecode`, `/JPXDecode`,
            // `/JBIG2Decode`): `decode_stream_bounded` already validated real codec header pixel
            // dimensions against `max_image_pixels` and pre-filter stream caps. Check the
            // expected decoded raster size against remaining budgets before decoding samples.
            let extra_est = expected.saturating_sub(decoded_len);
            if total_decoded_bytes.saturating_add(extra_est) > limits.max_total_decompressed_bytes {
                return Err(Error::BudgetExceeded(
                    "embedded codec image exceeds max_total_decompressed_bytes".to_string(),
                ));
            }
            let params = ImageDecodeParams {
                is_indexed: matches!(color_space, ResolvedColorSpace::Indexed { .. }),
                bpc: Some(bpc),
                num_components: Some(channels as u8),
                target_dimension: None,
                width,
                height,
            };
            let Ok(res) = stream.decoded_image(&params) else {
                return Ok(None);
            };
            let actual_extra = res.data.len().saturating_sub(decoded_len);
            *total_decoded_bytes = total_decoded_bytes.saturating_add(actual_extra);
            if res.data.len() > limits.max_stream_bytes
                || *total_decoded_bytes > limits.max_total_decompressed_bytes
            {
                return Err(Error::BudgetExceeded(
                    "decoded embedded image exceeded byte budget".to_string(),
                ));
            }
            res.data.into_owned()
        }
    };
    let Some(samples) =
        unpack_pdf_samples(&decoded, width as usize, height as usize, channels, bpc)
    else {
        return Ok(None);
    };

    // Optional `/SMask` alpha stream — distinguish absent vs invalid/truncated masks so we NEVER
    // silently emit opaque pixels when a `/SMask` is present!
    let smask_alpha: Option<Vec<u8>> = if has_smask {
        let sm = dict.get::<HStream<'_>>(b"SMask").ok_or_else(|| {
            Error::InvalidPdf(format!(
                "embedded image '{name}' has invalid non-stream /SMask"
            ))
        })?;
        Some(decode_smask_alpha(
            &sm,
            width,
            height,
            limits,
            total_decoded_bytes,
        )?)
    } else {
        None
    };

    // Optional `/Mask` (ISO 32000-1 §8.9.6.3 explicit 1-bit image mask stream OR §8.9.6.4
    // color-key mask array `[min_0 max_0 ... min_{n-1} max_{n-1}]`). Never silently drop!
    let explicit_mask_alpha: Option<Vec<u8>> = if has_mask {
        match dict.get::<HObject<'_>>(b"Mask") {
            Some(HObject::Stream(mask_stream)) => Some(decode_explicit_mask_alpha(
                &mask_stream,
                width,
                height,
                limits,
                total_decoded_bytes,
            )?),
            Some(HObject::Array(mask_arr)) => Some(decode_color_key_mask_alpha(
                &mask_arr, &samples, width, height, channels, bpc,
            )?),
            _ => {
                return Err(Error::InvalidPdf(format!(
                    "embedded image '{name}' has unsupported /Mask object"
                )));
            }
        }
    } else {
        None
    };

    let decode_arr = read_decode_array(dict, channels * 2);
    let max_sample = ((1u32 << bpc) - 1) as f64;
    let map_channel = |raw_val: u16, ch_idx: usize, default_max: f64| -> f64 {
        let (dmin, dmax) = decode_arr
            .as_ref()
            .map(|d| (d[ch_idx * 2], d[ch_idx * 2 + 1]))
            .unwrap_or((0.0, default_max));
        dmin + (f64::from(raw_val) / max_sample) * (dmax - dmin)
    };

    let px_count = pixels as usize;
    let mut rgba = Vec::with_capacity(px_count * 4);
    for i in 0..px_count {
        let (r, g, b) = match &color_space {
            ResolvedColorSpace::Gray => {
                let v = (map_channel(samples[i], 0, 1.0).clamp(0.0, 1.0) * 255.0).round() as u8;
                (v, v, v)
            }
            ResolvedColorSpace::Rgb => {
                let r = (map_channel(samples[i * 3], 0, 1.0).clamp(0.0, 1.0) * 255.0).round() as u8;
                let g =
                    (map_channel(samples[i * 3 + 1], 1, 1.0).clamp(0.0, 1.0) * 255.0).round() as u8;
                let b =
                    (map_channel(samples[i * 3 + 2], 2, 1.0).clamp(0.0, 1.0) * 255.0).round() as u8;
                (r, g, b)
            }
            ResolvedColorSpace::Cmyk => {
                let c = map_channel(samples[i * 4], 0, 1.0).clamp(0.0, 1.0);
                let m = map_channel(samples[i * 4 + 1], 1, 1.0).clamp(0.0, 1.0);
                let y = map_channel(samples[i * 4 + 2], 2, 1.0).clamp(0.0, 1.0);
                let k = map_channel(samples[i * 4 + 3], 3, 1.0).clamp(0.0, 1.0);
                cmyk_to_rgb(c, m, y, k)
            }
            ResolvedColorSpace::Indexed {
                base_channels,
                hival,
                palette,
            } => {
                let idx_f = map_channel(samples[i], 0, max_sample);
                let idx = (idx_f.round().clamp(0.0, *hival as f64)) as usize;
                let off = idx.saturating_mul(*base_channels);
                match *base_channels {
                    1 => {
                        let v = palette.get(off).copied().unwrap_or(0);
                        (v, v, v)
                    }
                    3 => (
                        palette.get(off).copied().unwrap_or(0),
                        palette.get(off + 1).copied().unwrap_or(0),
                        palette.get(off + 2).copied().unwrap_or(0),
                    ),
                    4 => {
                        let c = f64::from(palette.get(off).copied().unwrap_or(0)) / 255.0;
                        let m = f64::from(palette.get(off + 1).copied().unwrap_or(0)) / 255.0;
                        let y = f64::from(palette.get(off + 2).copied().unwrap_or(0)) / 255.0;
                        let k = f64::from(palette.get(off + 3).copied().unwrap_or(0)) / 255.0;
                        cmyk_to_rgb(c, m, y, k)
                    }
                    _ => (0, 0, 0),
                }
            }
        };
        let sm_a = smask_alpha.as_ref().map(|m| m[i]).unwrap_or(255);
        let mk_a = explicit_mask_alpha.as_ref().map(|m| m[i]).unwrap_or(255);
        let a = if mk_a == 0 { 0 } else { sm_a };
        rgba.push(r);
        rgba.push(g);
        rgba.push(b);
        rgba.push(a);
    }

    let png = encode_png(width, height, &rgba)?;
    Ok(Some(ExtractedImage {
        page: page_idx,
        name: name.to_string(),
        width,
        height,
        format: ImageFormat::Png,
        bytes: png,
    }))
}

fn decode_smask_alpha(
    sm: &HStream<'_>,
    target_w: u32,
    target_h: u32,
    limits: Limits,
    total_decoded_bytes: &mut usize,
) -> Result<Vec<u8>> {
    let dict = sm.dict();
    let sm_w = dict
        .get::<i32>(b"Width")
        .or_else(|| dict.get::<i32>(b"W"))
        .filter(|&v| v > 0)
        .map(|v| v as u32)
        .ok_or_else(|| {
            Error::InvalidPdf("embedded image /SMask is missing valid positive /Width".to_string())
        })?;
    let sm_h = dict
        .get::<i32>(b"Height")
        .or_else(|| dict.get::<i32>(b"H"))
        .filter(|&v| v > 0)
        .map(|v| v as u32)
        .ok_or_else(|| {
            Error::InvalidPdf("embedded image /SMask is missing valid positive /Height".to_string())
        })?;
    let sm_pixels = (sm_w as u64).saturating_mul(sm_h as u64);
    if sm_pixels > limits.max_image_pixels as u64 {
        return Err(Error::BudgetExceeded(
            "embedded image /SMask exceeds max_image_pixels".to_string(),
        ));
    }
    // ISO 32000-1 §11.6.5.3: Soft-mask image color space must be grayscale (`/DeviceGray` / 1-component).
    if dict.contains_key(b"ColorSpace") || dict.contains_key(b"CS") {
        let cs = resolve_image_color_space(dict, limits, total_decoded_bytes)?;
        if !matches!(cs, ResolvedColorSpace::Gray) {
            return Err(Error::InvalidPdf(
                "embedded image /SMask must use a grayscale color space".to_string(),
            ));
        }
    }
    let sm_bpc_i32 = dict
        .get::<i32>(b"BitsPerComponent")
        .or_else(|| dict.get::<i32>(b"BPC"))
        .unwrap_or(8);
    if !matches!(sm_bpc_i32, 1 | 2 | 4 | 8 | 16) {
        return Err(Error::InvalidPdf(format!(
            "embedded image /SMask has unsupported /BitsPerComponent ({sm_bpc_i32})"
        )));
    }
    let sm_bpc = sm_bpc_i32 as u8;
    let sm_row_bytes = (sm_w as usize)
        .checked_mul(usize::from(sm_bpc))
        .map(|bits| bits.div_ceil(8))
        .ok_or_else(|| Error::BudgetExceeded("/SMask row size overflow".to_string()))?;
    let sm_expected = sm_row_bytes
        .checked_mul(sm_h as usize)
        .ok_or_else(|| Error::BudgetExceeded("/SMask buffer size overflow".to_string()))?;
    if sm_expected > limits.max_stream_bytes {
        return Err(Error::BudgetExceeded(
            "embedded image /SMask sample buffer exceeds max_stream_bytes".to_string(),
        ));
    }

    let remaining = limits
        .max_total_decompressed_bytes
        .saturating_sub(*total_decoded_bytes);
    let (decoded_opt, decoded_len) = decode_stream_bounded(
        sm,
        limits,
        remaining,
        None,
        true,
        Some((u64::from(sm_w), u64::from(sm_h))),
    )
    .map_err(|e| match e {
        StreamDecodeErr::Cancelled => Error::Cancelled,
        _ => Error::BudgetExceeded("embedded image /SMask exceeded decode budget".to_string()),
    })?;
    *total_decoded_bytes = total_decoded_bytes.saturating_add(decoded_len);
    if *total_decoded_bytes > limits.max_total_decompressed_bytes {
        return Err(Error::BudgetExceeded(
            "image extraction /SMask exceeded max_total_decompressed_bytes".to_string(),
        ));
    }
    let decoded = match decoded_opt {
        Some(buf) => buf,
        None => {
            let extra_est = sm_expected.saturating_sub(decoded_len);
            if total_decoded_bytes.saturating_add(extra_est) > limits.max_total_decompressed_bytes {
                return Err(Error::BudgetExceeded(
                    "embedded image /SMask exceeds max_total_decompressed_bytes".to_string(),
                ));
            }
            let params = ImageDecodeParams {
                is_indexed: false,
                bpc: Some(sm_bpc),
                num_components: Some(1),
                target_dimension: None,
                width: sm_w,
                height: sm_h,
            };
            let res = sm.decoded_image(&params).map_err(|_| {
                Error::InvalidPdf(
                    "embedded image /SMask could not be decoded with a supported codec".to_string(),
                )
            })?;
            let actual_extra = res.data.len().saturating_sub(decoded_len);
            *total_decoded_bytes = total_decoded_bytes.saturating_add(actual_extra);
            if res.data.len() > limits.max_stream_bytes
                || *total_decoded_bytes > limits.max_total_decompressed_bytes
            {
                return Err(Error::BudgetExceeded(
                    "decoded /SMask exceeded byte budget".to_string(),
                ));
            }
            res.data.into_owned()
        }
    };
    let samples = unpack_pdf_samples(&decoded, sm_w as usize, sm_h as usize, 1, sm_bpc)
        .ok_or_else(|| {
            Error::InvalidPdf(
                "embedded image /SMask sample buffer is truncated or invalid".to_string(),
            )
        })?;
    let sm_decode = read_decode_array(dict, 2);
    let (dmin, dmax) = sm_decode
        .as_ref()
        .map(|d| (d[0], d[1]))
        .unwrap_or((0.0, 1.0));
    let max_sample = ((1u32 << sm_bpc) - 1) as f64;
    let src_alpha: Vec<u8> = samples
        .into_iter()
        .map(|s| {
            let v = dmin + (f64::from(s) / max_sample) * (dmax - dmin);
            (v.clamp(0.0, 1.0) * 255.0).round() as u8
        })
        .collect();

    if sm_w == target_w && sm_h == target_h {
        return Ok(src_alpha);
    }
    // Nearest-neighbor resample SMask `(sm_w, sm_h)` -> `(target_w, target_h)`.
    let tw = target_w as usize;
    let th = target_h as usize;
    let sw = sm_w as usize;
    let sh = sm_h as usize;
    let mut resampled = Vec::with_capacity(tw * th);
    for y in 0..th {
        let sy = (y * sh) / th;
        for x in 0..tw {
            let sx = (x * sw) / tw;
            resampled.push(src_alpha[sy * sw + sx]);
        }
    }
    Ok(resampled)
}

/// Decode an explicit 1-bit `/Mask` image stream (ISO 32000-1 §8.9.6.3) into a target-resolution
/// alpha channel (`255` = painted/opaque, `0` = masked/transparent).
fn decode_explicit_mask_alpha(
    mask: &HStream<'_>,
    target_w: u32,
    target_h: u32,
    limits: Limits,
    total_decoded_bytes: &mut usize,
) -> Result<Vec<u8>> {
    let dict = mask.dict();
    let m_w = dict
        .get::<i32>(b"Width")
        .or_else(|| dict.get::<i32>(b"W"))
        .filter(|&v| v > 0)
        .map(|v| v as u32)
        .ok_or_else(|| {
            Error::InvalidPdf(
                "embedded image /Mask stream is missing valid positive /Width".to_string(),
            )
        })?;
    let m_h = dict
        .get::<i32>(b"Height")
        .or_else(|| dict.get::<i32>(b"H"))
        .filter(|&v| v > 0)
        .map(|v| v as u32)
        .ok_or_else(|| {
            Error::InvalidPdf(
                "embedded image /Mask stream is missing valid positive /Height".to_string(),
            )
        })?;
    let m_pixels = (m_w as u64).saturating_mul(m_h as u64);
    if m_pixels > limits.max_image_pixels as u64 {
        return Err(Error::BudgetExceeded(
            "embedded image /Mask stream exceeds max_image_pixels".to_string(),
        ));
    }
    let is_image_mask = dict
        .get::<bool>(b"ImageMask")
        .or_else(|| dict.get::<bool>(b"IM"))
        .unwrap_or(false);
    if !is_image_mask {
        return Err(Error::InvalidPdf(
            "embedded image explicit /Mask stream must declare /ImageMask true".to_string(),
        ));
    }
    let m_bpc = dict
        .get::<i32>(b"BitsPerComponent")
        .or_else(|| dict.get::<i32>(b"BPC"))
        .unwrap_or(1);
    if m_bpc != 1 {
        return Err(Error::InvalidPdf(format!(
            "embedded image explicit /Mask stream must have /BitsPerComponent 1 (found {m_bpc})"
        )));
    }
    let m_row_bytes = (m_w as usize).div_ceil(8);
    let m_expected = m_row_bytes
        .checked_mul(m_h as usize)
        .ok_or_else(|| Error::BudgetExceeded("/Mask buffer size overflow".to_string()))?;
    if m_expected > limits.max_stream_bytes {
        return Err(Error::BudgetExceeded(
            "embedded image /Mask sample buffer exceeds max_stream_bytes".to_string(),
        ));
    }

    let remaining = limits
        .max_total_decompressed_bytes
        .saturating_sub(*total_decoded_bytes);
    let (decoded_opt, decoded_len) = decode_stream_bounded(
        mask,
        limits,
        remaining,
        None,
        true,
        Some((u64::from(m_w), u64::from(m_h))),
    )
    .map_err(|e| match e {
        StreamDecodeErr::Cancelled => Error::Cancelled,
        _ => Error::BudgetExceeded("embedded image /Mask exceeded decode budget".to_string()),
    })?;
    *total_decoded_bytes = total_decoded_bytes.saturating_add(decoded_len);
    if *total_decoded_bytes > limits.max_total_decompressed_bytes {
        return Err(Error::BudgetExceeded(
            "image extraction /Mask exceeded max_total_decompressed_bytes".to_string(),
        ));
    }
    let decoded = match decoded_opt {
        Some(buf) => buf,
        None => {
            let extra_est = m_expected.saturating_sub(decoded_len);
            if total_decoded_bytes.saturating_add(extra_est) > limits.max_total_decompressed_bytes {
                return Err(Error::BudgetExceeded(
                    "embedded image /Mask exceeds max_total_decompressed_bytes".to_string(),
                ));
            }
            let params = ImageDecodeParams {
                is_indexed: false,
                bpc: Some(1),
                num_components: Some(1),
                target_dimension: None,
                width: m_w,
                height: m_h,
            };
            let res = mask.decoded_image(&params).map_err(|_| {
                Error::InvalidPdf(
                    "embedded image /Mask stream could not be decoded with a supported codec"
                        .to_string(),
                )
            })?;
            let actual_extra = res.data.len().saturating_sub(decoded_len);
            *total_decoded_bytes = total_decoded_bytes.saturating_add(actual_extra);
            if res.data.len() > limits.max_stream_bytes
                || *total_decoded_bytes > limits.max_total_decompressed_bytes
            {
                return Err(Error::BudgetExceeded(
                    "decoded /Mask exceeded byte budget".to_string(),
                ));
            }
            res.data.into_owned()
        }
    };
    let samples =
        unpack_pdf_samples(&decoded, m_w as usize, m_h as usize, 1, 1).ok_or_else(|| {
            Error::InvalidPdf(
                "embedded image /Mask sample buffer is truncated or invalid".to_string(),
            )
        })?;
    // ISO 32000-1 §8.9.6.2, §8.9.6.3 & Table 90: default /Decode for an image mask is [0 1];
    // select `/Decode` vs `/D` strictly by key presence (never falling through on malformed `/Decode`)
    // and require an array of EXACTLY 2 finite numbers equal to `[0 1]` or `[1 0]`.
    let decode_key: Option<&[u8]> = if dict.contains_key(b"Decode") {
        Some(b"Decode")
    } else if dict.contains_key(b"D") {
        Some(b"D")
    } else {
        None
    };
    let (dmin, dmax) = if let Some(key) = decode_key {
        let raw_arr = dict.get::<HArray<'_>>(key).ok_or_else(|| {
            Error::InvalidPdf("embedded image /Mask stream has non-array /Decode entry".to_string())
        })?;
        let mut nums = Vec::new();
        for elem in raw_arr.iter::<HObject<'_>>() {
            match elem {
                HObject::Number(n) if n.as_f64().is_finite() => nums.push(n.as_f64()),
                _ => {
                    return Err(Error::InvalidPdf(
                        "embedded image /Mask /Decode array contains non-numeric entry".to_string(),
                    ));
                }
            }
        }
        if nums.len() != 2
            || !((nums[0] == 0.0 && nums[1] == 1.0) || (nums[0] == 1.0 && nums[1] == 0.0))
        {
            return Err(Error::InvalidPdf(
                "embedded image /Mask /Decode array must be [0 1] or [1 0]".to_string(),
            ));
        }
        (nums[0], nums[1])
    } else {
        (0.0, 1.0)
    };
    let src_alpha: Vec<u8> = samples
        .into_iter()
        .map(|s| {
            let v = dmin + f64::from(s) * (dmax - dmin);
            if v < 0.5 {
                255
            } else {
                0
            }
        })
        .collect();

    if m_w == target_w && m_h == target_h {
        return Ok(src_alpha);
    }
    let tw = target_w as usize;
    let th = target_h as usize;
    let sw = m_w as usize;
    let sh = m_h as usize;
    let mut resampled = Vec::with_capacity(tw * th);
    for y in 0..th {
        let sy = (y * sh) / th;
        for x in 0..tw {
            let sx = (x * sw) / tw;
            resampled.push(src_alpha[sy * sw + sx]);
        }
    }
    Ok(resampled)
}

/// Evaluate a color-key `/Mask [min_0 max_0 ... min_{n-1} max_{n-1}]` array (ISO 32000-1 §8.9.6.4)
/// against raw unpacked component samples: any pixel whose raw samples all fall within
/// `[min_c..=max_c]` becomes transparent (`0`); all other pixels remain opaque (`255`).
fn decode_color_key_mask_alpha(
    arr: &HArray<'_>,
    samples: &[u16],
    width: u32,
    height: u32,
    channels: usize,
    bpc: u8,
) -> Result<Vec<u8>> {
    let max_sample = ((1u32 << bpc) - 1) as i32;
    let mut bounds: Vec<i32> = Vec::new();
    for item in arr.iter::<HObject<'_>>() {
        match item {
            HObject::Number(n) => {
                let v = n.as_f64();
                if !v.is_finite() || v.fract() != 0.0 || v < 0.0 || v > f64::from(max_sample) {
                    return Err(Error::InvalidPdf(format!(
                        "embedded image color-key /Mask bound out of range for {bpc}-bit component (0..={max_sample})"
                    )));
                }
                bounds.push(v as i32);
            }
            _ => {
                return Err(Error::InvalidPdf(
                    "embedded image color-key /Mask must contain integer pairs".to_string(),
                ));
            }
        }
    }
    if bounds.len() != channels * 2 {
        return Err(Error::InvalidPdf(format!(
            "embedded image color-key /Mask length {} does not match {} channels",
            bounds.len(),
            channels
        )));
    }
    for c in 0..channels {
        if bounds[c * 2] > bounds[c * 2 + 1] {
            return Err(Error::InvalidPdf(
                "embedded image color-key /Mask has reversed [min max] range (min > max)"
                    .to_string(),
            ));
        }
    }
    let px_count = (width as usize).saturating_mul(height as usize);
    let mut alpha = Vec::with_capacity(px_count);
    for i in 0..px_count {
        let mut masked = true;
        for c in 0..channels {
            let s = i32::from(samples[i * channels + c]);
            let lo = bounds[c * 2];
            let hi = bounds[c * 2 + 1];
            if s < lo || s > hi {
                masked = false;
                break;
            }
        }
        alpha.push(if masked { 0 } else { 255 });
    }
    Ok(alpha)
}

fn is_sole_dct_decode(dict: &HDict<'_>) -> bool {
    if let Some(name) = dict
        .get::<HName<'_>>(b"Filter")
        .or_else(|| dict.get::<HName<'_>>(b"F"))
    {
        return matches!(name.as_ref(), b"DCTDecode" | b"DCT");
    }
    if let Some(arr) = dict
        .get::<HArray<'_>>(b"Filter")
        .or_else(|| dict.get::<HArray<'_>>(b"F"))
    {
        let mut iter = arr.iter::<HName<'_>>();
        if let Some(first) = iter.next() {
            return iter.next().is_none() && matches!(first.as_ref(), b"DCTDecode" | b"DCT");
        }
    }
    false
}

// ============================================================================
// Print & Saddle-Stitch Booklet Imposition (Vector-Preserving Form XObjects)
// ============================================================================

/// Page scaling strategy for print & booklet imposition.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum PrintScale {
    /// Scale page up or down proportionally to fill the target cell.
    #[default]
    Fit,
    /// Print at exact 100% scale (1:1 points), centered in the target cell.
    Actual,
    /// Scale down only if the page exceeds the target cell; never enlarge.
    ShrinkOversized,
    /// Explicit percentage scale (e.g., `85.0` = 85%).
    CustomPercent(f32),
}

/// Number of source pages imposed per physical sheet side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NUpLayout {
    /// 1 page per sheet (`1×1`).
    #[default]
    One,
    /// 2 pages per sheet (`2×1`).
    Two,
    /// 4 pages per sheet (`2×2`).
    Four,
    /// 6 pages per sheet (`3×2`).
    Six,
    /// 9 pages per sheet (`3×3`).
    Nine,
}

impl NUpLayout {
    const fn grid(self) -> (usize, usize) {
        match self {
            Self::One => (1, 1),
            Self::Two => (2, 1),
            Self::Four => (2, 2),
            Self::Six => (3, 2),
            Self::Nine => (3, 3),
        }
    }

    /// Pages per physical sheet side.
    pub const fn pages_per_sheet(self) -> usize {
        let (c, r) = self.grid();
        c * r
    }
}

/// Configuration for [`impose_for_print`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PrintOptions {
    /// Target physical paper size (default `PageSize::A4`).
    pub sheet_size: PageSize,
    /// Rotate sheet to landscape orientation (`width > height`).
    pub landscape: bool,
    /// Scaling policy within each cell.
    pub scale: PrintScale,
    /// N-up layout (ignored when `booklet` is `true`, which always uses 2-up spreads).
    pub n_up: NUpLayout,
    /// Enable saddle-stitch booklet imposition (pads to multiple of 4 and pairs spreads).
    pub booklet: bool,
    /// Right-to-left binding / N-up reading order (for Arabic/Hebrew booklets and sheets).
    pub rtl_binding: bool,
    /// Render printable annotation appearances (`/AP /N`) into imposed pages (`false` omits annotations).
    pub include_annotations: bool,
    /// Convert imposed pages to Rec.709 grayscale (`DeviceGray` transparency group + color op conversion).
    pub grayscale: bool,
    /// Outer sheet margin in points (default `18.0`).
    pub margin_pt: f32,
}

impl Default for PrintOptions {
    fn default() -> Self {
        Self {
            sheet_size: PageSize::A4,
            landscape: false,
            scale: PrintScale::Fit,
            n_up: NUpLayout::One,
            booklet: false,
            rtl_binding: false,
            include_annotations: true,
            grayscale: false,
            margin_pt: 18.0,
        }
    }
}

/// Compute exact saddle-stitch booklet spreads (`Vec<(Option<usize>, Option<usize>)>` = `(left_page, right_page)`
/// per physical sheet side) for `page_count` source pages.
///
/// Pads to the next multiple of 4 (`None` = blank padding page). Supports both standard LTR
/// left-binding (`[N, 1], [2, N-1], ...`) and Arabic RTL right-binding (`[1, N], [N-1, 2], ...`).
pub fn compute_booklet_spreads(
    page_count: usize,
    rtl_binding: bool,
) -> Vec<(Option<usize>, Option<usize>)> {
    if page_count == 0 {
        return Vec::new();
    }
    let padded = page_count.div_ceil(4) * 4;
    let sheets = padded / 4;
    let opt = |idx: usize| if idx < page_count { Some(idx) } else { None };
    let mut spreads = Vec::with_capacity(sheets * 2);

    for s in 0..sheets {
        let back_outer = padded - 1 - 2 * s;
        let front_outer = 2 * s;
        let front_inner = 2 * s + 1;
        let back_inner = padded - 2 - 2 * s;

        if rtl_binding {
            spreads.push((opt(front_outer), opt(back_outer)));
            spreads.push((opt(back_inner), opt(front_inner)));
        } else {
            spreads.push((opt(back_outer), opt(front_outer)));
            spreads.push((opt(front_inner), opt(back_inner)));
        }
    }
    spreads
}

/// Generate a print-ready, vector-preserving PDF from `doc` applying [`PrintOptions`] (scaling,
/// N-up 2/4/6/9, or LTR/RTL saddle-stitch booklet imposition).
#[tracing::instrument(level = "info", skip(doc, pages), fields(booklet = opts.booklet, n_up = ?opts.n_up))]
pub fn impose_for_print(
    doc: &Document,
    pages: Option<&[usize]>,
    opts: PrintOptions,
) -> Result<Vec<u8>> {
    impose_for_print_checked(doc, pages, opts).map(|new| new.bytes)
}

/// [`impose_for_print`], and whether something on the pages could not be read to its end, so that
/// the new file may hold content of other pages.
pub fn impose_for_print_checked(
    doc: &Document,
    pages: Option<&[usize]>,
    opts: PrintOptions,
) -> Result<Written> {
    let limits = doc.limits();
    let total = doc.page_count();
    let selected: Vec<usize> = match pages {
        Some(list) => {
            for &p in list {
                if p >= total {
                    return Err(Error::PageOutOfBounds {
                        page: p,
                        count: total,
                    });
                }
            }
            list.to_vec()
        }
        None => {
            crate::pages::ensure_not_truncated(doc, "impose whole PDF for print")?;
            (0..total).collect()
        }
    };
    if selected.is_empty() {
        return Err(Error::InvalidPdf(
            "impose_for_print requires at least one page".to_string(),
        ));
    }

    let (mut sw, mut sh) = opts.sheet_size.dimensions(limits)?;
    let force_landscape = opts.booklet || opts.landscape || matches!(opts.n_up, NUpLayout::Two);
    if force_landscape && sw < sh {
        std::mem::swap(&mut sw, &mut sh);
    }
    let margin = opts.margin_pt.clamp(0.0, sw.min(sh) * 0.25);

    let paper = crate::redact::paper::for_export(doc, &selected)?;
    let doc = paper.as_ref().map_or(doc, |paper| paper.doc.as_ref());
    let mut builder = PdfBuilder::new();
    let catalog_id = builder.try_alloc_id()?;
    let pages_id = builder.try_alloc_id()?;
    let mut copier = PdfCopier::new(doc.raw_pdf(), limits);
    copier.mark_source_pages_tree_pruned();

    let mut form_cache: std::collections::HashMap<usize, (u32, f64, f64)> =
        std::collections::HashMap::new();
    for &src_idx in &selected {
        if form_cache.contains_key(&src_idx) {
            continue;
        }
        let (fid, pw, ph) = page_to_form_xobject_opts(
            doc,
            src_idx,
            &mut copier,
            &mut builder,
            opts.include_annotations,
            opts.grayscale,
            limits,
            paper.as_ref(),
        )?;
        form_cache.insert(src_idx, (fid, pw, ph));
    }

    let mut sheet_page_ids = Vec::new();

    if opts.booklet {
        let spreads = compute_booklet_spreads(selected.len(), opts.rtl_binding);
        let cell_w = ((f64::from(sw) - 2.0 * f64::from(margin)) * 0.5).max(1.0);
        let cell_h = (f64::from(sh) - 2.0 * f64::from(margin)).max(1.0);

        for (left_slot, right_slot) in spreads {
            let mut ops = String::new();
            let mut xobjs = Vec::new();
            let mut slot_seq = 0usize;

            for (col, slot_opt) in [(0usize, left_slot), (1usize, right_slot)] {
                let Some(sel_pos) = slot_opt else {
                    continue;
                };
                let src_idx = selected[sel_pos];
                let (fid, pw, ph) = form_cache[&src_idx];
                let name = format!("P{slot_seq}");
                slot_seq += 1;
                xobjs.push((name.as_bytes().to_vec(), PdfVal::obj_ref(fid)));

                let cell_x = f64::from(margin) + (col as f64) * cell_w;
                let cell_y = f64::from(margin);
                append_placed_form_ops(
                    &mut ops, &name, pw, ph, cell_x, cell_y, cell_w, cell_h, opts.scale,
                );
            }

            let pid = finish_imposed_sheet(&mut builder, pages_id, sw, sh, ops.as_bytes(), xobjs)?;
            sheet_page_ids.push(pid);
        }
    } else {
        let (cols, rows) = opts.n_up.grid();
        let per_sheet = cols * rows;
        let avail_w = (f64::from(sw) - 2.0 * f64::from(margin)).max(1.0);
        let avail_h = (f64::from(sh) - 2.0 * f64::from(margin)).max(1.0);
        let cell_w = avail_w / (cols as f64);
        let cell_h = avail_h / (rows as f64);

        for chunk in selected.chunks(per_sheet) {
            let mut ops = String::new();
            let mut xobjs = Vec::new();

            for (slot_idx, &src_idx) in chunk.iter().enumerate() {
                let row = slot_idx / cols;
                let raw_col = slot_idx % cols;
                let col = if opts.rtl_binding {
                    cols - 1 - raw_col
                } else {
                    raw_col
                };
                let (fid, pw, ph) = form_cache[&src_idx];
                let name = format!("P{slot_idx}");
                xobjs.push((name.as_bytes().to_vec(), PdfVal::obj_ref(fid)));

                let cell_x = f64::from(margin) + (col as f64) * cell_w;
                let cell_y = f64::from(sh) - f64::from(margin) - ((row + 1) as f64) * cell_h;
                append_placed_form_ops(
                    &mut ops, &name, pw, ph, cell_x, cell_y, cell_w, cell_h, opts.scale,
                );
            }

            let pid = finish_imposed_sheet(&mut builder, pages_id, sw, sh, ops.as_bytes(), xobjs)?;
            sheet_page_ids.push(pid);
        }
    }

    let kids: Vec<PdfVal> = sheet_page_ids
        .iter()
        .map(|&id| PdfVal::obj_ref(id))
        .collect();
    builder.set_object(
        pages_id,
        PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Pages")),
            (b"Kids".to_vec(), PdfVal::Array(kids)),
            (b"Count".to_vec(), PdfVal::Int(sheet_page_ids.len() as i64)),
        ]),
    );
    let mut catalog = PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"Catalog")),
        (b"Pages".to_vec(), PdfVal::obj_ref(pages_id)),
    ]);
    crate::layers::keep(&mut builder, &mut catalog, None, limits.max_depth)?;
    builder.set_object(catalog_id, catalog);
    builder.set_catalog_id(catalog_id);
    Ok(Written {
        bytes: builder.finish_compact(limits)?,
        unclear: builder.is_unclear(),
    })
}

/// How many times its own size something is when it is placed in a cell.
pub(crate) fn placed_scale(
    (src_w, src_h): (f64, f64),
    (cell_w, cell_h): (f64, f64),
    scale_mode: PrintScale,
) -> f64 {
    let fit_scale = (cell_w / src_w.max(1.0)).min(cell_h / src_h.max(1.0));
    match scale_mode {
        PrintScale::Fit => fit_scale,
        PrintScale::Actual => 1.0,
        PrintScale::ShrinkOversized => fit_scale.min(1.0),
        PrintScale::CustomPercent(pct) => f64::from(pct.clamp(5.0, 800.0)) / 100.0,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn append_placed_form_ops(
    ops: &mut String,
    xobj_name: &str,
    src_w: f64,
    src_h: f64,
    cell_x: f64,
    cell_y: f64,
    cell_w: f64,
    cell_h: f64,
    scale_mode: PrintScale,
) {
    let s = placed_scale((src_w, src_h), (cell_w, cell_h), scale_mode);
    let draw_w = src_w * s;
    let draw_h = src_h * s;
    let tx = cell_x + (cell_w - draw_w) * 0.5;
    let ty = cell_y + (cell_h - draw_h) * 0.5;

    ops.push_str(&format!(
        "q\n{cell_x:.3} {cell_y:.3} {cell_w:.3} {cell_h:.3} re W n\n{s:.5} 0 0 {s:.5} {tx:.3} {ty:.3} cm\n/{xobj_name} Do\nQ\n"
    ));
}

pub(crate) fn finish_imposed_sheet(
    builder: &mut PdfBuilder,
    pages_id: u32,
    sw: f32,
    sh: f32,
    ops: &[u8],
    xobjs: Vec<(Vec<u8>, PdfVal)>,
) -> Result<u32> {
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(ops, 6);
    let content_id = builder.try_add_object(PdfVal::Stream {
        dict: vec![(b"Filter".to_vec(), PdfVal::name(b"FlateDecode"))],
        data: compressed,
    })?;
    builder.try_add_object(PdfVal::Dict(vec![
        (b"Type".to_vec(), PdfVal::name(b"Page")),
        (b"Parent".to_vec(), PdfVal::obj_ref(pages_id)),
        (
            b"MediaBox".to_vec(),
            PdfVal::rect(0.0, 0.0, f64::from(sw), f64::from(sh)),
        ),
        (b"Contents".to_vec(), PdfVal::obj_ref(content_id)),
        (
            b"Resources".to_vec(),
            PdfVal::Dict(vec![(b"XObject".to_vec(), PdfVal::Dict(xobjs))]),
        ),
    ]))
}

/// `paper` says which annotations are on layers that are not printed. With it, only what the page
/// draws is copied, and nothing that the page leaves open reaches the annotations.
#[allow(clippy::too_many_arguments)]
pub(crate) fn page_to_form_xobject_opts(
    doc: &Document,
    page_idx: usize,
    copier: &mut PdfCopier<'_>,
    builder: &mut PdfBuilder,
    include_annotations: bool,
    grayscale: bool,
    limits: Limits,
    paper: Option<&crate::redact::paper::OnPaper>,
) -> Result<(u32, f64, f64)> {
    let pages = doc.raw_pdf().pages();
    let raw_page = pages.get(page_idx).ok_or(Error::PageOutOfBounds {
        page: page_idx,
        count: pages.len(),
    })?;
    let cb = raw_page.intersected_crop_box();
    let cw = cb.width().max(1.0);
    let ch = cb.height().max(1.0);

    // Enforce preflight budget and propagate violations explicitly (never emit a silent blank page!).
    let pf = match paper {
        Some(_) => preflight_paper(raw_page, limits)?,
        None => preflight_page(raw_page, limits, None)?,
    };
    if pf.has_render_violation() {
        return Err(Error::BudgetExceeded(format!(
            "page {} exceeded preflight safety budget during imposition",
            page_idx + 1
        )));
    }

    let has_contents_entry = raw_page.raw().contains_key(b"Contents");
    // The page would keep its content in memory, and a print job can have very many pages.
    let content = match paper {
        Some(_) => needed::page_content(raw_page, limits),
        None => raw_page.page_stream().map(<[u8]>::to_vec),
    };
    let raw_stream_bytes = match content {
        Some(content) => content,
        None if has_contents_entry => {
            return Err(Error::InvalidPdf(format!(
                "page {} content stream could not be decoded for imposition",
                page_idx + 1
            )));
        }
        None => Vec::new(),
    };
    let stream_bytes = if grayscale {
        rewrite_content_stream_to_grayscale(&raw_stream_bytes)
    } else {
        raw_stream_bytes
    };

    if paper.is_some() {
        copier.for_paper();
    }
    // What the annotations use of the lists of the page.
    let mut shared = Names::default();
    // What the page uses from `/Resources` (its own or inherited from ancestor `/Pages` nodes). For
    // paper that comes with the content below, apart from what the annotations use.
    let mut res_val = if paper.is_some() {
        PdfVal::Dict(Vec::new())
    } else {
        copier.page_list(raw_page.raw(), include_annotations, builder)?
    };
    // If `/Resources` was an indirect reference, resolve a direct mutable dict so annotation
    // appearance XObjects can be registered without mutating a shared dict.
    if let PdfVal::Ref(res_id, _) = res_val {
        res_val = builder
            .get_object(res_id)
            .cloned()
            .filter(|v| matches!(v, PdfVal::Dict(_)))
            .unwrap_or_else(|| PdfVal::Dict(Vec::new()));
    }

    // Optional printable annotation appearances (`/AP /N`) drawn after page content in user space.
    let mut annot_ops = String::new();
    if include_annotations {
        if let Some(annots) = raw_page.raw().get::<HArray<'_>>(b"Annots") {
            let xref = doc.raw_pdf().xref();
            let mut xobj_dict = match res_val.dict_get(b"XObject").cloned() {
                Some(PdfVal::Ref(id, _)) => builder
                    .get_object(id)
                    .cloned()
                    .filter(|v| matches!(v, PdfVal::Dict(_)))
                    .unwrap_or_else(|| PdfVal::Dict(Vec::new())),
                Some(d @ PdfVal::Dict(_)) => d,
                _ => PdfVal::Dict(Vec::new()),
            };
            let mut used_xobj_names: HashSet<Vec<u8>> = xobj_dict
                .dict_entries()
                .map(|entries| entries.iter().map(|(k, _)| k.clone()).collect())
                .unwrap_or_default();
            if paper.is_some() {
                let names = raw_page.resources().x_objects.keys();
                used_xobj_names.extend(names.map(|name| name.as_ref().to_vec()));
            }

            let mut ap_xobjs: Vec<(Vec<u8>, PdfVal)> = Vec::new();
            let mut ap_seq = 0usize;
            for elem in annots.raw_iter() {
                let Some(adict) = (match elem {
                    MaybeRef::Ref(r) => xref.get::<HDict<'_>>(r.into()),
                    MaybeRef::NotRef(HObject::Dict(d)) => Some(d),
                    _ => None,
                }) else {
                    continue;
                };
                let flags = adict.get::<i32>(b"F").unwrap_or(0);
                // ISO 32000-1 §12.5.3 Table 165: Print bit (0x04) must be set and Hidden bit (0x02) must be clear.
                if (flags & 0x04) == 0 || (flags & 0x02) != 0 {
                    continue;
                }
                if paper.is_some_and(|paper| paper.hides(&adict)) {
                    continue;
                }
                let Some(rect) = adict.get::<HRect>(b"Rect") else {
                    continue;
                };
                let rw = (rect.x1 - rect.x0).abs();
                let rh = (rect.y1 - rect.y0).abs();
                if rw < 0.01 || rh < 0.01 {
                    continue;
                }
                let Some(ap_stream) = crate::paper::look_of(&adict) else {
                    continue;
                };
                if paper.is_some() {
                    // It is not on the screen either, and is counted as not printed.
                    if drawing_data(&ap_stream, limits).is_none() {
                        continue;
                    }
                    shared.add(&ap_stream, raw_page.resources(), limits)?;
                }
                let ap_bbox = ap_stream
                    .dict()
                    .get::<HRect>(b"BBox")
                    .unwrap_or(HRect::new(0.0, 0.0, rw, rh));
                // Transform all 4 corners of `/BBox` through the appearance's `/Matrix` (default identity)
                // before fitting into the annotation's `/Rect` (ISO 32000-1 §12.5.5).
                let mat = read_form_matrix(ap_stream.dict());
                let corners = [
                    (ap_bbox.x0, ap_bbox.y0),
                    (ap_bbox.x1, ap_bbox.y0),
                    (ap_bbox.x1, ap_bbox.y1),
                    (ap_bbox.x0, ap_bbox.y1),
                ];
                let mut min_x = f64::INFINITY;
                let mut max_x = f64::NEG_INFINITY;
                let mut min_y = f64::INFINITY;
                let mut max_y = f64::NEG_INFINITY;
                for (cx, cy) in corners {
                    let tx_c = mat[0] * cx + mat[2] * cy + mat[4];
                    let ty_c = mat[1] * cx + mat[3] * cy + mat[5];
                    min_x = min_x.min(tx_c);
                    max_x = max_x.max(tx_c);
                    min_y = min_y.min(ty_c);
                    max_y = max_y.max(ty_c);
                }
                let bw = (max_x - min_x).abs().max(1e-3);
                let bh = (max_y - min_y).abs().max(1e-3);
                let sx = rw / bw;
                let sy = rh / bh;
                let tx = rect.x0.min(rect.x1) - min_x * sx;
                let ty = rect.y0.min(rect.y1) - min_y * sy;

                let ap_val = copier.convert_stream(&ap_stream, builder, 1)?;
                let ap_id = builder.try_add_object(ap_val)?;
                // Allocate a collision-free name against all existing page XObjects.
                let ap_name = loop {
                    ap_seq += 1;
                    let candidate = format!("WqAp{ap_seq}");
                    if used_xobj_names.insert(candidate.as_bytes().to_vec()) {
                        break candidate;
                    }
                };
                ap_xobjs.push((ap_name.as_bytes().to_vec(), PdfVal::obj_ref(ap_id)));
                annot_ops.push_str(&format!(
                    "q\n{sx:.9} 0 0 {sy:.9} {tx:.4} {ty:.4} cm\n/{ap_name} Do\nQ\n"
                ));
            }

            if !ap_xobjs.is_empty() {
                for (k, v) in ap_xobjs {
                    xobj_dict.dict_set(&k, v);
                }
                res_val.dict_set(b"XObject", xobj_dict);
            }
        }
    }

    let content = if paper.is_some() {
        let lists = raw_page.resources();
        let (data, names) = needed::content(&stream_bytes, lists, limits)?;
        let own = names.copy(lists, copier, builder, 1)?;
        let form = builder.try_add_object(PdfVal::Stream {
            dict: vec![
                (b"Type".to_vec(), PdfVal::name(b"XObject")),
                (b"Subtype".to_vec(), PdfVal::name(b"Form")),
                (b"BBox".to_vec(), PdfVal::rect(cb.x0, cb.y0, cb.x1, cb.y1)),
                (b"Resources".to_vec(), own),
                (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
            ],
            data: miniz_oxide::deflate::compress_to_vec_zlib(&data, 6),
        })?;
        let mut around = shared.copy(lists, copier, builder, 1)?;
        let mut drawings: Vec<(Vec<u8>, PdfVal)> = Vec::new();
        for lists in [&around, &res_val] {
            let known = lists.dict_get(b"XObject").and_then(PdfVal::dict_entries);
            drawings.extend(known.into_iter().flatten().cloned());
        }
        let mut name = b"WqPage".to_vec();
        while lists.x_objects.contains_key(&name) {
            name.push(b'_');
        }
        drawings.push((name.clone(), PdfVal::obj_ref(form)));
        around.dict_set(b"XObject", PdfVal::Dict(drawings));
        res_val = around;
        [b"/".as_slice(), &name, b" Do"].concat()
    } else {
        stream_bytes
    };

    // Transform source page user space `[cb.x0..cb.x1] x [cb.y0..cb.y1]` into upright visual space
    // `[0..vis_w] x [0..vis_h]` applying BOTH CropBox origin shift AND `/Rotate`!
    let (vis_w, vis_h, [a, b, c, d, e, f]) = match raw_page.rotation() {
        Rotation::None => (cw, ch, [1.0, 0.0, 0.0, 1.0, -cb.x0, -cb.y0]),
        Rotation::Horizontal => (ch, cw, [0.0, -1.0, 1.0, 0.0, -cb.y0, cb.x1]),
        Rotation::Flipped => (cw, ch, [-1.0, 0.0, 0.0, -1.0, cb.x1, cb.y1]),
        Rotation::FlippedHorizontal => (ch, cw, [0.0, 1.0, -1.0, 0.0, cb.y1, -cb.x0]),
    };

    let mut combined = Vec::with_capacity(content.len() + annot_ops.len() + 128);
    combined.extend_from_slice(
        format!(
            "q\n{a:.6} {b:.6} {c:.6} {d:.6} {e:.4} {f:.4} cm\n{x0:.4} {y0:.4} {cw:.4} {ch:.4} re W n\nq\n",
            x0 = cb.x0,
            y0 = cb.y0,
        )
        .as_bytes(),
    );
    combined.extend_from_slice(&content);
    combined.extend_from_slice(b"\nQ\n");
    if !annot_ops.is_empty() {
        combined.extend_from_slice(annot_ops.as_bytes());
    }
    combined.extend_from_slice(b"Q\n");

    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&combined, 6);
    let mut form_dict = vec![
        (b"Type".to_vec(), PdfVal::name(b"XObject")),
        (b"Subtype".to_vec(), PdfVal::name(b"Form")),
        (b"FormType".to_vec(), PdfVal::Int(1)),
        (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, vis_w, vis_h)),
        (b"Resources".to_vec(), res_val),
        (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
    ];
    if grayscale {
        form_dict.push((
            b"Group".to_vec(),
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Group")),
                (b"S".to_vec(), PdfVal::name(b"Transparency")),
                (b"CS".to_vec(), PdfVal::name(b"DeviceGray")),
            ]),
        ));
    }
    let form_id = builder.try_add_object(PdfVal::Stream {
        dict: form_dict,
        data: compressed,
    })?;
    Ok((form_id, vis_w, vis_h))
}

fn read_form_matrix(dict: &HDict<'_>) -> [f64; 6] {
    let Some(arr) = dict.get::<HArray<'_>>(b"Matrix") else {
        return [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    };
    let nums: Vec<f64> = arr
        .iter::<HObject<'_>>()
        .filter_map(|o| match o {
            HObject::Number(n) => {
                let v = n.as_f64();
                v.is_finite().then_some(v)
            }
            _ => None,
        })
        .collect();
    if nums.len() == 6 {
        [nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]]
    } else {
        [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
    }
}

/// Convert RGB (`rg`/`RG`) and CMYK (`k`/`K`) color operators inside a PDF content stream to
/// Rec.709 luminance grayscale (`g`/`G`), preserving strings, comments, hex strings, dicts,
/// arrays, names, and inline images verbatim.
fn rewrite_content_stream_to_grayscale(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut num_stack: Vec<(usize, f64)> = Vec::new();
    let mut i = 0usize;
    let n = src.len();
    let is_ws = |b: u8| matches!(b, 0x00 | b'\t' | b'\n' | 0x0C | b'\r' | b' ');
    let is_delim = |b: u8| {
        matches!(
            b,
            b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
        )
    };

    fn skip_comment(src: &[u8], mut i: usize) -> usize {
        while i < src.len() && src[i] != b'\n' && src[i] != b'\r' {
            i += 1;
        }
        i
    }
    fn skip_literal_string(src: &[u8], mut i: usize) -> usize {
        let n = src.len();
        if i >= n || src[i] != b'(' {
            return i;
        }
        i += 1;
        let mut depth = 1usize;
        while i < n && depth > 0 {
            match src[i] {
                b'\\' => i = (i + 2).min(n),
                b'(' => {
                    depth += 1;
                    i += 1;
                }
                b')' => {
                    depth -= 1;
                    i += 1;
                }
                _ => i += 1,
            }
        }
        i
    }
    fn skip_hex_string(src: &[u8], mut i: usize) -> usize {
        let n = src.len();
        if i >= n || src[i] != b'<' {
            return i;
        }
        i += 1;
        while i < n && src[i] != b'>' {
            i += 1;
        }
        if i < n {
            i += 1;
        }
        i
    }
    fn skip_name(src: &[u8], mut i: usize) -> usize {
        let n = src.len();
        if i >= n || src[i] != b'/' {
            return i;
        }
        i += 1;
        while i < n
            && !matches!(src[i], 0x00 | b'\t' | b'\n' | 0x0C | b'\r' | b' ')
            && !matches!(
                src[i],
                b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
            )
        {
            i += 1;
        }
        i
    }
    /// Skip a PDF dictionary `<< ... >>` with full lexical awareness of nested dicts,
    /// literal strings `(...)`, hex strings `<...>`, names `/...`, and comments `%...`.
    fn skip_dict(src: &[u8], mut i: usize) -> usize {
        let n = src.len();
        if i + 1 >= n || src[i] != b'<' || src[i + 1] != b'<' {
            return i;
        }
        i += 2;
        let mut depth = 1usize;
        while i < n && depth > 0 {
            match src[i] {
                b'%' => i = skip_comment(src, i),
                b'(' => i = skip_literal_string(src, i),
                b'/' => i = skip_name(src, i),
                b'<' => {
                    if i + 1 < n && src[i + 1] == b'<' {
                        depth += 1;
                        i += 2;
                    } else {
                        i = skip_hex_string(src, i);
                    }
                }
                b'>' => {
                    if i + 1 < n && src[i + 1] == b'>' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                _ => i += 1,
            }
        }
        i
    }
    /// Skip a PDF array `[ ... ]` with full lexical awareness of nested arrays, dicts,
    /// literal strings, hex strings, names, and comments so numbers inside arrays never
    /// collide with color-operator operand stacks.
    fn skip_array(src: &[u8], mut i: usize) -> usize {
        let n = src.len();
        if i >= n || src[i] != b'[' {
            return i;
        }
        i += 1;
        let mut depth = 1usize;
        while i < n && depth > 0 {
            match src[i] {
                b'%' => i = skip_comment(src, i),
                b'(' => i = skip_literal_string(src, i),
                b'/' => i = skip_name(src, i),
                b'<' => {
                    if i + 1 < n && src[i + 1] == b'<' {
                        i = skip_dict(src, i);
                    } else {
                        i = skip_hex_string(src, i);
                    }
                }
                b'[' => {
                    depth += 1;
                    i += 1;
                }
                b']' => {
                    depth -= 1;
                    i += 1;
                }
                _ => i += 1,
            }
        }
        i
    }

    while i < n {
        let b = src[i];
        if is_ws(b) {
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'%' {
            let start = i;
            i = skip_comment(src, i);
            out.extend_from_slice(&src[start..i]);
            continue;
        }
        if b == b'(' {
            num_stack.clear();
            let start = i;
            i = skip_literal_string(src, i);
            out.extend_from_slice(&src[start..i]);
            continue;
        }
        if b == b'<' {
            num_stack.clear();
            let start = i;
            if i + 1 < n && src[i + 1] == b'<' {
                i = skip_dict(src, i);
            } else {
                i = skip_hex_string(src, i);
            }
            out.extend_from_slice(&src[start..i]);
            continue;
        }
        if b == b'[' {
            num_stack.clear();
            let start = i;
            i = skip_array(src, i);
            out.extend_from_slice(&src[start..i]);
            continue;
        }
        if matches!(b, b']' | b'{' | b'}' | b')' | b'>') {
            num_stack.clear();
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'/' {
            num_stack.clear();
            let start = i;
            i = skip_name(src, i);
            out.extend_from_slice(&src[start..i]);
            continue;
        }

        // Regular token (number or operator keyword).
        let tok_start = i;
        while i < n && !is_ws(src[i]) && !is_delim(src[i]) {
            i += 1;
        }
        let tok = &src[tok_start..i];

        // Inline image (`BI <dict entries> ID <single ws> <image data> EI`): parse the inline
        // dictionary with PDF-aware token skipping, compute exact minimum payload length for
        // uncompressed or `/L`-sized inline images, and copy the entire `BI ... EI` verbatim!
        if tok == b"BI" {
            num_stack.clear();
            let bi_start = tok_start;
            let decode_pdf_name = |raw: &[u8]| -> Option<Vec<u8>> {
                let mut decoded = Vec::with_capacity(raw.len());
                let mut k = 0usize;
                while k < raw.len() {
                    if raw[k] == b'#' {
                        if k + 2 >= raw.len() {
                            return None;
                        }
                        let hi = (raw[k + 1] as char).to_digit(16)?;
                        let lo = (raw[k + 2] as char).to_digit(16)?;
                        decoded.push(((hi << 4) | lo) as u8);
                        k += 3;
                    } else {
                        decoded.push(raw[k]);
                        k += 1;
                    }
                }
                Some(decoded)
            };
            let mut img_w: Option<u64> = None;
            let mut img_h: Option<u64> = None;
            let mut img_bpc: Option<u64> = None;
            let mut img_channels: Option<u64> = None;
            let mut img_is_mask = false;
            let mut img_filters: Vec<Vec<u8>> = Vec::new();
            let mut img_explicit_len: Option<usize> = None;
            let mut last_key: Vec<u8> = Vec::new();
            let mut found_id = false;

            while i < n {
                while i < n && is_ws(src[i]) {
                    i += 1;
                }
                if i >= n {
                    break;
                }
                match src[i] {
                    b'%' => i = skip_comment(src, i),
                    b'(' => {
                        i = skip_literal_string(src, i);
                        last_key.clear();
                    }
                    b'<' => {
                        if i + 1 < n && src[i + 1] == b'<' {
                            i = skip_dict(src, i);
                        } else {
                            i = skip_hex_string(src, i);
                        }
                        last_key.clear();
                    }
                    b'[' => {
                        let arr_start = i;
                        i = skip_array(src, i);
                        let slice = &src[arr_start..i];
                        if matches!(last_key.as_slice(), b"F" | b"Filter") {
                            // Extract decoded filter names in order, skipping PDF comments/strings/dicts!
                            let mut j = 1usize;
                            while j < slice.len() {
                                match slice[j] {
                                    b'%' => j = skip_comment(slice, j),
                                    b'(' => j = skip_literal_string(slice, j),
                                    b'<' => {
                                        j = if j + 1 < slice.len() && slice[j + 1] == b'<' {
                                            skip_dict(slice, j)
                                        } else {
                                            skip_hex_string(slice, j)
                                        };
                                    }
                                    b'/' => {
                                        let ns = j + 1;
                                        j = skip_name(slice, j);
                                        let Some(decoded) = decode_pdf_name(&slice[ns..j]) else {
                                            return src.to_vec();
                                        };
                                        img_filters.push(decoded);
                                    }
                                    _ => j += 1,
                                }
                            }
                            if img_filters.is_empty() {
                                img_filters.push(Vec::new());
                            }
                        } else if matches!(last_key.as_slice(), b"CS" | b"ColorSpace") {
                            let mut j = 1usize;
                            while j < slice.len() {
                                match slice[j] {
                                    b'%' => j = skip_comment(slice, j),
                                    b'(' => j = skip_literal_string(slice, j),
                                    b'<' => {
                                        j = if j + 1 < slice.len() && slice[j + 1] == b'<' {
                                            skip_dict(slice, j)
                                        } else {
                                            skip_hex_string(slice, j)
                                        };
                                    }
                                    b'/' => {
                                        let ns = j + 1;
                                        j = skip_name(slice, j);
                                        let Some(decoded) = decode_pdf_name(&slice[ns..j]) else {
                                            return src.to_vec();
                                        };
                                        if matches!(decoded.as_slice(), b"I" | b"Indexed") {
                                            img_channels = Some(1);
                                            break;
                                        }
                                    }
                                    _ => j += 1,
                                }
                            }
                        }
                        last_key.clear();
                    }
                    b'/' => {
                        let ns = i + 1;
                        i = skip_name(src, i);
                        let Some(name_bytes) = decode_pdf_name(&src[ns..i]) else {
                            return src.to_vec();
                        };
                        if last_key.is_empty() {
                            last_key = name_bytes;
                        } else {
                            if matches!(last_key.as_slice(), b"F" | b"Filter") {
                                img_filters.push(name_bytes);
                            } else if matches!(last_key.as_slice(), b"CS" | b"ColorSpace") {
                                img_channels = match name_bytes.as_slice() {
                                    b"G" | b"DeviceGray" | b"I" | b"Indexed" => Some(1),
                                    b"RGB" | b"DeviceRGB" => Some(3),
                                    b"CMYK" | b"DeviceCMYK" => Some(4),
                                    _ => None,
                                };
                            }
                            last_key.clear();
                        }
                    }
                    _ => {
                        let ks = i;
                        while i < n && !is_ws(src[i]) && !is_delim(src[i]) {
                            i += 1;
                        }
                        if i == ks {
                            // Unexpected stray delimiter (e.g. `]`, `)`, `}`, `>`): always advance
                            // so malformed inline-image headers can NEVER loop forever!
                            i += 1;
                            last_key.clear();
                            continue;
                        }
                        let val = &src[ks..i];
                        if val == b"ID" && last_key.is_empty() {
                            found_id = true;
                            break;
                        }
                        if let Ok(s) = std::str::from_utf8(val) {
                            match last_key.as_slice() {
                                b"W" | b"Width" => img_w = s.parse::<u64>().ok(),
                                b"H" | b"Height" => img_h = s.parse::<u64>().ok(),
                                b"BPC" | b"BitsPerComponent" => img_bpc = s.parse::<u64>().ok(),
                                b"IM" | b"ImageMask" => img_is_mask = val == b"true",
                                b"L" | b"Length" => img_explicit_len = s.parse::<usize>().ok(),
                                _ => {}
                            }
                        }
                        last_key.clear();
                    }
                }
            }

            if found_id {
                // Consume the single mandatory whitespace after `ID` (ISO 32000-1 §8.9.7).
                if i < n && is_ws(src[i]) {
                    if src[i] == b'\r' && i + 1 < n && src[i + 1] == b'\n' {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                let data_start = i;
                let img_filtered = !img_filters.is_empty();
                let exact_filter_len = |payload: &[u8], outer_filter: &[u8]| -> Option<usize> {
                    match outer_filter {
                        b"AHx" | b"ASCIIHexDecode" => {
                            payload.iter().position(|&b| b == b'>').map(|p| p + 1)
                        }
                        b"A85" | b"ASCII85Decode" => {
                            payload.windows(2).position(|w| w == b"~>").map(|p| p + 2)
                        }
                        b"RL" | b"RunLengthDecode" => {
                            let mut pos = 0usize;
                            while pos < payload.len() {
                                let b = payload[pos];
                                pos += 1;
                                if b == 128 {
                                    return Some(pos);
                                } else if b < 128 {
                                    pos = pos.saturating_add(usize::from(b) + 1);
                                } else {
                                    pos = pos.saturating_add(1);
                                }
                            }
                            None
                        }
                        b"DCT" | b"DCTDecode" => {
                            if payload.len() < 4 || payload[0] != 0xFF || payload[1] != 0xD8 {
                                return None;
                            }
                            let mut pos = 2usize;
                            while pos + 1 < payload.len() {
                                if payload[pos] != 0xFF {
                                    pos += 1;
                                    continue;
                                }
                                while pos < payload.len() && payload[pos] == 0xFF {
                                    pos += 1;
                                }
                                if pos >= payload.len() {
                                    break;
                                }
                                let marker = payload[pos];
                                pos += 1;
                                if marker == 0xD9 {
                                    return Some(pos);
                                }
                                if marker == 0x00
                                    || (0xD0..=0xD8).contains(&marker)
                                    || marker == 0x01
                                {
                                    continue;
                                }
                                if pos + 2 > payload.len() {
                                    break;
                                }
                                let seg_len =
                                    u16::from_be_bytes([payload[pos], payload[pos + 1]]) as usize;
                                if seg_len < 2 || pos + seg_len > payload.len() {
                                    break;
                                }
                                pos += seg_len;
                                if marker == 0xDA {
                                    // Entropy-coded scan: skip stuffed `FF 00` and restart markers `FF D0..D7`.
                                    while pos + 1 < payload.len() {
                                        if payload[pos] == 0xFF {
                                            let next = payload[pos + 1];
                                            if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                                                pos += 2;
                                                continue;
                                            }
                                            if next == 0xFF {
                                                pos += 1;
                                                continue;
                                            }
                                            break;
                                        }
                                        pos += 1;
                                    }
                                }
                            }
                            None
                        }
                        b"Fl" | b"FlateDecode" => {
                            use miniz_oxide::inflate::core::{
                                decompress, inflate_flags, DecompressorOxide,
                            };
                            use miniz_oxide::inflate::TINFLStatus;
                            const WINDOW_SIZE: usize = 32 * 1024;
                            let mut state = DecompressorOxide::new();
                            let mut ring = vec![0u8; WINDOW_SIZE];
                            let mut out_pos = 0usize;
                            let mut consumed = 0usize;
                            let mut total_out = 0usize;
                            let flags = inflate_flags::TINFL_FLAG_PARSE_ZLIB_HEADER;
                            while consumed < payload.len() && total_out < 8 * 1024 * 1024 {
                                let (status, c, p) = decompress(
                                    &mut state,
                                    &payload[consumed..],
                                    &mut ring,
                                    out_pos,
                                    flags,
                                );
                                consumed += c;
                                total_out += p;
                                out_pos = (out_pos + p) & (WINDOW_SIZE - 1);
                                match status {
                                    TINFLStatus::Done => return Some(consumed),
                                    TINFLStatus::HasMoreOutput => {
                                        if c == 0 && p == 0 {
                                            break;
                                        }
                                    }
                                    _ => break,
                                }
                            }
                            None
                        }
                        _ => None,
                    }
                };
                let min_payload: usize = if let Some(el) = img_explicit_len {
                    el
                } else if !img_filtered {
                    if let (Some(w), Some(h)) = (img_w, img_h) {
                        let ch = if img_is_mask {
                            1
                        } else {
                            img_channels.unwrap_or(1)
                        };
                        let bpc = if img_is_mask { 1 } else { img_bpc.unwrap_or(8) };
                        let row_bytes = w.saturating_mul(ch).saturating_mul(bpc).div_ceil(8);
                        usize::try_from(row_bytes.saturating_mul(h)).unwrap_or(0)
                    } else {
                        0
                    }
                } else {
                    match img_filters
                        .first()
                        .and_then(|f| exact_filter_len(&src[data_start..], f))
                    {
                        Some(exact_len) => exact_len,
                        // Fail safe: when a compressed inline image's exact byte boundary cannot
                        // be proven (e.g. >8 MiB Flate payload or unrecognized filter without /L),
                        // preserve the entire stream unchanged rather than risking premature `EI` split.
                        None => return src.to_vec(),
                    }
                };
                i = data_start.saturating_add(min_payload).min(n);

                // Scan for `EI` preceded by whitespace (or at exact end of min_payload) and
                // followed by EOF or PDF whitespace/delimiter + plausible PDF content bytes.
                while i + 2 <= n {
                    let prev_ok = i == data_start
                        || (min_payload > 0 && i == data_start.saturating_add(min_payload))
                        || is_ws(src[i - 1]);
                    let next_ok = i + 2 == n || is_ws(src[i + 2]) || is_delim(src[i + 2]);
                    if &src[i..i + 2] == b"EI" && prev_ok && next_ok {
                        let lookahead_ok = src[i + 2..]
                            .iter()
                            .take(16)
                            .all(|&c| is_ws(c) || (0x20..=0x7E).contains(&c));
                        if !img_filtered || min_payload > 0 || lookahead_ok {
                            i += 2;
                            break;
                        }
                    }
                    i += 1;
                }
                if i > n {
                    i = n;
                }
            }
            out.extend_from_slice(&src[bi_start..i]);
            continue;
        }

        if let Ok(s) = std::str::from_utf8(tok) {
            if let Ok(v) = s.parse::<f64>() {
                if v.is_finite() {
                    let out_pos = out.len();
                    num_stack.push((out_pos, v));
                    out.extend_from_slice(tok);
                    continue;
                }
            }
        }

        match tok {
            b"rg" | b"RG" if num_stack.len() >= 3 => {
                let b_c = num_stack.pop().unwrap().1;
                let g_c = num_stack.pop().unwrap().1;
                let (first_pos, r_c) = num_stack.pop().unwrap();
                num_stack.clear();
                let luma = (0.2126 * r_c + 0.7152 * g_c + 0.0722 * b_c).clamp(0.0, 1.0);
                out.truncate(first_pos);
                let op = if tok == b"rg" { "g" } else { "G" };
                out.extend_from_slice(format!("{luma:.4} {op}").as_bytes());
            }
            b"k" | b"K" if num_stack.len() >= 4 => {
                let k_c = num_stack.pop().unwrap().1;
                let y_c = num_stack.pop().unwrap().1;
                let m_c = num_stack.pop().unwrap().1;
                let (first_pos, c_c) = num_stack.pop().unwrap();
                num_stack.clear();
                let r = (1.0 - c_c.clamp(0.0, 1.0)) * (1.0 - k_c.clamp(0.0, 1.0));
                let g = (1.0 - m_c.clamp(0.0, 1.0)) * (1.0 - k_c.clamp(0.0, 1.0));
                let b = (1.0 - y_c.clamp(0.0, 1.0)) * (1.0 - k_c.clamp(0.0, 1.0));
                let luma = (0.2126 * r + 0.7152 * g + 0.0722 * b).clamp(0.0, 1.0);
                out.truncate(first_pos);
                let op = if tok == b"k" { "g" } else { "G" };
                out.extend_from_slice(format!("{luma:.4} {op}").as_bytes());
            }
            _ => {
                num_stack.clear();
                out.extend_from_slice(tok);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_io::{decode_image, encode_jpeg};
    use pdf_writer::{
        Content, Filter as WFilter, Name, Pdf as WPdf, Rect as WRect, Ref as WRef, Str,
    };

    fn make_text_pdf(pages: &[&str]) -> Vec<u8> {
        let mut pdf = WPdf::new();
        pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        let font_id = WRef::new(3);
        let mut kids = Vec::new();
        let mut next = 4i32;
        for _ in pages {
            kids.push(WRef::new(next));
            next += 2;
        }
        pdf.pages(WRef::new(2))
            .kids(kids.iter().copied())
            .count(kids.len() as i32);
        pdf.type1_font(font_id).base_font(Name(b"Helvetica"));
        for (i, txt) in pages.iter().enumerate() {
            let pid = kids[i];
            let cid = WRef::new(pid.get() + 1);
            let mut c = Content::new();
            c.begin_text();
            c.set_font(Name(b"F1"), 12.0);
            c.next_line(72.0, 720.0);
            c.show(Str(txt.as_bytes()));
            c.end_text();
            pdf.stream(cid, &c.finish());
            pdf.page(pid)
                .parent(WRef::new(2))
                .media_box(WRect::new(0.0, 0.0, 612.0, 792.0))
                .contents(cid)
                .resources()
                .fonts()
                .pair(Name(b"F1"), font_id);
        }
        pdf.finish()
    }

    #[test]
    fn text_export_supports_plain_markdown_and_escaped_html() {
        let raw = make_text_pdf(&["Hello <World> & Friends", "Second Page"]);
        let doc = Document::open(raw, Limits::standalone()).unwrap();

        let plain = export_text(&doc, None, TextExportFormat::PlainText).unwrap();
        assert!(plain.contains("Hello <World> & Friends"));
        assert!(plain.contains("Second Page"));

        let md = export_text(&doc, None, TextExportFormat::Markdown).unwrap();
        assert!(md.contains("## Page 1"));
        assert!(md.contains("## Page 2"));

        let html = export_text(&doc, None, TextExportFormat::Html).unwrap();
        assert!(html.contains("dir=\"ltr\""));
        assert!(html.contains("Hello &lt;World&gt; &amp; Friends"));
    }

    #[test]
    fn extract_embedded_images_passes_through_jpeg_losslessly_and_decodes_flate_to_png() {
        let rgba = vec![200u8; 8 * 8 * 4];
        let jpg = encode_jpeg(8, 8, &rgba, 85).unwrap();
        let rgb_flate = miniz_oxide::deflate::compress_to_vec_zlib(&[128u8; 4 * 4 * 3], 6);

        let mut pdf = WPdf::new();
        pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut im1 = pdf.image_xobject(WRef::new(4), &jpg);
            im1.width(8).height(8).bits_per_component(8);
            im1.color_space().device_rgb();
            im1.filter(WFilter::DctDecode);
        }
        {
            let mut im2 = pdf.image_xobject(WRef::new(5), &rgb_flate);
            im2.width(4).height(4).bits_per_component(8);
            im2.color_space().device_rgb();
            im2.filter(WFilter::FlateDecode);
        }
        let mut c = Content::new();
        c.x_object(Name(b"ImJpg"));
        c.x_object(Name(b"ImPng"));
        pdf.stream(WRef::new(6), &c.finish());
        {
            let mut page = pdf.page(WRef::new(3));
            page.parent(WRef::new(2))
                .media_box(WRect::new(0.0, 0.0, 200.0, 200.0))
                .contents(WRef::new(6));
            let mut res = page.resources();
            let mut xo = res.x_objects();
            xo.pair(Name(b"ImJpg"), WRef::new(4));
            xo.pair(Name(b"ImPng"), WRef::new(5));
        }
        let doc = Document::open(pdf.finish(), Limits::standalone()).unwrap();
        let imgs = extract_embedded_images(&doc, None).expect("extract images");
        assert_eq!(imgs.len(), 2);

        let j = imgs
            .iter()
            .find(|i| i.name == "ImJpg")
            .expect("JPEG extracted");
        assert_eq!(j.format, ImageFormat::Jpeg);
        assert_eq!(
            j.bytes, jpg,
            "JPEG must be passed through losslessly byte-for-byte"
        );

        let p = imgs
            .iter()
            .find(|i| i.name == "ImPng")
            .expect("PNG extracted");
        assert_eq!(p.format, ImageFormat::Png);
        assert_eq!(p.width, 4);
        assert_eq!(p.height, 4);
        assert!(p.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn extract_embedded_images_enforces_budget_on_unused_bomb_and_handles_indexed_1bit_and_resampled_smask(
    ) {
        // 1. Unused Flate bomb in page /Resources (never invoked by /Contents): MUST fail closed!
        let bomb_raw = vec![0u8; 200_000];
        let bomb_z = miniz_oxide::deflate::compress_to_vec_zlib(&bomb_raw, 9);
        let mut bomb_pdf = WPdf::new();
        bomb_pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        bomb_pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut im = bomb_pdf.image_xobject(WRef::new(4), &bomb_z);
            im.width(200).height(200).bits_per_component(8);
            im.color_space().device_rgb();
            im.filter(WFilter::FlateDecode);
        }
        bomb_pdf.stream(WRef::new(5), b"");
        bomb_pdf
            .page(WRef::new(3))
            .parent(WRef::new(2))
            .media_box(WRect::new(0.0, 0.0, 200.0, 200.0))
            .contents(WRef::new(5))
            .resources()
            .x_objects()
            .pair(Name(b"UnusedBomb"), WRef::new(4));
        let mut tight = Limits::standalone();
        tight.max_stream_bytes = 64 * 1024;
        tight.max_total_decompressed_bytes = 64 * 1024;
        let bomb_doc = Document::open(bomb_pdf.finish(), tight).unwrap();
        assert!(
            matches!(
                extract_embedded_images(&bomb_doc, None),
                Err(Error::BudgetExceeded(_))
            ),
            "unused Flate bomb image must hit bounded extraction budget"
        );

        // 2. 1-bit Indexed image with inherited `/Resources` and a 2x2 `/SMask` on a 4x4 image!
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = raw.len();
        raw.extend_from_slice(
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] /Resources << /XObject << /ImIdx 4 0 R >> >> >>\nendobj\n",
        );
        let off3 = raw.len();
        raw.extend_from_slice(b"3 0 obj\n<< /Type /Page /Parent 2 0 R >>\nendobj\n");
        // 4x4 1-bit image: 1 byte per row = 4 bytes total; bit 0 = palette[0] (red), bit 1 = palette[1] (blue).
        let img_data = [0xA0u8, 0x50, 0xA0, 0x50];
        let off4 = raw.len();
        raw.extend_from_slice(
            format!(
                "4 0 obj\n<< /Type /XObject /Subtype /Image /Width 4 /Height 4 /BitsPerComponent 1 /ColorSpace [/Indexed /DeviceRGB 1 <FF00000000FF>] /SMask 5 0 R /Length {} >>\nstream\n",
                img_data.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(&img_data);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        // 2x2 8-bit SMask (different size from 4x4 parent -> resampled!)
        let sm_data = [64u8, 255, 128, 0];
        let off5 = raw.len();
        raw.extend_from_slice(
            format!(
                "5 0 obj\n<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /BitsPerComponent 8 /ColorSpace /DeviceGray /Length {} >>\nstream\n",
                sm_data.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(&sm_data);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
        for off in [off1, off2, off3, off4, off5] {
            raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        raw.extend_from_slice(b"trailer\n<< /Size 6 /Root 1 0 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        let doc = Document::open(raw, Limits::standalone()).unwrap();
        let imgs = extract_embedded_images(&doc, None).unwrap();
        assert_eq!(imgs.len(), 1, "must find image inside inherited /Resources");
        let dec = decode_image(&imgs[0].bytes, Limits::standalone()).unwrap();
        assert_eq!((dec.width, dec.height), (4, 4));
        // Pixel (0,0) has bit=1 -> palette[1] = blue (0, 0, 255), alpha from SMask(0,0) = 64!
        assert_eq!(&dec.pixels[0..3], &[0, 0, 255]);
        assert_eq!(dec.alpha.as_ref().unwrap()[0], 64);
    }

    #[test]
    fn imposition_handles_source_rotation_annotations_toggle_and_propagates_preflight_errors() {
        // Source page rotated 90 degrees with a printable annotation appearance stream!
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 400] /Rotate 90 /Contents 4 0 R /Annots [6 0 R] /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n",
        );
        let s1 = b"BT /F1 12 Tf 10 100 Td (BODY_ROTATED) Tj ET";
        let off4 = raw.len();
        raw.extend_from_slice(format!("4 0 obj\n<< /Length {} >>\nstream\n", s1.len()).as_bytes());
        raw.extend_from_slice(s1);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off5 = raw.len();
        raw.extend_from_slice(
            b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
        );
        let off6 = raw.len();
        raw.extend_from_slice(
            b"6 0 obj\n<< /Type /Annot /Subtype /Stamp /F 4 /Rect [120 10 195 50] /AP << /N 7 0 R >> >>\nendobj\n",
        );
        let ap_ops = b"BT /F1 10 Tf 5 10 Td (ANNOT_APPEARANCE) Tj ET";
        let off7 = raw.len();
        raw.extend_from_slice(
            format!(
                "7 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 90 40] /Resources << /Font << /F1 5 0 R >> >> /Length {} >>\nstream\n",
                ap_ops.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(ap_ops);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 8\n0000000000 65535 f \n");
        for off in [off1, off2, off3, off4, off5, off6, off7] {
            raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        raw.extend_from_slice(b"trailer\n<< /Size 8 /Root 1 0 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        let doc = Document::open(raw, Limits::standalone()).unwrap();
        let with_annots = impose_for_print(
            &doc,
            None,
            PrintOptions {
                include_annotations: true,
                ..Default::default()
            },
        )
        .unwrap();
        let d_with = Document::open(with_annots, Limits::standalone()).unwrap();
        let pt_with = d_with.page_text(0).unwrap();
        let compact_with: String = pt_with
            .text
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact_with.contains("BODY_ROTATED"),
            "rotated body text must be present: {compact_with}"
        );
        assert!(
            compact_with.contains("ANNOT_APPEARANCE"),
            "include_annotations: true must render /AP /N: {compact_with}"
        );
        // Verify 90-degree rotation actually transformed horizontal source text into vertical glyphs.
        let xs: Vec<f32> = pt_with.glyphs.iter().map(|g| g.rect.x).collect();
        let ys: Vec<f32> = pt_with.glyphs.iter().map(|g| g.rect.y).collect();
        let span_x = xs.iter().copied().fold(f32::NEG_INFINITY, f32::max)
            - xs.iter().copied().fold(f32::INFINITY, f32::min);
        let span_y = ys.iter().copied().fold(f32::NEG_INFINITY, f32::max)
            - ys.iter().copied().fold(f32::INFINITY, f32::min);
        assert!(
            span_y > span_x,
            "90° CW rotated page text should span vertically (span_y={span_y}, span_x={span_x})"
        );

        let without_annots = impose_for_print(
            &doc,
            None,
            PrintOptions {
                include_annotations: false,
                ..Default::default()
            },
        )
        .unwrap();
        let d_without = Document::open(without_annots, Limits::standalone()).unwrap();
        let compact_without: String = d_without
            .page_text(0)
            .unwrap()
            .text
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(compact_without.contains("BODY_ROTATED"));
        assert!(
            !compact_without.contains("ANNOT_APPEARANCE"),
            "include_annotations: false must omit /AP /N: {compact_without}"
        );

        // Preflight budget violations must propagate explicitly as Err instead of emitting blank pages.
        let mut tight = Limits::standalone();
        tight.max_ops_per_page = 1;
        let doc_tight = Document::open(doc.raw_pdf().data().as_ref().to_vec(), tight).unwrap();
        let err = impose_for_print(&doc_tight, None, PrintOptions::default()).unwrap_err();
        assert!(
            matches!(err, Error::BudgetExceeded(_)),
            "preflight violation must propagate as BudgetExceeded, got: {err:?}"
        );
    }

    #[test]
    fn booklet_spreads_and_n_up_imposition_produce_valid_vector_pdfs() {
        let ltr = compute_booklet_spreads(6, false);
        assert_eq!(
            ltr,
            vec![
                (None, Some(0)),
                (Some(1), None),
                (Some(5), Some(2)),
                (Some(3), Some(4)),
            ]
        );
        let rtl = compute_booklet_spreads(6, true);
        assert_eq!(
            rtl,
            vec![
                (Some(0), None),
                (None, Some(1)),
                (Some(2), Some(5)),
                (Some(4), Some(3)),
            ]
        );

        let raw = make_text_pdf(&["P1", "P2", "P3", "P4", "P5", "P6"]);
        let doc = Document::open(raw, Limits::standalone()).unwrap();

        let booklet_pdf = impose_for_print(
            &doc,
            None,
            PrintOptions {
                booklet: true,
                ..Default::default()
            },
        )
        .expect("booklet imposition");
        let bdoc = Document::open(booklet_pdf, Limits::standalone()).unwrap();
        assert_eq!(bdoc.page_count(), 4);
        assert!(bdoc.page_text(0).unwrap().text.contains("P1"));
        assert!(bdoc.page_text(2).unwrap().text.contains("P3"));
        assert!(bdoc.page_text(2).unwrap().text.contains("P6"));

        let nup4 = impose_for_print(
            &doc,
            None,
            PrintOptions {
                n_up: NUpLayout::Four,
                ..Default::default()
            },
        )
        .expect("4-up imposition");
        let ndoc = Document::open(nup4, Limits::standalone()).unwrap();
        assert_eq!(ndoc.page_count(), 2);
        let sheet0_text = ndoc.page_text(0).unwrap().text.clone();
        assert!(sheet0_text.contains("P1") && sheet0_text.contains("P4"));
    }

    #[test]
    fn round3_imposition_print_flag_matrix_collision_and_grayscale() {
        // Page has existing `/WqAp1` XObject, color fill `1 0 0 rg`, and 4 annotations:
        // - `/F 4` (Print): MUST print, with rotated `/Matrix` and non-colliding XObject name!
        // - absent `/F`: MUST NOT print
        // - `/F 0` (screen-only): MUST NOT print
        // - `/F 6` (Print + Hidden): MUST NOT print
        let mut raw = Vec::new();
        raw.extend_from_slice(b"%PDF-1.7\n");
        let off1 = raw.len();
        raw.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = raw.len();
        raw.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        let off3 = raw.len();
        raw.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Contents 4 0 R /Annots [6 0 R 8 0 R 9 0 R 10 0 R] /Resources << /Font << /F1 5 0 R >> /XObject << /WqAp1 11 0 R >> >> >>\nendobj\n",
        );
        let s1 = b"1 0 0 rg 10 10 40 40 re f /WqAp1 Do";
        let off4 = raw.len();
        raw.extend_from_slice(format!("4 0 obj\n<< /Length {} >>\nstream\n", s1.len()).as_bytes());
        raw.extend_from_slice(s1);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off5 = raw.len();
        raw.extend_from_slice(
            b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
        );
        let off6 = raw.len();
        raw.extend_from_slice(
            b"6 0 obj\n<< /Type /Annot /Subtype /Stamp /F 4 /Rect [100 100 180 140] /AP << /N 7 0 R >> >>\nendobj\n",
        );
        let ap_ok = b"BT /F1 10 Tf 2 10 Td (PRINT_OK) Tj ET";
        let off7 = raw.len();
        raw.extend_from_slice(
            format!(
                "7 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 80 40] /Matrix [0 1 -1 0 40 0] /Resources << /Font << /F1 5 0 R >> >> /Length {} >>\nstream\n",
                ap_ok.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(ap_ok);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let off8 = raw.len();
        raw.extend_from_slice(
            b"8 0 obj\n<< /Type /Annot /Subtype /Stamp /Rect [10 10 80 40] /AP << /N 12 0 R >> >>\nendobj\n",
        );
        let off9 = raw.len();
        raw.extend_from_slice(
            b"9 0 obj\n<< /Type /Annot /Subtype /Stamp /F 0 /Rect [10 50 80 80] /AP << /N 12 0 R >> >>\nendobj\n",
        );
        let off10 = raw.len();
        raw.extend_from_slice(
            b"10 0 obj\n<< /Type /Annot /Subtype /Stamp /F 6 /Rect [10 90 80 120] /AP << /N 12 0 R >> >>\nendobj\n",
        );
        let existing_ops = b"BT /F1 10 Tf 5 200 Td (ORIG_WQAP1) Tj ET";
        let off11 = raw.len();
        raw.extend_from_slice(
            format!(
                "11 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 100 250] /Resources << /Font << /F1 5 0 R >> >> /Length {} >>\nstream\n",
                existing_ops.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(existing_ops);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let ap_no = b"BT /F1 10 Tf 2 10 Td (MUST_NOT_PRINT) Tj ET";
        let off12 = raw.len();
        raw.extend_from_slice(
            format!(
                "12 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 80 40] /Resources << /Font << /F1 5 0 R >> >> /Length {} >>\nstream\n",
                ap_no.len()
            )
            .as_bytes(),
        );
        raw.extend_from_slice(ap_no);
        raw.extend_from_slice(b"\nendstream\nendobj\n");
        let xref_off = raw.len();
        raw.extend_from_slice(b"xref\n0 13\n0000000000 65535 f \n");
        for off in [
            off1, off2, off3, off4, off5, off6, off7, off8, off9, off10, off11, off12,
        ] {
            raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        raw.extend_from_slice(b"trailer\n<< /Size 13 /Root 1 0 R >>\n");
        raw.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());

        let doc = Document::open(raw, Limits::standalone()).unwrap();
        let gray_pdf = impose_for_print(
            &doc,
            None,
            PrintOptions {
                include_annotations: true,
                grayscale: true,
                ..Default::default()
            },
        )
        .unwrap();
        let gdoc = Document::open(gray_pdf.clone(), Limits::standalone()).unwrap();
        let pt = gdoc.page_text(0).unwrap();
        let text: String = pt.text.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            text.contains("ORIG_WQAP1"),
            "existing /WqAp1 XObject must not be overwritten: {text}"
        );
        // `/Matrix [0 1 -1 0 40 0]` rotates the `/F 4` stamp 90°, so its glyphs are vertical!
        assert!(
            text.contains("RINT_OK") || text.contains("PRINT_OK"),
            "/F 4 rotated annotation must print: {text}"
        );
        assert!(
            !text.contains("MUST_NOT_PRINT"),
            "absent /F, /F 0, and /F 6 annotations must NOT print: {text}"
        );
        assert!(
            gray_pdf
                .windows(b"/DeviceGray".len())
                .any(|w| w == b"/DeviceGray"),
            "grayscale imposition must emit /DeviceGray transparency group"
        );
        // Verify `rewrite_content_stream_to_grayscale` converts RGB/CMYK color ops cleanly.
        let rewritten = String::from_utf8(rewrite_content_stream_to_grayscale(
            b"1 0 0 rg (1 0 0 rg) Tj 0 1 0 RG 0 0 0 1 k",
        ))
        .unwrap();
        assert!(rewritten.contains("0.2126 g"));
        assert!(
            rewritten.contains("(1 0 0 rg)"),
            "string literals must remain untouched"
        );
        assert!(rewritten.contains("0.7152 G"));
        assert!(rewritten.contains("0.0000 g"));
    }

    #[test]
    fn round3_masked_jpeg_extracts_as_png_and_truncated_smask_errors() {
        let rgba = vec![200u8; 4 * 4 * 4];
        let jpg = encode_jpeg(4, 4, &rgba, 90).unwrap();
        let smask_ok = vec![128u8; 4 * 4];

        // 1. Valid `/DCTDecode` image with 8-bit grayscale `/SMask` -> extracted as PNG with alpha=128!
        let mut pdf = WPdf::new();
        pdf.catalog(WRef::new(1)).pages(WRef::new(2));
        pdf.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut sm = pdf.image_xobject(WRef::new(5), &smask_ok);
            sm.width(4).height(4).bits_per_component(8);
            sm.color_space().device_gray();
        }
        {
            let mut im = pdf.image_xobject(WRef::new(4), &jpg);
            im.width(4).height(4).bits_per_component(8);
            im.color_space().device_rgb();
            im.filter(WFilter::DctDecode);
            im.s_mask(WRef::new(5));
        }
        pdf.stream(WRef::new(6), b"/ImJpgSm Do");
        pdf.page(WRef::new(3))
            .parent(WRef::new(2))
            .media_box(WRect::new(0.0, 0.0, 100.0, 100.0))
            .contents(WRef::new(6))
            .resources()
            .x_objects()
            .pair(Name(b"ImJpgSm"), WRef::new(4));
        let doc = Document::open(pdf.finish(), Limits::standalone()).unwrap();
        let imgs = extract_embedded_images(&doc, None).unwrap();
        assert_eq!(
            imgs.len(),
            1,
            "masked JPEG must be decoded and extracted as PNG"
        );
        assert_eq!(imgs[0].format, ImageFormat::Png);
        let dec = decode_image(&imgs[0].bytes, Limits::standalone()).unwrap();
        assert_eq!(dec.alpha.as_ref().unwrap()[0], 128);

        // 2. Truncated `/SMask` sample buffer MUST return Err instead of silently emitting opaque PNG!
        let mut bad = WPdf::new();
        bad.catalog(WRef::new(1)).pages(WRef::new(2));
        bad.pages(WRef::new(2)).kids([WRef::new(3)]).count(1);
        {
            let mut sm = bad.image_xobject(WRef::new(5), &[128u8; 3]); // truncated: needs 16 bytes!
            sm.width(4).height(4).bits_per_component(8);
            sm.color_space().device_gray();
        }
        {
            let mut im = bad.image_xobject(WRef::new(4), &[200u8; 4 * 4 * 3]);
            im.width(4).height(4).bits_per_component(8);
            im.color_space().device_rgb();
            im.s_mask(WRef::new(5));
        }
        bad.stream(WRef::new(6), b"/ImBadSm Do");
        bad.page(WRef::new(3))
            .parent(WRef::new(2))
            .media_box(WRect::new(0.0, 0.0, 100.0, 100.0))
            .contents(WRef::new(6))
            .resources()
            .x_objects()
            .pair(Name(b"ImBadSm"), WRef::new(4));
        let bad_doc = Document::open(bad.finish(), Limits::standalone()).unwrap();
        assert!(
            matches!(
                extract_embedded_images(&bad_doc, None),
                Err(Error::InvalidPdf(_))
            ),
            "truncated /SMask must fail explicitly instead of silently dropping transparency"
        );
    }

    #[test]
    fn round4_explicit_image_mask_color_key_mask_and_pdf_aware_grayscale_rewriter() {
        // 1. JPEG-backed image with explicit 1-bit `/Mask` stream -> MUST decode to PNG with alpha
        //    (NOT lossless opaque JPEG passthrough!). Row 0 bit 0 = 1 (masked -> alpha 0),
        //    remaining bits = 0 (painted -> alpha 255).
        let rgba = vec![200u8; 4 * 4 * 4];
        let jpg = encode_jpeg(4, 4, &rgba, 90).unwrap();
        let mut b = PdfBuilder::new();
        let cat = b.alloc_id();
        let pages = b.alloc_id();
        let page_id = b.alloc_id();
        let mask_id = b.alloc_id();
        let im_exp_id = b.alloc_id();
        let im_key_id = b.alloc_id();
        let content_id = b.alloc_id();

        // 4x4 1-bit explicit mask: 1 byte per row; row 0 = 0b1000_0000 (pixel 0 masked out, pixels 1..3 opaque)
        b.set_object(
            mask_id,
            PdfVal::Stream {
                dict: vec![
                    (b"Type".to_vec(), PdfVal::name(b"XObject")),
                    (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                    (b"Width".to_vec(), PdfVal::Int(4)),
                    (b"Height".to_vec(), PdfVal::Int(4)),
                    (b"BitsPerComponent".to_vec(), PdfVal::Int(1)),
                    (b"ImageMask".to_vec(), PdfVal::Bool(true)),
                ],
                data: vec![0x80u8, 0x00, 0x00, 0x00],
            },
        );
        b.set_object(
            im_exp_id,
            PdfVal::Stream {
                dict: vec![
                    (b"Type".to_vec(), PdfVal::name(b"XObject")),
                    (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                    (b"Width".to_vec(), PdfVal::Int(4)),
                    (b"Height".to_vec(), PdfVal::Int(4)),
                    (b"BitsPerComponent".to_vec(), PdfVal::Int(8)),
                    (b"ColorSpace".to_vec(), PdfVal::name(b"DeviceRGB")),
                    (b"Filter".to_vec(), PdfVal::name(b"DCTDecode")),
                    (b"Mask".to_vec(), PdfVal::obj_ref(mask_id)),
                ],
                data: jpg,
            },
        );
        // 2. RGB image with color-key `/Mask [255 255 0 0 255 255]` (magenta keyed transparent!).
        let mut rgb = vec![10u8, 20, 30, 255, 0, 255, 10, 20, 30, 10, 20, 30];
        rgb.resize(2 * 2 * 3, 10);
        b.set_object(
            im_key_id,
            PdfVal::Stream {
                dict: vec![
                    (b"Type".to_vec(), PdfVal::name(b"XObject")),
                    (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                    (b"Width".to_vec(), PdfVal::Int(2)),
                    (b"Height".to_vec(), PdfVal::Int(2)),
                    (b"BitsPerComponent".to_vec(), PdfVal::Int(8)),
                    (b"ColorSpace".to_vec(), PdfVal::name(b"DeviceRGB")),
                    (
                        b"Mask".to_vec(),
                        PdfVal::Array(vec![
                            PdfVal::Int(255),
                            PdfVal::Int(255),
                            PdfVal::Int(0),
                            PdfVal::Int(0),
                            PdfVal::Int(255),
                            PdfVal::Int(255),
                        ]),
                    ),
                ],
                data: rgb,
            },
        );
        b.set_object(
            content_id,
            PdfVal::Stream {
                dict: Vec::new(),
                data: b"/ImExpMask Do /ImKeyMask Do".to_vec(),
            },
        );
        b.set_object(
            page_id,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 100.0, 100.0)),
                (b"Contents".to_vec(), PdfVal::obj_ref(content_id)),
                (
                    b"Resources".to_vec(),
                    PdfVal::Dict(vec![(
                        b"XObject".to_vec(),
                        PdfVal::Dict(vec![
                            (b"ImExpMask".to_vec(), PdfVal::obj_ref(im_exp_id)),
                            (b"ImKeyMask".to_vec(), PdfVal::obj_ref(im_key_id)),
                        ]),
                    )]),
                ),
            ]),
        );
        b.set_object(
            pages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (
                    b"Kids".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(page_id)]),
                ),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        b.set_object(
            cat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(pages)),
            ]),
        );
        b.set_catalog_id(cat);
        let doc = Document::open(
            b.finish_compact(Limits::standalone()).unwrap(),
            Limits::standalone(),
        )
        .unwrap();
        let imgs = extract_embedded_images(&doc, None).unwrap();
        assert_eq!(imgs.len(), 2);

        let exp = imgs.iter().find(|i| i.name == "ImExpMask").unwrap();
        assert_eq!(
            exp.format,
            ImageFormat::Png,
            "JPEG with explicit /Mask must NOT passthrough as opaque JPEG"
        );
        let exp_dec = decode_image(&exp.bytes, Limits::standalone()).unwrap();
        let exp_alpha = exp_dec
            .alpha
            .as_ref()
            .expect("explicit /Mask must produce PNG alpha");
        assert_eq!(exp_alpha[0], 0, "masked bit 1 must have alpha 0");
        assert_eq!(exp_alpha[1], 255, "unmasked bit 0 must have alpha 255");

        let ck = imgs.iter().find(|i| i.name == "ImKeyMask").unwrap();
        assert_eq!(ck.format, ImageFormat::Png);
        let ck_dec = decode_image(&ck.bytes, Limits::standalone()).unwrap();
        let ck_alpha = ck_dec
            .alpha
            .as_ref()
            .expect("color-key /Mask must produce PNG alpha");
        assert_eq!(ck_alpha[0], 255, "non-key pixel must remain opaque");
        assert_eq!(
            ck_alpha[1], 0,
            "magenta color-key pixel must become transparent"
        );

        // 3. PDF-aware grayscale rewriter MUST leave marked-content `/ActualText` containing `>>`
        //    and RGB-like text untouched while rewriting real graphics operators, AND preserve
        //    uncompressed inline images whose binary payload contains ` EI ` bytes!
        let marked = b"/Span << /ActualText (>> 1 0 0 rg <<) >> BDC 1 0 0 rg 0 0 10 10 re f EMC";
        let out_marked = String::from_utf8(rewrite_content_stream_to_grayscale(marked)).unwrap();
        assert!(
            out_marked.contains("/ActualText (>> 1 0 0 rg <<)"),
            "dictionary string containing `>>` and `1 0 0 rg` must stay verbatim: {out_marked}"
        );
        assert!(
            out_marked.contains("BDC 0.2126 g 0 0 10 10 re f EMC"),
            "real paint operator after BDC must still be converted to grayscale: {out_marked}"
        );

        let inline = b"BI /W 2 /H 2 /CS /G /BPC 8 ID  EI\n EI 1 0 0 rg";
        // Payload is 4 bytes (` EI\n`) followed by ` EI` terminator and real `1 0 0 rg`!
        let out_inline = rewrite_content_stream_to_grayscale(inline);
        let out_inline_str = String::from_utf8(out_inline).unwrap();
        assert!(
            out_inline_str.starts_with("BI /W 2 /H 2 /CS /G /BPC 8 ID  EI\n EI"),
            "inline image containing ` EI ` bytes inside its 4-byte payload must stay verbatim: {out_inline_str}"
        );
        assert!(
            out_inline_str.ends_with("0.2126 g"),
            "graphics operator after inline image must still convert to grayscale: {out_inline_str}"
        );
    }

    #[test]
    fn round5_masks_and_inline_image_rewriter_hardening() {
        // 1. Stray delimiters inside `BI ... ID ... EI` must never infinite-loop!
        let stray = b"BI ] } > ) /W 1 /H 1 /CS /G /BPC 8 ID \xFF EI 1 0 0 rg";
        let out_stray = rewrite_content_stream_to_grayscale(stray);
        let out_stray_s = String::from_utf8_lossy(&out_stray);
        assert!(
            out_stray_s.ends_with("0.2126 g"),
            "rewriter must advance past stray delimiters in BI dict and convert following color op: {out_stray_s}"
        );

        // 2. ASCIIHex-filtered inline image with ` EI ` inside whitespace/data terminates at `>` + `EI`.
        let ahx = b"BI /W 1 /H 1 /CS /G /BPC 8 /F /AHx ID FF> EI 0 1 0 rg";
        let out_ahx = String::from_utf8(rewrite_content_stream_to_grayscale(ahx)).unwrap();
        assert!(out_ahx.starts_with("BI /W 1 /H 1 /CS /G /BPC 8 /F /AHx ID FF> EI"));
        assert!(
            out_ahx.ends_with("0.7152 g"),
            "expected green luminance after AHx inline image: {out_ahx}"
        );

        // 3. Flate-filtered inline image whose zlib stream contains literal ` EI ` bytes (crafted
        //    with an uncompressed stored deflate block containing ` EI `!).
        let mut fl_stream = Vec::new();
        fl_stream.extend_from_slice(b"BI /W 4 /H 1 /CS /G /BPC 8 /F /Fl ID ");
        // Stored zlib stream for 4 bytes `b" EI "` (final stored block, len=4, ~len=0xFFFB, adler32):
        let raw_payload = b" EI ";
        let mut z = vec![0x78, 0x01, 0x01, 0x04, 0x00, 0xFB, 0xFF];
        z.extend_from_slice(raw_payload);
        // Compute Adler-32 of `b" EI "`:
        let mut s1: u32 = 1;
        let mut s2: u32 = 0;
        for &byte in raw_payload {
            s1 = (s1 + u32::from(byte)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        let adler = (s2 << 16) | s1;
        z.extend_from_slice(&adler.to_be_bytes());
        fl_stream.extend_from_slice(&z);
        fl_stream.extend_from_slice(b" EI 0 0 1 rg");
        let out_fl = rewrite_content_stream_to_grayscale(&fl_stream);
        assert!(
            out_fl.ends_with(b"0.0722 g"),
            "Flate inline image containing literal ` EI ` bytes must skip exact zlib payload"
        );
        assert!(
            out_fl.starts_with(&fl_stream[..fl_stream.len() - b"0 0 1 rg".len()]),
            "Flate inline image bytes must remain verbatim"
        );

        // 4. Invalid explicit /Mask (missing `/ImageMask true`) and invalid color-key /Mask (`lo > hi`
        //    or out of `bpc` bounds) must fail closed with `Err(Error::InvalidPdf(_))`!
        let make_single_img_doc = |add_img: &dyn Fn(&mut PdfBuilder) -> u32| -> Document {
            let mut b = PdfBuilder::new();
            let cat = b.alloc_id();
            let pages = b.alloc_id();
            let page_id = b.alloc_id();
            let content_id = b.alloc_id();
            let img_id = add_img(&mut b);
            b.set_object(
                content_id,
                PdfVal::Stream {
                    dict: Vec::new(),
                    data: b"q 2 0 0 1 0 0 cm /Im0 Do Q".to_vec(),
                },
            );
            b.set_object(
                page_id,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Page")),
                    (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
                    (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 100.0, 100.0)),
                    (
                        b"Resources".to_vec(),
                        PdfVal::Dict(vec![(
                            b"XObject".to_vec(),
                            PdfVal::Dict(vec![(b"Im0".to_vec(), PdfVal::obj_ref(img_id))]),
                        )]),
                    ),
                    (b"Contents".to_vec(), PdfVal::obj_ref(content_id)),
                ]),
            );
            b.set_object(
                pages,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Pages")),
                    (
                        b"Kids".to_vec(),
                        PdfVal::Array(vec![PdfVal::obj_ref(page_id)]),
                    ),
                    (b"Count".to_vec(), PdfVal::Int(1)),
                ]),
            );
            b.set_object(
                cat,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                    (b"Pages".to_vec(), PdfVal::obj_ref(pages)),
                ]),
            );
            b.set_catalog_id(cat);
            Document::open(
                b.finish_compact(Limits::standalone()).unwrap(),
                Limits::standalone(),
            )
            .unwrap()
        };

        let bad_exp_doc = make_single_img_doc(&|b| {
            let bad_mask_id = b.alloc_id();
            let img_id = b.alloc_id();
            b.set_object(
                bad_mask_id,
                PdfVal::Stream {
                    dict: vec![
                        (b"Type".to_vec(), PdfVal::name(b"XObject")),
                        (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                        (b"Width".to_vec(), PdfVal::Int(2)),
                        (b"Height".to_vec(), PdfVal::Int(1)),
                        (b"BitsPerComponent".to_vec(), PdfVal::Int(1)),
                        // Intentionally OMIT `/ImageMask true`!
                    ],
                    data: vec![0x80],
                },
            );
            b.set_object(
                img_id,
                PdfVal::Stream {
                    dict: vec![
                        (b"Type".to_vec(), PdfVal::name(b"XObject")),
                        (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                        (b"Width".to_vec(), PdfVal::Int(2)),
                        (b"Height".to_vec(), PdfVal::Int(1)),
                        (b"ColorSpace".to_vec(), PdfVal::name(b"DeviceRGB")),
                        (b"BitsPerComponent".to_vec(), PdfVal::Int(8)),
                        (b"Mask".to_vec(), PdfVal::obj_ref(bad_mask_id)),
                    ],
                    data: vec![255, 0, 0, 0, 255, 0],
                },
            );
            img_id
        });
        assert!(
            matches!(
                extract_embedded_images(&bad_exp_doc, None),
                Err(Error::InvalidPdf(_))
            ),
            "explicit /Mask stream lacking /ImageMask true must fail closed"
        );

        let bad_ck_doc = make_single_img_doc(&|b| {
            let img_id = b.alloc_id();
            b.set_object(
                img_id,
                PdfVal::Stream {
                    dict: vec![
                        (b"Type".to_vec(), PdfVal::name(b"XObject")),
                        (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                        (b"Width".to_vec(), PdfVal::Int(2)),
                        (b"Height".to_vec(), PdfVal::Int(1)),
                        (b"ColorSpace".to_vec(), PdfVal::name(b"DeviceRGB")),
                        (b"BitsPerComponent".to_vec(), PdfVal::Int(8)),
                        // Inverted bounds `200 > 100` AND out-of-range `300 > 255`!
                        (
                            b"Mask".to_vec(),
                            PdfVal::Array(vec![
                                PdfVal::Int(200),
                                PdfVal::Int(100),
                                PdfVal::Int(0),
                                PdfVal::Int(300),
                                PdfVal::Int(0),
                                PdfVal::Int(0),
                            ]),
                        ),
                    ],
                    data: vec![150, 0, 0, 0, 255, 0],
                },
            );
            img_id
        });
        assert!(
            matches!(
                extract_embedded_images(&bad_ck_doc, None),
                Err(Error::InvalidPdf(_))
            ),
            "color-key /Mask with inverted or out-of-bpc bounds must fail closed"
        );

        // 5. Round 6 (P2-06): explicit /Mask with `/ImageMask true` MUST reject `[0 1 2]`,
        //    `[0 /Bad 1]`, and `[0 0]` `/Decode` arrays.
        for bad_decode in [
            vec![PdfVal::Int(0), PdfVal::Int(1), PdfVal::Int(2)],
            vec![PdfVal::Int(0), PdfVal::name(b"Bad"), PdfVal::Int(1)],
            vec![PdfVal::Int(0), PdfVal::Int(0)],
        ] {
            let doc = make_single_img_doc(&|b| {
                let mask_id = b.alloc_id();
                let img_id = b.alloc_id();
                b.set_object(
                    mask_id,
                    PdfVal::Stream {
                        dict: vec![
                            (b"Type".to_vec(), PdfVal::name(b"XObject")),
                            (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                            (b"ImageMask".to_vec(), PdfVal::Bool(true)),
                            (b"Width".to_vec(), PdfVal::Int(2)),
                            (b"Height".to_vec(), PdfVal::Int(1)),
                            (b"BitsPerComponent".to_vec(), PdfVal::Int(1)),
                            (b"Decode".to_vec(), PdfVal::Array(bad_decode.clone())),
                        ],
                        data: vec![0x80],
                    },
                );
                b.set_object(
                    img_id,
                    PdfVal::Stream {
                        dict: vec![
                            (b"Type".to_vec(), PdfVal::name(b"XObject")),
                            (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                            (b"Width".to_vec(), PdfVal::Int(2)),
                            (b"Height".to_vec(), PdfVal::Int(1)),
                            (b"ColorSpace".to_vec(), PdfVal::name(b"DeviceRGB")),
                            (b"BitsPerComponent".to_vec(), PdfVal::Int(8)),
                            (b"Mask".to_vec(), PdfVal::obj_ref(mask_id)),
                        ],
                        data: vec![255, 0, 0, 0, 255, 0],
                    },
                );
                img_id
            });
            assert!(
                matches!(
                    extract_embedded_images(&doc, None),
                    Err(Error::InvalidPdf(_))
                ),
                "explicit /Mask with invalid /Decode must fail closed"
            );
        }

        // 6. Round 6 (P2-12): compressed inline image whose boundary cannot be proven (e.g. LZW
        //    without /L, or Flate exceeding probe cap) MUST preserve the entire stream unchanged.
        let unprovable = b"BI /W 2 /H 2 /CS /G /BPC 8 /F /LZW ID abc EI def EI 1 0 0 rg";
        assert_eq!(
            rewrite_content_stream_to_grayscale(unprovable),
            unprovable,
            "unprovable compressed inline image must preserve stream verbatim"
        );

        // 7. Round 7 (P2-06): malformed `/Decode /Bad` MUST NOT fall through to valid `/D [0 1]`!
        let bad_decode_with_d = make_single_img_doc(&|b| {
            let mask_id = b.alloc_id();
            let img_id = b.alloc_id();
            b.set_object(
                mask_id,
                PdfVal::Stream {
                    dict: vec![
                        (b"Type".to_vec(), PdfVal::name(b"XObject")),
                        (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                        (b"ImageMask".to_vec(), PdfVal::Bool(true)),
                        (b"Width".to_vec(), PdfVal::Int(2)),
                        (b"Height".to_vec(), PdfVal::Int(1)),
                        (b"BitsPerComponent".to_vec(), PdfVal::Int(1)),
                        (b"Decode".to_vec(), PdfVal::name(b"Bad")),
                        (
                            b"D".to_vec(),
                            PdfVal::Array(vec![PdfVal::Int(0), PdfVal::Int(1)]),
                        ),
                    ],
                    data: vec![0x80],
                },
            );
            b.set_object(
                img_id,
                PdfVal::Stream {
                    dict: vec![
                        (b"Type".to_vec(), PdfVal::name(b"XObject")),
                        (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                        (b"Width".to_vec(), PdfVal::Int(2)),
                        (b"Height".to_vec(), PdfVal::Int(1)),
                        (b"ColorSpace".to_vec(), PdfVal::name(b"DeviceRGB")),
                        (b"BitsPerComponent".to_vec(), PdfVal::Int(8)),
                        (b"Mask".to_vec(), PdfVal::obj_ref(mask_id)),
                    ],
                    data: vec![255, 0, 0, 0, 255, 0],
                },
            );
            img_id
        });
        assert!(
            matches!(
                extract_embedded_images(&bad_decode_with_d, None),
                Err(Error::InvalidPdf(_))
            ),
            "malformed /Decode must not fall through to /D [0 1]"
        );

        // 8. Round 7 (P2-12): hex-escaped inline-image filter keys (`/#46` = `/F`, `/#4CZW` = `/LZW`)
        //    must be decoded before classification so compressed payloads are never split on `EI`.
        let escaped_lzw = b"BI /W 2 /H 2 /CS /G /BPC 8 /#46 /#4CZW ID abc EI def EI 1 0 0 rg";
        assert_eq!(
            rewrite_content_stream_to_grayscale(escaped_lzw),
            escaped_lzw,
            "hex-escaped filter key `/#46` must be classified as compressed and preserved verbatim"
        );
        let escaped_ahx = b"BI /W 1 /H 1 /#43#53 /#47 /BPC 8 /#46 /#41Hx ID FF> EI 0 1 0 rg";
        let out_escaped_ahx =
            String::from_utf8(rewrite_content_stream_to_grayscale(escaped_ahx)).unwrap();
        assert!(
            out_escaped_ahx.ends_with("0.7152 g"),
            "hex-escaped AHx inline image must be decoded & followed cleanly: {out_escaped_ahx}"
        );

        // 9. Round 8 (P2): commented-out escaped filter name inside `/F [% /#41Hx\n /RL]` MUST be
        //    ignored so the real `/RL` filter governs payload scanning and embedded `EI 1 0 0 rg`
        //    stays completely untouched!
        let commented_rl =
            b"BI /W 15 /H 1 /CS /G /BPC 8 /F [% /#41Hx\n /RL] ID \x0e> EI 1 0 0 rg Q\x80 EI";
        assert_eq!(
            rewrite_content_stream_to_grayscale(commented_rl),
            commented_rl,
            "commented-out escaped filter name inside /F array must not corrupt RunLength inline image"
        );
    }
}
