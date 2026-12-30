// SPDX-License-Identifier: MPL-2.0
//! Revocation from what the document carries: OCSP (RFC 6960) and CRLs (RFC 5280).
//!
//! An answer counts when the issuer, or a responder that the issuer authorized, signed it for
//! exactly this certificate, and when it covers the instant in question. Everything else
//! leaves the certificate unknown, which is never the same as good.
use super::cms::{date, Hash, Reader, SignedData};
use super::trust::{extensions, Cert, CRL_SIGN, OCSP_SIGNING};
use super::{DssEvidence, VriEvidence};
use chrono::{NaiveDateTime, TimeDelta};

const BASIC: &[u8] = &[43, 6, 1, 5, 5, 7, 48, 1, 1];
const DIGITAL_SIGNATURE: u8 = 0x80;
/// Clocks of a responder and of a timestamp authority differ a little.
const SKEW: TimeDelta = TimeDelta::minutes(5);

/// What a document carries to check its signatures with. Nothing in it is trusted.
#[derive(Clone, Default)]
pub(super) struct Evidence<'a> {
    pub certs: Vec<&'a [u8]>,
    pub ocsps: Vec<&'a [u8]>,
    pub crls: Vec<&'a [u8]>,
}

fn extend<'a>(to: &mut Vec<&'a [u8]>, from: impl IntoIterator<Item = &'a [u8]>) {
    for item in from {
        if !to.contains(&item) {
            to.push(item);
        }
    }
}

impl<'a> Evidence<'a> {
    pub fn add_cms(&mut self, cms: &SignedData<'a>) {
        extend(&mut self.certs, cms.certs.iter().copied());
        extend(&mut self.ocsps, cms.ocsps.iter().copied());
        extend(&mut self.crls, cms.crls.iter().copied());
    }
    pub fn add_vri(&mut self, vri: &'a VriEvidence) {
        extend(&mut self.certs, vri.certs.iter().map(Vec::as_slice));
        extend(&mut self.ocsps, vri.ocsps.iter().map(Vec::as_slice));
        extend(&mut self.crls, vri.crls.iter().map(Vec::as_slice));
    }
    pub fn add_dss(&mut self, dss: &'a DssEvidence) {
        extend(&mut self.certs, dss.certs.iter().map(Vec::as_slice));
        extend(&mut self.ocsps, dss.ocsps.iter().map(Vec::as_slice));
        extend(&mut self.crls, dss.crls.iter().map(Vec::as_slice));
        for vri in dss.vri.values() {
            self.add_vri(vri);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Standing {
    Good,
    Revoked {
        at: NaiveDateTime,
        reason: Option<u8>,
    },
    Unknown,
}

impl Standing {
    /// The first answer that says revoked wins. A good one beats none.
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Revoked { at: a, .. }, Self::Revoked { at: b, .. }) => {
                if a <= b {
                    self
                } else {
                    other
                }
            }
            (Self::Revoked { .. }, _) => self,
            (_, Self::Revoked { .. }) => other,
            (Self::Good, _) | (_, Self::Good) => Self::Good,
            _ => Self::Unknown,
        }
    }
}

/// The instant an answer is needed for, and the clock.
#[derive(Clone, Copy)]
pub(super) struct When {
    pub at: NaiveDateTime,
    pub now: NaiveDateTime,
}

/// Whether an answer with these dates says that a certificate was good at the instant.
/// A later one does too, as long as the certificate had not expired by then.
fn covers(cert: &Cert<'_>, from: NaiveDateTime, until: Option<NaiveDateTime>, when: When) -> bool {
    from <= when.now + SKEW
        && from <= cert.end
        && until.is_none_or(|u| u >= from)
        && (from + SKEW >= when.at || until.is_some_and(|u| u >= when.at))
}

