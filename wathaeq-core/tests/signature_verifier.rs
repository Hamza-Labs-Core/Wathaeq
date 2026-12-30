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
            current_trust: Valid,
            historical_trust: Valid,
            trust_policy: TrustPolicy::Both,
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
        self.append_with_trailer(objects, "");
    }

    fn append_with_trailer(&mut self, objects: &[(u32, &str)], extra_trailer: &str) {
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
                "xref\n{rows}trailer\n<< /Root 1 0 R /Size {} {prev} {extra_trailer} >>\nstartxref\n{}\n%%EOF\n",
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
        Self::certified_with(lock, 2, &[])
    }

    fn certified_with(lock: &str, permission: u8, overrides: &[(u32, &str)]) -> Self {
        let mut pdf = Self::default();
        let sig = format!("<< /Type /Sig /SubFilter /ETSI.CAdES.detached /Contents {GAP} /ByteRange {RANGE} /Reference [<< /TransformMethod /DocMDP /TransformParams << /P {permission} /V /1.2 >> >> {lock}] >>");
        let mut objects = vec![
            (1,CATALOG),
            (2,"<< /Type /Pages /Count 1 /Kids [3 0 R] >>"),
            (3,"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] /Contents 4 0 R /Annots [6 0 R 8 0 R] >>"),
            (4,"<< /Length 3 >>\nstream\nq Q\nendstream"),
            (5,"<< /Fields [6 0 R 8 0 R 9 0 R] >>"),
            (6,"<< /FT /Sig /T (first) /Subtype /Widget /V 7 0 R /AP << /N 11 0 R >> >>"),
            (7,sig.as_str()),
            (8,"<< /FT /Sig /T (second) /Subtype /Widget >>"),
            (9,"<< /T (group) /Kids [10 0 R] >>"),
            (10,"<< /Parent 9 0 R /T (name) /FT /Tx >>"),
            (11,"<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Length 3 >>\nstream\nq Q\nendstream"),
        ];
        for &(id, value) in overrides {
            objects.retain(|&(number, _)| number != id);
            objects.push((id, value));
        }
        objects.sort_unstable_by_key(|&(id, _)| id);
        pdf.append(&objects);
        pdf
    }

    fn approval(&mut self) {
        let id = self.size;
        self.append(&[
            (8,&format!("<< /FT /Sig /T (second) /Subtype /Widget /V {id} 0 R >>")),
            (id,&format!("<< /Type /Sig /SubFilter /ETSI.CAdES.detached /Contents {GAP} /ByteRange {RANGE} >>")),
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
            "<< /Certs [13 0 R 14 0 R 16 0 R] /OCSPs [13 0 R 13 0 R] /CRLs [14 0 R] >>",
        ),
        (16, "<< /Length 5 >>\nstream\n0\x03\x02\x01\x02\nendstream"),
        (17, STAMP),
    ]);
    struct Renewal;
    impl EvidenceVerifier for Renewal {
        fn verify(&self, s: SignedSlices<'_>) -> CryptoCheckOutcome {
            assert_eq!(s.dss.unwrap().certs.len(), 2);
            assert_eq!(
                s.signed_dss.map(|d| d.certs.len()),
                [None, Some(1), Some(2)][s.revision_index]
            );
            Passing.verify(s)
        }
    }
    let report = verify_signatures(&pdf.bytes, LIMITS, &Renewal).unwrap();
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

#[test]
fn expired_today_can_be_trusted_at_a_proven_signing_time() {
    struct Expired(TrustPolicy, VerificationStatus);
    impl EvidenceVerifier for Expired {
        fn verify(&self, s: SignedSlices<'_>) -> CryptoCheckOutcome {
            CryptoCheckOutcome {
                current_trust: Invalid("expired".into()),
                historical_trust: Valid,
                trust_policy: self.0,
                trusted_time: self.1.clone(),
                ..Passing.verify(s)
            }
        }
    }
    let pdf = Pdf::certified("");
    for policy in [
        TrustPolicy::AtTrustedTime,
        TrustPolicy::Current,
        TrustPolicy::Both,
    ] {
        let report = verify_signatures(&pdf.bytes, LIMITS, &Expired(policy, Valid)).unwrap();
        let sig = &report.signatures[0];
        assert_eq!(sig.current_trust, Invalid("expired".into()));
        assert_eq!(sig.historical_trust, Valid);
        assert_eq!(sig.trusted_time, Valid);
        assert_eq!(
            sig.is_fully_verified(),
            policy == TrustPolicy::AtTrustedTime
        );
        assert_eq!(
            report.overall,
            if policy == TrustPolicy::AtTrustedTime {
                Valid
            } else {
                Invalid("expired".into())
            }
        );
    }
    let unproven = Expired(TrustPolicy::AtTrustedTime, NotChecked);
    assert_eq!(
        verify_signatures(&pdf.bytes, LIMITS, &unproven)
            .unwrap()
            .overall,
        NotChecked
    );
}

