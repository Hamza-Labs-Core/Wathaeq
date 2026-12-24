// SPDX-License-Identifier: MPL-2.0
//! Names that are divided: between two lines of a cell or a column, with a hyphen, or between two
//! pages.
//!
//! The text of a page goes on with the next cell of the same row, so the search does not find a
//! name that goes on below. Here each cell is looked at alone. Where nobody can be sure that the
//! two ends belong together, the page is named and nothing is marked.

use crate::document::Rect;
use crate::search::{find_matches, normalize_for_search, with_single_spaces};
use crate::text::{covers, PageText};
use std::ops::Range;

/// Comparing more than this on one page takes too long.
const MOST_LOOKS: usize = 8_000_000;
/// Words with more room between them are in two cells, by the size of the letters.
const GAP: f32 = 0.75;
/// A line that is further down than this many sizes is not the next one.
const NEXT: f32 = 3.0;
/// A header or a footer has no more lines than this.
const EDGE: usize = 4;

/// Where the two ends of a divided name are.
#[derive(Debug, Default)]
pub struct Divided {
    /// Places to mark, by page.
    pub marks: Vec<(usize, Rect)>,
    /// Pages where a name may be divided, but nobody can be sure.
    pub unsure: Vec<usize>,
}

/// Letters of one line without a wide gap between them.
struct Cell {
    /// As a search compares it, and where in the text of the page each byte of it comes from.
    text: String,
    places: Vec<(usize, usize)>,
    /// It ends with a hyphen that a search leaves out.
    hyphen: bool,
    line: usize,
    from: f32,
    to: f32,
    /// How far down its lower edge is.
    down: f32,
    size: f32,
}

/// A cell that is still being read.
struct Open {
    text: String,
    at: Vec<usize>,
    last: Option<usize>,
    from: f32,
    to: f32,
    down: f32,
    size: f32,
}

#[derive(Clone, Copy, PartialEq)]
enum At {
    /// Between two words, or behind the hyphen of a name.
    Break,
    /// Inside a word.
    Word,
}

/// The two ends of a name that is divided there.
struct Split<'q> {
    head: &'q str,
    tail: &'q str,
    at: At,
}

/// How a cell ends with the first part of a name.
struct End {
    start: usize,
    /// The part begins where a word does.
    whole: bool,
    /// Nothing else is likely if the rest follows below.
    sure: bool,
    /// The word goes on somewhere, or can do so.
    goes_on: bool,
}

enum Begin<'q> {
    All,
    /// The whole cell is a part of the name, and this must follow.
    Part(&'q str),
    No,
}

/// The rest of a name was found below.
struct Rest {
    spans: Vec<Range<usize>>,
    /// Nothing else can be meant.
    sure: bool,
    /// It ends where a word does.
    whole: bool,
}

fn splits(name: &str) -> Vec<Split<'_>> {
    let mut all = Vec::new();
    let mut before = ' ';
    for (i, c) in name.char_indices() {
        let (head, tail) = name.split_at(i);
        if c == ' ' && !tail.trim().is_empty() && !head.is_empty() {
            all.push(Split {
                head,
                tail: &tail[1..],
                at: At::Break,
            });
        } else if before == '-' && c != ' ' && head.len() > 1 {
            let at = At::Break;
            all.push(Split { head, tail, at });
        } else if before.is_alphanumeric() && c.is_alphanumeric() {
            let at = At::Word;
            all.push(Split { head, tail, at });
        }
        before = c;
    }
    all
}

fn has_two(text: &str) -> bool {
    text.chars().nth(1).is_some()
}

