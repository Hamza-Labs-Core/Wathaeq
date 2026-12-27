// SPDX-License-Identifier: MPL-2.0
//! Pure-Rust, zero-unsafe, budget-bounded image codecs for Wathaeq Phase 2.
//!
//! Supports:
//! - **Decoding / inspection** (for inserting & merging images into PDFs):
//!   PNG, JPEG (lossless `/DCTDecode` passthrough), lossless WebP (`VP8L`), and Baseline TIFF
//!   (Uncompressed, PackBits, Deflate).
//! - **Encoding** (for exporting rendered PDF pages & extracting embedded images):
//!   PNG, Baseline JFIF JPEG (4:4:4 YCbCr with configurable quality `1..=100`), and
//!   lossless WebP (`VP8L`).
//!
//! All decoders enforce `Limits::max_image_pixels` and `Limits::max_stream_bytes` before
//! allocating pixel buffers.

use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::png_rows::Layout;

mod gray;
pub(crate) use gray::encode_gray_jpeg;

/// Supported raster image formats for export and import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    /// Portable Network Graphics (`.png`).
    Png,
    /// Baseline JFIF JPEG (`.jpg` / `.jpeg`).
    Jpeg,
    /// Lossless WebP (`VP8L`, `.webp`).
    WebP,
    /// Baseline TIFF (`.tif` / `.tiff`, import only).
    Tiff,
}

impl ImageFormat {
    /// Canonical lowercase file extension without leading dot.
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::WebP => "webp",
            Self::Tiff => "tiff",
        }
    }

    /// Detect image format from magic header bytes.
    pub fn detect(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some(Self::Jpeg)
        } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            Some(Self::WebP)
        } else if bytes.len() >= 4
            && ((bytes[0] == b'I' && bytes[1] == b'I' && bytes[2] == 42 && bytes[3] == 0)
                || (bytes[0] == b'M' && bytes[1] == b'M' && bytes[2] == 0 && bytes[3] == 42))
        {
            Some(Self::Tiff)
        } else {
            None
        }
    }
}

/// Color space of a decoded image prepared for PDF embedding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageColor {
    /// 8-bit grayscale (`DeviceGray`, 1 component).
    Gray,
    /// 8-bit RGB (`DeviceRGB`, 3 components).
    Rgb,
    /// 8-bit CMYK (`DeviceCMYK`, 4 components — JPEG passthrough).
    Cmyk,
}

impl ImageColor {
    /// Components per pixel.
    pub const fn channels(self) -> usize {
        match self {
            Self::Gray => 1,
            Self::Rgb => 3,
            Self::Cmyk => 4,
        }
    }
}

/// A validated, bounded image ready to be embedded as a PDF Image XObject.
#[derive(Debug, Clone)]
pub struct DecodedImage {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// PDF device color space.
    pub color: ImageColor,
    /// Raw 8-bit interleaved color samples (`width * height * color.channels()`), empty when
    /// `raw_jpeg` is `Some`.
    pub pixels: Vec<u8>,
    /// Optional 8-bit soft mask (`width * height` bytes) for transparent PNG/WebP/TIFF images.
    pub alpha: Option<Vec<u8>>,
    /// Original JPEG bytes for lossless `/DCTDecode` passthrough into PDF.
    pub raw_jpeg: Option<Vec<u8>>,
}

/// Decode or inspect an image (PNG, JPEG, WebP, TIFF) under `limits`.
#[tracing::instrument(level = "debug", skip(bytes), fields(bytes = bytes.len()))]
pub fn decode_image(bytes: &[u8], limits: Limits) -> Result<DecodedImage> {
    let limits = limits.clamped();
    if bytes.len() > limits.max_input_bytes {
        return Err(Error::InputTooLarge {
            actual: bytes.len(),
            limit: limits.max_input_bytes,
        });
    }
    let fmt = ImageFormat::detect(bytes).ok_or_else(|| {
        Error::InvalidPdf(
            "unrecognized image format (expected PNG, JPEG, WebP, or TIFF)".to_string(),
        )
    })?;
    match fmt {
        ImageFormat::Png => decode_png(bytes, limits),
        ImageFormat::Jpeg => decode_jpeg_info(bytes, limits),
        ImageFormat::WebP => decode_webp(bytes, limits),
        ImageFormat::Tiff => decode_tiff(bytes, limits),
    }
}

fn check_image_dims(width: u32, height: u32, limits: Limits) -> Result<usize> {
    if width == 0 || height == 0 {
        return Err(Error::InvalidPdf(
            "image has zero width or height".to_string(),
        ));
    }
    let pixels = (width as u64)
        .checked_mul(height as u64)
        .ok_or_else(|| Error::BudgetExceeded("image pixel count overflow".to_string()))?;
    if pixels > limits.max_image_pixels as u64 {
        return Err(Error::BudgetExceeded(format!(
            "image dimensions {width}x{height} ({pixels} px) exceed limit ({} px)",
            limits.max_image_pixels
        )));
    }
    usize::try_from(pixels)
        .map_err(|_| Error::BudgetExceeded("image pixel count overflow".to_string()))
}

// ============================================================================
// CRC32 (IEEE 802.3) + PNG encoder & decoder
// ============================================================================

pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], payload: &[u8]) -> Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| Error::BudgetExceeded("PNG chunk length exceeds u32".to_string()))?;
    out.extend_from_slice(&len.to_be_bytes());
    let start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(payload);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
    Ok(())
}

/// Encode straight RGBA8 pixels (`width * height * 4` bytes) as a valid PNG file.
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(Error::InvalidPdf("cannot encode 0x0 PNG".to_string()));
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| Error::BudgetExceeded("PNG row size overflow".to_string()))?;
    let expected = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| Error::BudgetExceeded("PNG buffer size overflow".to_string()))?;
    if rgba.len() != expected {
        return Err(Error::InvalidPdf(format!(
            "RGBA length mismatch: expected {expected}, got {}",
            rgba.len()
        )));
    }

    let mut raw = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for row in rgba.chunks_exact(row_bytes) {
        raw.push(0u8); // Filter type 0 (None)
        raw.extend_from_slice(row);
    }
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);

    let mut out = Vec::with_capacity(compressed.len() + 64);
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8-bit depth
    ihdr[9] = 6; // RGBA
    ihdr[10] = 0; // Deflate
    ihdr[11] = 0; // Adaptive filter
    ihdr[12] = 0; // Non-interlaced
    push_png_chunk(&mut out, b"IHDR", &ihdr)?;
    push_png_chunk(&mut out, b"IDAT", &compressed)?;
    push_png_chunk(&mut out, b"IEND", &[])?;
    Ok(out)
}

fn decode_png(bytes: &[u8], limits: Limits) -> Result<DecodedImage> {
    if bytes.len() < 33 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(Error::InvalidPdf(
            "truncated or invalid PNG header".to_string(),
        ));
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut interlaced = false;
    let mut saw_ihdr = false;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    let mut idat: Vec<u8> = Vec::new();

    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start
            .checked_add(len)
            .and_then(|e| e.checked_add(4))
            .ok_or_else(|| Error::InvalidPdf("PNG chunk length overflow".to_string()))?;
        if data_end > bytes.len() {
            return Err(Error::InvalidPdf("truncated PNG chunk".to_string()));
        }
        let payload = &bytes[data_start..data_start + len];
        pos = data_end;

        match kind {
            b"IHDR" => {
                if payload.len() != 13 {
                    return Err(Error::InvalidPdf("invalid PNG IHDR length".to_string()));
                }
                width = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                height = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
                bit_depth = payload[8];
                color_type = payload[9];
                let compression = payload[10];
                let filter = payload[11];
                interlaced = payload[12] == 1;
                if compression != 0 || filter != 0 || payload[12] > 1 {
                    return Err(Error::InvalidPdf(
                        "unsupported PNG compression, filter or interlace method".to_string(),
                    ));
                }
                let known = match color_type {
                    0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
                    3 => matches!(bit_depth, 1 | 2 | 4 | 8),
                    _ => matches!(bit_depth, 8 | 16),
                };
                if !known {
                    return Err(Error::InvalidPdf(format!(
                        "unsupported PNG bit depth {bit_depth} for color type {color_type}"
                    )));
                }
                if !matches!(color_type, 0 | 2 | 3 | 4 | 6) {
                    return Err(Error::InvalidPdf(format!(
                        "unsupported PNG color type {color_type}"
                    )));
                }
                check_image_dims(width, height, limits)?;
                saw_ihdr = true;
            }
            b"PLTE" => {
                if !payload.len().is_multiple_of(3) || payload.len() > 256 * 3 {
                    return Err(Error::InvalidPdf("invalid PNG PLTE chunk".to_string()));
                }
                palette.clear();
                for &rgb in payload.as_chunks::<3>().0 {
                    palette.push(rgb);
                }
            }
            b"tRNS" => {
                trns = payload.to_vec();
            }
            b"IDAT" => {
                if idat.len().saturating_add(payload.len()) > limits.max_input_bytes {
                    return Err(Error::BudgetExceeded(
                        "PNG IDAT exceeds input limit".to_string(),
                    ));
                }
                idat.extend_from_slice(payload);
            }
            b"IEND" => break,
            _ => {}
        }
    }

    if !saw_ihdr || idat.is_empty() {
        return Err(Error::InvalidPdf("PNG missing IHDR or IDAT".to_string()));
    }
    let pixel_count = check_image_dims(width, height, limits)?;

    let samples_per_pixel: usize = match color_type {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => return Err(Error::InvalidPdf("unsupported PNG color type".to_string())),
    };
    let layout = Layout {
        width: width as usize,
        height: height as usize,
        depth: usize::from(bit_depth),
        samples: samples_per_pixel,
        interlaced,
        palette: color_type == 3,
    };
    let bytes_per_sample = layout.unpacked();
    let expected_raw = layout.stored()?;
    if expected_raw > limits.max_stream_bytes {
        return Err(Error::BudgetExceeded(format!(
            "PNG decoded scanlines ({expected_raw} bytes) exceed stream budget ({})",
            limits.max_stream_bytes
        )));
    }

    let raw = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&idat, expected_raw)
        .map_err(|_| {
            Error::InvalidPdf("PNG IDAT zlib decompression failed or exceeded budget".to_string())
        })?;
    if raw.len() != expected_raw {
        return Err(Error::InvalidPdf(format!(
            "PNG decompressed byte count mismatch: expected {expected_raw}, got {}",
            raw.len()
        )));
    }

    let unfiltered = layout.unpack(&raw)?;
    drop(raw);

    match color_type {
        0 => {
            if !trns.is_empty() && trns.len() != 2 {
                return Err(Error::InvalidPdf(
                    "invalid grayscale PNG tRNS chunk length (expected 2 bytes)".to_string(),
                ));
            }
            // A key wider than the depth matches no shade.
            let trns_key = (trns.len() == 2)
                .then(|| u16::from_be_bytes([trns[0], trns[1]]))
                .filter(|key| bit_depth == 16 || *key < 1 << bit_depth)
                .map(|key| layout.shade(key));
            let mut pixels = Vec::with_capacity(pixel_count);
            let mut alpha = trns_key.map(|_| Vec::with_capacity(pixel_count));
            let mut has_transparent = false;
            for chunk in unfiltered.chunks_exact(bytes_per_sample) {
                let sample_u16 = if bytes_per_sample == 2 {
                    u16::from_be_bytes([chunk[0], chunk[1]])
                } else {
                    u16::from(chunk[0])
                };
                pixels.push(chunk[0]);
                if let (Some(key), Some(a_buf)) = (trns_key, alpha.as_mut()) {
                    if sample_u16 == key {
                        a_buf.push(0);
                        has_transparent = true;
                    } else {
                        a_buf.push(255);
                    }
                }
            }
            Ok(DecodedImage {
                width,
                height,
                color: ImageColor::Gray,
                pixels,
                alpha: if has_transparent { alpha } else { None },
                raw_jpeg: None,
            })
        }
        2 => {
            if !trns.is_empty() && trns.len() != 6 {
                return Err(Error::InvalidPdf(
                    "invalid RGB PNG tRNS chunk length (expected 6 bytes)".to_string(),
                ));
            }
            let trns_key = (trns.len() == 6).then(|| {
                (
                    u16::from_be_bytes([trns[0], trns[1]]),
                    u16::from_be_bytes([trns[2], trns[3]]),
                    u16::from_be_bytes([trns[4], trns[5]]),
                )
            });
            let mut pixels = Vec::with_capacity(pixel_count * 3);
            let mut alpha = trns_key.map(|_| Vec::with_capacity(pixel_count));
            let mut has_transparent = false;
            for chunk in unfiltered.chunks_exact(3 * bytes_per_sample) {
                let (sr, sg, sb) = if bytes_per_sample == 2 {
                    (
                        u16::from_be_bytes([chunk[0], chunk[1]]),
                        u16::from_be_bytes([chunk[2], chunk[3]]),
                        u16::from_be_bytes([chunk[4], chunk[5]]),
                    )
                } else {
                    (
                        u16::from(chunk[0]),
                        u16::from(chunk[1]),
                        u16::from(chunk[2]),
                    )
                };
                pixels.push(chunk[0]);
                pixels.push(chunk[bytes_per_sample]);
                pixels.push(chunk[2 * bytes_per_sample]);
                if let (Some((kr, kg, kb)), Some(a_buf)) = (trns_key, alpha.as_mut()) {
                    if sr == kr && sg == kg && sb == kb {
                        a_buf.push(0);
                        has_transparent = true;
                    } else {
                        a_buf.push(255);
                    }
                }
            }
            Ok(DecodedImage {
                width,
                height,
                color: ImageColor::Rgb,
                pixels,
                alpha: if has_transparent { alpha } else { None },
                raw_jpeg: None,
            })
        }
        3 => {
            if palette.is_empty() {
                return Err(Error::InvalidPdf("indexed PNG missing PLTE".to_string()));
            }
            let mut pixels = Vec::with_capacity(pixel_count * 3);
            let mut alpha = if trns.is_empty() {
                None
            } else {
                Some(Vec::with_capacity(pixel_count))
            };
            for &idx in &unfiltered {
                let rgb = palette.get(usize::from(idx)).copied().ok_or_else(|| {
                    Error::InvalidPdf("PNG palette index out of range".to_string())
                })?;
                pixels.extend_from_slice(&rgb);
                if let Some(a) = alpha.as_mut() {
                    a.push(trns.get(usize::from(idx)).copied().unwrap_or(255));
                }
            }
            Ok(DecodedImage {
                width,
                height,
                color: ImageColor::Rgb,
                pixels,
                alpha,
                raw_jpeg: None,
            })
        }
        4 => {
            let mut pixels = Vec::with_capacity(pixel_count);
            let mut alpha = Vec::with_capacity(pixel_count);
            let mut has_alpha = false;
            for chunk in unfiltered.chunks_exact(2 * bytes_per_sample) {
                pixels.push(chunk[0]);
                let a = chunk[bytes_per_sample];
                if a != 255 {
                    has_alpha = true;
                }
                alpha.push(a);
            }
            Ok(DecodedImage {
                width,
                height,
                color: ImageColor::Gray,
                pixels,
                alpha: if has_alpha { Some(alpha) } else { None },
                raw_jpeg: None,
            })
        }
        6 => {
            let mut pixels = Vec::with_capacity(pixel_count * 3);
            let mut alpha = Vec::with_capacity(pixel_count);
            let mut has_alpha = false;
            for chunk in unfiltered.chunks_exact(4 * bytes_per_sample) {
                pixels.push(chunk[0]);
                pixels.push(chunk[bytes_per_sample]);
                pixels.push(chunk[2 * bytes_per_sample]);
                let a = chunk[3 * bytes_per_sample];
                if a != 255 {
                    has_alpha = true;
                }
                alpha.push(a);
            }
            Ok(DecodedImage {
                width,
                height,
                color: ImageColor::Rgb,
                pixels,
                alpha: if has_alpha { Some(alpha) } else { None },
                raw_jpeg: None,
            })
        }
        _ => unreachable!(),
    }
}

