// SPDX-License-Identifier: MPL-2.0
//! Remove what lies in marked areas from a document, for good.
//!
//! The result is a new file. The letters, pictures and drawings in the areas are taken out of the
//! page contents, comments and form fields that reach into them are removed, and a black box is
//! drawn in their place. What the file keeps besides its pages and could repeat them (document
//! information, the reading structure, scripts, names of places) is left out. The file is then
//! written anew, so no earlier version of it stays inside.
//! Before it is given back, the pages are read again: nothing may be left in an area, and what
//! was beside it must still be where it was.
//! A page that cannot be read well enough is refused, unless the person agrees that it becomes a
//! picture: see [`RedactOptions::pictures`].

/// Remove hidden drawing operations before the final compact copy. Never publish
/// the intermediate revision, which still contains the original streams.
pub(crate) fn clear_layers(doc: &Document, base: &[u8]) -> Outcome<Option<Vec<u8>>> {
    bounds::check(doc)?;
    let Some(cleaned) = layers::clear(doc, base, &BTreeSet::new())? else {
        return Ok(None);
    };
    if !cleaned.bad.is_empty() {
        return Err(RedactError::Unreadable(cleaned.bad.into_iter().collect()));
    }
    let tidy = drawn::tidy(&cleaned.doc, &cleaned.bytes, &cleaned.gone, &cleaned.prints)?;
    Ok(Some(tidy.unwrap_or(cleaned.bytes)))
}

mod bounds;
pub(crate) mod calls;
mod cff;
mod content;
mod drawn;
mod edge;
mod flat;
mod fonts;
mod hidden;
pub(crate) mod layers;
pub(crate) mod needed;
pub(crate) mod paper;
mod scrub;
mod tall;
mod tidy;
mod words;

use crate::document::{Document, Rect};
use crate::limits::Limits;
use crate::marks::with_followers;
use crate::pages::EditSession;
use crate::preflight::{preflight_page, PreflightViolation};
use crate::protect::Protection;
use crate::writer::{
    checked_pdf_gen, convert_dict_preserving_refs, convert_maybe_ref_preserving,
    inspect_pdf_base_xref, IncrementalWriter, PdfBuilder, PdfVal, SaveMode, SaveOptions,
    Written,
};
use crate::Error;
use content::{balanced, look, overlap, packed, Eraser, Seen, State};
pub use flat::{DrawPage, PagePicture};
use fonts::Loader;
use hayro_interpret::kurbo::Rect as Area;
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::xref::XRef;
use needed::shown_content;
use scrub::Keep;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::sync::Arc;
pub use tall::{text_marks, text_strips};

/// A part of a page to be removed, as it is shown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RedactArea {
    /// The page, from 0.
    pub page: usize,
    /// The part of it.
    pub rect: Rect,
}

impl RedactArea {
    fn is_on(&self, pages: usize) -> bool {
        let Rect { x, y, w, h } = self.rect;
        self.page < pages && [x, y, w, h].iter().all(|side| side.is_finite()) && w >= 0. && h >= 0.
    }
}

/// Places that are marked to be blacked out, and what goes with them, as a copy of unsaved changes
/// keeps them. Pages in the lists go by their own numbers, which stay when pages move.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PendingMarks {
    /// The places, in the order they were marked.
    pub areas: Vec<RedactArea>,
    /// How many of them each step marked, so that one step takes them away again.
    pub steps: Vec<usize>,
    /// How many marks were removed from a page because it changed.
    pub lost: Vec<(u64, usize)>,
    /// Search results were marked.
    pub looked: bool,
    /// Pages where something that was looked for may be divided.
    pub divided: Vec<u64>,
    /// Pages that there was no time to look at.
    pub unchecked: Vec<u64>,
}

impl PendingMarks {
    /// Whether every mark is a place on one of so many pages, and belongs to a step.
    pub(crate) fn fits(&self, pages: usize) -> bool {
        let steps = self
            .steps
            .iter()
            .try_fold(0usize, |all, n| all.checked_add(*n));
        steps == Some(self.areas.len()) && self.areas.iter().all(|area| area.is_on(pages))
    }

