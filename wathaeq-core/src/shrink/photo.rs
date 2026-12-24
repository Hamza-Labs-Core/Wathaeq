// SPDX-License-Identifier: MPL-2.0
//! Photos in no more detail than the page needs. Only pictures that are surely photos or scans in
//! gray or colour are changed. Line art, masks, and anything unusual stay exactly as they are.

use super::looked_at;
use crate::document::Document;
use crate::error::{Error, Result};
use crate::image_io::{encode_gray_jpeg, encode_jpeg};
use crate::writer::{PdfBuilder, PdfVal};
use hayro_interpret::font::{Glyph, GlyphRun};
use hayro_interpret::kurbo::{Affine, BezPath, Point, Rect};
use hayro_interpret::pattern::Pattern;
use hayro_interpret::{
    interpret_page, BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageData,
    ImageDrawProps, InterpreterCache, InterpreterSettings, Paint, SoftMask,
};
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};

/// Pixels to an inch of paper in the copy.
const DPI: f64 = 150.0;
/// Pictures with less than this many times as many pixels in a row keep them.
const ENOUGH: f64 = 1.5;
/// Hard to tell from the original, at a fraction of its size.
const QUALITY: u8 = 75;
/// Pictures of fewer bytes are left alone.
const LEAST: usize = 10_000;

/// How a picture is kept in the file.
#[derive(Clone)]
pub(super) struct Kept {
    val: PdfVal,
    /// It was a photo with losses before.
    lossy: bool,
}

/// How large a picture is shown, in points.
type Size = (f64, f64);

/// A written file and what it was written from.
pub(super) struct File<'a> {
    pub doc: &'a Document,
    pub builder: &'a PdfBuilder,
    /// The number in `builder` for each number in the written file.
    pub numbers: &'a HashMap<u32, u32>,
}

/// The entry that keeps something from being seen on the screen.
fn hiding(val: &PdfVal) -> Option<&'static [u8]> {
    let is = |key: &[u8], names: &[&[u8]]| match val.dict_get(key) {
        Some(PdfVal::Name(name)) => names.contains(&name.as_slice()),
        _ => false,
    };
    // With every layer on, this shows its content only when layers are off.
    if is(b"Type", &[b"OCMD"]) && is(b"P", &[b"AllOff", b"AnyOff"]) {
        return Some(b"P");
    }
    let hidden = match val.dict_get(b"F")? {
        PdfVal::Ref(..) => true,
        // Hidden, or only for printing.
        flags => flags.as_i64().is_some_and(|flags| flags & (2 | 32) != 0),
    };
    let is_note = val.dict_get(b"Rect").is_some() && val.dict_get(b"Subtype").is_some();
    (hidden && is_note).then_some(b"F".as_slice())
}

fn has_hidden(val: &PdfVal, depth: usize) -> bool {
    let inside = |val: &PdfVal| depth < 8 && has_hidden(val, depth + 1);
    hiding(val).is_some()
        || match val {
            PdfVal::Array(items) => items.iter().any(inside),
            val => {
                let mut entries = val.dict_entries().into_iter().flatten();
                entries.any(|(_, val)| inside(val))
            }
        }
}

fn reveal(val: &mut PdfVal, depth: usize) {
    if let Some(key) = hiding(val) {
        val.dict_remove(key);
    }
    if depth == 8 {
        return;
    }
    match val {
        PdfVal::Array(items) => items.iter_mut().for_each(|val| reveal(val, depth + 1)),
        val => {
            let entries = val.dict_entries_mut().into_iter().flatten();
            entries.for_each(|(_, val)| reveal(val, depth + 1));
        }
    }
}

