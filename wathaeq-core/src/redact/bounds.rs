// SPDX-License-Identifier: MPL-2.0
//! Whether everything that black-out reads stays within the limits. A few kilobytes can unpack to
//! gigabytes, and what is too much for one part of black-out would be passed over there: the person
//! would believe that something is gone which nobody looked at. So a file with such a part is
//! refused before anything is done with it.

use super::content::is_inflated;
use super::needed::{drawing, shown_content};
use super::{Outcome, RedactError};
use crate::document::Document;
use crate::limits::Limits;
use crate::preflight::{
    decode_stream_bounded, has_unresolved_filter_or_params, is_external, StreamDecodeErr,
};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::xref::XRef;
use std::collections::{BTreeMap, HashSet};

/// What an object is for what names it. What it says about itself does not count.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Role {
    Other,
    /// A list in which the file chooses the names, so they say nothing.
    Named,
    /// Such a list with pictures and drawings.
    Pictures,
    /// Something that is only opened as a picture if it says that it is one.
    Picture,
}

impl Role {
    /// Of what a dictionary has under this key, or `None` for what black-out never reads.
    fn of(self, key: &[u8]) -> Option<Self> {
        match (self, key) {
            (Self::Named, _) => Some(Self::Other),
            (Self::Pictures, _) => Some(Self::Picture),
            // Attached files, and what other apps keep for themselves.
            (_, b"EF" | b"Metadata" | b"PieceInfo" | b"RichMediaContent" | b"3DD") => None,
            (_, b"XObject") => Some(Self::Pictures),
            // `Obj` is how the structure of a document names a picture on a page.
            (_, b"SMask" | b"Mask" | b"Image" | b"Thumb" | b"Obj") => Some(Self::Picture),
            (
                _,
                b"Font" | b"Pattern" | b"ExtGState" | b"ColorSpace" | b"Shading" | b"Properties"
                | b"CharProcs" | b"N" | b"R" | b"D",
            ) => Some(Self::Named),
            _ => Some(Self::Other),
        }
    }
}

/// The streams that can be found from the beginning of the file.
struct Streams<'a> {
    xref: &'a XRef,
    depth: usize,
    /// Those that are read as something else than a picture, and whether as a drawing.
    read: BTreeMap<ObjectIdentifier, (Stream<'a>, bool)>,
    /// Those that are only pictures. The rules for pictures are applied where they are opened.
    pictures: Vec<Stream<'a>>,
    /// Something is written in too many others to be looked at.
    deep: bool,
    seen: HashSet<(ObjectIdentifier, Role)>,
    todo: Vec<(ObjectIdentifier, Role)>,
}

impl<'a> Streams<'a> {
    fn of(doc: &'a Document) -> Self {
        let xref = doc.raw_pdf().xref();
        let mut all = Self {
            xref,
            depth: doc.limits().max_depth,
            read: BTreeMap::new(),
            pictures: Vec::new(),
            deep: false,
            seen: HashSet::new(),
            todo: vec![(xref.root_id(), Role::Other)],
        };
        while let Some((id, role)) = all.todo.pop() {
            if let Some(object) = all.xref.get::<Object<'a>>(id) {
                all.object(&object, role, 0);
            }
        }
        all
    }

    fn object(&mut self, object: &Object<'a>, role: Role, depth: usize) {
        if depth > self.depth {
            self.deep = true;
            return;
        }
        match object {
            Object::Array(items) => {
                for item in items.raw_iter() {
                    self.value(item, role, depth + 1);
                }
            }
            Object::Dict(dict) => self.entries(dict, role, depth),
            Object::Stream(stream) => {
                self.stream(stream, role);
                self.entries(stream.dict(), Role::Other, depth);
            }
            _ => {}
        }
    }

    fn entries(&mut self, dict: &Dict<'a>, role: Role, depth: usize) {
        for (key, value) in dict.entries() {
            if let Some(role) = role.of(&key) {
                self.value(value, role, depth + 1);
            }
        }
    }

    fn value(&mut self, value: MaybeRef<Object<'a>>, role: Role, depth: usize) {
        match value {
            MaybeRef::NotRef(object) => self.object(&object, role, depth),
            MaybeRef::Ref(id) => {
                let id = ObjectIdentifier::from(id);
                if self.seen.insert((id, role)) {
                    self.todo.push((id, role));
                }
            }
        }
    }

    fn stream(&mut self, stream: &Stream<'a>, role: Role) {
        let dict = stream.dict();
        let kind = dict.get::<Name<'_>>(b"Subtype");
        if role == Role::Picture && kind.as_deref() == Some(b"Image".as_slice()) {
            self.pictures.push(stream.clone());
            return;
        }
        let draws = role != Role::Other || dict.contains_key(b"BBox");
        let (_, is_drawing) = self
            .read
            .entry(stream.obj_id())
            .or_insert_with(|| (stream.clone(), false));
        *is_drawing |= draws;
    }
}

