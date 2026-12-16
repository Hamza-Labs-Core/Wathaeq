// SPDX-License-Identifier: MPL-2.0
//! Pure-Rust, bounded CPU rasterizer for Wathaeq backed by `hayro`.
//!
//! Enforces pixel-count budgets, cooperative cancellation, partial-page reporting
//! (`Rendered::partial`), view-only rotation (`0/90/180/270`), and optional smart
//! night-reading paper inversion.

#![forbid(unsafe_code)]

use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_interpret::{InterpreterSettings, InterpreterWarning};
use hayro::kurbo::Affine;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{render_into, RenderCache, RenderSettings};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use wathaeq_core::{Document, Error, Result};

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

/// Reasons a rendered page may be marked `partial == true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PartialReason {
    /// Output scale was clamped to stay inside `Limits::max_render_pixels`.
    PixelBudgetClamped,
    /// A font could not be loaded cleanly.
    UnsupportedFont,
    /// An embedded image failed to decode.
    ImageDecodeFailure,
    /// An annotation appearance stream could not be resolved.
    UnresolvedAnnotationAppearance,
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
    /// True if any content or scale was degraded or omitted under safety budgets.
    pub partial: bool,
    /// Specific degradation causes when `partial == true`.
    pub reasons: Vec<PartialReason>,
}

impl Rendered {
    /// Encode the rendered bitmap as a PNG byte buffer (for CLI `--render-png` and golden tests).
    pub fn to_png(&self) -> Result<Vec<u8>> {
        let mut pixmap = Pixmap::new(
            u16::try_from(self.width)
                .map_err(|_| Error::BudgetExceeded("width exceeds u16".to_string()))?,
            u16::try_from(self.height)
                .map_err(|_| Error::BudgetExceeded("height exceeds u16".to_string()))?,
        );
        pixmap
            .data_as_u8_slice_mut()
            .copy_from_slice(&self.rgba);
        pixmap
            .into_png()
            .map_err(|e| Error::InvalidPdf(format!("PNG encode failed: {e}")))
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
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    let info = doc.page_info(page)?;
    let raw_page = &doc.raw_pdf().pages()[page];

    let norm_rot = options.rotation % 360;
    let swap_axes = matches!(norm_rot, 90 | 270);
    let base_w = if swap_axes { info.height } else { info.width };
    let base_h = if swap_axes { info.width } else { info.height };

    let mut eff_scale = scale.clamp(0.1, 8.0);
    let max_pixels = doc.limits().max_render_pixels.max(1) as f64;
    let requested_pixels = (base_w as f64 * eff_scale as f64) * (base_h as f64 * eff_scale as f64);

    let mut reasons = Vec::new();
    if requested_pixels > max_pixels {
        let shrink = (max_pixels / requested_pixels).sqrt() as f32;
        eff_scale = (eff_scale * shrink).max(0.1);
        reasons.push(PartialReason::PixelBudgetClamped);
        tracing::warn!(
            page,
            requested_scale = scale,
            clamped_scale = eff_scale,
            "clamped render scale to pixel budget"
        );
    }

    let width = ((base_w * eff_scale).round() as u32).clamp(1, u16::MAX as u32) as u16;
    let height = ((base_h * eff_scale).round() as u32).clamp(1, u16::MAX as u32) as u16;

    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }

    let warning_reasons: Arc<Mutex<Vec<PartialReason>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_ref = Arc::clone(&warning_reasons);
    let interpreter_settings = InterpreterSettings {
        warning_sink: Arc::new(move |warn| {
            let reason = match warn {
                InterpreterWarning::UnsupportedFont => PartialReason::UnsupportedFont,
                InterpreterWarning::ImageDecodeFailure => PartialReason::ImageDecodeFailure,
                InterpreterWarning::UnresolvedAnnotationAppearance => {
                    PartialReason::UnresolvedAnnotationAppearance
                }
                _ => PartialReason::UnsupportedFont,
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
        * Affine::scale_non_uniform(eff_scale as f64, eff_scale as f64)
        * raw_page.initial_transform(true).to_kurbo();

    let cache = RenderCache::new();
    let render_settings = RenderSettings::default();
    let mut ctx = RenderContext::new(width, height);
    render_into(
        raw_page,
        &cache,
        &interpreter_settings,
        &render_settings,
        &mut ctx,
        transform,
    );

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
            if !reasons.contains(&r) {
                reasons.push(r);
            }
        }
    }
    let partial = !reasons.is_empty();

    tracing::debug!(
        page,
        width,
        height,
        partial,
        "page render completed"
    );

    Ok(Rendered {
        width: u32::from(width),
        height: u32::from(height),
        rgba,
        partial,
        reasons,
    })
}

/// Hue-preserving luminance inversion for comfortable night reading:
/// maps pure white paper `(255, 255, 255)` to warm dark charcoal `(28, 30, 29)`
/// and pure black ink `(0, 0, 0)` to soft off-white `(232, 231, 227)` while preserving chroma/hue.
fn apply_smart_invert(rgba: &mut [u8]) {
    for px in rgba.as_chunks_mut::<4>().0 {
        let r = px[0] as f32 / 255.0;
        let g = px[1] as f32 / 255.0;
        let b = px[2] as f32 / 255.0;
        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        // Target luminance mapped cleanly into [0.11, 0.91] to avoid harsh pure black/white glare.
        let inv_luma = 0.11 + (1.0 - luma) * 0.80;
        let delta = inv_luma - luma;
        px[0] = ((r + delta).clamp(0.0, 1.0) * 255.0).round() as u8;
        px[1] = ((g + delta).clamp(0.0, 1.0) * 255.0).round() as u8;
        px[2] = ((b + delta).clamp(0.0, 1.0) * 255.0).round() as u8;
        px[3] = 255;
    }
}
