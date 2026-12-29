// SPDX-License-Identifier: MPL-2.0
//! Pure-Rust, bounded CPU rasterizer for Wathaeq backed by `hayro`.
//!
//! Enforces hard pixel-count ceilings (`width * height <= max_render_pixels`),
//! pre-flight op/XObject-depth/image-pixel/stream-size budgets, cooperative
//! cancellation, partial-page reporting (`Rendered::partial`), view-only rotation
//! (`0/90/180/270`), and warm-charcoal night-reading paper inversion.

#![forbid(unsafe_code)]

pub mod formats;
pub mod looks;
pub mod ocr;

use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_interpret::{InterpreterSettings, InterpreterWarning};
use hayro::kurbo::Affine;
use hayro::vello_cpu::color::palette::css::{TRANSPARENT, WHITE};
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{render_into, RenderSettings};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use wathaeq_core::{
    encode_jpeg, encode_png, encode_webp_lossless, preflight_page, Document, Error, ImageFormat,
    PreflightReport, PreflightViolation, Result,
};

pub use hayro::RenderCache;
pub use wathaeq_core::PreflightReport as RegionPreflightReport;

/// English partial-render banner text (matching `Nosos`).
pub const PARTIAL_NOTICE: &str = "Part of a page in view couldn't be shown";
/// Arabic partial-render banner text (matching `Nosos`).
pub const PARTIAL_NOTICE_AR: &str = "تعذّر عرض جزء من إحدى الصفحات الظاهرة";

/// Maximum per-edge bleed pixels accepted by [`render_region_checked`].
pub const MAX_REGION_BLEED_PX: u8 = 16;

/// Maximum full-page device-pixel axis computed as checked geometry for region tiling.
pub const MAX_REGION_PAGE_AXIS_PX: u32 = 32_768;

/// Maximum pixels-per-point scale accepted by region tiling (`render_region_checked*`).
///
/// Unlike whole-page [`render_checked`], which caps scale at `8.0` because it allocates an
/// entire page bitmap inside `Limits::max_render_pixels`, region tiling computes full rotated
/// page bounds strictly as checked geometry (up to [`MAX_REGION_PAGE_AXIS_PX`] per axis) and
/// allocates only the requested tile plus bleed, so deep zoom up to `32.0` stays bounded.
pub const MAX_REGION_SCALE: f64 = 32.0;

/// Bounded device-pixel region on a rotated page for tiled rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegionPx {
    /// Left X origin of the interior tile in full rotated page device pixels.
    pub left: u32,
    /// Top Y origin of the interior tile in full rotated page device pixels.
    pub top: u32,
    /// Interior tile width in device pixels (must be `>= 1`).
    pub width: u32,
    /// Interior tile height in device pixels (must be `>= 1`).
    pub height: u32,
    /// Per-edge bleed pixels rendered around the interior and clipped back before returning.
    pub bleed: u8,
}

/// Options controlling how a page is rasterized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenderOptions {
    /// Additional view-only clockwise rotation in degrees (`0`, `90`, `180`, `270`).
    pub rotation: u16,
    /// Apply smart luminance inversion (dark paper, light ink, preserved hues) for night reading.
    pub invert_paper: bool,
    /// Render onto a transparent canvas (`RGBA 0,0,0,0`) instead of opaque white paper (for PNG/WebP export).
    pub transparent_bg: bool,
    /// Convert rendered output to Rec.709 grayscale (for monochrome export/printing).
    pub grayscale: bool,
}

/// Reasons a rendered page may have degraded resolution or omitted content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PartialReason {
    /// Output resolution was clamped to stay strictly inside `Limits::max_render_pixels`.
    /// This degrades sharpness only (no content omitted) and sets `Rendered::resolution_clamped`.
    PixelBudgetClamped,
    /// A font could not be loaded cleanly.
    UnsupportedFont,
    /// An embedded image failed to decode.
    ImageDecodeFailure,
    /// An annotation appearance stream could not be resolved.
    UnresolvedAnnotationAppearance,
    /// A stream decode budget (`max_stream_bytes` / `max_stream_expansion_ratio`) was exceeded.
    DecodeBudget,
    /// An embedded image exceeded `Limits::max_image_pixels`.
    ImageTooLarge,
    /// A page content-stream op budget (`max_ops_per_page`) was exceeded.
    OpBudget,
    /// Form XObject nesting depth exceeded `Limits::max_xobject_depth`.
    XObjectDepth,
    /// Another non-fatal interpreter warning occurred.
    UnknownWarning,
}

impl PartialReason {
    /// True when this reason indicates content could not be rendered (not merely resolution clamping).
    pub const fn omits_content(self) -> bool {
        !matches!(self, Self::PixelBudgetClamped)
    }
}

/// Output RGBA8 bitmap produced by `render_checked`.
#[derive(Debug, Clone)]
pub struct Rendered {
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Straight RGBA8 pixel buffer (`width * height * 4` bytes, opaque white/inverted paper).
    pub rgba: Vec<u8>,
    /// True if page content (font, image, annotation, or budget) could not be fully rendered.
    pub partial: bool,
    /// True if output resolution was reduced to respect `Limits::max_render_pixels`.
    pub resolution_clamped: bool,
    /// Specific degradation causes.
    pub reasons: Vec<PartialReason>,
}

impl Rendered {
    /// Encode the straight-RGBA8 rendered bitmap as a PNG byte buffer.
    pub fn to_png(&self) -> Result<Vec<u8>> {
        encode_png(self.width, self.height, &self.rgba)
    }

    /// Encode the rendered bitmap as a Baseline JFIF JPEG (`quality` clamped to `1..=100`).
    pub fn to_jpeg(&self, quality: u8) -> Result<Vec<u8>> {
        encode_jpeg(self.width, self.height, &self.rgba, quality)
    }

    /// Encode the straight-RGBA8 rendered bitmap as a lossless WebP (`VP8L`) file.
    pub fn to_webp(&self) -> Result<Vec<u8>> {
        encode_webp_lossless(self.width, self.height, &self.rgba)
    }
}

/// Options for exporting PDF pages to raster image files (`PNG`, `JPEG`, `WebP`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ImageExportOptions {
    /// Output image format (`Png`, `Jpeg`, or `WebP`).
    pub format: ImageFormat,
    /// Target resolution in dots-per-inch (`72..=600`, default `150`).
    pub dpi: u16,
    /// JPEG quality `1..=100` (default `88`, ignored for PNG/WebP).
    pub jpeg_quality: u8,
    /// Preserve transparent background (supported for PNG and WebP; composited over white for JPEG).
    pub transparent_bg: bool,
    /// Convert output to grayscale.
    pub grayscale: bool,
    /// Additional view rotation (`0`, `90`, `180`, `270`).
    pub rotation: u16,
}

impl Default for ImageExportOptions {
    fn default() -> Self {
        Self {
            format: ImageFormat::Png,
            dpi: 150,
            jpeg_quality: 88,
            transparent_bg: false,
            grayscale: false,
            rotation: 0,
        }
    }
}

/// One exported page image produced by [`export_pages_to_images`].
#[derive(Debug, Clone)]
pub struct ExportedPageImage {
    /// Zero-based page index.
    pub page: usize,
    /// Output pixel width.
    pub width: u32,
    /// Output pixel height.
    pub height: u32,
    /// Encoded format.
    pub format: ImageFormat,
    /// Encoded image bytes.
    pub bytes: Vec<u8>,
    /// True if page content was partially omitted due to safety budgets or unsupported features.
    pub partial: bool,
    /// True if output resolution was clamped to `Limits::max_render_pixels`.
    pub resolution_clamped: bool,
}

/// Summary returned by streaming [`export_pages_to_images_with`] reporting any degraded or
/// resolution-clamped pages so CLI/UI callers can warn the user explicitly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageExportSummary {
    /// Total pages exported.
    pub exported_pages: usize,
    /// Zero-based indices of pages where content was partially omitted.
    pub partial_pages: Vec<usize>,
    /// Zero-based indices of pages whose DPI was clamped to `Limits::max_render_pixels`.
    pub clamped_pages: Vec<usize>,
}

