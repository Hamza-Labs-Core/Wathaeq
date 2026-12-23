// SPDX-License-Identifier: MPL-2.0
//! What was marked is gone from the file, not only covered, and nothing else is.

use hayro_syntax::object::{Array, Dict, Object, Stream};
use wathaeq_core::{
    Document, EditSession, Error, HeaderFooterConfig, Limits, OverlayLayer, Rect, RedactArea,
    RedactError, Redacted,
};

/// A small PDF from object bodies 1.., with a classic xref table.
fn pdf<T: AsRef<str>>(objects: &[T]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    append(&mut out, 1, objects, "");
    out
}

/// Adds objects from number `first` on, with their own table.
fn append<T: AsRef<str>>(out: &mut Vec<u8>, first: usize, objects: &[T], more: &str) {
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(
            format!("{} 0 obj\n{}\nendobj\n", first + i, body.as_ref()).as_bytes(),
        );
    }
    let table = out.len();
    out.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n");
    out.extend_from_slice(format!("{first} {}\n", objects.len()).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    let size = first + objects.len();
    out.extend_from_slice(
        format!("trailer\n<< /Size {size} /Root 1 0 R {more} >>\nstartxref\n{table}\n%%EOF\n")
            .as_bytes(),
    );
}

fn stream(dict: &str, data: &str) -> String {
    format!(
        "<< {dict} /Length {} >>\nstream\n{data}\nendstream",
        data.len()
    )
}

const CATALOG: &str = "<< /Type /Catalog /Pages 2 0 R >>";
const FONT: &str = "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>";

/// One page of 400 by 300 points. Object 4 is its content, 5 the font, 6.. are `more`.
fn one_page(content: &str, resources: &str, extra: &str, more: &[String]) -> Vec<u8> {
    let mut objects = vec![
        CATALOG.to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
             /Resources << /Font << /F1 5 0 R >> {resources} >> {extra} >>"
        ),
        stream("", content),
        FONT.into(),
    ];
    objects.extend_from_slice(more);
    pdf(&objects)
}

/// Courier letters are 0.6 of the size wide, so at size 10 letter `n` starts at 40 + 6n.
fn letters(from: u16, count: u16, top: f32) -> RedactArea {
    RedactArea {
        page: 0,
        rect: Rect {
            x: 40.0 + 6.0 * f32::from(from),
            y: top,
            w: 6.0 * f32::from(count),
            h: 12.0,
        },
    }
}

fn redact(bytes: &[u8], areas: &[RedactArea]) -> Redacted {
    try_redact(bytes, areas).unwrap()
}

fn try_redact(bytes: &[u8], areas: &[RedactArea]) -> Result<Redacted, RedactError> {
    let edit = EditSession::open(bytes.to_vec(), Limits::standalone()).unwrap();
    let new = edit.redact(areas, false)?;
    assert!(!edit.is_dirty(), "the open document stays as it was");
    Ok(new)
}

