// SPDX-License-Identifier: MPL-2.0
//! Integration tests for PDF annotations (#16) and data-loss prevention guardrails:
//! - Highlight, Underline, StrikeOut, Sticky Note, and threaded Replies (Arabic & English)
//! - Undo/Redo one step per action & hostile-input bounds
//! - Round-trip preservation of real PDF features: AcroForm forms, digital signatures,
//!   embedded file attachments, OCG layers, and password-encrypted PDFs
//! - On-disk modification detection and verified atomic save (keep original until verified)

use pdf_writer::{Content, Name, Pdf, Rect as WRect, Ref, Str};
use wathaeq_core::{
    export_comments_markdown, read_annotations, write_verified_atomic, AnnotationKind, Document,
    EditSession, Error, Limits, Rect, SaveMode, SaveOptions, SourceFingerprint,
};

fn make_simple_text_pdf() -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.catalog(Ref::new(1)).pages(Ref::new(2));
    pdf.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
    {
        let mut page = pdf.page(Ref::new(3));
        page.parent(Ref::new(2))
            .media_box(WRect::new(0.0, 0.0, 595.0, 842.0))
            .contents(Ref::new(4))
            .resources()
            .fonts()
            .pair(Name(b"F1"), Ref::new(5));
    }
    let mut content = Content::new();
    content.begin_text();
    content.set_font(Name(b"F1"), 14.0);
    content.next_line(72.0, 760.0);
    content.show(Str(b"Wathaeq PDF Annotation Test Line One"));
    content.next_line(0.0, -24.0);
    content.show(Str(b"Second line for underline and strikeout checks"));
    content.end_text();
    pdf.stream(Ref::new(4), &content.finish());
    pdf.type1_font(Ref::new(5)).base_font(Name(b"Helvetica"));
    pdf.finish()
}

