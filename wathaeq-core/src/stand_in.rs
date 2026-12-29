// SPDX-License-Identifier: MPL-2.0
//! A page with a picture that is too large or broken is drawn from a copy, in which a grey
//! box stands for that picture. The rest of the page stays readable.

use crate::document::Document;
use crate::error::Result;
use crate::preflight::{preflight_page, PreflightReport};
use crate::writer::{PdfBuilder, PdfCopier, PdfVal};
use hayro_syntax::object::Dict;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Leaving out one picture can make room for another to be checked, so this is repeated.
const ROUNDS: usize = 4;
/// Largest copy of one page. [`crate::Limits::max_stand_in_bytes`] is for all pages together.
const MAX_PAGE: usize = 64 * 1024 * 1024;

/// The copies that are kept, one place for each page.
pub(crate) struct StandIns(Mutex<Kept>);

struct Kept {
    pages: Vec<Place>,
    /// What the copies in `pages` take together.
    bytes: usize,
    /// Counts how often a copy was asked for, to know which was not needed for longest.
    clock: u64,
}

#[derive(Default)]
enum Place {
    /// Not made yet, or freed to make room for others.
    #[default]
    Missing,
    /// No copy helps here, however much room there is.
    Never,
    Made {
        copy: Arc<Document>,
        size: usize,
        seen: u64,
    },
}

impl Kept {
    /// The copy of a page, or that there never is one. `None` when it has to be made.
    fn find(&mut self, page: usize) -> Option<Option<Arc<Document>>> {
        self.clock += 1;
        match self.pages.get_mut(page) {
            Some(Place::Missing) => None,
            Some(Place::Made { copy, seen, .. }) => {
                *seen = self.clock;
                Some(Some(Arc::clone(copy)))
            }
            Some(Place::Never) | None => Some(None),
        }
    }

    /// Frees the copies that were not needed for longest, until `size` more bytes stay within
    /// `most`. One that is being drawn stays. False, with nothing freed, if that is not enough.
    fn make_room(&mut self, size: usize, most: usize) -> bool {
        let mut idle: Vec<(u64, usize, usize)> = Vec::new();
        for (page, place) in self.pages.iter().enumerate() {
            match place {
                // Others get theirs from here only, and not while this is locked.
                Place::Made { copy, size, seen } if Arc::strong_count(copy) == 1 => {
                    idle.push((*seen, page, *size));
                }
                _ => {}
            }
        }
        let free: usize = idle.iter().map(|(_, _, size)| size).sum();
        if (self.bytes - free).saturating_add(size) > most {
            return false;
        }
        idle.sort_unstable();
        let mut freed = 0usize;
        for (_, page, old) in idle {
            if self.bytes.saturating_add(size) <= most {
                break;
            }
            self.pages[page] = Place::Missing;
            self.bytes -= old;
            freed += 1;
        }
        if freed > 0 {
            tracing::debug!(
                freed,
                bytes = self.bytes,
                "freed copies of pages not seen lately"
            );
        }
        true
    }
}

impl StandIns {
    pub(crate) fn new(pages: usize) -> Self {
        Self(Mutex::new(Kept {
            pages: (0..pages).map(|_| Place::Missing).collect(),
            bytes: 0,
            clock: 0,
        }))
    }

