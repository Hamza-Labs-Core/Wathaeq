// SPDX-License-Identifier: MPL-2.0
//! Strict, bounded DER and the parts of CMS that PAdES needs. Nothing here decides trust.
//!
//! Whatever cannot be read is `None`, and is never taken for a passed check.
use super::trust::Cert;
use chrono::NaiveDateTime;
use ring::digest;
use rustls_pki_types::SignatureVerificationAlgorithm;

pub(super) const DATA: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 7, 1];
pub(super) const SIGNED: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 7, 2];
pub(super) const CONTENT: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 3];
pub(super) const DIGEST: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 4];
/// id-ct-TSTInfo
pub(super) const STAMP: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 16, 1, 4];
/// id-aa-signingCertificate, whose hash is always SHA-1
const ESS: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 16, 2, 12];
/// id-aa-signingCertificateV2
pub(super) const ESS_V2: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 16, 2, 47];
/// id-aa-signatureTimeStampToken
const TOKEN: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 16, 2, 14];
/// adbe-revocationInfoArchival
const ARCHIVAL: &[u8] = &[42, 134, 72, 134, 247, 47, 1, 1, 8];
/// id-ri-ocsp-response
const RI_OCSP: &[u8] = &[43, 6, 1, 5, 5, 7, 16, 2];

pub(super) const SHA256: &[u8] = &[96, 134, 72, 1, 101, 3, 4, 2, 1];
const SHA384: &[u8] = &[96, 134, 72, 1, 101, 3, 4, 2, 2];
const SHA512: &[u8] = &[96, 134, 72, 1, 101, 3, 4, 2, 3];
const SHA1: &[u8] = &[43, 14, 3, 2, 26];
pub(super) const RSA: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 1, 1];
const RSA_SHA256: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 1, 11];
const RSA_SHA384: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 1, 12];
const RSA_SHA512: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 1, 13];
pub(super) const EC_SHA256: &[u8] = &[42, 134, 72, 206, 61, 4, 3, 2];
const EC_SHA384: &[u8] = &[42, 134, 72, 206, 61, 4, 3, 3];

const MAX_CERTS: usize = 32;
const MAX_EVIDENCE: usize = 64;

pub(super) fn der(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    if body.len() < 128 {
        out.push(body.len() as u8)
    } else {
        let n = body.len().to_be_bytes();
        let start = n.iter().position(|v| *v != 0).unwrap();
        out.push(128 + (n.len() - start) as u8);
        out.extend(&n[start..]);
    }
    out.extend(body);
    out
}
pub(super) fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
    der(48, &parts.concat())
}
pub(super) fn oid(v: &[u8]) -> Vec<u8> {
    der(6, v)
}
pub(super) fn alg(v: &[u8]) -> Vec<u8> {
    seq(&[oid(v), der(5, &[])])
}

#[derive(Clone, Copy)]
pub(super) struct Reader<'a>(pub &'a [u8]);
impl<'a> Reader<'a> {
    pub fn take(&mut self, tag: u8) -> Option<Self> {
        let (&t, r) = self.0.split_first()?;
        if t != tag {
            return None;
        }
        let (&l, mut r) = r.split_first()?;
        let len = if l < 128 {
            l as usize
        } else {
            let (n, tail) = r.split_at_checked((l - 128) as usize)?;
            if n.len() > 4 || *n.first()? == 0 {
                return None;
            }
            r = tail;
            let v = n.iter().fold(0usize, |v, b| v * 256 + usize::from(*b));
            if v < 128 {
                return None;
            }
            v
        };
        let (v, rest) = r.split_at_checked(len)?;
        self.0 = rest;
        Some(Self(v))
    }
    pub fn full(&mut self, tag: u8) -> Option<&'a [u8]> {
        let old = self.0;
        self.take(tag)?;
        Some(&old[..old.len() - self.0.len()])
    }
    pub fn done(self) -> Option<()> {
        self.0.is_empty().then_some(())
    }
    pub fn only(mut self, tag: u8) -> Option<Self> {
        let v = self.take(tag)?;
        self.done()?;
        Some(v)
    }
    pub fn peek(&self) -> Option<u8> {
        self.0.first().copied()
    }
    /// The next value, if it has this tag.
    pub fn maybe(&mut self, tag: u8) -> Option<Option<Self>> {
        if self.peek() == Some(tag) {
            self.take(tag).map(Some)
        } else {
            Some(None)
        }
    }
    /// The next value with its tag and length, whatever it is.
    pub fn any(&mut self) -> Option<&'a [u8]> {
        self.full(self.peek()?)
    }
    /// The content of an INTEGER in its shortest form.
    pub fn integer(&mut self) -> Option<&'a [u8]> {
        self.take(2).map(|v| v.0).filter(|v| shortest(v))
    }
    /// A BOOLEAN with this tag that is false when it is left out. DER leaves out a false one,
    /// and writes a true one in a single way.
    pub fn default_false_bool(&mut self, tag: u8) -> Option<bool> {
        match self.maybe(tag)? {
            None => Some(false),
            Some(Reader([255])) => Some(true),
            Some(_) => None,
        }
    }
    /// The content of a BIT STRING that is made of whole bytes.
    pub fn bits(&mut self) -> Option<&'a [u8]> {
        let (unused, bits) = self.take(3)?.0.split_first()?;
        (*unused == 0).then_some(bits)
    }
    /// The identifier of an algorithm. Those that are known here have no parameters, apart from
    /// NULL for some. What others have is for somebody else to understand.
    pub fn algorithm(&mut self) -> Option<&'a [u8]> {
        let mut a = self.take(48)?;
        let id = a.take(6)?.0;
        if a.0.is_empty() {
            return Some(id);
        }
        match id {
            EC_SHA256 | EC_SHA384 => return None,
            SHA1 | SHA256 | SHA384 | SHA512 | RSA | RSA_SHA256 | RSA_SHA384 | RSA_SHA512 => {
                a.only(5)?.done()?;
            }
            _ => {
                a.any()?;
                a.done()?;
            }
        }
        Some(id)
    }
}

