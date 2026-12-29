// SPDX-License-Identifier: MPL-2.0
//! Start an editable document without a source PDF.
pub(crate) mod flow;
use crate::image_io::decode_image;
use crate::sign_picture::{picture_matrix, upright};
use crate::{Error, Limits, PageSize, PdfBuilder, PdfVal, Result};

/// Create a PDF with equally sized empty pages.
pub fn blank(count: usize, size: PageSize, limits: Limits) -> Result<Vec<u8>> {
    let limits = limits.clamped();
    let dimensions = size.dimensions(limits)?;
    let mut book = Book::new(limits)?;
    if count == 0 || count > limits.max_pages {
        return Err(Error::InvalidPdf("invalid page count".into()));
    }
    for _ in 0..count {
        book.page(dimensions, PdfVal::Dict(vec![]), vec![])?;
    }
    book.finish()
}

/// Read pictures in iterator order, one at a time. With no paper size, use the
/// picture's physical dimensions (one point per pixel when density is unknown).
/// A fixed sheet takes a uniform margin in points on all four sides.
pub fn pictures(
    files: impl IntoIterator<Item = Result<Vec<u8>>>,
    paper: Option<(PageSize, f32)>,
    limits: Limits,
) -> Result<Vec<u8>> {
    let limits = limits.clamped();
    let mut book = Book::new(limits)?;
    let mut budget = limits.max_total_decompressed_bytes;
    for file in files {
        if book.kids.len() >= limits.max_pages {
            return Err(Error::BudgetExceeded("too many pictures".into()));
        }
        let bytes = file?;
        let image = decode_image(&bytes, limits)?;
        let cost = image.raw_jpeg.as_ref().map_or_else(
            || image.pixels.len() + image.alpha.as_ref().map_or(0, Vec::len),
            Vec::len,
        );
        budget = budget
            .checked_sub(cost)
            .ok_or_else(|| Error::BudgetExceeded("pictures exceed the document budget".into()))?;
        let turn = image.raw_jpeg.as_deref().map_or(1, upright);
        let (dx, dy) = density(&bytes).unwrap_or((72., 72.));
        let (mut w, mut h) = (
            image.width as f32 * 72. / dx,
            image.height as f32 * 72. / dy,
        );
        if turn > 4 {
            std::mem::swap(&mut w, &mut h);
        }
        let (pw, ph) = if let Some((size, margin)) = paper {
            let (pw, ph) = size.dimensions(limits)?;
            if !margin.is_finite() || margin < 0. || 2. * margin >= pw.min(ph) {
                return Err(Error::InvalidPdf("invalid picture margin".into()));
            }
            let scale = ((pw - 2. * margin) / w).min((ph - 2. * margin) / h);
            w *= scale;
            h *= scale;
            (pw, ph)
        } else {
            let scale = (limits.max_page_dim_pt / w.max(h)).min(1.);
            w = (w * scale).clamp(1., limits.max_page_dim_pt);
            h = (h * scale).clamp(1., limits.max_page_dim_pt);
            (w, h)
        };
        let mut matrix = picture_matrix(turn, w, h);
        matrix[4] += (pw - w) / 2.;
        matrix[5] += (ph - h) / 2.;
        let cm = matrix.map(|v| v.to_string()).join(" ");
        let id = book.pdf.embed_image_with_limits(&image, limits)?;
        let images = PdfVal::Dict(vec![(b"Im0".to_vec(), PdfVal::obj_ref(id))]);
        book.page(
            (pw, ph),
            PdfVal::Dict(vec![(b"XObject".to_vec(), images)]),
            format!("q\n{cm} cm\n/Im0 Do\nQ").into_bytes(),
        )?;
    }
    book.finish()
}

// JFIF densities in dots per inch or centimetre, PNG pHYs in pixels per metre.
fn density(bytes: &[u8]) -> Option<(f32, f32)> {
    let (x, y) = if bytes.starts_with(b"\xff\xd8") {
        if let Some(dpi) = crate::image_io::jpeg_segments(bytes)
            .filter(|(marker, _)| *marker == 0xe1)
            .find_map(|(_, body)| crate::image_io::tiff_density(body.strip_prefix(b"Exif\0\0")?))
        {
            return Some(dpi);
        }
        let (_, body) = crate::image_io::jpeg_segments(bytes)
            .find(|(marker, body)| *marker == 0xe0 && body.starts_with(b"JFIF\0"))?;
        let factor = match body.get(7)? {
            1 => 1.,
            2 => 2.54,
            _ => return None,
        };
        let n = |i: usize| f32::from(u16::from_be_bytes([body[i], body[i + 1]])) * factor;
        body.get(11)?;
        (n(8), n(10))
    } else if bytes.starts_with(b"\x89PNG") {
        let mut tail = bytes.get(8..)?;
        loop {
            let len = u32::from_be_bytes(tail.get(..4)?.try_into().ok()?) as usize;
            match tail.get(4..8)? {
                b"IDAT" => return None,
                b"pHYs" if len == 9 && *tail.get(16)? == 1 => {
                    let n = |i: usize| {
                        u32::from_be_bytes(tail[i..i + 4].try_into().unwrap()) as f32 * 0.0254
                    };
                    break (n(8), n(12));
                }
                _ => tail = tail.get(len.checked_add(12)?..)?,
            }
        }
    } else {
        return crate::image_io::tiff_density(bytes);
    };
    (x > 0. && y > 0.).then_some((x, y))
}

