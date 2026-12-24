// SPDX-License-Identifier: MPL-2.0
//! What a file really draws. A picture, a pattern or a drawing can be named in many places without
//! being drawn: in a list that several pages share, or as a colour that nothing is painted with.
//! Each of those would keep it in the file after it was taken off a page.

use super::content::{parse, reach, tables, use_of, whole, Kind, Op, Table, Used};
use super::layers::is_layer;
use super::{print, Change, Outcome, RedactError};
use crate::document::Document;
use crate::limits::Limits;
use crate::writer::{
    convert_dict_preserving_refs, convert_maybe_ref_preserving, inspect_pdf_base_xref, PdfVal,
};
use crate::{Error, Result};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::page::Resources;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Whether something paints with the colour for surfaces, and with the one for lines.
pub(super) type Paints = (bool, bool);

/// What decides how text is painted.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(super) struct Ink {
    pub(super) mode: i64,
    /// The letters are drawings of the file itself.
    pub(super) drawn: bool,
}

/// The colours that something is painted with.
#[derive(Default)]
pub(super) struct Painted {
    /// The operators that set them.
    pub(super) by: BTreeSet<usize>,
    /// Whether those from before the first operator are among them.
    pub(super) inherited: Paints,
}

/// Follows the colours through a stream.
pub(super) struct Colours {
    limits: Limits,
    /// How many operators may still be read.
    left: usize,
    known: HashMap<(ObjectIdentifier, Ink), Paints>,
    /// Whether the letters of a font that are drawings have lines in the colour of the text.
    lines: HashMap<Option<ObjectIdentifier>, bool>,
}

impl Colours {
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            limits,
            left: limits.max_ops_per_page.saturating_mul(4),
            known: HashMap::new(),
            lines: HashMap::new(),
        }
    }

    /// `new` says it for pictures and drawings that are not in the lists yet.
    pub(super) fn of(
        &mut self,
        ops: &[Op],
        res: &Resources<'_>,
        ink: Ink,
        new: &BTreeMap<Vec<u8>, Paints>,
        depth: usize,
    ) -> Result<Painted> {
        let too_much = || Error::BudgetExceeded("too much on one page".into());
        self.left = self.left.checked_sub(ops.len()).ok_or_else(too_much)?;
        if depth > self.limits.max_xobject_depth {
            return Err(Error::BudgetExceeded("too many drawings in others".into()));
        }
        let mut done = Painted::default();
        let (mut fill, mut line, mut ink) = (None, None, ink);
        // Set before this stream, by nobody knows which font.
        let mut lined = ink.drawn;
        let mut saved = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            let paints: Paints = match op.name.as_slice() {
                b"q" => {
                    saved.push((fill, line, ink, lined));
                    continue;
                }
                b"Q" => {
                    let before = saved.pop();
                    (fill, line, ink, lined) = before.unwrap_or((fill, line, ink, lined));
                    continue;
                }
                b"g" | b"rg" | b"k" | b"cs" | b"sc" | b"scn" => {
                    fill = Some(i);
                    continue;
                }
                b"G" | b"RG" | b"K" | b"CS" | b"SC" | b"SCN" => {
                    line = Some(i);
                    continue;
                }
                b"Tr" => {
                    ink.mode = op.number(0) as i64;
                    continue;
                }
                b"Tf" => {
                    let font = match op.args.first() {
                        Some(PdfVal::Name(name)) => res.fonts.get::<Dict<'_>>(name),
                        _ => None,
                    };
                    (ink.drawn, lined) = self.font(font.as_ref(), res, depth)?;
                    continue;
                }
                b"gs" => {
                    let state = op
                        .called()
                        .and_then(|n| res.ext_g_states.get::<Dict<'_>>(n));
                    if let Some(list) = state.and_then(|s| s.get::<Array<'_>>(b"Font")) {
                        let font = list.iter::<Dict<'_>>().next();
                        (ink.drawn, lined) = self.font(font.as_ref(), res, depth)?;
                    }
                    continue;
                }
                b"S" | b"s" => (false, true),
                b"f" | b"F" | b"f*" => (true, false),
                b"B" | b"B*" | b"b" | b"b*" => (true, true),
                b"BI" => {
                    let stencil = op.args.first().is_some_and(|dict| {
                        [b"IM".as_slice(), b"ImageMask"]
                            .iter()
                            .any(|k| dict.dict_get(k) == Some(&PdfVal::Bool(true)))
                    });
                    (stencil, false)
                }
                b"Do" => match op.called() {
                    Some(name) => match new.get(name) {
                        Some(known) => *known,
                        None => self.object(name, res, ink, depth)?,
                    },
                    None => continue,
                },
                _ if op.shows_text() => match ink.mode {
                    _ if ink.drawn => (true, lined),
                    0 | 4 => (true, false),
                    1 | 5 => (false, true),
                    2 | 6 => (true, true),
                    _ => continue,
                },
                _ => continue,
            };
            for (used, by, inherited) in [
                (paints.0, fill, &mut done.inherited.0),
                (paints.1, line, &mut done.inherited.1),
            ] {
                match by {
                    Some(at) if used => {
                        done.by.insert(at);
                    }
                    None => *inherited |= used,
                    _ => {}
                }
            }
        }
        Ok(done)
    }

    /// Whether the letters of a font are drawings, and whether those have lines.
    fn font(
        &mut self,
        font: Option<&Dict<'_>>,
        res: &Resources<'_>,
        depth: usize,
    ) -> Result<(bool, bool)> {
        let letters = font.and_then(|f| f.get::<Dict<'_>>(b"CharProcs"));
        let (Some(font), Some(letters)) = (font, letters) else {
            return Ok((false, false));
        };
        let own = font.get::<Dict<'_>>(b"Resources").map(Resources::new);
        let id = font.obj_id();
        if let Some(lines) = own.as_ref().and_then(|_| self.lines.get(&id)) {
            return Ok((true, *lines));
        }
        // A letter that is written with its own font has no end.
        self.lines.insert(id, true);
        let mut lines = false;
        for name in letters.keys() {
            let letter = letters.get::<Stream<'_>>(&name);
            let Some(Ok(data)) = letter.as_ref().map(Stream::decoded_data) else {
                lines = true;
                continue;
            };
            let ops = parse(&data, self.limits)?;
            let inner = own.as_ref().unwrap_or(res);
            let paints = self.of(&ops, inner, Ink::default(), &BTreeMap::new(), depth + 1)?;
            lines |= paints.inherited.1;
        }
        self.lines.insert(id, lines);
        Ok((true, lines))
    }

    /// A picture that is only a shape is painted with the colour, and a drawing begins with it.
    fn object(
        &mut self,
        name: &[u8],
        res: &Resources<'_>,
        ink: Ink,
        depth: usize,
    ) -> Result<Paints> {
        let Some(object) = res.x_objects.get::<Stream<'_>>(name) else {
            return Ok((false, false));
        };
        let dict = object.dict();
        if dict.get::<Name<'_>>(b"Subtype").as_deref() != Some(b"Form".as_slice()) {
            return Ok((dict.get::<bool>(b"ImageMask") == Some(true), false));
        }
        let own = dict.get::<Dict<'_>>(b"Resources").map(Resources::new);
        let key = (object.obj_id(), ink);
        if let Some(known) = own.as_ref().and_then(|_| self.known.get(&key)) {
            return Ok(*known);
        }
        // Nobody knows, so both.
        let Some(data) = crate::preflight::drawing_data(&object, self.limits) else {
            return Ok((true, true));
        };
        let ops = parse(&data, self.limits)?;
        let inner = own.as_ref().unwrap_or(res);
        let paints = self
            .of(&ops, inner, ink, &BTreeMap::new(), depth + 1)?
            .inherited;
        if own.is_some() {
            self.known.insert(key, paints);
        }
        Ok(paints)
    }
}

