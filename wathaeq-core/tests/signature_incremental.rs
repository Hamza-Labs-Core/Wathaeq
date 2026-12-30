// SPDX-License-Identifier: MPL-2.0
use wathaeq_core::{encode_png, signature::*, Document, Limits, Rect, SignatureSlot};

const TIME: &str = "20261217100000Z";
const DER: &[u8] = &[0x30, 3, 2, 1, 0xAB];
const ID: &str = r"/ID [<00ff0180> (A\050B\051)]";
const LIMITS: Limits = Limits::attachment();

fn fixture(stream: bool, rotation: u16, trailer: &str, catalog: &str) -> Vec<u8> {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let fake = "BT (/ByteRange [0 0 0 0] /Contents <0000>) Tj ET";
    let mut rows = vec![(0, 65535u16)];
    for (gen, body) in [
        (2, format!("<< /Type /Catalog /Pages 2 0 R {catalog} >>")),
        (0, "<< /Type /Pages /Count 1 /Kids [3 4 R] /MediaBox [0 0 500 600] /CropBox [10 20 410 520] >>".into()),
        (4, format!("<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Rotate {rotation} /UserUnit 2 >>")),
        (0, format!("<< /Length {} >>\nstream\n{fake}\nendstream",fake.len())),
        (6, "<< /Title (test) >>".into()),
    ] {
        rows.push((pdf.len(), gen));
        pdf.extend(format!("{} {gen} obj\n{body}\nendobj\n",rows.len()-1).bytes());
    }
    let xref = pdf.len();
    let common = format!("/Root 1 2 R /Info 5 6 R {trailer}");
    if stream {
        rows.push((xref, 0));
        pdf.extend(
            format!("6 0 obj\n<< /Type /XRef /Size 7 {common} /W [1 4 2] /Length 49 >>\nstream\n")
                .bytes(),
        );
        for (offset, gen) in rows {
            pdf.push(u8::from(offset != 0));
            pdf.extend((offset as u32).to_be_bytes());
            pdf.extend(gen.to_be_bytes());
        }
        pdf.extend(b"\nendstream\nendobj\n");
    } else {
        pdf.extend(b"xref\n0 6\n0000000000 65535 f \n");
        for (offset, gen) in &rows[1..] {
            pdf.extend(format!("{offset:010} {gen:05} n \n").bytes());
        }
        pdf.extend(format!("trailer\n<< /Size 6 {common} >>\n").bytes());
    }
    pdf.extend(format!("startxref\n{xref}\n%%EOF").bytes());
    pdf
}

fn slot(i: usize) -> FieldSlot {
    FieldSlot {
        name: format!("r{i}.sig"),
        page: 0,
        rect: Rect {
            x: 20.,
            y: 40. + i as f32 * 70.,
            w: 120.,
            h: 60.,
        },
    }
}

fn plan(i: usize) -> FieldPlan {
    FieldPlan::new(slot(i), TIME)
}

fn finish(p: PreparedRevision, der: &[u8]) -> SignedRevisionCandidate {
    let before = p.bytes().to_vec();
    let [_, a, b, _] = p.byte_range();
    assert_eq!(before[a], b'<');
    assert_eq!(before[b - 1], b'>');
    let expected = p.range_digest();
    for (offset, n) in p
        .decimal_offsets()
        .into_iter()
        .zip([a, b, before.len() - b])
    {
        assert_eq!(&before[offset..offset + 20], format!("{n:20}").as_bytes());
    }
    let signed = embed(p, der).unwrap();
    assert_eq!(signed.range_digest, expected);
    assert_eq!(&before[..=a], &signed.bytes[..=a]);
    assert_eq!(&before[b - 1..], &signed.bytes[b - 1..]);
    let doc = Document::open(signed.bytes.clone(), LIMITS).unwrap();
    assert!(doc
        .security_report()
        .signatures
        .iter()
        .any(|s| s.covers_whole_document));
    signed
}

#[test]
fn both_trailers_generations_offsets_and_prior_ranges() {
    for stream in [false, true] {
        for (count, id) in [(2, ""), (5, ID)] {
            let mut bytes = fixture(stream, 0, id, "");
            let mut history = Vec::new();
            for i in 0..count {
                let mut step = plan(i);
                if i == 0 {
                    step.certify = true;
                    step.reserve = (1..count).map(slot).collect();
                }
                let base = VerifiedBase::new(bytes.clone(), LIMITS).unwrap();
                let p = prepare(&base, &step, HexCapacity::KiB32).unwrap();
                assert_eq!(p.base_sha256(), sha256(&bytes));
                let s = finish(p, DER);
                assert!(s.bytes.starts_with(&bytes));
                let tail = String::from_utf8_lossy(&s.bytes[bytes.len()..]);
                assert!(tail.contains("/Root 1 2 R") && tail.contains("/Info 5 6 R"));
                assert_eq!(tail.contains("/ID ["), !id.is_empty());
                assert!(tail.contains(id));
                assert_eq!(tail.contains("/Type /XRef"), stream);
                if i == 0 {
                    assert!(tail.starts_with('\n') && tail.contains("3 4 obj"));
                    assert!(tail.contains("/DocMDP") && tail.contains("/P 2 "));
                } else {
                    assert!(!tail.contains("/DocMDP") && !tail.contains("/Annots"));
                }
                let [zero, a, b, c] = s.byte_range;
                assert_eq!((zero, b + c, b - a), (0, s.bytes.len(), 32770));
                assert_eq!(&s.bytes[a + 1..a + 11], b"30030201AB");
                assert!(s.bytes[a + 11..b - 1].iter().all(|&x| x == b'0'));
                let range = format!("/ByteRange [0 {a:20} {b:20} {c:20}]");
                assert!(tail.contains(&range));
                bytes = s.bytes;
                history.push((bytes.clone(), s.byte_range, s.range_digest));
                for (prefix, [_, a, b, c], hash) in &history {
                    assert!(bytes.starts_with(prefix));
                    assert_eq!(prefix[..*a], bytes[..*a]);
                    assert_eq!(prefix[*b..], bytes[*b..b + c]);
                    assert_eq!(&sha256(&[&bytes[..*a], &bytes[*b..b + c]].concat()), hash);
                }
            }
        }
    }
}

#[test]
fn strict_der_and_capacity() {
    let base = VerifiedBase::new(fixture(false, 0, "", ""), LIMITS).unwrap();
    for cap in [HexCapacity::KiB32, HexCapacity::KiB64] {
        let prepare_one = || prepare(&base, &plan(0), cap).unwrap();
        let len = cap.hex_bytes() / 2;
        let mut der = vec![0xAB; len];
        der[..2].copy_from_slice(&[0x30, 0x82]);
        der[2..4].copy_from_slice(&((len - 4) as u16).to_be_bytes());
        let s = finish(prepare_one(), &der);
        assert_eq!(&s.bytes[s.byte_range[2] - 3..s.byte_range[2]], b"AB>");
        der.push(0);
        der[2..4].copy_from_slice(&((len - 3) as u16).to_be_bytes());
        assert!(embed(prepare_one(), &der).is_err());
        for bad in [
            &[][..],
            &[0x30, 0],
            &[0x31, 1, 1],
            &[0x30, 2, 1],
            &[0x30, 1, 1, 0],
            &[0x30, 0x81, 1, 0],
            &[0x30, 0x80, 0, 0],
        ] {
            assert!(embed(prepare_one(), bad).is_err());
        }
    }
}

