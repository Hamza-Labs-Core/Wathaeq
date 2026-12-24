// SPDX-License-Identifier: MPL-2.0
//! Comments and form fields that nobody can see. What is on layers that are off is taken out
//! before: see [`super::layers`].
//!
//! A field can have a value and no box on any page,
//! and a box or a comment can be hidden. Nobody can mark those, so they go from the whole file
//! unless the person keeps them.

use super::content::overlap;
use super::layers::{has_any, Layers};
use super::{shown_part, Change, Outcome, Which};
use crate::document::Document;
use crate::writer::PdfVal;
use crate::Error;
use hayro_interpret::kurbo::Rect as Area;
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, Stream};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// What a field says about itself, besides its name.
const SAYS: [&[u8]; 10] = [
    b"V", b"DV", b"RV", b"I", b"Opt", b"TU", b"MK", b"AP", b"A", b"AA",
];

/// Whether an annotation is hidden, or not shown on the screen.
fn has_flag(annot: &Dict<'_>) -> bool {
    annot.get::<i32>(b"F").unwrap_or(0) & (2 | 32) != 0
}

/// The same for a comment.
fn is_hidden(annot: &Dict<'_>) -> bool {
    has_flag(&first_of(annot))
}

/// Whether a comment has no size, or lies beyond `edge`.
pub(super) fn is_nowhere(annot: &Dict<'_>, edge: Option<&Area>) -> bool {
    let place = first_of(annot).get::<[f64; 4]>(b"Rect");
    place.is_none_or(|r| {
        let r = Area::from_points((r[0], r[1]), (r[2], r[3]));
        r.area() <= 0.0 || edge.is_some_and(|edge| !overlap(&r, edge))
    })
}

/// The comment that an answer belongs to. Answers have the flag or no size in some apps, and are
/// shown with it.
fn first_of<'a>(annot: &Dict<'a>) -> Dict<'a> {
    let mut annot = annot.clone();
    for _ in 0..64 {
        match annot.get::<Dict<'_>>(b"IRT") {
            Some(before) => annot = before,
            None => break,
        }
    }
    annot
}

/// The boxes of the form on the pages.
#[derive(Default)]
struct Boxes {
    /// By number, and whether anybody can see it.
    on: BTreeMap<u32, (u16, bool)>,
    /// The fields with a visible box that has no number of its own.
    direct: BTreeSet<u32>,
}

#[derive(Default)]
struct Found {
    /// It has a box on a page.
    placed: bool,
    /// Somebody can see one.
    shown: bool,
    /// Something was taken out that is not counted yet.
    lost: bool,
}

/// Whether [`super::extras`] has to name them.
pub(super) fn has_hidden(doc: &Document) -> Outcome<bool> {
    if has_any(doc)? {
        return Ok(true);
    }
    let mut change = Change::new(doc, &[])?;
    change.hide(true);
    change.conceal(&BTreeSet::new(), &BTreeSet::new())?;
    Ok(change.counts.hidden > 0)
}

impl<'a> Change<'a> {
    /// Whether what nobody can see goes as well.
    pub(super) fn hide(&mut self, hidden: bool) {
        self.hidden = hidden;
        self.layers = Layers::read(self.doc).filter(|_| hidden);
    }

    /// Nobody can see this box of the form.
    fn no_box(&self, annot: &Dict<'a>) -> bool {
        let layers = self.layers.as_ref();
        has_flag(annot) || layers.is_some_and(|l| l.hides_annotation(annot))
    }

    /// Nobody can see this comment.
    pub(super) fn is_unseen(&self, annot: &Dict<'a>) -> bool {
        let layers = self.layers.as_ref();
        is_hidden(annot) || layers.is_some_and(|l| l.hides_annotation(annot))
    }

