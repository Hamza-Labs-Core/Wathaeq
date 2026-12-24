// SPDX-License-Identifier: MPL-2.0
//! A font often holds only the letters that a file uses. One that is in the font and nowhere in
//! the text must have been taken out, and its number can even tell where it was first used. So
//! every font that lost text is made anew: only with the letters that are still used, in an order
//! that does not depend on the text, and the text is written with the new numbers.

use super::cff;
use super::content::{packed, parse, reach, string_of, tables, Kind, Op, Used};
use super::drawn;
use super::{print, Change, RedactError};
use crate::document::Document;
use crate::limits::Limits;
use crate::writer::{convert_dict_preserving_refs, convert_maybe_ref_preserving, PdfVal};
use crate::{Error, Result};
use hayro_font::{CMapResolverFn, CharCode, Font, FontCache, FontGlyph, FontResolverFn, GlyphId};
use hayro_interpret::InterpreterSettings;
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::page::Resources;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

type Outcome<T> = std::result::Result<T, RedactError>;

/// Opens the fonts of a file, and says whether they can be trusted.
pub(super) struct Loader<'a> {
    cache: FontCache<'a>,
    /// Without fonts that take the place of others.
    strict: FontCache<'a>,
    fonts: FontResolverFn,
    none: FontResolverFn,
    cmaps: CMapResolverFn,
    known: HashMap<ObjectIdentifier, bool>,
}

impl<'a> Loader<'a> {
    pub(super) fn new() -> Self {
        let settings = InterpreterSettings::default();
        Self {
            cache: FontCache::new(),
            strict: FontCache::new(),
            fonts: settings.font_resolver,
            none: Arc::new(|_| None),
            cmaps: settings.cmap_resolver,
            known: HashMap::new(),
        }
    }

    fn load(&self, dict: &Dict<'a>) -> Option<Font<'a>> {
        self.cache.font(dict, &self.fonts, &self.cmaps)
    }

    /// The font as the file holds it, not one that is shown in its place.
    fn own(&self, dict: &Dict<'a>) -> Option<Font<'a>> {
        self.strict.font(dict, &self.none, &self.cmaps)
    }

    /// Whether the letters of this font are drawn where and as this app thinks.
    pub(super) fn sure(&mut self, dict: &Dict<'a>) -> bool {
        let id = dict.obj_id();
        if let Some(known) = id.and_then(|id| self.known.get(&id)) {
            return *known;
        }
        let drawn = dict.get::<Dict<'a>>(b"CharProcs").is_none_or(|letters| {
            letters.keys().all(|k| {
                let letter = letters.get::<Stream<'a>>(&k);
                letter.is_some_and(|s| s.decoded_data().is_ok())
            })
        });
        let sure = drawn
            && self.load(dict).is_some()
            && (font_file(dict).is_none() || self.own(dict).is_some());
        if let Some(id) = id {
            self.known.insert(id, sure);
        }
        sure
    }
}

fn descendant<'a>(font: &Dict<'a>) -> Option<Dict<'a>> {
    font.get::<Array<'a>>(b"DescendantFonts")?
        .iter::<Dict<'a>>()
        .next()
}

fn descriptor<'a>(font: &Dict<'a>) -> Option<Dict<'a>> {
    font.get::<Dict<'a>>(b"FontDescriptor")
        .or_else(|| descendant(font)?.get::<Dict<'a>>(b"FontDescriptor"))
}

const FILES: [&[u8]; 3] = [b"FontFile", b"FontFile2", b"FontFile3"];

fn font_file<'a>(font: &Dict<'a>) -> Option<Stream<'a>> {
    let descriptor = descriptor(font)?;
    FILES.iter().find_map(|k| descriptor.get::<Stream<'a>>(k))
}

/// Which font it is.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Key {
    Numbered(u32),
    /// Written where it is used, with a print of what it says.
    Direct([u8; 32]),
}

/// How a font is used in a file.
struct Use<'a> {
    dict: Dict<'a>,
    font: Option<Font<'a>>,
    /// Each code once, in the order of their first use.
    codes: Vec<CharCode>,
    seen: HashSet<CharCode>,
    count: u64,
    /// The pages with text in it.
    pages: BTreeSet<usize>,
    /// The pages that could use it.
    listed: BTreeSet<usize>,
}

/// The new codes for the old ones.
type Codes = HashMap<CharCode, Vec<u8>>;

/// Reads all text of a file, and writes it again if there are new codes.
struct Walk<'a, 'n> {
    limits: Limits,
    loader: Loader<'a>,
    fonts: BTreeMap<Key, Use<'a>>,
    page: usize,
    seen: HashSet<(
        ObjectIdentifier,
        usize,
        Option<Key>,
        Option<ObjectIdentifier>,
    )>,
    /// The pages that cannot be read to the end.
    unread: BTreeSet<usize>,
    /// The pages with text that has no font, or with something that is no picture and no drawing,
    /// so nothing is shown there.
    unshown: BTreeSet<usize>,
    new: Option<&'n BTreeMap<u32, Codes>>,
    /// The streams with new codes, and the pages they are on.
    streams: BTreeMap<u32, (Vec<u8>, BTreeSet<usize>)>,
    contents: BTreeMap<usize, Vec<u8>>,
}

