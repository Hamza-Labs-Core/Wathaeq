// SPDX-License-Identifier: MPL-2.0
//! Deterministic external signing of incremental PDF revisions.
//!
//! Prepare once, authorize the returned range digest externally, then consume the
//! reservation with [embed]. This layer checks PDF structure and the outer DER
//! envelope. [verify_signatures] delegates cryptographic checks to [EvidenceVerifier].
//! [prepare_slot] signs in a field that the author placed, and [prepare] in a new one. Place
//! or reserve future fields before the first signature. Unknown transforms fail closed.
#![forbid(unsafe_code)]

mod appearance;
#[cfg(not(target_arch = "wasm32"))]
pub mod certificate;
#[cfg(not(target_arch = "wasm32"))]
mod cms;
mod diff;
mod dss;
mod history;
mod locks;
mod prepare;
mod report;
#[cfg(not(target_arch = "wasm32"))]
mod revocation;
mod sha256;
#[cfg(not(target_arch = "wasm32"))]
mod timestamp;
#[cfg(not(target_arch = "wasm32"))]
mod trust;
#[cfg(not(target_arch = "wasm32"))]
mod verify;

pub use appearance::Appearance;
pub use prepare::{
    embed, prepare, prepare_slot, PreparedRevision, SignatureStatement, SignedRevisionCandidate,
    VerifiedBase,
};
pub use report::*;
pub use sha256::sha256;
#[cfg(not(target_arch = "wasm32"))]
pub use trust::{CertificateChainNode, ChainRole};
#[cfg(not(target_arch = "wasm32"))]
pub use verify::{verify_offline, OfflineVerifier, SignatureDetails, StructuredVerificationReport};

use crate::{Error, Rect};

/// ASCII hex bytes, excluding the two delimiters. Each DER byte occupies two digits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HexCapacity {
    KiB32,
    KiB64,
}
impl HexCapacity {
    pub const fn hex_bytes(self) -> usize {
        match self {
            Self::KiB32 => 32768,
            Self::KiB64 => 65536,
        }
    }
}

/// A slot on a zero-based page. The rectangle uses physical points measured
/// from the top left of the rotated, cropped preview.
#[derive(Clone)]
pub struct FieldSlot {
    pub name: String,
    pub page: usize,
    pub rect: Rect,
}

/// The first revision can allocate all remaining widgets and optionally certify.
/// Later approvals can only fill a matching preallocated widget.
pub struct FieldPlan {
    pub slot: FieldSlot,
    pub reserve: Vec<FieldSlot>,
    pub certify: bool,
    /// Additional settled field names. The signing field is always locked.
    pub lock_fields: Vec<String>,
    /// UTC in YYYYMMDDHHmmSSZ form, supplied by the caller.
    pub signing_time_utc: String,
    pub appearance: Appearance,
}
impl FieldPlan {
    pub fn new(slot: FieldSlot, signing_time_utc: &str) -> Self {
        Self {
            slot,
            reserve: Vec::new(),
            certify: false,
            lock_fields: Vec::new(),
            signing_time_utc: signing_time_utc.into(),
            appearance: Appearance::default(),
        }
    }
}

fn invalid(reason: &str) -> Error {
    Error::InvalidPdf(reason.into())
}
fn budget(reason: &str) -> Error {
    Error::BudgetExceeded(reason.into())
}
