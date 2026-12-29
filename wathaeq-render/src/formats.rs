// SPDX-License-Identifier: MPL-2.0
//! Shared renderer callbacks for desktop and command-line exports.
use std::sync::atomic::AtomicBool;
use wathaeq_core::{Document, Error, Result};

pub fn comic(doc: &Document, stop: &AtomicBool) -> Result<Vec<u8>> {
    wathaeq_core::cbz::export_cbz(doc, |doc, index| {
        let page = crate::render_checked(doc, index, 2., Default::default(), stop)?;
        if page.partial {
            return Err(Error::InvalidPdf("incomplete page".into()));
        }
        page.to_png()
    })
}

/// The validator must approve the final bytes, including the fallback
/// that fixes each page as a picture.
#[cfg(not(target_arch = "wasm32"))]
pub fn archive(
    edit: &wathaeq_core::EditSession,
    consent: bool,
    stop: &AtomicBool,
) -> Result<wathaeq_core::archive::Archive> {
    wathaeq_core::archive::convert(edit, consent, stop, &|doc, index| {
        let page = crate::render_checked(doc, index, 2.5, Default::default(), stop)?;
        let (pixels, trailing) = page.rgba.as_chunks::<4>();
        if page.partial
            || !trailing.is_empty()
            || (page.width as usize).checked_mul(page.height as usize) != Some(pixels.len())
        {
            return Err(Error::InvalidPdf("incomplete page".into()));
        }
        Ok(wathaeq_core::DecodedImage {
            width: page.width,
            height: page.height,
            color: wathaeq_core::ImageColor::Rgb,
            pixels: pixels.iter().flat_map(|&[r, g, b, _]| [r, g, b]).collect(),
            alpha: None,
            raw_jpeg: None,
        })
    })
}