impl<'a, 'n> Walk<'a, 'n> {
    /// All pages, or only one.
    fn of(doc: &'a Document, new: Option<&'n BTreeMap<u32, Codes>>, only: Option<usize>) -> Self {
        let mut walk = Self {
            limits: doc.limits(),
            loader: Loader::new(),
            fonts: BTreeMap::new(),
            page: 0,
            seen: HashSet::new(),
            unread: BTreeSet::new(),
            unshown: BTreeSet::new(),
            new,
            streams: BTreeMap::new(),
            contents: BTreeMap::new(),
        };
        for (i, page) in doc.raw_pdf().pages().iter().enumerate() {
            if only.is_some_and(|only| only != i) {
                continue;
            }
            walk.page = i;
            let data = page.page_stream().unwrap_or_default();
            let read = walk
                .stream(data, page.resources(), None, None, 0)
                .map(|new| {
                    if let Some(new) = new {
                        walk.contents.insert(i, new);
                    }
                })
                .and_then(|()| walk.annotations(page.raw()));
            if read.is_err() {
                walk.unread.insert(i);
            }
        }
        walk
    }

    fn annotations(&mut self, page: &Dict<'a>) -> Result<()> {
        let Some(annots) = page.get::<Array<'a>>(b"Annots") else {
            return Ok(());
        };
        let none = Resources::new(Dict::empty());
        for annot in annots.iter::<Object<'a>>() {
            let Object::Dict(annot) = annot else { continue };
            let Some(looks) = annot.get::<Dict<'a>>(b"AP") else {
                continue;
            };
            for key in [b"N".as_slice(), b"R", b"D"] {
                match looks.get::<Object<'a>>(key) {
                    Some(Object::Stream(s)) => self.inner(&s, &none, None, None, 0)?,
                    Some(Object::Dict(states)) => {
                        for state in states.keys() {
                            if let Some(s) = states.get::<Stream<'a>>(&state) {
                                self.inner(&s, &none, None, None, 0)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// The number of a font in a list, or what it says when it has none.
    fn key(&self, list: &Dict<'a>, name: &[u8]) -> Option<(Key, Dict<'a>)> {
        let dict = list.get::<Dict<'a>>(name)?;
        let key = match list.get_ref(name) {
            Some(r) => Key::Numbered(r.obj_number),
            None => Key::Direct(Sha256::digest(dict.data()).into()),
        };
        Some((key, dict))
    }

    fn used(&mut self, key: &Key, dict: Dict<'a>) -> &mut Use<'a> {
        let loader = &self.loader;
        self.fonts.entry(key.clone()).or_insert_with(|| Use {
            font: loader.load(&dict),
            dict,
            codes: Vec::new(),
            seen: HashSet::new(),
            count: 0,
            pages: BTreeSet::new(),
            listed: BTreeSet::new(),
        })
    }

    /// Reads a drawing. `around` is the last one with lists of its own.
    fn inner(
        &mut self,
        stream: &Stream<'a>,
        outer: &Resources<'a>,
        around: Option<ObjectIdentifier>,
        font: Option<Key>,
        depth: usize,
    ) -> Result<()> {
        let id = stream.obj_id();
        let own = stream.dict().get::<Dict<'a>>(b"Resources");
        let around = if own.is_some() { None } else { around };
        let first = self.seen.insert((id, self.page, font.clone(), around));
        if !first {
            return Ok(());
        }
        let data = stream
            .decoded_data()
            .map_err(|_| Error::InvalidPdf("a drawing cannot be read".into()))?;
        let own = own.map(Resources::new);
        let (res, around) = match &own {
            Some(own) => (own, Some(id)),
            None => (outer, around),
        };
        let Some(new) = self.stream(&data, res, around, font, depth + 1)? else {
            return Ok(());
        };
        let page = self.page;
        match self.streams.entry(id.obj_number) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert((new, BTreeSet::from([page])));
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                // It means one text here and another one there.
                if slot.get().0 != new {
                    return Err(Error::InvalidPdf("a drawing with two texts".into()));
                }
                slot.get_mut().1.insert(page);
            }
        }
        Ok(())
    }

    /// The same with new codes, if any changed.
    fn stream(
        &mut self,
        data: &[u8],
        res: &Resources<'a>,
        around: Option<ObjectIdentifier>,
        start: Option<Key>,
        depth: usize,
    ) -> Result<Option<Vec<u8>>> {
        if depth > self.limits.max_xobject_depth {
            return Err(Error::BudgetExceeded("too many drawings in others".into()));
        }
        let page = self.page;
        for name in res.fonts.keys() {
            if let Some((key, dict)) = self.key(&res.fonts, &name) {
                self.used(&key, dict).listed.insert(page);
            }
        }
        let mut ops = parse(data, self.limits)?;
        let mut font = start;
        let mut saved = Vec::new();
        let mut changed = false;
        for op in &mut ops {
            match op.name.as_slice() {
                b"q" => saved.push(font.clone()),
                b"Q" => font = saved.pop().unwrap_or(font),
                b"Tf" => {
                    font = None;
                    if let Some(PdfVal::Name(name)) = op.args.first() {
                        if let Some((key, dict)) = self.key(&res.fonts, name) {
                            self.letters(&key, &dict, res, around, depth)?;
                            font = Some(key);
                        }
                    }
                }
                b"gs" => {
                    let state = op
                        .called()
                        .and_then(|n| res.ext_g_states.get::<Dict<'a>>(n));
                    let Some(state) = state else { continue };
                    if let Some(list) = state.get::<Array<'a>>(b"Font") {
                        let id = match list.raw_iter().next() {
                            Some(MaybeRef::Ref(r)) => Some(r.obj_number),
                            _ => None,
                        };
                        if let Some(dict) = list.iter::<Dict<'a>>().next() {
                            let key = match id {
                                Some(id) => Key::Numbered(id),
                                None => Key::Direct(Sha256::digest(dict.data()).into()),
                            };
                            self.used(&key, dict.clone()).listed.insert(page);
                            self.letters(&key, &dict, res, around, depth)?;
                            font = Some(key);
                        }
                    }
                    let mask = state.get::<Dict<'a>>(b"SMask");
                    if let Some(group) = mask.and_then(|m| m.get::<Stream<'a>>(b"G")) {
                        self.inner(&group, res, around, None, depth)?;
                    }
                }
                b"scn" | b"SCN" => {
                    let tile = op.called().and_then(|n| res.patterns.get::<Stream<'a>>(n));
                    if let Some(tile) = tile {
                        self.inner(&tile, res, around, None, depth)?;
                    }
                }
                b"Do" => {
                    let object = op.called().and_then(|n| res.x_objects.get::<Stream<'a>>(n));
                    let kind = object
                        .as_ref()
                        .and_then(|o| o.dict().get::<Name<'_>>(b"Subtype"));
                    match (kind.as_deref(), object) {
                        (Some(b"Form"), Some(form)) => {
                            self.inner(&form, res, around, font.clone(), depth)?;
                        }
                        (Some(b"Image"), Some(_)) => {}
                        _ => {
                            self.unshown.insert(page);
                        }
                    }
                }
                _ if op.shows_text() => {
                    if let Some(key) = &font {
                        changed |= self.text(key, op)?;
                    }
                    let loaded = font.as_ref().and_then(|key| self.fonts.get(key));
                    if has_letters(op) && loaded.is_none_or(|used| used.font.is_none()) {
                        self.unshown.insert(page);
                    }
                }
                _ => {}
            }
        }
        if !changed {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(data.len());
        for op in &ops {
            op.write(&mut out);
        }
        Ok(Some(out))
    }

    /// Letters that the file draws by itself can hold text too.
    fn letters(
        &mut self,
        key: &Key,
        dict: &Dict<'a>,
        res: &Resources<'a>,
        around: Option<ObjectIdentifier>,
        depth: usize,
    ) -> Result<()> {
        let Some(letters) = dict.get::<Dict<'a>>(b"CharProcs") else {
            return Ok(());
        };
        let own = dict.get::<Dict<'a>>(b"Resources").map(Resources::new);
        // The lists of a font are like those of a drawing with its number.
        let place = match (&own, key) {
            (Some(_), Key::Numbered(n)) => Some(ObjectIdentifier::new(*n, 0)),
            _ => around,
        };
        let res = own.as_ref().unwrap_or(res);
        for name in letters.keys() {
            if let Some(letter) = letters.get::<Stream<'a>>(&name) {
                self.inner(&letter, res, place, None, depth)?;
            }
        }
        Ok(())
    }

    /// Notes the codes of one operator. True when it has new ones.
    fn text(&mut self, key: &Key, op: &mut Op) -> Result<bool> {
        let page = self.page;
        let new = match key {
            Key::Numbered(n) => self.new.and_then(|new| new.get(n)),
            Key::Direct(_) => None,
        };
        let Some(used) = self.fonts.get_mut(key) else {
            return Ok(false);
        };
        let mut changed = false;
        let mut one = |bytes: &mut Vec<u8>| -> Result<()> {
            if bytes.is_empty() {
                return Ok(());
            }
            used.pages.insert(page);
            let Some(font) = &used.font else {
                used.count += bytes.len() as u64;
                return Ok(());
            };
            let mut at = 0;
            let mut out = Vec::with_capacity(bytes.len());
            while at < bytes.len() {
                let code = font.read_code(bytes, at);
                at += usize::from(code.len.max(1));
                used.count += 1;
                if used.seen.insert(code) {
                    used.codes.push(code);
                }
                if let Some(new) = new {
                    let code = new
                        .get(&code)
                        .ok_or_else(|| Error::InvalidPdf("a letter without a code".into()))?;
                    out.extend_from_slice(code);
                }
            }
            if new.is_some() {
                changed |= out != *bytes;
                *bytes = out;
            }
            Ok(())
        };
        match op.args.last_mut() {
            Some(PdfVal::Array(items)) => {
                for item in items {
                    if let PdfVal::Str(bytes) = item {
                        one(bytes)?;
                    }
                }
            }
            Some(PdfVal::Str(bytes)) => one(bytes)?,
            _ => {}
        }
        Ok(changed)
    }
}

/// What came of it.
#[derive(Default)]
pub(super) struct Cleaned {
    /// The file with the new fonts, when some were changed.
    pub(super) bytes: Option<Vec<u8>>,
    /// The pages with new codes.
    pub(super) pages: BTreeSet<usize>,
    /// The pages with a font that cannot be changed safely.
    pub(super) failed: BTreeSet<usize>,
    /// The prints of the old files of the fonts. None of them may stay.
    pub(super) files: HashSet<[u8; 32]>,
    /// The same of single letters that are drawn by the file. They may, if another font has them.
    pub(super) letters: HashSet<[u8; 32]>,
}

/// Takes the letters that nobody uses any more out of every font that lost text between `old`
/// and `now`. `changed` are the pages something was taken out of, and `flat` those that are only
/// a picture now.
pub(super) fn clean(
    old: &Document,
    now: &Document,
    bytes: &[u8],
    changed: &BTreeSet<usize>,
    flat: &BTreeSet<usize>,
) -> Outcome<Cleaned> {
    let before = Walk::of(old, None, None);
    let after = Walk::of(now, None, None);
    let mut done = Cleaned::default();
    let mut lost: BTreeSet<u32> = BTreeSet::new();
    for (key, used) in &before.fonts {
        match key {
            Key::Numbered(n) => {
                // A drawing that is shown twice has its letters once here, and its two copies have
                // them twice, so the number of letters alone can be the same by chance.
                let same = after
                    .fonts
                    .get(key)
                    .is_some_and(|u| u.count == used.count && u.codes == used.codes);
                if !same && used.count > 0 {
                    lost.insert(*n);
                }
            }
            // It cannot be changed in one place for all.
            Key::Direct(_) => {
                let now = after.fonts.get(key);
                let same = now.is_some_and(|u| u.count == used.count && u.codes == used.codes);
                let touched = used.pages.iter().any(|p| changed.contains(p));
                if tells(&used.dict) && (touched || !same && used.count > 0) {
                    let pages = used.listed.union(&used.pages);
                    done.failed.extend(pages.filter(|p| !flat.contains(p)));
                }
            }
        }
    }
    if lost.is_empty() {
        return Ok(done);
    }
    done.failed.extend(&before.unread);
    done.failed.extend(&after.unread);
    done.failed.retain(|p| !flat.contains(p));

    let mut numbered = numbered(now);
    for (key, used) in &after.fonts {
        if let Key::Numbered(n) = key {
            numbered.entry(*n).or_insert_with(|| used.dict.clone());
        }
    }
    let related = related(&numbered, lost);
    let mut change = Change::new(now, bytes)?;
    let mut codes: BTreeMap<u32, Codes> = BTreeMap::new();
    for n in related.keys() {
        let Some(font) = numbered.get(n) else {
            continue;
        };
        done.files.extend(font_file(font).map(|f| print(&f)));
        if let Some(letters) = font.get::<Dict<'_>>(b"CharProcs") {
            let used = after.fonts.get(&Key::Numbered(*n));
            let kept: HashSet<_> = used.map_or_else(HashSet::new, |u| {
                let font = u.font.as_ref();
                let of = |code: &CharCode| match font?.glyph(font?.map_code(*code), *code) {
                    FontGlyph::Type3(g) => g.program().map(|p| p.obj_id()),
                    FontGlyph::Outline(_) => None,
                };
                u.codes.iter().filter_map(of).collect()
            });
            for name in letters.keys() {
                if let Some(letter) = letters.get::<Stream<'_>>(&name) {
                    if !kept.contains(&letter.obj_id()) {
                        done.letters.insert(print(&letter));
                    }
                }
            }
        }
    }
    for (n, id) in &related {
        let gen = crate::writer::checked_pdf_gen(id.gen_number)?;
        let used = after.fonts.get(&Key::Numbered(*n));
        let used = used.filter(|u| u.count > 0);
        let Some(used) = used else {
            // Nobody writes with it, but a list can still name it.
            change.put(*n, gen, plain());
            continue;
        };
        let new = remake(used, &after.loader, codes.len(), &mut change, now.limits())?;
        match new {
            Some((new, map)) => {
                change.put(*n, gen, new);
                if let Some(map) = map {
                    codes.insert(*n, map);
                }
            }
            None => done
                .failed
                .extend(used.pages.iter().filter(|p| !flat.contains(p))),
        }
    }
    if !done.failed.is_empty() {
        return Ok(done);
    }

    // What people type into a form later must not use a font with only a few letters.
    if let Some((at, mut form)) = change.form()? {
        let lists = |v: &PdfVal| v.as_ref_num().is_some_and(|n| related.contains_key(&n));
        if let Some(mut res) = change.resolved(form.dict_get(b"DR"))? {
            if let Some(mut fonts) = change.resolved(res.dict_get(b"Font"))? {
                let mut some = false;
                for (_, val) in fonts.dict_entries_mut().into_iter().flatten() {
                    if lists(val) {
                        *val = plain();
                        some = true;
                    }
                }
                if some {
                    res.dict_set(b"Font", fonts);
                    form.dict_set(b"DR", res);
                    change.put_form(at, form)?;
                }
            }
        }
    }

    let written = Walk::of(now, Some(&codes), None);
    let unread: Vec<usize> = written.unread.iter().copied().collect();
    if !unread.is_empty() {
        done.failed.extend(unread);
        return Ok(done);
    }
    let drawings: HashMap<u32, Stream<'_>> = now
        .raw_pdf()
        .objects()
        .into_iter()
        .filter_map(|o| match o {
            Object::Stream(s) => Some((s.obj_id().obj_number, s)),
            _ => None,
        })
        .collect();
    for (n, (content, pages)) in written.streams {
        let id = drawings
            .get(&n)
            .ok_or_else(|| Error::InvalidPdf("a lost drawing".into()))?;
        let mut dict = convert_dict_preserving_refs(
            id.dict(),
            now.limits().max_depth,
            &[b"Length", b"Filter", b"DecodeParms"],
        )?;
        dict.dict_remove(b"DL");
        let gen = crate::writer::checked_pdf_gen(id.obj_id().gen_number)?;
        change.put(n, gen, packed(dict, content, now.limits()));
        done.pages.extend(pages);
    }
    for (page, content) in written.contents {
        let (_, (id, gen)) = change.page(page)?;
        let stream = packed(PdfVal::Dict(Vec::new()), content, now.limits());
        let stream = change.builder.try_add_object(stream)?;
        if let Some(mut dict) = change.dict(id, gen)? {
            dict.dict_set(b"Contents", PdfVal::obj_ref(stream));
            change.put(id, gen, dict);
        }
        done.pages.insert(page);
    }
    done.bytes = Some(change.write()?);
    Ok(done)
}

