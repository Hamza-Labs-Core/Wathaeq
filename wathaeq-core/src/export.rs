// SPDX-License-Identifier: MPL-2.0
//! Text export (streaming UTF-8 logical BiDi, Markdown, HTML), bounded embedded-image extraction
//! (lossless JPEG passthrough + 1/2/4/8/16-bit/Indexed/Decode/SMask PNG decoding), and
//! vector-preserving Print / N-up / Saddle-Stitch Booklet imposition for Wathaeq Phase 2.

use crate::document::Document;
use crate::error::{Error, Result};
use crate::image_io::{encode_png, ImageFormat};
use crate::limits::Limits;
use crate::pages::PageSize;
use crate::preflight::{decode_stream_bounded, preflight_page, StreamDecodeErr};
use crate::writer::{find_inherited_entry, PdfBuilder, PdfCopier, PdfVal};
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
    let total = doc.page_count();
    let indices: Vec<usize> = match pages {
        Some(list) => {
            for &p in list {
                if p >= total {
                    return Err(Error::PageOutOfBounds { page: p, count: total });
                }
            }
            list.to_vec()
        }
        None => {
            crate::pages::ensure_not_truncated(doc, "export whole PDF text")?;
            (0..total).collect()
        }
    };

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
            if let Some(title) = doc.metadata().title.as_deref().filter(|t| !t.trim().is_empty()) {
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
                    return Err(Error::PageOutOfBounds { page: p, count: total });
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
        let res_dict: Option<HDict<'_>> = raw_page
            .raw()
            .get::<HDict<'_>>(b"Resources")
            .or_else(|| {
                let inh = find_inherited_entry(xref, raw_page.raw(), b"Resources", limits.max_depth)?;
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
                        let (bytes_opt, decoded_len) =
                            decode_stream_bounded(s, limits, remaining, None, true, None).map_err(
                                |e| match e {
                                    StreamDecodeErr::Cancelled => Error::Cancelled,
                                    _ => Error::BudgetExceeded(
                                        "Indexed color space palette exceeded decode budget"
                                            .to_string(),
                                    ),
                                },
                            )?;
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

    // Lossless JPEG passthrough ONLY when the stream's sole filter is `/DCTDecode`, has no `/SMask`,
    // and requires no non-default `/Decode` transformation!
    let has_smask = dict.contains_key(b"SMask")
        && !matches!(dict.get::<HName<'_>>(b"SMask").as_deref(), Some(b"None"));
    let has_custom_decode = dict.contains_key(b"Decode") || dict.contains_key(b"D");
    if is_sole_dct_decode(dict) && !has_smask && !has_custom_decode {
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
        StreamDecodeErr::ImageTooLarge => Error::BudgetExceeded(format!(
            "embedded image '{name}' exceeds max_image_pixels"
        )),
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
    let Some(samples) = unpack_pdf_samples(&decoded, width as usize, height as usize, channels, bpc)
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
        Some(decode_smask_alpha(&sm, width, height, limits, total_decoded_bytes)?)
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
        let a = smask_alpha.as_ref().map(|m| m[i]).unwrap_or(255);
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
    let (dmin, dmax) = sm_decode.as_ref().map(|d| (d[0], d[1])).unwrap_or((0.0, 1.0));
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
    let limits = doc.limits();
    let total = doc.page_count();
    let selected: Vec<usize> = match pages {
        Some(list) => {
            for &p in list {
                if p >= total {
                    return Err(Error::PageOutOfBounds { page: p, count: total });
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
                    &mut ops,
                    &name,
                    pw,
                    ph,
                    cell_x,
                    cell_y,
                    cell_w,
                    cell_h,
                    opts.scale,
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
                    &mut ops,
                    &name,
                    pw,
                    ph,
                    cell_x,
                    cell_y,
                    cell_w,
                    cell_h,
                    opts.scale,
                );
            }

            let pid = finish_imposed_sheet(&mut builder, pages_id, sw, sh, ops.as_bytes(), xobjs)?;
            sheet_page_ids.push(pid);
        }
    }

    let kids: Vec<PdfVal> = sheet_page_ids.iter().map(|&id| PdfVal::obj_ref(id)).collect();
    builder.set_object(
        pages_id,
        PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Pages")),
            (b"Kids".to_vec(), PdfVal::Array(kids)),
            (b"Count".to_vec(), PdfVal::Int(sheet_page_ids.len() as i64)),
        ]),
    );
    builder.set_object(
        catalog_id,
        PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Catalog")),
            (b"Pages".to_vec(), PdfVal::obj_ref(pages_id)),
        ]),
    );
    builder.set_catalog_id(catalog_id);
    builder.finish_compact(limits)
}