/// Stream-render and encode `pages` (or all pages if `None`) into PNG, JPEG, or WebP images at
/// full `72..=600` DPI, delivering each page immediately to `on_page` so large documents never
/// accumulate all encoded images in memory.
#[tracing::instrument(level = "info", skip(doc, pages, cancel, on_page), fields(format = ?opts.format, dpi = opts.dpi))]
pub fn export_pages_to_images_with<F>(
    doc: &Document,
    pages: Option<&[usize]>,
    opts: ImageExportOptions,
    cancel: &AtomicBool,
    mut on_page: F,
) -> Result<ImageExportSummary>
where
    F: FnMut(ExportedPageImage) -> Result<()>,
{
    if opts.format == ImageFormat::Tiff {
        return Err(Error::InvalidPdf(
            "image export supports PNG, JPEG, and WebP (TIFF is import-only)".to_string(),
        ));
    }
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
            if doc.has_unexposed_pages() {
                return Err(Error::BudgetExceeded(format!(
                    "cannot export images for whole truncated PDF ({} of {} pages exposed); specify explicit pages or increase max_pages",
                    doc.page_count(),
                    doc.total_pages()
                )));
            }
            (0..total).collect()
        }
    };
    let export = doc.layer_snapshot(wathaeq_core::LayerIntent::Export, &[])?;
    let doc = export.as_ref().unwrap_or(doc);
    let dpi = opts.dpi.clamp(72, 600);
    let scale = f32::from(dpi) / 72.0;
    let max_export_scale = 600.0 / 72.0;
    let render_opts = RenderOptions {
        rotation: opts.rotation % 360,
        invert_paper: false,
        transparent_bg: opts.transparent_bg && opts.format != ImageFormat::Jpeg,
        grayscale: opts.grayscale,
    };

    let cache = RenderCache::new();
    let mut summary = ImageExportSummary::default();
    for p in indices {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let rendered = render_checked_with_cache_max_scale(
            doc,
            p,
            scale,
            max_export_scale,
            render_opts,
            cancel,
            &cache,
        )?;
        let bytes = match opts.format {
            ImageFormat::Png => rendered.to_png()?,
            ImageFormat::Jpeg => rendered.to_jpeg(opts.jpeg_quality)?,
            ImageFormat::WebP => rendered.to_webp()?,
            ImageFormat::Tiff => unreachable!(),
        };
        if rendered.partial {
            summary.partial_pages.push(p);
        }
        if rendered.resolution_clamped {
            summary.clamped_pages.push(p);
        }
        summary.exported_pages += 1;
        on_page(ExportedPageImage {
            page: p,
            width: rendered.width,
            height: rendered.height,
            format: opts.format,
            bytes,
            partial: rendered.partial,
            resolution_clamped: rendered.resolution_clamped,
        })?;
    }
    Ok(summary)
}

/// Render and encode `pages` (or all pages if `None`) into PNG, JPEG, or WebP images at `72..=600` DPI.
#[tracing::instrument(level = "info", skip(doc, pages, cancel), fields(format = ?opts.format, dpi = opts.dpi))]
pub fn export_pages_to_images(
    doc: &Document,
    pages: Option<&[usize]>,
    opts: ImageExportOptions,
    cancel: &AtomicBool,
) -> Result<Vec<ExportedPageImage>> {
    let mut out = Vec::new();
    export_pages_to_images_with(doc, pages, opts, cancel, |img| {
        out.push(img);
        Ok(())
    })?;
    Ok(out)
}

/// Compute exact integer output dimensions `(width, height, effective_scale, clamped)` strictly
/// obeying `(width as u64) * (height as u64) <= max_pixels` and `width, height <= u16::MAX`.
fn compute_bounded_dimensions(
    base_w: f64,
    base_h: f64,
    requested_scale: f64,
    max_scale: f64,
    max_pixels: usize,
) -> Result<(u16, u16, f64, bool)> {
    if !base_w.is_finite() || !base_h.is_finite() || base_w <= 0.0 || base_h <= 0.0 {
        return Err(Error::InvalidPdf(
            "page has non-finite or non-positive dimensions".to_string(),
        ));
    }
    if !requested_scale.is_finite() || requested_scale <= 0.0 {
        return Err(Error::InvalidPdf(
            "render scale must be finite and positive".to_string(),
        ));
    }

    let max_px = (max_pixels.max(1) as u64).min((u16::MAX as u64) * (u16::MAX as u64));
    let mut eff_scale = requested_scale.min(max_scale);
    let mut clamped = requested_scale > max_scale + 1e-6;

    let max_axis_scale = ((u16::MAX as f64) / base_w).min((u16::MAX as f64) / base_h);
    if eff_scale > max_axis_scale {
        eff_scale = max_axis_scale;
        clamped = true;
    }

    let area = base_w * base_h;
    if area * eff_scale * eff_scale > max_px as f64 {
        eff_scale = ((max_px as f64) / area).sqrt();
        clamped = true;
    }

    let mut width = if clamped {
        (base_w * eff_scale).floor()
    } else {
        (base_w * eff_scale).round()
    }
    .clamp(1.0, u16::MAX as f64) as u64;

    let mut height = if clamped {
        (base_h * eff_scale).floor()
    } else {
        (base_h * eff_scale).round()
    }
    .clamp(1.0, u16::MAX as f64) as u64;

    if width.saturating_mul(height) > max_px {
        clamped = true;
        let shrink = ((max_px as f64) / (width as f64 * height as f64)).sqrt();
        width = ((width as f64 * shrink).floor() as u64).max(1);
        height = ((height as f64 * shrink).floor() as u64).max(1);
        while width.saturating_mul(height) > max_px {
            if width >= height && width > 1 {
                width -= 1;
            } else if height > 1 {
                height -= 1;
            } else {
                break;
            }
        }
    }

    let final_scale = (width as f64 / base_w).min(height as f64 / base_h);
    Ok((width as u16, height as u16, final_scale, clamped))
}

/// Compute checked full rotated page geometry `(full_w, full_h, final_scale, clamped)` for
/// bounded region tiling without allocating a page-sized backing surface.
fn compute_region_page_dimensions(
    base_w: f64,
    base_h: f64,
    requested_scale: f64,
    max_scale: f64,
) -> Result<(u32, u32, f64, bool)> {
    if !base_w.is_finite() || !base_h.is_finite() || base_w <= 0.0 || base_h <= 0.0 {
        return Err(Error::InvalidPdf(
            "page has non-finite or non-positive dimensions".to_string(),
        ));
    }
    if !requested_scale.is_finite() || requested_scale <= 0.0 {
        return Err(Error::InvalidPdf(
            "render scale must be finite and positive".to_string(),
        ));
    }

    let max_axis = f64::from(MAX_REGION_PAGE_AXIS_PX);
    let mut eff_scale = requested_scale.min(max_scale);
    let mut clamped = requested_scale > max_scale + 1e-6;

    let max_axis_scale = (max_axis / base_w).min(max_axis / base_h);
    if eff_scale > max_axis_scale {
        eff_scale = max_axis_scale;
        clamped = true;
    }

    let width = if clamped {
        (base_w * eff_scale).floor()
    } else {
        (base_w * eff_scale).round()
    }
    .clamp(1.0, max_axis) as u32;

    let height = if clamped {
        (base_h * eff_scale).floor()
    } else {
        (base_h * eff_scale).round()
    }
    .clamp(1.0, max_axis) as u32;

    let final_scale = (f64::from(width) / base_w).min(f64::from(height) / base_h);
    Ok((width, height, final_scale, clamped))
}

/// Compute checked full rotated page dimensions `(width_px, height_px, resolution_clamped)`
/// for region tiling without allocating a page-sized backing surface.
pub fn region_page_dimensions(
    doc: &Document,
    page: usize,
    scale: f32,
    rotation: u16,
) -> Result<(u32, u32, bool)> {
    let info = doc.page_info(page)?;
    let norm_rot = rotation % 360;
    let swap_axes = matches!(norm_rot, 90 | 270);
    let base_w = if swap_axes { info.height } else { info.width } as f64;
    let base_h = if swap_axes { info.width } else { info.height } as f64;
    let (w, h, _, clamped) =
        compute_region_page_dimensions(base_w, base_h, f64::from(scale), MAX_REGION_SCALE)?;
    Ok((w, h, clamped))
}

fn push_unique(vec: &mut Vec<PartialReason>, reason: PartialReason) {
    if !vec.contains(&reason) {
        vec.push(reason);
    }
}