/// It shows text, and the text is not empty.
fn has_letters(op: &Op) -> bool {
    let full = |val: &PdfVal| matches!(val, PdfVal::Str(s) if !s.is_empty());
    match op.args.last() {
        Some(PdfVal::Array(items)) => items.iter().any(full),
        Some(val) => full(val),
        None => false,
    }
}

/// Whether a picture of this page can lack text, or show other letters than another app does:
/// the page cannot be read to the end, a font or a drawing is missing, another font is shown in
/// the place of one that the file holds, or one that takes the place of another lacks a letter.
pub(super) fn may_lack_text(doc: &Document, page: usize) -> bool {
    let walk = Walk::of(doc, None, Some(page));
    if walk.unread.contains(&page) || walk.unshown.contains(&page) {
        return true;
    }
    walk.fonts.values().any(|used| {
        let about = descriptor(&used.dict);
        let holds = about.is_some_and(|d| FILES.iter().any(|k| d.contains_key(k)));
        if holds {
            return used.pages.contains(&page) && walk.loader.own(&used.dict).is_none();
        }
        // An app without the font shows one of its own, which has only the letters of Europe.
        let Some(font) = &used.font else { return false };
        let numbered = descendant(&used.dict).is_some();
        used.codes.iter().any(|c| is_missing(font, *c, numbered))
    })
}

