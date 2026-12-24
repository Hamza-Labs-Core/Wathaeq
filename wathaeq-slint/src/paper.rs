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
    static MAP_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STAGES: std::cell::Cell<[std::time::Duration; 3]> =
        const { std::cell::Cell::new([std::time::Duration::ZERO; 3]) };
}

/// Number of colour mapping passes on the calling thread.
#[cfg(feature = "test-probe")]
pub fn mapping_count() -> usize {
    MAP_COUNT.get()
}

/// Render, buffer copy and mapping times for the last synchronous render.
#[cfg(feature = "test-probe")]
pub fn last_raster_stages() -> [std::time::Duration; 3] {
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
        STAGES.set([rendered - start, rendered.elapsed(), Default::default()]);
        return Ok((output, page.partial));
    }
    let page =
        render_screen_with_cache(doc, key.page, key.scale(), options.rotation, cancel, cache)?;
    #[cfg(feature = "test-probe")]
    let rendered = std::time::Instant::now();
    let mut output = super::Pixels::clone_from_slice(page.rgba(), page.width, page.height);
    #[cfg(feature = "test-probe")]
    let copied = std::time::Instant::now();
    if !page.partial {
        apply(doc, key, page.rgba(), &mut output, cancel);
    }
    #[cfg(feature = "test-probe")]
    STAGES.set([rendered - start, copied - rendered, copied.elapsed()]);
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
fn image_edges(src: &[Pixel], dst: &mut [Pixel], w: usize, image: Layer) {
    let mut restore = |outer: usize, inner: usize| {
        if src[outer] != [255; 4] && src[outer] == src[inner] {
            dst[outer] = src[outer];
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
    original: &[u8],
    buffer: &mut super::Pixels,
    cancel: &AtomicBool,
) {
    #[cfg(feature = "test-probe")]
    MAP_COUNT.set(MAP_COUNT.get() + 1);
    let Some(p) = key.paper.checked_abs().and_then(theme) else {
        return;
    };
    let Ok(info) = doc.page_info(key.page) else {
        return;
    };
    let Ok(text) = doc.page_text_cancellable(key.page, cancel) else {
        return;
    };
    if text.truncated || text.complex_paint {
        return;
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
    // An empty page has nothing to protect and goes dark like its neighbours.
    let only_images = !has_vectors && !text.paints.is_empty();
    if !force && (designed || image_area > area * 0.25 || only_images) {
        return;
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
            return;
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
        return;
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
        return;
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
            return;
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
            return;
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
                    output.copy_from_slice(original);
                    return;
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
    for image in images {
        image_edges(
            original.as_chunks::<4>().0,
            output.as_chunks_mut::<4>().0,
            w,
            image,
        );
    }
    box_edges(p, &layers, output.as_chunks_mut::<4>().0, w, sx);
}

/// A black box says that something was taken out, and on dark paper it can hardly be seen. It gets
/// a thin light edge there. Only on the screen: the file and what is made from it stay as they are.
fn box_edges(p: Paper, layers: &[Layer], output: &mut [Pixel], w: usize, scale: f32) {
    if relative(p.page, [0; 3]) >= 3. {
        return;
    }
    let mut line = p.page;
    while contrast(line, p.page) < 3. {
        line = line.map(|c| c.saturating_add(4));
    }
    let line = opaque(line);
    // Smaller ones are letters and lines made of shapes.
    let least = (4. * scale) as usize;
    let within = |l: &Layer, of: &Layer| {
        l.left < of.right && l.right > of.left && l.top < of.bottom && l.bottom > of.top
    };
    for (i, b) in layers.iter().enumerate() {
        let black = matches!(b.paint, SourcePaint::Fill([0, 0, 0]));
        if !black || b.right - b.left < least || b.bottom - b.top < least {
            continue;
        }
        // Something on it means that it is a part of the design.
        if layers[i + 1..].iter().any(|l| within(l, b)) {
            continue;
        }
        for y in b.top..b.bottom {
            let row = &mut output[y * w + b.left..y * w + b.right];
            if y == b.top || y + 1 == b.bottom {
                row.fill(line);
            } else if let [first, .., last] = row {
                (*first, *last) = (line, line);
            }
        }
    }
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
        // The source kept for rollback must match the ordinary white render.
        let cache = RenderCache::new();
        let page = render_screen_with_cache(&doc, 0, 1., 0, &stop, &cache).unwrap();
        let white =
            super::super::render_checked_with_cache(&doc, 0, 1., Default::default(), &stop, &cache)
                .unwrap();
        assert!(page.rgba() == white.rgba);
        let mut key = RenderKey::new(0, 1., false, Default::default());
        for mode in 1..=3 {
            key.paper = mode;
            let p = theme(mode).unwrap();
            let mut raster = vec![255u8; 40_000];
            let pixels = |src: &[u8]| {
                let mut mapped = super::super::Pixels::clone_from_slice(src, 100, 100);
                apply(&doc, key, src, &mut mapped, &stop);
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
    fn a_black_box_has_a_light_edge_on_dark_paper_only() {
        let fill = |left, right, rgb| Layer {
            left,
            right,
            top: 10,
            bottom: 30,
            paint: SourcePaint::Fill(rgb),
            mapped: [0; 3],
        };
        let text = Layer {
            paint: SourcePaint::Text([255; 3]),
            ..fill(72, 78, [0; 3])
        };
        let layers = [
            fill(10, 40, [0; 3]),
            fill(45, 47, [0; 3]),
            fill(50, 65, [9, 0, 0]),
            fill(70, 90, [0; 3]),
            text,
        ];
        for (name, page) in [("dark", [0x1e; 3]), ("light", [255; 3])] {
            let mut p = theme(1).unwrap();
            p.page = page;
            let mut pixels = vec![[0u8, 0, 0, 255]; 100 * 40];
            box_edges(p, &layers, &mut pixels, 100, 1.);
            let changed = pixels.iter().filter(|c| c[..3] != [0; 3]).count();
            // Two rows of 30 and two columns of 18, on the first box alone.
            let wanted = if name == "dark" { 96 } else { 0 };
            assert_eq!(changed, wanted, "{name}");
            if name == "dark" {
                let at = |x: usize, y: usize| pixels[y * 100 + x];
                assert!(at(10, 10) == at(39, 29) && at(20, 20) == [0, 0, 0, 255]);
                assert!(contrast([at(10, 10)[0]; 3], page) >= 3.);
            }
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