#[test]
fn permissions_and_unsafe_inputs_fail_closed() {
    for (trailer, catalog) in [
        ("/Prev -1", ""),
        ("/Prev 999999", ""),
        ("/XRefStm 0", ""),
        ("/Encrypt 5 6 R", ""),
        ("", "/AcroForm << /XFA (x) >>"),
        ("", "/OpenAction << /S /JavaScript /JS (x) >>"),
        ("/ID [(only)]", ""),
    ] {
        assert!(VerifiedBase::new(fixture(false, 0, trailer, catalog), LIMITS).is_err());
    }
    let mut bad = fixture(false, 0, "", "");
    let at = bad.windows(7).position(|s| s == b"3 4 obj").unwrap();
    bad[at + 2] = b'5';
    assert!(VerifiedBase::new(bad, LIMITS).is_err());

    let base = VerifiedBase::new(fixture(false, 0, "", ""), LIMITS).unwrap();
    let mut first = plan(0);
    first.certify = true;
    first.reserve = vec![slot(0)];
    let cap = HexCapacity::KiB32;
    assert!(prepare(&base, &first, cap).is_err());
    first.reserve = vec![slot(1), slot(2)];
    first.lock_fields.push(slot(2).name);
    let signed = finish(prepare(&base, &first, cap).unwrap(), DER);
    let next = VerifiedBase::new(signed.bytes.clone(), LIMITS).unwrap();
    let mut duplicate = signed.bytes.clone();
    let pos = duplicate.windows(8).position(|s| s == b"(r1.sig)").unwrap();
    duplicate[pos + 2] = b'2';
    assert!(VerifiedBase::new(duplicate, LIMITS).is_err());
    let mut second = plan(1);
    second.certify = true;
    assert!(prepare(&next, &second, cap).is_err());
    assert!(prepare(&next, &plan(0), cap).is_err());
    assert!(prepare(&next, &plan(2), cap).is_err());
    assert!(prepare(&next, &plan(3), cap).is_err());
    second.certify = false;
    second.slot.rect.x += 1.;
    assert!(prepare(&next, &second, cap).is_err());

    // An unsigned incremental overwrite of the signed widget or its appearance.
    let text = String::from_utf8_lossy(&signed.bytes);
    let prev = text
        .rsplit("startxref\n")
        .next()
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let ap = text
        .split("/AP << /N ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let field = text
        .split_once("/T (r0.sig)")
        .unwrap()
        .0
        .rsplit_once(" 0 obj")
        .unwrap()
        .0
        .split_whitespace()
        .next_back()
        .unwrap()
        .parse::<u32>()
        .unwrap();
    for id in [field, ap] {
        let tampered = wathaeq_core::writer::write_incremental_update(
            &signed.bytes,
            false,
            &[(id, wathaeq_core::PdfVal::Null)].into(),
            &[(id, 0)].into(),
            (1, 2),
            Some((5, 6)),
            ap,
            prev,
            false,
        )
        .unwrap();
        assert!(VerifiedBase::new(tampered, LIMITS).is_err());
    }
}

#[test]
fn rotated_clipped_bilingual_ink_and_stamp() {
    let mut png = encode_png(2, 1, &[255, 0, 0, 127, 0, 0, 255, 0]).unwrap();
    png.splice(
        33..33,
        b"\0\0\0\x0atEXtkey\0CANARY\x06\x4c\xcc\x31".iter().copied(),
    );
    for (rotation, rect, matrix) in [
        (0, "20 470 80 500", "1 0 0 1 0 0"),
        (90, "30 30 60 90", "0 1 -1 0 30 0"),
        (180, "340 40 400 70", "-1 0 0 -1 60 30"),
        (270, "360 450 390 510", "0 -1 1 0 0 60"),
    ] {
        let base = VerifiedBase::new(fixture(false, rotation, "", ""), LIMITS).unwrap();
        let mut p = plan(0);
        p.appearance.text = "تمّ (A) ١2".into();
        p.appearance.stamp_png = Some(png.clone());
        p.appearance.ink = vec![
            vec![[0., 0.], [0.5, 0.4], [0.8, 0.6]],
            vec![[0.1, 0.2], [0.9, 0.8]],
        ];
        let signed = finish(prepare(&base, &p, HexCapacity::KiB32).unwrap(), DER);
        let text = String::from_utf8_lossy(&signed.bytes);
        for item in [
            "1 J 1 j",
            "/Subtype /Form",
            "/BBox [0 0 60 30]",
            " re W n",
            "/SMask ",
            "/DeviceGray",
            "/DeviceRGB",
            "/ToUnicode",
            "/ActualText <FEFF",
        ] {
            assert!(text.contains(item), "{item}");
        }
        assert!(text.contains(&format!("/Rect [{rect}]")));
        assert!(text.contains(&format!("/Matrix [{matrix}]")));
        assert!(!text.contains("CANARY"));
        let form = text
            .split("/BBox [0 0 60 30]")
            .nth(1)
            .unwrap()
            .split("endstream")
            .next()
            .unwrap();
        assert_eq!(form.matches(" m\n").count(), 2);
        assert_eq!(form.matches(" c\n").count(), 3);
        assert_eq!(form.matches("\nS\n").count(), 2);
    }
}

#[test]
fn bounded_artwork_and_revision_budget() {
    let limits = Limits {
        max_image_pixels: 1,
        max_xref_prev_depth: 1,
        ..LIMITS
    };
    let base = VerifiedBase::new(fixture(false, 0, "", ""), limits).unwrap();
    let mut step = plan(0);
    for png in [
        vec![0; 10],
        encode_png(2, 1, &[0; 8]).unwrap(),
        encode_png(1, 1, &[0; 4]).unwrap()[..42].to_vec(),
    ] {
        step.appearance.stamp_png = Some(png);
        assert!(prepare(&base, &step, HexCapacity::KiB32).is_err());
    }
    step.appearance.stamp_png = None;
    step.appearance.text = "🦀".into();
    assert!(prepare(&base, &step, HexCapacity::KiB32).is_err());
    step.appearance.text = "Approval (1)".into();
    step.reserve.push(slot(1));
    let s = finish(prepare(&base, &step, HexCapacity::KiB32).unwrap(), DER);
    assert!(String::from_utf8_lossy(&s.bytes).contains("/Helvetica"));
    assert!(VerifiedBase::new(s.bytes, limits).is_err());
}

#[test]
fn deterministic_plan_and_invalid_inputs() {
    let base = VerifiedBase::new(fixture(true, 90, ID, ""), LIMITS).unwrap();
    let mut step = plan(0);
    let make = |p: &FieldPlan| prepare(&base, p, HexCapacity::KiB32);
    let first = make(&step).unwrap();
    let again = make(&step).unwrap();
    assert_eq!(first.bytes(), again.bytes());
    assert_eq!(first.plan_digest(), again.plan_digest());
    step.appearance.text = "Approved".into();
    let changed = make(&step).unwrap();
    assert_ne!(first.plan_digest(), changed.plan_digest());
    assert_ne!(first.range_digest(), changed.range_digest());
    step.signing_time_utc = "20260230010101Z".into();
    assert!(make(&step).is_err());
    step.signing_time_utc = TIME.into();
    step.slot.name = "invalid(name)".into();
    assert!(make(&step).is_err());
    step.slot = slot(0);
    step.slot.rect.y = f32::NAN;
    assert!(make(&step).is_err());
    step.slot = slot(0);
    step.appearance.ink = vec![vec![[0., 0.], [1.1, 0.]]];
    assert!(make(&step).is_err());
}

fn last_xref(pdf: &[u8]) -> usize {
    String::from_utf8_lossy(pdf)
        .rsplit_once("startxref\n")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

// Build independent incremental fixtures, including histories the production
// writer deliberately cannot generate. None denotes a free xref entry.
fn append(pdf: &mut Vec<u8>, rows: &[(u32, u16, Option<&str>)], size: u32, trailer: &str) {
    let mut xref = String::from("xref\n");
    pdf.push(b'\n');
    for &(number, generation, body) in rows {
        let (offset, kind) = if let Some(value) = body {
            let offset = pdf.len();
            pdf.extend(format!("{number} {generation} obj\n{value}\nendobj\n").bytes());
            (offset, 'n')
        } else {
            (0, 'f')
        };
        xref.push_str(&format!(
            "{number} 1\n{offset:010} {generation:05} {kind} \n"
        ));
    }
    let at = pdf.len();
    pdf.extend(
        format!(
            "{xref}trailer\n<< /Size {size} /Root 1 2 R {trailer} >>\nstartxref\n{at}\n%%EOF\n"
        )
        .bytes(),
    );
}

fn update(pdf: &mut Vec<u8>, rows: &[(u32, u16, Option<&str>)], size: u32) {
    let prev = last_xref(pdf);
    append(pdf, rows, size, &format!("/Prev {prev}"));
}

const PLACEHOLDER: &str = "/ByteRange [0 0000000000 0000000000 0000000000]";
const HEX: &str = "<30030201AB>";

fn patch_gap(pdf: &mut [u8]) {
    let pos = pdf
        .windows(PLACEHOLDER.len())
        .rposition(|p| p == PLACEHOLDER.as_bytes())
        .unwrap();
    let a = pdf
        .windows(HEX.len())
        .rposition(|p| p == HEX.as_bytes())
        .unwrap();
    let b = a + HEX.len();
    let c = pdf.len() - b;
    let range = format!("/ByteRange [0 {a:010} {b:010} {c:010}]");
    pdf[pos..pos + range.len()].copy_from_slice(range.as_bytes());
}

fn certification(pdf: &mut Vec<u8>, size: u32, extra: &str) {
    certification_with_rect(pdf, size, extra, "30 350 150 410");
}

fn certification_with_rect(pdf: &mut Vec<u8>, size: u32, extra: &str, rect: &str) {
    let blank = format!("<< /FT /Sig /Subtype /Widget /F 4 /P 3 4 R /T (r1.sig) /Rect [{rect}] >>");
    let sig = format!("<< /Type /Sig /Reference [<< /TransformMethod /DocMDP /TransformParams << /V /1.2 /P 2 >> >>] {PLACEHOLDER} /Contents {HEX} {extra} >>");
    update(pdf, &[
        (1,2,Some("<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R 7 0 R] >> /Perms << /DocMDP 8 0 R >> >>")),
        (3,4,Some("<< /Type /Page /Parent 2 0 R /Annots [6 0 R 7 0 R] >>")),
        (6,0,Some("<< /FT /Sig /Subtype /Widget /F 4 /P 3 4 R /T (r0.sig) /Rect [20 400 140 460] /V 8 0 R >>")),
        (7,0,Some(&blank)),
        (8,0,Some(&sig)),
    ],size);
    patch_gap(pdf);
}

#[test]
fn shrinking_certification_cannot_make_object_90_fresh() {
    let mut pdf = fixture(false, 0, "", "");
    update(&mut pdf, &[(90, 0, Some("(protected)"))], 91);
    VerifiedBase::new(pdf.clone(), LIMITS).unwrap();
    certification(&mut pdf, 20, "");
    assert!(VerifiedBase::new(pdf.clone(), LIMITS).is_err());
    let approval = format!("<< /Type /Sig /Reference [<< /TransformMethod /FieldMDP /Data 1 2 R /TransformParams << /V /1.2 /Action /Include /Fields [(r1.sig)] >> >>] {PLACEHOLDER} /Contents {HEX} >>");
    update(&mut pdf,&[
        (7,0,Some("<< /FT /Sig /Subtype /Widget /F 4 /P 3 4 R /T (r1.sig) /Rect [30 350 150 410] /V 20 0 R /Lock << /Action /Include /Fields [(r1.sig)] >> >>")),
        (20,0,Some(&approval)),
        (90,0,Some("(overwritten)")),
    ],91);
    patch_gap(&mut pdf);
    assert!(VerifiedBase::new(pdf, LIMITS).is_err());

    let mut dangling = fixture(false, 0, "", "");
    update(&mut dangling, &[(6, 0, Some("<< /Ref 90 0 R >>"))], 20);
    assert!(VerifiedBase::new(dangling, LIMITS).is_err());
}

#[test]
fn revision_markers_inside_page_content_are_not_boundaries() {
    let mut pdf = fixture(false, 0, "", "");
    let content = "BT (startxref\n17\n%%EOF\n) Tj ET";
    let stream = format!(
        "<< /Length {} >>\nstream\n{content}\nendstream",
        content.len()
    );
    update(&mut pdf, &[(4, 0, Some(&stream))], 6);
    VerifiedBase::new(pdf, LIMITS).unwrap();
}

#[test]
fn bypassed_and_detached_certifications_are_rejected() {
    let mut pdf = fixture(false, 0, "", "");
    let unsigned = last_xref(&pdf);
    certification(&mut pdf, 20, "");
    VerifiedBase::new(pdf.clone(), LIMITS).unwrap();
    let mut detached = pdf.clone();
    update(
        &mut detached,
        &[
            (1, 2, Some("<< /Type /Catalog /Pages 2 0 R >>")),
            (8, 0, Some("null")),
        ],
        20,
    );
    assert!(VerifiedBase::new(detached, LIMITS).is_err());
    append(
        &mut pdf,
        &[(20, 0, Some("(unsigned)"))],
        21,
        &format!("/Prev {unsigned}"),
    );
    assert!(VerifiedBase::new(pdf, LIMITS).is_err());
}

#[test]
fn signature_gap_must_be_the_unique_direct_contents_token() {
    for key in ["Decoy", "Contents", "Cont#65nts"] {
        let mut pdf = fixture(false, 0, "", "");
        certification(&mut pdf, 20, &format!("/{key} {HEX}"));
        assert!(VerifiedBase::new(pdf, LIMITS).is_err());
    }
    let mut pdf = fixture(false, 0, "", "");
    certification(&mut pdf, 20, &format!("/Decoy {HEX}"));
    let at = pdf
        .windows(HEX.len())
        .position(|p| p == HEX.as_bytes())
        .unwrap();
    pdf[at..at + HEX.len()].copy_from_slice(b"5 6 R       ");
    assert!(VerifiedBase::new(pdf, LIMITS).is_err());
}

#[test]
fn trailer_identity_prev_and_historical_generation() {
    let base = fixture(false, 0, ID, "");
    let prev = last_xref(&base);
    for trailer in [
        format!("/Prev {prev}-4 {ID}"),
        format!("/Prev {prev}"),
        format!("/Prev {prev} /ID [<FF> (B)]"),
    ] {
        let mut pdf = base.clone();
        append(&mut pdf, &[(6, 0, Some("null"))], 7, &trailer);
        assert!(VerifiedBase::new(pdf, LIMITS).is_err());
    }
    let mut pdf = base;
    append(
        &mut pdf,
        &[(6, 0, Some("(new)"))],
        7,
        &format!("/Prev {prev} /ID [<00FF0180> (changed)]"),
    );
    VerifiedBase::new(pdf, LIMITS).unwrap();

    let mut pdf = fixture(false, 0, "", "");
    update(&mut pdf, &[(6, 0, Some("(old generation)"))], 7);
    update(&mut pdf, &[(6, 1, None)], 7);
    update(&mut pdf, &[(6, 1, Some("(new generation)"))], 7);
    let base = VerifiedBase::new(pdf.clone(), LIMITS).unwrap();
    prepare(&base, &plan(0), HexCapacity::KiB32).unwrap();
    let pos = pdf.windows(7).position(|p| p == b"6 0 obj").unwrap();
    pdf[pos + 2] = b'1';
    assert!(VerifiedBase::new(pdf, LIMITS).is_err());
}

#[test]
fn compressed_row_must_select_its_own_member() {
    for (index, extra) in [
        (0u16, ""),
        (1, ""),
        (2, ""),
        (0, "/Extra [<< /Key 1 /K#65y 2 >>]"),
    ] {
        let mut pdf = b"%PDF-1.7\n".to_vec();
        let objects = format!("1 0 2 34 << /Type /Catalog /Pages 2 0 R >> << /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 500 600] {extra} >>");
        let stream = pdf.len() as u32;
        pdf.extend(format!("4 0 obj\n<< /Type /ObjStm /N 2 /First 9 /Length {} >>\nstream\n{objects}\nendstream\nendobj\n",objects.len()).bytes());
        let page = pdf.len() as u32;
        pdf.extend(b"3 0 obj\n<< /Type /Page /Parent 2 0 R >>\nendobj\n");
        let xref = pdf.len() as u32;
        pdf.extend(
            b"5 0 obj\n<< /Type /XRef /Root 1 0 R /Size 6 /W [1 4 2] /Length 42 >>\nstream\n",
        );
        for (kind, offset, member) in [
            (0, 0, 65535),
            (2, 4, index),
            (2, 4, 1),
            (1, page, 0),
            (1, stream, 0),
            (1, xref, 0),
        ] {
            pdf.push(kind);
            pdf.extend(offset.to_be_bytes());
            pdf.extend(member.to_be_bytes());
        }
        pdf.extend(format!("\nendstream\nendobj\nstartxref\n{xref}\n%%EOF\n").bytes());
        assert_eq!(
            VerifiedBase::new(pdf, LIMITS).is_ok(),
            index == 0 && extra.is_empty()
        );
    }
}

#[test]
fn page_and_annotation_actions_are_never_carried_into_signing() {
    for trigger in [
        "/AA << /O << /S /Hide /T (x) >> >>",
        "/A 7 0 R",
        "/OpenAction << /S /Named /N /Print >>",
    ] {
        let mut pdf = fixture(false, 0, "", "");
        let page = format!("<< /Type /Page /Parent 2 0 R {trigger} >>");
        update(&mut pdf, &[(3, 4, Some(&page))], 8);
        assert!(VerifiedBase::new(pdf, LIMITS).is_err());
    }
    let mut pdf = fixture(false, 0, "", "");
    update(
        &mut pdf,
        &[
            (
                3,
                4,
                Some("<< /Type /Page /Parent 2 0 R /Annots [6 0 R] >>"),
            ),
            (
                6,
                0,
                Some("<< /Subtype /Link /A << /S /GoTo /Next << /S /Hide >> >> >>"),
            ),
        ],
        7,
    );
    assert!(VerifiedBase::new(pdf, LIMITS).is_err());
}

#[test]
fn imported_widget_requires_visibility_print_and_unique_page() {
    for (flags, duplicate) in [
        (4, false),
        (1, false),
        (2, false),
        (32, false),
        (6, false),
        (36, false),
        (0, false),
        (4, true),
    ] {
        let mut pdf = fixture(false, 0, "", "");
        let widget = format!("<< /FT /Sig /Subtype /Widget /T (r0.sig) /P 3 4 R /Rect [30 420 150 480] /F {flags} >>");
        let second = if duplicate { "[6 0 R]" } else { "[]" };
        let page = format!("<< /Type /Page /Parent 2 0 R /Annots {second} >>");
        update(&mut pdf,&[
            (1,2,Some("<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R] >> >>")),
            (2,0,Some("<< /Type /Pages /Count 2 /Kids [3 4 R 7 0 R] /MediaBox [0 0 500 600] /CropBox [10 20 410 520] >>")),
            (3,4,Some("<< /Type /Page /Parent 2 0 R /Annots [6 0 R] >>")),
            (6,0,Some(&widget)),(7,0,Some(&page)),
        ],8);
        let result = VerifiedBase::new(pdf, LIMITS)
            .and_then(|base| prepare(&base, &plan(0), HexCapacity::KiB32));
        assert_eq!(result.is_ok(), flags == 4 && !duplicate);
    }
}

#[test]
fn clipped_crop_and_raw_rotation_are_checked_before_placement() {
    for rotation in [0, 45] {
        let mut pdf = fixture(false, 0, "", "");
        let parent = format!("<< /Type /Pages /Kids [3 4 R] /Count 1 /MediaBox [0 0 500 600] /CropBox [-50 0 500 600] /Rotate {rotation} >>");
        update(
            &mut pdf,
            &[
                (2, 0, Some(&parent)),
                (3, 4, Some("<< /Type /Page /Parent 2 0 R >>")),
            ],
            6,
        );
        let base = VerifiedBase::new(pdf, LIMITS).unwrap();
        let result = prepare(&base, &plan(0), HexCapacity::KiB32);
        if rotation == 0 {
            assert!(
                String::from_utf8_lossy(result.unwrap().bytes()).contains("/Rect [20 500 140 560]")
            );
        } else {
            assert!(result.is_err());
        }
    }
    let base = VerifiedBase::new(fixture(false, 37, "", ""), LIMITS).unwrap();
    assert!(prepare(&base, &plan(0), HexCapacity::KiB32).is_err());
}

#[test]
fn recovered_pages_cannot_bypass_reachability() {
    let mut pdf = fixture(false, 0, "", "");
    // Hayro can recover page 3 via its Contents even though the catalog
    // no longer reaches it, and still resolve the older generation of 4.
    update(
        &mut pdf,
        &[
            (
                2,
                0,
                Some("<< /Type /Pages /Count 1 /MediaBox [0 0 500 600] >>"),
            ),
            (4, 1, None),
        ],
        6,
    );
    assert!(VerifiedBase::new(pdf, LIMITS).is_err());
}

#[test]
fn page_tree_requires_unique_children_and_exact_subtree_counts() {
    for (kids, count, allowed) in [
        ("7 0 R 3 4 R", 2, true),
        ("7 0 R 3 4 R", 1, false),
        ("7 0 R 3 4 R 7 0 R", 2, false),
        ("7 0 R 3 4 R 2 0 R", 2, false),
        ("7 0 R 3 0 R", 2, false),
    ] {
        let mut pdf = fixture(false, 0, "", "");
        let branch = format!("<< /Type /Pages /Parent 2 0 R /Count {count} /Kids [{kids}] >>");
        update(
            &mut pdf,
            &[
                (
                    2,
                    0,
                    Some("<< /Type /Pages /Count 2 /Kids [6 0 R] /MediaBox [0 0 500 600] >>"),
                ),
                (3, 4, Some("<< /Type /Page /Parent 6 0 R >>")),
                (6, 0, Some(&branch)),
                (7, 0, Some("<< /Type /Page /Parent 6 0 R >>")),
            ],
            8,
        );
        assert_eq!(VerifiedBase::new(pdf, LIMITS).is_ok(), allowed, "{branch}");
    }
}

#[test]
fn duplicate_contents_cannot_hide_a_freed_reference() {
    let mut pdf = fixture(false, 0, "", "");
    update(
        &mut pdf,
        &[
            (
                3,
                4,
                Some("<< /Type /Page /Parent 2 0 R /Contents 6 0 R /Contents 4 0 R >>"),
            ),
            (4, 1, None),
            (6, 0, Some("<< /Length 0 >>\nstream\n\nendstream")),
        ],
        7,
    );
    assert!(matches!(VerifiedBase::new(pdf, LIMITS),
        Err(wathaeq_core::Error::InvalidPdf(msg)) if msg.contains("duplicate")));
}

#[test]
fn duplicate_direct_outline_links_cannot_hide_actions() {
    for key in ["First", "F#69rst"] {
        let mut pdf = fixture(false, 0, "", "");
        let catalog =
            format!("<< /Type /Catalog /Pages 2 0 R /Outlines << /First 6 0 R /{key} 7 0 R >> >>");
        update(
            &mut pdf,
            &[
                (1, 2, Some(&catalog)),
                (6, 0, Some("<< /Title (first) /Dest [3 4 R /Fit] >>")),
                (
                    7,
                    0,
                    Some("<< /Title (hidden) /A << /S /Hide /T (r0.sig) >> >>"),
                ),
            ],
            8,
        );
        assert!(matches!(VerifiedBase::new(pdf, LIMITS),
            Err(wathaeq_core::Error::InvalidPdf(msg)) if msg.contains("duplicate")));
    }
}

#[test]
fn unchanged_objects_cannot_keep_freed_or_superseded_references() {
    for number in [2, 4] {
        let mut pdf = fixture(false, 0, "", "");
        update(&mut pdf, &[(number, 1, None)], 6);
        assert!(VerifiedBase::new(pdf, LIMITS).is_err());
    }
    // Check both edges even if the live generation was visited first.
    let mut pdf = fixture(false, 0, "", "");
    update(&mut pdf, &[(6, 0, Some("null"))], 7);
    update(&mut pdf, &[(6, 1, None)], 7);
    update(
        &mut pdf,
        &[
            (
                3,
                4,
                Some("<< /Type /Page /Parent 2 0 R /Resources << /X [6 1 R 6 0 R] >> >>"),
            ),
            (6, 1, Some("null")),
        ],
        7,
    );
    assert!(VerifiedBase::new(pdf, LIMITS).is_err());
}

#[test]
fn first_free_row_cannot_seed_an_arbitrary_generation() {
    for generation in [0, 1, 42, u16::MAX] {
        let mut pdf = fixture(false, 0, "", "");
        update(&mut pdf, &[(6, generation, None)], 7);
        assert_eq!(
            VerifiedBase::new(pdf.clone(), LIMITS).is_ok(),
            matches!(generation, 0 | u16::MAX)
        );
        update(&mut pdf, &[(6, generation, Some("(reused)"))], 7);
        assert_eq!(VerifiedBase::new(pdf, LIMITS).is_ok(), generation == 0);
    }
}

#[test]
fn generation_changes_require_free_then_reuse() {
    let mut pdf = fixture(false, 0, "", "");
    update(&mut pdf, &[(6, 0, Some("(old)"))], 7);
    for row in [
        (6, 1, Some("(new)")),
        (6, 0, None),
        (6, 2, None),
        (7, 1, Some("null")),
    ] {
        let mut bad = pdf.clone();
        update(&mut bad, &[row], 8);
        assert!(VerifiedBase::new(bad, LIMITS).is_err());
    }
    update(&mut pdf, &[(6, 1, None)], 7);
    for body in [None, Some("(wrong generation)")] {
        let mut bad = pdf.clone();
        update(&mut bad, &[(6, 2, body)], 7);
        assert!(VerifiedBase::new(bad, LIMITS).is_err());
    }
    update(&mut pdf, &[(6, 1, None)], 7);
    update(&mut pdf, &[(6, 1, Some("(reused)"))], 7);
    VerifiedBase::new(pdf, LIMITS).unwrap();
}

#[test]
fn outline_siblings_are_allowed_but_bookmark_actions_are_rejected() {
    for (entry, allowed) in [
        ("/Dest [3 4 R /Fit]", true),
        (
            "/A << /S /GoTo /D [3 4 R /Fit] /Next << /S /Hide /T (r0.sig) >> >>",
            false,
        ),
        ("/A << /S /GoTo /D [3 4 R /Fit] >>", false),
        ("/A 4 0 R", false),
    ] {
        let mut pdf = fixture(false, 0, "", "");
        let item = format!("<< /Title (child) /Parent 8 0 R {entry} >>");
        update(
            &mut pdf,
            &[
                (
                    1,
                    2,
                    Some("<< /Type /Catalog /Pages 2 0 R /Outlines 6 0 R >>"),
                ),
                (6, 0, Some("<< /Type /Outlines /First 7 0 R /Last 8 0 R >>")),
                (7, 0, Some("<< /Title (first) /Parent 6 0 R /Next 8 0 R >>")),
                (
                    8,
                    0,
                    Some(
                        "<< /Title (second) /Parent 6 0 R /Prev 7 0 R /First 9 0 R /Last 9 0 R >>",
                    ),
                ),
                (9, 0, Some(&item)),
            ],
            10,
        );
        assert_eq!(VerifiedBase::new(pdf, LIMITS).is_ok(), allowed, "{entry}");
    }
}

#[test]
fn classic_rows_and_headers_must_match_the_fixed_stride_parser() {
    let pdf = String::from_utf8(fixture(false, 0, "", "")).unwrap();
    for (ending, allowed) in [
        ("\n", false),
        (" \r\n", false),
        ("\t\n", false),
        ("\r\n", true),
        (" \n", true),
        ("\r ", true),
        (" \r", true),
    ] {
        let bytes = pdf.replace(" \n", ending).into_bytes();
        assert_eq!(
            VerifiedBase::new(bytes, LIMITS).is_ok(),
            allowed,
            "{ending:?}"
        );
    }
    for header in ["0  6\n", "0\t6\n", "0 6 ", "0 6 % comment\n"] {
        let bytes = pdf
            .replace("xref\n0 6\n", &format!("xref\n{header}"))
            .into_bytes();
        assert!(VerifiedBase::new(bytes, LIMITS).is_err());
    }
}

#[test]
fn compressed_blank_widget_is_rejected_on_import() {
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut rows = vec![(0u8, 0u32, 65535u16)];
    for body in [
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 500 600] >>",
        "<< /Type /Page /Parent 2 0 R /Annots [4 0 R] >>",
    ] {
        let n = rows.len();
        rows.push((1, pdf.len() as u32, 0));
        pdf.extend(format!("{n} 0 obj\n{body}\nendobj\n").bytes());
    }
    let member =
        "4 0 << /FT /Sig /Subtype /Widget /F 4 /P 3 0 R /T (r1.sig) /Rect [20 430 140 490] >>";
    rows.push((2, 5, 0));
    rows.push((1, pdf.len() as u32, 0));
    pdf.extend(format!("5 0 obj\n<< /Type /ObjStm /N 1 /First 4 /Length {} >>\nstream\n{member}\nendstream\nendobj\n", member.len()).bytes());
    let xref = pdf.len();
    rows.push((1, xref as u32, 0));
    pdf.extend(b"6 0 obj\n<< /Type /XRef /Root 1 0 R /Size 7 /W [1 4 2] /Length 49 >>\nstream\n");
    for (kind, offset, index) in rows {
        pdf.push(kind);
        pdf.extend(offset.to_be_bytes());
        pdf.extend(index.to_be_bytes());
    }
    pdf.extend(format!("\nendstream\nendobj\nstartxref\n{xref}\n%%EOF\n").bytes());
    assert!(
        matches!(VerifiedBase::new(pdf, LIMITS), Err(wathaeq_core::Error::InvalidPdf(msg)) if msg.contains("compressed reserved"))
    );
}

#[test]
fn approval_accepts_equivalent_real_and_integer_widget_coordinates() {
    let mut pdf = fixture(false, 0, "", "");
    certification_with_rect(&mut pdf, 9, "", "30.0 350.0 150.0 410.0");
    let base = VerifiedBase::new(pdf, LIMITS).unwrap();
    let approval = finish(prepare(&base, &plan(1), HexCapacity::KiB32).unwrap(), DER);
    VerifiedBase::new(approval.bytes.clone(), LIMITS).unwrap();
    let mut changed = approval.bytes;
    let rect = b"[30 350 150 410]";
    let pos = changed
        .windows(rect.len())
        .rposition(|s| s == rect)
        .unwrap();
    changed[pos + 2] = b'1';
    assert!(VerifiedBase::new(changed, LIMITS).is_err());
}

#[test]
fn approval_preserves_sub_micro_point_widget_coordinates() {
    let mut pdf = fixture(false, 0, "", "");
    certification_with_rect(&mut pdf, 9, "", "30.0000005 350.0 150.0 410.0");
    let prefix = pdf.len();
    let base = VerifiedBase::new(pdf, LIMITS).unwrap();
    let approval = finish(prepare(&base, &plan(1), HexCapacity::KiB32).unwrap(), DER);
    assert!(String::from_utf8_lossy(&approval.bytes[prefix..])
        .contains("/Rect [30.0000005 350 150 410]"));
    VerifiedBase::new(approval.bytes, LIMITS).unwrap();
}

#[test]
fn unrelated_page_parent_cannot_hide_inherited_rotation() {
    let mut pdf = fixture(false, 0, "", "");
    update(
        &mut pdf,
        &[
            (
                2,
                0,
                Some(
                    "<< /Type /Pages /Count 1 /Kids [3 4 R] /MediaBox [0 0 500 600] /Rotate 45 >>",
                ),
            ),
            (3, 4, Some("<< /Type /Page /Parent 6 0 R >>")),
            (6, 0, Some("<< /Title (unrelated) >>")),
        ],
        7,
    );
    assert!(matches!(VerifiedBase::new(pdf, LIMITS),
        Err(wathaeq_core::Error::InvalidPdf(msg)) if msg.contains("Parent mismatch")));
}

#[test]
fn cyclic_page_parents_cannot_hide_inherited_rotation() {
    let mut pdf = fixture(false, 0, "", "");
    update(&mut pdf, &[
        (2, 0, Some("<< /Type /Pages /Count 1 /Kids [3 4 R] /MediaBox [0 0 500 600] /Parent 2 0 R >>")),
        (3, 4, Some("<< /Type /Page /Parent 2 0 R >>")),
    ], 6);
    assert!(matches!(VerifiedBase::new(pdf, LIMITS),
        Err(wathaeq_core::Error::InvalidPdf(msg)) if msg.contains("root has a Parent")));
}

#[test]
fn inherited_rotation_beyond_the_depth_limit_fails_closed() {
    let limits = Limits {
        max_depth: 8,
        ..LIMITS
    };
    let mut pdf = fixture(false, 0, "", "");
    let ancestors: Vec<_> = (6..=13)
        .map(|id| {
            let parent = if id == 6 { 2 } else { id - 1 };
            let kid = if id == 13 {
                "3 4 R".to_owned()
            } else {
                format!("{} 0 R", id + 1)
            };
            (
                id,
                format!("<< /Type /Pages /Parent {parent} 0 R /Kids [{kid}] /Count 1 >>"),
            )
        })
        .collect();
    let mut rows = vec![
        (
            2,
            0,
            Some("<< /Type /Pages /Count 1 /Kids [6 0 R] /Rotate 45 >>"),
        ),
        (
            3,
            4,
            Some("<< /Type /Page /Parent 13 0 R /MediaBox [0 0 500 600] >>"),
        ),
    ];
    rows.extend(
        ancestors
            .iter()
            .map(|(id, body)| (*id, 0, Some(body.as_str()))),
    );
    update(&mut pdf, &rows, 14);
    assert!(matches!(VerifiedBase::new(pdf, limits),
        Err(wathaeq_core::Error::BudgetExceeded(msg)) if msg.contains("inheritance depth")));
}

#[test]
fn stamp_must_fit_the_document_wide_stream_budget() {
    let limits = Limits {
        max_total_decompressed_bytes: 65536,
        ..LIMITS
    };
    let mut pdf = fixture(false, 0, "", "");
    let content = " ".repeat(65536 - 256);
    let stream = format!(
        "<< /Length {} >>\nstream\n{content}\nendstream",
        content.len()
    );
    update(
        &mut pdf,
        &[
            (
                2,
                0,
                Some("<< /Type /Pages /Count 2 /Kids [3 4 R 6 0 R] /MediaBox [0 0 500 600] >>"),
            ),
            (
                6,
                0,
                Some("<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>"),
            ),
            (7, 0, Some(&stream)),
        ],
        8,
    );
    let base = VerifiedBase::new(pdf, limits).unwrap();
    let mut step = plan(0);
    prepare(&base, &step, HexCapacity::KiB32).unwrap();
    let pixels: Vec<u8> = (0..1024u32)
        .flat_map(|i| [i as u8, (i >> 2) as u8, (i >> 4) as u8, 255])
        .collect();
    step.appearance.stamp_png = Some(encode_png(32, 32, &pixels).unwrap());
    let single = VerifiedBase::new(fixture(false, 0, "", ""), limits).unwrap();
    prepare(&single, &step, HexCapacity::KiB32).unwrap();
    assert!(
        matches!(prepare(&base, &step, HexCapacity::KiB32), Err(wathaeq_core::Error::BudgetExceeded(msg)) if msg.contains("signed document"))
    );
}

#[test]
fn approval_respects_signature_dictionary_depth_limit() {
    let mut pdf = fixture(false, 0, "", "");
    certification_with_rect(&mut pdf, 9, "", "30 350 150 410");
    let tight = Limits {
        max_depth: 10,
        ..LIMITS
    };
    let base = VerifiedBase::new(pdf.clone(), tight).unwrap();
    assert!(matches!(
        prepare(&base, &plan(1), HexCapacity::KiB32),
        Err(wathaeq_core::Error::BudgetExceeded(_))
    ));

    let enough = Limits {
        max_depth: 12,
        ..LIMITS
    };
    let base = VerifiedBase::new(pdf, enough).unwrap();
    let approval = finish(prepare(&base, &plan(1), HexCapacity::KiB32).unwrap(), DER);
    VerifiedBase::new(approval.bytes, enough).unwrap();
}

#[test]
fn overflowing_widget_number_is_rejected_on_import() {
    let mut pdf = fixture(false, 0, "", "");
    let huge = format!("1{}", "0".repeat(309));
    let blank = format!(
        "<< /FT /Sig /Subtype /Widget /F 4 /P 3 4 R /T (r1.sig) /Rect [30 350 150 410] /Overflow {huge} >>"
    );
    let sig = format!(
        "<< /Type /Sig /Reference [<< /TransformMethod /DocMDP /TransformParams << /V /1.2 /P 2 >> >>] {PLACEHOLDER} /Contents {HEX} >>"
    );
    update(
        &mut pdf,
        &[
            (
                1,
                2,
                Some("<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R 7 0 R] >> /Perms << /DocMDP 8 0 R >> >>"),
            ),
            (
                3,
                4,
                Some("<< /Type /Page /Parent 2 0 R /Annots [6 0 R 7 0 R] >>"),
            ),
            (
                6,
                0,
                Some("<< /FT /Sig /Subtype /Widget /F 4 /P 3 4 R /T (r0.sig) /Rect [20 400 140 460] /V 8 0 R >>"),
            ),
            (7, 0, Some(&blank)),
            (8, 0, Some(&sig)),
        ],
        9,
    );
    patch_gap(&mut pdf);
    assert!(matches!(
        VerifiedBase::new(pdf, LIMITS),
        Err(wathaeq_core::Error::InvalidPdf(msg)) if msg.contains("non-finite")
    ));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn offline_signatures_round_trip_and_reject_changes() {
    use certificate::*;
    use std::process::Command;
    let dir = tempfile::tempdir().unwrap();
    let pem = dir.path().join("leaf.pem");
    let private = dir.path().join("private.pem");
    let openssl = |args: &[&str]| {
        assert!(Command::new("openssl")
            .current_dir(dir.path())
            .args(args)
            .status()
            .unwrap()
            .success());
    };
    openssl(&[
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-days",
        "2",
        "-subj",
        "/CN=Local Root",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-keyout",
        "root.pem",
        "-out",
        "ca.pem",
    ]);
    for algorithm in ["rsa:2048", "ec"] {
        let mut cmd = Command::new("openssl");
        cmd.args(["req", "-x509", "-nodes", "-newkey", algorithm]);
        if algorithm == "ec" {
            cmd.args(["-pkeyopt", "ec_paramgen_curve:P-256"]);
        }
        assert!(cmd
            .args([
                "-subj",
                "/CN=Offline",
                "-days",
                "2",
                "-addext",
                "basicConstraints=CA:FALSE",
                "-keyout"
            ])
            .arg(&private)
            .arg("-out")
            .arg(&pem)
            .status()
            .unwrap()
            .success());
        let mut pdf = sign(
            fixture(false, 0, "", ""),
            &pem,
            &private,
            "review",
            "here",
            false,
        )
        .unwrap();
        let report = check(&pdf, None, false).unwrap();
        assert!(report.contains("Digest and signature passed"));
        assert!(report.contains("Self-issued"));
        assert!(!report.contains("Valid"));
        assert!(check(&pdf, None, true).unwrap().contains("ذاتية"));
        openssl(&[
            "req",
            "-new",
            "-key",
            "private.pem",
            "-subj",
            "/CN=Leaf",
            "-out",
            "request.csr",
        ]);
        std::fs::write(
            dir.path().join("leaf.cnf"),
            "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n",
        )
        .unwrap();
        openssl(&[
            "x509",
            "-req",
            "-extfile",
            "leaf.cnf",
            "-in",
            "request.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "root.pem",
            "-set_serial",
            "2",
            "-days",
            "1",
            "-out",
            "leaf.pem",
        ]);
        let issued = sign(
            fixture(false, 0, "", ""),
            &pem,
            &private,
            "review",
            "here",
            true,
        )
        .unwrap();
        assert!(check(&issued, None, false)
            .unwrap()
            .contains("Unknown issuer"));
        assert!(check(&issued, Some(&dir.path().join("ca.pem")), false)
            .unwrap()
            .contains("Trusted local chain"));
        assert!(sign(
            fixture(false, 0, "", ""),
            &pem,
            &dir.path().join("root.pem"),
            "",
            "",
            false
        )
        .is_err());
        let pos = pdf.windows(4).position(|w| w == b"0000").unwrap();
        pdf[pos] = b'F';
        assert!(check(&pdf, None, false)
            .unwrap()
            .contains("Digest mismatch"));
    }
}

// ---- Fields that the author of the document placed ------------------------------------------

/// A document with fields, which are objects 6 and up.
fn authored(top: &str, annots: &str, fields: &[String]) -> Vec<u8> {
    let mut pdf = fixture(false, 0, "", "");
    let catalog = format!("<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [{top}] >> >>");
    let page =
        format!("<< /Type /Page /Parent 2 0 R /Contents 4 0 R /UserUnit 2 /Annots [{annots}] >>");
    let mut rows = vec![(1, 2, Some(catalog.as_str())), (3, 4, Some(page.as_str()))];
    for (i, body) in fields.iter().enumerate() {
        rows.push((i as u32 + 6, 0, Some(body.as_str())));
    }
    update(&mut pdf, &rows, fields.len() as u32 + 6);
    pdf
}

/// An empty signature field with its box, `up` points above the bottom of the page.
fn blank(name: &str, up: u32, extra: &str) -> String {
    let top = up + 60;
    format!("<< /Type /Annot /Subtype /Widget /FT /Sig /T {name} /F 4 /P 3 4 R /Rect [30 {up} 150 {top}] {extra} >>")
}

fn utf16(text: &str) -> String {
    let hex: String = text.encode_utf16().map(|u| format!("{u:04X}")).collect();
    format!("<FEFF{hex}>")
}

const LOOK: &str =
    "<< /Type /XObject /Subtype /Form /BBox [0 0 120 60] /Length 3 >>\nstream\nq Q\nendstream";

fn slots(pdf: &[u8]) -> Vec<SignatureSlot> {
    Document::open(pdf.to_vec(), LIMITS)
        .unwrap()
        .signature_slots()
}

fn fill(pdf: &[u8], slot: &SignatureSlot) -> wathaeq_core::Result<PreparedRevision> {
    let base = VerifiedBase::new(pdf.to_vec(), LIMITS)?;
    prepare_slot(
        &base,
        slot,
        TIME,
        Appearance::default(),
        SignatureStatement::default(),
        HexCapacity::KiB32,
    )
}

#[test]
fn inherited_signature_type_and_separate_widget_are_discovered() {
    let pdf = authored(
        "6 0 R",
        "8 0 R",
        &[
            "<< /FT /Sig /T (group) /Kids [7 0 R] >>".into(),
            "<< /T (one) /Parent 6 0 R /Kids [8 0 R] >>".into(),
            "<< /Type /Annot /Subtype /Widget /Parent 7 0 R /F 4 /P 3 4 R /Rect [30 420 150 480] >>"
                .into(),
        ],
    );
    let found = slots(&pdf);
    let [slot] = &found[..] else {
        panic!("{found:?}")
    };
    assert_eq!((slot.name.as_str(), slot.page), ("group.one", 0));
    assert_eq!((slot.field, slot.widget), ((7, 0), (8, 0)));
    let r = slot.rect;
    for (is, wanted) in [(r.x, 20.), (r.y, 40.), (r.w, 120.), (r.h, 60.)] {
        assert!((is - wanted).abs() < 0.01, "{r:?}");
    }
    assert!(slot.is_open());

    let signed = finish(fill(&pdf, slot).unwrap(), DER);
    let tail = String::from_utf8_lossy(&signed.bytes[pdf.len()..]).into_owned();
    let object = |id: &str| {
        let start = tail.find(&format!("\n{id} 0 obj")).unwrap();
        tail[start..].split("endobj").next().unwrap().to_owned()
    };
    // The value belongs to the field and the picture to its box, which stays where it was.
    assert!(object("7").contains("/V ") && !object("7").contains("/AP"));
    assert!(object("8").contains("/AP") && !object("8").contains("/V "));
    assert!(object("8").contains("/Rect [30 420 150 480]"));
    assert!(!tail.contains("\n6 0 obj"));
    VerifiedBase::new(signed.bytes.clone(), LIMITS).unwrap();
    let after = slots(&signed.bytes);
    assert!(after[0].signed && !after[0].is_open());
    let report = inspect_signatures(&signed.bytes, LIMITS).unwrap();
    assert_eq!(
        report.signatures[0].field_name.as_deref(),
        Some("group.one")
    );
    assert_eq!(
        report.signatures[0].structural_integrity,
        VerificationStatus::Valid
    );
}

#[test]
fn arabic_qualified_field_name_round_trips() {
    let group = format!("<< /FT /Sig /T {} /Kids [7 0 R] >>", utf16("عقد"));
    let pdf = authored(
        "6 0 R",
        "7 0 R",
        &[group, blank(&utf16("توقيع المدير"), 420, "/Parent 6 0 R")],
    );
    let field = slots(&pdf).remove(0);
    assert_eq!(field.name, "عقد.توقيع المدير");
    let signed = finish(fill(&pdf, &field).unwrap(), DER);
    let report = inspect_signatures(&signed.bytes, LIMITS).unwrap();
    assert_eq!(
        report.signatures[0].field_name.as_deref(),
        Some("عقد.توقيع المدير")
    );
    VerifiedBase::new(signed.bytes, LIMITS).unwrap();

    // A new field can have such a name too, and a later one does not lose its lock.
    let base = VerifiedBase::new(fixture(false, 0, "", ""), LIMITS).unwrap();
    let mut first = plan(0);
    first.slot.name = "الطرف الأول".into();
    first.reserve = vec![FieldSlot {
        name: "الطرف الثاني".into(),
        ..slot(1)
    }];
    let signed = finish(prepare(&base, &first, HexCapacity::KiB32).unwrap(), DER);
    let found = slots(&signed.bytes);
    assert_eq!(found.len(), 2);
    assert!(found.iter().any(|s| s.name == "الطرف الأول" && s.signed));
    let open = found.iter().find(|s| s.is_open()).unwrap();
    assert_eq!(open.name, "الطرف الثاني");
    let signed = finish(fill(&signed.bytes, open).unwrap(), DER);
    let report = inspect_signatures(&signed.bytes, LIMITS).unwrap();
    assert_eq!(report.signatures.len(), 2);
    assert_eq!(
        report.signatures[0].later_changes,
        ChangeClassification::AllowedFormOrSignature
    );
}

#[test]
fn existing_appearance_is_replaced_only_on_selected_widget() {
    let pdf = authored(
        "6 0 R 7 0 R",
        "6 0 R 7 0 R",
        &[
            blank("(one)", 420, "/AP << /N 8 0 R >>"),
            blank("(two)", 320, "/AP << /N 8 0 R >>"),
            LOOK.into(),
        ],
    );
    let found = slots(&pdf);
    let signed = finish(fill(&pdf, &found[0]).unwrap(), DER);
    let tail = String::from_utf8_lossy(&signed.bytes[pdf.len()..]).into_owned();
    // Neither the other field nor the picture that both of them had is written again.
    assert!(tail.contains("\n6 0 obj"));
    assert!(!tail.contains("\n7 0 obj") && !tail.contains("\n8 0 obj"));
    assert!(!tail.contains("/AP << /N 8 0 R >>"));

    let found = slots(&signed.bytes);
    let open = found.iter().find(|s| s.name == "two").unwrap();
    let both = finish(fill(&signed.bytes, open).unwrap(), DER);
    let report = inspect_signatures(&both.bytes, LIMITS).unwrap();
    assert_eq!(
        report.signatures[0].later_changes,
        ChangeClassification::AllowedFormOrSignature
    );
    VerifiedBase::new(both.bytes, LIMITS).unwrap();
}

#[test]
fn locked_signed_and_stale_slots_cannot_be_reused() {
    let lock = "/Lock << /Type /SigFieldLock /Action /All >>";
    let pdf = authored(
        "6 0 R 7 0 R 8 0 R 9 0 R 10 0 R",
        "6 0 R 7 0 R 8 0 R 9 0 R 10 0 R",
        &[
            blank("(open)", 420, ""),
            blank("(fixed)", 350, "/Ff 1"),
            blank("(lock)", 280, lock),
            blank("(seed)", 210, "/SV << /Type /SV /Ff 1 >>"),
            blank("(other)", 140, ""),
        ],
    );
    let found = slots(&pdf);
    let open: Vec<_> = found.iter().map(SignatureSlot::is_open).collect();
    assert_eq!(open, [true, false, false, false, true]);
    for slot in &found {
        // What the list says is checked again: nobody can open a slot by saying so.
        assert_eq!(fill(&pdf, slot).is_ok(), slot.is_open(), "{}", slot.name);
        let mut claimed = slot.clone();
        claimed.locked = false;
        assert_eq!(fill(&pdf, &claimed).is_ok(), slot.is_open());
    }
    let mut moved = found[0].clone();
    moved.rect.x += 1.;
    assert!(fill(&pdf, &moved).is_err());
    let mut elsewhere = found[0].clone();
    elsewhere.widget = found[4].widget;
    assert!(fill(&pdf, &elsewhere).is_err());

    let signed = finish(fill(&pdf, &found[0]).unwrap(), DER).bytes;
    // The list from before the signature is no longer good.
    assert!(fill(&signed, &found[0]).is_err());
    let now = slots(&signed);
    assert!(now[0].signed && fill(&signed, &now[0]).is_err());
    assert!(now[4].is_open() && fill(&signed, &now[4]).is_ok());
}

/// A certificate for one person, good for two days, and its key.
#[cfg(not(target_arch = "wasm32"))]
struct Signer {
    dir: tempfile::TempDir,
}

#[cfg(not(target_arch = "wasm32"))]
impl Signer {
    fn new(name: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let made = std::process::Command::new("openssl")
            .current_dir(dir.path())
            .args(["req", "-x509", "-nodes", "-days", "2", "-newkey", "ec"])
            .args(["-pkeyopt", "ec_paramgen_curve:P-256", "-subj"])
            .arg(format!("/CN={name}"))
            .args(["-addext", "basicConstraints=critical,CA:FALSE"])
            .args(["-keyout", "key.pem", "-out", "cert.pem"])
            .status()
            .unwrap();
        assert!(made.success());
        Self { dir }
    }
    fn cert(&self) -> std::path::PathBuf {
        self.dir.path().join("cert.pem")
    }
    fn sign(&self, pdf: &[u8], slot: &SignatureSlot, statement: SignatureStatement<'_>) -> Vec<u8> {
        certificate::sign_with(
            pdf.to_vec(),
            &self.cert(),
            &self.dir.path().join("key.pem"),
            certificate::SignRequest {
                target: certificate::SignatureTarget::Slot(slot),
                statement,
                appearance: Appearance::default(),
            },
        )
        .unwrap()
    }
}

/// The CMS of a signature, without the zeros that fill its space.
#[cfg(not(target_arch = "wasm32"))]
fn cms(pdf: &[u8], [_, a, b, _]: [usize; 4]) -> Vec<u8> {
    let digits = std::str::from_utf8(&pdf[a + 1..b - 1]).unwrap();
    let mut der: Vec<u8> = (0..digits.len() / 2)
        .map(|i| u8::from_str_radix(&digits[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    assert_eq!(der[..2], [0x30, 0x82]);
    der.truncate(4 + usize::from(u16::from_be_bytes([der[2], der[3]])));
    der
}

fn two_slots() -> Vec<u8> {
    authored(
        "6 0 R 7 0 R",
        "6 0 R 7 0 R",
        &[blank("(one)", 420, ""), blank("(two)", 320, "")],
    )
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn metadata_never_downgrades_cades_subfilter() {
    let signer = Signer::new("Sara");
    let pdf = two_slots();
    let slot = slots(&pdf).remove(0);
    for (reason, location) in [
        ("", ""),
        ("Approval", ""),
        ("", "Amman"),
        ("موافقة", "عمّان"),
    ] {
        let statement = SignatureStatement {
            name: "Sara",
            reason,
            location,
        };
        let signed = signer.sign(&pdf, &slot, statement);
        let tail = String::from_utf8_lossy(&signed[pdf.len()..]).into_owned();
        assert!(tail.contains("/SubFilter /ETSI.CAdES.detached"));
        assert!(!tail.contains("adbe."));
        assert_eq!(tail.contains("/Reason"), !reason.is_empty());
        assert_eq!(tail.contains("/Location"), !location.is_empty());
        let report = verify_offline(&signed, None).unwrap().document;
        let s = &report.signatures[0];
        assert_eq!(s.claims.name.as_deref(), Some("Sara"));
        assert_eq!(s.claims.reason.as_deref().unwrap_or_default(), reason);
        assert_eq!(s.claims.location.as_deref().unwrap_or_default(), location);
        assert_eq!(s.profile, PadesProfile::BB);
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn signed_attributes_include_unique_ess_cert_id_v2() {
    use rustls_pki_types::{pem::PemObject, CertificateDer};
    let signer = Signer::new("Sara");
    let pdf = two_slots();
    let signed = signer.sign(&pdf, &slots(&pdf)[0], SignatureStatement::default());
    let report = verify_offline(&signed, None).unwrap().document;
    let range = report.signatures[0].byte_range;
    let der = cms(&signed, range);
    let count = |what: &[u8]| der.windows(what.len()).filter(|w| *w == what).count();
    // id-aa-signingCertificateV2, and the hash of the certificate that follows it.
    assert_eq!(
        count(&[6, 11, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 1, 9, 16, 2, 47]),
        1
    );
    let pem = std::fs::read(signer.cert()).unwrap();
    let cert = CertificateDer::from_pem_slice(&pem).unwrap();
    assert_eq!(count(&sha256(&cert)), 1);
    // PAdES gives the time in the dictionary, and forbids it here.
    assert_eq!(count(&[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 1, 9, 5]), 0);

    // Another program sorts the attributes as DER wants them before it checks the signature.
    let dir = signer.dir.path();
    let [_, a, b, _] = range;
    std::fs::write(dir.join("cms.der"), &der).unwrap();
    std::fs::write(
        dir.join("signed.bin"),
        [&signed[..a], &signed[b..]].concat(),
    )
    .unwrap();
    let checked = std::process::Command::new("openssl")
        .current_dir(dir)
        .args(["cms", "-verify", "-binary", "-inform", "DER", "-noverify"])
        .args([
            "-in",
            "cms.der",
            "-content",
            "signed.bin",
            "-out",
            "out.bin",
        ])
        .status()
        .unwrap();
    assert!(checked.success());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn offline_signing_does_not_claim_trusted_timestamp() {
    let signer = Signer::new("Sara");
    let pdf = two_slots();
    let signed = signer.sign(&pdf, &slots(&pdf)[0], SignatureStatement::default());
    for ca in [None, Some(signer.cert())] {
        let report = verify_offline(&signed, ca.as_deref()).unwrap();
        let (s, details) = (&report.document.signatures[0], &report.details[0]);
        assert_eq!(s.crypto_integrity, VerificationStatus::Valid);
        assert_eq!(s.profile, PadesProfile::BB);
        assert_eq!(s.trusted_time, VerificationStatus::NotChecked);
        assert_eq!(s.historical_trust, VerificationStatus::NotChecked);
        assert_eq!(details.trusted_time_utc, None);
        // The time that the signer states is there, and it is no more than that.
        assert!(s.claims.time.as_deref().unwrap().starts_with("D:20"));
        assert!(!s.is_fully_verified());
        assert_ne!(report.document.overall, VerificationStatus::Valid);
    }
    let words = certificate::check(&signed, None, false).unwrap();
    assert!(words.contains("No trusted timestamp") && words.contains("PAdES-B-B"));
    assert!(!words.contains("PAdES-B-T"));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn second_signer_preserves_first_byte_range_and_signature() {
    let pdf = two_slots();
    let first = Signer::new("Sara").sign(&pdf, &slots(&pdf)[0], SignatureStatement::default());
    let before = verify_offline(&first, None).unwrap().document;
    let slot = slots(&first).remove(1);
    let both = Signer::new("Omar").sign(&first, &slot, SignatureStatement::default());
    assert!(both.starts_with(&first));
    let after = verify_offline(&both, None).unwrap();
    let [a, b] = &after.document.signatures[..] else {
        panic!("two signatures")
    };
    assert_eq!(a.byte_range, before.signatures[0].byte_range);
    assert_eq!(a.range_digest, before.signatures[0].range_digest);
    assert_eq!(
        a.later_changes,
        ChangeClassification::AllowedFormOrSignature
    );
    assert!(!a.covers_whole_document && b.covers_whole_document);
    assert_eq!(b.later_changes, ChangeClassification::NoChanges);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn signed_copy_reopens_with_both_approval_results() {
    let mut pdf = two_slots();
    for (i, name) in ["Sara", "Omar"].into_iter().enumerate() {
        let slot = slots(&pdf).remove(i);
        pdf = Signer::new(name).sign(&pdf, &slot, SignatureStatement::default());
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("signed.pdf");
    std::fs::write(&path, &pdf).unwrap();
    let pdf = std::fs::read(&path).unwrap();
    assert!(slots(&pdf).iter().all(|s| s.signed && !s.is_open()));
    let report = verify_offline(&pdf, None).unwrap();
    assert_eq!(report.details.len(), 2);
    for (s, (d, name)) in report
        .document
        .signatures
        .iter()
        .zip(report.details.iter().zip(["Sara", "Omar"]))
    {
        assert_eq!(s.crypto_integrity, VerificationStatus::Valid);
        assert_eq!(s.profile, PadesProfile::BB);
        assert_eq!(d.signer.as_deref(), Some(name));
        assert!(d.self_issued && d.active_now);
        assert_eq!(d.digest_algorithm, Some("SHA-256"));
    }
}

/// Appends validation material, if wanted, and a document timestamp that no field holds.
fn archive(pdf: &mut Vec<u8>, dss: bool) {
    let text = String::from_utf8_lossy(pdf).into_owned();
    let trailer = text.rsplit_once("trailer").unwrap().1;
    let size = trailer.split_once("/Size ").unwrap().1;
    let size: u32 = size.split_whitespace().next().unwrap().parse().unwrap();
    let info = if trailer.contains("/Info 5 6 R") {
        "/Info 5 6 R"
    } else {
        ""
    };
    let catalog = text.rsplit_once("\n1 2 obj").unwrap().1;
    let catalog = catalog.split_once("endobj").unwrap().0.trim();
    let catalog = format!(
        "{} /DSS << /Certs [{} 0 R] >> >>",
        catalog.strip_suffix(">>").unwrap(),
        size + 1
    );
    let stamp =
        format!("<< /Type /DocTimeStamp /SubFilter /ETSI.RFC3161 {PLACEHOLDER} /Contents {HEX} >>");
    let mut rows = vec![(size, 0, Some(stamp.as_str()))];
    if dss {
        rows.insert(0, (1, 2, Some(&catalog)));
        rows.push((
            size + 1,
            0,
            Some("<< /Length 5 >>\nstream\n0\x03\x02\x01\x01\nendstream"),
        ));
    }
    let prev = last_xref(pdf);
    append(pdf, &rows, size + 2, &format!("/Prev {prev} {info}"));
    patch_gap(pdf);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn second_signer_succeeds_after_standalone_doc_timestamp_and_p3_certification() {
    let pdf = two_slots();
    let first = Signer::new("Sara").sign(&pdf, &slots(&pdf)[0], SignatureStatement::default());
    let before = verify_offline(&first, None).unwrap().document;
    for dss in [true, false] {
        let mut stamped = first.clone();
        archive(&mut stamped, dss);
        let slot = slots(&stamped).remove(1);
        assert!(slot.is_open());
        VerifiedBase::new(stamped.clone(), LIMITS).unwrap();
        let both = Signer::new("Omar").sign(&stamped, &slot, SignatureStatement::default());
        assert!(both.starts_with(&stamped));
        let after = verify_offline(&both, None).unwrap().document;
        let [a, stamp, b] = &after.signatures[..] else {
            panic!("two signatures and a timestamp")
        };
        assert_eq!(stamp.kind, SignatureKind::DocTimeStamp);
        assert_eq!(a.byte_range, before.signatures[0].byte_range);
        assert_eq!(a.range_digest, before.signatures[0].range_digest);
        for s in [a, b] {
            assert_eq!(s.crypto_integrity, VerificationStatus::Valid);
            assert_eq!(s.profile, PadesProfile::BB);
        }
        for s in [a, stamp] {
            assert_eq!(
                s.later_changes,
                ChangeClassification::AllowedFormOrSignature
            );
        }
        assert_eq!(b.field_name.as_deref(), Some("two"));
        assert!(b.covers_whole_document);
    }

    // A certification that leaves comments and forms open.
    let mut certified = fixture(false, 0, "", "");
    certification(&mut certified, 20, "");
    let at = certified.windows(4).rposition(|w| w == b"/P 2").unwrap();
    certified[at + 3] = b'3';
    let slot = slots(&certified).remove(1);
    let signed = Signer::new("Omar").sign(&certified, &slot, SignatureStatement::default());
    let report = verify_offline(&signed, None).unwrap().document;
    assert_eq!(report.signatures.len(), 2);
    assert_eq!(report.signatures[0].kind, SignatureKind::Certification);
    assert_eq!(
        report.signatures[0].later_changes,
        ChangeClassification::AllowedFormOrSignature
    );
    assert_eq!(
        report.signatures[1].crypto_integrity,
        VerificationStatus::Valid
    );
}

#[test]
fn a_document_timestamp_alone_keeps_the_form_as_it_is() {
    let mut pdf = two_slots();
    archive(&mut pdf, false);
    let signed = finish(fill(&pdf, &slots(&pdf)[0]).unwrap(), DER);
    // Neither the catalog nor the form may be written again under the timestamp.
    let tail = String::from_utf8_lossy(&signed.bytes[pdf.len()..]).into_owned();
    assert!(!tail.contains("\n1 2 obj") && !tail.contains("/AcroForm"));
    let report = inspect_signatures(&signed.bytes, LIMITS).unwrap();
    assert_eq!(report.signatures.len(), 2);
    assert_eq!(
        report.signatures[0].later_changes,
        ChangeClassification::AllowedFormOrSignature
    );

    // Nor can a new field come after it.
    let base = VerifiedBase::new(pdf, LIMITS).unwrap();
    assert!(prepare(&base, &plan(3), HexCapacity::KiB32).is_err());

    // A signature that no field holds is still not accepted.
    let mut loose = two_slots();
    archive(&mut loose, false);
    let at = loose
        .windows(12)
        .rposition(|w| w == b"DocTimeStamp")
        .unwrap();
    loose[at..at + 12].copy_from_slice(b"Sig         ");
    assert!(VerifiedBase::new(loose, LIMITS).is_err());
}
