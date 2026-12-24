// SPDX-License-Identifier: MPL-2.0
//! Take what lies in some areas out of a content stream.
//!
//! The stream is read into operators, the operators that draw in an area are changed or dropped,
//! and the rest is written again. Where letters go, what stays beside them says itself where it is,
//! on a whole point: a gap as wide as each letter would give the word away.

use super::drawn::{self, Colours, Paints};
use super::edge;
use super::fonts::Loader;
use super::needed::drawing;
use super::tidy::{cut, short, tidy, Line, Pen, Piece};
use super::{words, Counts, RedactError};
use crate::document::Document;
use crate::image_io::{encode_jpeg, DecodedImage, ImageColor};
use crate::limits::Limits;
use crate::writer::{
    convert_dict_preserving_refs, convert_maybe_ref_preserving, write_val, PdfBuilder, PdfVal,
    RealFormat,
};
use crate::{Error, Result};
use hayro_interpret::font::{Glyph, GlyphRun, PositionedGlyph};
use hayro_interpret::hayro_cmap::BfString;
use hayro_interpret::kurbo::{Affine, BezPath, ParamCurve, PathSeg, Point, Rect, Shape};
use hayro_interpret::{
    interpret, BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageData,
    ImageDrawProps, InterpreterCache, InterpreterSettings, LumaData, Paint, SoftMask,
};
use hayro_syntax::content::{TypedIter, UntypedIter};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, Stream};
use hayro_syntax::page::Resources;
use hayro_syntax::xref::XRef;
use std::collections::{BTreeMap, BTreeSet, HashSet};

type Outcome<T> = std::result::Result<T, RedactError>;

/// One operator with what it is given.
pub(super) struct Op {
    pub(super) name: Vec<u8>,
    pub(super) args: Vec<PdfVal>,
}

impl Op {
    pub(super) fn new(name: &[u8], args: Vec<PdfVal>) -> Self {
        Self {
            name: name.to_vec(),
            args,
        }
    }

    pub(super) fn number(&self, at: usize) -> f64 {
        self.args.get(at).and_then(PdfVal::as_f64).unwrap_or(0.0)
    }

    pub(super) fn numbers<const N: usize>(&self) -> Option<[f64; N]> {
        let mut out = [0.0; N];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.args.get(i)?.as_f64()?;
        }
        Some(out)
    }

    /// The last thing it is given, when that is a name.
    pub(super) fn called(&self) -> Option<&[u8]> {
        match self.args.last() {
            Some(PdfVal::Name(n)) => Some(n),
            _ => None,
        }
    }

    pub(super) fn shows_text(&self) -> bool {
        matches!(self.name.as_slice(), b"Tj" | b"TJ" | b"'" | b"\"")
    }

    /// It shows text, but there is none.
    pub(super) fn has_no_letters(&self) -> bool {
        let empty = |v: &PdfVal| !matches!(v, PdfVal::Str(s) if !s.is_empty());
        match self.args.last() {
            Some(PdfVal::Array(items)) => items.iter().all(empty),
            Some(val) => empty(val),
            None => true,
        }
    }

    /// The begin of a layer, which can be shown and hidden.
    pub(super) fn is_layer(&self) -> bool {
        matches!(self.args.first(), Some(PdfVal::Name(n)) if n == b"OC")
    }

    /// Whether it can put anything on the page.
    pub(super) fn draws(&self) -> bool {
        self.shows_text()
            || matches!(
                self.name.as_slice(),
                b"S" | b"s"
                    | b"f"
                    | b"F"
                    | b"f*"
                    | b"B"
                    | b"B*"
                    | b"b"
                    | b"b*"
                    | b"sh"
                    | b"Do"
                    | b"BI"
            )
    }

    /// Whether it only sets how the next things are drawn.
    pub(super) fn sets(&self) -> bool {
        matches!(
            self.name.as_slice(),
            b"w" | b"J"
                | b"j"
                | b"M"
                | b"d"
                | b"ri"
                | b"i"
                | b"gs"
                | b"Tc"
                | b"Tw"
                | b"Tz"
                | b"TL"
                | b"Tf"
                | b"Tr"
                | b"Ts"
                | b"CS"
                | b"cs"
                | b"SC"
                | b"SCN"
                | b"sc"
                | b"scn"
                | b"G"
                | b"g"
                | b"RG"
                | b"rg"
                | b"K"
                | b"k"
        )
    }

    pub(super) fn write(&self, out: &mut Vec<u8>) {
        if let (b"BI", Some(PdfVal::Stream { dict, data })) =
            (self.name.as_slice(), self.args.first())
        {
            out.extend_from_slice(b"BI");
            for (key, val) in dict {
                out.push(b' ');
                write_val(out, &PdfVal::Name(key.clone()), RealFormat::Exact);
                out.push(b' ');
                write_val(out, val, RealFormat::Exact);
            }
            out.extend_from_slice(b" ID ");
            out.extend_from_slice(data);
            out.extend_from_slice(b"\nEI\n");
            return;
        }
        for arg in &self.args {
            write_val(out, arg, RealFormat::Exact);
            out.push(b' ');
        }
        out.extend_from_slice(&self.name);
        out.push(b'\n');
    }
}

/// Whether a stream has more values, or letters in its text, than any page needs. Each of them
/// takes many times its size in the file when it is read.
pub(super) fn is_inflated(data: &[u8], limits: Limits) -> bool {
    let most = limits.max_ops_per_page;
    // Each takes a byte at least.
    if data.len() <= most {
        return false;
    }
    let (mut values, mut letters) = (most.saturating_mul(8), most);
    let mut read = UntypedIter::new(data);
    while let Some(next) = read.next() {
        let name: &[u8] = next.operator;
        let shows = matches!(name, b"Tj" | b"TJ" | b"'" | b"\"");
        for value in next.operands() {
            count(value, &mut values, limits.max_depth);
            if shows {
                letters = letters.saturating_sub(letters_in(value));
            }
        }
        if values == 0 || letters == 0 {
            return true;
        }
    }
    false
}

/// Takes the number of values in this one from `left`, until nothing is left.
fn count(value: &Object<'_>, left: &mut usize, depth: usize) {
    *left = left.saturating_sub(1);
    let mut inner = |value: MaybeRef<Object<'_>>| {
        match value {
            MaybeRef::NotRef(value) if depth > 0 => count(&value, left, depth - 1),
            _ => *left = left.saturating_sub(1),
        }
        *left > 0
    };
    match value {
        Object::Array(items) => {
            items.raw_iter().all(&mut inner);
        }
        Object::Dict(dict) => {
            dict.entries().all(|(_, value)| inner(value));
        }
        _ => {}
    }
}

fn letters_in(text: &Object<'_>) -> usize {
    match text {
        Object::String(text) => text.as_bytes().len(),
        Object::Array(items) => {
            let all = items.raw_iter().map(|item| match item {
                MaybeRef::NotRef(Object::String(text)) => text.as_bytes().len(),
                _ => 0,
            });
            all.sum()
        }
        _ => 0,
    }
}

pub(super) fn parse(data: &[u8], limits: Limits) -> Result<Vec<Op>> {
    if is_inflated(data, limits) {
        return Err(Error::BudgetExceeded("too much on one page".into()));
    }
    let mut ops = Vec::new();
    let mut read = UntypedIter::new(data);
    while let Some(next) = read.next() {
        if ops.len() >= limits.max_ops_per_page {
            return Err(Error::BudgetExceeded("too much on one page".into()));
        }
        let args = next
            .operands()
            .map(|o| convert_maybe_ref_preserving(MaybeRef::NotRef(o.clone()), 0, limits.max_depth))
            .collect::<Result<Vec<_>>>()?;
        ops.push(Op::new(next.operator, args));
    }
    Ok(ops)
}

/// Without a closing `Q` that has no `q`, which means nothing, and how many are missing.
fn pairs(mut ops: Vec<Op>) -> (Vec<Op>, usize) {
    let mut open = 0usize;
    ops.retain(|op| match op.name.as_slice() {
        b"q" => {
            open += 1;
            true
        }
        b"Q" if open == 0 => false,
        b"Q" => {
            open -= 1;
            true
        }
        _ => true,
    });
    (ops, open)
}

/// The same stream in a form that can be put between a `q` and a `Q`.
pub(super) fn balanced(data: &[u8], limits: Limits) -> Result<Vec<u8>> {
    let (ops, open) = pairs(parse(data, limits)?);
    let mut out = Vec::with_capacity(data.len());
    for op in &ops {
        op.write(&mut out);
    }
    for _ in 0..open {
        out.extend_from_slice(b"Q\n");
    }
    Ok(out)
}

/// What the names used in a stream stand for.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    XObject,
    State,
    Properties,
    Font,
    Color,
    Pattern,
    Shading,
}

pub(super) type Used = BTreeSet<(Kind, Vec<u8>)>;

/// A stream after the change, and what changed in its resources.
pub(super) struct Changed {
    pub(super) content: Vec<u8>,
    /// Something is still drawn.
    draws: bool,
    used: Used,
    added: Vec<(Kind, Vec<u8>, PdfVal)>,
    /// Whether it is painted with the colours from before it.
    paints: Paints,
}

