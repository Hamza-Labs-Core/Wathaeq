// SPDX-License-Identifier: MPL-2.0
//! The words of a page as they are compared, and the headers and footers of a file.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

/// So many lines at the top and at the bottom can be a header or footer.
const EDGE: usize = 2;
/// Page numbers can begin after so many pages without one.
const FRONT: i64 = 10;

#[derive(Clone, Debug)]
pub(super) struct Word {
    /// The same number means the same word.
    pub(super) id: u32,
    /// In the text of the page.
    pub(super) range: Range<usize>,
    /// There is a space or the end of a line before it.
    pub(super) spaced: bool,
    /// A hyphen at the end of a line.
    pub(super) breaks: bool,
}

#[derive(Default)]
pub(super) struct PageWords {
    pub(super) words: Vec<Word>,
    /// The words of each line that has some.
    pub(super) lines: Vec<Range<usize>>,
}

/// Page numbers, and how far each is from the position of its page.
type Numbers = Vec<(i64, i64)>;
type Paged = Vec<(Range<usize>, u32)>;

/// A header or footer.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Line {
    /// The same number means the same line, whatever the page number in it is.
    pub(super) key: u32,
    /// Its words on the page.
    pub(super) words: Range<usize>,
    pub(super) range: Range<usize>,
    pub(super) text: String,
    pub(super) numbers: Numbers,
    /// Where the page numbers are on the page, and the number of all pages, each with its word.
    pub(super) paged: Paged,
}

/// Every word that was read, with a number.
#[derive(Default)]
pub(super) struct Words {
    ids: HashMap<String, u32>,
    names: Vec<String>,
}

impl Words {
    pub(super) fn name(&self, id: u32) -> &str {
        &self.names[id as usize]
    }

    fn id(&mut self, name: String) -> u32 {
        if let Some(&id) = self.ids.get(&name) {
            return id;
        }
        let id = self.names.len() as u32;
        self.names.push(name.clone());
        self.ids.insert(name, id);
        id
    }

    pub(super) fn read(&mut self, text: &str) -> PageWords {
        let mut page = PageWords::default();
        let mut line = 0;
        let mut spaced = true;
        let mut at = 0;
        while let Some(c) = text[at..].chars().next() {
            if c.is_whitespace() {
                if c == '\n' && page.words.len() > line {
                    page.lines.push(line..page.words.len());
                    line = page.words.len();
                }
                spaced = true;
                at += c.len_utf8();
                continue;
            }
            let end = at + length(&text[at..]);
            let name = name(&text[at..end]);
            if !name.is_empty() {
                let breaks = matches!(name.as_str(), "-" | "\u{2010}")
                    && !spaced
                    && text[end..]
                        .trim_start_matches([' ', '\r'])
                        .starts_with('\n');
                page.words.push(Word {
                    id: self.id(name),
                    range: at..end,
                    spaced,
                    breaks,
                });
                spaced = false;
            }
            at = end;
        }
        if page.words.len() > line {
            page.lines.push(line..page.words.len());
        }
        page
    }
}

/// A word without what makes no difference: the same letters in another form, or joined.
fn name(word: &str) -> String {
    let mut name = String::with_capacity(word.len());
    let mut rest = word;
    while let Some((at, c)) = rest.char_indices().find(|(_, c)| is_its_own(*c)) {
        name.extend(rest[..at].nfkc());
        name.push(c);
        rest = &rest[at + c.len_utf8()..];
    }
    name.extend(rest.nfkc());
    name.retain(|c| !unseen(c));
    name
}

/// Raised, lowered and circled letters and numbers, and fractions, mean something else than the
/// plain ones: 10² is not 102.
fn is_its_own(c: char) -> bool {
    matches!(
        c,
        '\u{00AA}' | '\u{00B2}' | '\u{00B3}' | '\u{00B9}' | '\u{00BA}' | '\u{00BC}'..='\u{00BE}'
            | '\u{02B0}'..='\u{02B8}' | '\u{02E0}'..='\u{02E4}' | '\u{1D2C}'..='\u{1D6A}'
            | '\u{1D78}' | '\u{1D9B}'..='\u{1DBF}' | '\u{2070}'..='\u{209F}' | '\u{2120}'
            | '\u{2122}' | '\u{2150}'..='\u{215F}' | '\u{2189}' | '\u{2460}'..='\u{24FF}'
            | '\u{2C7C}' | '\u{2C7D}'
    )
}

/// Signs without a shape of their own, and the stroke that only makes an Arabic word longer.
fn unseen(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}' | '\u{0640}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
    )
}

/// Letters of a script that writes no spaces between words are words of their own.
fn alone(c: char) -> bool {
    matches!(
        c,
        '\u{0E00}'..='\u{0EFF}' | '\u{1000}'..='\u{109F}' | '\u{1780}'..='\u{17FF}'
            | '\u{3040}'..='\u{30FF}' | '\u{3400}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{3FFFF}'
    )
}

