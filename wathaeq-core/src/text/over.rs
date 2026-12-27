// SPDX-License-Identifier: MPL-2.0
//! Text that lies over other text.
//!
//! The text of a page is read by position. Where two lines are printed over each other their
//! letters come in turns, and nobody finds a word in them. So such a page is also read string by
//! string, as the file draws it, for whoever must not miss a word. So is text that does not run
//! straight across the page. Where neither way is sure to read a line as people see it, the page is
//! named as one to look at.

use super::{
    assemble_logical_page_text, rotation_degrees, GlyphBox, PageText, RawCluster, SourcePaint,
};
use crate::document::Rect;
use crate::limits::Limits;
use crate::search::{find_matches, normalize_for_search};
use hayro_interpret::hayro_cmap::BfString;
use hayro_interpret::hayro_syntax::page::Rotation;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

/// The piece of a string that is printed once more over itself, to look bold.
pub(super) const ECHO: usize = usize::MAX;
/// Side of the squares that sort the letters by place, in points.
const SQUARE: f32 = 16.0;
/// Looking at more pairs of letters than this takes too long.
const MOST_LOOKS: usize = 8_000_000;
/// So high are most letters, by the size of the font.
const HEIGHT: f32 = 0.7;
/// Words of one name leave no more room between them, by the size of the font.
const NAME_GAP: f32 = 1.0;
/// A letter over more squares than this is too large to compare with all the others.
const MOST_SQUARES: f32 = 4096.0;
/// Less than this many letters are only a stamp or a title on a picture.
const FEW_LETTERS: usize = 40;
/// The same on a picture that takes nearly the whole page, as a scan with a stamp of some lines.
const FEW_ON_A_SCAN: usize = 200;
/// Lines are laid level this far down, where nothing is cut off at the edge of the page.
const DOWN: f32 = 1000.0;

/// Where a letter stands, the way it is turned.
#[derive(Clone, Copy)]
pub(super) struct Spot {
    at: [f32; 2],
    /// Along the line. The top of the letter is on the left of it.
    turn: [f32; 2],
    width: f32,
    size: f32,
}

impl Spot {
    fn of(c: &RawCluster) -> Self {
        let whole = c.place.as_ref().and_then(|place| place.whole);
        whole.unwrap_or(Self {
            at: [c.rect.x, c.baseline_y],
            turn: c.turn,
            width: c.rect.w,
            size: c.font_size,
        })
    }

    fn corners(&self) -> [[f32; 2]; 4] {
        let up = self.size * HEIGHT;
        [(0.0, 0.0), (self.width, 0.0), (0.0, up), (self.width, up)]
            .map(|(along, up)| self.point(along, up))
    }

    /// Where `c` begins and ends along this line, and how far above it.
    fn part(&self, c: &RawCluster) -> (f32, f32, f32) {
        let its = Self::of(c);
        let (along, up) = self.seen(its.at);
        (along, along + its.width, up)
    }

    /// The upright boxes around it. A long word on a slant has several, or its box would cover much
    /// of the page.
    fn boxes(&self) -> Vec<Rect> {
        if is_level(self.turn) {
            return vec![Rect {
                x: self.at[0],
                y: self.at[1] - self.size * 0.85,
                w: self.width.max(1.0),
                h: self.size * 1.15,
            }];
        }
        let rise = self.width * self.turn[0].abs().min(self.turn[1].abs());
        let count = (rise / (self.size * HEIGHT)).floor().clamp(1.0, 500.0);
        let width = self.width / count;
        let part = |i: usize| Self {
            at: self.point(width * i as f32, 0.0),
            width,
            ..*self
        };
        (0..count as usize).map(|i| part(i).bounds()).collect()
    }

    /// The place that is so far along the line and above it.
    fn point(&self, along: f32, up: f32) -> [f32; 2] {
        let ([x, y], [a, b]) = (self.at, self.turn);
        [x + along * a + up * b, y + along * b - up * a]
    }

    /// How far a place is along the line and above it.
    fn seen(&self, [x, y]: [f32; 2]) -> (f32, f32) {
        let ([ox, oy], [a, b]) = (self.at, self.turn);
        let (x, y) = (x - ox, y - oy);
        (x * a + y * b, x * b - y * a)
    }

