// SPDX-License-Identifier: MPL-2.0
//! Signing with a certificate in a file, and a short report on signatures in words.
//! There is no network and no system trust.
use super::cms::{
    alg, der, oid, seq, SignedData, CONTENT, DATA, DIGEST, EC_SHA256, ESS_V2, RSA, SHA256, SIGNED,
};
use super::trust::{Cert, Purpose};
use super::*;
use crate::{Limits, SignatureSlot};
use chrono::Utc;
use ring::{digest, rand::SystemRandom, signature as sig};
use rustls_pki_types::{pem::PemObject, CertificateDer, PrivatePkcs8KeyDer};
use std::{io::Read, path::Path};
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, String>;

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
pub(super) fn bundle(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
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

/// Where a signature goes.
pub enum SignatureTarget<'a> {
    /// A field that the document has, as [Document::signature_slots](crate::Document) gave it.
    Slot(&'a SignatureSlot),
    /// A new field, which only a document without signatures can get.
    New(FieldSlot),
}

/// One signature with a certificate.
pub struct SignRequest<'a> {
    pub target: SignatureTarget<'a>,
    pub statement: SignatureStatement<'a>,
    pub appearance: Appearance,
}

/// Sign in a new field at the top of the first page.
pub fn sign(
    pdf: Vec<u8>,
    cert: &Path,
    private: &Path,
    reason: &str,
    location: &str,
    visible: bool,
) -> Result<Vec<u8>> {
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
    let mut appearance = Appearance::default();
    if visible {
        appearance.text = "Digitally signed".into();
    }
    sign_with(
        pdf,
        cert,
        private,
        SignRequest {
            target: SignatureTarget::New(slot),
            statement: SignatureStatement {
                reason,
                location,
                ..SignatureStatement::default()
            },
            appearance,
        },
    )
}

/// Add a CAdES signature (PAdES-B-B) and return the new file, after reading it back.
///
/// The signing time is that of this computer, in /M. Nobody proves it, so this never claims
/// more than the baseline level.
#[tracing::instrument(skip_all)]
pub fn sign_with(
    pdf: Vec<u8>,
    cert: &Path,
    private: &Path,
    request: SignRequest<'_>,
) -> Result<Vec<u8>> {
    let chain = bundle(cert)?;
    let bad="Cannot sign. Check certificate dates, usage and matching RSA or P-256 PKCS#8 PEM. / تعذر التوقيع. تحقق من صلاحية الشهادة ومطابقة المفتاح.";
    let info = Cert::parse(&chain[0]).ok_or(bad)?;
    let now = Utc::now();
    if !info.active(now.naive_utc()) || !Purpose::Sign.suits(&info) {
        return Err(bad.into());
    }
    let base = VerifiedBase::new(pdf, Limits::standalone()).map_err(|e| e.to_string())?;
    let time = now.format("%Y%m%d%H%M%SZ").to_string();
    let (name, existing) = match &request.target {
        SignatureTarget::Slot(slot) => (slot.name.clone(), true),
        SignatureTarget::New(slot) => (slot.name.clone(), false),
    };
    let p = match request.target {
        SignatureTarget::Slot(slot) => prepare_slot(
            &base,
            slot,
            &time,
            request.appearance,
            request.statement,
            HexCapacity::KiB64,
        ),
        SignatureTarget::New(slot) => {
            let mut plan = FieldPlan::new(slot, &time);
            plan.appearance = request.appearance;
            prepare::prepare_stated(&base, &plan, HexCapacity::KiB64, request.statement, false)
        }
    }
    .map_err(|e| e.to_string())?;

    // CAdES names the certificate inside what is signed, so that nobody can swap it. DER sorts
    // the attributes by their bytes.
    let leaf = digest::digest(&digest::SHA256, &chain[0]);
    let ess = seq(&[seq(&[seq(&[der(4, leaf.as_ref())])])]);
    let mut attrs = [
        seq(&[oid(CONTENT), der(49, &oid(DATA))]),
        seq(&[oid(DIGEST), der(49, &der(4, &p.range_digest()))]),
        seq(&[oid(ESS_V2), der(49, &ess)]),
    ];
    attrs.sort_unstable();
    let attrs = attrs.concat();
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
            seq(&[oid(EC_SHA256)]),
            pair.sign(&rng, &msg).map_err(|_| bad)?.as_ref().to_vec(),
        )
    };
    let version = der(2, &[1]);
    let signer = seq(&[
        version.clone(),
        info.sid(),
        alg(SHA256),
        der(160, &attrs),
        algorithm,
        der(4, &value),
    ]);
    let mut certs: Vec<&[u8]> = chain.iter().map(|c| c.as_ref()).collect();
    certs.sort_unstable();
    certs.dedup();
    let signed = seq(&[
        version,
        der(49, &alg(SHA256)),
        seq(&[oid(DATA)]),
        der(160, &certs.concat()),
        der(49, &signer),
    ]);
    let cms = seq(&[oid(SIGNED), der(160, &signed)]);
    let made = SignedData::parse(&cms, DATA).ok();
    if made.and_then(|c| c.verify()) != Some(true) {
        return Err(bad.into());
    }
    let out = embed(p, &cms).map(|v| v.bytes).map_err(|e| e.to_string())?;
    if !reads_back(&out, &name)? {
        return Err(bad.into());
    }
    tracing::info!(existing, bytes = out.len(), "document signed");
    Ok(out)
}

