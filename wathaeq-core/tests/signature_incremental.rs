// SPDX-License-Identifier: MPL-2.0
use wathaeq_core::{encode_png, signature::*, Document, Limits, Rect};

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
