// SPDX-License-Identifier: MPL-2.0
//! What a file keeps besides its pages can repeat what was taken out: words for reading aloud,
//! names of places, scripts, and what other apps noted about it. None of it goes into the new
//! file, except what is needed to show and use the pages.

use crate::limits::Limits;
use crate::writer::{convert_maybe_ref_preserving, PdfVal};
use crate::Result;
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier};
use hayro_syntax::xref::XRef;
use std::collections::{HashMap, HashSet};

/// What stays of the entry point of the file.
const CATALOG: [&[u8]; 14] = [
    b"Type",
    b"Version",
    b"Extensions",
    b"Pages",
    b"PageLabels",
    b"Names",
    b"ViewerPreferences",
    b"PageLayout",
    b"PageMode",
    b"AcroForm",
    b"OCProperties",
    b"OutputIntents",
    b"Lang",
    b"URI",
];

/// What stays of a page that something was taken out of.
const PAGE: [&[u8]; 16] = [
    b"Type",
    b"Parent",
    b"Resources",
    b"Contents",
    b"MediaBox",
    b"CropBox",
    b"BleedBox",
    b"TrimBox",
    b"ArtBox",
    b"Rotate",
    b"UserUnit",
    b"Group",
    b"Annots",
    b"Tabs",
    b"Dur",
    b"Trans",
];

fn only(val: &mut PdfVal, keys: &[&[u8]]) {
    if let Some(entries) = val.dict_entries_mut() {
        entries.retain(|(k, _)| keys.contains(&k.as_slice()));
    }
}

pub(super) fn page(val: &mut PdfVal) {
    only(val, &PAGE);
}

/// What the person chose to keep although it was not searched.
#[derive(Clone, Copy)]
pub(super) struct Keep {
    pub(super) outline: bool,
    pub(super) attachments: bool,
}

/// `names` is what the catalog lists by name.
pub(super) fn catalog(val: &mut PdfVal, names: Option<PdfVal>, keep: Keep) {
    let mut keys = CATALOG.to_vec();
    if keep.outline {
        keys.push(b"Outlines");
    }
    if keep.attachments {
        keys.extend([b"Collection".as_slice(), b"AF"]);
    }
    only(val, &keys);
    // It must not open with a list that is gone.
    let list: &[u8] = match val.dict_get(b"PageMode") {
        Some(PdfVal::Name(n)) => n,
        _ => b"",
    };
    if list == b"UseOutlines" && !keep.outline || list == b"UseAttachments" && !keep.attachments {
        val.dict_remove(b"PageMode");
    }
    val.dict_remove(b"Names");
    if let Some(mut names) = names.filter(|_| keep.attachments) {
        only(&mut names, &[b"EmbeddedFiles"]);
        if names.dict_entries().is_some_and(|e| !e.is_empty()) {
            val.dict_set(b"Names", names);
        }
    }
}

/// The places that links go to by name, which can be the words of a heading.
pub(super) struct Places<'a> {
    xref: &'a XRef,
    keep: Keep,
    /// By whether the name is a name of the format, not a string.
    found: HashMap<(bool, Vec<u8>), PdfVal>,
}