/// What the evidence says about one certificate at one instant.
pub(super) fn standing(
    cert: &Cert<'_>,
    issuer: &Cert<'_>,
    evidence: &Evidence<'_>,
    when: When,
) -> Standing {
    let mut found = from_lists(cert, issuer, evidence, when);
    for raw in &evidence.ocsps {
        let one = from_ocsp(raw, cert, issuer, evidence, when).unwrap_or(Standing::Unknown);
        found = found.merge(one);
    }
    found
}

fn from_lists(cert: &Cert<'_>, issuer: &Cert<'_>, evidence: &Evidence<'_>, when: When) -> Standing {
    evidence
        .crls
        .iter()
        .filter_map(|raw| from_crl(raw, cert, issuer, when))
        .fold(Standing::Unknown, Standing::merge)
}

/// The reason in a CRL entry or in an OCSP answer.
fn reason(mut value: Reader<'_>) -> Option<u8> {
    match value.take(10)?.0 {
        [code] => Some(*code),
        _ => None,
    }
}

fn from_ocsp(
    raw: &[u8],
    cert: &Cert<'_>,
    issuer: &Cert<'_>,
    evidence: &Evidence<'_>,
    when: When,
) -> Option<Standing> {
    let mut response = Reader(raw).only(48)?;
    if response.take(10)?.0 != [0] {
        return None;
    }
    let mut bytes = response.only(160)?.only(48)?;
    if bytes.take(6)?.0 != BASIC {
        return None;
    }
    let mut basic = bytes.only(4)?.only(48)?;
    let tbs = basic.full(48)?;
    let algorithm = basic.algorithm()?;
    let signature = basic.bits()?;
    let mut own: Vec<&[u8]> = Vec::new();
    if let Some(list) = basic.maybe(160)? {
        let mut list = list.only(48)?;
        while !list.0.is_empty() {
            if own.len() >= 16 {
                return None;
            }
            own.push(list.full(48)?);
        }
    }
    basic.done()?;

    let mut data = Reader(tbs).only(48)?;
    if data
        .maybe(160)?
        .is_some_and(|v| v.only(2).is_none_or(|v| v.0 != [0]))
    {
        return None;
    }
    let responder = data.any()?;
    let produced = date(&mut data)?;
    let mut answers = data.take(48)?;
    if let Some(list) = data.maybe(161)? {
        // Nothing critical is known here.
        extensions(list.only(48)?, |_, critical, _| (!critical).then_some(()))?;
    }
    data.done()?;

    let mut found = Standing::Unknown;
    while !answers.0.is_empty() {
        let mut one = answers.take(48)?;
        let mut id = one.take(48)?;
        let hash = Hash::of(id.algorithm()?)?;
        let about = id.take(4)?.0 == hash.parts(&[issuer.subject]).as_ref()
            && id.take(4)?.0 == hash.parts(&[issuer.key.bits]).as_ref()
            && id.take(2)?.0 == cert.serial;
        let status = one.any()?;
        let from = date(&mut one)?;
        let until = match one.maybe(160)? {
            Some(mut v) => Some(date(&mut v)?),
            None => None,
        };
        if let Some(list) = one.maybe(161)? {
            extensions(list.only(48)?, |_, critical, _| (!critical).then_some(()))?;
        }
        one.done()?;
        if !about {
            continue;
        }
        let answer = match status[0] {
            // A revocation does not grow stale.
            161 if from <= when.now + SKEW => {
                let mut revoked = Reader(status).only(161)?;
                Standing::Revoked {
                    at: date(&mut revoked)?,
                    reason: revoked.maybe(160)?.and_then(reason),
                }
            }
            128 if covers(cert, from, until, when) => Standing::Good,
            _ => Standing::Unknown,
        };
        found = found.merge(answer);
    }
    if found == Standing::Unknown || produced > when.now + SKEW {
        return None;
    }

    // Who answered: the issuer itself, or a certificate that it issued for this.
    let is_responder = |c: &Cert<'_>| match responder[0] {
        161 => Reader(responder)
            .only(161)
            .is_some_and(|n| n.0 == c.subject),
        162 => Reader(responder)
            .only(162)
            .and_then(|k| k.only(4))
            .is_some_and(|k| k.0 == Hash::Sha1.parts(&[c.key.bits]).as_ref()),
        _ => false,
    };
    let signed = |c: &Cert<'_>| c.key.signed(algorithm, tbs, signature) == Some(true);
    if is_responder(issuer) && signed(issuer) {
        return Some(found);
    }
    own.iter()
        .chain(&evidence.certs)
        .filter_map(|raw| Cert::parse(raw))
        .any(|c| {
            is_responder(&c)
                && c.has_purpose(OCSP_SIGNING)
                && c.may(DIGITAL_SIGNATURE)
                && c.active(produced)
                && issuer.issued(&c)
                && signed(&c)
                // A responder without the "no check" mark can be revoked itself.
                && (c.no_check
                    || from_lists(&c, issuer, evidence, When { at: produced, ..when })
                        == Standing::Good)
        })
        .then_some(found)
}

