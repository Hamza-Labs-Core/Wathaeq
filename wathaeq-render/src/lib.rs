// SPDX-License-Identifier: MPL-2.0
//! Pure-Rust, bounded CPU rasterizer for Wathaeq backed by `hayro`.
//!
//! Enforces hard pixel-count ceilings (`width * height <= max_render_pixels`),
//! pre-flight op/XObject-depth/image-pixel/stream-size budgets, cooperative
//! cancellation, partial-page reporting (`Rendered::partial`), view-only rotation
//! (`0/90/180/270`), and warm-charcoal night-reading paper inversion.

#![forbid(unsafe_code)]

use hayro::hayro_interpret::hayro_syntax::object::{Dict, Name, ObjectIdentifier, Stream};
use hayro::hayro_interpret::hayro_syntax::page::Page;
use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_interpret::{InterpreterSettings, InterpreterWarning};
use hayro::kurbo::Affine;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{render_into, RenderSettings};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use wathaeq_core::{Document, Error, Limits, Result};

pub use hayro::RenderCache;

/// English partial-render banner text (matching `Nosos`).
pub const PARTIAL_NOTICE: &str = "Part of a page in view couldn't be shown";
/// Arabic partial-render banner text (matching `Nosos`).
pub const PARTIAL_NOTICE_AR: &str = "تعذّر عرض جزء من إحدى الصفحات الظاهرة";

/// Options controlling how a page is rasterized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenderOptions {
    /// Additional view-only clockwise rotation in degrees (`0`, `90`, `180`, `270`).
    pub rotation: u16,
    /// Apply smart luminance inversion (dark paper, light ink, preserved hues) for night reading.
    pub invert_paper: bool,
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
    /// Encode the rendered bitmap as a PNG byte buffer (for CLI `--render-png` and golden tests).
    pub fn to_png(&self) -> Result<Vec<u8>> {
        let w = u16::try_from(self.width)
            .map_err(|_| Error::BudgetExceeded("width exceeds u16".to_string()))?;
        let h = u16::try_from(self.height)
            .map_err(|_| Error::BudgetExceeded("height exceeds u16".to_string()))?;
        let expected_len = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| Error::BudgetExceeded("bitmap byte length overflow".to_string()))?;
        if self.rgba.len() != expected_len {
            return Err(Error::InvalidPdf(format!(
                "RGBA buffer length mismatch: expected {expected_len}, got {}",
                self.rgba.len()
            )));
        }
        let mut pixmap = Pixmap::new(w, h);
        pixmap
            .data_as_u8_slice_mut()
            .copy_from_slice(&self.rgba);
        pixmap
            .into_png()
            .map_err(|e| Error::InvalidPdf(format!("PNG encode failed: {e}")))
    }
}

