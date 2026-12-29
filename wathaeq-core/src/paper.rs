// SPDX-License-Identifier: MPL-2.0
//! What a document lets be printed, and what of it does not get on the paper.
use crate::export::{page_to_form_xobject_opts, PrintScale};
use crate::overlay::WatermarkContent;
use crate::pages::{EditSession, OverlayLayer};
use crate::preflight::drawing_data;
use crate::print::{write_sheets, Sheet};
use crate::redact::paper::{on_paper, OnPaper};
use crate::writer::{PdfBuilder, PdfCopier};
use crate::{Document, EncryptionInfo, Error, Result};
use hayro_syntax::object::{Array, Dict, Name, Object, Stream, String as PdfString};
use std::sync::Arc;

/// What a comment or a field looks like now. One with several looks and none for its state shows
/// that for "Off", on the screen and on paper.
pub(crate) fn look_of<'a>(annot: &Dict<'a>) -> Option<Stream<'a>> {
    match annot.get::<Dict<'_>>(b"AP")?.get::<Object<'_>>(b"N")? {
        Object::Stream(look) => Some(look),
        Object::Dict(looks) => {
            let now = annot.get::<Name<'_>>(b"AS");
            now.and_then(|now| looks.get::<Stream<'_>>(now))
                .or_else(|| looks.get::<Stream<'_>>(b"Off"))
        }
        _ => None,
    }
}

/// A document as it goes on paper: without what is on layers that are off for
/// printing. Making it can take a while.
pub struct PaperDocument {
    pub(crate) source: OnPaper,
    pub(crate) prepared: std::sync::Mutex<crate::print::Prepared>,
}

/// What people see on the screen, but not on the paper.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NotPrinted {
    /// Comments that are not meant for paper, or that have no picture.
    pub comments: usize,
    /// Form fields with a value, in the same way.
    pub fields: usize,
    /// Places that are marked to be blacked out, and still can be read.
    pub marked: usize,
}

impl PaperDocument {
    /// Of the document as it is on screen.
    pub fn new(doc: &Arc<Document>) -> Result<Self> {
        Ok(Self {
            source: on_paper(doc)?,
            prepared: Default::default(),
        })
    }

    /// What is left to draw. It has the pages of the document it is made from.
    pub fn document(&self) -> &Document {
        &self.source.doc
    }

    /// Those of `pages` that cannot be printed as they are meant to be: they
    /// are damaged, a part of them is missing, or it is not clear what their
    /// layers hide.
    pub fn damaged(&self, pages: &[usize], cancelled: &dyn Fn() -> bool) -> Result<Vec<usize>> {
        let doc = &*self.source.doc;
        let mut bad = Vec::new();
        for &page in pages {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            // Each on its own, since a page that fails leaves half of itself.
            let mut copier = PdfCopier::new(doc.raw_pdf(), doc.limits());
            copier.mark_source_pages_tree_pruned();
            let form = page_to_form_xobject_opts(
                doc,
                page,
                &mut copier,
                &mut PdfBuilder::new(),
                true,
                false,
                doc.limits(),
                Some(&self.source),
            );
            if form.is_err() || !self.source.is_clear(page) {
                bad.push(page);
            }
        }
        Ok(bad)
    }

    /// Whether the page has a picture with more pixels than Wathaeq draws.
    pub fn is_picture_too_large(&self, page: usize) -> bool {
        self.source.has_too_large_picture(page)
    }

    /// The page as it is printed, if some of its comments are only for paper. Drawing
    /// [`Self::document`] does not show those.
    pub fn with_paper_comments(&self, page: usize) -> Result<Option<Document>> {
        let doc = &*self.source.doc;
        let Some(raw) = doc.raw_pdf().pages().get(page) else {
            return Ok(None);
        };
        // To be printed, and not to be seen.
        let is_one = |annot: Dict<'_>| {
            let flags = annot.get::<i32>(b"F").unwrap_or(0);
            flags & (2 | 4 | 32) == (4 | 32) && !self.source.hides(&annot)
        };
        let annots = raw.raw().get::<Array<'_>>(b"Annots");
        if !annots.is_some_and(|all| all.iter::<Dict<'_>>().any(is_one)) {
            return Ok(None);
        }
        self.alone(page, &|| false).map(Some)
    }

    /// One page as it is printed, in a document of its own.
    pub fn alone(&self, page: usize, cancelled: &dyn Fn() -> bool) -> Result<Document> {
        let doc = &*self.source.doc;
        let info = doc.page_info(page)?;
        let size = (info.width, info.height);
        let sheet = Sheet {
            size,
            pages: vec![(page, [0., 0., size.0, size.1])],
        };
        // This checks the page itself, so what is added below is only what places it.
        let pdf = write_sheets(self, &[sheet], PrintScale::Fit, "", false, cancelled)?;
        Document::open(pdf, doc.limits().for_placed_page())
    }

    /// What of `pages` does not get on the paper.
    pub fn not_printed(&self, pages: &[usize]) -> NotPrinted {
        let mut found = NotPrinted::default();
        let all = self.source.doc.raw_pdf().pages();
        for page in pages.iter().filter_map(|&page| all.get(page)) {
            let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
                continue;
            };
            for annot in annots.iter::<Dict<'_>>() {
                self.count(&annot, &mut found);
            }
        }
        found
    }

    fn count(&self, annot: &Dict<'_>, found: &mut NotPrinted) {
        let flags = annot.get::<i32>(b"F").unwrap_or(0);
        let has_size = annot
            .get::<[f64; 4]>(b"Rect")
            .is_some_and(|r| r[0] != r[2] && r[1] != r[3]);
        // Hidden, or not on the screen either.
        if flags & (2 | 32) != 0 || !has_size || self.source.hides(annot) {
            return;
        }
        let kind = annot.get::<Name<'_>>(b"Subtype");
        let kind = kind.as_deref().unwrap_or_default();
        if kind == b"Redact" {
            found.marked += 1;
            return;
        }
        // One of several looks can be missing on purpose, as an open box is.
        let is_off = annot.get::<Name<'_>>(b"AS").as_deref() == Some(b"Off".as_slice())
            && annot
                .get::<Dict<'_>>(b"AP")
                .is_some_and(|looks| looks.get::<Dict<'_>>(b"N").is_some());
        let has_look = match look_of(annot) {
            Some(look) => drawing_data(&look, self.source.doc.limits()).is_some(),
            None => is_off,
        };
        if flags & 4 != 0 && has_look {
            return;
        }
        match kind {
            b"Link" | b"Popup" => {}
            b"Widget" => found.fields += usize::from(has_value(annot)),
            // An answer has no place of its own on the page.
            _ if annot.contains_key(b"IRT") => {}
            _ => found.comments += 1,
        }
    }
}

