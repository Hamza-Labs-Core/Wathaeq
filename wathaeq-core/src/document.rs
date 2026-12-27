// SPDX-License-Identifier: MPL-2.0
//! Top-level read-only `Document` handle for Wathaeq.

use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::outline::{
    extract_embedded_files, extract_named_dests, extract_outline, extract_page_links, page_id_map,
    EmbeddedFile, OutlineItem,
};
use crate::search::{find_with_options, SearchMatch, SearchOptions};
use crate::security::{
    decode_pdf_string_bounded, is_owner, scan_security, verify_xref_prev_chain, LinkTarget,
    SecurityReport, XrefChainOutcome,
};
use crate::stand_in::StandIns;
use crate::text::{extract_page_text, PageText};
use hayro_syntax::object::ObjectIdentifier;
use hayro_syntax::{DecryptionError, LoadPdfError, Pdf, PdfVersion};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

/// Hard upper bound on search matches returned for a single query (prevents memory blowup on
/// common 1-character queries across huge documents).
pub const MAX_SEARCH_MATCHES: usize = 10_000;

/// Axis-aligned rectangle in rendered page points (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Left X coordinate in points.
    pub x: f32,
    /// Top Y coordinate in points.
    pub y: f32,
    /// Width in points.
    pub w: f32,
    /// Height in points.
    pub h: f32,
}

impl Rect {
    /// Whether this box lies wholly outside the visible, rotated page.
    pub fn off_page(&self, info: PageInfo) -> bool {
        self.x >= info.width
            || self.y >= info.height
            || self.x + self.w <= 0.0
            || self.y + self.h <= 0.0
    }

    /// True if `(px, py)` lies inside this rectangle.
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

/// Clickable link region on a rendered page.
#[derive(Debug, Clone, PartialEq)]
pub struct PageLink {
    /// Hit box in rendered top-left page points.
    pub rect: Rect,
    /// Validated destination or blocked action kind.
    pub target: LinkTarget,
    // Position among all Link dictionaries, including destinations we could not read.
    pub(crate) ordinal: usize,
}

/// Decoded document metadata (Debug output is redacted to avoid leaking document titles/authors).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Metadata {
    /// PDF version string (e.g., `"1.7"`, `"2.0"`).
    pub pdf_version: String,
    /// Document title (`/Title`).
    pub title: Option<String>,
    /// Document author (`/Author`).
    pub author: Option<String>,
    /// Document subject (`/Subject`).
    pub subject: Option<String>,
    /// Creator application (`/Creator`).
    pub creator: Option<String>,
    /// Producer library (`/Producer`).
    pub producer: Option<String>,
}

impl fmt::Debug for Metadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Metadata")
            .field("pdf_version", &self.pdf_version)
            .field("has_title", &self.title.is_some())
            .field("has_author", &self.author.is_some())
            .field("has_subject", &self.subject.is_some())
            .field("has_creator", &self.creator.is_some())
            .field("has_producer", &self.producer.is_some())
            .finish()
    }
}

/// Geometry of a single page in points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageInfo {
    /// Zero-based page index.
    pub index: usize,
    /// Rendered width in points (after `/CropBox` and `/Rotate`).
    pub width: f32,
    /// Rendered height in points (after `/CropBox` and `/Rotate`).
    pub height: f32,
    /// Inherent page rotation in degrees (`0`, `90`, `180`, `270`).
    pub rotation: u16,
}

/// A parsed, security-inspected, read-only PDF document.
///
/// Cheaply shareable across worker threads via `Arc<Document>`.
pub struct Document {
    pdf: Arc<Pdf>,
    limits: Limits,
    metadata: Metadata,
    pages: Vec<PageInfo>,
    total_pages: usize,
    page_ids: HashMap<ObjectIdentifier, usize>,
    named_dests: HashMap<(bool, Vec<u8>), usize>,
    security: SecurityReport,
    pub(crate) outline: Vec<OutlineItem>,
    embedded_files: Vec<EmbeddedFile>,
    more_embedded_files: bool,
    text_cache: Vec<OnceLock<PageText>>,
    links_cache: Vec<OnceLock<Vec<PageLink>>>,
    /// Whether black-out can look at each page, once it is known.
    looks: Vec<OnceLock<bool>>,
    pub(crate) stand_ins: StandIns,
    truncated: bool,
}

