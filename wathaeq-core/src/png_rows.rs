// SPDX-License-Identifier: MPL-2.0
//! Filtered PNG rows as plain samples: every bit depth, in one pass or interlaced.

use crate::error::{Error, Result};

/// First column and row of each pass of an interlaced PNG, and the steps between them.
const PASSES: [[usize; 4]; 7] = [
    [0, 0, 8, 8],
    [4, 0, 8, 8],
    [0, 4, 4, 8],
    [2, 0, 4, 4],
    [0, 2, 2, 4],
    [1, 0, 2, 2],
    [0, 1, 1, 2],
];

/// How the samples are stored.
pub(crate) struct Layout {
    pub(crate) width: usize,
    pub(crate) height: usize,
    /// 1, 2, 4, 8 or 16 bits.
    pub(crate) depth: usize,
    /// Samples of a pixel.
    pub(crate) samples: usize,
    pub(crate) interlaced: bool,
    /// Low depths are numbers of palette colours, not shades.
    pub(crate) palette: bool,
}

/// One pass: its first column and row, the steps, and its own size.
struct Pass {
    at: [usize; 4],
    width: usize,
    height: usize,
}

fn too_large() -> Error {
    Error::BudgetExceeded("PNG raw buffer overflow".into())
}

impl Layout {
    fn passes(&self) -> Vec<Pass> {
        let all: &[[usize; 4]] = if self.interlaced {
            &PASSES
        } else {
            &[[0, 0, 1, 1]]
        };
        all.iter()
            .map(|&at| Pass {
                at,
                width: self.width.saturating_sub(at[0]).div_ceil(at[2]),
                height: self.height.saturating_sub(at[1]).div_ceil(at[3]),
            })
            .filter(|p| p.width > 0 && p.height > 0)
            .collect()
    }

    fn row(&self, width: usize) -> Option<usize> {
        width
            .checked_mul(self.samples)?
            .checked_mul(self.depth)
            .map(|bits| bits.div_ceil(8))
    }

    /// Bytes of all rows with their filter bytes.
    pub(crate) fn stored(&self) -> Result<usize> {
        self.passes()
            .iter()
            .try_fold(0usize, |sum, p| {
                let row = self.row(p.width)?.checked_add(1)?;
                sum.checked_add(row.checked_mul(p.height)?)
            })
            .ok_or_else(too_large)
    }

    /// Bytes of a sample once unpacked.
    pub(crate) fn unpacked(&self) -> usize {
        self.depth.div_ceil(8)
    }

    /// A shade of a low depth as eight bits.
    pub(crate) fn shade(&self, value: u16) -> u16 {
        if self.depth < 8 && !self.palette {
            value * (255 / ((1 << self.depth) - 1))
        } else {
            value
        }
    }

    /// Undo the filters and put every sample in its place, one or two bytes each.
    pub(crate) fn unpack(&self, raw: &[u8]) -> Result<Vec<u8>> {
        let pixel = self.samples * self.unpacked();
        let size = self
            .width
            .checked_mul(self.height)
            .and_then(|n| n.checked_mul(pixel))
            .ok_or_else(too_large)?;
        let mut out = vec![0u8; size];
        let back = (self.samples * self.depth).div_ceil(8);
        let mut rest = raw;
        for pass in self.passes() {
            let len = self.row(pass.width).ok_or_else(too_large)?;
            let mut above = vec![0u8; len];
            let mut row = vec![0u8; len];
            for y in 0..pass.height {
                let short = || Error::InvalidPdf("PNG rows are too short".into());
                let (&filter, after) = rest.split_first().ok_or_else(short)?;
                let (line, after) = after.split_at_checked(len).ok_or_else(short)?;
                rest = after;
                undo(filter, line, back, &above, &mut row)?;
                let [x0, y0, dx, dy] = pass.at;
                let start = (y0 + y * dy) * self.width;
                if self.depth < 8 {
                    let mask = (1u8 << self.depth) - 1;
                    for x in 0..pass.width {
                        let bit = x * self.depth;
                        let shift = 8 - self.depth - bit % 8;
                        let value = u16::from((row[bit / 8] >> shift) & mask);
                        out[start + x0 + x * dx] = self.shade(value) as u8;
                    }
                } else if dx == 1 {
                    out[(start + x0) * pixel..][..len].copy_from_slice(&row);
                } else {
                    for (x, from) in row.chunks_exact(pixel).enumerate() {
                        out[(start + x0 + x * dx) * pixel..][..pixel].copy_from_slice(from);
                    }
                }
                std::mem::swap(&mut above, &mut row);
            }
        }
        Ok(out)
    }
}