impl Cell {
    fn end(&self, split: &Split) -> Option<End> {
        let whole = |rest: &str| !rest.ends_with(char::is_alphanumeric);
        if split.at == At::Break {
            let rest = self.text.strip_suffix(split.head)?;
            return Some(End {
                start: rest.len(),
                whole: whole(rest),
                sure: true,
                goes_on: true,
            });
        }
        let shown = self.text.strip_suffix('-');
        let shown = shown.and_then(|text| text.strip_suffix(split.head));
        let has_hyphen = shown.is_some() || self.hyphen;
        let rest = shown.or_else(|| self.text.strip_suffix(split.head))?;
        let is_long = has_two(split.head) && has_two(split.tail);
        // Without a hyphen it is only a word like any other, unless the rest is right below.
        (has_hyphen || is_long && whole(rest)).then(|| End {
            start: rest.len(),
            whole: whole(rest),
            sure: has_hyphen && is_long && whole(rest),
            goes_on: has_hyphen,
        })
    }

    fn begin<'q>(&self, name: &'q str) -> Begin<'q> {
        if self.text.starts_with(name) {
            return Begin::All;
        }
        if let Some(more) = name.strip_prefix(self.text.as_str()) {
            if let Some(more) = more.strip_prefix(' ') {
                return Begin::Part(more);
            }
            if self.hyphen || self.text.ends_with('-') {
                return Begin::Part(more);
            }
        }
        let part = self.text.strip_suffix('-').filter(|part| !part.is_empty());
        match part.and_then(|part| name.strip_prefix(part)) {
            Some(more) if more.starts_with(char::is_alphanumeric) => Begin::Part(more),
            _ => Begin::No,
        }
    }

    /// Whether `name` follows the number of a line or an item.
    fn begins_after_number(&self, name: &str) -> bool {
        let is_number = |c: char| c.is_numeric() || matches!(c, '.' | ')' | '(' | ':' | '-');
        let rest = self.text.trim_start_matches(is_number);
        rest.len() < self.text.len() && rest.trim_start().starts_with(name)
    }
}

/// A box as it is when the lines run from left to right and down the page: where it begins and
/// ends along the line, its lower edge, and its height.
fn level(r: &Rect, rotation: u16) -> (f32, f32, f32, f32) {
    match rotation % 360 {
        90 => (r.y, r.y + r.h, -r.x, r.w),
        180 => (-r.x - r.w, -r.x, -r.y, r.h),
        270 => (-r.y - r.h, -r.y, r.x + r.w, r.w),
        _ => (r.x, r.x + r.w, r.y + r.h, r.h),
    }
}

/// The cells of a page. The boxes of `turned` letters are lower than those of others.
fn cells(text: &PageText, turned: bool) -> Vec<Cell> {
    let height = if turned { 0.7 } else { 1.15 };
    let mut all = Vec::new();
    let mut glyphs = text.glyphs.as_slice();
    let mut start = 0;
    for (number, line) in text.text.split('\n').enumerate() {
        let end = start + line.len();
        let skip = glyphs.partition_point(|g| g.byte_end <= start);
        glyphs = &glyphs[skip..];
        let (mine, rest) = glyphs.split_at(glyphs.partition_point(|g| g.byte_start < end));
        glyphs = rest;
        start = end + 1;

        let letters: Vec<_> = mine
            .iter()
            .filter(|g| !text.slice(g.byte_start..g.byte_end).trim().is_empty())
            .map(|g| (g.byte_start..g.byte_end, level(&g.rect, text.rotation)))
            .collect();
        let mut order: Vec<usize> = (0..letters.len()).collect();
        order.sort_by(|&a, &b| letters[a].1 .0.total_cmp(&letters[b].1 .0));
        let mut cell_of = vec![0; letters.len()];
        let mut open: Vec<Open> = Vec::new();
        for i in order {
            let (from, to, down, high) = letters[i].1;
            let size = high / height;
            match open.last_mut() {
                Some(cell) if from <= cell.to + size * GAP => {
                    cell.to = cell.to.max(to);
                    cell.down = cell.down.max(down);
                    cell.size = cell.size.max(size);
                }
                _ => open.push(Open {
                    text: String::new(),
                    at: Vec::new(),
                    last: None,
                    from,
                    to,
                    down,
                    size,
                }),
            }
            cell_of[i] = open.len() - 1;
        }
        for (i, (range, _)) in letters.iter().enumerate() {
            let cell = &mut open[cell_of[i]];
            if let Some(last) = cell.last {
                let end = letters[last].0.end;
                let between = text.slice(end..range.start);
                if last + 1 != i || between.contains(char::is_whitespace) {
                    cell.text.push(' ');
                    cell.at.push(end);
                }
            }
            let letter = text.slice(range.clone());
            cell.text.push_str(letter);
            cell.at.extend(range.start..range.start + letter.len());
            cell.last = Some(i);
        }
        for cell in open {
            let (words, map) = normalize_for_search(&cell.text);
            let (words, map) = with_single_spaces(&words, &map);
            let place = |&(s, e): &(usize, usize)| (cell.at[s], cell.at[e - 1] + 1);
            if words.is_empty() {
                continue;
            }
            all.push(Cell {
                places: map.iter().map(place).collect(),
                text: words,
                hyphen: cell.text.ends_with('\u{AD}'),
                line: number,
                from: cell.from,
                to: cell.to,
                down: cell.down,
                size: cell.size,
            });
        }
    }
    all
}

