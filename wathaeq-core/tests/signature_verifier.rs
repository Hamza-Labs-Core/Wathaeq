// SPDX-License-Identifier: MPL-2.0
use wathaeq_core::{signature::*, Document, Limits};
use VerificationStatus::{Invalid, NotChecked, Valid};

const LIMITS: Limits = Limits::attachment();
const CATALOG: &str =
    "<< /Type /Catalog /Pages 2 0 R /AcroForm 5 0 R /Perms << /DocMDP 7 0 R >> >>";
const GAP: &str = "<3003020101000000>";
const RANGE: &str = "[0 0000000000 0000000000 0000000000]";
const STAMP: &str = "<< /Type /DocTimeStamp /SubFilter /ETSI.RFC3161 /Contents <3003020101000000> /ByteRange [0 0000000000 0000000000 0000000000] >>";

struct Passing;
impl EvidenceVerifier for Passing {
    fn verify(&self, s: SignedSlices<'_>) -> CryptoCheckOutcome {
        assert_eq!(s.cms_der, [0x30, 3, 2, 1, 1]);
        assert_eq!(s.before.len(), s.byte_range[1]);
        assert_eq!(s.after.len(), s.byte_range[3]);
        assert_eq!(sha256(&[s.before, s.after].concat()), s.range_digest);
        CryptoCheckOutcome {
            integrity: Valid,
            trust: Valid,
            trusted_time: Valid,
            revocation: Valid,
            profile: match (s.kind, s.dss) {
                (SignatureKind::DocTimeStamp, Some(_)) => PadesProfile::BLTA,
                (_, Some(_)) => PadesProfile::BLT,
                _ => PadesProfile::BB,
            },
            reason: None,
        }
    }
}

#[derive(Default)]
struct Pdf {
    bytes: Vec<u8>,
    last: usize,
    size: u32,
}

impl Pdf {
    fn append(&mut self, objects: &[(u32, &str)]) {
        let mut rows = String::new();
        let mut prev = String::new();
        if self.last == 0 {
            self.bytes.extend(b"%PDF-1.7\n");
            rows.push_str("0 1\n0000000000 65535 f \n");
        } else {
            prev = format!("/Prev {}", self.last);
        }
        let start = self.bytes.len();
        for &(id, body) in objects {
            self.size = self.size.max(id + 1);
            rows.push_str(&format!("{id} 1\n{:010} 00000 n \n", self.bytes.len()));
            self.bytes
                .extend(format!("{id} 0 obj\n{body}\nendobj\n").bytes());
        }
        self.last = self.bytes.len();
        self.bytes.extend(
            format!(
                "xref\n{rows}trailer\n<< /Root 1 0 R /Size {} {prev} >>\nstartxref\n{}\n%%EOF\n",
                self.size, self.last
            )
            .bytes(),
        );
        let tail = &self.bytes[start..];
        if let Some(i) = tail
            .windows(RANGE.len())
            .position(|s| s == RANGE.as_bytes())
        {
            let a = start
                + tail
                    .windows(GAP.len())
                    .position(|s| s == GAP.as_bytes())
                    .unwrap();
            let b = a + GAP.len();
            let c = self.bytes.len() - b;
            self.bytes[start + i..start + i + RANGE.len()]
                .copy_from_slice(format!("[0 {a:010} {b:010} {c:010}]").as_bytes());
        }
    }

    fn certified(lock: &str) -> Self {
        let mut pdf = Self::default();
        let sig = format!("<< /Type /Sig /SubFilter /ETSI.CAdES.detached /Contents {GAP} /ByteRange {RANGE} /Reference [<< /TransformMethod /DocMDP /TransformParams << /P 2 /V /1.2 >> >> {lock}] >>");
        pdf.append(&[
            (1,CATALOG),
            (2,"<< /Type /Pages /Count 1 /Kids [3 0 R] >>"),
            (3,"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] /Contents 4 0 R /Annots [6 0 R 8 0 R] >>"),
            (4,"<< /Length 3 >>\nstream\nq Q\nendstream"),
            (5,"<< /Fields [6 0 R 8 0 R 9 0 R] >>"),
            (6,"<< /FT /Sig /T (first) /Subtype /Widget /V 7 0 R /AP << /N 11 0 R >> >>"),
            (7,&sig),
            (8,"<< /FT /Sig /T (second) /Subtype /Widget >>"),
            (9,"<< /T (group) /Kids [10 0 R] >>"),
            (10,"<< /Parent 9 0 R /T (name) /FT /Tx >>"),
            (11,"<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Length 3 >>\nstream\nq Q\nendstream"),
        ]);
        pdf
    }

