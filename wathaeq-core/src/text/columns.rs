// SPDX-License-Identifier: MPL-2.0
//! Distinguish successive lines of prose from rows of values in page space.

use super::{char_class, BidiClass, Line, RawCluster, Rect, SourcePaint};

struct Cell {
    start: usize,
    len: usize,
    left: f32,
    right: f32,
    words: usize,
    rtl: usize,
    ltr: usize,
    leader: bool,
}

impl Cell {
    fn new(start: usize, items: &[RawCluster]) -> Self {
        let mut cell = Self {
            start,
            len: items.len(),
            left: f32::INFINITY,
            right: f32::NEG_INFINITY,
            words: 0,
            rtl: 0,
            ltr: 0,
            leader: false,
        };
        let mut in_word = false;
        let mut dots = 0;
        for item in items {
            if !item.text.trim().is_empty() {
                if item.rect.x - cell.right > item.font_size * 0.25 {
                    in_word = false;
                }
                cell.left = cell.left.min(item.rect.x);
                cell.right = cell.right.max(item.rect.x + item.rect.w);
            }
            for ch in item.text.chars() {
                if ch.is_whitespace() {
                    in_word = false;
                } else if ch.is_alphabetic() {
                    cell.words += usize::from(!in_word);
                    in_word = true;
                    match char_class(ch) {
                        BidiClass::AL | BidiClass::R => cell.rtl += 1,
                        BidiClass::L => cell.ltr += 1,
                        _ => {}
                    }
                }
                dots = if matches!(ch, '.' | '·' | '_') {
                    dots + 1
                } else {
                    0
                };
                cell.leader |= dots >= 3 || ch == '…';
            }
        }
        cell
    }

    fn aligned(&self, other: &Self, size: f32) -> bool {
        (self.left - other.left)
            .abs()
            .min((self.right - other.right).abs())
            <= size
    }
}

fn cells(line: &Line) -> Vec<Cell> {
    let mut start = 0;
    let mut cells = Vec::new();
    let mut reach = f32::NEG_INFINITY;
    for (i, item) in line.items.iter().enumerate() {
        if item.text.trim().is_empty() {
            continue;
        }
        if reach.is_finite() && item.rect.x - reach > line.font_size {
            // A dense grid is not a set of independent text columns.
            const MAX_COLUMNS: usize = 8;
            if cells.len() + 1 == MAX_COLUMNS {
                return vec![Cell::new(0, &line.items)];
            }
            cells.push(Cell::new(start, &line.items[start..i]));
            start = i;
        }
        reach = reach.max(item.rect.x + item.rect.w);
    }
    cells.push(Cell::new(start, &line.items[start..]));
    cells
}

// Every column needs running text and a common strip of white space on
// every row. One row, short labels, leaders and amounts are too little
// evidence to change the order of a table or a contents page.
fn prose(rows: &[Vec<Cell>], size: f32) -> bool {
    if rows.len() < 2 || rows.iter().flatten().any(|c| c.leader || c.words == 0) {
        return false;
    }
    let mut edge = f32::NEG_INFINITY;
    for (i, first) in rows[0].iter().enumerate() {
        let mut right = f32::NEG_INFINITY;
        let mut phrases = 0;
        for row in rows {
            let cell = &row[i];
            if cell.left - edge < size * 1.5 || !cell.aligned(first, size) {
                return false;
            }
            right = right.max(cell.right);
            phrases += usize::from(cell.words >= 2);
        }
        if phrases * 2 < rows.len() || phrases < 2 {
            return false;
        }
        edge = right;
    }
    true
}

fn pieces(line: Line, cells: &[Cell], table: bool) -> impl Iterator<Item = Line> + '_ {
    let mut items = line.items.into_iter();
    cells.iter().map(move |cell| {
        let mut part: Vec<_> = items.by_ref().take(cell.len).collect();
        if table {
            // Word draws a space outside each cell. Supply one separator per cell.
            let visible = |c: &RawCluster| !c.text.trim().is_empty();
            let first = part.iter().position(visible).unwrap_or(0);
            let last = part.iter().rposition(visible).unwrap_or(0);
            part.truncate(last + 1);
            part.drain(..first);
        }
        Line {
            baseline_y: line.baseline_y,
            font_size: line.font_size,
            items: part,
            table,
            same_row: false,
        }
    })
}