    /// Without what does not fit, which nobody could read again.
    pub(crate) fn fitting(mut self, pages: usize) -> Self {
        if !self.fits(pages) {
            let before = self.areas.len();
            self.areas.retain(|area| area.is_on(pages));
            self.steps = vec![self.areas.len()];
            self.steps.retain(|step| *step > 0);
            let left = self.areas.len();
            tracing::warn!(before, left, "marks to black out did not fit the pages");
        }
        self
    }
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
    /// Form fields with a box in another place, which is empty now.
    pub emptied: usize,
    /// Things on the marked pages that lie outside the part that is shown.
    pub outside: usize,
    /// Surfaces and lines that run through a marked area and stay as they are.
    pub through: usize,
    /// Attached files.
    pub attachments: usize,
    /// Pages that became a picture.
    pub flat_pages: usize,
    /// Form fields and comments in the whole file that nobody could see.
    pub hidden: usize,
    /// Layers that were off and had something on them.
    pub layers: usize,
}

/// What the person decides before anything is removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RedactOptions {
    /// Keep the outline. It is not searched, and headings in it can repeat what was marked.
    pub keep_outline: bool,
    /// Keep the attached files. They are not searched.
    pub keep_attachments: bool,
    /// Keep form fields and comments that nobody can see, and what is on layers that are off. They
    /// are not searched.
    pub keep_hidden: bool,
    /// Pages, from 0, that may become a picture because [`RedactError::Unreadable`] named them.
    pub pictures: BTreeSet<usize>,
    /// The new file of a locked one may be without a password.
    pub allow_decrypt: bool,
}

/// What a file has besides its pages that is left out unless [`RedactOptions`] keeps it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Extras {
    /// It has an outline.
    pub outline: bool,
    /// It has attached files.
    pub attachments: bool,
    /// It has form fields with a value, comments, or something on a layer, that nobody can see.
    pub hidden: bool,
}

/// Looks for what [`Extras`] lists.
pub fn extras(doc: &Document) -> Extras {
    let catalog = doc
        .raw_pdf()
        .xref()
        .get::<Dict<'_>>(doc.raw_pdf().xref().root_id());
    let outline = catalog
        .and_then(|c| c.get::<Dict<'_>>(b"Outlines"))
        .is_some_and(|o| o.contains_key(b"First"));
    let attachments = doc
        .raw_pdf()
        .objects()
        .into_iter()
        .any(|o| holds_file(&o, 0));
    Extras {
        outline,
        attachments,
        // What cannot be read may be there.
        hidden: hidden::has_hidden(doc).unwrap_or(true),
    }
}

fn holds_file(object: &Object<'_>, depth: usize) -> bool {
    let direct = |item: MaybeRef<Object<'_>>| match item {
        MaybeRef::NotRef(o) => depth < 16 && holds_file(&o, depth + 1),
        MaybeRef::Ref(_) => false,
    };
    let dict = |d: &Dict<'_>| {
        d.get::<Dict<'_>>(b"EF").is_some() && (d.contains_key(b"F") || d.contains_key(b"UF"))
            || d.entries().any(|(_, v)| direct(v))
    };
    match object {
        Object::Dict(d) => dict(d),
        Object::Stream(s) => dict(s.dict()),
        Object::Array(a) => a.raw_iter().any(direct),
        _ => false,
    }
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
    /// Something could not be read to its end, so the file may hold content of deleted pages.
    pub unclear: bool,
}

/// Why nothing was removed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RedactError {
    /// Nothing was marked.
    Nothing,
    /// The contents of these pages, from 0, cannot be read well enough to be sure. They can
    /// become pictures instead: see [`RedactOptions::pictures`].
    Unreadable(Vec<usize>),
    /// A part of this page, from 0, cannot be drawn, so it cannot become a picture either.
    NotDrawn(usize),
    /// Something in the file unpacks to more than the limits allow, or in a way that nobody can
    /// foresee. It would have to be passed over, so nothing was done.
    TooLarge,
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
            Self::Unreadable(pages) => {
                let pages: Vec<_> = pages.iter().map(|p| (p + 1).to_string()).collect();
                write!(f, "cannot read well enough: page {}", pages.join(", "))
            }
            Self::NotDrawn(p) => write!(f, "page {} cannot be drawn whole", p + 1),
            Self::TooLarge => write!(f, "a part of the file is too large to be read safely"),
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
    options: &RedactOptions,
    draw: Option<&DrawPage<'_>>,
) -> Outcome<Redacted> {
    let mut edit = EditSession::try_from_document(doc, Vec::new())?;
    edit.protect(protection)?;
    edit.redact(areas, options, draw)
}

