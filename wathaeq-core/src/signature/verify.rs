// SPDX-License-Identifier: MPL-2.0
//! Offline PAdES checks over a whole document.
//!
//! Every signature is judged with what comes after it: a document timestamp proves that all
//! that it covers existed at its time, and validation material counts for the archive only
//! when such a timestamp covers it.
use super::cms::{Bound, SignedData, DATA};
use super::revocation::{standing, Evidence, Standing, When};
use super::timestamp::{refused, Token};
use super::trust::{self, utc, Cert, CertificateChainNode, ChainRole, Purpose};
use super::VerificationStatus::{self, Indeterminate, Invalid, NotChecked, Unsupported, Valid};
use super::{
    certificate, verify_signatures, CryptoCheckOutcome, DocumentVerificationReport,
    EvidenceVerifier, PadesProfile, SignatureKind, SignedSlices, TrustPolicy,
};
use crate::Limits;
use chrono::{NaiveDateTime, Utc};
use rustls_pki_types::CertificateDer;
use std::{cell::RefCell, collections::BTreeMap, path::Path};

/// What the certificates and timestamps of one signature say, for display. The verdict is
/// [RevisionSignatureReport::status](super::RevisionSignatureReport::status) alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignatureDetails {
    /// The holder of the signing certificate. This is no proof that the certificate is genuine.
    pub signer: Option<String>,
    /// From the root, or from as far as the certificates lead, to the signer.
    pub chain: Vec<CertificateChainNode>,
    /// The hash that the signature uses.
    pub digest_algorithm: Option<&'static str>,
    /// The proven time, and who proved it.
    pub trusted_time_utc: Option<String>,
    pub timestamp_authority: Option<String>,
    /// The signer issued the certificate for itself.
    pub self_issued: bool,
    /// Whether the certificate is within its dates now.
    pub active_now: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StructuredVerificationReport {
    pub document: DocumentVerificationReport,
    /// One for each of the signatures in `document`, in the same order.
    pub details: Vec<SignatureDetails>,
}

/// Checks signatures against the roots that the reader chose, without any network.
pub struct OfflineVerifier {
    roots: Vec<CertificateDer<'static>>,
    policy: TrustPolicy,
    details: RefCell<BTreeMap<usize, SignatureDetails>>,
}

/// Check every signature of a document against the roots in a PEM file. Without one, integrity
/// is checked and nobody is trusted.
pub fn verify_offline(
    pdf: &[u8],
    ca: Option<&Path>,
) -> Result<StructuredVerificationReport, String> {
    OfflineVerifier::new(ca)?.check(pdf)
}

/// A timestamp whose time can be relied on, with the path of its authority.
struct Proven<'a> {
    time: NaiveDateTime,
    authority: Option<String>,
    /// The certificate that signed the timestamp.
    signer: &'a [u8],
    path: Vec<&'a [u8]>,
    /// The revision of a document timestamp. `None` for one inside the signature.
    revision: Option<usize>,
}

/// A document timestamp that comes after a signature, and what the document held by then.
struct Later<'b, 'a> {
    revision: usize,
    proven: &'b Proven<'a>,
    archive: Option<&'b Archive<'a>>,
}

/// What a document timestamp keeps. Nothing in it came later.
struct Archive<'a> {
    /// The DSS that it covers, and what the signatures before it brought.
    held: Evidence<'a>,
    /// The certificates in `held` and in the timestamp itself, for its own authority.
    certs: Vec<&'a [u8]>,
}

enum Parsed<'a> {
    Signature(SignedData<'a>),
    Stamp(Token<'a>),
    /// A document timestamp that cannot be used, and why.
    BadStamp(VerificationStatus),
    Unknown,
}
impl<'a> Parsed<'a> {
    /// What came inside the signature, and inside a timestamp in it.
    fn evidence(&self) -> Evidence<'a> {
        let mut carried = Evidence::default();
        match self {
            Self::Signature(cms) => {
                carried.add_cms(cms);
                if let Some(token) = cms.timestamp.and_then(|raw| Token::parse(raw).ok()) {
                    carried.add_cms(&token.cms);
                }
            }
            Self::Stamp(token) => carried.add_cms(&token.cms),
            Self::BadStamp(_) | Self::Unknown => {}
        }
        carried
    }
}

