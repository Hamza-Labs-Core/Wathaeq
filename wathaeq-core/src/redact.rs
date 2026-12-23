// SPDX-License-Identifier: MPL-2.0
//! Remove what lies in marked areas from a document, for good.
//!
//! The result is a new file. The letters, pictures and drawings in the areas are taken out of the
//! page contents, comments and form fields that reach into them are removed, and a black box is
//! drawn in their place. The file is then written anew, so no earlier version of it stays inside.
//! Before it is given back, the pages are read again: nothing may be left in an area, and what
//! was beside it must still be where it was.

mod content;

use crate::document::{Document, Rect};
use crate::limits::Limits;
use crate::marks::with_followers;
use crate::pages::EditSession;
use crate::protect::Protection;
use crate::writer::{
    checked_pdf_gen, convert_dict_preserving_refs, convert_maybe_ref_preserving,
    inspect_pdf_base_xref, IncrementalWriter, PdfBuilder, PdfVal, SaveMode, SaveOptions,
};
use crate::Error;
use content::{balanced, look, overlap, packed, tidied, Eraser, Seen, State};
use hayro_interpret::kurbo::Rect as Area;
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::xref::XRef;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::sync::Arc;

/// A part of a page to be removed, as it is shown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RedactArea {
    /// The page, from 0.
    pub page: usize,
    /// The part of it.
    pub rect: Rect,
}

/// What was taken out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Letters, spaces included.
    pub letters: usize,
    /// Pictures, whole or in part.
    pub pictures: usize,
    /// Pictures that were removed whole although only a part was marked.
    pub whole_pictures: usize,
    /// Lines and shapes.
    pub drawings: usize,
    /// Shapes that were removed whole although only a part was marked.
    pub whole_drawings: usize,
    /// Comments, links and other things on top of the page.
    pub comments: usize,
    /// Form fields.
    pub fields: usize,
}

/// A document without what was marked.
#[derive(Debug, Clone)]
pub struct Redacted {
    /// The new file. It has the passwords of the session, or none.
    pub bytes: Vec<u8>,
    /// What was taken out.
    pub counts: Counts,
    /// A picture or drawing that was removed is also used in another place, where it stays.
    pub elsewhere: bool,
}

/// Why nothing was removed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RedactError {
    /// Nothing was marked.
    Nothing,
    /// The contents of this page, from 0, cannot be read well enough to be sure.
    Unreadable(usize),
    /// After removing, this page, from 0, was not what it should be.
    Unsure(usize),
    /// Any other reason.
    Other(Error),
}

impl From<Error> for RedactError {
    fn from(e: Error) -> Self {
        Self::Other(e)
    }
}