    fn kept(&self) -> MutexGuard<'_, Kept> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Document {
    /// A one-page copy of `page` without the pictures that `report` refused, or `None` when
    /// they are not all that is wrong with it. Copies are kept for the next time, as long as
    /// they fit in [`crate::Limits::max_stand_in_bytes`]: the one that was not asked for longest
    /// goes first. While all of them are being drawn there can be no room, and `None` is for
    /// this time only.
    pub fn without_refused_images(
        &self,
        page: usize,
        report: &PreflightReport,
        cancel: &AtomicBool,
    ) -> Result<Option<Arc<Document>>> {
        if report.refused_images.is_empty() {
            return Ok(None);
        }
        if let Some(known) = self.stand_ins.kept().find(page) {
            return Ok(known);
        }
        // Other pages can be drawn while this one is made.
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
        let mut kept = self.stand_ins.kept();
        // Another thread may have been faster. Its copy is counted, this one is dropped.
        if let Some(known) = kept.find(page) {
            return Ok(known);
        }
        let Some((copy, size)) = made else {
            kept.pages[page] = Place::Never;
            return Ok(None);
        };
        if !kept.make_room(size, self.limits().max_stand_in_bytes) {
            tracing::warn!(
                page,
                size,
                bytes = kept.bytes,
                "no room for the copy of a page now"
            );
            return Ok(None);
        }
        let copy = Arc::new(copy);
        kept.bytes += size;
        kept.pages[page] = Place::Made {
            copy: Arc::clone(&copy),
            size,
            seen: kept.clock,
        };
        Ok(Some(copy))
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
        let most = MAX_PAGE.min(limits.max_stand_in_bytes / 2);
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

    /// Documents with room for this many bytes of copies.
    fn with_room(most: usize) -> Document {
        sample(Limits {
            max_stand_in_bytes: most,
            ..Limits::attachment()
        })
    }

    fn copy(doc: &Document, page: usize) -> Option<Arc<Document>> {
        let cancel = AtomicBool::new(false);
        let raw = &doc.raw_pdf().pages()[page];
        let report = preflight_page(raw, doc.limits(), Some(&cancel)).unwrap();
        assert_eq!(report.refused_images.len(), 1);
        doc.without_refused_images(page, &report, &cancel).unwrap()
    }

    fn bytes(doc: &Document) -> usize {
        doc.stand_ins.kept().bytes
    }

    fn kept(doc: &Document) -> Vec<usize> {
        let kept = doc.stand_ins.kept();
        let is_made = |page: &usize| matches!(kept.pages[*page], Place::Made { .. });
        (0..PAGES).filter(is_made).collect()
    }

    /// The size of one copy.
    fn one() -> usize {
        let doc = with_room(Limits::attachment().max_stand_in_bytes);
        assert!((0..PAGES).all(|page| copy(&doc, page).is_some()));
        assert_eq!(kept(&doc).len(), PAGES);
        let one = bytes(&doc) / PAGES;
        assert!(one > 10_000);
        one
    }

    /// Whoever reads a long file to its end sees all of its pages, and what is kept of those
    /// before stays within the limit.
    #[test]
    fn copies_not_seen_lately_make_room_for_the_next_page() {
        // Room for three and a half.
        let most = one() * 7 / 2;
        let doc = with_room(most);
        for page in (0..PAGES).chain([0, 1]) {
            assert!(copy(&doc, page).is_some(), "page {page}");
            assert!(bytes(&doc) <= most, "page {page}");
        }
        assert_eq!(kept(&doc), [0, 1, 5]);
        // One that is asked for again is not the oldest any more.
        let again = copy(&doc, 5).unwrap();
        drop(again);
        assert!(copy(&doc, 2).is_some());
        assert_eq!(kept(&doc), [1, 2, 5]);
    }

    #[test]
    fn a_copy_that_is_being_drawn_is_not_freed() {
        let doc = with_room(one() * 7 / 2);
        let drawn: Vec<_> = (0..3).map(|page| copy(&doc, page).unwrap()).collect();
        assert!(copy(&doc, 3).is_none(), "there is no room now");
        assert_eq!(kept(&doc), [0, 1, 2]);
        // It is the same copy as long as it is kept.
        assert!(Arc::ptr_eq(&drawn[1], &copy(&doc, 1).unwrap()));
        drop(drawn);
        assert!(copy(&doc, 3).is_some(), "the page is tried again");
        assert_eq!(kept(&doc), [1, 2, 3]);
    }

    #[test]
    fn a_page_gets_half_of_the_room_at_most() {
        let doc = with_room(one() * 3 / 2);
        for page in (0..PAGES).chain([0]) {
            assert!(copy(&doc, page).is_none());
        }
        assert_eq!((kept(&doc).len(), bytes(&doc)), (0, 0));
    }
}