/// Lines are sorted by baseline, then by X. Inspect each cluster a bounded
/// number of times and move it at most once.
pub(super) fn arrange(lines: Vec<Line>, paints: &[(Rect, SourcePaint)]) -> Vec<Line> {
    if lines.len() < 2
        || !lines.iter().any(|l| {
            l.items
                .windows(2)
                .any(|w| w[1].rect.x - (w[0].rect.x + w[0].rect.w) > l.font_size)
        })
    {
        return lines;
    }
    let rows: Vec<_> = lines.iter().map(cells).collect();
    if rows.iter().all(|row| row.len() == 1) {
        return lines;
    }
    // A horizontal rule through the gutter is strong table evidence.
    // Blocks do not overlap in Y, so each rule is inspected at most once.
    let mut rules: Vec<_> = paints
        .iter()
        .filter_map(|(r, paint)| {
            (matches!(paint, SourcePaint::Thin(_) | SourcePaint::Rule(_)) && r.h <= 2. && r.w > r.h)
                .then_some(r)
        })
        .collect();
    rules.sort_by(|a, b| a.y.total_cmp(&b.y));
    let mut out = Vec::with_capacity(lines.len());
    let mut lines = lines.into_iter().peekable();
    let mut i = 0;
    while let Some(line) = lines.next() {
        let count = rows[i].len();
        let size = line.font_size;
        if count == 1 {
            out.push(line);
            i += 1;
            continue;
        }
        let mut block = vec![line];
        while i + block.len() < rows.len() && rows[i + block.len()].len() == count {
            let last = block.last().unwrap();
            let next = lines.peek().unwrap();
            if next.baseline_y - last.baseline_y > 4.0 * last.font_size.max(next.font_size) {
                break;
            }
            block.push(lines.next().unwrap());
        }
        let end = i + block.len();
        let group = &rows[i..end];
        let top = block[0].baseline_y;
        let bottom = block.last().unwrap().baseline_y;
        let first = rules.partition_point(|r| r.y <= top);
        let ruled = rules[first..].iter().take_while(|r| r.y < bottom).any(|r| {
            group[0]
                .windows(2)
                .any(|pair| r.x <= pair[0].right && r.x + r.w >= pair[1].left)
        });
        if !ruled && prose(group, size) {
            let rtl = group.iter().flatten().map(|c| c.rtl).sum::<usize>()
                > group.iter().flatten().map(|c| c.ltr).sum::<usize>();
            let mut columns: Vec<Vec<Line>> = (0..count).map(|_| Vec::new()).collect();
            for (line, row) in block.into_iter().zip(group) {
                for (column, part) in columns.iter_mut().zip(pieces(line, row, false)) {
                    column.push(part);
                }
            }
            i = end;
            // The shorter column may have finished before the other.
            while i < rows.len() && rows[i].len() == 1 {
                let tail = &rows[i][0];
                let Some(col) = group[0].iter().position(|c| c.aligned(tail, size)) else {
                    break;
                };
                let next = lines.peek().unwrap();
                if next.baseline_y - columns[col].last().unwrap().baseline_y > 4. * size
                    || (col > 0 && tail.left <= group[0][col - 1].right)
                    || (col + 1 < count && tail.right >= group[0][col + 1].left)
                {
                    break;
                }
                columns[col].push(lines.next().unwrap());
                i += 1;
            }
            tracing::trace!(
                columns = count,
                rtl,
                rows = group.len(),
                "reading independent PDF columns"
            );
            if rtl {
                columns.reverse();
            }
            out.extend(columns.into_iter().flatten());
            continue;
        }
        // The headings establish cell order even on a row containing
        // only Latin product codes, quantities and prices.
        let rtl_header = group.len() > 1 && group[0].iter().all(|c| c.rtl > 0 && c.ltr == 0);
        for (mut line, row) in block.into_iter().zip(group) {
            let drawn_from_right = row.windows(2).all(|pair| {
                line.items[pair[0].start].stream_idx > line.items[pair[1].start].stream_idx
            });
            let arabic = row.iter().any(|c| c.rtl > 0);
            let aligned = row.iter().zip(&group[0]).all(|(c, h)| c.aligned(h, size));
            let rtl = rtl_header && (drawn_from_right || !arabic && aligned)
                || count >= 3 && arabic && drawn_from_right;
            // Word can put the space between a Latin and an Arabic word
            // outside the cell. Keep that row together so the original
            // drawing order can put its spaces back.
            let word_spaces = arabic
                && line.items[0].text.trim().is_empty()
                && !line.items.iter().any(|c| c.in_reversed_chars);
            if !rtl || word_spaces {
                line.table = rtl;
                out.push(line);
                continue;
            }
            let mut parts: Vec<_> = pieces(line, row, true).collect();
            parts.reverse();
            for part in &mut parts[1..] {
                part.same_row = true;
            }
            out.extend(parts);
        }
        i = end;
    }
    out
}