/// Whether this is the shortest way to write an INTEGER.
pub(super) fn shortest(v: &[u8]) -> bool {
    match v {
        [] => false,
        [0, next, ..] => *next >= 128,
        [255, next, ..] => *next < 128,
        _ => true,
    }
}

const TIME: &str = "%Y%m%d%H%M%SZ";

/// UTCTime or GeneralizedTime, as certificates and CRLs have them.
pub(super) fn date(r: &mut Reader<'_>) -> Option<NaiveDateTime> {
    if r.peek() != Some(23) {
        return generalized_time(r);
    }
    let v = std::str::from_utf8(r.take(23)?.0).ok()?;
    let century = if v.get(..2)?.parse::<u8>().ok()? < 50 {
        "20"
    } else {
        "19"
    };
    NaiveDateTime::parse_from_str(&format!("{century}{v}"), TIME).ok()
}

/// GeneralizedTime, the only one that timestamps and OCSP know. Fractions of a second are
/// dropped.
pub(super) fn generalized_time(r: &mut Reader<'_>) -> Option<NaiveDateTime> {
    let v = std::str::from_utf8(r.take(24)?.0).ok()?;
    let Some((whole, rest)) = v.split_once('.') else {
        return NaiveDateTime::parse_from_str(v, TIME).ok();
    };
    let digits = rest.strip_suffix('Z')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    NaiveDateTime::parse_from_str(&format!("{whole}Z"), TIME).ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hash {
    /// Only to match identifiers, never to accept a signature.
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}
impl Hash {
    pub fn of(oid: &[u8]) -> Option<Self> {
        Some(match oid {
            SHA1 => Self::Sha1,
            SHA256 => Self::Sha256,
            SHA384 => Self::Sha384,
            SHA512 => Self::Sha512,
            _ => return None,
        })
    }
    /// The hash that a signature algorithm names itself.
    fn implied(algorithm: &[u8]) -> Option<Self> {
        Some(match algorithm {
            RSA_SHA256 | EC_SHA256 => Self::Sha256,
            RSA_SHA384 | EC_SHA384 => Self::Sha384,
            RSA_SHA512 => Self::Sha512,
            _ => return None,
        })
    }
    pub fn parts(self, parts: &[&[u8]]) -> digest::Digest {
        let mut context = digest::Context::new(match self {
            Self::Sha1 => &digest::SHA1_FOR_LEGACY_USE_ONLY,
            Self::Sha256 => &digest::SHA256,
            Self::Sha384 => &digest::SHA384,
            Self::Sha512 => &digest::SHA512,
        });
        for part in parts {
            context.update(part);
        }
        context.finish()
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Sha1 => "SHA-1",
            Self::Sha256 => "SHA-256",
            Self::Sha384 => "SHA-384",
            Self::Sha512 => "SHA-512",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Key<'a> {
    /// The content of the AlgorithmIdentifier.
    pub algorithm: &'a [u8],
    pub bits: &'a [u8],
}
impl Key<'_> {
    fn check(self, algorithm: &[u8], hash: Hash, message: &[u8], signature: &[u8]) -> Option<bool> {
        use webpki::ring as r;
        let known: [&dyn SignatureVerificationAlgorithm; 2] = match (algorithm, hash) {
            (RSA | RSA_SHA256, Hash::Sha256) => [r::RSA_PKCS1_2048_8192_SHA256; 2],
            (RSA | RSA_SHA384, Hash::Sha384) => [r::RSA_PKCS1_2048_8192_SHA384; 2],
            (RSA | RSA_SHA512, Hash::Sha512) => [r::RSA_PKCS1_2048_8192_SHA512; 2],
            (EC_SHA256, Hash::Sha256) => [r::ECDSA_P256_SHA256, r::ECDSA_P384_SHA256],
            (EC_SHA384, Hash::Sha384) => [r::ECDSA_P256_SHA384, r::ECDSA_P384_SHA384],
            _ => return None,
        };
        let fits = known
            .into_iter()
            .find(|a| a.public_key_alg_id().as_ref() == self.algorithm)?;
        Some(fits.verify_signature(self.bits, message, signature).is_ok())
    }
    /// Checks what a certificate, a CRL or an OCSP response carries, whose algorithm names the
    /// hash. `None` when the algorithm is weak or unknown.
    pub fn signed(self, algorithm: &[u8], message: &[u8], signature: &[u8]) -> Option<bool> {
        self.check(algorithm, Hash::implied(algorithm)?, message, signature)
    }
}

/// Whether the signed attributes name the certificate that signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Bound {
    Missing,
    Matches,
    Differs,
}