/// Render `page` of `doc` at `scale` pixels-per-point under `doc.limits()`, checking `cancel`.
#[tracing::instrument(
    level = "debug",
    skip(doc, cancel),
    fields(page, scale, rot = options.rotation, invert = options.invert_paper)
)]
pub fn render_checked(
    doc: &Document,
    page: usize,
    scale: f32,
    options: RenderOptions,
    cancel: &AtomicBool,
) -> Result<Rendered> {
    let cache = RenderCache::new();
    render_checked_with_cache(doc, page, scale, options, cancel, &cache)
}

/// Render `page` of `doc` reusing a shared `RenderCache` across pages in the same worker thread.
pub fn render_checked_with_cache<'a>(
    doc: &'a Document,
    page: usize,
    scale: f32,
    options: RenderOptions,
    cancel: &AtomicBool,
    cache: &RenderCache<'a>,
) -> Result<Rendered> {
    render_checked_with_cache_max_scale(doc, page, scale, 8.0, options, cancel, cache)
}

fn render_checked_with_cache_max_scale<'a>(
    doc: &'a Document,
    page: usize,
    scale: f32,
    max_scale: f64,
    options: RenderOptions,
    cancel: &AtomicBool,
    cache: &RenderCache<'a>,
) -> Result<Rendered> {
    let raster = render_pixmap(doc, page, scale, max_scale, options, cancel, cache)?;
    let mut rgba = raster.rgba().to_vec();
    if options.transparent_bg {
        // `vello_cpu::Pixmap` stores premultiplied RGBA8; unpremultiply to straight RGBA8 so
        // PNG/WebP/JPEG encoders and `Rendered::rgba` consumers never see darkened translucent edges.
        unpremultiply_rgba(&mut rgba);
    }
    if options.invert_paper && !options.transparent_bg {
        apply_smart_invert(&mut rgba);
    }
    if options.grayscale {
        apply_grayscale(&mut rgba);
    }

    Ok(Rendered {
        width: raster.width,
        height: raster.height,
        rgba,
        partial: raster.partial,
        resolution_clamped: raster.resolution_clamped,
        reasons: raster.reasons,
    })
}

/// Opaque screen raster for readers that need both the original and a
/// mapped buffer. Borrow the rendered pixels directly for coverage checks
/// and fallback instead of allocating an intermediate full-page RGBA copy.
pub struct ScreenRaster {
    pixmap: Pixmap,
    /// Width in device pixels.
    pub width: u32,
    /// Height in device pixels.
    pub height: u32,
    /// Whether rendering omitted content.
    pub partial: bool,
    resolution_clamped: bool,
    reasons: Vec<PartialReason>,
}

impl ScreenRaster {
    /// White-backed RGBA, without any display colour transformations.
    pub fn rgba(&self) -> &[u8] {
        self.pixmap.data_as_u8_slice()
    }
}

/// Use the same preflight, scale limit and cancellation as the ordinary viewer.
pub fn render_screen_with_cache<'a>(
    doc: &'a Document,
    page: usize,
    scale: f32,
    rotation: u16,
    cancel: &AtomicBool,
    cache: &RenderCache<'a>,
) -> Result<ScreenRaster> {
    let options = RenderOptions {
        rotation,
        ..Default::default()
    };
    render_pixmap(doc, page, scale, 8.0, options, cancel, cache)
}

fn render_pixmap<'a>(
    doc: &'a Document,
    page: usize,
    scale: f32,
    max_scale: f64,
    options: RenderOptions,
    cancel: &AtomicBool,
    cache: &RenderCache<'a>,
) -> Result<ScreenRaster> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    let info = doc.page_info(page)?;
    let raw_page = &doc.raw_pdf().pages()[page];

    let norm_rot = options.rotation % 360;
    let swap_axes = matches!(norm_rot, 90 | 270);
    let base_w = if swap_axes { info.height } else { info.width } as f64;
    let base_h = if swap_axes { info.width } else { info.height } as f64;

    let (width, height, eff_scale, resolution_clamped) = compute_bounded_dimensions(
        base_w,
        base_h,
        scale as f64,
        max_scale,
        doc.limits().max_render_pixels,
    )?;

    let mut reasons = Vec::new();
    if resolution_clamped {
        push_unique(&mut reasons, PartialReason::PixelBudgetClamped);
        tracing::warn!(
            page,
            requested_scale = scale,
            clamped_scale = eff_scale,
            width,
            height,
            "clamped render resolution to pixel budget"
        );
    }

    // Enforce bounded streaming-decompression, inherited-resource, reachable-image,
    // recursive Form/Pattern/SMask/Type3/Annot op-count, and depth budgets BEFORE `hayro`
    // ever decodes or interprets the page. Because `hayro::Renderer` is crate-private and
    // cannot abort mid-stream or skip individual oversized images inside `render_into`, any
    // reachable violation skips `render_into` and raises `Rendered::partial = true`.
    let preflight = preflight_page(raw_page, doc.limits(), Some(cancel))?;
    for v in &preflight.violations {
        let reason = match v {
            PreflightViolation::DecodeBudget => PartialReason::DecodeBudget,
            PreflightViolation::ImageTooLarge => PartialReason::ImageTooLarge,
            PreflightViolation::OpBudget => PartialReason::OpBudget,
            PreflightViolation::XObjectDepth => PartialReason::XObjectDepth,
        };
        push_unique(&mut reasons, reason);
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    // One refused picture must not hide the page: a grey box stands for it.
    let copy = if preflight.has_render_violation() {
        doc.without_refused_images(page, &preflight, cancel)?
    } else {
        None
    };
    let skip_interpret = preflight.has_render_violation() && copy.is_none();

    let mut ctx = RenderContext::new(width, height);
    let warning_reasons: Arc<Mutex<Vec<PartialReason>>> = Arc::new(Mutex::new(Vec::new()));

    if !skip_interpret {
        let sink_ref = Arc::clone(&warning_reasons);
        let interpreter_settings = InterpreterSettings {
            warning_sink: Arc::new(move |warn| {
                let reason = match warn {
                    InterpreterWarning::UnsupportedFont => PartialReason::UnsupportedFont,
                    InterpreterWarning::ImageDecodeFailure => PartialReason::ImageDecodeFailure,
                    InterpreterWarning::UnresolvedAnnotationAppearance => {
                        PartialReason::UnresolvedAnnotationAppearance
                    }
                    _ => PartialReason::UnknownWarning,
                };
                if let Ok(mut guard) = sink_ref.lock() {
                    if !guard.contains(&reason) {
                        guard.push(reason);
                    }
                }
            }),
            ..InterpreterSettings::default()
        };

        let view_rot_transform = match norm_rot {
            90 => {
                Affine::translate((width as f64, 0.0)) * Affine::rotate(std::f64::consts::FRAC_PI_2)
            }
            180 => {
                Affine::translate((width as f64, height as f64))
                    * Affine::rotate(std::f64::consts::PI)
            }
            270 => {
                Affine::translate((0.0, height as f64))
                    * Affine::rotate(-std::f64::consts::FRAC_PI_2)
            }
            _ => Affine::IDENTITY,
        };

        let render_settings = RenderSettings::default();
        if let Some(copy) = &copy {
            let copy_page = &copy.raw_pdf().pages()[0];
            let copy_cache = RenderCache::new();
            let transform = view_rot_transform
                * Affine::scale_non_uniform(eff_scale, eff_scale)
                * copy_page.initial_transform(true).to_kurbo();
            render_into(
                copy_page,
                &copy_cache,
                &interpreter_settings,
                &render_settings,
                &mut ctx,
                transform,
            );
        } else {
            let transform = view_rot_transform
                * Affine::scale_non_uniform(eff_scale, eff_scale)
                * raw_page.initial_transform(true).to_kurbo();
            render_into(
                raw_page,
                cache,
                &interpreter_settings,
                &render_settings,
                &mut ctx,
                transform,
            );
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    ctx.flush();
    let mut pixmap = Pixmap::new(width, height);
    let mut resources = Resources::default();
    let target_bg = if options.transparent_bg {
        TRANSPARENT
    } else {
        WHITE
    };
    ctx.render_with(
        &mut pixmap,
        &mut resources,
        RasterizerSettings {
            target_init: TargetInit::Clear(target_bg),
            ..Default::default()
        },
    );

    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    if let Ok(guard) = warning_reasons.lock() {
        for &r in guard.iter() {
            push_unique(&mut reasons, r);
        }
    }
    let partial = reasons.iter().any(|r| r.omits_content());

    tracing::debug!(
        page,
        width,
        height,
        partial,
        resolution_clamped,
        "page render completed"
    );

    Ok(ScreenRaster {
        width: u32::from(width),
        height: u32::from(height),
        pixmap,
        partial,
        resolution_clamped,
        reasons,
    })
}

/// Run the page preflight budget checks once for `page`, returning a [`PreflightReport`]
/// that can be reused across all tiles of that page via
/// [`render_region_checked_with_preflight`].
pub fn region_preflight(
    doc: &Document,
    page: usize,
    cancel: &AtomicBool,
) -> Result<PreflightReport> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    let _ = doc.page_info(page)?;
    let raw_page = &doc.raw_pdf().pages()[page];
    preflight_page(raw_page, doc.limits(), Some(cancel))
}

/// Render a bounded device-pixel region of `page` at `scale` pixels-per-point under
/// `doc.limits()`, checking `cancel`.
///
/// Allocates only `tile_w + 2 * bleed` by `tile_h + 2 * bleed` pixels, translates the page
/// transform by the negative expanded tile origin, and clips back to the requested interior.
/// For multi-tile rendering of the same page, prefer [`region_preflight`] once per page
/// followed by [`render_region_checked_with_preflight`] with a shared [`RenderCache`].
#[tracing::instrument(
    level = "debug",
    skip(doc, cancel),
    fields(
        page,
        scale,
        rot = options.rotation,
        left = region.left,
        top = region.top,
        w = region.width,
        h = region.height,
        bleed = region.bleed
    )
)]
pub fn render_region_checked(
    doc: &Document,
    page: usize,
    scale: f32,
    options: RenderOptions,
    region: RegionPx,
    cancel: &AtomicBool,
) -> Result<Rendered> {
    let cache = RenderCache::new();
    render_region_checked_with_cache(doc, page, scale, options, region, cancel, &cache)
}