impl<'a> Places<'a> {
    pub(super) fn read(xref: &'a XRef, keep: Keep, limits: Limits) -> Result<Self> {
        let mut places = Self {
            xref,
            keep,
            found: HashMap::new(),
        };
        let Some(catalog) = xref.get::<Dict<'a>>(xref.root_id()) else {
            return Ok(places);
        };
        if let Some(dests) = catalog.get::<Dict<'a>>(b"Dests") {
            for name in dests.keys() {
                if let Some(place) = dests.get::<Object<'a>>(&name) {
                    places.add(true, name.to_vec(), &place, limits)?;
                }
            }
        }
        let names = catalog.get::<Dict<'a>>(b"Names");
        let mut todo: Vec<_> = names
            .and_then(|n| n.get::<Dict<'a>>(b"Dests"))
            .into_iter()
            .collect();
        let mut seen: HashSet<ObjectIdentifier> = HashSet::new();
        while let Some(node) = todo.pop() {
            if node.obj_id().is_some_and(|id| !seen.insert(id)) || seen.len() > limits.max_objects {
                continue;
            }
            if let Some(list) = node.get::<Array<'a>>(b"Names") {
                let mut list = list.iter::<Object<'a>>();
                while let (Some(name), Some(place)) = (list.next(), list.next()) {
                    if let Object::String(name) = name {
                        places.add(false, name.as_bytes().to_vec(), &place, limits)?;
                    }
                }
            }
            if let Some(kids) = node.get::<Array<'a>>(b"Kids") {
                todo.extend(kids.iter::<Dict<'a>>());
            }
        }
        Ok(places)
    }

    fn add(
        &mut self,
        plain: bool,
        name: Vec<u8>,
        place: &Object<'a>,
        limits: Limits,
    ) -> Result<()> {
        let place = match place {
            Object::Array(a) => Some(a.clone()),
            Object::Dict(d) => d.get::<Array<'a>>(b"D"),
            _ => None,
        };
        if let Some(place) = place {
            let place = MaybeRef::NotRef(Object::Array(place));
            let place = convert_maybe_ref_preserving(place, 0, limits.max_depth)?;
            self.found.entry((plain, name)).or_insert(place);
        }
        Ok(())
    }

    /// What a link goes to, when that is only a name: `None` if nobody knows the name.
    fn named(&self, val: &PdfVal) -> Option<Option<PdfVal>> {
        let key = match val {
            PdfVal::Name(n) => (true, n.clone()),
            PdfVal::Str(s) => (false, s.clone()),
            PdfVal::Ref(n, g) => {
                let id = ObjectIdentifier::new(*n, i32::from(*g));
                match self.xref.get::<Object<'a>>(id)? {
                    Object::Name(n) => (true, n.to_vec()),
                    Object::String(s) => (false, s.as_bytes().to_vec()),
                    _ => return None,
                }
            }
            _ => return None,
        };
        Some(self.found.get(&key).cloned())
    }

    /// A file pinned to a page, or the note that belongs to it.
    fn is_attached(&self, val: &PdfVal) -> bool {
        if self.keep.attachments {
            return false;
        }
        match val {
            PdfVal::Dict(_) => is(val, b"Subtype", b"FileAttachment"),
            PdfVal::Ref(n, g) => {
                let id = ObjectIdentifier::new(*n, i32::from(*g));
                self.xref.get::<Dict<'a>>(id).is_some_and(|d| {
                    let kind = |d: &Dict<'a>| d.get::<Name<'a>>(b"Subtype");
                    let own = kind(&d);
                    let of = match own.as_deref() {
                        Some(b"Popup") => d
                            .get::<Dict<'a>>(b"Parent")
                            .and_then(|parent| kind(&parent)),
                        _ => own,
                    };
                    of.as_deref() == Some(b"FileAttachment".as_slice())
                })
            }
            _ => false,
        }
    }

    fn is_dict_of(&self, val: &PdfVal, keys: &[&[u8]]) -> bool {
        let known = |k: &[u8]| keys.contains(&k);
        match val {
            PdfVal::Dict(entries) => {
                !entries.is_empty()
                    && entries
                        .iter()
                        .all(|(k, v)| known(k) && matches!(v, PdfVal::Dict(_) | PdfVal::Ref(..)))
            }
            PdfVal::Ref(n, g) => {
                let id = ObjectIdentifier::new(*n, i32::from(*g));
                let dict = self.xref.get::<Dict<'a>>(id);
                dict.is_some_and(|d| {
                    let mut keys = d.keys().peekable();
                    keys.peek().is_some() && keys.all(|k| known(&k))
                })
            }
            _ => false,
        }
    }
}

/// When something is done by itself. A list of fonts or colours can use the same name.
const EVENTS: [&[u8]; 20] = [
    b"E", b"X", b"D", b"U", b"Fo", b"Bl", b"PO", b"PC", b"PV", b"PI", b"O", b"C", b"K", b"F", b"V",
    b"WC", b"WS", b"DS", b"WP", b"DP",
];

fn is(val: &PdfVal, key: &[u8], name: &[u8]) -> bool {
    matches!(val.dict_get(key), Some(PdfVal::Name(n)) if n == name)
}

pub(super) fn is_attached_file(val: &PdfVal) -> bool {
    matches!(val, PdfVal::Dict(_)) && is(val, b"Subtype", b"FileAttachment")
}

/// How many attached files are described in an object.
pub(super) fn files(val: &PdfVal) -> usize {
    match val {
        PdfVal::Array(items) => items.iter().map(files).sum(),
        PdfVal::Dict(entries) | PdfVal::Stream { dict: entries, .. } => {
            let one = val.dict_get(b"EF").is_some()
                && (val.dict_get(b"F").is_some() || val.dict_get(b"UF").is_some());
            usize::from(one) + entries.iter().map(|(_, v)| files(v)).sum::<usize>()
        }
        _ => 0,
    }
}

