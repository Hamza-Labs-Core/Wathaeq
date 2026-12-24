// SPDX-License-Identifier: MPL-2.0
//! A page that cannot be proven clean can become a picture of itself: drawn as it is seen, with
//! the black boxes in the pixels, and with nothing else of the old page.

use super::content::overlap;
use super::{shown_part, Change, Outcome, RedactArea, RedactError, Which};
use crate::document::Document;
use crate::image_io::{encode_jpeg, DecodedImage, ImageColor};
use crate::writer::{convert_dict_preserving_refs, PdfVal};
use hayro_interpret::kurbo::Rect as Area;
use hayro_syntax::object::{Array, Dict, Name, Object, Stream};
use std::collections::BTreeSet;

/// A page as pixels, from the top left, each as red, green, blue and opacity.
#[derive(Debug, Clone)]
pub struct PagePicture {
    /// Pixels across.
    pub width: u32,
    /// Pixels down.
    pub height: u32,
    /// Four bytes for each pixel.
    pub rgba: Vec<u8>,
}

/// Draws a page, given from 0, with so many pixels for each point. `None` when any part of it
/// cannot be shown.
pub type DrawPage<'a> = dyn Fn(&Document, usize, f64) -> Option<PagePicture> + 'a;

/// Dots for each point: 300 for an inch.
const FINE: f64 = 300.0 / 72.0;
/// An A3 page at 300 dots for an inch has 17 million.
const MOST_PIXELS: f64 = 40e6;

impl Change<'_> {
    /// The page becomes one picture. `areas` are black in it. It is drawn from `shown`, the file
    /// before what is hidden went, so that nothing that people see can be missing.
    pub(super) fn flatten(
        &mut self,
        page: usize,
        areas: &[RedactArea],
        marked: &[Area],
        shown: &Document,
        draw: &DrawPage<'_>,
    ) -> Outcome<()> {
        let unsure = RedactError::Unsure(page);
        let (raw, (id, gen)) = self.page(page)?;
        if super::fonts::may_lack_text(shown, page) || self.may_lack_fields(page, marked)? {
            return Err(RedactError::NotDrawn(page));
        }
        let (w, h) = raw.render_dimensions();
        let (w, h) = (f64::from(w), f64::from(h));
        let most = MOST_PIXELS
            .min(self.limits.max_render_pixels as f64)
            .min(self.limits.max_image_pixels as f64);
        // A little less, because sides are rounded up.
        let scale = FINE.min((most * 0.99 / (w * h)).sqrt());
        let picture = draw(shown, page, scale).ok_or(RedactError::NotDrawn(page))?;
        let (across, down) = (picture.width as usize, picture.height as usize);
        let mut rgba = picture.rgba;
        if across == 0 || down == 0 || rgba.len() != across * down * 4 {
            return Err(unsure);
        }
        for dot in rgba.as_chunks_mut::<4>().0 {
            let over = u32::from(dot[3]);
            for c in &mut dot[..3] {
                *c = ((u32::from(*c) * over + 255 * (255 - over)) / 255) as u8;
            }
            dot[3] = 255;
        }
        for area in areas {
            // Whole points, so that the box does not say how wide the text was.
            let r = area.rect;
            let to = |v: f64, side: f64, count: usize| {
                (v / side * count as f64).clamp(0.0, count as f64)
            };
            let x0 = to(f64::from(r.x).floor(), w, across).floor() as usize;
            let x1 = to(f64::from(r.x + r.w).ceil(), w, across).ceil() as usize;
            let y0 = to(f64::from(r.y).floor(), h, down).floor() as usize;
            let y1 = to(f64::from(r.y + r.h).ceil(), h, down).ceil() as usize;
            for y in y0..y1 {
                for dot in rgba[(y * across + x0) * 4..(y * across + x1) * 4]
                    .as_chunks_mut::<4>()
                    .0
                {
                    dot[..3].fill(0);
                }
            }
        }
        let jpeg = encode_jpeg(picture.width, picture.height, &rgba, 90)?;
        let pixels: Vec<u8> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect();
        // Plain text and lines are small enough without any loss.
        let exact = miniz_oxide::deflate::compress_to_vec_zlib(&pixels, 1).len() <= jpeg.len() * 2;
        let image = self.builder.embed_image_with_limits(
            &DecodedImage {
                width: picture.width,
                height: picture.height,
                color: ImageColor::Rgb,
                pixels,
                alpha: None,
                raw_jpeg: (!exact).then_some(jpeg),
            },
            self.limits,
        )?;
        let content = PdfVal::Stream {
            dict: Vec::new(),
            data: format!("q {w} 0 0 {h} 0 0 cm /Page Do Q\n").into_bytes(),
        };
        let content = self.builder.try_add_object(content)?;

        let old = convert_dict_preserving_refs(raw.raw(), self.limits.max_depth, &[])?;
        let mut dict = PdfVal::Dict(Vec::new());
        for key in [b"Type".as_slice(), b"Parent", b"UserUnit", b"Dur", b"Trans"] {
            if let Some(val) = old.dict_get(key) {
                dict.dict_set(key, val.clone());
            }
        }
        let all = PdfVal::rect(0.0, 0.0, w, h);
        dict.dict_set(b"MediaBox", all.clone());
        dict.dict_set(b"CropBox", all);
        // Also what a page takes over from the list of pages.
        dict.dict_set(b"Rotate", PdfVal::Int(0));
        let list = PdfVal::Dict(vec![(b"Page".to_vec(), PdfVal::obj_ref(image))]);
        let resources = PdfVal::Dict(vec![(b"XObject".to_vec(), list)]);
        dict.dict_set(b"Resources", resources);
        dict.dict_set(b"Contents", PdfVal::obj_ref(content));
        self.erase_annotations(page, marked, &mut dict, Which::All)?;
        dict.dict_remove(b"Annots");
        self.put(id, gen, dict);
        Ok(())
    }

    /// Whether a comment or a value that people see is not in a picture of the page, because the
    /// file does not say what it looks like. Those that go anyway do not count.
    fn may_lack_fields(&self, page: usize, marked: &[Area]) -> Outcome<bool> {
        let (raw, _) = self.page(page)?;
        let visible = shown_part(raw);
        let annots = raw.raw().get::<Array<'_>>(b"Annots");
        for item in annots.iter().flat_map(|a| a.iter::<Object<'_>>()) {
            let Object::Dict(annot) = item else { continue };
            let kind = annot.get::<Name<'_>>(b"Subtype");
            let kind = kind.as_deref().unwrap_or_default();
            if matches!(kind, b"Link" | b"Popup") || self.is_unseen(&annot) {
                continue;
            }
            let Some(r) = annot.get::<[f64; 4]>(b"Rect") else {
                continue;
            };
            let r = Area::from_points((r[0], r[1]), (r[2], r[3]));
            let goes = marked.iter().any(|a| overlap(&r, a));
            if r.area() <= 0.0 || !overlap(&r, &visible) || goes || has_look(&annot) {
                continue;
            }
            if kind != b"Widget" || has_value(&annot, self.limits.max_depth) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The page without anything, until it is known what else the person has to be asked.
    pub(super) fn empty_page(&mut self, page: usize) -> Outcome<()> {
        let (raw, (id, gen)) = self.page(page)?;
        let mut dict = convert_dict_preserving_refs(raw.raw(), self.limits.max_depth, &[])?;
        for key in [b"Contents".as_slice(), b"Annots"] {
            dict.dict_remove(key);
        }
        dict.dict_set(b"Resources", PdfVal::Dict(Vec::new()));
        self.put(id, gen, dict);
        Ok(())
    }
}

/// Whether the file says what it looks like now.
fn has_look(annot: &Dict<'_>) -> bool {
    let looks = annot.get::<Dict<'_>>(b"AP");
    match looks.and_then(|l| l.get::<Object<'_>>(b"N")) {
        Some(Object::Stream(_)) => true,
        Some(Object::Dict(states)) => match annot.get::<Name<'_>>(b"AS") {
            // A box without a tick is often not drawn at all.
            Some(state) => {
                *state == *b"Off".as_slice() || states.get::<Stream<'_>>(&state).is_some()
            }
            None => false,
        },
        _ => false,
    }
}