/// Render a bounded device-pixel region of `page` reusing a shared [`RenderCache`].
///
/// Runs [`region_preflight`] for this call and delegates to
/// [`render_region_checked_with_preflight`]. When rendering multiple tiles on the same page,
/// call [`region_preflight`] once per page and pass the report to
/// [`render_region_checked_with_preflight`] instead.
///
/// **Caching guidance:** keep one [`RenderCache`] per page and zoom level so adjacent tiles
/// reuse decoded fonts and XObjects without unbounded growth. External tile caches must key
/// entries on `(document revision, page, scale.to_bits(), rotation, all RenderOptions fields,
/// region including bleed)`.
pub fn render_region_checked_with_cache<'a>(
    doc: &'a Document,
    page: usize,
    scale: f32,
    options: RenderOptions,
    region: RegionPx,
    cancel: &AtomicBool,
    cache: &RenderCache<'a>,
) -> Result<Rendered> {
    let preflight = region_preflight(doc, page, cancel)?;
    render_region_checked_with_preflight(
        doc, page, scale, options, region, &preflight, cancel, cache,
    )
}

/// Render a bounded device-pixel region of `page` reusing both a caller-supplied
/// [`PreflightReport`] (from [`region_preflight`]) and a shared [`RenderCache`].
///
/// Full rotated page bounds are computed strictly as checked geometry up to
/// [`MAX_REGION_SCALE`] and [`MAX_REGION_PAGE_AXIS_PX`]. The render context and pixmap are
/// sized only to `(clip_w + 2 * bleed) * (clip_h + 2 * bleed)` and checked against
/// `doc.limits().max_render_pixels`. Preflight op, XObject-depth, image-pixel and stream
/// budgets are enforced identically to [`render_checked_with_cache`].
///
/// **Caching guidance:** reuse one [`RenderCache`] per page and zoom level across tiles of
/// that page. Callers caching rendered tiles must key entries on `(document revision, page,
/// scale.to_bits(), rotation, all RenderOptions fields, region including bleed)`.
#[allow(clippy::too_many_arguments)]
pub fn render_region_checked_with_preflight<'a>(
    doc: &'a Document,
    page: usize,
    scale: f32,
    options: RenderOptions,
    region: RegionPx,
    preflight: &PreflightReport,
    cancel: &AtomicBool,
    cache: &RenderCache<'a>,
) -> Result<Rendered> {
    render_region(
        doc, page, scale, options, region, preflight, cancel, cache, false,
    )
}

