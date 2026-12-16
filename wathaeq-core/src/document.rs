// SPDX-License-Identifier: MPL-2.0
//! Top-level read-only `Document` handle for Wathaeq.

use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::outline::{
    extract_embedded_files, extract_outline, extract_page_links, page_id_map, EmbeddedFile,
    OutlineItem,
};
use crate::search::{find_matches, SearchMatch};
use crate::security::{decode_pdf_string, scan_security, LinkTarget, SecurityReport};
use crate::text::{extract_page_text, PageText};
use hayro_syntax::object::ObjectIdentifier;
use hayro_syntax::{DecryptionError, LoadPdfError, Pdf, PdfVersion};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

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
}

/// Decoded document metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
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
    page_ids: HashMap<ObjectIdentifier, usize>,
    security: SecurityReport,
    outline: Vec<OutlineItem>,
    embedded_files: Vec<EmbeddedFile>,
    text_cache: Vec<OnceLock<PageText>>,
    links_cache: Vec<OnceLock<Vec<PageLink>>>,
    truncated: bool,
}

impl Document {
    /// Open a PDF from raw bytes under `limits` (with an empty password).
    pub fn open(bytes: Vec<u8>, limits: Limits) -> Result<Self> {
        Self::open_with_password(bytes, "", limits)
    }

    /// Open a PDF from raw bytes using `password` under `limits`.
    #[tracing::instrument(level = "info", skip(bytes, password), fields(bytes = bytes.len()))]
    pub fn open_with_password(bytes: Vec<u8>, password: &str, limits: Limits) -> Result<Self> {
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

        let pdf = Pdf::new_with_password(bytes, password).map_err(|err| match err {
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
        let truncated_pages = raw_pages.len() > limits.max_pages;
        let exposed_count = raw_pages.len().min(limits.max_pages);
        if exposed_count == 0 {
            return Err(Error::InvalidPdf("PDF contains no pages".to_string()));
        }

        let mut pages = Vec::with_capacity(exposed_count);
        for (index, page) in raw_pages.iter().take(exposed_count).enumerate() {
            let (width, height) = page.render_dimensions();
            let rotation = match page.rotation() {
                hayro_syntax::page::Rotation::None => 0,
                hayro_syntax::page::Rotation::Horizontal => 90,
                hayro_syntax::page::Rotation::Flipped => 180,
                hayro_syntax::page::Rotation::FlippedHorizontal => 270,
            };
            pages.push(PageInfo {
                index,
                width: width.max(1.0),
                height: height.max(1.0),
                rotation,
            });
        }

        let page_ids = page_id_map(&pdf, exposed_count);
        let embedded_files = extract_embedded_files(&pdf, limits);
        let outline = extract_outline(&pdf, &page_ids, limits);
        let mut security = scan_security(&pdf, pdf.data().as_ref(), limits);
        security.embedded_files = embedded_files.len();
        if truncated_pages {
            security.truncated = true;
        }
        let truncated = security.truncated;

        let raw_meta = pdf.metadata();
        let metadata = Metadata {
            pdf_version: format_version(pdf.version()),
            title: raw_meta.title.as_deref().map(decode_pdf_string),
            author: raw_meta.author.as_deref().map(decode_pdf_string),
            subject: raw_meta.subject.as_deref().map(decode_pdf_string),
            creator: raw_meta.creator.as_deref().map(decode_pdf_string),
            producer: raw_meta.producer.as_deref().map(decode_pdf_string),
        };

        let text_cache = (0..exposed_count).map(|_| OnceLock::new()).collect();
        let links_cache = (0..exposed_count).map(|_| OnceLock::new()).collect();

        tracing::info!(
            pages = exposed_count,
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
            page_ids,
            security,
            outline,
            embedded_files,
            text_cache,
            links_cache,
            truncated,
        })
    }

    /// Underlying `hayro_syntax::Pdf` for `wathaeq-render`.
    pub fn raw_pdf(&self) -> &Pdf {
        &self.pdf
    }

    /// Active resource limits.
    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Number of exposed pages.
    pub fn page_count(&self) -> usize {
        self.pages.len()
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

    /// Lazily extract and cache logical text & glyph geometry for `page`.
    pub fn page_text(&self, page: usize) -> Result<&PageText> {
        let slot = self
            .text_cache
            .get(page)
            .ok_or(Error::PageOutOfBounds {
                page,
                count: self.pages.len(),
            })?;
        Ok(slot.get_or_init(|| {
            let raw_page = &self.pdf.pages()[page];
            extract_page_text(raw_page, self.limits)
        }))
    }

    /// Lazily extract and cache link annotations for `page`.
    pub fn page_links(&self, page: usize) -> Result<&[PageLink]> {
        let slot = self
            .links_cache
            .get(page)
            .ok_or(Error::PageOutOfBounds {
                page,
                count: self.pages.len(),
            })?;
        Ok(slot
            .get_or_init(|| {
                let raw_page = &self.pdf.pages()[page];
                extract_page_links(raw_page, &self.page_ids, self.pages.len(), self.limits)
            })
            .as_slice())
    }

    /// Find the first link annotation whose hit box contains `(x, y)` in rendered page points.
    pub fn link_at(&self, page: usize, x: f32, y: f32) -> Result<Option<&PageLink>> {
        let links = self.page_links(page)?;
        Ok(links.iter().find(|l| l.rect.contains(x, y)))
    }

    /// Search across all exposed pages using Arabic-aware and case-folded matching.
    #[tracing::instrument(level = "debug", skip(self, query))]
    pub fn search(&self, query: &str) -> Vec<SearchMatch> {
        if query.trim().is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for page_idx in 0..self.pages.len() {
            if let Ok(pt) = self.page_text(page_idx) {
                out.extend(find_matches(page_idx, &pt.text, query));
            }
        }
        out
    }
}

impl std::fmt::Debug for Document {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Document")
            .field("pages", &self.pages.len())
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