// ============================================================================
// JPEG inspector (lossless PDF /DCTDecode passthrough) & Baseline JFIF encoder
// ============================================================================

/// Only interpret APP markers before the compressed scan data.
pub(crate) fn jpeg_segments(bytes: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut tail = bytes.strip_prefix(b"\xff\xd8").unwrap_or_default();
    std::iter::from_fn(move || loop {
        tail = tail.strip_prefix(&[0xff])?;
        while tail.first() == Some(&0xff) {
            tail = &tail[1..];
        }
        let marker = *tail.first()?;
        tail = &tail[1..];
        match marker {
            0xd9 | 0xda => return None,
            0x01 | 0xd0..=0xd7 => continue,
            _ => {}
        }
        let len = usize::from(u16::from_be_bytes(tail.get(..2)?.try_into().ok()?));
        let body = tail.get(2..len)?;
        tail = tail.get(len..)?;
        return Some((marker, body));
    })
}

pub(crate) fn adobe_jpeg(bytes: &[u8]) -> bool {
    jpeg_segments(bytes).any(|(marker, body)| marker == 0xee && body.starts_with(b"Adobe"))
}

fn decode_jpeg_info(bytes: &[u8], limits: Limits) -> Result<DecodedImage> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err(Error::InvalidPdf("invalid JPEG SOI header".to_string()));
    }
    let mut pos = 2usize;
    while pos + 1 < bytes.len() {
        while pos < bytes.len() && bytes[pos] != 0xFF {
            pos += 1;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let marker = bytes[pos];
        pos += 1;
        if marker == 0xD9 || marker == 0xDA {
            break; // EOI or SOS
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue; // standalone markers
        }
        if pos + 2 > bytes.len() {
            return Err(Error::InvalidPdf(
                "truncated JPEG segment length".to_string(),
            ));
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            return Err(Error::InvalidPdf("invalid JPEG segment length".to_string()));
        }
        // SOF0..SOF3, SOF5..SOF7, SOF9..SOF11, SOF13..SOF15
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof {
            if seg_len < 8 {
                return Err(Error::InvalidPdf("truncated JPEG SOF segment".to_string()));
            }
            let precision = bytes[pos + 2];
            if precision != 8 {
                return Err(Error::InvalidPdf(format!(
                    "unsupported JPEG bit precision {precision} (expected 8)"
                )));
            }
            let height = u32::from(u16::from_be_bytes([bytes[pos + 3], bytes[pos + 4]]));
            let width = u32::from(u16::from_be_bytes([bytes[pos + 5], bytes[pos + 6]]));
            let comps = bytes[pos + 7];
            check_image_dims(width, height, limits)?;
            let color = match comps {
                1 => ImageColor::Gray,
                3 => ImageColor::Rgb,
                4 => ImageColor::Cmyk,
                _ => {
                    return Err(Error::InvalidPdf(format!(
                        "unsupported JPEG component count {comps}"
                    )))
                }
            };
            return Ok(DecodedImage {
                width,
                height,
                color,
                pixels: Vec::new(),
                alpha: None,
                raw_jpeg: Some(bytes.to_vec()),
            });
        }
        pos += seg_len;
    }
    Err(Error::InvalidPdf(
        "JPEG missing SOF frame header".to_string(),
    ))
}

// Standard ISO/IEC 10918-1 Annex K quantization tables (natural order).
const STD_LUMINANCE_QUANT: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

const STD_CHROMINANCE_QUANT: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

// Standard Annex K Huffman tables (BITS[16] + HUFFVAL).
const DC_LUM_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_LUM_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const DC_CHR_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_CHR_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const AC_LUM_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7D];
const AC_LUM_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
    0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5,
    0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2,
    0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

const AC_CHR_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const AC_CHR_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0,
    0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26,
    0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5,
    0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3,
    0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA,
    0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

fn build_huffman_encode_table(bits: &[u8; 16], vals: &[u8]) -> [(u16, u8); 256] {
    let mut table = [(0u16, 0u8); 256];
    let mut code = 0u16;
    let mut idx = 0usize;
    for (len_minus_1, &count) in bits.iter().enumerate() {
        let bit_len = (len_minus_1 + 1) as u8;
        for _ in 0..count {
            if idx < vals.len() {
                table[usize::from(vals[idx])] = (code, bit_len);
                idx += 1;
            }
            code = code.wrapping_add(1);
        }
        code <<= 1;
    }
    table
}

fn scale_quant_table(base: &[u8; 64], quality: u8) -> [u8; 64] {
    let q = u32::from(quality.clamp(1, 100));
    let scale = if q < 50 { 5000 / q } else { 200 - q * 2 };
    let mut out = [1u8; 64];
    for i in 0..64 {
        let v = (u32::from(base[i]) * scale + 50) / 100;
        out[i] = v.clamp(1, 255) as u8;
    }
    out
}

struct JpegBitWriter<'a> {
    out: &'a mut Vec<u8>,
    acc: u32,
    bits: u8,
}

impl<'a> JpegBitWriter<'a> {
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            acc: 0,
            bits: 0,
        }
    }

    fn write_bits(&mut self, value: u16, count: u8) {
        if count == 0 {
            return;
        }
        let mask = (1u32 << count) - 1;
        self.acc = (self.acc << count) | (u32::from(value) & mask);
        self.bits += count;
        while self.bits >= 8 {
            self.bits -= 8;
            let byte = ((self.acc >> self.bits) & 0xFF) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0x00); // JPEG byte stuffing
            }
        }
    }

    fn flush(&mut self) {
        if self.bits > 0 {
            let pad = 8 - self.bits;
            self.write_bits((1u16 << pad) - 1, pad);
        }
    }
}

fn jpeg_magnitude(val: i32) -> (u8, u16) {
    if val == 0 {
        return (0, 0);
    }
    let abs = val.unsigned_abs();
    let bits = (32 - abs.leading_zeros()) as u8;
    let encoded = if val > 0 {
        val as u16
    } else {
        ((1i32 << bits) - 1 + val) as u16
    };
    (bits, encoded)
}

fn fdct_8x8(block: &[f32; 64], cos_table: &[[f32; 8]; 8]) -> [f32; 64] {
    const INV_SQRT2: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let mut temp = [0.0f32; 64];
    // Horizontal 1D DCT
    for y in 0..8 {
        let row = y * 8;
        for u in 0..8 {
            let mut sum = 0.0f32;
            for x in 0..8 {
                sum += block[row + x] * cos_table[x][u];
            }
            let cu = if u == 0 { INV_SQRT2 } else { 1.0 };
            temp[row + u] = 0.5 * cu * sum;
        }
    }
    // Vertical 1D DCT
    let mut out = [0.0f32; 64];
    for u in 0..8 {
        for v in 0..8 {
            let mut sum = 0.0f32;
            for y in 0..8 {
                sum += temp[y * 8 + u] * cos_table[y][v];
            }
            let cv = if v == 0 { INV_SQRT2 } else { 1.0 };
            out[v * 8 + u] = 0.5 * cv * sum;
        }
    }
    out
}

fn encode_jpeg_block(
    block: &[f32; 64],
    cos_table: &[[f32; 8]; 8],
    quant: &[u8; 64],
    dc_table: &[(u16, u8); 256],
    ac_table: &[(u16, u8); 256],
    prev_dc: &mut i32,
    bw: &mut JpegBitWriter<'_>,
) {
    let dct = fdct_8x8(block, cos_table);
    let mut zz = [0i32; 64];
    for i in 0..64 {
        let idx = ZIGZAG[i];
        zz[i] = (dct[idx] / f32::from(quant[idx])).round() as i32;
    }

    // DC coefficient
    let diff = zz[0] - *prev_dc;
    *prev_dc = zz[0];
    let (dc_cat, dc_bits) = jpeg_magnitude(diff);
    let (h_code, h_len) = dc_table[usize::from(dc_cat)];
    bw.write_bits(h_code, h_len);
    bw.write_bits(dc_bits, dc_cat);

    // AC coefficients
    let mut last_nz = 63usize;
    while last_nz > 0 && zz[last_nz] == 0 {
        last_nz -= 1;
    }
    if last_nz == 0 {
        let (eob_code, eob_len) = ac_table[0x00];
        bw.write_bits(eob_code, eob_len);
        return;
    }
    let mut i = 1usize;
    while i <= last_nz {
        let mut zero_run = 0u8;
        while i <= last_nz && zz[i] == 0 {
            zero_run += 1;
            i += 1;
        }
        while zero_run >= 16 {
            let (zrl_code, zrl_len) = ac_table[0xF0];
            bw.write_bits(zrl_code, zrl_len);
            zero_run -= 16;
        }
        let (ac_cat, ac_bits) = jpeg_magnitude(zz[i]);
        let sym = (zero_run << 4) | ac_cat;
        let (code, len) = ac_table[usize::from(sym)];
        bw.write_bits(code, len);
        bw.write_bits(ac_bits, ac_cat);
        i += 1;
    }
    if last_nz < 63 {
        let (eob_code, eob_len) = ac_table[0x00];
        bw.write_bits(eob_code, eob_len);
    }
}