impl EditSession {
    /// A new file of the document as it is now, without what is in `areas`. This session and its
    /// file stay as they are. `draw` is only needed for pages that become pictures.
    pub fn redact(
        &self,
        areas: &[RedactArea],
        options: &RedactOptions,
        draw: Option<&DrawPage<'_>>,
    ) -> Outcome<Redacted> {
        if areas.is_empty() {
            return Err(RedactError::Nothing);
        }
        let save = SaveOptions {
            mode: SaveMode::Compact,
            allow_decrypt: options.allow_decrypt,
        };
        let limits = self.limits();
        let base = match self.save_open(save) {
            Ok(base) => base,
            Err(error) => {
                // What is too large can also be in the way there, and then that is the reason.
                if matches!(error, Error::InvalidPdf(_) | Error::BudgetExceeded(_)) {
                    for source in self.active_source_indices() {
                        bounds::check(&self.sources[source])?;
                    }
                }
                return Err(error.into());
            }
        };
        let whole = Document::open(base.clone(), limits)?;
        // Before anything is read: what cannot be read must not be taken for empty.
        bounds::check(&whole)?;
        let flat: BTreeSet<usize> = options
            .pictures
            .iter()
            .copied()
            .filter(|p| *p < whole.page_count())
            .collect();
        // Nobody could mark what is on layers that are off, so it goes first.
        let cleared = if options.keep_hidden {
            None
        } else {
            layers::clear(&whole, &base, &flat)?
        };
        let (doc, base) = match &cleared {
            Some(new) => (&new.doc, new.bytes.as_slice()),
            None => (&whole, base.as_slice()),
        };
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

        let mut change = Change::new(doc, base)?;
        change.hide(!options.keep_hidden);
        let mut fonts = Loader::new();
        // All pages that need an answer are named at once.
        let mut bad: BTreeSet<usize> = BTreeSet::new();
        if let Some(cleared) = &cleared {
            bad.extend(&cleared.bad);
            change.words.extend(cleared.words.iter().cloned());
            change.counts.layers = cleared.layers;
        }
        for (&page, areas) in marked.iter().filter(|(p, _)| !flat.contains(p)) {
            let before = change.counts;
            match change.erase_page(page, areas, &mut fonts) {
                Err(RedactError::Unreadable(_) | RedactError::Other(Error::BudgetExceeded(_))) => {
                    bad.insert(page);
                    change.counts = before;
                    change.empty_page(page)?;
                }
                other => other?,
            }
        }
        for &page in &flat {
            let boxes: Vec<RedactArea> = areas.iter().filter(|a| a.page == page).copied().collect();
            let marked = marked.get(&page).map_or(&[][..], Vec::as_slice);
            let draw = draw.ok_or(RedactError::NotDrawn(page))?;
            change.flatten(page, &boxes, marked, &whole, draw)?;
            let all = drawn::all_on(doc, page)?;
            change.words.extend(words::on_page(doc, page, &all));
            change.removed.extend(all);
            change.counts.flat_pages += 1;
        }
        let touched: BTreeSet<usize> = marked.keys().chain(&flat).copied().collect();
        change.conceal(&touched, &flat)?;
        change.leave_out(Keep {
            outline: options.keep_outline,
            attachments: options.keep_attachments,
        })?;
        let removed = drawn::with_parts(doc, &change.removed, &change.looks);
        let mut prints = drawn::prints(doc, &removed);
        drawn::without_new(&mut prints, change.builder.objects().values());
        let mut gone: BTreeSet<u32> = removed.union(&change.unused).copied().collect();
        if let Some(cleared) = &cleared {
            prints.extend(&cleared.prints);
            gone.extend(&cleared.gone);
        }
        let counts = change.counts;
        let said = std::mem::take(&mut change.words);
        let mut bytes = change.write()?;
        let mut changed = Document::open(bytes.clone(), limits)?;
        if let Some(tidy) = drawn::tidy(&changed, &bytes, &gone, &prints)? {
            changed = Document::open(tidy.clone(), limits)?;
            bytes = tidy;
        }

        // Written anew, so that the version before the change is not in the file.
        let cleaned = fonts::clean(&whole, &changed, &bytes, &touched, &flat)?;
        bad.extend(cleaned.failed);
        prints.extend(cleaned.letters);
        if !bad.is_empty() {
            return Err(RedactError::Unreadable(bad.into_iter().collect()));
        }
        let (changed, bytes) = match cleaned.bytes {
            Some(bytes) => (Document::open(bytes.clone(), limits)?, bytes),
            None => (changed, bytes),
        };
        let Written { bytes, unclear } =
            EditSession::try_from_document(changed.into(), bytes)?.save_checked(save)?;
        let new = Document::open(bytes.clone(), limits)?;
        if new.page_count() != doc.page_count() {
            return Err(RedactError::Unsure(0));
        }
        let mut pages: BTreeSet<usize> = cleaned.pages.union(&touched).copied().collect();
        if cleared.is_some() {
            // Nothing that was shown may go with what was hidden.
            pages.extend(0..whole.page_count());
        }
        for page in pages {
            if flat.contains(&page) {
                if !flat::is_flat(&new, page) {
                    return Err(RedactError::Unsure(page));
                }
            } else if !check_page(&whole, &new, page, marked.get(&page).map(Vec::as_slice)) {
                bad.insert(page);
            }
        }
        if !bad.is_empty() {
            return Err(RedactError::Unreadable(bad.into_iter().collect()));
        }
        let first = touched.first().copied().unwrap_or(0);
        let elsewhere = drawn::check(&new, &prints, &cleaned.files, first)?;
        words::check(&new, &said, &touched)?;
        let bytes = match self.protection() {
            Some(protection) => {
                let mut edit = EditSession::try_from_document(new.into(), bytes)?;
                edit.protect(Some(protection.clone()))?;
                edit.save_bytes_with_options(save)?
            }
            None => bytes,
        };
        Ok(Redacted {
            bytes,
            counts,
            elsewhere,
            unclear,
        })
    }
}