/// Turn on layers that are off, and stamps that are only printed: a photo can be larger there than
/// where it is seen. Returns what was there, to be put back.
pub(super) fn show_hidden(builder: &mut PdfBuilder) -> Vec<(u32, PdfVal)> {
    let catalog = builder.catalog_id();
    let layers = b"OCProperties";
    let hidden: Vec<(u32, PdfVal)> = builder
        .objects()
        .iter()
        .filter(|(id, val)| **id == catalog && val.dict_get(layers).is_some() || has_hidden(val, 0))
        .map(|(id, val)| (*id, val.clone()))
        .collect();
    for (id, _) in &hidden {
        if let Some(val) = builder.get_object_mut(*id) {
            reveal(val, 0);
            if *id == catalog {
                val.dict_remove(layers);
            }
        }
    }
    hidden
}

/// The pictures that may get smaller, by their number in the written file.
fn which(file: &File<'_>) -> HashMap<u32, Kept> {
    let builder = file.builder;
    let mut masks = HashSet::new();
    for val in builder.objects().values() {
        // Plain colours mean something else on these pages, or are changed when they are drawn.
        if changes_colours(builder, val, 0) {
            return HashMap::new();
        }
        for name in [b"SMask".as_slice(), b"Mask", b"Alternates"] {
            if let Some(mut other) = val.dict_get(name) {
                if let Some(id) = other.as_ref_num() {
                    masks.insert(id);
                    other = builder.get_object(id).unwrap_or(other);
                }
                let mut refs = Vec::new();
                if name == b"Alternates" {
                    other.collect_refs(&mut refs);
                }
                masks.extend(refs);
            }
        }
    }
    file.numbers
        .iter()
        .filter(|(_, id)| !masks.contains(*id))
        .filter_map(|(new, id)| Some((*new, fitting(builder, builder.get_object(*id)?)?)))
        .collect()
}

fn changes_colours(builder: &PdfBuilder, val: &PdfVal, depth: usize) -> bool {
    let inside = |val: &PdfVal| depth < 8 && changes_colours(builder, val, depth + 1);
    let is_function = |val: &PdfVal| {
        let val = val
            .as_ref_num()
            .and_then(|id| builder.get_object(id))
            .unwrap_or(val);
        matches!(val, PdfVal::Array(_)) || val.dict_get(b"FunctionType").is_some()
    };
    match val {
        PdfVal::Dict(entries) | PdfVal::Stream { dict: entries, .. } => {
            entries.iter().any(|(key, val)| match key.as_slice() {
                b"DefaultRGB" | b"DefaultGray" => true,
                b"TR" | b"TR2" => is_function(val) || inside(val),
                _ => inside(val),
            })
        }
        PdfVal::Array(items) => items.iter().any(inside),
        _ => false,
    }
}

fn fitting(builder: &PdfBuilder, val: &PdfVal) -> Option<Kept> {
    let PdfVal::Stream { data, .. } = val else {
        return None;
    };
    let get = |name: &[u8]| {
        let val = val.dict_get(name)?;
        let val = match val.as_ref_num() {
            Some(id) => builder.get_object(id)?,
            None => val,
        };
        (*val != PdfVal::Null).then_some(val)
    };
    let has = |name: &[u8]| val.dict_get(name).is_some_and(|v| *v != PdfVal::Null);
    if data.len() < LEAST
        || get(b"Subtype") != Some(&PdfVal::name(b"Image"))
        || matches!(get(b"ImageMask"), Some(PdfVal::Bool(true)))
        // Pixels of one colour are left out, or the colours were mixed with a matte.
        || matches!(get(b"Mask"), Some(PdfVal::Array(_)))
        || get(b"SMask").is_some_and(|mask| mask.dict_get(b"Matte").is_some())
        || [b"F".as_slice(), b"SMaskInData", b"Alternates"].into_iter().any(has)
    {
        return None;
    }
    let filters = match get(b"Filter") {
        None => Vec::new(),
        Some(PdfVal::Array(all)) => all.clone(),
        Some(one) => vec![one.clone()],
    };
    let mut lossy = false;
    let mut brings_colours = false;
    for filter in &filters {
        let PdfVal::Name(name) = filter else {
            return None;
        };
        match name.as_slice() {
            b"DCTDecode" | b"DCT" => lossy = true,
            b"JPXDecode" => (lossy, brings_colours) = (true, true),
            b"FlateDecode" | b"Fl" | b"LZWDecode" | b"LZW" | b"RunLengthDecode" | b"RL"
            | b"ASCII85Decode" | b"A85" | b"ASCIIHexDecode" | b"AHx" => {}
            _ => return None,
        }
    }
    // Fewer bits are line art, or a drawing with few shades.
    let bits = get(b"BitsPerComponent").and_then(PdfVal::as_i64);
    if !matches!(bits, Some(8 | 16)) && !(lossy && bits.is_none()) {
        return None;
    }
    let plain = |name: &[u8]| {
        matches!(
            name,
            b"DeviceRGB" | b"DeviceGray" | b"RGB" | b"G" | b"CalRGB" | b"CalGray"
        )
    };
    let fine = match get(b"ColorSpace") {
        None => brings_colours,
        Some(PdfVal::Name(name)) => plain(name),
        Some(PdfVal::Array(parts)) => match (parts.first(), parts.get(1)) {
            (Some(PdfVal::Name(name)), Some(PdfVal::Ref(id, _))) if name == b"ICCBased" => builder
                .get_object(*id)
                .and_then(|profile| profile.dict_get(b"N")?.as_i64())
                .is_some_and(|n| n == 1 || n == 3),
            (Some(PdfVal::Name(name)), _) => plain(name),
            _ => false,
        },
        Some(_) => false,
    };
    fine.then(|| Kept {
        val: val.clone(),
        lossy,
    })
}