#[derive(Clone)]
pub(super) struct State {
    pub(super) ctm: Affine,
    /// The same in the new stream. Things that follow a removed word can move a little.
    pub(super) drawn: Affine,
    /// What lies outside is not shown.
    clip: Option<Rect>,
    /// A shape in an area or on its edge limits what is shown.
    clip_marked: bool,
    pub(super) size: f64,
    char_space: f64,
    word_space: f64,
    stretch: f64,
    leading: f64,
    pub(super) rise: f64,
    mode: f64,
    /// The letters are drawings of the file itself.
    type3: bool,
    line_width: f64,
    miter: f64,
    dashed: bool,
    /// The font cannot be read, so nobody can say where its letters are.
    unsure: bool,
    /// Painted with something that can draw anything: a repeated drawing, or colours given point
    /// by point.
    fill_tile: Option<u32>,
    stroke_tile: Option<u32>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            ctm: Affine::IDENTITY,
            drawn: Affine::IDENTITY,
            clip: None,
            clip_marked: false,
            size: 1.0,
            char_space: 0.0,
            word_space: 0.0,
            stretch: 100.0,
            leading: 0.0,
            rise: 0.0,
            mode: 0.0,
            type3: false,
            line_width: 1.0,
            miter: 10.0,
            dashed: false,
            unsure: false,
            fill_tile: None,
            stroke_tile: None,
        }
    }
}

struct Subpath {
    ops: Vec<Op>,
    path: BezPath,
}

/// What became of what one operator draws.
enum Shown {
    AsItWas,
    /// Only written in another way.
    Moved,
    Cut,
}

enum Picture {
    Keep,
    Remove,
    Replace(u32),
}

/// One page's areas, and everything taken out so far.
pub(super) struct Eraser<'a, 'b> {
    pub(super) xref: &'a XRef,
    pub(super) limits: Limits,
    pub(super) page: usize,
    pub(super) areas: &'b [Rect],
    /// The part of the page that is shown.
    pub(super) visible: Rect,
    pub(super) builder: &'b mut PdfBuilder,
    pub(super) counts: &'b mut Counts,
    /// The objects that were taken out or replaced by a copy.
    pub(super) removed: &'b mut BTreeSet<u32>,
    /// The objects that a changed stream listed and does not use any more.
    pub(super) unused: &'b mut BTreeSet<u32>,
    /// What was kept for reading aloud beside something that went.
    pub(super) words: &'b mut BTreeSet<String>,
    /// Which colours the new pictures and drawings are painted with, by number.
    pub(super) paints: BTreeMap<u32, Paints>,
    /// Pictures too large to be opened.
    pub(super) refused: &'b HashSet<u32>,
    pub(super) names: usize,
    /// How large the new drawings of all pages are together. One that something is taken out of is
    /// written anew each time it is drawn.
    pub(super) written: &'b mut usize,
    /// Where text was taken out last.
    pub(super) line: Option<Line>,
    pub(super) fonts: &'b mut Loader<'a>,
}

