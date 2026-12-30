// SPDX-License-Identifier: MPL-2.0
//! A build without the `write-text` feature: reading and saving are as ever, and whoever asks
//! for text that needs a font is told that there is none.
#![cfg(not(feature = "write-text"))]

use wathaeq_core::{
    find_matches, measure_text, untypable_letters, BatesConfig, Document, EditSession, Error,
    FieldValue, HeaderFooterConfig, Limits, OverlayLayer, SaveMode, SignPicture, WatermarkConfig,
    WatermarkContent,
};

const DATE: &str = "D:20261224101500Z";
const MODES: [SaveMode; 2] = [SaveMode::Incremental, SaveMode::Compact];

fn sample(lang: &str) -> Vec<u8> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    std::fs::read(root.join(format!("../docs/samples/agreement-{lang}.pdf"))).unwrap()
}

fn open(bytes: &[u8]) -> EditSession {
    EditSession::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

fn read(bytes: Vec<u8>, page: usize) -> String {
    let doc = Document::open(bytes, Limits::standalone()).unwrap();
    let text = doc.page_text(page).unwrap().text.clone();
    text
}

fn watermark(text: &str) -> OverlayLayer {
    OverlayLayer::Watermark(WatermarkConfig {
        content: WatermarkContent::Text {
            text: text.into(),
            font_size: 48.0,
            color: [0.5; 3],
        },
        ..WatermarkConfig::default()
    })
}

#[test]
fn files_are_read_searched_and_saved_as_ever() {
    for lang in ["en", "ar"] {
        let bytes = sample(lang);
        let before = read(bytes.clone(), 0);
        let word = before
            .split_whitespace()
            .find(|w| w.chars().count() > 4 && w.chars().all(char::is_alphabetic))
            .unwrap();
        assert!(!find_matches(0, &before, word).is_empty(), "{word}");
        let mut edit = open(&bytes);
        edit.rotate_pages(&[0], 90).unwrap();
        for mode in MODES {
            assert_eq!(read(edit.save_bytes(mode).unwrap(), 0), before);
        }
    }
}

#[test]
fn typed_text_is_refused_before_anything_changes() {
    let mut edit = open(&sample("en"));
    let quad = [60.0, 700.0, 160.0, 700.0, 60.0, 680.0, 160.0, 680.0];
    for text in ["Plain", "عربي"] {
        assert_eq!(untypable_letters(text), Err(Error::NoTextWriting));
        assert_eq!(measure_text(text, 14.0, None), Err(Error::NoTextWriting));
        let added = edit.add_text(0, quad, text, 14.0, [0; 3], "", DATE);
        assert_eq!(added.err(), Some(Error::NoTextWriting));
    }
    assert!(!edit.is_dirty() && !edit.can_undo());
    let signature = SignPicture::Typed {
        text: "Sara".into(),
        font: vec![0].into(),
        ink: [0; 3],
    };
    assert_eq!(signature.checked().err(), Some(Error::NoTextWriting));
}

fn header(text: &str) -> HeaderFooterConfig {
    HeaderFooterConfig {
        header_center: text.into(),
        filename: "عقد.pdf".into(),
        ..HeaderFooterConfig::default()
    }
}

fn bates(prefix: &str, font: Option<Vec<u8>>) -> OverlayLayer {
    OverlayLayer::Bates(BatesConfig {
        prefix: prefix.into(),
        font_bytes: font,
        ..BatesConfig::default()
    })
}

/// Nobody finds out at the save that a stamp keeps the file from being saved.
#[test]
fn a_stamp_that_needs_a_font_is_refused_at_once() {
    let right_to_left = HeaderFooterConfig {
        rtl: true,
        ..header("Contract")
    };
    let refused = [
        watermark("مسودة"),
        watermark("Entwurf für alle"),
        OverlayLayer::HeaderFooter(header("سري")),
        // The name of the file is not in the letters that every reader has.
        OverlayLayer::HeaderFooter(header("<<Filename>>")),
        OverlayLayer::HeaderFooter(right_to_left),
        bates("قضية-", None),
        // It was chosen, so nothing else may take its place.
        bates("CASE-", Some(vec![0])),
    ];
    let mut edit = open(&sample("en"));
    for layer in refused {
        assert_eq!(edit.add_overlay(layer).err(), Some(Error::NoTextWriting));
        assert!(!edit.is_dirty() && !edit.can_undo());
    }

    // Every reader has a font for these letters.
    edit.add_overlay(watermark("DRAFT")).unwrap();
    edit.add_overlay(OverlayLayer::HeaderFooter(header("Contract <<Date>>")))
        .unwrap();
    edit.add_overlay(bates("CASE-", None)).unwrap();
    for mode in MODES {
        let text = read(edit.save_bytes(mode).unwrap(), 0);
        for stamp in ["DRAFT", "Contract ", "CASE-000001"] {
            assert!(text.contains(stamp), "{stamp}: {text}");
        }
    }
}

#[test]
fn a_field_takes_letters_of_its_own_font_only() {
    let bodies = [
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [5 0 R] /DA (/Helv 0 Tf 0 g) \
         /DR << /Font << /Helv 4 0 R >> >> >> >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [5 0 R] >>",
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
        "<< /Type /Annot /Subtype /Widget /FT /Tx /T (name) /Rect [20 250 220 270] >>",
    ];
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in bodies.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let start = pdf.len();
    pdf.extend_from_slice(
        format!(
            "xref\n0 6\n{table}trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
        )
        .as_bytes(),
    );

    let mut edit = open(&pdf);
    let id = edit.form().fields[0].id;
    let arabic = edit.fill_field(id, FieldValue::Text("سارة".into()), &vec![0].into());
    assert_eq!(arabic.err(), Some(Error::NoTextWriting));
    assert!(!edit.is_dirty());
    let latin = edit.fill_field(id, FieldValue::Text("Sara".into()), &vec![0].into());
    assert_eq!(latin.unwrap(), Ok(true));
    let saved = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
    let form = saved.form();
    assert_eq!(form.fields[0].text, "Sara");
}

#[test]
fn dimensions_and_proofreading_keep_their_contents_without_a_font() {
    use wathaeq_core::{
        create,
        marks::{Measurement, Unit},
        MarkKind, NewMark, PageSize,
    };

    let mut edit = open(&create::blank(1, PageSize::Letter, Limits::standalone()).unwrap());
    let mark = |kind| NewMark {
        kind,
        quads: vec![[60., 700., 132., 700., 60., 680., 132., 680.]],
        color: [0; 3],
        text: "بديل".into(),
        author: String::new(),
        date: DATE.into(),
    };
    let line = Measurement {
        points: vec![[60., 640.], [132., 640.]],
        unit: Unit::Millimetres,
        scale: 1.,
        points_per_unit: 1.,
    };
    edit.add_measurement(0, mark(MarkKind::Distance), line, true)
        .unwrap();
    edit.add_mark(0, mark(MarkKind::ReplaceText)).unwrap();

    for mode in MODES {
        let saved = open(&edit.save_bytes(mode).unwrap());
        let marks = saved.marks().0;
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].kind, MarkKind::Distance);
        assert_eq!(marks[0].text, "٢٥٫٤ مم");
        assert_eq!(marks[1].kind, MarkKind::ReplaceText);
        assert_eq!(marks[1].text, "بديل");
    }
}

