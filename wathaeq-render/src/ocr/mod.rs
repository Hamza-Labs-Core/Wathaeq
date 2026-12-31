// SPDX-License-Identifier: MPL-2.0
//! Explicit, local recognition of image pages. No OS providers or downloads.
mod engine;
use super::{render_checked, RenderOptions};
use std::sync::atomic::{AtomicBool, Ordering};
use wathaeq_core::{
    overlay::recognized::RecognizedWord, text::SourcePaint, EditSession, Error, PageText, Rect,
    Result, Written,
};

/// More separate pictures than this on one page are read together.
const MOST_PICTURES: usize = 64;
/// A picture that is not this many points wide and high has no line of text.
const SMALLEST: f32 = 8.0;
/// To find the pictures that touch, no more places than this are looked at.
const MOST_LOOKED: usize = 40_000_000;

/// The page is a picture, and has hardly a letter that can be searched.
pub fn scanned(page: &PageText) -> bool {
    page.picture
        && page
            .text
            .chars()
            .filter(|c| !c.is_whitespace())
            .take(6)
            .count()
            < 6
}

/// Whether there may be words on the page that only a picture has. A page with letters is read
/// too, when there are pictures between them. One that is only letters and drawings is not.
pub fn needs_ocr(page: &PageText) -> bool {
    scanned(page) || !pictures(page).is_empty()
}

/// Where each picture on a page can be seen. For one in a round or slanted frame this is the box
/// around the frame. The page is read as it looks, so what the frame hides of a picture is not read
/// even there. But a word that is drawn in a corner of the box is taken for part of the picture.
fn images(page: &PageText) -> impl Iterator<Item = Rect> + '_ {
    let images = page
        .paints
        .iter()
        .filter(|p| matches!(p.1, SourcePaint::Image));
    images.map(|p| p.0)
}

/// The places of the pictures on a page. Those that touch are one, because scans come in strips.
fn pictures(page: &PageText) -> Vec<Rect> {
    // Without all of its letters nobody knows which words the page already has.
    if page.truncated {
        return Vec::new();
    }
    let mut found: Vec<Rect> = Vec::new();
    let mut looked = 0;
    for mut place in images(page) {
        loop {
            looked += found.len();
            let Some(at) = found.iter().position(|other| touch(other, &place)) else {
                break;
            };
            place = around(found.swap_remove(at), place);
        }
        found.push(place);
        if looked > MOST_LOOKED {
            found = images(page).reduce(around).into_iter().collect();
            break;
        }
    }
    // Dots and small signs are no reason to read all of the page.
    found.retain(|r| r.w >= SMALLEST && r.h >= SMALLEST);
    if found.len() > MOST_PICTURES {
        found = found.into_iter().reduce(around).into_iter().collect();
    }
    found
}

/// At least half of the word is on a picture. What is between pictures is no part of any, and its
/// letters are letters of the file or drawings.
fn on_image(page: &PageText, word: &Rect) -> bool {
    const ACROSS: u8 = 8;
    const DOWN: u8 = 4;
    let near: Vec<Rect> = images(page).filter(|r| touch(r, word)).collect();
    let points = (0..DOWN).flat_map(|y| (0..ACROSS).map(move |x| (x, y)));
    let inside = points.filter(|&(x, y)| {
        let x = word.x + word.w * (f32::from(x) + 0.5) / f32::from(ACROSS);
        let y = word.y + word.h * (f32::from(y) + 0.5) / f32::from(DOWN);
        near.iter().any(|r| r.contains(x, y))
    });
    2 * inside.count() >= usize::from(ACROSS) * usize::from(DOWN)
}

fn touch(a: &Rect, b: &Rect) -> bool {
    const GAP: f32 = 1.0;
    a.x <= b.x + b.w + GAP
        && b.x <= a.x + a.w + GAP
        && a.y <= b.y + b.h + GAP
        && b.y <= a.y + a.h + GAP
}

