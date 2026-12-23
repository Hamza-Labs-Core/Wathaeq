// SPDX-License-Identifier: MPL-2.0
//! Take what lies in some areas out of a content stream.
//!
//! The stream is read into operators, the operators that draw in an area are changed or dropped,
//! and the rest is written again as it was. Where letters go, a gap of the same width stays, so
//! the letters after them do not move.

use super::{Counts, RedactError};
use crate::image_io::{encode_jpeg, DecodedImage, ImageColor};
use crate::limits::Limits;
use crate::writer::{
    convert_dict_preserving_refs, convert_maybe_ref_preserving, write_val, PdfBuilder, PdfVal,
    RealFormat,
};
use crate::{Error, Result};
use hayro_interpret::font::{Glyph, GlyphRun, PositionedGlyph};
use hayro_interpret::kurbo::{Affine, BezPath, ParamCurve, PathSeg, Point, Rect, Shape};
use hayro_interpret::{
    interpret, BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageData,
    ImageDrawProps, InterpreterCache, InterpreterSettings, LumaData, SoftMask,
};
use hayro_syntax::content::{TypedIter, UntypedIter};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Stream};
use hayro_syntax::page::Resources;
use hayro_syntax::xref::XRef;
use std::collections::{BTreeSet, HashSet};

type Outcome<T> = std::result::Result<T, RedactError>;

/// One operator with what it is given.
struct Op {
    name: Vec<u8>,
    args: Vec<PdfVal>,
}

impl Op {
    fn new(name: &[u8], args: Vec<PdfVal>) -> Self {
        Self {
            name: name.to_vec(),
            args,
        }
    }

    fn number(&self, at: usize) -> f64 {
        self.args.get(at).and_then(PdfVal::as_f64).unwrap_or(0.0)
    }