/// Why something is not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ParseError<'a> {
    /// It is not what the standard says.
    Malformed,
    /// It is in order, but uses a version or a hash that is not known or too weak, or leaves out
    /// the certificate of its signer. Nobody has looked at its content yet.
    Unsupported(Option<&'a [u8]>),
}

/// One signer's SignedData.
pub(super) struct SignedData<'a> {
    pub certs: Vec<&'a [u8]>,
    pub crls: Vec<&'a [u8]>,
    pub ocsps: Vec<&'a [u8]>,
    pub content: Option<&'a [u8]>,
    pub index: usize,
    pub hash: Hash,
    pub digest: &'a [u8],
    pub signature: &'a [u8],
    /// The first signature timestamp, which nothing has checked yet.
    pub timestamp: Option<&'a [u8]>,
    pub bound: Bound,
    attrs: &'a [u8],
    algorithm: &'a [u8],
}

impl<'a> SignedData<'a> {
    pub fn signer(&self) -> &'a [u8] {
        self.certs[self.index]
    }
    /// Checks the signature over the signed attributes, not what they say about the content.
    pub fn verify(&self) -> Option<bool> {
        let cert = Cert::parse(self.signer())?;
        cert.key.check(
            self.algorithm,
            self.hash,
            &der(49, self.attrs),
            self.signature,
        )
    }

    pub fn parse(raw: &'a [u8], kind: &[u8]) -> Result<Self, ParseError<'a>> {
        Self::read(raw, kind)
            .ok_or(ParseError::Malformed)?
            .map_err(ParseError::Unsupported)
    }

    /// `None` if it is malformed, and the content alone if it is only not supported. For that it
    /// has to be read to its end all the same.
    fn read(raw: &'a [u8], kind: &[u8]) -> Option<Result<Self, Option<&'a [u8]>>> {
        let mut outer = Reader(raw).only(48)?;
        if outer.take(6)?.0 != SIGNED {
            return None;
        }
        let mut sd = outer.only(160)?.only(48)?;
        let mut known = matches!(sd.integer()?, [1 | 3 | 4 | 5]);
        let mut algorithms = sd.take(49)?;
        let mut hashes = Vec::new();
        while !algorithms.0.is_empty() {
            if hashes.len() >= 8 {
                return None;
            }
            hashes.push(algorithms.algorithm()?);
        }
        let mut encapsulated = sd.take(48)?;
        if encapsulated.take(6)?.0 != kind {
            return None;
        }
        let content = match encapsulated.maybe(160)? {
            Some(content) => Some(content.only(4)?.0),
            None => None,
        };
        encapsulated.done()?;
        let mut bag = sd.maybe(160)?.unwrap_or(Reader(&[]));
        let mut lists = sd.maybe(161)?.unwrap_or(Reader(&[]));
        let mut signer = sd.only(49)?.only(48)?;
        known &= matches!(signer.integer()?, [1 | 3]);
        let sid = signer.any()?;
        let mut index = None;
        let mut certs = Vec::new();
        while !bag.0.is_empty() {
            if certs.len() >= MAX_CERTS {
                return None;
            }
            let item = bag.any()?;
            if item[0] != 48 {
                // An attribute certificate names nobody who could have signed.
                continue;
            }
            if Cert::parse(item).is_some_and(|c| c.is(sid)) && index.replace(certs.len()).is_some()
            {
                return None;
            }
            certs.push(item);
        }
        // A timestamp may leave its certificate out if nobody asked for it.
        let own: &[u8] = match index {
            Some(i) => certs[i],
            None => &[],
        };
        let (mut crls, mut ocsps) = (Vec::new(), Vec::new());
        while !lists.0.is_empty() {
            if crls.len() + ocsps.len() >= MAX_EVIDENCE {
                return None;
            }
            let item = lists.any()?;
            if item[0] == 48 {
                crls.push(item);
            } else if item[0] == 161 {
                let mut other = Reader(item).only(161)?;
                let format = other.take(6)?.0;
                let info = other.any()?;
                other.done()?;
                if format == RI_OCSP {
                    Reader(info).only(48)?;
                    ocsps.push(info);
                }
            }
        }

        let digest_id = signer.algorithm()?;
        let hash = Hash::of(digest_id).filter(|h| *h != Hash::Sha1);
        if !hashes.contains(&digest_id) {
            return None;
        }
        let attrs = signer.take(160)?.0;
        let mut input = Reader(attrs);
        let (mut digest, mut said, mut bound) = (None, None, Bound::Missing);
        let mut previous = None;
        let mut seen: Vec<&[u8]> = Vec::new();
        while !input.0.is_empty() {
            let item = input.full(48)?;
            // DER sorts a SET. An unsorted one is not what was signed.
            if previous.is_some_and(|v| v >= item) {
                return None;
            }
            previous = Some(item);
            let mut attr = Reader(item).only(48)?;
            let id = attr.take(6)?.0;
            let set = attr.only(49)?;
            if seen.contains(&id) || seen.len() >= 64 {
                return None;
            }
            seen.push(id);
            match id {
                DIGEST => digest = Some(set.only(4)?.0),
                CONTENT => said = Some(set.only(6)?.0),
                ESS | ESS_V2 => {
                    // With both, both have to name the signer.
                    let named = names(set, id == ESS_V2, own)?;
                    known &= named.is_some();
                    bound = match (bound, named) {
                        (Bound::Differs, _) | (_, Some(false)) => Bound::Differs,
                        _ => Bound::Matches,
                    };
                }
                ARCHIVAL => archival(set, &mut crls, &mut ocsps)?,
                _ => {}
            }
        }
        let digest = digest?;
        if said? != kind || hash.is_some_and(|h| digest.len() != h.parts(&[]).as_ref().len()) {
            return None;
        }
        let algorithm = signer.algorithm()?;
        if hash.is_some_and(|hash| Hash::implied(algorithm).is_some_and(|h| h != hash)) {
            return None;
        }
        let signature = signer.take(4)?.0;
        let mut timestamp = None;
        if let Some(mut unsigned) = signer.maybe(161)? {
            while !unsigned.0.is_empty() {
                let mut attr = unsigned.take(48)?;
                let id = attr.take(6)?.0;
                let mut set = attr.only(49)?;
                match id {
                    TOKEN if timestamp.is_none() => {
                        timestamp = Some(set.full(48)?);
                        set.done()?;
                    }
                    ARCHIVAL => archival(set, &mut crls, &mut ocsps)?,
                    _ => {}
                }
            }
        }
        signer.done()?;
        let (Some(hash), Some(index), true) = (hash, index, known) else {
            return Some(Err(content));
        };
        Some(Ok(Self {
            certs,
            crls,
            ocsps,
            content,
            index,
            hash,
            digest,
            signature,
            timestamp,
            bound,
            attrs,
            algorithm,
        }))
    }
}

/// Reads a list that has at least one item, to its end.
fn some(mut list: Reader<'_>, item: impl Fn(&mut Reader<'_>) -> Option<()>) -> Option<()> {
    item(&mut list)?;
    while !list.0.is_empty() {
        item(&mut list)?;
    }
    Some(())
}

