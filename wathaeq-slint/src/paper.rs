// SPDX-License-Identifier: MPL-2.0
//! Screen only. Hayro 0.10 constructs its private Renderer inside render_into.
//! The text device records the source paints in drawing order. Reuse Hayro's
//! glyph coverage rather than treating the blended edge as another ink.
use super::{page_rect_to_view, RenderKey};
use maktab_kit::paper::{contrast, theme, Paper, Rgb};
use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicBool, Ordering},
};
use wathaeq_core::{
    text::{PageText, SourcePaint},
    Document, Rect,
};
use wathaeq_render::{render_screen_with_cache, RenderCache, RenderOptions};

mod codes;
mod scan;

#[derive(Clone, Copy)]
struct Layer {
    left: usize,
    right: usize,
    top: usize,
    bottom: usize,
    /// In points on the page.
    rect: Rect,
    /// Left, top, right and bottom in pixels.
    edges: [f32; 4],
    paint: SourcePaint,
    mapped: Rgb,
    /// A light fill that is the paper of the page, or a band across it.
    paper: bool,
    /// Its edge gets a line of its own.
    outlined: bool,
}

fn rgb_of(paint: SourcePaint) -> Rgb {
    match paint {
        SourcePaint::Text(c)
        | SourcePaint::Type3(c)
        | SourcePaint::Fill(c)
        | SourcePaint::Shape(c, _)
        | SourcePaint::Thin(c)
        | SourcePaint::Rule(c) => c,
        SourcePaint::Image => WHITE,
    }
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

const WHITE: Rgb = [255; 3];

/// Light text can be read on it, so it is no glare on a dark page.
fn is_dark(fill: Rgb) -> bool {
    contrast(WHITE, fill) >= 4.5
}

/// White, or hardly to be told from it.
fn is_light(fill: Rgb) -> bool {
    contrast(WHITE, fill) < 1.6
}

/// For text whose own colour cannot be read on this fill: lighter, but only as much as it takes,
/// so that a link still looks like one.
fn ink_on(p: Paper, rgb: Rgb, fill: Rgb) -> Rgb {
    if is_dark(fill) {
        let ink = p.ink(rgb);
        (0..=255)
            .step_by(5)
            .map(|white| mix(ink, WHITE, white))
            .find(|&ink| contrast(ink, fill) >= 4.5)
            .unwrap_or(WHITE)
    } else {
        p.marked_ink(rgb)
    }
}

fn unknown_ink(p: Paper, rgb: Rgb, bg: Rgb, mapped_bg: Rgb) -> Pixel {
    let distance = (0..3).map(|i| rgb[i].abs_diff(bg[i])).max().unwrap();
    let ink = p.ink(rgb);
    let ink = if relative(ink, mapped_bg) < 3. {
        ink_on(p, rgb, mapped_bg)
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

/// How large a part of the page a fill has to be to stand for the paper.
const PAGE: f32 = 0.78;

/// A fill across the page that is higher than this, in points, is a band and no highlight.
const BAND: f32 = 40.;

/// A page that has a light colour of its own turns dark like white paper, with a hint of it.
fn page_fill(p: Paper, rgb: Rgb) -> Rgb {
    limit_contrast(p.page, p.shading(rgb), relative(WHITE, rgb))
}

/// The colour of a fill on the dark page. `behind_text` is true for a colour that has text on it
/// anywhere on the page, so that the same colour looks the same everywhere.
fn mapped_fill(p: Paper, rgb: Rgb, behind_text: bool) -> Rgb {
    let lo = *rgb.iter().min().unwrap();
    let hi = *rgb.iter().max().unwrap();
    let grey = hi - lo < 28;
    // 1 for white, 21 for black.
    let depth = relative(WHITE, rgb);
    let lift = |least: f32| {
        let mut bar = rgb;
        while contrast(bar, p.page) < least {
            bar = bar.map(|c| c.saturating_add(4));
        }
        bar
    };
    if lo >= 173 || grey && depth < 1.6 {
        limit_contrast(p.page, p.shading(rgb), depth)
    } else if grey && depth < 2.3 {
        limit_contrast(p.page, p.text, depth)
    } else if behind_text && depth >= 2.3 {
        // Dark enough for white text, in its own hue.
        (0..=255)
            .rev()
            .map(|share| mix([0; 3], rgb, share))
            .find(|&fill| is_dark(fill))
            .unwrap_or(rgb)
    } else if behind_text {
        p.marker(rgb)
    } else if grey && is_dark(rgb) {
        lift(4.5)
    } else {
        // Preserve chart colours, lifting only bars below control contrast.
        limit_contrast(p.page, lift(3.), depth)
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

/// What a pixel lies on and what is drawn over it: numbers of layers, one more than their
/// place in the list, with 0 for the page.
#[derive(Clone, Copy, Default, PartialEq)]
struct Cell {
    bg: u16,
    /// What was there before `bg` was painted.
    under: u16,
    /// The edge of `bg` goes through the pixel, so that some of `under` shows.
    edge: bool,
    ink: u16,
    rule: u16,
    rule_bg: u16,
    image: bool,
}

/// Neighbouring pixels that are alike.
struct Span {
    from: usize,
    to: usize,
    blend: Blend,
    painted: bool,
    type3: bool,
    edge: bool,
    /// From what lies beneath to the fill.
    fill: Option<Blend>,
    rule: Option<Blend>,
}

/// Hardly anybody can tell the two apart.
fn alike(a: Rgb, b: Rgb) -> bool {
    (0..3).all(|i| a[i].abs_diff(b[i]) < 16)
}

/// The number of a photo or a code among the layers that pixels belong to.
const PHOTO: u16 = u16::MAX;

/// The fill in `behind` that shows at this place.
fn topmost(
    text: &PageText,
    layers: &[Layer],
    behind: &[usize],
    (x, y): (f32, f32),
    work: &mut usize,
) -> Option<usize> {
    *work += behind.len();
    behind.iter().rev().copied().find(|&j| {
        let l = &layers[j];
        if !l.rect.contains(x, y) {
            return false;
        }
        let SourcePaint::Shape(_, shape) = l.paint else {
            return true;
        };
        text.shapes[shape as usize].contains_counted(x, y, work)
    })
}

/// Gives each layer the colour it has on the dark page. `false` when that takes too long, or
/// nobody waits for it any more.
fn colours(p: Paper, text: &PageText, layers: &mut [Layer], cancel: &AtomicBool) -> bool {
    let middle = |r: Rect| (r.x + r.w / 2., r.y + r.h / 2.);
    let mut behind = Vec::new();
    let mut under = vec![None; layers.len()];
    let mut holds_text = vec![false; layers.len()];
    // Text or another colour is on it. A photo is not counted: it often has a white plate.
    let mut holds = vec![false; layers.len()];
    // One colour of the document stays one colour, so that a legend fits its chart.
    let mut texted = HashSet::new();
    let mut work = 0;
    for i in 0..layers.len() {
        let l = layers[i];
        if matches!(l.paint, SourcePaint::Rule(_) | SourcePaint::Thin(_)) {
            continue;
        }
        under[i] = topmost(text, layers, &behind, middle(l.rect), &mut work);
        if work > 50_000_000 || cancel.load(Ordering::Relaxed) {
            return false;
        }
        match l.paint {
            SourcePaint::Fill(_) | SourcePaint::Shape(..) => {
                behind.push(i);
                if let Some(j) = under[i] {
                    holds[j] |= !alike(rgb_of(l.paint), rgb_of(layers[j].paint));
                }
            }
            SourcePaint::Text(_) | SourcePaint::Type3(_) => {
                if let Some(j) = under[i] {
                    holds_text[j] = true;
                    holds[j] = true;
                    if !layers[j].paper {
                        texted.insert(rgb_of(layers[j].paint));
                    }
                }
            }
            _ => {}
        }
    }
    // A card can be made of several parts in one colour.
    for i in (0..layers.len()).rev() {
        if let Some(j) = under[i].filter(|_| holds[i]) {
            holds[j] |= alike(rgb_of(layers[i].paint), rgb_of(layers[j].paint));
        }
    }
    // Letters drawn as shapes, arrows and little drawings.
    let marks: Vec<bool> = layers
        .iter()
        .zip(&holds_text)
        .map(|(l, holds_text)| {
            let SourcePaint::Shape(_, n) = l.paint else {
                return false;
            };
            let s = &text.shapes[n as usize];
            !holds_text && !s.boxes && (s.grain() < 5. || !s.plain && l.rect.w.min(l.rect.h) <= 40.)
        })
        .collect();
    // What lies directly on a dark fill that is no paper itself.
    let mut on_panel = Vec::new();
    for (i, l) in layers.iter().enumerate() {
        if let (SourcePaint::Fill(_) | SourcePaint::Shape(..), Some(j)) = (l.paint, under[i]) {
            let (rgb, below) = (rgb_of(l.paint), rgb_of(layers[j].paint));
            if !marks[i] && is_dark(below) && !alike(rgb, below) {
                on_panel.push((i, rgb, below));
            }
        }
    }
    // A bar with a label and its colour in the legend look the same, so the colour decides.
    let mut cards = HashSet::new();
    for &(i, rgb, _) in &on_panel {
        let Rect { w, h, .. } = layers[i].rect;
        if is_light(rgb) && holds[i] && (holds_text[i] || w * h > 2500.) {
            cards.insert(rgb);
        }
    }
    // A dark panel gets lighter to be seen. It stays dark where a colour on it would vanish. Its
    // colour then counts as one with text, which can do the same to a panel under it.
    let pairs: HashSet<_> = on_panel
        .iter()
        .map(|&(i, rgb, below)| (layers[i].paper, rgb, below))
        .collect();
    // More panels in panels than this are no document.
    for _ in 0..4 {
        let mut again = false;
        for &(paper, rgb, below) in &pairs {
            if texted.contains(&below) {
                continue;
            }
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let mapped = if paper {
                page_fill(p, rgb)
            } else {
                mapped_fill(p, rgb, texted.contains(&rgb))
            };
            let seen = contrast(mapped, mapped_fill(p, below, false));
            again |= seen < relative(rgb, below).min(3.) && texted.insert(below);
        }
        if !again {
            break;
        }
    }
    // It lies on a dark panel and looks as it does in the file.
    let mut kept = vec![false; layers.len()];
    for i in 0..layers.len() {
        let l = layers[i];
        let rgb = rgb_of(l.paint);
        let (below, ground) = under[i].map_or((WHITE, p.page), |j| {
            (rgb_of(layers[j].paint), layers[j].mapped)
        });
        match l.paint {
            SourcePaint::Text(_)
            | SourcePaint::Type3(_)
            | SourcePaint::Rule(_)
            | SourcePaint::Thin(_) => {
                layers[i].mapped = p.ink(rgb);
                continue;
            }
            SourcePaint::Image => continue,
            SourcePaint::Fill(_) | SourcePaint::Shape(..) => {}
        }
        let mark = marks[i];
        let light = is_light(rgb);
        let on_dark = is_dark(below) && is_dark(ground);
        let on_kept =
            under[i].is_some_and(|j| kept[j]) && (alike(rgb, below) || light && is_light(below));
        // A sign on a button, or a bar on a dark panel, and what lies on them.
        kept[i] = !l.paper
            && (on_kept
                || light && on_dark && (mark || !cards.contains(&rgb))
                || !light && on_dark && !holds_text[i] && !mark && {
                    let mapped = mapped_fill(p, rgb, texted.contains(&rgb));
                    contrast(mapped, ground) < relative(rgb, below).min(3.)
                });
        layers[i].mapped = if l.paper {
            page_fill(p, rgb)
        } else if kept[i] {
            rgb
        } else if mark && relative(rgb, below) < 1.1 {
            ground
        } else if mark {
            let ink = p.ink(rgb);
            if contrast(ink, ground) >= 3. {
                ink
            } else {
                ink_on(p, rgb, ground)
            }
        } else {
            mapped_fill(p, rgb, texted.contains(&rgb))
        };
        // What could be told from its ground in the file, and hardly can on the dark page.
        layers[i].outlined = (!l.paper || is_dark(below))
            && !mark
            && relative(rgb, below) >= 3.
            && contrast(layers[i].mapped, ground) < 2.9;
    }
    true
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
                // A page that is dark already stays as it is.
                designed |= r.w * r.h >= area * PAGE && is_dark(*rgb);
                has_vectors = true;
            }
            SourcePaint::Shape(rgb, n) => {
                let whole = text.shapes[*n as usize].plain && r.w * r.h >= area * PAGE;
                designed |= whole && is_dark(*rgb);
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
    let scale = key.scale();
    let codes = codes::find(text, cancel);
    let mut layers = Vec::new();
    let mut images = Vec::new();
    let paints = text.paints.iter().map(|&(r, paint)| (r, paint, false));
    let surrounds = codes.iter().map(|&r| (r, SourcePaint::Image, true));
    for (rect, paint, code) in paints.chain(surrounds) {
        // A code is shown as it is.
        let (x, y) = (rect.x + rect.w / 2., rect.y + rect.h / 2.);
        let whole = |zone: &Rect| rect.w <= zone.w && rect.h <= zone.h && zone.contains(x, y);
        if !code && codes.iter().any(whole) {
            continue;
        }
        let rgb = rgb_of(paint);
        let paper = match paint {
            SourcePaint::Fill(_) => true,
            SourcePaint::Shape(_, n) => {
                let shape = &text.shapes[n as usize];
                shape.plain || shape.boxes
            }
            _ => false,
        } && contrast(WHITE, rgb) < 2.3
            && (rect.w * rect.h >= area * PAGE || rect.w >= info.width * PAGE && rect.h >= BAND);
        let r = page_rect_to_view(info, key.rotation, rect);
        let margin = if matches!(paint, SourcePaint::Rule(_) | SourcePaint::Thin(_)) {
            (scale * 2.).ceil()
        } else {
            0.
        };
        let edges = [r.x, r.y, r.x + r.w, r.y + r.h].map(|v| v * scale);
        let layer = Layer {
            left: ((edges[0] - margin).floor() as usize).min(w),
            right: ((edges[2] + margin).ceil() as usize).min(w),
            top: ((edges[1] - margin).floor() as usize).min(h),
            bottom: ((edges[3] + margin).ceil() as usize).min(h),
            rect,
            edges,
            paint,
            mapped: p.page,
            paper,
            outlined: false,
        };
        if layer.left >= layer.right || layer.top >= layer.bottom {
            continue;
        }
        if matches!(paint, SourcePaint::Image) && !code {
            images.push(layer);
        }
        layers.push(layer);
    }
    if layers.len() >= usize::from(u16::MAX) || !colours(p, text, &mut layers, cancel) {
        return;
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
    let mut events = events.into_iter().peekable();
    let outlined = layers.iter().any(|l| l.outlined);
    // The first rows that belong to a fill, that are all inside it, that its lower edge goes
    // through, and that no longer belong to it.
    let mut turns = vec![false; h];
    for l in &layers {
        if matches!(l.paint, SourcePaint::Fill(_)) {
            let (top, bottom) = (l.edges[1], l.edges[3]);
            let owned = [top, bottom].map(|edge| (edge - 0.5).ceil());
            for row in owned.into_iter().chain([top.ceil(), bottom.floor()]) {
                if let Some(turn) = turns.get_mut(row as usize) {
                    *turn = true;
                }
            }
        }
    }
    let mut active = std::collections::BTreeSet::<usize>::new();
    // The rows of the shapes that are active.
    let mut shapes = HashMap::<usize, Vec<scan::Row>>::new();
    let place = |[x, y]: [f32; 2]| {
        let (x, y) = match key.rotation % 360 {
            90 => (info.height - y, x),
            180 => (info.width - x, info.height - y),
            270 => (y, info.width - x),
            _ => (x, y),
        };
        [x * scale, y * scale]
    };
    // Bound the work on a page with very many things over each other.
    let most = (60 * w * h).max(20_000_000);
    let mut work = 0usize;
    let mut shape_work = 0usize;
    let neutral: [_; 256] = std::array::from_fn(|i| opaque(p.coverage(i as u8)));
    let mut ramps = HashMap::new();
    let mut strokes = HashMap::new();
    let mut fills = HashMap::new();
    let mut dirty = true;
    let mut spans: Vec<Span> = Vec::new();
    let mut cells = vec![Cell::default(); w];
    // The fill that each pixel belongs to, for the outlines.
    let mut owners = vec![0u16; if outlined { w * h } else { 0 }];
    let mut owner = vec![0u16; if outlined { w } else { 0 }];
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
                if let SourcePaint::Shape(_, n) = layers[i].paint {
                    let l = &layers[i];
                    let size = (w, l.top, l.bottom);
                    let shape = &text.shapes[n as usize];
                    let Some(rows) = scan::rows(shape, &place, size, &mut shape_work) else {
                        output.copy_from_slice(original);
                        return;
                    };
                    shapes.insert(i, rows);
                }
            } else {
                active.remove(&i);
                shapes.remove(&i);
            }
            dirty = true;
        }
        dirty |= turns[y];
        if dirty || !shapes.is_empty() {
            dirty = false;
            cells.fill(Cell::default());
            owner.fill(0);
            work += w;
            for &i in &active {
                let l = &layers[i];
                let n = i as u16 + 1;
                work += l.right - l.left;
                match l.paint {
                    SourcePaint::Image => {
                        for cell in &mut cells[l.left..l.right] {
                            cell.image = true;
                        }
                    }
                    SourcePaint::Text(_) | SourcePaint::Type3(_) => {
                        for cell in &mut cells[l.left..l.right] {
                            cell.ink = n;
                        }
                    }
                    SourcePaint::Rule(_) | SourcePaint::Thin(_) => {
                        for cell in &mut cells[l.left..l.right] {
                            cell.rule = n;
                            cell.rule_bg = cell.bg;
                        }
                    }
                    SourcePaint::Fill(_) => {
                        let [left, top, right, bottom] = l.edges;
                        let row_edge = (y as f32) < top || bottom < (y + 1) as f32;
                        for (x, cell) in (l.left..).zip(&mut cells[l.left..l.right]) {
                            let edge = row_edge || (x as f32) < left || right < (x + 1) as f32;
                            // Two of the same colour that share a pixel, like the cells of a
                            // table, still show what is beneath both.
                            let joins = edge
                                && cell.edge
                                && cell.bg != 0
                                && rgb_of(layers[usize::from(cell.bg) - 1].paint)
                                    == rgb_of(l.paint);
                            if !joins {
                                cell.under = cell.bg;
                            }
                            cell.edge = edge;
                            cell.bg = n;
                            cell.ink = 0;
                        }
                        let middle = y as f32 + 0.5;
                        if outlined && top <= middle && middle < bottom {
                            let from = ((left - 0.5).ceil() as usize).clamp(l.left, l.right);
                            let to = ((right - 0.5).ceil() as usize).clamp(from, l.right);
                            owner[from..to].fill(n);
                        }
                    }
                    SourcePaint::Shape(..) => {
                        let line = &shapes[&i][y - l.top];
                        let within = |&(a, b): &(usize, usize)| {
                            let a = a.max(l.left);
                            a..b.min(l.right).max(a)
                        };
                        for run in line.edge.iter().map(within) {
                            work += run.len();
                            for cell in &mut cells[run] {
                                if cell.rule != n {
                                    cell.rule = n;
                                    cell.rule_bg = cell.bg;
                                }
                            }
                        }
                        for run in line.core.iter().map(within) {
                            for cell in &mut cells[run.clone()] {
                                cell.edge = false;
                                cell.under = cell.bg;
                                cell.bg = n;
                                cell.ink = 0;
                            }
                            if outlined {
                                owner[run].fill(n);
                            }
                        }
                    }
                }
            }
            if outlined {
                for (owner, _) in owner.iter_mut().zip(&cells).filter(|(_, cell)| cell.image) {
                    *owner = PHOTO;
                }
            }
            if work > most {
                output.copy_from_slice(original);
                return;
            }
            // The page and white cards on it, each with its own colour.
            let ground = |n: u16| match n {
                0 => (WHITE, p.page),
                _ => {
                    let l = &layers[usize::from(n) - 1];
                    (rgb_of(l.paint), l.mapped)
                }
            };
            let ink = |n: u16, (bg, paper): (Rgb, Rgb)| {
                let l = &layers[usize::from(n) - 1];
                let ink = rgb_of(l.paint);
                let own = matches!(l.paint, SourcePaint::Shape(..))
                    || paper == p.page
                    || contrast(l.mapped, paper) >= 4.5;
                Blend {
                    bg,
                    paper,
                    ink,
                    text: if own { l.mapped } else { ink_on(p, ink, paper) },
                }
            };
            spans.clear();
            let mut from = 0;
            for run in cells.chunk_by(|a, b| a == b) {
                let cell = run[0];
                let to = from + run.len();
                if !cell.image {
                    let base = ground(cell.bg);
                    let painted = cell.ink != 0;
                    let kind = |n: u16| layers[usize::from(n) - 1].paint;
                    spans.push(Span {
                        from,
                        to,
                        blend: if painted {
                            ink(cell.ink, base)
                        } else {
                            Blend {
                                bg: base.0,
                                paper: base.1,
                                ink: [0; 3],
                                text: p.text,
                            }
                        },
                        painted,
                        type3: painted && matches!(kind(cell.ink), SourcePaint::Type3(_)),
                        edge: cell.edge,
                        fill: (cell.bg != 0).then(|| {
                            let (bg, paper) = ground(cell.under);
                            Blend {
                                bg,
                                paper,
                                ink: base.0,
                                text: base.1,
                            }
                        }),
                        rule: (cell.rule != 0).then(|| ink(cell.rule, ground(cell.rule_bg))),
                    });
                }
                from = to;
            }
        }
        if outlined {
            owners[y * w..(y + 1) * w].copy_from_slice(&owner);
        }
        for span in &spans {
            for ramps in [&mut ramps, &mut fills, &mut strokes] {
                if ramps.len() >= 1024 {
                    ramps.clear();
                }
            }
            let &Span {
                blend,
                painted,
                type3,
                ..
            } = span;
            let white = [255; 4];
            let paper = opaque(p.page);
            let bg = opaque(blend.bg);
            let mapped_bg = opaque(blend.paper);
            let letters =
                painted && blend.ink == WHITE || span.rule.is_some_and(|r| r.ink == WHITE);
            let pixels = &mut row[span.from..span.to];
            let plain = blend.bg != WHITE && !letters || mapped_bg == paper && blend.bg == WHITE;
            if plain && pixels == &whites[..pixels.len()] {
                pixels.copy_from_slice(&backing[..pixels.len()]);
                continue;
            }
            // The colours of a band multiplied over a fill may be one step off.
            let near =
                |px: Pixel| blend.bg != WHITE && (0..3).all(|i| px[i].abs_diff(blend.bg[i]) <= 1);
            let fill = span
                .fill
                .filter(|f| f.bg != f.ink)
                .map(|f| &*fills.entry(f).or_insert_with(|| Ramp::fill(f)));
            let ink = painted.then(|| &*ramps.entry(blend).or_insert_with(|| Ramp::new(blend)));
            // Text bounds can reach a shaded cell border. Keep the stroke's
            // own coverage ramp even when a glyph overlaps its box.
            let stroke = span
                .rule
                .filter(|r| r.bg != r.ink)
                .map(|r| &*strokes.entry(r).or_insert_with(|| Ramp::new(r)));
            for px in pixels {
                if *px == bg || near(*px) {
                    *px = mapped_bg;
                    continue;
                }
                // The box of a text can reach over the edge of the fill it is on. What shows
                // there is the edge, also when the text has the colour that is beneath.
                if let Some(under) = span.fill.filter(|_| span.edge) {
                    if *px == opaque(under.bg) {
                        *px = opaque(under.paper);
                        continue;
                    }
                    if let Some(mapped) = fill.and_then(|r| r.map(*px)) {
                        *px = mapped;
                        continue;
                    }
                }
                if painted && *px == opaque(blend.ink) {
                    *px = opaque(blend.text);
                    continue;
                }
                if let Some(rule) = span.rule.filter(|r| *px == opaque(r.ink)) {
                    *px = opaque(rule.text);
                    continue;
                }
                if *px == white {
                    *px = paper;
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
                let (below, ground) = span.fill.map_or((WHITE, p.page), |f| (f.bg, f.paper));
                let (base, mapped) = if relative(rgb, below) < relative(rgb, blend.bg) {
                    (below, ground)
                } else {
                    (blend.bg, blend.paper)
                };
                *px = *inks
                    .entry((rgb, base, mapped))
                    .or_insert_with(|| unknown_ink(p, rgb, base, mapped));
            }
        }
    }
    if outlined {
        outlines(
            &layers,
            &owners,
            original,
            output,
            (w, scale),
            opaque(p.edge),
        );
    }
    for image in images {
        image_edges(
            original.as_chunks::<4>().0,
            output.as_chunks_mut::<4>().0,
            w,
            image,
        );
    }
}

/// Draws a line inside the edge of the fills that need one, but not between two of the same
/// colour, not around what lies on them, and not over their own border or letters.
fn outlines(
    layers: &[Layer],
    owners: &[u16],
    original: &[u8],
    output: &mut [u8],
    (w, scale): (usize, f32),
    edge: Pixel,
) {
    let wide = if scale >= 1.5 { 2 } else { 1 };
    let original = original.as_chunks::<4>().0;
    let output = output.as_chunks_mut::<4>().0;
    let h = owners.len() / w;
    for (at, &n) in owners.iter().enumerate() {
        if n == 0 || n == PHOTO || !layers[usize::from(n) - 1].outlined {
            continue;
        }
        let own = &layers[usize::from(n) - 1];
        let rgb = rgb_of(own.paint);
        let (x, y) = (at % w, at / w);
        let outside = |other: usize| {
            let m = owners[other];
            if m <= n {
                return m == 0 || rgb_of(layers[usize::from(m) - 1].paint) != rgb;
            }
            // Painted later: on this one, or only beside it. Of two with a line, one draws it.
            let (x, y) = ((other % w) as f32 + 0.5, (other / w) as f32 + 0.5);
            let [left, top, right, bottom] = own.edges;
            let beside = x < left || right <= x || y < top || bottom <= y;
            if m == PHOTO {
                return beside;
            }
            let next = &layers[usize::from(m) - 1];
            beside && !next.outlined && rgb_of(next.paint) != rgb
        };
        // The way to each side, and how many pixels there are.
        let ways = [
            (-1, x),
            (1, w - 1 - x),
            (-(w as isize), y),
            (w as isize, h - 1 - y),
        ];
        let needed = ways.into_iter().any(|(step, room)| {
            let towards = |d: usize| at.wrapping_add_signed(step * d as isize);
            let Some(d) = (1..=wide.min(room)).find(|&d| outside(towards(d))) else {
                return false;
            };
            let beyond = original[towards(d)];
            (0..d).all(|d| shows(original[towards(d)], rgb, beyond))
        });
        if needed {
            output[at] = edge;
        }
    }
}

/// A fill shows in this pixel, alone or together with what is beyond its edge. Its border and
/// letters on it have other colours.
fn shows(px: Pixel, fill: Rgb, beyond: Pixel) -> bool {
    let k = (0..3).max_by_key(|&i| fill[i].abs_diff(beyond[i])).unwrap();
    let whole = f32::from(fill[k]) - f32::from(beyond[k]);
    let share = if whole == 0. {
        1.
    } else {
        (f32::from(px[k]) - f32::from(beyond[k])) / whole
    };
    share >= 0.3
        && (0..3).all(|i| {
            let (from, to) = (f32::from(beyond[i]), f32::from(fill[i]));
            (from + (to - from) * share.min(1.) - f32::from(px[i])).abs() <= 4.
        })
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
    fn a_page_with_a_light_colour_of_its_own_turns_dark() {
        use pdf_writer::{Name, Pdf, Rect, Ref};
        use wathaeq_core::Limits;
        let cream = [250, 243, 224];
        let number = |c: [u8; 3]| c.map(|v| format!("{:.4}", f32::from(v) / 255.)).join(" ");
        for (fill, high) in [
            (cream, 200),
            ([255, 240, 120], 200),
            ([140, 200, 230], 200),
            // A band across the page.
            ([140, 200, 230], 90),
        ] {
            // Also text that can hardly be read on it, white text on cream for example.
            for ink in [
                [0; 3],
                [140, 26, 26],
                [13, 60, 120],
                // A link.
                [26, 77, 217],
                [255; 3],
                [235, 225, 205],
            ] {
                let mut pdf = Pdf::new();
                let [root, pages, page, stream, font] = [1, 2, 3, 4, 5].map(Ref::new);
                pdf.catalog(root).pages(pages);
                pdf.pages(pages).kids([page]).count(1);
                pdf.page(page)
                    .parent(pages)
                    .media_box(Rect::new(0., 0., 200., 200.))
                    .contents(stream)
                    .resources()
                    .fonts()
                    .pair(Name(b"F1"), font);
                pdf.type1_font(font).base_font(Name(b"Helvetica-Bold"));
                let content = format!(
                    "{} rg 0 {} 200 {high} re f {} rg BT /F1 40 Tf 20 135 Td (HILL) Tj ET",
                    number(fill),
                    200 - high,
                    number(ink)
                );
                pdf.stream(stream, content.as_bytes());
                let doc = Document::open(pdf.finish(), Limits::standalone()).unwrap();
                let stop = AtomicBool::new(false);
                let cache = RenderCache::new();
                let white = render_screen_with_cache(&doc, 0, 1., 0, &stop, &cache).unwrap();
                let source = white.rgba().as_chunks::<4>().0;
                for mode in 1..=3 {
                    let mut key = RenderKey::new(0, 1., false, Default::default());
                    key.paper = mode;
                    let mut mapped = super::super::Pixels::clone_from_slice(white.rgba(), 200, 200);
                    apply(&doc, key, white.rgba(), &mut mapped, &stop);
                    let output = mapped.as_bytes().as_chunks::<4>().0;
                    let page = theme(mode).unwrap().page;
                    let [r, g, b, _] = output[5 * 200 + 100];
                    let ground = [r, g, b];
                    assert!(contrast(ground, page) < 1.5, "{fill:?}: {ground:?}");
                    let mut letters = 0;
                    for (_, to) in source[..80 * 200]
                        .iter()
                        .zip(output)
                        .filter(|(s, _)| **s == opaque(ink))
                    {
                        letters += 1;
                        let to = [to[0], to[1], to[2]];
                        assert!(contrast(to, ground) >= 4.5, "{ink:?} on {fill:?}: {to:?}");
                        let blue = ink[2] > ink[0] && to[2] < to[0] + 20;
                        assert!(!blue, "{ink:?} on {fill:?}: {to:?}");
                    }
                    assert!(letters > 100, "{ink:?} on {fill:?}: {letters}");
                }
            }
        }
    }

    #[test]
    fn a_dark_header_keeps_its_colour_and_its_light_text() {
        use pdf_writer::{Name, Pdf, Rect, Ref};
        use wathaeq_core::Limits;
        let teal = [13, 92, 102];
        // The colour of the fill and of the text on it, and whether the fill stays.
        let cases = [
            (teal, [255; 3], true),
            (teal, [204, 230, 230], true),
            (teal, [0; 3], true),
            ([153, 26, 26], [255; 3], true),
            ([255, 230, 51], [13, 26, 77], false),
            ([102, 217, 153], [255; 3], false),
        ];
        let number = |c: [u8; 3]| c.map(|v| format!("{:.4}", f32::from(v) / 255.)).join(" ");
        for (fill, ink, stays) in cases {
            let mut pdf = Pdf::new();
            let [root, pages, page, stream, font] = [1, 2, 3, 4, 5].map(Ref::new);
            pdf.catalog(root).pages(pages);
            pdf.pages(pages).kids([page]).count(1);
            pdf.page(page)
                .parent(pages)
                .media_box(Rect::new(0., 0., 200., 200.))
                .contents(stream)
                .resources()
                .fonts()
                .pair(Name(b"F1"), font);
            pdf.type1_font(font).base_font(Name(b"Helvetica-Bold"));
            let content = format!(
                "{} rg 0 120 200 60 re f {} rg BT /F1 40 Tf 20 135 Td (HILL) Tj ET",
                number(fill),
                number(ink)
            );
            pdf.stream(stream, content.as_bytes());
            let doc = Document::open(pdf.finish(), Limits::standalone()).unwrap();
            let stop = AtomicBool::new(false);
            let cache = RenderCache::new();
            let white = render_screen_with_cache(&doc, 0, 1., 0, &stop, &cache).unwrap();
            let source = white.rgba().as_chunks::<4>().0;
            for mode in 1..=3 {
                let mut key = RenderKey::new(0, 1., false, Default::default());
                key.paper = mode;
                let mut mapped = super::super::Pixels::clone_from_slice(white.rgba(), 200, 200);
                apply(&doc, key, white.rgba(), &mut mapped, &stop);
                let output = mapped.as_bytes().as_chunks::<4>().0;
                let page = theme(mode).unwrap().page;
                assert_eq!(output[190 * 200 + 100], opaque(page));
                let ground = output[30 * 200 + 5];
                assert_eq!(ground == opaque(fill), stays, "{fill:?}");
                let ground = [ground[0], ground[1], ground[2]];
                let mut letters = 0;
                for (from, to) in source.iter().zip(output) {
                    if *from == opaque(ink) && from != &[255; 4]
                        || ink == [255; 3] && *from == [255; 4] && *to != opaque(page)
                    {
                        letters += 1;
                        let to = [to[0], to[1], to[2]];
                        assert!(contrast(to, ground) >= 4.5, "{ink:?} on {fill:?}: {to:?}");
                    }
                }
                assert!(letters > 100, "{ink:?} on {fill:?}: {letters}");
            }
        }
    }

    /// A page of 200 x 200 points: as it is, and in each dark colour.
    fn shown(content: &str) -> (Vec<Pixel>, Vec<(Paper, Vec<Pixel>)>) {
        use pdf_writer::{types::BlendMode, Name, Pdf, Rect, Ref};
        use wathaeq_core::Limits;
        let mut pdf = Pdf::new();
        let [root, pages, page, stream, font, over, photo] = [1, 2, 3, 4, 5, 6, 7].map(Ref::new);
        pdf.catalog(root).pages(pages);
        pdf.pages(pages).kids([page]).count(1);
        {
            let mut page = pdf.page(page);
            page.parent(pages)
                .media_box(Rect::new(0., 0., 200., 200.))
                .contents(stream);
            let mut resources = page.resources();
            resources.fonts().pair(Name(b"F1"), font);
            resources.ext_g_states().pair(Name(b"Over"), over);
            resources.x_objects().pair(Name(b"Photo"), photo);
        }
        let pixels: Vec<u8> = (0..300).map(|i| (i * 83 % 251) as u8).collect();
        pdf.image_xobject(photo, &pixels)
            .width(10)
            .height(10)
            .bits_per_component(8)
            .color_space()
            .device_rgb();
        pdf.type1_font(font).base_font(Name(b"Helvetica-Bold"));
        pdf.ext_graphics(over).blend_mode(BlendMode::Multiply);
        pdf.stream(stream, content.as_bytes());
        let doc = Document::open(pdf.finish(), Limits::standalone()).unwrap();
        let stop = AtomicBool::new(false);
        let white = render_screen_with_cache(&doc, 0, 1., 0, &stop, &RenderCache::new()).unwrap();
        let dark = (1..=3).map(|mode| {
            let mut key = RenderKey::new(0, 1., false, Default::default());
            key.paper = mode;
            let mut mapped = super::super::Pixels::clone_from_slice(white.rgba(), 200, 200);
            apply(&doc, key, white.rgba(), &mut mapped, &stop);
            let pixels = mapped.as_bytes().as_chunks::<4>().0.to_vec();
            (theme(mode).unwrap(), pixels)
        });
        let dark = dark.collect();
        (white.rgba().as_chunks::<4>().0.to_vec(), dark)
    }

    /// The pixel at this row and column.
    fn at(pixels: &[Pixel], row: usize, column: usize) -> Rgb {
        let [r, g, b, _] = pixels[row * 200 + column];
        [r, g, b]
    }

    const TEAL: &str = "0.0510 0.3608 0.4000 rg";
    const ROUNDED: &str = "30 125 m 170 125 l 185 125 185 140 185 150 c 185 165 180 175 170 175 c \
                           30 175 l 15 175 15 160 15 150 c 15 140 15 125 30 125 c f";
    const HILL: &str = "BT /F1 40 Tf 20 135 Td (HILL) Tj ET";

    #[test]
    fn rounded_shapes_keep_their_text_and_light_ones_turn_dark() {
        let card = "0.9 0.92 0.94 rg 5 100 190 95 re f";
        let cream = "0.98 0.95 0.88 rg 0 0 200 200 re f";
        for (page, shape, ink) in [
            (card, TEAL, "1 1 1 rg"),
            (cream, TEAL, "1 1 1 rg"),
            (cream, "1 1 1 rg", "0 0 0 rg"),
        ] {
            let (source, dark) = shown(&format!("{page} {shape} {ROUNDED} {ink} {HILL}"));
            let full = if ink == "1 1 1 rg" { [255; 3] } else { [0; 3] };
            for (p, output) in dark {
                let ground = at(&output, 50, 160);
                if shape != TEAL {
                    assert!(contrast(ground, p.page) < 1.5, "{ground:?}");
                }
                let mut letters = 0;
                for row in 40..62 {
                    for column in 22..108 {
                        if at(&source, row, column) == full {
                            letters += 1;
                            let to = at(&output, row, column);
                            assert!(contrast(to, ground) >= 4.5, "{page} {shape}: {to:?}");
                        }
                    }
                }
                assert!(letters > 100, "{letters}");
                // Beside the shape, at its corner.
                let corner = at(&output, 26, 17);
                assert!(contrast(corner, p.page) < 1.5, "{corner:?}");
            }
        }
    }

    #[test]
    fn black_fills_can_be_seen_and_black_bands_stay() {
        for (p, output) in shown("0 0 0 rg 20 20 60 60 re f").1 {
            assert!(contrast(at(&output, 150, 50), p.page) >= 3.);
        }
        let band = format!("0 0 0 rg 0 120 200 60 re f 1 1 1 rg {HILL}");
        for (p, output) in shown(&band).1 {
            assert_eq!(at(&output, 30, 5), [0; 3]);
            assert_eq!(at(&output, 190, 100), p.page);
        }
        // Only what the frame leaves of it is black.
        for (p, output) in shown("q 50 50 40 40 re W n 0 0 0 rg 0 0 200 200 re f Q").1 {
            assert!(contrast(at(&output, 130, 70), p.page) >= 3.);
            assert_eq!(at(&output, 10, 10), p.page);
        }
    }

    #[test]
    fn the_line_around_a_fill_is_at_its_edge() {
        // The edges lie between two pixels, and the page has other things only far from them.
        let fill = format!("{TEAL} 10 120.6 180 69.7 re f 1 1 1 rg {HILL}");
        for (p, output) in shown(&fill).1 {
            let lines = (0..200).filter(|&row| at(&output, row, 185) == p.edge);
            assert_eq!(lines.collect::<Vec<_>>(), [10, 78]);
        }
    }

    #[test]
    fn the_edge_of_a_fill_does_not_turn_light() {
        // The box of a white text ends on the edge of its fill.
        let label = format!("{TEAL} 10 120.6 98.4 69.7 re f 1 1 1 rg {HILL}");
        // Two cells of a table that meet in the middle of a pixel, and a white row below them.
        let cells = format!(
            "{TEAL} 10 120.6 80.4 59.7 re f 90.4 120.6 79.6 59.7 re f \
             1 1 1 rg BT /F1 12 Tf 20 145 Td (HILL) Tj ET 10 60 160 60.6 re f"
        );
        for (content, columns) in [(label, 108..114), (cells, 80..100)] {
            for (p, output) in shown(&content).1 {
                let light = |rgb: Rgb| contrast(rgb, p.page) > contrast(p.edge, p.page) + 0.05;
                for row in 0..200 {
                    for column in columns.clone() {
                        let rgb = at(&output, row, column);
                        assert!(!light(rgb), "{row} {column}: {rgb:?}");
                    }
                }
                // The line goes all around, also where another fill comes after.
                let lines = (0..200).filter(|&row| at(&output, row, columns.start - 2) == p.edge);
                assert_eq!(lines.count(), 2);
            }
        }
    }

    const NAVY: &str = "0.08 0.2 0.42 rg";

    #[test]
    fn light_things_on_a_dark_panel_can_be_seen() {
        for (panel, thing) in [
            (NAVY, "1 1 1 rg"),
            (TEAL, "1 0.9 0.2 rg"),
            (NAVY, "0.78 0.78 0.78 rg"),
            // Less than 3 to 1 in the file.
            (TEAL, "0.95 0.35 0.3 rg"),
        ] {
            for shape in [
                "120 65 60 60 re f",
                // The same in two parts, and one with round corners.
                "120 65 60 60 re f 130 75 40 40 re f",
                "130 65 m 170 65 l 180 65 180 75 180 80 c 180 125 l 120 125 l 120 80 l \
                 120 75 120 65 130 65 c f",
            ] {
                let page = format!("{panel} 0 60 200 140 re f 1 1 1 rg {HILL} {thing} {shape}");
                let (source, dark) = shown(&page);
                let real = contrast(at(&source, 105, 150), at(&source, 80, 60));
                for (_, output) in dark {
                    let ground = at(&output, 80, 60);
                    assert_eq!(ground, at(&source, 80, 60));
                    for (row, column) in [(105, 150), (78, 150), (130, 174)] {
                        let rgb = at(&output, row, column);
                        let seen = contrast(rgb, ground);
                        assert!(seen >= real.min(3.) - 0.01, "{thing}: {rgb:?} {seen}");
                    }
                }
            }
        }
    }

    #[test]
    fn colours_on_a_dark_panel_without_text_can_be_seen() {
        for (panel, thing) in [
            (NAVY, "0.24 0.63 0.35 rg"),
            (NAVY, "0.27 0.51 0.86 rg"),
            (NAVY, "0.59 0.59 0.59 rg"),
            ("0 0 0 rg", "0.43 0.43 0.43 rg"),
        ] {
            let page = format!("{panel} 0 60 200 140 re f {thing} 120 65 60 60 re f");
            let (source, dark) = shown(&page);
            let real = contrast(at(&source, 105, 150), at(&source, 80, 60));
            for (_, output) in dark {
                let (thing_now, ground) = (at(&output, 105, 150), at(&output, 80, 60));
                let seen = contrast(thing_now, ground);
                assert!(seen >= real.min(3.) - 0.01, "{thing}: {ground:?} {seen}");
            }
        }
    }

    #[test]
    fn a_form_box_drawn_as_black_with_white_inside_stays_dark() {
        let page = "0 0 0 rg 20 100 120 60 re f 1 1 1 rg 22 102 116 56 re f";
        for (p, output) in shown(page).1 {
            assert!(contrast(at(&output, 70, 100), p.page) < 1.5);
            // Its border can be seen.
            assert!(contrast(at(&output, 70, 20), p.page) >= 2.9);
        }
    }

    #[test]
    fn light_things_in_one_colour_look_the_same_on_a_dark_panel() {
        // A white bar with a label on it, and white in the legend.
        let page = format!(
            "{NAVY} 0 5 200 150 re f 1 1 1 rg 20 30 20 20 re f 25 60 150 80 re f \
             0 0 0 rg BT /F1 40 Tf 30 80 Td (HILL) Tj ET \
             1 1 1 rg BT /F1 20 Tf 60 30 Td (HILL) Tj ET"
        );
        let (source, dark) = shown(&page);
        assert_eq!(
            [(65, 100), (160, 30)].map(|(r, c)| at(&source, r, c)),
            [WHITE; 2]
        );
        for (_, output) in dark {
            assert_eq!(at(&output, 65, 100), at(&output, 160, 30));
        }
    }

    #[test]
    fn a_white_band_on_a_dark_header_has_a_line() {
        let page = format!(
            "{NAVY} 0 100 200 100 re f 1 1 1 rg 0 110 200 50 re f \
             BT /F1 20 Tf 60 172 Td (HILL) Tj ET 0 0 0 rg BT /F1 20 Tf 60 125 Td (HILL) Tj ET"
        );
        for (p, output) in shown(&page).1 {
            assert_eq!(at(&output, 89, 20), p.edge);
            assert!(contrast(at(&output, 60, 20), p.page) < 1.5);
        }
    }

    #[test]
    fn a_card_with_text_on_a_dark_panel_turns_dark_and_has_a_line() {
        let page = format!(
            "{NAVY} 0 60 200 140 re f 1 1 1 rg {HILL} 110 65 80 60 re f \
             0 0 0 rg BT /F1 20 Tf 125 85 Td (HILL) Tj ET"
        );
        let (source, dark) = shown(&page);
        for (p, output) in dark {
            assert!(contrast(at(&output, 80, 115), p.page) < 1.5);
            // Its four edges.
            for (row, column) in [(100, 110), (100, 189), (75, 150), (134, 150)] {
                assert_eq!(at(&output, row, column), p.edge, "{row} {column}");
            }
            let mut letters = 0;
            for row in 90..116 {
                for column in 120..180 {
                    if at(&source, row, column) == [0; 3] {
                        letters += 1;
                        assert!(contrast(at(&output, row, column), p.page) >= 4.5);
                    }
                }
            }
            assert!(letters > 50, "{letters}");
        }
    }

    #[test]
    fn the_line_leaves_photos_borders_and_letters_alone() {
        // The photo lies over the right edge of the box.
        let page =
            format!("{TEAL} 10 100 130 80 re f 1 1 1 rg {HILL} q 40 0 0 40 120 110 cm /Photo Do Q");
        let (source, dark) = shown(&page);
        for (p, output) in dark {
            for row in 50..90 {
                for column in 120..160 {
                    let [now, real] = [&output, &source].map(|all| at(all, row, column));
                    assert_eq!(now, real, "{row} {column}");
                }
            }
            // The rest of that edge has its line.
            assert_eq!(at(&output, 30, 139), p.edge);
        }
        // A yellow border, half of it on the box, and a letter that reaches the lower edge.
        let page = format!(
            "{TEAL} 10 100 130 80 re f 1 0.9 0.2 RG 4 w 10 100 130 80 re S \
             1 1 1 rg BT /F1 40 Tf 40 98 Td (HILL) Tj ET"
        );
        for (p, output) in shown(&page).1 {
            for row in 20..100 {
                assert_ne!(at(&output, row, 139), p.edge, "{row}");
                assert_ne!(at(&output, row, 137), p.edge, "{row}");
            }
        }
        let page = format!("{TEAL} 10 100 130 80 re f 1 1 1 rg {HILL} 40 90 20 40 re f");
        let (source, dark) = shown(&page);
        assert_eq!(at(&source, 99, 50), WHITE);
        for (p, output) in dark {
            assert_ne!(at(&output, 99, 50), p.edge);
            assert_eq!(at(&output, 99, 100), p.edge);
        }
    }

    #[test]
    fn only_what_is_harder_to_see_than_in_the_file_gets_a_line() {
        // Orange has 2.8 to 1 on white paper, and navy has 12 to 1.
        for (fill, line) in [("0.9 0.5 0.12 rg", false), (NAVY, true)] {
            let page = format!("{fill} 10 100 130 80 re f 160 100 30 80 re f 1 1 1 rg {HILL}");
            for (p, output) in shown(&page).1 {
                for column in [10, 139, 160, 189] {
                    let has = at(&output, 60, column) == p.edge;
                    assert_eq!(has, line, "{fill} {column}");
                }
            }
        }
    }

    #[test]
    fn the_dark_header_of_a_table_is_no_barcode() {
        // Twelve cells in a row, the first one narrow, and then their words.
        let mut table = format!("{TEAL} 10 150 3 30 re f ");
        let mut words = String::from("1 1 1 rg ");
        for i in 0..12 {
            table += &format!("{} 150 13 30 re f ", 15 + 15 * i);
            words += &format!("BT /F1 9 Tf {} 160 Td (H) Tj ET ", 18 + 15 * i);
        }
        for (p, output) in shown(&(table + &words)).1 {
            // The paper around it is dark.
            for (row, column) in [(16, 100), (54, 100), (35, 6)] {
                assert_eq!(at(&output, row, column), p.page, "{row} {column}");
            }
        }
    }

    #[test]
    fn one_colour_stays_one_colour() {
        // A bar with a label on it, and the same colour in the legend.
        for (fill, blue) in [
            ("0.08 0.2 0.5 rg", true),
            ("0.3 0.55 0.95 rg", true),
            ("0.95 0.35 0.3 rg", false),
        ] {
            let page = format!("{fill} 20 100 160 90 re f 20 20 30 30 re f 1 1 1 rg {HILL}");
            let (source, dark) = shown(&page);
            let own = at(&source, 165, 35);
            for (p, output) in dark {
                let [bar, swatch] = [(15, 100), (165, 35)].map(|(r, c)| at(&output, r, c));
                assert_eq!(bar, swatch, "{fill}");
                assert!(contrast(WHITE, bar) >= 4.5, "{bar:?}");
                assert!((0..3).all(|i| bar[i] <= own[i]), "{own:?} {bar:?}");
                if blue {
                    assert!(bar[2] > bar[1] && bar[1] > bar[0], "{bar:?}");
                } else {
                    assert!(bar[0] > 2 * bar[1], "{bar:?}");
                }
                // The edge can be seen even where the fill cannot.
                assert!(contrast(at(&output, 165, 20), p.page) >= 2.9, "{fill}");
            }
        }
    }

    #[test]
    fn a_highlight_on_a_cream_page_keeps_it_dark() {
        let page = format!(
            "0.98 0.95 0.88 rg 0 0 200 200 re f 0 0 0 rg {HILL} \
             /Over gs 1 0.89 0.4 rg 15 130 100 40 re f"
        );
        for (p, output) in shown(&page).1 {
            assert!(contrast(at(&output, 190, 100), p.page) < 1.5);
            let band = at(&output, 32, 110);
            assert!(contrast(band, p.page) >= 3., "{band:?}");
        }
    }

    #[test]
    fn codes_keep_their_real_colours_and_surround() {
        // The marks of a QR code of 21 modules, and something between them.
        let dark = |x: i32, y: i32| {
            let mark = |left: i32, top: i32| {
                let (x, y) = (x - left, y - top);
                ((-1..8).contains(&x) && (-1..8).contains(&y)).then(|| {
                    let ring = (0..7).contains(&x) && (0..7).contains(&y);
                    let edge = x == 0 || x == 6 || y == 0 || y == 6;
                    ring && (edge || (2..5).contains(&x) && (2..5).contains(&y))
                })
            };
            let marks = mark(0, 0).or(mark(14, 0)).or(mark(0, 14));
            marks.unwrap_or((x * 7 + y * 5 + x * y) % 3 == 0)
        };
        let cream = "0.98 0.95 0.88 rg 0 0 200 200 re f 0 0 0 rg";
        let mut boxes = String::new();
        for y in 0..21 {
            for x in 0..21 {
                if dark(x, y) {
                    boxes += &format!("{} {} 3 3 re ", 60 + 3 * x, 137 - 3 * y);
                }
            }
        }
        let each = boxes.replace("re ", "re f ");
        let bars: String = (0..16)
            .map(|i| format!("{} 80 {} 50 re f ", 40 + 6 * i, 1 + i % 3))
            .collect();
        for (code, inside) in [
            (each, [(62, 62), (70, 90), (110, 100), (55, 80), (130, 110)]),
            (
                format!("{boxes} f"),
                [(62, 62), (70, 90), (110, 100), (55, 80), (130, 110)],
            ),
            (bars, [(75, 40), (100, 47), (110, 70), (90, 32), (119, 100)]),
        ] {
            let (source, dark) = shown(&format!("{cream} {code}"));
            for (p, output) in dark {
                for (row, column) in inside {
                    let real = at(&source, row, column);
                    assert_eq!(at(&output, row, column), real, "{row} {column}");
                }
                assert!(contrast(at(&output, 5, 5), p.page) < 1.5);
                assert!(contrast(at(&output, 190, 150), p.page) < 1.5);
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