/// Whether a box of a form shows something: a value, which can be above it, or a label.
fn has_value(annot: &Dict<'_>, max_depth: usize) -> bool {
    let says = |val: Option<Object<'_>>| match val {
        None | Some(Object::Null(_)) => false,
        Some(Object::String(s)) => !s.as_bytes().is_empty(),
        Some(Object::Name(n)) => *n != *b"Off".as_slice(),
        Some(Object::Array(items)) => items.raw_iter().next().is_some(),
        Some(_) => true,
    };
    let label = annot.get::<Dict<'_>>(b"MK");
    if label.is_some_and(|l| says(l.get(b"CA")) || l.contains_key(b"I")) {
        return true;
    }
    let mut field = annot.clone();
    for _ in 0..max_depth {
        if says(field.get(b"V")) || says(field.get(b"RV")) {
            return true;
        }
        match field.get::<Dict<'_>>(b"Parent") {
            Some(parent) => field = parent,
            None => return false,
        }
    }
    true
}

/// Whether a page is one picture and nothing else.
pub(super) fn is_flat(doc: &Document, page: usize) -> bool {
    let pages = doc.raw_pdf().pages();
    let Some(raw) = pages.get(page) else {
        return false;
    };
    let dict = raw.raw();
    let known: BTreeSet<&[u8]> = [
        b"Type".as_slice(),
        b"Parent",
        b"UserUnit",
        b"Dur",
        b"Trans",
        b"MediaBox",
        b"CropBox",
        b"Rotate",
        b"Resources",
        b"Contents",
    ]
    .into();
    let res = raw.resources();
    let lists = [
        &res.ext_g_states,
        &res.fonts,
        &res.properties,
        &res.color_spaces,
        &res.patterns,
        &res.shadings,
    ];
    let image = res.x_objects.get::<Stream<'_>>(b"Page");
    dict.keys().all(|k| known.contains(&*k))
        && lists.iter().all(|l| l.is_empty())
        && res.x_objects.len() == 1
        && image.is_some_and(|i| {
            i.dict().get::<Name<'_>>(b"Subtype").as_deref() == Some(b"Image".as_slice())
                && !i.dict().contains_key(b"SMask")
        })
        && dict.get::<Array<'_>>(b"Annots").is_none()
        && dict.get::<Dict<'_>>(b"AA").is_none()
        && shown_part(raw).x0 == 0.0
}