/// One GeneralName of RFC 5280.
pub(super) fn general_name(r: &mut Reader<'_>) -> Option<()> {
    let tag = r.peek()?;
    let mut name = r.take(tag)?;
    match tag {
        // An address, a domain or a link, all in ASCII.
        129 | 130 | 134 => name.0.is_ascii().then_some(()),
        // The address of a computer.
        135 => matches!(name.0.len(), 4 | 16).then_some(()),
        // An identifier.
        136 => (!name.0.is_empty()).then_some(()),
        // Any other kind: which one, and then the name.
        160 => {
            name.take(6)?;
            let mut value = name.only(160)?;
            value.any()?;
            value.done()
        }
        // X.400 and EDI, which nobody looks into.
        163 | 165 => {
            while !name.0.is_empty() {
                name.any()?;
            }
            Some(())
        }
        // The name of a holder: sets of attributes. It is a choice, so its tag comes on top.
        164 => {
            let mut parts = name.only(48)?;
            while !parts.0.is_empty() {
                some(parts.take(49)?, pair)?;
            }
            Some(())
        }
        _ => None,
    }
}

/// An identifier and one value.
fn pair(r: &mut Reader<'_>) -> Option<()> {
    let mut one = r.take(48)?;
    one.take(6)?;
    one.any()?;
    one.done()
}

