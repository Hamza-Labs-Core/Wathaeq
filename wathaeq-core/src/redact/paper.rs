// SPDX-License-Identifier: MPL-2.0
//! A document as it goes on paper. What is on a layer that is off for printing is taken out by the
//! rules of black-out, so that it is neither drawn nor somewhere in the file.

use super::layers::{clear, Layers};
use super::{checked_pdf_gen, drawn, needed, Change, Outcome, RedactError};
use crate::document::Document;
use crate::pages::EditSession;
use crate::writer::{PdfVal, SaveMode, SaveOptions};
use crate::{Error, Result};
use hayro_syntax::object::Dict;
use std::collections::BTreeSet;
use std::sync::Arc;

/// A document without what its layers hide from paper.
pub(crate) struct OnPaper {
    pub(crate) doc: Arc<Document>,
    layers: Option<Layers>,
    /// Pages, from 0, on which it cannot be said what is hidden.
    unclear: BTreeSet<usize>,
    /// The document with its layers.
    source: Arc<Document>,
}

impl OnPaper {
    /// Whether it is known what belongs on this page. Taking out what is hidden can lose the trace
    /// of a missing part, so the document from before that is asked.
    pub(crate) fn is_clear(&self, page: usize) -> bool {
        !self.unclear.contains(&page) && needed::is_whole(&self.source, page)
    }

    /// A comment or a field, or what it looks like, is on a layer that is off.
    pub(crate) fn hides(&self, annot: &Dict<'_>) -> bool {
        let layers = self.layers.as_ref();
        layers.is_some_and(|l| l.over(annot).is_some() || l.hides_annotation(annot))
    }
}

/// The document for paper. One without layers stays as it is.
pub(crate) fn on_paper(doc: &Arc<Document>) -> Result<OnPaper> {
    without_hidden(doc).map_err(|error| match error {
        RedactError::Other(error) => error,
        error => Error::InvalidPdf(error.to_string()),
    })
}

fn without_hidden(doc: &Arc<Document>) -> Outcome<OnPaper> {
    let limits = doc.limits();
    if Layers::read(doc).is_none() {
        return Ok(OnPaper {
            doc: Arc::clone(doc),
            layers: None,
            unclear: BTreeSet::new(),
            source: Arc::clone(doc),
        });
    }
    // Only ever in memory, so the password of the file can go.
    let open = SaveOptions {
        mode: SaveMode::Compact,
        allow_decrypt: true,
    };
    let base = EditSession::try_from_document(Arc::clone(doc), Vec::new())?.save_open(open)?;
    let whole = Document::open(base.clone(), limits)?;
    // First the state on paper becomes that of the file. All that follows, and the part that draws
    // the pages, knows only that one.
    let bytes = printed_state(&whole, &base)?;
    let paper = Document::open(bytes.clone(), limits)?;
    let (cleared, unclear) = match clear(&paper, &bytes, &BTreeSet::new())? {
        None => (paper, BTreeSet::new()),
        Some(cleared) => {
            let tidy = drawn::tidy(&cleared.doc, &cleared.bytes, &cleared.gone, &cleared.prints)?;
            let tidied = match tidy {
                Some(bytes) => Document::open(bytes, limits)?,
                None => cleared.doc,
            };
            (tidied, cleared.bad)
        }
    };
    if cleared.page_count() != whole.page_count() {
        return Err(RedactError::Unsure(0));
    }
    Ok(OnPaper {
        layers: Layers::read(&cleared),
        doc: Arc::new(cleared),
        unclear,
        source: Arc::clone(doc),
    })
}

/// The file with the layers that are off for printing off everywhere.
fn printed_state(doc: &Document, base: &[u8]) -> Outcome<Vec<u8>> {
    let Some(layers) = Layers::on_paper(doc) else {
        return Ok(base.to_vec());
    };
    let mut change = Change::new(doc, base)?;
    let root = change.xref().root_id();
    let gen = checked_pdf_gen(root.gen_number)?;
    let Some(mut catalog) = change.dict(root.obj_number, gen)? else {
        return Ok(base.to_vec());
    };
    let Some(mut all) = change.resolved(catalog.dict_get(b"OCProperties"))? else {
        return Ok(base.to_vec());
    };
    let mut off = Vec::new();
    for id in layers.numbers_off() {
        off.push(PdfVal::Ref(id.obj_number, checked_pdf_gen(id.gen_number)?));
    }
    let state = vec![(b"OFF".to_vec(), PdfVal::Array(off))];
    all.dict_set(b"D", PdfVal::Dict(state));
    catalog.dict_set(b"OCProperties", all);
    change.put(root.obj_number, gen, catalog);
    change.write()
}
