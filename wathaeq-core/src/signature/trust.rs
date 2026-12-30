// SPDX-License-Identifier: MPL-2.0
//! Certificates, and the paths from them to a root that the reader chose.
//!
//! Nothing is trusted because it comes with a document. Without chosen roots there is no path.
use super::cms::{date, der, seq, Key, Reader};
use super::VerificationStatus;
use chrono::NaiveDateTime;
use rustls_pki_types::{CertificateDer, UnixTime};
use std::time::Duration;
use webpki::{EndEntityCert, ExtendedKeyUsageValidator, KeyPurposeIdIter};

const DIGITAL_SIGNATURE: u8 = 0x80;
const CONTENT_COMMITMENT: u8 = 0x40;
pub(super) const CERT_SIGN: u8 = 0x04;
pub(super) const CRL_SIGN: u8 = 0x02;

const ANY_USE: &[u8] = &[85, 29, 37, 0];
const EMAIL: &[u8] = &[43, 6, 1, 5, 5, 7, 3, 4];
const TIME_STAMPING: &[u8] = &[43, 6, 1, 5, 5, 7, 3, 8];
pub(super) const OCSP_SIGNING: &[u8] = &[43, 6, 1, 5, 5, 7, 3, 9];
/// RFC 9336
const DOCUMENT_SIGNING: &[u8] = &[43, 6, 1, 5, 5, 7, 3, 36];
/// Adobe Authentic Documents Trust
const ADOBE_DOCUMENTS: &[u8] = &[42, 134, 72, 134, 247, 47, 1, 1, 5];
const NO_CHECK: &[u8] = &[43, 6, 1, 5, 5, 7, 48, 1, 5];

/// Certificates that a path is looked for among.
const MAX_BETWEEN: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainRole {
    Root,
    Intermediate,
    Leaf,
}

/// A certificate as it is shown. Names keep only letters, digits and a few signs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateChainNode {
    pub subject: String,
    pub issuer: String,
    pub role: ChainRole,
    pub serial_hex: String,
    pub not_before_utc: String,
    pub not_after_utc: String,
    pub status: VerificationStatus,
}

/// Lets every path through. The purposes are checked on the certificates themselves.
struct AnyUsage;
impl ExtendedKeyUsageValidator for AnyUsage {
    fn validate(&self, _: KeyPurposeIdIter<'_, '_>) -> Result<(), webpki::Error> {
        Ok(())
    }
}

pub(super) struct Cert<'a> {
    pub issuer: &'a [u8],
    pub subject: &'a [u8],
    pub serial: &'a [u8],
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
    pub key: Key<'a>,
    pub ca: bool,
    pub no_check: bool,
    /// cRLDistributionPoints
    pub points: &'a [u8],
    tbs: &'a [u8],
    algorithm: &'a [u8],
    signature: &'a [u8],
    usage: Option<u8>,
    purposes: Option<Vec<&'a [u8]>>,
    key_id: Option<&'a [u8]>,
}

/// Calls `each` with the identifier, the critical flag and the value of every extension.
pub(super) fn extensions<'a>(
    mut list: Reader<'a>,
    mut each: impl FnMut(&'a [u8], bool, Reader<'a>) -> Option<()>,
) -> Option<()> {
    let mut seen: Vec<&[u8]> = Vec::new();
    while !list.0.is_empty() {
        let mut e = list.take(48)?;
        let id = e.take(6)?.0;
        if seen.contains(&id) || seen.len() >= 64 {
            return None;
        }
        seen.push(id);
        let critical = e.default_false_bool(1)?;
        each(id, critical, e.only(4)?)?;
    }
    Some(())
}