/// Encode RGBA8 pixels (alpha composited over white) as a standard Baseline JFIF JPEG (4:4:4 YCbCr).
pub fn encode_jpeg(width: u32, height: u32, rgba: &[u8], quality: u8) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(Error::InvalidPdf("cannot encode 0x0 JPEG".to_string()));
    }
    let w_u16 = u16::try_from(width)
        .map_err(|_| Error::BudgetExceeded("JPEG width exceeds 65535".to_string()))?;
    let h_u16 = u16::try_from(height)
        .map_err(|_| Error::BudgetExceeded("JPEG height exceeds 65535".to_string()))?;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| Error::BudgetExceeded("JPEG buffer length overflow".to_string()))?;
    if rgba.len() != expected {
        return Err(Error::InvalidPdf(format!(
            "RGBA length mismatch: expected {expected}, got {}",
            rgba.len()
        )));
    }

    let q_lum = scale_quant_table(&STD_LUMINANCE_QUANT, quality);
    let q_chr = scale_quant_table(&STD_CHROMINANCE_QUANT, quality);
    let dc_lum = build_huffman_encode_table(&DC_LUM_BITS, &DC_LUM_VALS);
    let dc_chr = build_huffman_encode_table(&DC_CHR_BITS, &DC_CHR_VALS);
    let ac_lum = build_huffman_encode_table(&AC_LUM_BITS, &AC_LUM_VALS);
    let ac_chr = build_huffman_encode_table(&AC_CHR_BITS, &AC_CHR_VALS);

    let mut cos_table = [[0.0f32; 8]; 8];
    for (x, row) in cos_table.iter_mut().enumerate() {
        for (u, cell) in row.iter_mut().enumerate() {
            *cell = (((2 * x + 1) * u) as f32 * std::f32::consts::PI / 16.0).cos();
        }
    }

    let mut out = Vec::with_capacity((width as usize * height as usize / 4).max(1024));
    // SOI
    out.extend_from_slice(&[0xFF, 0xD8]);
    // APP0 (JFIF 1.01)
    out.extend_from_slice(&[
        0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00,
        0x01, 0x00, 0x00,
    ]);
    // DQT (Luminance id=0, Chrominance id=1) in zigzag order
    for (id, qt) in [(0u8, &q_lum), (1u8, &q_chr)] {
        out.extend_from_slice(&[0xFF, 0xDB, 0x00, 67, id]);
        for &idx in &ZIGZAG {
            out.push(qt[idx]);
        }
    }
    // SOF0 (Baseline DCT, 8-bit, 3 components Y/Cb/Cr, 4:4:4 sampling 1x1)
    out.extend_from_slice(&[0xFF, 0xC0, 0x00, 17, 8]);
    out.extend_from_slice(&h_u16.to_be_bytes());
    out.extend_from_slice(&w_u16.to_be_bytes());
    out.extend_from_slice(&[
        3, // components
        1, 0x11, 0, // Y: 1x1, quant 0
        2, 0x11, 1, // Cb: 1x1, quant 1
        3, 0x11, 1, // Cr: 1x1, quant 1
    ]);
    // DHT (DC lum 0x00, AC lum 0x10, DC chr 0x01, AC chr 0x11)
    let dht_tables: [(u8, &[u8; 16], &[u8]); 4] = [
        (0x00, &DC_LUM_BITS, &DC_LUM_VALS),
        (0x10, &AC_LUM_BITS, &AC_LUM_VALS),
        (0x01, &DC_CHR_BITS, &DC_CHR_VALS),
        (0x11, &AC_CHR_BITS, &AC_CHR_VALS),
    ];
    for (id, bits, vals) in dht_tables {
        let len = (2 + 1 + 16 + vals.len()) as u16;
        out.extend_from_slice(&[0xFF, 0xC4]);
        out.extend_from_slice(&len.to_be_bytes());
        out.push(id);
        out.extend_from_slice(bits);
        out.extend_from_slice(vals);
    }
    // SOS
    out.extend_from_slice(&[
        0xFF, 0xDA, 0x00, 12, 3, // 3 components
        1, 0x00, // Y: DC 0, AC 0
        2, 0x11, // Cb: DC 1, AC 1
        3, 0x11, // Cr: DC 1, AC 1
        0x00, 0x3F, 0x00,
    ]);

    let w = width as usize;
    let h = height as usize;
    let mut prev_y = 0i32;
    let mut prev_cb = 0i32;
    let mut prev_cr = 0i32;
    let mut bw = JpegBitWriter::new(&mut out);

    let mut y_blk = [0.0f32; 64];
    let mut cb_blk = [0.0f32; 64];
    let mut cr_blk = [0.0f32; 64];

    for by in (0..h).step_by(8) {
        for bx in (0..w).step_by(8) {
            for dy in 0..8 {
                let py = (by + dy).min(h - 1);
                for dx in 0..8 {
                    let px = (bx + dx).min(w - 1);
                    let off = (py * w + px) * 4;
                    let a = f32::from(rgba[off + 3]) / 255.0;
                    // Composite over white if semi-transparent
                    let r = f32::from(rgba[off]) * a + 255.0 * (1.0 - a);
                    let g = f32::from(rgba[off + 1]) * a + 255.0 * (1.0 - a);
                    let b = f32::from(rgba[off + 2]) * a + 255.0 * (1.0 - a);
                    let i = dy * 8 + dx;
                    y_blk[i] = (0.299 * r + 0.587 * g + 0.114 * b) - 128.0;
                    cb_blk[i] = -0.168736 * r - 0.331264 * g + 0.5 * b;
                    cr_blk[i] = 0.5 * r - 0.418688 * g - 0.081312 * b;
                }
            }
            encode_jpeg_block(
                &y_blk,
                &cos_table,
                &q_lum,
                &dc_lum,
                &ac_lum,
                &mut prev_y,
                &mut bw,
            );
            encode_jpeg_block(
                &cb_blk,
                &cos_table,
                &q_chr,
                &dc_chr,
                &ac_chr,
                &mut prev_cb,
                &mut bw,
            );
            encode_jpeg_block(
                &cr_blk,
                &cos_table,
                &q_chr,
                &dc_chr,
                &ac_chr,
                &mut prev_cr,
                &mut bw,
            );
        }
    }
    bw.flush();
    // EOI
    out.extend_from_slice(&[0xFF, 0xD9]);
    Ok(out)
}

// ============================================================================
// Lossless WebP (VP8L) encoder & decoder
// ============================================================================

struct LsbBitWriter {
    bytes: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl LsbBitWriter {
    fn new(cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(cap),
            acc: 0,
            bits: 0,
        }
    }

    fn write(&mut self, value: u32, nbits: u32) {
        self.acc |= u64::from(value) << self.bits;
        self.bits += nbits;
        while self.bits >= 8 {
            self.bytes.push((self.acc & 0xFF) as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.bytes.push((self.acc & 0xFF) as u8);
        }
        self.bytes
    }
}

/// Write a valid VP8L normal prefix code where symbols `0..256` each have length 8 bits
/// (so symbol `s` encodes as `s.reverse_bits()`).
fn write_vp8l_flat_8bit_code(bw: &mut LsbBitWriter, has_extra_symbols: bool) {
    // Normal prefix code (is_simple = 0)
    bw.write(0, 1);
    // kCodeLengthCodeOrder = [17, 18, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
    // We need symbols `0` (index 2) and `8` (index 10) -> 11 entries -> num_code_lengths = 11 - 4 = 7.
    bw.write(7, 4);
    for idx in 0..11 {
        let len = if idx == 2 || idx == 10 { 1 } else { 0 };
        bw.write(len, 3);
    }
    if has_extra_symbols {
        // Limit to max_symbol = 256 so symbols 256..280 implicitly get code length 0.
        bw.write(1, 1); // use_max_symbol = 1
        bw.write(3, 3); // length_nbits = 2 + 2*3 = 8 bits
        bw.write(254, 8); // max_symbol = 2 + 254 = 256
    } else {
        bw.write(0, 1); // use_max_symbol = 0 (all 256 symbols)
    }
    // Canonical code-length Huffman: symbol 0 -> bit 0, symbol 8 -> bit 1.
    // Emit 256 ones -> all symbols 0..256 have code length 8.
    for _ in 0..256 {
        bw.write(1, 1);
    }
}

fn write_vp8l_single_symbol_code(bw: &mut LsbBitWriter, symbol: u8) {
    bw.write(1, 1); // is_simple = 1
    bw.write(0, 1); // num_symbols - 1 = 0 (1 symbol)
    if symbol <= 1 {
        bw.write(0, 1); // is_first_8bits = 0
        bw.write(u32::from(symbol), 1);
    } else {
        bw.write(1, 1); // is_first_8bits = 1
        bw.write(u32::from(symbol), 8);
    }
}

/// Encode straight RGBA8 pixels as a standard lossless WebP (`RIFF`/`WEBP`/`VP8L`) file.
pub fn encode_webp_lossless(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return Err(Error::InvalidPdf(format!(
            "VP8L dimensions {width}x{height} must be within 1..=16384"
        )));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| Error::BudgetExceeded("WebP buffer length overflow".to_string()))?;
    if rgba.len() != expected {
        return Err(Error::InvalidPdf(format!(
            "RGBA length mismatch: expected {expected}, got {}",
            rgba.len()
        )));
    }

    let has_alpha = rgba.as_chunks::<4>().0.iter().any(|px| px[3] != 255);

    let mut bw = LsbBitWriter::new(rgba.len() + 256);
    // VP8L signature + 32-bit header
    bw.write(0x2F, 8);
    let header = (width - 1) | ((height - 1) << 14) | (u32::from(has_alpha) << 28);
    bw.write(header, 32);

    // No transforms, no color cache, no meta prefix codes
    bw.write(0, 1);
    bw.write(0, 1);
    bw.write(0, 1);

    // 5 prefix codes: Green (280), Red (256), Blue (256), Alpha (256), Distance (40)
    write_vp8l_flat_8bit_code(&mut bw, true);
    write_vp8l_flat_8bit_code(&mut bw, false);
    write_vp8l_flat_8bit_code(&mut bw, false);
    if has_alpha {
        write_vp8l_flat_8bit_code(&mut bw, false);
    } else {
        write_vp8l_single_symbol_code(&mut bw, 255);
    }
    write_vp8l_single_symbol_code(&mut bw, 0);

    // Pixel stream: Green, Red, Blue, [Alpha] — canonical 8-bit codes are bit-reversed
    for px in rgba.as_chunks::<4>().0 {
        bw.write(u32::from(px[1].reverse_bits()), 8);
        bw.write(u32::from(px[0].reverse_bits()), 8);
        bw.write(u32::from(px[2].reverse_bits()), 8);
        if has_alpha {
            bw.write(u32::from(px[3].reverse_bits()), 8);
        }
    }

    let vp8l = bw.finish();
    let padded_vp8l = vp8l.len() + (vp8l.len() & 1);
    let riff_size = u32::try_from(4 + 8 + padded_vp8l)
        .map_err(|_| Error::BudgetExceeded("WebP file exceeds 4 GiB RIFF limit".to_string()))?;
    let vp8l_len = u32::try_from(vp8l.len())
        .map_err(|_| Error::BudgetExceeded("VP8L chunk exceeds u32".to_string()))?;

    let mut out = Vec::with_capacity(12 + 8 + padded_vp8l);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(b"VP8L");
    out.extend_from_slice(&vp8l_len.to_le_bytes());
    out.extend_from_slice(&vp8l);
    if !vp8l.len().is_multiple_of(2) {
        out.push(0);
    }
    Ok(out)
}

struct LsbBitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    acc: u64,
    bits: u32,
}

