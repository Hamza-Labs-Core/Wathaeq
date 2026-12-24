// SPDX-License-Identifier: MPL-2.0
//! What a drawing uses of the lists of pictures, fonts and drawings that come with it. Pages often
//! share one list, so a copy of the whole list takes along what is only on other pages.

use super::content::{balanced, parse, reach, tables, Kind, Used};
use super::drawn;
use crate::document::Document;
use crate::limits::Limits;
use crate::preflight::{
    decode_stream_bounded, drawing_data, expansion_limit, has_unresolved_filter_or_params,
    is_external, StreamDecodeErr,
};
use crate::writer::{PdfBuilder, PdfCopier, PdfVal};
use crate::{Error, Result};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Object, Stream};
use hayro_syntax::page::{Page, Resources};

/// The names that drawings use, by the list they are in.
#[derive(Default)]
pub(crate) struct Names(Used);

impl Names {
    /// Those in this content, and in the drawings in it that have no lists of their own.
    fn read(data: &[u8], lists: &Resources<'_>, limits: Limits) -> Result<Self> {
        let mut used = drawn::used(&parse(data, limits)?, lists, limits)?;
        reach(&mut used, lists, limits)?;
        Ok(Self(used))
    }

    /// Adds what a drawing uses of the lists around it. One with its own uses nothing else.
    pub(crate) fn add(
        &mut self,
        drawing: &Stream<'_>,
        around: &Resources<'_>,
        limits: Limits,
    ) -> Result<()> {
        if !drawing.dict().contains_key(b"Resources") {
            let names = Self::read(&decoded(drawing, limits)?, around, limits)?;
            self.0.extend(names.0);
        }
        Ok(())
    }

    /// The lists with only these names.
    pub(crate) fn copy(
        &self,
        lists: &Resources<'_>,
        copier: &mut PdfCopier<'_>,
        dst: &mut PdfBuilder,
        depth: usize,
    ) -> Result<PdfVal> {
        let mut out = Vec::new();
        for (key, list, kind) in tables(lists) {
            let mut entries = Vec::new();
            for (name, value) in list.entries() {
                let name = name.as_ref().to_vec();
                // These stand for the plain colours, without being named.
                let is_default = kind == Kind::Color && name.starts_with(b"Default");
                if is_default || self.0.contains(&(kind, name.clone())) {
                    entries.push((name, copier.convert_maybe_ref(value, dst, depth + 1)?));
                }
            }
            if !entries.is_empty() {
                out.push((key.to_vec(), PdfVal::Dict(entries)));
            }
        }
        Ok(PdfVal::Dict(out))
    }
}

fn decoded(drawing: &Stream<'_>, limits: Limits) -> Result<Vec<u8>> {
    let data = drawing_data(drawing, limits);
    data.ok_or_else(|| Error::InvalidPdf("a drawing cannot be read".into()))
}

/// What a stream consists of, or `None` for one that cannot be unpacked, which nothing shows. One
/// that is too much for `limits` is an error, and so is one that is not read the same everywhere:
/// taken for empty, it would stay in the file without anybody having looked at it.
fn read(stream: &Stream<'_>, limits: Limits) -> Result<Option<Vec<u8>>> {
    if is_external(stream.dict()) || has_unresolved_filter_or_params(stream.dict()) {
        return Err(Error::InvalidPdf("a drawing in another file".into()));
    }
    let most = limits.max_total_decompressed_bytes;
    match decode_stream_bounded(stream, limits, most, None, true, None) {
        Ok((data, _)) => Ok(data),
        Err(StreamDecodeErr::BudgetExceeded) => {
            Err(Error::BudgetExceeded("a drawing is too large".into()))
        }
        Err(_) => Ok(None),
    }
}

/// What a drawing consists of. The library that reads the file would unpack it without a limit.
pub(super) fn drawing(stream: &Stream<'_>, limits: Limits) -> Result<Vec<u8>> {
    let data = read(stream, limits)?;
    data.ok_or_else(|| Error::InvalidPdf("a drawing cannot be read".into()))
}

/// The content of a page as it is shown: without the parts that cannot be read. One that is too
/// much for `limits` is an error, which must not be taken for an empty page.
pub(super) fn shown_content(page: &Page<'_>, limits: Limits) -> Result<Vec<u8>> {
    let raw = page.raw();
    if let Some(all) = raw.get::<Stream<'_>>(b"Contents") {
        return Ok(read(&all, limits)?.unwrap_or_default());
    }
    let mut out = Vec::new();
    let Some(parts) = raw.get::<Array<'_>>(b"Contents") else {
        return Ok(out);
    };
    for part in parts.filter_iter::<Stream<'_>>() {
        if let Some(part) = read(&part, limits)? {
            out.extend(part);
            out.push(b' ');
        }
        if out.len() > limits.max_stream_bytes {
            return Err(Error::BudgetExceeded("a page is too large".into()));
        }
    }
    Ok(out)
}