#[test]
fn read_only_flags_are_inherited_unless_overridden_locally() {
    for permission in [2, 3] {
        for flags in ["", "/Ff 0"] {
            let parent = "<< /T (group) /Kids [10 0 R] /Ff 1 >>";
            let child = format!("<< /Parent 9 0 R /T (name) /FT /Tx {flags} >>");
            let mut pdf = Pdf::certified_with("", permission, &[(9, parent), (10, &child)]);
            pdf.append(&[(
                10,
                &format!("<< /Parent 9 0 R /T (name) /FT /Tx {flags} /V (changed) >>"),
            )]);
            if flags.is_empty() {
                assert_shadow(&pdf);
            } else {
                assert_eq!(
                    verify_signatures(&pdf.bytes, LIMITS, &Passing)
                        .unwrap()
                        .overall,
                    Valid
                );
            }
        }
    }
}

fn assert_invalid_coverage(pdf: Pdf) {
    let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    let sig = &report.signatures[0];
    assert_eq!(sig.byte_range[2] + sig.byte_range[3], pdf.bytes.len());
    assert!(!sig.covers_whole_document);
    assert!(matches!(sig.structural_integrity, Invalid(_)));
    assert_eq!(sig.crypto_integrity, NotChecked);
    let doc = Document::open(pdf.bytes, LIMITS).unwrap();
    let signatures = &doc.security_report().signatures;
    assert_eq!(signatures.len(), 1);
    assert!(!signatures[0].covers_whole_document);
}

#[test]
fn nonzero_start_reaching_eof_is_not_whole_document_coverage() {
    let mut pdf = Pdf::certified("");
    let key = b"/ByteRange [";
    let i = pdf.bytes.windows(key.len()).position(|s| s == key).unwrap() + key.len();
    pdf.bytes[i] = b'1';
    assert_invalid_coverage(pdf);
}

#[test]
fn equal_hex_bytes_in_another_token_do_not_bind_contents() {
    // The fixture fills the range around the first matching token, here /Decoy.
    let form = format!("<< /Fields [6 0 R 8 0 R 9 0 R] /Decoy {GAP} >>");
    assert_invalid_coverage(Pdf::certified_with("", 2, &[(5, &form)]));
}

#[test]
fn literal_contents_binds_its_exact_signed_gap() {
    let mut pdf = Pdf::certified("");
    let i = pdf
        .bytes
        .windows(GAP.len())
        .position(|s| s == GAP.as_bytes())
        .unwrap();
    let literal = b"(0\x03\x02\x01\x01\0\0\0\0\0\0\0\0\0\0\0)";
    assert_eq!(literal.len(), GAP.len());
    pdf.bytes[i..i + GAP.len()].copy_from_slice(literal);
    let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    assert_eq!(report.overall, Valid);
    assert!(report.signatures[0].covers_whole_document);
    let doc = Document::open(pdf.bytes, LIMITS).unwrap();
    assert!(doc.security_report().signatures[0].covers_whole_document);
}

#[test]
fn indirect_form_and_annotation_arrays_preserve_only_normal_field_edges() {
    for shared in [false, true] {
        let page = if shared {
            "<< /Type /Page /Parent 2 0 R /Annots 13 0 R /Resources << /Alias 12 0 R >> >>"
        } else {
            "<< /Type /Page /Parent 2 0 R /Annots 13 0 R >>"
        };
        let mut pdf = Pdf::certified_with(
            "",
            2,
            &[
                (3, page),
                (5, "<< /Fields 12 0 R >>"),
                (9, "<< /T (group) /Kids 14 0 R >>"),
                (12, "[6 0 R 8 0 R 9 0 R]"),
                (13, "[6 0 R 8 0 R]"),
                (14, "[10 0 R]"),
            ],
        );
        pdf.approval();
        if shared {
            assert_shadow(&pdf);
        } else {
            pdf.append(&[(10, "<< /Parent 9 0 R /T (name) /FT /Tx /V (filled) >>")]);
            let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
            assert_eq!(report.signatures.len(), 2);
            assert_eq!(report.overall, Valid);
            assert_eq!(
                report.signatures[0].later_changes,
                ChangeClassification::AllowedFormOrSignature
            );
        }
    }
}

const DSS_CATALOG: &str =
    "<< /Type /Catalog /Pages 2 0 R /AcroForm 5 0 R /Perms << /DocMDP 7 0 R >> /DSS 12 0 R >>";
const CERT: &str = "<< /Length 5 >>\nstream\n0\x03\x02\x01\x01\nendstream";
const NEXT_CERT: &str = "<< /Length 5 >>\nstream\n0\x03\x02\x01\x02\nendstream";
const VRI_KEY: &str = "90D80B0214715C2117F1DB310CC56F1E87DC4775";