impl Document {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn recipient_access(&mut self, permissions: i32) {
        let encryption = &mut self.security.encryption;
        encryption.encrypted = true;
        encryption.permissions = Some(permissions);
        encryption.opened_by_owner = permissions & 2 != 0;
        encryption.cipher = Some("Adobe.PubSec AES-256".into());
        encryption.revision = None;
    }

    /// Open a PDF from raw bytes under `limits`, without a password.
    pub fn open(bytes: Vec<u8>, limits: Limits) -> Result<Self> {
        Self::open_with(bytes, None, limits)
    }

    /// Open a PDF from raw bytes using `password` under `limits`.
    pub fn open_with_password(bytes: Vec<u8>, password: &str, limits: Limits) -> Result<Self> {
        Self::open_with(bytes, Some(password), limits)
    }

    /// Open a PDF from raw bytes under `limits`, with a password if there is one.
    #[tracing::instrument(level = "info", skip(bytes, password), fields(bytes = bytes.len()))]
    pub fn open_with(bytes: Vec<u8>, password: Option<&str>, limits: Limits) -> Result<Self> {
        let limits = limits.clamped();
        if bytes.len() > limits.max_input_bytes {
            tracing::warn!(
                actual = bytes.len(),
                limit = limits.max_input_bytes,
                "rejected oversized PDF input"
            );
            return Err(Error::InputTooLarge {
                actual: bytes.len(),
                limit: limits.max_input_bytes,
            });
        }

        // Walk the real `startxref` -> `/Prev` (and `/XRefStm`) trailer chain (never confused by
        // bookmark `/Prev` keys), strictly rejecting cycles, excessive depth, and XRef / ObjStm
        // decompression bombs before `Pdf` decodes them.
        let xref_outcome = verify_xref_prev_chain(&bytes, limits)?;

        let mut normalized = None;
        let loaded = match password {
            Some(password) => {
                // Other apps change a password before they use it: "é" typed in two parts is the
                // same as "é" typed at once.
                let other = crate::protect::prepare(password)
                    .ok()
                    .filter(|other| other != password.as_bytes())
                    .and_then(|other| String::from_utf8(other).ok());
                match other {
                    None => Pdf::new_with_password(bytes, password),
                    Some(other) => {
                        let bytes = Arc::new(bytes);
                        match Pdf::new_with_password(Arc::clone(&bytes), password) {
                            Err(LoadPdfError::Decryption(DecryptionError::PasswordProtected)) => {
                                Pdf::new_with_password(bytes, normalized.insert(other))
                            }
                            loaded => loaded,
                        }
                    }
                }
            }
            None => Pdf::new(bytes),
        };
        let pdf = loaded.map_err(|err| match err {
            LoadPdfError::Decryption(DecryptionError::PasswordProtected) => Error::PasswordRequired,
            LoadPdfError::Decryption(DecryptionError::InvalidEncryption) => {
                Error::EncryptionUnsupported("invalid encryption dictionary".to_string())
            }
            LoadPdfError::Decryption(DecryptionError::UnsupportedAlgorithm) => {
                Error::EncryptionUnsupported("unsupported encryption algorithm".to_string())
            }
            LoadPdfError::Invalid => {
                Error::InvalidPdf("could not parse PDF xref or page tree".to_string())
            }
        })?;

        if pdf.len() > limits.max_objects {
            tracing::warn!(
                objects = pdf.len(),
                limit = limits.max_objects,
                "rejected PDF exceeding object budget"
            );
            return Err(Error::BudgetExceeded(format!(
                "PDF defines {} objects (limit: {})",
                pdf.len(),
                limits.max_objects
            )));
        }

        let raw_pages = pdf.pages();
        let total_pages = raw_pages.len();
        let truncated_pages = total_pages > limits.max_pages;
        let exposed_count = total_pages.min(limits.max_pages);
        if exposed_count == 0 {
            return Err(Error::InvalidPdf("PDF contains no pages".to_string()));
        }

        let mut pages = Vec::with_capacity(exposed_count);
        for (index, page) in raw_pages.iter().take(exposed_count).enumerate() {
            let (raw_w, raw_h) = page.render_dimensions();
            if !raw_w.is_finite() || !raw_h.is_finite() || raw_w <= 0.0 || raw_h <= 0.0 {
                return Err(Error::InvalidPdf(format!(
                    "page {} has invalid non-finite or non-positive dimensions",
                    index + 1
                )));
            }
            if raw_w > limits.max_page_dim_pt || raw_h > limits.max_page_dim_pt {
                return Err(Error::BudgetExceeded(format!(
                    "page {} dimensions ({raw_w}x{raw_h} pt) exceed limit ({} pt)",
                    index + 1,
                    limits.max_page_dim_pt
                )));
            }
            let rotation = match page.rotation() {
                hayro_syntax::page::Rotation::None => 0,
                hayro_syntax::page::Rotation::Horizontal => 90,
                hayro_syntax::page::Rotation::Flipped => 180,
                hayro_syntax::page::Rotation::FlippedHorizontal => 270,
            };
            pages.push(PageInfo {
                index,
                width: raw_w.max(1.0),
                height: raw_h.max(1.0),
                rotation,
            });
        }

        let page_ids = page_id_map(&pdf, exposed_count);
        let (named_dests, dests_truncated) =
            extract_named_dests(&pdf, &page_ids, exposed_count, limits);
        let (embedded_files, ef_truncated) = extract_embedded_files(&pdf, limits);
        let (outline, outline_truncated) =
            extract_outline(&pdf, &page_ids, &named_dests, exposed_count, limits);
        let mut security = scan_security(&pdf, pdf.data().as_ref(), limits);
        if security.depth_exceeded {
            tracing::warn!(
                limit = limits.max_depth,
                "rejected PDF containing object nesting beyond max_depth"
            );
            return Err(Error::BudgetExceeded(format!(
                "PDF object nesting exceeds configured depth limit ({})",
                limits.max_depth
            )));
        }
        security.embedded_files = embedded_files.len();
        security.encryption.opened_by_owner = security.encryption.encrypted
            && normalized
                .as_deref()
                .or(password)
                .is_some_and(|p| is_owner(&pdf, pdf.data().as_ref(), p));
        if truncated_pages
            || dests_truncated
            || ef_truncated
            || outline_truncated
            || xref_outcome == XrefChainOutcome::Incomplete
        {
            security.truncated = true;
        }
        let truncated = security.truncated;

        let raw_meta = pdf.metadata();
        let max_s = limits.max_string_bytes;
        let metadata = Metadata {
            pdf_version: format_version(pdf.version()),
            title: raw_meta
                .title
                .as_deref()
                .map(|b| decode_pdf_string_bounded(b, max_s)),
            author: raw_meta
                .author
                .as_deref()
                .map(|b| decode_pdf_string_bounded(b, max_s)),
            subject: raw_meta
                .subject
                .as_deref()
                .map(|b| decode_pdf_string_bounded(b, max_s)),
            creator: raw_meta
                .creator
                .as_deref()
                .map(|b| decode_pdf_string_bounded(b, max_s)),
            producer: raw_meta
                .producer
                .as_deref()
                .map(|b| decode_pdf_string_bounded(b, max_s)),
        };

        let text_cache = (0..exposed_count).map(|_| OnceLock::new()).collect();
        let links_cache = (0..exposed_count).map(|_| OnceLock::new()).collect();
        let looks = (0..exposed_count).map(|_| OnceLock::new()).collect();

        tracing::info!(
            pages = exposed_count,
            total_pages,
            version = %metadata.pdf_version,
            truncated,
            outline_items = outline.len(),
            embedded_files = embedded_files.len(),
            "opened PDF document"
        );

        Ok(Self {
            pdf: Arc::new(pdf),
            limits,
            metadata,
            pages,
            total_pages,
            page_ids,
            named_dests,
            security,
            outline,
            embedded_files,
            more_embedded_files: ef_truncated,
            text_cache,
            links_cache,
            looks,
            stand_ins: StandIns::new(exposed_count),
            truncated,
        })
    }

