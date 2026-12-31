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
    /// The document uses the public-key security handler.
    CertificateRequired { recipients: usize },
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
    /// A newer version of the app made this copy of unsaved changes.
    NewerVersion,
    /// This build was made without the `write-text` feature, so it has no font to write with.
    NoTextWriting,
    /// A form field cannot be made, moved or removed like this.
    FieldDesign(crate::forms::DesignProblem),
    /// Operation was cooperatively cancelled.
    Cancelled,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputTooLarge { actual, limit } => {
                write!(f, "PDF size {actual} bytes exceeds limit of {limit} bytes")
            }
            Self::InvalidPdf(msg) => write!(f, "invalid PDF: {msg}"),
            Self::PasswordRequired => write!(f, "password required or incorrect password"),
            Self::CertificateRequired { recipients } => write!(f, "Certificate-protected PDF ({recipients} recipients). Choose a matching certificate and private key."),
            Self::EncryptionUnsupported(msg) => write!(f, "unsupported encryption: {msg}"),
            Self::BudgetExceeded(msg) => write!(f, "document budget exceeded: {msg}"),
            Self::PageOutOfBounds { page, count } => {
                write!(f, "page index {page} out of bounds (page count: {count})")
            }
            Self::NewerVersion => {
                write!(
                    f,
                    "a newer version of the app made this copy of unsaved changes"
                )
            }
            Self::NoTextWriting => write!(f, "this version of the app cannot write this text"),
            Self::FieldDesign(problem) => write!(f, "form field: {problem}"),
            Self::Cancelled => write!(f, "operation canceled"),
        }
    }
}

impl std::error::Error for Error {}
