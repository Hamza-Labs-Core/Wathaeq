// SPDX-License-Identifier: MPL-2.0
//! Nothing may tell how much was taken out: no gap for each letter, no empty text block for each
//! word, no row of settings that nobody uses any more.

use super::content::{Op, State};
use crate::writer::PdfVal;
use hayro_interpret::kurbo::{Affine, Point, Vec2};
use std::collections::{BTreeSet, HashSet};

/// Stands in the list of operators where something was taken out. It is never written.
pub(super) fn cut() -> Op {
    Op::new(b"", Vec::new())
}

/// `x` without the last digits, which would still depend on what was taken out. `scale` is how
/// large 1 is on the page.
pub(super) fn short(x: f64, scale: f64) -> f64 {
    let digits = (1000.0 * scale.max(1e-9)).log10().ceil().clamp(0.0, 9.0) as i32;
    let k = 10f64.powi(digits);
    // Not a zero with a sign.
    (x * k).round() / k + 0.0
}

fn scale_of(m: Affine) -> f64 {
    let [a, b, c, d, ..] = m.as_coeffs();
    a.hypot(b).max(c.hypot(d))
}

/// The place `by` on the page, for something drawn with `m`.
fn inside(m: Affine, by: Point) -> Option<Point> {
    let p = m.inverse() * by;
    p.is_finite().then_some(p)
}

fn is_move(op: &Op) -> bool {
    matches!(
        op.name.as_slice(),
        b"Td" | b"TD" | b"Tm" | b"T*" | b"Tj" | b"TJ"
    )
}

/// The line of text that something was taken out of.
pub(super) struct Line {
    at: Point,
    along: Vec2,
    size: f64,
    /// How far what follows moves along the line, to begin on a whole point.
    shift: Option<f64>,
}

impl Line {
    fn holds(&self, p: Point) -> bool {
        (p - self.at).cross(self.along).abs() < 0.6 * self.size
    }
}

/// Letters that stay together.
pub(super) struct Piece {
    /// Where the first one is, as the text sees it.
    pub(super) from: Point,
    pub(super) items: Vec<PdfVal>,
}

/// Writes the text of a stream again.
pub(super) struct Pen {
    /// Settings and moves that nothing was drawn with yet.
    waiting: Vec<Op>,
    /// Something went in this block of text, so each piece says itself where it is.
    pub(super) own: bool,
    turn: [f64; 4],
    pub(super) line: Option<Line>,
}

impl Pen {
    pub(super) fn new(line: Option<Line>) -> Self {
        Self {
            waiting: Vec::new(),
            own: false,
            turn: [1.0, 0.0, 0.0, 1.0],
            line,
        }
    }

    pub(super) fn begin(&mut self) {
        self.own = false;
        self.turn = [1.0, 0.0, 0.0, 1.0];
    }

    pub(super) fn turned(&mut self, turn: [f64; 4]) {
        self.turn = turn;
    }

    pub(super) fn set(&mut self, op: Op) {
        self.waiting.push(op);
    }

    /// Goes to another place in the text.
    pub(super) fn go(&mut self, op: Op) {
        if !self.own {
            self.waiting.push(op);
        } else if op.name == b"TD" {
            self.waiting.push(leading(&op));
        }
    }

    pub(super) fn flush(&mut self, out: &mut Vec<Op>) {
        out.append(&mut self.waiting);
    }

    /// From here on each piece says itself where it is.
    pub(super) fn take_over(&mut self) {
        if self.own {
            return;
        }
        self.own = true;
        for op in std::mem::take(&mut self.waiting) {
            if op.name == b"TD" {
                self.waiting.push(leading(&op));
            } else if !is_move(&op) {
                self.waiting.push(op);
            }
        }
    }

    /// Where a letter is on the page, without what lifts it above the line.
    fn place(&self, at: Point, state: &State) -> Point {
        let [_, _, c, d] = self.turn;
        state.ctm * (at - Vec2::new(c, d) * state.rise)
    }

    /// Whether this letter comes after something that was taken out of its line.
    pub(super) fn follows(&self, at: Point, state: &State) -> bool {
        let at = self.place(at, state);
        self.line.as_ref().is_some_and(|line| line.holds(at))
    }

    pub(super) fn took(&mut self, at: Point, state: &State) {
        // However many letters go, this is one place.
        self.waiting.push(cut());
        let [a, b, c, d] = self.turn;
        let [ca, cb, cc, cd, ..] = state.ctm.as_coeffs();
        let page = |x: f64, y: f64| Vec2::new(ca * x + cc * y, cb * x + cd * y);
        let along = page(a, b);
        let at = self.place(at, state);
        let long = along.hypot();
        self.line = (long > 1e-9 && at.is_finite()).then(|| Line {
            at,
            along: along / long,
            size: state.size.abs() * page(c, d).hypot(),
            shift: None,
        });
    }