/// Build a real PDF containing:
/// - Interactive `/AcroForm` (text field `FullName` + checkbox `Agreed`)
/// - Embedded file attachment `/Names /EmbeddedFiles` (`"report.txt"` -> `b"Wathaeq Attachment Payload 2026"`)
/// - Optional Content Groups `/OCProperties` (`"Layer-Arabic-Watermark"`, `"Layer-Draft-Grid"`)
fn make_rich_pdf_with_forms_attachments_and_layers() -> Vec<u8> {
    let mut pdf = Pdf::new();
    let cat_ref = Ref::new(1);
    let pages_ref = Ref::new(2);
    let page_ref = Ref::new(3);
    let content_ref = Ref::new(4);
    let font_ref = Ref::new(5);
    let text_field_ref = Ref::new(6);
    let check_field_ref = Ref::new(7);
    let acroform_ref = Ref::new(8);
    let ef_stream_ref = Ref::new(9);
    let filespec_ref = Ref::new(10);
    let ef_names_ref = Ref::new(11);
    let names_ref = Ref::new(12);
    let ocg1_ref = Ref::new(13);
    let ocg2_ref = Ref::new(14);

    // Catalog with /AcroForm, /Names (/EmbeddedFiles), and /OCProperties
    {
        let mut cat = pdf.indirect(cat_ref).dict();
        cat.pair(Name(b"Type"), Name(b"Catalog"));
        cat.pair(Name(b"Pages"), pages_ref);
        cat.pair(Name(b"AcroForm"), acroform_ref);
        cat.pair(Name(b"Names"), names_ref);
        let mut ocp = cat.insert(Name(b"OCProperties")).dict();
        ocp.insert(Name(b"OCGs"))
            .array()
            .item(ocg1_ref)
            .item(ocg2_ref);
        let mut d = ocp.insert(Name(b"D")).dict();
        d.pair(Name(b"Name"), Str(b"Default"));
        d.insert(Name(b"ON")).array().item(ocg1_ref).item(ocg2_ref);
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
        page.insert(Name(b"Annots"))
            .array()
            .item(text_field_ref)
            .item(check_field_ref);
        let mut res = page.insert(Name(b"Resources")).dict();
        res.insert(Name(b"Font")).dict().pair(Name(b"F1"), font_ref);
        let mut props = res.insert(Name(b"Properties")).dict();
        props.pair(Name(b"MC0"), ocg1_ref);
        props.pair(Name(b"MC1"), ocg2_ref);
    }

    let mut content = Content::new();
    content.begin_text();
    content.set_font(Name(b"F1"), 14.0);
    content.next_line(72.0, 760.0);
    content.show(Str(b"Rich PDF with Forms, Attachments, and Layers"));
    content.end_text();
    pdf.stream(content_ref, &content.finish());
    pdf.type1_font(font_ref).base_font(Name(b"Helvetica"));

    // Form field 1: Text widget
    {
        let mut f = pdf.indirect(text_field_ref).dict();
        f.pair(Name(b"Type"), Name(b"Annot"));
        f.pair(Name(b"Subtype"), Name(b"Widget"));
        f.pair(Name(b"FT"), Name(b"Tx"));
        f.pair(Name(b"T"), Str(b"FullName"));
        f.pair(Name(b"V"), Str(b"Initial Value"));
        f.insert(Name(b"Rect"))
            .array()
            .items([72.0f32, 680.0, 280.0, 704.0]);
        f.pair(Name(b"P"), page_ref);
    }
    // Form field 2: Checkbox widget
    {
        let mut f = pdf.indirect(check_field_ref).dict();
        f.pair(Name(b"Type"), Name(b"Annot"));
        f.pair(Name(b"Subtype"), Name(b"Widget"));
        f.pair(Name(b"FT"), Name(b"Btn"));
        f.pair(Name(b"T"), Str(b"Agreed"));
        f.pair(Name(b"V"), Name(b"Yes"));
        f.pair(Name(b"AS"), Name(b"Yes"));
        f.insert(Name(b"Rect"))
            .array()
            .items([72.0f32, 640.0, 88.0, 656.0]);
        f.pair(Name(b"P"), page_ref);
    }
    // AcroForm dictionary
    {
        let mut af = pdf.indirect(acroform_ref).dict();
        af.insert(Name(b"Fields"))
            .array()
            .item(text_field_ref)
            .item(check_field_ref);
        af.pair(Name(b"DA"), Str(b"/F1 12 Tf 0 g"));
    }

    // Embedded file attachment
    let payload = b"Wathaeq Attachment Payload 2026";
    {
        let mut ef = pdf.stream(ef_stream_ref, payload);
        ef.pair(Name(b"Type"), Name(b"EmbeddedFile"));
        ef.pair(Name(b"Subtype"), Name(b"text#2Fplain"));
    }
    {
        let mut fs = pdf.indirect(filespec_ref).dict();
        fs.pair(Name(b"Type"), Name(b"Filespec"));
        fs.pair(Name(b"F"), Str(b"report.txt"));
        fs.pair(Name(b"UF"), Str(b"report.txt"));
        fs.insert(Name(b"EF")).dict().pair(Name(b"F"), ef_stream_ref);
    }
    {
        let mut efn = pdf.indirect(ef_names_ref).dict();
        let mut arr = efn.insert(Name(b"Names")).array();
        arr.item(Str(b"report.txt"));
        arr.item(filespec_ref);
    }
    {
        let mut names = pdf.indirect(names_ref).dict();
        names.pair(Name(b"EmbeddedFiles"), ef_names_ref);
    }

    // OCG layer dictionaries
    {
        let mut o1 = pdf.indirect(ocg1_ref).dict();
        o1.pair(Name(b"Type"), Name(b"OCG"));
        o1.pair(Name(b"Name"), Str(b"Layer-Arabic-Watermark"));
    }
    {
        let mut o2 = pdf.indirect(ocg2_ref).dict();
        o2.pair(Name(b"Type"), Name(b"OCG"));
        o2.pair(Name(b"Name"), Str(b"Layer-Draft-Grid"));
    }

    pdf.finish()
}

