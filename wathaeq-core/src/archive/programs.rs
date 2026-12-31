// SPDX-License-Identifier: MPL-2.0
//! The build of font programs and colour profiles: their tables are there and lie inside the data.
//! Nothing is drawn with them here, and the outlines of the letters are not looked at.
//!
//! Every read is bounded by the data, and no count from the file is trusted before that.

fn u16_at(data: &[u8], at: usize) -> Option<usize> {
    let bytes = data.get(at..at.checked_add(2)?)?;
    Some(usize::from(u16::from_be_bytes(bytes.try_into().ok()?)))
}

fn u32_at(data: &[u8], at: usize) -> Option<usize> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    usize::try_from(u32::from_be_bytes(bytes.try_into().ok()?)).ok()
}

fn tag_at(data: &[u8], at: usize) -> Option<[u8; 4]> {
    data.get(at..at.checked_add(4)?)?.try_into().ok()
}

fn part(data: &[u8], at: usize, size: usize) -> Option<&[u8]> {
    data.get(at..at.checked_add(size)?)
}

/// What draws the letters of a font with tables.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Outlines {
    TrueType,
    Cff,
}

/// A TrueType or OpenType program, or each one of a collection. `None` when it is broken, or when
/// the fonts of a collection are not of one kind.
pub(super) fn sfnt(data: &[u8]) -> Option<Outlines> {
    if !data.starts_with(b"ttcf") {
        return sfnt_at(data, 0);
    }
    let count = u32_at(data, 8)?;
    if !(1..=256).contains(&count) {
        return None;
    }
    let mut kinds = (0..count).map(|n| sfnt_at(data, u32_at(data, 12 + 4 * n)?));
    let first = kinds.next()??;
    kinds.all(|kind| kind == Some(first)).then_some(first)
}

fn sfnt_at(data: &[u8], start: usize) -> Option<Outlines> {
    let outlines = match &tag_at(data, start)? {
        [0, 1, 0, 0] | b"true" => Outlines::TrueType,
        b"OTTO" => Outlines::Cff,
        _ => return None,
    };
    let count = u16_at(data, start.checked_add(4)?)?;
    let list = part(data, start.checked_add(12)?, count * 16)?;
    let mut tables = Vec::new();
    for entry in list.as_chunks::<16>().0 {
        let table = part(data, u32_at(entry, 8)?, u32_at(entry, 12)?)?;
        tables.push((tag_at(entry, 0)?, table));
    }
    let table = |name: &[u8; 4]| tables.iter().find(|(tag, _)| tag == name).map(|t| t.1);
    // Fixed sizes, and the letters that the sizes of the others follow from.
    let head = table(b"head").filter(|t| t.len() >= 54)?;
    let hhea = table(b"hhea").filter(|t| t.len() >= 36)?;
    let letters = u16_at(table(b"maxp").filter(|t| t.len() >= 6)?, 4)?;
    let wide = u16_at(hhea, 34)?;
    if letters == 0 || wide == 0 || wide > letters {
        return None;
    }
    let widths = table(b"hmtx")?;
    // The letters after the wide ones have only the space before them.
    if widths.len() < wide * 4 + (letters - wide) * 2 {
        return None;
    }
    let right = match outlines {
        Outlines::TrueType => {
            let size = match u16_at(head, 50)? {
                0 => 2,
                1 => 4,
                _ => return None,
            };
            let glyf = table(b"glyf")?;
            let loca = part(table(b"loca")?, 0, (letters + 1) * size)?;
            let mut last = 0;
            (0..=letters).all(|n| {
                let at = if size == 2 {
                    u16_at(loca, n * 2).map(|half| half * 2)
                } else {
                    u32_at(loca, n * 4)
                };
                let follows = at.is_some_and(|at| at >= last && at <= glyf.len());
                last = at.unwrap_or(last);
                follows
            })
        }
        Outlines::Cff => match table(b"CFF ") {
            Some(program) => cff(program),
            None => table(b"CFF2").is_some_and(|program| cff2(program, letters)),
        },
    };
    right.then_some(outlines)
}