/// Whether the font that takes the place of another has no such letter, or may show a wrong one.
/// `numbered` when the text has only the numbers of letters in the font that is not there.
fn is_missing(font: &Font<'_>, code: CharCode, numbered: bool) -> bool {
    let at = font.map_code(code);
    let FontGlyph::Outline(letter) = font.glyph(at, code) else {
        return false;
    };
    let nothing = at == GlyphId::NOTDEF;
    match letter.as_unicode().map(string_of) {
        Some(text) if text.chars().all(is_blank) => false,
        Some(text) => nothing || !text.chars().all(|c| is_european(c, numbered)),
        // Ends of lines and spaces.
        None => (nothing || numbered) && !matches!(code.value, 9 | 10 | 13 | 32 | 160),
    }
}

fn is_blank(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// Whether the fonts that take the place of others can have it. With only numbers to go by, just
/// the letters that are in all of them count.
fn is_european(c: char, numbered: bool) -> bool {
    if numbered {
        return c <= '\u{ff}' || "ŒœŠšŸŽžƒˆ˜–—‘’‚“”„†‡•…‰‹›€™".contains(c);
    }
    c < '\u{400}'
        || ('\u{1e00}'..'\u{2e80}').contains(&c)
        || ('\u{e000}'..'\u{f900}').contains(&c)
        || ('\u{fb00}'..='\u{fb06}').contains(&c)
}

/// Every font of the file that has a number.
fn numbered(doc: &Document) -> BTreeMap<u32, Dict<'_>> {
    doc.raw_pdf()
        .objects()
        .into_iter()
        .filter_map(|o| match o {
            Object::Dict(d) => {
                let kind = d.get::<Name<'_>>(b"Subtype")?;
                let font = matches!(
                    &*kind,
                    b"Type0" | b"Type1" | b"MMType1" | b"TrueType" | b"OpenType" | b"Type3"
                ) && (d.contains_key(b"BaseFont") || d.contains_key(b"CharProcs"));
                let id = d.obj_id()?.obj_number;
                font.then_some((id, d))
            }
            _ => None,
        })
        .collect()
}

