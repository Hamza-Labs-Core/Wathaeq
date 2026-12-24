// SPDX-License-Identifier: MPL-2.0
//! What a document lets be printed, and what of it does not get on the paper.
use crate::export::page_to_form_xobject_opts;
use crate::overlay::WatermarkContent;
use crate::pages::{EditSession, OverlayLayer};
use crate::redact::paper::{on_paper, OnPaper};
use crate::writer::{PdfBuilder, PdfCopier};
use crate::{Document, EncryptionInfo, Error, Result};
use hayro_syntax::object::{Array, Dict, Name, Object, String as PdfString};
use std::sync::Arc;

/// A document as it goes on paper: without what is on layers that are off for
/// printing. Making it can take a while.
pub struct PaperDocument(pub(crate) OnPaper);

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
        on_paper(doc).map(Self)
    }

    /// What is left to draw. It has the pages of the document it is made from.
    pub fn document(&self) -> &Document {
        &self.0.doc
    }

    /// Those of `pages` that cannot be printed as they are meant to be: they
    /// are damaged, a part of them is missing, or it is not clear what their
    /// layers hide.
    pub fn damaged(&self, pages: &[usize], cancelled: &dyn Fn() -> bool) -> Result<Vec<usize>> {
        let doc = &*self.0.doc;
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
                Some(&self.0),
            );
            if form.is_err() || !self.0.is_clear(page) {
                bad.push(page);
            }
        }
        Ok(bad)
    }

    /// What of `pages` does not get on the paper.
    pub fn not_printed(&self, pages: &[usize]) -> NotPrinted {
        let mut found = NotPrinted::default();
        let all = self.0.doc.raw_pdf().pages();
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
        if flags & (2 | 32) != 0 || !has_size || self.0.hides(annot) {
            return;
        }
        let kind = annot.get::<Name<'_>>(b"Subtype");
        let kind = kind.as_deref().unwrap_or_default();
        if kind == b"Redact" {
            found.marked += 1;
            return;
        }
        let looks = annot.get::<Dict<'_>>(b"AP");
        let has_look = match looks.and_then(|l| l.get::<Object<'_>>(b"N")) {
            Some(Object::Stream(look)) => look.decoded_data().is_ok(),
            // One of several looks can be empty on purpose, as an open box is.
            Some(Object::Dict(_)) => true,
            _ => false,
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
    allows(&doc.security_report().encryption, 4)
}

/// `bit` is that of the permission in the file.
fn allows(encryption: &EncryptionInfo, bit: i32) -> bool {
    !encryption.encrypted || encryption.permissions.is_none_or(|p| p & bit != 0)
}

impl EditSession {
    /// Whether the authors of the file and of all pages put into it let them be
    /// printed. A document that was changed is not locked any more in memory,
    /// so the files it comes from are asked, and those used as a watermark.
    pub fn may_print(&self) -> bool {
        self.sources_allow(4)
    }

    /// The same for taking contents out of the file, as an open PDF does.
    pub fn may_copy(&self) -> bool {
        self.sources_allow(16)
    }

    fn sources_allow(&self, bit: i32) -> bool {
        let sources = self.active_source_indices().into_iter();
        let mut sources = sources.filter_map(|index| self.sources.get(index));
        sources.all(|doc| allows(&doc.security_report().encryption, bit))
            && self.overlays().iter().all(|layer| {
                let OverlayLayer::Watermark(mark) = layer else {
                    return true;
                };
                let WatermarkContent::PdfPage { bytes, .. } = &mark.content else {
                    return true;
                };
                // One that cannot be opened is not drawn.
                let stamp = Document::open(bytes.clone(), self.limits()).ok();
                stamp.is_none_or(|doc| allows(&doc.security_report().encryption, bit))
            })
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
    }
}