/// The parts of a list in a compact font, and where it ends. In the second version the count of
/// them is `wide`: it has four bytes and not two.
fn index(data: &[u8], at: usize, wide: bool) -> Option<(Vec<&[u8]>, usize)> {
    let (count, head) = if wide {
        (u32_at(data, at)?, at.checked_add(4)?)
    } else {
        (u16_at(data, at)?, at.checked_add(2)?)
    };
    if count == 0 {
        return Some((Vec::new(), head));
    }
    let size = usize::from(*data.get(head)?);
    if !(1..=4).contains(&size) {
        return None;
    }
    let offsets = part(data, head + 1, count.checked_add(1)?.checked_mul(size)?)?;
    // The first byte of the data has the number one.
    let base = head + offsets.len();
    let offset = |bytes: &[u8]| bytes.iter().fold(0, |n, b| (n << 8) | usize::from(*b));
    let mut offsets = offsets.chunks(size).map(offset);
    let mut from = offsets.next().filter(|first| *first == 1)?;
    let mut parts = Vec::with_capacity(count);
    for to in offsets {
        parts.push(data.get(base.checked_add(from)?..base.checked_add(to)?)?);
        from = to;
    }
    Some((parts, base.checked_add(from)?))
}

/// A compact font program: its four lists follow each other, and it has letters.
pub(super) fn cff(data: &[u8]) -> bool {
    let read = || -> Option<()> {
        let &[major, _, start, size, ..] = data else {
            return None;
        };
        if major != 1 || start < 4 || !(1..=4).contains(&size) {
            return None;
        }
        let (names, at) = index(data, usize::from(start), false)?;
        let (tops, at) = index(data, at, false)?;
        let (_, at) = index(data, at, false)?;
        index(data, at, false)?;
        if names.is_empty() || names.len() != tops.len() {
            return None;
        }
        for top in tops {
            if index(data, places(top, false)?.letters?, false)?
                .0
                .is_empty()
            {
                return None;
            }
        }
        Some(())
    };
    read().is_some()
}

/// The second version of a compact font, which is only inside a font with tables: the facts about
/// it, a list that all of its parts share, as many letters as the tables say, and its fonts. When
/// it has more than one of them, and only then, something says which letter is from which.
fn cff2(data: &[u8], letters: usize) -> bool {
    let read = || -> Option<bool> {
        let &[2, 0, start, ..] = data else {
            return None;
        };
        if start < 5 {
            return None;
        }
        let top = part(data, usize::from(start), u16_at(data, 3)?)?;
        index(data, usize::from(start) + top.len(), true)?;
        let places = places(top, true)?;
        let (drawn, _) = index(data, places.letters?, true)?;
        let (fonts, _) = index(data, places.fonts?, true)?;
        let chosen = match (fonts.len(), places.choice) {
            (1, None) => true,
            (2.., Some(at)) => chooses(data, at, letters, fonts.len()) == Some(true),
            _ => false,
        };
        Some(drawn.len() == letters && chosen)
    };
    read() == Some(true)
}

/// The list that says for each letter which of the fonts it is from.
fn chooses(data: &[u8], at: usize, letters: usize, fonts: usize) -> Option<bool> {
    // The bytes of the count, of the first letter of a range, and of its font.
    let (count, first, font) = match *data.get(at)? {
        0 => {
            let each = part(data, at + 1, letters)?;
            return Some(each.iter().all(|font| usize::from(*font) < fonts));
        }
        3 => (u16_at(data, at + 1)?, 2, 1),
        4 => (u32_at(data, at + 1)?, 4, 2),
        _ => return None,
    };
    let number = |bytes: &[u8]| bytes.iter().fold(0, |n, b| (n << 8) | usize::from(*b));
    let begins = at + 1 + first;
    let ranges = part(data, begins, count.checked_mul(first + font)?)?;
    let end = number(part(data, begins + ranges.len(), first)?);
    // The first range begins with the first letter, and each one ends where the next one begins.
    let mut next = 0;
    let follow = ranges
        .chunks_exact(first + font)
        .enumerate()
        .all(|(n, range)| {
            let (from, font) = range.split_at(first);
            let from = number(from);
            let right = if n == 0 { from == 0 } else { from >= next };
            next = from + 1;
            right && from < letters && number(font) < fonts
        });
    Some(count > 0 && follow && end == letters)
}