/// Whether a font says anything about the letters it was used for.
fn tells(font: &Dict<'_>) -> bool {
    [
        b"Widths".as_slice(),
        b"ToUnicode",
        b"FontDescriptor",
        b"DescendantFonts",
        b"CharProcs",
    ]
    .iter()
    .any(|k| font.contains_key(k))
        || font.get::<Dict<'_>>(b"Encoding").is_some()
}

/// Something that several fonts can have in common.
#[derive(PartialEq, Eq, Hash, Clone)]
enum Part {
    Object(ObjectIdentifier),
    File([u8; 32]),
}

fn parts(font: &Dict<'_>) -> Vec<Part> {
    let mut out = Vec::new();
    let mut add = |dict: &Dict<'_>, keys: &[&[u8]]| {
        for key in keys {
            // A name of a plain table has no letters in it.
            if let Some(r) = dict.get_ref(key) {
                out.push(Part::Object(r.into()));
            }
        }
    };
    add(
        font,
        &[
            b"FontDescriptor",
            b"ToUnicode",
            b"Widths",
            b"DescendantFonts",
            b"CharProcs",
        ],
    );
    if font.get::<Dict<'_>>(b"Encoding").is_some() || font.get::<Stream<'_>>(b"Encoding").is_some()
    {
        add(font, &[b"Encoding"]);
    }
    if let Some(inner) = descendant(font) {
        add(&inner, &[b"FontDescriptor", b"W", b"W2", b"CIDToGIDMap"]);
        out.extend(inner.obj_id().map(Part::Object));
    }
    if let Some(d) = descriptor(font) {
        for key in FILES.into_iter().chain([b"CIDSet".as_slice()]) {
            out.extend(d.get_ref(key).map(|r| Part::Object(r.into())));
        }
    }
    if let Some(file) = font_file(font) {
        out.push(Part::File(Sha256::digest(file.raw_data()).into()));
    }
    out
}

/// The fonts that lost text, and those that share a part with one of them.
fn related(
    fonts: &BTreeMap<u32, Dict<'_>>,
    lost: BTreeSet<u32>,
) -> BTreeMap<u32, ObjectIdentifier> {
    let of: BTreeMap<u32, Vec<Part>> = fonts.iter().map(|(n, d)| (*n, parts(d))).collect();
    let mut by: HashMap<&Part, Vec<u32>> = HashMap::new();
    for (n, parts) in &of {
        for part in parts {
            by.entry(part).or_default().push(*n);
        }
    }
    let mut all = BTreeSet::new();
    let mut todo: Vec<u32> = lost.into_iter().collect();
    while let Some(n) = todo.pop() {
        if all.insert(n) {
            for part in of.get(&n).into_iter().flatten() {
                todo.extend(by.get(part).into_iter().flatten());
            }
        }
    }
    all.into_iter()
        .filter_map(|n| {
            let id = fonts.get(&n)?.obj_id();
            Some((n, id.unwrap_or(ObjectIdentifier::new(n, 0))))
        })
        .collect()
}

