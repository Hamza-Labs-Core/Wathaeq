// SPDX-License-Identifier: MPL-2.0
//! Binary projections and contextual glyph decoding. All coordinates are half-open.
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug)]
pub struct Word {
    pub text: String,
    pub bounds: [usize; 4],
}

struct Mask {
    ch: char,
    form: u8,
    aspect: f32,
    height: f32,
    rows: [u16; 16],
}

fn masks() -> Vec<Mask> {
    include_bytes!("masks.bin")
        .as_chunks::<38>()
        .0
        .iter()
        .map(|b| Mask {
            ch: char::from_u32(u16::from_le_bytes([b[0], b[1]]) as u32).unwrap(),
            form: b[2],
            aspect: b[3] as f32 / b[4] as f32,
            height: b[4] as f32 / b[5] as f32,
            rows: std::array::from_fn(|i| u16::from_le_bytes([b[6 + i * 2], b[7 + i * 2]])),
        })
        .collect()
}

fn runs(profile: &[usize], gap: usize) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (i, &n) in profile.iter().enumerate() {
        if n == 0 {
            continue;
        }
        if let Some(last) = out.last_mut().filter(|p| i - p.1 <= gap) {
            last.1 = i + 1
        } else {
            out.push((i, i + 1))
        }
    }
    out
}

struct Line<'a> {
    pixels: &'a [u8],
    stride: usize,
    top: usize,
    bottom: usize,
    templates: &'a [Mask],
}
impl Line<'_> {
    // Decode in visual order. Interior cuts require a joining form on both sides.
    fn decode(&self, left: usize, right: usize, cols: &[usize]) -> Option<String> {
        let em = self.bottom - self.top;
        let mut cuts = vec![left];
        if right - left > em * 5 {
            return None;
        }
        for x in left + 1..right {
            if cols[x] <= em / 6 + 1
                && cols[x] <= cols[x - 1]
                && cols[x] <= cols[x + 1]
                && x - cuts[cuts.len() - 1] >= (em / 24).max(1)
            {
                cuts.push(x)
            }
        }
        cuts.push(right);
        if cuts.len() > 100 {
            return None;
        }
        let mut cost = vec![f32::INFINITY; cuts.len()];
        let mut prev = vec![(0, ' '); cuts.len()];
        cost[0] = 0.;
        for (j, &end) in cuts.iter().enumerate().skip(1) {
            for i in (0..j).rev() {
                let start = cuts[i];
                let w = end - start;
                if w > em * 2 {
                    break;
                }
                if !cost[i].is_finite() || w < 2 {
                    continue;
                }
                let ink = |y: &usize| {
                    self.pixels[y * self.stride + start..y * self.stride + end].contains(&1)
                };
                let top = (self.top..self.bottom).find(ink)?;
                let h = (top..self.bottom).rfind(ink)? + 1 - top;
                let aspect = w as f32 / h as f32;
                let form = u8::from(i > 0) + 2 * u8::from(end < right);
                let rows: [u16; 16] = std::array::from_fn(|y| {
                    let at = (top + (2 * y + 1) * h / 32) * self.stride + start;
                    (0..16).fold(0, |row, x| {
                        row | ((self.pixels[at + (2 * x + 1) * w / 32] as u16) << x)
                    })
                });
                for mask in self.templates {
                    let latin = mask.ch.is_ascii();
                    if mask.form != form && !latin {
                        continue;
                    }
                    let ratio = aspect / mask.aspect;
                    if !(0.4..2.1).contains(&ratio) {
                        continue;
                    }
                    let mismatch = rows
                        .iter()
                        .zip(mask.rows)
                        .map(|(&a, b)| (a ^ b).count_ones())
                        .sum::<u32>();
                    let size = h as f32 / em as f32;
                    let penalty = if latin && form != 0 {
                        0.065
                    } else if mask.ch == '١' && aspect < 0.2 {
                        0.05
                    } else {
                        0.
                    };
                    let error = penalty
                        + mismatch as f32 / 256.
                        + 0.15 * (ratio - 1.).abs()
                        + 0.12 * (size - mask.height).abs();
                    let score = cost[i] + (error + 0.023) * (w as f32 + em as f32 * 0.17);
                    if score < cost[j] {
                        cost[j] = score;
                        prev[j] = (i, mask.ch)
                    }
                }
            }
        }
        let mut j = cuts.len() - 1;
        if cost[j] > (right - left) as f32 * 0.40 {
            return None;
        }
        let mut s = String::new();
        while j > 0 {
            let (i, ch) = prev[j];
            if ch == 'ﻻ' {
                s.push_str("لا")
            } else {
                s.push(ch)
            };
            j = i
        }
        Some(s)
    }
}