fn open(bytes: &[u8]) -> Document {
    Document::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

fn text(bytes: &[u8], page: usize) -> String {
    open(bytes).page_text(page).unwrap().text.clone()
}

/// Everything in the file, unpacked.
fn inside(bytes: &[u8]) -> Vec<u8> {
    let doc = open(bytes);
    let mut out = bytes.to_vec();
    for object in doc.raw_pdf().objects() {
        match object {
            Object::Stream(s) => {
                out.extend_from_slice(s.dict().data());
                out.extend_from_slice(&s.decoded_data().unwrap_or_default());
            }
            Object::Dict(d) => out.extend_from_slice(d.data()),
            _ => {}
        }
        out.push(b'\n');
    }
    out
}

fn has(bytes: &[u8], needle: &str) -> bool {
    inside(bytes)
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

/// Where the letters of a page are, with the spaces left out.
fn places(bytes: &[u8], page: usize) -> Vec<(String, Rect)> {
    let doc = open(bytes);
    let text = doc.page_text(page).unwrap();
    text.glyphs
        .iter()
        .map(|g| (text.text[g.byte_start..g.byte_end].to_string(), g.rect))
        .filter(|(t, _)| !t.trim().is_empty())
        .collect()
}

#[test]
fn words_are_taken_out_and_the_rest_stays_where_it_was() {
    let base = one_page(
        "BT /F1 10 Tf 40 200 Td (Name: SECRET end) Tj ET",
        "",
        "",
        &[],
    );
    let new = redact(&base, &[letters(6, 6, 91.0)]);
    assert_eq!(new.counts.letters, 6);
    assert_eq!(
        (new.counts.pictures, new.counts.fields, new.elsewhere),
        (0, 0, false)
    );
    assert!(!has(&new.bytes, "SECRET") && !text(&new.bytes, 0).contains("SECRET"));
    let (before, after) = (places(&base, 0), places(&new.bytes, 0));
    assert_eq!(
        after.iter().map(|p| p.0.as_str()).collect::<String>(),
        "Name:end"
    );
    for (t, r) in &after {
        let old = before
            .iter()
            .any(|(b, q)| b == t && (q.x - r.x).abs() < 0.05);
        assert!(old, "{t} moved to {}", r.x);
    }
    assert!(has(&new.bytes, "0 g"), "a box in its place");
}

#[test]
fn every_way_to_show_text_keeps_its_place() {
    let content = "BT /F1 10 Tf 12 TL 40 200 Td 2 Tc 3 Tw [(ab) -200 (SE CR) 50 (cd)] TJ \
                   (ef SE gh) ' 1 1 (ij SE kl) \" 80 Tz T* (mn SE op) Tj 0 Tc 0 Tw 100 Tz ET \
                   q 2 0 0 2 0 0 cm BT /F1 5 Tf 20 60 Td (qr SE st) Tj ET Q Q";
    let base = one_page(content, "", "", &[]);
    // From the letter S on in every line.
    let doc = open(&base);
    let page = doc.page_text(0).unwrap();
    let areas: Vec<RedactArea> = page
        .glyphs
        .iter()
        .filter(|g| matches!(&page.text[g.byte_start..g.byte_end], "S" | "E" | "C" | "R"))
        .map(|g| RedactArea {
            page: 0,
            rect: g.rect,
        })
        .collect();
    assert_eq!(areas.len(), 12);
    let new = redact(&base, &areas);
    assert_eq!(new.counts.letters, 12);
    let (before, after) = (places(&base, 0), places(&new.bytes, 0));
    let kept: Vec<_> = before
        .iter()
        .filter(|p| !"SECR".contains(p.0.as_str()))
        .collect();
    assert_eq!(kept.len(), after.len());
    for (a, b) in kept.iter().zip(&after) {
        assert_eq!(a.0, b.0);
        assert!(
            (a.1.x - b.1.x).abs() < 0.1 && (a.1.y - b.1.y).abs() < 0.1,
            "{a:?} {b:?}"
        );
    }
}

#[test]
fn words_kept_beside_the_drawing_go_too() {
    let content = "/Span << /ActualText (SECRET) >> BDC BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET EMC \
                   /Span /Pr BDC BT /F1 10 Tf 40 150 Td (yyyyyy) Tj ET EMC \
                   /Span << /ActualText (stays) >> BDC BT /F1 10 Tf 40 100 Td (zzzzz) Tj ET EMC";
    let base = one_page(
        content,
        "/Properties << /Pr 6 0 R >>",
        "/Metadata 7 0 R",
        &[
            "<< /ActualText (HIDDEN) >>".into(),
            stream("/Type /Metadata", "<x>SECRET</x>"),
        ],
    );
    let new = redact(&base, &[letters(0, 6, 91.0), letters(0, 2, 141.0)]);
    assert!(!has(&new.bytes, "SECRET") && !has(&new.bytes, "HIDDEN"));
    assert!(has(&new.bytes, "stays"));
}

#[test]
fn text_in_a_shared_drawing_goes_from_the_marked_page_only() {
    let page = |content: usize| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {content} 0 R \
             /Resources << /XObject << /Fm 7 0 R >> >> >>"
        )
    };
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 300 100] /Matrix [1 0 0 1 40 100] \
         /Resources << /Font << /F1 8 0 R >> >>",
        "BT /F1 10 Tf 0 0 Td (SECRET kept) Tj ET",
    );
    let base = |second: &str| {
        pdf(&[
            CATALOG.to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            page(5),
            page(6),
            stream("", "q 1 0 0 1 0 100 cm /Fm Do Q"),
            stream("", second),
            form.clone(),
            FONT.into(),
        ])
    };
    let new = redact(&base("/Fm Do"), &[letters(0, 6, 91.0)]);
    assert_eq!(text(&new.bytes, 0).trim(), "kept");
    assert_eq!(text(&new.bytes, 1).trim(), "SECRET kept");
    assert!(new.elsewhere, "and it says so");
    // The second page lists the drawing without showing it.
    let new = redact(&base("0 0 10 10 re f"), &[letters(0, 6, 91.0)]);
    assert!(!has(&new.bytes, "SECRET") && !new.elsewhere);
}

