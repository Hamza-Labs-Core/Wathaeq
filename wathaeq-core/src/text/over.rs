// SPDX-License-Identifier: MPL-2.0
//! Text that lies over other text.
//!
//! The text of a page is read by position. Where two lines are printed over each other their
//! letters come in turns, and nobody finds a word in them. So such a page is also read string by
//! string, as the file draws it, for whoever must not miss a word.

use super::{
    append_cluster, apply_page_rotation, assemble_logical_page_text, char_class, rotation_degrees,
    GlyphBox, PageText, RawCluster,
};
use crate::document::Rect;
use crate::limits::Limits;
use crate::search::find_matches_bounded;
use hayro_interpret::hayro_syntax::page::Rotation;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use unicode_bidi::BidiClass;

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
struct Spot {
    at: [f32; 2],
    /// Along the line. The top of the letter is on the left of it.
    turn: [f32; 2],
    width: f32,
    size: f32,
}

impl Spot {
    fn of(c: &RawCluster) -> Self {
        Self {
            at: [c.rect.x, c.baseline_y],
            turn: c.turn,
            width: c.rect.w,
            size: c.font_size,
        }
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
        let up = self.size * HEIGHT;
        let corners = [(0.0, 0.0), (self.width, 0.0), (0.0, up), (self.width, up)]
            .map(|(along, up)| self.point(along, up));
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

/// Number the pieces of the page: strings that go on where the one before ended. True if letters
/// of different strings lie over each other.
pub(super) fn find_pieces(clusters: &mut [RawCluster]) -> bool {
    let mut squares: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
    let mut looks = 0usize;
    let mut over = false;
    let mut line: Option<Line> = None;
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
                    || is_letter(letter)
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
            Line::go_on(&mut line, &clusters[run.clone()])
        };
        for c in &mut clusters[run] {
            c.piece = piece;
        }
    }
    over || looks > MOST_LOOKS
}

/// The piece that is being drawn.
struct Line {
    piece: usize,
    first: Spot,
    from: f32,
    to: f32,
}

impl Line {
    /// The piece the string `run` belongs to.
    fn go_on(line: &mut Option<Self>, run: &[RawCluster]) -> usize {
        let Some(first) = run.iter().find(|c| !is_blank(c)).map(Spot::of) else {
            return line.as_ref().map_or(0, |l| l.piece);
        };
        let ends = |line: &Spot| {
            let letters = run.iter().filter(|c| !is_blank(c));
            letters.fold((f32::INFINITY, f32::NEG_INFINITY), |(from, to), c| {
                let (along, _) = line.seen([c.rect.x, c.baseline_y]);
                (from.min(along), to.max(along + c.rect.w))
            })
        };
        if let Some(l) = line {
            let (from, to) = ends(&l.first);
            let size = l.first.size.max(first.size);
            let little = l.first.size.min(first.size) * 0.3;
            if same_turn(l.first.turn, first.turn)
                && l.first.seen(first.at).1.abs() <= size * 0.35
                && (from >= l.to - little || to <= l.from + little)
            {
                l.from = l.from.min(from);
                l.to = l.to.max(to);
                return l.piece;
            }
        }
        let (from, to) = ends(&first);
        let piece = line.as_ref().map_or(0, |l| l.piece + 1);
        *line = Some(Self {
            piece,
            first,
            from,
            to,
        });
        piece
    }
}

/// Whether the lines of a page keep each piece in one part.
#[derive(Default)]
pub(super) struct Torn {
    seen: HashSet<usize>,
    pub(super) found: bool,
}

impl Torn {
    /// `items` are the letters of a line from left to right.
    pub(super) fn look(&mut self, items: &[RawCluster]) {
        let mut last = None;
        for c in items.iter().filter(|c| !is_blank(c)) {
            if last != Some(c.piece) {
                last = Some(c.piece);
                self.found |= c.piece != ECHO && !self.seen.insert(c.piece);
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
        if piece.iter().any(|c| c.turn[0] < 0.999) {
            read_turned(piece, (w, h, rot), &mut out);
            continue;
        }
        // Not to be taken apart again.
        let alone = |c: &&RawCluster| RawCluster {
            piece: ECHO,
            ..(*c).clone()
        };
        let letters = piece.iter().map(alone).collect();
        let line = assemble_logical_page_text(letters, w, h, rot, limits, false, cancel);
        let before = out.text.len();
        out.text.push_str(&line.text);
        out.truncated |= line.truncated;
        out.glyphs.extend(line.glyphs.into_iter().map(|g| GlyphBox {
            byte_start: g.byte_start + before,
            byte_end: g.byte_end + before,
            ..g
        }));
    }
    out
}

/// A line that does not run from left to right, such as a watermark from corner to corner.
fn read_turned(piece: &[&RawCluster], (w, h, rot): (f32, f32, Rotation), out: &mut PageText) {
    let line = Spot::of(piece[0]);
    let along = |c: &RawCluster| line.seen([c.rect.x, c.baseline_y]).0;
    let arabic = |c: &&RawCluster| {
        let mut letters = c.text.chars().map(char_class);
        letters.any(|k| matches!(k, BidiClass::R | BidiClass::AL))
    };
    // Arabic that is drawn from its end.
    let back = piece.iter().any(arabic) && along(piece[piece.len() - 1]) > 0.0;
    let mut last: Option<(f32, f32)> = None;
    for i in 0..piece.len() {
        let c = piece[if back { piece.len() - 1 - i } else { i }];
        let (from, to) = (along(c), along(c) + c.rect.w);
        let apart =
            last.is_some_and(|(a, b)| from - b > c.font_size * 0.25 || a - to > c.font_size * 0.25);
        if apart && !out.text.ends_with(char::is_whitespace) && !is_blank(c) {
            out.text.push(' ');
        }
        last = Some((from, to));
        append_cluster(out, c, w, h, rot);
        if let Some(glyph) = out.glyphs.last_mut() {
            glyph.rect = apply_page_rotation(w, h, rot, Spot::of(c).bounds());
        }
    }
}

impl PageText {
    /// Where `query` is in strings that lie over other text, for as far as `known` does not cover
    /// it. The text of the page can miss these.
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
