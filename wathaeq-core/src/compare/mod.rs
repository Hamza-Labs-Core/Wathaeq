// SPDX-License-Identifier: MPL-2.0
//! What changed between two files: the words in reading order, whatever page they moved to, and
//! for pages without words which ones belong together, so that their pictures can be compared.

mod align;
mod words;

use crate::document::Rect;
use crate::text::PageText;
use align::Run;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use words::{Line, Word, Words};

/// More of the changed words than this many letters is not kept in [`Part::text`].
const MOST_TEXT: usize = 400;

/// A stretch of the text of one page, as a byte range of [`PageText::text`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spot {
    pub page: usize,
    pub range: Range<usize>,
}

/// One change as it is in one of the files.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Part {
    /// Where to look: at the change, or where it would be.
    pub page: usize,
    pub byte: usize,
    /// The words. Empty when there is nothing of it in this file.
    pub spots: Vec<Spot>,
    /// Areas of a page that look different, in page points.
    pub areas: Vec<(usize, Rect)>,
    /// The words, shortened when there are many.
    pub text: String,
}

impl Part {
    fn is_empty(&self) -> bool {
        self.spots.is_empty() && self.areas.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Removed,
    Changed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub old: Part,
    pub new: Part,
    /// Found by comparing pictures of the pages, not their words.
    pub picture: bool,
}

impl Change {
    pub fn kind(&self) -> ChangeKind {
        match (self.old.is_empty(), self.new.is_empty()) {
            (true, false) => ChangeKind::Added,
            (false, true) => ChangeKind::Removed,
            _ => ChangeKind::Changed,
        }
    }
}

/// Pages without words between two pages that belong together.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Wordless {
    pub old: Vec<usize>,
    pub new: Vec<usize>,
}

/// A header or footer that two pages share, with the page numbers in it that are not the same, as
/// byte ranges of the text of each page. File 0 is the old one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paged {
    pub line: [Range<usize>; 2],
    pub numbers: [Vec<Range<usize>>; 2],
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Comparison {
    /// In the order of the new file.
    pub changes: Vec<Change>,
    /// The page of the new file that has most words of a page of the old one. Both rise.
    pub pairs: Vec<(usize, usize)>,
    /// Pages to compare as pictures, see [`pair_by_look`]. They have no words, or only a header or
    /// footer.
    pub wordless: Vec<Wordless>,
    /// The headers and footers of the pages of both files.
    running: [Vec<Vec<Line>>; 2],
    /// Those of `changes` that are in them.
    in_running: Vec<Change>,
    /// See [`Comparison::is_renumbered`].
    renumbered: bool,
}

/// Takes the pages of both files and finds what changed.
#[derive(Default)]
pub struct Comparer {
    words: Words,
    old: Vec<words::PageWords>,
    new: Vec<words::PageWords>,
}