impl<'a> LsbBitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            acc: 0,
            bits: 0,
        }
    }

    fn refill(&mut self) {
        while self.bits <= 56 && self.byte_pos < self.data.len() {
            self.acc |= u64::from(self.data[self.byte_pos]) << self.bits;
            self.byte_pos += 1;
            self.bits += 8;
        }
    }

    fn read(&mut self, n: u32) -> Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        self.refill();
        if self.bits < n {
            return Err(Error::InvalidPdf(
                "unexpected EOF in VP8L bitstream".to_string(),
            ));
        }
        let val = (self.acc & ((1u64 << n) - 1)) as u32;
        self.acc >>= n;
        self.bits -= n;
        Ok(val)
    }

    fn peek(&mut self, n: u32) -> u32 {
        self.refill();
        (self.acc & ((1u64 << n) - 1)) as u32
    }

    fn drop_bits(&mut self, n: u32) -> Result<()> {
        if self.bits < n {
            return Err(Error::InvalidPdf(
                "unexpected EOF in VP8L bitstream".to_string(),
            ));
        }
        self.acc >>= n;
        self.bits -= n;
        Ok(())
    }
}

enum Vp8lPrefixCode {
    Single(u16),
    /// Lookup table indexed by `max_bits`-bit LSB-first window -> `(symbol, bit_len)`.
    Table {
        max_bits: u32,
        entries: Vec<(u16, u8)>,
    },
}

fn charge_vp8l_budget(work_budget: &mut usize, bytes: usize) -> Result<()> {
    if bytes > *work_budget {
        return Err(Error::BudgetExceeded(
            "VP8L decoder allocations exceed stream budget".to_string(),
        ));
    }
    *work_budget -= bytes;
    Ok(())
}

impl Vp8lPrefixCode {
    fn from_lengths(lengths: &[u8], work_budget: &mut usize) -> Result<Self> {
        let mut max_bits = 0u32;
        let mut non_zero = 0usize;
        let mut last_sym = 0u16;
        let mut bl_count = [0u32; 16];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 15 {
                return Err(Error::InvalidPdf(
                    "VP8L Huffman code length > 15".to_string(),
                ));
            }
            if len > 0 {
                non_zero += 1;
                last_sym = sym as u16;
                max_bits = max_bits.max(u32::from(len));
                bl_count[usize::from(len)] += 1;
            }
        }
        if non_zero == 0 {
            return Err(Error::InvalidPdf("empty VP8L Huffman tree".to_string()));
        }
        if non_zero == 1 {
            // Single-symbol canonical tree must have code length 1 (RFC 9649 §4.1).
            if max_bits != 1 {
                return Err(Error::InvalidPdf(
                    "invalid single-symbol VP8L Huffman code length".to_string(),
                ));
            }
            return Ok(Self::Single(last_sym));
        }

        // Verify exact canonical Kraft sum == 2^15 (rejects both over-subscribed and incomplete trees).
        let mut kraft: u32 = 0;
        for (bits, &cnt) in bl_count.iter().enumerate().skip(1) {
            kraft = kraft.saturating_add(cnt.saturating_mul(1u32 << (15 - bits)));
        }
        if kraft != (1u32 << 15) {
            return Err(Error::InvalidPdf(
                "invalid VP8L Huffman tree (incomplete or over-subscribed)".to_string(),
            ));
        }

        let mut next_code = [0u32; 16];
        let mut code = 0u32;
        for bits in 1..=15 {
            code = (code + bl_count[bits - 1]) << 1;
            next_code[bits] = code;
        }

        let table_size = 1usize << max_bits;
        let table_bytes = table_size
            .checked_mul(std::mem::size_of::<(u16, u8)>())
            .ok_or_else(|| Error::BudgetExceeded("VP8L Huffman table size overflow".to_string()))?;
        charge_vp8l_budget(work_budget, table_bytes)?;
        let mut entries = vec![(0u16, 0u8); table_size];
        for (sym, &len) in lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let c = next_code[usize::from(len)];
            next_code[usize::from(len)] += 1;
            let rev = (c.reverse_bits() >> (32 - u32::from(len))) as usize;
            let step = 1usize << len;
            let mut idx = rev;
            while idx < table_size {
                entries[idx] = (sym as u16, len);
                idx += step;
            }
        }
        Ok(Self::Table { max_bits, entries })
    }

    fn decode(&self, br: &mut LsbBitReader<'_>) -> Result<u16> {
        match self {
            Self::Single(sym) => Ok(*sym),
            Self::Table { max_bits, entries } => {
                let key = br.peek(*max_bits) as usize;
                let (sym, len) = entries[key];
                if len == 0 {
                    return Err(Error::InvalidPdf("invalid VP8L Huffman code".to_string()));
                }
                br.drop_bits(u32::from(len))?;
                Ok(sym)
            }
        }
    }
}

fn read_vp8l_prefix_code(
    br: &mut LsbBitReader<'_>,
    alphabet_size: usize,
    work_budget: &mut usize,
) -> Result<Vp8lPrefixCode> {
    const CL_ORDER: [usize; 19] = [
        17, 18, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
    ];
    let is_simple = br.read(1)?;
    if is_simple == 1 {
        let num_symbols = br.read(1)? + 1;
        let is_first_8bits = br.read(1)?;
        let sym0 = br.read(if is_first_8bits == 1 { 8 } else { 1 })? as u16;
        if usize::from(sym0) >= alphabet_size {
            return Err(Error::InvalidPdf(
                "VP8L simple prefix symbol exceeds alphabet size".to_string(),
            ));
        }
        if num_symbols == 1 {
            return Ok(Vp8lPrefixCode::Single(sym0));
        }
        let sym1 = br.read(8)? as u16;
        if usize::from(sym1) >= alphabet_size || sym1 == sym0 {
            return Err(Error::InvalidPdf(
                "VP8L simple prefix second symbol invalid or duplicate".to_string(),
            ));
        }
        charge_vp8l_budget(work_budget, alphabet_size)?;
        let mut lengths = vec![0u8; alphabet_size];
        lengths[usize::from(sym0)] = 1;
        lengths[usize::from(sym1)] = 1;
        return Vp8lPrefixCode::from_lengths(&lengths, work_budget);
    }

    let num_code_lengths = (br.read(4)? + 4) as usize;
    if num_code_lengths > 19 {
        return Err(Error::InvalidPdf("VP8L num_code_lengths > 19".to_string()));
    }
    let mut cl_lengths = [0u8; 19];
    for &cl_idx in CL_ORDER.iter().take(num_code_lengths) {
        cl_lengths[cl_idx] = br.read(3)? as u8;
    }
    let cl_tree = Vp8lPrefixCode::from_lengths(&cl_lengths, work_budget)?;

    let max_symbol = if br.read(1)? == 1 {
        let length_nbits = 2 + 2 * br.read(3)?;
        let ms = (2 + br.read(length_nbits)?) as usize;
        if ms > alphabet_size {
            return Err(Error::InvalidPdf(
                "VP8L max_symbol exceeds alphabet".to_string(),
            ));
        }
        ms
    } else {
        alphabet_size
    };

    charge_vp8l_budget(work_budget, alphabet_size)?;
    let mut lengths = vec![0u8; alphabet_size];
    let mut sym = 0usize;
    let mut prev_len = 8u8;
    let mut remaining = max_symbol;
    while sym < alphabet_size && remaining > 0 {
        remaining -= 1;
        let code = cl_tree.decode(br)?;
        match code {
            0..=15 => {
                lengths[sym] = code as u8;
                if code != 0 {
                    prev_len = code as u8;
                }
                sym += 1;
            }
            16 => {
                let repeat = (br.read(2)? + 3) as usize;
                for _ in 0..repeat {
                    if sym >= alphabet_size {
                        return Err(Error::InvalidPdf(
                            "VP8L repeat overflows alphabet".to_string(),
                        ));
                    }
                    lengths[sym] = prev_len;
                    sym += 1;
                }
            }
            17 => {
                let repeat = (br.read(3)? + 3) as usize;
                sym = sym.saturating_add(repeat);
                if sym > alphabet_size {
                    return Err(Error::InvalidPdf(
                        "VP8L zero-repeat overflows alphabet".to_string(),
                    ));
                }
            }
            18 => {
                let repeat = (br.read(7)? + 11) as usize;
                sym = sym.saturating_add(repeat);
                if sym > alphabet_size {
                    return Err(Error::InvalidPdf(
                        "VP8L long zero-repeat overflows alphabet".to_string(),
                    ));
                }
            }
            _ => {
                return Err(Error::InvalidPdf(
                    "invalid VP8L code-length symbol".to_string(),
                ))
            }
        }
    }
    Vp8lPrefixCode::from_lengths(&lengths, work_budget)
}

fn decode_vp8l_length_or_dist(br: &mut LsbBitReader<'_>, prefix_code: u16) -> Result<usize> {
    if prefix_code >= 40 {
        return Err(Error::InvalidPdf(
            "VP8L LZ77 prefix code out of bounds (>= 40)".to_string(),
        ));
    }
    if prefix_code < 4 {
        return Ok(usize::from(prefix_code) + 1);
    }
    let extra_bits = u32::from((prefix_code - 2) >> 1);
    let offset = (2 + usize::from(prefix_code & 1)) << extra_bits;
    let extra = br.read(extra_bits)? as usize;
    Ok(offset + extra + 1)
}

struct Vp8lPrefixGroup {
    green: Vp8lPrefixCode,
    red: Vp8lPrefixCode,
    blue: Vp8lPrefixCode,
    alpha: Vp8lPrefixCode,
    dist: Vp8lPrefixCode,
}

enum Vp8lTransform {
    Predictor {
        size_bits: u32,
        blocks_w: usize,
        data: Vec<u32>,
    },
    Color {
        size_bits: u32,
        blocks_w: usize,
        data: Vec<u32>,
    },
    SubtractGreen,
    ColorIndexing {
        orig_width: usize,
        bits_per_pixel: u32,
        palette: Vec<u32>,
    },
}

fn vp8l_sub_size(dim: usize, size_bits: u32) -> usize {
    (dim + (1usize << size_bits) - 1) >> size_bits
}