impl<'a> Eraser<'a, '_> {
    /// `None` when nothing in the stream is in an area.
    pub(super) fn erase(
        &mut self,
        data: &[u8],
        res: &Resources<'a>,
        start: &State,
        depth: usize,
    ) -> Outcome<Option<Changed>> {
        if depth > self.limits.max_xobject_depth {
            return Err(RedactError::Unreadable(vec![self.page]));
        }
        let (ops, open) = pairs(parse(data, self.limits)?);
        let mut runs = self.runs(&ops, res, start).into_iter();

        let mut state = start.clone();
        let mut saved: Vec<State> = Vec::new();
        let mut out: Vec<Op> = Vec::with_capacity(ops.len());
        let mut path: Vec<Subpath> = Vec::new();
        let mut clip: Option<Op> = None;
        // The marked parts around the current place, and those with something taken out.
        let mut around: Vec<usize> = Vec::new();
        let mut touched: BTreeSet<usize> = BTreeSet::new();
        let mut added = Vec::new();
        let mut changed = false;
        let mut pen = Pen::new(self.line.take());

        for op in ops {
            let mut here = false;
            match op.name.as_slice() {
                b"q" => {
                    pen.flush(&mut out);
                    saved.push(state.clone());
                    out.push(op);
                }
                b"Q" => {
                    pen.flush(&mut out);
                    if let Some(s) = saved.pop() {
                        state = s;
                    }
                    out.push(op);
                }
                b"cm" => {
                    pen.flush(&mut out);
                    out.push(pen.matrix(op, &mut state));
                }
                b"BT" => {
                    pen.flush(&mut out);
                    pen.begin();
                    out.push(op);
                }
                b"ET" => {
                    pen.flush(&mut out);
                    pen.begin();
                    out.push(op);
                }
                b"m" | b"l" | b"c" | b"v" | b"y" | b"h" | b"re" => extend(&mut path, op),
                b"W" | b"W*" => clip = Some(op),
                b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"n" => {
                    pen.flush(&mut out);
                    let path = std::mem::take(&mut path);
                    match self.paint(path, clip.take(), op, &mut state, &mut out)? {
                        Shown::AsItWas => {}
                        Shown::Moved => changed = true,
                        Shown::Cut => here = true,
                    }
                }
                b"sh" => {
                    pen.flush(&mut out);
                    here = self.shade(&op, res, &state);
                    out.push(if here { cut() } else { op });
                }
                b"Tj" | b"TJ" | b"'" | b"\"" => {
                    if let (b"\"", Some([word, char])) = (op.name.as_slice(), op.numbers::<2>()) {
                        state.word_space = word;
                        state.char_space = char;
                    }
                    let run = runs.next().flatten();
                    match self.show(op, run, &state, &mut pen, &mut out)? {
                        Shown::AsItWas => {}
                        Shown::Moved => changed = true,
                        Shown::Cut => here = true,
                    }
                }
                b"Do" => {
                    pen.flush(&mut out);
                    let name = op.called().map(<[u8]>::to_vec).unwrap_or_default();
                    let object = res.x_objects.get::<Stream<'a>>(&name);
                    let id = res.x_objects.get_ref(&name).map(|r| r.obj_number);
                    let Some(object) = object else {
                        // Something is there that other apps may be able to read.
                        if res.x_objects.contains_key(&name) {
                            return Err(RedactError::Unreadable(vec![self.page]));
                        }
                        out.push(op);
                        continue;
                    };
                    let new = match object.dict().get::<Name<'_>>(b"Subtype").as_deref() {
                        Some(b"Form") => {
                            self.line = pen.line.take();
                            let new = self.form(&object, res, &state, depth, false)?;
                            pen.line = self.line.take();
                            new
                        }
                        Some(b"Image") => {
                            let mut one = Vec::new();
                            op.write(&mut one);
                            self.picture(&object, id, &one, res, &state)?
                        }
                        // Nobody shows it, but it can hold anything.
                        _ => return Err(RedactError::Unreadable(vec![self.page])),
                    };
                    match new {
                        Picture::Keep => out.push(op),
                        Picture::Remove | Picture::Replace(_) => {
                            here = true;
                            self.removed.extend(id);
                            if let Picture::Replace(id) = new {
                                let name = self.name(&res.x_objects);
                                added.push((Kind::XObject, name.clone(), PdfVal::obj_ref(id)));
                                out.push(Op::new(b"Do", vec![PdfVal::Name(name)]));
                            } else {
                                out.push(cut());
                            }
                        }
                    }
                }
                b"BI" => {
                    pen.flush(&mut out);
                    let mut one = Vec::new();
                    op.write(&mut one);
                    // Read again, because the operator does not keep the stream itself.
                    match self.inline_picture(&one, res, &state)? {
                        Picture::Keep => out.push(op),
                        Picture::Remove => {
                            here = true;
                            out.push(cut());
                        }
                        Picture::Replace(id) => {
                            here = true;
                            let name = self.name(&res.x_objects);
                            added.push((Kind::XObject, name.clone(), PdfVal::obj_ref(id)));
                            out.push(Op::new(b"Do", vec![PdfVal::Name(name)]));
                        }
                    }
                }
                b"gs" => {
                    let name = op.called().map(<[u8]>::to_vec).unwrap_or_default();
                    match self.graphics_state(&name, res, &mut state, depth)? {
                        None => pen.set(op),
                        Some(val) => {
                            changed = true;
                            self.removed
                                .extend(res.ext_g_states.get_ref(&name).map(|r| r.obj_number));
                            let name = self.name(&res.ext_g_states);
                            added.push((Kind::State, name.clone(), val));
                            pen.set(Op::new(b"gs", vec![PdfVal::Name(name)]));
                        }
                    }
                }
                b"BMC" | b"BDC" => {
                    around.push(out.len());
                    out.push(op);
                }
                b"EMC" => {
                    around.pop();
                    out.push(op);
                }
                b"Td" | b"TD" | b"Tm" | b"T*" => {
                    follow(&mut state, &op, res);
                    if let (b"Tm", Some([a, b, c, d])) = (op.name.as_slice(), op.numbers::<4>()) {
                        pen.turned([a, b, c, d]);
                    }
                    pen.go(op);
                }
                _ if op.sets() => {
                    follow(&mut state, &op, res);
                    if op.name == b"Tf" {
                        let font = match op.args.first() {
                            Some(PdfVal::Name(name)) => res.fonts.get::<Dict<'a>>(name),
                            _ => None,
                        };
                        state.type3 = font.as_ref().is_some_and(is_type3);
                        state.unsure = !font.is_some_and(|f| self.fonts.sure(&f, self.limits));
                    }
                    pen.set(op);
                }
                // Marks for other apps, which can hold words, and what nobody knows.
                _ => self.words.extend(words::of_mark(&op, &[res])),
            }
            if here {
                changed = true;
                touched.extend(&around);
            }
        }
        pen.flush(&mut out);
        self.line = pen.line.take();
        if !changed {
            return Ok(None);
        }
        out.extend((0..open).map(|_| Op::new(b"Q", Vec::new())));

        // Words kept beside the drawing, for reading aloud and copying, may repeat what went.
        for &at in &touched {
            words::silence(&mut out[at], &[res], self.words);
        }

        let out = tidy(out, &touched);
        // A pattern that is only set would stay in the file without being seen.
        let new: BTreeMap<Vec<u8>, Paints> = added
            .iter()
            .filter(|(kind, ..)| *kind == Kind::XObject)
            .filter_map(|(_, name, val)| {
                Some((name.clone(), *self.paints.get(&val.as_ref_num()?)?))
            })
            .collect();
        let ink = drawn::Ink {
            mode: start.mode as i64,
            drawn: start.type3,
        };
        let painted = Colours::new(self.limits)
            .of(&out, res, ink, &new, depth)
            .map_err(|_| RedactError::Unreadable(vec![self.page]))?;
        let used = drawn::used_with(&out, &painted);
        let out = drawn::strip(out, &painted);
        let mut content = Vec::with_capacity(data.len());
        for op in &out {
            op.write(&mut content);
        }
        Ok(Some(Changed {
            content,
            draws: out.iter().any(Op::draws),
            used,
            added,
            paints: painted.inherited,
        }))
    }

    fn name(&mut self, taken: &Dict<'_>) -> Vec<u8> {
        loop {
            self.names += 1;
            let name = format!("WqR{}", self.names).into_bytes();
            if !taken.contains_key(&name) {
                return name;
            }
        }
    }

    /// The letters each text operator draws, in the order of the operators.
    fn runs(&self, ops: &[Op], res: &Resources<'a>, start: &State) -> Vec<Option<Vec<Letter>>> {
        let mut data = Vec::new();
        let mut texts = 0;
        for (value, name) in [
            (start.char_space, "Tc"),
            (start.word_space, "Tw"),
            (start.stretch, "Tz"),
            (start.leading, "TL"),
            (start.rise, "Ts"),
            (start.mode, "Tr"),
        ] {
            Op::new(name.as_bytes(), vec![PdfVal::Real(value)]).write(&mut data);
        }
        for op in ops {
            if op.shows_text() {
                texts += 1;
                data.extend_from_slice(b"/WqText BMC\n");
                op.write(&mut data);
                data.extend_from_slice(b"EMC\n");
            } else if matches!(
                op.name.as_slice(),
                b"q" | b"Q"
                    | b"cm"
                    | b"gs"
                    | b"BT"
                    | b"ET"
                    | b"Td"
                    | b"TD"
                    | b"Tm"
                    | b"T*"
                    | b"Tc"
                    | b"Tw"
                    | b"Tz"
                    | b"TL"
                    | b"Ts"
                    | b"Tr"
                    | b"Tf"
            ) {
                op.write(&mut data);
            }
        }
        if texts == 0 {
            return Vec::new();
        }
        let mut probe = Probe {
            areas: self.areas,
            runs: Vec::with_capacity(texts),
            on: false,
        };
        draw(self.xref, &data, res, start.ctm, &mut probe);
        probe.runs
    }

    /// Writes a text operator without the letters in an area.
    fn show(
        &mut self,
        op: Op,
        run: Option<Vec<Letter>>,
        state: &State,
        pen: &mut Pen,
        out: &mut Vec<Op>,
    ) -> Outcome<Shown> {
        let unreadable = RedactError::Unreadable(vec![self.page]);
        let strings: Vec<PdfVal> = match op.args.last() {
            Some(PdfVal::Array(items)) => items.clone(),
            Some(val) => vec![val.clone()],
            None => Vec::new(),
        };
        let bytes: usize = strings
            .iter()
            .map(|s| if let PdfVal::Str(s) = s { s.len() } else { 0 })
            .sum();
        let letters = run.unwrap_or_default();
        let next_line = matches!(op.name.as_slice(), b"'" | b"\"");
        let spaces = [(b"Tw", state.word_space), (b"Tc", state.char_space)]
            .map(|(name, value)| Op::new(name, vec![PdfVal::Real(value)]));
        if bytes == 0 {
            // It only goes to another place.
            if op.name == b"\"" {
                spaces.into_iter().for_each(|op| pen.set(op));
            }
            pen.go(if next_line {
                Op::new(b"T*", Vec::new())
            } else {
                op
            });
            return Ok(Shown::AsItWas);
        }
        let Some(first) = letters.first() else {
            // Nobody can say where these letters are.
            return Err(unreadable);
        };
        if state.unsure {
            return Err(unreadable);
        }
        // Every byte has to belong to a letter that was seen.
        let all: Vec<u8> = strings
            .iter()
            .filter_map(|s| {
                if let PdfVal::Str(s) = s {
                    Some(s.as_slice())
                } else {
                    None
                }
            })
            .flatten()
            .copied()
            .collect();
        let lengths = code_lengths(&all, &letters).ok_or(unreadable.clone())?;
        // What a frame hides was not seen by the person who marked the page.
        let window = self.window(state);
        let outside = |l: &Letter| !l.hit && !l.place.is_in(&[window]);
        let gone = |l: &Letter| l.hit || outside(l);
        let cuts = letters.iter().any(gone);
        if !cuts && !pen.own && !pen.follows(first.at, state) {
            pen.flush(out);
            out.push(op);
            return Ok(Shown::AsItWas);
        }
        // Lines from top to bottom, and letters that limit what is shown after them.
        if letters.iter().any(|l| l.vertical) || cuts && state.mode >= 4.0 {
            return Err(unreadable);
        }
        pen.take_over();
        if op.name == b"\"" {
            spaces.into_iter().for_each(|op| pen.set(op));
        }
        if !cuts {
            let items = strings
                .into_iter()
                .skip_while(|s| !matches!(s, PdfVal::Str(s) if !s.is_empty()))
                .collect();
            let piece = Piece {
                from: first.at,
                items,
            };
            return if pen.write(piece, state, out) {
                Ok(Shown::Moved)
            } else {
                Err(unreadable)
            };
        }

        self.removed.extend(state.fill_tile);
        self.removed.extend(state.stroke_tile);
        let mut piece: Option<Piece> = None;
        let mut next = letters.iter().zip(lengths);
        for part in strings {
            let PdfVal::Str(text) = part else {
                if let Some(piece) = &mut piece {
                    piece.items.push(part);
                }
                continue;
            };
            let mut at = 0;
            let mut joined = false;
            while at < text.len() {
                let (letter, len) = next.next().ok_or(unreadable.clone())?;
                let code = text.get(at..at + len).ok_or(unreadable.clone())?;
                at += len;
                if gone(letter) {
                    if letter.hit {
                        self.counts.letters += 1;
                    } else {
                        self.counts.outside += 1;
                    }
                    if piece.take().is_some_and(|p| !pen.write(p, state, out)) {
                        return Err(unreadable);
                    }
                    pen.took(letter.at, state);
                    joined = false;
                    continue;
                }
                let items = &mut piece
                    .get_or_insert_with(|| Piece {
                        from: letter.at,
                        items: Vec::new(),
                    })
                    .items;
                match items.last_mut() {
                    Some(PdfVal::Str(before)) if joined => before.extend_from_slice(code),
                    _ => items.push(PdfVal::Str(code.to_vec())),
                }
                joined = true;
            }
        }
        if piece.is_some_and(|p| !pen.write(p, state, out)) {
            return Err(unreadable);
        }
        Ok(Shown::Cut)
    }

    /// Writes a path without the parts in an area, and without what goes on beyond the page.
    fn paint(
        &mut self,
        path: Vec<Subpath>,
        clip: Option<Op>,
        paint: Op,
        state: &mut State,
        out: &mut Vec<Op>,
    ) -> Outcome<Shown> {
        let name = paint.name.as_slice();
        let strokes = matches!(name, b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*");
        let fills = !matches!(name, b"S" | b"s" | b"n");
        let paints = name != b"n";
        let scale = scale_of(state.ctm);
        let half = if strokes {
            state.line_width.abs() * scale / 2.0
        } else {
            0.0
        };
        let tiled = fills && state.fill_tile.is_some() || strokes && state.stroke_tile.is_some();
        let shown: Vec<BezPath> = path
            .iter()
            .map(|sub| state.ctm * sub.path.clone())
            .collect();
        let window = self.window(state);
        let judge = |path: &BezPath, half, fills, tiled| {
            verdict(path, self.areas, &window, half, fills, tiled)
        };
        if !paints && clip.is_none() {
            // It means nothing, but it is written there.
            if shown
                .iter()
                .all(|p| judge(p, 0.0, true, false) == Verdict::Keep)
            {
                out.extend(path.into_iter().flat_map(|s| s.ops));
                out.push(paint);
                return Ok(Shown::AsItWas);
            }
            out.push(cut());
            return Ok(Shown::Cut);
        }
        let verdicts: Vec<Verdict> = shown
            .iter()
            .map(|path| match paints {
                true => judge(path, half, fills, tiled),
                false => Verdict::Keep,
            })
            .collect();
        // What a clip shows through is taken out by itself, but its shape can be a word.
        let clips: Vec<Verdict> = shown
            .iter()
            .filter(|_| clip.is_some())
            .map(|path| judge(path, 0.0, true, false))
            .collect();
        let shape_goes = clips.contains(&Verdict::Inside);
        let kept = |v: &Verdict| matches!(v, Verdict::Keep | Verdict::Through);
        self.counts.through += verdicts.iter().filter(|v| **v == Verdict::Through).count();
        let removes = !verdicts.iter().all(kept);
        // Whole points, so that the edge looks as before.
        let page = Rect::new(
            self.visible.x0.floor(),
            self.visible.y0.floor(),
            self.visible.x1.ceil(),
            self.visible.y1.ceil(),
        );
        let beyond = |i: usize, by: f64| {
            exceeds(
                &shown[i].bounding_box().inflate(by, by),
                &page.inflate(1.0, 1.0),
            )
        };
        let turned = clips.iter().enumerate().any(|(i, v)| match v {
            Verdict::Keep | Verdict::Through => beyond(i, 0.0),
            Verdict::Outside | Verdict::Inside | Verdict::Crosses => true,
        });
        let trims = verdicts
            .iter()
            .enumerate()
            .any(|(i, v)| paints && kept(v) && beyond(i, half));
        if clip.is_some() {
            state.clip_marked |= shape_goes || clips.contains(&Verdict::Crosses);
            if let Some(all) = shown
                .iter()
                .map(Shape::bounding_box)
                .reduce(|a, b| a.union(b))
            {
                state.clip = Some(state.clip.map_or(all, |before| before.intersect(all)));
            }
        }
        if !removes && !turned && !trims {
            out.extend(path.into_iter().flat_map(|s| s.ops));
            out.extend(clip);
            out.push(paint);
            return Ok(Shown::AsItWas);
        }
        let unreadable = RedactError::Unreadable(vec![self.page]);
        if (turned || trims) && state.ctm.determinant().abs() < 1e-12 {
            return Err(unreadable);
        }
        if removes {
            self.removed.extend(state.fill_tile.filter(|_| fills));
            self.removed.extend(state.stroke_tile.filter(|_| strokes));
        }

        let same = |sub: &Subpath| -> Vec<Op> {
            let ops = sub.ops.iter();
            ops.map(|o| Op::new(&o.name, o.args.clone())).collect()
        };
        let mut clipped: Vec<Op> = Vec::new();
        let mut whole: Vec<Rect> = Vec::new();
        for (i, v) in clips.iter().enumerate() {
            match v {
                Verdict::Inside => {
                    // The area instead, once, however many letters there were.
                    let bounds = shown[i].bounding_box();
                    let area = self.areas.iter().find(|a| contains(a, &bounds));
                    whole.extend(area.filter(|a| !whole.contains(a)));
                }
                // Nothing that can be seen is shown through it.
                Verdict::Outside => {}
                Verdict::Crosses => {
                    let one = path.len() == 1 || clip.as_ref().is_some_and(|c| c.name == b"W");
                    let r = edge::as_rect(&shown[i]).filter(|_| one);
                    let r = r.ok_or(unreadable.clone())?;
                    let new = edge::frame(r, self.areas).intersect(page);
                    clipped.extend(outline(&new, state.ctm));
                }
                Verdict::Keep | Verdict::Through if beyond(i, 0.0) => {
                    let cut = edge::surface(&shown[i], &page);
                    clipped.extend(edge::ops(&cut, state.ctm, scale));
                }
                Verdict::Keep | Verdict::Through => clipped.extend(same(&path[i])),
            }
        }

        let reach = page.inflate(half * state.miter.max(1.5), half * state.miter.max(1.5));
        let closes = matches!(name, b"s" | b"b" | b"b*");
        let mut surfaces: Vec<Op> = Vec::new();
        let mut lines: Vec<Op> = Vec::new();
        for (i, v) in verdicts.iter().enumerate().filter(|_| paints) {
            match v {
                Verdict::Keep | Verdict::Through => {}
                Verdict::Inside => {
                    self.counts.drawings += 1;
                    continue;
                }
                Verdict::Crosses => {
                    self.counts.drawings += 1;
                    self.counts.whole_drawings += 1;
                    continue;
                }
                Verdict::Outside => {
                    self.counts.outside += 1;
                    continue;
                }
            }
            let far = beyond(i, half);
            if fills || !trims {
                surfaces.extend(if far {
                    edge::ops(&edge::surface(&shown[i], &page), state.ctm, scale)
                } else {
                    same(&path[i])
                });
            }
            if strokes && trims {
                if far && state.dashed {
                    return Err(unreadable);
                }
                if far {
                    let mut all = shown[i].clone();
                    if closes {
                        all.close_path();
                    }
                    for part in edge::line(&all, &reach) {
                        lines.extend(edge::ops(&part, state.ctm, scale));
                    }
                } else {
                    lines.extend(same(&path[i]));
                    if closes {
                        lines.push(Op::new(b"h", Vec::new()));
                    }
                }
            }
        }
        if surfaces.is_empty() && lines.is_empty() && paints {
            out.push(cut());
        }
        if !surfaces.is_empty() {
            out.extend(surfaces);
            // The line has to be cut in another way than the surface.
            out.push(match (trims && strokes, name) {
                (false, _) => paint,
                (true, b"B*" | b"b*") => Op::new(b"f*", Vec::new()),
                (true, _) => Op::new(b"f", Vec::new()),
            });
        }
        if !lines.is_empty() {
            out.extend(lines);
            out.push(Op::new(b"S", Vec::new()));
        }
        if let Some(clip) = clip {
            for area in whole {
                clipped.extend(outline(&area, state.drawn));
            }
            if clipped.is_empty() {
                // It hid everything, and still does.
                clipped.extend(outline(&Rect::ZERO, state.drawn));
            }
            out.extend(clipped);
            out.push(clip);
            out.push(Op::new(b"n", Vec::new()));
        }
        Ok(if removes || shape_goes {
            Shown::Cut
        } else {
            Shown::Moved
        })
    }

    /// Whether a surface that fills all that can be seen must go.
    fn shade(&mut self, op: &Op, res: &Resources<'a>, state: &State) -> bool {
        const ALL: Rect = Rect::new(-1e7, -1e7, 1e7, 1e7);
        let region = state.clip.unwrap_or(ALL);
        let number = op
            .called()
            .and_then(|name| res.shadings.get_ref(name))
            .map(|r| r.obj_number);
        if !shows(&region, &self.visible) {
            self.counts.outside += 1;
            self.removed.extend(number);
            return true;
        }
        if !self.areas.iter().any(|a| overlap(&region, a)) {
            return false;
        }
        let drawn = op.called().is_some_and(|name| {
            res.shadings.contains_key(name) && !is_plain(res.shadings.get::<Object<'a>>(name))
        });
        let inside = self.areas.iter().any(|a| contains(a, &region));
        if !(inside || drawn || state.clip_marked) {
            self.counts.through += 1;
            return false;
        }
        self.counts.drawings += 1;
        self.counts.whole_drawings += usize::from(!inside);
        self.removed.extend(number);
        true
    }

    /// The part of the page where something drawn now can be seen.
    fn window(&self, state: &State) -> Rect {
        state
            .clip
            .map_or(self.visible, |c| c.intersect(self.visible))
    }

    fn form(
        &mut self,
        object: &Stream<'a>,
        outer: &Resources<'a>,
        state: &State,
        depth: usize,
        mask: bool,
    ) -> Outcome<Picture> {
        let data =
            drawing(object, self.limits).map_err(|_| RedactError::Unreadable(vec![self.page]))?;
        let own = object
            .dict()
            .get::<Dict<'a>>(b"Resources")
            .map(Resources::new);
        let res = own.as_ref().unwrap_or(outer);
        let mut inner = state.clone();
        if let Some(m) = object.dict().get::<[f64; 6]>(b"Matrix") {
            inner.ctm *= Affine::new(m);
            inner.drawn *= Affine::new(m);
        }
        // Its box is a frame that limits what is shown.
        let frame = object.dict().get::<[f64; 4]>(b"BBox").map(|b| {
            let path = Rect::from_points((b[0], b[1]), (b[2], b[3])).to_path(0.1);
            inner.ctm * path
        });
        if let Some(frame) = &frame {
            let r = frame.bounding_box();
            inner.clip = Some(inner.clip.map_or(r, |before| before.intersect(r)));
        }
        let through = self.counts.through;
        let changed = match self.erase(&data, res, &inner, depth + 1) {
            // Text that cannot be read does not matter in a drawing somewhere else.
            Err(RedactError::Unreadable(_)) if !self.reaches(object, inner.ctm) => None,
            other => other?,
        };
        // A surface that goes on under a mark must not show where the frame ends there.
        let mut moved = None;
        let ends = |f: &&BezPath| {
            self.counts.through != through
                && verdict(f, self.areas, &self.visible, 0.0, true, false) == Verdict::Crosses
        };
        if let Some(frame) = frame.as_ref().filter(ends) {
            let r = edge::as_rect(frame).ok_or(RedactError::Unreadable(vec![self.page]))?;
            let new = edge::frame(r, self.areas);
            if new != r {
                moved = Some(inner.ctm.inverse().transform_rect_bbox(new));
            }
        }
        let resources = match &changed {
            Some(changed) => self.resources(res, changed)?,
            None if moved.is_none() => return Ok(Picture::Keep),
            None => whole(res, self.limits)?,
        };
        let changed = match changed {
            Some(changed) => changed,
            None => Changed {
                content: balanced(&data, self.limits)?,
                draws: true,
                used: Used::new(),
                added: Vec::new(),
                // Nobody looked, so both.
                paints: (true, true),
            },
        };
        // An empty mask still hides everything, but an empty drawing is nothing.
        if !changed.draws && !mask {
            return Ok(Picture::Remove);
        }
        *self.written = self.written.saturating_add(changed.content.len());
        if *self.written > self.limits.max_total_decompressed_bytes {
            return Err(Error::BudgetExceeded("too many drawings".into()).into());
        }
        let mut dict = convert_dict_preserving_refs(
            object.dict(),
            self.limits.max_depth,
            &[
                b"Length",
                b"Filter",
                b"DecodeParms",
                b"Resources",
                b"PieceInfo",
                b"Metadata",
                b"StructParent",
                b"StructParents",
            ],
        )?;
        dict.dict_set(b"Resources", resources);
        if let Some(b) = moved {
            dict.dict_set(b"BBox", PdfVal::rect(b.x0, b.y0, b.x1, b.y1));
        }
        let id = self
            .builder
            .try_add_object(packed(dict, changed.content, self.limits))?;
        self.paints.insert(id, changed.paints);
        self.removed.insert(object.obj_id().obj_number);
        Ok(Picture::Replace(id))
    }

    /// Whether a drawing can have something in an area, or beyond the page.
    fn reaches(&self, form: &Stream<'_>, ctm: Affine) -> bool {
        form.dict().get::<[f64; 4]>(b"BBox").is_none_or(|b| {
            let shown = ctm.transform_rect_bbox(Rect::from_points((b[0], b[1]), (b[2], b[3])));
            exceeds(&shown, &self.visible.inflate(1.0, 1.0))
                || self.areas.iter().any(|a| overlap(&shown, a))
        })
    }

    /// Follows a graphics state. Its mask is drawn too: a copy comes back when that had something
    /// in an area.
    fn graphics_state(
        &mut self,
        name: &[u8],
        res: &Resources<'a>,
        state: &mut State,
        depth: usize,
    ) -> Outcome<Option<PdfVal>> {
        let Some(dict) = res.ext_g_states.get::<Dict<'a>>(name) else {
            return Ok(None);
        };
        if let Some(w) = dict.get::<f64>(b"LW") {
            state.line_width = w;
        }
        if let Some(size) = dict
            .get::<Array<'_>>(b"Font")
            .and_then(|a| a.iter::<f64>().last())
        {
            state.size = size;
            let font = dict
                .get::<Array<'a>>(b"Font")
                .and_then(|a| a.iter::<Dict<'a>>().next());
            state.type3 = font.as_ref().is_some_and(is_type3);
            state.unsure = !font.is_some_and(|f| self.fonts.sure(&f, self.limits));
        }
        if let Some(m) = dict.get::<f64>(b"ML") {
            state.miter = m;
        }
        if let Some(dash) = dict.get::<Array<'a>>(b"D") {
            let lengths = dash.iter::<Array<'a>>().next();
            state.dashed = lengths.is_some_and(|l| l.iter::<f64>().next().is_some());
        }
        let Some(mask) = dict.get::<Dict<'a>>(b"SMask") else {
            return Ok(None);
        };
        let Some(group) = mask.get::<Stream<'a>>(b"G") else {
            return Ok(None);
        };
        let fresh = State {
            ctm: state.ctm,
            drawn: state.drawn,
            ..State::default()
        };
        let Picture::Replace(id) = self.form(&group, res, &fresh, depth, true)? else {
            return Ok(None);
        };
        let mut new_mask = convert_dict_preserving_refs(&mask, self.limits.max_depth, &[])?;
        new_mask.dict_set(b"G", PdfVal::obj_ref(id));
        let mut new = convert_dict_preserving_refs(&dict, self.limits.max_depth, &[])?;
        new.dict_set(b"SMask", new_mask);
        Ok(Some(new))
    }

    fn inline_picture(
        &mut self,
        one: &[u8],
        res: &Resources<'a>,
        state: &State,
    ) -> Outcome<Picture> {
        self.blank(one, res, state, false)
    }

    fn picture(
        &mut self,
        object: &Stream<'a>,
        id: Option<u32>,
        one: &[u8],
        res: &Resources<'a>,
        state: &State,
    ) -> Outcome<Picture> {
        if id.is_some_and(|id| self.refused.contains(&id)) {
            let r = state.ctm.transform_rect_bbox(Rect::new(0.0, 0.0, 1.0, 1.0));
            if !shows(&r, &self.window(state)) {
                self.counts.outside += 1;
                return Ok(Picture::Remove);
            }
            let marked = self.areas.iter().any(|a| overlap(&r, a));
            if !marked && !exceeds(&r, &self.visible) {
                return Ok(Picture::Keep);
            }
            self.counts.pictures += 1;
            self.counts.whole_pictures += 1;
            return Ok(Picture::Remove);
        }
        let photo = object
            .dict()
            .get::<Name<'_>>(b"Filter")
            .is_some_and(|f| &*f == b"DCTDecode");
        self.blank(one, res, state, photo)
    }

    /// Blackens the parts of a picture that are in an area, and those that nobody can see.
    fn blank(
        &mut self,
        one: &[u8],
        res: &Resources<'a>,
        state: &State,
        photo: bool,
    ) -> Outcome<Picture> {
        let unit = Rect::new(0.0, 0.0, 1.0, 1.0);
        let shown = state.ctm.transform_rect_bbox(unit);
        if !shows(&shown, &self.window(state)) {
            self.counts.outside += 1;
            return Ok(Picture::Remove);
        }
        let areas: Vec<Rect> = self
            .areas
            .iter()
            .filter(|a| overlap(&shown, a))
            .copied()
            .collect();
        // What a frame hides of a marked picture was not seen by the person who marked it.
        let frame = state.clip.filter(|_| !areas.is_empty());
        let window = frame.map_or(self.visible, |c| c.intersect(self.visible));
        let hides = exceeds(&shown, &window);
        if areas.is_empty() && !hides {
            return Ok(Picture::Keep);
        }
        let flat = state.ctm.determinant().abs() < 1e-9;
        let seen = shown.intersect(window);
        if flat || areas.iter().any(|a| contains(a, &seen)) {
            self.counts.pictures += 1;
            return Ok(Picture::Remove);
        }
        let mut found = Pixels {
            most: self.limits.max_image_pixels as u64,
            image: None,
        };
        draw(self.xref, one, res, state.ctm, &mut found);
        let Some(mut image) = found.image else {
            // It cannot be opened, so only all of it can go.
            self.counts.pictures += 1;
            self.counts.whole_pictures += 1;
            return Ok(Picture::Remove);
        };
        let hidden = if hides {
            image.hide(state.ctm, &window)
        } else {
            0
        };
        let blanked = image.blank(state.ctm, &areas);
        if blanked == 0 && hidden == 0 {
            return Ok(Picture::Keep);
        }
        if blanked > 0 {
            self.counts.pictures += 1;
        } else {
            self.counts.outside += 1;
        }
        if blanked == image.width as usize * image.height as usize {
            return Ok(Picture::Remove);
        }
        let paints = (image.stencil, false);
        let id = image.store(photo, self.builder, self.limits)?;
        self.paints.insert(id, paints);
        Ok(Picture::Replace(id))
    }

    /// The resources of a changed stream, without what it no longer uses.
    pub(super) fn resources(&mut self, res: &Resources<'a>, changed: &Changed) -> Result<PdfVal> {
        let mut used = changed.used.clone();
        reach(&mut used, res, self.limits)?;
        let mut out = Vec::new();
        for (key, dict, kind) in tables(res) {
            let mut table = convert_dict_preserving_refs(dict, self.limits.max_depth, &[])?;
            if let Some(entries) = table.dict_entries_mut() {
                entries.retain(|(name, val)| {
                    let stays = kind.keeps(name, &used);
                    if !stays {
                        self.unused.extend(val.as_ref_num());
                    }
                    stays
                });
                for (_, name, val) in changed.added.iter().filter(|a| a.0 == kind) {
                    if used.contains(&(kind, name.clone())) {
                        entries.push((name.clone(), val.clone()));
                    }
                }
            }
            if table.dict_entries().is_some_and(|e| !e.is_empty()) {
                out.push((key.to_vec(), table));
            }
        }
        Ok(PdfVal::Dict(out))
    }
}