/// Whether the finished file verifies as it should, and all that was signed before still does.
fn reads_back(pdf: &[u8], field: &str) -> Result<bool> {
    let report = verify_offline(pdf, None)?.document;
    let sound = report.signatures.iter().all(|s| {
        s.structural_integrity == VerificationStatus::Valid
            && !matches!(
                s.later_changes,
                ChangeClassification::DisallowedModification(_)
                    | ChangeClassification::Unverifiable(_)
            )
    });
    Ok(sound
        && report.signatures.last().is_some_and(|s| {
            s.field_name.as_deref() == Some(field)
                && s.covers_whole_document
                && s.crypto_integrity == VerificationStatus::Valid
                && s.profile == PadesProfile::BB
        }))
}

/// Check all signatures and describe them in words, without any network.
#[tracing::instrument(skip_all)]
pub fn check(pdf: &[u8], ca: Option<&Path>, ar: bool) -> Result<String> {
    let a = usize::from(ar);
    let verifier = OfflineVerifier::new(ca)?;
    let report = verifier.check(pdf).map_err(|_| {
        [
            "Cannot establish PDF revision history",
            "تعذر تحديد سجل نسخ المستند",
        ][a]
    })?;
    if report.document.signatures.is_empty() {
        return Ok(["No signatures", "لا توجد توقيعات"][a].into());
    }
    let mut lines = vec![[
        "Offline check. Only roots that you choose are trusted, and revocation is known only from what the file carries.",
        "فحص محلي. لا يوثق إلا بالجذور التي تختارها، ولا يُعرف الإلغاء إلا مما يحمله الملف.",
    ][a]
        .to_owned()];
    for (s, d) in report.document.signatures.iter().zip(&report.details) {
        lines.push(format!("#{} {}", s.revision_index + 1, describe(s, d, a)));
    }
    Ok(lines.join("\n\n"))
}

fn describe(s: &RevisionSignatureReport, d: &SignatureDetails, a: usize) -> String {
    use VerificationStatus::*;
    let coverage = if s.structural_integrity != Valid {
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
    let mut lines = vec![coverage.to_owned()];
    if matches!(
        s.later_changes,
        ChangeClassification::DisallowedModification(_)
    ) {
        lines.push(
            [
                "Changed after signing in a way that is not permitted",
                "عُدّل بعد التوقيع تعديلًا غير مسموح",
            ][a]
                .into(),
        );
    }
    let integrity = match &s.crypto_integrity {
        Valid => ["Digest and signature passed", "تطابقت البصمة والتوقيع"][a],
        Invalid(why) if why == "Digest mismatch" => ["Digest mismatch", "البصمة غير مطابقة"][a],
        Invalid(why) if why == "Timestamp imprint mismatch" => {
            ["Timestamp digest mismatch", "بصمة الختم الزمني غير مطابقة"][a]
        }
        Invalid(_) => ["Signature failed", "فشل التوقيع"][a],
        Unsupported(why) if why == "Legacy SHA-1" => {
            lines.push(
                [
                    "Weak legacy SHA-1, not verified",
                    "خوارزمية SHA-1 ضعيفة وقديمة، لم تُفحص",
                ][a]
                    .into(),
            );
            return lines.join("\n");
        }
        _ => {
            lines.push(
                [
                    "Unsupported or malformed signature. Integrity and trust not established.",
                    "توقيع غير مدعوم أو تالف. لم تثبت السلامة أو الثقة.",
                ][a]
                    .into(),
            );
            return lines.join("\n");
        }
    };
    lines.push(integrity.into());
    let trust = match s.trust_policy {
        TrustPolicy::Current => &s.current_trust,
        _ => &s.historical_trust,
    };
    lines.push(
        if *trust == Valid {
            ["Trusted local chain", "سلسلة موثوقة محليًا"][a]
        } else if d.self_issued {
            ["Self-issued, untrusted", "ذاتية الإصدار، غير موثوقة"][a]
        } else {
            [
                "Unknown issuer or chain/usage failed",
                "مُصدر مجهول أو فشل فحص السلسلة أو الاستخدام",
            ][a]
        }
        .into(),
    );
    if let Some(leaf) = d.chain.last() {
        let labels = [
            ["Subject", "Issuer", "Serial"],
            ["صاحب الشهادة", "المُصدر", "الرقم التسلسلي"],
        ][a];
        let dates = if d.active_now {
            ["Within date range", "ضمن فترة الصلاحية"][a]
        } else {
            ["Expired or not yet active", "منتهية أو لم تبدأ صلاحيتها"][a]
        };
        lines.push(format!("{} {}", labels[0], leaf.subject));
        lines.push(format!("{} {}", labels[1], leaf.issuer));
        lines.push(format!("{} {}", labels[2], leaf.serial_hex));
        lines.push(format!(
            "{dates} (UTC {} – {})",
            leaf.not_before_utc, leaf.not_after_utc
        ));
    }
    lines.push(match (&s.trusted_time, &d.trusted_time_utc) {
        (Valid, Some(time)) => format!("{} {time} UTC", ["Proven time", "وقت مثبت"][a]),
        (NotChecked, _) => ["No trusted timestamp", "لا يوجد ختم زمني موثوق"][a].into(),
        _ => [
            "The timestamp does not prove a time",
            "الختم الزمني لا يثبت وقتًا",
        ][a]
            .into(),
    });
    lines.push(
        match s.revocation {
            Valid => ["Not revoked", "الشهادة غير ملغاة"],
            Invalid(_) => ["Certificate revoked", "الشهادة ملغاة"],
            _ => ["Revocation unknown", "حالة الإلغاء غير معروفة"],
        }[a]
            .into(),
    );
    if let Some(level) = s.profile.label() {
        lines.push(level.into());
    }
    lines.join("\n")
}