/// Whether a page has all letters it should have, where they were, and no other. `None` when
/// nothing was marked on it.
fn check_page(old: &Document, new: &Document, page: usize, areas: Option<&[Area]>) -> bool {
    let read = |doc| read_letters(doc, page, areas);
    let (Some(before), Some(after)) = (read(old), read(new)) else {
        return false;
    };
    let kept: Vec<_> = before.iter().filter(|l| !l.gone).collect();
    kept.len() == after.len() && kept.iter().zip(&after).all(|(a, b)| same_letter(a, b))
}

/// Every letter that a page shows. `areas` are the marked ones.
fn read_letters(
    doc: &Document,
    page: usize,
    areas: Option<&[Area]>,
) -> Option<Vec<content::Drawn>> {
    if !can_be_looked_at(doc, page) {
        return None;
    }
    let pages = doc.raw_pdf().pages();
    let raw = pages.get(page)?;
    let all = Area::new(-1e7, -1e7, 1e7, 1e7);
    let mut seen = Seen {
        areas: areas.unwrap_or_default(),
        visible: areas.map_or(all, |_| shown_part(raw)),
        frames: Vec::new(),
        letters: Vec::new(),
        most: doc.limits().max_ops_per_page,
        full: false,
    };
    let data = shown_content(raw, doc.limits()).ok()?;
    look(raw.xref(), &data, raw.resources(), &mut seen);
    (!seen.full).then_some(seen.letters)
}