fn dict(entries: &[(&[u8], PdfVal)]) -> PdfVal {
    PdfVal::Dict(
        entries
            .iter()
            .map(|(k, v)| (k.to_vec(), v.clone()))
            .collect(),
    )
}

fn plain() -> PdfVal {
    dict(&[
        (b"Type", PdfVal::name(b"Font")),
        (b"Subtype", PdfVal::name(b"Type1")),
        (b"BaseFont", PdfVal::name(b"Helvetica")),
        (b"Encoding", PdfVal::name(b"WinAnsiEncoding")),
    ])
}

/// A font without its old letters, and its new codes if they changed.
type Remade = Option<(PdfVal, Option<Codes>)>;

struct Letter<'a> {
    code: CharCode,
    text: Option<String>,
    glyph: FontGlyph<'a>,
    width: f64,
}

/// `None` when it cannot be done safely.
fn remake<'a>(
    used: &Use<'a>,
    loader: &Loader<'a>,
    count: usize,
    change: &mut Change<'_>,
    limits: Limits,
) -> Outcome<Remade> {
    let Some(font) = &used.font else {
        return Ok(None);
    };
    if !font.is_horizontal() {
        return Ok(None);
    }
    let file = font_file(&used.dict).is_some();
    let has_file = descriptor(&used.dict).is_some_and(|d| FILES.iter().any(|k| d.contains_key(k)));
    let own = used.dict.contains_key(b"CharProcs");
    if has_file && (!file || loader.own(&used.dict).is_none()) {
        return Ok(None);
    }
    if !has_file && !own {
        return filtered(used, change, limits);
    }
    let kind = used.dict.get::<Name<'_>>(b"Subtype");
    let wide = kind.as_deref() == Some(b"Type0".as_slice());

    let mut letters: Vec<Letter<'a>> = used
        .codes
        .iter()
        .map(|&code| {
            let glyph = font.glyph(font.map_code(code), code);
            let text = match &glyph {
                FontGlyph::Outline(g) => g.as_unicode(),
                FontGlyph::Type3(g) => g.as_unicode(),
            };
            Letter {
                code,
                text: text.map(string_of),
                glyph,
                width: font.code_advance(code).x,
            }
        })
        .collect();
    // Sorting keeps the order of first use for those that look the same, and that can be seen in
    // the new file.
    letters.sort_by(|a, b| (a.text.is_none(), &a.text).cmp(&(b.text.is_none(), &b.text)));
    if letters.iter().any(|l| !l.width.is_finite()) {
        return Ok(None);
    }

    let space = |l: &Letter<'_>| l.code == CharCode { value: 32, len: 1 };
    let mut numbers: Vec<u16> = Vec::with_capacity(letters.len());
    if wide {
        // The space between words is only for codes of one byte, and there are none any more.
        if letters.iter().any(space) || letters.len() >= usize::from(u16::MAX) {
            return Ok(None);
        }
        numbers.extend((1..).take(letters.len()));
    } else {
        let mut free = (33..=255).chain(1..32);
        for letter in &letters {
            let number = if space(letter) { Some(32) } else { free.next() };
            let Some(number) = number else {
                return Ok(None);
            };
            numbers.push(number);
        }
    }
    let codes: Codes = letters
        .iter()
        .zip(&numbers)
        .map(|(l, n)| {
            let new = if wide {
                n.to_be_bytes().to_vec()
            } else {
                vec![*n as u8]
            };
            (l.code, new)
        })
        .collect();

    let names: Vec<(u16, String)> = letters
        .iter()
        .zip(&numbers)
        .filter_map(|(l, n)| Some((*n, l.text.clone()?)))
        .collect();
    let to_unicode = crate::overlay::build_tounicode_cmap(&names, wide);
    let to_unicode = PdfVal::obj_ref(change.builder.try_add_object(to_unicode)?);

    let new = if own {
        drawn_letters(used, &letters, &numbers, change, limits)?
    } else {
        shaped_letters(used, &letters, &numbers, wide, count, change, limits)?
    };
    let Some(mut new) = new else { return Ok(None) };
    new.dict_set(b"ToUnicode", to_unicode);
    Ok(Some((new, Some(codes))))
}

/// `Differences`, with each letter under a name that says nothing.
fn encoding(numbers: &[u16]) -> PdfVal {
    let mut list = Vec::new();
    for (i, n) in numbers.iter().enumerate() {
        list.push(PdfVal::Int(i64::from(*n)));
        list.push(PdfVal::Name(cff::name_of(i + 1).into_bytes()));
    }
    dict(&[
        (b"Type", PdfVal::name(b"Encoding")),
        (b"Differences", PdfVal::Array(list)),
    ])
}

/// `FirstChar`, `LastChar` and `Widths`.
fn set_widths(font: &mut PdfVal, widths: &[(u16, f64)]) {
    let first = widths.iter().map(|w| w.0).min().unwrap_or(0);
    let last = widths.iter().map(|w| w.0).max().unwrap_or(0);
    let mut list = vec![PdfVal::Int(0); usize::from(last - first) + 1];
    for (n, w) in widths {
        list[usize::from(n - first)] = PdfVal::Real(*w);
    }
    font.dict_set(b"FirstChar", PdfVal::Int(i64::from(first)));
    font.dict_set(b"LastChar", PdfVal::Int(i64::from(last)));
    font.dict_set(b"Widths", PdfVal::Array(list));
}