impl Comparer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add the next page of the old file.
    pub fn add_old(&mut self, text: &PageText) {
        let page = self.words.read(&text.text);
        self.old.push(page);
    }

    /// Add the next page of the new file.
    pub fn add_new(&mut self, text: &PageText) {
        let page = self.words.read(&text.text);
        self.new.push(page);
    }

    /// `None` when cancelled.
    pub fn finish(mut self, cancel: &AtomicBool) -> Option<Comparison> {
        let [old_lines, new_lines] = words::running(&mut self.words, &self.old, &self.new);
        let old = Stream::new(&self.old, &old_lines);
        let new = Stream::new(&self.new, &new_lines);
        let runs = align::runs(&old.ids(), &new.ids(), cancel)?;
        let pairs = pairs(&old, &new, &runs);
        let mut changes = Vec::new();
        let sign = |id: u32| !self.words.name(id).contains(char::is_alphanumeric);
        for (a, b) in gaps(&old, &new, runs, sign) {
            if self.same_but_for_a_line_end(&old.words[a.clone()], &new.words[b.clone()]) {
                continue;
            }
            changes.push(Change {
                old: self.part(&old, a),
                new: self.part(&new, b),
                picture: false,
            });
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let mut found = Comparison {
            wordless: wordless(&old, &new, &pairs),
            changes,
            pairs,
            running: [old_lines, new_lines],
            in_running: Vec::new(),
            renumbered: false,
        };
        found.compare_running();
        Some(found)
    }

    /// Is it one word, broken at the end of a line in only one of the files?
    fn same_but_for_a_line_end(&self, old: &[Placed], new: &[Placed]) -> bool {
        // Longer ones are more than a broken word.
        if old.is_empty() || new.is_empty() || old.len() + new.len() > 64 {
            return false;
        }
        let joined = |words: &[Placed], keep: bool| {
            let mut all = String::new();
            let mut breaks = false;
            for (i, w) in words.iter().enumerate() {
                if w.word.breaks {
                    breaks = true;
                    if keep {
                        all.push('-');
                    }
                    continue;
                }
                let after_break = i > 0 && words[i - 1].word.breaks;
                if i > 0 && w.word.spaced && !after_break {
                    all.push(' ');
                }
                all.push_str(self.words.name(w.word.id));
            }
            (all, breaks)
        };
        let ((a, x), (b, y)) = (joined(old, false), joined(new, false));
        if !x && !y {
            return false;
        }
        a == b || joined(old, true).0 == joined(new, true).0
    }

    fn part(&self, stream: &Stream, range: Range<usize>) -> Part {
        let words = &stream.words[range.clone()];
        let mut part = Part::default();
        let mut letters = 0;
        for (i, w) in words.iter().enumerate() {
            match part.spots.last_mut() {
                Some(last) if last.page == w.page => last.range.end = w.word.range.end,
                _ => part.spots.push(Spot {
                    page: w.page,
                    range: w.word.range.clone(),
                }),
            }
            let name = self.words.name(w.word.id);
            if letters <= MOST_TEXT {
                if i > 0 && w.word.spaced {
                    part.text.push(' ');
                }
                part.text.push_str(name);
                letters += name.chars().count() + 1;
                if letters > MOST_TEXT {
                    part.text.push('…');
                }
            }
        }
        if let Some(first) = part.spots.first() {
            (part.page, part.byte) = (first.page, first.range.start);
        } else if let Some(before) = range.start.checked_sub(1).and_then(|i| stream.words.get(i)) {
            (part.page, part.byte) = (before.page, before.word.range.end);
        } else if let Some(next) = stream.words.get(range.start) {
            (part.page, part.byte) = (next.page, next.word.range.start);
        }
        part
    }
}

impl Comparison {
    /// Pages of [`Comparison::wordless`] that belong together: their headers and footers are
    /// compared too.
    pub fn pair_wordless(&mut self, pairs: &[(usize, usize)]) {
        self.pairs.extend(pairs);
        self.pairs.sort_unstable();
        self.compare_running();
    }

    /// Where the headers and footers of a page are in its text. File 0 is the old one.
    pub fn running(&self, file: usize, page: usize) -> Vec<Range<usize>> {
        let lines = self.running.get(file).and_then(|pages| pages.get(page));
        let lines = lines.into_iter().flatten();
        lines.map(|l| l.range.clone()).collect()
    }

    /// The headers and footers that two pages share, but for a page number.
    pub fn paged(&self, (old, new): (usize, usize)) -> Vec<Paged> {
        let lines = |file: usize, page: usize| {
            let lines = self.running[file].get(page).into_iter().flatten();
            lines.filter(|l| !l.paged.is_empty())
        };
        let mut left: Vec<&Line> = lines(1, new).collect();
        let mut found = Vec::new();
        for a in lines(0, old) {
            let Some(at) = left.iter().position(|b| b.key == a.key) else {
                continue;
            };
            let b = left.remove(at);
            // Otherwise they are listed.
            if other_numbers(a, b) {
                continue;
            }
            let both = a.paged.iter().zip(&b.paged).filter(|(a, b)| a.1 != b.1);
            let (a_numbers, b_numbers): (Vec<_>, Vec<_>) =
                both.map(|(a, b)| (a.0.clone(), b.0.clone())).unzip();
            if !a_numbers.is_empty() {
                found.push(Paged {
                    line: [a.range.clone(), b.range.clone()],
                    numbers: [a_numbers, b_numbers],
                });
            }
        }
        found
    }

    /// Some pages that belong together have another page number, which is no change.
    pub fn is_renumbered(&self) -> bool {
        self.renumbered
    }

    fn compare_running(&mut self) {
        let before = std::mem::take(&mut self.in_running);
        self.changes.retain(|c| !before.contains(c));
        (self.in_running, self.renumbered) =
            running_changes(&self.running[0], &self.running[1], &self.pairs);
        for change in self.in_running.clone() {
            self.insert(change);
        }
    }

