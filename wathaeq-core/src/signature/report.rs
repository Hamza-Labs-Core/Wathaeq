// SPDX-License-Identifier: MPL-2.0
//! PDF structure is checked locally. All cryptographic decisions belong to the caller.
use super::{budget, diff, history, invalid, prepare::der_length, sha256::hash_parts};
use crate::{
    security::{decode_pdf_hex_gap, inspect_base_xref, signature_range, signed_end, BaseXrefInfo},
    Error, Limits, Result,
};
use hayro_syntax::{
    object::{Dict, String as PdfString},
    reader::{Reader, ReaderExt},
};
use std::{
    collections::{BTreeMap, HashSet},
    ops::{Range, RangeInclusive},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignatureKind {
    Approval,
    Certification,
    DocTimeStamp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangeClassification {
    NoChanges,
    AllowedFormOrSignature,
    AllowedDssOrTimestamp,
    DisallowedModification(String),
    Unverifiable(String),
}

impl ChangeClassification {
    pub(super) fn merge(&mut self, next: &Self) {
        use ChangeClassification::*;
        match (&*self, next) {
            (DisallowedModification(_), _) | (_, NoChanges) => {}
            (_, DisallowedModification(_))
            | (NoChanges, _)
            | (_, Unverifiable(_))
            | (AllowedDssOrTimestamp, AllowedFormOrSignature) => *self = next.clone(),
            _ => {}
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::NoChanges => "none",
            Self::AllowedFormOrSignature => "form",
            Self::AllowedDssOrTimestamp => "evidence",
            Self::DisallowedModification(_) => "disallowed",
            Self::Unverifiable(_) => "unverifiable",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerificationStatus {
    NotChecked,
    Valid,
    Invalid(String),
    Indeterminate(String),
    Unsupported(String),
}

impl VerificationStatus {
    pub(super) fn severity(&self) -> u8 {
        match self {
            Self::Valid => 0,
            Self::NotChecked => 1,
            Self::Unsupported(_) => 2,
            Self::Indeterminate(_) => 3,
            Self::Invalid(_) => 4,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::NotChecked => "not_checked",
            Self::Unsupported(_) => "unsupported",
            Self::Indeterminate(_) => "indeterminate",
            Self::Invalid(_) => "invalid",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PadesProfile {
    BB,
    BT,
    BLT,
    BLTA,
    Unknown,
}

impl PadesProfile {
    /// The name of the level, or `None` when the signature reaches none.
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::BB => Some("PAdES-B-B"),
            Self::BT => Some("PAdES-B-T"),
            Self::BLT => Some("PAdES-B-LT"),
            Self::BLTA => Some("PAdES-B-LTA"),
            Self::Unknown => None,
        }
    }
}

/// Certificate path validation at one instant, as assessed by the backend.
pub type TrustStatus = VerificationStatus;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustPolicy {
    Current,
    AtTrustedTime,
    Both,
}

/// Untrusted, decoded validation material. The backend validates DER semantics,
/// issuer relationships, freshness and authorization before relying on it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DssEvidence {
    pub certs: Vec<Vec<u8>>,
    pub ocsps: Vec<Vec<u8>>,
    pub crls: Vec<Vec<u8>>,
    /// Optional hints indexed by the uppercase SHA-1 of unpadded signature DER.
    pub vri: BTreeMap<String, Arc<VriEvidence>>,
}

/// Untrusted per-signature material. TU is a claimed PDF date, TS a timestamp stream.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct VriEvidence {
    pub certs: Vec<Vec<u8>>,
    pub ocsps: Vec<Vec<u8>>,
    pub crls: Vec<Vec<u8>>,
    pub tu: Option<Vec<u8>>,
    pub ts: Option<Vec<u8>>,
}

impl std::fmt::Debug for VriEvidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VriEvidence")
            .field("certs", &self.certs.len())
            .field("ocsps", &self.ocsps.len())
            .field("crls", &self.crls.len())
            .field("tu", &self.tu.is_some())
            .field("ts", &self.ts.is_some())
            .finish()
    }
}

impl std::fmt::Debug for DssEvidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DssEvidence")
            .field("certs", &self.certs.len())
            .field("ocsps", &self.ocsps.len())
            .field("crls", &self.crls.len())
            .field("vri", &self.vri.len())
            .finish()
    }
}

#[derive(Clone, Copy)]
pub struct SignedSlices<'a> {
    pub before: &'a [u8],
    pub after: &'a [u8],
    pub range_digest: [u8; 32],
    pub cms_der: &'a [u8],
    pub byte_range: [usize; 4],
    pub revision_index: usize,
    pub kind: SignatureKind,
    /// The exact /SubFilter, which limits what the signature can claim to be.
    pub sub_filter: &'a str,
    /// Snapshot in the revision covered by these signed slices.
    pub signed_dss: Option<&'a DssEvidence>,
    /// Matching hint from the latest DSS. Its contents require independent validation.
    pub vri: Option<&'a VriEvidence>,
    /// Latest validation material, which may postdate this signature.
    pub dss: Option<&'a DssEvidence>,
}