    /// The new form of a `cm`. One that goes to the text after a removed word goes to a whole
    /// point instead.
    pub(super) fn matrix(&mut self, op: Op, state: &mut State) -> Op {
        let Some(m) = op.numbers::<6>() else {
            return op;
        };
        state.ctm *= Affine::new(m);
        let new = state.drawn * Affine::new(m);
        let origin = state.ctm * Point::ZERO;
        if let Some(target) = self.settled(origin) {
            if let Some(to) = inside(state.drawn, target) {
                let scale = scale_of(state.drawn);
                let m = [
                    m[0],
                    m[1],
                    m[2],
                    m[3],
                    short(to.x, scale),
                    short(to.y, scale),
                ];
                state.drawn *= Affine::new(m);
                return Op::new(b"cm", m.map(PdfVal::Real).to_vec());
            }
        }
        state.drawn = new;
        op
    }

    /// Where something goes that was at `from` on a line that lost some text: a bit further
    /// along, so that the first thing after the gap begins on a whole point.
    fn settled(&mut self, from: Point) -> Option<Point> {
        let line = self.line.as_mut().filter(|line| line.holds(from))?;
        let t = from.to_vec2().dot(line.along);
        let shift = *line.shift.get_or_insert(t.round() - t);
        Some(from + line.along * shift)
    }

    /// Write a piece in its place. False when that place cannot be written.
    pub(super) fn write(&mut self, piece: Piece, state: &State, out: &mut Vec<Op>) -> bool {
        self.flush(out);
        let from = self.place(piece.from, state);
        let target = self.settled(from).unwrap_or(from);
        let Some(at) = inside(state.drawn, target) else {
            return false;
        };
        let scale = scale_of(state.drawn);
        let [a, b, c, d] = self.turn;
        let mut items = piece.items;
        while matches!(items.last(), Some(v) if !matches!(v, PdfVal::Str(_))) {
            items.pop();
        }
        out.push(Op::new(
            b"Tm",
            [a, b, c, d, short(at.x, scale), short(at.y, scale)]
                .map(PdfVal::Real)
                .to_vec(),
        ));
        out.push(Op::new(b"TJ", vec![PdfVal::Array(items)]));
        true
    }
}

fn leading(op: &Op) -> Op {
    Op::new(b"TL", vec![PdfVal::Real(-op.number(1))])
}

/// Without blocks that something was taken out of and that draw nothing any more, and without
/// settings that the next one replaces.
pub(super) fn tidy(ops: Vec<Op>, touched: &BTreeSet<usize>) -> Vec<Op> {
    settings(groups(ops, touched))
}

#[derive(PartialEq)]
enum Block {
    Saved,
    Text,
    Marked,
}

struct Open {
    block: Block,
    at: usize,
    cut: bool,
    /// It draws something, or is a layer, which stays.
    stays: bool,
}

fn groups(ops: Vec<Op>, touched: &BTreeSet<usize>) -> Vec<Op> {
    let mut new: Vec<Op> = Vec::with_capacity(ops.len());
    let mut open: Vec<Open> = Vec::new();
    for (i, op) in ops.into_iter().enumerate() {
        let begins = match op.name.as_slice() {
            b"q" => Some(Block::Saved),
            b"BT" => Some(Block::Text),
            b"BMC" | b"BDC" => Some(Block::Marked),
            _ => None,
        };
        if let Some(block) = begins {
            open.push(Open {
                cut: block == Block::Marked && touched.contains(&i),
                block,
                at: new.len(),
                stays: op.is_layer(),
            });
            new.push(op);
            continue;
        }
        let ends = match op.name.as_slice() {
            b"Q" => Block::Saved,
            b"ET" => Block::Text,
            b"EMC" => Block::Marked,
            name => {
                if let Some(last) = open.last_mut() {
                    last.cut |= name.is_empty();
                    last.stays |= op.draws();
                }
                new.push(op);
                continue;
            }
        };
        if open.last().is_none_or(|o| o.block != ends) {
            // Blocks that reach into each other stay as they are.
            for o in &mut open {
                o.stays = true;
            }
            if let Some(at) = open.iter().rposition(|o| o.block == ends) {
                open.remove(at);
            }
            new.push(op);
            continue;
        }
        let Some(done) = open.pop() else { continue };
        if done.cut && !done.stays {
            match done.block {
                Block::Saved => new.truncate(done.at),
                Block::Text => {
                    let inner = new.split_off(done.at);
                    new.extend(inner.into_iter().skip(1).filter(|op| !is_move(op)));
                }
                Block::Marked => new[done.at] = cut(),
            }
            new.push(cut());
        } else {
            new.push(op);
        }
        if let Some(outer) = open.last_mut() {
            outer.cut |= done.cut;
            outer.stays |= done.stays;
        }
    }
    new
}