impl<'a> Cert<'a> {
    pub fn parse(raw: &'a [u8]) -> Option<Self> {
        let mut outer = Reader(raw).only(48)?;
        let tbs = outer.full(48)?;
        let algorithm = outer.full(48)?;
        let signature = outer.bits()?;
        outer.done()?;
        let mut t = Reader(tbs).only(48)?;
        if let Some(mut version) = t.maybe(160)? {
            if !matches!(version.integer()?, [1 | 2]) {
                return None;
            }
            version.done()?;
        }
        let serial = t.integer()?;
        // The signed part names the algorithm too, so that nobody can swap it.
        if t.full(48)? != algorithm {
            return None;
        }
        let algorithm = Reader(algorithm).only(48)?.take(6)?.0;
        let issuer = t.full(48)?;
        let mut dates = t.take(48)?;
        let start = date(&mut dates)?;
        let end = date(&mut dates)?;
        dates.done()?;
        let subject = t.full(48)?;
        let mut info = t.take(48)?;
        let key = Key {
            algorithm: info.take(48)?.0,
            bits: info.bits()?,
        };
        info.done()?;
        let mut cert = Self {
            issuer,
            subject,
            serial,
            start,
            end,
            key,
            ca: false,
            no_check: false,
            points: &[],
            tbs,
            algorithm,
            signature,
            usage: None,
            purposes: None,
            key_id: None,
        };
        // Unique identifiers, which nobody uses.
        t.maybe(129)?;
        t.maybe(130)?;
        if let Some(list) = t.maybe(163)? {
            extensions(list.only(48)?, |id, _, value| {
                match id {
                    [85, 29, 15] => cert.usage = Some(*value.only(3)?.0.get(1)?),
                    [85, 29, 19] => {
                        let mut basic = value.only(48)?;
                        cert.ca = basic.default_false_bool(1)?;
                        // How many authorities may follow. Nobody writes less than none.
                        if basic.peek() == Some(2) && basic.integer()?[0] > 127 {
                            return None;
                        }
                        basic.done()?;
                    }
                    [85, 29, 14] => cert.key_id = Some(value.only(4)?.0),
                    [85, 29, 31] => cert.points = value.0,
                    [85, 29, 37] => {
                        let mut list = value.only(48)?;
                        let mut purposes = Vec::new();
                        while !list.0.is_empty() {
                            if purposes.len() >= 64 {
                                return None;
                            }
                            purposes.push(list.take(6)?.0);
                        }
                        cert.purposes = Some(purposes);
                    }
                    NO_CHECK => {
                        value.only(5)?.done()?;
                        cert.no_check = true;
                    }
                    _ => {}
                }
                Some(())
            })?;
        }
        t.done()?;
        Some(cert)
    }

    pub fn active(&self, at: NaiveDateTime) -> bool {
        (self.start..=self.end).contains(&at)
    }
    /// Whether the key usage allows this, or says nothing.
    pub fn may(&self, bit: u8) -> bool {
        self.usage.is_none_or(|u| u & bit != 0)
    }
    pub fn has_purpose(&self, purpose: &[u8]) -> bool {
        self.purposes.as_ref().is_some_and(|p| p.contains(&purpose))
    }
    pub fn sid(&self) -> Vec<u8> {
        seq(&[self.issuer.to_vec(), der(2, self.serial)])
    }
    /// Whether a CMS SignerIdentifier means this certificate.
    pub fn is(&self, sid: &[u8]) -> bool {
        match sid.first() {
            Some(48) => self.sid() == sid,
            Some(128) => self.key_id.is_some_and(|id| der(128, id) == sid),
            _ => false,
        }
    }
    pub fn self_issued(&self) -> bool {
        self.issuer == self.subject
    }
    /// Whether this certificate signed the other one.
    pub fn issued(&self, other: &Cert<'_>) -> bool {
        self.subject == other.issuer
            && self.key.signed(other.algorithm, other.tbs, other.signature) == Some(true)
    }
    pub fn node(&self, role: ChainRole, status: VerificationStatus) -> CertificateChainNode {
        CertificateChainNode {
            subject: name(self.subject),
            issuer: name(self.issuer),
            role,
            serial_hex: self
                .serial
                .iter()
                .take(32)
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(" "),
            not_before_utc: utc(self.start),
            not_after_utc: utc(self.end),
            status,
        }
    }
}

pub(super) fn utc(at: NaiveDateTime) -> String {
    at.format("%Y-%m-%d %H:%M:%S").to_string()
}

fn attributes(raw: &[u8]) -> Option<Vec<(&'static str, String)>> {
    let mut dn = Reader(raw).only(48)?;
    let mut parts = Vec::new();
    while !dn.0.is_empty() {
        let mut set = dn.take(49)?;
        while !set.0.is_empty() {
            let mut pair = set.take(48)?;
            let id = pair.take(6)?.0;
            let tag = pair.peek()?;
            let val = pair.take(tag)?.0;
            pair.done()?;
            let label = match id {
                [85, 4, 3] => "CN",
                [85, 4, 10] => "O",
                [85, 4, 6] => "C",
                [85, 4, 11] => "OU",
                _ => continue,
            };
            // BMPString is the only one that is not close to UTF-8.
            let text = if tag == 30 {
                let units: Vec<u16> = val
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| u16::from_be_bytes(*b))
                    .collect();
                String::from_utf16_lossy(&units)
            } else {
                String::from_utf8_lossy(val).into_owned()
            };
            let safe: String = text
                .chars()
                .filter(|c| c.is_alphanumeric() || " .-@_".contains(*c))
                .take(100)
                .collect();
            parts.push((label, safe));
            if parts.len() >= 10 {
                return Some(parts);
            }
        }
    }
    Some(parts)
}

/// A distinguished name in one line.
pub(super) fn name(raw: &[u8]) -> String {
    let parts = attributes(raw).unwrap_or_default();
    if parts.is_empty() {
        return "—".into();
    }
    let parts: Vec<_> = parts.iter().map(|(k, v)| format!("{k}={v}")).collect();
    parts.join(", ")
}