/// How long the word is that `text` begins with, in bytes. A sign is a word of its own.
fn length(text: &str) -> usize {
    let mut chars = text.char_indices().peekable();
    let Some((_, first)) = chars.next() else {
        return 0;
    };
    let mut before = first;
    let mut end = first.len_utf8();
    let word = first.is_alphanumeric() || unseen(first) || first == '_';
    while let Some((at, c)) = chars.next() {
        let next = chars.peek().map(|n| n.1);
        let goes_on = is_combining_mark(c)
            || unseen(c)
            || (word && !alone(before) && !alone(c) && (c.is_alphanumeric() || c == '_'))
            || (matches!(c, '.' | ',' | '\u{066B}' | '\u{066C}')
                && before.is_numeric()
                && next.is_some_and(char::is_numeric))
            || (matches!(c, '\'' | '\u{2019}')
                && before.is_alphabetic()
                && next.is_some_and(char::is_alphabetic));
        if !goes_on {
            break;
        }
        end = at + c.len_utf8();
        if !unseen(c) && !is_combining_mark(c) {
            before = c;
        }
    }
    end
}

/// The number that a word is, in any digits.
fn number(name: &str) -> Option<i64> {
    if name.is_empty() || name.chars().count() > 9 {
        return None;
    }
    name.chars().try_fold(0i64, |n, c| {
        let digit = match c {
            '0'..='9' => c as u32 - '0' as u32,
            '\u{0660}'..='\u{0669}' => c as u32 - 0x0660,
            '\u{06F0}'..='\u{06F9}' => c as u32 - 0x06F0,
            _ => return None,
        };
        Some(n * 10 + i64::from(digit))
    })
}

/// What the words before a number say about it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Before {
    /// "Page 3".
    Page,
    /// "Invoice 3" or "No. 3".
    Other,
    Unknown,
}

const PAGE: &[&str] = &[
    "page",
    "p",
    "pg",
    "pag",
    "pagina",
    "página",
    "seite",
    "sayfa",
    "صفحة",
    "الصفحة",
    "صفحه",
    "ص",
];
/// These can stand between "Page" and its number.
const NUMBER: &[&str] = &["no", "nr", "num", "number", "#", "رقم"];
const COUNTED: &[&str] = &[
    "invoice",
    "bill",
    "receipt",
    "order",
    "case",
    "ticket",
    "voucher",
    "ref",
    "reference",
    "certificate",
    "contract",
    "permit",
    "quotation",
    "فاتورة",
    "الفاتورة",
    "إيصال",
    "الإيصال",
    "سند",
    "طلب",
    "الطلب",
    "قضية",
    "القضية",
    "شهادة",
    "الشهادة",
    "عقد",
    "العقد",
    "تصريح",
    "التصريح",
    // As in "عرض سعر".
    "سعر",
    "السعر",
];
const OF: &[&str] = &["of", "/", "من", "von", "de", "di", "sur", "van"];

fn before(names: &[&str]) -> Before {
    let mut found = Before::Unknown;
    let mut hyphen = false;
    for name in names.iter().rev() {
        let name = name.to_lowercase();
        let is = |all: &[&str]| all.contains(&name.as_str());
        if is(PAGE) {
            // "P-1041" is a number of something else.
            let is_code = hyphen && name.chars().count() == 1;
            return if is_code { Before::Other } else { Before::Page };
        }
        hyphen |= matches!(name.as_str(), "-" | "\u{2010}" | "\u{2011}" | "\u{2013}");
        if is(NUMBER) {
            found = Before::Other;
        } else if is(COUNTED) {
            return Before::Other;
        } else if name.contains(char::is_alphanumeric) {
            break;
        }
    }
    found
}

/// A number in a line.
struct Number {
    value: i64,
    id: u32,
    range: Range<usize>,
    before: Before,
    /// It stands after the number before it as in "3 of 9".
    is_total: bool,
}

/// A line near the edge of a page.
struct Edge {
    page: usize,
    words: Range<usize>,
    /// Its text with a sign for each number.
    pattern: String,
    numbers: Vec<Number>,
}

impl Edge {
    /// How far a number is from the position of the page.
    fn shift(&self, slot: usize) -> i64 {
        self.numbers[slot].value - self.page as i64
    }

    /// The number after `slot` can be that of all pages, in a file with so many.
    fn has_total(&self, slot: usize, pages: i64) -> bool {
        let last = pages - 1 + self.shift(slot);
        let next = self.numbers.get(slot + 1).filter(|n| n.is_total);
        next.is_some_and(|n| (last..=last + FRONT).contains(&n.value))
    }

    /// Whether a number that grows with the pages can be a page number at all. The numbers of
    /// bills grow like that too.
    fn may_be_page(&self, slot: usize, pages: i64) -> bool {
        match self.numbers[slot].before {
            Before::Page => true,
            Before::Other => false,
            // The first page is 1 - 0.
            Before::Unknown => {
                (1 - FRONT..=2).contains(&self.shift(slot)) || self.has_total(slot, pages)
            }
        }
    }
}