    fn approval(&mut self) {
        self.append(&[
            (8,"<< /FT /Sig /T (second) /Subtype /Widget /V 12 0 R >>"),
            (12,&format!("<< /Type /Sig /SubFilter /ETSI.CAdES.detached /Contents {GAP} /ByteRange {RANGE} >>")),
        ]);
    }

    fn extend_evidence(&mut self, shadow: bool) {
        let mut changes = vec![
            (1,"<< /Type /Catalog /Pages 2 0 R /AcroForm 5 0 R /Perms << /DocMDP 7 0 R >> /DSS 12 0 R >>"),
            (12,"<< /Certs [13 0 R 14 0 R] /OCSPs [13 0 R 13 0 R] /CRLs [14 0 R] /VRI << >> >>"),
            (13,"<< /Length 5 >>\nstream\n0\x03\x02\x01\x01\nendstream"),
            (14,"<< /Length 5 >>\nstream\n0\x03\x02\x01\x01\nendstream"),
            (15,STAMP),
        ];
        if shadow {
            changes.push((4, "<< /Length 1 >>\nstream\nQ\nendstream"));
        }
        self.append(&changes);
    }
}

fn assert_shadow(pdf: &Pdf) {
    let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    let first = &report.signatures[0];
    assert_eq!(first.crypto_integrity, Valid);
    assert!(matches!(
        first.later_changes,
        ChangeClassification::DisallowedModification(_)
    ));
    assert!(!first.is_fully_verified());
    assert!(matches!(report.overall, Invalid(_)));
}

#[test]
fn earlier_approval_can_verify_without_covering_the_file() {
    let mut pdf = Pdf::certified("");
    pdf.approval();
    let report = inspect_signatures(&pdf.bytes, LIMITS).unwrap();
    assert_eq!(report.overall, NotChecked);
    assert_eq!(report.signatures.len(), 2);
    for (i, s) in report.signatures.iter().enumerate() {
        assert_eq!(s.revision_index, i);
        assert_eq!(s.covers_whole_document, i == 1);
        assert_eq!(s.structural_integrity, Valid);
        assert_eq!(s.crypto_integrity, NotChecked);
        assert!(!s.is_fully_verified());
    }
    let doc = Document::open(pdf.bytes.clone(), LIMITS).unwrap();
    let summaries = &doc.security_report().signatures;
    assert_eq!(summaries.len(), 2);
    assert!(summaries.iter().all(|s| !s.verified));
    assert_eq!(
        summaries.iter().filter(|s| s.covers_whole_document).count(),
        1
    );
    let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    assert_eq!(report.signatures[0].kind, SignatureKind::Certification);
    assert_eq!(report.signatures[1].field_name.as_deref(), Some("second"));
    assert_eq!(
        report.signatures[0].later_changes,
        ChangeClassification::AllowedFormOrSignature
    );
    assert!(report
        .signatures
        .iter()
        .all(RevisionSignatureReport::is_fully_verified));
    assert_eq!(report.overall, Valid);
}

#[test]
fn invalid_gap_never_reaches_backend() {
    for mutate in [
        "<3003020101000001>",
        "<3080020101000000>",
        "<30030201010000 0>",
    ] {
        let mut pdf = Pdf::certified("");
        let pos = pdf
            .bytes
            .windows(GAP.len())
            .position(|s| s == GAP.as_bytes())
            .unwrap();
        pdf.bytes[pos..pos + GAP.len()].copy_from_slice(mutate.as_bytes());
        let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
        assert!(matches!(
            report.signatures[0].structural_integrity,
            Invalid(_)
        ));
        assert_eq!(report.signatures[0].crypto_integrity, NotChecked);
        assert!(matches!(report.overall, Invalid(_)));
    }
}