impl Kind {
    pub(super) fn keeps(self, name: &[u8], used: &Used) -> bool {
        // These stand for the plain colours without being named.
        let plain = self == Self::Color && name.starts_with(b"Default");
        plain || used.contains(&(self, name.to_vec()))
    }
}

pub(super) type Table<'r, 'a> = (&'static [u8], &'r Dict<'a>, Kind);

pub(super) fn tables<'r, 'a>(res: &'r Resources<'a>) -> [Table<'r, 'a>; 7] {
    [
        (b"ExtGState", &res.ext_g_states, Kind::State),
        (b"Font", &res.fonts, Kind::Font),
        (b"Properties", &res.properties, Kind::Properties),
        (b"ColorSpace", &res.color_spaces, Kind::Color),
        (b"XObject", &res.x_objects, Kind::XObject),
        (b"Pattern", &res.patterns, Kind::Pattern),
        (b"Shading", &res.shadings, Kind::Shading),
    ]
}

/// The lists of everything in a file that has its own, except the pages.
pub(super) fn lists_of(doc: &Document) -> Vec<Resources<'_>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for object in doc.raw_pdf().objects() {
        let list = match &object {
            Object::Stream(s) => s.dict().get::<Dict<'_>>(b"Resources"),
            Object::Dict(d) if !is_page(d) => d.get::<Dict<'_>>(b"Resources"),
            _ => None,
        };
        let new = |l: &Dict<'_>| l.obj_id().is_none_or(|id| seen.insert(id));
        out.extend(list.filter(new).map(Resources::new));
    }
    out
}