/// Whether every `q` has its `Q`, and none is without.
fn is_balanced(data: &[u8], limits: Limits) -> Result<bool> {
    let mut open = 0usize;
    for op in &parse(data, limits)? {
        match op.name.as_slice() {
            b"q" => open += 1,
            b"Q" if open == 0 => return Ok(false),
            b"Q" => open -= 1,
            _ => {}
        }
    }
    Ok(open == 0)
}

/// The content of a page so that it ends every state it begins, and the names in it.
pub(crate) fn content(
    data: &[u8],
    lists: &Resources<'_>,
    limits: Limits,
) -> Result<(Vec<u8>, Names)> {
    let names = Names::read(data, lists, limits)?;
    let data = if is_balanced(data, limits)? {
        data.to_vec()
    } else {
        balanced(data, limits)?
    };
    Ok((data, names))
}

/// The own lists of a drawing or a pattern, with what it uses.
pub(crate) fn of_stream(
    stream: &Stream<'_>,
    copier: &mut PdfCopier<'_>,
    limits: Limits,
    dst: &mut PdfBuilder,
    depth: usize,
) -> Result<Option<PdfVal>> {
    let dict = stream.dict();
    let Some(own) = dict.get::<Dict<'_>>(b"Resources") else {
        return Ok(None);
    };
    // A picture has nothing to use them for.
    if dict.get::<Name<'_>>(b"Subtype").as_deref() == Some(b"Image".as_slice()) {
        return Ok(None);
    }
    let own = Resources::new(own);
    let names = Names::read(&decoded(stream, limits)?, &own, limits)?;
    names.copy(&own, copier, dst, depth).map(Some)
}

/// The same for a font whose letters are drawings.
pub(crate) fn of_font(
    font: &Dict<'_>,
    copier: &mut PdfCopier<'_>,
    limits: Limits,
    dst: &mut PdfBuilder,
    depth: usize,
) -> Result<Option<PdfVal>> {
    let own = font.get::<Dict<'_>>(b"Resources");
    let (Some(own), Some(letters)) = (own, font.get::<Dict<'_>>(b"CharProcs")) else {
        return Ok(None);
    };
    let own = Resources::new(own);
    let mut names = Names::default();
    for letter in letters.keys() {
        if let Some(letter) = letters.get::<Stream<'_>>(&letter) {
            names.add(&letter, &own, limits)?;
        }
    }
    names.copy(&own, copier, dst, depth).map(Some)
}

/// The content of a page, or `None` when a part of it is missing, cannot be read or is too much for
/// `limits`. What draws the page passes over a part that is missing.
pub(crate) fn page_content(page: &Page<'_>, limits: Limits) -> Option<Vec<u8>> {
    read_content(page, limits, &mut 0)
}

/// The same. `read` grows by what was unpacked for it, also for one that is too much.
pub(crate) fn read_content(page: &Page<'_>, limits: Limits, read: &mut usize) -> Option<Vec<u8>> {
    let mut data_of = |part: &Stream<'_>| {
        let data = drawing_data(part, limits);
        let size = data.as_ref().map_or_else(
            || expansion_limit(part.raw_data().len(), limits).min(limits.max_stream_bytes),
            Vec::len,
        );
        *read = read.saturating_add(size);
        data
    };
    let raw = page.raw();
    if let Some(all) = raw.get::<Stream<'_>>(b"Contents") {
        return data_of(&all);
    }
    let Some(parts) = raw.get::<Array<'_>>(b"Contents") else {
        return (!raw.contains_key(b"Contents")).then(Vec::new);
    };
    let mut out = Vec::new();
    for part in parts.raw_iter() {
        let part = match part {
            MaybeRef::Ref(id) => page.xref().get::<Stream<'_>>(id.into()),
            MaybeRef::NotRef(Object::Stream(part)) => Some(part),
            MaybeRef::NotRef(_) => None,
        };
        out.extend(data_of(&part?)?);
        // A word does not go on in the next part.
        out.push(b' ');
        if out.len() > limits.max_stream_bytes {
            return None;
        }
    }
    Some(out)
}

/// Whether all parts of the content of a page are there.
pub(crate) fn is_whole(doc: &Document, page: usize) -> bool {
    let page = doc.raw_pdf().pages().get(page);
    page.is_some_and(|page| page_content(page, doc.limits()).is_some())
}