#[test]
fn shadow_updates_and_removed_fields_cannot_hide_the_first_signature() {
    for change in [
        (4, "<< /Length 1 >>\nstream\nQ\nendstream"),
        (11, "<< /Length 1 >>\nstream\nQ\nendstream"),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /AA << /O << /S /JavaScript >> >> >>",
        ),
        (5, "<< /Fields [8 0 R 9 0 R] >>"),
        (1, "<< /Type /Catalog /Pages 2 0 R /Outlines << >> >>"),
    ] {
        let mut pdf = Pdf::certified("");
        pdf.append(&[change]);
        assert_shadow(&pdf);
    }
}

#[test]
fn isolated_evidence_and_timestamp_are_independent_of_earlier_coverage() {
    let mut pdf = Pdf::certified("");
    pdf.extend_evidence(false);
    let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    assert_eq!(report.overall, Valid);
    let dss = report.dss.as_ref().unwrap();
    assert_eq!(
        (dss.certs.len(), dss.ocsps.len(), dss.crls.len()),
        (1, 1, 1)
    );
    assert_eq!(
        report.signatures[0].later_changes,
        ChangeClassification::AllowedDssOrTimestamp
    );
    assert_eq!(report.signatures[0].profile, PadesProfile::BLT);
    assert_eq!(report.signatures[1].kind, SignatureKind::DocTimeStamp);
    assert_eq!(report.signatures[1].field_name, None);
    assert_eq!(report.signatures[1].profile, PadesProfile::BLTA);
    assert!(report.signatures[1].covers_whole_document);
    let mut shadow = Pdf::certified("");
    shadow.extend_evidence(true);
    assert_shadow(&shadow);
}

#[test]
fn field_locks_apply_to_descendants_across_revisions() {
    for (action, allowed) in [
        ("/All", false),
        ("/Exclude /Fields [(second)]", false),
        ("/Include /Fields [(group)]", false),
        ("/Exclude /Fields [(group)]", true),
    ] {
        let mut pdf = Pdf::certified(&format!("<< /TransformMethod /FieldMDP /Data 1 0 R /TransformParams << /V /1.2 /Action {action} >> >>"));
        pdf.extend_evidence(false);
        pdf.append(&[(10, "<< /Parent 9 0 R /T (name) /FT /Tx /V (filled) >>")]);
        if allowed {
            assert_eq!(
                verify_signatures(&pdf.bytes, LIMITS, &Passing)
                    .unwrap()
                    .overall,
                Valid
            );
        } else {
            assert_shadow(&pdf);
        }
    }
}

#[test]
fn object_and_stream_limits_fail_closed() {
    let mut pdf = Pdf::certified("");
    pdf.extend_evidence(false);
    for limits in [
        Limits {
            max_objects: 10,
            ..LIMITS
        },
        Limits {
            max_stream_bytes: 4,
            ..LIMITS
        },
        Limits {
            max_total_decompressed_bytes: 8,
            ..LIMITS
        },
    ] {
        assert!(verify_signatures(&pdf.bytes, limits, &Passing).is_err());
    }
}

#[test]
fn s08_01_writer_approvals_keep_both_signed_digests() {
    use wathaeq_core::Rect;
    let mut pdf = Pdf::default();
    pdf.append(&[
        (1, "<< /Type /Catalog /Pages 2 0 R >>"),
        (2, "<< /Type /Pages /Count 1 /Kids [3 0 R] >>"),
        (3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] >>"),
    ]);
    let slot = |n: usize| FieldSlot {
        name: format!("step{n}.sig"),
        page: 0,
        rect: Rect {
            x: 20.,
            y: 20. + 80. * n as f32,
            w: 120.,
            h: 60.,
        },
    };
    let mut digests = Vec::new();
    for i in 0..2 {
        let base = VerifiedBase::new(pdf.bytes, LIMITS).unwrap();
        let mut plan = FieldPlan::new(slot(i), "20261217100000Z");
        if i == 0 {
            plan.certify = true;
            plan.reserve.push(slot(1));
        }
        let prepared = prepare(&base, &plan, HexCapacity::KiB32).unwrap();
        digests.push(prepared.range_digest());
        pdf.bytes = embed(prepared, &[0x30, 3, 2, 1, 1]).unwrap().bytes;
    }
    let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    assert_eq!(report.overall, Valid);
    assert_eq!(report.signatures.len(), 2);
    for (i, s) in report.signatures.iter().enumerate() {
        assert_eq!(s.range_digest, digests[i]);
        assert_eq!(s.revision_index, i + 1);
        assert_eq!(s.covers_whole_document, i == 1);
    }
}