/// One reading of a page.
struct Sheet<'a> {
    text: &'a PageText,
    cells: Vec<Cell>,
    /// The cells from the top down.
    order: Vec<usize>,
    /// The place of each cell in `order`.
    rank: Vec<usize>,
    lines: usize,
    /// What the search finds in this reading anyway, and what was marked.
    found: Vec<Range<usize>>,
    marked: Vec<Range<usize>>,
    looks: usize,
}

impl<'a> Sheet<'a> {
    fn new(text: &'a PageText, turned: bool, name: &str) -> Self {
        let cells = cells(text, turned);
        let mut order: Vec<usize> = (0..cells.len()).collect();
        order.sort_by(|&a, &b| cells[a].down.total_cmp(&cells[b].down));
        let mut rank = vec![0; cells.len()];
        for (i, cell) in order.iter().enumerate() {
            rank[*cell] = i;
        }
        let found = find_matches(0, &text.text, name);
        Self {
            text,
            order,
            rank,
            lines: cells.last().map_or(0, |cell| cell.line + 1),
            cells,
            found: found.iter().map(|m| m.start..m.end).collect(),
            marked: Vec::new(),
            looks: 0,
        }
    }

    /// Where a part of a cell is in the text of the page.
    fn spans(&self, cell: &Cell, part: Range<usize>) -> Vec<Range<usize>> {
        let mut spans: Vec<Range<usize>> = Vec::new();
        for (i, c) in cell.text[part.clone()].char_indices() {
            if c == ' ' {
                continue;
            }
            let (start, end) = cell.places[part.start + i];
            match spans.last_mut() {
                Some(last)
                    if start <= last.end || self.text.slice(last.end..start).trim().is_empty() =>
                {
                    last.end = last.end.max(end);
                }
                _ => spans.push(start..end),
            }
        }
        spans
    }

    /// Whether the search finds this, or it is marked.
    fn is_known(&self, spans: &[Range<usize>]) -> bool {
        spans.iter().all(|span| {
            let i = self.found.partition_point(|f| f.end < span.end);
            let holds = |f: &Range<usize>| f.start <= span.start && span.end <= f.end;
            self.found.get(i).is_some_and(holds) || self.marked.iter().any(holds)
        })
    }

    /// The cells of the next line below `at` in its column.
    fn below(&mut self, at: usize) -> Vec<usize> {
        let cell = &self.cells[at];
        let mut next: Vec<usize> = Vec::new();
        let mut last = cell.down + cell.size * NEXT;
        for &i in &self.order[self.rank[at] + 1..] {
            let other = &self.cells[i];
            self.looks += 1;
            if other.down > last || self.looks > MOST_LOOKS {
                break;
            }
            let is_lower = other.down > cell.down + cell.size.min(other.size) * 0.4;
            if is_lower && other.from < cell.to && other.to > cell.from {
                if next.is_empty() {
                    last = last.min(other.down + other.size * 0.4);
                }
                next.push(i);
            }
        }
        next
    }