/// Whether something was filled in. The value can be that of the field above.
fn has_value(field: &Dict<'_>) -> bool {
    let mut field = field.clone();
    for _ in 0..32 {
        match field.get::<Object<'_>>(b"V") {
            Some(Object::String(text)) => return !is_empty(&text),
            Some(Object::Name(name)) => return !matches!(&*name, b"Off" | b""),
            Some(Object::Array(list)) => return list.raw_iter().next().is_some(),
            Some(Object::Null(_)) | None => {}
            // A signature without a picture says nothing on the screen.
            Some(Object::Dict(_)) => return false,
            Some(_) => return true,
        }
        match field.get::<Dict<'_>>(b"Parent") {
            Some(parent) => field = parent,
            None => return false,
        }
    }
    false
}

fn is_empty(text: &PdfString<'_>) -> bool {
    let bytes = text.as_bytes();
    let bytes = bytes.strip_prefix(&[0xfe, 0xff]).unwrap_or(bytes);
    bytes.is_empty()
}

/// Whether the author lets the document be printed. Only an encrypted
/// document can say no.
pub fn may_print(doc: &Document) -> bool {
    allows(&doc.security_report().encryption, PRINT)
}

/// `bit` is that of the permission in the file.
fn allows(encryption: &EncryptionInfo, bit: i32) -> bool {
    permissions(encryption) & bit != 0
}

/// The one for printing at all, and the one for printing as well as the printer can.
const PRINT: i32 = 4;
const FINE: i32 = 2048;

/// All of them for a file that has none, and for its owner.
fn permissions(encryption: &EncryptionInfo) -> i32 {
    // The oldest kind of lock knows only the first six.
    let old = encryption.revision.is_some_and(|revision| revision < 3);
    encryption
        .binding()
        .map_or(-1, |bits| if old { bits | FINE } else { bits })
}

/// What the authors of a document allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rights {
    /// Printing it.
    pub print: bool,
    /// Printing it only as a picture that is not fine enough to make a good copy from.
    pub only_coarse: bool,
    /// Taking contents out of it, as an open PDF does.
    pub copy: bool,
}

impl EditSession {
    /// What the authors of the file and of all pages put into it allow. A
    /// document that was changed is not locked any more in memory, so the files
    /// it comes from are asked, and those used as a watermark.
    pub fn rights(&self) -> Rights {
        let of = |doc: &Document| permissions(&doc.security_report().encryption);
        let sources = self.active_source_indices().into_iter();
        let sources = sources.filter_map(|index| self.sources.get(index));
        let mut all = sources.fold(-1, |all, doc| all & of(doc));
        for layer in self.overlays() {
            let OverlayLayer::Watermark(mark) = layer else {
                continue;
            };
            let WatermarkContent::PdfPage { bytes, .. } = &mark.content else {
                continue;
            };
            // One that cannot be opened is not drawn.
            if let Ok(doc) = Document::open(bytes.clone(), self.limits()) {
                all &= of(&doc);
            }
        }
        Rights {
            print: all & PRINT != 0,
            only_coarse: all & PRINT != 0 && all & FINE == 0,
            copy: all & 16 != 0,
        }
    }

    /// Whether all of them let it be printed.
    pub fn may_print(&self) -> bool {
        self.rights().print
    }

    /// Whether all of them let contents be taken out.
    pub fn may_copy(&self) -> bool {
        self.rights().copy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_locked_document_forbids_printing() {
        let locked = |encrypted, permissions| EncryptionInfo {
            encrypted,
            permissions,
            ..EncryptionInfo::default()
        };
        assert!(allows(&locked(false, Some(0)), 4));
        assert!(allows(&locked(true, None), 4));
        assert!(allows(&locked(true, Some(-4)), 4));
        assert!(!allows(&locked(true, Some(-8)), 4));
        assert!(allows(&locked(true, Some(-8)), 16));
        assert!(!allows(&locked(true, Some(-20)), 16));
        let owner = EncryptionInfo {
            opened_by_owner: true,
            ..locked(true, Some(0))
        };
        assert!(allows(&owner, PRINT) && allows(&owner, 16));
    }

    #[test]
    fn the_oldest_locks_know_nothing_about_quality() {
        let locked = |revision| EncryptionInfo {
            encrypted: true,
            revision: Some(revision),
            permissions: Some(!FINE),
            ..EncryptionInfo::default()
        };
        assert!(allows(&locked(2), FINE));
        assert!(!allows(&locked(3), FINE) && !allows(&locked(6), FINE));
    }
}