#[test]
fn unpadded_signature_selects_vri_and_additions_preserve_previous_hints() {
    struct WithHint;
    impl EvidenceVerifier for WithHint {
        fn verify(&self, s: SignedSlices<'_>) -> CryptoCheckOutcome {
            assert_eq!(s.vri, Some(s.dss.unwrap().vri[VRI_KEY].as_ref()));
            assert!(s.signed_dss.is_none());
            Passing.verify(s)
        }
    }
    let mut pdf = Pdf::certified("");
    pdf.append(&[
        (1, DSS_CATALOG),
        (12, "<< /VRI 13 0 R >>"),
        (13, &format!("<< /{VRI_KEY} 14 0 R >>")),
        (
            14,
            "<< /Cert 15 0 R /OCSP [16 0 R] /CRL [16 0 R] /TU (D:20261218) /TS 16 0 R >>",
        ),
        (15, "[16 0 R]"),
        (16, CERT),
    ]);
    pdf.append(&[
        (
            13,
            &format!("<< /{VRI_KEY} 14 0 R /0000000000000000000000000000000000000000 << >> >>"),
        ),
        (15, "[16 0 R 17 0 R]"),
        (17, NEXT_CERT),
    ]);
    let report = verify_signatures(&pdf.bytes, LIMITS, &WithHint).unwrap();
    assert_eq!(report.overall, Valid);
    assert_eq!(report.dss_history[0].1.vri.len(), 1);
    assert_eq!(report.dss.as_ref().unwrap().vri.len(), 2);
    let hint = report.signatures[0].vri.as_ref().unwrap();
    assert_eq!(hint.certs.len(), 2);
    assert_eq!(hint.ocsps, vec![vec![0x30, 3, 2, 1, 1]]);
    assert_eq!(hint.crls, hint.ocsps);
    assert_eq!(hint.tu.as_deref(), Some(b"D:20261218".as_slice()));
    assert_eq!(hint.ts.as_deref(), Some(hint.certs[0].as_slice()));
    assert_eq!(
        inspect_signatures(&pdf.bytes, LIMITS).unwrap().overall,
        NotChecked
    );
    pdf.append(&[(13, "<< >>")]);
    assert_shadow(&pdf);
}

#[test]
fn vri_references_share_the_dss_item_budget() {
    let mut pdf = Pdf::certified("");
    let refs = "13 0 R ".repeat(2100);
    pdf.append(&[
        (1, DSS_CATALOG),
        (
            12,
            &format!("<< /Certs [{refs}] /VRI << /{VRI_KEY} << /Cert [{refs}] >> >> >>"),
        ),
        (13, CERT),
    ]);
    assert!(
        matches!(inspect_signatures(&pdf.bytes,LIMITS), Err(wathaeq_core::Error::BudgetExceeded(reason)) if reason.contains("DSS reference"))
    );
}

#[test]
fn p1_permits_only_isolated_additive_archival_extensions() {
    for change in [
        (13, "[15 0 R]"),
        (14, NEXT_CERT),
        (10, "<< /Parent 9 0 R /T (name) /FT /Tx /V (changed) >>"),
    ] {
        let mut pdf = Pdf::certified_with("", 1, &[]);
        pdf.append(&[
            (1, DSS_CATALOG),
            (12, "<< /Certs 13 0 R >>"),
            (13, "[14 0 R]"),
            (14, CERT),
        ]);
        pdf.append(&[(13, "[14 0 R 15 0 R]"), (15, NEXT_CERT), (16, STAMP)]);
        let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
        assert_eq!(report.overall, Valid);
        assert_eq!(
            report.signatures[0].later_changes,
            ChangeClassification::AllowedDssOrTimestamp
        );
        assert_eq!(report.dss.unwrap().certs.len(), 2);
        pdf.append(&[change]);
        assert_shadow(&pdf);
    }
}

#[test]
fn shared_dss_array_cannot_be_edited_as_archival_evidence() {
    let mut pdf = Pdf::certified_with(
        "",
        1,
        &[
            (1, DSS_CATALOG),
            (
                3,
                "<< /Type /Page /Parent 2 0 R /Resources << /Alias 13 0 R >> >>",
            ),
            (12, "<< /Certs 13 0 R >>"),
            (13, "[14 0 R]"),
            (14, CERT),
        ],
    );
    pdf.append(&[(13, "[14 0 R 15 0 R]"), (15, NEXT_CERT)]);
    assert_shadow(&pdf);
}

#[test]
fn large_nested_direct_array_exhausts_the_historical_value_budget() {
    let mut pdf = Pdf::certified("");
    pdf.append(&[(12, &format!("<< /Nested [[{}]] >>", "0 ".repeat(32_768)))]);
    let limits = Limits {
        max_total_decompressed_bytes: 128 * 1024,
        ..LIMITS
    };
    assert!(
        matches!(inspect_signatures(&pdf.bytes, limits), Err(wathaeq_core::Error::BudgetExceeded(reason)) if reason.contains("materialization"))
    );
}