/// The numbers in the written file of everything a page can use.
fn used_by(file: &File<'_>, page: usize) -> HashSet<u32> {
    let id = (file.doc.raw_pdf().pages().get(page))
        .and_then(|page| file.numbers.get(&page.raw().obj_id()?.obj_number));
    let Some(id) = id else {
        // Any of them.
        return file.numbers.keys().copied().collect();
    };
    let is_page = |id: u32| {
        let kind = file
            .builder
            .get_object(id)
            .and_then(|val| val.dict_get(b"Type"));
        matches!(kind, Some(PdfVal::Name(name)) if name == b"Page" || name == b"Pages")
    };
    let mut used = HashSet::from([*id]);
    let mut next = vec![*id];
    // Pages can take their pictures from the groups they are in.
    let mut group = file.builder.get_object(*id);
    for _ in 0..64 {
        let parent = group.and_then(|val| val.dict_get(b"Parent")?.as_ref_num());
        group = parent.and_then(|id| file.builder.get_object(id));
        if let Some(shared) = group.and_then(|val| val.dict_get(b"Resources")) {
            shared.collect_refs(&mut next);
        }
    }
    used.extend(&next);
    while let Some(id) = next.pop() {
        let mut refs = Vec::new();
        if let Some(val) = file.builder.get_object(id) {
            val.collect_refs(&mut refs);
        }
        for id in refs {
            if !is_page(id) && used.insert(id) {
                next.push(id);
            }
        }
    }
    let numbers = file.numbers.iter();
    numbers
        .filter(|(_, id)| used.contains(*id))
        .map(|(new, _)| *new)
        .collect()
}