    /// The upright box around it.
    fn bounds(&self) -> Rect {
        let corners = self.corners();
        let least = |i: usize| corners.iter().map(|c| c[i]).fold(f32::INFINITY, f32::min);
        let most = |i: usize| {
            corners
                .iter()
                .map(|c| c[i])
                .fold(f32::NEG_INFINITY, f32::max)
        };
        Rect {
            x: least(0),
            y: least(1),
            w: most(0) - least(0),
            h: most(1) - least(1),
        }
    }

    /// Letters that only touch, as beside each other or in close lines, do not count.
    fn reaches_into(&self, other: &Self) -> bool {
        [0.15, 0.5, 0.85].into_iter().any(|x| {
            [0.05, 0.5, 0.95].into_iter().any(|y| {
                let place = self.point(self.width * x, self.size * HEIGHT * y);
                let (along, up) = other.seen(place);
                (other.width * 0.15..=other.width * 0.85).contains(&along)
                    && (0.0..=other.size * HEIGHT).contains(&up)
            })
        })
    }
}

/// Where a letter or a word stands on the page.
#[derive(Clone)]
pub(super) struct Place {
    /// All of it as one, when it is turned.
    whole: Option<Spot>,
    parts: Vec<Spot>,
}

/// All that is drawn for one replaced text. Nobody knows which letter of the text is where in it,
/// so a word in it is wherever something is drawn.
pub(super) struct Drawn {
    /// Letters that follow each other on one line.
    parts: Vec<Spot>,
    turned: bool,
}

impl Drawn {
    /// Add letters that are turned like this: where each stands, its width and its size.
    pub(super) fn add(
        all: &mut Option<Self>,
        turn: [f32; 2],
        letters: impl Iterator<Item = ([f32; 2], f32, f32)>,
    ) {
        let all = all.get_or_insert(Self {
            parts: Vec::new(),
            turned: false,
        });
        all.turned |= !is_level(turn);
        for (at, width, size) in letters {
            let spot = Spot {
                at,
                turn,
                width,
                size,
            };
            if let Some(last) = all.parts.last_mut() {
                let (along, up) = last.seen(at);
                if same_turn(last.turn, turn)
                    && up.abs() <= size * 0.1
                    && (last.size - size).abs() <= size * 0.1
                    && along <= last.width + size * NAME_GAP
                    && along + width >= -size * NAME_GAP
                {
                    let (from, to) = (along.min(0.0), last.width.max(along + width));
                    last.at = last.point(from, 0.0);
                    last.width = to - from;
                    continue;
                }
            }
            all.parts.push(spot);
        }
    }

    /// Where it is, and how it is turned. `None` when it is on one level line, whose box is right.
    pub(super) fn place(mut self) -> Option<([f32; 2], Place)> {
        self.parts = joined(self.parts);
        let first = *self.parts.first()?;
        if !self.turned {
            let place = Place {
                whole: None,
                parts: self.parts,
            };
            return (place.parts.len() > 1).then_some((first.turn, place));
        }
        let (mut from, mut to, mut low, mut high) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
        for corner in self.parts.iter().flat_map(Spot::corners) {
            let (along, up) = first.seen(corner);
            (from, to) = (from.min(along), to.max(along));
            (low, high) = (low.min(up), high.max(up));
        }
        let whole = Spot {
            at: first.point(from, low),
            width: to - from,
            size: (high - low) / HEIGHT,
            ..first
        };
        let place = Place {
            whole: Some(whole),
            parts: self.parts,
        };
        Some((first.turn, place))
    }
}

/// One part for all that is on one line without a gap. The parts of a letter can be drawn at
/// different heights.
fn joined(parts: Vec<Spot>) -> Vec<Spot> {
    // The first part of each line, and all of the line.
    let mut lines: Vec<(Spot, Spot)> = Vec::new();
    for part in parts {
        let line = lines.iter_mut().rev().take(8).find(|(first, line)| {
            let size = first.size.max(part.size);
            let (along, _) = line.seen(part.at);
            same_turn(first.turn, part.turn)
                && first.seen(part.at).1.abs() <= size * 0.8
                && along <= line.width + size * NAME_GAP
                && along + part.width >= -size * NAME_GAP
        });
        let Some((_, line)) = line else {
            lines.push((part, part));
            continue;
        };
        let (along, up) = line.seen(part.at);
        let (from, low) = (along.min(0.0), up.min(0.0));
        let (to, high) = (
            line.width.max(along + part.width),
            line.size.max(up + part.size),
        );
        *line = Spot {
            at: line.point(from, low),
            width: to - from,
            size: high - low,
            ..*line
        };
    }
    lines.into_iter().map(|(_, line)| line).collect()
}