#[test]
fn object_stream_members_and_ordinary_values_share_one_materialization_budget() {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut rows = vec![(0u8, 0u32, 65535u16)];
    let array = format!("[{}]", "0 ".repeat(1024));
    rows.push((1, pdf.len() as u32, 0));
    pdf.extend(
        format!("1 0 obj\n<< /Type /Catalog /Ordinary {array} /Compressed 2 0 R >>\nendobj\n")
            .bytes(),
    );
    let member = format!("2 0 {array}");
    rows.push((2, 3, 0));
    rows.push((1, pdf.len() as u32, 0));
    pdf.extend(format!("3 0 obj\n<< /Type /ObjStm /N 1 /First 4 /Length {} >>\nstream\n{member}\nendstream\nendobj\n", member.len()).bytes());
    let xref = pdf.len();
    rows.push((1, xref as u32, 0));
    pdf.extend(b"4 0 obj\n<< /Type /XRef /Root 1 0 R /Size 5 /W [1 4 2] /Length 35 >>\nstream\n");
    for (kind, offset, index) in rows {
        pdf.push(kind);
        pdf.extend(offset.to_be_bytes());
        pdf.extend(index.to_be_bytes());
    }
    pdf.extend(format!("\nendstream\nendobj\nstartxref\n{xref}\n%%EOF\n").bytes());
    assert!(inspect_signatures(&pdf, LIMITS).is_ok());
    let limits = Limits {
        max_total_decompressed_bytes: 1536 * std::mem::size_of::<wathaeq_core::PdfVal>(),
        ..LIMITS
    };
    assert!(
        matches!(inspect_signatures(&pdf, limits), Err(wathaeq_core::Error::BudgetExceeded(reason)) if reason.contains("materialization"))
    );
}

#[test]
fn direct_annotation_array_protects_inline_shared_references() {
    let mut pdf = Pdf::certified_with(
        "",
        2,
        &[
            (1, DSS_CATALOG),
            (
                3,
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] /Contents 4 0 R /Annots [6 0 R 8 0 R << /Type /Annot /Subtype /Link /Alias 13 0 R >>] >>",
            ),
            (12, "<< /Certs 13 0 R >>"),
            (13, "[14 0 R]"),
            (14, CERT),
        ],
    );
    pdf.append(&[(13, "[14 0 R 15 0 R]"), (15, NEXT_CERT)]);
    assert_shadow(&pdf);
}

#[test]
fn classic_trailer_info_shared_with_dss_cannot_be_mutated() {
    let mut pdf = Pdf::default();
    let sig = format!(
        "<< /Type /Sig /SubFilter /ETSI.CAdES.detached /Contents {GAP} /ByteRange {RANGE} /Reference [<< /TransformMethod /DocMDP /TransformParams << /P 1 /V /1.2 >> >>] >>"
    );
    let objects = vec![
        (1, DSS_CATALOG),
        (2, "<< /Type /Pages /Count 1 /Kids [3 0 R] >>"),
        (
            3,
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] /Contents 4 0 R /Annots [6 0 R] >>",
        ),
        (4, "<< /Length 3 >>\nstream\nq Q\nendstream"),
        (5, "<< /Fields [6 0 R] >>"),
        (
            6,
            "<< /FT /Sig /T (first) /Subtype /Widget /V 7 0 R /AP << /N 11 0 R >> >>",
        ),
        (7, sig.as_str()),
        (
            11,
            "<< /Type /XObject /Subtype /Form /BBox [0 0 10 10] /Length 3 >>\nstream\nq Q\nendstream",
        ),
        (12, "<< /Certs [13 0 R] >>"),
        (13, CERT),
    ];
    pdf.append_with_trailer(&objects, "/Info 12 0 R");
    pdf.append_with_trailer(
        &[(12, "<< /Certs [13 0 R 14 0 R] >>"), (14, NEXT_CERT)],
        "/Info 12 0 R",
    );
    assert_shadow(&pdf);
}

