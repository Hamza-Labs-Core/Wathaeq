// SPDX-License-Identifier: MPL-2.0
//! Offline, single-signer detached CMS with SHA-256. No network or system trust.
use super::*;
use crate::Limits;
use chrono::{NaiveDateTime, Utc};
use ring::{rand::SystemRandom, signature as sig};
use rustls_pki_types::{pem::PemObject, CertificateDer, PrivatePkcs8KeyDer, UnixTime};
use std::{io::Read, path::Path};
use webpki::{EndEntityCert, KeyUsage};
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, String>;
const DATA: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 7, 1];
const SIGNED: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 7, 2];
const CONTENT: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 3];
const DIGEST: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 9, 4];
const SHA: &[u8] = &[96, 134, 72, 1, 101, 3, 4, 2, 1];
const RSA: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 1, 1];
const RSA_SHA: &[u8] = &[42, 134, 72, 134, 247, 13, 1, 1, 11];
const EC: &[u8] = &[42, 134, 72, 206, 61, 4, 3, 2];

fn der(tag: u8, body: &[u8]) -> Vec<u8> {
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
fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
    der(48, &parts.concat())
}
fn oid(v: &[u8]) -> Vec<u8> {
    der(6, v)
}
fn alg(v: &[u8]) -> Vec<u8> {
    seq(&[oid(v), der(5, &[])])
}

#[derive(Clone, Copy)]
struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, tag: u8) -> Option<Self> {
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
    fn full(&mut self, tag: u8) -> Option<&'a [u8]> {
        let old = self.0;
        self.take(tag)?;
        Some(&old[..old.len() - self.0.len()])
    }
    fn done(self) -> Option<()> {
        self.0.is_empty().then_some(())
    }
    fn only(mut self, tag: u8) -> Option<Self> {
        let v = self.take(tag)?;
        self.done()?;
        Some(v)
    }
    fn algorithm(&mut self) -> Option<&'a [u8]> {
        let mut a = self.take(48)?;
        let id = a.take(6)?.0;
        if !a.0.is_empty() && (id == EC || !a.take(5)?.0.is_empty()) {
            return None;
        }
        a.done()?;
        Some(id)
    }
}

/// CMS KeyTransRecipientInfo normally identifies the recipient by issuer and serial.
pub(crate) fn recipient_id(der: &[u8]) -> Option<String> {
    let mut outer = Reader(der).only(48)?;
    outer.take(6)?;
    let mut envelope = outer.take(160)?.only(48)?;
    envelope.take(2)?;
    let mut transport = envelope.take(49)?.take(48)?;
    transport.take(2)?;
    let mut id = transport.take(48)?;
    let issuer = name(id.full(48)?)?;
    let serial = id.take(2)?.0;
    if serial.len() > 32 {
        return None;
    }
    let number: String = serial.iter().map(|b| format!("{b:02X}")).collect();
    Some(format!("{issuer} / {number}"))
}

fn date(r: &mut Reader<'_>) -> Option<NaiveDateTime> {
    let raw = if r.0.first() == Some(&23) {
        let v = std::str::from_utf8(r.take(23)?.0).ok()?;
        format!(
            "{}{v}",
            if v.get(..2)?.parse::<u8>().ok()? < 50 {
                "20"
            } else {
                "19"
            }
        )
    } else {
        std::str::from_utf8(r.take(24)?.0).ok()?.to_owned()
    };
    NaiveDateTime::parse_from_str(&raw, "%Y%m%d%H%M%SZ").ok()
}
fn name(raw: &[u8]) -> Option<String> {
    let mut dn = Reader(raw).only(48)?;
    let mut parts = Vec::new();
    while !dn.0.is_empty() {
        let mut set = dn.take(49)?;
        while !set.0.is_empty() {
            let mut pair = set.take(48)?;
            let label = match pair.take(6)?.0 {
                [85, 4, 3] => "CN",
                [85, 4, 10] => "O",
                [85, 4, 6] => "C",
                [85, 4, 11] => "OU",
                _ => continue,
            };
            let tag = *pair.0.first()?;
            let val = pair.take(tag)?.0;
            let safe: String = String::from_utf8_lossy(val)
                .chars()
                .filter(|c| c.is_alphanumeric() || " .-@_".contains(*c))
                .take(100)
                .collect();
            parts.push(format!("{label}={safe}"));
            if parts.len() >= 10 {
                return Some(parts.join(", "));
            }
        }
    }
    Some(if parts.is_empty() {
        "—".into()
    } else {
        parts.join(", ")
    })
}

