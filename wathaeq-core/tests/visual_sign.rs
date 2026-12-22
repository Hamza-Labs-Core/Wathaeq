// SPDX-License-Identifier: MPL-2.0
//! Integration tests for drawn & picture visual signatures (#19):
//! - Smooth Catmull-Rom drawn ink strokes and PNG picture signatures with alpha transparency
//! - Strictly `/Subtype /Stamp` (NEVER `/FT /Sig`) with explicit non-certificate subject/contents
//! - Local-only on-disk signature store (`VisualSignatureStore`, bounded, atomic)
//! - One undo per placement/deletion, incremental save preserving certificate signatures,
//!   attachments, OCG layers, and on-disk modification guard.

use pdf_writer::{Content, Name, Pdf, Ref, Str};
use wathaeq_core::{
    encode_png, read_visual_signatures, Document, EditSession, Error, InkStroke, Limits, Rect,
    SaveMode, SaveOptions, StoredVisualSignature, VisualSignatureSource, VisualSignatureStore,
    VISUAL_SIG_SUBJ_EN,
};

fn make_base_pdf(with_cert_sig: bool) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let cat_ref = Ref::new(1);
    let pages_ref = Ref::new(2);
    let page_ref = Ref::new(3);
    let content_ref = Ref::new(4);
    let font_ref = Ref::new(5);
    let sig_w_ref = Ref::new(6);
    let sig_v_ref = Ref::new(7);
    let acro_ref = Ref::new(8);

    {
        let mut cat = pdf.indirect(cat_ref).dict();
        cat.pair(Name(b"Type"), Name(b"Catalog"));
        cat.pair(Name(b"Pages"), pages_ref);
        if with_cert_sig {
            cat.pair(Name(b"AcroForm"), acro_ref);
        }
    }
    pdf.pages(pages_ref).kids([page_ref]).count(1);
    {
        let mut page = pdf.indirect(page_ref).dict();
        page.pair(Name(b"Type"), Name(b"Page"));
        page.pair(Name(b"Parent"), pages_ref);
        page.insert(Name(b"MediaBox"))
            .array()
            .items([0.0f32, 0.0, 595.0, 842.0]);
        page.pair(Name(b"Contents"), content_ref);
        if with_cert_sig {
            page.insert(Name(b"Annots")).array().item(sig_w_ref);
        }
        page.insert(Name(b"Resources"))
            .dict()
            .insert(Name(b"Font"))
            .dict()
            .pair(Name(b"F1"), font_ref);
    }
    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 14.0);
    c.next_line(72.0, 760.0);
    c.show(Str(b"Agreement Ready for Visual Signature"));
    c.end_text();
    pdf.stream(content_ref, &c.finish());
    pdf.type1_font(font_ref).base_font(Name(b"Helvetica"));

    if with_cert_sig {
        {
            let mut w = pdf.indirect(sig_w_ref).dict();
            w.pair(Name(b"Type"), Name(b"Annot"));
            w.pair(Name(b"Subtype"), Name(b"Widget"));
            w.pair(Name(b"FT"), Name(b"Sig"));
            w.pair(Name(b"T"), Str(b"CertSig1"));
            w.pair(Name(b"V"), sig_v_ref);
            w.insert(Name(b"Rect"))
                .array()
                .items([72.0f32, 100.0, 260.0, 150.0]);
            w.pair(Name(b"P"), page_ref);
        }
        {
            let mut v = pdf.indirect(sig_v_ref).dict();
            v.pair(Name(b"Type"), Name(b"Sig"));
            v.pair(Name(b"Filter"), Name(b"Adobe.PPKLite"));
            v.pair(Name(b"SubFilter"), Name(b"adbe.pkcs7.detached"));
            v.insert(Name(b"ByteRange"))
                .array()
                .items([0i32, 100, 120, 200]);
            v.pair(Name(b"Contents"), Str(&[0x30, 0x82, 0x00, 0x10]));
        }
        {
            let mut af = pdf.indirect(acro_ref).dict();
            af.insert(Name(b"Fields")).array().item(sig_w_ref);
        }
    }
    pdf.finish()
}