impl fmt::Display for RedactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nothing => write!(f, "nothing is marked"),
            Self::Unreadable(p) => write!(f, "page {} cannot be read well enough", p + 1),
            Self::Unsure(p) => write!(f, "page {} did not come out right", p + 1),
            Self::Other(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for RedactError {}

type Outcome<T> = std::result::Result<T, RedactError>;
/// The number of an object, if it has one of its own, and what it holds.
type Form = (Option<(u32, u16)>, PdfVal);

/// [`EditSession::redact`] for a document that is already open. The new file gets `protection`.
pub fn redact(
    doc: Arc<Document>,
    areas: &[RedactArea],
    protection: Option<Protection>,
    allow_decrypt: bool,
) -> Outcome<Redacted> {
    let mut edit = EditSession::try_from_document(doc, Vec::new())?;
    edit.protect(protection)?;
    edit.redact(areas, allow_decrypt)
}

impl EditSession {
    /// A new file of the document as it is now, without what is in `areas`. This session and its
    /// file stay as they are.
    pub fn redact(&self, areas: &[RedactArea], allow_decrypt: bool) -> Outcome<Redacted> {
        if areas.is_empty() {
            return Err(RedactError::Nothing);
        }
        let options = SaveOptions {
            mode: SaveMode::Compact,
            allow_decrypt,
        };
        let limits = self.limits();
        let base = self.save_open(options)?;
        let doc = Document::open(base.clone(), limits)?;
        let mut marked: BTreeMap<usize, Vec<Area>> = BTreeMap::new();
        for area in areas {
            let quad = doc.display_quad(area.page, area.rect)?;
            let (xs, ys) = (
                [quad[0], quad[2], quad[4], quad[6]],
                [quad[1], quad[3], quad[5], quad[7]],
            );
            let least = |v: [f64; 4]| v.into_iter().fold(f64::INFINITY, f64::min);
            let most = |v: [f64; 4]| v.into_iter().fold(f64::NEG_INFINITY, f64::max);
            let r = Area::new(least(xs), least(ys), most(xs), most(ys));
            if !(r.is_finite() && r.width() > 0.0 && r.height() > 0.0) {
                return Err(RedactError::Nothing);
            }
            marked.entry(area.page).or_default().push(r);
        }

        let mut change = Change::new(&doc, &base)?;
        for (&page, areas) in &marked {
            change.erase_page(page, areas)?;
        }
        change.tidy_other_pages(&marked)?;
        let removed = change.prints();
        let counts = change.counts;
        let bytes = change.write()?;

        // Written anew, so that the version before the change is not in the file.
        let changed = Document::open(bytes.clone(), limits)?;
        let bytes = EditSession::try_from_document(changed.into(), bytes)?.save_open(options)?;
        let new = Document::open(bytes.clone(), limits)?;
        if new.page_count() != doc.page_count() {
            return Err(RedactError::Unsure(0));
        }
        for (&page, areas) in &marked {
            check_page(&doc, &new, page, areas)?;
        }
        let elsewhere = !removed.is_empty()
            && new
                .raw_pdf()
                .objects()
                .into_iter()
                .any(|o| matches!(o, Object::Stream(s) if removed.contains(&print(&s))));
        let bytes = match self.protection() {
            Some(protection) => {
                let mut edit = EditSession::try_from_document(new.into(), bytes)?;
                edit.protect(Some(protection.clone()))?;
                edit.save_bytes_with_options(options)?
            }
            None => bytes,
        };
        Ok(Redacted {
            bytes,
            counts,
            elsewhere,
        })
    }
}

fn check_page(old: &Document, new: &Document, page: usize, areas: &[Area]) -> Outcome<()> {
    let unsure = RedactError::Unsure(page);
    let read = |doc: &Document| {
        let pages = doc.raw_pdf().pages();
        let raw = pages.get(page)?;
        let mut seen = Seen {
            areas,
            letters: Vec::new(),
        };
        look(
            raw.xref(),
            raw.page_stream().unwrap_or_default(),
            raw.resources(),
            &mut seen,
        );
        Some(seen.letters)
    };
    let (Some(before), Some(after)) = (read(old), read(new)) else {
        return Err(unsure);
    };
    let kept: Vec<_> = before.iter().filter(|l| !l.3).collect();
    let same = kept.len() == after.len()
        && kept
            .iter()
            .zip(&after)
            .all(|(a, b)| a.0 == b.0 && !b.3 && a.1.distance(b.1) <= 0.05 + a.2.abs() * 0.01);
    if same {
        Ok(())
    } else {
        Err(unsure)
    }
}

fn print(s: &Stream<'_>) -> [u8; 32] {
    Sha256::digest(s.raw_data()).into()
}

/// One revision that takes things out.
struct Change<'a> {
    doc: &'a Document,
    base: &'a [u8],
    limits: Limits,
    info: crate::security::BaseXrefInfo,
    builder: PdfBuilder,
    updates: BTreeMap<u32, PdfVal>,
    gens: std::collections::HashMap<u32, u16>,
    removed: BTreeSet<u32>,
    counts: Counts,
    names: usize,
}

