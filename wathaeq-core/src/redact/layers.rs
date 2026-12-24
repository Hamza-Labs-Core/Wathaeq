// SPDX-License-Identifier: MPL-2.0
//! Layers that are off. Nobody sees what is on them, and nobody can mark it, but another app can
//! turn them on. So it goes from the whole file before anything else is looked at, unless the
//! person keeps hidden things.
//!
//! Off is what this app does not show, by the rules of the part that draws the pages: the state
//! that the file gives each layer, and for several together how many are on. Rules about paper,
//! size, language or readers do nothing there. What is on the screen can be marked.

use super::content::{lists_of, packed, parse, Op};
use super::needed::shown_content;
use super::{
    bounds, calls, can_be_looked_at, checked_pdf_gen, drawn, read_letters, same_letter, words,
    Change, Outcome,
};
use crate::document::Document;
use crate::limits::Limits;
use crate::preflight::{decode_stream_bounded, drawing_data, StreamDecodeErr};
use crate::writer::{convert_dict_preserving_refs, PdfVal};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::page::Resources;
use std::collections::{BTreeMap, BTreeSet, HashSet};

type Id = ObjectIdentifier;
type Lists<'l, 'a> = &'l [&'l Resources<'a>];

/// The layers of a file that are off.
pub(super) struct Layers {
    off: HashSet<Id>,
    limits: Limits,
}

/// The entry says which layer something is on, or which ones together decide it.
pub(crate) fn is_layer(dict: &Dict<'_>) -> bool {
    dict.get::<Name<'_>>(b"Type").as_deref() == Some(b"OCG".as_slice()) || is_membership(dict)
}

fn is_membership(dict: &Dict<'_>) -> bool {
    match dict.get::<Name<'_>>(b"Type").as_deref() {
        Some(b"OCMD") => true,
        Some(b"OCG") => false,
        _ => dict.contains_key(b"VE") || dict.contains_key(b"OCGs"),
    }
}

fn numbers(dict: &Dict<'_>, key: &[u8]) -> Vec<Id> {
    let list = dict.get::<Array<'_>>(key);
    let items = list.iter().flat_map(Array::raw_iter);
    items
        .filter_map(|item| match item {
            MaybeRef::Ref(r) => Some(r.into()),
            MaybeRef::NotRef(_) => None,
        })
        .collect()
}