pub(super) fn is_script(val: &PdfVal) -> bool {
    matches!(val, PdfVal::Dict(_)) && is(val, b"S", b"JavaScript")
}

/// Takes scripts, names of places, and ties to the reading structure out of an object. True when
/// there were some.
pub(super) fn scrub(val: &mut PdfVal, places: &Places<'_>) -> bool {
    if let PdfVal::Array(items) = val {
        let before = items.len();
        items.retain(|v| !is_script(v) && !places.is_attached(v));
        let mut changed = items.len() != before;
        for item in items {
            changed |= scrub(item, places);
        }
        return changed;
    }
    let goes = is(val, b"S", b"GoTo");
    let plays = is(val, b"S", b"Rendition");
    let shown = [b"Title".as_slice(), b"Rect", b"Subtype"]
        .iter()
        .any(|k| val.dict_get(k).is_some());
    // A list of fonts or pictures can use any name.
    let typed = [
        b"Type".as_slice(),
        b"Subtype",
        b"BBox",
        b"Width",
        b"Parent",
        b"Contents",
        b"PatternType",
    ]
    .iter()
    .any(|k| val.dict_get(k).is_some());
    let page = is(val, b"Type", b"Page");
    let file = [b"F".as_slice(), b"UF", b"Type"]
        .iter()
        .any(|k| val.dict_get(k).is_some());
    let files = places.keep.attachments;
    let (PdfVal::Dict(entries) | PdfVal::Stream { dict: entries, .. }) = val else {
        return false;
    };
    let before = entries.len();
    let mut changed = false;
    entries.retain_mut(|(key, val)| match key.as_slice() {
        b"AA" => !places.is_dict_of(val, &EVENTS),
        b"StructParent" | b"StructParents" => !matches!(val, PdfVal::Int(_)),
        b"SE" => !shown,
        // The order of reading through several pages, and what a printer notes about each.
        b"B" | b"DPart" => !page,
        // Notes and small pictures that other apps left there. They can repeat all of it.
        b"PieceInfo" => false,
        b"Metadata" | b"Thumb" | b"LastModified" | b"OPI" | b"Alternates" | b"Ref" => !typed,
        b"EF" | b"RF" => files || !file,
        b"AF" => files || !typed,
        b"SD" => !goes,
        b"JS" => !plays,
        b"D" | b"Dest" if goes || shown && key == b"Dest" => match places.named(val) {
            None => true,
            Some(None) => false,
            Some(Some(place)) => {
                *val = place;
                changed = true;
                true
            }
        },
        _ => !is_script(val),
    });
    changed |= entries.len() != before;
    for (_, val) in entries {
        changed |= scrub(val, places);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Document;

    const KEEP: Keep = Keep {
        outline: false,
        attachments: false,
    };

    fn dict(entries: &[(&[u8], PdfVal)]) -> PdfVal {
        PdfVal::Dict(
            entries
                .iter()
                .map(|(k, v)| (k.to_vec(), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn scripts_go_and_things_with_the_same_name_stay() {
        let bytes = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n\
                      2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n\
                      3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] >>\nendobj\n\
                      trailer << /Root 1 0 R >>\n";
        let doc = Document::open(bytes.to_vec(), Limits::standalone()).unwrap();
        let places = Places::read(doc.raw_pdf().xref(), KEEP, Limits::standalone()).unwrap();
        let script = dict(&[
            (b"S", PdfVal::name(b"JavaScript")),
            (b"JS", PdfVal::Str(b"x".to_vec())),
        ]);
        let link = dict(&[(b"S", PdfVal::name(b"URI"))]);
        let mut field = dict(&[
            (b"T", PdfVal::Str(b"a".to_vec())),
            (b"A", script.clone()),
            (b"AA", dict(&[(b"K", script.clone())])),
            (b"Next", PdfVal::Array(vec![script.clone(), link.clone()])),
        ]);
        assert!(scrub(&mut field, &places));
        assert_eq!(field.dict_entries().unwrap().len(), 2);
        assert_eq!(field.dict_get(b"Next"), Some(&PdfVal::Array(vec![link])));

        let font = dict(&[(b"Type", PdfVal::name(b"Font"))]);
        let mut fonts = dict(&[
            (b"AA", font.clone()),
            (b"D", PdfVal::name(b"x")),
            (b"SE", font),
        ]);
        assert!(!scrub(&mut fonts, &places));
        assert!(is_script(&script));
    }
}
