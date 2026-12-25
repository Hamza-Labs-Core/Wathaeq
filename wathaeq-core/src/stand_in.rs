// SPDX-License-Identifier: MPL-2.0
//! A page with a picture that is too large or broken is drawn from a copy, in which a grey
//! box stands for that picture. The rest of the page stays readable.

use crate::document::Document;
use crate::error::Result;
use crate::preflight::{preflight_page, PreflightReport};
use crate::writer::{PdfBuilder, PdfCopier, PdfVal};
use hayro_syntax::object::Dict;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::OnceLock;

/// Leaving out one picture can make room for another to be checked, so this is repeated.
const ROUNDS: usize = 4;
/// Largest copy of one page. [`crate::Limits::max_stand_in_bytes`] is for all pages together.
const MAX_PAGE: usize = 64 * 1024 * 1024;

/// The copies made so far, one place for each page.
#[derive(Default)]
pub(crate) struct StandIns {
    pages: Vec<OnceLock<Option<Box<Document>>>>,
    bytes: AtomicUsize,
}

impl StandIns {
    /// Count a copy of `size` bytes, if all of them together stay within `most`.
    fn take(&self, size: usize, most: usize) -> bool {
        let used = self.bytes.fetch_add(size, Ordering::Relaxed);
        let fits = used.saturating_add(size) <= most;
        if !fits {
            self.bytes.fetch_sub(size, Ordering::Relaxed);
        }
        fits
    }

    pub(crate) fn new(pages: usize) -> Self {
        Self {
            pages: (0..pages).map(|_| OnceLock::new()).collect(),
            ..Self::default()
        }
    }
}

impl Document {
    /// A one-page copy of `page` without the pictures that `report` refused, or `None` when
    /// they are not all that is wrong with it.
    pub fn without_refused_images(
        &self,
        page: usize,
        report: &PreflightReport,
        cancel: &AtomicBool,
    ) -> Result<Option<&Document>> {
        let Some(place) = self.stand_ins.pages.get(page) else {
            return Ok(None);
        };
        if report.refused_images.is_empty() {
            return Ok(None);
        }
        if place.get().is_none() {
            let made = match self.stand_in(page, report, cancel, ROUNDS) {
                Ok(made) => made,
                // Asked again when the page is next drawn.
                Err(_) if cancel.load(Ordering::Relaxed) => {
                    return Err(crate::Error::Cancelled);
                }
                Err(error) => {
                    tracing::warn!(page, %error, "a page could not be drawn without its refused pictures");
                    None
                }
            };
            let most = self.limits().max_stand_in_bytes;
            let made = made.filter(|(_, size)| self.stand_ins.take(*size, most));
            let size = made.as_ref().map_or(0, |(_, size)| *size);
            // Another thread may have been faster. Its copy is counted, this one is dropped.
            if place.set(made.map(|(copy, _)| Box::new(copy))).is_err() {
                self.stand_ins.bytes.fetch_sub(size, Ordering::Relaxed);
            }
        }
        Ok(place.get().and_then(Option::as_deref))
    }