/// One PolicyInformation: the policy and what qualifies it.
fn policy(r: &mut Reader<'_>) -> Option<()> {
    let mut one = r.take(48)?;
    one.take(6)?;
    if let Some(qualifiers) = one.maybe(48)? {
        some(qualifiers, pair)?;
    }
    one.done()
}

/// Whether the first ESSCertID is that of this certificate. All of them have to be readable.
/// `Some(None)` if one uses a hash that is not known or too weak.
fn names(set: Reader<'_>, v2: bool, cert: &[u8]) -> Option<Option<bool>> {
    let mut value = set.only(48)?;
    let mut ids = value.take(48)?;
    // The policies, which decide nothing here.
    if let Some(policies) = value.maybe(48)? {
        some(policies, policy)?;
    }
    value.done()?;
    let (mut first, mut known) = (None, true);
    while (known && first.is_none()) || !ids.0.is_empty() {
        let mut id = ids.take(48)?;
        let hash = if !v2 {
            Some(Hash::Sha1)
        } else if id.peek() == Some(48) {
            Hash::of(id.algorithm()?).filter(|h| *h != Hash::Sha1)
        } else {
            Some(Hash::Sha256)
        };
        let named = id.take(4)?.0;
        if let Some(mut issuer) = id.maybe(48)? {
            some(issuer.take(48)?, general_name)?;
            issuer.integer()?;
            issuer.done()?;
        }
        id.done()?;
        let Some(hash) = hash else {
            known = false;
            continue;
        };
        let own = hash.parts(&[cert]);
        if named.len() != own.as_ref().len() {
            return None;
        }
        first.get_or_insert(named == own.as_ref());
    }
    Some(first.filter(|_| known))
}

fn archival<'a>(
    set: Reader<'a>,
    crls: &mut Vec<&'a [u8]>,
    ocsps: &mut Vec<&'a [u8]>,
) -> Option<()> {
    let mut info = set.only(48)?;
    for (tag, out) in [(160, &mut *crls), (161, &mut *ocsps)] {
        if let Some(list) = info.maybe(tag)? {
            let mut list = list.only(48)?;
            while !list.0.is_empty() {
                if out.len() >= MAX_EVIDENCE {
                    return None;
                }
                out.push(list.full(48)?);
            }
        }
    }
    // Other kinds of evidence, which nobody uses.
    if let Some(list) = info.maybe(162)? {
        list.only(48)?;
    }
    info.done()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_nonminimal_truncated_or_trailing_der() {
        for raw in [&[48, 128][..], &[48, 129, 1, 0], &[48, 2, 0], &[48, 0, 0]] {
            assert!(Reader(raw).only(48).is_none());
        }
        for n in [0, 127, 128, 255, 256, 32768] {
            assert_eq!(Reader(&der(4, &vec![0; n])).only(4).unwrap().0.len(), n);
        }
    }

    #[test]
    fn dates_drop_fractions_and_refuse_anything_else() {
        let read = |tag, v: &str| date(&mut Reader(&der(tag, v.as_bytes())));
        assert_eq!(read(24, "20240601120000.25Z"), read(23, "240601120000Z"));
        for bad in ["20240601120000.Z", "20240601120000.2", "20240601120000+01"] {
            assert!(read(24, bad).is_none(), "{bad}");
        }
    }
}