struct Info<'a> {
    issuer: &'a [u8],
    subject: &'a [u8],
    serial: &'a [u8],
    start: NaiveDateTime,
    end: NaiveDateTime,
    usage: bool,
    ca: bool,
}
impl<'a> Info<'a> {
    fn parse(raw: &'a [u8]) -> Option<Self> {
        let mut t = Reader(raw).only(48)?.take(48)?;
        if t.0.first() == Some(&160) {
            t.take(160)?;
        }
        let serial = t.take(2)?.0;
        t.take(48)?;
        let issuer = t.full(48)?;
        let mut dates = t.take(48)?;
        let start = date(&mut dates)?;
        let end = date(&mut dates)?;
        dates.done()?;
        let subject = t.full(48)?;
        t.take(48)?;
        let mut usage = true;
        let mut ca = false;
        let mut can_issue = true;
        while !t.0.is_empty() {
            let mut ext = t.take(163)?.only(48)?;
            while !ext.0.is_empty() {
                let mut e = ext.take(48)?;
                let id = e.take(6)?.0;
                if e.0.first() == Some(&1) {
                    e.take(1)?;
                }
                let value = e.only(4)?;
                match id {
                    [85, 29, 15] => {
                        let flags = *value.only(3)?.0.get(1)?;
                        usage &= flags & 0xc0 != 0;
                        can_issue &= flags & 4 != 0;
                    }
                    [85, 29, 19] => ca = value.only(48)?.0.starts_with(&[1, 1, 255]),
                    _ => {}
                }
            }
        }
        Some(Self {
            issuer,
            subject,
            serial,
            start,
            end,
            usage,
            ca: ca && can_issue,
        })
    }
    fn current(&self) -> bool {
        (self.start..=self.end).contains(&Utc::now().naive_utc())
    }
    fn sid(&self) -> Vec<u8> {
        seq(&[self.issuer.to_vec(), der(2, self.serial)])
    }
}

fn read(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let mut v = Zeroizing::new(Vec::new());
    std::fs::File::open(path)
        .and_then(|f| f.take(1048577).read_to_end(&mut v))
        .map_err(|_| "Cannot read PEM / تعذرت قراءة الملف")?;
    if v.len() > 1048576 {
        return Err("PEM > 1 MiB".into());
    }
    Ok(v)
}
fn bundle(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let bytes = read(path)?;
    let certs = CertificateDer::pem_slice_iter(&bytes)
        .take(65)
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| "Invalid PEM / ملف شهادة تالف")?;
    if !(1..=64).contains(&certs.len()) {
        return Err("Expected 1–64 PEM certificates / يلزم من ١ إلى ٦٤ شهادة".into());
    }
    Ok(certs)
}