#[test]
fn only_the_marked_part_of_a_picture_turns_black() {
    let image = stream(
        "/Type /XObject /Subtype /Image /Width 4 /Height 4 /ColorSpace /DeviceGray \
         /BitsPerComponent 8",
        "ABCDEFGHIJKLMNOP",
    );
    let base = one_page(
        "q 80 0 0 80 40 120 cm /Im Do Q",
        "/XObject << /Im 6 0 R >>",
        "",
        &[image],
    );
    let area = |x: f32, y: f32, w: f32, h: f32| RedactArea {
        page: 0,
        rect: Rect { x, y, w, h },
    };
    // The page shows it from 40 to 120 and from 100 down to 180, 20 points for each pixel.
    let new = redact(&base, &[area(41.0, 101.0, 38.0, 18.0)]);
    assert_eq!((new.counts.pictures, new.counts.whole_pictures), (1, 0));
    assert!(!has(&new.bytes, "ABCD"));
    assert!(has(&new.bytes, "\0\0CDEFGHIJKLMNOP"));

    let new = redact(&base, &[area(30.0, 90.0, 120.0, 100.0)]);
    assert!(!has(&new.bytes, "/Subtype /Image") && !has(&new.bytes, "MNOP"));
    // Beside it nothing changes.
    let new = redact(&base, &[area(200.0, 100.0, 50.0, 50.0)]);
    assert_eq!(new.counts.pictures, 0);
    assert!(has(&new.bytes, "ABCDEFGHIJKLMNOP"));
}

#[test]
fn an_inline_picture_is_changed_as_well() {
    let content = "q 80 0 0 80 40 120 cm BI /W 4 /H 4 /CS /G /BPC 8 ID ABCDEFGHIJKLMNOP\nEI Q \
                   BT /F1 10 Tf 40 50 Td (after) Tj ET";
    let base = one_page(content, "", "", &[]);
    let area = RedactArea {
        page: 0,
        rect: Rect {
            x: 41.0,
            y: 101.0,
            w: 38.0,
            h: 18.0,
        },
    };
    let new = redact(&base, &[area]);
    assert!(!has(&new.bytes, "ABCD") && has(&new.bytes, "\0\0CDEFGHIJKLMNOP"));
    assert_eq!(text(&new.bytes, 0).trim(), "after");
}

#[test]
fn drawings_inside_go_and_plain_surfaces_stay() {
    let content = "0.9 g 20 20 360 260 re f 0 g \
                   50 210 10 10 re f \
                   55 180 m 60 260 150 260 160 180 c S \
                   300 40 m 340 80 l S";
    let base = one_page(content, "", "", &[]);
    let area = RedactArea {
        page: 0,
        rect: Rect {
            x: 40.0,
            y: 70.0,
            w: 80.0,
            h: 40.0,
        },
    };
    let new = redact(&base, &[area]);
    assert_eq!((new.counts.drawings, new.counts.whole_drawings), (2, 1));
    assert!(has(&new.bytes, "20 20 360 260 re") && has(&new.bytes, "340 80 l"));
    assert!(!has(&new.bytes, "50 210 10 10 re") && !has(&new.bytes, "150 260 160 180 c"));
}