fn around(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect {
        x,
        y,
        w: (a.x + a.w).max(b.x + b.w) - x,
        h: (a.y + a.h).max(b.y + b.h) - y,
    }
}

/// The page already has a letter in this place. The boxes of letters are higher than what is seen
/// of them, so one that only reaches into the word from another line does not count.
fn taken(page: &PageText, word: &Rect) -> bool {
    page.glyphs.iter().any(|glyph| {
        let r = &glyph.rect;
        let w = (r.x + r.w).min(word.x + word.w) - r.x.max(word.x);
        let h = (r.y + r.h).min(word.y + word.h) - r.y.max(word.y);
        if w <= 0.0 || h <= 0.0 {
            return false;
        }
        let letter = page.text.get(glyph.byte_start..glyph.byte_end);
        if letter.is_some_and(|s| s.trim().is_empty()) {
            return false;
        }
        let middle = word.contains(r.x + r.w / 2.0, r.y + r.h / 2.0);
        middle || w * h >= 0.3 * (r.w * r.h).min(word.w * word.h)
    })
}

/// Return a new PDF and the number of pages with new words, or nothing if none were found.
pub fn searchable(
    edit: &EditSession,
    pages: &[usize],
    consent: bool,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(f32),
) -> Result<Option<(Written, usize)>> {
    let doc = edit.live_document()?;
    let mut found = Vec::new();
    let mut remaining = doc.limits().max_total_decompressed_bytes;
    let (mut read, mut kept) = (0_usize, 0_usize);
    let (mut doubled, mut outside) = (0_usize, 0_usize);
    for (i, &page) in pages.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        progress(i as f32 / (pages.len() + 1) as f32);
        let existing = doc.page_text_cancellable(page, stop)?;
        let scan = scanned(existing);
        let info = doc.page_info(page)?;
        let places = if scan {
            vec![Rect {
                x: 0.0,
                y: 0.0,
                w: info.width,
                h: info.height,
            }]
        } else {
            pictures(existing)
        };
        if places.is_empty() {
            continue;
        }
        let scale = (2400. / info.width.max(info.height)).clamp(1., 3.);
        let image = render_checked(&doc, page, scale, RenderOptions::default(), stop)?;
        if image.partial {
            if scan {
                return Err(Error::InvalidPdf("incomplete scan".into()));
            }
            // Its letters can be searched as before.
            tracing::warn!(page = page + 1, "pictures of an incomplete page not read");
            continue;
        }
        read += 1;
        let (width, height) = (image.width as usize, image.height as usize);
        let (sx, sy) = (
            image.width as f32 / info.width,
            image.height as f32 / info.height,
        );
        let mut words = Vec::new();
        for place in places {
            let dot = |at: f32, most: usize| (at.round().max(0.0) as usize).min(most);
            let (left, right) = (
                dot(place.x * sx, width),
                dot((place.x + place.w) * sx, width),
            );
            let (top, bottom) = (
                dot(place.y * sy, height),
                dot((place.y + place.h) * sy, height),
            );
            if left >= right || top >= bottom {
                continue;
            }
            let dots = image.rgba.as_chunks::<4>().0;
            let gray: Vec<u8> = dots[top * width..bottom * width]
                .chunks_exact(width)
                .flat_map(|row| &row[left..right])
                .map(|&[r, g, b, _]| ((77 * r as u32 + 150 * g as u32 + 29 * b as u32) >> 8) as u8)
                .collect();
            for word in engine::recognize(&gray, right - left, stop) {
                let [l, t, r, b] = word.bounds;
                let [l, t, r, b] = [l + left, t + top, r + left, b + top];
                if b > bottom {
                    continue;
                }
                let seen = Rect {
                    x: l as f32 / sx,
                    y: t as f32 / sy,
                    w: (r - l) as f32 / sx,
                    h: (b - t) as f32 / sy,
                };
                if !scan && !on_image(existing, &seen) {
                    outside += 1;
                    continue;
                }
                if taken(existing, &seen) {
                    doubled += 1;
                    continue;
                }
                remaining = remaining
                    .checked_sub(256 + word.text.len() * 32)
                    .ok_or_else(|| Error::BudgetExceeded("recognized text".into()))?;
                let (w, h) = (width as f64, height as f64);
                words.push(RecognizedWord {
                    text: word.text,
                    bounds: [l as f64 / w, t as f64 / h, r as f64 / w, b as f64 / h],
                });
            }
        }
        kept += words.len();
        if !words.is_empty() {
            found.push((page, words))
        }
    }
    progress(pages.len() as f32 / (pages.len() + 1) as f32);
    tracing::info!(
        pages = pages.len(),
        read,
        with_words = found.len(),
        words = kept,
        already_there = doubled,
        beside_pictures = outside,
        "text recognition finished"
    );
    if stop.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    if found.is_empty() {
        return Ok(None);
    }
    let copy = edit.searchable_copy(&found, consent)?;
    progress(1.);
    Ok(Some((copy, found.len())))
}