/// Whether a page can be drawn to look at it. A few drawings that show each other often are more
/// than anybody can wait for. Finding out unpacks all that is on the page, so it is done once for
/// each page of a document.
fn can_be_looked_at(doc: &Document, page: usize) -> bool {
    doc.can_look(page, || {
        let limits = doc.limits();
        let raw = doc.raw_pdf().pages().get(page);
        raw.and_then(|raw| preflight_page(raw, limits, None).ok())
            .is_some_and(|report| {
                report.total_ops <= limits.max_ops_per_page
                    && !report.violations.contains(&PreflightViolation::XObjectDepth)
            })
    })
}

/// Whether it is the same letter in the same place.
fn same_letter(a: &content::Drawn, b: &content::Drawn) -> bool {
    // What follows a gap moves to a whole point.
    let near = 0.55 + a.size.abs() * 0.01;
    let moved = a.at - b.at;
    let shape = [
        a.ink.x0 - b.ink.x0,
        a.ink.y0 - b.ink.y0,
        a.ink.x1 - b.ink.x1,
        a.ink.y1 - b.ink.y1,
    ];
    a.text == b.text
        && moved.x.abs() <= near
        && moved.y.abs() <= near
        && shape.iter().all(|d| d.abs() < 1.5)
}

/// The part of the page that is shown.
fn shown_part(page: &hayro_syntax::page::Page<'_>) -> Area {
    let r = page.intersected_crop_box();
    if r.width() > 0.0 && r.height() > 0.0 {
        Area::new(r.x0, r.y0, r.x1, r.y1)
    } else {
        Area::new(-1e7, -1e7, 1e7, 1e7)
    }
}

/// The black boxes. The marks of words end where their letters do, which would tell their width
/// exactly, so the boxes end on whole points, and those that touch become one.
fn boxes(areas: &[Area]) -> Vec<Area> {
    let mut boxes: Vec<Area> = Vec::new();
    let mut sorted: Vec<Area> = areas
        .iter()
        .map(|r| {
            let (x0, y0) = (r.x0.round(), r.y0.round());
            Area::new(
                x0,
                y0,
                r.x1.round().max(x0 + 1.0),
                r.y1.round().max(y0 + 1.0),
            )
        })
        .collect();
    sorted.sort_by(|a, b| a.y0.total_cmp(&b.y0).then(a.x0.total_cmp(&b.x0)));
    for r in sorted {
        match boxes.last_mut() {
            Some(last) if last.y0 == r.y0 && last.y1 == r.y1 && r.x0 - last.x1 <= 2.0 => {
                last.x1 = last.x1.max(r.x1);
            }
            _ => boxes.push(r),
        }
    }
    boxes
}

fn print(s: &Stream<'_>) -> [u8; 32] {
    Sha256::digest(s.raw_data()).into()
}

/// A box of a form, on its own or together with its field.
fn is_widget(dict: &PdfVal) -> bool {
    dict.dict_get(b"Subtype") == Some(&PdfVal::name(b"Widget")) || dict.dict_get(b"Rect").is_some()
}