fn decode_vp8l_image_stream(
    br: &mut LsbBitReader<'_>,
    width: usize,
    height: usize,
    is_top_level: bool,
    work_budget: &mut usize,
) -> Result<Vec<u32>> {
    let pixel_count = width
        .checked_mul(height)
        .ok_or_else(|| Error::BudgetExceeded("VP8L image dimensions overflow".to_string()))?;
    let bytes_needed = pixel_count
        .checked_mul(4)
        .ok_or_else(|| Error::BudgetExceeded("VP8L pixel buffer overflow".to_string()))?;
    charge_vp8l_budget(work_budget, bytes_needed)?;

    let color_cache_bits = if br.read(1)? == 1 {
        let bits = br.read(4)?;
        if !(1..=11).contains(&bits) {
            return Err(Error::InvalidPdf(
                "invalid VP8L color cache bits".to_string(),
            ));
        }
        bits
    } else {
        0
    };
    let mut color_cache = if color_cache_bits > 0 {
        let cache_len = 1usize << color_cache_bits;
        charge_vp8l_budget(work_budget, cache_len.saturating_mul(4))?;
        vec![0u32; cache_len]
    } else {
        Vec::new()
    };

    // Optional meta prefix codes (entropy image) on top-level image.
    let (huffman_bits, meta_w, meta_img, num_groups) = if is_top_level && br.read(1)? == 1 {
        let hbits = br.read(3)? + 2;
        let mw = vp8l_sub_size(width, hbits);
        let mh = vp8l_sub_size(height, hbits);
        let mimg = decode_vp8l_image_stream(br, mw, mh, false, work_budget)?;
        let mut max_gid = 0usize;
        for &px in &mimg {
            let gid = ((px >> 8) & 0xFFFF) as usize;
            max_gid = max_gid.max(gid);
        }
        let n_groups = max_gid + 1;
        if n_groups > 4096 {
            return Err(Error::BudgetExceeded(
                "VP8L meta prefix group count exceeds budget".to_string(),
            ));
        }
        (hbits, mw, Some(mimg), n_groups)
    } else {
        (0u32, 0usize, None, 1usize)
    };

    let green_alphabet = 256
        + 24
        + if color_cache_bits > 0 {
            1usize << color_cache_bits
        } else {
            0
        };
    let groups_bytes = num_groups
        .checked_mul(std::mem::size_of::<Vp8lPrefixGroup>())
        .ok_or_else(|| Error::BudgetExceeded("VP8L prefix group table overflow".to_string()))?;
    charge_vp8l_budget(work_budget, groups_bytes)?;
    let mut groups = Vec::with_capacity(num_groups);
    for _ in 0..num_groups {
        groups.push(Vp8lPrefixGroup {
            green: read_vp8l_prefix_code(br, green_alphabet, work_budget)?,
            red: read_vp8l_prefix_code(br, 256, work_budget)?,
            blue: read_vp8l_prefix_code(br, 256, work_budget)?,
            alpha: read_vp8l_prefix_code(br, 256, work_budget)?,
            dist: read_vp8l_prefix_code(br, 40, work_budget)?,
        });
    }

    let mut argb = Vec::with_capacity(pixel_count);
    while argb.len() < pixel_count {
        let group = if let Some(ref mimg) = meta_img {
            let pos = argb.len();
            let x = pos % width;
            let y = pos / width;
            let mpx = mimg[(y >> huffman_bits) * meta_w + (x >> huffman_bits)];
            let gid = ((mpx >> 8) & 0xFFFF) as usize;
            &groups[gid]
        } else {
            &groups[0]
        };

        let sym = group.green.decode(br)?;
        if sym < 256 {
            let g = sym as u8;
            let r = group.red.decode(br)? as u8;
            let b = group.blue.decode(br)? as u8;
            let a = group.alpha.decode(br)? as u8;
            let px =
                (u32::from(a) << 24) | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
            argb.push(px);
            if color_cache_bits > 0 {
                let hash = (px.wrapping_mul(0x1E35_A7BD)) >> (32 - color_cache_bits);
                color_cache[hash as usize] = px;
            }
        } else if sym < 256 + 24 {
            let length = decode_vp8l_length_or_dist(br, sym - 256)?;
            let dist_sym = group.dist.decode(br)?;
            let dist_code_val = decode_vp8l_length_or_dist(br, dist_sym)?;
            let dist = vp8l_plane_code_to_distance(width, dist_code_val);
            if dist == 0 || dist > argb.len() {
                return Err(Error::InvalidPdf(
                    "invalid VP8L backward distance".to_string(),
                ));
            }
            if length > pixel_count.saturating_sub(argb.len()) {
                return Err(Error::InvalidPdf(
                    "VP8L backward copy length exceeds remaining image pixels".to_string(),
                ));
            }
            for _ in 0..length {
                let px = argb[argb.len() - dist];
                argb.push(px);
                if color_cache_bits > 0 {
                    let hash = (px.wrapping_mul(0x1E35_A7BD)) >> (32 - color_cache_bits);
                    color_cache[hash as usize] = px;
                }
            }
        } else {
            let idx = usize::from(sym - 280);
            let px = *color_cache.get(idx).ok_or_else(|| {
                Error::InvalidPdf("VP8L color cache index out of bounds".to_string())
            })?;
            argb.push(px);
        }
    }
    Ok(argb)
}

fn vp8l_add_pixels(a: u32, b: u32) -> u32 {
    let aa = ((a >> 24) as u8).wrapping_add((b >> 24) as u8);
    let ar = ((a >> 16) as u8).wrapping_add((b >> 16) as u8);
    let ag = ((a >> 8) as u8).wrapping_add((b >> 8) as u8);
    let ab = (a as u8).wrapping_add(b as u8);
    (u32::from(aa) << 24) | (u32::from(ar) << 16) | (u32::from(ag) << 8) | u32::from(ab)
}

fn vp8l_avg2(a: u32, b: u32) -> u32 {
    let ch = |shift: u32| -> u32 {
        let va = (a >> shift) & 0xFF;
        let vb = (b >> shift) & 0xFF;
        ((va + vb) >> 1) << shift
    };
    ch(24) | ch(16) | ch(8) | ch(0)
}

fn vp8l_clamp_add_sub_full(a: u32, b: u32, c: u32) -> u32 {
    let ch = |shift: u32| -> u32 {
        let va = ((a >> shift) & 0xFF) as i32;
        let vb = ((b >> shift) & 0xFF) as i32;
        let vc = ((c >> shift) & 0xFF) as i32;
        ((va + vb - vc).clamp(0, 255) as u32) << shift
    };
    ch(24) | ch(16) | ch(8) | ch(0)
}

fn vp8l_clamp_add_sub_half(a: u32, b: u32) -> u32 {
    let ch = |shift: u32| -> u32 {
        let va = ((a >> shift) & 0xFF) as i32;
        let vb = ((b >> shift) & 0xFF) as i32;
        ((va + (va - vb) / 2).clamp(0, 255) as u32) << shift
    };
    ch(24) | ch(16) | ch(8) | ch(0)
}

fn vp8l_select(left: u32, top: u32, top_left: u32) -> u32 {
    let mut pa = 0i32;
    let mut pb = 0i32;
    for shift in [0, 8, 16, 24] {
        let l = ((left >> shift) & 0xFF) as i32;
        let t = ((top >> shift) & 0xFF) as i32;
        let tl = ((top_left >> shift) & 0xFF) as i32;
        let p = l + t - tl;
        pa += (p - l).abs();
        pb += (p - t).abs();
    }
    if pa <= pb {
        left
    } else {
        top
    }
}

fn vp8l_color_transform_delta(t: i8, c: i8) -> u8 {
    ((i32::from(t) * i32::from(c)) >> 5) as u8
}

fn decode_webp(bytes: &[u8], limits: Limits) -> Result<DecodedImage> {
    if bytes.len() < 20 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return Err(Error::InvalidPdf("invalid WebP RIFF header".to_string()));
    }
    let mut pos = 12usize;
    let mut vp8l_payload: Option<&[u8]> = None;
    while pos + 8 <= bytes.len() {
        let fourcc = &bytes[pos..pos + 4];
        let chunk_len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let start = pos + 8;
        let end = start
            .checked_add(chunk_len)
            .ok_or_else(|| Error::InvalidPdf("WebP chunk length overflow".to_string()))?;
        if end > bytes.len() {
            return Err(Error::InvalidPdf("truncated WebP chunk".to_string()));
        }
        if fourcc == b"VP8L" {
            vp8l_payload = Some(&bytes[start..end]);
            break;
        }
        pos = end + (chunk_len & 1);
    }

    let vp8l = vp8l_payload.ok_or_else(|| {
        Error::InvalidPdf(
            "only lossless WebP (VP8L) is supported for direct PDF import".to_string(),
        )
    })?;
    if vp8l.len() < 5 || vp8l[0] != 0x2F {
        return Err(Error::InvalidPdf("invalid VP8L signature".to_string()));
    }
    let header = u32::from_le_bytes([vp8l[1], vp8l[2], vp8l[3], vp8l[4]]);
    let width = (header & 0x3FFF) + 1;
    let height = ((header >> 14) & 0x3FFF) + 1;
    let version = (header >> 29) & 0x7;
    if version != 0 {
        return Err(Error::InvalidPdf(format!(
            "unsupported VP8L version {version}"
        )));
    }
    let pixel_count = check_image_dims(width, height, limits)?;
    if pixel_count.saturating_mul(4) > limits.max_stream_bytes {
        return Err(Error::BudgetExceeded(
            "WebP RGBA buffer exceeds stream budget".to_string(),
        ));
    }

    let mut br = LsbBitReader::new(&vp8l[5..]);
    let mut cur_width = width as usize;
    let cur_height = height as usize;
    let mut seen_transforms = [false; 4];
    let mut transforms: Vec<Vp8lTransform> = Vec::new();
    // Aggregate work budget across main image + sub-transform images (2x stream budget).
    let mut work_budget = limits.max_stream_bytes.saturating_mul(2);

    while br.read(1)? == 1 {
        let t_type = br.read(2)? as usize;
        if seen_transforms[t_type] {
            return Err(Error::InvalidPdf(
                "duplicate VP8L transform type".to_string(),
            ));
        }
        seen_transforms[t_type] = true;
        match t_type {
            0 => {
                let size_bits = br.read(3)? + 2;
                let bw = vp8l_sub_size(cur_width, size_bits);
                let bh = vp8l_sub_size(cur_height, size_bits);
                let data = decode_vp8l_image_stream(&mut br, bw, bh, false, &mut work_budget)?;
                transforms.push(Vp8lTransform::Predictor {
                    size_bits,
                    blocks_w: bw,
                    data,
                });
            }
            1 => {
                let size_bits = br.read(3)? + 2;
                let bw = vp8l_sub_size(cur_width, size_bits);
                let bh = vp8l_sub_size(cur_height, size_bits);
                let data = decode_vp8l_image_stream(&mut br, bw, bh, false, &mut work_budget)?;
                transforms.push(Vp8lTransform::Color {
                    size_bits,
                    blocks_w: bw,
                    data,
                });
            }
            2 => {
                transforms.push(Vp8lTransform::SubtractGreen);
            }
            3 => {
                let table_size = (br.read(8)? + 1) as usize;
                let mut palette =
                    decode_vp8l_image_stream(&mut br, table_size, 1, false, &mut work_budget)?;
                for i in 1..palette.len() {
                    palette[i] = vp8l_add_pixels(palette[i], palette[i - 1]);
                }
                let bits_per_pixel = if table_size <= 2 {
                    1
                } else if table_size <= 4 {
                    2
                } else if table_size <= 16 {
                    4
                } else {
                    8
                };
                let orig_width = cur_width;
                let width_bits = match bits_per_pixel {
                    1 => 3,
                    2 => 2,
                    4 => 1,
                    _ => 0,
                };
                cur_width = vp8l_sub_size(cur_width, width_bits);
                transforms.push(Vp8lTransform::ColorIndexing {
                    orig_width,
                    bits_per_pixel,
                    palette,
                });
            }
            _ => unreachable!(),
        }
    }

    let mut argb =
        decode_vp8l_image_stream(&mut br, cur_width, cur_height, true, &mut work_budget)?;
    let mut img_w = cur_width;

    // Apply inverse transforms in reverse order (RFC 9649 §3).
    for tr in transforms.into_iter().rev() {
        match tr {
            Vp8lTransform::SubtractGreen => {
                for px in &mut argb {
                    let a = *px & 0xFF00_0000;
                    let g = ((*px >> 8) & 0xFF) as u8;
                    let r = (((*px >> 16) & 0xFF) as u8).wrapping_add(g);
                    let b = ((*px & 0xFF) as u8).wrapping_add(g);
                    *px = a | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
                }
            }
            Vp8lTransform::Color {
                size_bits,
                blocks_w,
                data,
            } => {
                for y in 0..cur_height {
                    for x in 0..img_w {
                        let m = data[(y >> size_bits) * blocks_w + (x >> size_bits)];
                        let g_to_r = (m & 0xFF) as i8;
                        let g_to_b = ((m >> 8) & 0xFF) as i8;
                        let r_to_b = ((m >> 16) & 0xFF) as i8;
                        let px = argb[y * img_w + x];
                        let a = px & 0xFF00_0000;
                        let g = ((px >> 8) & 0xFF) as u8;
                        let mut r = ((px >> 16) & 0xFF) as u8;
                        let mut b = (px & 0xFF) as u8;
                        r = r.wrapping_add(vp8l_color_transform_delta(g_to_r, g as i8));
                        b = b.wrapping_add(vp8l_color_transform_delta(g_to_b, g as i8));
                        b = b.wrapping_add(vp8l_color_transform_delta(r_to_b, r as i8));
                        argb[y * img_w + x] =
                            a | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
                    }
                }
            }
            Vp8lTransform::Predictor {
                size_bits,
                blocks_w,
                data,
            } => {
                if !argb.is_empty() {
                    argb[0] = vp8l_add_pixels(argb[0], 0xFF00_0000);
                }
                for x in 1..img_w {
                    argb[x] = vp8l_add_pixels(argb[x], argb[x - 1]);
                }
                for y in 1..cur_height {
                    argb[y * img_w] = vp8l_add_pixels(argb[y * img_w], argb[(y - 1) * img_w]);
                    for x in 1..img_w {
                        let mode = ((data[(y >> size_bits) * blocks_w + (x >> size_bits)] >> 8)
                            & 0xFF) as u8;
                        let left = argb[y * img_w + x - 1];
                        let top = argb[(y - 1) * img_w + x];
                        let tl = argb[(y - 1) * img_w + x - 1];
                        let tr_px = if x + 1 < img_w {
                            argb[(y - 1) * img_w + x + 1]
                        } else {
                            argb[y * img_w]
                        };
                        let pred = match mode {
                            0 => 0xFF00_0000,
                            1 => left,
                            2 => top,
                            3 => tr_px,
                            4 => tl,
                            5 => vp8l_avg2(vp8l_avg2(left, tr_px), top),
                            6 => vp8l_avg2(left, tl),
                            7 => vp8l_avg2(left, top),
                            8 => vp8l_avg2(tl, top),
                            9 => vp8l_avg2(top, tr_px),
                            10 => vp8l_avg2(vp8l_avg2(left, tl), vp8l_avg2(top, tr_px)),
                            11 => vp8l_select(left, top, tl),
                            12 => vp8l_clamp_add_sub_full(left, top, tl),
                            13 => vp8l_clamp_add_sub_half(vp8l_avg2(left, top), tl),
                            _ => {
                                return Err(Error::InvalidPdf(format!(
                                    "invalid VP8L predictor mode {mode}"
                                )));
                            }
                        };
                        argb[y * img_w + x] = vp8l_add_pixels(argb[y * img_w + x], pred);
                    }
                }
            }
            Vp8lTransform::ColorIndexing {
                orig_width,
                bits_per_pixel,
                palette,
            } => {
                let unpacked_pixels = orig_width.checked_mul(cur_height).ok_or_else(|| {
                    Error::BudgetExceeded("VP8L color-indexing overflow".to_string())
                })?;
                let unpacked_bytes = unpacked_pixels.checked_mul(4).ok_or_else(|| {
                    Error::BudgetExceeded("VP8L color-indexing byte overflow".to_string())
                })?;
                charge_vp8l_budget(&mut work_budget, unpacked_bytes)?;
                let mut unpacked = vec![0u32; unpacked_pixels];
                let mask = (1u32 << bits_per_pixel) - 1;
                let pixels_per_slot = (8 / bits_per_pixel) as usize;
                for y in 0..cur_height {
                    for x in 0..orig_width {
                        let packed = argb[y * img_w + x / pixels_per_slot];
                        let green_byte = (packed >> 8) & 0xFF;
                        let shift = (x % pixels_per_slot) as u32 * bits_per_pixel;
                        let idx = ((green_byte >> shift) & mask) as usize;
                        unpacked[y * orig_width + x] = palette.get(idx).copied().unwrap_or(0);
                    }
                }
                argb = unpacked;
                img_w = orig_width;
            }
        }
    }

    let mut pixels = Vec::with_capacity(pixel_count * 3);
    let mut alpha = Vec::with_capacity(pixel_count);
    let mut has_alpha = false;
    for px in argb {
        let a = ((px >> 24) & 0xFF) as u8;
        let r = ((px >> 16) & 0xFF) as u8;
        let g = ((px >> 8) & 0xFF) as u8;
        let b = (px & 0xFF) as u8;
        pixels.push(r);
        pixels.push(g);
        pixels.push(b);
        if a != 255 {
            has_alpha = true;
        }
        alpha.push(a);
    }

    Ok(DecodedImage {
        width,
        height,
        color: ImageColor::Rgb,
        pixels,
        alpha: if has_alpha { Some(alpha) } else { None },
        raw_jpeg: None,
    })
}