#[test]
fn comments_with_their_replies_and_fields_with_their_values_go() {
    let note = |more: &str| {
        format!("<< /Type /Annot /Subtype /Text /Rect [50 195 70 215] /P 3 0 R {more} >>")
    };
    let widget = |rect: &str, more: &str| {
        format!("<< /Type /Annot /Subtype /Widget /Rect {rect} /P 3 0 R {more} >>")
    };
    let base = {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [8 0 R 9 0 R 10 0 R] /XFA (SECRET4) >> >>"
                .to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
             /Annots [6 0 R 7 0 R 8 0 R 11 0 R 12 0 R 10 0 R] /Resources << >> >>"
                .into(),
            stream("", "0 g"),
            FONT.into(),
        ];
        objects.push(note("/Contents (SECRET1)"));
        objects.push(
            note("/IRT 6 0 R /Contents (SECRET2)").replace("[50 195 70 215]", "[350 10 370 30]"),
        );
        objects.push(widget("[40 195 140 215]", "/FT /Tx /T (one) /V (SECRET3)"));
        objects.push("<< /FT /Tx /T (two) /V (shared) /Kids [11 0 R 12 0 R] >>".into());
        objects.push(widget("[40 50 140 70]", "/FT /Tx /T (three) /V (other)"));
        objects.push(widget("[150 195 180 215]", "/Parent 9 0 R"));
        objects.push(widget("[250 50 350 70]", "/Parent 9 0 R"));
        pdf(&objects)
    };
    let area = RedactArea {
        page: 0,
        rect: Rect {
            x: 40.0,
            y: 85.0,
            w: 200.0,
            h: 20.0,
        },
    };
    let new = redact(&base, &[area]);
    assert_eq!((new.counts.comments, new.counts.fields), (1, 2));
    assert!(!has(&new.bytes, "SECRET"));
    // A field that is also shown somewhere else keeps its value.
    assert!(has(&new.bytes, "shared") && has(&new.bytes, "other"));
    let doc = open(&new.bytes);
    let raw = &doc.raw_pdf().pages()[0];
    assert_eq!(
        raw.raw()
            .get::<Array<'_>>(b"Annots")
            .unwrap()
            .iter::<Dict<'_>>()
            .count(),
        2
    );
}

#[test]
fn an_earlier_version_does_not_stay_in_the_file() {
    let mut base = one_page("BT /F1 10 Tf 40 200 Td (OLDER words) Tj ET", "", "", &[]);
    let tail = String::from_utf8_lossy(&base).into_owned();
    let prev = tail
        .rsplit("startxref\n")
        .next()
        .unwrap()
        .lines()
        .next()
        .unwrap();
    let prev = format!("/Prev {prev}");
    append(
        &mut base,
        4,
        &[
            stream("", "BT /F1 10 Tf 40 200 Td (NEWER words) Tj ET"),
            FONT.into(),
        ],
        &prev,
    );
    let new = redact(&base, &[letters(0, 5, 91.0)]);
    assert!(!has(&new.bytes, "OLDER") && !has(&new.bytes, "NEWER"));
    assert_eq!(text(&new.bytes, 0).trim(), "words");
}