    /// Add what comparing the pictures of two pages gave. A page that is only in one of the files
    /// has no partner. Nothing is added when the pages look the same.
    pub fn add_picture(
        &mut self,
        old: Option<(usize, Vec<Rect>)>,
        new: Option<(usize, Vec<Rect>)>,
    ) {
        let place = |pages: &[(usize, usize)], page: usize| {
            // Beside the last page before it that has a partner.
            pages
                .iter()
                .take_while(|p| p.0 < page)
                .last()
                .map_or(0, |p| p.1)
        };
        let back: Vec<(usize, usize)> = self.pairs.iter().map(|p| (p.1, p.0)).collect();
        let part = |found: Option<(usize, Vec<Rect>)>, or: usize| match found {
            Some((page, areas)) => Part {
                page,
                areas: areas.into_iter().map(|r| (page, r)).collect(),
                ..Part::default()
            },
            None => Part {
                page: or,
                ..Part::default()
            },
        };
        let old_page = old.as_ref().map(|p| p.0);
        let new_page = new.as_ref().map(|p| p.0);
        let change = Change {
            old: part(old, new_page.map_or(0, |p| place(&back, p))),
            new: part(new, old_page.map_or(0, |p| place(&self.pairs, p))),
            picture: true,
        };
        if !(change.old.is_empty() && change.new.is_empty()) {
            self.insert(change);
        }
    }

    fn insert(&mut self, change: Change) {
        let key = |c: &Change| (c.new.page, c.new.byte, c.old.page, c.old.byte);
        let at = self.changes.partition_point(|c| key(c) <= key(&change));
        self.changes.insert(at, change);
    }
}

/// Two groups of pages that differ by more than this are paired by where they are in the file.
const MOST_MORE: usize = 500;
/// So many pages around the expected one are looked at.
const NEARBY: usize = 50;

/// The scores of one old page and the new pages near it.
struct Row {
    from: usize,
    looks: Vec<f32>,
    /// The best sum from here on.
    best: Vec<f32>,
}

/// Which new pages are looked at for the old page `i`.
fn nearby(i: usize, old: usize, new: usize) -> Range<usize> {
    let (from, to) = if old.abs_diff(new) <= MOST_MORE {
        let other = (i + new).saturating_sub(old);
        (
            i.min(other).saturating_sub(NEARBY),
            i.max(other) + NEARBY + 1,
        )
    } else {
        let at = i * new / old.max(1);
        (at.saturating_sub(MOST_MORE / 2), at + MOST_MORE / 2 + 1)
    };
    from.min(new)..to.min(new)
}

/// Which pages of `old` and `new` belong together, in order. `alike` says how much two pages look
/// the same, from 0 to 1. Only pages at about the same place are compared. A page without a
/// partner is there alone. `None` when cancelled.
#[allow(clippy::type_complexity)]
pub fn pair_by_look(
    pages: &Wordless,
    cancel: &AtomicBool,
    mut alike: impl FnMut(usize, usize) -> f32,
) -> Option<Vec<(Option<usize>, Option<usize>)>> {
    let (old, new) = (&pages.old, &pages.new);
    let mut rows: Vec<Row> = Vec::with_capacity(old.len());
    // The best sum from the pages `i` and `j` on.
    let best = |rows: &[Row], i: usize, j: usize| {
        let Some(row) = rows.get(i) else { return 0.0 };
        let at = j.saturating_sub(row.from);
        row.best.get(at).copied().unwrap_or(0.0)
    };
    // The last page first: here it is the first row.
    for i in (0..old.len()).rev() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let near = nearby(i, old.len(), new.len());
        // Pages that share hardly anything belong together only when nothing else is left.
        let looks: Vec<f32> = near
            .clone()
            .map(|j| {
                Some(alike(old[i], new[j]))
                    .filter(|l| *l >= 0.5)
                    .unwrap_or(0.0)
            })
            .collect();
        let below = rows.last();
        let after = |j: usize| below.map_or(0.0, |row| best(std::slice::from_ref(row), 0, j));
        let mut sums = vec![0f32; near.len()];
        for (at, j) in near.clone().enumerate().rev() {
            let right = sums.get(at + 1).copied().unwrap_or(0.0);
            sums[at] = (looks[at] + after(j + 1)).max(after(j)).max(right);
        }
        rows.push(Row {
            from: near.start,
            looks,
            best: sums,
        });
    }
    rows.reverse();
    let best = |i: usize, j: usize| best(&rows, i, j);
    let score = |i: usize, j: usize| {
        let row = &rows[i];
        let at = j.checked_sub(row.from);
        at.and_then(|at| row.looks.get(at)).copied().unwrap_or(0.0)
    };
    let mut found = Vec::new();
    let (mut lone_old, mut lone_new) = (Vec::new(), Vec::new());
    let mut close = |lone_old: &mut Vec<usize>, lone_new: &mut Vec<usize>| {
        // As many here as there: each was changed a lot.
        if lone_old.len() == lone_new.len() {
            found.extend(
                lone_old
                    .drain(..)
                    .zip(lone_new.drain(..))
                    .map(|(a, b)| (Some(a), Some(b))),
            );
        } else {
            found.extend(lone_old.drain(..).map(|a| (Some(a), None)));
            found.extend(lone_new.drain(..).map(|b| (None, Some(b))));
        }
        found.len()
    };
    let mut partners = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() {
            let here = best(i, j);
            if score(i, j) > 0.0 && score(i, j) + best(i + 1, j + 1) >= here {
                let at = close(&mut lone_old, &mut lone_new);
                partners.push((at + partners.len(), (Some(old[i]), Some(new[j]))));
                (i, j) = (i + 1, j + 1);
                continue;
            }
            if best(i + 1, j) >= here {
                lone_old.push(old[i]);
                i += 1;
            } else {
                lone_new.push(new[j]);
                j += 1;
            }
        } else if i < old.len() {
            lone_old.push(old[i]);
            i += 1;
        } else {
            lone_new.push(new[j]);
            j += 1;
        }
    }
    close(&mut lone_old, &mut lone_new);
    for (at, pair) in partners {
        found.insert(at, pair);
    }
    Some(found)
}