impl<'a> Change<'a> {
    fn new(doc: &'a Document, base: &'a [u8]) -> Outcome<Self> {
        let limits = doc.limits();
        let info = inspect_pdf_base_xref(doc.raw_pdf(), limits)?;
        Ok(Self {
            doc,
            base,
            limits,
            builder: PdfBuilder::try_with_start_after(info.max_obj_id)?,
            updates: BTreeMap::new(),
            gens: info.obj_gens.clone(),
            info,
            removed: BTreeSet::new(),
            counts: Counts::default(),
            names: 0,
        })
    }

    fn xref(&self) -> &'a XRef {
        self.doc.raw_pdf().xref()
    }

    /// A dictionary as it is after the changes so far.
    fn dict(&self, id: u32, gen: u16) -> Outcome<Option<PdfVal>> {
        if let Some(val) = self.updates.get(&id) {
            return Ok(matches!(val, PdfVal::Dict(_)).then(|| val.clone()));
        }
        let id = ObjectIdentifier::new(id, i32::from(gen));
        Ok(match self.xref().get::<Dict<'_>>(id) {
            Some(d) => Some(convert_dict_preserving_refs(
                &d,
                self.limits.max_depth,
                &[],
            )?),
            None => None,
        })
    }

    fn put(&mut self, id: u32, gen: u16, val: PdfVal) {
        self.gens.entry(id).or_insert(gen);
        self.updates.insert(id, val);
    }

    fn page(&self, page: usize) -> Outcome<(&'a hayro_syntax::page::Page<'a>, (u32, u16))> {
        let raw = self
            .doc
            .raw_pdf()
            .pages()
            .get(page)
            .ok_or(RedactError::Unreadable(page))?;
        let id = raw.raw().obj_id().ok_or(RedactError::Unreadable(page))?;
        Ok((raw, (id.obj_number, checked_pdf_gen(id.gen_number)?)))
    }

    fn erase_page(&mut self, page: usize, areas: &[Area]) -> Outcome<()> {
        let (raw, (id, gen)) = self.page(page)?;
        let report = crate::preflight::preflight_page(raw, self.limits, None)?;
        if report.has_text_violation() {
            return Err(RedactError::Unreadable(page));
        }
        let refused: HashSet<u32> = report.refused_images.iter().map(|i| i.obj_number).collect();
        let data = raw.page_stream().unwrap_or_default();
        let res = raw.resources();
        let mut eraser = Eraser {
            xref: raw.xref(),
            limits: self.limits,
            page,
            areas,
            builder: &mut self.builder,
            counts: &mut self.counts,
            removed: &mut self.removed,
            refused: &refused,
            names: self.names,
        };
        let changed = eraser.erase(data, res, &State::default(), 0)?;
        let resources = match &changed {
            Some(changed) => Some(eraser.resources(res, changed)?),
            None => None,
        };
        self.names = eraser.names;

        let mut dict = convert_dict_preserving_refs(
            raw.raw(),
            self.limits.max_depth,
            // A small picture of the page, and notes other apps keep about it.
            &[b"Thumb", b"PieceInfo", b"Metadata", b"StructParents"],
        )?;
        let mut content = b"q\n".to_vec();
        match changed {
            Some(changed) => content.extend(changed.content),
            None => content.extend(balanced(data, self.limits)?),
        }
        content.extend_from_slice(b"\nQ\nq 0 g\n");
        for r in areas {
            let line = format!(
                "{:.3} {:.3} {:.3} {:.3} re\n",
                r.x0,
                r.y0,
                r.width(),
                r.height()
            );
            content.extend_from_slice(line.as_bytes());
        }
        content.extend_from_slice(b"f\nQ\n");
        let stream = packed(PdfVal::Dict(Vec::new()), content, self.limits);
        let stream = self.builder.try_add_object(stream)?;
        dict.dict_set(b"Contents", PdfVal::obj_ref(stream));
        if let Some(resources) = resources {
            dict.dict_set(b"Resources", resources);
        }
        self.erase_annotations(page, areas, &mut dict)?;
        self.put(id, gen, dict);
        Ok(())
    }

    /// Comments, links and fields that reach into an area go whole, with their replies.
    fn erase_annotations(&mut self, page: usize, areas: &[Area], dict: &mut PdfVal) -> Outcome<()> {
        let (raw, _) = self.page(page)?;
        let Some(annots) = raw.raw().get::<Array<'_>>(b"Annots") else {
            return Ok(());
        };
        let mut hit = BTreeSet::new();
        let mut items = Vec::new();
        for (index, item) in annots.raw_iter().enumerate() {
            let annot = match &item {
                MaybeRef::Ref(r) => self.xref().get::<Dict<'_>>((*r).into()),
                MaybeRef::NotRef(Object::Dict(d)) => Some(d.clone()),
                MaybeRef::NotRef(_) => None,
            };
            let kind = annot.as_ref().and_then(|a| a.get::<Name<'_>>(b"Subtype"));
            let rect = annot.as_ref().and_then(|a| a.get::<[f64; 4]>(b"Rect"));
            if let Some(r) = rect.filter(|_| kind.as_deref() != Some(b"Popup")) {
                let r = Area::from_points((r[0], r[1]), (r[2], r[3]));
                if areas.iter().any(|a| overlap(&r, a)) {
                    hit.insert(index);
                }
            }
            let widget = kind.as_deref() == Some(b"Widget");
            items.push((
                convert_maybe_ref_preserving(item, 0, self.limits.max_depth)?,
                widget,
            ));
        }
        if hit.is_empty() {
            return Ok(());
        }
        let all = with_followers(self.doc, page, &hit);
        let mut kept = Vec::new();
        let mut fields = Vec::new();
        for (index, (val, widget)) in items.into_iter().enumerate() {
            if !all.contains(&index) {
                kept.push(val);
                continue;
            }
            if widget {
                self.counts.fields += 1;
            } else if hit.contains(&index) {
                self.counts.comments += 1;
            }
            if let PdfVal::Ref(n, g) = val {
                if widget {
                    fields.push((n, g));
                } else {
                    self.put(n, g, PdfVal::Null);
                }
            }
        }
        dict.dict_set(b"Annots", PdfVal::Array(kept));
        for (n, g) in fields {
            self.erase_field(n, g)?;
        }
        self.erase_form_copy()
    }

    /// Removes one box of a form, and the field with its value when that was its last box.
    fn erase_field(&mut self, mut id: u32, mut gen: u16) -> Outcome<()> {
        for _ in 0..self.limits.max_depth {
            let parent = self
                .dict(id, gen)?
                .and_then(|d| d.dict_get(b"Parent").cloned());
            self.put(id, gen, PdfVal::Null);
            let Some(PdfVal::Ref(p, pg)) = parent else {
                break;
            };
            let Some(mut dict) = self.dict(p, pg)? else {
                break;
            };
            let kids = self.without(dict.dict_get(b"Kids"), id)?;
            let last = kids.is_empty();
            dict.dict_set(b"Kids", PdfVal::Array(kids));
            self.put(p, pg, dict);
            if !last {
                return Ok(());
            }
            (id, gen) = (p, pg);
        }
        let Some((at, form)) = self.form()? else {
            return Ok(());
        };
        let mut form = form;
        for key in [b"Fields".as_slice(), b"CO"] {
            if form.dict_get(key).is_some() {
                let left = self.without(form.dict_get(key), id)?;
                form.dict_set(key, PdfVal::Array(left));
            }
        }
        self.put_form(at, form)
    }

    /// Some forms keep all values a second time, in a form of their own.
    fn erase_form_copy(&mut self) -> Outcome<()> {
        if self.counts.fields == 0 {
            return Ok(());
        }
        if let Some((at, mut form)) = self.form()? {
            if form.dict_remove(b"XFA").is_some() {
                self.put_form(at, form)?;
            }
        }
        Ok(())
    }

    /// The entries of an array, which can be an object of its own, without one of them.
    fn without(&self, val: Option<&PdfVal>, id: u32) -> Outcome<Vec<PdfVal>> {
        let items = match val {
            Some(PdfVal::Array(items)) => items.clone(),
            Some(PdfVal::Ref(n, g)) => {
                let id = ObjectIdentifier::new(*n, i32::from(*g));
                match self.xref().get::<Array<'_>>(id) {
                    Some(array) => array
                        .raw_iter()
                        .map(|i| convert_maybe_ref_preserving(i, 0, self.limits.max_depth))
                        .collect::<crate::Result<_>>()?,
                    None => Vec::new(),
                }
            }
            _ => Vec::new(),
        };
        Ok(items
            .into_iter()
            .filter(|v| v.as_ref_num() != Some(id))
            .collect())
    }

    /// The form of the document, and its own object number when it has one.
    fn form(&self) -> Outcome<Option<Form>> {
        let root = self.xref().root_id();
        let Some(root) = self.dict(root.obj_number, checked_pdf_gen(root.gen_number)?)? else {
            return Ok(None);
        };
        Ok(match root.dict_get(b"AcroForm") {
            Some(PdfVal::Ref(n, g)) => self.dict(*n, *g)?.map(|d| (Some((*n, *g)), d)),
            Some(d @ PdfVal::Dict(_)) => Some((None, d.clone())),
            _ => None,
        })
    }

    fn put_form(&mut self, at: Option<(u32, u16)>, form: PdfVal) -> Outcome<()> {
        if let Some((n, g)) = at {
            self.put(n, g, form);
            return Ok(());
        }
        let root = self.xref().root_id();
        let gen = checked_pdf_gen(root.gen_number)?;
        if let Some(mut dict) = self.dict(root.obj_number, gen)? {
            dict.dict_set(b"AcroForm", form);
            self.put(root.obj_number, gen, dict);
        }
        Ok(())
    }

    /// Pages often share one list of pictures. A page that lists a removed one without showing it
    /// would keep it in the file.
    fn tidy_other_pages(&mut self, marked: &BTreeMap<usize, Vec<Area>>) -> Outcome<()> {
        if self.removed.is_empty() {
            return Ok(());
        }
        for page in 0..self.doc.page_count() {
            if marked.contains_key(&page) {
                continue;
            }
            let (raw, (id, gen)) = self.page(page)?;
            let data = raw.page_stream().unwrap_or_default();
            // A page that is too long to be read stays as it is, and the check at the end says so.
            let Ok(Some(resources)) = tidied(data, raw.resources(), &self.removed, self.limits)
            else {
                continue;
            };
            if let Some(mut dict) = self.dict(id, gen)? {
                dict.dict_set(b"Resources", resources);
                self.put(id, gen, dict);
            }
        }
        Ok(())
    }

    /// What the removed pictures and drawings look like in the file.
    fn prints(&self) -> HashSet<[u8; 32]> {
        self.doc
            .raw_pdf()
            .objects()
            .into_iter()
            .filter_map(|o| match o {
                Object::Stream(s) if self.removed.contains(&s.obj_id().obj_number) => {
                    Some(print(&s))
                }
                _ => None,
            })
            .collect()
    }

    fn write(mut self) -> Outcome<Vec<u8>> {
        for (&id, val) in self.builder.objects() {
            self.updates.insert(id, val.clone());
        }
        let root = self.xref().root_id();
        let root_ref = (root.obj_number, checked_pdf_gen(root.gen_number)?);
        let info_ref = match self.info.info_ref {
            Some(r) => Some((r.obj_number, checked_pdf_gen(r.gen_number)?)),
            None => None,
        };
        Ok(IncrementalWriter {
            base_bytes: self.base,
            obj_gens: &self.gens,
            root_ref,
            info_ref,
            prev_max_id: self.info.max_obj_id,
            prev_xref_offset: self.info.startxref_offset,
            base_uses_xref_stream: self.info.uses_xref_stream,
            ids: self.info.ids.as_ref(),
        }
        .write_exact(&self.updates)?)
    }
}