/// The box around all of these.
pub(super) fn around(boxes: &[Rect]) -> Option<Rect> {
    boxes.iter().copied().reduce(|a, b| {
        let (x, y) = (a.x.min(b.x), a.y.min(b.y));
        Rect {
            x,
            y,
            w: (a.x + a.w).max(b.x + b.w) - x,
            h: (a.y + a.h).max(b.y + b.h) - y,
        }
    })
}

/// Whether `r` lies in `k`, but for a hair.
pub fn covers(k: &Rect, r: &Rect) -> bool {
    const NEAR: f32 = 0.5;
    k.x <= r.x + NEAR
        && k.y <= r.y + NEAR
        && k.x + k.w >= r.x + r.w - NEAR
        && k.y + k.h >= r.y + r.h - NEAR
}

/// Whether the file does not say what is drawn: nothing at all, or a sign of its own.
pub(super) fn is_unknown(said: Option<&BfString>) -> bool {
    let is_own = |c: char| matches!(c, '\0' | '\u{FFFD}' | '\u{E000}'..='\u{F8FF}');
    match said {
        None => true,
        Some(BfString::Char(c)) => is_own(*c),
        Some(BfString::String(text)) => text.chars().any(is_own),
    }
}

/// Where a letter was drawn.
pub(super) struct Drawing {
    from: [f32; 2],
    to: [f32; 2],
    /// Whether it is a letter or a digit, or a sign. `None` when nobody knows.
    is_letter: Option<bool>,
}

impl Drawing {
    pub(super) fn new(at: [f32; 2], turn: [f32; 2], width: f32, is_letter: Option<bool>) -> Self {
        Self {
            from: at,
            to: [at[0] + turn[0] * width, at[1] + turn[1] * width],
            is_letter,
        }
    }

    /// Whether nobody can read a word because of this letter and the one before: neither is known,
    /// or one of them is not and they touch. A bullet stands alone.
    pub(super) fn is_part_of_a_word(&self, last: Option<&Self>, size: f32) -> bool {
        let Some(last) = last else {
            return false;
        };
        let room = match (self.is_letter, last.is_letter) {
            (None, None) => size,
            (None, Some(true)) | (Some(true), None) => size * 0.12,
            _ => return false,
        };
        let far = |a: [f32; 2], b: [f32; 2]| (a[0] - b[0]).hypot(a[1] - b[1]);
        far(self.from, last.to).min(far(self.to, last.from)) <= room
    }
}

/// The letters and digits of `text` as a search compares them.
fn letters_of(text: &str) -> String {
    let (text, _) = normalize_for_search(text);
    text.chars().filter(|c| c.is_alphanumeric()).collect()
}

/// Whether a replaced text reads otherwise than the letters that are drawn for it. They can be
/// drawn from either side. When `some_unknown`, others are drawn between them.
pub(super) fn reads_otherwise(said: &str, drawn: &[RawCluster], some_unknown: bool) -> bool {
    if drawn.is_empty() || drawn.len() == 1 && drawn[0].text == said {
        return false;
    }
    let forth: String = drawn.iter().map(|c| c.text.as_str()).collect();
    let back: String = drawn.iter().rev().map(|c| c.text.as_str()).collect();
    let (said, forth, back) = (letters_of(said), letters_of(&forth), letters_of(&back));
    let is_in_it = |letters: &str| {
        let mut rest = said.chars();
        letters.chars().all(|c| rest.any(|other| other == c))
    };
    let is_same = |letters: &str| letters == said || some_unknown && is_in_it(letters);
    !forth.is_empty() && !is_same(&forth) && !is_same(&back)
}

/// The letters of a page with those that are drawn in the place of texts that read otherwise.
pub(super) fn as_drawn(
    clusters: &[RawCluster],
    instead: Vec<(Range<usize>, Vec<RawCluster>)>,
) -> Vec<RawCluster> {
    let mut all: Vec<RawCluster> = Vec::with_capacity(clusters.len());
    let mut done = 0;
    for (replaced, letters) in instead {
        all.extend_from_slice(clusters.get(done..replaced.start).unwrap_or_default());
        all.extend(letters);
        done = done.max(replaced.end);
    }
    all.extend_from_slice(clusters.get(done..).unwrap_or_default());
    for (i, c) in all.iter_mut().enumerate() {
        c.stream_idx = i;
    }
    all
}