    /// Share the parsed PDF with an editing session when only a borrowed document is
    /// available. Keep the caller's text, link and rendering caches out of the copy.
    pub(crate) fn without_caches(&self) -> Self {
        let count = self.page_count();
        Self {
            pdf: Arc::clone(&self.pdf),
            limits: self.limits,
            metadata: self.metadata.clone(),
            pages: self.pages.clone(),
            total_pages: self.total_pages,
            page_ids: self.page_ids.clone(),
            named_dests: self.named_dests.clone(),
            security: self.security.clone(),
            outline: self.outline.clone(),
            embedded_files: self.embedded_files.clone(),
            more_embedded_files: self.more_embedded_files,
            text_cache: (0..count).map(|_| OnceLock::new()).collect(),
            links_cache: (0..count).map(|_| OnceLock::new()).collect(),
            looks: (0..count).map(|_| OnceLock::new()).collect(),
            stand_ins: StandIns::new(count),
            truncated: self.truncated,
        }
    }

    pub(crate) fn authorized_copy(&self, password: &str) -> Option<Self> {
        if password.is_empty() {
            return None;
        }
        // Use the same security handler and owner-entry check as initial open.
        // Successful decryption alone also accepts the opening password.
        let bytes = self.pdf.data().as_ref().to_vec();
        Self::open_with_password(bytes, password, self.limits)
            .ok()
            .filter(|doc| doc.security.encryption.opened_by_owner)
    }