/// Undo the filter of one row. `back` is the distance to the pixel before.
fn undo(filter: u8, line: &[u8], back: usize, above: &[u8], row: &mut [u8]) -> Result<()> {
    if filter > 4 {
        return Err(Error::InvalidPdf(format!(
            "invalid PNG scanline filter {filter}"
        )));
    }
    for x in 0..line.len() {
        let a = if x >= back { row[x - back] } else { 0 };
        let b = above[x];
        let c = if x >= back { above[x - back] } else { 0 };
        let guess = match filter {
            0 => 0,
            1 => a,
            2 => b,
            3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
            _ => paeth(a, b, c),
        };
        row[x] = line[x].wrapping_add(guess);
    }
    Ok(())
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let [x, y, z] = [a, b, c].map(i32::from);
    let guess = x + y - z;
    let [x, y, z] = [x, y, z].map(|v| (guess - v).abs());
    if x <= y && x <= z {
        a
    } else if y <= z {
        b
    } else {
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rows of `layout` as a PNG stores them, each with the filter `kind`.
    fn store(layout: &Layout, values: &[u8], kind: u8) -> Vec<u8> {
        let mut out = Vec::new();
        let back = (layout.samples * layout.depth).div_ceil(8);
        for pass in layout.passes() {
            let len = layout.row(pass.width).unwrap();
            let mut above = vec![0u8; len];
            for y in 0..pass.height {
                let mut row = vec![0u8; len];
                for x in 0..pass.width {
                    let [x0, y0, dx, dy] = pass.at;
                    let pixel = (y0 + y * dy) * layout.width + x0 + x * dx;
                    for s in 0..layout.samples {
                        let bit = (x * layout.samples + s) * layout.depth;
                        let shift = 8 - layout.depth - bit % 8;
                        row[bit / 8] |= values[pixel * layout.samples + s] << shift;
                    }
                }
                out.push(kind);
                for x in 0..len {
                    let a = if x >= back { row[x - back] } else { 0 };
                    let c = if x >= back { above[x - back] } else { 0 };
                    let guess = match kind {
                        0 => 0,
                        1 => a,
                        2 => above[x],
                        3 => ((u16::from(a) + u16::from(above[x])) / 2) as u8,
                        _ => paeth(a, above[x], c),
                    };
                    out.push(row[x].wrapping_sub(guess));
                }
                above = row;
            }
        }
        out
    }

    #[test]
    fn every_kind_of_row_comes_back() {
        for (width, height) in [(1, 1), (3, 2), (5, 9), (17, 13)] {
            for (depth, samples) in [(1, 1), (2, 1), (4, 1), (8, 1), (8, 3), (8, 4)] {
                for interlaced in [false, true] {
                    for kind in 0..5 {
                        let layout = Layout {
                            width,
                            height,
                            depth,
                            samples,
                            interlaced,
                            palette: true,
                        };
                        let values: Vec<u8> = (0..width * height * samples)
                            .map(|i| (i * 37 % (1 << depth)) as u8)
                            .collect();
                        let raw = store(&layout, &values, kind);
                        assert_eq!(raw.len(), layout.stored().unwrap());
                        assert_eq!(layout.unpack(&raw).unwrap(), values);
                        assert!(layout.unpack(&raw[..raw.len() - 1]).is_err());
                    }
                }
            }
        }
    }

    #[test]
    fn low_depths_become_whole_shades() {
        let shade = |depth, value| {
            Layout {
                width: 1,
                height: 1,
                depth,
                samples: 1,
                interlaced: false,
                palette: false,
            }
            .shade(value)
        };
        assert_eq!([shade(1, 1), shade(2, 3), shade(4, 15), shade(8, 9)], [255, 255, 255, 9]);
    }
}