/// Add another way to read a page after those that are there.
pub(super) fn add_reading(readings: &mut Option<Box<PageText>>, new: Box<PageText>) {
    match readings {
        Some(next) => add_reading(&mut next.apart, new),
        None => *readings = Some(new),
    }
}

/// Whether the words of a page are in a picture, as those of a scan are: it has no letters but
/// pictures or many drawn shapes, or a few letters and a picture over half of the page. On one that
/// takes nearly all of it there can be some more.
pub(super) fn is_picture(
    text: &PageText,
    paints: &[(Rect, SourcePaint)],
    (w, h): (f32, f32),
) -> bool {
    let count = |t: &PageText| {
        let letters = t.text.chars().filter(|c| c.is_alphanumeric());
        letters.take(FEW_ON_A_SCAN).count()
    };
    let letters = text.readings().map(count).max().unwrap_or(0);
    if letters >= FEW_ON_A_SCAN {
        return false;
    }
    let (mut covered, mut shapes) = (0.0f32, 0usize);
    for (r, paint) in paints {
        match paint {
            SourcePaint::Image => {
                let across = (r.x + r.w).min(w) - r.x.max(0.0);
                let down = (r.y + r.h).min(h) - r.y.max(0.0);
                covered += across.max(0.0) * down.max(0.0);
            }
            SourcePaint::Shape(..) | SourcePaint::Thin(_) => shapes += 1,
            _ => {}
        }
    }
    covered >= w * h * 0.8
        || letters < FEW_LETTERS && covered >= w * h * 0.5
        || letters == 0 && (covered > 0.0 || shapes >= 20)
}

/// Where a letter or a word is on the page. `None` when its own box is right.
pub(super) fn boxes(c: &RawCluster) -> Option<Vec<Rect>> {
    match &c.place {
        Some(place) => Some(place.parts.iter().flat_map(Spot::boxes).collect()),
        None => (c.turn[0] < 0.9).then(|| Spot::of(c).boxes()),
    }
}

/// The same letter once more, moved by less than its width.
fn is_twin(a: &RawCluster, b: &RawCluster) -> bool {
    let near = (a.font_size * 0.3).min(a.rect.w * 0.8);
    a.text == b.text
        && (a.font_size - b.font_size).abs() <= a.font_size * 0.1
        && same_turn(a.turn, b.turn)
        && (a.rect.x - b.rect.x).abs() <= near
        && (a.baseline_y - b.baseline_y).abs() <= near
}

fn same_turn(a: [f32; 2], b: [f32; 2]) -> bool {
    a[0] * b[0] + a[1] * b[1] > 0.999
}

fn is_blank(c: &RawCluster) -> bool {
    c.text.trim().is_empty()
}

/// Not a line, a dot or a sign: those are put on and under letters all the time.
fn is_letter(c: &RawCluster) -> bool {
    !c.is_mark && c.rect.w > c.font_size * 0.05 && c.text.chars().any(char::is_alphanumeric)
}

/// Whether a line runs straight across the page. One that rises by more than a hair leaves its
/// height before it ends.
fn is_level([a, b]: [f32; 2]) -> bool {
    a > 0.0 && b.abs() <= 0.002
}

pub(super) fn has_turned(clusters: &[RawCluster]) -> bool {
    let is_turned = |c: &RawCluster| !is_level(Spot::of(c).turn);
    clusters.iter().any(|c| !is_blank(c) && is_turned(c))
}

/// The quarter or half turn that all the text of the page has in common.
pub(super) fn common_turn(clusters: &[RawCluster]) -> Option<[f32; 2]> {
    let mut turns = clusters.iter().filter(|c| !is_blank(c));
    let [a, b] = Spot::of(turns.next()?).turn;
    let turn = if a.abs() > b.abs() {
        [a.signum(), 0.0]
    } else {
        [0.0, b.signum()]
    };
    let has_it = |c: &RawCluster| {
        let [a, b] = Spot::of(c).turn;
        (a - turn[0]).abs() <= 0.002 && (b - turn[1]).abs() <= 0.002
    };
    let all = clusters.iter().filter(|c| !is_blank(c)).all(has_it);
    (all && !is_level(turn)).then_some(turn)
}

/// A quarter or half turn the way the turn of a page is counted.
pub(super) fn degrees([a, b]: [f32; 2]) -> u16 {
    if b > 0.5 {
        90
    } else if b < -0.5 {
        270
    } else if a < 0.0 {
        180
    } else {
        0
    }
}