struct Placed<'a> {
    page: usize,
    word: &'a Word,
}

/// The words of a file one after the other, without its headers and footers.
struct Stream<'a> {
    words: Vec<Placed<'a>>,
    /// Pages without a word besides those.
    empty: Vec<usize>,
}

impl<'a> Stream<'a> {
    fn new(pages: &'a [words::PageWords], running: &[Vec<Line>]) -> Self {
        let mut words = Vec::new();
        let mut empty = Vec::new();
        for (page, (all, lines)) in pages.iter().zip(running).enumerate() {
            let before = words.len();
            let left_out = |i: usize| lines.iter().any(|l| l.words.contains(&i));
            words.extend(
                all.words
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !left_out(*i))
                    .map(|(_, word)| Placed { page, word }),
            );
            if words.len() == before {
                empty.push(page);
            }
        }
        Self { words, empty }
    }

    fn ids(&self) -> Vec<u32> {
        self.words.iter().map(|w| w.word.id).collect()
    }
}

/// What lies between the runs. One or two equal words between larger changes belong to the change,
/// so that a new sentence is one change and not five. `sign` tells signs from words.
fn gaps(
    old: &Stream,
    new: &Stream,
    runs: Vec<Run>,
    sign: impl Fn(u32) -> bool,
) -> Vec<(Range<usize>, Range<usize>)> {
    let mut found: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    let (mut i, mut j) = (0, 0);
    let end = Run {
        old: old.words.len(),
        new: new.words.len(),
        len: 0,
    };
    for mut run in runs.into_iter().chain([end]) {
        if run.old > i || run.new > j {
            let mut gap = (i..run.old, j..run.new);
            // Between two full stops either one can be the new one. A sentence ends with its own.
            while run.len > 0 && gap.0.is_empty() != gap.1.is_empty() {
                let (words, at) = if gap.0.is_empty() {
                    (&new.words, &gap.1)
                } else {
                    (&old.words, &gap.0)
                };
                let id = words[at.start].word.id;
                if id != words[at.end].word.id || !sign(id) {
                    break;
                }
                gap.0 = gap.0.start + 1..gap.0.end + 1;
                gap.1 = gap.1.start + 1..gap.1.end + 1;
                (run.old, run.new, run.len) = (run.old + 1, run.new + 1, run.len - 1);
            }
            match found.last_mut() {
                Some(last) if belongs(last, &gap) => {
                    last.0.end = gap.0.end;
                    last.1.end = gap.1.end;
                }
                _ => found.push(gap),
            }
        }
        (i, j) = (run.old + run.len, run.new + run.len);
    }
    found
}