#[tracing::instrument(skip_all)]
pub fn sign(
    pdf: Vec<u8>,
    cert: &Path,
    private: &Path,
    reason: &str,
    location: &str,
    visible: bool,
) -> Result<Vec<u8>> {
    let chain = bundle(cert)?;
    let bad="Cannot sign. Check certificate dates, usage and matching RSA or P-256 PKCS#8 PEM. / تعذر التوقيع. تحقق من صلاحية الشهادة ومطابقة المفتاح.";
    let info = Info::parse(&chain[0]).ok_or(bad)?;
    if !info.current() || !info.usage || info.ca {
        return Err(bad.into());
    }
    let base = VerifiedBase::new(pdf, Limits::standalone()).map_err(|e| e.to_string())?;
    let slot = FieldSlot {
        name: "CertificateSignature".into(),
        page: 0,
        rect: Rect {
            x: 8.,
            y: 8.,
            w: 120.,
            h: 36.,
        },
    };
    let mut plan = FieldPlan::new(slot, &Utc::now().format("%Y%m%d%H%M%SZ").to_string());
    if visible {
        plan.appearance.text = "Digitally signed".into();
    }
    let p = prepare::prepare_metadata(&base, &plan, HexCapacity::KiB64, Some((reason, location)))
        .map_err(|e| e.to_string())?;
    let attrs = [
        seq(&[oid(CONTENT), der(49, &oid(DATA))]),
        seq(&[oid(DIGEST), der(49, &der(4, &p.range_digest()))]),
    ]
    .concat();
    let msg = der(49, &attrs);
    let bytes = read(private)?;
    let pk = PrivatePkcs8KeyDer::from_pem_slice(&bytes).map_err(|_| bad)?;
    let rng = SystemRandom::new();
    let (algorithm, value) = if let Ok(pair) = sig::RsaKeyPair::from_pkcs8(pk.secret_pkcs8_der()) {
        let mut out = vec![0; pair.public().modulus_len()];
        pair.sign(&sig::RSA_PKCS1_SHA256, &rng, &msg, &mut out)
            .map_err(|_| bad)?;
        (alg(RSA), out)
    } else {
        let pair = sig::EcdsaKeyPair::from_pkcs8(
            &sig::ECDSA_P256_SHA256_ASN1_SIGNING,
            pk.secret_pkcs8_der(),
            &rng,
        )
        .map_err(|_| bad)?;
        (
            seq(&[oid(EC)]),
            pair.sign(&rng, &msg).map_err(|_| bad)?.as_ref().to_vec(),
        )
    };
    let version = der(2, &[1]);
    let signer = seq(&[
        version.clone(),
        info.sid(),
        alg(SHA),
        der(160, &attrs),
        algorithm,
        der(4, &value),
    ]);
    let mut certs: Vec<&[u8]> = chain.iter().map(|c| c.as_ref()).collect();
    certs.sort_unstable();
    let signed = seq(&[
        version,
        der(49, &alg(SHA)),
        seq(&[oid(DATA)]),
        der(160, &certs.concat()),
        der(49, &signer),
    ]);
    let cms = seq(&[oid(SIGNED), der(160, &signed)]);
    if !matches!(
        parse(&cms).and_then(|c| c.verify(&p.range_digest())),
        Some(true)
    ) {
        return Err(bad.into());
    }
    embed(p, &cms).map(|v| v.bytes).map_err(|e| e.to_string())
}