fn is_page(dict: &Dict<'_>) -> bool {
    matches!(
        dict.get::<Name<'_>>(b"Type").as_deref(),
        Some(b"Page" | b"Pages")
    )
}

pub(super) fn use_of(op: &Op) -> Option<(Kind, Vec<u8>)> {
    let kind = match op.name.as_slice() {
        b"Do" => Kind::XObject,
        b"gs" => Kind::State,
        b"BDC" | b"DP" => Kind::Properties,
        b"cs" | b"CS" => Kind::Color,
        b"scn" | b"SCN" => Kind::Pattern,
        b"sh" => Kind::Shading,
        b"Tf" => match op.args.first() {
            Some(PdfVal::Name(name)) => return Some((Kind::Font, name.clone())),
            _ => return None,
        },
        b"BI" => {
            let dict = op.args.first()?;
            let color = dict.dict_get(b"CS").or(dict.dict_get(b"ColorSpace"));
            return match color {
                Some(PdfVal::Name(name)) => Some((Kind::Color, name.clone())),
                // A list of colours that are numbers in another space.
                Some(PdfVal::Array(items)) => match items.get(1) {
                    Some(PdfVal::Name(name)) => Some((Kind::Color, name.clone())),
                    _ => None,
                },
                _ => None,
            };
        }
        _ => return None,
    };
    Some((kind, op.called()?.to_vec()))
}