    fn stand_in(
        &self,
        page: usize,
        report: &PreflightReport,
        cancel: &AtomicBool,
        rounds: usize,
    ) -> Result<Option<(Document, usize)>> {
        let pdf = self.raw_pdf();
        let limits = self.limits();
        let used = self.stand_ins.bytes.load(Ordering::Relaxed);
        let most = MAX_PAGE
            .min(limits.max_stand_in_bytes / 2)
            .min(limits.max_stand_in_bytes.saturating_sub(used));
        let mut out = PdfBuilder::new();
        let mut copier = PdfCopier::new(pdf, limits);
        // Nothing is copied that would be thrown away.
        copier.keep_within(most);
        copier.mark_source_pages_tree_pruned();
        for (i, other) in pdf.pages().iter().enumerate() {
            if let Some(id) = other.raw().obj_id().filter(|_| i != page) {
                copier.mark_pruned(id);
            }
        }
        let grey = out.try_add_object(PdfVal::Stream {
            dict: vec![
                (b"Type".to_vec(), PdfVal::name(b"XObject")),
                (b"Subtype".to_vec(), PdfVal::name(b"Image")),
                (b"Width".to_vec(), PdfVal::Int(1)),
                (b"Height".to_vec(), PdfVal::Int(1)),
                (b"ColorSpace".to_vec(), PdfVal::name(b"DeviceGray")),
                (b"BitsPerComponent".to_vec(), PdfVal::Int(8)),
            ],
            data: vec![0xD6],
        })?;
        for id in &report.refused_images {
            copier.seed_mapping(*id, grey);
        }
        let pages = out.try_alloc_id()?;
        let only = copier.import_page(page, pages, &mut out)?;
        out.set_object(
            pages,
            PdfVal::Dict(vec![
                (b"Type".to_vec(), PdfVal::name(b"Pages")),
                (b"Kids".to_vec(), PdfVal::Array(vec![PdfVal::obj_ref(only)])),
                (b"Count".to_vec(), PdfVal::Int(1)),
            ]),
        );
        let mut catalog = vec![
            (b"Type".to_vec(), PdfVal::name(b"Catalog")),
            (b"Pages".to_vec(), PdfVal::obj_ref(pages)),
        ];
        // Hidden layers stay hidden.
        let layers = pdf
            .xref()
            .get::<Dict<'_>>(pdf.xref().root_id())
            .and_then(|root| root.get::<Dict<'_>>(b"OCProperties"));
        if let Some(layers) = layers {
            let layers = copier.convert_dict(&layers, &mut out, 1, &[])?;
            catalog.push((b"OCProperties".to_vec(), layers));
        }
        let root = out.try_add_object(PdfVal::Dict(catalog))?;
        out.set_catalog_id(root);
        if cancel.load(Ordering::Relaxed) {
            return Err(crate::Error::Cancelled);
        }
        let bytes = out.finish_compact(limits)?;
        let size = bytes.len();
        if size > most {
            return Ok(None);
        }
        let copy = Document::open(bytes, limits)?;
        let Some(drawn) = copy.raw_pdf().pages().first() else {
            return Ok(None);
        };
        let left = preflight_page(drawn, limits, Some(cancel))?;
        if !left.has_render_violation() {
            return Ok(Some((copy, size)));
        }
        if rounds == 0 || left.refused_images.is_empty() {
            return Ok(None);
        }
        copy.stand_in(0, &left, cancel, rounds - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::Limits;
    use pdf_writer::{Finish, Name, Pdf, Rect, Ref};

    const PAGES: usize = 6;

    /// Pages with 10 KB each and a picture that is far too large.
    fn sample(limits: Limits) -> Document {
        let mut pdf = Pdf::new();
        let page = |i: usize| Ref::new(10 + i as i32 * 2);
        pdf.catalog(Ref::new(1)).pages(Ref::new(2));
        pdf.pages(Ref::new(2))
            .kids((0..PAGES).map(page))
            .count(PAGES as i32);
        let content = format!("%{}\nq 100 0 0 100 0 0 cm /Im Do Q", "x".repeat(10_000));
        for i in 0..PAGES {
            let own = Ref::new(11 + i as i32 * 2);
            let mut p = pdf.page(page(i));
            p.media_box(Rect::new(0.0, 0.0, 200.0, 200.0));
            p.parent(Ref::new(2)).contents(own);
            p.resources().x_objects().pair(Name(b"Im"), Ref::new(3));
            p.finish();
            pdf.stream(own, content.as_bytes());
        }
        let mut image = pdf.stream(Ref::new(3), b"\0");
        image.pair(Name(b"Type"), Name(b"XObject"));
        image.pair(Name(b"Subtype"), Name(b"Image"));
        image.pair(Name(b"Width"), 60_000);
        image.pair(Name(b"Height"), 60_000);
        image.pair(Name(b"ColorSpace"), Name(b"DeviceGray"));
        image.pair(Name(b"BitsPerComponent"), 8);
        image.finish();
        Document::open(pdf.finish(), limits).unwrap()
    }

    /// How many pages get a copy, and how large all copies are.
    fn copies(most: usize) -> (usize, usize) {
        let limits = Limits {
            max_stand_in_bytes: most,
            ..Limits::attachment()
        };
        let doc = sample(limits);
        let cancel = AtomicBool::new(false);
        let count = || {
            let made = |i: &usize| {
                let page = &doc.raw_pdf().pages()[*i];
                let report = preflight_page(page, limits, Some(&cancel)).unwrap();
                assert_eq!(report.refused_images.len(), 1);
                let copy = doc.without_refused_images(*i, &report, &cancel);
                copy.unwrap().is_some()
            };
            (0..PAGES).filter(made).count()
        };
        let made = count();
        assert_eq!(count(), made, "asked again");
        (made, doc.stand_ins.bytes.load(Ordering::Relaxed))
    }

    #[test]
    fn copies_of_all_pages_together_stay_within_the_limit() {
        let (all, bytes) = copies(Limits::attachment().max_stand_in_bytes);
        assert_eq!(all, PAGES);
        let one = bytes / PAGES;
        assert!(one > 10_000);
        // Room for three and a half.
        let most = one * 7 / 2;
        let (some, bytes) = copies(most);
        assert_eq!(some, 3);
        assert!(bytes <= most);
        // A page gets half of the limit at most.
        assert_eq!(copies(one * 3 / 2), (0, 0));
    }
}