/// A page whose text is all turned like this, as it is when the text runs from left to right. The
/// letters are marked where they are on the page.
pub(super) fn laid_level(
    clusters: &[RawCluster],
    turn: [f32; 2],
    (w, h): (f32, f32),
) -> Vec<RawCluster> {
    let corner = Spot {
        at: [
            if turn[0] < 0.0 { w } else { 0.0 },
            if turn[1] < 0.0 { h } else { 0.0 },
        ],
        turn,
        width: 0.0,
        size: 0.0,
    };
    clusters.iter().map(|c| level(&corner, c)).collect()
}

type Squares = HashMap<(i32, i32), Vec<usize>>;

/// Whether a box is where a page can be.
fn is_near(r: &Rect) -> bool {
    let sides = [r.x, r.y, r.x + r.w, r.y + r.h];
    sides.iter().all(|v| v.abs() < 20_000.0)
}

/// The squares that a box touches. `None` when it is so far away that it is on no page, and when
/// there are too many.
fn squares_of(r: &Rect) -> Option<Vec<(i32, i32)>> {
    let count = (r.w / SQUARE + 2.0) * (r.h / SQUARE + 2.0);
    let square = |v: f32| (v / SQUARE).floor() as i32;
    (is_near(r) && count <= MOST_SQUARES).then(|| {
        let across = square(r.x)..=square(r.x + r.w);
        across
            .flat_map(|x| (square(r.y)..=square(r.y + r.h)).map(move |y| (x, y)))
            .collect()
    })
}

/// Whether a letter is set large, over several lines, with the rest of its word beside its top.
/// The large letter is read with the last of these lines.
fn has_large_first_letter(clusters: &[RawCluster], squares: &Squares, looks: &mut usize) -> bool {
    let is_text = |c: &RawCluster| c.text.chars().any(char::is_alphabetic);
    clusters.chunk_by(|a, b| a.run_id == b.run_id).any(|run| {
        let mut letters = run.iter().filter(|c| !is_blank(c));
        let (Some(large), None) = (letters.next(), letters.next()) else {
            return false;
        };
        if !is_text(large) || *looks > MOST_LOOKS {
            return false;
        }
        let spot = Spot::of(large);
        let (size, width) = (spot.size, spot.width);
        // The rest of a word is hardly ever smaller than this.
        if size < 9.0 {
            return false;
        }
        // Where the rest can begin.
        let beside = Spot {
            at: spot.point(width * 0.7, size * 0.2),
            width: width * 0.3 + size * 0.35,
            size: size * 0.65 / HEIGHT,
            ..spot
        };
        let Some(mine) = squares_of(&beside.bounds()) else {
            return false;
        };
        *looks += mine.len();
        let near = mine.iter().filter_map(|s| squares.get(s)).flatten();
        near.map(|&i| &clusters[i]).any(|c| {
            *looks += 1;
            let (along, _, up) = spot.part(c);
            c.font_size * 1.6 <= size
                && (width * 0.7..=width + size * 0.35).contains(&along)
                && (size * 0.2..=size * 0.85).contains(&up)
                && same_turn(c.turn, spot.turn)
                && is_text(c)
        })
    })
}

/// Number the pieces of the page: strings that go on where an earlier one ended. True if someone
/// has to look at the page of this size: letters of different strings lie over each other, or text
/// does not run straight across it. It may when all the text has a turn in `common`.
pub(super) fn find_pieces(clusters: &mut [RawCluster], (w, h): (f32, f32), common: bool) -> bool {
    let mut squares = Squares::new();
    let mut looks = 0usize;
    let mut over = false;
    let mut lines = Lines::default();
    let mut start = 0;
    while start < clusters.len() {
        let id = clusters[start].run_id;
        let length = clusters[start..]
            .iter()
            .take_while(|c| c.run_id == id)
            .count();
        let run = start..start + length;
        start = run.end;

        let mut echo = clusters[run.clone()].iter().any(|c| !is_blank(c));
        let mut places = Vec::with_capacity(run.len());
        for i in run.clone() {
            let letter = &clusters[i];
            if is_blank(letter) || looks > MOST_LOOKS {
                continue;
            }
            let spot = Spot::of(letter);
            let r = spot.bounds();
            // Nobody misses a letter that a cropped page hides.
            let seen = r.x < w && r.x + r.w > 0.0 && r.y < h && r.y + r.h > 0.0;
            let Some(mine) = squares_of(&r) else {
                over |= seen && is_near(&r);
                echo = false;
                continue;
            };
            over |= seen && is_letter(letter) && !common && !is_level(spot.turn);
            looks += mine.len();
            let near = |test: &mut dyn FnMut(&RawCluster) -> bool| {
                let known = mine.iter().filter_map(|s| squares.get(s));
                known.flatten().any(|&j| test(&clusters[j]))
            };
            let twin = near(&mut |other| {
                looks += 1;
                is_twin(letter, other)
            });
            if !twin {
                echo = false;
                over = over
                    || seen
                        && is_letter(letter)
                        && near(&mut |other| {
                            looks += 1;
                            let there = Spot::of(other);
                            is_letter(other)
                                && (spot.reaches_into(&there) || there.reaches_into(&spot))
                        });
            }
            places.push((i, mine));
        }
        for (i, mine) in places {
            for square in mine {
                squares.entry(square).or_default().push(i);
            }
        }
        let piece = if echo && looks <= MOST_LOOKS {
            ECHO
        } else {
            lines.go_on(&clusters[run.clone()], &mut looks)
        };
        for c in &mut clusters[run] {
            c.piece = piece;
        }
    }
    over || lines.unsure
        || has_large_first_letter(clusters, &squares, &mut looks)
        || looks > MOST_LOOKS
}

