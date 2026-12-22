// SPDX-License-Identifier: MPL-2.0
//! Typed, non-exhaustive errors for Wathaeq.

use std::fmt;

/// Result alias for `wathaeq-core`.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors returned while opening, inspecting, or extracting from a PDF.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Input PDF exceeded `Limits::max_input_bytes`.
    InputTooLarge {
        /// Actual byte length.
        actual: usize,
        /// Configured ceiling.
        limit: usize,
    },
    /// Input is not a valid or recoverable PDF.
    InvalidPdf(String),
    /// A password is required or the supplied password was rejected.
    PasswordRequired,
    /// The document uses an unsupported or malformed encryption handler.
    EncryptionUnsupported(String),
    /// The PDF exceeded an object-count or structural safety budget.
    BudgetExceeded(String),
    /// Requested page index is outside `0..page_count`.
    PageOutOfBounds {
        /// Requested zero-based index.
        page: usize,
        /// Available page count.
        count: usize,
    },
    /// Operation was cooperatively cancelled.
    Cancelled,
    /// Target file on disk changed after it was opened; refusing to overwrite.
    SourceModifiedOnDisk(String),
    /// Newly written output file failed post-write verification; original left untouched.
    VerificationFailed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputTooLarge { actual, limit } => {
                write!(f, "PDF size {actual} bytes exceeds limit of {limit} bytes")
            }
            Self::InvalidPdf(msg) => write!(f, "invalid PDF: {msg}"),
            Self::PasswordRequired => write!(f, "password required or incorrect password"),
            Self::EncryptionUnsupported(msg) => write!(f, "unsupported encryption: {msg}"),
            Self::BudgetExceeded(msg) => write!(f, "document budget exceeded: {msg}"),
            Self::PageOutOfBounds { page, count } => {
                write!(f, "page index {page} out of bounds (page count: {count})")
            }
            Self::Cancelled => write!(f, "operation cancelled"),
            Self::SourceModifiedOnDisk(msg) => write!(f, "source file changed on disk: {msg}"),
            Self::VerificationFailed(msg) => write!(f, "output verification failed: {msg}"),
        }
    }
}

impl std::error::Error for Error {}
