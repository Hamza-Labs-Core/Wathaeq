// SPDX-License-Identifier: MPL-2.0
//! Integration tests for interactive AcroForm filling (#17), Arabic contextual shaping in saved
//! `/AP /N` appearance streams, zero-script safety, hostile cyclic bounds, and data-loss
//! round-trip preservation (forms, signatures, attachments, OCG layers, encrypted PDFs).

use pdf_writer::{Content, Name, Pdf, Ref, Str};
use wathaeq_core::{
    read_form_fields, Document, EditSession, Error, FormFieldKind, FormValue, Limits, SaveMode,
    SaveOptions,
};

/// Build a real PDF containing interactive text (RTL + LTR), checkbox, radio group, dropdown
/// choice, read-only signature field, calculation/validation scripts (`/CO`, `/AA /C`, `/A /JS`),
/// an embedded attachment (`/EmbeddedFiles`), and OCG layers (`/OCProperties`).
fn make_interactive_form_pdf(with_scripts: bool, with_sig: bool) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let cat_ref = Ref::new(1);
    let pages_ref = Ref::new(2);
    let page_ref = Ref::new(3);
    let content_ref = Ref::new(4);
    let font_ref = Ref::new(5);
    let name_field_ref = Ref::new(6);
    let check_field_ref = Ref::new(7);
    let choice_field_ref = Ref::new(8);
    let radio_parent_ref = Ref::new(9);
    let radio_k1_ref = Ref::new(10);
    let radio_k2_ref = Ref::new(11);
    let acroform_ref = Ref::new(12);
    let ef_stream_ref = Ref::new(13);
    let filespec_ref = Ref::new(14);
    let ef_names_ref = Ref::new(15);
    let names_ref = Ref::new(16);
    let ocg_ref = Ref::new(17);
    let sig_widget_ref = Ref::new(18);
    let sig_val_ref = Ref::new(19);

    {
        let mut cat = pdf.indirect(cat_ref).dict();
        cat.pair(Name(b"Type"), Name(b"Catalog"));
        cat.pair(Name(b"Pages"), pages_ref);
        cat.pair(Name(b"AcroForm"), acroform_ref);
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
        {
            let mut annots = page.insert(Name(b"Annots")).array();
            annots
                .item(name_field_ref)
                .item(check_field_ref)
                .item(choice_field_ref)
                .item(radio_k1_ref)
                .item(radio_k2_ref);
            if with_sig {
                annots.item(sig_widget_ref);
            }
        }
        page.insert(Name(b"Resources"))
            .dict()
            .insert(Name(b"Font"))
            .dict()
            .pair(Name(b"F1"), font_ref);
    }

    let mut content = Content::new();
    content.begin_text();
    content.set_font(Name(b"F1"), 14.0);
    content.next_line(72.0, 780.0);
    content.show(Str(b"Application Form"));
    content.end_text();
    pdf.stream(content_ref, &content.finish());
    pdf.type1_font(font_ref).base_font(Name(b"Helvetica"));

    // 1. RTL Arabic Text Field (`FullName`, /Q 2 = right-aligned)
    {
        let mut f = pdf.indirect(name_field_ref).dict();
        f.pair(Name(b"Type"), Name(b"Annot"));
        f.pair(Name(b"Subtype"), Name(b"Widget"));
        f.pair(Name(b"FT"), Name(b"Tx"));
        f.pair(Name(b"T"), Str(b"FullName"));
        f.pair(Name(b"Q"), 2i32);
        f.pair(Name(b"V"), Str(b""));
        f.insert(Name(b"Rect"))
            .array()
            .items([200.0f32, 700.0, 520.0, 732.0]);
        f.pair(Name(b"P"), page_ref);
        if with_scripts {
            let mut aa = f.insert(Name(b"AA")).dict();
            let mut calc = aa.insert(Name(b"C")).dict();
            calc.pair(Name(b"S"), Name(b"JavaScript"));
            calc.pair(Name(b"JS"), Str(b"event.value = 'PWNED';"));
        }
    }

    // 2. Checkbox (`Accepted`)
    {
        let mut f = pdf.indirect(check_field_ref).dict();
        f.pair(Name(b"Type"), Name(b"Annot"));
        f.pair(Name(b"Subtype"), Name(b"Widget"));
        f.pair(Name(b"FT"), Name(b"Btn"));
        f.pair(Name(b"T"), Str(b"Accepted"));
        f.pair(Name(b"V"), Name(b"Off"));
        f.pair(Name(b"AS"), Name(b"Off"));
        f.insert(Name(b"Rect"))
            .array()
            .items([200.0f32, 650.0, 218.0, 668.0]);
        f.pair(Name(b"P"), page_ref);
    }

    // 3. Choice Dropdown (`City`)
    {
        let mut f = pdf.indirect(choice_field_ref).dict();
        f.pair(Name(b"Type"), Name(b"Annot"));
        f.pair(Name(b"Subtype"), Name(b"Widget"));
        f.pair(Name(b"FT"), Name(b"Ch"));
        f.pair(Name(b"Ff"), 1i32 << 17); // Combo box
        f.pair(Name(b"T"), Str(b"City"));
        f.insert(Name(b"Opt"))
            .array()
            .item(Str(b"Riyadh"))
            .item(Str(b"Cairo"))
            .item(Str(b"Amman"));
        f.insert(Name(b"Rect"))
            .array()
            .items([200.0f32, 600.0, 420.0, 628.0]);
        f.pair(Name(b"P"), page_ref);
    }

    // 4. Radio Group (`Plan`: Basic / Pro)
    {
        let mut p = pdf.indirect(radio_parent_ref).dict();
        p.pair(Name(b"FT"), Name(b"Btn"));
        p.pair(Name(b"Ff"), 1i32 << 15); // Radio flag
        p.pair(Name(b"T"), Str(b"Plan"));
        p.pair(Name(b"V"), Name(b"Off"));
        p.insert(Name(b"Kids"))
            .array()
            .item(radio_k1_ref)
            .item(radio_k2_ref);
    }
    {
        let mut k1 = pdf.indirect(radio_k1_ref).dict();
        k1.pair(Name(b"Type"), Name(b"Annot"));
        k1.pair(Name(b"Subtype"), Name(b"Widget"));
        k1.pair(Name(b"Parent"), radio_parent_ref);
        k1.pair(Name(b"AS"), Name(b"Off"));
        k1.insert(Name(b"Rect"))
            .array()
            .items([200.0f32, 550.0, 216.0, 566.0]);
        k1.pair(Name(b"P"), page_ref);
        k1.insert(Name(b"AP"))
            .dict()
            .insert(Name(b"N"))
            .dict()
            .pair(Name(b"Basic"), content_ref);
    }
    {
        let mut k2 = pdf.indirect(radio_k2_ref).dict();
        k2.pair(Name(b"Type"), Name(b"Annot"));
        k2.pair(Name(b"Subtype"), Name(b"Widget"));
        k2.pair(Name(b"Parent"), radio_parent_ref);
        k2.pair(Name(b"AS"), Name(b"Off"));
        k2.insert(Name(b"Rect"))
            .array()
            .items([260.0f32, 550.0, 276.0, 566.0]);
        k2.pair(Name(b"P"), page_ref);
        k2.insert(Name(b"AP"))
            .dict()
            .insert(Name(b"N"))
            .dict()
            .pair(Name(b"Pro"), content_ref);
    }

    if with_sig {
        {
            let mut sw = pdf.indirect(sig_widget_ref).dict();
            sw.pair(Name(b"Type"), Name(b"Annot"));
            sw.pair(Name(b"Subtype"), Name(b"Widget"));
            sw.pair(Name(b"FT"), Name(b"Sig"));
            sw.pair(Name(b"T"), Str(b"CertSig1"));
            sw.pair(Name(b"V"), sig_val_ref);
            sw.insert(Name(b"Rect"))
                .array()
                .items([72.0f32, 100.0, 260.0, 150.0]);
            sw.pair(Name(b"P"), page_ref);
        }
        {
            let mut sv = pdf.indirect(sig_val_ref).dict();
            sv.pair(Name(b"Type"), Name(b"Sig"));
            sv.pair(Name(b"Filter"), Name(b"Adobe.PPKLite"));
            sv.pair(Name(b"SubFilter"), Name(b"adbe.pkcs7.detached"));
            sv.insert(Name(b"ByteRange"))
                .array()
                .items([0i32, 100, 120, 200]);
            sv.pair(Name(b"Contents"), Str(&[0x30, 0x82, 0x00, 0x10]));
        }
    }

    // AcroForm dictionary
    {
        let mut af = pdf.indirect(acroform_ref).dict();
        {
            let mut fields = af.insert(Name(b"Fields")).array();
            fields
                .item(name_field_ref)
                .item(check_field_ref)
                .item(choice_field_ref)
                .item(radio_parent_ref);
            if with_sig {
                fields.item(sig_widget_ref);
            }
        }
        if with_scripts {
            af.insert(Name(b"CO")).array().item(name_field_ref);
        }
        af.pair(Name(b"DA"), Str(b"/F1 12 Tf 0 g"));
    }

    // Embedded attachment
    {
        let mut ef = pdf.stream(ef_stream_ref, b"Form Attachment Data");
        ef.pair(Name(b"Type"), Name(b"EmbeddedFile"));
    }
    {
        let mut fs = pdf.indirect(filespec_ref).dict();
        fs.pair(Name(b"Type"), Name(b"Filespec"));
        fs.pair(Name(b"F"), Str(b"guide.txt"));
        fs.insert(Name(b"EF")).dict().pair(Name(b"F"), ef_stream_ref);
    }
    {
        let mut efn = pdf.indirect(ef_names_ref).dict();
        let mut arr = efn.insert(Name(b"Names")).array();
        arr.item(Str(b"guide.txt"));
        arr.item(filespec_ref);
    }
    {
        let mut names = pdf.indirect(names_ref).dict();
        names.pair(Name(b"EmbeddedFiles"), ef_names_ref);
    }

    // OCG Layer
    {
        let mut o = pdf.indirect(ocg_ref).dict();
        o.pair(Name(b"Type"), Name(b"OCG"));
        o.pair(Name(b"Name"), Str(b"Form-Grid-Layer"));
    }

    pdf.finish()
}

