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
/// A header or a footer has no more lines than this. Only marks depend on it.
const EDGE: usize = 4;

/// Where the two ends of a divided name are.
#[derive(Debug, Default)]
pub struct Divided {
    /// Places to mark, by page.
    pub marks: Vec<(usize, Rect)>,
    /// Pages where a name may be divided, but nobody can be sure.
    pub unsure: Vec<usize>,
    /// Pages that there was no time for.
    pub unchecked: Vec<usize>,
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
    /// Beside a sign, as in an address.
    Sign,
}

/// Half of a name with this many letters or more hardly ever begins or ends a line by chance.
const LONG_NAME: usize = 5;

/// The two ends of a name that is divided there.
struct Split<'q> {
    head: &'q str,
    tail: &'q str,
    at: At,
    /// Of a name with [`LONG_NAME`] letters or more.
    long: bool,
}

/// How a cell ends with the first part of a name.
struct End {
    start: usize,
    /// The part begins where a word does.
    whole: bool,
    /// Nothing else is likely if the rest follows below.
    sure: bool,
    /// The word goes on somewhere, or can do so. If not, it is a word like any other, and only a
    /// rest that ends like a word says more.
    goes_on: bool,
    /// The rest can be in another place than the next line. A word without a hyphen is only looked
    /// for right below, because its halves are often words that stand anywhere, as "an" and "and".
    far: bool,
}