fn settings(ops: Vec<Op>) -> Vec<Op> {
    let mut new = Vec::with_capacity(ops.len());
    let mut row: Vec<Op> = Vec::new();
    for op in ops {
        if op.name.is_empty() || op.name == b"cm" || op.sets() {
            row.push(op);
        } else {
            end_row(&mut row, &mut new, op.name == b"Q");
            new.push(op);
        }
    }
    end_row(&mut row, &mut new, true);
    new
}

/// `last` when nothing is drawn with these settings any more.
fn end_row(row: &mut Vec<Op>, new: &mut Vec<Op>, last: bool) {
    let cuts = row.iter().any(|op| op.name.is_empty());
    if cuts && last {
        row.clear();
        return;
    }
    // A mask is placed where the drawing is when it is set.
    let set = row.iter().position(|op| op.name == b"gs");
    let moved = row.iter().rposition(|op| op.name == b"cm");
    if !cuts || matches!((set, moved), (Some(set), Some(moved)) if set < moved) {
        new.extend(row.drain(..).filter(|op| !op.name.is_empty()));
        return;
    }
    let mut matrix: Option<Affine> = None;
    let mut seen: HashSet<(Vec<u8>, Vec<u8>)> = HashSet::new();
    let mut kept: Vec<Op> = Vec::new();
    let (mut fill, mut stroke) = (false, false);
    for op in &*row {
        if let (b"cm", Some(m)) = (op.name.as_slice(), op.numbers::<6>()) {
            matrix = Some(matrix.unwrap_or(Affine::IDENTITY) * Affine::new(m));
        }
    }
    for op in row.drain(..).rev() {
        if op.name.is_empty() || op.name == b"cm" {
            continue;
        }
        // A colour that is replaced could be a whole drawing.
        match op.name.as_slice() {
            b"sc" | b"scn" if fill => continue,
            b"g" | b"rg" | b"k" | b"cs" if std::mem::replace(&mut fill, true) => continue,
            b"SC" | b"SCN" if stroke => continue,
            b"G" | b"RG" | b"K" | b"CS" if std::mem::replace(&mut stroke, true) => continue,
            _ => {}
        }
        // Two different graphics states can each set something else.
        let which = match op.name.as_slice() {
            b"gs" => op.called().unwrap_or_default().to_vec(),
            _ => Vec::new(),
        };
        if seen.insert((op.name.clone(), which)) {
            kept.push(op);
        }
    }
    if let Some(m) = matrix.filter(|m| *m != Affine::IDENTITY) {
        let m = m.as_coeffs().map(|x| short(x, 1e6));
        new.push(Op::new(b"cm", m.map(PdfVal::Real).to_vec()));
    }
    // The matrix does not change what the settings mean.
    new.extend(kept.into_iter().rev());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ops(names: &str) -> Vec<Op> {
        names
            .split_whitespace()
            .map(|n| match n {
                "-" => cut(),
                n => Op::new(n.as_bytes(), Vec::new()),
            })
            .collect()
    }

    fn names(ops: &[Op]) -> String {
        let names: Vec<_> = ops
            .iter()
            .map(|o| String::from_utf8_lossy(&o.name).into_owned())
            .collect();
        names.join(" ")
    }

    #[test]
    fn empty_blocks_and_old_settings_go_only_where_something_was_cut() {
        let none = BTreeSet::new();
        for (before, after) in [
            ("q w BT ET Q", "q w BT ET Q"),
            ("Tc Tc BT Tj ET", "Tc Tc BT Tj ET"),
            ("q w BT - ET Q Tj", "Tj"),
            ("BT Tf Tc - ET BT Tf - Tw ET BT Tj ET", "Tc Tf Tw BT Tj ET"),
            ("q BT - ET f Q", "q f Q"),
            ("cs scn - g f", "g f"),
            ("g cs scn - f", "cs scn f"),
            ("q f cs scn - Q f", "q f Q f"),
            // Crossed blocks stay.
            ("BT BMC - ET EMC", "BT BMC ET EMC"),
        ] {
            assert_eq!(names(&tidy(ops(before), &none)), after, "{before}");
        }
        let one = BTreeSet::from([0]);
        assert_eq!(names(&tidy(ops("BMC BT - ET EMC"), &one)), "");
    }

    #[test]
    fn numbers_lose_their_last_digits() {
        assert_eq!(short(118.200_000_1, 1.0), 118.2);
        assert_eq!(short(1_234.567_89, 0.01), 1_234.6);
        assert_eq!(short(0.123_456_7, 100.0), 0.123_46);
    }
}