/// Judges the certificates of a path, the root aside.
fn revoked(path: &[&[u8]], evidence: &Evidence<'_>, when: When, stamp: bool) -> Vec<Standing> {
    path.windows(2)
        .map(|pair| {
            let (Some(cert), Some(issuer)) = (Cert::parse(pair[0]), Cert::parse(pair[1])) else {
                return Standing::Unknown;
            };
            match standing(&cert, &issuer, evidence, when) {
                // Revoked after the instant. A time that was given before stays good only if
                // the key was not lost, and RFC 3161 wants a reason that says so.
                Standing::Revoked { at, reason }
                    if at > when.at && (!stamp || matches!(reason, Some(0 | 3 | 4 | 5))) =>
                {
                    Standing::Good
                }
                other => other,
            }
        })
        .collect()
}

fn summary(standings: &[Standing]) -> VerificationStatus {
    if standings
        .iter()
        .any(|s| matches!(s, Standing::Revoked { .. }))
    {
        Invalid("Revoked".into())
    } else if standings.contains(&Standing::Unknown) {
        Indeterminate("No revocation evidence".into())
    } else {
        Valid
    }
}

fn worst(a: VerificationStatus, b: VerificationStatus) -> VerificationStatus {
    if b.severity() > a.severity() {
        b
    } else {
        a
    }
}

impl OfflineVerifier {
    pub fn new(ca: Option<&Path>) -> Result<Self, String> {
        Ok(Self {
            roots: ca.map(certificate::bundle).transpose()?.unwrap_or_default(),
            policy: TrustPolicy::AtTrustedTime,
            details: RefCell::default(),
        })
    }

    /// Which instant decides, once a time is proven. Without one it is always the present.
    pub fn with_policy(mut self, policy: TrustPolicy) -> Self {
        self.policy = policy;
        self
    }

    #[tracing::instrument(skip_all)]
    pub fn check(&self, pdf: &[u8]) -> Result<StructuredVerificationReport, String> {
        self.details.borrow_mut().clear();
        let document = verify_signatures(pdf, Limits::standalone(), self)
            .map_err(|_| "Cannot establish PDF revision history".to_owned())?;
        let mut known = self.details.borrow_mut();
        let details = document
            .signatures
            .iter()
            .map(|s| known.remove(&s.revision_index).unwrap_or_default())
            .collect();
        Ok(StructuredVerificationReport { document, details })
    }