#[allow(clippy::too_many_arguments)]
fn append_placed_form_ops(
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
    let fit_scale = (cell_w / src_w.max(1.0)).min(cell_h / src_h.max(1.0));
    let s = match scale_mode {
        PrintScale::Fit => fit_scale,
        PrintScale::Actual => 1.0,
        PrintScale::ShrinkOversized => fit_scale.min(1.0),
        PrintScale::CustomPercent(pct) => f64::from(pct.clamp(5.0, 800.0)) / 100.0,
    };
    let draw_w = src_w * s;
    let draw_h = src_h * s;
    let tx = cell_x + (cell_w - draw_w) * 0.5;
    let ty = cell_y + (cell_h - draw_h) * 0.5;

    ops.push_str(&format!(
        "q\n{cell_x:.3} {cell_y:.3} {cell_w:.3} {cell_h:.3} re W n\n{s:.5} 0 0 {s:.5} {tx:.3} {ty:.3} cm\n/{xobj_name} Do\nQ\n"
    ));
}

fn finish_imposed_sheet(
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

/// Convert a source page into a self-contained, upright Form XObject `(form_id, vis_w, vis_h)` in
/// `builder`, applying CropBox clipping + origin shift + `/Rotate` (`0/90/180/270`), propagating
/// preflight violations or unreadable content streams explicitly as `Err(...)`, and optionally
/// rendering printable annotation normal appearances (`/AP /N`).
pub(crate) fn page_to_form_xobject(
    doc: &Document,
    page_idx: usize,
    copier: &mut PdfCopier<'_>,
    builder: &mut PdfBuilder,
    include_annotations: bool,
    limits: Limits,
) -> Result<(u32, f64, f64)> {
    page_to_form_xobject_opts(doc, page_idx, copier, builder, include_annotations, false, limits)
}

#[allow(clippy::too_many_arguments)]
fn page_to_form_xobject_opts(
    doc: &Document,
    page_idx: usize,
    copier: &mut PdfCopier<'_>,
    builder: &mut PdfBuilder,
    include_annotations: bool,
    grayscale: bool,
    limits: Limits,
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
    let pf = preflight_page(raw_page, limits, None)?;
    if pf.has_render_violation() {
        return Err(Error::BudgetExceeded(format!(
            "page {} exceeded preflight safety budget during imposition",
            page_idx + 1
        )));
    }

    let has_contents_entry = raw_page.raw().contains_key(b"Contents");
    let raw_stream_bytes = match raw_page.page_stream() {
        Some(s) => s.to_vec(),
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

    // Copy page `/Resources` (including inherited resources from ancestor `/Pages` nodes).
    let mut res_val = if let Some(raw_res) = raw_page.raw().get_raw::<HObject<'_>>(b"Resources") {
        copier.convert_maybe_ref(raw_res, builder, 1)?
    } else if let Some(inh) =
        find_inherited_entry(doc.raw_pdf().xref(), raw_page.raw(), b"Resources", limits.max_depth)
    {
        copier.convert_maybe_ref(inh, builder, 1)?
    } else {
        PdfVal::Dict(Vec::new())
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
                let Some(rect) = adict.get::<HRect>(b"Rect") else {
                    continue;
                };
                let rw = (rect.x1 - rect.x0).abs();
                let rh = (rect.y1 - rect.y0).abs();
                if rw < 0.01 || rh < 0.01 {
                    continue;
                }
                let Some(ap_dict) = adict.get::<HDict<'_>>(b"AP") else {
                    continue;
                };
                let normal_stream: Option<HStream<'_>> =
                    if let Some(s) = ap_dict.get::<HStream<'_>>(b"N") {
                        Some(s)
                    } else if let Some(sub) = ap_dict.get::<HDict<'_>>(b"N") {
                        adict
                            .get::<HName<'_>>(b"AS")
                            .and_then(|as_name| sub.get::<HStream<'_>>(as_name.as_ref()))
                    } else {
                        None
                    };
                let Some(ap_stream) = normal_stream else {
                    continue;
                };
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
                    "q\n{sx:.5} 0 0 {sy:.5} {tx:.3} {ty:.3} cm\n/{ap_name} Do\nQ\n"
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

    // Transform source page user space `[cb.x0..cb.x1] x [cb.y0..cb.y1]` into upright visual space
    // `[0..vis_w] x [0..vis_h]` applying BOTH CropBox origin shift AND `/Rotate`!
    let (vis_w, vis_h, [a, b, c, d, e, f]) = match raw_page.rotation() {
        Rotation::None => (cw, ch, [1.0, 0.0, 0.0, 1.0, -cb.x0, -cb.y0]),
        Rotation::Horizontal => (ch, cw, [0.0, -1.0, 1.0, 0.0, -cb.y0, cb.x1]),
        Rotation::Flipped => (cw, ch, [-1.0, 0.0, 0.0, -1.0, cb.x1, cb.y1]),
        Rotation::FlippedHorizontal => (ch, cw, [0.0, 1.0, -1.0, 0.0, cb.y1, -cb.x0]),
    };

    let mut combined = Vec::with_capacity(stream_bytes.len() + annot_ops.len() + 128);
    combined.extend_from_slice(
        format!(
            "q\n{a:.6} {b:.6} {c:.6} {d:.6} {e:.4} {f:.4} cm\n{x0:.4} {y0:.4} {cw:.4} {ch:.4} re W n\nq\n",
            x0 = cb.x0,
            y0 = cb.y0,
        )
        .as_bytes(),
    );
    combined.extend_from_slice(&stream_bytes);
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
    let is_delim = |b: u8| matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%');

    while i < n {
        let b = src[i];
        if is_ws(b) {
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'%' {
            let start = i;
            while i < n && src[i] != b'\n' && src[i] != b'\r' {
                i += 1;
            }
            out.extend_from_slice(&src[start..i]);
            continue;
        }
        if b == b'(' {
            num_stack.clear();
            let start = i;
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
            out.extend_from_slice(&src[start..i]);
            continue;
        }
        if b == b'<' {
            num_stack.clear();
            let start = i;
            if i + 1 < n && src[i + 1] == b'<' {
                i += 2;
                let mut depth = 1usize;
                while i < n && depth > 0 {
                    if i + 1 < n && src[i] == b'<' && src[i + 1] == b'<' {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < n && src[i] == b'>' && src[i + 1] == b'>' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            } else {
                i += 1;
                while i < n && src[i] != b'>' {
                    i += 1;
                }
                if i < n {
                    i += 1;
                }
            }
            out.extend_from_slice(&src[start..i]);
            continue;
        }
        if matches!(b, b'[' | b']' | b'{' | b'}' | b')' | b'>') {
            num_stack.clear();
            out.push(b);
            i += 1;
            continue;
        }
        if b == b'/' {
            num_stack.clear();
            let start = i;
            i += 1;
            while i < n && !is_ws(src[i]) && !is_delim(src[i]) {
                i += 1;
            }
            out.extend_from_slice(&src[start..i]);
            continue;
        }

        // Regular token (number or operator keyword).
        let tok_start = i;
        while i < n && !is_ws(src[i]) && !is_delim(src[i]) {
            i += 1;
        }
        let tok = &src[tok_start..i];

        // Inline image (`BI ... ID ... EI`): copy verbatim up to `EI`.
        if tok == b"BI" {
            num_stack.clear();
            out.extend_from_slice(tok);
            while i < n {
                if i + 2 <= n
                    && &src[i..i + 2] == b"EI"
                    && (i == 0 || is_ws(src[i - 1]))
                    && (i + 2 == n || is_ws(src[i + 2]) || is_delim(src[i + 2]))
                {
                    out.extend_from_slice(b"EI");
                    i += 2;
                    break;
                }
                out.push(src[i]);
                i += 1;
            }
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
    use pdf_writer::{Content, Filter as WFilter, Name, Pdf as WPdf, Rect as WRect, Ref as WRef, Str};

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

        let j = imgs.iter().find(|i| i.name == "ImJpg").expect("JPEG extracted");
        assert_eq!(j.format, ImageFormat::Jpeg);
        assert_eq!(j.bytes, jpg, "JPEG must be passed through losslessly byte-for-byte");

        let p = imgs.iter().find(|i| i.name == "ImPng").expect("PNG extracted");
        assert_eq!(p.format, ImageFormat::Png);
        assert_eq!(p.width, 4);
        assert_eq!(p.height, 4);
        assert!(p.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn extract_embedded_images_enforces_budget_on_unused_bomb_and_handles_indexed_1bit_and_resampled_smask() {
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
            matches!(extract_embedded_images(&bomb_doc, None), Err(Error::BudgetExceeded(_))),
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
        raw.extend_from_slice(b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n");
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
        raw.extend_from_slice(b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n");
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
        for off in [off1, off2, off3, off4, off5, off6, off7, off8, off9, off10, off11, off12] {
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
        let text: String = pt
            .text
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(text.contains("ORIG_WQAP1"), "existing /WqAp1 XObject must not be overwritten: {text}");
        // `/Matrix [0 1 -1 0 40 0]` rotates the `/F 4` stamp 90°, so its glyphs are vertical!
        assert!(
            text.contains("RINT_OK") || text.contains("PRINT_OK"),
            "/F 4 rotated annotation must print: {text}"
        );
        assert!(!text.contains("MUST_NOT_PRINT"), "absent /F, /F 0, and /F 6 annotations must NOT print: {text}");
        assert!(
            gray_pdf.windows(b"/DeviceGray".len()).any(|w| w == b"/DeviceGray"),
            "grayscale imposition must emit /DeviceGray transparency group"
        );
        // Verify `rewrite_content_stream_to_grayscale` converts RGB/CMYK color ops cleanly.
        let rewritten = String::from_utf8(rewrite_content_stream_to_grayscale(
            b"1 0 0 rg (1 0 0 rg) Tj 0 1 0 RG 0 0 0 1 k",
        ))
        .unwrap();
        assert!(rewritten.contains("0.2126 g"));
        assert!(rewritten.contains("(1 0 0 rg)"), "string literals must remain untouched");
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
        assert_eq!(imgs.len(), 1, "masked JPEG must be decoded and extracted as PNG");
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
            matches!(extract_embedded_images(&bad_doc, None), Err(Error::InvalidPdf(_))),
            "truncated /SMask must fail explicitly instead of silently dropping transparency"
        );
    }
}