/// Build a real signed PDF structure with `/AcroForm` + `/FT /Sig` + `/ByteRange` + `/Contents`.
fn make_signed_pdf_fixture() -> Vec<u8> {
    let mut pdf = Pdf::new();
    let cat_ref = Ref::new(1);
    let pages_ref = Ref::new(2);
    let page_ref = Ref::new(3);
    let content_ref = Ref::new(4);
    let font_ref = Ref::new(5);
    let sig_widget_ref = Ref::new(6);
    let sig_val_ref = Ref::new(7);
    let acroform_ref = Ref::new(8);

    {
        let mut cat = pdf.indirect(cat_ref).dict();
        cat.pair(Name(b"Type"), Name(b"Catalog"));
        cat.pair(Name(b"Pages"), pages_ref);
        cat.pair(Name(b"AcroForm"), acroform_ref);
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
        page.insert(Name(b"Annots")).array().item(sig_widget_ref);
        page.insert(Name(b"Resources"))
            .dict()
            .insert(Name(b"Font"))
            .dict()
            .pair(Name(b"F1"), font_ref);
    }
    let mut content = Content::new();
    content.begin_text();
    content.set_font(Name(b"F1"), 14.0);
    content.next_line(72.0, 760.0);
    content.show(Str(b"Digitally Signed Contract"));
    content.end_text();
    pdf.stream(content_ref, &content.finish());
    pdf.type1_font(font_ref).base_font(Name(b"Helvetica"));

    {
        let mut w = pdf.indirect(sig_widget_ref).dict();
        w.pair(Name(b"Type"), Name(b"Annot"));
        w.pair(Name(b"Subtype"), Name(b"Widget"));
        w.pair(Name(b"FT"), Name(b"Sig"));
        w.pair(Name(b"T"), Str(b"Signature1"));
        w.pair(Name(b"V"), sig_val_ref);
        w.insert(Name(b"Rect"))
            .array()
            .items([72.0f32, 100.0, 260.0, 150.0]);
        w.pair(Name(b"P"), page_ref);
    }
    {
        let mut sv = pdf.indirect(sig_val_ref).dict();
        sv.pair(Name(b"Type"), Name(b"Sig"));
        sv.pair(Name(b"Filter"), Name(b"Adobe.PPKLite"));
        sv.pair(Name(b"SubFilter"), Name(b"adbe.pkcs7.detached"));
        sv.pair(Name(b"Name"), Str(b"Test Signer"));
        sv.insert(Name(b"ByteRange"))
            .array()
            .items([0i32, 100, 120, 200]);
        sv.pair(Name(b"Contents"), Str(&[0x30, 0x82, 0x00, 0x10]));
    }
    {
        let mut af = pdf.indirect(acroform_ref).dict();
        af.insert(Name(b"Fields")).array().item(sig_widget_ref);
        af.pair(Name(b"SigFlags"), 3i32);
    }
    pdf.finish()
}

// Minimal pure-Rust MD5 + RC4 for building a real PDF 1.4 Standard V=1 R=2 encrypted PDF fixture.
fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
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

