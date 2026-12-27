// SPDX-License-Identifier: MPL-2.0
//! Explicit, local recognition of image pages. No OS providers or downloads.
mod engine;
use super::{render_checked, RenderOptions};
use std::sync::atomic::{AtomicBool, Ordering};
use wathaeq_core::{
    overlay::recognized::RecognizedWord, EditSession, Error, PageText, Result, Written,
};

/// Avoid adding a second text layer to a searchable document.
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
    for (i, &page) in pages.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let existing = doc.page_text_cancellable(page, stop)?;
        if scanned(existing) {
            let info = doc.page_info(page)?;
            let scale = (2400. / info.width.max(info.height)).clamp(1., 3.);
            let image = render_checked(&doc, page, scale, RenderOptions::default(), stop)?;
            if image.partial {
                return Err(Error::InvalidPdf("incomplete scan".into()));
            }
            let gray: Vec<_> = image
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&[r, g, b, _]| ((77 * r as u32 + 150 * g as u32 + 29 * b as u32) >> 8) as u8)
                .collect();
            let mut words = Vec::new();
            for word in engine::recognize(&gray, image.width as usize, stop) {
                let [l, t, r, b] = word.bounds;
                let (w, h) = (image.width as f64, image.height as f64);
                // A page number or short heading may already be selectable.
                let overlaps = existing.glyphs.iter().any(|glyph| {
                    let rect = glyph.rect;
                    let sx = w / f64::from(info.width);
                    let sy = h / f64::from(info.height);
                    f64::from(rect.x) * sx < r as f64
                        && f64::from(rect.x + rect.w) * sx > l as f64
                        && f64::from(rect.y) * sy < b as f64
                        && f64::from(rect.y + rect.h) * sy > t as f64
                });
                if overlaps || b > image.height as usize {
                    continue;
                }
                remaining = remaining
                    .checked_sub(256 + word.text.len() * 32)
                    .ok_or_else(|| Error::BudgetExceeded("recognized text".into()))?;
                words.push(RecognizedWord {
                    text: word.text,
                    bounds: [l as f64 / w, t as f64 / h, r as f64 / w, b as f64 / h],
                });
            }
            if !words.is_empty() {
                found.push((page, words))
            }
        }
        progress((i + 1) as f32 / (pages.len() + 1) as f32);
    }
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