#[cfg(all(test, feature = "write-text"))]
mod tests {
    use super::*;
    use wathaeq_core::{create, encode_png, Document, Limits, SaveMode};

    fn strip(data: &[u8]) -> Result<Vec<u8>> {
        // White margin keeps the page at native sampling resolution.
        let w = u16::from_le_bytes([data[0], data[1]]) as usize;
        let h = (data.len() - 2) / w;
        let mut rgba = vec![255; 2400 * h * 4];
        for (i, v) in data[2..].iter().enumerate() {
            let at = (i / w * 2400 + i % w) * 4;
            if *v != 0 {
                rgba[at..at + 3].fill(0)
            }
        }
        encode_png(2400, h as u32, &rgba)
    }

    #[test]
    fn scan_search_highlight_and_save_as() -> Result<()> {
        let limits = Limits::standalone();
        let bytes = create::pictures(
            [
                strip(include_bytes!("mixed.bin")),
                strip(include_bytes!("book.bin")),
            ],
            None,
            limits,
        )?;
        let edit = EditSession::open(bytes, limits)?;
        let stop = AtomicBool::new(false);
        assert!(scanned(edit.base_document().page_text(0)?));
        let (copy, count) = searchable(&edit, &[0], false, &stop, &mut |_| {})?.unwrap();
        assert_eq!(count, 1);
        assert!(copy.bytes.windows(4).any(|s| s == b"3 Tr"));
        let next = EditSession::open(copy.bytes, limits)?;
        assert!(scanned(next.base_document().page_text(1)?));
        let (copy, count) = searchable(&next, &[0, 1], false, &stop, &mut |_| {})?.unwrap();
        assert_eq!(count, 1);
        let saved = EditSession::open(copy.bytes, limits)?.save_bytes(SaveMode::Compact)?;
        let doc = Document::open(saved, limits)?;
        for (page, query) in [
            (0, "PDF"),
            (0, "2026"),
            (0, "١٢٣"),
            (0, "عربية"),
            (1, "كتاب"),
            (1, "سلام"),
        ] {
            let hit = doc
                .search(query)
                .into_iter()
                .find(|m| m.page == page)
                .expect(query);
            assert!(!doc
                .page_text(page)?
                .selection_rects(hit.start..hit.end)
                .is_empty());
        }
        let raster = |d: &Document| {
            render_checked(d, 0, 1., RenderOptions::default(), &stop).map(|p| p.rgba)
        };
        assert_eq!(raster(edit.base_document())?, raster(&doc)?);
        stop.store(true, Ordering::Relaxed);
        assert!(matches!(
            searchable(&edit, &[0], false, &stop, &mut |_| {}),
            Err(Error::Cancelled)
        ));
        Ok(())
    }
}