/// Build a real password-encrypted PDF (Standard V=1 R=2, 40-bit RC4) readable with `password`.
fn make_encrypted_pdf_fixture(password: &str) -> Vec<u8> {
    const PAD: [u8; 32] = [
        0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01,
        0x08, 0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53,
        0x69, 0x7A,
    ];
    let pad_pw = |pw: &str| -> [u8; 32] {
        let mut buf = [0u8; 32];
        let b = pw.as_bytes();
        let n = b.len().min(32);
        buf[..n].copy_from_slice(&b[..n]);
        buf[n..].copy_from_slice(&PAD[..32 - n]);
        buf
    };
    let owner_padded = pad_pw(password);
    let user_padded = pad_pw(password);
    let owner_key = &md5(&owner_padded)[..5];
    let o_entry = rc4(owner_key, &user_padded);

    let file_id = b"0123456789abcdef";
    let p_val: i32 = -4; // all user permissions enabled
    let mut key_input = Vec::new();
    key_input.extend_from_slice(&user_padded);
    key_input.extend_from_slice(&o_entry);
    key_input.extend_from_slice(&p_val.to_le_bytes());
    key_input.extend_from_slice(file_id);
    let file_key = md5(&key_input)[..5].to_vec();
    let u_entry = rc4(&file_key, &PAD);

    let obj_key = |obj_num: u32, gen_num: u16| -> Vec<u8> {
        let mut inp = file_key.clone();
        inp.extend_from_slice(&obj_num.to_le_bytes()[..3]);
        inp.extend_from_slice(&gen_num.to_le_bytes());
        md5(&inp)[..10].to_vec()
    };

    let mut content = Content::new();
    content.begin_text();
    content.set_font(Name(b"F1"), 14.0);
    content.next_line(72.0, 760.0);
    content.show(Str(b"Secret Encrypted Page"));
    content.end_text();
    let plain_stream = content.finish();
    let enc_stream = rc4(&obj_key(4, 0), &plain_stream);

    let hex = |bytes: &[u8]| -> String {
        let mut s = String::with_capacity(bytes.len() * 2 + 2);
        s.push('<');
        for b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s.push('>');
        s
    };

    let mut raw = Vec::new();
    raw.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = Vec::new();
    let push_obj = |raw: &mut Vec<u8>, offsets: &mut Vec<usize>, body: &[u8]| {
        offsets.push(raw.len());
        raw.extend_from_slice(body);
    };
    push_obj(
        &mut raw,
        &mut offsets,
        b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
    );
    push_obj(
        &mut raw,
        &mut offsets,
        b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
    );
    push_obj(
        &mut raw,
        &mut offsets,
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n",
    );
    let mut obj4 = format!("4 0 obj\n<< /Length {} >>\nstream\n", enc_stream.len()).into_bytes();
    obj4.extend_from_slice(&enc_stream);
    obj4.extend_from_slice(b"\nendstream\nendobj\n");
    push_obj(&mut raw, &mut offsets, &obj4);
    push_obj(
        &mut raw,
        &mut offsets,
        b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
    );
    let enc_obj = format!(
        "6 0 obj\n<< /Filter /Standard /V 1 /R 2 /Length 40 /P {p_val} /O {} /U {} >>\nendobj\n",
        hex(&o_entry),
        hex(&u_entry),
    );
    push_obj(&mut raw, &mut offsets, enc_obj.as_bytes());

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
    raw
}