/// The same. With `exact`, letters are drawn right where they stand and not at the next pixel, and
/// pictures that are drawn larger than they are get no steps.
#[allow(clippy::too_many_arguments)]
fn render_region<'a>(
    doc: &'a Document,
    page: usize,
    scale: f32,
    options: RenderOptions,
    region: RegionPx,
    preflight: &PreflightReport,
    cancel: &AtomicBool,
    cache: &RenderCache<'a>,
    exact: bool,
) -> Result<Rendered> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    if region.width == 0 || region.height == 0 {
        return Err(Error::InvalidPdf(
            "render region width and height must be positive".to_string(),
        ));
    }
    if region.bleed > MAX_REGION_BLEED_PX {
        return Err(Error::InvalidPdf(format!(
            "render region bleed {} exceeds maximum {}",
            region.bleed, MAX_REGION_BLEED_PX
        )));
    }
    region
        .left
        .checked_add(region.width)
        .ok_or_else(|| Error::InvalidPdf("render region left + width overflow".to_string()))?;
    region
        .top
        .checked_add(region.height)
        .ok_or_else(|| Error::InvalidPdf("render region top + height overflow".to_string()))?;

    let info = doc.page_info(page)?;
    let raw_page = &doc.raw_pdf().pages()[page];

    let norm_rot = options.rotation % 360;
    let swap_axes = matches!(norm_rot, 90 | 270);
    let base_w = if swap_axes { info.height } else { info.width } as f64;
    let base_h = if swap_axes { info.width } else { info.height } as f64;

    let (full_w, full_h, eff_scale, resolution_clamped) =
        compute_region_page_dimensions(base_w, base_h, f64::from(scale), MAX_REGION_SCALE)?;

    if region.left >= full_w || region.top >= full_h {
        return Err(Error::InvalidPdf(
            "render region origin lies outside rotated page bounds".to_string(),
        ));
    }

    let clip_w = region.width.min(full_w - region.left);
    let clip_h = region.height.min(full_h - region.top);
    let bleed_u32 = u32::from(region.bleed);
    let pad = bleed_u32
        .checked_mul(2)
        .ok_or_else(|| Error::BudgetExceeded("render region bleed overflow".to_string()))?;
    let exp_w_u32 = clip_w
        .checked_add(pad)
        .ok_or_else(|| Error::BudgetExceeded("render region width overflow".to_string()))?;
    let exp_h_u32 = clip_h
        .checked_add(pad)
        .ok_or_else(|| Error::BudgetExceeded("render region height overflow".to_string()))?;

    let exp_w = u16::try_from(exp_w_u32)
        .map_err(|_| Error::BudgetExceeded("render region width exceeds u16::MAX".to_string()))?;
    let exp_h = u16::try_from(exp_h_u32)
        .map_err(|_| Error::BudgetExceeded("render region height exceeds u16::MAX".to_string()))?;

    let exp_pixels = u64::from(exp_w_u32)
        .checked_mul(u64::from(exp_h_u32))
        .ok_or_else(|| Error::BudgetExceeded("render region pixel count overflow".to_string()))?;
    let max_pixels = doc.limits().max_render_pixels.max(1) as u64;
    if exp_pixels > max_pixels {
        return Err(Error::BudgetExceeded(format!(
            "render region ({exp_w}x{exp_h} = {exp_pixels} px) exceeds max_render_pixels ({max_pixels})"
        )));
    }
    if usize::try_from(exp_pixels)
        .ok()
        .and_then(|px| px.checked_mul(4))
        .is_none()
    {
        return Err(Error::BudgetExceeded(
            "render region byte size overflow".to_string(),
        ));
    }

    let mut reasons = Vec::new();
    if resolution_clamped {
        push_unique(&mut reasons, PartialReason::PixelBudgetClamped);
        tracing::warn!(
            page,
            requested_scale = scale,
            clamped_scale = eff_scale,
            full_w,
            full_h,
            "clamped region page resolution to axis ceiling"
        );
    }

    for v in &preflight.violations {
        let reason = match v {
            PreflightViolation::DecodeBudget => PartialReason::DecodeBudget,
            PreflightViolation::ImageTooLarge => PartialReason::ImageTooLarge,
            PreflightViolation::OpBudget => PartialReason::OpBudget,
            PreflightViolation::XObjectDepth => PartialReason::XObjectDepth,
        };
        push_unique(&mut reasons, reason);
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    // One refused picture must not hide the page: a grey box stands for it.
    let copy = if preflight.has_render_violation() {
        doc.without_refused_images(page, preflight, cancel)?
    } else {
        None
    };
    let skip_interpret = preflight.has_render_violation() && copy.is_none();

    let mut ctx = RenderContext::new(exp_w, exp_h);
    let warning_reasons: Arc<Mutex<Vec<PartialReason>>> = Arc::new(Mutex::new(Vec::new()));

    if !skip_interpret {
        let sink_ref = Arc::clone(&warning_reasons);
        let interpreter_settings = InterpreterSettings {
            warning_sink: Arc::new(move |warn| {
                let reason = match warn {
                    InterpreterWarning::UnsupportedFont => PartialReason::UnsupportedFont,
                    InterpreterWarning::ImageDecodeFailure => PartialReason::ImageDecodeFailure,
                    InterpreterWarning::UnresolvedAnnotationAppearance => {
                        PartialReason::UnresolvedAnnotationAppearance
                    }
                    _ => PartialReason::UnknownWarning,
                };
                if let Ok(mut guard) = sink_ref.lock() {
                    if !guard.contains(&reason) {
                        guard.push(reason);
                    }
                }
            }),
            ..InterpreterSettings::default()
        };

        let view_rot_transform = match norm_rot {
            90 => {
                Affine::translate((f64::from(full_w), 0.0))
                    * Affine::rotate(std::f64::consts::FRAC_PI_2)
            }
            180 => {
                Affine::translate((f64::from(full_w), f64::from(full_h)))
                    * Affine::rotate(std::f64::consts::PI)
            }
            270 => {
                Affine::translate((0.0, f64::from(full_h)))
                    * Affine::rotate(-std::f64::consts::FRAC_PI_2)
            }
            _ => Affine::IDENTITY,
        };

        let exp_left = i64::from(region.left) - i64::from(bleed_u32);
        let exp_top = i64::from(region.top) - i64::from(bleed_u32);
        let render_settings = RenderSettings {
            force_image_interpolation: exact,
            // Both move letters to whole or quarter pixels.
            hinting: !exact,
            glyph_caching: !exact,
            ..RenderSettings::default()
        };
        if let Some(copy) = &copy {
            let copy_page = &copy.raw_pdf().pages()[0];
            let copy_cache = RenderCache::new();
            let page_transform = view_rot_transform
                * Affine::scale_non_uniform(eff_scale, eff_scale)
                * copy_page.initial_transform(true).to_kurbo();
            let tile_transform =
                Affine::translate((-(exp_left as f64), -(exp_top as f64))) * page_transform;
            render_into(
                copy_page,
                &copy_cache,
                &interpreter_settings,
                &render_settings,
                &mut ctx,
                tile_transform,
            );
        } else {
            let page_transform = view_rot_transform
                * Affine::scale_non_uniform(eff_scale, eff_scale)
                * raw_page.initial_transform(true).to_kurbo();
            let tile_transform =
                Affine::translate((-(exp_left as f64), -(exp_top as f64))) * page_transform;
            render_into(
                raw_page,
                cache,
                &interpreter_settings,
                &render_settings,
                &mut ctx,
                tile_transform,
            );
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    ctx.flush();
    let mut pixmap = Pixmap::new(exp_w, exp_h);
    let mut resources = Resources::default();
    let target_bg = if options.transparent_bg {
        TRANSPARENT
    } else {
        WHITE
    };
    ctx.render_with(
        &mut pixmap,
        &mut resources,
        RasterizerSettings {
            target_init: TargetInit::Clear(target_bg),
            ..Default::default()
        },
    );

    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    let interior_bytes = (clip_w as usize)
        .checked_mul(clip_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| Error::BudgetExceeded("tile interior byte size overflow".to_string()))?;
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(interior_bytes)
        .map_err(|_| Error::BudgetExceeded("tile interior allocation failed".to_string()))?;

    let src = pixmap.data_as_u8_slice();
    let src_stride = (exp_w as usize) * 4;
    let dst_stride = (clip_w as usize) * 4;
    let bleed_px = region.bleed as usize;
    let x_off = bleed_px * 4;
    for row in 0..(clip_h as usize) {
        let start = (row + bleed_px) * src_stride + x_off;
        rgba.extend_from_slice(&src[start..start + dst_stride]);
    }

    if options.transparent_bg {
        unpremultiply_rgba(&mut rgba);
    }
    if options.invert_paper && !options.transparent_bg {
        apply_smart_invert(&mut rgba);
    }
    if options.grayscale {
        apply_grayscale(&mut rgba);
    }

    if let Ok(guard) = warning_reasons.lock() {
        for &r in guard.iter() {
            push_unique(&mut reasons, r);
        }
    }
    let partial = reasons.iter().any(|r| r.omits_content());

    tracing::debug!(
        page,
        left = region.left,
        top = region.top,
        width = clip_w,
        height = clip_h,
        bleed = region.bleed,
        partial,
        resolution_clamped,
        "page region render completed"
    );

    Ok(Rendered {
        width: clip_w,
        height: clip_h,
        rgba,
        partial,
        resolution_clamped,
        reasons,
    })
}

/// Hue-preserving warm-charcoal luminance inversion for comfortable night reading:
/// maps pure white paper `(255, 255, 255)` to `(28, 30, 29)` and pure black ink `(0, 0, 0)`
/// to `(232, 231, 227)` while preserving chroma without channel-clipping hue distortion.
fn apply_smart_invert(rgba: &mut [u8]) {
    const PAPER: [f32; 3] = [28.0 / 255.0, 30.0 / 255.0, 29.0 / 255.0];
    const INK: [f32; 3] = [232.0 / 255.0, 231.0 / 255.0, 227.0 / 255.0];

    for px in rgba.as_chunks_mut::<4>().0 {
        let r = px[0] as f32 / 255.0;
        let g = px[1] as f32 / 255.0;
        let b = px[2] as f32 / 255.0;
        let luma = (0.2126 * r + 0.7152 * g + 0.0722 * b).clamp(0.0, 1.0);

        let base_r = INK[0] + (PAPER[0] - INK[0]) * luma;
        let base_g = INK[1] + (PAPER[1] - INK[1]) * luma;
        let base_b = INK[2] + (PAPER[2] - INK[2]) * luma;

        let cr = r - luma;
        let cg = g - luma;
        let cb = b - luma;
        let mut s = 1.0f32;
        for (base, c) in [(base_r, cr), (base_g, cg), (base_b, cb)] {
            if c > 0.0 && base + c > 1.0 {
                s = s.min((1.0 - base) / c);
            } else if c < 0.0 && base + c < 0.0 {
                s = s.min(-base / c);
            }
        }
        s = s.clamp(0.0, 1.0);

        px[0] = ((base_r + cr * s).clamp(0.0, 1.0) * 255.0).round() as u8;
        px[1] = ((base_g + cg * s).clamp(0.0, 1.0) * 255.0).round() as u8;
        px[2] = ((base_b + cb * s).clamp(0.0, 1.0) * 255.0).round() as u8;
        px[3] = 255;
    }
}

/// Convert premultiplied RGBA8 (from `vello_cpu::Pixmap`) into straight RGBA8.
fn unpremultiply_rgba(rgba: &mut [u8]) {
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            let a_u32 = u32::from(a);
            px[0] = ((u32::from(px[0]) * 255 + a_u32 / 2) / a_u32).min(255) as u8;
            px[1] = ((u32::from(px[1]) * 255 + a_u32 / 2) / a_u32).min(255) as u8;
            px[2] = ((u32::from(px[2]) * 255 + a_u32 / 2) / a_u32).min(255) as u8;
        }
    }
}