#[test]
fn renewal_retains_original_dss_and_detects_later_removal() {
    let mut pdf = Pdf::certified("");
    pdf.extend_evidence(false);
    pdf.append(&[
        (
            12,
            "<< /Certs [13 0 R 16 0 R] /OCSPs [13 0 R] /CRLs [14 0 R] >>",
        ),
        (16, "<< /Length 5 >>\nstream\n0\x03\x02\x01\x02\nendstream"),
        (17, STAMP),
    ]);
    let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    assert_eq!(report.overall, Valid);
    assert_eq!(report.dss_history.len(), 2);
    assert_eq!(report.dss_history[0].1.certs.len(), 1);
    assert_eq!(report.dss_history[1].1.certs.len(), 2);
    assert_eq!(report.signatures.len(), 3);
    assert!(!report.signatures[1].covers_whole_document);
    pdf.append(&[(12, "<< /Certs [13 0 R] /OCSPs [13 0 R] /CRLs [14 0 R] >>")]);
    assert_shadow(&pdf);
}

#[test]
fn byte_range_must_match_the_literal_token_and_signed_revision() {
    for replacement in [
        "[1 0000000001 0000000002 0000000001]",
        "[0 0000000001 0000000002 0000000001]",
        "[0 0000000001 0000000002 00000001 0]",
        "[0 0000000001 0000000002 00000001.0]",
    ] {
        let mut pdf = Pdf::certified("");
        let key = b"/ByteRange ";
        let i = pdf.bytes.windows(key.len()).position(|s| s == key).unwrap() + key.len();
        pdf.bytes[i..i + RANGE.len()].copy_from_slice(replacement.as_bytes());
        let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
        assert!(matches!(
            report.signatures[0].structural_integrity,
            Invalid(_)
        ));
        assert_eq!(report.signatures[0].crypto_integrity, NotChecked);
    }
}

#[test]
fn unresolved_checks_and_unknown_transforms_never_grant_trust() {
    struct Unresolved(VerificationStatus);
    impl EvidenceVerifier for Unresolved {
        fn verify(&self, s: SignedSlices<'_>) -> CryptoCheckOutcome {
            CryptoCheckOutcome {
                revocation: self.0.clone(),
                ..Passing.verify(s)
            }
        }
    }
    let pdf = Pdf::certified("");
    for status in [
        NotChecked,
        VerificationStatus::Indeterminate("stale".into()),
        VerificationStatus::Unsupported("algorithm".into()),
        Invalid("revoked".into()),
    ] {
        let report = verify_signatures(&pdf.bytes, LIMITS, &Unresolved(status.clone())).unwrap();
        assert!(!report.signatures[0].is_fully_verified());
        assert_eq!(report.overall, status);
    }
    let pdf = Pdf::certified("<< /TransformMethod /Unknown /TransformParams << >> >>");
    let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    assert!(matches!(
        report.signatures[0].later_changes,
        ChangeClassification::Unverifiable(_)
    ));
    assert!(!report.signatures[0].is_fully_verified());
    assert!(matches!(
        report.overall,
        VerificationStatus::Indeterminate(_)
    ));
}

#[test]
fn compressed_dss_is_bounded_by_decoded_size() {
    let mut pdf = Pdf::certified("");
    let payload = [0x30, 3, 2, 1, 1];
    let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&payload, 6);
    let placeholder = "Z".repeat(compressed.len());
    let stream = format!(
        "<< /Filter /FlateDecode /Length {} >>\nstream\n{placeholder}\nendstream",
        compressed.len()
    );
    pdf.append(&[
        (1,"<< /Type /Catalog /Pages 2 0 R /AcroForm 5 0 R /Perms << /DocMDP 7 0 R >> /DSS << /Certs [12 0 R] >> >>"),
        (12,&stream),
    ]);
    let pos = pdf
        .bytes
        .windows(compressed.len())
        .position(|s| s == placeholder.as_bytes())
        .unwrap();
    pdf.bytes[pos..pos + compressed.len()].copy_from_slice(&compressed);
    let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    assert_eq!(report.overall, Valid);
    assert_eq!(report.dss.unwrap().certs, vec![payload.to_vec()]);
    let limits = Limits {
        max_stream_bytes: 4,
        ..LIMITS
    };
    assert!(verify_signatures(&pdf.bytes, limits, &Passing).is_err());
}