    /// Checks one timestamp and says since when what it covers exists.
    fn prove<'a>(
        &'a self,
        token: &Token<'a>,
        signed: &[&[u8]],
        evidence: &Evidence<'a>,
        now: NaiveDateTime,
        revision: Option<usize>,
    ) -> Result<Proven<'a>, VerificationStatus> {
        match token.integrity(signed) {
            Valid => {}
            other => return Err(other),
        }
        if token.time > now {
            return Err(Invalid("Timestamp from the future".into()));
        }
        let path = token
            .path(&evidence.certs, &self.roots, token.time)
            .map_err(refused)?;
        let when = When {
            at: token.time,
            now,
        };
        if matches!(summary(&revoked(&path, evidence, when, true)), Invalid(_)) {
            return Err(Invalid("Timestamp authority revoked".into()));
        }
        Ok(Proven {
            time: token.time,
            authority: token.authority(),
            signer: token.cms.signer(),
            path,
            revision,
        })
    }

    fn chain(
        &self,
        leaf: &[u8],
        path: Option<&[&[u8]]>,
        evidence: &Evidence<'_>,
        when: When,
        stamp: bool,
    ) -> Vec<CertificateChainNode> {
        let known = trust::known_issuers(leaf, &evidence.certs);
        let certs = path.unwrap_or(&known);
        let standings = revoked(certs, evidence, when, stamp);
        let mut nodes: Vec<_> = certs
            .iter()
            .enumerate()
            .filter_map(|(i, raw)| {
                let cert = Cert::parse(raw)?;
                let role = if i == 0 {
                    ChainRole::Leaf
                } else if cert.self_issued() || (path.is_some() && i + 1 == certs.len()) {
                    ChainRole::Root
                } else {
                    ChainRole::Intermediate
                };
                let status = match standings.get(i) {
                    Some(Standing::Revoked { .. }) => Invalid("Revoked".into()),
                    _ if path.is_none() => Indeterminate("Untrusted".into()),
                    Some(Standing::Unknown) => Indeterminate("No revocation evidence".into()),
                    _ => Valid,
                };
                Some(cert.node(role, status))
            })
            .collect();
        nodes.reverse();
        nodes
    }

    fn details(
        &self,
        cms: &SignedData<'_>,
        chain: Vec<CertificateChainNode>,
        time: Option<&Proven<'_>>,
        now: NaiveDateTime,
    ) -> SignatureDetails {
        let cert = Cert::parse(cms.signer());
        SignatureDetails {
            signer: cert.as_ref().and_then(|c| trust::holder(c.subject)),
            chain,
            digest_algorithm: Some(cms.hash.label()),
            trusted_time_utc: time.map(|t| utc(t.time)),
            timestamp_authority: time.and_then(|t| t.authority.clone()),
            self_issued: cert.as_ref().is_some_and(Cert::self_issued),
            active_now: cert.as_ref().is_some_and(|c| c.active(now)),
        }
    }

    fn stamp_outcome<'a>(
        &'a self,
        token: &Token<'a>,
        slices: SignedSlices<'_>,
        evidence: &Evidence<'a>,
        proven: &Result<Proven<'a>, VerificationStatus>,
        now: NaiveDateTime,
    ) -> (CryptoCheckOutcome, SignatureDetails) {
        let integrity = token.integrity(&[slices.before, slices.after]);
        let trust_at = |at| match token.path(&evidence.certs, &self.roots, at) {
            Ok(_) => Valid,
            Err(why) => why.status(),
        };
        let when = When {
            at: token.time,
            now,
        };
        let path = proven.as_ref().ok().map(|p| p.path.as_slice());
        let revocation = match path {
            Some(path) => summary(&revoked(path, evidence, when, true)),
            None => NotChecked,
        };
        let chain = self.chain(token.cms.signer(), path, evidence, when, true);
        let details = self.details(&token.cms, chain, proven.as_ref().ok(), now);
        let outcome = CryptoCheckOutcome {
            integrity,
            current_trust: trust_at(now),
            historical_trust: trust_at(token.time),
            trust_policy: self.policy,
            trusted_time: match proven {
                Ok(_) => Valid,
                Err(why) => why.clone(),
            },
            revocation,
            // The profile belongs to the signatures that the timestamp covers.
            profile: PadesProfile::Unknown,
            reason: None,
        };
        (outcome, details)
    }

    fn signature_outcome<'a>(
        &'a self,
        cms: &SignedData<'a>,
        slices: SignedSlices<'a>,
        all: &Evidence<'a>,
        later: &[Later<'_, 'a>],
        now: NaiveDateTime,
    ) -> (CryptoCheckOutcome, SignatureDetails) {
        let digest = cms.hash.parts(&[slices.before, slices.after]);
        let integrity = if digest.as_ref() != cms.digest {
            Invalid("Digest mismatch".into())
        } else {
            match cms.verify() {
                Some(true) if cms.bound == Bound::Differs => {
                    Invalid("Signing certificate mismatch".into())
                }
                Some(true) => Valid,
                Some(false) => Invalid("Signature failed".into()),
                None => Unsupported("CMS".into()),
            }
        };

        // The earliest time that somebody trusted vouches for.
        let mut time: Option<Proven<'a>> = None;
        let mut trusted_time = NotChecked;
        if let Some(raw) = cms.timestamp {
            let proven = Token::parse(raw)
                .and_then(|token| self.prove(&token, &[cms.signature], all, now, None));
            match proven {
                Ok(proven) => time = Some(proven),
                Err(why) => trusted_time = why,
            }
        }
        // A timestamp in the signature that is wrong stays wrong, whatever comes after it.
        let broken = matches!(trusted_time, Invalid(_));
        for Later {
            revision, proven, ..
        } in later.iter().filter(|_| !broken)
        {
            if time.as_ref().is_none_or(|t| proven.time < t.time) {
                time = Some(Proven {
                    time: proven.time,
                    authority: proven.authority.clone(),
                    signer: proven.signer,
                    path: proven.path.clone(),
                    revision: Some(*revision),
                });
            }
        }
        if time.is_some() {
            trusted_time = Valid;
        }

        let path_at = |at| trust::path(cms.signer(), &all.certs, &self.roots, at, Purpose::Sign);
        let current = path_at(now);
        let historical = time.as_ref().map(|t| path_at(t.time));
        let policy = if time.is_some() {
            self.policy
        } else {
            TrustPolicy::Current
        };
        let when = When {
            at: match (&time, policy) {
                (Some(t), TrustPolicy::AtTrustedTime) => t.time,
                _ => now,
            },
            now,
        };
        let governing = match (&historical, policy) {
            (Some(path), TrustPolicy::AtTrustedTime) => path,
            _ => &current,
        };
        let status = |r: &Result<Vec<&[u8]>, trust::Refusal>| match r {
            Ok(_) => Valid,
            Err(why) => why.status(),
        };
        let revocation = match governing {
            Ok(path) => {
                let signer = summary(&revoked(path, all, when, false));
                // The authority that proved the time is a part of what has to be checked.
                match &time {
                    Some(t) => {
                        let at = When { at: t.time, now };
                        worst(signer, summary(&revoked(&t.path, all, at, true)))
                    }
                    None => signer,
                }
            }
            Err(_) => {
                // Without a trusted path nobody can vouch for the certificate, but its own
                // issuer can still have revoked it.
                let known = trust::known_issuers(cms.signer(), &all.certs);
                match summary(&revoked(&known, all, when, false)) {
                    Invalid(why) if known.len() > 1 => Indeterminate(why),
                    _ => Indeterminate("No revocation evidence".into()),
                }
            }
        };

        let baseline = slices.sub_filter == "ETSI.CAdES.detached"
            && cms.bound == Bound::Matches
            && integrity == Valid;
        let trusted = governing.is_ok() && historical.as_ref().is_some_and(Result::is_ok);
        let profile = if !baseline {
            PadesProfile::Unknown
        } else if trusted_time != Valid {
            PadesProfile::BB
        } else if !trusted || revocation != Valid {
            PadesProfile::BT
        } else {
            // The archive holds only with what it had when it was timestamped, so all paths are
            // looked for again in that alone.
            let archived = later.iter().any(|l| {
                let Some(Archive { held, certs }) = l.archive else {
                    return false;
                };
                let good = |leaf, when: When, purpose| {
                    trust::path(leaf, &held.certs, &self.roots, when.at, purpose).is_ok_and(|p| {
                        summary(&revoked(&p, held, when, purpose == Purpose::Stamp)) == Valid
                    })
                };
                // Nothing in the archive can say whether its own authority was revoked, as that
                // comes after it. So only a known revocation counts.
                let at = When {
                    at: l.proven.time,
                    now,
                };
                let own = trust::path(l.proven.signer, certs, &self.roots, at.at, Purpose::Stamp);
                let kept =
                    own.is_ok_and(|p| !matches!(summary(&revoked(&p, all, at, true)), Invalid(_)));
                let earlier = time
                    .as_ref()
                    .filter(|t| t.revision.is_none_or(|r| r < l.revision));
                kept && good(cms.signer(), when, Purpose::Sign)
                    && earlier
                        .is_none_or(|t| good(t.signer, When { at: t.time, now }, Purpose::Stamp))
            });
            if archived {
                PadesProfile::BLTA
            } else {
                PadesProfile::BLT
            }
        };

        let path = governing.as_ref().ok().map(Vec::as_slice);
        let chain = self.chain(cms.signer(), path, all, when, false);
        let details = self.details(cms, chain, time.as_ref(), now);
        let outcome = CryptoCheckOutcome {
            integrity,
            current_trust: status(&current),
            historical_trust: historical.as_ref().map_or(NotChecked, status),
            trust_policy: policy,
            trusted_time,
            revocation,
            profile,
            reason: None,
        };
        (outcome, details)
    }
}