pub trait EvidenceVerifier {
    fn verify(&self, slices: SignedSlices<'_>) -> CryptoCheckOutcome;

    /// Checks all signatures of a document together, oldest first, with one outcome for each.
    /// Only so can a later document timestamp vouch for what an earlier signature covers.
    fn verify_document(&self, slices: &[SignedSlices<'_>]) -> Vec<CryptoCheckOutcome> {
        slices.iter().map(|s| self.verify(*s)).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CryptoCheckOutcome {
    pub integrity: VerificationStatus,
    pub current_trust: TrustStatus,
    pub historical_trust: TrustStatus,
    /// Selects which path checks govern acceptance. Trusted time, integrity
    /// and revocation must independently be valid under every policy.
    pub trust_policy: TrustPolicy,
    pub trusted_time: VerificationStatus,
    pub revocation: VerificationStatus,
    pub profile: PadesProfile,
    pub reason: Option<String>,
}

/// What the signature dictionary says about itself. None of it is proven.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignatureClaims {
    pub sub_filter: Option<String>,
    pub name: Option<String>,
    pub reason: Option<String>,
    pub location: Option<String>,
    /// The PDF date in /M, as it was written.
    pub time: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevisionSignatureReport {
    pub field_name: Option<String>,
    pub claims: SignatureClaims,
    pub kind: SignatureKind,
    /// Zero-based chronological index, including unsigned revisions.
    pub revision_index: usize,
    /// All zeros if the four integers could not be parsed.
    pub byte_range: [usize; 4],
    pub covers_whole_document: bool,
    /// Matching hint from the latest DSS, never an independent trust decision.
    pub vri: Option<Arc<VriEvidence>>,
    /// All zeros if the two signed slices could not be established.
    pub range_digest: [u8; 32],
    pub structural_integrity: VerificationStatus,
    pub later_changes: ChangeClassification,
    pub crypto_integrity: VerificationStatus,
    pub current_trust: TrustStatus,
    pub historical_trust: TrustStatus,
    /// Selects which path checks govern acceptance. Trusted time, integrity
    /// and revocation must independently be valid under every policy.
    pub trust_policy: TrustPolicy,
    pub trusted_time: VerificationStatus,
    pub revocation: VerificationStatus,
    pub profile: PadesProfile,
    pub reason: Option<String>,
}

impl RevisionSignatureReport {
    /// A verified historical signature need not cover the current file.
    pub fn is_fully_verified(&self) -> bool {
        self.status() == VerificationStatus::Valid
    }

    /// The one verdict on this signature. Whatever is shown about it has to come from here:
    /// it is valid only when every check passed, and unknown is not passed.
    pub fn status(&self) -> VerificationStatus {
        use VerificationStatus::*;
        let changes = match &self.later_changes {
            ChangeClassification::DisallowedModification(s) => Invalid(s.clone()),
            ChangeClassification::Unverifiable(s) => Indeterminate(s.clone()),
            _ => Valid,
        };
        let trust = match self.trust_policy {
            TrustPolicy::Current => &self.current_trust,
            TrustPolicy::AtTrustedTime => &self.historical_trust,
            TrustPolicy::Both
                if self.current_trust.severity() > self.historical_trust.severity() =>
            {
                &self.current_trust
            }
            TrustPolicy::Both => &self.historical_trust,
        };
        [
            &self.structural_integrity,
            &self.crypto_integrity,
            trust,
            &self.trusted_time,
            &self.revocation,
            &changes,
        ]
        .into_iter()
        .max_by_key(|s| s.severity())
        .unwrap()
        .clone()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentVerificationReport {
    pub signatures: Vec<RevisionSignatureReport>,
    pub overall: VerificationStatus,
    pub dss: Option<DssEvidence>,
    /// DSS snapshots keyed by chronological revision, including earlier renewals.
    pub dss_history: Vec<(usize, DssEvidence)>,
}

/// Inspect historical signatures without making any cryptographic trust decision.
pub fn inspect_signatures(bytes: &[u8], limits: Limits) -> Result<DocumentVerificationReport> {
    run(bytes, limits, None)
}

/// Check structure and changes before invoking the caller's cryptographic verifier.
pub fn verify_signatures(
    bytes: &[u8],
    limits: Limits,
    verifier: &dyn EvidenceVerifier,
) -> Result<DocumentVerificationReport> {
    run(bytes, limits, Some(verifier))
}

fn run(
    bytes: &[u8],
    limits: Limits,
    verifier: Option<&dyn EvidenceVerifier>,
) -> Result<DocumentVerificationReport> {
    let limits = limits.clamped();
    if bytes.len() > limits.max_input_bytes {
        return Err(Error::InputTooLarge {
            actual: bytes.len(),
            limit: limits.max_input_bytes,
        });
    }
    let info = inspect_base_xref(bytes, limits)?;
    if info.encrypted || info.ambiguous || !info.complete || info.root_ref.is_none() {
        return Err(invalid(
            "cannot verify encrypted or ambiguous revision history",
        ));
    }
    let (history, index) = history::index(bytes, &info, limits)?;
    let analysis = diff::analyze(bytes, &info, &history, &index, limits)?;
    let dss = analysis
        .dss_history
        .last()
        .filter(|(i, _)| *i + 1 == info.revisions.len())
        .map(|(_, d)| d.clone());
    let mut work = limits.max_input_bytes.saturating_mul(8);
    let mut checked = analysis
        .candidates
        .into_iter()
        .map(|candidate| {
            check(
                bytes,
                candidate,
                dss.as_ref(),
                verifier.is_some(),
                &mut work,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(backend) = verifier {
        let ready: Vec<usize> = (0..checked.len())
            .filter(|&i| checked[i].1.is_some())
            .collect();
        let slices: Vec<_> = ready
            .iter()
            .filter_map(|&i| {
                let (report, der) = &checked[i];
                let [_, a, b, c] = report.byte_range;
                Some(SignedSlices {
                    before: &bytes[..a],
                    after: &bytes[b..b + c],
                    range_digest: report.range_digest,
                    cms_der: der.as_deref()?,
                    byte_range: report.byte_range,
                    revision_index: report.revision_index,
                    kind: report.kind,
                    sub_filter: report.claims.sub_filter.as_deref().unwrap_or_default(),
                    signed_dss: analysis
                        .dss_history
                        .iter()
                        .find(|(index, _)| *index == report.revision_index)
                        .map(|(_, snapshot)| snapshot),
                    vri: report.vri.as_deref(),
                    dss: dss.as_ref(),
                })
            })
            .collect();
        let outcomes = backend.verify_document(&slices);
        if outcomes.len() != ready.len() {
            return Err(invalid("incomplete signature verification"));
        }
        for (i, outcome) in ready.into_iter().zip(outcomes) {
            let report = &mut checked[i].0;
            report.crypto_integrity = outcome.integrity;
            report.current_trust = outcome.current_trust;
            report.historical_trust = outcome.historical_trust;
            report.trust_policy = outcome.trust_policy;
            report.trusted_time = outcome.trusted_time;
            report.revocation = outcome.revocation;
            report.profile = outcome.profile;
            report.reason = outcome.reason;
        }
    }
    let signatures: Vec<_> = checked.into_iter().map(|(report, _)| report).collect();
    // Names, reasons, places and certificates are private and stay out of the log.
    for s in &signatures {
        tracing::info!(
            revision = s.revision_index,
            kind = ?s.kind,
            covers_whole_document = s.covers_whole_document,
            change_class = s.later_changes.label(),
            integrity = s.crypto_integrity.label(),
            trusted_time = s.trusted_time.label(),
            revocation = s.revocation.label(),
            profile = ?s.profile,
            outcome = s.status().label(),
            "signature checked"
        );
    }
    let overall = signatures
        .iter()
        .map(RevisionSignatureReport::status)
        .max_by_key(VerificationStatus::severity)
        .unwrap_or(VerificationStatus::NotChecked);
    Ok(DocumentVerificationReport {
        signatures,
        overall,
        dss,
        dss_history: analysis.dss_history,
    })
}

/// The fields that earlier signatures lock, once each of them is known to cover its revision
/// and only permitted changes came after it. Any doubt is an error.
///
/// `in_fields` signatures are in the form now. Any other one has to be a document timestamp,
/// the only kind that needs no field.
pub(super) fn settled(
    bytes: &[u8],
    info: &BaseXrefInfo,
    in_fields: usize,
    limits: Limits,
) -> Result<HashSet<String>> {
    let (history, index) = history::index(bytes, info, limits)?;
    let analysis = diff::analyze(bytes, info, &history, &index, limits)?;
    if analysis.sealed {
        return Err(invalid("the certification permits no further signatures"));
    }
    let (fields, loose): (Vec<&Candidate>, Vec<&Candidate>) =
        analysis.candidates.iter().partition(|c| c.in_field);
    if fields.len() != in_fields || loose.iter().any(|c| c.kind != SignatureKind::DocTimeStamp) {
        return Err(invalid("unaccounted signatures or certification"));
    }
    let mut work = limits.max_input_bytes.saturating_mul(8);
    for candidate in analysis.candidates {
        let (report, _) = check(bytes, candidate, None, false, &mut work)?;
        if report.structural_integrity != VerificationStatus::Valid
            || matches!(
                report.later_changes,
                ChangeClassification::DisallowedModification(_)
                    | ChangeClassification::Unverifiable(_)
            )
        {
            return Err(invalid("incompatible signature history"));
        }
    }
    Ok(analysis.locked)
}

pub(super) struct Candidate {
    pub revision: usize,
    pub token: Range<usize>,
    pub gap: Range<usize>,
    pub end: RangeInclusive<usize>,
    pub kind: SignatureKind,
    /// A field of the form holds it, not only an object of its own.
    pub in_field: bool,
    pub field_name: Option<String>,
    pub claims: SignatureClaims,
    pub changes: ChangeClassification,
    pub supported: bool,
    pub legacy: bool,
}

fn cms(gap: &[u8]) -> Option<Vec<u8>> {
    if !(4..=65538).contains(&gap.len()) {
        return None;
    }
    let mut decoded = if gap.starts_with(b"(") {
        let mut reader = Reader::new(gap);
        let literal = reader.read_without_context::<PdfString<'_>>()?;
        if !reader.at_end() || literal.as_bytes().len() > 32768 {
            return None;
        }
        literal.as_bytes().to_vec()
    } else {
        if !gap.len().is_multiple_of(2) || !gap[1..gap.len() - 1].iter().all(u8::is_ascii_hexdigit)
        {
            return None;
        }
        decode_pdf_hex_gap(gap)?
    };
    let n = der_length(&decoded)?;
    if !decoded.get(n..)?.iter().all(|&b| b == 0) {
        return None;
    }
    decoded.truncate(n);
    Some(decoded)
}

/// Checks the structure, and returns the CMS if a backend can be asked about it.
fn check(
    bytes: &[u8],
    candidate: Candidate,
    dss: Option<&DssEvidence>,
    verifying: bool,
    work: &mut usize,
) -> Result<(RevisionSignatureReport, Option<Vec<u8>>)> {
    use VerificationStatus::*;
    let dict = Reader::new(&bytes[candidate.token])
        .read_without_context::<Dict<'_>>()
        .ok_or_else(|| invalid("unreadable signature dictionary"))?;
    let byte_range = signature_range(&dict).unwrap_or_default();
    let [_, a, b, c] = byte_range;
    let end = signed_end(bytes, byte_range, candidate.gap).filter(|n| candidate.end.contains(n));
    let covers_whole_document = end == Some(bytes.len());
    let mut report = RevisionSignatureReport {
        field_name: candidate.field_name,
        claims: candidate.claims,
        kind: candidate.kind,
        revision_index: candidate.revision,
        byte_range,
        covers_whole_document,
        vri: None,
        range_digest: [0; 32],
        structural_integrity: Invalid("invalid ByteRange or Contents span".into()),
        later_changes: candidate.changes,
        crypto_integrity: NotChecked,
        current_trust: NotChecked,
        historical_trust: NotChecked,
        trust_policy: TrustPolicy::Both,
        trusted_time: NotChecked,
        revocation: NotChecked,
        profile: PadesProfile::Unknown,
        reason: None,
    };
    let mut ready = None;
    if let Some(end) = end {
        *work = work
            .checked_sub(a + c)
            .ok_or_else(|| budget("signature hashing budget"))?;
        let (before, after) = (&bytes[..a], &bytes[b..end]);
        report.range_digest = hash_parts(&[before, after]);
        if let Some(der) = cms(&bytes[a..b]) {
            report.structural_integrity = Valid;
            report.vri = dss
                .and_then(|d| d.vri.get(&super::dss::vri_key(&der)))
                .cloned();
            if candidate.legacy {
                report.crypto_integrity = Unsupported("Legacy SHA-1".into());
            } else if verifying && !candidate.supported {
                report.crypto_integrity =
                    Unsupported("unsupported signature type or subfilter".into());
            } else if verifying {
                ready = Some(der);
            }
        } else {
            report.structural_integrity = Invalid("invalid DER envelope or nonzero padding".into());
        }
    }
    Ok((report, ready))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_minimal_der_envelope_and_zero_padding() {
        assert_eq!(cms(b"<30030201000000>"), Some(vec![0x30, 3, 2, 1, 0]));
        for gap in [
            b"<308103020100>".as_slice(),
            b"<300101300101>",
            b"<3001010>",
            b"<300101 0>",
        ] {
            assert!(cms(gap).is_none());
        }
    }
}