struct Book {
    pdf: PdfBuilder,
    tree: u32,
    kids: Vec<PdfVal>,
    limits: Limits,
}

impl Book {
    fn new(limits: Limits) -> Result<Self> {
        let mut pdf = PdfBuilder::new();
        let tree = pdf.try_alloc_id()?;
        Ok(Self {
            pdf,
            tree,
            kids: vec![],
            limits,
        })
    }

    fn page(&mut self, (w, h): (f32, f32), resources: PdfVal, data: Vec<u8>) -> Result<()> {
        let content = self
            .pdf
            .try_add_object(PdfVal::Stream { dict: vec![], data })?;
        let page = self.pdf.try_add_object(PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Page")),
            (b"Parent".to_vec(), PdfVal::obj_ref(self.tree)),
            (
                b"MediaBox".to_vec(),
                PdfVal::rect(0., 0., w.into(), h.into()),
            ),
            (b"Resources".to_vec(), resources),
            (b"Contents".to_vec(), PdfVal::obj_ref(content)),
        ]))?;
        self.kids.push(PdfVal::obj_ref(page));
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>> {
        self.finish_with(|_, _, _| {})
    }

    fn finish_with(
        mut self,
        customize: impl FnOnce(&mut PdfBuilder, &[PdfVal], &mut PdfVal),
    ) -> Result<Vec<u8>> {
        if self.kids.is_empty() {
            return Err(Error::InvalidPdf("no pictures selected".into()));
        }
        let mut catalog = PdfVal::Dict(vec![
            (b"Type".to_vec(), PdfVal::name(b"Catalog")),
            (b"Pages".to_vec(), PdfVal::obj_ref(self.tree)),
        ]);
        customize(&mut self.pdf, &self.kids, &mut catalog);
        self.pdf.set_object(
            self.tree,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Count".to_vec(), PdfVal::Int(self.kids.len() as i64)),
                (b"Kids".to_vec(), PdfVal::Array(self.kids)),
            ]),
        );
        let catalog = self.pdf.try_add_object(catalog)?;
        self.pdf.set_catalog_id(catalog);
        self.pdf.finish_compact(self.limits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiff_and_exif_use_the_first_directory_resolution() {
        let mut tiff = b"II\x2a\0\x08\0\0\0\x02\0".to_vec();
        for (tag, offset) in [(282u16, 38u32), (283, 46)] {
            tiff.extend(tag.to_le_bytes());
            tiff.extend([5, 0, 1, 0, 0, 0]);
            tiff.extend(offset.to_le_bytes());
        }
        for value in [0u32, 300, 1, 150, 1] {
            tiff.extend(value.to_le_bytes());
        }
        assert_eq!(density(&tiff), Some((300., 150.)));
        let mut jpeg = b"\xff\xd8\xff\xe1\x00\x3eExif\0\0".to_vec();
        jpeg.extend(tiff);
        assert_eq!(density(&jpeg), Some((300., 150.)));
    }

    #[test]
    fn jpeg_device_spaces_and_adobe_inversion() {
        let gray = crate::image_io::encode_gray_jpeg(8, 8, &[150; 64], 85).unwrap();
        // The passthrough writer needs just the frame header to identify the four components.
        let cmyk = b"\xff\xd8\xff\xc0\x00\x14\x08\x00\x08\x00\x08\x04\x01\x11\0\x02\x11\0\x03\x11\0\x04\x11\0\xff\xd9";
        let mut adobe = b"\xff\xd8\xff\xee\x00\x0eAdobe\x00\x64\0\0\0\0\0".to_vec();
        adobe.extend_from_slice(&cmyk[2..]);
        for (jpeg, space, invert) in [
            (gray, "DeviceGray", false),
            (cmyk.to_vec(), "DeviceCMYK", false),
            (adobe, "DeviceCMYK", true),
        ] {
            let pdf = pictures([Ok(jpeg.clone())], None, Limits::attachment()).unwrap();
            assert!(pdf.windows(jpeg.len()).any(|w| w == jpeg));
            let text = String::from_utf8_lossy(&pdf);
            assert!(text.contains(space) && text.contains("/DCTDecode"));
            assert_eq!(text.contains("/Decode "), invert);
        }
    }
}