/// Whatever comes with it, a stamp in a comment file must not keep the others out.
#[test]
fn comments_are_exchanged_with_their_stamps_without_a_font() {
    use hayro_syntax::object::{Array, Dict, Name};
    use wathaeq_core::{
        create,
        marks::exchange::{export_session, export_web_session, import},
        MarkKind, PageSize, ReviewState,
    };

    let xfdf = r##"<xfdf><annots>
        <text page="0" rect="20,20,40,40" name="note"><contents>One</contents></text>
        <ink page="0" rect="0,0,90,90" name="ink"><inklist><gesture>10,10;50,60</gesture><gesture>60,60;80,20</gesture></inklist></ink>
        <stamp page="0" rect="100,100,220,140" name="known" icon="Approved" color="#008000" title="Sara"/>
        <stamp page="0" rect="300,100,340,220" name="own" icon="Custom" rotation="90"><contents>معتمد 42</contents></stamp>
        <text name="reply" inreplyto="known"><contents>Yes</contents></text>
        <text name="state" inreplyto="own" title="Omar" statemodel="Review" state="Accepted"/>
        </annots></xfdf>"##;
    let blank = create::blank(1, PageSize::Letter, Limits::standalone()).unwrap();
    let mut source = open(&blank);
    assert_eq!(import(&mut source, xfdf.as_bytes()).unwrap(), 5);
    let rows = source.marks().0;
    let files = [
        export_session(&source, &rows, false).unwrap(),
        export_session(&source, &rows, true).unwrap(),
        export_web_session(&source, &rows).unwrap(),
    ];
    for file in files {
        assert_eq!((file.exported, file.skipped), (5, 0));
        let mut edit = open(&blank);
        assert_eq!(import(&mut edit, &file.bytes).unwrap(), 5);
        assert_eq!(import(&mut edit, xfdf.as_bytes()).unwrap(), 0);
        for mode in MODES {
            let mut saved = open(&edit.save_bytes(mode).unwrap());
            let (old, new) = (edit.marks().0, saved.marks().0);
            assert_eq!(new.len(), 5);
            for (a, b) in old.iter().zip(&new) {
                assert_eq!((a.kind, &a.text, a.state), (b.kind, &b.text, b.state));
                assert_eq!((a.can_edit_text, a.can_move), (b.can_edit_text, b.can_move));
                let mut near = a.quads.as_flattened().iter().zip(b.quads.as_flattened());
                assert!(near.all(|(a, b)| (a - b).abs() < 0.01));
            }
            let stamps: Vec<_> = new.iter().filter(|m| m.kind == MarkKind::Stamp).collect();
            assert_eq!(stamps.len(), 2);
            assert_eq!(stamps[0].text, "Approved");
            assert_eq!(stamps[0].color, Some([0, 128, 0]));
            assert_eq!(stamps[1].text, "معتمد 42");
            assert_eq!(stamps[1].state, ReviewState::Accepted);
            assert!(stamps.iter().all(|m| !m.can_edit_text));
            let reply = new.iter().find(|m| m.text == "Yes").unwrap();
            assert_eq!(reply.answers, Some(stamps[0].id));

            let doc = saved.live_document().unwrap();
            let annots = doc.raw_pdf().pages()[0]
                .raw()
                .get::<Array<'_>>(b"Annots")
                .unwrap();
            let found: Vec<Dict<'_>> = annots
                .iter::<Dict<'_>>()
                .filter(|d| {
                    let subtype = d.get::<Name<'_>>(b"Subtype");
                    subtype.is_some_and(|name| name.as_ref() == b"Stamp")
                })
                .collect();
            assert_eq!(found.len(), 2);
            for (stamp, (name, turn)) in found.iter().zip([("Approved", 0), ("Custom", 90)]) {
                assert!(!stamp.contains_key(b"QuadPoints"));
                assert!(stamp.contains_key(b"Rect") && stamp.contains_key(b"AP"));
                assert_eq!(stamp.get::<Name<'_>>(b"Name").unwrap().as_str(), name);
                assert_eq!(stamp.get::<i32>(b"Rotate"), Some(turn));
            }
            assert_eq!(import(&mut saved, &file.bytes).unwrap(), 0);
        }
    }
}

/// A slot can be signed without a picture of letters, and with letters that every reader has.
#[test]
fn without_text_writing_allows_ascii_slot_sign_and_refuses_arabic_text_cleanly() {
    use wathaeq_core::{create, signature::*, FieldTool, PageSize, Rect};
    let limits = Limits::standalone();
    let mut edit = open(&create::blank(1, PageSize::Letter, limits).unwrap());
    let place = Rect {
        x: 40.,
        y: 60.,
        w: 150.,
        h: 48.,
    };
    edit.design_field(0, "توقيع", FieldTool::Signature, place, true)
        .unwrap();
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    let slot = Document::open(saved.clone(), limits)
        .unwrap()
        .signature_slots()
        .remove(0);
    let sign = |text: &str| {
        let base = VerifiedBase::new(saved.clone(), limits)?;
        let appearance = Appearance {
            text: text.into(),
            ..Appearance::default()
        };
        let statement = SignatureStatement {
            name: "سارة",
            reason: "موافقة",
            location: "",
        };
        let capacity = HexCapacity::KiB32;
        prepare_slot(
            &base,
            &slot,
            "20261217100000Z",
            appearance,
            statement,
            capacity,
        )
    };
    for text in ["", "Sara Haddad"] {
        let signed = embed(sign(text).unwrap(), &[0x30, 3, 2, 1, 1]).unwrap();
        let report = inspect_signatures(&signed.bytes, limits).unwrap();
        let first = &report.signatures[0];
        assert_eq!(first.field_name.as_deref(), Some("توقيع"));
        // What is only stored needs no font.
        assert_eq!(first.claims.reason.as_deref(), Some("موافقة"));
    }
    assert_eq!(sign("سارة").err(), Some(Error::NoTextWriting));
}