// Estimate the slope that concentrates ink on common baselines.
fn slope(p: &[u8], w: usize, h: usize) -> f32 {
    let samples: Vec<_> = p
        .iter()
        .enumerate()
        .step_by((p.len() / 2000000).max(1))
        .filter(|(_, v)| **v != 0)
        .take(120000)
        .map(|(i, _)| (i % w, i / w))
        .collect();
    let mut best = (0, 0.);
    for step in -12..=12 {
        let k = step as f32 / 400.;
        let mut bins = vec![0u64; h + w / 10 + 4];
        for &(x, y) in &samples {
            bins[(y + w / 20 + 1).wrapping_add_signed(-((x as f32 * k).round() as isize))] += 1
        }
        let score = bins.iter().map(|v| v * v).sum::<u64>();
        if score > best.0 {
            best = (score, k)
        }
    }
    best.1
}

pub fn recognize(gray: &[u8], w: usize, stop: &AtomicBool) -> Vec<Word> {
    let h = gray.len() / w;
    let mut p = vec![0; gray.len()];
    // Running local background along each scanline.
    for y in 0..h {
        let row = &gray[y * w..(y + 1) * w];
        let mut sum = 0usize;
        for x in 0..w + 32 {
            if x < w {
                sum += row[x] as usize
            }
            if x >= 65 {
                sum -= row[x - 65] as usize
            }
            if x >= 32 {
                let n = (x + 1).min(w) - (x + 1).saturating_sub(65);
                p[y * w + x - 32] = u8::from((row[x - 32] as usize + 28) * n < sum);
            }
        }
    }
    // Flood-fill small connected components, retaining detached dots.
    let mut stack = Vec::new();
    for i in 0..p.len() {
        if i % w == 0 && stop.load(Ordering::Relaxed) {
            return Vec::new();
        }
        if p[i] != 1 {
            continue;
        }
        p[i] = 2;
        stack.push(i);
        let mut n = 0;
        while let Some(a) = stack.pop() {
            n += 1;
            if n > 500000 {
                return Vec::new();
            }
            for b in [a.wrapping_sub(w), a + w, a.wrapping_sub(1), a + 1] {
                if p.get(b) == Some(&1) && (a % w).abs_diff(b % w) <= 1 {
                    p[b] = 2;
                    stack.push(b)
                }
            }
        }
        if n == 1 {
            p[i] = 0
        }
    }
    let k = slope(&p, w, h);
    let mut pixels = vec![0; p.len()];
    let mut rows = vec![0; h];
    for (i, v) in p.iter().enumerate() {
        if *v == 0 {
            continue;
        }
        let x = i % w;
        let y = (i / w).wrapping_add_signed(-((x as f32 - w as f32 / 2.) * k).round() as isize);
        if y < h {
            pixels[y * w + x] = 1;
            rows[y] += 1
        }
    }
    let templates = masks();
    let mut words = Vec::new();
    for (top, bottom) in runs(&rows, 6) {
        let em = bottom - top;
        if !(8..=180).contains(&em) {
            continue;
        }
        let line = Line {
            pixels: &pixels,
            stride: w,
            top,
            bottom,
            templates: &templates,
        };
        let mut cols = vec![0; w + 1];
        for y in top..bottom {
            for x in 0..w {
                cols[x] += pixels[y * w + x] as usize
            }
        }
        for (l, r) in runs(&cols, em / 4) {
            if stop.load(Ordering::Relaxed) {
                return Vec::new();
            }
            if r - l > em * 24 {
                continue;
            }
            let mut parts = Vec::new();
            for (a, b) in runs(&cols[l..r], 0) {
                if let Some(s) = line.decode(l + a, l + b, &cols) {
                    parts.push(s)
                }
            }
            if parts
                .iter()
                .any(|s| s.chars().any(|c| ('ء'..='ي').contains(&c)))
            {
                parts.reverse()
            } else {
                for part in &mut parts {
                    *part = part.chars().rev().collect()
                }
            }
            let mut text = parts.concat();
            if text.chars().any(|c| ('٠'..='٩').contains(&c)) {
                text = text.replace('l', "١")
            }
            if !text.is_empty() {
                let dy = (((l + r) as f32 - w as f32) * k / 2.).round() as isize;
                words.push(Word {
                    text,
                    bounds: [
                        l,
                        top.saturating_add_signed(dy),
                        r,
                        bottom.saturating_add_signed(dy),
                    ],
                })
            }
        }
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    fn distance<T: Eq>(a: &[T], b: &[T]) -> usize {
        let mut row: Vec<_> = (0..=b.len()).collect();
        for (i, x) in a.iter().enumerate() {
            let mut diag = i;
            row[0] = i + 1;
            for (j, y) in b.iter().enumerate() {
                let old = row[j + 1];
                row[j + 1] = (diag + usize::from(x != y)).min(1 + old.min(row[j]));
                diag = old;
            }
        }
        row[b.len()]
    }

    #[test]
    fn strips() {
        // Word order here is left to right on the bitmap. Each word is logical Unicode.
        let book = "عربي سلام النص في البحث كتاب";
        for (data, expected, skew, max_char, max_word) in [
            (include_bytes!("book.bin").as_slice(), book, false, 0, 0),
            (include_bytes!("small.bin"), book, false, 0, 0),
            (include_bytes!("book.bin"), book, true, 2, 2),
            (
                include_bytes!("print.bin"),
                "محمد علم قلم بيت نور مدرسة",
                false,
                0,
                0,
            ),
            (
                include_bytes!("mixed.bin"),
                "PDF 2026 ١٢٣ عربية وثائق",
                false,
                0,
                0,
            ),
            (
                include_bytes!("novel.bin"),
                "قراءة جديد ورق العلم مدينة العامة المكتبة",
                false,
                2,
                1,
            ),
            (include_bytes!("latin.bin"), "Hello World 123", false, 1, 1),
        ] {
            let w = u16::from_le_bytes([data[0], data[1]]) as usize;
            let gray: Vec<_> = data[2..].iter().map(|v| 255 - v * 255).collect();

            let mut sample = gray.clone();
            if skew {
                for (i, v) in sample.iter_mut().enumerate() {
                    let j = i
                        .wrapping_add_signed(((i % w) as isize - w as isize / 2) / 80 * w as isize);
                    *v = if i % 503 == 0 {
                        0
                    } else if j > w && j < gray.len() - w - 1 {
                        ([
                            j - w - 1,
                            j - w,
                            j - w + 1,
                            j - 1,
                            j,
                            j + 1,
                            j + w - 1,
                            j + w,
                            j + w + 1,
                        ]
                        .into_iter()
                        .map(|a| gray[a] as u16)
                        .sum::<u16>()
                            / 9) as u8
                    } else {
                        255
                    };
                }
            }
            let words = recognize(&sample, w, &AtomicBool::new(false));
            let got = words.iter().map(|t| t.text.as_str()).collect::<Vec<_>>();
            let want = expected.split_whitespace().collect::<Vec<_>>();
            let chars = want.concat().chars().collect::<Vec<_>>();
            let errors = distance(&chars, &got.concat().chars().collect::<Vec<_>>());
            let missed = distance(&want, &got);
            println!(
                "{errors}/{} character errors, {missed}/{} word errors",
                chars.len(),
                want.len()
            );
            assert!(errors <= max_char && missed <= max_word, "{got:?}");
        }
    }

    #[test]
    fn blank_and_cancelled() {
        assert!(recognize(&[255; 4096], 64, &AtomicBool::new(false)).is_empty());
        assert!(recognize(&[0; 4096], 64, &AtomicBool::new(true)).is_empty());
    }
}