#[test]
fn highlight_underline_strikeout_sticky_note_and_reply_round_trip_incremental_and_compact() {
    let base = make_simple_text_pdf();
    let mut session = EditSession::open(base.clone(), Limits::standalone()).expect("open");

    let hl_id = session
        .add_text_markup(
            0,
            AnnotationKind::Highlight,
            vec![Rect {
                x: 72.0,
                y: 70.0,
                w: 208.0,
                h: 18.0,
            }],
            [1.0, 0.92, 0.23],
            "Wathaeq PDF",
            "مراجعة الفقرة الأولى",
            "أحمد",
        )
        .expect("highlight");

    let ul_id = session
        .add_text_markup(
            0,
            AnnotationKind::Underline,
            vec![Rect {
                x: 72.0,
                y: 96.0,
                w: 148.0,
                h: 16.0,
            }],
            [0.2, 0.55, 0.95],
            "Second line",
            "تسطير مهم",
            "أحمد",
        )
        .expect("underline");

    let st_id = session
        .add_text_markup(
            0,
            AnnotationKind::StrikeOut,
            vec![Rect {
                x: 230.0,
                y: 96.0,
                w: 130.0,
                h: 16.0,
            }],
            [0.9, 0.25, 0.25],
            "strikeout",
            "عبارة ملغاة",
            "أحمد",
        )
        .expect("strikeout");

    let note_id = session
        .add_sticky_note(
            0,
            460.0,
            80.0,
            [1.0, 0.92, 0.23],
            "ملاحظة عربية: يرجى التأكد من التاريخ الهجري",
            "سارة",
        )
        .expect("sticky note");

    let reply_id = session
        .reply_to_annotation(&note_id, "تمت المراجعة والموافقة", "خالد")
        .expect("reply");

    assert_eq!(session.annotations().len(), 5);

    // Save incrementally: original byte prefix preserved verbatim!
    let inc = session.save_bytes(SaveMode::Incremental).expect("inc save");
    assert!(
        inc.starts_with(&base),
        "incremental save must preserve base PDF bytes verbatim"
    );
    session
        .verify_saved_bytes(
            &inc,
            SaveOptions {
                mode: SaveMode::Incremental,
                allow_decrypt: false,
            },
        )
        .expect("verify inc");

    let reopened_inc = Document::open(inc, Limits::standalone()).expect("reopen inc");
    let anns_inc = read_annotations(&reopened_inc);
    assert_eq!(anns_inc.len(), 5);
    assert!(anns_inc
        .iter()
        .any(|a| a.id == hl_id && a.kind == AnnotationKind::Highlight && a.contents == "مراجعة الفقرة الأولى" && a.author == "أحمد"));
    assert!(anns_inc
        .iter()
        .any(|a| a.id == ul_id && a.kind == AnnotationKind::Underline));
    assert!(anns_inc
        .iter()
        .any(|a| a.id == st_id && a.kind == AnnotationKind::StrikeOut));
    assert!(anns_inc
        .iter()
        .any(|a| a.id == note_id && a.kind == AnnotationKind::StickyNote && a.contents.contains("الهجري")));
    assert!(anns_inc
        .iter()
        .any(|a| a.id == reply_id && a.in_reply_to.as_deref() == Some(note_id.as_str()) && a.contents == "تمت المراجعة والموافقة"));

    // Save compactly and verify round-trip + Markdown export (AR & EN)
    let compact = session.save_bytes(SaveMode::Compact).expect("compact save");
    let reopened_compact = Document::open(compact, Limits::standalone()).expect("reopen compact");
    let anns_compact = read_annotations(&reopened_compact);
    assert_eq!(anns_compact.len(), 5);

    let md_ar = export_comments_markdown(&anns_compact, true);
    let md_en = export_comments_markdown(&anns_compact, false);
    assert!(md_ar.contains("مراجعة الفقرة الأولى"));
    assert!(md_ar.contains("تمت المراجعة والموافقة"));
    assert!(md_en.contains("Comments & Annotations Summary"));
}

#[test]
fn annotations_undo_redo_one_step_per_action_and_bounds() {
    let base = make_simple_text_pdf();
    let mut session = EditSession::open(base, Limits::standalone()).expect("open");

    // Empty quads must be rejected cleanly.
    assert!(session
        .add_text_markup(0, AnnotationKind::Highlight, vec![], [1.0, 0.9, 0.2], "", "", "")
        .is_err());

    let id1 = session
        .add_text_markup(
            0,
            AnnotationKind::Highlight,
            vec![Rect {
                x: 72.0,
                y: 70.0,
                w: 108.0,
                h: 18.0,
            }],
            [1.0, 0.92, 0.23],
            "First",
            "Note 1",
            "Author",
        )
        .unwrap();
    let id2 = session
        .add_sticky_note(0, 120.0, 140.0, [0.48, 0.91, 0.56], "Second", "Author")
        .unwrap();
    assert_eq!(session.annotations().len(), 2);

    // Edit contents (1 undo step)
    session.update_annotation_contents(&id2, "Second updated").unwrap();
    assert_eq!(
        session.annotations().iter().find(|a| a.id == id2).unwrap().contents,
        "Second updated"
    );

    // Undo edit -> restores "Second"
    assert!(session.undo());
    assert_eq!(
        session.annotations().iter().find(|a| a.id == id2).unwrap().contents,
        "Second"
    );

    // Undo note add -> only id1 remains
    assert!(session.undo());
    assert_eq!(session.annotations().len(), 1);
    assert_eq!(session.annotations()[0].id, id1);

    // Redo note add -> 2 annotations again
    assert!(session.redo());
    assert_eq!(session.annotations().len(), 2);

    // Delete id1 -> 1 undo step
    assert!(session.delete_annotation(&id1).unwrap());
    assert_eq!(session.annotations().len(), 1);
    assert!(session.undo());
    assert_eq!(session.annotations().len(), 2);
}