    /// What `look` found out about the page. It is asked only once.
    pub(crate) fn can_look(&self, page: usize, look: impl FnOnce() -> bool) -> bool {
        self.looks
            .get(page)
            .is_some_and(|known| *known.get_or_init(look))
    }

    /// Underlying `hayro_syntax::Pdf` for `wathaeq-render`.
    pub fn raw_pdf(&self) -> &Pdf {
        &self.pdf
    }

    /// Active resource limits (clamped to hard ceilings).
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Number of exposed pages.
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Total pages declared by the PDF before any `Limits::max_pages` truncation.
    pub fn total_pages(&self) -> usize {
        self.total_pages
    }

    /// True if `Limits::max_pages` truncated this document so not all pages are exposed.
    pub fn has_unexposed_pages(&self) -> bool {
        self.total_pages != self.pages.len()
    }

    /// Metadata extracted from the document info dictionary and version header.
    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// Geometry of every exposed page.
    pub fn pages(&self) -> &[PageInfo] {
        &self.pages
    }

    /// Geometry of a single page.
    pub fn page_info(&self, page: usize) -> Result<PageInfo> {
        self.pages.get(page).copied().ok_or(Error::PageOutOfBounds {
            page,
            count: self.pages.len(),
        })
    }

    /// Security report produced on open (active content neutralized, signatures, encryption).
    /// Signature summaries describe the current file. For historical and cryptographic
    /// checks, call [crate::verify_signatures] separately.
    pub fn security_report(&self) -> &SecurityReport {
        &self.security
    }

    /// True if page count, object scan, or traversal hit a safety budget.
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Flattened `/Outlines` bookmark tree.
    pub fn outline(&self) -> &[OutlineItem] {
        &self.outline
    }

    /// Read-only list of embedded files.
    pub fn embedded_files(&self) -> &[EmbeddedFile] {
        &self.embedded_files
    }

    /// Not every embedded file is in that list, because there are too many.
    pub fn has_more_embedded_files(&self) -> bool {
        self.more_embedded_files
    }

    /// Lazily extract and cache logical text & glyph geometry for `page`.
    pub fn page_text(&self, page: usize) -> Result<&PageText> {
        let slot = self.text_cache.get(page).ok_or(Error::PageOutOfBounds {
            page,
            count: self.pages.len(),
        })?;
        Ok(slot.get_or_init(|| {
            let raw_page = &self.pdf.pages()[page];
            extract_page_text(raw_page, self.limits, None, &[])
        }))
    }