/// The pictures of the file that a photo of the size they are shown at makes clearly smaller.
pub(super) fn smaller(
    file: &File<'_>,
    cancel: &AtomicBool,
    show: &mut dyn FnMut(f32),
) -> Result<HashMap<u32, PdfVal>> {
    let doc = file.doc;
    let count = doc.page_count();
    let steps = 2.0 * count.max(1) as f32;
    let fit = &which(file);
    if fit.is_empty() {
        return Ok(HashMap::new());
    }
    let mut sizes = Sizes::default();
    for page in 0..count {
        if let Some(report) = looked_at(doc, page, cancel)? {
            // Damaged, or too large to be read.
            let refused = report.refused_images.iter().map(|id| id.obj_number);
            sizes.unsure.extend(refused);
            sizes.page = page;
            walk(doc, page, &mut sizes);
        } else {
            // How large its pictures are is not known.
            sizes.unsure.extend(used_by(file, page));
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        show((page + 1) as f32 / steps);
    }
    let mut taker = Taker {
        fit,
        sizes: HashMap::new(),
        made: HashMap::new(),
        cancel,
    };
    for page in 0..count {
        taker.sizes = sizes
            .shown
            .iter()
            .filter(|(id, (first, _))| *first == page && fit.contains_key(*id))
            .filter(|(id, _)| !sizes.unsure.contains(*id))
            .map(|(id, (_, size))| (*id, *size))
            .collect();
        if !taker.sizes.is_empty() {
            walk(doc, page, &mut taker);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        show((count + page + 1) as f32 / steps);
    }
    Ok(taker.made)
}

fn walk<'a>(doc: &'a Document, page: usize, device: &mut impl Device<'a>) {
    let Some(page) = doc.raw_pdf().pages().get(page) else {
        return;
    };
    let unit = page.raw().get::<f32>(b"UserUnit").unwrap_or(1.0);
    let unit = f64::from(unit).clamp(1.0, 1000.0);
    let far = 1e7;
    let mut context = Context::new(
        Affine::scale(unit),
        Rect::new(-far, -far, far, far),
        &InterpreterCache::new(),
        page.xref(),
        InterpreterSettings::default(),
    );
    interpret_page(page, &mut context, device);
}

fn id_of(image: &Image<'_, '_>) -> Option<u32> {
    let stream = match image {
        Image::Stencil(s) => s.stream(),
        Image::Raster(r) => r.stream(),
    };
    Some(stream.dict().obj_id()?.obj_number)
}

/// How large each picture is shown at most, and on which page first.
#[derive(Default)]
struct Sizes {
    page: usize,
    shown: HashMap<u32, (usize, Size)>,
    /// Shown inside a pattern, a mask or a letter, at a size that is not known here.
    unsure: HashSet<u32>,
    inside: usize,
}

impl Sizes {
    fn look_into<'a>(&mut self, paint: Option<&Paint<'a>>, mask: Option<&SoftMask<'a>>) {
        // Checked before for how deep these go.
        self.inside += 1;
        if let Some(Paint::Pattern(pattern)) = paint {
            if let Pattern::Tiling(tiles) = &**pattern {
                tiles.interpret(self, Affine::IDENTITY);
            }
        }
        if let Some(mask) = mask {
            mask.interpret(self);
        }
        self.inside -= 1;
    }
}

impl<'a> Device<'a> for Sizes {
    fn draw_path(&mut self, _: &BezPath, props: DrawProps<'a>, _: &DrawMode) {
        self.look_into(Some(&props.paint), props.soft_mask.as_ref());
    }

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        self.inside += 1;
        for glyph in run.glyphs() {
            if let Glyph::Type3(g) = &**glyph {
                g.interpret(self, Affine::IDENTITY, Affine::IDENTITY, &props.paint);
            }
        }
        self.inside -= 1;
        self.look_into(Some(&props.paint), props.soft_mask.as_ref());
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        if let Some(id) = id_of(&image) {
            if self.inside > 0 {
                self.unsure.insert(id);
            }
            let start = props.transform * Point::ZERO;
            let length = |x: f64, y: f64| (props.transform * Point::new(x, y) - start).hypot();
            let (w, h) = (f64::from(image.width()), f64::from(image.height()));
            let (w, h) = (length(w, 0.0), length(0.0, h));
            let (_, most) = self.shown.entry(id).or_insert((self.page, (0.0, 0.0)));
            *most = (most.0.max(w), most.1.max(h));
        }
        self.look_into(None, props.soft_mask.as_ref());
    }

    fn push_clip_path(&mut self, _: &ClipPath) {}

    fn push_transparency_group(
        &mut self,
        _: f32,
        mask: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
        self.look_into(None, mask.as_ref());
    }

    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

/// Makes the photos of one page, one after the other.
struct Taker<'b> {
    fit: &'b HashMap<u32, Kept>,
    sizes: HashMap<u32, Size>,
    made: HashMap<u32, PdfVal>,
    cancel: &'b AtomicBool,
}

