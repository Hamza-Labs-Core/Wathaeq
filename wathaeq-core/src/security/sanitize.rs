// SPDX-License-Identifier: MPL-2.0
//! Inspect and discard selected information before compact serialization.

use crate::writer::{PdfBuilder, PdfVal, SaveMode, SaveOptions};
use crate::{Document, EditSession, Error, Limits, Result};
use std::collections::HashSet;

/// Categories present in a document, or selected for removal.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct HiddenInformation {
    pub metadata: bool,
    pub comments: bool,
    pub files: bool,
    pub forms: bool,
    pub layers: bool,
    pub bookmarks: bool,
    pub structure: bool,
}

fn name<'a>(v: &'a PdfVal, key: &[u8]) -> &'a [u8] {
    match v.dict_get(key) {
        Some(PdfVal::Name(n)) => n,
        _ => &[],
    }
}

struct Inspection {
    found: HiddenInformation,
    remove: HiddenInformation,
    archive: bool,
    off: HashSet<u32>,
    discard: HashSet<u32>,
    // In a resource list, names like /JS or /AA are chosen by the producer.
    resource_lists: HashSet<u32>,
}

fn resource_key(k: &[u8]) -> bool {
    matches!(
        k,
        b"Font"
            | b"XObject"
            | b"Properties"
            | b"ColorSpace"
            | b"ExtGState"
            | b"Shading"
            | b"Pattern"
            | b"CharProcs"
    )
}

impl Inspection {
    fn classify(&mut self, v: &PdfVal, list: bool) {
        if let PdfVal::Array(items) = v {
            for item in items {
                self.classify(item, false);
            }
        }
        for (key, value) in v.dict_entries().unwrap_or_default() {
            let resource = !list && resource_key(key);
            if let Some(id) = value.as_ref_num() {
                if resource {
                    self.resource_lists.insert(id);
                }
                if !list
                    && match key.as_slice() {
                        b"Metadata" | b"PieceInfo" => self.remove.metadata,
                        b"JS" | b"JavaScript" | b"AA" | b"AcroForm" | b"XFA" => self.remove.forms,
                        b"EmbeddedFiles" => self.remove.files,
                        b"Outlines" => self.remove.bookmarks,
                        b"StructTreeRoot" => self.remove.structure,
                        _ => false,
                    }
                {
                    self.discard.insert(id);
                }
            } else {
                self.classify(value, resource);
            }
        }
    }

    fn discard_value(&mut self, v: &PdfVal) -> bool {
        if let PdfVal::Ref(id, _) = v {
            return self.discard.contains(id);
        }
        let kind = name(v, b"Type");
        let subtype = name(v, b"Subtype");
        let mut drop = false;
        match subtype {
            b"Text" | b"FreeText" | b"Line" | b"Square" | b"Circle" | b"Polygon" | b"PolyLine"
            | b"Highlight" | b"Underline" | b"Squiggly" | b"StrikeOut" | b"Stamp" | b"Caret"
            | b"Ink" | b"Popup" | b"Redact" | b"Sound" | b"Watermark" => {
                self.found.comments = true;
                drop = self.remove.comments;
            }
            b"Widget" => {
                self.found.forms = true;
                drop = self.remove.forms;
            }
            b"FileAttachment" => {
                self.found.files = true;
                drop = self.remove.files;
            }
            _ => {}
        }
        if kind == b"EmbeddedFile"
            || v.dict_get(b"EF").is_some()
                && (kind == b"Filespec"
                    || v.dict_get(b"F").is_some()
                    || v.dict_get(b"UF").is_some())
        {
            self.found.files = true;
            drop |= self.remove.files;
        }
        if !name(v, b"FT").is_empty() && v.dict_get(b"T").is_some() {
            self.found.forms = true;
            drop |= self.remove.forms;
        }
        if kind == b"Metadata" {
            self.found.metadata = true;
            drop |= self.remove.metadata;
        }
        if matches!(
            name(v, b"S"),
            b"JavaScript"
                | b"Launch"
                | b"SubmitForm"
                | b"ResetForm"
                | b"ImportData"
                | b"GoToR"
                | b"GoToE"
                | b"Rendition"
                | b"Movie"
                | b"Sound"
                | b"Hide"
                | b"SetOCGState"
        ) {
            self.found.forms = true;
            drop |= self.remove.forms || self.archive;
        }
        if self.archive && matches!(subtype, b"Movie" | b"Sound" | b"RichMedia" | b"Screen") {
            drop = true;
        }
        if self.remove.layers {
            drop |= matches!(kind, b"OCG" | b"OCMD")
                || v.dict_get(b"OC")
                    .and_then(PdfVal::as_ref_num)
                    .is_some_and(|id| self.off.contains(&id));
        }
        drop
    }