impl EvidenceVerifier for OfflineVerifier {
    fn verify(&self, slices: SignedSlices<'_>) -> CryptoCheckOutcome {
        self.verify_document(&[slices]).remove(0)
    }

    fn verify_document(&self, slices: &[SignedSlices<'_>]) -> Vec<CryptoCheckOutcome> {
        let now = Utc::now().naive_utc();
        let parsed: Vec<_> = slices
            .iter()
            .map(|s| {
                if s.kind == SignatureKind::DocTimeStamp {
                    Token::parse(s.cms_der).map_or_else(Parsed::BadStamp, Parsed::Stamp)
                } else {
                    SignedData::parse(s.cms_der, DATA).map_or(Parsed::Unknown, Parsed::Signature)
                }
            })
            .collect();
        // All that any part of the document carries helps to find a path. None of it is
        // believed without a signature by the one it has to come from.
        let carried: Vec<_> = parsed.iter().map(Parsed::evidence).collect();
        let mut shared = Evidence::default();
        for (s, own) in slices.iter().zip(&carried) {
            shared.add(own);
            if let Some(vri) = s.vri {
                shared.add_vri(vri);
            }
        }
        if let Some(dss) = slices.iter().rev().find_map(|s| s.dss) {
            shared.add_dss(dss);
        }
        let proven: Vec<_> = slices
            .iter()
            .zip(&parsed)
            .map(|(s, p)| match p {
                Parsed::Stamp(token) => Some(self.prove(
                    token,
                    &[s.before, s.after],
                    &shared,
                    now,
                    Some(s.revision_index),
                )),
                _ => None,
            })
            .collect();
        let archives: Vec<_> = slices
            .iter()
            .zip(&carried)
            .map(|(s, inside)| {
                let dss = s
                    .signed_dss
                    .filter(|_| s.kind == SignatureKind::DocTimeStamp)?;
                let mut held = Evidence::default();
                held.add_dss(dss);
                for (earlier, own) in slices.iter().zip(&carried) {
                    if earlier.revision_index < s.revision_index {
                        held.add(own);
                    }
                }
                let mut certs = held.certs.clone();
                certs.extend(&inside.certs);
                Some(Archive { held, certs })
            })
            .collect();

        slices
            .iter()
            .zip(&parsed)
            .enumerate()
            .map(|(i, (s, p))| {
                let (outcome, details) = match p {
                    Parsed::Signature(cms) => {
                        let later: Vec<_> = slices[i + 1..]
                            .iter()
                            .zip(proven[i + 1..].iter().zip(&archives[i + 1..]))
                            .filter(|(l, _)| l.revision_index > s.revision_index)
                            .filter_map(|(l, (proven, archive))| {
                                Some(Later {
                                    revision: l.revision_index,
                                    proven: proven.as_ref()?.as_ref().ok()?,
                                    archive: archive.as_ref(),
                                })
                            })
                            .collect();
                        self.signature_outcome(cms, *s, &shared, &later, now)
                    }
                    Parsed::Stamp(token) => match &proven[i] {
                        Some(proven) => self.stamp_outcome(token, *s, &shared, proven, now),
                        None => unread(Unsupported("CMS".into()), NotChecked),
                    },
                    Parsed::BadStamp(why) => unread(why.clone(), why.clone()),
                    Parsed::Unknown => unread(Unsupported("CMS".into()), NotChecked),
                };
                self.details.borrow_mut().insert(s.revision_index, details);
                outcome
            })
            .collect()
    }
}

fn unread(
    integrity: VerificationStatus,
    trusted_time: VerificationStatus,
) -> (CryptoCheckOutcome, SignatureDetails) {
    let outcome = CryptoCheckOutcome {
        integrity,
        current_trust: NotChecked,
        historical_trust: NotChecked,
        trust_policy: TrustPolicy::Current,
        trusted_time,
        revocation: NotChecked,
        profile: PadesProfile::Unknown,
        reason: None,
    };
    (outcome, SignatureDetails::default())
}