/// Letters without room between them, along a line.
#[derive(Clone, Copy)]
struct Part {
    from: f32,
    to: f32,
    /// How far above the line it begins and ends. A line of a scan can rise word by word.
    begins: f32,
    ends: f32,
    size: f32,
}

/// A piece of the page: strings on one line that leave each other room.
struct Line {
    first: Spot,
    /// Where it has letters.
    filled: Vec<Part>,
    /// The lowest and the highest of them.
    low: f32,
    high: f32,
}

impl Line {
    fn new(first: Spot) -> Self {
        Self {
            first,
            filled: Vec::new(),
            low: 0.0,
            high: 0.0,
        }
    }

    fn add(&mut self, parts: Vec<Part>) {
        for part in parts {
            self.low = self.low.min(part.begins).min(part.ends);
            self.high = self.high.max(part.begins).max(part.ends);
            fill(&mut self.filled, part);
        }
    }

    /// The room between `parts` and what is nearest to them here, how much higher or lower that is,
    /// and its size. `None` when they lie over each other.
    fn nearest(&self, parts: &[Part], size: f32) -> Option<(f32, f32, f32)> {
        let mut best: Option<(f32, f32, f32)> = None;
        for mine in parts {
            for other in &self.filled {
                if mine.to.min(other.to) - mine.from.max(other.from) > size * 0.2 {
                    return None;
                }
                let (gap, up) = if mine.from + mine.to >= other.from + other.to {
                    (mine.from - other.to, mine.begins - other.ends)
                } else {
                    (other.from - mine.to, mine.ends - other.begins)
                };
                let gap = gap.max(0.0);
                if best.is_none_or(|(least, ..)| gap < least) {
                    best = Some((gap, up.abs(), other.size));
                }
            }
        }
        best
    }
}

#[derive(Default)]
struct Lines {
    all: Vec<Line>,
    /// The piece that was drawn last.
    last: usize,
    /// A word follows closely after another one that is in another piece.
    unsure: bool,
}

impl Lines {
    /// The number of the piece the string `run` belongs to. The end of a line can be drawn long
    /// after its start, as bold words often are.
    fn go_on(&mut self, run: &[RawCluster], looks: &mut usize) -> usize {
        let Some(first) = run.iter().find(|c| !is_blank(c)).map(Spot::of) else {
            return self.last;
        };
        // How far it is from each line that has room for it.
        let mut best: Option<((bool, f32), usize)> = None;
        let mut close: Vec<usize> = Vec::new();
        for (i, line) in self.all.iter().enumerate() {
            *looks += 1;
            if *looks > MOST_LOOKS {
                break;
            }
            let up = line.first.seen(first.at).1;
            if !same_turn(line.first.turn, first.turn)
                || up < line.low - first.size * 2.0
                || up > line.high + first.size * 2.0
            {
                continue;
            }
            let mine = filled(&line.first, run);
            *looks += mine.len() * line.filled.len();
            let size = line.first.size.min(first.size);
            let Some((gap, away, near)) = line.nearest(&mine, size) else {
                continue;
            };
            let least = near.min(first.size);
            if least >= near.max(first.size) * 0.8
                && gap <= first.size * NAME_GAP
                && away < least * 0.8
            {
                close.push(i);
            }
            // The words before it can be small and raised, so the line itself counts as well.
            let far = away + gap * 0.02;
            let score = if away <= least * 0.35 {
                (false, far)
            } else if up.abs() <= size * 0.35 {
                (true, far)
            } else {
                continue;
            };
            if best.is_none_or(|(least, _)| score < least) {
                best = Some((score, i));
            }
        }
        self.last = best.map_or(self.all.len(), |(_, i)| i);
        self.unsure |= close.iter().any(|i| *i != self.last) && run.iter().any(is_letter);
        if self.last == self.all.len() {
            self.all.push(Line::new(first));
        }
        let line = &mut self.all[self.last];
        let mine = filled(&line.first, run);
        line.add(mine);
        self.last
    }
}