fn from_crl(raw: &[u8], cert: &Cert<'_>, issuer: &Cert<'_>, when: When) -> Option<Standing> {
    let mut outer = Reader(raw).only(48)?;
    let tbs = outer.full(48)?;
    let algorithm = outer.algorithm()?;
    let signature = outer.bits()?;
    outer.done()?;
    let mut list = Reader(tbs).only(48)?;
    if list.maybe(2)?.is_some_and(|v| v.0 != [1]) {
        return None;
    }
    if list.algorithm()? != algorithm
        || list.full(48)? != issuer.subject
        || !issuer.may(CRL_SIGN)
        || issuer.key.signed(algorithm, tbs, signature) != Some(true)
    {
        return None;
    }
    let from = date(&mut list)?;
    let until = match list.peek() {
        Some(23 | 24) => Some(date(&mut list)?),
        _ => None,
    };
    let mut entries = list.maybe(48)?.unwrap_or(Reader(&[]));
    if let Some(all) = list.maybe(160)? {
        extensions(all.only(48)?, |id, critical, value| match id {
            // issuingDistributionPoint
            [85, 29, 28] => in_scope(value, cert),
            _ => (!critical).then_some(()),
        })?;
    }
    list.done()?;
    while !entries.0.is_empty() {
        let mut entry = entries.take(48)?;
        let serial = entry.take(2)?.0;
        let at = date(&mut entry)?;
        let mut why = None;
        if let Some(all) = entry.maybe(48)? {
            extensions(all, |id, critical, value| {
                if id == [85, 29, 21] {
                    why = reason(value);
                    return Some(());
                }
                // Among the critical ones is an entry for another issuer.
                (!critical).then_some(())
            })?;
        }
        if serial == cert.serial && from <= when.now + SKEW {
            return Some(Standing::Revoked { at, reason: why });
        }
    }
    covers(cert, from, until, when).then_some(Standing::Good)
}

/// Whether a list that covers only a part of the certificates covers this one.
fn in_scope(value: Reader<'_>, cert: &Cert<'_>) -> Option<()> {
    let mut part = value.only(48)?;
    if let Some(point) = part.maybe(160)? {
        let mut names = point.only(160)?;
        let mut listed = false;
        while !names.0.is_empty() {
            let name = names.any()?;
            listed |= cert.points.windows(name.len()).any(|w| w == name);
        }
        if !listed {
            return None;
        }
    }
    let set = |v: Option<Reader<'_>>| v.is_some_and(|v| v.0 != [0]);
    let users = set(part.maybe(129)?);
    let authorities = set(part.maybe(130)?);
    // Only some reasons, other issuers and attribute certificates are out of scope.
    part.done()?;
    (!(users && cert.ca) && !(authorities && !cert.ca)).then_some(())
}