/// Adds what the used drawings use themselves. One without lists of its own uses those around it.
pub(super) fn reach(used: &mut Used, res: &Resources<'_>, limits: Limits) -> Result<()> {
    let mut todo: Vec<_> = used.iter().cloned().collect();
    while let Some((kind, name)) = todo.pop() {
        let mut inner: Vec<Stream<'_>> = Vec::new();
        match kind {
            Kind::XObject => inner.extend(res.x_objects.get::<Stream<'_>>(&name).filter(|s| {
                s.dict().get::<Name<'_>>(b"Subtype").as_deref() == Some(b"Form".as_slice())
            })),
            Kind::Pattern => inner.extend(res.patterns.get::<Stream<'_>>(&name)),
            Kind::State => inner.extend(
                res.ext_g_states
                    .get::<Dict<'_>>(&name)
                    .and_then(|d| d.get::<Dict<'_>>(b"SMask"))
                    .and_then(|d| d.get::<Stream<'_>>(b"G")),
            ),
            Kind::Font => {
                let font = res.fonts.get::<Dict<'_>>(&name);
                let font = font.filter(|f| !f.contains_key(b"Resources"));
                if let Some(letters) = font.and_then(|f| f.get::<Dict<'_>>(b"CharProcs")) {
                    inner.extend(letters.keys().filter_map(|k| letters.get::<Stream<'_>>(&k)));
                }
            }
            Kind::Properties | Kind::Color | Kind::Shading => {}
        }
        for stream in inner {
            if stream.dict().contains_key(b"Resources") {
                continue;
            }
            let data = crate::preflight::drawing_data(&stream, limits)
                .ok_or_else(|| Error::InvalidPdf("a drawing cannot be read".into()))?;
            for one in drawn::used(&parse(&data, limits)?, res, limits)? {
                if used.insert(one.clone()) {
                    todo.push(one);
                }
            }
        }
    }
    Ok(())
}

/// A stream, compressed unless that would look like an attack to a careful reader.
pub(super) fn packed(mut dict: PdfVal, data: Vec<u8>, limits: Limits) -> PdfVal {
    let small = miniz_oxide::deflate::compress_to_vec_zlib(&data, 6);
    let entries = dict
        .dict_entries_mut()
        .map(std::mem::take)
        .unwrap_or_default();
    let mut stream = PdfVal::Stream {
        dict: entries,
        data: Vec::new(),
    };
    let fits = data.len() <= crate::preflight::expansion_limit(small.len(), limits);
    if fits {
        stream.dict_set(b"Filter", PdfVal::name(b"FlateDecode"));
    }
    if let PdfVal::Stream { data: slot, .. } = &mut stream {
        *slot = if fits { small } else { data };
    }
    stream
}

/// Follows what other operators change.
fn follow(state: &mut State, op: &Op, res: &Resources<'_>) {
    match op.name.as_slice() {
        b"w" => state.line_width = op.number(0),
        b"M" => state.miter = op.number(0),
        b"d" => {
            state.dashed = matches!(op.args.first(), Some(PdfVal::Array(a)) if !a.is_empty());
        }
        b"Tc" => state.char_space = op.number(0),
        b"Tw" => state.word_space = op.number(0),
        b"Tz" => state.stretch = op.number(0),
        b"TL" => state.leading = op.number(0),
        b"TD" => state.leading = -op.number(1),
        b"Ts" => state.rise = op.number(0),
        b"Tr" => state.mode = op.number(0),
        b"Tf" => state.size = op.number(1),
        b"g" | b"rg" | b"k" | b"cs" | b"sc" => state.fill_tile = None,
        b"G" | b"RG" | b"K" | b"CS" | b"SC" => state.stroke_tile = None,
        b"scn" => state.fill_tile = tile(op, res),
        b"SCN" => state.stroke_tile = tile(op, res),
        _ => {}
    }
}

fn is_type3(font: &Dict<'_>) -> bool {
    font.contains_key(b"CharProcs")
}

/// The number of a pattern that can draw anything, or 0 when it has none.
fn tile(op: &Op, res: &Resources<'_>) -> Option<u32> {
    let name = op.called()?;
    let plain = match res.patterns.get::<Object<'_>>(name) {
        Some(Object::Dict(d)) => is_plain(d.get::<Object<'_>>(b"Shading")),
        Some(_) => false,
        // Nothing is painted with a name that nobody knows.
        None => !res.patterns.contains_key(name),
    };
    (!plain).then(|| res.patterns.get_ref(name).map_or(0, |r| r.obj_number))
}

/// Whether a shading only goes from one colour to another along a line or a circle. Others give
/// their colours point by point.
fn is_plain(shading: Option<Object<'_>>) -> bool {
    matches!(shading, Some(Object::Dict(d))
        if matches!(d.get::<i32>(b"ShadingType"), Some(2 | 3)))
}

/// All that a drawing without lists of its own can use from those around it.
pub(super) fn whole(res: &Resources<'_>, limits: Limits) -> Result<PdfVal> {
    let mut out = Vec::new();
    for (key, dict, _) in tables(res) {
        out.push((
            key.to_vec(),
            convert_dict_preserving_refs(dict, limits.max_depth, &[])?,
        ));
    }
    Ok(PdfVal::Dict(out))
}

fn scale_of(m: Affine) -> f64 {
    let [a, b, c, d, ..] = m.as_coeffs();
    a.hypot(b).max(c.hypot(d))
}

/// A part of the page as a path in the space of `m`.
fn outline(area: &Rect, m: Affine) -> Vec<Op> {
    let corners = [
        (area.x0, area.y0),
        (area.x1, area.y0),
        (area.x1, area.y1),
        (area.x0, area.y1),
    ];
    let scale = scale_of(m);
    let mut ops = Vec::new();
    for (i, corner) in corners.into_iter().enumerate() {
        let p = m.inverse() * Point::from(corner);
        // Nothing is shown through a flat one.
        let p = if p.is_finite() { p } else { Point::ZERO };
        ops.push(Op::new(
            if i == 0 { b"m" } else { b"l" },
            vec![
                PdfVal::Real(short(p.x, scale)),
                PdfVal::Real(short(p.y, scale)),
            ],
        ));
    }
    ops.push(Op::new(b"h", Vec::new()));
    ops
}

fn extend(path: &mut Vec<Subpath>, op: Op) {
    let begins = matches!(op.name.as_slice(), b"m" | b"re");
    if begins || path.is_empty() {
        path.push(Subpath {
            ops: Vec::new(),
            path: BezPath::new(),
        });
    }
    let Some(sub) = path.last_mut() else { return };
    let at = |i: usize| Point::new(op.number(i), op.number(i + 1));
    let shape = &mut sub.path;
    let last = shape.current_position();
    match op.name.as_slice() {
        b"re" => {
            let (x, y, w, h) = (op.number(0), op.number(1), op.number(2), op.number(3));
            shape.move_to((x, y));
            shape.line_to((x + w, y));
            shape.line_to((x + w, y + h));
            shape.line_to((x, y + h));
            shape.close_path();
        }
        b"m" => shape.move_to(at(0)),
        _ if last.is_none() => shape.move_to(at(op.args.len().saturating_sub(2))),
        b"l" => shape.line_to(at(0)),
        b"c" => shape.curve_to(at(0), at(2), at(4)),
        b"v" => shape.curve_to(last.unwrap_or_default(), at(0), at(2)),
        b"y" => shape.curve_to(at(0), at(2), at(2)),
        _ => shape.close_path(),
    }
    sub.ops.push(op);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// It is somewhere else.
    Keep,
    /// It runs through an area from one side to another, as a plain edge or an even surface, so
    /// that what is beside the area shows all of it.
    Through,
    Inside,
    /// It ends in an area, or its outline draws something there.
    Crosses,
    /// Not in the part of the page that is shown.
    Outside,
}

fn verdict(
    path: &BezPath,
    areas: &[Rect],
    visible: &Rect,
    half: f64,
    fills: bool,
    tiled: bool,
) -> Verdict {
    let mut path = path.clone();
    if fills && !path.elements().is_empty() {
        path.close_path();
    }
    if path.segments().next().is_none() {
        return Verdict::Keep;
    }
    let bounds = path.bounding_box().inflate(half, half);
    if !shows(&bounds, visible) {
        return Verdict::Outside;
    }
    if areas.iter().any(|a| contains(a, &bounds)) {
        return Verdict::Inside;
    }
    let mut verdict = Verdict::Keep;
    for area in areas.iter().filter(|a| overlap(&bounds, a)) {
        let a = area.inflate(half, half);
        // An end on the very edge does not tell anything.
        let near = 0.3f64.min(a.width() / 4.0).min(a.height() / 4.0);
        let core = a.inflate(-near, -near);
        let crosses = tiled
            || path.segments().any(|seg| match seg {
                PathSeg::Line(l) => {
                    let plain = (l.p0.x - l.p1.x).abs() < 0.01 || (l.p0.y - l.p1.y).abs() < 0.01;
                    !plain && line_crosses(l.p0, l.p1, &a)
                        || core.contains(l.p0)
                        || core.contains(l.p1)
                }
                curve => {
                    const STEPS: u32 = 24;
                    let point = |i: u32| curve.eval(f64::from(i) / f64::from(STEPS));
                    (0..STEPS).any(|i| line_crosses(point(i), point(i + 1), &a))
                }
            });
        if crosses {
            return Verdict::Crosses;
        }
        verdict = Verdict::Through;
    }
    verdict
}

fn line_crosses(p: Point, q: Point, r: &Rect) -> bool {
    let (mut from, mut to) = (0.0f64, 1.0f64);
    let d = q - p;
    for (delta, low, high) in [(d.x, r.x0 - p.x, r.x1 - p.x), (d.y, r.y0 - p.y, r.y1 - p.y)] {
        if delta.abs() < 1e-9 {
            if low > 0.0 || high < 0.0 {
                return false;
            }
            continue;
        }
        let (a, b) = (low / delta, high / delta);
        from = from.max(a.min(b));
        to = to.min(a.max(b));
    }
    from <= to
}

/// Whether some of it is not in `window`.
fn exceeds(r: &Rect, window: &Rect) -> bool {
    const NEAR: f64 = 0.01;
    r.x0 < window.x0 - NEAR
        || r.y0 < window.y0 - NEAR
        || r.x1 > window.x1 + NEAR
        || r.y1 > window.y1 + NEAR
}

fn contains(area: &Rect, r: &Rect) -> bool {
    const NEAR: f64 = 0.5;
    r.x0 >= area.x0 - NEAR
        && r.y0 >= area.y0 - NEAR
        && r.x1 <= area.x1 + NEAR
        && r.y1 <= area.y1 + NEAR
}

/// Touching edges do not count: letters often reach a hair into the line beside them.
pub(super) fn overlap(r: &Rect, area: &Rect) -> bool {
    let reach = |low: f64, high: f64, from: f64, to: f64| {
        high.min(to) - low.max(from) >= (0.25 * (high - low)).min(0.3)
    };
    reach(r.x0, r.x1, area.x0, area.x1) && reach(r.y0, r.y1, area.y0, area.y1)
}

/// Whether some of it can be seen in `window`, which can be as thin as a line.
fn shows(r: &Rect, window: &Rect) -> bool {
    let reach = |low: f64, high: f64, from: f64, to: f64| {
        high.min(to) - low.max(from) >= (0.25 * (high - low)).min(0.3).min(0.5 * (to - from))
    };
    reach(r.x0, r.x1, window.x0, window.x1) && reach(r.y0, r.y1, window.y0, window.y1)
}

/// How many bytes each letter's code has.
fn code_lengths(bytes: &[u8], letters: &[Letter]) -> Option<Vec<usize>> {
    let value = |code: &[u8]| code.iter().fold(0u32, |v, b| v << 8 | u32::from(*b));
    for len in 1..=4 {
        if letters.len() * len == bytes.len()
            && bytes
                .chunks(len)
                .zip(letters)
                .all(|(c, l)| value(c) == l.code)
        {
            return Some(vec![len; letters.len()]);
        }
    }
    let mut at = 0;
    let mut out = Vec::with_capacity(letters.len());
    for letter in letters {
        let len = (1..=4).find(|len| {
            bytes
                .get(at..at + len)
                .is_some_and(|c| value(c) == letter.code)
        })?;
        at += len;
        out.push(len);
    }
    (at == bytes.len()).then_some(out)
}

pub(super) fn string_of(text: BfString) -> String {
    match text {
        BfString::Char(c) => c.to_string(),
        BfString::String(s) => s,
    }
}

struct Letter {
    code: u32,
    /// Where it is for the text, before the page is placed.
    at: Point,
    vertical: bool,
    hit: bool,
    place: Place,
}

/// Runs a content stream through the interpreter.
fn draw<'a>(
    xref: &'a XRef,
    data: &[u8],
    res: &Resources<'a>,
    ctm: Affine,
    device: &mut impl Device<'a>,
) {
    let far = 1e7;
    let mut context = Context::new(
        ctm,
        Rect::new(-far, -far, far, far),
        &InterpreterCache::new(),
        xref,
        InterpreterSettings::default(),
    );
    interpret(TypedIter::new(data), res, &mut context, device);
}

pub(super) fn width_of(glyph: &Glyph<'_>) -> f32 {
    match glyph {
        Glyph::Outline(g) => g.advance_width(),
        Glyph::Type3(g) => g.advance_width(),
    }
    .filter(|w| w.is_finite())
    .unwrap_or(0.0)
}

/// Where something draws, without looking at what hides it.
#[derive(Default)]
pub(super) struct Ink(pub(super) Option<Rect>);

impl Ink {
    fn add(&mut self, r: Rect) {
        if r.is_finite() {
            self.0 = Some(self.0.map_or(r, |all| all.union(r)));
        }
    }

    /// Two letters of a font that the file draws by itself can use each other.
    fn letter<'a>(&mut self, glyph: &PositionedGlyph<'a>, page: Affine, paint: &Paint<'a>) {
        match &**glyph {
            Glyph::Type3(g) => g.interpret(self, page, glyph.transform(), paint),
            Glyph::Outline(g) => {
                let ink = page * glyph.transform() * g.outline();
                if ink.segments().next().is_some() {
                    self.add(ink.bounding_box());
                }
            }
        }
    }
}

impl<'a> Device<'a> for Ink {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, mode: &DrawMode) {
        if path.segments().next().is_none() {
            return;
        }
        let half = match mode {
            DrawMode::Stroke(s) | DrawMode::FillAndStroke(_, s) => {
                f64::from(s.line_width.abs()) * scale_of(props.transform)
            }
            _ => 0.0,
        };
        let r = (props.transform * path.clone()).bounding_box();
        self.add(r.inflate(half, half));
    }
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        for glyph in run.glyphs() {
            self.letter(glyph, props.transform, &props.paint);
        }
    }
    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        let (w, h) = (f64::from(image.width()), f64::from(image.height()));
        self.add(
            props
                .transform
                .transform_rect_bbox(Rect::new(0.0, 0.0, w, h)),
        );
    }
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

