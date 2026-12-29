// SPDX-License-Identifier: MPL-2.0
//! One image per page, sorted by numeric runs without integer overflow.
use crate::publication::{invalid, limit, traced, unpack, MAX_ENTRIES, MAX_MEMBER, MAX_TOTAL};
use crate::{create, encode_png, ImageFormat, Limits, Result};
use std::cmp::Ordering;
use std::io::Cursor;

fn natural(mut a: &[u8], mut b: &[u8]) -> Ordering {
    while let (Some(x), Some(y)) = (a.first(), b.first()) {
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let number = |s: &[u8]| s.iter().take_while(|v| v.is_ascii_digit()).count();
            let (u, v) = (number(a), number(b));
            let (mut left, mut right) = (&a[..u], &b[..v]);
            while left.starts_with(b"0") {
                left = &left[1..]
            }
            while right.starts_with(b"0") {
                right = &right[1..]
            }
            let order = left.len().cmp(&right.len()).then_with(|| left.cmp(right));
            if !order.is_eq() {
                return order;
            }
            a = &a[u..];
            b = &b[v..];
        } else {
            let order = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
            if !order.is_eq() {
                return order;
            }
            a = &a[1..];
            b = &b[1..];
        }
    }
    a.len().cmp(&b.len())
}

// The existing PDF image reader accepts VP8L. Also accept ordinary lossy
// WebP pages using the workspace's bounded image decoder.
fn page(data: Vec<u8>, limits: Limits) -> Result<Vec<u8>> {
    match ImageFormat::detect(&data) {
        Some(ImageFormat::Jpeg | ImageFormat::Png) => Ok(data),
        Some(ImageFormat::WebP) if data.get(12..16) == Some(b"VP8L") => Ok(data),
        Some(ImageFormat::WebP) => {
            let reader =
                || image::ImageReader::with_format(Cursor::new(&data), image::ImageFormat::WebP);
            let (w, h) = reader().into_dimensions().map_err(|_| invalid())?;
            let pixels = u64::from(w) * u64::from(h);
            if pixels > limits.max_image_pixels as u64
                || pixels > limits.max_stream_bytes as u64 / 4
            {
                return Err(limit());
            }
            let mut decoder = reader();
            let mut cap = image::Limits::default();
            cap.max_alloc = Some(limits.max_stream_bytes as u64);
            decoder.limits(cap);
            let rgba = decoder.decode().map_err(|_| invalid())?.into_rgba8();
            encode_png(w, h, rgba.as_raw())
        }
        _ => Err(invalid()),
    }
}

/// Open PNG, JPEG and WebP comic pages without extracting anything to disk.
pub fn open_to_pdf(bytes: &[u8], limits: Limits) -> Result<Vec<u8>> {
    traced("cbz", "open", || {
        let limits = limits.clamped();
        let mut pages: Vec<_> = unpack(bytes, limits)?
            .into_iter()
            .filter(|(path, _)| {
                !path.starts_with("__MACOSX/")
                    && !path.split('/').any(|s| s.starts_with('.'))
                    && path.rsplit_once('.').is_some_and(|(_, ext)| {
                        matches!(
                            ext.to_ascii_lowercase().as_str(),
                            "jpg" | "jpeg" | "png" | "webp"
                        )
                    })
            })
            .collect();
        pages.sort_by(|a, b| natural(a.0.as_bytes(), b.0.as_bytes()));
        create::pictures(
            pages.into_iter().map(|(_, data)| page(data, limits)),
            None,
            limits,
        )
    })
}

/// Store complete rendered pages with portable, zero-padded names. The
/// renderer stays outside the core so headless hosts can supply their own.
pub fn export_cbz(
    doc: &crate::Document,
    mut render: impl FnMut(&crate::Document, usize) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    use std::io::Write;
    use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};
    traced("cbz", "export", || {
        crate::pages::ensure_not_truncated(doc, "export to CBZ")?;
        if doc
            .security_report()
            .encryption
            .binding()
            .is_some_and(|p| p & 16 == 0)
        {
            return Err(crate::Error::EncryptionUnsupported(
                "copying is restricted".into(),
            ));
        }
        if doc.page_count() == 0 || doc.page_count() > MAX_ENTRIES {
            return Err(limit());
        }
        let snapshot = doc.layer_snapshot(crate::LayerIntent::Export, &[])?;
        let doc = snapshot.as_ref().unwrap_or(doc);
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let mut budget = doc.limits().max_total_decompressed_bytes.min(MAX_TOTAL);
        for index in 0..doc.page_count() {
            let data = render(doc, index)?;
            if data.len() > doc.limits().max_stream_bytes.min(MAX_MEMBER) {
                return Err(limit());
            }
            if ImageFormat::detect(&data) != Some(ImageFormat::Png) {
                return Err(invalid());
            }
            budget = budget.checked_sub(data.len() + 256).ok_or_else(limit)?;
            writer
                .start_file(
                    format!("{:05}.png", index + 1),
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
                )
                .map_err(|_| invalid())?;
            writer.write_all(&data).map_err(|_| invalid())?;
        }
        Ok(writer.finish().map_err(|_| invalid())?.into_inner())
    })
}