#[test]
fn fill_arabic_rtl_text_checkbox_choice_radio_and_round_trip_incremental_and_compact() {
    let raw = make_interactive_form_pdf(true, false);
    let mut sess = EditSession::open(raw.clone(), Limits::standalone()).expect("open form");

    let insp = sess.form_inspection();
    assert!(
        insp.has_ignored_scripts,
        "must detect /CO and /AA /JS form scripts"
    );
    assert!(insp.ignored_script_count >= 2);
    assert!(insp.ignored_scripts_notice(false).contains("ignored"));
    assert!(insp.ignored_scripts_notice(true).contains("تجاهل"));
    assert_eq!(insp.fields.len(), 4);

    let full_name_field = insp.fields.iter().find(|f| f.name == "FullName").unwrap();
    assert!(full_name_field.rtl, "/Q 2 field must be detected as RTL");

    // Fill Arabic text with contextual joining, Lam-Alef, and digits!
    sess.set_form_value(
        "FullName",
        FormValue::Text("أحمد السلام العلي ٢٠٢٦".to_string()),
    )
    .expect("set Arabic name");
    sess.set_form_value("Accepted", FormValue::Bool(true))
        .expect("check Accepted");
    sess.set_form_value("City", FormValue::Choice("Riyadh".to_string()))
        .expect("select City");
    sess.set_form_value("Plan", FormValue::Choice("Pro".to_string()))
        .expect("select Radio Plan");

    // Undo / redo works one step per field edit
    assert!(sess.undo());
    assert_eq!(
        sess.form_inspection()
            .fields
            .iter()
            .find(|f| f.name == "Plan")
            .unwrap()
            .value,
        FormValue::Choice(String::new())
    );
    assert!(sess.redo());
    assert_eq!(
        sess.form_inspection()
            .fields
            .iter()
            .find(|f| f.name == "Plan")
            .unwrap()
            .value,
        FormValue::Choice("Pro".to_string())
    );

    for mode in [SaveMode::Incremental, SaveMode::Compact] {
        let saved = sess.save_bytes(mode).expect("save filled form");
        if mode == SaveMode::Incremental {
            assert!(saved.starts_with(&raw), "incremental must preserve exact original bytes");
        }
        sess.verify_saved_bytes(
            &saved,
            SaveOptions {
                mode,
                allow_decrypt: false,
            },
        )
        .expect("verify saved filled form");

        let reopened = Document::open(saved, Limits::standalone()).expect("reopen");
        let after = read_form_fields(&reopened);

        // Values round-trip accurately and zero scripts ran (`event.value = 'PWNED'` NEVER executed!)
        assert_eq!(
            after.fields.iter().find(|f| f.name == "FullName").unwrap().value,
            FormValue::Text("أحمد السلام العلي ٢٠٢٦".to_string())
        );
        assert_eq!(
            after.fields.iter().find(|f| f.name == "Accepted").unwrap().value,
            FormValue::Bool(true)
        );
        assert_eq!(
            after.fields.iter().find(|f| f.name == "City").unwrap().value,
            FormValue::Choice("Riyadh".to_string())
        );
        assert_eq!(
            after.fields.iter().find(|f| f.name == "Plan").unwrap().value,
            FormValue::Choice("Pro".to_string())
        );

        // Self-contained `/AP /N` appearance stream was generated for FullName!
        let full_field = after.fields.iter().find(|f| f.name == "FullName").unwrap();
        let xref = reopened.raw_pdf().xref();
        let wdict = xref
            .get::<hayro_syntax::object::Dict<'_>>(
                hayro_syntax::object::ObjectIdentifier::new(full_field.obj_id, 0),
            )
            .expect("widget dict");
        assert!(
            wdict.contains_key(b"AP"),
            "mode={mode:?} must write self-contained /AP appearance stream for Arabic form field"
        );

        // Embedded attachment and OCG layer survive round-trip untouched!
        assert_eq!(reopened.embedded_files().len(), 1);
        assert_eq!(reopened.embedded_files()[0].name, "guide.txt");
        let cat = xref
            .get::<hayro_syntax::object::Dict<'_>>(xref.root_id())
            .expect("catalog");
        assert!(cat.contains_key(b"OCProperties"));
    }
}