    fn walk(&mut self, v: &mut PdfVal, list: bool) {
        if let PdfVal::Array(items) = v {
            items.retain_mut(|item| self.keep(item, false));
            return;
        }
        let Some(entries) = v.dict_entries_mut() else {
            return;
        };
        entries.retain_mut(|(k, value)| {
            if list {
                return self.keep(value, false);
            }
            let (found, remove) = (&mut self.found, self.remove);
            let cut = match k.as_slice() {
                b"Metadata" | b"PieceInfo" | b"LastModified" => {
                    found.metadata = true;
                    remove.metadata
                }
                b"EmbeddedFiles" | b"AF" | b"EF" | b"Collection" => {
                    found.files = true;
                    remove.files
                }
                b"AA" | b"JS" | b"JavaScript" | b"XFA" | b"OpenAction" | b"PresSteps"
                | b"Requirements" | b"Extensions" | b"NeedsRendering" | b"Perms"
                    if self.archive =>
                {
                    true
                }
                b"AcroForm" | b"AA" | b"JS" | b"JavaScript" | b"XFA" => {
                    found.forms = true;
                    remove.forms
                }
                b"OpenAction"
                    if !matches!(value, PdfVal::Array(_) | PdfVal::Name(_) | PdfVal::Str(_)) =>
                {
                    found.forms = true;
                    remove.forms
                }
                b"Outlines" => {
                    found.bookmarks = true;
                    remove.bookmarks
                }
                b"StructTreeRoot" | b"MarkInfo" | b"StructParents" | b"StructParent"
                | b"Threads" => {
                    found.structure = true;
                    remove.structure
                }
                b"OCProperties" | b"OC" => remove.layers,
                _ => false,
            };
            !cut && self.keep(value, resource_key(k))
        });
    }

    fn keep(&mut self, value: &mut PdfVal, list: bool) -> bool {
        if self.discard_value(value) {
            return false;
        }
        self.walk(value, list);
        true
    }
}

fn inspect(
    builder: &mut PdfBuilder,
    limits: Limits,
    remove: HiddenInformation,
    archive: bool,
) -> Result<HiddenInformation> {
    let mut scan = Inspection {
        archive,
        found: HiddenInformation::default(),
        remove,
        off: builder
            .layers()
            .iter()
            .filter_map(|(&id, layer)| (!layer.on).then_some(id))
            .collect(),
        discard: HashSet::new(),
        resource_lists: HashSet::new(),
    };
    scan.found.layers = !scan.off.is_empty();
    if let Some(id) = builder.info_id() {
        scan.found.metadata = true;
        if remove.metadata {
            builder.set_info_id(None);
            scan.discard.insert(id);
        }
    }
    // Classify indirect targets first, including annotations shared by page and structure trees.
    let ids = builder.live_ids(limits)?;
    for &id in &ids {
        if let Some(value) = builder.get_object(id) {
            scan.classify(value, scan.resource_lists.contains(&id));
            if scan.discard_value(value) {
                scan.discard.insert(id);
            }
        }
    }
    for id in ids {
        if let Some(value) = builder.get_object_mut(id) {
            scan.walk(value, scan.resource_lists.contains(&id));
        }
    }
    Ok(scan.found)
}

/// Remove actions without discarding form appearances or resource names such as /JS.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn prepare_archive(builder: &mut PdfBuilder, limits: Limits) -> Result<()> {
    let remove = HiddenInformation {
        files: true,
        metadata: true,
        ..HiddenInformation::default()
    };
    inspect(builder, limits, remove, true).map(|_| ())
}

impl EditSession {
    /// Inspect the current edits without writing anything to disk.
    pub fn hidden_information(&self) -> Result<HiddenInformation> {
        let mut found = HiddenInformation::default();
        self.save_changed(
            SaveOptions {
                mode: SaveMode::Compact,
                allow_decrypt: true,
            },
            None,
            &mut |builder| {
                found = inspect(builder, self.limits(), HiddenInformation::default(), false)?;
                Ok(())
            },
        )?;
        Ok(found)
    }

    /// Produce a new, garbage-collected file, including when no optional category is selected.
    pub fn sanitized(&self, remove: HiddenInformation, allow_decrypt: bool) -> Result<Vec<u8>> {
        let options = SaveOptions {
            mode: SaveMode::Compact,
            allow_decrypt,
        };
        let mut scrub =
            |builder: &mut PdfBuilder| inspect(builder, self.limits(), remove, false).map(|_| ());
        if !remove.layers {
            return self.save_changed(options, self.protection(), &mut scrub);
        }
        let base = self.save_open(SaveOptions {
            allow_decrypt: allow_decrypt
                || (self.can_protect()
                    && self
                        .protection()
                        .is_some_and(crate::Protection::asks_to_open)),
            ..options
        })?;
        let doc = Document::open(base.clone(), self.limits())?;
        let cleared = crate::redact::clear_layers(&doc, &base)
            .map_err(|e| Error::InvalidPdf(e.to_string()))?;
        let (doc, bytes) = match cleared {
            Some(bytes) => (Document::open(bytes.clone(), self.limits())?, bytes),
            None => (doc, base),
        };
        EditSession::try_from_document(doc.into(), bytes)?.save_changed(
            options,
            self.protection(),
            &mut scrub,
        )
    }
}