fn vp8l_plane_code_to_distance(xsize: usize, plane_code: usize) -> usize {
    const DIST_MAP: [(i8, i8); 120] = [
        (0, 1),
        (1, 0),
        (1, 1),
        (-1, 1),
        (0, 2),
        (2, 0),
        (1, 2),
        (-1, 2),
        (2, 1),
        (-2, 1),
        (2, 2),
        (-2, 2),
        (0, 3),
        (3, 0),
        (1, 3),
        (-1, 3),
        (3, 1),
        (-3, 1),
        (2, 3),
        (-2, 3),
        (3, 2),
        (-3, 2),
        (0, 4),
        (4, 0),
        (1, 4),
        (-1, 4),
        (4, 1),
        (-4, 1),
        (3, 3),
        (-3, 3),
        (2, 4),
        (-2, 4),
        (4, 2),
        (-4, 2),
        (0, 5),
        (3, 4),
        (-3, 4),
        (4, 3),
        (-4, 3),
        (5, 0),
        (1, 5),
        (-1, 5),
        (5, 1),
        (-5, 1),
        (2, 5),
        (-2, 5),
        (5, 2),
        (-5, 2),
        (4, 4),
        (-4, 4),
        (3, 5),
        (-3, 5),
        (5, 3),
        (-5, 3),
        (0, 6),
        (6, 0),
        (1, 6),
        (-1, 6),
        (6, 1),
        (-6, 1),
        (2, 6),
        (-2, 6),
        (6, 2),
        (-6, 2),
        (4, 5),
        (-4, 5),
        (5, 4),
        (-5, 4),
        (3, 6),
        (-3, 6),
        (6, 3),
        (-6, 3),
        (0, 7),
        (7, 0),
        (1, 7),
        (-1, 7),
        (5, 5),
        (-5, 5),
        (7, 1),
        (-7, 1),
        (4, 6),
        (-4, 6),
        (6, 4),
        (-6, 4),
        (2, 7),
        (-2, 7),
        (7, 2),
        (-7, 2),
        (3, 7),
        (-3, 7),
        (7, 3),
        (-7, 3),
        (5, 6),
        (-5, 6),
        (6, 5),
        (-6, 5),
        (8, 0),
        (4, 7),
        (-4, 7),
        (7, 4),
        (-7, 4),
        (8, 1),
        (8, 2),
        (6, 6),
        (-6, 6),
        (8, 3),
        (5, 7),
        (-5, 7),
        (7, 5),
        (-7, 5),
        (8, 4),
        (6, 7),
        (-6, 7),
        (7, 6),
        (-7, 6),
        (8, 5),
        (7, 7),
        (-7, 7),
        (8, 6),
        (8, 7),
    ];
    if plane_code > 120 {
        return plane_code - 120;
    }
    let (dx, dy) = DIST_MAP[plane_code - 1];
    let dist = isize::from(dy) * (xsize as isize) + isize::from(dx);
    if dist < 1 {
        1
    } else {
        dist as usize
    }
}

// ============================================================================
// Baseline TIFF decoder (Uncompressed, PackBits, Deflate; Gray & RGB/RGBA)
// ============================================================================

fn read_u16_endian(bytes: &[u8], off: usize, le: bool) -> Result<u16> {
    let slice = bytes
        .get(off..off + 2)
        .ok_or_else(|| Error::InvalidPdf("truncated TIFF u16".to_string()))?;
    Ok(if le {
        u16::from_le_bytes([slice[0], slice[1]])
    } else {
        u16::from_be_bytes([slice[0], slice[1]])
    })
}

fn read_u32_endian(bytes: &[u8], off: usize, le: bool) -> Result<u32> {
    let slice = bytes
        .get(off..off + 4)
        .ok_or_else(|| Error::InvalidPdf("truncated TIFF u32".to_string()))?;
    Ok(if le {
        u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
    } else {
        u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]])
    })
}

/// TIFF and EXIF store resolution as two rational numbers in the first directory.
pub(crate) fn tiff_density(bytes: &[u8]) -> Option<(f32, f32)> {
    let le = match bytes.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let short = |data: &[u8], off| read_u16_endian(data, off, le).ok();
    let long = |data: &[u8], off| read_u32_endian(data, off, le).ok();
    if short(bytes, 2)? != 42 {
        return None;
    }
    let table = bytes.get(long(bytes, 4)? as usize..)?;
    let count = usize::from(short(table, 0)?);
    let entries = table.get(2..2 + 12 * count)?;
    let (mut x, mut y, mut factor) = (None, None, 1.);
    for entry in entries.as_chunks::<12>().0.iter() {
        if long(entry, 4)? != 1 {
            continue;
        }
        match (short(entry, 0)?, short(entry, 2)?) {
            (tag @ (282 | 283), 5) => {
                let pair = bytes.get(long(entry, 8)? as usize..)?;
                let denominator = long(pair, 4)?;
                if denominator == 0 {
                    return None;
                }
                let value = long(pair, 0)? as f32 / denominator as f32;
                if tag == 282 {
                    x = Some(value);
                } else {
                    y = Some(value);
                }
            }
            (296, 3) => {
                factor = match short(entry, 8)? {
                    2 => 1.,
                    3 => 2.54,
                    _ => return None,
                }
            }
            _ => {}
        }
    }
    let (x, y) = (x? * factor, y? * factor);
    (x > 0. && y > 0.).then_some((x, y))
}

fn read_tiff_u32_array(
    bytes: &[u8],
    le: bool,
    field_type: u16,
    count: u32,
    val_off: usize,
) -> Result<Vec<u32>> {
    let count_usize = count as usize;
    if count_usize > 65_536 {
        return Err(Error::BudgetExceeded(
            "TIFF tag array too large".to_string(),
        ));
    }
    let elem_size: usize = match field_type {
        3 => 2, // SHORT
        4 => 4, // LONG
        _ => {
            return Err(Error::InvalidPdf(format!(
                "unsupported TIFF integer field type {field_type}"
            )))
        }
    };
    let total_bytes = elem_size * count_usize;
    let base = if total_bytes <= 4 {
        val_off
    } else {
        read_u32_endian(bytes, val_off, le)? as usize
    };
    let mut out = Vec::with_capacity(count_usize);
    for i in 0..count_usize {
        let off = base + i * elem_size;
        let v = if elem_size == 2 {
            u32::from(read_u16_endian(bytes, off, le)?)
        } else {
            read_u32_endian(bytes, off, le)?
        };
        out.push(v);
    }
    Ok(out)
}

fn decode_packbits(src: &[u8], max_out: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < src.len() {
        let header = src[i] as i8;
        i += 1;
        if header >= 0 {
            let count = usize::from(header as u8) + 1;
            if i + count > src.len() {
                return Err(Error::InvalidPdf(
                    "truncated TIFF PackBits literal run".to_string(),
                ));
            }
            if out.len().saturating_add(count) > max_out {
                return Err(Error::BudgetExceeded(
                    "TIFF PackBits exceeded stream budget".to_string(),
                ));
            }
            out.extend_from_slice(&src[i..i + count]);
            i += count;
        } else if header != -128 {
            let count = usize::from((-i16::from(header)) as u8) + 1;
            if i >= src.len() {
                return Err(Error::InvalidPdf(
                    "truncated TIFF PackBits repeat run".to_string(),
                ));
            }
            if out.len().saturating_add(count) > max_out {
                return Err(Error::BudgetExceeded(
                    "TIFF PackBits exceeded stream budget".to_string(),
                ));
            }
            let val = src[i];
            i += 1;
            out.resize(out.len() + count, val);
        }
    }
    Ok(out)
}