#[test]
fn signed_form_rejects_editing_sig_field_and_preserves_signature_on_incremental_save() {
    let signed = make_interactive_form_pdf(false, true);
    let mut sess = EditSession::open(signed.clone(), Limits::standalone()).expect("open signed form");
    assert!(sess.has_digital_signatures());

    let insp = sess.form_inspection();
    let sig_field = insp.fields.iter().find(|f| f.name == "CertSig1").unwrap();
    assert!(matches!(sig_field.kind, FormFieldKind::SignatureReadOnly));
    assert!(sig_field.read_only);
    assert!(
        sess.set_form_value("CertSig1", FormValue::Text("forged".to_string()))
            .is_err(),
        "certificate signature field must be read-only"
    );

    sess.set_form_value("FullName", FormValue::Text("فاطمة".to_string()))
        .unwrap();

    // Compact mode must report breaking signature and refuse without confirmation.
    let dir = std::env::temp_dir().join(format!("wathaeq-form-signed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let compact_out = dir.join("broken.pdf");
    assert!(sess
        .save_to_path_verified(
            &compact_out,
            SaveOptions {
                mode: SaveMode::Compact,
                allow_decrypt: false,
            },
            false,
            false,
        )
        .is_err());

    // Incremental save preserves signed bytes verbatim!
    let inc_out = dir.join("filled-signed.pdf");
    sess.save_to_path_verified(
        &inc_out,
        SaveOptions {
            mode: SaveMode::Incremental,
            allow_decrypt: false,
        },
        false,
        false,
    )
    .expect("incremental verified save");
    let saved = std::fs::read(&inc_out).unwrap();
    assert!(saved.starts_with(&signed));

    // On-disk modification guard refuses overwriting externally changed file!
    let orig_path = dir.join("orig.pdf");
    std::fs::write(&orig_path, &signed).unwrap();
    let mut modified = signed.clone();
    modified.push(b'\n');
    std::fs::write(&orig_path, &modified).unwrap();
    assert!(matches!(
        sess.save_to_path_verified(
            &orig_path,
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
fn hostile_cyclic_kids_stay_bounded_and_never_hang() {
    let mut pdf = Pdf::new();
    let cat_ref = Ref::new(1);
    let pages_ref = Ref::new(2);
    let page_ref = Ref::new(3);
    let acro_ref = Ref::new(4);
    let f1_ref = Ref::new(5);
    let f2_ref = Ref::new(6);

    {
        let mut cat = pdf.indirect(cat_ref).dict();
        cat.pair(Name(b"Type"), Name(b"Catalog"));
        cat.pair(Name(b"Pages"), pages_ref);
        cat.pair(Name(b"AcroForm"), acro_ref);
    }
    pdf.pages(pages_ref).kids([page_ref]).count(1);
    {
        let mut p = pdf.indirect(page_ref).dict();
        p.pair(Name(b"Type"), Name(b"Page"));
        p.pair(Name(b"Parent"), pages_ref);
        p.insert(Name(b"MediaBox"))
            .array()
            .items([0.0f32, 0.0, 400.0, 400.0]);
    }
    {
        let mut af = pdf.indirect(acro_ref).dict();
        af.insert(Name(b"Fields")).array().item(f1_ref);
    }
    // Mutual cycle: f1 -> Kids [f2], f2 -> Kids [f1]
    {
        let mut f1 = pdf.indirect(f1_ref).dict();
        f1.pair(Name(b"T"), Str(b"CycleA"));
        f1.insert(Name(b"Kids")).array().item(f2_ref);
    }
    {
        let mut f2 = pdf.indirect(f2_ref).dict();
        f2.pair(Name(b"T"), Str(b"CycleB"));
        f2.insert(Name(b"Kids")).array().item(f1_ref);
    }

    let doc = Document::open(pdf.finish(), Limits::standalone()).expect("open cyclic");
    let insp = read_form_fields(&doc);
    assert!(insp.fields.is_empty(), "cyclic non-widget fields must terminate cleanly");
}

#[test]
fn round_trip_encrypted_pdf_with_form_warns_and_requires_decrypt_consent() {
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
    content.show(Str(b"Encrypted Form"));
    content.end_text();
    let enc_stream = rc4(&obj_key(4), &content.finish());
    let enc_name = rc4(&obj_key(6), b"SecretField");
    let enc_val = rc4(&obj_key(6), b"Old");

    let mut raw = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    let push = |raw: &mut Vec<u8>, offsets: &mut Vec<usize>, body: &[u8]| {
        offsets.push(raw.len());
        raw.extend_from_slice(body);
    };
    push(&mut raw, &mut offsets, b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /AcroForm 7 0 R >>\nendobj\n");
    push(&mut raw, &mut offsets, b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
    push(&mut raw, &mut offsets, b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R /Annots [6 0 R] /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n");
    let mut obj4 = format!("4 0 obj\n<< /Length {} >>\nstream\n", enc_stream.len()).into_bytes();
    obj4.extend_from_slice(&enc_stream);
    obj4.extend_from_slice(b"\nendstream\nendobj\n");
    push(&mut raw, &mut offsets, &obj4);
    push(&mut raw, &mut offsets, b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n");
    let obj6 = format!(
        "6 0 obj\n<< /Type /Annot /Subtype /Widget /FT /Tx /T {} /V {} /Rect [72 680 280 704] /P 3 0 R >>\nendobj\n",
        hex(&enc_name),
        hex(&enc_val),
    );
    push(&mut raw, &mut offsets, obj6.as_bytes());
    push(&mut raw, &mut offsets, b"7 0 obj\n<< /Fields [6 0 R] >>\nendobj\n");
    let obj8 = format!(
        "8 0 obj\n<< /Filter /Standard /V 1 /R 2 /Length 40 /P {p_val} /O {} /U {} >>\nendobj\n",
        hex(&o_entry),
        hex(&u_entry),
    );
    push(&mut raw, &mut offsets, obj8.as_bytes());
    let xref_off = raw.len();
    raw.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
    for off in &offsets {
        raw.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    raw.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Encrypt 8 0 R /ID [{} {}] >>\nstartxref\n{xref_off}\n%%EOF\n",
            offsets.len() + 1,
            hex(file_id),
            hex(file_id),
        )
        .as_bytes(),
    );

    assert!(matches!(
        Document::open(raw.clone(), Limits::standalone()),
        Err(Error::PasswordRequired)
    ));
    let mut sess = EditSession::open_with_password(raw, "secret", Limits::standalone())
        .expect("open encrypted form");
    assert!(sess.requires_decrypt_consent());
    sess.set_form_value("SecretField", FormValue::Text("قيمة جديدة".to_string()))
        .expect("fill encrypted field");

    // Pre-save impact clearly names encryption removal in EN + AR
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

    // With explicit allow_decrypt consent in Compact mode, save succeeds and verifies cleanly
    let ok_opts = SaveOptions {
        mode: SaveMode::Compact,
        allow_decrypt: true,
    };
    let out = sess.save_bytes_with_options(ok_opts).expect("decrypted save");
    sess.verify_saved_bytes(&out, ok_opts).expect("verify saved");
    let reopened = Document::open(out, Limits::standalone()).expect("reopen decrypted");
    let insp = read_form_fields(&reopened);
    let f = insp.fields.iter().find(|f| f.name == "SecretField").unwrap();
    assert_eq!(f.value, FormValue::Text("قيمة جديدة".to_string()));
}

#[test]
#[ignore]
fn generate_ci_sample_filled_form_pdf() {
    let raw = make_interactive_form_pdf(true, false);
    let mut sess = EditSession::open(raw, Limits::standalone()).expect("open");
    sess.set_form_value(
        "FullName",
        FormValue::Text("أحمد السلام العلي".to_string()),
    )
    .unwrap();
    sess.set_form_value("Accepted", FormValue::Bool(true))
        .unwrap();
    sess.set_form_value("City", FormValue::Choice("Riyadh".to_string()))
        .unwrap();
    let out = std::path::PathBuf::from("/tmp/wathaeq-ci-filled-form.pdf");
    sess.save_to_path_verified(
        &out,
        SaveOptions {
            mode: SaveMode::Incremental,
            allow_decrypt: false,
        },
        false,
        false,
    )
    .expect("write ci sample form");
}