    /// Whether another line is close above `at` in its column.
    fn has_above(&mut self, at: usize) -> bool {
        let cell = &self.cells[at];
        for &i in self.order[..self.rank[at]].iter().rev() {
            let other = &self.cells[i];
            self.looks += 1;
            if other.down < cell.down - cell.size * NEXT || self.looks > MOST_LOOKS {
                return false;
            }
            let is_higher = other.down < cell.down - cell.size.min(other.size) * 0.4;
            if is_higher && other.from < cell.to && other.to > cell.from {
                return true;
            }
        }
        false
    }

    /// Whether `name` goes on below the cell `at`, over as many lines as it takes.
    fn follow(&mut self, mut at: usize, mut name: &str) -> Option<Rest> {
        let mut spans = Vec::new();
        let mut sure = true;
        loop {
            let below = self.below(at);
            sure &= below.len() == 1;
            let mut next = None;
            for i in below {
                let cell = &self.cells[i];
                match cell.begin(name) {
                    Begin::All => {
                        spans.extend(self.spans(cell, 0..name.len()));
                        let whole = !cell.text[name.len()..].starts_with(char::is_alphanumeric);
                        return Some(Rest { spans, sure, whole });
                    }
                    Begin::Part(more) => next = Some((i, more)),
                    Begin::No if cell.begins_after_number(name) => {
                        return Some(Rest {
                            spans,
                            sure: false,
                            whole: true,
                        });
                    }
                    Begin::No => {}
                }
            }
            let (i, more) = next?;
            let cell = &self.cells[i];
            spans.extend(self.spans(cell, 0..cell.text.len()));
            (at, name) = (i, more);
        }
    }

    /// Mark the name where it is divided on this page. True when nobody can be sure somewhere.
    fn within(&mut self, splits: &[Split]) -> bool {
        let mut unsure = false;
        let mut open: Vec<(usize, &Split)> = Vec::new();
        for split in splits {
            for i in 0..self.cells.len() {
                self.looks += 1;
                if self.looks > MOST_LOOKS {
                    return true;
                }
                let cell = &self.cells[i];
                let Some(end) = cell.end(split) else {
                    continue;
                };
                let head = self.spans(cell, end.start..end.start + split.head.len());
                self.looks += self.marked.len();
                if self.is_known(&head) {
                    continue;
                }
                match self.follow(i, split.tail) {
                    Some(rest) if self.is_known(&rest.spans) && !rest.spans.is_empty() => {}
                    Some(rest) if end.sure && rest.sure => {
                        self.marked.extend(head);
                        self.marked.extend(rest.spans);
                    }
                    Some(rest) => unsure |= end.goes_on || rest.whole,
                    None if end.goes_on && end.whole => open.push((i, split)),
                    None => {}
                }
            }
        }
        // It can go on in the next column.
        for (i, split) in open {
            if unsure || self.looks > MOST_LOOKS {
                return true;
            }
            unsure = !self.begins(split.tail, Some(i)).is_empty();
        }
        unsure
    }

    /// The cells that begin with `name`, or with a part of it, and that nobody marked.
    fn begins(&mut self, name: &str, without: Option<usize>) -> Vec<usize> {
        self.looks += self.cells.len();
        let is_one = |i: &usize| {
            let cell = &self.cells[*i];
            let part = match cell.begin(name) {
                Begin::All => 0..name.len(),
                Begin::Part(_) => 0..cell.text.len(),
                Begin::No => return cell.begins_after_number(name),
            };
            !self.is_known(&self.spans(cell, part))
        };
        let all = (0..self.cells.len()).filter(|i| Some(*i) != without);
        all.filter(is_one).collect()
    }