/// What the operators of a stream use from its lists. A pattern counts only when something is
/// painted with it.
pub(super) fn used(ops: &[Op], res: &Resources<'_>, limits: Limits) -> Result<Used> {
    let painted = Colours::new(limits).of(ops, res, Ink::default(), &BTreeMap::new(), 0)?;
    Ok(used_with(ops, &painted))
}

pub(super) fn used_with(ops: &[Op], painted: &Painted) -> Used {
    ops.iter()
        .enumerate()
        .filter(|(i, op)| !is_pattern(op) || painted.by.contains(i))
        .filter_map(|(_, op)| use_of(op))
        .collect()
}

/// It sets a pattern as the colour.
pub(super) fn is_pattern(op: &Op) -> bool {
    matches!(op.name.as_slice(), b"scn" | b"SCN") && op.called().is_some()
}

/// Without the patterns that nothing is painted with.
pub(super) fn strip(ops: Vec<Op>, painted: &Painted) -> Vec<Op> {
    let stays = |i: usize, op: &Op| !is_pattern(op) || painted.by.contains(&i);
    let ops = ops.into_iter().enumerate();
    ops.filter(|(i, op)| stays(*i, op)).map(|o| o.1).collect()
}

/// The numbers of the objects that a value names.
fn refs(val: &PdfVal, out: &mut Vec<u32>) {
    match val {
        PdfVal::Ref(n, _) => out.push(*n),
        PdfVal::Array(items) => items.iter().for_each(|v| refs(v, out)),
        PdfVal::Dict(entries) | PdfVal::Stream { dict: entries, .. } => {
            entries.iter().for_each(|(_, v)| refs(v, out));
        }
        _ => {}
    }
}

/// Which objects of a file name which others.
pub(super) struct Graph(BTreeMap<u32, Vec<u32>>);

