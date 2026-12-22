// SPDX-License-Identifier: MPL-2.0
//! Screen only. Hayro 0.10 constructs its private Renderer inside render_into.
//! The text device records the source paints in drawing order. Reuse Hayro's
//! glyph coverage rather than treating the blended edge as another ink.
use super::{page_rect_to_view, RenderKey};
use maktab_kit::paper::{contrast, theme, Paper, Rgb};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
};
use wathaeq_core::{text::SourcePaint, Document};
use wathaeq_render::{render_screen_with_cache, RenderCache, RenderOptions};

#[derive(Clone, Copy)]
struct Layer {
    left: usize,
    right: usize,
    top: usize,
    bottom: usize,
    paint: SourcePaint,
    mapped: Rgb,
}

type Pixel = [u8; 4];
fn opaque([r, g, b]: Rgb) -> Pixel {
    [r, g, b, 255]
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct Blend {
    bg: Rgb,
    ink: Rgb,
    paper: Rgb,
    text: Rgb,
}

impl Blend {
    fn ramp(self) -> (usize, [Pixel; 256]) {
        // Select the most informative component. Coverage is linear in
        // that component, including for navy, where blue alone is weak.
        let k = (0..3)
            .max_by_key(|&i| self.bg[i].abs_diff(self.ink[i]))
            .unwrap();
        let d = f32::from(self.ink[k]) - f32::from(self.bg[k]);
        (
            k,
            std::array::from_fn(|i| {
                let alpha = if d == 0. {
                    0.
                } else {
                    ((i as f32 - f32::from(self.bg[k])) / d).clamp(0., 1.)
                };
                opaque(std::array::from_fn(|j| {
                    (f32::from(self.paper[j]) * (1. - alpha) + f32::from(self.text[j]) * alpha)
                        .round() as u8
                }))
            }),
        )
    }
}

// Keep the contrast of a partial edge within rounding distance of the
// original. The lookup avoids repeated powf calls while building ramps.
fn relative(a: Rgb, b: Rgb) -> f32 {
    static CHANNEL: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    let channel = CHANNEL.get_or_init(|| {
        std::array::from_fn(|i| {
            let v = i as f32 / 255.;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        })
    });
    let luminance = |[r, g, b]: Rgb| {
        0.05 + 0.2126 * channel[r as usize]
            + 0.7152 * channel[g as usize]
            + 0.0722 * channel[b as usize]
    };
    let (x, y) = (luminance(a), luminance(b));
    x.max(y) / x.min(y)
}

fn mix(bg: Rgb, ink: Rgb, amount: u16) -> Rgb {
    std::array::from_fn(|i| {
        ((u16::from(bg[i]) * (255 - amount) + u16::from(ink[i]) * amount + 127) / 255) as u8
    })
}

fn limit_contrast(bg: Rgb, ink: Rgb, max: f32) -> Rgb {
    if relative(bg, ink) <= max + 0.015 {
        return ink;
    }
    let (mut lo, mut hi) = (0, 255);
    while hi - lo > 1 {
        let mid = (hi + lo) / 2;
        if relative(bg, mix(bg, ink, mid)) > max + 0.015 {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    mix(bg, ink, lo)
}

fn unknown_ink(p: Paper, rgb: Rgb, bg: Rgb, mapped_bg: Rgb) -> Pixel {
    let distance = (0..3).map(|i| rgb[i].abs_diff(bg[i])).max().unwrap();
    let ink = p.ink(rgb);
    let ink = if relative(ink, mapped_bg) < 3. {
        p.marked_ink(rgb)
    } else {
        ink
    };
    let source = relative(rgb, bg);
    let mut result = limit_contrast(mapped_bg, mix(mapped_bg, ink, distance.into()), source);
    if result == mapped_bg {
        let k = (0..3)
            .max_by_key(|&i| ink[i].abs_diff(mapped_bg[i]))
            .unwrap();
        result[k] = if ink[k] > mapped_bg[k] {
            mapped_bg[k].saturating_add(1)
        } else {
            mapped_bg[k].saturating_sub(1)
        };
    }
    opaque(result)
}

fn mapped_fill(p: Paper, rgb: Rgb, behind_text: bool) -> Rgb {
    let lo = *rgb.iter().min().unwrap();
    let hi = *rgb.iter().max().unwrap();
    if lo >= 173 || hi - lo < 28 {
        limit_contrast(p.page, p.shading(rgb), relative([255; 3], rgb))
    } else if behind_text {
        p.marker(rgb)
    } else {
        // Preserve chart colours, lifting only bars below control contrast.
        let mut bar = rgb;
        while contrast(bar, p.page) < 3. {
            bar = bar.map(|c| c.saturating_add(4));
        }
        limit_contrast(p.page, bar, relative([255; 3], rgb))
    }
}

#[cfg(feature = "test-probe")]
thread_local! {
    static STAGES: std::cell::Cell<[std::time::Duration; 4]> =
        const { std::cell::Cell::new([std::time::Duration::ZERO; 4]) };
}

/// Timings for the last synchronous render on this thread. White reports
/// render and copy. Graphite reports prepare, allocate, rasterize and map.
#[cfg(feature = "test-probe")]
pub fn last_raster_stages() -> [std::time::Duration; 4] {
    STAGES.get()
}

pub(super) fn render<'a>(
    doc: &'a Document,
    key: RenderKey,
    options: RenderOptions,
    cancel: &AtomicBool,
    cache: &RenderCache<'a>,
) -> super::Result<(super::Pixels, bool)> {
    #[cfg(feature = "test-probe")]
    let start = std::time::Instant::now();
    if key.paper == 0 || options.invert_paper || options.transparent_bg || options.grayscale {
        let page =
            super::render_checked_with_cache(doc, key.page, key.scale(), options, cancel, cache)?;
        #[cfg(feature = "test-probe")]
        let rendered = std::time::Instant::now();
        let output = super::rendered_to_pixels(&page);
        #[cfg(feature = "test-probe")]
        STAGES.set([
            rendered - start,
            rendered.elapsed(),
            Default::default(),
            Default::default(),
        ]);
        return Ok((output, page.partial));
    }
    let page =
        render_screen_with_cache(doc, key.page, key.scale(), options.rotation, cancel, cache)?;
    let (width, height) = page.size();
    #[cfg(feature = "test-probe")]
    let prepared = std::time::Instant::now();
    let mut output = super::Pixels::new(width, height);
    #[cfg(feature = "test-probe")]
    let allocated = std::time::Instant::now();
    page.draw_into(output.make_mut_bytes())?;
    if cancel.load(Ordering::Relaxed) {
        return Err(super::Error::Cancelled);
    }
    #[cfg(feature = "test-probe")]
    let rendered = std::time::Instant::now();
    if !page.partial {
        apply(doc, key, &mut output, cancel, |dst| page.draw_into(dst))?;
    }
    #[cfg(feature = "test-probe")]
    STAGES.set([
        prepared - start,
        allocated - prepared,
        rendered - allocated,
        rendered.elapsed(),
    ]);
    Ok((output, page.partial))
}

struct Ramp {
    k: usize,
    source: [Pixel; 256],
    output: [Pixel; 256],
}

impl Ramp {
    fn new(blend: Blend) -> Self {
        let (k, output) = blend.ramp();
        let (_, source) = Blend {
            paper: blend.bg,
            text: blend.ink,
            ..blend
        }
        .ramp();
        Self { k, source, output }
    }

    fn fill(blend: Blend) -> Self {
        let mut ramp = Self::new(blend);
        // Marker bands deliberately stand out against the page.
        if relative(blend.paper, blend.text) <= relative(blend.bg, blend.ink) + 0.03 {
            for (src, dst) in ramp.source.iter().zip(&mut ramp.output) {
                let [r, g, b, _] = *src;
                let [x, y, z, _] = *dst;
                *dst = opaque(limit_contrast(
                    blend.paper,
                    [x, y, z],
                    relative(blend.bg, [r, g, b]),
                ));
            }
        }
        ramp
    }

    #[inline]
    fn map(&self, px: Pixel) -> Option<Pixel> {
        let i = px[self.k] as usize;
        let expected = self.source[i];
        // Device colour conversion and fractional coverage round independently.
        // Never let that tolerance turn a non-background pixel into paper.
        let fits = (0..3).all(|j| px[j].abs_diff(expected[j]) <= 3);
        fits.then_some(self.output[i])
    }
}

// At fractional scales Hayro can sample a clamped image texel one pixel
// outside its recorded rectangle. Those pixels are opaque photo data, not
// vector marks or antialiasing. Restore only exact non-white duplicates.
fn image_edges(src: &[Pixel], edges: &mut Vec<(usize, Pixel)>, w: usize, image: Layer) {
    let mut restore = |outer: usize, inner: usize| {
        if src[outer] != [255; 4] && src[outer] == src[inner] {
            edges.push((outer, src[outer]));
        }
    };
    for y in image.top..image.bottom {
        let start = y * w + image.left;
        let end = y * w + image.right;
        if image.left > 0 {
            restore(start - 1, start);
        }
        if image.right < w {
            restore(end, end - 1);
        }
    }
    for x in image.left..image.right {
        let start = image.top * w + x;
        let end = image.bottom * w + x;
        if image.top > 0 {
            restore(start - w, start);
        }
        if end < src.len() {
            restore(end, end - w);
        }
    }
}

fn apply(
    doc: &Document,
    key: RenderKey,
    buffer: &mut super::Pixels,
    cancel: &AtomicBool,
    restore: impl FnOnce(&mut [u8]) -> super::Result<()>,
) -> super::Result<()> {
    let Some(p) = key.paper.checked_abs().and_then(theme) else {
        return Ok(());
    };
    let Ok(info) = doc.page_info(key.page) else {
        return Ok(());
    };
    let Ok(text) = doc.page_text_cancellable(key.page, cancel) else {
        return Ok(());
    };
    if text.truncated || text.complex_paint {
        return Ok(());
    }
    let force = key.paper < 0;
    let area = info.width * info.height;
    let mut image_area = 0.;
    let mut designed = false;
    let mut has_vectors = false;
    for (r, paint) in &text.paints {
        match paint {
            SourcePaint::Image => image_area += r.w * r.h,
            SourcePaint::Fill(rgb) => {
                designed |= r.w * r.h >= area * 0.78 && *rgb != [255; 3];
                has_vectors = true;
            }
            _ => has_vectors = true,
        }
    }
    if !force && (designed || image_area > area * 0.25 || !has_vectors) {
        return Ok(());
    }
    let (w, h) = (buffer.width() as usize, buffer.height() as usize);
    let output = buffer.make_mut_bytes();
    // Hayro uses the requested scale for the drawing transform. The
    // allocated raster is rounded up and may contain an extra blank row.
    // Clamped renders were excluded by the partial-page check above.
    let (sx, sy) = (key.scale(), key.scale());
    let mut layers = Vec::new();
    let mut images = Vec::new();
    let mut budget = 0usize;
    let mut fills = 0usize;
    for &(r, paint) in &text.paints {
        let r = page_rect_to_view(info, key.rotation, r);
        let margin = if matches!(paint, SourcePaint::Rule(_)) {
            (sx * 2.).ceil()
        } else {
            0.
        };
        let mut layer = Layer {
            left: ((r.x * sx - margin).floor() as usize).min(w),
            right: (((r.x + r.w) * sx + margin).ceil() as usize).min(w),
            top: ((r.y * sy - margin).floor() as usize).min(h),
            bottom: (((r.y + r.h) * sy + margin).ceil() as usize).min(h),
            paint,
            mapped: p.page,
        };
        if layer.left >= layer.right || layer.top >= layer.bottom {
            continue;
        }
        budget += layer.bottom - layer.top;
        if budget > 500_000 {
            return Ok(());
        }
        layer.mapped = match paint {
            SourcePaint::Text(c) | SourcePaint::Type3(c) | SourcePaint::Rule(c) => p.ink(c),
            SourcePaint::Fill(c) => {
                fills += 1;
                mapped_fill(p, c, false)
            }
            SourcePaint::Image => p.page,
        };
        if matches!(paint, SourcePaint::Image) {
            images.push(layer);
        }
        layers.push(layer);
    }
    // Keep complex art on its original background and bound overlap work.
    if fills * layers.len() > 2_000_000 {
        return Ok(());
    }
    let mut backgrounds = Vec::new();
    for i in 0..layers.len() {
        let l = layers[i];
        if matches!(l.paint, SourcePaint::Fill(_)) {
            backgrounds.push(i);
        }
        if matches!(l.paint, SourcePaint::Text(_) | SourcePaint::Type3(_)) {
            let (x, y) = ((l.left + l.right) / 2, (l.top + l.bottom) / 2);
            for &j in backgrounds.iter().rev() {
                let bg = &mut layers[j];
                if (bg.left..bg.right).contains(&x) && (bg.top..bg.bottom).contains(&y) {
                    if let SourcePaint::Fill(c) = bg.paint {
                        bg.mapped = mapped_fill(p, c, true);
                    }
                    break;
                }
            }
        }
    }
    // An explicitly requested full-page scan has no vector runs. Only
    // neutral ink and paper are eligible. Never invert colour photographs.
    if force && image_area >= 0.78 * area && !has_vectors {
        let gray: [_; 256] = std::array::from_fn(|i| opaque(p.coverage(i as u8)));
        for px in output.as_chunks_mut::<4>().0 {
            if px[0] == px[1] && px[1] == px[2] {
                *px = gray[px[0] as usize];
            }
        }
        return Ok(());
    }
    let mut events = Vec::with_capacity(2 * layers.len());
    for (i, l) in layers.iter().enumerate() {
        events.push((l.top, true, i));
        events.push((l.bottom, false, i));
    }
    events.sort_unstable();
    // Reject excessive overlap before touching any pixels. Bound both the
    // sweep cost and the number of 1 KiB colour ramps on a complex page.
    let mut count = 0usize;
    let mut work = 0usize;
    for &(_, add, _) in &events {
        if add {
            count += 1;
        } else {
            count -= 1;
        }
        work += count * count;
        if work > 8_000_000 {
            return Ok(());
        }
    }
    let mut events = events.into_iter().peekable();
    let mut active = std::collections::BTreeSet::<usize>::new();
    let mut edges = Vec::new();
    let neutral: [_; 256] = std::array::from_fn(|i| opaque(p.coverage(i as u8)));
    let mut ramps = HashMap::new();
    let mut strokes = HashMap::new();
    let mut fills = HashMap::new();
    let mut dirty = true;
    let mut spans = Vec::new();
    // A few marks can lie outside the text device's bounds. More than
    // 2% unexplained coverage suggests artwork or an unsupported composite.
    let limit = w * h / 50;
    let mut edges_to_restore = Vec::new();
    for image in images {
        // Bound the sparse edge list even for repeated images.
        if edges_to_restore.len() + 2 * (image.right - image.left + image.bottom - image.top)
            > 500_000
        {
            return Ok(());
        }
        image_edges(output.as_chunks::<4>().0, &mut edges_to_restore, w, image);
    }
    let mut unknown = 0usize;
    let mut inks = HashMap::new();
    let whites = vec![[255u8; 4]; w];
    let backing = vec![opaque(p.page); w];
    for (y, row) in output
        .as_chunks_mut::<4>()
        .0
        .chunks_exact_mut(w)
        .enumerate()
    {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        while let Some((_, add, i)) = events.next_if(|e| e.0 == y) {
            if add {
                active.insert(i);
            } else {
                active.remove(&i);
            }
            dirty = true;
        }
        if dirty {
            dirty = false;
            edges.clear();
            spans.clear();
            edges.extend([0, w]);
            for &i in &active {
                edges.extend([layers[i].left, layers[i].right]);
            }
            edges.sort_unstable();
            edges.dedup();
            for pair in edges.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                let mut blend = Blend {
                    bg: [255; 3],
                    paper: p.page,
                    ink: [0; 3],
                    text: p.text,
                };
                let mut image = false;
                let mut painted = false;
                let mut type3 = false;
                let mut rule = None;
                for &i in &active {
                    let l = layers[i];
                    if l.left > a || l.right < b {
                        continue;
                    }
                    match l.paint {
                        SourcePaint::Image => image = true,
                        SourcePaint::Fill(rgb) => {
                            blend.bg = rgb;
                            blend.paper = l.mapped;
                            painted = false;
                        }
                        SourcePaint::Text(rgb)
                        | SourcePaint::Type3(rgb)
                        | SourcePaint::Rule(rgb) => {
                            if matches!(l.paint, SourcePaint::Rule(_)) {
                                rule = Some(Blend {
                                    ink: rgb,
                                    text: l.mapped,
                                    ..blend
                                });
                            }
                            type3 = matches!(l.paint, SourcePaint::Type3(_));
                            blend.ink = rgb;
                            blend.text = if blend.paper == p.page
                                || contrast(l.mapped, blend.paper) >= 4.5
                            {
                                l.mapped
                            } else {
                                p.marked_ink(rgb)
                            };
                            painted = true;
                        }
                    }
                }
                if !image {
                    spans.push((a, b, blend, painted, type3, rule));
                }
            }
        }
        for &(a, b, blend, painted, type3, rule) in &spans {
            if ramps.len() >= 1024 {
                ramps.clear();
            }
            if fills.len() >= 1024 {
                fills.clear();
            }
            let white = [255; 4];
            let paper = opaque(p.page);
            let bg = opaque(blend.bg);
            let mapped_bg = opaque(blend.paper);
            let span = &mut row[a..b];
            if span == &whites[..b - a] {
                span.copy_from_slice(&backing[..b - a]);
                continue;
            }
            if bg != white && span.iter().all(|px| *px == bg) {
                span.fill(mapped_bg);
                continue;
            }
            let fill = (bg != white).then(|| {
                let f = Blend {
                    bg: [255; 3],
                    ink: blend.bg,
                    paper: p.page,
                    text: blend.paper,
                };
                &*fills.entry(f).or_insert_with(|| Ramp::fill(f))
            });
            let ink = painted.then(|| &*ramps.entry(blend).or_insert_with(|| Ramp::new(blend)));
            // Text bounds can reach a shaded cell border. Keep the stroke's
            // own coverage ramp even when a later glyph overlaps its box.
            if strokes.len() >= 1024 {
                strokes.clear();
            }
            let stroke = rule
                .filter(|r| *r != blend)
                .map(|r| &*strokes.entry(r).or_insert_with(|| Ramp::new(r)));
            for px in span {
                if *px == white {
                    *px = paper;
                    continue;
                }
                if *px == bg {
                    *px = mapped_bg;
                    continue;
                }
                if painted && *px == opaque(blend.ink) {
                    *px = opaque(blend.text);
                    continue;
                }
                let candidate = if type3 && px[0] == px[1] && px[1] == px[2] {
                    Some(neutral[px[0] as usize])
                } else {
                    ink.and_then(|r| r.map(*px))
                        .or_else(|| stroke.and_then(|r| r.map(*px)))
                        .or_else(|| fill.and_then(|r| r.map(*px)))
                };
                if let Some(mapped) = candidate {
                    if mapped != paper && mapped != mapped_bg {
                        *px = mapped;
                        continue;
                    }
                }
                unknown += 1;
                if unknown > limit {
                    return restore(output);
                }
                if inks.len() >= 4096 {
                    inks.clear();
                }
                let rgb = [px[0], px[1], px[2]];
                // At the boundary of a coloured rectangle an almost white
                // pixel is a mark on the page, not ink on a solid fill.
                let (base, mapped) = if relative(rgb, [255; 3]) < relative(rgb, blend.bg) {
                    ([255; 3], p.page)
                } else {
                    (blend.bg, blend.paper)
                };
                *px = *inks
                    .entry((rgb, base, mapped))
                    .or_insert_with(|| unknown_ink(p, rgb, base, mapped));
            }
        }
    }
    let pixels = output.as_chunks_mut::<4>().0;
    for (i, color) in edges_to_restore {
        pixels[i] = color;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unrecorded_marks_survive_or_restore_the_exact_original() {
        use pdf_writer::{Pdf, Rect, Ref};
        use wathaeq_core::Limits;
        let mut pdf = Pdf::new();
        let [root, pages, page, stream] = [1, 2, 3, 4].map(Ref::new);
        pdf.catalog(root).pages(pages);
        pdf.pages(pages).kids([page]).count(1);
        pdf.page(page)
            .parent(pages)
            .media_box(Rect::new(0., 0., 100., 100.))
            .contents(stream);
        pdf.stream(stream, b"0 0 0 RG 10 50 m 90 50 l S");
        let doc = Document::open(pdf.finish(), Limits::standalone()).unwrap();
        let stop = AtomicBool::new(false);
        // Replaying the prepared scene must restore the same white pixels
        // as the normal renderer, even after a partial in-place conversion.
        let cache = RenderCache::new();
        let page = render_screen_with_cache(&doc, 0, 1., 0, &stop, &cache).unwrap();
        let white =
            super::super::render_checked_with_cache(&doc, 0, 1., Default::default(), &stop, &cache)
                .unwrap();
        let mut replay = vec![0; white.rgba.len()];
        page.draw_into(&mut replay).unwrap();
        assert!(replay == white.rgba);
        replay.fill(73);
        page.draw_into(&mut replay).unwrap();
        assert!(replay == white.rgba);
        let mut key = RenderKey::new(0, 1., false, Default::default());
        for mode in 1..=3 {
            key.paper = mode;
            let p = theme(mode).unwrap();
            let mut raster = vec![255u8; 40_000];
            let pixels = |src: &[u8]| {
                let mut mapped = super::super::Pixels::clone_from_slice(src, 100, 100);
                apply(&doc, key, &mut mapped, &stop, |dst| {
                    dst.copy_from_slice(src);
                    Ok(())
                })
                .unwrap();
                mapped
            };
            let mark = [255, 0, 99];
            // One outside the stroke, another inside its box but off its ramp.
            for i in [25, 5050] {
                raster[i * 4..i * 4 + 4].copy_from_slice(&opaque(mark));
            }
            let mapped = pixels(&raster);
            assert_eq!(&mapped.as_bytes()[..3], &p.page);
            for i in [25, 5050] {
                let ink = mapped.as_bytes()[i * 4..i * 4 + 3].try_into().unwrap();
                assert!(contrast(ink, p.page) >= 3.);
                assert!(contrast(ink, p.page) <= contrast(mark, [255; 3]) + 0.05);
            }
            assert!(contrast(p.ink(mark), p.page) >= 3.);
            for px in raster[36_000..].as_chunks_mut::<4>().0 {
                *px = opaque(mark);
            }
            assert!(pixels(&raster).as_bytes() == raster);
        }
    }

    #[test]
    fn navy_edges_retain_coverage() {
        for p in maktab_kit::paper::THEMES {
            let ink = [12, 47, 92];
            let mapped = p.ink(ink);
            let (_, table) = Blend {
                bg: [255; 3],
                ink,
                paper: p.page,
                text: mapped,
            }
            .ramp();
            assert_eq!(table[255], opaque(p.page));
            assert_eq!(table[12], opaque(mapped));
            for pair in table[12..].windows(2) {
                for c in 0..3 {
                    assert!(pair[0][c].abs_diff(pair[1][c]) <= 1);
                }
            }
        }
    }
}
