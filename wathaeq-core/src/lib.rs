// SPDX-License-Identifier: MPL-2.0
//! Pure-Rust, GUI-free core for Wathaeq (وثائق).
//!
//! Provides hardened PDF opening with strict resource budgets, active-content
//! neutralization and reporting, link safety classification, outline and
//! embedded-file inspection, logical text extraction, and Arabic-aware search.

#![forbid(unsafe_code)]

pub mod document;
pub mod error;
pub mod limits;
#[cfg(feature = "logging")]
pub mod logging;
pub mod outline;
pub mod search;
pub mod security;
pub mod text;

pub use document::{Document, Metadata, PageInfo, PageLink, Rect};
pub use error::{Error, Result};
pub use limits::Limits;
pub use outline::{EmbeddedFile, OutlineItem};
pub use search::{find_matches, normalize_for_search, SearchMatch};
pub use security::{
    classify_link, decode_pdf_string, decode_pdf_string_bounded, BlockedActionKind, EncryptionInfo,
    LinkClass, LinkTarget, SecurityReport, SignatureSummary,
};
pub use text::{Caret, GlyphBox, PageText};