#[test]
fn a_backend_sees_all_signatures_together_oldest_first() {
    use std::cell::RefCell;
    #[derive(Default)]
    struct Together(RefCell<Vec<(usize, String)>>);
    impl EvidenceVerifier for Together {
        fn verify(&self, _: SignedSlices<'_>) -> CryptoCheckOutcome {
            panic!("the whole document was asked for")
        }
        fn verify_document(&self, slices: &[SignedSlices<'_>]) -> Vec<CryptoCheckOutcome> {
            let mut seen = self.0.borrow_mut();
            seen.extend(
                slices
                    .iter()
                    .map(|s| (s.revision_index, s.sub_filter.to_owned())),
            );
            slices.iter().map(|s| Passing.verify(*s)).collect()
        }
    }
    let mut pdf = Pdf::certified("");
    pdf.extend_evidence(false);
    let backend = Together::default();
    let together = verify_signatures(&pdf.bytes, LIMITS, &backend).unwrap();
    assert_eq!(
        backend.0.into_inner(),
        [
            (0, "ETSI.CAdES.detached".to_owned()),
            (1, "ETSI.RFC3161".to_owned())
        ]
    );
    // A backend that knows only single signatures says the same.
    let single = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    assert_eq!(together, single);

    struct Forgetful;
    impl EvidenceVerifier for Forgetful {
        fn verify(&self, s: SignedSlices<'_>) -> CryptoCheckOutcome {
            Passing.verify(s)
        }
        fn verify_document(&self, slices: &[SignedSlices<'_>]) -> Vec<CryptoCheckOutcome> {
            slices[1..].iter().map(|s| self.verify(*s)).collect()
        }
    }
    assert!(verify_signatures(&pdf.bytes, LIMITS, &Forgetful).is_err());
}

#[test]
fn what_a_signature_says_about_itself_is_read_and_proves_nothing() {
    let sig = format!(
        "<< /Type /Sig /SubFilter /ETSI.CAdES.detached /Contents {GAP} /ByteRange {RANGE} \
         /Name (Sara) /Reason <FEFF0645064806270641064206290020> /Location ( ) \
         /M (D:20261217100000Z) /Reference [<< /TransformMethod /DocMDP \
         /TransformParams << /P 2 /V /1.2 >> >>] >>"
    );
    let pdf = Pdf::certified_with("", 2, &[(7, &sig)]);
    let report = inspect_signatures(&pdf.bytes, LIMITS).unwrap();
    let claims = &report.signatures[0].claims;
    assert_eq!(claims.sub_filter.as_deref(), Some("ETSI.CAdES.detached"));
    assert_eq!(claims.name.as_deref(), Some("Sara"));
    assert_eq!(claims.reason.as_deref().map(str::trim), Some("موافقة"));
    assert_eq!(claims.location, None);
    assert_eq!(claims.time.as_deref(), Some("D:20261217100000Z"));
    assert_eq!(report.signatures[0].trusted_time, NotChecked);
    assert_eq!(report.overall, NotChecked);
}

#[test]
fn one_open_question_is_enough_to_keep_the_verdict_from_being_valid() {
    let pdf = Pdf::certified("");
    let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    let good = report.signatures[0].clone();
    assert_eq!(good.status(), Valid);
    type Part = fn(&mut RevisionSignatureReport) -> &mut VerificationStatus;
    let parts: [Part; 6] = [
        |s| &mut s.structural_integrity,
        |s| &mut s.crypto_integrity,
        |s| &mut s.current_trust,
        |s| &mut s.historical_trust,
        |s| &mut s.trusted_time,
        |s| &mut s.revocation,
    ];
    for part in parts {
        for status in [
            NotChecked,
            VerificationStatus::Unsupported("x".into()),
            VerificationStatus::Indeterminate("x".into()),
            Invalid("x".into()),
        ] {
            let mut s = good.clone();
            *part(&mut s) = status.clone();
            assert_eq!(s.status(), status);
            assert!(!s.is_fully_verified());
        }
    }
}

#[test]
fn a_box_apart_from_its_field_takes_a_signature_and_nothing_else() {
    let objects = |field: &'static str| {
        [
            (8, field),
            (
                12,
                "<< /Type /Annot /Subtype /Widget /Parent 8 0 R /AP << /N 13 0 R >> >>",
            ),
            (13, "<< /Type /XObject /Subtype /Form /BBox [0 0 9 9] /Length 3 >>\nstream\nq Q\nendstream"),
            (3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] /Contents 4 0 R /Annots [6 0 R 12 0 R] >>"),
        ]
    };
    let blank = "<< /FT /Sig /T (second) /Kids [12 0 R] >>";
    let look =
        "<< /Type /XObject /Subtype /Form /BBox [0 0 9 9] /Length 1 >>\nstream\nQ\nendstream";
    let sig = format!(
        "<< /Type /Sig /SubFilter /ETSI.CAdES.detached /Contents {GAP} /ByteRange {RANGE} >>"
    );
    let signed = "<< /FT /Sig /T (second) /Kids [12 0 R] /V 14 0 R >>";
    for (widget, allowed) in [
        (
            "<< /Type /Annot /Subtype /Widget /Parent 8 0 R /AP << /N 15 0 R >> >>",
            true,
        ),
        // It moved, and it took over the picture of another object.
        (
            "<< /Type /Annot /Subtype /Widget /Parent 8 0 R /Rect [0 0 9 9] /AP << /N 15 0 R >> >>",
            false,
        ),
        (
            "<< /Type /Annot /Subtype /Widget /Parent 8 0 R /AP << /N 11 0 R >> >>",
            false,
        ),
    ] {
        let mut pdf = Pdf::certified_with("", 2, &objects(blank));
        pdf.append(&[(8, signed), (12, widget), (14, sig.as_str()), (15, look)]);
        if allowed {
            let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
            assert_eq!(report.overall, Valid);
            assert_eq!(report.signatures[1].field_name.as_deref(), Some("second"));
        } else {
            assert_shadow(&pdf);
        }
    }
}

/// A fresh picture for a field or a comment.
const DRAWN: &str =
    "<< /Type /XObject /Subtype /Form /BBox [0 0 9 9] /Length 1 >>\nstream\nQ\nendstream";

/// Every one of `changes` in one update after a certification with this permission.
fn check_edit(
    what: &str,
    lock: &str,
    permission: u8,
    objects: &[(u32, &str)],
    changes: &[(u32, &str)],
    allowed: bool,
) {
    let mut pdf = Pdf::certified_with(lock, permission, objects);
    pdf.append(changes);
    let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    let first = &report.signatures[0];
    assert_eq!(first.crypto_integrity, Valid);
    if allowed {
        assert_eq!(
            first.later_changes,
            ChangeClassification::AllowedFormOrSignature,
            "/P {permission}: {what}"
        );
        assert_eq!(report.overall, Valid, "/P {permission}: {what}");
    } else {
        assert!(
            matches!(
                first.later_changes,
                ChangeClassification::DisallowedModification(_)
            ),
            "/P {permission}: {what}"
        );
        assert!(matches!(report.overall, Invalid(_)));
    }
}

#[test]
fn docmdp_p2_and_p3_allow_checkbox_and_ap_form_fills_with_fresh_appearances() {
    const LOCK: &str = "<< /TransformMethod /FieldMDP /Data 1 0 R /TransformParams << /V /1.2 /Action /Include /Fields [(check) (text)] >> >>";
    const RADIO: &str = "<< /FT /Btn /Ff 32768 /T (radio) /V /A /Kids [24 0 R 25 0 R] >>";
    let objects = [
        (3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] /Contents 4 0 R /Annots [6 0 R 8 0 R 12 0 R 13 0 R 15 0 R 16 0 R 18 0 R 19 0 R 21 0 R 24 0 R 25 0 R] >>"),
        (5, "<< /Fields [6 0 R 8 0 R 9 0 R 12 0 R 13 0 R 14 0 R 16 0 R 18 0 R 19 0 R 20 0 R 23 0 R] /DR << /Font << /Helv 17 0 R >> >> >>"),
        (12, "<< /Type /Annot /Subtype /Widget /FT /Tx /T (text) /V (old) /AP << /N 11 0 R >> >>"),
        (13, "<< /Type /Annot /Subtype /Widget /FT /Btn /T (check) /V /Off /AS /Off >>"),
        (14, "<< /FT /Btn /T (apart) /Kids [15 0 R] >>"),
        (15, "<< /Type /Annot /Subtype /Widget /Parent 14 0 R /AS /Off >>"),
        (16, "<< /Type /Annot /Subtype /Widget /FT /Ch /T (list) >>"),
        (17, "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>"),
        (18, "<< /Type /Annot /Subtype /Widget /FT /Btn /T (fixed) /Ff 1 /AS /Off >>"),
        (19, "<< /Type /Annot /Subtype /Widget /FT /Btn /T (push) /Ff 65536 >>"),
        (20, "<< /FT /Tx /T (box) /Kids [21 0 R] >>"),
        (21, "<< /Type /Annot /Subtype /Widget /Parent 20 0 R >>"),
        (22, DRAWN),
        (23, RADIO),
        (24, "<< /Type /Annot /Subtype /Widget /Parent 23 0 R /AS /A >>"),
        (25, "<< /Type /Annot /Subtype /Widget /Parent 23 0 R /AS /Off >>"),
    ];
    let text = |value: &str, look: &str| {
        format!("<< /Type /Annot /Subtype /Widget /FT /Tx /T (text) /V ({value}) {look} >>")
    };
    let check =
        |more: &str| format!("<< /Type /Annot /Subtype /Widget /FT /Btn /T (check) {more} >>");
    let list = |value: &str| {
        format!(
            "<< /Type /Annot /Subtype /Widget /FT /Ch /T (list) /V {value} /AP << /N 30 0 R >> >>"
        )
    };
    let with_font = DRAWN.replace(
        "/Length",
        "/Resources << /Font << /Helv 17 0 R >> >> /Length",
    );
    let with_old = DRAWN.replace(
        "/Length",
        "/Resources << /XObject << /X 22 0 R >> >> /Length",
    );
    let with_page = DRAWN.replace(
        "/Length",
        "/Resources << /XObject << /X 4 0 R >> >> /Length",
    );
    let active = DRAWN.replace(
        "/Length",
        "/AA << /O << /S /JavaScript /JS (x) >> >> /Length",
    );
    let new_text = text("new", "/AP << /N 30 0 R >>");
    let ticked = check("/V /Yes /AS /Yes");
    let apart = "<< /Type /Annot /Subtype /Widget /Parent 14 0 R /AS /Yes >>";
    let choice =
        |state: &str| format!("<< /Type /Annot /Subtype /Widget /Parent 23 0 R /AS /{state} >>");
    type Object = (u32, String);
    let cases: Vec<(&str, Vec<Object>, bool)> = vec![
        (
            "text with a picture",
            vec![(12, new_text.clone()), (30, DRAWN.into())],
            true,
        ),
        (
            "text in the font of the form",
            vec![(12, new_text.clone()), (30, with_font)],
            true,
        ),
        ("choice", vec![(16, list("(a)")), (30, DRAWN.into())], true),
        (
            "several choices",
            vec![(16, list("[(a) (b)]")), (30, DRAWN.into())],
            true,
        ),
        ("tick", vec![(13, ticked.clone())], true),
        (
            "tick with pictures",
            vec![
                (
                    13,
                    check("/V /Yes /AS /Yes /AP << /N << /Yes 30 0 R /Off 31 0 R >> >>"),
                ),
                (30, DRAWN.into()),
                (31, DRAWN.into()),
            ],
            true,
        ),
        (
            "tick apart from its field",
            vec![
                (
                    14,
                    "<< /FT /Btn /T (apart) /Kids [15 0 R] /V /Yes >>".into(),
                ),
                (15, apart.into()),
            ],
            true,
        ),
        ("only the box of a tick", vec![(15, apart.into())], false),
        (
            "merged tick changing only AS without V",
            vec![(13, check("/V /Off /AS /Yes"))],
            false,
        ),
        (
            "radio group switching parent V and both child widgets AS",
            vec![
                (23, RADIO.replace("/V /A", "/V /B")),
                (24, choice("Off")),
                (25, choice("B")),
            ],
            true,
        ),
        (
            "only one button of a radio group",
            vec![(25, choice("B"))],
            false,
        ),
        (
            "both buttons of a radio group without its value",
            vec![(24, choice("Off")), (25, choice("B"))],
            false,
        ),
        (
            "text apart from its box",
            vec![
                (20, "<< /FT /Tx /T (box) /Kids [21 0 R] /V (new) >>".into()),
                (
                    21,
                    "<< /Type /Annot /Subtype /Widget /Parent 20 0 R /AP << /N 30 0 R >> >>".into(),
                ),
                (30, DRAWN.into()),
            ],
            true,
        ),
        (
            "a box that shows what its field does not say",
            vec![
                (
                    21,
                    "<< /Type /Annot /Subtype /Widget /Parent 20 0 R /AP << /N 30 0 R >> >>".into(),
                ),
                (30, DRAWN.into()),
            ],
            false,
        ),
        (
            "picture of the author",
            vec![(12, text("new", "/AP << /N 22 0 R >>"))],
            false,
        ),
        (
            "picture in a picture",
            vec![(12, new_text.clone()), (30, with_old)],
            false,
        ),
        (
            "the page in a picture",
            vec![(12, new_text.clone()), (30, with_page)],
            false,
        ),
        ("active picture", vec![(12, new_text), (30, active)], false),
        (
            "active field",
            vec![(
                12,
                text(
                    "new",
                    "/AA << /K << /S /JavaScript /JS (x) >> >> /AP << /N 11 0 R >>",
                ),
            )],
            false,
        ),
        (
            "another picture for the same text",
            vec![(12, text("old", "/AP << /N 30 0 R >>")), (30, DRAWN.into())],
            false,
        ),
        ("no picture any more", vec![(12, text("new", ""))], false),
        (
            "tick that is a text",
            vec![(13, check("/V (Yes) /AS /Yes"))],
            false,
        ),
        (
            "tick that moved",
            vec![(13, check("/V /Yes /AS /Yes /Rect [0 0 9 9]"))],
            false,
        ),
        (
            "read-only tick",
            vec![(
                18,
                "<< /Type /Annot /Subtype /Widget /FT /Btn /T (fixed) /Ff 1 /AS /Yes >>".into(),
            )],
            false,
        ),
        (
            "button with a value",
            vec![(
                19,
                "<< /Type /Annot /Subtype /Widget /FT /Btn /T (push) /Ff 65536 /V /Yes >>".into(),
            )],
            false,
        ),
    ];
    for permission in [2, 3] {
        for (what, changes, allowed) in &cases {
            let changes: Vec<_> = changes.iter().map(|(id, v)| (*id, v.as_str())).collect();
            check_edit(what, "", permission, &objects, &changes, *allowed);
        }
        for (id, value) in [(13, &ticked), (12, &text("new", "/AP << /N 11 0 R >>"))] {
            let changes = [(id, value.as_str())];
            check_edit("locked", LOCK, permission, &objects, &changes, false);
        }
    }
}

#[test]
fn docmdp_p3_permits_passive_annotation_edits_while_p2_rejects_them() {
    let page = |annots: &str| {
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] /Contents 4 0 R /Annots {annots} >>")
    };
    let first = page("[6 0 R 8 0 R 12 0 R 14 0 R]");
    let objects = [
        (3, first.as_str()),
        (12, "<< /Type /Annot /Subtype /Highlight /P 3 0 R /Rect [10 10 90 30] /Contents (a) /AP << /N 13 0 R >> >>"),
        (13, DRAWN),
        (14, "<< /Type /Annot /Subtype /Link /Rect [0 0 9 9] /Dest [3 0 R /Fit] >>"),
    ];
    let note = "<< /Type /Annot /Subtype /Text /P 3 0 R /Rect [50 50 70 70] /Contents (new) /Popup 21 0 R /AP << /N 22 0 R >> >>";
    let popup = "<< /Type /Annot /Subtype /Popup /P 3 0 R /Parent 20 0 R /Rect [80 50 200 150] >>";
    let changed = "<< /Type /Annot /Subtype /Highlight /P 3 0 R /Rect [10 10 99 30] /Contents (b) /AP << /N 22 0 R >> >>";
    let more = page("[6 0 R 8 0 R 12 0 R 14 0 R 20 0 R 21 0 R]");
    let one = page("[6 0 R 8 0 R 12 0 R 14 0 R 20 0 R]");
    let fewer = page("[6 0 R 8 0 R 14 0 R]");
    let edits: [(&str, Vec<(u32, &str)>); 3] = [
        (
            "add",
            vec![(3, more.as_str()), (20, note), (21, popup), (22, DRAWN)],
        ),
        ("change", vec![(12, changed), (22, DRAWN)]),
        ("delete", vec![(3, fewer.as_str())]),
    ];
    for (what, changes) in &edits {
        for permission in [1, 2, 3] {
            check_edit(what, "", permission, &objects, changes, permission == 3);
        }
    }

    // One after the other, with an approval at the end.
    let mut pdf = Pdf::certified_with("", 3, &objects);
    pdf.append(&edits[0].1);
    let reply = "<< /Type /Annot /Subtype /Text /P 3 0 R /Rect [50 50 70 70] /Contents (more) /Popup 21 0 R /IRT 12 0 R /AP << /N 22 0 R >> >>";
    pdf.append(&[(20, reply)]);
    pdf.append(&[(3, one.as_str())]);
    pdf.approval();
    let report = verify_signatures(&pdf.bytes, LIMITS, &Passing).unwrap();
    assert_eq!(report.overall, Valid);
    assert_eq!(
        report.signatures[0].later_changes,
        ChangeClassification::AllowedFormOrSignature
    );

    let text = |more: &str| {
        format!("<< /Type /Annot /Subtype /Text /P 3 0 R /Rect [50 50 70 70] {more} >>")
    };
    let widget = "<< /Type /Annot /Subtype /Widget /P 3 0 R /Rect [50 50 70 70] >>";
    let no_box = page("[6 0 R 12 0 R 14 0 R]");
    let turned = page("[8 0 R 6 0 R 12 0 R 14 0 R]");
    let no_link = page("[6 0 R 8 0 R 12 0 R]");
    let resources = one.replace("/Contents 4 0 R", "/Contents 4 0 R /Resources << >>");
    let content = one.replace("/Contents 4 0 R", "/Contents 22 0 R");
    let active = [
        text("/A << /S /JavaScript /JS (x) >>"),
        text("/AA << /E << /S /JavaScript /JS (x) >> >>"),
        text("/JavaScript (x)"),
        // Pictures and pages of the author, and a file.
        text("/AP << /N 11 0 R >>"),
        text("/AP << /N 4 0 R >>"),
        text("").replace("/P 3 0 R", "/P 2 0 R"),
        text("/IRT 8 0 R"),
    ];
    let mut wrong: Vec<(&str, Vec<(u32, &str)>)> = active
        .iter()
        .map(|note| (note.as_str(), vec![(3, one.as_str()), (20, note.as_str())]))
        .collect();
    wrong.extend([
        ("a field on the page", vec![(3, one.as_str()), (20, widget)]),
        ("a comment that becomes a field", vec![(12, widget)]),
        ("a link that changes", vec![(14, changed), (22, DRAWN)]),
        ("a box without its place", vec![(3, no_box.as_str())]),
        ("boxes in another order", vec![(3, turned.as_str())]),
        ("no link any more", vec![(3, no_link.as_str())]),
        ("resources", vec![(3, resources.as_str()), (20, popup)]),
        (
            "contents",
            vec![(3, content.as_str()), (20, popup), (22, DRAWN)],
        ),
        (
            "only a field box",
            vec![(
                8,
                "<< /FT /Sig /T (second) /Subtype /Widget /Rect [0 0 9 9] >>",
            )],
        ),
        ("an old picture", vec![(13, DRAWN)]),
        (
            "a new object that nobody shows",
            vec![(20, note), (21, popup), (22, DRAWN)],
        ),
    ]);
    for (what, changes) in &wrong {
        for permission in [2, 3] {
            check_edit(what, "", permission, &objects, changes, false);
        }
    }

    // The list of a page can be an object of its own, as long as nothing else uses it.
    for (more, allowed) in [("", true), ("/Resources << /Alias 15 0 R >>", false)] {
        let page = format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] /Contents 4 0 R /Annots 15 0 R {more} >>");
        let mut objects = objects.to_vec();
        objects[0].1 = &page;
        objects.push((15, "[6 0 R 8 0 R 12 0 R 14 0 R]"));
        check_edit(
            "list",
            "",
            3,
            &objects,
            &[
                (15, "[6 0 R 8 0 R 12 0 R 14 0 R 20 0 R]"),
                (20, text("").as_str()),
            ],
            allowed,
        );
    }
    // A comment that something else uses too keeps what it is.
    let used = objects[0].1.replace(
        "/Contents 4 0 R",
        "/Contents 4 0 R /Resources << /ExtGState << /G 12 0 R >> >>",
    );
    let mut objects = objects.to_vec();
    objects[0].1 = &used;
    check_edit("shared comment", "", 3, &objects, &edits[1].1, false);
}