impl<'a> Device<'a> for Taker<'_> {
    fn draw_image(&mut self, image: Image<'a, '_>, _: ImageDrawProps<'a>) {
        if self.cancel.load(Ordering::Relaxed) {
            return;
        }
        let (Some(id), Image::Raster(raster)) = (id_of(&image), &image) else {
            return;
        };
        // Each one once, however often it is on the page.
        let (Some(size), Some(kept)) = (self.sizes.remove(&id), self.fit.get(&id)) else {
            return;
        };
        let (w, h) = (image.width(), image.height());
        let mut made = None;
        let read = AssertUnwindSafe(|| {
            raster.with_rgba(
                |data, _| {
                    let photo = match data {
                        ImageData::Luma(d) => Photo::new(d.data, d.width, d.height, 1),
                        ImageData::Rgb(d) => Photo::new(d.data, d.width, d.height, 3),
                    };
                    made = photo
                        .filter(|p| (p.w, p.h) == (w as usize, h as usize))
                        .and_then(|p| taken(&p, size, kept));
                },
                None,
            );
        });
        // One that cannot be read stays, and the others go on.
        if catch_unwind(read).is_err() {
            return;
        }
        if let Some(made) = made {
            self.made.insert(id, made);
        }
    }

    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn draw_glyph_run(&mut self, _: &GlyphRun<'_, 'a>, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

struct Photo {
    pixels: Vec<u8>,
    w: usize,
    h: usize,
    /// Bytes to a pixel.
    n: usize,
}

impl Photo {
    fn new(pixels: Vec<u8>, w: u32, h: u32, n: usize) -> Option<Self> {
        let (w, h) = (w as usize, h as usize);
        let whole = w > 0 && h > 0 && w.checked_mul(h)?.checked_mul(n)? == pixels.len();
        whole.then_some(Self { pixels, w, h, n })
    }

    /// Whether many neighbours are exactly equal, as in a screenshot or a chart. A photo of one
    /// would get smudges around its letters.
    fn is_drawing(&self) -> bool {
        let mut equal = 0;
        for row in self.pixels.chunks_exact(self.w * self.n) {
            let next = row.chunks_exact(self.n).skip(1);
            equal += row
                .chunks_exact(self.n)
                .zip(next)
                .filter(|(a, b)| a == b)
                .count();
        }
        equal * 2 > (self.w - 1) * self.h
    }

    /// Every new pixel is the average of the ones it covers. The result has one byte to a gray
    /// pixel, and four to one with colours.
    fn at(&self, w: usize, h: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(w * h * if self.n == 1 { 1 } else { 4 });
        let wide = self.w as f64 / w as f64;
        let tall = self.h as f64 / h as f64;
        let mut row = vec![0f32; w * self.n];
        let mut sum = vec![0f32; w * self.n];
        for y in 0..h {
            let (top, bottom) = (y as f64 * tall, (y + 1) as f64 * tall);
            sum.fill(0.0);
            let mut weight = 0.0;
            for from in top as usize..(bottom.ceil() as usize).min(self.h) {
                let part = overlap(from, top, bottom);
                if part <= 0.0 {
                    continue;
                }
                self.shorten(from, wide, &mut row);
                weight += part;
                for (sum, value) in sum.iter_mut().zip(&row) {
                    *sum += value * part;
                }
            }
            for pixel in sum.chunks_exact(self.n) {
                let byte = |i: usize| (pixel[i] / weight).round().clamp(0.0, 255.0) as u8;
                if self.n == 1 {
                    out.push(byte(0));
                } else {
                    out.extend([byte(0), byte(1), byte(2), 255]);
                }
            }
        }
        out
    }

    /// One row of the original at the new width.
    fn shorten(&self, y: usize, wide: f64, out: &mut [f32]) {
        let length = self.w * self.n;
        let row = &self.pixels[y * length..][..length];
        for (x, pixel) in out.chunks_exact_mut(self.n).enumerate() {
            let (left, right) = (x as f64 * wide, (x + 1) as f64 * wide);
            pixel.fill(0.0);
            let mut weight = 0.0;
            for from in left as usize..(right.ceil() as usize).min(self.w) {
                let part = overlap(from, left, right);
                weight += part;
                for (sum, byte) in pixel.iter_mut().zip(&row[from * self.n..]) {
                    *sum += f32::from(*byte) * part;
                }
            }
            for sum in pixel {
                *sum /= weight.max(f32::MIN_POSITIVE);
            }
        }
    }
}

/// How much of the pixel at `at` lies between two places.
fn overlap(at: usize, from: f64, to: f64) -> f32 {
    let at = at as f64;
    ((at + 1.0).min(to) - at.max(from)).max(0.0) as f32
}

/// How many of `pixels` in a row are enough for this length in points.
fn enough(pixels: usize, points: f64) -> usize {
    // Lengths come from rounded numbers: a hair more is no extra pixel.
    let need = (points / 72.0 * DPI - 0.01).ceil().max(1.0);
    if pixels as f64 > need * ENOUGH {
        need as usize
    } else {
        pixels
    }
}

/// The picture as a photo of the size it is shown at, if that is worth it.
fn taken(photo: &Photo, (wide, tall): Size, kept: &Kept) -> Option<PdfVal> {
    let PdfVal::Stream { data: old, .. } = &kept.val else {
        return None;
    };
    if !kept.lossy && photo.is_drawing() {
        return None;
    }
    let (w, h) = (enough(photo.w, wide), enough(photo.h, tall));
    let pixels = photo.at(w, h);
    let (colours, new) = if photo.n == 1 {
        let new = encode_gray_jpeg(w, h, &pixels, QUALITY);
        (b"DeviceGray".as_slice(), new)
    } else {
        let new = encode_jpeg(w as u32, h as u32, &pixels, QUALITY);
        (b"DeviceRGB".as_slice(), new)
    };
    let new = new.ok()?;
    // Losing detail has to pay, and losing it again without fewer pixels even more so.
    let most = match (kept.lossy, (w, h) == (photo.w, photo.h)) {
        (true, true) => 0.6,
        (false, true) => 0.7,
        (_, false) => 0.9,
    };
    if new.len() as f64 > old.len() as f64 * most {
        return None;
    }
    let mut val = kept.val.clone();
    for name in [b"DecodeParms".as_slice(), b"Decode", b"Length"] {
        val.dict_remove(name);
    }
    val.dict_set(b"Width", PdfVal::Int(w as i64));
    val.dict_set(b"Height", PdfVal::Int(h as i64));
    val.dict_set(b"ColorSpace", PdfVal::name(colours));
    val.dict_set(b"BitsPerComponent", PdfVal::Int(8));
    val.dict_set(b"Filter", PdfVal::name(b"DCTDecode"));
    if let PdfVal::Stream { data, .. } = &mut val {
        *data = new;
    }
    Some(val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pixel_becomes_the_average_of_what_it_covers() {
        let photo = Photo::new((0..24).collect(), 6, 4, 1).unwrap();
        // 0 1 6 7 make 3.5, which rounds up.
        assert_eq!(photo.at(3, 2)[..2], [4, 6]);
        // Half pixels count half.
        let photo = Photo::new(vec![0, 90, 240], 3, 1, 1).unwrap();
        assert_eq!(photo.at(2, 1), [30, 190]);
        let photo = Photo::new(vec![1, 2, 3, 4, 5, 6], 2, 1, 3).unwrap();
        assert_eq!(photo.at(2, 1), [1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn only_pixels_that_are_not_needed_go() {
        // An inch at 600, 226 and 225 to an inch.
        assert_eq!(enough(600, 72.0), 150);
        assert_eq!(enough(226, 72.0), 150);
        assert_eq!(enough(225, 72.0), 225);
        assert_eq!(enough(3, 0.0), 1);
    }

    #[test]
    fn a_picture_with_missing_pixels_is_none() {
        assert!(Photo::new(vec![0; 11], 2, 2, 3).is_none());
        assert!(Photo::new(vec![], 0, 0, 3).is_none());
    }
}