/// The lines at the top or bottom that a file has on several pages, for each page of both files.
/// The page numbers in them count as the same.
pub(super) fn running(
    words: &mut Words,
    old: &[PageWords],
    new: &[PageWords],
) -> [Vec<Vec<Line>>; 2] {
    let edges = [edges(words, old), edges(words, new)];
    // Which numbers of a line are page numbers: they grow with the page.
    let mut steady: [HashMap<(&str, usize), i64>; 2] = Default::default();
    let mut counted: HashSet<(&str, usize)> = HashSet::new();
    for (side, edges) in edges.iter().enumerate() {
        let mut shifts: HashMap<(&str, usize), HashMap<i64, HashSet<usize>>> = HashMap::new();
        for e in edges {
            for slot in 0..e.numbers.len() {
                shifts
                    .entry((&e.pattern, slot))
                    .or_default()
                    .entry(e.shift(slot))
                    .or_default()
                    .insert(e.page);
            }
        }
        for (place, shifts) in shifts {
            let most = shifts.iter().max_by_key(|(shift, on)| (on.len(), -**shift));
            if let Some((shift, _)) = most.filter(|(_, on)| on.len() > 1) {
                steady[side].insert(place, *shift);
                counted.insert(place);
            }
        }
    }
    let mut keys: [Vec<(String, Numbers, Paged)>; 2] = Default::default();
    let mut on_pages: [HashMap<String, HashSet<usize>>; 2] = Default::default();
    for (side, edges) in edges.iter().enumerate() {
        let pages = [old.len(), new.len()][side] as i64;
        for e in edges {
            let is_page = |slot: usize| {
                let place = (e.pattern.as_str(), slot);
                let shift = e.shift(slot);
                let grows = steady[side].get(&place) == Some(&shift)
                    || (counted.contains(&place) && shift == 1);
                grows && e.may_be_page(slot, pages)
            };
            let mut numbers = Numbers::new();
            let mut paged = Paged::new();
            let mut key = e.pattern.clone();
            for (slot, n) in e.numbers.iter().enumerate() {
                key.push('\u{1}');
                let last = |of: usize| pages - 1 + e.shift(of);
                let is_total = || {
                    let of = slot.checked_sub(1).filter(|of| n.is_total && is_page(*of));
                    of.is_some_and(|of| n.value == pages || n.value == last(of))
                };
                if is_page(slot) {
                    key.push('p');
                    numbers.push((n.value, e.shift(slot)));
                } else if is_total() {
                    key.push('n');
                } else {
                    key.push_str(words.name(n.id));
                    continue;
                }
                paged.push((n.range.clone(), n.id));
            }
            on_pages[side]
                .entry(key.clone())
                .or_default()
                .insert(e.page);
            keys[side].push((key, numbers, paged));
        }
    }
    let mut found = [vec![Vec::new(); old.len()], vec![Vec::new(); new.len()]];
    for (side, edges) in edges.iter().enumerate() {
        let pages = [old, new][side];
        for (e, (key, numbers, paged)) in edges.iter().zip(&keys[side]) {
            let least = if numbers.is_empty() { 3 } else { 2 };
            if !on_pages
                .iter()
                .any(|on| on.get(key).is_some_and(|p| p.len() >= least))
            {
                continue;
            }
            let all = &pages[e.page].words[e.words.clone()];
            let mut text = String::new();
            for (i, w) in all.iter().enumerate() {
                if i > 0 && w.spaced {
                    text.push(' ');
                }
                text.push_str(words.name(w.id));
            }
            found[side][e.page].push(Line {
                key: words.id(key.clone()),
                words: e.words.clone(),
                range: all[0].range.start..all[all.len() - 1].range.end,
                text,
                numbers: numbers.clone(),
                paged: paged.clone(),
            });
        }
    }
    found
}

fn edges(words: &Words, pages: &[PageWords]) -> Vec<Edge> {
    let mut found = Vec::new();
    for (page, all) in pages.iter().enumerate() {
        let count = all.lines.len();
        for (i, line) in all.lines.iter().enumerate() {
            if i >= EDGE && i + EDGE < count {
                continue;
            }
            let mut pattern = String::new();
            let mut numbers = Vec::new();
            let line_words = &all.words[line.clone()];
            let names: Vec<&str> = line_words.iter().map(|w| words.name(w.id)).collect();
            for (i, w) in line_words.iter().enumerate() {
                pattern.push(' ');
                match number(words.name(w.id)) {
                    Some(value) => {
                        pattern.push('\u{1}');
                        let is_total = i >= 2
                            && number(names[i - 2]).is_some()
                            && OF.contains(&names[i - 1].to_lowercase().as_str());
                        numbers.push(Number {
                            value,
                            id: w.id,
                            range: w.range.clone(),
                            before: before(&names[..i]),
                            is_total,
                        });
                    }
                    None => pattern.push_str(words.name(w.id)),
                }
            }
            found.push(Edge {
                page,
                words: line.clone(),
                pattern,
                numbers,
            });
        }
    }
    found
}