/// Compute exact integer output dimensions `(width, height, effective_scale, clamped)` strictly
/// obeying `(width as u64) * (height as u64) <= max_pixels` and `width, height <= u16::MAX`.
fn compute_bounded_dimensions(
    base_w: f64,
    base_h: f64,
    requested_scale: f64,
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
    let mut eff_scale = requested_scale.min(8.0);
    let mut clamped = requested_scale > 8.0;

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

/// Pre-flight page resource budget scan: enforces `max_ops_per_page`, `max_xobject_depth`,
/// `max_image_pixels`, `max_stream_bytes`, and `max_stream_expansion_ratio` with cooperative
/// cancellation before handing the page to `hayro::render_into`.
fn preflight_page_budgets(
    raw_page: &Page<'_>,
    limits: Limits,
    cancel: &AtomicBool,
    reasons: &mut Vec<PartialReason>,
) -> Result<()> {
    // 1. Inspect XObject resources recursively (with visited set) for oversized images,
    //    excessive Form XObject nesting depth, and oversized streams.
    if let Some(res) = raw_page.raw().get::<Dict<'_>>(b"Resources") {
        let mut active_forms = HashSet::new();
        let mut visited_xobjs = HashSet::new();
        let mut total_bytes = 0usize;
        inspect_resources_xobjects(
            &res,
            0,
            limits,
            cancel,
            &mut active_forms,
            &mut visited_xobjs,
            &mut total_bytes,
            reasons,
        )?;
    }

    // 2. Check page content-stream decoded size & operator count with periodic cancellation checks.
    if let Some(stream_bytes) = raw_page.page_stream() {
        if stream_bytes.len() > limits.max_stream_bytes {
            push_unique(reasons, PartialReason::DecodeBudget);
            return Ok(());
        }
        // Check raw compressed vs decoded expansion ratio when `/Contents` is a single stream.
        if let Some(raw_stream) = raw_page.raw().get::<Stream<'_>>(b"Contents") {
            let raw_len = raw_stream.raw_data().len().max(1);
            if stream_bytes.len() > raw_len.saturating_mul(limits.max_stream_expansion_ratio)
                && stream_bytes.len() > 64 * 1024
            {
                push_unique(reasons, PartialReason::DecodeBudget);
                return Ok(());
            }
        }
    }

    let mut ops = 0usize;
    let mut iter = raw_page.operations();
    while iter.next().is_some() {
        ops += 1;
        if ops.is_multiple_of(1024) && cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if ops > limits.max_ops_per_page {
            push_unique(reasons, PartialReason::OpBudget);
            return Ok(());
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn inspect_resources_xobjects(
    resources: &Dict<'_>,
    depth: usize,
    limits: Limits,
    cancel: &AtomicBool,
    active_forms: &mut HashSet<ObjectIdentifier>,
    visited_xobjs: &mut HashSet<ObjectIdentifier>,
    total_bytes: &mut usize,
    reasons: &mut Vec<PartialReason>,
) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    let Some(xobjects) = resources.get::<Dict<'_>>(b"XObject") else {
        return Ok(());
    };
    for (name, _) in xobjects.entries() {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let Some(stream) = xobjects.get::<Stream<'_>>(name.as_ref()) else {
            continue;
        };
        let id = stream.obj_id();
        let dict = stream.dict();
        let subtype = dict.get::<Name<'_>>(b"Subtype");

        if let Some(len) = dict.get::<i64>(b"Length").and_then(|n| usize::try_from(n).ok()) {
            *total_bytes = total_bytes.saturating_add(len);
            if len > limits.max_stream_bytes || *total_bytes > limits.max_total_decompressed_bytes {
                push_unique(reasons, PartialReason::DecodeBudget);
                return Ok(());
            }
        }

        match subtype.as_ref().map(|n| n.as_str()) {
            Some("Image") => {
                let iw = dict.get::<i64>(b"Width").unwrap_or(0).max(0) as u64;
                let ih = dict.get::<i64>(b"Height").unwrap_or(0).max(0) as u64;
                if iw.saturating_mul(ih) > limits.max_image_pixels as u64 {
                    push_unique(reasons, PartialReason::ImageTooLarge);
                }
            }
            Some("Form") => {
                if depth >= limits.max_xobject_depth || !active_forms.insert(id) {
                    push_unique(reasons, PartialReason::XObjectDepth);
                    return Ok(());
                }
                if visited_xobjs.insert(id) {
                    if let Some(sub_res) = dict.get::<Dict<'_>>(b"Resources") {
                        inspect_resources_xobjects(
                            &sub_res,
                            depth + 1,
                            limits,
                            cancel,
                            active_forms,
                            visited_xobjs,
                            total_bytes,
                            reasons,
                        )?;
                    }
                }
                active_forms.remove(&id);
            }
            _ => {}
        }
    }
    Ok(())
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
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    let info = doc.page_info(page)?;
    let raw_page = &doc.raw_pdf().pages()[page];

    let norm_rot = options.rotation % 360;
    let swap_axes = matches!(norm_rot, 90 | 270);
    let base_w = if swap_axes { info.height } else { info.width } as f64;
    let base_h = if swap_axes { info.width } else { info.height } as f64;

    let (width, height, eff_scale, resolution_clamped) =
        compute_bounded_dimensions(base_w, base_h, scale as f64, doc.limits().max_render_pixels)?;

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

    // Enforce pre-flight op/XObject-depth/image-pixel/stream budgets with cooperative cancellation.
    preflight_page_budgets(raw_page, doc.limits(), cancel, &mut reasons)?;

    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    let skip_interpret = reasons.iter().any(|r| {
        matches!(
            r,
            PartialReason::OpBudget
                | PartialReason::XObjectDepth
                | PartialReason::ImageTooLarge
                | PartialReason::DecodeBudget
        )
    });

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
                Affine::translate((width as f64, 0.0))
                    * Affine::rotate(std::f64::consts::FRAC_PI_2)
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

        let transform = view_rot_transform
            * Affine::scale_non_uniform(eff_scale, eff_scale)
            * raw_page.initial_transform(true).to_kurbo();

        let render_settings = RenderSettings::default();
        render_into(
            raw_page,
            cache,
            &interpreter_settings,
            &render_settings,
            &mut ctx,
            transform,
        );
    }

    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    ctx.flush();
    let mut pixmap = Pixmap::new(width, height);
    let mut resources = Resources::default();
    ctx.render_with(
        &mut pixmap,
        &mut resources,
        RasterizerSettings {
            target_init: TargetInit::Clear(WHITE),
            ..Default::default()
        },
    );

    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    let mut rgba = pixmap.data_as_u8_slice().to_vec();
    if options.invert_paper {
        apply_smart_invert(&mut rgba);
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

    Ok(Rendered {
        width: u32::from(width),
        height: u32::from(height),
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