/// Where the parts of a compact font begin. Nothing begins at zero, where the font itself does.
#[derive(Default)]
struct Places {
    letters: Option<usize>,
    /// The fonts that it is made of.
    fonts: Option<usize>,
    /// Which of them each letter is from. It is zero when the font names a place that can't be.
    choice: Option<usize>,
}

/// Reads the list of facts about a compact font. The second version of it has one more fact.
fn places(mut facts: &[u8], second: bool) -> Option<Places> {
    let place = |number: Option<i32>| {
        let at = usize::try_from(number?).ok()?;
        (at > 0).then_some(at)
    };
    // The number before the name of a fact belongs to that fact only.
    let mut last = None;
    let mut found = Places::default();
    while let Some((&first, rest)) = facts.split_first() {
        let skip = match first {
            17 => {
                found.letters = place(last.take());
                0
            }
            12 => {
                let number = last.take();
                match rest.first()? {
                    36 => found.fonts = place(number),
                    37 => found.choice = Some(place(number).unwrap_or_default()),
                    _ => {}
                }
                1
            }
            0..=21 => {
                last = None;
                0
            }
            24 if second => {
                last = None;
                0
            }
            28 => {
                last = Some(i32::from(i16::from_be_bytes(
                    rest.get(..2)?.try_into().ok()?,
                )));
                2
            }
            29 => {
                last = Some(i32::from_be_bytes(rest.get(..4)?.try_into().ok()?));
                4
            }
            // A number with a point, until half a byte says that it ends.
            30 => {
                last = None;
                rest.iter().position(|b| b & 15 == 15 || b >> 4 == 15)? + 1
            }
            32..=246 => {
                last = Some(i32::from(first) - 139);
                0
            }
            247..=254 => {
                let next = i32::from(*rest.first()?);
                last = Some(if first < 251 {
                    (i32::from(first) - 247) * 256 + next + 108
                } else {
                    -(i32::from(first) - 251) * 256 - next - 108
                });
                1
            }
            _ => return None,
        };
        facts = rest.get(skip..)?;
    }
    Some(found)
}

/// A Type 1 program, with the lengths of its three parts as the file says them.
pub(super) fn type1(data: &[u8], lengths: [Option<f64>; 3]) -> bool {
    let has = |all: &[u8], what: &[u8]| all.windows(what.len()).any(|w| w == what);
    let clear = |all: &[u8]| all.starts_with(b"%!") && has(all, b"eexec");
    if data.first() == Some(&0x80) {
        // In segments, each with its kind and its size.
        let mut rest = data;
        let mut kinds = Vec::new();
        loop {
            let &[0x80, kind, ref after @ ..] = rest else {
                return false;
            };
            if kind == 3 {
                return kinds.contains(&1) && kinds.contains(&2);
            }
            let Some((size, after)) = after.split_first_chunk::<4>() else {
                return false;
            };
            let size = u32::from_le_bytes(*size) as usize;
            let Some((body, after)) = after.split_at_checked(size) else {
                return false;
            };
            let right = match kind {
                1 => !kinds.is_empty() || clear(body),
                2 => !kinds.is_empty() && body.iter().any(|b| *b != 0),
                _ => false,
            };
            if !right {
                return false;
            }
            kinds.push(kind);
            rest = after;
        }
    }
    let [Some(first), Some(second), third] = lengths else {
        return false;
    };
    let third = third.unwrap_or(0.0);
    let whole = |n: f64| n >= 0.0 && n.fract() == 0.0;
    if !whole(first) || !whole(second) || !whole(third) {
        return false;
    }
    if first < 1.0 || second < 1.0 || first + second + third > data.len() as f64 {
        return false;
    }
    let (first, second) = (first as usize, second as usize);
    let hidden = &data[first..first + second];
    clear(&data[..first]) && hidden.iter().any(|b| *b != 0)
}