/// What to call the holder: the common name, or else the organization.
pub(super) fn holder(raw: &[u8]) -> Option<String> {
    let parts = attributes(raw)?;
    ["CN", "O"].iter().find_map(|key| {
        parts
            .iter()
            .find(|(k, v)| k == key && !v.trim().is_empty())
            .map(|(_, v)| v.trim().to_owned())
    })
}

/// What a path is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Purpose {
    Sign,
    Stamp,
}
impl Purpose {
    /// Whether the extended key usage allows it. Only a signer may leave it out.
    fn allowed_by(self, cert: &Cert<'_>, leaf: bool) -> bool {
        match (&cert.purposes, self) {
            (None, Self::Sign) => true,
            (None, Self::Stamp) => !leaf,
            (Some(_), Self::Sign) => [DOCUMENT_SIGNING, EMAIL, ADOBE_DOCUMENTS, ANY_USE]
                .iter()
                .any(|p| cert.has_purpose(p)),
            (Some(_), Self::Stamp) => {
                cert.has_purpose(TIME_STAMPING) || (!leaf && cert.has_purpose(ANY_USE))
            }
        }
    }
    pub fn suits(self, cert: &Cert<'_>) -> bool {
        !cert.ca && cert.may(DIGITAL_SIGNATURE | CONTENT_COMMITMENT) && self.allowed_by(cert, true)
    }
}

/// Why there is no path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    Usage,
    Dates,
    Untrusted,
}
impl Refusal {
    pub fn status(self) -> VerificationStatus {
        VerificationStatus::Indeterminate(
            match self {
                Self::Usage => "Certificate usage",
                Self::Dates => "Expired or not yet active",
                Self::Untrusted => "Untrusted",
            }
            .into(),
        )
    }
}

/// The path from `leaf` to one of `roots` at one instant, `leaf` first and the root last.
pub(super) fn path<'a>(
    leaf: &'a [u8],
    pool: &[&'a [u8]],
    roots: &'a [CertificateDer<'static>],
    at: NaiveDateTime,
    purpose: Purpose,
) -> Result<Vec<&'a [u8]>, Refusal> {
    let cert = Cert::parse(leaf).ok_or(Refusal::Untrusted)?;
    if !purpose.suits(&cert) {
        return Err(Refusal::Usage);
    }
    if !cert.active(at) {
        return Err(Refusal::Dates);
    }
    let issues = |c: &Cert<'_>| c.ca && c.may(CERT_SIGN);
    let mut kept: Vec<&'a [u8]> = Vec::new();
    let mut anchors = Vec::new();
    for root in roots {
        if !Cert::parse(root).is_some_and(|c| issues(&c) && c.active(at)) {
            continue;
        }
        if let Ok(anchor) = webpki::anchor_from_trusted_cert(root) {
            kept.push(root.as_ref());
            anchors.push(anchor);
        }
    }
    let between: Vec<CertificateDer<'_>> = pool
        .iter()
        .filter(|raw| {
            **raw != leaf
                && Cert::parse(raw).is_some_and(|c| issues(&c) && purpose.allowed_by(&c, false))
        })
        .take(MAX_BETWEEN)
        .map(|raw| CertificateDer::from(*raw))
        .collect();
    let der = CertificateDer::from(leaf);
    let entity = EndEntityCert::try_from(&der).map_err(|_| Refusal::Untrusted)?;
    let seconds = u64::try_from(at.and_utc().timestamp()).map_err(|_| Refusal::Dates)?;
    let found = entity
        .verify_for_usage(
            webpki::ALL_VERIFICATION_ALGS,
            &anchors,
            &between,
            UnixTime::since_unix_epoch(Duration::from_secs(seconds)),
            AnyUsage,
            None,
            None,
        )
        .map_err(|_| Refusal::Untrusted)?;
    let mut chain = vec![leaf];
    for step in found.intermediate_certificates() {
        let step = step.der();
        let step: &[u8] = &step;
        let raw = pool.iter().copied().find(|raw| *raw == step);
        chain.push(raw.ok_or(Refusal::Untrusted)?);
    }
    let root = anchors
        .iter()
        .position(|a| a == found.anchor())
        .ok_or(Refusal::Untrusted)?;
    chain.push(kept[root]);
    Ok(chain)
}

/// The issuers that came with a certificate, as far as they lead. This is only to show where a
/// path without a trusted root ends.
pub(super) fn known_issuers<'a>(leaf: &'a [u8], pool: &[&'a [u8]]) -> Vec<&'a [u8]> {
    let mut chain = vec![leaf];
    while chain.len() < 10 {
        let Some(last) = Cert::parse(chain[chain.len() - 1]).filter(|c| !c.self_issued()) else {
            break;
        };
        let next = pool.iter().copied().find(|raw| {
            !chain.contains(raw) && Cert::parse(raw).is_some_and(|c| c.ca && c.issued(&last))
        });
        match next {
            Some(raw) => chain.push(raw),
            None => break,
        }
    }
    chain
}