impl Graph {
    pub(super) fn read(doc: &Document) -> Result<Self> {
        let pdf = doc.raw_pdf();
        let limits = doc.limits();
        let mut all = BTreeMap::new();
        for (id, gen) in inspect_pdf_base_xref(pdf, limits)?.obj_gens {
            let at = ObjectIdentifier::new(id, i32::from(gen));
            let dict = match pdf.xref().get::<Object<'_>>(at) {
                None | Some(Object::Null(_)) => continue,
                Some(Object::Stream(s)) => {
                    let kind = s.dict().get::<Name<'_>>(b"Type");
                    // How the file is packed, not what is in it.
                    if matches!(kind.as_deref(), Some(b"ObjStm" | b"XRef")) {
                        continue;
                    }
                    convert_dict_preserving_refs(s.dict(), limits.max_depth, &[])?
                }
                Some(o) => convert_maybe_ref_preserving(MaybeRef::NotRef(o), 0, limits.max_depth)?,
            };
            let mut named = Vec::new();
            refs(&dict, &mut named);
            all.insert(id, named);
        }
        Ok(Self(all))
    }

    /// Everything that can be found from here.
    fn from(&self, start: impl IntoIterator<Item = u32>) -> BTreeSet<u32> {
        let mut found = BTreeSet::new();
        let mut todo: Vec<u32> = start.into_iter().collect();
        while let Some(n) = todo.pop() {
            if let Some(named) = self.0.get(&n) {
                if found.insert(n) {
                    todo.extend(named);
                }
            }
        }
        found
    }

    /// Everything from which one of `ends` can be found.
    fn to(&self, ends: &BTreeSet<u32>) -> BTreeSet<u32> {
        let mut by: HashMap<u32, Vec<u32>> = HashMap::new();
        for (n, named) in &self.0 {
            for to in named {
                by.entry(*to).or_default().push(*n);
            }
        }
        let mut found = BTreeSet::new();
        let mut todo: Vec<u32> = ends.iter().copied().collect();
        while let Some(n) = todo.pop() {
            if found.insert(n) {
                todo.extend(by.get(&n).into_iter().flatten());
            }
        }
        found
    }
}

/// The objects that are drawn by something.
pub(super) struct Drawn {
    pub(super) objects: BTreeSet<u32>,
    /// The pages that cannot be read to the end.
    pub(super) unread: BTreeSet<usize>,
    limits: Limits,
    colours: Colours,
    seen: HashSet<(ObjectIdentifier, Option<ObjectIdentifier>)>,
}

impl Drawn {
    fn new(limits: Limits) -> Self {
        Self {
            objects: BTreeSet::new(),
            unread: BTreeSet::new(),
            limits,
            colours: Colours::new(limits),
            seen: HashSet::new(),
        }
    }

    /// On the pages that `which` names.
    pub(super) fn on(doc: &Document, which: impl Fn(usize) -> bool) -> Self {
        let limits = doc.limits();
        let mut drawn = Self::new(limits);
        for (i, page) in doc.raw_pdf().pages().iter().enumerate() {
            if !which(i) {
                continue;
            }
            drawn.colours = Colours::new(limits);
            // A drawing without lists of its own draws something else on each page.
            drawn.seen.retain(|(_, around)| around.is_none());
            let read = drawn
                .stream(
                    page.page_stream().unwrap_or_default(),
                    page.resources(),
                    Some(ObjectIdentifier::new(0, 0)),
                    0,
                )
                .and_then(|()| drawn.annotations(page.raw()));
            if read.is_err() {
                drawn.unread.insert(i);
            }
        }
        drawn
    }