#[test]
fn hidden_layers_and_invisible_text_go_too() {
    let content = "/OC /L1 BDC BT /F1 10 Tf 40 200 Td (SECRET1) Tj ET EMC \
                   BT 3 Tr /F1 10 Tf 40 200 Td (SECRET2) Tj ET";
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [6 0 R] /D << /OFF [6 0 R] >> >> >>"
            .to_string(),
    ];
    objects.push("<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into());
    objects.push(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Resources \
         << /Font << /F1 5 0 R >> /Properties << /L1 6 0 R >> >> >>"
            .into(),
    );
    objects.push(stream("", content));
    objects.push(FONT.into());
    objects.push("<< /Type /OCG /Name (Layer) >>".into());
    let new = redact(&pdf(&objects), &[letters(0, 7, 91.0)]);
    assert_eq!(new.counts.letters, 14);
    assert!(!has(&new.bytes, "SECRET"));
    assert!(has(&new.bytes, "/OC /L1 BDC"), "the layer itself stays");
}

#[test]
fn turned_pages_are_changed_where_they_are_seen() {
    let base = one_page(
        "BT /F1 10 Tf 40 200 Td (SECRET kept) Tj ET",
        "",
        "/Rotate 90",
        &[],
    );
    let doc = open(&base);
    let page = doc.page_text(0).unwrap();
    let areas: Vec<_> = page.glyphs[..6]
        .iter()
        .map(|g| RedactArea {
            page: 0,
            rect: g.rect,
        })
        .collect();
    let new = redact(&base, &areas);
    assert_eq!(text(&new.bytes, 0).trim(), "kept");
}

#[test]
fn arabic_text_is_taken_out() {
    let mut edit = EditSession::open(
        one_page("BT /F1 10 Tf 40 100 Td (body) Tj ET", "", "", &[]),
        Limits::standalone(),
    )
    .unwrap();
    edit.add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
        header_center: "رقم الحساب ١٢٣".into(),
        ..HeaderFooterConfig::default()
    }))
    .unwrap();
    let area = RedactArea {
        page: 0,
        rect: Rect {
            x: 0.0,
            y: 0.0,
            w: 400.0,
            h: 90.0,
        },
    };
    let new = edit.redact(&[area], false).unwrap();
    assert!(new.counts.letters >= 10);
    // The page number at the bottom was not marked.
    assert_eq!(text(&new.bytes, 0).trim(), "body\n1 / 1");
    assert!(!has(&new.bytes, "الحساب"));
}

#[test]
fn what_cannot_be_read_is_refused_and_changes_nothing() {
    // Two byte codes without the font that explains them.
    let base = one_page(
        "BT /F2 10 Tf 40 200 Td <8182> Tj ET",
        "/Font << /F2 << /Type /Font /Subtype /Type0 /BaseFont /None >> >>",
        "",
        &[],
    );
    assert_eq!(
        try_redact(&base, &[letters(0, 6, 91.0)]).unwrap_err(),
        RedactError::Unreadable(0)
    );
    assert_eq!(try_redact(&base, &[]).unwrap_err(), RedactError::Nothing);
    let beyond = RedactArea {
        page: 7,
        ..letters(0, 6, 91.0)
    };
    assert!(matches!(
        try_redact(&base, &[beyond]).unwrap_err(),
        RedactError::Other(Error::PageOutOfBounds { .. })
    ));
}

#[test]
fn a_page_with_loose_brackets_keeps_its_box_in_place() {
    let base = one_page(
        "Q q 2 0 0 2 0 0 cm BT /F1 5 Tf 20 100 Td (SECRET) Tj ET q",
        "",
        "",
        &[],
    );
    let new = redact(&base, &[letters(0, 6, 91.0)]);
    let doc = open(&new.bytes);
    let content = doc.raw_pdf().pages()[0].page_stream().unwrap().to_vec();
    let count = |op: &[u8]| {
        content
            .split(|b| b.is_ascii_whitespace())
            .filter(|w| *w == op)
            .count()
    };
    assert_eq!(count(b"q"), count(b"Q"));
    assert!(
        doc.raw_pdf()
            .objects()
            .into_iter()
            .filter(|o| matches!(o, Object::Stream(s) if is_page(s)))
            .count()
            <= 1
    );
}

fn is_page(s: &Stream<'_>) -> bool {
    s.decoded_data()
        .is_ok_and(|d| d.starts_with(b"q\nq\n2 0 0 2 0 0 cm"))
}