impl Layers {
    /// `None` when the file has no layers.
    pub(super) fn read(doc: &Document) -> Option<Self> {
        let xref = doc.raw_pdf().xref();
        let catalog = xref.get::<Dict<'_>>(xref.root_id())?;
        let all = catalog.get::<Dict<'_>>(b"OCProperties");
        let mut off = HashSet::new();
        let limits = doc.limits();
        let Some(all) = all else {
            // Several together can be off even so.
            let decides = |o: &Object<'_>| match o {
                Object::Dict(d) => is_membership(d),
                Object::Stream(s) => s.dict().contains_key(b"OC"),
                _ => false,
            };
            let any = doc.raw_pdf().objects().into_iter().any(|o| decides(&o));
            return any.then_some(Self { off, limits });
        };
        if let Some(set) = all.get::<Dict<'_>>(b"D") {
            if set.get::<Name<'_>>(b"BaseState").as_deref() == Some(b"OFF".as_slice()) {
                off.extend(numbers(&all, b"OCGs"));
            }
            for id in numbers(&set, b"ON") {
                off.remove(&id);
            }
            off.extend(numbers(&set, b"OFF"));
        }
        Some(Self { off, limits })
    }

    /// The same for paper: a layer can say that it is printed although it is not shown, or the
    /// other way round. The file has to name the layers for which that counts.
    pub(super) fn on_paper(doc: &Document) -> Option<Self> {
        let mut layers = Self::read(doc)?;
        let xref = doc.raw_pdf().xref();
        let catalog = xref.get::<Dict<'_>>(xref.root_id());
        let all = catalog.and_then(|c| c.get::<Dict<'_>>(b"OCProperties"));
        let set = all.and_then(|all| all.get::<Dict<'_>>(b"D"));
        let Some(rules) = set.and_then(|set| set.get::<Array<'_>>(b"AS")) else {
            return Some(layers);
        };
        let mut printed: BTreeMap<(u32, i32), bool> = BTreeMap::new();
        for rule in rules.iter::<Dict<'_>>() {
            let kinds = rule.get::<Array<'_>>(b"Category");
            let named = |n: Name<'_>| n.as_ref() == b"Print";
            if rule.get::<Name<'_>>(b"Event").as_deref() != Some(b"Print".as_slice())
                || !kinds.is_some_and(|k| k.iter::<Name<'_>>().any(named))
            {
                continue;
            }
            for id in numbers(&rule, b"OCGs") {
                let usage = xref
                    .get::<Dict<'_>>(id)
                    .and_then(|layer| layer.get::<Dict<'_>>(b"Usage"))
                    .and_then(|usage| usage.get::<Dict<'_>>(b"Print"));
                let state = usage.and_then(|p| p.get::<Name<'_>>(b"PrintState"));
                if let Some(state) = state {
                    let on = printed
                        .entry((id.obj_number, id.gen_number))
                        .or_insert(true);
                    *on &= state.as_ref() != b"OFF";
                }
            }
        }
        for ((number, gen), on) in printed {
            let id = Id::new(number, gen);
            if on {
                layers.off.remove(&id);
            } else {
                layers.off.insert(id);
            }
        }
        Some(layers)
    }

    /// Those that are off, in order.
    pub(super) fn numbers_off(&self) -> Vec<Id> {
        let mut off: Vec<Id> = self.off.iter().copied().collect();
        off.sort_unstable_by_key(|id| (id.obj_number, id.gen_number));
        off
    }

    /// What draws the pages knows a layer by its number.
    fn hides(&self, what: Option<&Dict<'_>>, id: Id) -> bool {
        match what {
            Some(what) if what.get::<Name<'_>>(b"Type").as_deref() == Some(b"OCMD") => {
                !self.shows(what)
            }
            _ => self.off.contains(&id),
        }
    }

    /// Several layers together decide it.
    fn shows(&self, what: &Dict<'_>) -> bool {
        let layers = if what.get::<Array<'_>>(b"OCGs").is_some() {
            numbers(what, b"OCGs")
        } else {
            what.get_ref(b"OCGs").map(Id::from).into_iter().collect()
        };
        if layers.is_empty() {
            return true;
        }
        let on = |id: &Id| !self.off.contains(id);
        match what.get::<Name<'_>>(b"P").as_deref() {
            Some(b"AllOn") => layers.iter().all(on),
            Some(b"AnyOff") => !layers.iter().all(on),
            Some(b"AllOff") => !layers.iter().any(on),
            _ => layers.iter().any(on),
        }
    }

    /// The number of the layer that hides a picture, a drawing or a comment.
    pub(super) fn over(&self, dict: &Dict<'_>) -> Option<u32> {
        let layer = dict.get::<Dict<'_>>(b"OC")?;
        match dict.get_ref(b"OC").map(Id::from) {
            Some(id) => self.hides(Some(&layer), id).then_some(id.obj_number),
            None => (!self.shows(&layer)).then_some(0),
        }
    }

    /// A comment or a field is on a layer that is off. When it has a look that can be drawn, only
    /// the layer of that counts.
    pub(super) fn hides_annotation(&self, annot: &Dict<'_>) -> bool {
        let look = crate::paper::look_of(annot);
        if look.as_ref().is_some_and(|s| self.over(s.dict()).is_some()) {
            return true;
        }
        let drawn = |s: &Stream<'_>| {
            s.dict().get::<[f32; 4]>(b"BBox").is_some() && drawing_data(s, self.limits).is_some()
        };
        self.over(annot).is_some() && !look.as_ref().is_some_and(drawn)
    }

    /// The layer that hides what follows a mark in a stream.
    fn from(&self, mark: &Op, lists: Lists<'_, '_>) -> Clear<Option<u32>> {
        let Some(name) = mark.called().filter(|_| mark.args.len() > 1) else {
            return Ok(None);
        };
        same(lists.iter().filter_map(|res| {
            let layer = res.properties.get::<Dict<'_>>(name);
            match res.properties.get_ref(name).map(Id::from) {
                Some(id) => Some(self.hides(layer.as_ref(), id).then_some(id.obj_number)),
                None => layer.map(|_| None),
            }
        }))
    }

    fn over_drawing(&self, name: &[u8], lists: Lists<'_, '_>) -> Clear<Option<u32>> {
        same(lists.iter().filter_map(|res| {
            let object = res.x_objects.get::<Stream<'_>>(name)?;
            Some(self.over(object.dict()))
        }))
    }

    /// Whether anything in the lists can be hidden.
    fn matters(&self, lists: Lists<'_, '_>) -> bool {
        lists.iter().any(|res| {
            res.properties.keys().any(|name| {
                let layer = res.properties.get::<Dict<'_>>(&name);
                let id = res.properties.get_ref(&name).map(Id::from);
                id.is_some_and(|id| self.hides(layer.as_ref(), id))
            }) || res.x_objects.keys().any(|name| {
                let object = res.x_objects.get::<Stream<'_>>(&name);
                object.is_some_and(|o| self.over(o.dict()).is_some())
            })
        })
    }
}