    fn annotations(&mut self, page: &Dict<'_>) -> Result<()> {
        let Some(annots) = page.get::<Array<'_>>(b"Annots") else {
            return Ok(());
        };
        let none = Resources::new(Dict::empty());
        for annot in annots.iter::<Object<'_>>() {
            let Object::Dict(annot) = annot else { continue };
            let Some(looks) = annot.get::<Dict<'_>>(b"AP") else {
                continue;
            };
            for key in [b"N".as_slice(), b"R", b"D"] {
                match looks.get::<Object<'_>>(key) {
                    Some(Object::Stream(s)) => self.inner(&s, &none, None, 0)?,
                    Some(Object::Dict(states)) => {
                        for state in states.keys() {
                            if let Some(s) = states.get::<Stream<'_>>(&state) {
                                self.inner(&s, &none, None, 0)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn add(&mut self, stream: &Stream<'_>) {
        self.objects.insert(stream.obj_id().obj_number);
    }

    /// Colours given point by point, or by a program that can draw anything.
    fn shading(&mut self, shading: Option<Object<'_>>) {
        match shading {
            Some(Object::Stream(s)) => self.add(&s),
            Some(Object::Dict(d)) if d.get::<i32>(b"ShadingType") == Some(1) => {
                match d.get::<Object<'_>>(b"Function") {
                    Some(Object::Stream(s)) => self.add(&s),
                    Some(Object::Array(list)) => {
                        list.iter::<Stream<'_>>().for_each(|s| self.add(&s));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// `around` is the last drawing with lists of its own.
    fn inner(
        &mut self,
        stream: &Stream<'_>,
        outer: &Resources<'_>,
        around: Option<ObjectIdentifier>,
        depth: usize,
    ) -> Result<()> {
        self.add(stream);
        let own = stream.dict().get::<Dict<'_>>(b"Resources");
        let around = if own.is_some() { None } else { around };
        let id = stream.obj_id();
        if !self.seen.insert((id, around)) {
            return Ok(());
        }
        let data = stream
            .decoded_data()
            .map_err(|_| Error::InvalidPdf("a drawing cannot be read".into()))?;
        match own.map(Resources::new) {
            Some(own) => self.stream(&data, &own, Some(id), depth + 1),
            None => self.stream(&data, outer, around, depth + 1),
        }
    }

    fn stream(
        &mut self,
        data: &[u8],
        res: &Resources<'_>,
        around: Option<ObjectIdentifier>,
        depth: usize,
    ) -> Result<()> {
        if depth > self.limits.max_xobject_depth {
            return Err(Error::BudgetExceeded("too many drawings in others".into()));
        }
        let ops = parse(data, self.limits)?;
        let painted = self
            .colours
            .of(&ops, res, Ink::default(), &BTreeMap::new(), 0)?;
        for (i, op) in ops.iter().enumerate() {
            let Some(name) = op.called() else {
                if let (b"Tf", Some(PdfVal::Name(name))) = (op.name.as_slice(), op.args.first()) {
                    if let Some(font) = res.fonts.get::<Dict<'_>>(name) {
                        self.letters(&font, res, around, depth)?;
                    }
                }
                continue;
            };
            match op.name.as_slice() {
                b"scn" | b"SCN" if painted.by.contains(&i) => {
                    match res.patterns.get::<Object<'_>>(name) {
                        Some(Object::Stream(tile)) => self.inner(&tile, res, around, depth)?,
                        Some(Object::Dict(d)) => self.shading(d.get::<Object<'_>>(b"Shading")),
                        _ => {}
                    }
                }
                b"sh" => self.shading(res.shadings.get::<Object<'_>>(name)),
                b"gs" => {
                    let Some(state) = res.ext_g_states.get::<Dict<'_>>(name) else {
                        continue;
                    };
                    if let Some(font) = state
                        .get::<Array<'_>>(b"Font")
                        .and_then(|a| a.iter::<Dict<'_>>().next())
                    {
                        self.letters(&font, res, around, depth)?;
                    }
                    let mask = state.get::<Dict<'_>>(b"SMask");
                    if let Some(group) = mask.and_then(|m| m.get::<Stream<'_>>(b"G")) {
                        self.inner(&group, res, around, depth)?;
                    }
                }
                b"Do" => {
                    let Some(object) = res.x_objects.get::<Stream<'_>>(name) else {
                        continue;
                    };
                    let kind = object.dict().get::<Name<'_>>(b"Subtype");
                    if kind.as_deref() == Some(b"Form".as_slice()) {
                        self.inner(&object, res, around, depth)?;
                    } else {
                        self.add(&object);
                        for mask in masks(object.dict()) {
                            self.add(&mask);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn letters(
        &mut self,
        font: &Dict<'_>,
        res: &Resources<'_>,
        around: Option<ObjectIdentifier>,
        depth: usize,
    ) -> Result<()> {
        let Some(letters) = font.get::<Dict<'_>>(b"CharProcs") else {
            return Ok(());
        };
        let own = font.get::<Dict<'_>>(b"Resources").map(Resources::new);
        let around = if own.is_some() { font.obj_id() } else { around };
        let res = own.as_ref().unwrap_or(res);
        for name in letters.keys() {
            if let Some(letter) = letters.get::<Stream<'_>>(&name) {
                self.inner(&letter, res, around, depth)?;
            }
        }
        Ok(())
    }
}

/// What belongs to a picture and says something about it.
fn masks<'a>(picture: &Dict<'a>) -> impl Iterator<Item = Stream<'a>> {
    let of = [b"SMask".as_slice(), b"Mask"].map(|k| picture.get::<Stream<'a>>(k));
    of.into_iter().flatten()
}

/// The removed objects with those that belong to them. `looks` are drawings that went without
/// being read: with them goes all that they draw.
pub(super) fn with_parts(
    doc: &Document,
    removed: &BTreeSet<u32>,
    looks: &BTreeSet<u32>,
) -> BTreeSet<u32> {
    let limits = doc.limits();
    let mut all = Drawn::new(limits);
    let none = Resources::new(Dict::empty());
    let of = |id: Option<ObjectIdentifier>| {
        id.is_some_and(|id| removed.contains(&id.obj_number) || looks.contains(&id.obj_number))
    };
    for object in doc.raw_pdf().objects() {
        match object {
            Object::Stream(s) if of(Some(s.obj_id())) => {
                let look = looks.contains(&s.obj_id().obj_number);
                let empty = || {
                    let ops = s.decoded_data().map(|data| parse(&data, limits));
                    matches!(ops, Ok(Ok(ops)) if !ops.iter().any(Op::draws))
                };
                // Many empty fields look the same.
                if look && empty() {
                    continue;
                }
                all.add(&s);
                masks(s.dict()).for_each(|m| all.add(&m));
                if look || s.dict().contains_key(b"PatternType") {
                    // As far as it can be read. What it draws after that cannot be seen either.
                    all.colours = Colours::new(limits);
                    let _ = all.inner(&s, &none, None, 0);
                }
            }
            Object::Dict(d) if of(d.obj_id()) => {
                if d.contains_key(b"ShadingType") {
                    all.shading(Some(Object::Dict(d)));
                } else {
                    all.shading(d.get::<Object<'_>>(b"Shading"));
                }
            }
            _ => {}
        }
    }
    all.objects.extend(removed);
    all.objects
}

/// What the objects look like in the file.
pub(super) fn prints(doc: &Document, removed: &BTreeSet<u32>) -> HashSet<[u8; 32]> {
    let objects = doc.raw_pdf().objects().into_iter();
    objects
        .filter_map(|o| match o {
            Object::Stream(s) if removed.contains(&s.obj_id().obj_number) => Some(print(&s)),
            _ => None,
        })
        .collect()
}

/// Takes out the prints of what is written anew just as it was: a mask that nothing was taken out
/// of can be the same as before.
pub(super) fn without_new<'v>(
    prints: &mut HashSet<[u8; 32]>,
    new: impl IntoIterator<Item = &'v PdfVal>,
) {
    for val in new {
        if let PdfVal::Stream { data, .. } = val {
            prints.remove(&<[u8; 32]>::from(Sha256::digest(data)));
        }
    }
}

/// What a page draws and lists, for one that becomes a picture.
pub(super) fn all_on(doc: &Document, page: usize) -> Result<BTreeSet<u32>> {
    let drawn = Drawn::on(doc, |p| p == page);
    let mut all = drawn.objects;
    if drawn.unread.is_empty() {
        return Ok(all);
    }
    // Nobody knows what it draws, so everything it could draw counts.
    let graph = Graph::read(doc)?;
    let pages = doc.raw_pdf().pages();
    if let Some(raw) = pages.get(page) {
        for (_, list, _) in tables(raw.resources()) {
            let list = convert_dict_preserving_refs(list, doc.limits().max_depth, &[])?;
            let mut named = Vec::new();
            refs(&list, &mut named);
            all.extend(graph.from(named));
        }
    }
    Ok(all)
}

/// A list of what a stream uses, without what leads to something in `near` and is not drawn, and
/// the stream itself when it named that. `None` when there is nothing to tidy.
type Tidied = Option<(PdfVal, Option<Vec<u8>>)>;

fn tidied(
    data: &[u8],
    res: &Resources<'_>,
    near: &BTreeSet<u32>,
    limits: Limits,
) -> Result<Tidied> {
    if !lists(res, near, limits)? {
        return Ok(None);
    }
    let ops = parse(data, limits)?;
    let painted = Colours::new(limits).of(&ops, res, Ink::default(), &BTreeMap::new(), 0)?;
    let mut names = used_with(&ops, &painted);
    reach(&mut names, res, limits)?;
    let (list, gone) = without(res, &names, near, limits)?;
    if gone.is_empty() {
        return Ok(None);
    }
    let dangling = |op: &Op| is_pattern(op) && use_of(op).is_some_and(|name| gone.contains(&name));
    let content = ops.iter().any(dangling).then(|| {
        let mut out = Vec::with_capacity(data.len());
        for op in strip(ops, &painted) {
            op.write(&mut out);
        }
        out
    });
    Ok(Some((list, content)))
}

/// It can hold words for reading aloud, which nobody would see in a list. Layers have a name.
fn may_say(res: &Resources<'_>, name: &[u8]) -> bool {
    let entry = res.properties.get::<Dict<'_>>(name);
    !entry.is_some_and(|d| is_layer(&d))
}

/// Whether anything in the lists leads to something in `near`, or may hold words.
fn lists(res: &Resources<'_>, near: &BTreeSet<u32>, limits: Limits) -> Result<bool> {
    if res.properties.keys().any(|name| may_say(res, &name)) {
        return Ok(true);
    }
    for (_, list, _) in tables(res) {
        let mut named = Vec::new();
        refs(
            &convert_dict_preserving_refs(list, limits.max_depth, &[])?,
            &mut named,
        );
        if named.iter().any(|n| near.contains(n)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The lists without what is not used and leads to something in `near` or may hold words, and the
/// names of that.
fn without(
    res: &Resources<'_>,
    names: &Used,
    near: &BTreeSet<u32>,
    limits: Limits,
) -> Result<(PdfVal, Used)> {
    let mut gone = Used::new();
    let mut out = Vec::new();
    let all: [Table<'_, '_>; 7] = tables(res);
    for (key, list, kind) in all {
        let mut list = convert_dict_preserving_refs(list, limits.max_depth, &[])?;
        if let Some(entries) = list.dict_entries_mut() {
            entries.retain(|(name, val)| {
                let mut named = Vec::new();
                refs(val, &mut named);
                let goes = named.iter().any(|n| near.contains(n))
                    || kind == Kind::Properties && may_say(res, name);
                let stays = kind.keeps(name, names) || !goes;
                if !stays {
                    gone.insert((kind, name.clone()));
                }
                stays
            });
        }
        if list.dict_entries().is_some_and(|e| !e.is_empty()) {
            out.push((key.to_vec(), list));
        }
    }
    Ok((PdfVal::Dict(out), gone))
}

/// Pages, drawings, patterns and fonts often share one list. One that names something removed
/// without drawing it would keep it in the file, so it gets a list of its own. `unused` are the
/// objects that are only in a list, and `removed` the prints of those that were taken out.
pub(super) fn tidy(
    now: &Document,
    bytes: &[u8],
    unused: &BTreeSet<u32>,
    removed: &HashSet<[u8; 32]>,
) -> Outcome<Option<Vec<u8>>> {
    let limits = now.limits();
    let mut ends = BTreeSet::new();
    // The same picture can be in the file twice.
    ends.extend(now.raw_pdf().objects().into_iter().filter_map(|o| match o {
        Object::Stream(s) if removed.contains(&print(&s)) => Some(s.obj_id().obj_number),
        _ => None,
    }));
    let graph = Graph::read(now)?;
    let held = graph.to(&ends);
    ends.extend(unused);
    let near = graph.to(&ends);
    let mut change = Change::new(now, bytes)?;
    // Pages can take their lists over from those above them, which nobody would look at again.
    let mut above: Vec<Dict<'_>> = Vec::new();
    for object in now.raw_pdf().objects() {
        let Object::Dict(d) = object else { continue };
        if d.get::<Name<'_>>(b"Type").as_deref() != Some(b"Page".as_slice())
            && d.contains_key(b"Kids")
        {
            let res = d.get::<Dict<'_>>(b"Resources").map(Resources::new);
            // A list that cannot be read stays, and the check looks at it.
            if res.is_some_and(|res| lists(&res, &near, limits).unwrap_or(false)) {
                above.push(d);
            }
        }
    }
    // What cannot be read stays as it is, and the check at the end refuses it if that matters.
    for page in 0..now.page_count() {
        let (raw, (id, gen)) = change.page(page)?;
        let data = raw.page_stream().unwrap_or_default();
        let inherits = !above.is_empty() && !raw.raw().contains_key(b"Resources");
        let (list, content) = match tidied(data, raw.resources(), &near, limits) {
            Ok(Some(tidied)) => tidied,
            _ if inherits => (whole(raw.resources(), limits)?, None),
            _ => continue,
        };
        let Some(mut dict) = change.dict(id, gen)? else {
            continue;
        };
        dict.dict_set(b"Resources", list);
        if let Some(content) = content {
            let content = super::packed(PdfVal::Dict(Vec::new()), content, limits);
            let content = change.builder.try_add_object(content)?;
            dict.dict_set(b"Contents", PdfVal::obj_ref(content));
        }
        change.put(id, gen, dict);
    }
    for d in above {
        let Some(id) = d.obj_id() else { continue };
        let gen = crate::writer::checked_pdf_gen(id.gen_number)?;
        if let Some(mut dict) = change.dict(id.obj_number, gen)? {
            dict.dict_remove(b"Resources");
            change.put(id.obj_number, gen, dict);
        }
    }
    for object in now.raw_pdf().objects() {
        match object {
            Object::Stream(s) if s.dict().contains_key(b"Resources") => {
                let Some(res) = s.dict().get::<Dict<'_>>(b"Resources").map(Resources::new) else {
                    continue;
                };
                let Ok(data) = s.decoded_data() else { continue };
                let Ok(Some((list, content))) = tidied(&data, &res, &near, limits) else {
                    continue;
                };
                let packing: &[&[u8]] = match &content {
                    Some(_) => &[b"Length", b"Filter", b"DecodeParms", b"DL"],
                    None => &[b"Length"],
                };
                let mut dict = convert_dict_preserving_refs(s.dict(), limits.max_depth, packing)?;
                dict.dict_set(b"Resources", list);
                let id = s.obj_id();
                let gen = crate::writer::checked_pdf_gen(id.gen_number)?;
                let new = match content {
                    Some(content) => super::packed(dict, content, limits),
                    None => PdfVal::Stream {
                        dict: dict.dict_entries().unwrap_or_default().to_vec(),
                        data: s.raw_data().into_owned(),
                    },
                };
                change.put(id.obj_number, gen, new);
            }
            Object::Dict(d) => {
                let own = d.contains_key(b"CharProcs") && d.contains_key(b"Resources");
                let looked = |id: &ObjectIdentifier| own || near.contains(&id.obj_number);
                let Some(id) = d.obj_id().filter(looked) else {
                    continue;
                };
                if let Some(new) = dictionary(&d, &near, &held, limits)? {
                    let gen = crate::writer::checked_pdf_gen(id.gen_number)?;
                    // A page can have been changed above.
                    if !change.updates.contains_key(&id.obj_number) {
                        change.put(id.obj_number, gen, new);
                    }
                }
            }
            _ => {}
        }
    }
    // What forms offer for new text.
    if let Some((at, mut form)) = change.form()? {
        if let Some(mut res) = change.resolved(form.dict_get(b"DR"))? {
            let mut changed = false;
            let entries = res
                .dict_entries_mut()
                .map(std::mem::take)
                .unwrap_or_default();
            let mut kept = Vec::new();
            for (key, val) in entries {
                let list = change.resolved(Some(&val))?;
                if key == b"Properties" {
                    changed = true;
                    continue;
                }
                let (b"XObject" | b"Pattern" | b"ExtGState" | b"Shading", Some(mut list)) =
                    (key.as_slice(), list)
                else {
                    kept.push((key, val));
                    continue;
                };
                changed |= drop_near(&mut list, &held);
                kept.push((key, list));
            }
            if changed {
                form.dict_set(b"DR", PdfVal::Dict(kept));
                change.put_form(at, form)?;
            }
        }
    }
    if change.updates.is_empty() {
        return Ok(None);
    }
    Ok(Some(change.write()?))
}

fn drop_near(list: &mut PdfVal, near: &BTreeSet<u32>) -> bool {
    let Some(entries) = list.dict_entries_mut() else {
        return false;
    };
    let before = entries.len();
    entries.retain(|(_, val)| {
        let mut named = Vec::new();
        refs(val, &mut named);
        !named.iter().any(|n| near.contains(n))
    });
    entries.len() != before
}

/// A font whose letters are drawings, or a button with pictures that nothing shows.
fn dictionary(
    d: &Dict<'_>,
    near: &BTreeSet<u32>,
    held: &BTreeSet<u32>,
    limits: Limits,
) -> Result<Option<PdfVal>> {
    if let (Some(letters), Some(res)) = (
        d.get::<Dict<'_>>(b"CharProcs"),
        d.get::<Dict<'_>>(b"Resources").map(Resources::new),
    ) {
        let mut names = Used::new();
        for key in letters.keys() {
            let letter = letters.get::<Stream<'_>>(&key);
            let Some(Ok(data)) = letter.as_ref().map(Stream::decoded_data) else {
                return Ok(None);
            };
            let Ok(more) = parse(&data, limits).and_then(|ops| used(&ops, &res, limits)) else {
                return Ok(None);
            };
            names.extend(more);
        }
        if reach(&mut names, &res, limits).is_err() {
            return Ok(None);
        }
        let (list, gone) = without(&res, &names, near, limits)?;
        if gone.is_empty() {
            return Ok(None);
        }
        let mut new = convert_dict_preserving_refs(d, limits.max_depth, &[])?;
        new.dict_set(b"Resources", list);
        return Ok(Some(new));
    }
    let Some(look) = d.get::<Dict<'_>>(b"MK") else {
        return Ok(None);
    };
    let mut look = convert_dict_preserving_refs(&look, limits.max_depth, &[])?;
    if !drop_near(&mut look, held) {
        return Ok(None);
    }
    let mut new = convert_dict_preserving_refs(d, limits.max_depth, &[])?;
    new.dict_set(b"MK", look);
    Ok(Some(new))
}

/// The last look at the new file, whatever was done before: nothing is in it that cannot be found
/// from its beginning, and what was removed is only there if something that stays draws it. True
/// when that is so. `never` may not be there at all.
pub(super) fn check(
    new: &Document,
    removed: &HashSet<[u8; 32]>,
    never: &HashSet<[u8; 32]>,
    page: usize,
) -> Outcome<bool> {
    let graph = Graph::read(new)?;
    let root = new.raw_pdf().xref().root_id().obj_number;
    let info = inspect_pdf_base_xref(new.raw_pdf(), new.limits())?.info_ref;
    let found = graph.from(
        [Some(root), info.map(|i| i.obj_number)]
            .into_iter()
            .flatten(),
    );
    if found.len() != graph.0.len() {
        return Err(RedactError::Unsure(page));
    }
    let mut left: Vec<u32> = Vec::new();
    for object in new.raw_pdf().objects() {
        if let Object::Stream(s) = object {
            let print = print(&s);
            if never.contains(&print) {
                return Err(RedactError::Unsure(page));
            }
            if removed.contains(&print) {
                left.push(s.obj_id().obj_number);
            }
        }
    }
    if left.is_empty() {
        return Ok(false);
    }
    let drawn = Drawn::on(new, |_| true);
    if left.iter().all(|n| drawn.objects.contains(n)) {
        return Ok(true);
    }
    if drawn.unread.is_empty() {
        return Err(RedactError::Unsure(page));
    }
    Err(RedactError::Unreadable(drawn.unread.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn painted(content: &str) -> (BTreeSet<usize>, Paints) {
        let limits = Limits::standalone();
        let ops = parse(content.as_bytes(), limits).unwrap();
        let res = Resources::new(Dict::empty());
        let done = Colours::new(limits)
            .of(&ops, &res, Ink::default(), &BTreeMap::new(), 0)
            .unwrap();
        (done.by, done.inherited)
    }

    #[test]
    fn a_colour_counts_only_when_something_is_painted_with_it() {
        for (content, by, inherited) in [
            ("/P1 scn 0 0 m 9 9 l S", vec![], (false, true)),
            ("/P1 scn 0 0 9 9 re f", vec![0], (false, false)),
            ("q /P1 scn Q 0 0 9 9 re f", vec![], (true, false)),
            ("/P1 scn 0 g 0 0 9 9 re f", vec![1], (false, false)),
            ("/P1 SCN 0 0 9 9 re B", vec![0], (true, false)),
            ("/P1 scn 3 Tr (a) Tj", vec![], (false, false)),
            ("/P1 SCN 1 Tr (a) Tj", vec![0], (false, false)),
            (
                "/P1 scn BI /W 1 /H 1 /IM true ID a\nEI Q",
                vec![0],
                (false, false),
            ),
            ("/P1 scn 0 0 9 9 re W n", vec![], (false, false)),
        ] {
            let (found, before) = painted(content);
            assert_eq!(found, BTreeSet::from_iter(by), "{content}");
            assert_eq!(before, inherited, "{content}");
        }
    }

    #[test]
    fn a_pattern_that_paints_nothing_is_not_used() {
        let limits = Limits::standalone();
        let ops = parse(b"/Pattern cs /P1 scn 0 0 m 9 9 l S", limits).unwrap();
        let res = Resources::new(Dict::empty());
        let names = used(&ops, &res, limits).unwrap();
        assert!(!names.iter().any(|(kind, _)| *kind == Kind::Pattern));
    }

    /// A page that draws one picture, with `list` in its resources and `more` as object 6.
    fn file(list: &str, more: Option<&str>) -> Document {
        let page = format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] /Contents 4 0 R \
             /Resources << /XObject << /A 5 0 R {list} >> >> >>"
        );
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            &page,
            "<< /Length 5 >>\nstream\n/A Do\nendstream",
            "<< /Subtype /Image /Width 1 /Height 1 /Length 1 >>\nstream\na\nendstream",
        ];
        objects.extend(more);
        let size = objects.len() + 1;
        let mut bytes = "%PDF-1.4\n".to_string();
        let mut table = format!("xref\n0 {size}\n0000000000 65535 f \n");
        for (i, object) in objects.iter().enumerate() {
            table += &format!("{:010} 00000 n \n", bytes.len());
            bytes += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
        }
        let at = bytes.len();
        bytes += &table;
        bytes += &format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{at}\n%%EOF\n");
        Document::open(bytes.into_bytes(), Limits::standalone()).unwrap()
    }

    #[test]
    fn what_was_removed_may_only_stay_where_it_is_drawn() {
        let other = "<< /Subtype /Image /Width 1 /Height 1 /Length 1 >>\nstream\nb\nendstream";
        let of = |byte: &[u8]| HashSet::from([<[u8; 32]>::from(Sha256::digest(byte))]);
        let none = HashSet::new();
        let plain = file("", None);
        assert_eq!(check(&plain, &of(b"x"), &none, 0), Ok(false));
        assert_eq!(check(&plain, &of(b"a"), &none, 0), Ok(true));
        // The file of a font may not stay in any case.
        let unsure = Err(RedactError::Unsure(0));
        assert_eq!(check(&plain, &none, &of(b"a"), 0), unsure);
        // Listed, but not drawn.
        let listed = file("/B 6 0 R", Some(other));
        assert_eq!(check(&listed, &none, &none, 0), Ok(false));
        assert_eq!(check(&listed, &of(b"b"), &none, 0), unsure);
        // Nothing leads to it.
        assert_eq!(check(&file("", Some(other)), &none, &none, 0), unsure);
    }
}