/// Where the letters of `run` are along the line of `first`.
fn filled<'a>(first: &Spot, run: impl IntoIterator<Item = &'a RawCluster>) -> Vec<Part> {
    let mut all = Vec::new();
    for c in run.into_iter().filter(|c| !is_blank(c)) {
        let (from, to, up) = first.part(c);
        let part = Part {
            from,
            to,
            begins: up,
            ends: up,
            size: Spot::of(c).size,
        };
        fill(&mut all, part);
    }
    all
}

/// Add a part, to the last one if it goes on there.
fn fill(all: &mut Vec<Part>, new: Part) {
    match all.last_mut() {
        Some(last)
            if new.from <= last.to + last.size * 0.1 && new.to >= last.from - last.size * 0.1 =>
        {
            if new.from < last.from {
                (last.from, last.begins) = (new.from, new.begins);
            }
            if new.to > last.to {
                (last.to, last.ends) = (new.to, new.ends);
            }
            last.size = last.size.max(new.size);
        }
        _ => all.push(new),
    }
}

/// Whether the lines of a page keep each piece in one part.
#[derive(Default)]
pub(super) struct Torn {
    /// The line each piece is on.
    lines: HashMap<usize, usize>,
    line: usize,
    looks: usize,
    /// Some letters are drawn twice.
    twice: bool,
    /// A line mixes pieces, so nobody knows how people read it.
    pub(super) unsure: bool,
}

impl Torn {
    pub(super) fn found(&self) -> bool {
        self.unsure || self.twice
    }

    /// `items` are the letters of a line from left to right.
    pub(super) fn look(&mut self, items: &[RawCluster]) {
        self.line += 1;
        let mut last: HashMap<usize, usize> = HashMap::new();
        // How far right the letters reach, and those of which piece.
        let mut reach: Option<(f32, usize)> = None;
        let mut previous: Option<usize> = None;
        for (i, c) in items.iter().enumerate().filter(|(_, c)| !is_blank(c)) {
            if self.unsure {
                return;
            }
            if c.piece == ECHO {
                self.twice = true;
                continue;
            }
            let over = reach
                .is_some_and(|(end, piece)| piece != c.piece && c.rect.x < end - c.rect.w * 0.2);
            let other_line = self
                .lines
                .insert(c.piece, self.line)
                .is_some_and(|line| line != self.line);
            // A raised number in its line is no other text. Words of the same size are, unless they
            // stand in a wide gap, as the cells of a table do.
            let between = match last.insert(c.piece, i) {
                Some(before) => {
                    let end = items[before].rect.x + items[before].rect.w;
                    let is_near = c.rect.x - end <= c.font_size * NAME_GAP;
                    if is_near {
                        &items[before + 1..i]
                    } else {
                        &[]
                    }
                }
                None => &[],
            };
            self.looks += between.len();
            let parted = between.iter().any(|b| {
                !is_blank(b)
                    && b.piece != ECHO
                    && b.piece != c.piece
                    && b.font_size >= c.font_size * 0.8
            });
            // A word was put where another string has spaces, which are read between its letters.
            let split = previous.replace(i).is_some_and(|p| {
                let before = &items[p];
                c.rect.x - (before.rect.x + before.rect.w) < c.font_size * 0.15
                    && items[p + 1..i]
                        .iter()
                        .any(|b| is_blank(b) && b.run_id != before.run_id && b.run_id != c.run_id)
            });
            self.unsure = over || other_line || parted || split || self.looks > MOST_LOOKS;
            let end = c.rect.x + c.rect.w;
            if reach.is_none_or(|(far, _)| end > far) {
                reach = Some((end, c.piece));
            }
        }
    }
}

