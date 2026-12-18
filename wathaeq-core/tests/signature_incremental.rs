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