    /// The only cell of the first or the last line.
    fn only(&self, last: bool) -> Option<usize> {
        let at = if last {
            *self.order.last()?
        } else {
            *self.order.first()?
        };
        let line = self.cells[at].line;
        let mut same = self.cells.iter().filter(|cell| cell.line == line);
        (same.next().is_some() && same.next().is_none()).then_some(at)
    }
}

/// Mark the name where it begins at the end of `first` and goes on at the start of `second`. True
/// when it can be, but nobody can be sure.
fn between(first: &mut Sheet, second: &mut Sheet, splits: &[Split]) -> bool {
    let mut unsure = false;
    for split in splits {
        let mut heads = Vec::new();
        for i in 0..first.cells.len() {
            first.looks += 1;
            if first.looks > MOST_LOOKS {
                return true;
            }
            let cell = &first.cells[i];
            let Some(end) = cell.end(split).filter(|end| end.goes_on && end.whole) else {
                continue;
            };
            let head = first.spans(cell, end.start..end.start + split.head.len());
            let at_end = cell.line + EDGE >= first.lines;
            if !first.is_known(&head) && (at_end || first.below(i).is_empty()) {
                heads.push((i, head, end.sure));
            }
        }
        if heads.is_empty() {
            continue;
        }
        let mut tails = second.begins(split.tail, None);
        tails.retain(|&i| second.cells[i].line < EDGE || !second.has_above(i));
        match (heads.as_mut_slice(), tails.as_slice()) {
            (_, []) => {}
            ([(i, head, true)], [j])
                if first.only(true) == Some(*i)
                    && second.only(false) == Some(*j)
                    && matches!(second.cells[*j].begin(split.tail), Begin::All) =>
            {
                let tail = second.spans(&second.cells[*j], 0..split.tail.len());
                first.marked.append(head);
                second.marked.extend(tail);
            }
            _ => unsure = true,
        }
    }
    unsure || second.looks > MOST_LOOKS
}

/// Look for `query` where it is divided between lines, columns or pages, so that the search does
/// not find it. `pages` are the texts of all pages in order, as far as they are known.
pub fn find_divided<'a>(
    pages: impl IntoIterator<Item = Option<&'a PageText>>,
    query: &str,
) -> Divided {
    let (name, map) = normalize_for_search(query.trim());
    let (name, _) = with_single_spaces(&name, &map);
    let name = name.trim();
    let splits = splits(name);
    let mut all = Divided::default();
    if splits.is_empty() {
        return all;
    }
    let mut before: Option<(usize, Sheet)> = None;
    for (page, text) in pages.into_iter().enumerate() {
        let Some(text) = text else {
            if let Some((page, last)) = before.take() {
                add(&mut all, page, &last);
            }
            continue;
        };
        // A page that is turned as a whole is read laid level.
        let laid = text.apart.as_deref();
        let laid = laid.filter(|laid| laid.rotation != text.rotation);
        let laid = laid.unwrap_or(text);
        let mut sheet = Sheet::new(laid, laid.rotation != text.rotation, name);
        let mut unsure = sheet.within(&splits);
        for other in text.readings().skip(1) {
            if !std::ptr::eq(other, laid) {
                let mut other = Sheet::new(other, other.rotation != text.rotation, name);
                unsure |= other.within(&splits);
                add(&mut all, page, &other);
            }
        }
        if let Some((page, mut last)) = before.take() {
            if between(&mut last, &mut sheet, &splits) {
                all.unsure.push(page);
                unsure = true;
            }
            add(&mut all, page, &last);
        }
        if unsure {
            all.unsure.push(page);
        }
        before = Some((page, sheet));
    }
    if let Some((page, last)) = before {
        add(&mut all, page, &last);
    }
    all
}

/// Where the marks of a reading are on its page.
fn add(all: &mut Divided, page: usize, sheet: &Sheet) {
    let start = all.marks.len();
    for span in &sheet.marked {
        for new in sheet.text.selection_rects(span.clone()) {
            let mut known = all.marks[start..].iter();
            if !known.any(|(_, old)| covers(old, &new)) {
                all.marks.push((page, new));
            }
        }
    }
}