/// Where a letter is on the page.
pub(super) struct Place {
    pub(super) ink: Option<Rect>,
    /// For a letter without ink.
    pub(super) cell: Rect,
}

impl Place {
    fn is_in(&self, areas: &[Rect]) -> bool {
        let within = |r: &Rect| {
            let mut areas = areas.iter().filter(|a| a.area() > 0.0);
            areas.any(|a| shows(r, a))
        };
        self.ink.as_ref().is_some_and(within) || within(&self.cell)
    }

    /// Some of its ink, or of its place, is in an area.
    pub(super) fn is_hit(&self, areas: &[Rect]) -> bool {
        let within = |r: &Rect| areas.iter().any(|a| overlap(r, a));
        self.ink.as_ref().is_some_and(within) || within(&self.cell)
    }
}

pub(super) fn place_of<'a>(glyph: &PositionedGlyph<'a>, page: Affine, paint: &Paint<'a>) -> Place {
    let mut ink = Ink::default();
    ink.letter(glyph, page, paint);
    let width = f64::from(width_of(glyph));
    let cell = match (&**glyph, ink.0) {
        // Drawn by the file itself, and nobody can say what.
        (Glyph::Type3(_), None) => Rect::new(0.0, -200.0, width, 900.0),
        _ => Rect::new(width * 0.2, 50.0, width * 0.8, 550.0),
    };
    Place {
        ink: ink.0,
        cell: (page * glyph.transform()).transform_rect_bbox(cell),
    }
}

struct Probe<'p> {
    areas: &'p [Rect],
    runs: Vec<Option<Vec<Letter>>>,
    on: bool,
}

impl<'a> Device<'a> for Probe<'_> {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        let areas = self.areas;
        let vertical = run.writing_mode() != Default::default();
        // Filled and outlined text comes twice.
        if let Some(slot @ None) = self.runs.last_mut().filter(|_| self.on) {
            *slot = Some(
                run.glyphs()
                    .iter()
                    .map(|g| {
                        let place = place_of(g, props.transform, &props.paint);
                        Letter {
                            code: g.char_code(),
                            at: g.transform() * Point::ZERO,
                            vertical,
                            hit: place.is_hit(areas),
                            place,
                        }
                    })
                    .collect(),
            );
        }
    }
    fn begin_marked_content(&mut self, _: &[u8], _: Option<&Dict<'_>>) {
        self.runs.push(None);
        self.on = true;
    }
    fn end_marked_content(&mut self) {
        self.on = false;
    }
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