/// The numbers of the streams that are not only pictures, whatever they call themselves.
pub(super) fn not_only_pictures(doc: &Document) -> HashSet<u32> {
    let read = Streams::of(doc).read;
    read.into_keys().map(|id| id.obj_number).collect()
}

/// How large the stream is when it is unpacked. One that cannot be unpacked has no size: what it is
/// needed for refuses it, or nobody can see it.
fn size_of(stream: &Stream<'_>, limits: Limits) -> Outcome<usize> {
    // It says something else to different apps, and some of them have no limit for it.
    if is_external(stream.dict()) || has_unresolved_filter_or_params(stream.dict()) {
        return Err(RedactError::TooLarge);
    }
    let most = limits.max_total_decompressed_bytes;
    match decode_stream_bounded(stream, limits, most, None, false, None) {
        Ok((_, size)) => Ok(size),
        Err(StreamDecodeErr::BudgetExceeded) => Err(RedactError::TooLarge),
        Err(_) => Ok(0),
    }
}

/// Refuses a file with something in it that black-out reads and that is too much for the limits:
/// one part, one page with all its parts, or all of them together.
pub(super) fn check(doc: &Document) -> Outcome<()> {
    let limits = doc.limits();
    let all = Streams::of(doc);
    if all.deep || all.pictures.iter().any(|s| is_external(s.dict())) {
        return Err(RedactError::TooLarge);
    }
    // The same rule as for paper: contents seldom pack to less than a tenth of their size.
    let most = doc.raw_pdf().data().as_ref().len().saturating_mul(20);
    let most = most.saturating_add(limits.max_total_decompressed_bytes);
    let within = |total: &mut usize, size: usize| -> Outcome<()> {
        *total = total.saturating_add(size);
        if *total > most {
            return Err(RedactError::TooLarge);
        }
        Ok(())
    };
    // Shorter ones cannot have too much in them.
    let is_long = |size: usize| size > limits.max_ops_per_page;
    let mut sizes: BTreeMap<ObjectIdentifier, usize> = BTreeMap::new();
    let mut total = 0;
    for (id, (stream, is_drawing)) in &all.read {
        let size = size_of(stream, limits)?;
        within(&mut total, size)?;
        sizes.insert(*id, size);
        if *is_drawing && is_long(size) {
            // One that is no drawing after all has nothing to count.
            let data = drawing(stream, limits).unwrap_or_default();
            if is_inflated(&data, limits) {
                return Err(RedactError::TooLarge);
            }
        }
    }
    // Pages can share a part, and one page can have it many times.
    let mut total = 0;
    for page in doc.raw_pdf().pages().iter() {
        let mut size = 0usize;
        let mut add = |part: &Stream<'_>| -> Outcome<()> {
            let known = sizes.get(&part.obj_id()).copied();
            let part = known.map_or_else(|| size_of(part, limits), Ok)?;
            size = size.saturating_add(part).saturating_add(1);
            if size > limits.max_stream_bytes {
                return Err(RedactError::TooLarge);
            }
            Ok(())
        };
        let raw = page.raw();
        if let Some(part) = raw.get::<Stream<'_>>(b"Contents") {
            add(&part)?;
        } else if let Some(parts) = raw.get::<Array<'_>>(b"Contents") {
            for part in parts.filter_iter::<Stream<'_>>() {
                add(&part)?;
            }
        }
        within(&mut total, size)?;
        if is_long(size) {
            let data = shown_content(page, limits).map_err(|_| RedactError::TooLarge)?;
            if is_inflated(&data, limits) {
                return Err(RedactError::TooLarge);
            }
        }
    }
    Ok(())
}