/// What a tag of a colour profile has begins with its kind and four empty bytes. For the tags that
/// are needed here, the kind is one of those they may have, and all of it is there.
fn is_typed(name: &[u8; 4], tag: &[u8]) -> bool {
    let &[a, b, c, d, 0, 0, 0, 0, ..] = tag else {
        return false;
    };
    let kinds: &[&[u8; 4]] = match name {
        b"wtpt" | b"rXYZ" | b"gXYZ" | b"bXYZ" => &[b"XYZ "],
        b"rTRC" | b"gTRC" | b"bTRC" | b"kTRC" => &[b"curv", b"para"],
        b"desc" => &[b"desc", b"mluc"],
        b"cprt" => &[b"text", b"mluc"],
        b"A2B0" => &[b"mft1", b"mft2", b"mAB "],
        _ => return true,
    };
    let kind = [a, b, c, d];
    kinds.contains(&&kind) && is_whole(&kind, tag) == Some(true)
}

/// As much of a tag is there as its own counts ask for. What the numbers in it say is not looked
/// at. None when a count itself is missing, or can't be right.
fn is_whole(kind: &[u8; 4], tag: &[u8]) -> Option<bool> {
    let byte = |at: usize| tag.get(at).map(|b| usize::from(*b));
    let whole = match kind {
        b"XYZ " => tag.len() >= 20,
        // A zero ends the text.
        b"text" => tag.get(8..)?.contains(&0),
        b"curv" | b"para" => curve(tag).is_some(),
        // The same text three times: in ASCII, in Unicode, and in a script of its own, which always
        // has 67 bytes.
        b"desc" => {
            let unicode = u32_at(tag, 8)?.checked_add(12)?;
            let count = u32_at(tag, unicode.checked_add(4)?)?;
            let script = count.checked_mul(2)?.checked_add(8)?.checked_add(unicode)?;
            byte(script.checked_add(2)?)? <= 67 && script.checked_add(70)? <= tag.len()
        }
        // A text for each language, with a list of where they are.
        b"mluc" => {
            let (count, size) = (u32_at(tag, 8)?, u32_at(tag, 12)?);
            if count == 0 || size < 12 {
                return None;
            }
            let list = part(tag, 16, count.checked_mul(size)?)?;
            let inside = |entry: &[u8]| {
                let place = u32_at(entry, 8).zip(u32_at(entry, 4));
                place.is_some_and(|(at, size)| {
                    at >= 16 + list.len() && part(tag, at, size).is_some()
                })
            };
            list.chunks_exact(size).all(inside)
        }
        // A curve for each colour, a table of all of them together, and a curve for each colour
        // that comes out.
        b"mft1" | b"mft2" => {
            let (colours, others, points) = (byte(8)?, byte(9)?, byte(10)?);
            if colours == 0 || others == 0 || points == 0 || byte(11)? != 0 {
                return None;
            }
            let colours_of_table = u32::try_from(colours).ok()?;
            let table = points.checked_pow(colours_of_table)?.checked_mul(others)?;
            let (table, rest) = if kind == b"mft1" {
                (table, 48 + 256 * (colours + others))
            } else {
                let (before, after) = (u16_at(tag, 48)?, u16_at(tag, 50)?);
                if !(2..=4096).contains(&before) || !(2..=4096).contains(&after) {
                    return None;
                }
                let curves = colours * before + others * after;
                (table.checked_mul(2)?, 52 + 2 * curves)
            };
            table.checked_add(rest)? <= tag.len()
        }
        // The curves of what comes out have to be there. The matrix, which is always for three
        // colours, comes with the curves before it, and the table with the curves before that. Only
        // the table can make more or less colours of those that there are.
        b"mAB " => {
            let (colours, others) = (byte(8)?, byte(9)?);
            let known = 1..=16;
            if !known.contains(&colours) || !known.contains(&others) || u16_at(tag, 10)? != 0 {
                return None;
            }
            // Zero is the place of a part that is not there.
            let may = |entry: usize, inside: &dyn Fn(usize) -> bool| {
                u32_at(tag, entry).is_some_and(|at| at == 0 || (at >= 32 && inside(at)))
            };
            let is_there = |entry: usize| u32_at(tag, entry).is_some_and(|at| at != 0);
            is_there(16) == is_there(20)
                && is_there(24) == is_there(28)
                && (!is_there(16) || others == 3)
                && (is_there(24) || colours == others)
                && curves(tag, u32_at(tag, 12)?, others)
                && may(16, &|at| part(tag, at, 48).is_some())
                && may(20, &|at| curves(tag, at, others))
                && may(24, &|at| {
                    let grid = tag.get(at..);
                    grid.and_then(|grid| is_grid(grid, colours, others)) == Some(true)
                })
                && may(28, &|at| curves(tag, at, colours))
        }
        _ => false,
    };
    Some(whole)
}