fn sample_drawn_source() -> VisualSignatureSource {
    VisualSignatureSource::Drawn {
        strokes: vec![
            InkStroke {
                points: vec![(0.05, 0.7), (0.25, 0.2), (0.55, 0.8), (0.95, 0.3)],
            },
            InkStroke {
                points: vec![(0.15, 0.85), (0.85, 0.85)],
            },
        ],
        ink_color: [0.08, 0.16, 0.42],
        stroke_width_pt: 2.2,
    }
}

fn sample_png_signature_bytes() -> Vec<u8> {
    // 16x8 RGBA PNG with transparent background and navy signature stroke
    let mut rgba = vec![0u8; 16 * 8 * 4];
    for x in 2..14 {
        let idx = (4 * 16 + x) * 4;
        rgba[idx] = 20;
        rgba[idx + 1] = 40;
        rgba[idx + 2] = 110;
        rgba[idx + 3] = 255;
    }
    encode_png(16, 8, &rgba).expect("encode sample signature png")
}

#[test]
fn drawn_and_picture_visual_signatures_round_trip_and_are_not_certificate_signatures() {
    let base = make_base_pdf(false);
    let mut sess = EditSession::open(base.clone(), Limits::standalone()).expect("open");

    let drawn_id = sess
        .add_visual_signature(
            0,
            Rect {
                x: 340.0,
                y: 660.0,
                w: 180.0,
                h: 64.0,
            },
            "توقيع أحمد",
            sample_drawn_source(),
        )
        .expect("place drawn signature");

    let img_id = sess
        .add_visual_signature(
            0,
            Rect {
                x: 72.0,
                y: 660.0,
                w: 160.0,
                h: 56.0,
            },
            "Picture Signature",
            VisualSignatureSource::Image {
                bytes: sample_png_signature_bytes(),
            },
        )
        .expect("place picture signature");

    assert_eq!(sess.visual_signatures().len(), 2);

    // Undo / redo works 1 step per placement
    assert!(sess.undo());
    assert_eq!(sess.visual_signatures().len(), 1);
    assert!(sess.redo());
    assert_eq!(sess.visual_signatures().len(), 2);

    for mode in [SaveMode::Incremental, SaveMode::Compact] {
        let saved = sess.save_bytes(mode).expect("save visual sigs");
        if mode == SaveMode::Incremental {
            assert!(saved.starts_with(&base));
        }
        sess.verify_saved_bytes(
            &saved,
            SaveOptions {
                mode,
                allow_decrypt: false,
            },
        )
        .expect("verify saved");

        let reopened = Document::open(saved, Limits::standalone()).expect("reopen");
        // CRITICAL HONESTY CHECK: Visual signatures MUST NEVER be reported as cryptographic
        // certificate signatures!
        assert!(
            reopened.security_report().signatures.is_empty(),
            "mode={mode:?}: drawn/picture signature must NEVER pose as a certificate signature"
        );

        let vsigs = read_visual_signatures(&reopened);
        assert_eq!(vsigs.len(), 2);
        assert!(vsigs.iter().any(|s| s.id == drawn_id && s.is_drawn && s.label == "توقيع أحمد"));
        assert!(vsigs.iter().any(|s| s.id == img_id && !s.is_drawn && s.label == "Picture Signature"));

        // Verify explicit non-certificate `/Subj` on the PDF Stamp annotations
        let page = &reopened.raw_pdf().pages()[0];
        let annots = page
            .raw()
            .get::<hayro_syntax::object::Array<'_>>(b"Annots")
            .expect("annots");
        let mut saw_subj = 0usize;
        for obj in annots.iter::<hayro_syntax::object::Object<'_>>() {
            if let hayro_syntax::object::Object::Dict(d) = obj {
                assert_eq!(
                    d.get::<hayro_syntax::object::Name<'_>>(b"Subtype").as_deref(),
                    Some(b"Stamp".as_slice())
                );
                assert!(d.contains_key(b"AP"));
                if let Some(subj) = d.get::<hayro_syntax::object::String<'_>>(b"Subj") {
                    let raw = subj.as_bytes();
                    let decoded = if raw.starts_with(&[0xFE, 0xFF]) {
                        let units: Vec<u16> = raw[2..]
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|c| u16::from_be_bytes(*c))
                            .collect();
                        String::from_utf16_lossy(&units)
                    } else {
                        String::from_utf8_lossy(raw).into_owned()
                    };
                    if decoded.contains(VISUAL_SIG_SUBJ_EN) {
                        saw_subj += 1;
                    }
                }
            }
        }
        assert_eq!(saw_subj, 2, "both visual signatures must carry non-certificate /Subj");
    }
}