struct Cms<'a> {
    certs: Vec<CertificateDer<'a>>,
    index: usize,
    attrs: &'a [u8],
    digest: &'a [u8],
    algorithm: &'a [u8],
    signature: &'a [u8],
}
impl Cms<'_> {
    fn verify(&self, hash: &[u8]) -> Option<bool> {
        if self.digest != hash {
            return Some(false);
        }
        let cert = EndEntityCert::try_from(&self.certs[self.index]).ok()?;
        let msg = der(49, self.attrs);
        let result = match self.algorithm {
            RSA | RSA_SHA => cert.verify_signature(
                webpki::ring::RSA_PKCS1_2048_8192_SHA256,
                &msg,
                self.signature,
            ),
            EC => cert.verify_signature(webpki::ring::ECDSA_P256_SHA256, &msg, self.signature),
            _ => return None,
        };
        Some(result.is_ok())
    }
}
fn parse(raw: &[u8]) -> Option<Cms<'_>> {
    let mut outer = Reader(raw).only(48)?;
    if outer.take(6)?.0 != SIGNED {
        return None;
    }
    let mut sd = outer.only(160)?.only(48)?;
    let version = sd.take(2)?.0;
    let mut algorithms = sd.take(49)?;
    if version != [1] || algorithms.algorithm()? != SHA {
        return None;
    }
    algorithms.done()?;
    if sd.take(48)?.only(6)?.0 != DATA {
        return None;
    }
    let mut bag = sd.take(160)?;
    let mut signer = sd.only(49)?.only(48)?;
    if signer.take(2)?.0 != [1] {
        return None;
    }
    let sid = signer.full(48)?;
    let mut index = None;
    let mut certs = Vec::new();
    while !bag.0.is_empty() {
        if certs.len() >= 32 {
            return None;
        }
        let raw = bag.full(48)?;
        if Info::parse(raw)?.sid() == sid && index.replace(certs.len()).is_some() {
            return None;
        }
        certs.push(CertificateDer::from(raw));
    }
    if signer.algorithm()? != SHA {
        return None;
    }
    let attrs = signer.take(160)?.0;
    let mut input = Reader(attrs);
    let mut digest = None;
    let mut content = None;
    let mut previous = None;
    while !input.0.is_empty() {
        let item = input.full(48)?;
        if previous.is_some_and(|v| v >= item) {
            return None;
        }
        previous = Some(item);
        let mut attr = Reader(item).only(48)?;
        let id = attr.take(6)?.0;
        let set = attr.only(49)?;
        match id {
            DIGEST if digest.is_none() => digest = Some(set.only(4)?.0),
            CONTENT if content.is_none() => content = Some(set.only(6)?.0),
            CONTENT | DIGEST => return None,
            _ => {}
        }
    }
    if content? != DATA || digest?.len() != 32 {
        return None;
    }
    let algorithm = signer.algorithm()?;
    let signature = signer.take(4)?.0;
    if signer.0.first() == Some(&161) {
        signer.take(161)?;
    }
    signer.done()?;
    Some(Cms {
        certs,
        index: index?,
        attrs,
        digest: digest?,
        algorithm,
        signature,
    })
}

struct Offline {
    roots: Vec<CertificateDer<'static>>,
    ar: bool,
}
impl EvidenceVerifier for Offline {
    fn verify(&self, s: SignedSlices<'_>) -> CryptoCheckOutcome {
        use VerificationStatus::*;
        let a = usize::from(self.ar);
        let mut out = CryptoCheckOutcome {
            integrity: Unsupported("CMS".into()),
            current_trust: NotChecked,
            historical_trust: NotChecked,
            trust_policy: TrustPolicy::Current,
            trusted_time: NotChecked,
            revocation: NotChecked,
            profile: PadesProfile::Unknown,
            reason: None,
        };
        if s.kind == SignatureKind::DocTimeStamp {
            return out;
        }
        let Some(c) = parse(s.cms_der) else {
            return out;
        };
        let raw = &c.certs[c.index];
        let Some(info) = Info::parse(raw) else {
            return out;
        };
        let Some(passed) = c.verify(&s.range_digest) else {
            return out;
        };
        let integrity = if passed {
            out.integrity = Valid;
            ["Digest and signature passed", "تطابقت البصمة والتوقيع"][a]
        } else {
            out.integrity = Invalid("CMS".into());
            if c.digest != s.range_digest {
                ["Digest mismatch", "البصمة غير مطابقة"][a]
            } else {
                ["Signature failed", "فشل التوقيع"][a]
            }
        };
        let dates = if info.current() {
            ["Within date range", "ضمن فترة الصلاحية"][a]
        } else {
            ["Expired or not yet active", "منتهية أو لم تبدأ صلاحيتها"][a]
        };
        let anchors: Vec<_> = self
            .roots
            .iter()
            .filter(|r| Info::parse(r).is_some_and(|v| v.ca && v.current()))
            .filter_map(|r| webpki::anchor_from_trusted_cert(r).ok())
            .collect();
        let intermediates: Vec<_> = c
            .certs
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != c.index)
            .map(|(_, r)| r.clone())
            .collect();
        // id-kp-documentSigning (RFC 9336), when the leaf restricts extended usage.
        let trusted = info.usage
            && info.current()
            && EndEntityCert::try_from(raw).is_ok_and(|ee| {
                ee.verify_for_usage(
                    webpki::ALL_VERIFICATION_ALGS,
                    &anchors,
                    &intermediates,
                    UnixTime::now(),
                    KeyUsage::required_if_present(&[43, 6, 1, 5, 5, 7, 3, 36]),
                    None,
                    None,
                )
                .is_ok()
            });
        let chain = if trusted {
            out.current_trust = Valid;
            ["Trusted local chain", "سلسلة موثوقة محليًا"][a]
        } else {
            out.current_trust = Indeterminate("Untrusted".into());
            if info.subject == info.issuer {
                ["Self-issued, untrusted", "ذاتية الإصدار، غير موثوقة"][a]
            } else {
                [
                    "Unknown issuer or chain/usage failed",
                    "مُصدر مجهول أو فشل فحص السلسلة أو الاستخدام",
                ][a]
            }
        };
        let labels = [
            ["Subject", "Issuer", "Serial"],
            ["صاحب الشهادة", "المُصدر", "الرقم التسلسلي"],
        ][a];
        out.reason = Some(format!(
            "{integrity}\n{chain}\n{} {}\n{} {}\n{} {:02X?}\n{dates} (UTC {} – {})",
            labels[0],
            name(info.subject).unwrap_or_default(),
            labels[1],
            name(info.issuer).unwrap_or_default(),
            labels[2],
            info.serial,
            info.start,
            info.end
        ));
        out
    }
}

