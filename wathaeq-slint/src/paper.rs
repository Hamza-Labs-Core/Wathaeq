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
    let mut bands: Vec<(usize, usize, [u8; 3])> = Vec::new();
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
                let pixels = row[start * 4..end * 4].as_chunks_mut::<4>().0;
                // A flattened PDF has no separate run background. Preserve
                // dark text between stretches of the same bright marker,
                // stopping at paper, pictures or a gap of more than one em.
                bands.clear();
                let gap = (16. * sx).ceil() as usize;
                let mut boundary = 0;
                for (i, &[r, g, b, _]) in pixels.iter().enumerate() {
                    if r.max(g).max(b) >= 214 && r.min(g).min(b) < 165 {
                        let rgb = [r, g, b];
                        if let Some((_, last, old)) = bands.last_mut() {
                            if *old == rgb && *last >= boundary && i - *last <= gap {
                                *last = i;
                                continue;
                            }
                        }
                        // Start only on a flat run, ignoring antialiasing
                        // colours on the edges of letters within a band.
                        if pixels
                            .get(i + 1..i + 4)
                            .is_some_and(|tail| tail.iter().all(|p| p[..3] == rgb))
                        {
                            bands.push((i, i, rgb));
                        }
                    } else if r.min(g).min(b) > 220 {
                        boundary = i;
                    }
                }
                let mut marks = bands
                    .iter()
                    .filter(|(a, b, _)| b - a >= 4)
                    .map(|&(a, b, source)| (a, b, source, theme.marker(source)))
                    .peekable();
                for (i, px) in pixels.iter_mut().enumerate() {
                    let rgb = [px[0], px[1], px[2]];
                    if let Some(&(left, right, source, band)) = marks.peek() {
                        if i >= left {
                            if rgb == source {
                                px[..3].copy_from_slice(&band);
                            }
                            if i == right {
                                marks.next();
                            }
                            continue;
                        }
                    }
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