fn decode_tiff(bytes: &[u8], limits: Limits) -> Result<DecodedImage> {
    if bytes.len() < 8 {
        return Err(Error::InvalidPdf("truncated TIFF header".to_string()));
    }
    let le = match &bytes[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => {
            return Err(Error::InvalidPdf(
                "invalid TIFF byte-order mark".to_string(),
            ))
        }
    };
    if read_u16_endian(bytes, 2, le)? != 42 {
        return Err(Error::InvalidPdf("invalid TIFF magic number".to_string()));
    }
    let ifd_off = read_u32_endian(bytes, 4, le)? as usize;
    let entry_count = usize::from(read_u16_endian(bytes, ifd_off, le)?);
    if entry_count > 1024 {
        return Err(Error::BudgetExceeded(
            "TIFF IFD entry count too large".to_string(),
        ));
    }

    let mut width = 0u32;
    let mut height = 0u32;
    let mut bits_per_sample: Vec<u32> = vec![8];
    let mut compression = 1u32;
    let mut photometric = 1u32;
    let mut strip_offsets: Vec<u32> = Vec::new();
    let mut strip_counts: Vec<u32> = Vec::new();
    let mut samples_per_pixel = 1u32;
    let mut planar_config = 1u32;
    let mut predictor = 1u32;
    let mut extra_samples: Vec<u32> = Vec::new();

    for idx in 0..entry_count {
        let off = ifd_off + 2 + idx * 12;
        if off + 12 > bytes.len() {
            return Err(Error::InvalidPdf("truncated TIFF IFD entry".to_string()));
        }
        let tag = read_u16_endian(bytes, off, le)?;
        let ftype = read_u16_endian(bytes, off + 2, le)?;
        let count = read_u32_endian(bytes, off + 4, le)?;
        let val_off = off + 8;

        match tag {
            256 => {
                if let Some(&v) = read_tiff_u32_array(bytes, le, ftype, count, val_off)?.first() {
                    width = v;
                }
            }
            257 => {
                if let Some(&v) = read_tiff_u32_array(bytes, le, ftype, count, val_off)?.first() {
                    height = v;
                }
            }
            258 => bits_per_sample = read_tiff_u32_array(bytes, le, ftype, count, val_off)?,
            259 => {
                if let Some(&v) = read_tiff_u32_array(bytes, le, ftype, count, val_off)?.first() {
                    compression = v;
                }
            }
            262 => {
                if let Some(&v) = read_tiff_u32_array(bytes, le, ftype, count, val_off)?.first() {
                    photometric = v;
                }
            }
            273 => strip_offsets = read_tiff_u32_array(bytes, le, ftype, count, val_off)?,
            277 => {
                if let Some(&v) = read_tiff_u32_array(bytes, le, ftype, count, val_off)?.first() {
                    samples_per_pixel = v;
                }
            }
            279 => strip_counts = read_tiff_u32_array(bytes, le, ftype, count, val_off)?,
            284 => {
                if let Some(&v) = read_tiff_u32_array(bytes, le, ftype, count, val_off)?.first() {
                    planar_config = v;
                }
            }
            317 => {
                if let Some(&v) = read_tiff_u32_array(bytes, le, ftype, count, val_off)?.first() {
                    predictor = v;
                }
            }
            338 => extra_samples = read_tiff_u32_array(bytes, le, ftype, count, val_off)?,
            _ => {}
        }
    }

    let pixel_count = check_image_dims(width, height, limits)?;
    if planar_config != 1 {
        return Err(Error::InvalidPdf(format!(
            "unsupported TIFF PlanarConfiguration {planar_config} (only chunky=1 is supported)"
        )));
    }
    if !matches!(predictor, 1 | 2) {
        return Err(Error::InvalidPdf(format!(
            "unsupported TIFF Predictor {predictor} (only 1=none and 2=horizontal differencing are supported)"
        )));
    }
    if !bits_per_sample.iter().all(|&b| b == 8) {
        return Err(Error::InvalidPdf(
            "only 8-bit Baseline TIFF samples are supported".to_string(),
        ));
    }
    if strip_offsets.is_empty() || strip_offsets.len() != strip_counts.len() {
        return Err(Error::InvalidPdf(
            "TIFF missing StripOffsets/StripByteCounts".to_string(),
        ));
    }
    let spp = samples_per_pixel as usize;
    if !matches!((photometric, spp), (0 | 1, 1 | 2) | (2, 3 | 4)) {
        return Err(Error::InvalidPdf(format!(
            "unsupported TIFF photometric={photometric} samples_per_pixel={spp}"
        )));
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TiffExtraAlpha {
        None,
        Associated,
        Unassociated,
    }
    let extra_alpha = if matches!((photometric, spp), (0 | 1, 2) | (2, 4)) {
        match extra_samples.first().copied() {
            Some(1) => TiffExtraAlpha::Associated, // Premultiplied alpha -> unpremultiply
            Some(2) => TiffExtraAlpha::Unassociated, // Straight alpha
            Some(0) | None => TiffExtraAlpha::None, // Unspecified auxiliary channel -> ignore, keep opaque!
            Some(other) => {
                return Err(Error::InvalidPdf(format!(
                    "unsupported TIFF ExtraSamples value {other}"
                )));
            }
        }
    } else {
        TiffExtraAlpha::None
    };
    let associated_alpha = extra_alpha == TiffExtraAlpha::Associated;

    let expected_raw = pixel_count
        .checked_mul(spp)
        .ok_or_else(|| Error::BudgetExceeded("TIFF raw size overflow".to_string()))?;
    if expected_raw > limits.max_stream_bytes {
        return Err(Error::BudgetExceeded(
            "TIFF decoded buffer exceeds stream budget".to_string(),
        ));
    }

    // Enforce aggregate strip input + output work budget so repeated strips cannot bypass limits!
    let mut cumulative_work = 0usize;
    let work_cap = limits.max_stream_bytes.saturating_mul(2);
    let mut raw = Vec::with_capacity(expected_raw);
    for (&so, &sc) in strip_offsets.iter().zip(strip_counts.iter()) {
        if raw.len() >= expected_raw {
            break;
        }
        let start = so as usize;
        let count = sc as usize;
        cumulative_work = cumulative_work.saturating_add(count.max(1));
        if cumulative_work > work_cap {
            return Err(Error::BudgetExceeded(
                "TIFF cumulative strip processing exceeded stream budget".to_string(),
            ));
        }
        let end = start
            .checked_add(count)
            .ok_or_else(|| Error::InvalidPdf("TIFF strip offset overflow".to_string()))?;
        let strip = bytes
            .get(start..end)
            .ok_or_else(|| Error::InvalidPdf("TIFF strip out of bounds".to_string()))?;
        let remaining = expected_raw.saturating_sub(raw.len());
        match compression {
            1 => {
                let take = strip.len().min(remaining);
                raw.extend_from_slice(&strip[..take]);
            }
            32773 => {
                let dec = decode_packbits(strip, remaining)?;
                cumulative_work = cumulative_work.saturating_add(dec.len());
                if cumulative_work > work_cap {
                    return Err(Error::BudgetExceeded(
                        "TIFF cumulative decoded strip bytes exceeded budget".to_string(),
                    ));
                }
                raw.extend_from_slice(&dec);
            }
            8 | 32946 => {
                let dec = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(strip, remaining)
                    .map_err(|_| {
                        Error::InvalidPdf("TIFF Deflate strip decode failed".to_string())
                    })?;
                cumulative_work = cumulative_work.saturating_add(dec.len());
                if cumulative_work > work_cap {
                    return Err(Error::BudgetExceeded(
                        "TIFF cumulative decoded strip bytes exceeded budget".to_string(),
                    ));
                }
                raw.extend_from_slice(&dec);
            }
            _ => {
                return Err(Error::InvalidPdf(format!(
                    "unsupported TIFF compression scheme {compression}"
                )));
            }
        }
    }
    if raw.len() < expected_raw {
        return Err(Error::InvalidPdf("truncated TIFF image strips".to_string()));
    }
    raw.truncate(expected_raw);

    // Undo TIFF Predictor 2 (horizontal differencing per row).
    if predictor == 2 {
        let row_bytes = (width as usize) * spp;
        for row in raw.chunks_exact_mut(row_bytes) {
            for i in spp..row_bytes {
                row[i] = row[i].wrapping_add(row[i - spp]);
            }
        }
    }

    let unpremul = |c: u8, a: u8| -> u8 {
        if !associated_alpha || a == 255 {
            c
        } else if a == 0 {
            0
        } else {
            ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8
        }
    };

    match (photometric, spp) {
        (0, 1) => {
            for px in &mut raw {
                *px = 255 - *px;
            }
            Ok(DecodedImage {
                width,
                height,
                color: ImageColor::Gray,
                pixels: raw,
                alpha: None,
                raw_jpeg: None,
            })
        }
        (1, 1) => Ok(DecodedImage {
            width,
            height,
            color: ImageColor::Gray,
            pixels: raw,
            alpha: None,
            raw_jpeg: None,
        }),
        (0 | 1, 2) => {
            let invert = photometric == 0;
            let mut pixels = Vec::with_capacity(pixel_count);
            let mut alpha = if extra_alpha != TiffExtraAlpha::None {
                Vec::with_capacity(pixel_count)
            } else {
                Vec::new()
            };
            let mut has_alpha = false;
            for pair in raw.as_chunks::<2>().0 {
                let g_raw = if invert { 255 - pair[0] } else { pair[0] };
                if extra_alpha != TiffExtraAlpha::None {
                    let a = pair[1];
                    pixels.push(unpremul(g_raw, a));
                    if a != 255 {
                        has_alpha = true;
                    }
                    alpha.push(a);
                } else {
                    pixels.push(g_raw);
                }
            }
            Ok(DecodedImage {
                width,
                height,
                color: ImageColor::Gray,
                pixels,
                alpha: if has_alpha { Some(alpha) } else { None },
                raw_jpeg: None,
            })
        }
        (2, 3) => Ok(DecodedImage {
            width,
            height,
            color: ImageColor::Rgb,
            pixels: raw,
            alpha: None,
            raw_jpeg: None,
        }),
        (2, 4) => {
            let mut pixels = Vec::with_capacity(pixel_count * 3);
            let mut alpha = if extra_alpha != TiffExtraAlpha::None {
                Vec::with_capacity(pixel_count)
            } else {
                Vec::new()
            };
            let mut has_alpha = false;
            for quad in raw.as_chunks::<4>().0 {
                if extra_alpha != TiffExtraAlpha::None {
                    let a = quad[3];
                    pixels.push(unpremul(quad[0], a));
                    pixels.push(unpremul(quad[1], a));
                    pixels.push(unpremul(quad[2], a));
                    if a != 255 {
                        has_alpha = true;
                    }
                    alpha.push(a);
                } else {
                    pixels.push(quad[0]);
                    pixels.push(quad[1]);
                    pixels.push(quad[2]);
                }
            }
            Ok(DecodedImage {
                width,
                height,
                color: ImageColor::Rgb,
                pixels,
                alpha: if has_alpha { Some(alpha) } else { None },
                raw_jpeg: None,
            })
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rgba(w: u32, h: u32, with_alpha: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                out.push(((x * 17) & 0xFF) as u8);
                out.push(((y * 29) & 0xFF) as u8);
                out.push((((x + y) * 13) & 0xFF) as u8);
                out.push(if with_alpha && (x + y).is_multiple_of(2) {
                    128
                } else {
                    255
                });
            }
        }
        out
    }

    #[test]
    fn png_round_trip_preserves_exact_rgb_and_alpha() {
        let rgba = sample_rgba(12, 9, true);
        let png = encode_png(12, 9, &rgba).expect("encode PNG");
        assert_eq!(ImageFormat::detect(&png), Some(ImageFormat::Png));
        let dec = decode_image(&png, Limits::standalone()).expect("decode PNG");
        assert_eq!(dec.width, 12);
        assert_eq!(dec.height, 9);
        assert_eq!(dec.color, ImageColor::Rgb);
        let alpha = dec.alpha.as_ref().expect("alpha preserved");
        assert_eq!(alpha.len(), 12 * 9);
        for i in 0..(12 * 9) {
            assert_eq!(dec.pixels[i * 3], rgba[i * 4]);
            assert_eq!(dec.pixels[i * 3 + 1], rgba[i * 4 + 1]);
            assert_eq!(dec.pixels[i * 3 + 2], rgba[i * 4 + 2]);
            assert_eq!(alpha[i], rgba[i * 4 + 3]);
        }
    }

    #[test]
    fn jpeg_encode_produces_valid_jfif_and_inspects_cleanly() {
        let rgba = sample_rgba(24, 16, false);
        let jpg = encode_jpeg(24, 16, &rgba, 88).expect("encode JPEG");
        assert_eq!(ImageFormat::detect(&jpg), Some(ImageFormat::Jpeg));
        assert_eq!(&jpg[0..2], &[0xFF, 0xD8]);
        assert_eq!(&jpg[jpg.len() - 2..], &[0xFF, 0xD9]);
        let info = decode_image(&jpg, Limits::standalone()).expect("inspect JPEG");
        assert_eq!(info.width, 24);
        assert_eq!(info.height, 16);
        assert_eq!(info.color, ImageColor::Rgb);
        assert_eq!(info.raw_jpeg.as_deref(), Some(jpg.as_slice()));
    }

    #[test]
    fn webp_lossless_round_trip_exact_with_and_without_alpha() {
        for with_alpha in [false, true] {
            let rgba = sample_rgba(11, 7, with_alpha);
            let webp = encode_webp_lossless(11, 7, &rgba).expect("encode WebP");
            assert_eq!(ImageFormat::detect(&webp), Some(ImageFormat::WebP));
            let dec = decode_image(&webp, Limits::standalone()).expect("decode WebP");
            assert_eq!(dec.width, 11);
            assert_eq!(dec.height, 7);
            assert_eq!(dec.color, ImageColor::Rgb);
            assert_eq!(dec.alpha.is_some(), with_alpha);
            for i in 0..(11 * 7) {
                assert_eq!(dec.pixels[i * 3], rgba[i * 4]);
                assert_eq!(dec.pixels[i * 3 + 1], rgba[i * 4 + 1]);
                assert_eq!(dec.pixels[i * 3 + 2], rgba[i * 4 + 2]);
                if let Some(a) = &dec.alpha {
                    assert_eq!(a[i], rgba[i * 4 + 3]);
                }
            }
        }
    }

    #[test]
    fn tiff_uncompressed_rgb_decodes_and_enforces_pixel_budget() {
        // Minimal 2x2 8-bit RGB little-endian TIFF.
        let pixels = [
            255u8, 0, 0, 0, 255, 0, // row 0
            0, 0, 255, 128, 128, 128, // row 1
        ];
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD at 8
        let entries: &[(u16, u16, u32, u32)] = &[
            (256, 4, 1, 2),                      // ImageWidth = 2
            (257, 4, 1, 2),                      // ImageLength = 2
            (258, 3, 3, 8 + 2 + 8 * 12 + 4),     // BitsPerSample -> [8, 8, 8]
            (259, 3, 1, 1),                      // Compression = None
            (262, 3, 1, 2),                      // Photometric = RGB
            (273, 4, 1, 8 + 2 + 8 * 12 + 4 + 6), // StripOffsets -> pixels
            (277, 3, 1, 3),                      // SamplesPerPixel = 3
            (279, 4, 1, 12),                     // StripByteCounts = 12
        ];
        tiff.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for &(tag, ftype, count, val) in entries {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&ftype.to_le_bytes());
            tiff.extend_from_slice(&count.to_le_bytes());
            tiff.extend_from_slice(&val.to_le_bytes());
        }
        tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
                                                     // BitsPerSample [8, 8, 8]
        tiff.extend_from_slice(&8u16.to_le_bytes());
        tiff.extend_from_slice(&8u16.to_le_bytes());
        tiff.extend_from_slice(&8u16.to_le_bytes());
        tiff.extend_from_slice(&pixels);

        assert_eq!(ImageFormat::detect(&tiff), Some(ImageFormat::Tiff));
        let dec = decode_image(&tiff, Limits::standalone()).expect("decode TIFF");
        assert_eq!(dec.width, 2);
        assert_eq!(dec.height, 2);
        assert_eq!(dec.color, ImageColor::Rgb);
        assert_eq!(dec.pixels, pixels);

        // Enforce pixel budget strictly before allocation.
        let mut tiny = Limits::standalone();
        tiny.max_image_pixels = 3;
        let err = decode_image(&tiff, tiny).expect_err("must reject > max_image_pixels");
        assert!(matches!(err, Error::BudgetExceeded(_)));
    }

    #[test]
    fn vp8l_rejects_invalid_huffman_trees_and_oversized_simple_symbols() {
        let mut budget = 64 * 1024usize;
        // Over-subscribed Huffman lengths [1, 1, 1] -> Kraft sum > 2^15 -> must reject!
        assert!(Vp8lPrefixCode::from_lengths(&[1, 1, 1], &mut budget).is_err());
        // Incomplete Huffman lengths [2, 2] -> Kraft sum < 2^15 -> must reject!
        assert!(Vp8lPrefixCode::from_lengths(&[2, 2], &mut budget).is_err());
        // Empty lengths -> must reject!
        assert!(Vp8lPrefixCode::from_lengths(&[0, 0, 0], &mut budget).is_err());
        // Invalid single-symbol code length 2 -> must reject!
        assert!(Vp8lPrefixCode::from_lengths(&[0, 2], &mut budget).is_err());
        // Valid 2-symbol canonical tree [1, 1] -> succeeds and debits budget!
        let before = budget;
        assert!(Vp8lPrefixCode::from_lengths(&[1, 1], &mut budget).is_ok());
        assert!(
            budget < before,
            "Huffman lookup table must debit work_budget"
        );

        // Tight budget rejects 15-bit Huffman table allocation before committing it!
        let mut tight_budget = 16usize;
        let mut deep_lengths = vec![0u8; 16];
        for (i, slot) in deep_lengths.iter_mut().enumerate().take(15) {
            *slot = (i + 1) as u8;
        }
        deep_lengths[15] = 15;
        assert!(matches!(
            Vp8lPrefixCode::from_lengths(&deep_lengths, &mut tight_budget),
            Err(Error::BudgetExceeded(_))
        ));

        // Simple prefix code with 8-bit symbol 200 on alphabet_size 40 (distance alphabet) -> must reject!
        // Bits LSB-first: is_simple=1 (1), num_symbols=1 (0), is_first_8bits=1 (1), sym0=200 (0xC8)
        let bad_bits: u16 = 0b1 | (1 << 2) | (200u16 << 3);
        let bytes = bad_bits.to_le_bytes();
        let mut br = LsbBitReader::new(&bytes);
        assert!(read_vp8l_prefix_code(&mut br, 40, &mut budget).is_err());

        // Overlong VP8L backward copy on a 2x1 image (1 literal pixel + backward copy of length 3 > 1 remaining) -> must reject!
        let mut w = LsbBitWriter::new(64);
        w.write(0, 1); // no color cache
        w.write(0, 1); // no meta prefix
                       // Green normal code with 2 symbols (sym 0 = len 1, sym 258 = len 1)
        w.write(0, 1); // green: normal code
        w.write(5 - 4, 4); // num_code_lengths = 5 (CL_ORDER[0..5] = 17, 18, 0, 1, 2)
        w.write(0, 3); // cl[17] = 0
        w.write(1, 3); // cl[18] = 1
        w.write(0, 3); // cl[0] = 0
        w.write(1, 3); // cl[1] = 1
        w.write(0, 3); // cl[2] = 0
        w.write(0, 1); // use_max_symbol = 0
                       // CL canonical tree: sym 1 -> code 0 (1 bit), sym 18 -> code 1 (1 bit)
                       // Emit lengths for green alphabet (size 280):
                       // sym 0: len 1 -> emit CL sym 1 (bit 0)
        w.write(0, 1);
        // syms 1..=257 (257 zeros): 257 = 138 + 119 -> two CL sym 18 repeats!
        w.write(1, 1); // CL sym 18
        w.write(138 - 11, 7); // 138 zeros (1..=138)
        w.write(1, 1); // CL sym 18
        w.write(119 - 11, 7); // 119 zeros (139..=257)
                              // sym 258 (length prefix 2 -> length = 3): len 1 -> emit CL sym 1 (bit 0)
        w.write(0, 1);
        // syms 259..=279 (21 zeros): CL sym 18 + (21 - 11)
        w.write(1, 1);
        w.write(21 - 11, 7);
        // Red, Blue, Alpha, Dist: simple 1-symbol codes (0, 0, 255, 0)
        for &(val, is8) in &[(0u32, 0u32), (0, 0), (255, 1), (0, 0)] {
            w.write(1, 1); // simple
            w.write(0, 1); // 1 symbol
            w.write(is8, 1);
            w.write(val, if is8 == 1 { 8 } else { 1 });
        }
        // Pixel data:
        // 1) literal green=0 -> code 0 (1 bit), red/blue/alpha single-symbol (0 bits)
        w.write(0, 1);
        // 2) backward copy sym=258 -> code 1 (1 bit) => length=3, dist single-symbol 0 => dist=1 (exceeds 1 remaining pixel!)
        w.write(1, 1);
        let stream_bytes = w.finish();
        let mut br_over = LsbBitReader::new(&stream_bytes);
        let mut over_budget = 64 * 1024;
        assert!(
            decode_vp8l_image_stream(&mut br_over, 2, 1, true, &mut over_budget).is_err(),
            "VP8L backward copy exceeding remaining pixels must fail"
        );
    }

    #[test]
    fn png_trns_applies_to_grayscale_and_rgb_and_tiff_handles_predictor_and_rejects_planar() {
        // Build a 2x1 RGB PNG with tRNS marking (10, 20, 30) as transparent.
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&2u32.to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        push_png_chunk(&mut png, b"IHDR", &ihdr).unwrap();
        let trns = [0u8, 10, 0, 20, 0, 30];
        push_png_chunk(&mut png, b"tRNS", &trns).unwrap();
        let raw_scan = [0u8, 10, 20, 30, 40, 50, 60];
        let idat = miniz_oxide::deflate::compress_to_vec_zlib(&raw_scan, 6);
        push_png_chunk(&mut png, b"IDAT", &idat).unwrap();
        push_png_chunk(&mut png, b"IEND", &[]).unwrap();

        let dec = decode_image(&png, Limits::standalone()).unwrap();
        let alpha = dec
            .alpha
            .as_ref()
            .expect("RGB tRNS must produce alpha channel");
        assert_eq!(alpha, &[0, 255]);

        // TIFF with Predictor=2 (horizontal differencing) on 2x1 RGB:
        // pixel 0 = (10, 20, 30), diff pixel 1 = (+5, +10, +15) -> decoded (15, 30, 45).
        let diff_px = [10u8, 20, 30, 5, 10, 15];
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        let entries: &[(u16, u16, u32, u32)] = &[
            (256, 4, 1, 2),
            (257, 4, 1, 1),
            (258, 3, 3, 8 + 2 + 9 * 12 + 4),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (273, 4, 1, 8 + 2 + 9 * 12 + 4 + 6),
            (277, 3, 1, 3),
            (279, 4, 1, 6),
            (317, 3, 1, 2), // Predictor = 2 (horizontal differencing)
        ];
        tiff.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for &(tag, ftype, count, val) in entries {
            tiff.extend_from_slice(&tag.to_le_bytes());
            tiff.extend_from_slice(&ftype.to_le_bytes());
            tiff.extend_from_slice(&count.to_le_bytes());
            tiff.extend_from_slice(&val.to_le_bytes());
        }
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(&8u16.to_le_bytes());
        tiff.extend_from_slice(&8u16.to_le_bytes());
        tiff.extend_from_slice(&8u16.to_le_bytes());
        tiff.extend_from_slice(&diff_px);

        let dec_t = decode_image(&tiff, Limits::standalone()).unwrap();
        assert_eq!(dec_t.pixels, vec![10, 20, 30, 15, 30, 45]);

        // PlanarConfiguration=2 must be rejected cleanly.
        let mut planar_tiff = tiff.clone();
        // Change tag 317 (Predictor) in-place to tag 284 (PlanarConfiguration = 2)
        let last_entry_off = 8 + 2 + 8 * 12;
        planar_tiff[last_entry_off..last_entry_off + 2].copy_from_slice(&284u16.to_le_bytes());
        assert!(decode_image(&planar_tiff, Limits::standalone()).is_err());

        // 4-sample RGB TIFF with ExtraSamples = 0 (unspecified auxiliary channel filled with 0s)
        // must remain opaque (alpha: None) and preserve RGB pixels intact!
        let mut extra0_tiff = Vec::new();
        extra0_tiff.extend_from_slice(b"II");
        extra0_tiff.extend_from_slice(&42u16.to_le_bytes());
        extra0_tiff.extend_from_slice(&8u32.to_le_bytes());
        let e_entries: &[(u16, u16, u32, u32)] = &[
            (256, 4, 1, 1),
            (257, 4, 1, 1),
            (258, 3, 4, 8 + 2 + 9 * 12 + 4),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (273, 4, 1, 8 + 2 + 9 * 12 + 4 + 8),
            (277, 3, 1, 4),
            (279, 4, 1, 4),
            (338, 3, 1, 0), // ExtraSamples = 0 (unspecified)
        ];
        extra0_tiff.extend_from_slice(&(e_entries.len() as u16).to_le_bytes());
        for &(tag, ftype, count, val) in e_entries {
            extra0_tiff.extend_from_slice(&tag.to_le_bytes());
            extra0_tiff.extend_from_slice(&ftype.to_le_bytes());
            extra0_tiff.extend_from_slice(&count.to_le_bytes());
            extra0_tiff.extend_from_slice(&val.to_le_bytes());
        }
        extra0_tiff.extend_from_slice(&0u32.to_le_bytes());
        for _ in 0..4 {
            extra0_tiff.extend_from_slice(&8u16.to_le_bytes());
        }
        extra0_tiff.extend_from_slice(&[200, 100, 50, 0]); // 4th channel is 0 (not alpha!)
        let dec_extra0 = decode_image(&extra0_tiff, Limits::standalone()).unwrap();
        assert_eq!(dec_extra0.pixels, vec![200, 100, 50]);
        assert!(
            dec_extra0.alpha.is_none(),
            "unspecified ExtraSamples=0 must NOT turn opaque RGB pixels transparent"
        );
    }
}
