// SPDX-License-Identifier: MPL-2.0
//! Property updates through both production writers.
use hayro_syntax::object::Stream;
use wathaeq_core::{properties::Fields, EditSession, Limits, SaveMode};

const PACKET: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><r:RDF xmlns:r="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<r:Description xmlns:p="http://ns.adobe.com/pdf/1.3/" xmlns:d="http://purl.org/dc/elements/1.1/" p:Keywords="old" p:Producer="Keep me">
<d:title>old</d:title><d:creator><r:Seq><r:li>old</r:li></r:Seq></d:creator>
<d:description>old</d:description><d:subject>old</d:subject></r:Description></r:RDF></x:xmpmeta>"#;

fn sample(packet: Option<&str>, signed: bool) -> EditSession {
    let meta = if packet.is_some() {
        "/Metadata 6 0 R"
    } else {
        ""
    };
    let mut objects = vec![
        format!("<< /Type /Catalog /Pages 2 0 R {meta} >>"),
        "<< /Type /Pages /Count 1 /Kids [3 0 R] >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Resources << /Font << /F1 4 0 R /F2 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >> >> >> >>".into(),
        "<< /Type /Font /Subtype /Type0 /BaseFont /ABCDEF+Example /Encoding /Identity-H /DescendantFonts [<< /Subtype /CIDFontType0 /FontDescriptor << /FontFile3 5 0 R >> >>] >>".into(),
        "<< /Length 0 >>\nstream\n\nendstream".into(),
    ];
    if let Some(xml) = packet {
        objects.push(format!(
            "<< /Type /Metadata /Subtype /XML /Length {} >>\nstream\n{xml}\nendstream",
            xml.len()
        ));
    }
    if signed {
        objects.push("<< /Type /Sig /ByteRange [0 1 3 1] /Contents <00> >>".into());
    }
    objects.push(r"<< /CreationDate (D:20250101) /Creator (Café) /Custom (keep) >>".into());
    let mut pdf = "%PDF-1.7\n".to_owned();
    let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for (i, obj) in objects.iter().enumerate() {
        xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
        pdf.push_str(&format!("{} 0 obj\n{obj}\nendobj\n", i + 1));
    }
    pdf.push_str(&format!(
        "{xref}trailer\n<< /Root 1 0 R /Info {} 0 R /Size {} >>\nstartxref\n{}\n%%EOF\n",
        objects.len(),
        objects.len() + 1,
        pdf.len()
    ));
    EditSession::open(pdf.into_bytes(), Limits::standalone()).unwrap()
}

fn values() -> Fields {
    Fields {
        title: "عنوان <تجربة> & PDF".into(),
        author: "سارة أحمد".into(),
        subject: "مراجعة".into(),
        keywords: "كتاب، بحث".into(),
    }
}

#[test]
fn arabic_info_and_both_keyword_representations_agree() {
    for mode in [SaveMode::Compact, SaveMode::Incremental] {
        let mut e = sample(Some(PACKET), false);
        assert_eq!(e.properties().fields.title, "old");
        e.set_properties(values(), false).unwrap();
        assert!(e.is_dirty() && e.undo());
        assert_eq!(e.properties().fields.title, "old");
        assert!(e.redo());
        let recovered = EditSession::from_recovery(
            &e.recovery_bytes(None).unwrap(),
            None,
            Limits::standalone(),
        )
        .unwrap();
        assert_eq!(recovered.properties().fields, values());
        let out = e.save_bytes(mode).unwrap();
        let opened = EditSession::open(out, Limits::standalone()).unwrap();
        let info = opened.base_document().metadata();
        assert_eq!(info.title.as_deref(), Some(values().title.as_str()));
        assert_eq!(info.author.as_deref(), Some(values().author.as_str()));
        assert_eq!(info.subject.as_deref(), Some(values().subject.as_str()));
        assert_eq!(opened.properties().fields, values());
        assert_eq!(opened.properties().creator, "Café");
        assert_eq!(opened.properties().created, "D:20250101");
        let x = opened.base_document().raw_pdf().xref();
        let cat = x
            .get::<hayro_syntax::object::Dict<'_>>(x.root_id())
            .unwrap();
        let stream = cat.get::<Stream<'_>>(b"Metadata").unwrap();
        let raw = stream.raw_data();
        let xml = std::str::from_utf8(raw.as_ref()).unwrap();
        let doc = roxmltree::Document::parse(xml).unwrap();
        assert!(!xml.contains("old") && xml.contains("Keep me"));
        for (key, expected) in [
            ("title", values().title),
            ("creator", values().author),
            ("description", values().subject),
            ("Keywords", values().keywords),
            ("subject", "كتاببحث".to_owned()),
        ] {
            let element = doc
                .descendants()
                .find(|n| n.tag_name().name() == key)
                .unwrap();
            assert_eq!(
                element
                    .descendants()
                    .filter(|n| n.is_text())
                    .filter_map(|n| n.text())
                    .collect::<String>(),
                expected
            );
        }
    }
}

#[test]
fn direct_and_composite_fonts_include_encoding_embedding_and_subset() {
    let p = sample(None, false).properties();
    assert_eq!(p.fonts.len(), 2);
    let cid = p.fonts.iter().find(|f| f.name == "ABCDEF+Example").unwrap();
    assert!(cid.embedded && cid.subset && cid.kind.contains("CIDFontType0"));
    assert_eq!(cid.encoding, "Identity-H");
    let simple = p.fonts.iter().find(|f| f.name == "Helvetica").unwrap();
    assert!(!simple.embedded && !simple.subset);
    assert_eq!(simple.kind, "Type1");
    assert_eq!(simple.encoding, "WinAnsiEncoding");
}

#[test]
fn consent_precedes_edits_and_bad_xmp_cannot_be_left_stale() {
    let mut e = sample(None, true);
    assert!(e.properties().signed);
    assert!(e.set_properties(values(), false).is_err());
    assert!(!e.is_dirty());
    e.set_properties(values(), true).unwrap();
    let opened = EditSession::open(
        e.save_bytes(SaveMode::Incremental).unwrap(),
        Limits::standalone(),
    )
    .unwrap();
    assert_eq!(opened.properties().fields, values());
    let mut bad = sample(Some("<broken>"), false);
    assert!(bad.set_properties(values(), true).is_err());
    assert!(!bad.is_dirty());
}