    fn numbers<const N: usize>(&self) -> Option<[f64; N]> {
        let mut out = [0.0; N];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = self.args.get(i)?.as_f64()?;
        }
        Some(out)
    }

    /// The last thing it is given, when that is a name.
    fn called(&self) -> Option<&[u8]> {
        match self.args.last() {
            Some(PdfVal::Name(n)) => Some(n),
            _ => None,
        }
    }

    fn shows_text(&self) -> bool {
        matches!(self.name.as_slice(), b"Tj" | b"TJ" | b"'" | b"\"")
    }

    fn write(&self, out: &mut Vec<u8>) {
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

fn parse(data: &[u8], limits: Limits) -> Result<Vec<Op>> {
    let mut ops = Vec::new();
    let mut read = UntypedIter::new(data);
    while let Some(next) = read.next() {
        if ops.len() >= limits.max_ops_per_page {
            return Err(Error::BudgetExceeded("too much on one page".into()));
        }
        let args = next
            .operands
            .iter()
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
enum Kind {
    XObject,
    State,
    Properties,
}

/// A stream after the change, and what changed in its resources.
pub(super) struct Changed {
    pub(super) content: Vec<u8>,
    used: BTreeSet<(Kind, Vec<u8>)>,
    dropped: BTreeSet<(Kind, Vec<u8>)>,
    added: Vec<(Kind, Vec<u8>, PdfVal)>,
}

#[derive(Clone)]
pub(super) struct State {
    ctm: Affine,
    size: f64,
    char_space: f64,
    word_space: f64,
    stretch: f64,
    leading: f64,
    rise: f64,
    mode: f64,
    line_width: f64,
    /// Painted with a repeated drawing, which can hold anything.
    fill_tiled: bool,
    stroke_tiled: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            ctm: Affine::IDENTITY,
            size: 1.0,
            char_space: 0.0,
            word_space: 0.0,
            stretch: 100.0,
            leading: 0.0,
            rise: 0.0,
            mode: 0.0,
            line_width: 1.0,
            fill_tiled: false,
            stroke_tiled: false,
        }
    }
}

struct Subpath {
    ops: Vec<Op>,
    path: BezPath,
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
    pub(super) builder: &'b mut PdfBuilder,
    pub(super) counts: &'b mut Counts,
    /// The objects that were taken out or replaced by a copy.
    pub(super) removed: &'b mut BTreeSet<u32>,
    /// Pictures too large to be opened.
    pub(super) refused: &'b HashSet<u32>,
    pub(super) names: usize,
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
            return Err(RedactError::Unreadable(self.page));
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
        let mut dropped = BTreeSet::new();
        let mut added = Vec::new();
        let mut changed = false;

        for op in ops {
            let mut here = false;
            match op.name.as_slice() {
                b"q" => {
                    saved.push(state.clone());
                    out.push(op);
                }
                b"Q" => {
                    if let Some(s) = saved.pop() {
                        state = s;
                    }
                    out.push(op);
                }
                b"cm" => {
                    if let Some(m) = op.numbers::<6>() {
                        state.ctm *= Affine::new(m);
                    }
                    out.push(op);
                }
                b"m" | b"l" | b"c" | b"v" | b"y" | b"h" | b"re" => extend(&mut path, op),
                b"W" | b"W*" => clip = Some(op),
                b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"n" => {
                    here = self.paint(std::mem::take(&mut path), clip.take(), op, &state, &mut out);
                }
                b"Tj" | b"TJ" | b"'" | b"\"" => {
                    if let (b"\"", Some([word, char])) = (op.name.as_slice(), op.numbers::<2>()) {
                        state.word_space = word;
                        state.char_space = char;
                    }
                    let run = runs.next().flatten();
                    here = self.show(op, run, &state, &mut out)?;
                }
                b"Do" => {
                    let name = op.called().map(<[u8]>::to_vec).unwrap_or_default();
                    let object = res.x_objects.get::<Stream<'a>>(&name);
                    let id = res.x_objects.get_ref(&name).map(|r| r.obj_number);
                    let Some(object) = object else {
                        out.push(op);
                        continue;
                    };
                    let new = match object.dict().get::<Name<'_>>(b"Subtype").as_deref() {
                        Some(b"Form") => self.form(&object, res, &state, depth)?,
                        Some(b"Image") => {
                            let mut one = Vec::new();
                            op.write(&mut one);
                            self.picture(&object, id, &one, res, &state)?
                        }
                        _ => Picture::Keep,
                    };
                    match new {
                        Picture::Keep => out.push(op),
                        Picture::Remove | Picture::Replace(_) => {
                            here = true;
                            dropped.insert((Kind::XObject, name));
                            self.removed.extend(id);
                            if let Picture::Replace(id) = new {
                                let name = self.name(&res.x_objects);
                                added.push((Kind::XObject, name.clone(), PdfVal::obj_ref(id)));
                                out.push(Op::new(b"Do", vec![PdfVal::Name(name)]));
                            }
                        }
                    }
                }
                b"BI" => {
                    let mut one = Vec::new();
                    op.write(&mut one);
                    // Read again, because the operator does not keep the stream itself.
                    match self.inline_picture(&one, res, &state)? {
                        Picture::Keep => out.push(op),
                        Picture::Remove => here = true,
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
                        None => out.push(op),
                        Some(val) => {
                            changed = true;
                            dropped.insert((Kind::State, name.clone()));
                            self.removed
                                .extend(res.ext_g_states.get_ref(&name).map(|r| r.obj_number));
                            let name = self.name(&res.ext_g_states);
                            added.push((Kind::State, name.clone(), val));
                            out.push(Op::new(b"gs", vec![PdfVal::Name(name)]));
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
                _ => {
                    follow(&mut state, &op, res);
                    out.push(op);
                }
            }
            if here {
                changed = true;
                touched.extend(&around);
            }
        }
        for sub in path {
            out.extend(sub.ops);
        }
        if !changed {
            return Ok(None);
        }

        // Words kept beside the drawing, for reading aloud and copying, may repeat what went.
        for at in touched {
            let op = &mut out[at];
            let layer = matches!(op.args.first(), Some(PdfVal::Name(n)) if n == b"OC");
            if op.name == b"BDC" && !layer {
                if let Some(name) = op.called().filter(|_| op.args.len() > 1) {
                    dropped.insert((Kind::Properties, name.to_vec()));
                    self.removed
                        .extend(res.properties.get_ref(name).map(|r| r.obj_number));
                }
                op.name = b"BMC".to_vec();
                op.args.truncate(1);
            }
        }

        let mut content = Vec::with_capacity(data.len());
        let mut used = BTreeSet::new();
        for op in &out {
            used.extend(use_of(op));
            op.write(&mut content);
        }
        for _ in 0..open {
            content.extend_from_slice(b"Q\n");
        }
        Ok(Some(Changed {
            content,
            used,
            dropped,
            added,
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

    /// Writes a text operator without the letters in an area. True when some were.
    fn show(
        &mut self,
        op: Op,
        run: Option<Vec<Letter>>,
        state: &State,
        out: &mut Vec<Op>,
    ) -> Outcome<bool> {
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
        if bytes == 0 {
            out.push(op);
            return Ok(false);
        }
        if letters.is_empty() {
            // Nobody can say where these letters are.
            return Err(RedactError::Unreadable(self.page));
        }
        if !letters.iter().any(|l| l.hit) {
            out.push(op);
            return Ok(false);
        }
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
        let lengths = code_lengths(&all, &letters).ok_or(RedactError::Unreadable(self.page))?;

        let mut items: Vec<PdfVal> = Vec::new();
        let mut next = letters.iter().zip(lengths);
        for part in strings {
            let PdfVal::Str(text) = part else {
                items.push(part);
                continue;
            };
            let mut kept: Vec<u8> = Vec::new();
            let mut at = 0;
            while at < text.len() {
                let Some((letter, len)) = next.next() else {
                    return Err(RedactError::Unreadable(self.page));
                };
                let code = text
                    .get(at..at + len)
                    .ok_or(RedactError::Unreadable(self.page))?;
                at += len;
                if !letter.hit {
                    kept.extend_from_slice(code);
                    continue;
                }
                self.counts.letters += 1;
                if !kept.is_empty() {
                    items.push(PdfVal::Str(std::mem::take(&mut kept)));
                }
                if state.size != 0.0 {
                    let word = if code == b" " { state.word_space } else { 0.0 };
                    let gap =
                        f64::from(letter.width) + (state.char_space + word) * 1000.0 / state.size;
                    items.push(PdfVal::Real(-gap));
                }
            }
            if !kept.is_empty() {
                items.push(PdfVal::Str(kept));
            }
        }
        match op.name.as_slice() {
            b"'" => out.push(Op::new(b"T*", Vec::new())),
            b"\"" => {
                out.push(Op::new(b"Tw", vec![PdfVal::Real(state.word_space)]));
                out.push(Op::new(b"Tc", vec![PdfVal::Real(state.char_space)]));
                out.push(Op::new(b"T*", Vec::new()));
            }
            _ => {}
        }
        out.push(Op::new(b"TJ", vec![PdfVal::Array(items)]));
        Ok(true)
    }

    /// Writes a path without the parts in an area. True when some were.
    fn paint(
        &mut self,
        path: Vec<Subpath>,
        clip: Option<Op>,
        paint: Op,
        state: &State,
        out: &mut Vec<Op>,
    ) -> bool {
        let name = paint.name.as_slice();
        let strokes = matches!(name, b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*");
        let fills = !matches!(name, b"S" | b"s" | b"n");
        let half = if strokes {
            let [a, b, c, d, ..] = state.ctm.as_coeffs();
            state.line_width.abs() * a.hypot(b).max(c.hypot(d)) / 2.0
        } else {
            0.0
        };
        let tiled = fills && state.fill_tiled || strokes && state.stroke_tiled;
        let verdicts: Vec<Verdict> = path
            .iter()
            .map(|sub| {
                verdict(
                    &(state.ctm * sub.path.clone()),
                    self.areas,
                    half,
                    fills,
                    tiled,
                )
            })
            .collect();
        let paints = name != b"n";
        let removes = paints && verdicts.iter().any(|v| *v != Verdict::Keep);
        // What a clip shows through is taken out by itself, but its shape can be a word.
        let shapes = clip.is_some() && verdicts.contains(&Verdict::Inside);
        if !removes && !shapes {
            out.extend(path.into_iter().flat_map(|s| s.ops));
            out.extend(clip);
            out.push(paint);
            return false;
        }
        let mut clipped: Vec<Op> = Vec::new();
        let mut painted: Vec<Op> = Vec::new();
        for (sub, verdict) in path.into_iter().zip(&verdicts) {
            if clip.is_some() {
                if *verdict == Verdict::Inside {
                    let r = sub.path.bounding_box();
                    clipped.push(Op::new(
                        b"re",
                        [r.x0, r.y0, r.width(), r.height()]
                            .map(PdfVal::Real)
                            .to_vec(),
                    ));
                } else {
                    clipped.extend(sub.ops.iter().map(|o| Op::new(&o.name, o.args.clone())));
                }
            }
            if !paints {
                continue;
            }
            match verdict {
                Verdict::Keep => painted.extend(sub.ops),
                Verdict::Inside => self.counts.drawings += 1,
                Verdict::Crosses => {
                    self.counts.drawings += 1;
                    self.counts.whole_drawings += 1;
                }
            }
        }
        if !painted.is_empty() {
            out.extend(painted);
            out.push(paint);
        }
        if let Some(clip) = clip {
            out.extend(clipped);
            out.push(clip);
            out.push(Op::new(b"n", Vec::new()));
        }
        true
    }

    fn form(
        &mut self,
        object: &Stream<'a>,
        outer: &Resources<'a>,
        state: &State,
        depth: usize,
    ) -> Outcome<Picture> {
        let data = object
            .decoded_data()
            .map_err(|_| RedactError::Unreadable(self.page))?;
        let own = object
            .dict()
            .get::<Dict<'a>>(b"Resources")
            .map(Resources::new);
        let res = own.as_ref().unwrap_or(outer);
        let mut inner = state.clone();
        if let Some(m) = object.dict().get::<[f64; 6]>(b"Matrix") {
            inner.ctm *= Affine::new(m);
        }
        let changed = match self.erase(&data, res, &inner, depth + 1) {
            // Text that cannot be read does not matter in a drawing somewhere else.
            Err(RedactError::Unreadable(_)) if !self.reaches(object, inner.ctm) => None,
            other => other?,
        };
        let Some(changed) = changed else {
            return Ok(Picture::Keep);
        };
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
        dict.dict_set(b"Resources", self.resources(res, &changed)?);
        let id = self
            .builder
            .try_add_object(packed(dict, changed.content, self.limits))?;
        self.removed.insert(object.obj_id().obj_number);
        Ok(Picture::Replace(id))
    }

    fn reaches(&self, form: &Stream<'_>, ctm: Affine) -> bool {
        form.dict().get::<[f64; 4]>(b"BBox").is_none_or(|b| {
            let shown = ctm.transform_rect_bbox(Rect::from_points((b[0], b[1]), (b[2], b[3])));
            self.areas.iter().any(|a| overlap(&shown, a))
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
        }
        let Some(mask) = dict.get::<Dict<'a>>(b"SMask") else {
            return Ok(None);
        };
        let Some(group) = mask.get::<Stream<'a>>(b"G") else {
            return Ok(None);
        };
        let fresh = State {
            ctm: state.ctm,
            ..State::default()
        };
        let Picture::Replace(id) = self.form(&group, res, &fresh, depth)? else {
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
            if !self.areas.iter().any(|a| overlap(&r, a)) {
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

    /// Blackens the parts of a picture that are in an area.
    fn blank(
        &mut self,
        one: &[u8],
        res: &Resources<'a>,
        state: &State,
        photo: bool,
    ) -> Outcome<Picture> {
        let unit = Rect::new(0.0, 0.0, 1.0, 1.0);
        let shown = state.ctm.transform_rect_bbox(unit);
        let areas: Vec<Rect> = self
            .areas
            .iter()
            .filter(|a| overlap(&shown, a))
            .copied()
            .collect();
        if areas.is_empty() {
            return Ok(Picture::Keep);
        }
        self.counts.pictures += 1;
        let flat = state.ctm.determinant().abs() < 1e-9;
        if flat || areas.iter().any(|a| contains(a, &shown)) {
            return Ok(Picture::Remove);
        }
        let mut found = Pixels {
            most: self.limits.max_image_pixels as u64,
            image: None,
        };
        draw(self.xref, one, res, state.ctm, &mut found);
        let Some(mut image) = found.image else {
            // It cannot be opened, so only all of it can go.
            self.counts.whole_pictures += 1;
            return Ok(Picture::Remove);
        };
        let blanked = image.blank(state.ctm, &areas);
        if blanked == 0 {
            self.counts.pictures -= 1;
            return Ok(Picture::Keep);
        }
        if blanked == image.width as usize * image.height as usize {
            return Ok(Picture::Remove);
        }
        Ok(Picture::Replace(image.store(
            photo,
            self.builder,
            self.limits,
        )?))
    }

    /// The resources of a changed stream, without what it no longer uses.
    pub(super) fn resources(&self, res: &Resources<'a>, changed: &Changed) -> Result<PdfVal> {
        let mut out = Vec::new();
        for (key, dict, kind) in tables(res) {
            let mut table = convert_dict_preserving_refs(dict, self.limits.max_depth, &[])?;
            if let (Some(kind), Some(entries)) = (kind, table.dict_entries_mut()) {
                entries.retain(|(name, val)| {
                    let entry = (kind, name.clone());
                    changed.used.contains(&entry)
                        || !changed.dropped.contains(&entry)
                            && !val.as_ref_num().is_some_and(|n| self.removed.contains(&n))
                });
                for (_, name, val) in changed.added.iter().filter(|a| a.0 == kind) {
                    entries.push((name.clone(), val.clone()));
                }
            }
            if table.dict_entries().is_some_and(|e| !e.is_empty()) {
                out.push((key.to_vec(), table));
            }
        }
        Ok(PdfVal::Dict(out))
    }
}

type Table<'r, 'a> = (&'static [u8], &'r Dict<'a>, Option<Kind>);

fn tables<'r, 'a>(res: &'r Resources<'a>) -> [Table<'r, 'a>; 7] {
    [
        (b"ExtGState", &res.ext_g_states, Some(Kind::State)),
        (b"Font", &res.fonts, None),
        (b"Properties", &res.properties, Some(Kind::Properties)),
        (b"ColorSpace", &res.color_spaces, None),
        (b"XObject", &res.x_objects, Some(Kind::XObject)),
        (b"Pattern", &res.patterns, None),
        (b"Shading", &res.shadings, None),
    ]
}

/// The resources of a page that lists a removed object without drawing it, or `None` when there
/// is nothing to tidy.
pub(super) fn tidied(
    data: &[u8],
    res: &Resources<'_>,
    removed: &BTreeSet<u32>,
    limits: Limits,
) -> Result<Option<PdfVal>> {
    let lists = tables(res).iter().any(|(_, dict, kind)| {
        kind.is_some()
            && dict.keys().any(|k| {
                dict.get_ref(&k)
                    .is_some_and(|r| removed.contains(&r.obj_number))
            })
    });
    if !lists {
        return Ok(None);
    }
    let used: BTreeSet<_> = parse(data, limits)?.iter().filter_map(use_of).collect();
    let mut gone = false;
    let mut out = Vec::new();
    for (key, dict, kind) in tables(res) {
        let mut table = convert_dict_preserving_refs(dict, limits.max_depth, &[])?;
        if let (Some(kind), Some(entries)) = (kind, table.dict_entries_mut()) {
            let before = entries.len();
            entries.retain(|(name, val)| {
                used.contains(&(kind, name.clone()))
                    || !val.as_ref_num().is_some_and(|n| removed.contains(&n))
            });
            gone |= entries.len() != before;
        }
        out.push((key.to_vec(), table));
    }
    Ok(gone.then_some(PdfVal::Dict(out)))
}

fn use_of(op: &Op) -> Option<(Kind, Vec<u8>)> {
    let kind = match op.name.as_slice() {
        b"Do" => Kind::XObject,
        b"gs" => Kind::State,
        b"BDC" | b"DP" => Kind::Properties,
        _ => return None,
    };
    Some((kind, op.called()?.to_vec()))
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
        b"Tc" => state.char_space = op.number(0),
        b"Tw" => state.word_space = op.number(0),
        b"Tz" => state.stretch = op.number(0),
        b"TL" => state.leading = op.number(0),
        b"TD" => state.leading = -op.number(1),
        b"Ts" => state.rise = op.number(0),
        b"Tr" => state.mode = op.number(0),
        b"Tf" => state.size = op.number(1),
        b"g" | b"rg" | b"k" | b"cs" | b"sc" => state.fill_tiled = false,
        b"G" | b"RG" | b"K" | b"CS" | b"SC" => state.stroke_tiled = false,
        b"scn" => state.fill_tiled = tiles(op, res),
        b"SCN" => state.stroke_tiled = tiles(op, res),
        _ => {}
    }
}

fn tiles(op: &Op, res: &Resources<'_>) -> bool {
    op.called().is_some_and(|name| {
        let kind = match res.patterns.get::<Stream<'_>>(name) {
            Some(s) => s.dict().get::<i32>(b"PatternType"),
            None => return false,
        };
        kind != Some(2)
    })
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
    /// Outside, or it runs through as a plain edge or an even surface that tells nothing.
    Keep,
    Inside,
    /// Its outline runs through an area.
    Crosses,
}

fn verdict(path: &BezPath, areas: &[Rect], half: f64, fills: bool, tiled: bool) -> Verdict {
    let mut path = path.clone();
    if fills && !path.elements().is_empty() {
        path.close_path();
    }
    if path.segments().next().is_none() {
        return Verdict::Keep;
    }
    let bounds = path.bounding_box().inflate(half, half);
    if areas.iter().any(|a| contains(a, &bounds)) {
        return Verdict::Inside;
    }
    let crosses = areas.iter().filter(|a| overlap(&bounds, a)).any(|a| {
        let a = a.inflate(half, half);
        tiled
            || path.segments().any(|seg| match seg {
                PathSeg::Line(l) => {
                    let plain = (l.p0.x - l.p1.x).abs() < 0.01 || (l.p0.y - l.p1.y).abs() < 0.01;
                    !plain && line_crosses(l.p0, l.p1, &a)
                }
                curve => {
                    const STEPS: u32 = 24;
                    let point = |i: u32| curve.eval(f64::from(i) / f64::from(STEPS));
                    (0..STEPS).any(|i| line_crosses(point(i), point(i + 1), &a))
                }
            })
    });
    if crosses {
        Verdict::Crosses
    } else {
        Verdict::Keep
    }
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

struct Letter {
    code: u32,
    /// In thousandths of the size.
    width: f32,
    hit: bool,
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

/// Some of the letter's ink, or the place of a letter without ink, is in an area.
pub(super) fn letter_hit(glyph: &PositionedGlyph<'_>, page: Affine, areas: &[Rect]) -> bool {
    let place = page * glyph.transform();
    let width = f64::from(width_of(glyph));
    let cell = match &**glyph {
        // Drawn by the file itself, so its height is not known.
        Glyph::Type3(_) => Rect::new(0.0, -200.0, width, 900.0),
        Glyph::Outline(g) => {
            let ink = place * g.outline();
            if ink.segments().next().is_some() {
                let ink = ink.bounding_box();
                if areas.iter().any(|a| overlap(&ink, a)) {
                    return true;
                }
            }
            Rect::new(width * 0.2, 50.0, width * 0.8, 550.0)
        }
    };
    let cell = place.transform_rect_bbox(cell);
    areas.iter().any(|a| overlap(&cell, a))
}

struct Probe<'p> {
    areas: &'p [Rect],
    runs: Vec<Option<Vec<Letter>>>,
    on: bool,
}

impl<'a> Device<'a> for Probe<'_> {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        let areas = self.areas;
        // Filled and outlined text comes twice.
        if let Some(slot @ None) = self.runs.last_mut().filter(|_| self.on) {
            *slot = Some(
                run.glyphs()
                    .iter()
                    .map(|g| Letter {
                        code: g.char_code(),
                        width: width_of(g),
                        hit: letter_hit(g, props.transform, areas),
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

/// Every letter a page draws: its code, its place, its size, and whether it is in an area.
pub(super) struct Seen<'p> {
    pub(super) areas: &'p [Rect],
    pub(super) letters: Vec<(u32, Point, f64, bool)>,
}

impl<'a> Device<'a> for Seen<'_> {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        for glyph in run.glyphs() {
            let place = props.transform * glyph.transform();
            let [.., c, d, _, _] = place.as_coeffs();
            self.letters.push((
                glyph.char_code(),
                place * Point::ZERO,
                c.hypot(d) * 1000.0,
                letter_hit(glyph, props.transform, self.areas),
            ));
        }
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
    alpha: Option<Vec<u8>>,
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
        let slot = &mut self.image;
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
                        new.alpha = Some(resized(alpha, new.width, new.height));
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

/// A mask can be finer or coarser than its picture. Nearest is enough for a mask.
fn resized(mask: LumaData, width: u32, height: u32) -> Vec<u8> {
    if (mask.width, mask.height) == (width, height) {
        return mask.data;
    }
    let mut out = Vec::with_capacity(width as usize * height as usize);
    for y in 0..u64::from(height) {
        let row = (y * u64::from(mask.height) / u64::from(height.max(1))) as usize;
        for x in 0..u64::from(width) {
            let col = (x * u64::from(mask.width) / u64::from(width.max(1))) as usize;
            let at = row * mask.width as usize + col;
            out.push(mask.data.get(at).copied().unwrap_or(255));
        }
    }
    out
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
        let (w, h) = (f64::from(self.width), f64::from(self.height));
        // Pixels go down, the page goes up.
        let place = ctm * Affine::new([1.0 / w, 0.0, 0.0, -1.0 / h, 0.0, 1.0]);
        let back = place.inverse();
        let per = if self.gray { 1 } else { 3 };
        let mut done = vec![false; self.width as usize * self.height as usize];
        for area in areas {
            let r = back.transform_rect_bbox(*area);
            let cols = (r.x0.floor() - 1.0).clamp(0.0, w) as usize
                ..(r.x1.ceil() + 1.0).clamp(0.0, w) as usize;
            let rows = (r.y0.floor() - 1.0).clamp(0.0, h) as usize
                ..(r.y1.ceil() + 1.0).clamp(0.0, h) as usize;
            for y in rows {
                for x in cols.clone() {
                    let (px, py) = (x as f64, y as f64);
                    let cell = place.transform_rect_bbox(Rect::new(px, py, px + 1.0, py + 1.0));
                    let out = cell.x1 <= area.x0
                        || cell.x0 >= area.x1
                        || cell.y1 <= area.y0
                        || cell.y0 >= area.y1;
                    if out {
                        continue;
                    }
                    let at = y * self.width as usize + x;
                    done[at] = true;
                    self.pixels[at * per..(at + 1) * per].fill(0);
                    if let Some(a) = self.alpha.as_mut().and_then(|a| a.get_mut(at)) {
                        *a = 255;
                    }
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
        let raw_jpeg = if photo && self.alpha.is_none() {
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
        builder.embed_image_with_limits(
            &DecodedImage {
                width: self.width,
                height: self.height,
                color,
                pixels: self.pixels,
                alpha: self.alpha,
                raw_jpeg,
            },
            limits,
        )
    }
}