#[test]
fn round_trip_preserves_forms_attachments_and_ocg_layers() {
    let rich = make_rich_pdf_with_forms_attachments_and_layers();
    let base_doc = Document::open(rich.clone(), Limits::standalone()).expect("open rich");
    assert_eq!(base_doc.embedded_files().len(), 1);
    assert_eq!(base_doc.embedded_files()[0].name, "report.txt");

    let mut session = EditSession::open(rich.clone(), Limits::standalone()).expect("edit rich");
    session
        .add_text_markup(
            0,
            AnnotationKind::Highlight,
            vec![Rect {
                x: 72.0,
                y: 70.0,
                w: 168.0,
                h: 18.0,
            }],
            [1.0, 0.92, 0.23],
            "Rich PDF",
            "تحقق من المرفقات والطبقات",
            "مراجع",
        )
        .unwrap();
    session
        .add_sticky_note(0, 420.0, 120.0, [0.45, 0.78, 1.0], "ملاحظة على النموذج", "مراجع")
        .unwrap();

    for mode in [SaveMode::Incremental, SaveMode::Compact] {
        let saved = session.save_bytes(mode).expect("save rich");
        if mode == SaveMode::Incremental {
            assert!(saved.starts_with(&rich), "incremental must preserve exact prefix");
        }
        let reopened = Document::open(saved.clone(), Limits::standalone()).expect("reopen rich");

        // 1. New annotations present
        let anns = read_annotations(&reopened);
        assert_eq!(anns.len(), 2, "mode={mode:?} must contain both new annotations");

        // 2. Embedded attachment preserved with exact name & byte size
        let files = reopened.embedded_files();
        assert_eq!(files.len(), 1, "mode={mode:?} must preserve embedded attachment");
        assert_eq!(files[0].name, "report.txt");
        assert_eq!(files[0].size_bytes, Some(b"Wathaeq Attachment Payload 2026".len()));

        // 3. AcroForm + fields preserved in catalog
        let xref = reopened.raw_pdf().xref();
        let cat = xref
            .get::<hayro_syntax::object::Dict<'_>>(xref.root_id())
            .expect("catalog");
        assert!(
            cat.contains_key(b"AcroForm"),
            "mode={mode:?} must preserve /AcroForm"
        );
        let acro = cat
            .get::<hayro_syntax::object::Dict<'_>>(b"AcroForm")
            .expect("acroform dict");
        let fields = acro
            .get::<hayro_syntax::object::Array<'_>>(b"Fields")
            .expect("fields array");
        assert_eq!(
            fields.raw_iter().count(),
            2,
            "mode={mode:?} must preserve both AcroForm fields (FullName + Agreed)"
        );

        // 4. OCG layers preserved in /OCProperties
        assert!(
            cat.contains_key(b"OCProperties"),
            "mode={mode:?} must preserve /OCProperties layers"
        );
        let ocp = cat
            .get::<hayro_syntax::object::Dict<'_>>(b"OCProperties")
            .expect("ocp dict");
        let ocgs = ocp
            .get::<hayro_syntax::object::Array<'_>>(b"OCGs")
            .expect("ocgs array");
        assert_eq!(
            ocgs.raw_iter().count(),
            2,
            "mode={mode:?} must preserve both OCG layers"
        );
    }
}