#[test]
fn local_only_visual_signature_store_saves_lists_and_deletes_on_disk() {
    let dir = std::env::temp_dir().join(format!("wathaeq-vsig-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = VisualSignatureStore::in_dir(&dir);

    store
        .save(
            &StoredVisualSignature {
                id: "drawn-ar".to_string(),
                label: "توقيعي الشخصي".to_string(),
                source: sample_drawn_source(),
            },
            Limits::standalone(),
        )
        .expect("save drawn locally");

    store
        .save(
            &StoredVisualSignature {
                id: "pic-1".to_string(),
                label: "Stamp Image".to_string(),
                source: VisualSignatureSource::Image {
                    bytes: sample_png_signature_bytes(),
                },
            },
            Limits::standalone(),
        )
        .expect("save image locally");

    let list = store.list(Limits::standalone()).expect("list local sigs");
    assert_eq!(list.len(), 2);
    assert!(list.iter().any(|s| s.id == "drawn-ar" && s.label == "توقيعي الشخصي"));
    assert!(list.iter().any(|s| s.id == "pic-1" && !s.source.is_drawn()));

    // Path traversal IDs rejected!
    assert!(store.delete("../escape").is_err());

    assert!(store.delete("drawn-ar").unwrap());
    assert_eq!(store.list(Limits::standalone()).unwrap().len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn visual_signature_on_certificate_signed_pdf_preserves_original_signature_incrementally() {
    let signed = make_base_pdf(true);
    let mut sess = EditSession::open(signed.clone(), Limits::standalone()).expect("open");
    assert!(sess.has_digital_signatures());

    sess.add_visual_signature(
        0,
        Rect {
            x: 340.0,
            y: 660.0,
            w: 160.0,
            h: 60.0,
        },
        "Visual Initials",
        sample_drawn_source(),
    )
    .unwrap();

    let dir = std::env::temp_dir().join(format!("wathaeq-vsig-signed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Compact mode refuses without explicit confirmation
    assert!(sess
        .save_to_path_verified(
            &dir.join("broken.pdf"),
            SaveOptions {
                mode: SaveMode::Compact,
                allow_decrypt: false,
            },
            false,
            false,
        )
        .is_err());

    // Incremental save preserves exact original signed bytes verbatim
    let out = dir.join("signed-with-visual.pdf");
    sess.save_to_path_verified(
        &out,
        SaveOptions {
            mode: SaveMode::Incremental,
            allow_decrypt: false,
        },
        false,
        false,
    )
    .expect("incremental verified save");
    let saved = std::fs::read(&out).unwrap();
    assert!(saved.starts_with(&signed));

    let reopened = Document::open(saved, Limits::standalone()).unwrap();
    assert_eq!(reopened.security_report().signatures.len(), 1);
    assert_eq!(read_visual_signatures(&reopened).len(), 1);

    // On-disk modification guard refuses overwriting externally changed file
    let orig = dir.join("orig.pdf");
    std::fs::write(&orig, &signed).unwrap();
    let mut modified = signed.clone();
    modified.push(b'\n');
    std::fs::write(&orig, &modified).unwrap();
    assert!(matches!(
        sess.save_to_path_verified(
            &orig,
            SaveOptions {
                mode: SaveMode::Incremental,
                allow_decrypt: false,
            },
            true,
            false,
        ),
        Err(Error::SourceModifiedOnDisk(_))
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn visual_signature_round_trip_preserves_forms_attachments_and_ocg_layers() {
    let mut pdf = Pdf::new();
    let cat_ref = Ref::new(1);
    let pages_ref = Ref::new(2);
    let page_ref = Ref::new(3);
    let content_ref = Ref::new(4);
    let font_ref = Ref::new(5);
    let field_ref = Ref::new(6);
    let acro_ref = Ref::new(7);
    let ef_stream_ref = Ref::new(8);
    let filespec_ref = Ref::new(9);
    let ef_names_ref = Ref::new(10);
    let names_ref = Ref::new(11);
    let ocg_ref = Ref::new(12);

    {
        let mut cat = pdf.indirect(cat_ref).dict();
        cat.pair(Name(b"Type"), Name(b"Catalog"));
        cat.pair(Name(b"Pages"), pages_ref);
        cat.pair(Name(b"AcroForm"), acro_ref);
        cat.pair(Name(b"Names"), names_ref);
        let mut ocp = cat.insert(Name(b"OCProperties")).dict();
        ocp.insert(Name(b"OCGs")).array().item(ocg_ref);
        let mut d = ocp.insert(Name(b"D")).dict();
        d.pair(Name(b"Name"), Str(b"Default"));
        d.insert(Name(b"ON")).array().item(ocg_ref);
    }
    pdf.pages(pages_ref).kids([page_ref]).count(1);
    {
        let mut page = pdf.indirect(page_ref).dict();
        page.pair(Name(b"Type"), Name(b"Page"));
        page.pair(Name(b"Parent"), pages_ref);
        page.insert(Name(b"MediaBox"))
            .array()
            .items([0.0f32, 0.0, 595.0, 842.0]);
        page.pair(Name(b"Contents"), content_ref);
        page.insert(Name(b"Annots")).array().item(field_ref);
        page.insert(Name(b"Resources"))
            .dict()
            .insert(Name(b"Font"))
            .dict()
            .pair(Name(b"F1"), font_ref);
    }
    let mut c = Content::new();
    c.begin_text();
    c.set_font(Name(b"F1"), 14.0);
    c.next_line(72.0, 760.0);
    c.show(Str(b"Rich Contract"));
    c.end_text();
    pdf.stream(content_ref, &c.finish());
    pdf.type1_font(font_ref).base_font(Name(b"Helvetica"));
    {
        let mut f = pdf.indirect(field_ref).dict();
        f.pair(Name(b"Type"), Name(b"Annot"));
        f.pair(Name(b"Subtype"), Name(b"Widget"));
        f.pair(Name(b"FT"), Name(b"Tx"));
        f.pair(Name(b"T"), Str(b"SignerName"));
        f.pair(Name(b"V"), Str(b"Ahmad"));
        f.insert(Name(b"Rect"))
            .array()
            .items([72.0f32, 680.0, 260.0, 704.0]);
        f.pair(Name(b"P"), page_ref);
    }
    {
        let mut af = pdf.indirect(acro_ref).dict();
        af.insert(Name(b"Fields")).array().item(field_ref);
    }
    {
        let mut ef = pdf.stream(ef_stream_ref, b"Exhibit-A");
        ef.pair(Name(b"Type"), Name(b"EmbeddedFile"));
    }
    {
        let mut fs = pdf.indirect(filespec_ref).dict();
        fs.pair(Name(b"Type"), Name(b"Filespec"));
        fs.pair(Name(b"F"), Str(b"exhibit.txt"));
        fs.pair(Name(b"UF"), Str(b"exhibit.txt"));
        fs.insert(Name(b"EF")).dict().pair(Name(b"F"), ef_stream_ref);
    }
    {
        let mut efn = pdf.indirect(ef_names_ref).dict();
        let mut arr = efn.insert(Name(b"Names")).array();
        arr.item(Str(b"exhibit.txt"));
        arr.item(filespec_ref);
    }
    {
        let mut names = pdf.indirect(names_ref).dict();
        names.pair(Name(b"EmbeddedFiles"), ef_names_ref);
    }
    {
        let mut o = pdf.indirect(ocg_ref).dict();
        o.pair(Name(b"Type"), Name(b"OCG"));
        o.pair(Name(b"Name"), Str(b"Contract-Layer"));
    }

    let rich = pdf.finish();
    let mut sess = EditSession::open(rich.clone(), Limits::standalone()).expect("open rich");
    sess.add_visual_signature(
        0,
        Rect {
            x: 340.0,
            y: 660.0,
            w: 160.0,
            h: 56.0,
        },
        "توقيع مرئي",
        sample_drawn_source(),
    )
    .unwrap();

    for mode in [SaveMode::Incremental, SaveMode::Compact] {
        let saved = sess.save_bytes(mode).expect("save rich");
        let reopened = Document::open(saved, Limits::standalone()).expect("reopen rich");
        assert_eq!(read_visual_signatures(&reopened).len(), 1);
        assert_eq!(reopened.embedded_files().len(), 1);
        assert_eq!(reopened.embedded_files()[0].name, "exhibit.txt");
        let xref = reopened.raw_pdf().xref();
        let cat = xref
            .get::<hayro_syntax::object::Dict<'_>>(xref.root_id())
            .expect("catalog");
        assert!(cat.contains_key(b"AcroForm"), "mode={mode:?} keeps /AcroForm");
        assert!(
            cat.contains_key(b"OCProperties"),
            "mode={mode:?} keeps /OCProperties"
        );
    }
}

#[test]
fn visual_signature_on_encrypted_pdf_warns_and_requires_decrypt_consent() {
    const PAD: [u8; 32] = [
        0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01,
        0x08, 0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53,
        0x69, 0x7A,
    ];
    fn md5(data: &[u8]) -> [u8; 16] {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14,
            20, 5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11,
            16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        const K: [u32; 64] = [
            0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
            0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
            0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
            0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
            0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
            0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
            0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
            0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
            0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
            0xeb86d391,
        ];
        let mut msg = data.to_vec();
        let bit_len = (data.len() as u64).wrapping_mul(8);
        msg.push(0x80);
        while msg.len() % 64 != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_le_bytes());
        let (mut a0, mut b0, mut c0, mut d0) =
            (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
        for chunk in msg.as_chunks::<64>().0 {
            let mut m = [0u32; 16];
            for (i, w) in m.iter_mut().enumerate() {
                *w = u32::from_le_bytes([
                    chunk[i * 4],
                    chunk[i * 4 + 1],
                    chunk[i * 4 + 2],
                    chunk[i * 4 + 3],
                ]);
            }
            let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
            for i in 0..64 {
                let (f, g) = match i {
                    0..=15 => ((b & c) | ((!b) & d), i),
                    16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                    32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                    _ => (c ^ (b | (!d)), (7 * i) % 16),
                };
                let tmp = d;
                d = c;
                c = b;
                b = b.wrapping_add(
                    a.wrapping_add(f)
                        .wrapping_add(K[i])
                        .wrapping_add(m[g])
                        .rotate_left(S[i]),
                );
                a = tmp;
            }
            a0 = a0.wrapping_add(a);
            b0 = b0.wrapping_add(b);
            c0 = c0.wrapping_add(c);
            d0 = d0.wrapping_add(d);
        }
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&a0.to_le_bytes());
        out[4..8].copy_from_slice(&b0.to_le_bytes());
        out[8..12].copy_from_slice(&c0.to_le_bytes());
        out[12..16].copy_from_slice(&d0.to_le_bytes());
        out
    }
    fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
        let mut s = [0u8; 256];
        for (i, v) in s.iter_mut().enumerate() {
            *v = i as u8;
        }
        let mut j: u8 = 0;
        for i in 0..256 {
            j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
            s.swap(i, j as usize);
        }
        let (mut i, mut j) = (0u8, 0u8);
        let mut out = Vec::with_capacity(data.len());
        for &b in data {
            i = i.wrapping_add(1);
            j = j.wrapping_add(s[i as usize]);
            s.swap(i as usize, j as usize);
            let k = s[s[i as usize].wrapping_add(s[j as usize]) as usize];
            out.push(b ^ k);
        }
        out
    }
    let hex = |bytes: &[u8]| -> String {
        let mut s = String::with_capacity(bytes.len() * 2 + 2);
        s.push('<');
        for b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s.push('>');
        s
    };

    let mut pw = [0u8; 32];
    pw[..6].copy_from_slice(b"secret");
    pw[6..].copy_from_slice(&PAD[..26]);
    let o_entry = rc4(&md5(&pw)[..5], &pw);
    let file_id = b"0123456789abcdef";
    let p_val: i32 = -4;
    let mut ki = Vec::new();
    ki.extend_from_slice(&pw);
    ki.extend_from_slice(&o_entry);
    ki.extend_from_slice(&p_val.to_le_bytes());
    ki.extend_from_slice(file_id);
    let file_key = md5(&ki)[..5].to_vec();
    let u_entry = rc4(&file_key, &PAD);
    let obj_key = |obj: u32| -> Vec<u8> {
        let mut inp = file_key.clone();
        inp.extend_from_slice(&obj.to_le_bytes()[..3]);
        inp.extend_from_slice(&0u16.to_le_bytes());
        md5(&inp)[..10].to_vec()
    };

    let mut content = Content::new();
    content.begin_text();
    content.set_font(Name(b"F1"), 14.0);
    content.next_line(72.0, 760.0);
    content.show(Str(b"Encrypted Visual Sign Page"));
    content.end_text();
    let enc_stream = rc4(&obj_key(4), &content.finish());

    let mut raw = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    let push = |raw: &mut Vec<u8>, offsets: &mut Vec<usize>, body: &[u8]| {
        offsets.push(raw.len());
        raw.extend_from_slice(body);
    };
    push(&mut raw, &mut offsets, b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    push(&mut raw, &mut offsets, b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
    push(&mut raw, &mut offsets, b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n");
    let mut obj4 = format!("4 0 obj\n<< /Length {} >>\nstream\n", enc_stream.len()).into_bytes();
    obj4.extend_from_slice(&enc_stream);
    obj4.extend_from_slice(b"\nendstream\nendobj\n");
    push(&mut raw, &mut offsets, &obj4);
    push(&mut raw, &mut offsets, b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n");
    let obj6 = format!(
        "6 0 obj\n<< /Filter /Standard /V 1 /R 2 /Length 40 /P {p_val} /O {} /U {} >>\nendobj\n",
        hex(&o_entry),
        hex(&u_entry),
    );
    push(&mut raw, &mut offsets, obj6.as_bytes());
    let xref_off = raw.len();
    raw.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
    for off in &offsets {
        raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    raw.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Encrypt 6 0 R /ID [{} {}] >>\nstartxref\n{xref_off}\n%%EOF\n",
            offsets.len() + 1,
            hex(file_id),
            hex(file_id),
        )
        .as_bytes(),
    );

    let mut sess = EditSession::open_with_password(raw, "secret", Limits::standalone())
        .expect("open encrypted");
    assert!(sess.requires_decrypt_consent());
    sess.add_visual_signature(
        0,
        Rect {
            x: 340.0,
            y: 660.0,
            w: 160.0,
            h: 56.0,
        },
        "توقيع على ملف مشفّر",
        sample_drawn_source(),
    )
    .unwrap();

    let no_consent = SaveOptions {
        mode: SaveMode::Compact,
        allow_decrypt: false,
    };
    let impact = sess.inspect_save_impact(no_consent);
    assert!(impact.requires_decrypt_consent);
    assert!(impact.plain_summary(false).contains("encryption"));
    assert!(impact.plain_summary(true).contains("كلمة المرور"));
    assert!(matches!(
        sess.save_bytes_with_options(no_consent),
        Err(Error::EncryptionUnsupported(_))
    ));

    let ok_opts = SaveOptions {
        mode: SaveMode::Compact,
        allow_decrypt: true,
    };
    let out = sess.save_bytes_with_options(ok_opts).expect("decrypted save");
    sess.verify_saved_bytes(&out, ok_opts).expect("verify saved");
    let reopened = Document::open(out, Limits::standalone()).expect("reopen decrypted");
    assert_eq!(read_visual_signatures(&reopened).len(), 1);
}

#[test]
#[ignore]
fn generate_ci_sample_visual_sign_pdf() {
    let base = make_base_pdf(false);
    let mut sess = EditSession::open(base, Limits::standalone()).expect("open");
    sess.add_visual_signature(
        0,
        Rect {
            x: 340.0,
            y: 660.0,
            w: 180.0,
            h: 64.0,
        },
        "توقيع أحمد",
        sample_drawn_source(),
    )
    .unwrap();
    sess.add_visual_signature(
        0,
        Rect {
            x: 72.0,
            y: 660.0,
            w: 160.0,
            h: 56.0,
        },
        "Picture Signature",
        VisualSignatureSource::Image {
            bytes: sample_png_signature_bytes(),
        },
    )
    .unwrap();
    let out = std::path::PathBuf::from("/tmp/wathaeq-ci-visual-sign.pdf");
    sess.save_to_path_verified(
        &out,
        SaveOptions {
            mode: SaveMode::Incremental,
            allow_decrypt: false,
        },
        false,
        false,
    )
    .expect("write ci sample visual sign");
}
