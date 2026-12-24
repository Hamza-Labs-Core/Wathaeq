// SPDX-License-Identifier: MPL-2.0
//! Writes a small font (CFF, Adobe Technical Note 5176) that holds the given letters and nothing
//! else: no names, no table of what was there before.

use hayro_interpret::kurbo::{BezPath, PathEl, Point, Rect, Shape};

/// A letter for the new font, 1000 units high.
pub(super) struct Drawn {
    pub(super) outline: BezPath,
    pub(super) width: f64,
}

/// The name a letter has in a font whose codes are single bytes.
pub(super) fn name_of(n: usize) -> String {
    format!("wq{n}")
}

/// What a string that is not in the standard list starts from.
const FIRST_STRING: i32 = 391;

/// Letter `n` of the list becomes glyph `n + 1`. With `cid` its number is also its name.
/// `None` when a letter does not fit into the format.
pub(super) fn write(font: &str, letters: &[Drawn], cid: bool) -> Option<Vec<u8>> {
    let last = u16::try_from(letters.len()).ok()?;
    if last == 0 || last == u16::MAX {
        return None;
    }
    let mut programs = vec![[number(0.0)?, vec![14]].concat()];
    for letter in letters {
        programs.push(program(letter)?);
    }
    let programs = index(&programs)?;
    let strings: Vec<Vec<u8>> = if cid {
        vec![b"Adobe".to_vec(), b"Identity".to_vec()]
    } else {
        (1..=letters.len())
            .map(|n| name_of(n).into_bytes())
            .collect()
    };
    let bounds = bounds(letters);

    let mut head = vec![1, 0, 4, 4];
    head.extend(index(&[font.as_bytes().to_vec()])?);
    let mut middle = index(&strings)?;
    // No shared parts of programs.
    middle.extend([0, 0]);

    // All numbers in the main list take the same room, so its length is known before them.
    let list = |charset: i32, select: i32, programs: i32, tail: i32| {
        let mut out = Vec::new();
        if cid {
            for value in [FIRST_STRING, FIRST_STRING + 1, 0] {
                integer(&mut out, value);
            }
            out.extend([12, 30]);
        }
        for value in bounds {
            integer(&mut out, value);
        }
        out.push(5);
        integer(&mut out, charset);
        out.push(15);
        integer(&mut out, programs);
        out.push(17);
        if cid {
            integer(&mut out, i32::from(last) + 1);
            out.extend([12, 34]);
            integer(&mut out, tail);
            out.extend([12, 36]);
            integer(&mut out, select);
            out.extend([12, 37]);
        } else {
            integer(&mut out, 2);
            integer(&mut out, tail);
            out.push(18);
        }
        out
    };
    // One range of names, one after the other.
    let first = if cid { 1 } else { FIRST_STRING as u16 };
    let mut charset = vec![2];
    charset.extend(first.to_be_bytes());
    charset.extend((last - 1).to_be_bytes());
    let mut select = Vec::new();
    if cid {
        select.extend([3, 0, 1, 0, 0, 0]);
        select.extend((last + 1).to_be_bytes());
    }
    // Widths are written with each letter: the default is 0.
    let private = [139u8, 20];

    let at = |n: usize| i32::try_from(n).ok();
    let list_len = index(&[list(0, 0, 0, 0)])?.len();
    let charset_at = head.len() + list_len + middle.len();
    let select_at = charset_at + charset.len();
    let programs_at = select_at + select.len();
    let private_at = programs_at + programs.len();
    let fonts_at = private_at + private.len();
    let tail = if cid { fonts_at } else { private_at };
    let list = list(at(charset_at)?, at(select_at)?, at(programs_at)?, at(tail)?);

    let mut out = head;
    out.extend(index(&[list])?);
    out.extend(middle);
    out.extend(charset);
    out.extend(select);
    out.extend(programs);
    out.extend(private);
    if cid {
        let mut font = Vec::new();
        integer(&mut font, 2);
        integer(&mut font, at(private_at)?);
        font.push(18);
        out.extend(index(&[font])?);
    }
    Some(out)
}

/// The box around all letters.
pub(super) fn bounds(letters: &[Drawn]) -> [i32; 4] {
    let all = letters
        .iter()
        .filter(|l| !l.outline.elements().is_empty())
        .map(|l| l.outline.bounding_box())
        .reduce(|a, b| a.union(b))
        .unwrap_or(Rect::ZERO);
    [
        all.x0.floor() as i32,
        all.y0.floor() as i32,
        all.x1.ceil() as i32,
        all.y1.ceil() as i32,
    ]
}