/// Every piece on a line of its own, in the order of the file.
pub(super) fn read_apart<'a>(
    items: impl Iterator<Item = &'a RawCluster>,
    (w, h, rot): (f32, f32, Rotation),
    limits: Limits,
    cancel: Option<&AtomicBool>,
) -> PageText {
    let mut items: Vec<&RawCluster> = items.filter(|c| c.piece != ECHO).collect();
    items.sort_by_key(|c| (c.piece, c.stream_idx));
    let mut out = PageText {
        rotation: rotation_degrees(rot),
        ..PageText::default()
    };
    for piece in items.chunk_by(|a, b| a.piece == b.piece) {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed))
            || out.text.len() >= limits.max_page_text_bytes
        {
            out.truncated = true;
            break;
        }
        if !out.text.is_empty() {
            out.text.push('\n');
        }
        let first = piece.iter().find(|c| !is_blank(c)).unwrap_or(&piece[0]);
        let first = Spot::of(first);
        let spaces = spaces_under_words(&first, piece);
        let letters = piece
            .iter()
            .zip(spaces)
            .filter(|(_, is_under)| !is_under)
            .map(|(c, _)| on_line(&first, c))
            .collect();
        let line = assemble_logical_page_text(letters, (w, h, rot), limits, false, cancel, &[]);
        let before = out.text.len();
        out.text.push_str(&line.text);
        out.truncated |= line.truncated;
        let moved = |g: GlyphBox| GlyphBox {
            byte_start: g.byte_start + before,
            byte_end: g.byte_end + before,
            ..g
        };
        out.glyphs.extend(line.glyphs.into_iter().map(moved));
        out.parts.extend(line.parts.into_iter().map(moved));
    }
    out
}

/// Which of these are spaces of one string where another one has a word.
fn spaces_under_words(first: &Spot, piece: &[&RawCluster]) -> Vec<bool> {
    let mut words: Vec<(Part, usize)> = Vec::new();
    for run in piece.chunk_by(|a, b| a.run_id == b.run_id) {
        let id = run[0].run_id;
        let parts = filled(first, run.iter().copied());
        words.extend(parts.into_iter().map(|part| (part, id)));
    }
    let mut looks = 0;
    let is_under = |c: &&RawCluster| {
        if !is_blank(c) || looks > MOST_LOOKS {
            return false;
        }
        looks += words.len();
        let (start, end, _) = first.part(c);
        let middle = (start + end) / 2.0;
        words
            .iter()
            .any(|(part, id)| *id != c.run_id && part.from < middle && middle < part.to)
    };
    piece.iter().map(is_under).collect()
}

/// The letter as it is when the line of `first` runs from left to right. It is still marked where
/// it is on the page.
fn level(first: &Spot, c: &RawCluster) -> RawCluster {
    let mut c = c.clone();
    let spot = Spot::of(&c);
    if is_level(first.turn) && is_level(spot.turn) {
        return c;
    }
    let (along, end, up) = first.part(&c);
    let parts = c
        .place
        .take()
        .map_or_else(|| vec![spot], |place| place.parts);
    c.place = Some(Place {
        whole: Some(spot),
        parts,
    });
    c.turn = [1.0, 0.0];
    c.font_size = spot.size;
    c.baseline_y = DOWN - up;
    c.rect = Rect {
        x: along,
        y: c.baseline_y - c.font_size * 0.85,
        w: end - along,
        h: c.font_size * 1.15,
    };
    c
}

/// The letter on the one line of its piece, which is not to be taken apart again.
fn on_line(first: &Spot, c: &RawCluster) -> RawCluster {
    let mut c = level(first, c);
    c.piece = ECHO;
    let line = if is_level(first.turn) {
        first.at[1]
    } else {
        DOWN
    };
    if !c.is_mark && c.baseline_y != line {
        let spot = Spot::of(&c);
        c.place.get_or_insert_with(|| Place {
            whole: None,
            parts: vec![spot],
        });
        c.rect.y += line - c.baseline_y;
        c.baseline_y = line;
    }
    c
}

impl PageText {
    /// Where `query` is in the other readings of the page, for as far as `known` does not cover it.
    /// The text of the page can miss these.
    pub fn found_apart(&self, query: &str, known: &[Rect]) -> Vec<Rect> {
        let mut new: Vec<Rect> = Vec::new();
        for text in self.readings().skip(1) {
            for m in find_matches(0, &text.text, query) {
                for r in text.selection_rects(m.start..m.end) {
                    if !known.iter().chain(&new).any(|k| covers(k, &r)) {
                        new.push(r);
                    }
                }
            }
        }
        new
    }
}
