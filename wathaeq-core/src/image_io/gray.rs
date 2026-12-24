// SPDX-License-Identifier: MPL-2.0
//! Gray photos as gray JPEG files, with one channel instead of three.

use super::{
    build_huffman_encode_table, encode_jpeg_block, scale_quant_table, JpegBitWriter, AC_LUM_BITS,
    AC_LUM_VALS, DC_LUM_BITS, DC_LUM_VALS, STD_LUMINANCE_QUANT, ZIGZAG,
};
use crate::error::{Error, Result};

/// Encode pixels of one byte as a baseline JPEG file.
pub(crate) fn encode_gray_jpeg(w: usize, h: usize, pixels: &[u8], quality: u8) -> Result<Vec<u8>> {
    let side = |n: usize| {
        u16::try_from(n)
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| Error::BudgetExceeded("no size for a JPEG file".into()))
    };
    let (wide, tall) = (side(w)?, side(h)?);
    if w.checked_mul(h) != Some(pixels.len()) {
        return Err(Error::InvalidPdf("pixels are missing".into()));
    }
    let quant = scale_quant_table(&STD_LUMINANCE_QUANT, quality);
    let dc = build_huffman_encode_table(&DC_LUM_BITS, &DC_LUM_VALS);
    let ac = build_huffman_encode_table(&AC_LUM_BITS, &AC_LUM_VALS);
    let mut cosines = [[0.0f32; 8]; 8];
    for (x, row) in cosines.iter_mut().enumerate() {
        for (u, cell) in row.iter_mut().enumerate() {
            *cell = (((2 * x + 1) * u) as f32 * std::f32::consts::PI / 16.0).cos();
        }
    }

    let mut out = Vec::with_capacity((w * h / 4).max(1024));
    out.extend([0xFF, 0xD8]);
    out.extend([0xFF, 0xE0, 0, 16]);
    out.extend(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
    out.extend([0xFF, 0xDB, 0, 67, 0]);
    out.extend(ZIGZAG.iter().map(|at| quant[*at]));
    // One channel of eight bits.
    out.extend([0xFF, 0xC0, 0, 11, 8]);
    out.extend(tall.to_be_bytes());
    out.extend(wide.to_be_bytes());
    out.extend([1, 1, 0x11, 0]);
    let tables: [(u8, &[u8; 16], &[u8]); 2] = [
        (0x00, &DC_LUM_BITS, &DC_LUM_VALS),
        (0x10, &AC_LUM_BITS, &AC_LUM_VALS),
    ];
    for (id, bits, vals) in tables {
        out.extend([0xFF, 0xC4]);
        out.extend(((2 + 1 + 16 + vals.len()) as u16).to_be_bytes());
        out.push(id);
        out.extend_from_slice(bits);
        out.extend_from_slice(vals);
    }
    out.extend([0xFF, 0xDA, 0, 8, 1, 1, 0, 0, 0x3F, 0]);

    let mut before = 0;
    let mut bits = JpegBitWriter::new(&mut out);
    let mut block = [0.0f32; 64];
    for top in (0..h).step_by(8) {
        for left in (0..w).step_by(8) {
            for (i, cell) in block.iter_mut().enumerate() {
                // The last pixels are repeated to fill a block.
                let (x, y) = ((left + i % 8).min(w - 1), (top + i / 8).min(h - 1));
                *cell = f32::from(pixels[y * w + x]) - 128.0;
            }
            encode_jpeg_block(&block, &cosines, &quant, &dc, &ac, &mut before, &mut bits);
        }
    }
    bits.flush();
    out.extend([0xFF, 0xD9]);
    Ok(out)
}