fn index(items: &[Vec<u8>]) -> Option<Vec<u8>> {
    let mut out = u16::try_from(items.len()).ok()?.to_be_bytes().to_vec();
    if items.is_empty() {
        return Some(out);
    }
    out.push(4);
    let mut at = 1u32;
    out.extend(at.to_be_bytes());
    for item in items {
        at = at.checked_add(u32::try_from(item.len()).ok()?)?;
        out.extend(at.to_be_bytes());
    }
    for item in items {
        out.extend_from_slice(item);
    }
    Some(out)
}

/// A whole number in a list of settings, always five bytes long.
fn integer(out: &mut Vec<u8>, value: i32) {
    out.push(29);
    out.extend(value.to_be_bytes());
}

/// A number in the program of a letter.
fn number(value: f64) -> Option<Vec<u8>> {
    let fixed = (value * 65536.0).round();
    if fixed.is_nan() || fixed.abs() >= 2_147_483_000.0 {
        return None;
    }
    let fixed = fixed as i32;
    if fixed % 65536 != 0 {
        let mut out = vec![255];
        out.extend(fixed.to_be_bytes());
        return Some(out);
    }
    let whole = fixed / 65536;
    Some(match whole {
        -107..=107 => vec![(whole + 139) as u8],
        _ => {
            let mut out = vec![28];
            out.extend((whole as i16).to_be_bytes());
            out
        }
    })
}

/// Letters are drawn step by step, and what is lost in rounding must not add up.
struct Hand {
    out: Vec<u8>,
    at: Point,
}

impl Hand {
    fn step(&mut self, to: Point) -> Option<()> {
        let round = |v: f64| (v * 65536.0).round() / 65536.0;
        let to = Point::new(round(to.x), round(to.y));
        self.out.extend(number(to.x - self.at.x)?);
        self.out.extend(number(to.y - self.at.y)?);
        self.at = to;
        Some(())
    }
}

fn program(letter: &Drawn) -> Option<Vec<u8>> {
    let mut hand = Hand {
        out: number(letter.width)?,
        at: Point::ZERO,
    };
    let mut begin = Point::ZERO;
    // After a closed shape the next one begins where that began.
    let mut open = false;
    for element in letter.outline.elements() {
        if !open && !matches!(element, PathEl::MoveTo(_) | PathEl::ClosePath) {
            hand.step(begin)?;
            hand.out.push(21);
            open = true;
        }
        match *element {
            PathEl::MoveTo(p) => {
                hand.step(p)?;
                hand.out.push(21);
                begin = p;
                open = true;
            }
            PathEl::LineTo(p) => {
                hand.step(p)?;
                hand.out.push(5);
            }
            PathEl::QuadTo(c, p) => {
                let from = hand.at;
                hand.step(from + (c - from) * (2.0 / 3.0))?;
                hand.step(p + (c - p) * (2.0 / 3.0))?;
                hand.step(p)?;
                hand.out.push(8);
            }
            PathEl::CurveTo(a, b, p) => {
                hand.step(a)?;
                hand.step(b)?;
                hand.step(p)?;
                hand.out.push(8);
            }
            PathEl::ClosePath => open = false,
        }
    }
    hand.out.push(14);
    Some(hand.out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_written_as_the_format_says() {
        assert_eq!(number(0.0).unwrap(), [139]);
        assert_eq!(number(-107.0).unwrap(), [32]);
        assert_eq!(number(1000.0).unwrap(), [28, 3, 232]);
        assert_eq!(number(0.5).unwrap(), [255, 0, 0, 128, 0]);
        assert_eq!(number(40_000.0), None);
        assert_eq!(number(f64::NAN), None);
    }

    #[test]
    fn a_letter_too_large_for_the_format_is_refused() {
        let letter = |x: f64| Drawn {
            outline: BezPath::from_vec(vec![
                PathEl::MoveTo((0.0, 0.0).into()),
                PathEl::LineTo((x, 10.0).into()),
                PathEl::ClosePath,
            ]),
            width: 500.0,
        };
        assert!(write("A", &[letter(10.0)], true).is_some());
        assert!(write("A", &[letter(1e6)], true).is_none());
        assert!(write("A", &[], false).is_none());
    }
}