    /// Extract text for `page` cooperatively checking `cancel` without cloning cached `PageText`.
    pub fn page_text_cancellable(&self, page: usize, cancel: &AtomicBool) -> Result<&PageText> {
        let slot = self.text_cache.get(page).ok_or(Error::PageOutOfBounds {
            page,
            count: self.pages.len(),
        })?;
        if let Some(cached) = slot.get() {
            return Ok(cached);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        let raw_page = &self.pdf.pages()[page];
        let extracted = extract_page_text(raw_page, self.limits, Some(cancel), &[]);
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        Ok(slot.get_or_init(|| extracted))
    }

    /// The text of `page` without what its annotations, such as form fields and comments, write in
    /// one of the `areas` (in rendered page points). Not cached.
    pub fn page_text_without(&self, page: usize, areas: &[Rect]) -> Result<PageText> {
        self.page_info(page)?;
        let raw_page = &self.pdf.pages()[page];
        Ok(extract_page_text(raw_page, self.limits, None, areas))
    }

    /// Lazily extract and cache link annotations for `page`.
    pub fn page_links(&self, page: usize) -> Result<&[PageLink]> {
        let slot = self.links_cache.get(page).ok_or(Error::PageOutOfBounds {
            page,
            count: self.pages.len(),
        })?;
        Ok(slot
            .get_or_init(|| {
                let raw_page = &self.pdf.pages()[page];
                extract_page_links(
                    raw_page,
                    &self.page_ids,
                    &self.named_dests,
                    self.pages.len(),
                    self.limits,
                )
            })
            .as_slice())
    }

    /// Find the first link annotation whose hit box contains `(x, y)` in rendered page points.
    pub fn link_at(&self, page: usize, x: f32, y: f32) -> Result<Option<&PageLink>> {
        let links = self.page_links(page)?;
        Ok(links.iter().find(|l| l.rect.contains(x, y)))
    }

    /// Search across all exposed pages using Arabic-aware and case-folded matching (capped at `MAX_SEARCH_MATCHES`).
    #[tracing::instrument(level = "debug", skip(self, query))]
    pub fn search(&self, query: &str) -> Vec<SearchMatch> {
        let cancel = AtomicBool::new(false);
        let order: Vec<usize> = (0..self.pages.len()).collect();
        self.search_cancellable_with_cap(query, &order, &cancel)
            .map(|(m, _)| m)
            .unwrap_or_default()
    }

    /// Search across all exposed pages in `page_order` while cooperatively checking `cancel`.
    pub fn search_cancellable(
        &self,
        query: &str,
        page_order: &[usize],
        cancel: &AtomicBool,
    ) -> Result<Vec<SearchMatch>> {
        self.search_cancellable_with_cap(query, page_order, cancel)
            .map(|(m, _)| m)
    }

    /// Search across all exposed pages in `page_order` with per-page match-budget enforcement
    /// and cooperative cancellation, returning `(matches, capped)`.
    pub fn search_cancellable_with_cap(
        &self,
        query: &str,
        page_order: &[usize],
        cancel: &AtomicBool,
    ) -> Result<(Vec<SearchMatch>, bool)> {
        let mut out = Vec::new();
        let capped = self.search_progressive(
            query,
            page_order,
            cancel,
            SearchOptions::default(),
            |_, matches| out.extend(matches),
        )?;
        out.sort_by_key(|m| (m.page, m.start));
        Ok((out, capped))
    }

    /// Deliver matching pages in the requested order. Returns whether the cap was exceeded.
    pub fn search_progressive(
        &self,
        query: &str,
        page_order: &[usize],
        cancel: &AtomicBool,
        options: SearchOptions,
        mut emit: impl FnMut(&str, Vec<SearchMatch>),
    ) -> Result<bool> {
        if query.trim().is_empty() {
            return Ok(false);
        }
        let mut count = 0;
        let mut capped = false;
        for &page_idx in page_order {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            if page_idx >= self.pages.len() {
                continue;
            }
            let remaining = MAX_SEARCH_MATCHES.saturating_sub(count);
            let pt = self.page_text_cancellable(page_idx, cancel)?;
            // Glyphs are already relative to the rotated intersection of CropBox and
            // MediaBox. Blank each hidden byte so snippets omit it and highlights
            // keep their original UTF-8 offsets, including after Arabic letters.
            let info = self.page_info(page_idx)?;
            let mut masked = None;
            for glyph in &pt.glyphs {
                if glyph.rect.off_page(info) {
                    let bytes = masked.get_or_insert_with(|| pt.text.as_bytes().to_vec());
                    bytes[glyph.byte_start..glyph.byte_end].fill(b' ');
                }
            }
            let text = match masked.as_deref() {
                Some(bytes) => std::str::from_utf8(bytes)
                    .map_err(|_| Error::InvalidPdf("invalid glyph range".into()))?,
                None => pt.text.as_str(),
            };
            let (page_matches, page_capped) =
                find_with_options(page_idx, text, query, remaining, Some(cancel), options)?;
            count += page_matches.len();
            if !page_matches.is_empty() {
                emit(text, page_matches);
            }
            if page_capped {
                capped = true;
                break;
            }
        }
        Ok(capped)
    }
}

impl fmt::Debug for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Document")
            .field("pages", &self.pages.len())
            .field("total_pages", &self.total_pages)
            .field("pdf_version", &self.metadata.pdf_version)
            .field("truncated", &self.truncated)
            .finish()
    }
}

fn format_version(v: PdfVersion) -> String {
    match v {
        PdfVersion::Pdf10 => "1.0",
        PdfVersion::Pdf11 => "1.1",
        PdfVersion::Pdf12 => "1.2",
        PdfVersion::Pdf13 => "1.3",
        PdfVersion::Pdf14 => "1.4",
        PdfVersion::Pdf15 => "1.5",
        PdfVersion::Pdf16 => "1.6",
        PdfVersion::Pdf17 => "1.7",
        PdfVersion::Pdf20 => "2.0",
    }
    .to_string()
}