/// A letter that a page draws.
pub(super) struct Drawn {
    pub(super) text: Option<String>,
    pub(super) at: Point,
    pub(super) size: f64,
    /// Its shape, 1000 units high.
    pub(super) ink: Rect,
    /// It must go.
    pub(super) gone: bool,
}

/// Every letter a page draws.
pub(super) struct Seen<'p> {
    pub(super) areas: &'p [Rect],
    pub(super) visible: Rect,
    /// What the frames around the current place leave, from the outermost, when something is
    /// marked.
    pub(super) frames: Vec<Rect>,
    pub(super) letters: Vec<Drawn>,
    /// How many may be noted.
    pub(super) most: usize,
    /// There were more.
    pub(super) full: bool,
}

impl<'a> Device<'a> for Seen<'_> {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        for glyph in run.glyphs() {
            self.full |= self.letters.len() >= self.most;
            if self.full {
                return;
            }
            let place = props.transform * glyph.transform();
            let [.., c, d, _, _] = place.as_coeffs();
            let on = place_of(glyph, props.transform, &props.paint);
            let window = self.frames.last().copied().unwrap_or(self.visible);
            let (text, ink) = match &**glyph {
                Glyph::Outline(g) => (g.as_unicode(), g.outline().bounding_box()),
                Glyph::Type3(g) => (g.as_unicode(), Rect::ZERO),
            };
            self.letters.push(Drawn {
                text: text.map(string_of),
                at: place * Point::ZERO,
                size: c.hypot(d) * 1000.0,
                ink,
                gone: on.is_hit(self.areas) || !on.is_in(&[window]),
            });
        }
    }
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, clip: &ClipPath) {
        if !self.areas.is_empty() {
            let before = self.frames.last().copied().unwrap_or(self.visible);
            self.frames.push(before.intersect(clip.path.bounding_box()));
        }
    }
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {
        self.frames.pop();
    }
    fn pop_transparency_group(&mut self) {}
}

pub(super) fn look<'a>(xref: &'a XRef, data: &[u8], res: &Resources<'a>, seen: &mut Seen<'_>) {
    draw(xref, data, res, Affine::IDENTITY, seen);
}

/// An opened picture.
struct Raster {
    width: u32,
    height: u32,
    /// One value for each pixel, or three.
    pixels: Vec<u8>,
    gray: bool,
    /// How much of it is seen. It can be finer or coarser than the picture.
    alpha: Option<Box<Raster>>,
    /// A stencil: what is not black lets the current colour through.
    stencil: bool,
}

struct Pixels {
    most: u64,
    image: Option<Raster>,
}

impl<'a> Device<'a> for Pixels {
    fn draw_image(&mut self, image: Image<'a, '_>, _: ImageDrawProps<'a>) {
        if u64::from(image.width()) * u64::from(image.height()) > self.most {
            return;
        }
        let (slot, most) = (&mut self.image, self.most);
        match &image {
            Image::Stencil(s) => s.with_stencil(|luma, _| *slot = Raster::gray(luma, true), None),
            Image::Raster(r) => r.with_rgba(
                |data, alpha| {
                    let mut new = match data {
                        ImageData::Luma(luma) => Raster::gray(luma, false),
                        ImageData::Rgb(rgb) => Some(Raster {
                            width: rgb.width,
                            height: rgb.height,
                            pixels: rgb.data,
                            gray: false,
                            alpha: None,
                            stencil: false,
                        }),
                    };
                    if let (Some(new), Some(alpha)) = (&mut new, alpha) {
                        let count = u64::from(alpha.width) * u64::from(alpha.height);
                        if count > most {
                            *slot = None;
                            return;
                        }
                        new.alpha = Raster::gray(alpha, false).map(Box::new);
                    }
                    *slot = new.filter(Raster::whole);
                },
                None,
            ),
        }
    }
    fn draw_glyph_run(&mut self, _: &GlyphRun<'_, 'a>, _: DrawProps<'a>, _: &DrawMode) {}
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

impl Raster {
    fn gray(luma: LumaData, stencil: bool) -> Option<Self> {
        Some(Self {
            width: luma.width,
            height: luma.height,
            pixels: luma.data,
            gray: true,
            alpha: None,
            stencil,
        })
        .filter(Self::whole)
    }

    fn whole(&self) -> bool {
        let count = self.width as usize * self.height as usize;
        count > 0 && self.pixels.len() == count * if self.gray { 1 } else { 3 }
    }

    /// Blackens the pixels in the areas and says how many are black for that reason.
    fn blank(&mut self, ctm: Affine, areas: &[Rect]) -> usize {
        self.blacken(ctm, areas, 0, |cell, area| {
            cell.x1 > area.x0 && cell.x0 < area.x1 && cell.y1 > area.y0 && cell.y0 < area.y1
        })
    }

    /// Blackens the pixels of which nothing is in `window`.
    fn hide(&mut self, ctm: Affine, window: &Rect) -> usize {
        self.blacken(ctm, &edge::around(window), 0, |cell, _| {
            cell.x1 <= window.x0
                || cell.x0 >= window.x1
                || cell.y1 <= window.y0
                || cell.y0 >= window.y1
        })
    }

    fn blacken(
        &mut self,
        ctm: Affine,
        areas: &[Rect],
        ink: u8,
        goes: impl Fn(&Rect, &Rect) -> bool + Copy,
    ) -> usize {
        // Nothing of the old shape may be left to see in the black.
        if let Some(alpha) = &mut self.alpha {
            alpha.blacken(ctm, areas, 255, goes);
        }
        let (w, h) = (f64::from(self.width), f64::from(self.height));
        // Pixels go down, the page goes up.
        let place = ctm * Affine::new([1.0 / w, 0.0, 0.0, -1.0 / h, 0.0, 1.0]);
        let back = place.inverse();
        let per = if self.gray { 1 } else { 3 };
        let all = ctm.transform_rect_bbox(Rect::new(0.0, 0.0, 1.0, 1.0));
        let mut done = vec![false; self.width as usize * self.height as usize];
        for area in areas {
            // A thin edge can lie between two whole pixels.
            let r = back.transform_rect_bbox(area.intersect(all.inflate(1.0, 1.0)));
            let cols = (r.x0.floor() - 1.0).clamp(0.0, w) as usize
                ..(r.x1.ceil() + 1.0).clamp(0.0, w) as usize;
            let rows = (r.y0.floor() - 1.0).clamp(0.0, h) as usize
                ..(r.y1.ceil() + 1.0).clamp(0.0, h) as usize;
            for y in rows {
                for x in cols.clone() {
                    let at = y * self.width as usize + x;
                    let (px, py) = (x as f64, y as f64);
                    let cell = place.transform_rect_bbox(Rect::new(px, py, px + 1.0, py + 1.0));
                    if done[at] || !goes(&cell, area) {
                        continue;
                    }
                    done[at] = true;
                    self.pixels[at * per..(at + 1) * per].fill(ink);
                }
            }
        }
        done.into_iter().filter(|d| *d).count()
    }

    fn store(self, photo: bool, builder: &mut PdfBuilder, limits: Limits) -> Result<u32> {
        let two =
            self.gray && self.alpha.is_none() && self.pixels.iter().all(|p| matches!(p, 0 | 255));
        if self.stencil || two {
            // One bit for each pixel. In a stencil a 0 is drawn.
            let mut bits = Vec::with_capacity(self.pixels.len() / 8 + self.height as usize);
            for row in self.pixels.chunks(self.width as usize) {
                for eight in row.chunks(8) {
                    let mut byte = 0u8;
                    for (i, p) in eight.iter().enumerate() {
                        let set = (*p > 127) != self.stencil;
                        byte |= u8::from(set) << (7 - i);
                    }
                    bits.push(byte);
                }
            }
            let mut dict = vec![
                (b"Type".to_vec(), PdfVal::name(b"XObject")),
                (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                (b"Width".to_vec(), PdfVal::Int(i64::from(self.width))),
                (b"Height".to_vec(), PdfVal::Int(i64::from(self.height))),
                (b"BitsPerComponent".to_vec(), PdfVal::Int(1)),
            ];
            dict.push(if self.stencil {
                (b"ImageMask".to_vec(), PdfVal::Bool(true))
            } else {
                (b"ColorSpace".to_vec(), PdfVal::name(b"DeviceGray"))
            });
            return builder.try_add_object(packed(PdfVal::Dict(dict), bits, limits));
        }
        let mask = match self.alpha {
            Some(alpha) => Some(alpha.store(false, builder, limits)?),
            None => None,
        };
        let raw_jpeg = if photo {
            let mut rgba = Vec::with_capacity(self.width as usize * self.height as usize * 4);
            for p in self.pixels.chunks(if self.gray { 1 } else { 3 }) {
                rgba.extend_from_slice(&[p[0], p[p.len() / 2], p[p.len() - 1], 255]);
            }
            Some(encode_jpeg(self.width, self.height, &rgba, 92)?)
        } else {
            None
        };
        let color = if self.gray && raw_jpeg.is_none() {
            ImageColor::Gray
        } else {
            ImageColor::Rgb
        };
        let id = builder.embed_image_with_limits(
            &DecodedImage {
                width: self.width,
                height: self.height,
                color,
                pixels: self.pixels,
                alpha: None,
                raw_jpeg,
            },
            limits,
        )?;
        if let (Some(mask), Some(mut image)) = (mask, builder.objects().get(&id).cloned()) {
            image.dict_set(b"SMask", PdfVal::obj_ref(mask));
            builder.set_object(id, image);
        }
        Ok(id)
    }
}