/// Which annotations leave a page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
    /// Those in an area, and those that nobody can see.
    Marked,
    /// Only those that nobody can see.
    Hidden,
    /// All, but a value that has a box elsewhere stays.
    All,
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
    unused: BTreeSet<u32>,
    /// What removed annotations look like.
    looks: BTreeSet<u32>,
    /// What was kept for reading aloud beside something that went.
    words: BTreeSet<String>,
    /// What nobody can see goes as well.
    hidden: bool,
    layers: Option<layers::Layers>,
    counts: Counts,
    names: usize,
    /// How large the drawings are that were written anew.
    written: usize,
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
            unused: BTreeSet::new(),
            looks: BTreeSet::new(),
            words: BTreeSet::new(),
            hidden: false,
            layers: None,
            counts: Counts::default(),
            names: 0,
            written: 0,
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
            .ok_or(RedactError::Unsure(page))?;
        let id = raw.raw().obj_id().ok_or(RedactError::Unsure(page))?;
        Ok((raw, (id.obj_number, checked_pdf_gen(id.gen_number)?)))
    }

    fn erase_page(&mut self, page: usize, areas: &[Area], fonts: &mut Loader<'a>) -> Outcome<()> {
        let (raw, (id, gen)) = self.page(page)?;
        let report = preflight_page(raw, self.limits, None)?;
        if report.has_text_violation() {
            return Err(RedactError::Unreadable(vec![page]));
        }
        let refused: HashSet<u32> = report.refused_images.iter().map(|i| i.obj_number).collect();
        let data = shown_content(raw, self.limits)
            .map_err(|_| RedactError::Unreadable(vec![page]))?;
        let res = raw.resources();
        let mut eraser = Eraser {
            xref: raw.xref(),
            limits: self.limits,
            page,
            areas,
            visible: shown_part(raw),
            builder: &mut self.builder,
            counts: &mut self.counts,
            removed: &mut self.removed,
            unused: &mut self.unused,
            words: &mut self.words,
            paints: BTreeMap::new(),
            refused: &refused,
            names: self.names,
            written: &mut self.written,
            line: None,
            fonts,
        };
        let changed = eraser.erase(&data, res, &State::default(), 0)?;
        let resources = match &changed {
            Some(changed) => Some(eraser.resources(res, changed)?),
            None => None,
        };
        self.names = eraser.names;

        let mut dict = convert_dict_preserving_refs(raw.raw(), self.limits.max_depth, &[])?;
        scrub::page(&mut dict);
        let mut content = b"q\n".to_vec();
        match changed {
            Some(changed) => content.extend(changed.content),
            None => content.extend(balanced(&data, self.limits)?),
        }
        content.extend_from_slice(b"\nQ\nq 0 g\n");
        // Each on its own: as one shape, the whole part between them counts as painted.
        for r in boxes(areas) {
            let line = format!("{} {} {} {} re f\n", r.x0, r.y0, r.width(), r.height());
            content.extend_from_slice(line.as_bytes());
        }
        content.extend_from_slice(b"Q\n");
        let stream = packed(PdfVal::Dict(Vec::new()), content, self.limits);
        let stream = self.builder.try_add_object(stream)?;
        dict.dict_set(b"Contents", PdfVal::obj_ref(stream));
        if let Some(resources) = resources {
            dict.dict_set(b"Resources", resources);
        }
        self.erase_annotations(page, areas, &mut dict, Which::Marked)?;
        self.put(id, gen, dict);
        Ok(())
    }

    /// Comments, links and fields that reach into an area go whole, with their replies. True when
    /// any did.
    fn erase_annotations(
        &mut self,
        page: usize,
        areas: &[Area],
        dict: &mut PdfVal,
        which: Which,
    ) -> Outcome<bool> {
        let all = which == Which::All;
        let (raw, _) = self.page(page)?;
        let Some(annots) = raw.raw().get::<Array<'_>>(b"Annots") else {
            return Ok(false);
        };
        let visible = shown_part(raw);
        let mut hit = BTreeSet::new();
        let mut outside = BTreeSet::new();
        let mut hidden = BTreeSet::new();
        let mut items = Vec::new();
        for (index, item) in annots.raw_iter().enumerate() {
            let annot = match &item {
                MaybeRef::Ref(r) => self.xref().get::<Dict<'_>>((*r).into()),
                MaybeRef::NotRef(Object::Dict(d)) => Some(d.clone()),
                MaybeRef::NotRef(_) => None,
            };
            let kind = annot.as_ref().and_then(|a| a.get::<Name<'_>>(b"Subtype"));
            let rect = annot.as_ref().and_then(|a| a.get::<[f64; 4]>(b"Rect"));
            let widget = kind.as_deref() == Some(b"Widget");
            let popup = kind.as_deref() == Some(b"Popup");
            // The boxes of the form with a number are looked at with their fields.
            let looks = !popup && !(widget && matches!(item, MaybeRef::Ref(_)));
            // Beyond the edge of a marked page everything goes, whatever the person keeps.
            let edge = (which == Which::Hidden).then_some(&visible);
            let unseen = |a: &Dict<'a>| self.is_unseen(a) || !widget && hidden::is_nowhere(a, edge);
            if self.hidden && looks && annot.as_ref().is_some_and(unseen) {
                hit.insert(index);
                hidden.insert(index);
            } else if let Some(r) = rect.filter(|_| !popup && which != Which::Hidden) {
                let r = Area::from_points((r[0], r[1]), (r[2], r[3]));
                // One without a size is never shown, and only holds a signature.
                let sized = r.width() > 0.0 && r.height() > 0.0;
                if areas.iter().any(|a| overlap(&r, a)) {
                    hit.insert(index);
                } else if sized && !overlap(&r, &visible) {
                    hit.insert(index);
                    outside.insert(index);
                }
            }
            items.push((
                convert_maybe_ref_preserving(item, 0, self.limits.max_depth)?,
                widget,
                annot,
            ));
        }
        if hit.is_empty() && !all {
            return Ok(false);
        }
        let gone = with_followers(self.doc, page, &hit);
        let mut kept = Vec::new();
        let mut fields = Vec::new();
        let mut owners = BTreeSet::new();
        for (index, (val, widget, annot)) in items.into_iter().enumerate() {
            if all || gone.contains(&index) {
                if let Some(annot) = &annot {
                    self.note_look_of(annot);
                }
            }
            if !gone.contains(&index) {
                match val {
                    PdfVal::Ref(n, g) if all && widget => fields.push((n, g)),
                    PdfVal::Ref(n, g) if all => self.put(n, g, PdfVal::Null),
                    _ => kept.push(val),
                }
                continue;
            }
            if hidden.contains(&index) {
                self.counts.hidden += 1;
                if widget {
                    // Its field stays if it has another box.
                    continue;
                }
            } else if outside.contains(&index) {
                self.counts.outside += 1;
            } else if widget {
                self.counts.fields += 1;
            } else if hit.contains(&index) {
                self.counts.comments += 1;
            }
            let id = match &val {
                PdfVal::Ref(n, g) => Some((*n, *g)),
                val => match val.dict_get(b"Parent") {
                    Some(PdfVal::Ref(n, g)) if widget => {
                        owners.insert(self.owner(*n, *g)?);
                        None
                    }
                    _ => None,
                },
            };
            if let Some((n, g)) = id {
                if widget {
                    owners.insert(self.owner(n, g)?);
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
        for (n, g) in owners {
            let button = self.is_button(n, g)?;
            self.counts.emptied += usize::from(self.empty(n, g, button, 0)?);
        }
        Ok(true)
    }

    /// The part of the form that holds the value of a box: the field itself, or what is above it.
    fn owner(&self, mut id: u32, mut gen: u16) -> Outcome<(u32, u16)> {
        let mut field = None;
        for _ in 0..self.limits.max_depth {
            let Some(dict) = self.dict(id, gen)? else {
                break;
            };
            let holds = [b"V".as_slice(), b"DV", b"RV"]
                .iter()
                .any(|k| dict.dict_get(k).is_some());
            let named = dict.dict_get(b"T").is_some();
            if holds && field.is_some() {
                return Ok((id, gen));
            }
            if named && field.is_none() {
                field = Some((id, gen));
                if holds {
                    break;
                }
            }
            match dict.dict_get(b"Parent") {
                Some(PdfVal::Ref(n, g)) => (id, gen) = (*n, *g),
                _ => break,
            }
        }
        Ok(field.unwrap_or((id, gen)))
    }

    fn is_button(&self, mut id: u32, mut gen: u16) -> Outcome<bool> {
        for _ in 0..self.limits.max_depth {
            let Some(dict) = self.dict(id, gen)? else {
                break;
            };
            if let Some(kind) = dict.dict_get(b"FT") {
                return Ok(*kind == PdfVal::name(b"Btn"));
            }
            match dict.dict_get(b"Parent") {
                Some(PdfVal::Ref(n, g)) => (id, gen) = (*n, *g),
                _ => break,
            }
        }
        Ok(false)
    }

    /// Takes the value out of what is left of a field. True when it still has a box.
    fn empty(&mut self, id: u32, gen: u16, button: bool, depth: usize) -> Outcome<bool> {
        if depth > self.limits.max_depth {
            return Err(Error::BudgetExceeded("a form with too many levels".into()).into());
        }
        let Some(mut dict) = self.dict(id, gen)? else {
            return Ok(false);
        };
        for key in [b"V".as_slice(), b"DV", b"RV", b"I"] {
            dict.dict_remove(key);
        }
        let mut boxes = is_widget(&dict);
        if boxes && button {
            if dict.dict_get(b"AS").is_some() {
                dict.dict_set(b"AS", PdfVal::name(b"Off"));
            }
        } else if boxes {
            dict.dict_remove(b"AP");
            self.note_look(id, gen);
        }
        let kids = self.without(dict.dict_get(b"Kids"), id)?;
        self.put(id, gen, dict);
        for kid in kids {
            if let PdfVal::Ref(n, g) = kid {
                boxes |= self.empty(n, g, button, depth + 1)?;
            }
        }
        Ok(boxes)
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

    /// What is not on the pages: see [`scrub`].
    fn leave_out(&mut self, keep: Keep) -> Outcome<()> {
        // Some forms keep all values a second time, in a form of their own.
        if let Some((at, mut form)) = self.form()? {
            if form.dict_remove(b"XFA").is_some() {
                self.put_form(at, form)?;
            }
        }
        let root = self.xref().root_id();
        let gen = checked_pdf_gen(root.gen_number)?;
        if let Some(mut dict) = self.dict(root.obj_number, gen)? {
            let names = match dict.dict_get(b"Names") {
                Some(PdfVal::Ref(n, g)) => self.dict(*n, *g)?,
                other => other.cloned(),
            };
            scrub::catalog(&mut dict, names, keep);
            self.put(root.obj_number, gen, dict);
        }
        if let Some(info) = self.info.info_ref {
            let gen = checked_pdf_gen(info.gen_number)?;
            self.put(info.obj_number, gen, PdfVal::Dict(Vec::new()));
        }
        let places = scrub::Places::read(self.xref(), keep, self.limits)?;
        let ids: Vec<(u32, u16)> = self.info.obj_gens.iter().map(|(n, g)| (*n, *g)).collect();
        for (id, gen) in ids {
            let mut val = match self.updates.get(&id) {
                Some(val) => val.clone(),
                None => {
                    let at = ObjectIdentifier::new(id, i32::from(gen));
                    match self.xref().get::<Object<'_>>(at) {
                        Some(o @ (Object::Dict(_) | Object::Array(_) | Object::Stream(_))) => {
                            let depth = self.limits.max_depth;
                            convert_maybe_ref_preserving(MaybeRef::NotRef(o), 0, depth)?
                        }
                        _ => continue,
                    }
                }
            };
            self.counts.attachments += usize::from(!keep.attachments) * scrub::files(&val);
            if scrub::is_script(&val) || !keep.attachments && scrub::is_attached_file(&val) {
                self.put(id, gen, PdfVal::Null);
            } else if scrub::scrub(&mut val, &places) {
                self.put(id, gen, val);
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

    /// A dictionary that can be an object of its own.
    fn resolved(&self, val: Option<&PdfVal>) -> Outcome<Option<PdfVal>> {
        match val {
            Some(PdfVal::Ref(n, g)) => self.dict(*n, *g),
            Some(val @ PdfVal::Dict(_)) => Ok(Some(val.clone())),
            _ => Ok(None),
        }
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

#[cfg(test)]
mod tests {
    use super::can_be_looked_at;
    use crate::{Document, Limits};
    use pdf_writer::{Pdf, Rect, Ref};

    #[test]
    fn a_page_is_checked_only_once() {
        let [catalog, tree, page] = [1, 2, 3].map(Ref::new);
        let mut pdf = Pdf::new();
        pdf.catalog(catalog).pages(tree);
        pdf.pages(tree).kids([page]).count(1);
        pdf.page(page)
            .parent(tree)
            .media_box(Rect::new(0.0, 0.0, 200.0, 200.0));
        let doc = Document::open(pdf.finish(), Limits::standalone()).unwrap();
        assert!(can_be_looked_at(&doc, 0));
        assert!(doc.can_look(0, || panic!("it is known already")));
        assert!(!can_be_looked_at(&doc, 1), "there is no such page");
    }
}