/// How many bytes the curve has that begins here, when all of them are there.
fn curve(data: &[u8]) -> Option<usize> {
    if tag_at(data, 4)? != [0; 4] {
        return None;
    }
    let size = match &tag_at(data, 0)? {
        b"curv" => u32_at(data, 8)?.checked_mul(2)?.checked_add(12)?,
        b"para" if u16_at(data, 10)? == 0 => match u16_at(data, 8)? {
            0 => 16,
            1 => 24,
            2 => 28,
            3 => 32,
            4 => 40,
            _ => return None,
        },
        _ => return None,
    };
    (size <= data.len()).then_some(size)
}

/// As many curves as this follow each other after the head of a tag, with up to three bytes between
/// them.
fn curves(tag: &[u8], at: usize, count: usize) -> bool {
    let mut next = at;
    at >= 32
        && (0..count).all(|_| {
            let size = tag.get(next..).and_then(curve);
            next += size.unwrap_or_default().next_multiple_of(4);
            size.is_some()
        })
}

/// A table that begins here: how many points it has for each colour, with room for 16 of them and
/// zeros in the rest of it, how many bytes a number has, and a number of each other colour for all
/// of the points.
fn is_grid(data: &[u8], colours: usize, others: usize) -> Option<bool> {
    let (points, rest) = part(data, 0, 20)?.split_at(16);
    let size = match *rest {
        [size @ (1 | 2), 0, 0, 0] => usize::from(size),
        _ => return None,
    };
    let (points, rest) = points.split_at_checked(colours)?;
    if rest.iter().any(|count| *count != 0) {
        return None;
    }
    let all = points
        .iter()
        .try_fold(others, |all, count| all.checked_mul(usize::from(*count)))?;
    Some(all > 0 && all.checked_mul(size)?.checked_add(20)? <= data.len())
}

/// The facts of an ICC profile that matter for the file it is in.
pub(super) struct Profile {
    pub major: u8,
    pub class: [u8; 4],
    pub space: [u8; 4],
}

impl Profile {
    /// `None` when it is not whole.
    pub fn read(data: &[u8]) -> Option<Self> {
        let size = u32_at(data, 0)?;
        // What comes after the size that it says is not part of it.
        let data = data.get(..size).filter(|data| data.len() >= 132)?;
        let profile = Self {
            major: data[8],
            class: tag_at(data, 12)?,
            space: tag_at(data, 16)?,
        };
        let between = tag_at(data, 20)?;
        if tag_at(data, 36)? != *b"acsp" || profile.major < 2 {
            return None;
        }
        if !matches!(&between, b"XYZ " | b"Lab ") {
            return None;
        }
        let count = u32_at(data, 128)?;
        let list = part(data, 132, count.checked_mul(12)?)?;
        let mut tags = Vec::new();
        for entry in list.as_chunks::<12>().0 {
            let (at, size) = (u32_at(entry, 4)?, u32_at(entry, 8)?);
            let name = tag_at(entry, 0)?;
            if at < 132 + list.len() || !is_typed(&name, part(data, at, size)?) {
                return None;
            }
            tags.push(name);
        }
        let has = |names: &[&[u8; 4]]| names.iter().all(|name| tags.contains(name));
        // How its colours become others: by tables, or by a curve for each colour.
        let table = has(&[b"A2B0"]);
        let curves = match &profile.space {
            b"GRAY" => has(&[b"kTRC"]),
            b"RGB " => has(&[b"rXYZ", b"gXYZ", b"bXYZ", b"rTRC", b"gTRC", b"bTRC"]),
            _ => false,
        };
        let whole = has(&[b"desc", b"wtpt", b"cprt"]) && (table || curves);
        whole.then_some(profile)
    }
}