#[tracing::instrument(skip_all)]
pub fn check(pdf: &[u8], ca: Option<&Path>, ar: bool) -> Result<String> {
    let a = usize::from(ar);
    let roots = ca.map(bundle).transpose()?.unwrap_or_default();
    let report =
        verify_signatures(pdf, Limits::standalone(), &Offline { roots, ar }).map_err(|_| {
            [
                "Cannot establish PDF revision history",
                "تعذر تحديد سجل نسخ المستند",
            ][a]
        })?;
    if report.signatures.is_empty() {
        return Ok(["No signatures", "لا توجد توقيعات"][a].into());
    }
    let mut lines = vec![[
        "Offline at current time. Trusted signing time and revocation (OCSP/CRL) not checked.",
        "فحص محلي بالوقت الحالي. لم يُفحص وقت التوقيع الموثوق أو الإلغاء (OCSP/CRL).",
    ][a]
        .to_owned()];
    for s in report.signatures {
        let coverage = if s.structural_integrity != VerificationStatus::Valid {
            ["Malformed ByteRange or CMS", "نطاق بايتات أو توقيع تالف"][a]
        } else if s.covers_whole_document {
            [
                "ByteRange covers whole file",
                "نطاق البايتات يغطي الملف كله",
            ][a]
        } else {
            [
                "Earlier revision only, later bytes unsigned by this signature",
                "نسخة سابقة فقط، لا يشمل التوقيع البيانات اللاحقة",
            ][a]
        };
        let detail = s
            .reason
            .as_deref()
            .unwrap_or_else(|| match &s.crypto_integrity {
                VerificationStatus::Unsupported(v) if v == "Legacy SHA-1" => [
                    "Weak legacy SHA-1, not verified",
                    "خوارزمية SHA-1 ضعيفة وقديمة، لم تُفحص",
                ][a],
                _ => [
                    "Unsupported or malformed signature. Integrity and trust not established.",
                    "توقيع غير مدعوم أو تالف. لم تثبت السلامة أو الثقة.",
                ][a],
            });
        lines.push(format!("#{} {coverage}\n{detail}", s.revision_index + 1));
    }
    Ok(lines.join("\n\n"))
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
}
