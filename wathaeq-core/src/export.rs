// SPDX-License-Identifier: MPL-2.0
//! Text export (UTF-8 logical BiDi, Markdown, HTML), lossless embedded-image extraction,
//! and vector-preserving Print / N-up / Saddle-Stitch Booklet imposition for Wathaeq Phase 2.

use crate::document::Document;
use crate::error::{Error, Result};
use crate::image_io::{encode_png, ImageFormat};
use crate::limits::Limits;
use crate::pages::PageSize;
use crate::preflight::preflight_page;
use crate::writer::{find_inherited_entry, PdfBuilder, PdfCopier, PdfVal};
use hayro_syntax::object::{
    Array as HArray, Dict as HDict, MaybeRef, Name as HName, Object as HObject, ObjectIdentifier,
    Stream as HStream,
};
use std::collections::HashSet;
use unicode_bidi::{bidi_class, BidiClass};

// ============================================================================
// Text Export (UTF-8 PlainText, Markdown, HTML with BiDi/RTL awareness)
// ============================================================================

/// Output format for [`export_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextExportFormat {
    /// Logical UTF-8 plain text (one form-feed/blank separator between pages).
    #[default]
    PlainText,
    /// Structured Markdown with per-page headings and clean paragraph breaks.
    Markdown,
    /// Standalone semantic UTF-8 HTML5 document with automatic `dir="rtl"` for Arabic-dominant text.
    Html,
}

/// Export logical UTF-8 text (respecting BiDi reconstruction) from `pages` (or all pages if `None`).
#[tracing::instrument(level = "debug", skip(doc, pages), fields(format = ?format))]
pub fn export_text(
    doc: &Document,
    pages: Option<&[usize]>,
    format: TextExportFormat,
) -> Result<String> {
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
        None => (0..total).collect(),
    };

    let mut page_texts: Vec<(usize, String)> = Vec::with_capacity(indices.len());
    for p in indices {
        let pt = doc.page_text(p)?;
        page_texts.push((p, pt.text.clone()));
    }

    match format {
        TextExportFormat::PlainText => {
            let mut out = String::new();
            for (i, (_, text)) in page_texts.iter().enumerate() {
                if i > 0 {
                    out.push_str("\n\n");
                }
                out.push_str(text.trim_end());
            }
            Ok(out)
        }
        TextExportFormat::Markdown => {
            let mut out = String::new();
            if let Some(title) = doc.metadata().title.as_deref().filter(|t| !t.trim().is_empty()) {
                out.push_str("# ");
                out.push_str(title.trim());
                out.push_str("\n\n");
            }
            for (i, (page_idx, text)) in page_texts.iter().enumerate() {
                if i > 0 {
                    out.push_str("\n---\n\n");
                }
                out.push_str(&format!("## Page {}\n\n", page_idx + 1));
                for line in text.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        out.push_str(trimmed);
                        out.push_str("\n\n");
                    }
                }
            }
            Ok(out)
        }
        TextExportFormat::Html => {
            let rtl = is_rtl_dominant(&page_texts);
            let dir = if rtl { "rtl" } else { "ltr" };
            let lang = if rtl { "ar" } else { "en" };
            let title = doc
                .metadata()
                .title
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or("Wathaeq Export");

            let mut out = String::with_capacity(1024);
            out.push_str(&format!(
                "<!DOCTYPE html>\n<html lang=\"{lang}\" dir=\"{dir}\">\n<head>\n<meta charset=\"UTF-8\">\n<title>{}</title>\n</head>\n<body>\n",
                escape_html(title)
            ));
            for (page_idx, text) in &page_texts {
                out.push_str(&format!(
                    "<section data-page=\"{}\">\n",
                    page_idx + 1
                ));
                for line in text.lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        out.push_str("<p>");
                        out.push_str(&escape_html(trimmed));
                        out.push_str("</p>\n");
                    }
                }
                out.push_str("</section>\n");
            }
            out.push_str("</body>\n</html>\n");
            Ok(out)
        }
    }
}

