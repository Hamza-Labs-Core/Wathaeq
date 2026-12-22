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
use wathaeq_render::Rendered;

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

fn mapped_fill(p: Paper, rgb: Rgb, behind_text: bool) -> Rgb {
    let lo = *rgb.iter().min().unwrap();
    let hi = *rgb.iter().max().unwrap();
    if lo >= 173 || hi - lo < 28 {
        p.shading(rgb)
    } else if behind_text {
        p.marker(rgb)
    } else {
        // Preserve chart colours, lifting only bars below control contrast.
        let mut bar = rgb;
        while contrast(bar, p.page) < 3. {
            bar = bar.map(|c| c.saturating_add(4));
        }
        bar
    }
}

// Map into the buffer already needed by Slint. Keep the source raster for
// an exact rollback without allocating a second full-size scratch buffer.
pub(super) fn pixels(
    doc: &Document,
    key: RenderKey,
    page: &Rendered,
    cancel: &AtomicBool,
) -> super::Pixels {
    let mut output = super::rendered_to_pixels(page);
    if key.paper != 0 {
        apply(doc, key, page, output.make_mut_bytes(), cancel);
    }
    output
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

fn apply(doc: &Document, key: RenderKey, page: &Rendered, output: &mut [u8], cancel: &AtomicBool) {
    let Some(p) = key.paper.checked_abs().and_then(theme) else {
        return;
    };
    let Ok(info) = doc.page_info(key.page) else {
        return;
    };
    let Ok(text) = doc.page_text_cancellable(key.page, cancel) else {
        return;
    };
    if text.truncated || text.complex_paint || page.partial {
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
    if !force && (designed || image_area > area * 0.25 || !has_vectors) {
        return;
    }
    let (w, h) = (page.width as usize, page.height as usize);
    // Hayro uses the requested scale for the drawing transform. The
    // allocated raster is rounded up and may contain an extra blank row.
    // Clamped renders were excluded by the partial-page check above.
    let (sx, sy) = (key.scale(), key.scale());
    let mut layers = Vec::new();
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
    let mut fills = HashMap::new();
    let mut dirty = true;
    let mut spans = Vec::new();
    // A few marks can lie outside the text device's bounds. More than
    // 2% unexplained coverage suggests artwork or an unsupported composite.
    let limit = w * h / 50;
    let mut unknown = 0usize;
    let mut inks = HashMap::new();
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
                    spans.push((a, b, blend, painted, type3));
                }
            }
        }
        for &(a, b, blend, painted, type3) in &spans {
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
            let fill = (bg != white).then(|| {
                let f = Blend {
                    bg: [255; 3],
                    ink: blend.bg,
                    paper: p.page,
                    text: blend.paper,
                };
                &*fills.entry(f).or_insert_with(|| Ramp::new(f))
            });
            let ink = painted.then(|| &*ramps.entry(blend).or_insert_with(|| Ramp::new(blend)));
            let span = &mut row[a..b];
            // Long stretches of white dominate a text page. Compare whole
            // blocks first, falling back to individual pixels for any marks.
            let (blocks, tail) = span.as_chunks::<16>();
            if blocks.iter().all(|block| *block == [white; 16])
                && tail.iter().all(|&px| px == white)
            {
                span.fill(paper);
                continue;
            }
            for px in span {
                if *px == white {
                    *px = paper;
                    continue;
                }
                if *px == bg {
                    *px = mapped_bg;
                    continue;
                }
                let candidate = if type3 && px[0] == px[1] && px[1] == px[2] {
                    Some(neutral[px[0] as usize])
                } else {
                    ink.and_then(|r| r.map(*px))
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
                    output.copy_from_slice(&page.rgba);
                    return;
                }
                if inks.len() >= 4096 {
                    inks.clear();
                }
                let rgb = [px[0], px[1], px[2]];
                *px = *inks.entry(rgb).or_insert_with(|| opaque(p.ink(rgb)));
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
        let mut key = RenderKey::new(0, 1., false, Default::default());
        for mode in 1..=3 {
            key.paper = mode;
            let p = theme(mode).unwrap();
            let mut raster = Rendered {
                width: 100,
                height: 100,
                rgba: vec![255; 40_000],
                partial: false,
                resolution_clamped: false,
                reasons: vec![],
            };
            let mark = [255, 0, 99];
            // One outside the stroke, another inside its box but off its ramp.
            for i in [25, 5050] {
                raster.rgba[i * 4..i * 4 + 4].copy_from_slice(&opaque(mark));
            }
            let mapped = pixels(&doc, key, &raster, &stop);
            assert_eq!(&mapped.as_bytes()[..3], &p.page);
            for i in [25, 5050] {
                assert_eq!(&mapped.as_bytes()[i * 4..i * 4 + 3], &p.ink(mark));
            }
            assert!(contrast(p.ink(mark), p.page) >= 3.);
            for px in raster.rgba[36_000..].as_chunks_mut::<4>().0 {
                *px = opaque(mark);
            }
            assert!(pixels(&doc, key, &raster, &stop).as_bytes() == raster.rgba);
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