fn belongs(last: &(Range<usize>, Range<usize>), next: &(Range<usize>, Range<usize>)) -> bool {
    let between = next.0.start - last.0.end;
    let size = |g: &(Range<usize>, Range<usize>)| g.0.len().max(g.1.len());
    between <= 2 && size(last) > between && size(next) > between
}

/// Which pages have most words in common. Each page at most once, and in order.
fn pairs(old: &Stream, new: &Stream, runs: &[Run]) -> Vec<(usize, usize)> {
    let mut shared: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    for run in runs {
        for k in 0..run.len {
            let pages = (old.words[run.old + k].page, new.words[run.new + k].page);
            *shared.entry(pages).or_default() += 1;
        }
    }
    let best = |side: fn(&(usize, usize)) -> usize| {
        let mut best: HashMap<usize, (usize, (usize, usize))> = HashMap::new();
        for (pages, count) in &shared {
            let entry = best.entry(side(pages)).or_insert((0, *pages));
            if *count > entry.0 {
                *entry = (*count, *pages);
            }
        }
        best
    };
    let (of_old, of_new) = (best(|p| p.0), best(|p| p.1));
    let both: Vec<(usize, usize)> = shared
        .keys()
        .filter(|p| of_old[&p.0].1 == **p && of_new[&p.1].1 == **p)
        .copied()
        .collect();
    align::in_order(&both)
}

fn wordless(old: &Stream, new: &Stream, pairs: &[(usize, usize)]) -> Vec<Wordless> {
    let mut found: BTreeMap<usize, Wordless> = BTreeMap::new();
    for &page in &old.empty {
        let gap = pairs.partition_point(|p| p.0 < page);
        found.entry(gap).or_default().old.push(page);
    }
    for &page in &new.empty {
        let gap = pairs.partition_point(|p| p.1 < page);
        found.entry(gap).or_default().new.push(page);
    }
    found.into_values().collect()
}

/// Numbers that rise with the pages are page numbers when they begin alike in both files, or are the
/// same on pages that belong together. Otherwise they are something else, such as the numbers of
/// bills.
fn other_numbers(old: &Line, new: &Line) -> bool {
    let mut both = old.numbers.iter().zip(&new.numbers);
    both.any(|((a, from), (b, to))| a != b && from != to)
}

/// Headers and footers that a page has in one file and its partner doesn't. The same change on many
/// pages is one change. The last value says whether there are other page numbers besides.
fn running_changes(
    old: &[Vec<Line>],
    new: &[Vec<Line>],
    pairs: &[(usize, usize)],
) -> (Vec<Change>, bool) {
    let mut renumbered = false;
    let mut found: BTreeMap<(Vec<u32>, Vec<u32>), Change> = BTreeMap::new();
    for &(a, b) in pairs {
        let differs = |line: &&Line, others: &[Line], is_old: bool| {
            let Some(other) = others.iter().find(|l| l.key == line.key) else {
                return true;
            };
            let (old, new) = if is_old {
                (*line, other)
            } else {
                (other, *line)
            };
            other_numbers(old, new)
        };
        let gone: Vec<&Line> = old[a]
            .iter()
            .filter(|l| differs(l, &new[b], true))
            .collect();
        let come: Vec<&Line> = new[b]
            .iter()
            .filter(|l| differs(l, &old[a], false))
            .collect();
        renumbered |= old[a].iter().any(|l| {
            let same = new[b].iter().find(|m| m.key == l.key);
            same.is_some_and(|m| {
                let mut both = l.paged.iter().zip(&m.paged);
                both.any(|(a, b)| a.1 != b.1) && !other_numbers(l, m)
            })
        });
        if gone.is_empty() && come.is_empty() {
            continue;
        }
        let keys = |lines: &[&Line]| lines.iter().map(|l| l.key).collect::<Vec<_>>();
        let part = |lines: &[&Line], page: usize| Part {
            page,
            byte: lines.first().map_or(0, |l| l.range.start),
            text: lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            ..Part::default()
        };
        let change = found
            .entry((keys(&gone), keys(&come)))
            .or_insert_with(|| Change {
                old: part(&gone, a),
                new: part(&come, b),
                picture: false,
            });
        let spots = |lines: &[&Line], page: usize| {
            lines
                .iter()
                .map(|l| Spot {
                    page,
                    range: l.range.clone(),
                })
                .collect::<Vec<_>>()
        };
        change.old.spots.extend(spots(&gone, a));
        change.new.spots.extend(spots(&come, b));
    }
    (found.into_values().collect(), renumbered)
}

#[cfg(test)]
mod tests;