/// Rec.709 luminance desaturation preserving alpha channel.
fn apply_grayscale(rgba: &mut [u8]) {
    for px in rgba.as_chunks_mut::<4>().0 {
        let luma =
            (0.2126 * f32::from(px[0]) + 0.7152 * f32::from(px[1]) + 0.0722 * f32::from(px[2]))
                .round()
                .clamp(0.0, 255.0) as u8;
        px[0] = luma;
        px[1] = luma;
        px[2] = luma;
    }
}

#[cfg(test)]
mod export_tests {
    use super::*;
    use wathaeq_core::{decode_image, Limits, PdfBuilder, PdfVal};

    fn make_translucent_red_pdf() -> Vec<u8> {
        let mut b = PdfBuilder::new();
        let cat = b.alloc_id();
        let pages = b.alloc_id();
        let page = b.alloc_id();
        let gs = b.add_object(PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"ExtGState")),
            (b"ca".to_vec(), PdfVal::Real(0.5)),
            (b"CA".to_vec(), PdfVal::Real(0.5)),
        ]));
        let content = b.add_object(PdfVal::Stream {
            dict: Vec::new(),
            data: b"q /GS0 gs 1 0 0 rg 0 0 72 72 re f Q".to_vec(),
        });
        b.set_object(
            page,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 72.0, 72.0)),
                (b"Contents".to_vec(), PdfVal::obj_ref(content)),
                (
                    b"Resources".to_vec(),
                    PdfVal::Dict(vec![(
                        b"ExtGState".to_vec(),
                        PdfVal::Dict(vec![(b"GS0".to_vec(), PdfVal::obj_ref(gs))]),
                    )]),
                ),
            ]),
        );
        b.set_object(
            pages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(page)])),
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
        b.finish_compact(Limits::standalone()).unwrap()
    }

    #[test]
    fn picture_alpha_position_and_background_survive_recovery_and_both_saves() {
        use wathaeq_core::{
            EditSession, OverlayLayer, OverlayPlacement, SaveMode, WatermarkConfig,
            WatermarkContent,
        };
        let limits = Limits::standalone();
        let mut edit = EditSession::open(make_translucent_red_pdf(), limits).unwrap();
        edit.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Background {
                color: [0., 0., 1.],
            },
            placement: OverlayPlacement::Behind,
            opacity: 1.,
            ..Default::default()
        }))
        .unwrap();
        let bytes = encode_png(2, 1, &[0, 255, 0, 0, 0, 255, 0, 255]).unwrap();
        edit.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
            content: WatermarkContent::Image { bytes },
            offset_x: -0.25,
            offset_y: -0.25,
            angle_deg: 0.,
            opacity: 0.5,
            ..Default::default()
        }))
        .unwrap();
        let copy = edit.recovery_bytes(None).unwrap();
        assert!(edit.undo());
        assert_eq!(edit.overlays().len(), 1);
        let restored = EditSession::from_recovery(&copy, None, limits).unwrap();
        for mode in [SaveMode::Compact, SaveMode::Incremental] {
            let bytes = restored.save_bytes(mode).unwrap();
            assert!(bytes.windows(6).any(|w| w == b"/SMask"));
            let doc = Document::open(bytes, limits).unwrap();
            let img = render_checked(
                &doc,
                0,
                1.,
                RenderOptions::default(),
                &AtomicBool::new(false),
            )
            .unwrap();
            let pixel = |x: usize, y: usize| &img.rgba[(72 * y + x) * 4..][..3];
            let paper = pixel(60, 60);
            assert!(
                paper[0] > 100 && paper[2] > 100 && paper[1] < 10,
                "{paper:?}"
            );
            assert_eq!(pixel(4, 18), paper);
            assert!((110..145).contains(&pixel(31, 18)[1]));
            assert_eq!(pixel(31, 32), paper);
        }
    }

    #[test]
    fn export_600_dpi_is_not_clamped_to_576_and_transparent_webp_is_unpremultiplied() {
        let raw = make_translucent_red_pdf();
        let doc = Document::open(raw, Limits::standalone()).unwrap();
        let cancel = AtomicBool::new(false);

        // 72x72 pt page at 600 DPI must render at exact 600x600 px (not 576x576)!
        let imgs = export_pages_to_images(
            &doc,
            None,
            ImageExportOptions {
                format: ImageFormat::WebP,
                dpi: 600,
                transparent_bg: true,
                ..Default::default()
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(imgs.len(), 1);
        assert_eq!((imgs[0].width, imgs[0].height), (600, 600));
        assert!(!imgs[0].resolution_clamped);

        // Decoded transparent WebP center pixel must be straight red (~255, 0, 0) with alpha ~128,
        // NOT darkened premultiplied red (~128, 0, 0)!
        let dec = decode_image(&imgs[0].bytes, Limits::standalone()).unwrap();
        let mid = (300 * 600 + 300) as usize;
        assert!(
            dec.pixels[mid * 3] >= 245,
            "straight red channel must be ~255, got {}",
            dec.pixels[mid * 3]
        );
        assert!(dec.pixels[mid * 3 + 1] <= 10);
        assert!(dec.pixels[mid * 3 + 2] <= 10);
        let a = dec.alpha.as_ref().unwrap()[mid];
        assert!((120..=136).contains(&a), "expected ~128 alpha, got {a}");
    }

    #[test]
    fn round3_arabic_default_font_renders_distinct_glyph_bitmaps_and_truncated_export_fails() {
        use wathaeq_core::{
            EditSession, OverlayLayer, SaveMode, WatermarkConfig, WatermarkContent,
        };

        let blank_page = |n_pages: usize| -> Vec<u8> {
            let mut b = PdfBuilder::new();
            let cat = b.alloc_id();
            let pages = b.alloc_id();
            let mut kids = Vec::new();
            for _ in 0..n_pages {
                let p = b.alloc_id();
                b.set_object(
                    p,
                    PdfVal::Dict(vec![
                        (b"Type".to_vec(), PdfVal::name(b"Page")),
                        (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
                        (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 120.0, 120.0)),
                    ]),
                );
                kids.push(PdfVal::obj_ref(p));
            }
            b.set_object(
                pages,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Pages")),
                    (b"Kids".to_vec(), PdfVal::Array(kids)),
                    (b"Count".to_vec(), PdfVal::Int(n_pages as i64)),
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
            b.finish_compact(Limits::standalone()).unwrap()
        };

        // 1. Render `"س"`, `"ر"`, `"ي"` individually with the default font and assert non-blank + pairwise distinct!
        let cancel = AtomicBool::new(false);
        let mut rendered_chars = Vec::new();
        for ch in ["س", "ر", "ي"] {
            let mut sess = EditSession::open(blank_page(1), Limits::standalone()).unwrap();
            sess.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                content: WatermarkContent::Text {
                    text: ch.to_string(),
                    font_size: 48.0,
                    color: [0.0, 0.0, 0.0],
                },
                angle_deg: 0.0,
                opacity: 1.0,
                ..Default::default()
            }))
            .unwrap();
            let bytes = sess.save_bytes(SaveMode::Compact).unwrap();
            let doc = Document::open(bytes, Limits::standalone()).unwrap();
            let img = render_checked(&doc, 0, 1.0, RenderOptions::default(), &cancel).unwrap();
            let ink_pixels = img
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[0] < 240 || px[1] < 240 || px[2] < 240)
                .count();
            assert!(
                ink_pixels > 20,
                "Arabic glyph '{ch}' must paint visible ink pixels, found {ink_pixels}"
            );
            rendered_chars.push(img.rgba);
        }
        assert_ne!(
            rendered_chars[0], rendered_chars[1],
            "'س' and 'ر' must render distinctly"
        );
        assert_ne!(
            rendered_chars[0], rendered_chars[2],
            "'س' and 'ي' must render distinctly"
        );
        assert_ne!(
            rendered_chars[1], rendered_chars[2],
            "'ر' and 'ي' must render distinctly"
        );

        // 1b. Connected-word Arabic contextual joining pixel regressions (`"با"`, `"بلا"`, `"بسب"`,
        //     and isolated vs final Lam-Alef): verify continuous baseline ink across inter-glyph
        //     joins with zero gaps AND distinct rendered bitmaps for isolated vs final Lam-Alef!
        let wide_blank = {
            let mut b = PdfBuilder::new();
            let cat = b.alloc_id();
            let pages = b.alloc_id();
            let p = b.alloc_id();
            b.set_object(
                p,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Page")),
                    (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
                    (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 240.0, 140.0)),
                ]),
            );
            b.set_object(
                pages,
                PdfVal::Dict(vec![
                    (b"Type".to_vec(), PdfVal::name(b"Pages")),
                    (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(p)])),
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
            b.finish_compact(Limits::standalone()).unwrap()
        };
        let render_word = |word: &str| -> Rendered {
            let mut sess = EditSession::open(wide_blank.clone(), Limits::standalone()).unwrap();
            sess.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
                content: WatermarkContent::Text {
                    text: word.to_string(),
                    font_size: 48.0,
                    color: [0.0, 0.0, 0.0],
                },
                angle_deg: 0.0,
                opacity: 1.0,
                ..Default::default()
            }))
            .unwrap();
            let bytes = sess.save_bytes(SaveMode::Compact).unwrap();
            let doc = Document::open(bytes, Limits::standalone()).unwrap();
            render_checked(&doc, 0, 1.0, RenderOptions::default(), &cancel).unwrap()
        };
        for word in ["با", "بلا", "بسب"] {
            let img = render_word(word);
            let w = img.width as usize;
            let h = img.height as usize;
            // Locate the horizontal baseline row with the longest continuous dark run!
            let mut best_contiguous = 0usize;
            let mut best_row_span = 0usize;
            for y in 0..h {
                let mut cur = 0usize;
                let mut row_max = 0usize;
                let mut first_x: Option<usize> = None;
                let mut last_x: usize = 0;
                for x in 0..w {
                    let off = (y * w + x) * 4;
                    let is_dark =
                        img.rgba[off] < 200 || img.rgba[off + 1] < 200 || img.rgba[off + 2] < 200;
                    if is_dark {
                        if first_x.is_none() {
                            first_x = Some(x);
                        }
                        last_x = x;
                        cur += 1;
                        row_max = row_max.max(cur);
                    } else {
                        cur = 0;
                    }
                }
                if row_max > best_contiguous {
                    best_contiguous = row_max;
                    best_row_span = first_x.map_or(0, |fx| last_x - fx + 1);
                }
            }
            assert!(
                best_contiguous >= 18,
                "connected Arabic word '{word}' must render a continuous baseline stroke across glyph joins, longest run={best_contiguous}px"
            );
            assert_eq!(
                best_contiguous, best_row_span,
                "connected Arabic word '{word}' must have ZERO gaps along its baseline row (run={best_contiguous}px, span={best_row_span}px)"
            );
        }
        // Isolated vs final Lam-Alef must render distinct pixel bitmaps!
        let iso_la = render_word("\u{FEFB}");
        let fin_la = render_word("\u{FEFC}");
        assert_ne!(
            iso_la.rgba, fin_la.rgba,
            "isolated vs final Lam-Alef must render visibly distinct bitmaps"
        );

        // 2. Whole-document image export (`pages: None`) on a truncated document MUST return BudgetExceeded!
        let mut tight = Limits::standalone();
        tight.max_pages = 2;
        let trunc_doc = Document::open(blank_page(3), tight).unwrap();
        assert!(trunc_doc.has_unexposed_pages());
        assert!(matches!(
            export_pages_to_images(&trunc_doc, None, ImageExportOptions::default(), &cancel),
            Err(Error::BudgetExceeded(_))
        ));
    }

    fn make_cropped_rotated_vector_pdf() -> Vec<u8> {
        let mut b = PdfBuilder::new();
        let cat = b.alloc_id();
        let pages = b.alloc_id();
        let page = b.alloc_id();
        let content = b.add_object(PdfVal::Stream {
            dict: Vec::new(),
            data: concat!(
                "0.12 0.35 0.78 rg 30 40 160 110 re f ",
                "0.85 0.2 0.15 RG 4 w 50 60 140 130 re S ",
                "0.2 0.65 0.3 rg 110 95 70 80 re f"
            )
            .as_bytes()
            .to_vec(),
        });
        b.set_object(
            page,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 260.0, 300.0)),
                (b"CropBox".to_vec(), PdfVal::rect(20.0, 30.0, 240.0, 270.0)),
                (b"Rotate".to_vec(), PdfVal::Int(90)),
                (b"Contents".to_vec(), PdfVal::obj_ref(content)),
            ]),
        );
        b.set_object(
            pages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(page)])),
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
        b.finish_compact(Limits::standalone()).unwrap()
    }

    #[test]
    fn region_tiles_stitch_to_whole_page_across_rotations_crop_and_zoom() {
        let raw = make_cropped_rotated_vector_pdf();
        let doc = Document::open(raw, Limits::standalone()).unwrap();
        let cancel = AtomicBool::new(false);
        let cache = RenderCache::new();

        for rotation in [0u16, 90, 180, 270] {
            for scale in [1.0f32, 1.25] {
                let opts = RenderOptions {
                    rotation,
                    ..Default::default()
                };
                let whole =
                    render_checked_with_cache(&doc, 0, scale, opts, &cancel, &cache).unwrap();
                let (full_w, full_h, clamped) =
                    region_page_dimensions(&doc, 0, scale, rotation).unwrap();
                assert!(!clamped);
                assert_eq!((full_w, full_h), (whole.width, whole.height));

                let mut stitched = vec![0u8; whole.rgba.len()];
                let tile_sz = 64u32;
                let mut top = 0u32;
                while top < full_h {
                    let h = tile_sz.min(full_h - top);
                    let mut left = 0u32;
                    while left < full_w {
                        let w = tile_sz.min(full_w - left);
                        let tile = render_region_checked_with_cache(
                            &doc,
                            0,
                            scale,
                            opts,
                            RegionPx {
                                left,
                                top,
                                width: w,
                                height: h,
                                bleed: 1,
                            },
                            &cancel,
                            &cache,
                        )
                        .unwrap();
                        assert_eq!((tile.width, tile.height), (w, h));
                        assert!(!tile.partial);
                        for row in 0..h as usize {
                            let dst = ((top as usize + row) * full_w as usize + left as usize) * 4;
                            let src = row * w as usize * 4;
                            stitched[dst..dst + w as usize * 4]
                                .copy_from_slice(&tile.rgba[src..src + w as usize * 4]);
                        }
                        left += w;
                    }
                    top += h;
                }

                let mut max_diff = 0u8;
                for (&a, &b) in stitched.iter().zip(&whole.rgba) {
                    max_diff = max_diff.max(a.abs_diff(b));
                }
                assert!(
                    max_diff <= 2,
                    "stitched tiles diverged from whole-page reference (rot={rotation}, scale={scale}, max_diff={max_diff})"
                );
            }
        }
    }

    #[test]
    fn region_renders_32mp_page_inside_tile_budget_and_enforces_bounds_cancel_and_preflight() {
        // 8000 x 4000 pt = 32 MP at 1x zoom (128 MP at 2x zoom), rendered under a strict
        // per-tile pixel budget (514 * 514) that would reject any page-sized backing surface.
        let mut b = PdfBuilder::new();
        let cat = b.alloc_id();
        let pages = b.alloc_id();
        let page = b.alloc_id();
        let content = b.add_object(PdfVal::Stream {
            dict: Vec::new(),
            data: b"0.15 0.35 0.75 rg 100 100 7800 3800 re f".to_vec(),
        });
        b.set_object(
            page,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 8000.0, 4000.0)),
                (b"Contents".to_vec(), PdfVal::obj_ref(content)),
            ]),
        );
        b.set_object(
            pages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(page)])),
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
        let raw = b.finish_compact(Limits::standalone()).unwrap();

        let mut limits = Limits::standalone();
        limits.max_render_pixels = 514 * 514;
        let doc = Document::open(raw, limits).unwrap();
        let cancel = AtomicBool::new(false);

        let (fw, fh, clamped) = region_page_dimensions(&doc, 0, 2.0, 0).unwrap();
        assert_eq!((fw, fh), (16_000, 8_000));
        assert!(!clamped);

        let tile = render_region_checked(
            &doc,
            0,
            2.0,
            RenderOptions::default(),
            RegionPx {
                left: 4096,
                top: 2048,
                width: 512,
                height: 512,
                bleed: 1,
            },
            &cancel,
        )
        .unwrap();
        assert_eq!((tile.width, tile.height), (512, 512));
        assert_eq!(tile.rgba.len(), 512 * 512 * 4);
        assert!(!tile.partial);
        assert!(!tile.resolution_clamped);
        // Interior pixel must carry the blue fill, not blank white paper.
        assert!(tile.rgba[0] < 80 && tile.rgba[2] > 150 && tile.rgba[3] == 255);

        // Bounds, overflow and budget rejections.
        for bad in [
            RegionPx {
                left: 0,
                top: 0,
                width: 0,
                height: 64,
                bleed: 0,
            },
            RegionPx {
                left: 0,
                top: 0,
                width: 64,
                height: 64,
                bleed: MAX_REGION_BLEED_PX + 1,
            },
            RegionPx {
                left: u32::MAX,
                top: 0,
                width: 64,
                height: 64,
                bleed: 1,
            },
            RegionPx {
                left: 20_000,
                top: 0,
                width: 64,
                height: 64,
                bleed: 0,
            },
        ] {
            assert!(
                render_region_checked(&doc, 0, 2.0, RenderOptions::default(), bad, &cancel)
                    .is_err()
            );
        }
        // Region exceeding max_render_pixels (514*514) is rejected with BudgetExceeded.
        assert!(matches!(
            render_region_checked(
                &doc,
                0,
                2.0,
                RenderOptions::default(),
                RegionPx {
                    left: 0,
                    top: 0,
                    width: 600,
                    height: 600,
                    bleed: 1,
                },
                &cancel,
            ),
            Err(Error::BudgetExceeded(_))
        ));

        // Cancellation returns Error::Cancelled.
        cancel.store(true, Ordering::Relaxed);
        assert!(matches!(
            render_region_checked(
                &doc,
                0,
                1.0,
                RenderOptions::default(),
                RegionPx {
                    left: 0,
                    top: 0,
                    width: 64,
                    height: 64,
                    bleed: 1,
                },
                &cancel,
            ),
            Err(Error::Cancelled)
        ));

        // Preflight violation (recursive Form XObject) surfaces PartialReason::XObjectDepth.
        let mut rb = PdfBuilder::new();
        let rcat = rb.alloc_id();
        let rpages = rb.alloc_id();
        let rpage = rb.alloc_id();
        let form = rb.alloc_id();
        let rres = rb.add_object(PdfVal::Dict(vec![(
            b"XObject".to_vec(),
            PdfVal::Dict(vec![(b"Fm0".to_vec(), PdfVal::obj_ref(form))]),
        )]));
        rb.set_object(
            form,
            PdfVal::Stream {
                dict: vec![
                    (b"Type".to_vec(), PdfVal::name(b"XObject")),
                    (b"Subtype".to_vec(), PdfVal::name(b"Form")),
                    (b"BBox".to_vec(), PdfVal::rect(0.0, 0.0, 100.0, 100.0)),
                    (b"Resources".to_vec(), PdfVal::obj_ref(rres)),
                ],
                data: b"/Fm0 Do".to_vec(),
            },
        );
        let rcontent = rb.add_object(PdfVal::Stream {
            dict: Vec::new(),
            data: b"/Fm0 Do".to_vec(),
        });
        rb.set_object(
            rpage,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(rpages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 200.0, 200.0)),
                (b"Resources".to_vec(), PdfVal::obj_ref(rres)),
                (b"Contents".to_vec(), PdfVal::obj_ref(rcontent)),
            ]),
        );
        rb.set_object(
            rpages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (
                    b"Kids".to_vec(),
                    PdfVal::Array(vec![PdfVal::obj_ref(rpage)]),
                ),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        rb.set_object(
            rcat,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Catalog")),
                (b"Pages".to_vec(), PdfVal::obj_ref(rpages)),
            ]),
        );
        rb.set_catalog_id(rcat);
        let rec_raw = rb.finish_compact(Limits::standalone()).unwrap();
        let rec_doc = Document::open(rec_raw, Limits::standalone()).unwrap();
        cancel.store(false, Ordering::Relaxed);
        let rec_tile = render_region_checked(
            &rec_doc,
            0,
            1.0,
            RenderOptions::default(),
            RegionPx {
                left: 0,
                top: 0,
                width: 64,
                height: 64,
                bleed: 1,
            },
            &cancel,
        )
        .unwrap();
        assert!(rec_tile.partial);
        assert!(rec_tile.reasons.contains(&PartialReason::XObjectDepth));
    }

    #[test]
    fn render_region_clamps_edges_matches_across_bleeds_clamps_scale_and_reuses_preflight() {
        let mut b = PdfBuilder::new();
        let cat = b.alloc_id();
        let pages = b.alloc_id();
        let page = b.alloc_id();
        let content = b.add_object(PdfVal::Stream {
            dict: Vec::new(),
            data: b"0.2 0.4 0.8 rg 10 10 180 280 re f 0.9 0.1 0.1 RG 3 w 20 20 160 260 re S"
                .to_vec(),
        });
        b.set_object(
            page,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Page")),
                (b"Parent".to_vec(), PdfVal::obj_ref(pages)),
                (b"MediaBox".to_vec(), PdfVal::rect(0.0, 0.0, 200.0, 300.0)),
                (b"Contents".to_vec(), PdfVal::obj_ref(content)),
            ]),
        );
        b.set_object(
            pages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(page)])),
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
        let raw = b.finish_compact(Limits::standalone()).unwrap();
        let doc = Document::open(raw, Limits::standalone()).unwrap();
        let cancel = AtomicBool::new(false);

        // Reuse one PreflightReport and one RenderCache across multiple tiles.
        let preflight = region_preflight(&doc, 0, &cancel).unwrap();
        assert!(!preflight.has_render_violation());
        let cache = RenderCache::new();

        // 1. Region extending past right and bottom edges clamps width and height cleanly.
        let (full_w, full_h, clamped_1x) = region_page_dimensions(&doc, 0, 1.0, 0).unwrap();
        assert_eq!((full_w, full_h, clamped_1x), (200, 300, false));
        let edge_tile = render_region_checked_with_preflight(
            &doc,
            0,
            1.0,
            RenderOptions::default(),
            RegionPx {
                left: full_w - 37,
                top: full_h - 29,
                width: 128,
                height: 128,
                bleed: 1,
            },
            &preflight,
            &cancel,
            &cache,
        )
        .unwrap();
        assert_eq!((edge_tile.width, edge_tile.height), (37, 29));
        assert_eq!(edge_tile.rgba.len(), 37 * 29 * 4);

        // 2. Bleed 0 and bleed 16 (MAX_REGION_BLEED_PX) produce identical interior pixels to bleed 1.
        let tile_bleed = |bleed: u8| {
            render_region_checked_with_preflight(
                &doc,
                0,
                1.0,
                RenderOptions::default(),
                RegionPx {
                    left: 32,
                    top: 40,
                    width: 96,
                    height: 96,
                    bleed,
                },
                &preflight,
                &cancel,
                &cache,
            )
            .unwrap()
        };
        let b0 = tile_bleed(0);
        let b1 = tile_bleed(1);
        let b16 = tile_bleed(MAX_REGION_BLEED_PX);
        assert_eq!(b0.rgba, b1.rgba, "bleed 0 differed from bleed 1");
        assert_eq!(b16.rgba, b1.rgba, "bleed 16 differed from bleed 1");

        // 3. Scale 40.0 (> MAX_REGION_SCALE) sets resolution_clamped and matches region_page_dimensions.
        let (clamped_w, clamped_h, is_clamped) = region_page_dimensions(&doc, 0, 40.0, 0).unwrap();
        assert!(is_clamped);
        let expected_w = (200.0 * MAX_REGION_SCALE).floor() as u32;
        let expected_h = (300.0 * MAX_REGION_SCALE).floor() as u32;
        assert_eq!((clamped_w, clamped_h), (expected_w, expected_h));
        let zoom_cache = RenderCache::new();
        let zoom_edge = render_region_checked_with_preflight(
            &doc,
            0,
            40.0,
            RenderOptions::default(),
            RegionPx {
                left: clamped_w - 40,
                top: clamped_h - 50,
                width: 100,
                height: 100,
                bleed: 1,
            },
            &preflight,
            &cancel,
            &zoom_cache,
        )
        .unwrap();
        assert!(zoom_edge.resolution_clamped);
        assert!(zoom_edge
            .reasons
            .contains(&PartialReason::PixelBudgetClamped));
        assert_eq!((zoom_edge.width, zoom_edge.height), (40, 50));
    }
}