#[test]
fn round_trip_preserves_digital_signature_and_warns_before_breaking() {
    let signed = make_signed_pdf_fixture();
    let mut session = EditSession::open(signed.clone(), Limits::standalone()).expect("open signed");
    assert!(session.has_digital_signatures());

    session
        .add_sticky_note(0, 300.0, 200.0, [1.0, 0.92, 0.23], "تعليق على العقد الموقّع", "مراجع")
        .unwrap();

    // Compact impact explicitly warns in plain EN + AR that signatures will break.
    let compact_opts = SaveOptions {
        mode: SaveMode::Compact,
        allow_decrypt: false,
    };
    let impact_compact = session.inspect_save_impact(compact_opts);
    assert!(impact_compact.breaks_signatures);
    assert!(impact_compact.plain_summary(false).contains("signature"));
    assert!(impact_compact.plain_summary(true).contains("التوقيعات"));

    // Refuses to break signatures unless explicitly confirmed.
    let dir = std::env::temp_dir().join(format!("wathaeq-signed-guard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let compact_path = dir.join("broken.pdf");
    let err = session.save_to_path_verified(&compact_path, compact_opts, false, false);
    assert!(err.is_err(), "must refuse breaking signature without confirmation");
    assert!(!compact_path.exists());

    // Incremental save preserves exact original signed bytes verbatim!
    let inc_opts = SaveOptions {
        mode: SaveMode::Incremental,
        allow_decrypt: false,
    };
    let inc_path = dir.join("signed-copy.pdf");
    let impact_inc = session
        .save_to_path_verified(&inc_path, inc_opts, false, false)
        .expect("incremental verified save on signed PDF");
    assert!(!impact_inc.breaks_signatures);

    let saved_bytes = std::fs::read(&inc_path).unwrap();
    assert!(
        saved_bytes.starts_with(&signed),
        "signed PDF incremental copy MUST keep original byte prefix verbatim"
    );
    let reopened = Document::open(saved_bytes, Limits::standalone()).expect("reopen signed copy");
    assert!(!reopened.security_report().signatures.is_empty());
    assert_eq!(read_annotations(&reopened).len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn round_trip_encrypted_pdf_warns_and_requires_explicit_decrypt_consent() {
    let enc = make_encrypted_pdf_fixture("secret");
    // Opening without password fails with PasswordRequired.
    assert!(matches!(
        Document::open(enc.clone(), Limits::standalone()),
        Err(Error::PasswordRequired)
    ));

    let mut session =
        EditSession::open_with_password(enc, "secret", Limits::standalone()).expect("open with pw");
    assert!(session.requires_decrypt_consent());
    session
        .add_sticky_note(0, 120.0, 120.0, [1.0, 0.92, 0.23], "ملاحظة على ملف مشفّر", "مستخدم")
        .unwrap();

    // Plain-language pre-save impact names encryption removal in EN + AR.
    let compact_no_consent = SaveOptions {
        mode: SaveMode::Compact,
        allow_decrypt: false,
    };
    let impact = session.inspect_save_impact(compact_no_consent);
    assert!(impact.requires_decrypt_consent);
    assert!(impact.plain_summary(false).contains("encryption"));
    assert!(impact.plain_summary(true).contains("كلمة المرور"));

    // Saving without allow_decrypt fails closed.
    assert!(matches!(
        session.save_bytes_with_options(compact_no_consent),
        Err(Error::EncryptionUnsupported(_))
    ));
    assert!(matches!(
        session.save_bytes(SaveMode::Incremental),
        Err(Error::EncryptionUnsupported(_))
    ));

    // With explicit allow_decrypt in Compact mode, save succeeds and preserves content + note!
    let compact_ok = SaveOptions {
        mode: SaveMode::Compact,
        allow_decrypt: true,
    };
    let out = session
        .save_bytes_with_options(compact_ok)
        .expect("explicit decrypt compact save");
    session
        .verify_saved_bytes(&out, compact_ok)
        .expect("verify decrypted copy");
    let reopened = Document::open(out, Limits::standalone()).expect("reopen decrypted copy");
    assert!(reopened.page_text(0).unwrap().text.contains("Secret Encrypted Page"));
    assert_eq!(read_annotations(&reopened).len(), 1);
}

#[test]
fn verified_save_refuses_externally_modified_file_and_keeps_original_on_verify_failure() {
    let dir = std::env::temp_dir().join(format!("wathaeq-verified-save-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let orig_path = dir.join("doc.pdf");
    let base = make_simple_text_pdf();
    std::fs::write(&orig_path, &base).unwrap();

    let mut session = EditSession::open(base.clone(), Limits::standalone()).expect("open");
    session
        .add_sticky_note(0, 90.0, 90.0, [1.0, 0.92, 0.23], "Safe save", "Tester")
        .unwrap();

    // 1. Simulate a verification failure: original file MUST remain untouched with zero temp files!
    let fp = SourceFingerprint::of_bytes(&base);
    let fail_res = write_verified_atomic(&orig_path, b"not-a-valid-pdf", Some(&fp), |_| {
        Err(Error::VerificationFailed("corrupt output".to_string()))
    });
    assert!(matches!(fail_res, Err(Error::VerificationFailed(_))));
    assert_eq!(std::fs::read(&orig_path).unwrap(), base);
    let files_after_fail: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(files_after_fail.len(), 1, "temp file must be cleaned up on verify failure");

    // 2. Simulate an external writer modifying the file on disk after it was read!
    let mut externally_modified = base.clone();
    externally_modified.extend_from_slice(b"\n% external edit\n");
    std::fs::write(&orig_path, &externally_modified).unwrap();

    let overwrite_err = session.save_to_path_verified(
        &orig_path,
        SaveOptions {
            mode: SaveMode::Incremental,
            allow_decrypt: false,
        },
        true,
        false,
    );
    assert!(
        matches!(overwrite_err, Err(Error::SourceModifiedOnDisk(_))),
        "must refuse overwriting file modified on disk, got {overwrite_err:?}"
    );
    assert_eq!(
        std::fs::read(&orig_path).unwrap(),
        externally_modified,
        "externally modified file must remain untouched"
    );

    // 3. When original is unchanged on disk, verified overwrite succeeds cleanly!
    std::fs::write(&orig_path, &base).unwrap();
    session
        .save_to_path_verified(
            &orig_path,
            SaveOptions {
                mode: SaveMode::Incremental,
                allow_decrypt: false,
            },
            true,
            false,
        )
        .expect("verified overwrite when unchanged");
    let updated = std::fs::read(&orig_path).unwrap();
    assert!(updated.starts_with(&base));
    let reopened = Document::open(updated, Limits::standalone()).unwrap();
    assert_eq!(read_annotations(&reopened).len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore]
fn generate_ci_sample_annotated_pdf() {
    let base = make_simple_text_pdf();
    let mut session = EditSession::open(base, Limits::standalone()).expect("open");
    session
        .add_text_markup(
            0,
            AnnotationKind::Highlight,
            vec![Rect {
                x: 72.0,
                y: 70.0,
                w: 208.0,
                h: 18.0,
            }],
            [1.0, 0.92, 0.23],
            "Wathaeq PDF",
            "مراجعة الفقرة العربية",
            "كاتب",
        )
        .unwrap();
    session
        .add_text_markup(
            0,
            AnnotationKind::Underline,
            vec![Rect {
                x: 72.0,
                y: 96.0,
                w: 128.0,
                h: 16.0,
            }],
            [0.2, 0.55, 0.95],
            "Second line",
            "",
            "كاتب",
        )
        .unwrap();
    let note_id = session
        .add_sticky_note(
            0,
            450.0,
            80.0,
            [1.0, 0.92, 0.23],
            "مراجعة الفقرة العربية — ملاحظة",
            "مراجع",
        )
        .unwrap();
    session
        .reply_to_annotation(&note_id, "تم اعتماد التعديل", "مدقق")
        .unwrap();
    let out = std::path::PathBuf::from("/tmp/wathaeq-ci-annotated.pdf");
    session
        .save_to_path_verified(
            &out,
            SaveOptions {
                mode: SaveMode::Incremental,
                allow_decrypt: false,
            },
            false,
            false,
        )
        .expect("write ci sample");
}