    /// `changed` are the pages that were already looked at, and `flat` those that are only a
    /// picture now.
    pub(super) fn conceal(
        &mut self,
        changed: &BTreeSet<usize>,
        flat: &BTreeSet<usize>,
    ) -> Outcome<()> {
        if !self.hidden {
            return Ok(());
        }
        let mut boxes = Boxes::default();
        for (page, raw) in self.doc.raw_pdf().pages().iter().enumerate() {
            let annots = raw.raw().get::<Array<'_>>(b"Annots");
            let Some(annots) = annots.filter(|_| !flat.contains(&page)) else {
                continue;
            };
            if !changed.contains(&page) {
                let (_, (id, gen)) = self.page(page)?;
                if let Some(mut dict) = self.dict(id, gen)? {
                    if self.erase_annotations(page, &[], &mut dict, Which::Hidden)? {
                        self.put(id, gen, dict);
                    }
                }
            }
            let visible = shown_part(raw);
            for item in annots.raw_iter() {
                let (id, annot) = match item {
                    MaybeRef::Ref(r) => (Some(r), self.xref().get::<Dict<'_>>(r.into())),
                    MaybeRef::NotRef(Object::Dict(d)) => (None, Some(d)),
                    MaybeRef::NotRef(_) => (None, None),
                };
                let Some(annot) = annot else { continue };
                let kind = annot.get::<Name<'_>>(b"Subtype");
                if kind.as_deref() != Some(b"Widget".as_slice()) {
                    continue;
                }
                let shown = annot.get::<[f64; 4]>(b"Rect").is_some_and(|r| {
                    let r = Area::from_points((r[0], r[1]), (r[2], r[3]));
                    r.area() > 0.0 && overlap(&r, &visible) && !self.no_box(&annot)
                });
                match id {
                    Some(r) if self.updates.get(&r.obj_number) == Some(&PdfVal::Null) => {}
                    Some(r) => {
                        let gen = crate::writer::checked_pdf_gen(r.gen_number)?;
                        let slot = boxes.on.entry(r.obj_number).or_insert((gen, false));
                        slot.1 |= shown;
                    }
                    None => {
                        let owner = annot.get_ref(b"Parent").filter(|_| shown);
                        boxes.direct.extend(owner.map(|r| r.obj_number));
                    }
                }
            }
        }

        let mut seen = HashSet::new();
        if let Some((at, mut form)) = self.form()? {
            let fields = self.without(form.dict_get(b"Fields"), 0)?;
            let mut gone = BTreeSet::new();
            for field in &fields {
                if let PdfVal::Ref(n, g) = field {
                    if !self.settle(*n, *g, &boxes, &mut seen, false, 0)?.placed {
                        gone.insert(*n);
                    }
                }
            }
            if !gone.is_empty() {
                let stays = |v: &PdfVal| !v.as_ref_num().is_some_and(|n| gone.contains(&n));
                let left = fields.into_iter().filter(stays).collect();
                form.dict_set(b"Fields", PdfVal::Array(left));
                if form.dict_get(b"CO").is_some() {
                    let mut order = self.without(form.dict_get(b"CO"), 0)?;
                    order.retain(|v| match v {
                        PdfVal::Ref(n, _) => self.updates.get(n) != Some(&PdfVal::Null),
                        _ => false,
                    });
                    form.dict_set(b"CO", PdfVal::Array(order));
                }
                self.put_form(at, form)?;
            }
        }
        // Boxes that the form does not know.
        for (&id, &(gen, shown)) in &boxes.on {
            if shown || seen.contains(&id) {
                continue;
            }
            let mut top = (id, gen);
            for _ in 0..self.limits.max_depth {
                let dict = self.dict(top.0, top.1)?;
                match dict.as_ref().and_then(|d| d.dict_get(b"Parent")) {
                    Some(PdfVal::Ref(n, g)) => top = (*n, *g),
                    _ => break,
                }
            }
            for (n, g) in [top, (id, gen)] {
                if !seen.contains(&n) {
                    self.settle(n, g, &boxes, &mut seen, false, 0)?;
                }
            }
        }
        Ok(())
    }

    /// Takes what a field says out of it when nobody can see it, and the whole field when it has
    /// no box. `signs` for the field of a signature, which is no longer valid anyway.
    fn settle(
        &mut self,
        id: u32,
        gen: u16,
        boxes: &Boxes,
        seen: &mut HashSet<u32>,
        signs: bool,
        depth: usize,
    ) -> Outcome<Found> {
        if depth > self.limits.max_depth {
            return Err(Error::BudgetExceeded("a form with too many levels".into()).into());
        }
        if !seen.insert(id) {
            // It is in the form twice, and was looked at the first time.
            let gone = self.updates.get(&id) == Some(&PdfVal::Null);
            return Ok(Found {
                placed: !gone,
                shown: !gone,
                lost: false,
            });
        }
        let Some(mut dict) = self.dict(id, gen)? else {
            return Ok(Found::default());
        };
        let signs = match dict.dict_get(b"FT") {
            Some(kind) => *kind == PdfVal::name(b"Sig"),
            None => signs,
        };
        let own = boxes.on.get(&id).map(|b| b.1);
        let direct = boxes.direct.contains(&id);
        let mut found = Found {
            placed: own.is_some() || direct,
            shown: own == Some(true) || direct,
            lost: false,
        };
        let kids = self.without(dict.dict_get(b"Kids"), 0)?;
        let before = kids.len();
        let mut left = Vec::with_capacity(before);
        for kid in kids {
            // One without a number cannot be on a page.
            let PdfVal::Ref(n, g) = kid else {
                found.lost = true;
                continue;
            };
            let inner = self.settle(n, g, boxes, seen, signs, depth + 1)?;
            found.placed |= inner.placed;
            found.shown |= inner.shown;
            found.lost |= inner.lost;
            if inner.placed {
                left.push(kid);
            }
        }
        let mut changed = left.len() != before;
        if changed {
            dict.dict_set(b"Kids", PdfVal::Array(left));
        }
        if !found.shown || own == Some(false) {
            let mut said = false;
            // The value of a field that is shown in another box stays.
            let of_box: &[&[u8]] = &[b"MK", b"AP", b"A", b"AA"];
            let keys = if found.shown { of_box } else { &SAYS[..] };
            for key in keys {
                said |= dict.dict_remove(key).is_some();
            }
            if said {
                self.note_look(id, gen);
                found.lost = true;
                changed = true;
            }
        }
        let named = dict.dict_get(b"T").is_some() || depth == 0;
        if found.lost && named {
            self.counts.hidden += usize::from(!signs);
            found.lost = false;
        }
        if !found.placed {
            self.put(id, gen, PdfVal::Null);
        } else if changed {
            self.put(id, gen, dict);
        }
        Ok(found)
    }

    /// Notes what an annotation looks like, because it goes.
    pub(super) fn note_look(&mut self, id: u32, gen: u16) {
        let id = hayro_syntax::object::ObjectIdentifier::new(id, i32::from(gen));
        if let Some(annot) = self.xref().get::<Dict<'_>>(id) {
            self.note_look_of(&annot);
        }
    }

    pub(super) fn note_look_of(&mut self, annot: &Dict<'_>) {
        let icons = annot.get::<Dict<'_>>(b"MK");
        for key in [b"I".as_slice(), b"RI", b"IX"] {
            let icon = icons.as_ref().and_then(|d| d.get::<Stream<'_>>(key));
            self.looks.extend(icon.map(|s| s.obj_id().obj_number));
        }
        let Some(looks) = annot.get::<Dict<'_>>(b"AP") else {
            return;
        };
        for key in [b"N".as_slice(), b"R", b"D"] {
            match looks.get::<Object<'_>>(key) {
                Some(Object::Stream(s)) => {
                    self.looks.insert(s.obj_id().obj_number);
                }
                Some(Object::Dict(states)) => {
                    for state in states.keys() {
                        let s = states.get::<Stream<'_>>(&state);
                        self.looks.extend(s.map(|s| s.obj_id().obj_number));
                    }
                }
                _ => {}
            }
        }
    }
}