fn is_rtl_dominant(pages: &[(usize, String)]) -> bool {
    let mut rtl_chars = 0usize;
    let mut ltr_chars = 0usize;
    for (_, text) in pages {
        for ch in text.chars() {
            match bidi_class(ch) {
                BidiClass::R | BidiClass::AL => rtl_chars += 1,
                BidiClass::L => ltr_chars += 1,
                _ => {}
            }
        }
    }
    rtl_chars > ltr_chars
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
// Lossless Embedded Image Extraction (JPEG passthrough or decoded PNG)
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
/// preflight security budgets (`max_image_pixels`, `max_stream_bytes`, `max_xobject_depth`).
///
/// Images encoded with `/DCTDecode` are passed through losslessly as JPEG without re-encoding;
/// all other supported 8-bit Gray/RGB/CMYK images (including `/SMask` alpha) are encoded as PNG.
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
        None => (0..total).collect(),
    };

    let pdf = doc.raw_pdf();
    let mut extracted = Vec::new();
    let mut seen_ids: HashSet<ObjectIdentifier> = HashSet::new();

    for page_idx in indices {
        let raw_page = &pdf.pages()[page_idx];
        // Enforce full Phase 1 preflight budgets on the page before decoding any image stream!
        let pf = preflight_page(raw_page, limits, None)?;
        if pf.has_render_violation() {
            tracing::warn!(page = page_idx, "skipping image extraction on page exceeding preflight budget");
            continue;
        }
        if let Some(res) = raw_page.raw().get::<HDict<'_>>(b"Resources") {
            collect_images_from_resources(
                pdf,
                &res,
                page_idx,
                0,
                limits,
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

fn decode_pdf_image_stream(
    stream: &HStream<'_>,
    page_idx: usize,
    name: &str,
    limits: Limits,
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
        return Ok(None);
    }

    // Lossless JPEG passthrough when the stream's sole filter is `/DCTDecode` (and no `/SMask`).
    let has_smask = dict.contains_key(b"SMask");
    if is_sole_dct_decode(dict) && !has_smask {
        let raw = stream.raw_data();
        if raw.len() <= limits.max_stream_bytes && raw.starts_with(&[0xFF, 0xD8]) {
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

    // Decode raster samples via hayro_syntax and encode as PNG.
    let bpc = dict
        .get::<i32>(b"BitsPerComponent")
        .or_else(|| dict.get::<i32>(b"BPC"))
        .unwrap_or(8);
    if bpc != 8 {
        return Ok(None);
    }
    let channels = detect_image_channels(dict);
    let expected = (pixels as usize).saturating_mul(channels);
    if expected > limits.max_stream_bytes {
        return Ok(None);
    }
    let Ok(decoded) = stream.decoded() else {
        return Ok(None);
    };
    if decoded.len() < expected {
        return Ok(None);
    }

    // Optional `/SMask` 8-bit alpha stream.
    let smask_alpha: Option<Vec<u8>> = dict
        .get::<HStream<'_>>(b"SMask")
        .and_then(|sm| sm.decoded().ok().map(|c| c.into_owned()))
        .filter(|a| a.len() >= pixels as usize);

    let px_count = pixels as usize;
    let mut rgba = Vec::with_capacity(px_count * 4);
    for i in 0..px_count {
        let (r, g, b) = match channels {
            1 => {
                let v = decoded[i];
                (v, v, v)
            }
            3 => (decoded[i * 3], decoded[i * 3 + 1], decoded[i * 3 + 2]),
            4 => {
                // DeviceCMYK -> DeviceRGB approximation
                let c = f32::from(decoded[i * 4]) / 255.0;
                let m = f32::from(decoded[i * 4 + 1]) / 255.0;
                let y = f32::from(decoded[i * 4 + 2]) / 255.0;
                let k = f32::from(decoded[i * 4 + 3]) / 255.0;
                let r = ((1.0 - c) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
                let g = ((1.0 - m) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
                let b = ((1.0 - y) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
                (r, g, b)
            }
            _ => (0, 0, 0),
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

fn detect_image_channels(dict: &HDict<'_>) -> usize {
    if let Some(name) = dict
        .get::<HName<'_>>(b"ColorSpace")
        .or_else(|| dict.get::<HName<'_>>(b"CS"))
    {
        return match name.as_ref() {
            b"DeviceGray" | b"G" => 1,
            b"DeviceCMYK" | b"CMYK" => 4,
            _ => 3,
        };
    }
    if let Some(arr) = dict
        .get::<HArray<'_>>(b"ColorSpace")
        .or_else(|| dict.get::<HArray<'_>>(b"CS"))
    {
        if let Some(first) = arr.iter::<HName<'_>>().next() {
            return match first.as_ref() {
                b"CalGray" | b"DeviceGray" => 1,
                b"DeviceCMYK" => 4,
                _ => 3,
            };
        }
    }
    3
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
    /// Include annotations when copying single-page print output (`false` strips annotations).
    pub include_annotations: bool,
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
            // Arabic/RTL saddle-stitch: front cover sits on the LEFT when laid flat;
            // sheet front = (front_outer, back_outer), sheet back = (back_inner, front_inner).
            spreads.push((opt(front_outer), opt(back_outer)));
            spreads.push((opt(back_inner), opt(front_inner)));
        } else {
            // Standard LTR saddle-stitch:
            // sheet front = (back_outer, front_outer), sheet back = (front_inner, back_inner).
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
        None => (0..total).collect(),
    };
    if selected.is_empty() {
        return Err(Error::InvalidPdf("impose_for_print requires at least one page".to_string()));
    }

    let (mut sw, mut sh) = opts.sheet_size.dimensions(limits)?;
    let force_landscape = opts.booklet || opts.landscape || matches!(opts.n_up, NUpLayout::Two);
    if force_landscape && sw < sh {
        std::mem::swap(&mut sw, &mut sh);
    }
    let margin = opts.margin_pt.clamp(0.0, sw.min(sh) * 0.25);

    let mut builder = PdfBuilder::new();
    let catalog_id = builder.alloc_id();
    let pages_id = builder.alloc_id();
    let mut copier = PdfCopier::new(doc.raw_pdf(), limits);

    // Fast path: 1-up, Fit/Actual/Shrink/Custom without booklet and keeping annotations if requested
    // still uses Form XObjects so exact scaling/centering/margins work uniformly on any page size!
    // Convert each selected source page into a lossless Form XObject once.
    let mut form_cache: std::collections::HashMap<usize, (u32, f64, f64)> =
        std::collections::HashMap::new();
    for &src_idx in &selected {
        if form_cache.contains_key(&src_idx) {
            continue;
        }
        let (fid, pw, ph) = page_to_form_xobject(doc, src_idx, &mut copier, &mut builder)?;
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

            let pid = finish_imposed_sheet(&mut builder, pages_id, sw, sh, ops.as_bytes(), xobjs);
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
                // Row 0 sits at top of sheet in PDF bottom-left coordinates.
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

            let pid = finish_imposed_sheet(&mut builder, pages_id, sw, sh, ops.as_bytes(), xobjs);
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
) -> u32 {
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(ops, 6);
    let content_id = builder.add_object(PdfVal::Stream {
        dict: vec![(b"Filter".to_vec(), PdfVal::name(b"FlateDecode"))],
        data: compressed,
    });
    builder.add_object(PdfVal::Dict(vec![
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

/// Convert a source page into a self-contained Form XObject `(form_id, width, height)` in `builder`,
/// preserving its decoded vector operators, fonts, and embedded images.
fn page_to_form_xobject(
    doc: &Document,
    page_idx: usize,
    copier: &mut PdfCopier<'_>,
    builder: &mut PdfBuilder,
) -> Result<(u32, f64, f64)> {
    let limits = doc.limits();
    let raw_page = &doc.raw_pdf().pages()[page_idx];
    let cb = raw_page.intersected_crop_box();
    let pw = cb.width().max(1.0);
    let ph = cb.height().max(1.0);

    // Enforce preflight budget before decoding the page stream!
    let pf = preflight_page(raw_page, limits, None)?;
    let stream_bytes = if pf.has_render_violation() {
        Vec::new()
    } else {
        raw_page.page_stream().map(|s| s.to_vec()).unwrap_or_default()
    };

    // Translate CropBox origin to (0, 0) if non-zero.
    let mut combined = Vec::with_capacity(stream_bytes.len() + 64);
    if cb.x0.abs() > 1e-3 || cb.y0.abs() > 1e-3 {
        combined.extend_from_slice(format!("q 1 0 0 1 {:.3} {:.3} cm\n", -cb.x0, -cb.y0).as_bytes());
        combined.extend_from_slice(&stream_bytes);
        combined.extend_from_slice(b"\nQ\n");
    } else {
        combined.extend_from_slice(&stream_bytes);
    }
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&combined, 6);

    // Copy page `/Resources` (including inherited resources from ancestor `/Pages` nodes).
    let res_val = if let Some(raw_res) = raw_page.raw().get_raw::<HObject<'_>>(b"Resources") {
        copier.convert_maybe_ref(raw_res, builder, 1)?
    } else if let Some(inh) =
        find_inherited_entry(doc.raw_pdf().xref(), raw_page.raw(), b"Resources", limits.max_depth)
    {
        copier.convert_maybe_ref(inh, builder, 1)?
    } else {
        PdfVal::Dict(Vec::new())
    };

    let form_id = builder.add_object(PdfVal::Stream {
        dict: vec![
            (b"Type".to_vec(), PdfVal::name(b"XObject")),
            (b"Subtype".to_vec(), PdfVal::name(b"Form")),
            (b"FormType".to_vec(), PdfVal::Int(1)),
            (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, pw, ph)),
            (b"Resources".to_vec(), res_val),
            (b"Filter".to_vec(), PdfVal::name(b"FlateDecode")),
        ],
        data: compressed,
    });
    Ok((form_id, pw, ph))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_io::encode_jpeg;
    use pdf_writer::{Content, Filter as WFilter, Finish, Name, Pdf as WPdf, Rect as WRect, Ref as WRef, Str};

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
            im1.width(8)
                .height(8)
                .bits_per_component(8)
                .filter(WFilter::DctDecode)
                .color_space()
                .device_rgb();
        }
        {
            let mut im2 = pdf.image_xobject(WRef::new(5), &rgb_flate);
            im2.width(4)
                .height(4)
                .bits_per_component(8)
                .filter(WFilter::FlateDecode)
                .color_space()
                .device_rgb();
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
    fn booklet_spreads_and_n_up_imposition_produce_valid_vector_pdfs() {
        // 6 pages -> padded to 8 -> 2 physical sheets (4 spreads):
        // LTR: (None[7], Some(0)), (Some(1), None[6]), (Some(5), Some(2)), (Some(3), Some(4))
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
        // RTL: mirrored binding!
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
}
