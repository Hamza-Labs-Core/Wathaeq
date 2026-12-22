// SPDX-License-Identifier: MPL-2.0
//! Apply reading colours only to the private raster handed to the screen.
use super::{page_rect_to_view, RenderKey};
use std::sync::atomic::{AtomicBool, Ordering};
use wathaeq_core::Document;
use wathaeq_render::Rendered;

pub(super) fn apply(doc: &Document, key: RenderKey, page: &mut Rendered, cancel: &AtomicBool) {
    let Some(theme) = key.paper.checked_abs().and_then(maktab_kit::paper::theme) else {
        return;
    };
    let Ok(info) = doc.page_info(key.page) else {
        return;
    };
    let Ok(text) = doc.page_text_cancellable(key.page, cancel) else {
        return;
    };
    if text.truncated || text.image_bounds.len() >= 1024 {
        return;
    }
    let area = info.width * info.height;
    let coverage = text.image_bounds.iter().map(|r| r.w * r.h).sum::<f32>();
    let force = key.paper < 0;
    // A designed page may have text over a full-page coloured rectangle.
    // Require mostly light paper and substantially more type than artwork.
    if !force {
        if text.glyphs.len() < 40
            || coverage > area * 0.25
            || text.painted_paths > text.glyphs.len().max(100)
        {
            return;
        }
        let samples = page
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .step_by((page.rgba.len() / 4096).max(1));
        let count = samples.len();
        if samples.filter(|p| p[..3].iter().all(|&c| c > 225)).count() * 3 < count * 2 {
            return;
        }
    }
    let (w, h) = (page.width as usize, page.height as usize);
    let (pw, ph) = if matches!(key.rotation, 90 | 270) {
        (info.height, info.width)
    } else {
        (info.width, info.height)
    };
    let (sx, sy) = (w as f32 / pw, h as f32 / ph);
    let mut pictures = Vec::new();
    for &r in &text.image_bounds {
        let r = page_rect_to_view(info, key.rotation, r);
        pictures.push((
            (r.x * sx).floor() as usize,
            (r.y * sy).floor() as usize,
            ((r.x + r.w) * sx).ceil() as usize,
            ((r.y + r.h) * sy).ceil() as usize,
        ));
    }
    // The common case is grayscale text and paper. Compute its antialias
    // ramp once so intermediate stroke coverage survives the change of paper.
    let ramp: [_; 256] = std::array::from_fn(|i| theme.coverage(i as u8));
    let mut colors = std::collections::HashMap::new();
    let mut spans = Vec::new();
    for (y, row) in page.rgba.chunks_exact_mut(w * 4).enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        spans.clear();
        for &(left, top, right, bottom) in &pictures {
            if y >= top && y < bottom {
                spans.push((left.min(w), right.min(w)));
            }
        }
        spans.sort_unstable();
        let mut start = 0;
        for (end, next) in spans.iter().copied().chain(std::iter::once((w, w))) {
            if end > start {
                for px in row[start * 4..end * 4].as_chunks_mut::<4>().0 {
                    let rgb = [px[0], px[1], px[2]];
                    let mapped = if rgb[0] == rgb[1] && rgb[1] == rgb[2] {
                        ramp[rgb[0] as usize]
                    } else if let Some(&value) = colors.get(&rgb) {
                        value
                    } else {
                        let value = theme.pixel(rgb);
                        if colors.len() < 4096 {
                            colors.insert(rgb, value);
                        }
                        value
                    };
                    px[..3].copy_from_slice(&mapped);
                }
            }
            start = start.max(next);
        }
    }
}
