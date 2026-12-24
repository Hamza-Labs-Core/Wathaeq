// SPDX-License-Identifier: MPL-2.0
//! Text that lies over other text.
//!
//! The text of a page is read by position. Where two lines are printed over each other their
//! letters come in turns, and nobody finds a word in them. So such a page is also read string by
//! string, as the file draws it, for whoever must not miss a word. So is text that does not run
//! straight across the page. Where neither way is sure to read a line as people see it, the page is
//! named as one to look at.

use super::{
    apply_page_rotation, assemble_logical_page_text, rotation_degrees, GlyphBox, PageText,
    RawCluster,
};
use crate::document::Rect;
use crate::limits::Limits;
use crate::search::find_matches_bounded;
use hayro_interpret::hayro_syntax::page::Rotation;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// The piece of a string that is printed once more over itself, to look bold.
pub(super) const ECHO: usize = usize::MAX;
/// Side of the squares that sort the letters by place, in points.
const SQUARE: f32 = 16.0;
/// Looking at more pairs of letters than this takes too long.
const MOST_LOOKS: usize = 8_000_000;
/// So high are most letters, by the size of the font.
const HEIGHT: f32 = 0.7;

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
        c.place.unwrap_or(Self {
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

/// All that is drawn for one replaced text, along the line it begins with. Nobody knows which
/// letter of the text is where in it.
pub(super) struct Drawn {
    first: Spot,
    along: (f32, f32),
    up: (f32, f32),
    turned: bool,
}

impl Drawn {
    /// Add letters that are turned like this: where each stands, its width and its size.
    pub(super) fn add(
        all: &mut Option<Self>,
        turn: [f32; 2],
        letters: impl Iterator<Item = ([f32; 2], f32, f32)>,
    ) {
        for (at, width, size) in letters {
            let spot = Spot {
                at,
                turn,
                width,
                size,
            };
            let all = all.get_or_insert(Self {
                first: spot,
                along: (0.0, width),
                up: (0.0, size * HEIGHT),
                turned: false,
            });
            all.turned |= !is_level(turn);
            for corner in spot.corners() {
                let (along, up) = all.first.seen(corner);
                all.along = (all.along.0.min(along), all.along.1.max(along));
                all.up = (all.up.0.min(up), all.up.1.max(up));
            }
        }
    }

    /// Where it is, if any of it is turned.
    pub(super) fn place(&self) -> Option<([f32; 2], Spot)> {
        let ((from, to), (low, high)) = (self.along, self.up);
        let spot = Spot {
            at: self.first.point(from, low),
            width: to - from,
            size: (high - low) / HEIGHT,
            ..self.first
        };
        self.turned.then_some((self.first.turn, spot))
    }
}

/// Where a turned letter or word is on the page. `None` when its own box is right.
pub(super) fn boxes(c: &RawCluster) -> Option<Vec<Rect>> {
    (c.place.is_some() || c.turn[0] < 0.9).then(|| Spot::of(c).boxes())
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
    let is_turned = |c: &RawCluster| c.place.is_some() || !is_level(c.turn);
    clusters.iter().any(|c| !is_blank(c) && is_turned(c))
}

/// Whether a letter is set large, over several lines, with the rest of its word beside its top.
/// The large letter is read with the last of these lines.
fn has_large_first_letter(clusters: &[RawCluster], looks: &mut usize) -> bool {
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
        *looks += clusters.len();
        clusters.iter().any(|c| {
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
/// does not run straight across it.
pub(super) fn find_pieces(clusters: &mut [RawCluster], (w, h): (f32, f32)) -> bool {
    let mut squares: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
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
            let square = |v: f32| (v / SQUARE).floor() as i32;
            let r = spot.bounds();
            // What is so far away is on no page.
            let far = 20_000.0;
            if ![r.x, r.y, r.x + r.w, r.y + r.h]
                .iter()
                .all(|v| v.abs() < far)
            {
                echo = false;
                continue;
            }
            // Nobody misses a letter that a cropped page hides.
            let seen = r.x < w && r.x + r.w > 0.0 && r.y < h && r.y + r.h > 0.0;
            over |= seen && is_letter(letter) && has_turned(std::slice::from_ref(letter));
            let mut mine = Vec::new();
            for x in square(r.x)..=square(r.x + r.w) {
                for y in square(r.y)..=square(r.y + r.h) {
                    mine.push((x, y));
                }
            }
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
    over || has_large_first_letter(clusters, &mut looks) || looks > MOST_LOOKS
}

/// A piece of the page: strings on one line that leave each other room.
struct Line {
    first: Spot,
    /// Where it has letters, along the line.
    filled: Vec<(f32, f32)>,
}

#[derive(Default)]
struct Lines {
    all: Vec<Line>,
    /// The piece that was drawn last.
    last: usize,
}

impl Lines {
    /// The number of the piece the string `run` belongs to. The end of a line can be drawn long
    /// after its start, as bold words often are.
    fn go_on(&mut self, run: &[RawCluster], looks: &mut usize) -> usize {
        let Some(first) = run.iter().find(|c| !is_blank(c)).map(Spot::of) else {
            return self.last;
        };
        let mut best: Option<(f32, usize, Vec<(f32, f32)>)> = None;
        for (i, line) in self.all.iter().enumerate().rev() {
            *looks += 1;
            if *looks > MOST_LOOKS {
                break;
            }
            let size = line.first.size.min(first.size);
            let away = line.first.seen(first.at).1.abs();
            if !same_turn(line.first.turn, first.turn)
                || away > size * 0.35
                || best.as_ref().is_some_and(|(least, ..)| away >= *least)
            {
                continue;
            }
            let mine = filled(&line.first, run);
            *looks += mine.len() * line.filled.len();
            let is_free = mine.iter().all(|(from, to)| {
                let mut others = line.filled.iter();
                others.all(|(a, b)| to.min(*b) - from.max(*a) <= size * 0.2)
            });
            if is_free {
                best = Some((away, i, mine));
            }
        }
        self.last = if let Some((_, i, mine)) = best {
            let line = &mut self.all[i];
            for part in mine {
                fill(&mut line.filled, part, line.first.size);
            }
            i
        } else {
            let filled = filled(&first, run);
            self.all.push(Line { first, filled });
            self.all.len() - 1
        };
        self.last
    }
}

/// Where the letters of `run` are along the line of `first`.
fn filled(first: &Spot, run: &[RawCluster]) -> Vec<(f32, f32)> {
    let mut all = Vec::new();
    for c in run.iter().filter(|c| !is_blank(c)) {
        let (from, to, _) = first.part(c);
        fill(&mut all, (from, to), first.size);
    }
    all
}

/// Add a part, to the last one if it goes on there.
fn fill(all: &mut Vec<(f32, f32)>, (from, to): (f32, f32), size: f32) {
    match all.last_mut() {
        Some((a, b)) if from <= *b + size * 0.1 && to >= *a - size * 0.1 => {
            *a = a.min(from);
            *b = b.max(to);
        }
        _ => all.push((from, to)),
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
            // A raised number in its line is no other text. Words of the same size are.
            let between = match last.insert(c.piece, i) {
                Some(before) => &items[before + 1..i],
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
            .map(|(c, _)| level(&first, c))
            .collect();
        let line = assemble_logical_page_text(letters, w, h, Rotation::None, limits, false, cancel);
        let before = out.text.len();
        out.text.push_str(&line.text);
        out.truncated |= line.truncated;
        for g in line.glyphs {
            for r in put_back(&first, g.rect) {
                out.glyphs.push(GlyphBox {
                    byte_start: g.byte_start + before,
                    byte_end: g.byte_end + before,
                    rect: apply_page_rotation(w, h, rot, r),
                });
            }
        }
    }
    out
}

/// Which of these are spaces of one string where another one has a word.
fn spaces_under_words(first: &Spot, piece: &[&RawCluster]) -> Vec<bool> {
    let mut words: Vec<(f32, f32, usize)> = Vec::new();
    for run in piece.chunk_by(|a, b| a.run_id == b.run_id) {
        let mut parts = Vec::new();
        for c in run.iter().filter(|c| !is_blank(c)) {
            let (from, to, _) = first.part(c);
            fill(&mut parts, (from, to), first.size);
        }
        let id = run[0].run_id;
        words.extend(parts.into_iter().map(|(from, to)| (from, to, id)));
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
            .any(|&(from, to, id)| id != c.run_id && from < middle && middle < to)
    };
    piece.iter().map(is_under).collect()
}

/// Lines are laid level this far down, where nothing is cut off at the edge of the page.
const DOWN: f32 = 1000.0;

/// The letter as it is when the line of `first` runs from left to right, not to be taken apart
/// again.
fn level(first: &Spot, c: &RawCluster) -> RawCluster {
    let mut c = c.clone();
    c.piece = ECHO;
    if is_level(first.turn) {
        return c;
    }
    let (along, end, up) = first.part(&c);
    c.font_size = Spot::of(&c).size;
    (c.turn, c.place) = ([1.0, 0.0], None);
    c.baseline_y = DOWN - up;
    c.rect = Rect {
        x: along,
        y: c.baseline_y - c.font_size * 0.85,
        w: end - along,
        h: c.font_size * 1.15,
    };
    c
}

/// The upright boxes on the page around a letter or a word that was laid level.
fn put_back(first: &Spot, r: Rect) -> Vec<Rect> {
    if is_level(first.turn) {
        return vec![r];
    }
    let size = r.h / 1.15;
    let up = DOWN - (r.y + size * 0.85);
    Spot {
        at: first.point(r.x, up),
        turn: first.turn,
        width: r.w,
        size,
    }
    .boxes()
}

impl PageText {
    /// Where `query` is in strings that lie over other text or are turned, for as far as `known`
    /// does not cover it. The text of the page can miss these.
    pub fn found_apart(&self, query: &str, known: &[Rect]) -> Vec<Rect> {
        let Some(apart) = &self.apart else {
            return Vec::new();
        };
        let found = find_matches_bounded(0, &apart.text, query, usize::MAX, None);
        let (found, _) = found.unwrap_or_default();
        let covers = |k: &Rect, r: &Rect| {
            const NEAR: f32 = 0.5;
            k.x <= r.x + NEAR
                && k.y <= r.y + NEAR
                && k.x + k.w >= r.x + r.w - NEAR
                && k.y + k.h >= r.y + r.h - NEAR
        };
        let mut new: Vec<Rect> = Vec::new();
        for m in found {
            for r in apart.selection_rects(m.start..m.end) {
                if !known.iter().chain(&new).any(|k| covers(k, &r)) {
                    new.push(r);
                }
            }
        }
        new
    }
}