/// What was on layers that are off.
#[derive(Default)]
struct Found {
    /// Pictures, patterns and colours.
    removed: BTreeSet<u32>,
    /// Drawings, with all that they draw.
    looks: BTreeSet<u32>,
    words: BTreeSet<String>,
    layers: BTreeSet<u32>,
    /// The pages that were changed.
    pages: BTreeSet<usize>,
    /// Drawings were changed, which can be on any page.
    drawings: bool,
    /// The pages that cannot be cleared.
    bad: BTreeSet<usize>,
}

impl Found {
    fn is_nothing(&self) -> bool {
        self.pages.is_empty()
            && !self.drawings
            && self.bad.is_empty()
            && self.looks.is_empty()
            && self.removed.is_empty()
    }

    fn note(&mut self, op: &Op, lists: Lists<'_, '_>) {
        self.words.extend(words::of_mark(op, lists));
        let Some(name) = op.called() else { return };
        for res in lists {
            match op.name.as_slice() {
                b"Do" => {
                    let Some(object) = res.x_objects.get::<Stream<'_>>(name) else {
                        continue;
                    };
                    let kind = object.dict().get::<Name<'_>>(b"Subtype");
                    let id = object.obj_id().obj_number;
                    if kind.as_deref() == Some(b"Form".as_slice()) {
                        self.looks.insert(id);
                    } else {
                        self.removed.insert(id);
                    }
                }
                b"gs" => {
                    let state = res.ext_g_states.get::<Dict<'_>>(name);
                    let mask = state.and_then(|s| s.get::<Dict<'_>>(b"SMask"));
                    let group = mask.and_then(|m| m.get::<Stream<'_>>(b"G"));
                    self.looks.extend(group.map(|g| g.obj_id().obj_number));
                }
                b"scn" | b"SCN" => {
                    let id = res.patterns.get_ref(name);
                    self.removed.extend(id.map(|r| r.obj_number));
                }
                b"sh" => {
                    let id = res.shadings.get_ref(name);
                    self.removed.extend(id.map(|r| r.obj_number));
                }
                _ => {}
            }
        }
    }
}

struct Mark {
    hidden: bool,
    /// The layer, when the hidden part begins here.
    layer: Option<u32>,
    /// Where it is in the new stream.
    at: usize,
}

/// It cannot be said what would be left.
struct Unclear;

type Clear<T> = std::result::Result<T, Unclear>;

/// What all lists that know a name say about it. A drawing without lists of its own can be on
/// several pages, and be hidden on one and shown on another.
fn same(mut layers: impl Iterator<Item = Option<u32>>) -> Clear<Option<u32>> {
    let first = layers.next().flatten();
    if layers.any(|l| l.is_some() != first.is_some()) {
        return Err(Unclear);
    }
    Ok(first)
}

fn is_path(op: &Op) -> bool {
    matches!(
        op.name.as_slice(),
        b"m" | b"l" | b"c" | b"v" | b"y" | b"h" | b"re"
    )
}

fn ends_path(op: &Op) -> bool {
    matches!(
        op.name.as_slice(),
        b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"n"
    )
}

fn places_text(op: &Op) -> bool {
    matches!(op.name.as_slice(), b"Td" | b"TD" | b"Tm" | b"T*")
}

/// The stream without what is hidden, or `None` when nothing is.
fn without(
    ops: Vec<Op>,
    layers: &Layers,
    lists: Lists<'_, '_>,
    found: &mut Found,
) -> Clear<Option<Vec<Op>>> {
    // Letters that limit what is shown after them.
    let clips = ops.iter().any(|o| o.name == b"Tr" && o.number(0) >= 4.0);
    let mut out: Vec<Op> = Vec::with_capacity(ops.len());
    let mut marks: Vec<Mark> = Vec::new();
    let mut inside: Vec<Op> = Vec::new();
    let mut touched: BTreeSet<usize> = BTreeSet::new();
    let mut changed = false;
    let mut path = false;
    // What follows a hidden word in the same line begins where that ended.
    let mut lost = false;
    for op in ops {
        let hidden = marks.last().is_some_and(|m| m.hidden);
        match op.name.as_slice() {
            b"BMC" | b"BDC" => {
                let layer = if hidden {
                    None
                } else {
                    layers.from(&op, lists)?
                };
                let hidden = hidden || layer.is_some();
                marks.push(Mark {
                    hidden,
                    layer,
                    at: out.len(),
                });
                if hidden {
                    found.note(&op, lists);
                    changed = true;
                } else {
                    out.push(op);
                }
            }
            b"EMC" => {
                let Some(mark) = marks.pop() else {
                    out.push(op);
                    continue;
                };
                if let Some(layer) = mark.layer {
                    if inside.iter().any(Op::draws) {
                        touched.extend(marks.iter().map(|m| m.at));
                        found.layers.insert(layer);
                    }
                    let (left, moved) = left_over(std::mem::take(&mut inside), &mut path, clips)?;
                    out.extend(left);
                    lost = moved.unwrap_or(lost);
                } else if !mark.hidden {
                    out.push(op);
                }
            }
            _ if hidden => {
                found.note(&op, lists);
                inside.push(op);
            }
            b"Do" => {
                let layer = match op.called() {
                    Some(name) => layers.over_drawing(name, lists)?,
                    None => None,
                };
                if let Some(layer) = layer {
                    found.note(&op, lists);
                    found.layers.insert(layer);
                    touched.extend(marks.iter().map(|m| m.at));
                    changed = true;
                } else {
                    out.push(op);
                }
            }
            b"BT" | b"ET" => {
                lost = false;
                out.push(op);
            }
            _ => {
                if is_path(&op) {
                    path = true;
                } else if ends_path(&op) {
                    path = false;
                } else if places_text(&op) || matches!(op.name.as_slice(), b"'" | b"\"") {
                    lost = false;
                } else if op.shows_text() && lost {
                    return Err(Unclear);
                }
                out.push(op);
            }
        }
    }
    if marks.iter().any(|m| m.hidden) {
        return Err(Unclear);
    }
    if !changed {
        return Ok(None);
    }
    // Words for reading aloud can repeat what was in them.
    for at in touched {
        words::silence(&mut out[at], lists, &mut found.words);
    }
    Ok(Some(out))
}

/// What a hidden part does to the things after it: colours, fonts and places. It draws nothing.
/// Also says whether the next letters begin where a hidden one ended, if it has any text.
type Left = (Vec<Op>, Option<bool>);

fn left_over(inside: Vec<Op>, path: &mut bool, clips: bool) -> Clear<Left> {
    // What is between a `q` and its `Q` does nothing to the rest.
    let mut ops: Vec<Op> = Vec::new();
    let mut open = Vec::new();
    for op in inside {
        match op.name.as_slice() {
            b"q" => {
                open.push(ops.len());
                ops.push(op);
            }
            b"Q" => match open.pop() {
                Some(at) => ops.truncate(at),
                None => ops.push(op),
            },
            _ => ops.push(op),
        }
    }
    let end = || Op::new(b"n", Vec::new());
    let next_line = || Op::new(b"T*", Vec::new());
    let mut out: Vec<Op> = Vec::new();
    let mut shape: Vec<Op> = Vec::new();
    let mut clip = None;
    let mut text = None;
    let mut lost = None;
    for op in ops {
        match op.name.as_slice() {
            _ if is_path(&op) => shape.push(op),
            b"W" | b"W*" => clip = Some(op),
            _ if ends_path(&op) => {
                if *path && !shape.is_empty() {
                    return Err(Unclear);
                }
                if let Some(clip) = clip.take() {
                    // Other shapes can be words.
                    if *path || shape.iter().any(|o| o.name != b"re") {
                        return Err(Unclear);
                    }
                    out.append(&mut shape);
                    out.push(clip);
                    out.push(end());
                } else if *path {
                    out.push(end());
                }
                *path = false;
                shape.clear();
            }
            b"BT" => {
                text = Some(out.len());
                lost = Some(false);
                out.push(op);
            }
            b"ET" => {
                lost = Some(false);
                let Some(at) = text.take() else {
                    out.push(op);
                    continue;
                };
                // Its places mean nothing after it, but the distance of lines does.
                let ops: Vec<Op> = out.drain(at..).collect();
                out.extend(ops.into_iter().filter_map(|op| match op.name.as_slice() {
                    b"TD" => Some(Op::new(b"TL", vec![PdfVal::Real(-op.number(1))])),
                    _ => op.sets().then_some(op),
                }));
            }
            _ if op.shows_text() => {
                if clips {
                    return Err(Unclear);
                }
                if op.name == b"\"" {
                    for (name, at) in [(b"Tw", 0), (b"Tc", 1)] {
                        out.push(Op::new(name, vec![PdfVal::Real(op.number(at))]));
                    }
                }
                if matches!(op.name.as_slice(), b"'" | b"\"") {
                    out.push(next_line());
                }
                lost = Some(true);
            }
            _ if places_text(&op) => {
                lost = Some(false);
                out.push(op);
            }
            b"q" | b"Q" | b"cm" | b"d0" | b"d1" => out.push(op),
            _ if op.sets() => out.push(op),
            _ => {}
        }
    }
    if !shape.is_empty() || clip.is_some() {
        return Err(Unclear);
    }
    Ok((out, lost))
}

fn written(ops: &[Op]) -> Vec<u8> {
    let mut out = Vec::new();
    for op in ops {
        op.write(&mut out);
    }
    out
}

/// A file without what is on layers that are off.
pub(super) struct Cleared {
    pub(super) doc: Document,
    pub(super) bytes: Vec<u8>,
    /// What went, as in [`Change`].
    pub(super) gone: BTreeSet<u32>,
    pub(super) prints: HashSet<[u8; 32]>,
    pub(super) words: BTreeSet<String>,
    /// How many layers had something.
    pub(super) layers: usize,
    /// The pages that cannot be cleared.
    pub(super) bad: BTreeSet<usize>,
}

/// Whether a file has something on a layer that is off.
pub(super) fn has_any(doc: &Document) -> Outcome<bool> {
    let Some(layers) = Layers::read(doc) else {
        return Ok(false);
    };
    // The changed pages are all held until the end.
    bounds::check(doc)?;
    let mut change = Change::new(doc, &[])?;
    let found = take_out(&mut change, &layers, &BTreeSet::new())?;
    Ok(!found.is_nothing())
}

/// Takes what is on layers that are off out of everything that draws.
fn take_out(change: &mut Change<'_>, layers: &Layers, flat: &BTreeSet<usize>) -> Outcome<Found> {
    let doc = change.doc;
    let limits = doc.limits();
    let mut found = Found::default();
    let mut bad = BTreeSet::new();
    for (page, raw) in doc.raw_pdf().pages().iter().enumerate() {
        let lists = [raw.resources()];
        if flat.contains(&page) || !layers.matters(&lists) {
            continue;
        }
        let ops = shown_content(raw, limits)
            .and_then(|data| parse(&data, limits))
            .map_err(|_| Unclear);
        match ops.and_then(|ops| without(ops, layers, &lists, &mut found)) {
            Ok(None) => {}
            Ok(Some(ops)) => {
                let (_, (id, gen)) = change.page(page)?;
                let content = packed(PdfVal::Dict(Vec::new()), written(&ops), limits);
                let content = change.builder.try_add_object(content)?;
                if let Some(mut dict) = change.dict(id, gen)? {
                    dict.dict_set(b"Contents", PdfVal::obj_ref(content));
                    change.put(id, gen, dict);
                }
                found.pages.insert(page);
            }
            Err(Unclear) => {
                bad.insert(page);
            }
        }
    }
    let objects: Vec<Object<'_>> = doc.raw_pdf().objects().into_iter().collect();
    let letters: HashSet<Id> = objects
        .iter()
        .filter_map(|o| match o {
            Object::Dict(d) => d.get::<Dict<'_>>(b"CharProcs"),
            _ => None,
        })
        .flat_map(|l| {
            let of = |k| l.get::<Stream<'_>>(&k).map(|s| s.obj_id());
            l.keys().filter_map(of).collect::<Vec<_>>()
        })
        .collect();
    let own = lists_of(doc);
    // One without lists of its own can be drawn anywhere.
    let all: Vec<&Resources<'_>> = own
        .iter()
        .chain(doc.raw_pdf().pages().iter().map(|p| p.resources()))
        .collect();
    let any = layers.matters(&all);
    let mut unclear: BTreeSet<u32> = BTreeSet::new();
    for object in &objects {
        let Object::Stream(s) = object else { continue };
        let (dict, id) = (s.dict(), s.obj_id());
        let form = dict.get::<Name<'_>>(b"Subtype").as_deref() == Some(b"Form".as_slice())
            || dict.contains_key(b"BBox");
        if let Some(layer) = layers.over(dict) {
            if form {
                if drawing_data(s, limits).is_some_and(|data| data.is_empty()) {
                    continue;
                }
                found.looks.insert(id.obj_number);
                found.layers.insert(layer);
                // It can be one of several looks of a comment that is shown.
                let rest: &[&[u8]] = &[
                    b"Length",
                    b"Filter",
                    b"DecodeParms",
                    b"DL",
                    b"Resources",
                    b"PieceInfo",
                ];
                let dict = convert_dict_preserving_refs(dict, limits.max_depth, rest)?;
                let gen = checked_pdf_gen(id.gen_number)?;
                change.put(id.obj_number, gen, packed(dict, Vec::new(), limits));
            } else {
                found.removed.insert(id.obj_number);
            }
            continue;
        }
        if !(form || dict.contains_key(b"PatternType") || letters.contains(&id)) || !any {
            continue;
        }
        let own = dict.get::<Dict<'_>>(b"Resources").map(Resources::new);
        let one = own.as_ref().map(|own| [own]);
        let lists = one.as_ref().map_or(&all[..], |own| &own[..]);
        if !layers.matters(lists) {
            continue;
        }
        let most = limits.max_total_decompressed_bytes;
        let data = match decode_stream_bounded(s, limits, most, None, true, None) {
            Ok((Some(data), _)) => data,
            // It is packed as a picture. No app can show it.
            Ok((None, _)) | Err(StreamDecodeErr::ImageTooLarge) => continue,
            Err(_) => {
                unclear.insert(id.obj_number);
                continue;
            }
        };
        let ops = parse(&data, limits).map_err(|_| Unclear);
        match ops.and_then(|ops| without(ops, layers, lists, &mut found)) {
            Ok(None) => {}
            Ok(Some(ops)) => {
                let packing: &[&[u8]] = &[b"Length", b"Filter", b"DecodeParms", b"DL"];
                let dict = convert_dict_preserving_refs(dict, limits.max_depth, packing)?;
                let gen = checked_pdf_gen(id.gen_number)?;
                change.put(id.obj_number, gen, packed(dict, written(&ops), limits));
                found.removed.insert(id.obj_number);
                found.drawings = true;
            }
            Err(Unclear) => {
                unclear.insert(id.obj_number);
            }
        }
    }
    if !unclear.is_empty() {
        let mut drawn_by: BTreeMap<u32, bool> = unclear.iter().map(|n| (*n, false)).collect();
        for page in 0..doc.page_count() {
            let on = drawn::Drawn::on(doc, |p| p == page);
            for (n, seen) in &mut drawn_by {
                if on.objects.contains(n) || !on.unread.is_empty() {
                    *seen = true;
                    if !flat.contains(&page) {
                        bad.insert(page);
                    }
                }
            }
        }
        // Those that nothing draws have to go whole.
        found
            .looks
            .extend(drawn_by.iter().filter(|(_, seen)| !**seen).map(|(n, _)| *n));
    }
    found.bad = bad;
    Ok(found)
}

/// `None` when nothing is hidden that way. `flat` are the pages that become a picture.
pub(super) fn clear(
    doc: &Document,
    base: &[u8],
    flat: &BTreeSet<usize>,
) -> Outcome<Option<Cleared>> {
    let Some(layers) = Layers::read(doc) else {
        return Ok(None);
    };
    let mut change = Change::new(doc, base)?;
    let mut found = take_out(&mut change, &layers, flat)?;
    if found.is_nothing() {
        return Ok(None);
    }
    let gone = drawn::with_parts(doc, &found.removed, &found.looks);
    let mut prints = drawn::prints(doc, &gone);
    drawn::without_new(&mut prints, change.builder.objects().values());
    let bytes = if change.updates.is_empty() && change.builder.objects().is_empty() {
        base.to_vec()
    } else {
        change.write()?
    };
    let new = Document::open(bytes.clone(), doc.limits())?;
    // Everything that was shown still is, where it was, and nothing else.
    for page in 0..doc.page_count() {
        let looks = || can_be_looked_at(doc, page) && calls::same_on(doc, &new, page);
        if !flat.contains(&page) && !looks() {
            found.bad.insert(page);
            continue;
        }
        if (found.drawings || found.pages.contains(&page)) && !flat.contains(&page) {
            let (Some(before), Some(after)) = (
                read_letters(doc, page, None),
                read_letters(&new, page, None),
            ) else {
                found.bad.insert(page);
                continue;
            };
            let same = before.iter().zip(&after).all(|(a, b)| same_letter(a, b));
            if before.len() != after.len() || !same {
                found.bad.insert(page);
            }
        }
    }
    Ok(Some(Cleared {
        doc: new,
        bytes,
        gone,
        prints,
        words: found.words,
        layers: found.layers.len(),
        bad: found.bad,
    }))
}