enum Begin<'q> {
    All,
    /// The whole cell is a part of the name, and this must follow.
    Part(&'q str),
    /// The same, but the cell ends inside a word and has no hyphen.
    Cut(&'q str),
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
    let long = name.chars().nth(LONG_NAME - 1).is_some();
    let mut before = ' ';
    for (i, c) in name.char_indices() {
        let (head, tail) = name.split_at(i);
        if c == ' ' && !tail.trim().is_empty() && !head.is_empty() {
            all.push(Split {
                head,
                tail: &tail[1..],
                at: At::Break,
                long,
            });
        } else if before == '-' && c != ' ' && head.len() > 1 {
            let at = At::Break;
            all.push(Split {
                head,
                tail,
                at,
                long,
            });
        } else if before.is_alphanumeric() && c.is_alphanumeric() {
            let at = At::Word;
            all.push(Split {
                head,
                tail,
                at,
                long,
            });
        } else if before != ' ' && c != ' ' {
            let at = At::Sign;
            all.push(Split {
                head,
                tail,
                at,
                long,
            });
        }
        before = c;
    }
    all
}

fn has_two(text: &str) -> bool {
    text.chars().nth(1).is_some()
}

/// So many letters hardly ever stand together by chance.
fn is_long(text: &str) -> bool {
    text.chars().nth(3).is_some()
}

/// Whether a word begins behind this text. Arabic writes short words and the article together with
/// the next word.
fn begins_word(before: &str) -> bool {
    let short = |c: char| matches!(c, 'و' | 'ف' | 'ب' | 'ل' | 'ك' | 'ا');
    !before
        .trim_end_matches(short)
        .ends_with(char::is_alphanumeric)
}

fn ends_word(after: &str) -> bool {
    !after.starts_with(char::is_alphanumeric)
}

impl Cell {
    fn end(&self, split: &Split) -> Option<End> {
        let is_whole = |rest: &str| !rest.ends_with(char::is_alphanumeric);
        let is_likely = |rest: &str| begins_word(rest) || is_long(split.head);
        let shown = self.text.strip_suffix('-').filter(|_| split.at == At::Word);
        let shown = shown.and_then(|text| text.strip_suffix(split.head));
        let has_hyphen = split.at == At::Word && (shown.is_some() || self.hyphen);
        let rest = shown.or_else(|| self.text.strip_suffix(split.head))?;
        let (start, whole, likely) = (rest.len(), is_whole(rest), is_likely(rest));
        let goes_on = has_hyphen || split.at == At::Break;
        let sure = split.at == At::Break
            || has_hyphen && has_two(split.head) && has_two(split.tail) && whole;
        (goes_on || likely || split.at == At::Word && split.long).then_some(End {
            start,
            whole,
            sure,
            goes_on,
            far: match split.at {
                At::Break => true,
                At::Word => has_hyphen && likely,
                At::Sign => likely,
            },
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
            return Begin::Cut(more);
        }
        let part = self.text.strip_suffix('-').filter(|part| !part.is_empty());
        match part.and_then(|part| name.strip_prefix(part)) {
            Some(more) if more.starts_with(char::is_alphanumeric) => Begin::Part(more),
            _ => Begin::No,
        }
    }

    /// What comes after `name` when that follows the number of a line or an item.
    fn after_number(&self, name: &str) -> Option<&str> {
        let is_number = |c: char| c.is_numeric() || matches!(c, '.' | ')' | '(' | ':' | '-');
        let rest = self.text.trim_start_matches(is_number);
        let rest = Some(rest).filter(|rest| rest.len() < self.text.len());
        rest?.trim_start().strip_prefix(name)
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
            .filter_map(|g| {
                // A replaced text can have spaces at its ends.
                let all = text.slice(g.byte_start..g.byte_end);
                let start = g.byte_start + all.len() - all.trim_start().len();
                let words = start..start + all.trim().len();
                (!words.is_empty()).then(|| (words, level(&g.rect, text.rotation)))
            })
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

    /// Whether `name` goes on below the cell `at`, over as many lines as it takes. If not, what is
    /// still missing behind the last line that is a part of it.
    fn follow<'q>(&mut self, mut at: usize, mut name: &'q str) -> Result<Rest, &'q str> {
        let mut spans = Vec::new();
        let mut sure = true;
        loop {
            let below = self.below(at);
            sure &= below.len() == 1;
            let mut next = None;
            let unsure = |spans, whole| Rest {
                spans,
                sure: false,
                whole,
            };
            for i in below {
                let cell = &self.cells[i];
                match cell.begin(name) {
                    Begin::All => {
                        spans.extend(self.spans(cell, 0..name.len()));
                        let whole = ends_word(&cell.text[name.len()..]);
                        return Ok(Rest { spans, sure, whole });
                    }
                    // Nobody knows which of them it is.
                    Begin::Part(_) | Begin::Cut(_) if next.is_some() => {
                        return Ok(unsure(spans, true));
                    }
                    Begin::Part(more) => next = Some((i, more)),
                    Begin::Cut(more) => {
                        sure = false;
                        next = Some((i, more));
                    }
                    Begin::No => {
                        if let Some(after) = cell.after_number(name) {
                            return Ok(unsure(spans, ends_word(after)));
                        }
                    }
                }
            }
            let (i, more) = next.ok_or(name)?;
            let cell = &self.cells[i];
            spans.extend(self.spans(cell, 0..cell.text.len()));
            (at, name) = (i, more);
        }
    }

    /// Mark the name where it is divided on this page. True when nobody can be sure somewhere.
    fn within(&mut self, splits: &[Split]) -> bool {
        let mut unsure = false;
        let mut open: Vec<(usize, &str, bool)> = Vec::new();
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
                    Ok(rest) if self.is_known(&rest.spans) && !rest.spans.is_empty() => {}
                    Ok(rest) if end.sure && rest.sure => {
                        self.marked.extend(head);
                        self.marked.extend(rest.spans);
                    }
                    Ok(rest)
                        if end.goes_on
                            || rest.whole
                            || is_long(split.tail)
                            || split.at == At::Word && split.long =>
                    {
                        unsure = true;
                    }
                    rest if end.far => {
                        open.push((i, split.tail, end.goes_on));
                        if let Err(more) = rest {
                            if more.len() < split.tail.len() {
                                open.push((i, more, end.goes_on));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        // It can go on in the next column.
        for heads in open.chunk_by(|a, b| (a.1, a.2) == (b.1, b.2)) {
            if unsure || self.looks > MOST_LOOKS {
                return true;
            }
            let (_, tail, goes_on) = heads[0];
            let tails = self.begins(tail, goes_on);
            // A cell does not go on in itself.
            unsure = match tails.as_slice() {
                [] => false,
                [tail] => heads.iter().any(|(head, ..)| head != tail),
                _ => true,
            };
        }
        unsure
    }

    /// The cells that begin with `name`, or with a part of it, and that nobody marked. All of them
    /// if the word before `goes_on`, else only those where the name ends like a word.
    fn begins(&mut self, name: &str, goes_on: bool) -> Vec<usize> {
        self.looks += self.cells.len();
        let mut all = Vec::new();
        for i in 0..self.cells.len() {
            let cell = &self.cells[i];
            let (part, more) = match cell.begin(name) {
                Begin::All => {
                    if !goes_on && !is_long(name) && !ends_word(&cell.text[name.len()..]) {
                        continue;
                    }
                    (0..name.len(), None)
                }
                Begin::Part(more) | Begin::Cut(more) => (0..cell.text.len(), Some(more)),
                Begin::No => {
                    let after = cell.after_number(name);
                    if after.is_some_and(|after| goes_on || ends_word(after)) {
                        all.push(i);
                    }
                    continue;
                }
            };
            if self.is_known(&self.spans(cell, part)) {
                continue;
            }
            if let Some(more) = more.filter(|_| !goes_on) {
                let rest = self.follow(i, more);
                let is_one = rest.is_ok_and(|rest| rest.whole || is_long(name));
                if !is_one {
                    continue;
                }
            }
            all.push(i);
        }
        all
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
/// when it can begin and go on anywhere else on them, because a header or a note can be between.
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
            let Some(end) = cell.end(split).filter(|end| end.far) else {
                continue;
            };
            let head = first.spans(cell, end.start..end.start + split.head.len());
            if !first.is_known(&head) {
                heads.push((i, head, end));
            }
        }
        if heads.is_empty() {
            continue;
        }
        // More lines of the first page can be a part of it.
        for (i, _, end) in &heads {
            if let Err(more) = first.follow(*i, split.tail) {
                unsure |=
                    more.len() < split.tail.len() && !second.begins(more, end.goes_on).is_empty();
            }
        }
        let mut tails = second.begins(split.tail, true);
        let near = |first: &mut Sheet, i: usize| {
            first.cells[i].line + EDGE >= first.lines || first.below(i).is_empty()
        };
        let mut last = (0..heads.len()).filter(|&n| near(&mut *first, heads[n].0));
        let last = last.next().filter(|_| last.next().is_none());
        let mut top = (0..tails.len())
            .filter(|&n| second.cells[tails[n]].line < EDGE || !second.has_above(tails[n]));
        let top = top.next().filter(|_| top.next().is_none());
        if let (Some(n), Some(m)) = (last, top) {
            let (i, j) = (heads[n].0, tails[m]);
            let end = &heads[n].2;
            if end.sure
                && end.whole
                && first.only(true) == Some(i)
                && second.only(false) == Some(j)
                && matches!(second.cells[j].begin(split.tail), Begin::All)
            {
                let tail = second.spans(&second.cells[j], 0..split.tail.len());
                first.marked.append(&mut heads[n].1);
                second.marked.extend(tail);
                heads.remove(n);
                tails.remove(m);
            }
        }
        unsure |= !tails.is_empty() && heads.iter().any(|(.., end)| end.goes_on);
        if !unsure && heads.iter().any(|(.., end)| !end.goes_on) {
            unsure = !second.begins(split.tail, false).is_empty();
        }
    }
    unsure || second.looks > MOST_LOOKS
}

/// Look for `query` where it is divided between lines, columns or pages, so that the search does
/// not find it. `pages` are the texts of all pages in order, as far as they are known. Once
/// `is_late` says so, the other pages are not looked at any more.
pub fn find_divided<'a>(
    pages: impl IntoIterator<Item = Option<&'a PageText>>,
    query: &str,
    is_late: impl Fn() -> bool,
) -> Divided {
    let (name, map) = normalize_for_search(query.trim());
    let (name, _) = with_single_spaces(&name, &map);
    let name = name.trim();
    let splits = splits(name);
    let mut all = Divided::default();
    if splits.is_empty() {
        return all;
    }
    // The last page with words, in all its readings.
    let mut before: Option<(usize, Vec<Sheet>)> = None;
    let mut pages = pages.into_iter().enumerate();
    while let Some((page, text)) = pages.next() {
        if is_late() {
            // Nobody knows how the last page goes on.
            all.unchecked.extend(before.iter().map(|(page, _)| *page));
            all.unchecked.push(page);
            all.unchecked.extend(pages.map(|(page, _)| page));
            break;
        }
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
        let others = text.readings().skip(1);
        let others = others.filter(|other| !std::ptr::eq(*other, laid));
        let mut unsure = false;
        let mut sheets = Vec::new();
        for reading in std::iter::once(laid).chain(others) {
            let mut sheet = Sheet::new(reading, reading.rotation != text.rotation, name);
            unsure |= sheet.within(&splits);
            sheets.push(sheet);
        }
        // A name can go on behind a page without words.
        if before.is_some() && sheets.iter().all(|sheet| sheet.cells.is_empty()) {
            continue;
        }
        if let Some((page, mut last)) = before.take() {
            let mut goes_on = false;
            for first in &mut last {
                for second in &mut sheets {
                    goes_on |= between(first, second, &splits);
                }
            }
            if goes_on {
                all.unsure.push(page);
                unsure = true;
            }
            add(&mut all, page, &last);
        }
        if unsure {
            all.unsure.push(page);
        }
        before = Some((page, sheets));
    }
    if let Some((page, last)) = before {
        add(&mut all, page, &last);
    }
    all.unsure.sort_unstable();
    all.unsure.dedup();
    all
}

/// Where the marks of all readings of a page are.
fn add(all: &mut Divided, page: usize, sheets: &[Sheet]) {
    let start = all.marks.len();
    for sheet in sheets {
        for span in &sheet.marked {
            for new in sheet.text.selection_rects(span.clone()) {
                let mut known = all.marks[start..].iter();
                if !known.any(|(_, old)| covers(old, &new)) {
                    all.marks.push((page, new));
                }
            }
        }
    }
}