/// A font with shapes, as a new file.
fn shaped_letters(
    used: &Use<'_>,
    letters: &[Letter<'_>],
    numbers: &[u16],
    wide: bool,
    count: usize,
    change: &mut Change<'_>,
    limits: Limits,
) -> Outcome<Option<PdfVal>> {
    let mut drawn = Vec::with_capacity(letters.len());
    for letter in letters {
        let FontGlyph::Outline(glyph) = &letter.glyph else {
            return Ok(None);
        };
        drawn.push(cff::Drawn {
            outline: glyph.outline(),
            width: letter.width,
        });
    }
    let base = used.dict.get::<Name<'_>>(b"BaseFont");
    let base = base.map(|n| n.to_vec()).unwrap_or_default();
    let base = match base.get(6) {
        Some(b'+') => &base[7..],
        _ => &base[..],
    };
    // Part of a font says so with six letters of its own.
    let mut name = b"WQ".to_vec();
    let mut left = count;
    for _ in 0..4 {
        name.push(b'A' + (left % 26) as u8);
        left /= 26;
    }
    name.push(b'+');
    name.extend(base.iter().filter(|b| b.is_ascii_graphic()).take(100));
    let Some(data) = cff::write(&String::from_utf8_lossy(&name), &drawn, wide) else {
        return Ok(None);
    };
    let kind: &[u8] = if wide { b"CIDFontType0C" } else { b"Type1C" };
    let file = packed(dict(&[(b"Subtype", PdfVal::name(kind))]), data, limits);
    let file = change.builder.try_add_object(file)?;

    // Only what holds for the whole font, not for its letters.
    let mut new = Vec::new();
    if let Some(old) = descriptor(&used.dict) {
        let old = convert_dict_preserving_refs(&old, limits.max_depth, &[])?;
        for (key, val) in old.dict_entries().unwrap_or_default() {
            let number = matches!(val, PdfVal::Int(_) | PdfVal::Real(_));
            let whole: [&[u8]; 8] = [
                b"ItalicAngle",
                b"Ascent",
                b"Descent",
                b"CapHeight",
                b"XHeight",
                b"StemV",
                b"StemH",
                b"FontWeight",
            ];
            if number && whole.contains(&key.as_slice()) {
                new.push((key.clone(), val.clone()));
            }
        }
        // Its codes are its own now.
        let flags = old.dict_get(b"Flags").and_then(PdfVal::as_i64).unwrap_or(0);
        new.push((b"Flags".to_vec(), PdfVal::Int(flags & !32 | 4)));
    }
    let mut about = PdfVal::Dict(new);
    let bounds = cff::bounds(&drawn).map(|v| PdfVal::Int(i64::from(v)));
    about.dict_set(b"Type", PdfVal::name(b"FontDescriptor"));
    about.dict_set(b"FontName", PdfVal::Name(name.clone()));
    about.dict_set(b"FontBBox", PdfVal::Array(bounds.to_vec()));
    about.dict_set(b"FontFile3", PdfVal::obj_ref(file));
    let about = PdfVal::obj_ref(change.builder.try_add_object(about)?);

    let widths: Vec<(u16, f64)> = numbers
        .iter()
        .zip(letters)
        .map(|(n, l)| (*n, l.width))
        .collect();
    if !wide {
        let mut font = dict(&[
            (b"Type", PdfVal::name(b"Font")),
            (b"Subtype", PdfVal::name(b"Type1")),
            (b"BaseFont", PdfVal::Name(name)),
            (b"FontDescriptor", about),
            (b"Encoding", encoding(numbers)),
        ]);
        set_widths(&mut font, &widths);
        return Ok(Some(font));
    }
    let row = widths.iter().map(|(_, w)| PdfVal::Real(*w)).collect();
    let system = dict(&[
        (b"Registry", PdfVal::Str(b"Adobe".to_vec())),
        (b"Ordering", PdfVal::Str(b"Identity".to_vec())),
        (b"Supplement", PdfVal::Int(0)),
    ]);
    let inner = dict(&[
        (b"Type", PdfVal::name(b"Font")),
        (b"Subtype", PdfVal::name(b"CIDFontType0")),
        (b"BaseFont", PdfVal::Name(name.clone())),
        (b"CIDSystemInfo", system),
        (b"FontDescriptor", about),
        (
            b"W",
            PdfVal::Array(vec![PdfVal::Int(1), PdfVal::Array(row)]),
        ),
    ]);
    let inner = PdfVal::obj_ref(change.builder.try_add_object(inner)?);
    Ok(Some(dict(&[
        (b"Type", PdfVal::name(b"Font")),
        (b"Subtype", PdfVal::name(b"Type0")),
        (b"BaseFont", PdfVal::Name(name)),
        (b"Encoding", PdfVal::name(b"Identity-H")),
        (b"DescendantFonts", PdfVal::Array(vec![inner])),
    ])))
}

/// A font whose letters are drawings.
fn drawn_letters(
    used: &Use<'_>,
    letters: &[Letter<'_>],
    numbers: &[u16],
    change: &mut Change<'_>,
    limits: Limits,
) -> Outcome<Option<PdfVal>> {
    let mut new = convert_dict_preserving_refs(
        &used.dict,
        limits.max_depth,
        &[
            b"Name",
            b"CharProcs",
            b"Encoding",
            b"Widths",
            b"FirstChar",
            b"LastChar",
            b"Resources",
            b"ToUnicode",
            b"FontDescriptor",
        ],
    )?;
    let own = used.dict.get::<Dict<'_>>(b"Resources").map(Resources::new);
    let none = Resources::new(Dict::empty());
    let res = own.as_ref().unwrap_or(&none);
    let mut procs = Vec::new();
    let mut widths = Vec::new();
    let mut names = Used::new();
    for (i, (letter, n)) in letters.iter().zip(numbers).enumerate() {
        let FontGlyph::Type3(glyph) = &letter.glyph else {
            return Ok(None);
        };
        let across = glyph.font().matrix().as_coeffs()[0];
        if across.abs() < 1e-12 {
            return Ok(None);
        }
        widths.push((*n, letter.width / 1000.0 / across));
        let Some(program) = glyph.program() else {
            continue;
        };
        let id = program.obj_id();
        let gen = crate::writer::checked_pdf_gen(id.gen_number)?;
        let name = cff::name_of(i + 1).into_bytes();
        procs.push((name, PdfVal::Ref(id.obj_number, gen)));
        let Ok(data) = program.decoded_data() else {
            return Ok(None);
        };
        names.extend(drawn::used(&parse(&data, limits)?, res, limits)?);
    }
    // Letters made of letters of another font, which may be the last ones that use those.
    if names.iter().any(|(kind, _)| *kind == Kind::Font) {
        return Ok(None);
    }
    if own.is_some() {
        reach(&mut names, res, limits)?;
        let mut lists = Vec::new();
        for (key, list, kind) in tables(res) {
            let mut list = convert_dict_preserving_refs(list, limits.max_depth, &[])?;
            if let Some(entries) = list.dict_entries_mut() {
                entries.retain(|(name, _)| kind.keeps(name, &names));
                if !entries.is_empty() {
                    lists.push((key.to_vec(), list));
                }
            }
        }
        new.dict_set(b"Resources", PdfVal::Dict(lists));
    }
    let procs = change.builder.try_add_object(PdfVal::Dict(procs))?;
    new.dict_set(b"CharProcs", PdfVal::obj_ref(procs));
    new.dict_set(b"Encoding", encoding(numbers));
    // All zero stands for no limit.
    new.dict_set(b"FontBBox", PdfVal::Array(vec![PdfVal::Int(0); 4]));
    set_widths(&mut new, &widths);
    Ok(Some(new))
}

/// A font that is not in the file keeps its codes, which are those of a common table. What it
/// says about single letters goes.
fn filtered(used: &Use<'_>, change: &mut Change<'_>, limits: Limits) -> Outcome<Remade> {
    let mut new = convert_dict_preserving_refs(&used.dict, limits.max_depth, &[b"ToUnicode"])?;
    let value = |n: i64| used.codes.iter().any(|c| i64::from(c.value) == n);
    if new.dict_get(b"DescendantFonts").is_some() {
        // Its widths go by other numbers than its codes.
        let inner = descendant(&used.dict);
        let tells = inner.is_none_or(|d| d.contains_key(b"W") || d.contains_key(b"CIDToGIDMap"));
        let tells = tells || used.dict.contains_key(b"ToUnicode");
        return Ok((!tells).then_some((new, None)));
    }
    if used.dict.contains_key(b"ToUnicode") {
        let Some(font) = &used.font else {
            return Ok(None);
        };
        let names: Vec<(u16, String)> = used
            .codes
            .iter()
            .filter_map(|&code| {
                let text = match font.glyph(font.map_code(code), code) {
                    FontGlyph::Outline(g) => g.as_unicode(),
                    FontGlyph::Type3(g) => g.as_unicode(),
                };
                Some((u16::try_from(code.value).ok()?, string_of(text?)))
            })
            .collect::<BTreeMap<_, _>>()
            .into_iter()
            .collect();
        let map = crate::overlay::build_tounicode_cmap(&names, false);
        let map = change.builder.try_add_object(map)?;
        new.dict_set(b"ToUnicode", PdfVal::obj_ref(map));
    }
    if let Some(widths) = used.dict.get::<Array<'_>>(b"Widths") {
        let first = used.dict.get::<i64>(b"FirstChar").unwrap_or(0);
        let mut list: Vec<(i64, PdfVal)> = Vec::new();
        for (n, item) in (first..).zip(widths.raw_iter()) {
            list.push((n, convert_maybe_ref_preserving(item, 0, limits.max_depth)?));
        }
        // One for every usual letter says nothing about the text.
        let has = |n: i64| {
            list.iter()
                .any(|(m, w)| *m == n && !matches!(w.as_f64(), Some(w) if w == 0.0))
        };
        if !(32..=126).all(has) {
            list.retain(|(n, _)| value(*n));
            let low = list.first().map_or(0, |l| l.0);
            let high = list.last().map_or(-1, |l| l.0);
            let mut row = Vec::new();
            for n in low..=high {
                let one = list.iter().find(|l| l.0 == n);
                row.push(one.map_or(PdfVal::Int(0), |l| l.1.clone()));
            }
            new.dict_set(b"FirstChar", PdfVal::Int(low));
            new.dict_set(b"LastChar", PdfVal::Int(high.max(low)));
            new.dict_set(b"Widths", PdfVal::Array(row));
        }
    }
    if let Some(old) = used.dict.get::<Dict<'_>>(b"Encoding") {
        let mut table = convert_dict_preserving_refs(&old, limits.max_depth, &[])?;
        if let Some(list) = old.get::<Array<'_>>(b"Differences") {
            let mut kept = Vec::new();
            let mut n = 0;
            for item in list.iter::<Object<'_>>() {
                match item {
                    Object::Number(at) => n = at.as_i64(),
                    Object::Name(name) => {
                        if value(n) {
                            kept.push(PdfVal::Int(n));
                            kept.push(PdfVal::Name(name.to_vec()));
                        }
                        n += 1;
                    }
                    _ => {}
                }
            }
            table.dict_set(b"Differences", PdfVal::Array(kept));
        }
        new.dict_set(b"Encoding", table);
    }
    if let Some(about) = used.dict.get::<Dict<'_>>(b"FontDescriptor") {
        let about =
            convert_dict_preserving_refs(&about, limits.max_depth, &[b"CharSet", b"CIDSet"])?;
        let about = change.builder.try_add_object(about)?;
        new.dict_set(b"FontDescriptor", PdfVal::obj_ref(about));
    }
    Ok(Some((new, None)))
}
