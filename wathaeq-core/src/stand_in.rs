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
/// Largest copy of one page, and of all pages of a document together.
const MAX_PAGE: usize = 64 * 1024 * 1024;
const MAX_ALL: usize = 256 * 1024 * 1024;

/// The copies made so far, one place for each page.
#[derive(Default)]
pub(crate) struct StandIns {
    pages: Vec<OnceLock<Option<Box<Document>>>>,
    bytes: AtomicUsize,
}

impl StandIns {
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
            let made = made.filter(|(_, size)| {
                let all = self.stand_ins.bytes.fetch_add(*size, Ordering::Relaxed);
                all.saturating_add(*size) <= MAX_ALL
            });
            // Another thread may have been faster.
            let _ = place.set(made.map(|(copy, _)| Box::new(copy)));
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
        let mut out = PdfBuilder::new();
        let mut copier = PdfCopier::new(pdf, limits);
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
        if size > MAX_PAGE {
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
