// SPDX-License-Identifier: MPL-2.0
//! What was marked is gone from the file, not only covered, and nothing else is.

mod random_marks;

use hayro_syntax::object::{Array, Dict, Object, Stream};
use hayro_syntax::Filter;
use random_marks::{append, check, find, inside, pdf, stream, Came};
use wathaeq_core::redact::{extras, text_marks, text_strips, Extras, PagePicture};
use wathaeq_core::text::SourcePaint;
use wathaeq_core::{
    Document, EditSession, Error, HeaderFooterConfig, Limits, OverlayLayer, Rect, RedactArea,
    RedactError, RedactOptions, Redacted,
};

/// A small PDF from object bodies 1.., with a classic xref table.
const CATALOG: &str = "<< /Type /Catalog /Pages 2 0 R >>";
const FONT: &str = "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>";

/// One page of 400 by 300 points. Object 4 is its content, 5 the font, 6.. are `more`.
fn one_page(content: &str, resources: &str, extra: &str, more: &[String]) -> Vec<u8> {
    // Of two lists with one name only the first counts.
    let fonts = if resources.contains("/Font <<") {
        ""
    } else {
        "/Font << /F1 5 0 R >>"
    };
    let mut objects = vec![
        CATALOG.to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
             /Resources << {fonts} {resources} >> {extra} >>"
        ),
        stream("", content),
        FONT.into(),
    ];
    objects.extend_from_slice(more);
    pdf(&objects)
}

#[test]
fn search_sees_only_letters_inside_the_rotated_crop() {
    for rotation in [0, 90, 180, 270] {
        let bytes = one_page(
            "BT /F1 10 Tf 40 150 Td (ABCD) Tj 0 130 Td (Hidden) Tj ET",
            "",
            &format!("/CropBox [52 10 500 240] /Rotate {rotation}"),
            &[],
        );
        let doc = Document::open(bytes, Limits::standalone()).unwrap();
        assert!(doc.search("Hidden").is_empty());
        assert!(doc.search("ABCD").is_empty());
        let hits = doc.search("CD");
        assert_eq!(hits.len(), 1);
        let page = doc.page_text(0).unwrap();
        assert_eq!(&page.text[hits[0].start..hits[0].end], "CD");
    }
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
    with(bytes, areas, &RedactOptions::default())
}

fn with(
    bytes: &[u8],
    areas: &[RedactArea],
    options: &RedactOptions,
) -> Result<Redacted, RedactError> {
    let edit = EditSession::open(bytes.to_vec(), Limits::standalone()).unwrap();
    let new = edit.redact(areas, options, Some(&white))?;
    assert!(!edit.is_dirty(), "the open document stays as it was");
    Ok(new)
}

/// Draws every page as empty paper.
fn white(doc: &Document, page: usize, scale: f64) -> Option<PagePicture> {
    let info = doc.page_info(page).ok()?;
    let side = |v: f32| (f64::from(v) * scale).ceil() as u32;
    let (width, height) = (side(info.width), side(info.height));
    Some(PagePicture {
        width,
        height,
        rgba: vec![255; width as usize * height as usize * 4],
    })
}

fn open(bytes: &[u8]) -> Document {
    Document::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

fn text(bytes: &[u8], page: usize) -> String {
    open(bytes).page_text(page).unwrap().text.clone()
}

fn has(bytes: &[u8], needle: &str) -> bool {
    find(&inside(bytes), needle)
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
fn every_box_is_a_shape_of_its_own() {
    // As one shape, the dark page would take the whole part between them for painted.
    let base = one_page(
        "BT /F1 10 Tf 40 200 Td (Name: SECRET end) Tj 0 -100 Td (HIDDEN low) Tj ET",
        "",
        "",
        &[],
    );
    let new = redact(&base, &[letters(6, 6, 91.0), letters(0, 6, 191.0)]);
    let doc = open(&new.bytes);
    let text = doc.page_text(0).unwrap();
    let fills: Vec<Rect> = text
        .paints
        .iter()
        .filter(|(_, paint)| !matches!(paint, SourcePaint::Text(_)))
        .map(|(rect, _)| *rect)
        .collect();
    assert_eq!(fills.len(), 2, "{fills:?}");
    assert!(fills.iter().all(|r| r.h < 20.0), "{fills:?}");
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
            .any(|(b, q)| b == t && (q.x - r.x).abs() < 0.55);
        assert!(old, "{t} moved to {}", r.x);
    }
    assert!(has(&new.bytes, "0 g"), "a box in its place");
}

/// The marks over the `nth` line of a page.
fn marked(bytes: &[u8], word: &str) -> (Vec<RedactArea>, Vec<RedactArea>) {
    let doc = open(bytes);
    let text = doc.page_text(0).unwrap();
    let start = text.text.find(word).unwrap();
    let lines = text.selection_rects(start..start + word.len());
    let on = |rects: Vec<Rect>| -> Vec<RedactArea> {
        let rects = rects.into_iter();
        rects.map(|rect| RedactArea { page: 0, rect }).collect()
    };
    (
        on(text_marks(&doc, 0, &lines)),
        on(text_strips(&doc, 0, &lines)),
    )
}

#[test]
fn a_letter_goes_whole_when_only_its_tail_is_marked() {
    let base = one_page("BT /F1 20 Tf 40 200 Td (gpqy kept) Tj ET", "", "", &[]);
    // The letters stand on 100, and 4 of them are 48 wide.
    let tails = RedactArea {
        page: 0,
        rect: Rect {
            x: 40.,
            y: 101.5,
            w: 48.,
            h: 8.,
        },
    };
    let new = redact(&base, &[tails]);
    assert_eq!(new.counts.letters, 4);
    assert_eq!(text(&new.bytes, 0).trim(), "kept");
    // Less than a hair of them is no mark on them.
    let graze = RedactArea {
        rect: Rect {
            y: 104.5,
            ..tails.rect
        },
        ..tails
    };
    assert_eq!(redact(&base, &[graze]).counts.letters, 0);
}

#[test]
fn marks_over_words_are_as_high_as_the_letters_and_spare_the_next_line() {
    let base = one_page(
        "BT /F1 20 Tf 18 TL 40 200 Td (gjpqy) Tj T* (Tfdlb) Tj T* (gjpqy) Tj ET",
        "",
        "",
        &[],
    );
    for (word, left) in [("gjpqy", "Tfdlb"), ("Tfdlb", "gjpqy")] {
        let (marks, strips) = marked(&base, word);
        assert_eq!((marks.len(), strips.len()), (1, 1));
        let (mark, strip) = (marks[0].rect, strips[0].rect);
        assert!(mark.y <= strip.y && mark.h > strip.h, "{mark:?} {strip:?}");
        let new = redact(&base, &marks);
        assert_eq!(new.counts.letters, 5);
        let rest: String = places(&new.bytes, 0).into_iter().map(|p| p.0).collect();
        assert_eq!(
            rest,
            if word == "gjpqy" {
                "Tfdlbgjpqy"
            } else {
                "gjpqygjpqy"
            }
        );
        assert!(rest.contains(left));
    }
    // A line drawn below the words stays when nothing of them reaches it.
    let lined = one_page(
        "BT /F1 20 Tf 40 200 Td (hello) Tj ET 0.5 w 30 195 m 200 195 l S",
        "",
        "",
        &[],
    );
    let (marks, _) = marked(&lined, "hello");
    assert!(marks[0].rect.y + marks[0].rect.h < 104.6);
    let new = redact(&lined, &marks);
    assert_eq!((new.counts.letters, new.counts.drawings), (5, 0));
    // So does a link on the next line.
    let linked = one_page(
        "BT /F1 20 Tf 40 200 Td (hello) Tj ET",
        "",
        "/Annots [<< /Type /Annot /Subtype /Link /Rect [40 170 140 196] >>]",
        &[],
    );
    let (marks, _) = marked(&linked, "hello");
    assert_eq!(redact(&linked, &marks).counts.comments, 0);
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
        // What follows a gap begins on a whole point.
        assert!(
            (a.1.x - b.1.x).abs() < 0.55 && (a.1.y - b.1.y).abs() < 0.1,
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
    // A field that is also shown somewhere else is empty there.
    assert_eq!(new.counts.emptied, 1);
    assert!(!has(&new.bytes, "shared") && has(&new.bytes, "other"));
    assert!(has(&new.bytes, "(two)"), "the field itself stays");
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
    let base = pdf(&objects);
    let keep = RedactOptions {
        keep_hidden: true,
        ..RedactOptions::default()
    };
    let new = with(&base, &[letters(0, 7, 91.0)], &keep).unwrap();
    assert_eq!((new.counts.letters, new.counts.layers), (14, 0));
    assert!(!has(&new.bytes, "SECRET"));
    assert!(has(&new.bytes, "/OC /L1 BDC"), "the layer itself stays");
    let new = redact(&base, &[letters(0, 7, 91.0)]);
    assert_eq!((new.counts.letters, new.counts.layers), (7, 1));
    assert!(!has(&new.bytes, "SECRET") && !has(&new.bytes, "/OC /L1 BDC"));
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
    let new = edit
        .redact(&[area], &RedactOptions::default(), None)
        .unwrap();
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
        RedactError::Unreadable(vec![0])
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

/// What the first page draws.
fn content(bytes: &[u8]) -> String {
    let doc = open(bytes);
    let content = doc.raw_pdf().pages()[0].page_stream().unwrap().to_vec();
    String::from_utf8_lossy(&content).into_owned()
}

fn area(x: f32, y: f32, w: f32, h: f32) -> RedactArea {
    RedactArea {
        page: 0,
        rect: Rect { x, y, w, h },
    }
}

/// The page with `make(word)`, without the `wide` points from 40 on.
fn without(make: &dyn Fn(&str) -> String, word: &str, wide: f32) -> String {
    let base = pdf(&[
        CATALOG.to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Resources \
         << /Font << /F1 5 0 R /F3 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> >>"
            .into(),
        stream("", &make(word)),
        FONT.into(),
    ]);
    let new = redact(&base, &[area(40.0, 89.0, wide, 14.0)]);
    let content = content(&new.bytes);
    for part in ["SE", "ALI", "lit", "fil"] {
        assert!(!content.contains(part), "{content}");
    }
    assert!(text_of(&new.bytes).contains("after"), "{content}");
    content
}

fn text_of(bytes: &[u8]) -> String {
    text(bytes, 0)
}

#[test]
fn two_words_under_the_same_box_leave_the_same_page() {
    type Make = dyn Fn(&str) -> String;
    let each = |word: &str, one: &dyn Fn(usize, char) -> String| -> String {
        word.chars().enumerate().map(|(i, c)| one(i, c)).collect()
    };
    let ways: [(&str, Box<Make>); 7] = [
        // One string, with what follows placed by itself.
        (
            "string",
            Box::new(|w| format!("BT /F1 10 Tf 40 200 Td ({w}) Tj 80 0 Td (after) Tj ET")),
        ),
        // Adjusted between the letters.
        (
            "adjusted",
            Box::new(|w| {
                let letters: Vec<String> = w.chars().map(|c| format!("({c})")).collect();
                let all = letters.join(" 12.5 ");
                format!("BT /F1 10 Tf 40 200 Td [{all}] TJ 80 0 Td (after) Tj ET")
            }),
        ),
        // Each letter goes to its own place.
        (
            "moves",
            Box::new(move |w| {
                let letters = each(w, &|i, c| {
                    format!("{} 0 Td ({c}) Tj ", if i == 0 { 0.0 } else { 6.1 })
                });
                let back = 6.1 * (w.len() - 1) as f64;
                format!(
                    "BT /F1 10 Tf 40 200 Td {letters} {} 0 Td (after) Tj ET",
                    80.0 - back
                )
            }),
        ),
        // Each letter is a block of its own, with its own settings.
        (
            "blocks",
            Box::new(move |w| {
                let letters = each(w, &|i, c| {
                    format!(
                        "q 0 0 1 rg /P << /MCID {i} >> BDC BT /F1 10 Tf 1 0 0 1 {} 200 Tm ({c}) Tj ET EMC Q\n",
                        40 + 7 * i
                    )
                });
                format!("{letters} BT /F1 10 Tf 120 200 Td (after) Tj ET")
            }),
        ),
        // The page moves for each of them.
        (
            "places",
            Box::new(move |w| {
                let letters = each(w, &|i, c| {
                    format!(
                        "q 1 0 0 1 {} 200 cm BT /F1 10 Tf ({c}) Tj ET Q\n",
                        40 + 7 * i
                    )
                });
                format!("{letters} q 1 0 0 1 120 200 cm BT /F1 10 Tf (after) Tj ET Q")
            }),
        ),
        // The same without going back.
        (
            "steps",
            Box::new(move |w| {
                let letters = each(w, &|_, c| {
                    format!("BT /F1 10 Tf 0 g ({c}) Tj ET 1 0 0 1 7 0 cm\n")
                });
                let left = 80 - 7 * w.len();
                format!(
                    "1 0 0 1 40 200 cm {letters} 1 0 0 1 {left} 0 cm BT /F1 10 Tf (after) Tj ET"
                )
            }),
        ),
        (
            "lines",
            Box::new(|w| {
                format!("BT /F1 10 Tf 20 TL 40 220 Td (top) Tj ({w}) ' 80 0 Td (after) Tj ET")
            }),
        ),
    ];
    for (name, make) in &ways {
        let one = without(make, "SECRET", 60.0);
        for other in ["ALI", "SEVEN", "S"] {
            assert_eq!(one, without(make, other, 60.0), "{name}: {other}");
        }
    }
}

#[test]
fn letters_of_another_width_do_not_show_in_what_follows() {
    // Both are 7.22 wide in all, but not their letters.
    let make: &dyn Fn(&str) -> String =
        &|w| format!("BT /F3 10 Tf 40.6 200 Td ({w}) Tj ( after) Tj ET");
    let one = without(make, "lit", 7.0);
    assert_eq!(one, without(make, "fil", 7.0), "{one}");
    // The place of the next word says no more than the box does.
    let x = one.split(" Tm").next().unwrap().rsplit(' ').nth(1).unwrap();
    assert!(x.parse::<f64>().unwrap().fract() == 0.0, "{one}");
}

#[test]
fn the_widths_of_removed_letters_do_not_stay() {
    let base = one_page(
        "BT /F1 10 Tf 40 200 Td (Name: SECRET end) Tj ET",
        "",
        "",
        &[],
    );
    let content = content(&redact(&base, &[letters(6, 6, 91.0)]).bytes);
    for list in content.split('[').skip(1) {
        let list = list.split(']').next().unwrap();
        assert!(
            list.split_whitespace().all(|w| w.parse::<f64>().is_err()),
            "{content}"
        );
    }
    assert!(
        !content.contains("3600") && !content.contains("-600"),
        "{content}"
    );
}

#[test]
fn what_the_file_keeps_beside_its_pages_goes() {
    let base = pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /MarkInfo << /Marked true >> /StructTreeRoot 6 0 R \
         /Metadata 8 0 R /Lang (en) /OpenAction << /S /JavaScript /JS (SECRET1) >> \
         /Dests << /SECRET2 [3 0 R /Fit] >> \
         /Names << /JavaScript << /Names [(a) << /S /JavaScript /JS (SECRET3) >>] >> \
         /Dests << /Names [(SECRET4) [3 0 R /XYZ 0 0 0]] >> >> /AcroForm << /Fields [] /XFA (SECRET5) >> >>"
            .to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /StructParents 0 \
         /AA << /O << /S /JavaScript /JS (SECRET6) >> >> /Annots [9 0 R 10 0 R] \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .into(),
        stream("", "/Span << /MCID 0 >> BDC BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET EMC"),
        FONT.into(),
        "<< /Type /StructTreeRoot /K 7 0 R >>".into(),
        "<< /Type /StructElem /S /Span /P 6 0 R /Pg 3 0 R /K 0 /Alt (SECRET7) /ActualText (HIDDEN) >>"
            .into(),
        stream("/Type /Metadata /Subtype /XML", "<x>SECRET8</x>"),
        "<< /Type /Annot /Subtype /Link /Rect [300 10 380 30] /Dest (SECRET4) /StructParent 1 >>"
            .into(),
        "<< /Type /Annot /Subtype /Link /Rect [300 40 380 60] \
         /A << /S /GoTo /D /SECRET2 /Next << /S /JavaScript /JS (SECRET9) >> >> >>"
            .into(),
        "<< /Title (SECRET0) >>".into(),
    ]);
    let base = String::from_utf8(base).unwrap();
    let base = base.replace("/Root 1 0 R", "/Root 1 0 R /Info 11 0 R");
    let new = redact(base.as_bytes(), &[letters(0, 6, 91.0)]);
    assert!(!has(&new.bytes, "SECRET") && !has(&new.bytes, "HIDDEN"));
    assert!(!has(&new.bytes, "StructElem") && has(&new.bytes, "/Lang"));
    // The links still go where they went.
    let doc = open(&new.bytes);
    let annots = doc.raw_pdf().pages()[0]
        .raw()
        .get::<Array<'_>>(b"Annots")
        .unwrap();
    let links: Vec<Dict<'_>> = annots.iter::<Dict<'_>>().collect();
    assert!(links[0].get::<Array<'_>>(b"Dest").is_some());
    let action = links[1].get::<Dict<'_>>(b"A").unwrap();
    assert!(action.get::<Array<'_>>(b"D").is_some());
}

#[test]
fn a_marked_pattern_goes() {
    let tile = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 80 20] /XStep 80 \
         /YStep 20 /Resources << /Font << /F1 5 0 R >> >>",
        "BT /F1 10 Tf 0 5 Td (SECRET) Tj ET",
    );
    let lists = "/Pattern << /P1 6 0 R >>";
    let fill = "/Pattern cs /P1 scn 40 195 80 20 re f";
    let marked = [area(30.0, 75.0, 110.0, 40.0)];
    let base = one_page(fill, lists, "", std::slice::from_ref(&tile));
    let new = redact(&base, &marked);
    assert!(!has(&new.bytes, "SECRET") && !new.elsewhere);
    assert_eq!(new.counts.drawings, 1);
    // Also used where nothing is marked.
    let base = one_page(&format!("{fill} 40 20 80 20 re f"), lists, "", &[tile]);
    let new = redact(&base, &marked);
    assert!(has(&new.bytes, "SECRET") && new.elsewhere, "and it says so");
}

#[test]
fn a_bar_that_ends_in_a_mark_and_a_gradient_do_not_stay() {
    let shading = "/Shading << /Sh1 << /ShadingType 2 /ColorSpace /DeviceGray \
                   /Coords [100 0 133 0] /Function \
                   << /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1 >> >> >>";
    let mark = [area(30.0, 50.0, 120.0, 60.0)];
    let base = one_page(
        "40 100 20 137 re f q 100 200 33 20 re W n /Sh1 sh Q",
        shading,
        "",
        &[],
    );
    let new = redact(&base, &mark);
    assert!(
        !has(&new.bytes, "20 137 re") && !has(&new.bytes, "/Sh1") && !has(&new.bytes, "33 20 re")
    );
    assert_eq!((new.counts.drawings, new.counts.whole_drawings), (2, 1));
    // A background goes on on every side, so it tells nothing, but the report must know.
    let base = one_page("0.9 g 0 0 400 300 re f /Sh1 sh", shading, "", &[]);
    let new = redact(&base, &mark);
    assert_eq!((new.counts.drawings, new.counts.through), (0, 2));
    assert!(has(&new.bytes, "/Sh1 sh"));
}

#[test]
fn what_a_cropped_page_hides_goes_as_well() {
    let content =
        "BT /F1 10 Tf 40 200 Td (SECRET kept) Tj ET BT /F1 10 Tf 40 280 Td (BEYOND) Tj ET \
                   40 285 10 5 re f q 20 0 0 10 200 285 cm /Im Do Q";
    let image = stream(
        "/Type /XObject /Subtype /Image /Width 4 /Height 1 /ColorSpace /DeviceGray \
         /BitsPerComponent 8",
        "WXYZ",
    );
    let note = "<< /Type /Annot /Subtype /Text /Rect [350 280 370 295] /Contents (AWAY) >>";
    let base = one_page(
        content,
        "/XObject << /Im 6 0 R >>",
        "/CropBox [20 20 380 260] /Annots [7 0 R]",
        &[image, note.into()],
    );
    // The page is shown from its own corner, 20 to the right and 40 further down.
    let new = redact(&base, &[area(20.0, 51.0, 36.0, 12.0)]);
    assert_eq!((new.counts.letters, new.counts.outside), (6, 6 + 3));
    for word in ["SECRET", "BEYOND", "WXYZ", "AWAY"] {
        assert!(!has(&new.bytes, word), "{word}");
    }
    assert_eq!(text_of(&new.bytes).trim(), "kept");
}

#[test]
fn arabic_text_of_the_file_itself_is_taken_out() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/samples/agreement-ar.pdf");
    let base = std::fs::read(path).unwrap();
    let doc = open(&base);
    let page = doc.page_text(0).unwrap();
    let word = "\u{62a}\u{648}\u{642}\u{64a}\u{639}";
    let times = page.text.matches(word).count();
    let start = page.text.find(word).unwrap();
    let areas: Vec<RedactArea> = page
        .selection_rects(start..start + word.len())
        .into_iter()
        .map(|r| area(r.x, r.y + 0.1 * r.h, r.w, 0.8 * r.h))
        .collect();
    assert!(!areas.is_empty());
    let new = redact(&base, &areas);
    assert!(new.counts.letters > 0);
    let after = text_of(&new.bytes);
    assert_eq!(after.matches(word).count(), times - 1);
    // The words around it are still in order.
    let line = page.text[..start].rsplit('\n').next().unwrap().trim();
    assert!(after.contains(line), "{line:?} in {after}");
}

#[test]
fn outline_and_private_data_of_other_pages_do_not_repeat_it() {
    let base = pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /Outlines 7 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 6 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .into(),
        stream("", "BT /F1 10 Tf 40 200 Td (SECRET) Tj ET"),
        FONT.into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << >> \
         /PieceInfo << /App << /Private (SECRET) >> >> >>"
            .into(),
        "<< /Type /Outlines /First 8 0 R /Last 8 0 R /Count 1 >>".into(),
        "<< /Title (SECRET) /Parent 7 0 R /Dest [3 0 R /Fit] >>".into(),
    ]);
    let new = redact(&base, &[letters(0, 6, 91.0)]);
    assert!(!has(&new.bytes, "SECRET"));
}

#[test]
fn the_hidden_half_of_a_cropped_picture_goes() {
    let image = stream(
        "/Type /XObject /Subtype /Image /Width 8 /Height 1 /ColorSpace /DeviceGray \
         /BitsPerComponent 8",
        "ABCDWXYZ",
    );
    let base = one_page(
        "q 80 0 0 10 60 200 cm /Im Do Q",
        "/XObject << /Im 6 0 R >>",
        "/CropBox [0 0 100 300]",
        &[image],
    );
    let new = redact(&base, &[area(55.0, 85.0, 45.0, 20.0)]);
    assert!(!has(&new.bytes, "WXYZ"));
}

#[test]
fn a_shape_made_by_a_clip_does_not_stay() {
    let base = one_page(
        "q 50 180 m 60 260 150 260 160 180 c h W n 0 0 1 rg 20 100 360 190 re f Q",
        "",
        "",
        &[],
    );
    match try_redact(&base, &[area(40.0, 70.0, 80.0, 40.0)]) {
        Ok(new) => assert!(!has(&new.bytes, "150 260 160 180 c")),
        Err(e) => assert_eq!(e, RedactError::Unreadable(vec![0])),
    }
}

#[test]
fn a_tall_type3_letter_is_found_by_what_it_draws() {
    let base = one_page(
        "BT /T3 1 Tf 40 200 Td (a) Tj ET",
        "/Font << /T3 << /Type /Font /Subtype /Type3 /FontBBox [0 0 40 40] \
         /FontMatrix [1 0 0 1 0 0] /CharProcs << /a 6 0 R >> /Resources << >> \
         /Encoding << /Type /Encoding /Differences [97 /a] >> \
         /FirstChar 97 /LastChar 97 /Widths [40] >> >>",
        "",
        &[stream("", "40 0 0 0 40 40 d1 0 0 40 40 re f")],
    );
    match try_redact(&base, &[area(35.0, 65.0, 60.0, 20.0)]) {
        Ok(new) => assert_eq!(new.counts.letters, 1),
        Err(e) => assert_eq!(e, RedactError::Unreadable(vec![0])),
    }
}

#[test]
fn half_read_text_is_refused() {
    let base = one_page(
        "BT /F2 10 Tf 40 200 Td [(ab) <8182>] TJ ET",
        "/Font << /F2 << /Type /Font /Subtype /Type0 /BaseFont /None >> >>",
        "",
        &[],
    );
    assert_eq!(
        try_redact(&base, &[letters(3, 6, 91.0)]).unwrap_err(),
        RedactError::Unreadable(vec![0])
    );
}

#[test]
fn attached_files_go_from_every_page_unless_they_are_kept() {
    let base = pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /Outlines 10 0 R \
         /Names << /EmbeddedFiles << /Names [(a) 9 0 R] >> >> >>"
            .to_string(),
        "<< /Type /Pages /Kids [3 0 R 6 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .into(),
        stream("", "BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET"),
        FONT.into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << >> \
         /Annots [7 0 R 12 0 R] >>"
            .into(),
        "<< /Type /Annot /Subtype /FileAttachment /Rect [10 10 30 30] /Contents (CLIP) /FS 9 0 R >>"
            .into(),
        stream("/Type /EmbeddedFile", "SECRET"),
        "<< /Type /Filespec /F (name.txt) /EF << /F 8 0 R >> >>".into(),
        "<< /Type /Outlines /First 11 0 R /Last 11 0 R /Count 1 >>".into(),
        "<< /Title (HEADING) /Parent 10 0 R /Dest [3 0 R /Fit] >>".into(),
        "<< /Type /Annot /Subtype /Text /Rect [50 10 70 30] /Contents (NOTE) >>".into(),
    ]);
    let all = Extras {
        outline: true,
        attachments: true,
        hidden: false,
    };
    assert_eq!(extras(&open(&base)), all);
    let marked = [letters(0, 6, 91.0)];
    let new = redact(&base, &marked);
    for word in ["SECRET", "name.txt", "CLIP", "HEADING"] {
        assert!(!has(&new.bytes, word), "{word}");
    }
    assert!(has(&new.bytes, "NOTE"), "another comment stays");
    assert!(new.counts.attachments > 0);
    assert_eq!(extras(&open(&new.bytes)), Extras::default());

    let keep = RedactOptions {
        keep_outline: true,
        keep_attachments: true,
        ..RedactOptions::default()
    };
    let new = with(&base, &marked, &keep).unwrap();
    for word in ["SECRET", "name.txt", "CLIP", "HEADING"] {
        assert!(has(&new.bytes, word), "{word}");
    }
    assert_eq!(new.counts.attachments, 0);
    assert_eq!(extras(&open(&new.bytes)), all);
}

#[test]
fn a_page_that_cannot_be_read_becomes_a_picture_if_the_person_agrees() {
    // A surface that is seen through letters.
    let base = one_page(
        "q BT /F1 10 Tf 7 Tr 40 200 Td (abcdefgh) Tj ET 0 0 400 300 re f Q",
        "",
        "/CropBox [20 20 380 260] /Annots [6 0 R]",
        &["<< /Type /Annot /Subtype /Link /Rect [300 40 380 60] /Contents (LINK) >>".into()],
    );
    let marked = [area(20.0, 51.0, 36.0, 12.0)];
    assert_eq!(
        try_redact(&base, &marked).unwrap_err(),
        RedactError::Unreadable(vec![0])
    );
    let agreed = RedactOptions {
        pictures: [0].into(),
        ..RedactOptions::default()
    };
    let new = with(&base, &marked, &agreed).unwrap();
    assert_eq!(new.counts.flat_pages, 1);
    for word in ["LINK", "/Courier", "abcdefgh", "/Font"] {
        assert!(!has(&new.bytes, word), "{word}");
    }
    let doc = open(&new.bytes);
    assert_eq!(doc.page_text(0).unwrap().text, "");
    let info = doc.page_info(0).unwrap();
    assert_eq!((info.width, info.height), (360.0, 240.0));
    // 300 dots for an inch, black where it was marked and nowhere else.
    let objects = doc.raw_pdf().objects();
    let picture = objects
        .into_iter()
        .find_map(|o| match o {
            Object::Stream(s) if s.dict().contains_key(b"Width") => Some(s),
            _ => None,
        })
        .unwrap();
    let wide = picture.dict().get::<usize>(b"Width").unwrap();
    assert_eq!(wide, 1500);
    let pixels = picture.decoded_data().unwrap();
    let dots = pixels.len() / wide / picture.dict().get::<usize>(b"Height").unwrap();
    let at = |x: f32, y: f32| {
        let scale = 300.0 / 72.0;
        pixels[((y * scale) as usize * wide + (x * scale) as usize) * dots]
    };
    assert_eq!(
        (at(38.0, 57.0), at(100.0, 57.0), at(38.0, 90.0)),
        (0, 255, 255)
    );

    // Without someone to draw it, there is no such page.
    let edit = EditSession::open(base, Limits::standalone()).unwrap();
    assert_eq!(
        edit.redact(&marked, &agreed, None).unwrap_err(),
        RedactError::NotDrawn(0)
    );
}

#[test]
fn a_shape_over_the_edge_of_the_page_loses_what_is_beyond() {
    let base = one_page(
        "0 0 1 rg 50 100 237 20 re f BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET",
        "",
        "/CropBox [0 0 100 300]",
        &[],
    );
    let new = redact(&base, &[letters(0, 6, 91.0)]);
    let content = content(&new.bytes);
    assert!(!content.contains("237"), "{content}");
    assert!(content.contains("0 0 1 rg"), "{content}");
}

/// What the fonts of a file say about their letters.
fn font_facts(bytes: &[u8]) -> Vec<Vec<u8>> {
    let doc = open(bytes);
    let mut facts = Vec::new();
    for object in doc.raw_pdf().objects() {
        let Object::Dict(d) = object else { continue };
        for key in [
            b"ToUnicode".as_slice(),
            b"FontFile",
            b"FontFile2",
            b"FontFile3",
        ] {
            if let Some(s) = d.get::<Stream<'_>>(key) {
                facts.push(s.decoded_data().unwrap().to_vec());
            }
        }
        for key in [b"W".as_slice(), b"Widths", b"FirstChar", b"LastChar"] {
            if d.contains_key(b"BaseFont") {
                if let Some(o) = d.get::<Object<'_>>(key) {
                    facts.push(format!("{o:?}").into_bytes());
                }
            }
        }
    }
    facts.sort();
    facts
}

#[test]
fn the_fonts_do_not_tell_which_letters_were_taken_out() {
    // The app puts only the letters of the text into the font.
    let make = |word: &str| {
        let mut edit = EditSession::open(
            one_page("BT /F1 10 Tf 40 100 Td (body) Tj ET", "", "", &[]),
            Limits::standalone(),
        )
        .unwrap();
        edit.add_overlay(OverlayLayer::HeaderFooter(HeaderFooterConfig {
            header_center: format!("مدينة {word} هنا"),
            ..HeaderFooterConfig::default()
        }))
        .unwrap();
        edit.save_bytes(wathaeq_core::SaveMode::Compact).unwrap()
    };
    let without = |word: &str| {
        let base = make(word);
        let doc = open(&base);
        let page = doc.page_text(0).unwrap();
        let start = page.text.find(word).unwrap();
        let areas: Vec<RedactArea> = page
            .selection_rects(start..start + word.len())
            .into_iter()
            .map(|r| area(r.x, r.y + 0.1 * r.h, r.w, 0.8 * r.h))
            .collect();
        let new = redact(&base, &areas);
        let after = text(&new.bytes, 0);
        assert!(!after.contains(word), "{after}");
        assert!(after.contains("مدينة") && after.contains("هنا"), "{after}");
        (font_facts(&base), font_facts(&new.bytes))
    };
    let (one, two) = (without("سر"), without("غظ"));
    assert_ne!(one.0, two.0, "the fonts did tell it before");
    assert!(!one.1.is_empty());
    assert!(one.1 == two.1, "{} and {} facts", one.1.len(), two.1.len());
}

#[test]
fn a_font_that_another_page_uses_too_keeps_only_its_letters() {
    let names = stream(
        "",
        "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
         1 begincodespacerange <00> <FF> endcodespacerange\n\
         3 beginbfchar <41> <0041> <42> <0042> <43> <0043> endbfchar\n\
         endcmap end end",
    );
    let page = |content: usize| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {content} 0 R \
             /Resources << /Font << /F1 5 0 R >> >> >>"
        )
    };
    let base = pdf(&[
        CATALOG.to_string(),
        "<< /Type /Pages /Kids [3 0 R 7 0 R] /Count 2 >>".into(),
        page(4),
        stream("", "BT /F1 10 Tf 40 200 Td (AB) Tj ET"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier /FirstChar 65 /LastChar 67 \
         /Widths [600 600.25 600] /ToUnicode 6 0 R \
         /Encoding << /Type /Encoding /Differences [65 /A /B /C] >> >>"
            .into(),
        names,
        page(8),
        stream("", "BT /F1 10 Tf 40 200 Td (CA) Tj ET"),
    ]);
    assert_eq!(text(&base, 1).trim(), "CA");
    let new = redact(&base, &[area(46.5, 91.0, 5.0, 12.0)]);
    assert_eq!(text(&new.bytes, 0).trim(), "A");
    assert_eq!(text(&new.bytes, 1).trim(), "CA");
    for word in ["600.25", "<42>", "<0042>"] {
        assert!(!has(&new.bytes, word), "{word}");
    }
    let doc = open(&new.bytes);
    for object in doc.raw_pdf().objects() {
        if let Object::Dict(d) = object {
            if let Some(list) = d.get::<Array<'_>>(b"Differences") {
                let names: Vec<_> = list
                    .iter::<hayro_syntax::object::Name<'_>>()
                    .map(|n| n.to_vec())
                    .collect();
                assert!(!names.contains(&b"B".to_vec()), "{names:?}");
            }
        }
    }
}

#[test]
fn a_second_marked_page_does_not_keep_the_picture() {
    let page = |c: usize| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {c} 0 R \
             /Resources 7 0 R >>"
        )
    };
    let base = pdf(&[
        CATALOG.to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        page(5),
        page(6),
        stream("", "q 80 0 0 80 40 120 cm /Im Do Q"),
        stream("", "0 0 10 10 re f"),
        "<< /XObject << /Im 8 0 R >> >>".into(),
        stream(
            "/Type /XObject /Subtype /Image /Width 4 /Height 4 /ColorSpace /DeviceGray \
             /BitsPerComponent 8",
            "ABCDEFGHIJKLMNOP",
        ),
    ]);
    let second = RedactArea {
        page: 1,
        ..area(200.0, 100.0, 50.0, 50.0)
    };
    let new = redact(&base, &[area(41.0, 101.0, 38.0, 18.0), second]);
    assert!(!has(&new.bytes, "ABCD") && !new.elsewhere);
}

#[test]
fn a_marked_pattern_goes_when_a_line_follows() {
    let tile = stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 80 20] /XStep 80 \
         /YStep 20 /Resources << /Font << /F1 5 0 R >> >>",
        "BT /F1 10 Tf 0 5 Td (SECRET) Tj ET",
    );
    let base = one_page(
        "/Pattern cs /P1 scn 40 195 80 20 re f 10 10 m 60 10 l S",
        "/Pattern << /P1 6 0 R >>",
        "",
        &[tile],
    );
    let new = redact(&base, &[area(30.0, 75.0, 110.0, 40.0)]);
    assert!(!has(&new.bytes, "SECRET") && !new.elsewhere);
}

#[test]
fn a_field_nobody_can_see_does_not_repeat_it() {
    let base = pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [6 0 R 7 0 R] >> >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> /Annots [7 0 R] >>"
            .into(),
        stream("", "BT /F1 10 Tf 40 200 Td (SECRET) Tj ET"),
        FONT.into(),
        "<< /FT /Tx /T (a) /V (SECRET) >>".into(),
        "<< /Type /Annot /Subtype /Widget /FT /Tx /T (b) /V (SECRET) /F 2 \
         /Rect [300 10 380 30] >>"
            .into(),
    ]);
    assert!(!has(&redact(&base, &[letters(0, 6, 91.0)]).bytes, "SECRET"));
}

#[test]
fn a_drawing_shown_twice_does_not_hide_a_lost_letter() {
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 100 20] /Resources << /Font << /F1 7 0 R >> >>",
        "BT /F1 10 Tf 0 5 Td (AB) Tj ET",
    );
    let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Courier /FirstChar 65 /LastChar 66 \
                /Widths [600 600.25] >>";
    let base = one_page(
        "q 1 0 0 1 40 195 cm /Fm Do Q q 1 0 0 1 40 95 cm /Fm Do Q",
        "/XObject << /Fm 6 0 R >>",
        "",
        &[form, font.into()],
    );
    let new = redact(
        &base,
        &[area(46.5, 91.0, 5.0, 12.0), area(46.5, 191.0, 5.0, 12.0)],
    );
    assert_eq!(new.counts.letters, 2);
    assert!(!has(&new.bytes, "600.25"));
}

/// A picture of 2 by 1 with a mask of 80 by 10.
fn fine_mask() -> Vec<u8> {
    let mask: String = (0..800)
        .map(|i| if i / 2 % 2 == 0 { '~' } else { '!' })
        .collect();
    one_page(
        "q 80 0 0 10 40 200 cm /Im Do Q",
        "/XObject << /Im 6 0 R >>",
        "",
        &[
            stream(
                "/Type /XObject /Subtype /Image /Width 2 /Height 1 /ColorSpace /DeviceGray \
                 /BitsPerComponent 8 /SMask 7 0 R",
                "0@",
            ),
            stream(
                "/Type /XObject /Subtype /Image /Width 80 /Height 10 /ColorSpace /DeviceGray \
                 /BitsPerComponent 8",
                &mask,
            ),
        ],
    )
}

#[test]
fn a_mask_that_is_finer_than_its_picture_stays_fine() {
    let new = redact(&fine_mask(), &[area(39.0, 85.0, 21.0, 20.0)]);
    let doc = open(&new.bytes);
    let pictures: Vec<_> = doc
        .raw_pdf()
        .objects()
        .into_iter()
        .filter_map(|o| match o {
            Object::Stream(s) => {
                let mask = s.dict().get::<Stream<'_>>(b"SMask")?;
                Some((s.decoded_data().unwrap().to_vec(), mask))
            }
            _ => None,
        })
        .collect();
    let [(picture, mask)] = &pictures[..] else {
        panic!("{} pictures", pictures.len());
    };
    assert_eq!(picture.len(), 2);
    assert!(picture[0] == 0 && picture[1] == b'@', "{picture:?}");
    assert_eq!(mask.dict().get::<i32>(b"Width"), Some(80));
    let mask = mask.decoded_data().unwrap();
    // Nothing of the old shape is under the mark, and all of it is beside.
    assert!(mask[..20].iter().all(|a| *a == 255), "{:?}", &mask[..24]);
    assert_eq!(&mask[24..32], b"~~!!~~!!");
}

#[test]
fn text_that_a_frame_hides_goes_from_a_marked_page() {
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 100 20] /Resources << /Font << /F1 5 0 R >> >>",
        "BT /F1 10 Tf 0 5 Td (inside) Tj 0 60 Td (HIDDEN) Tj ET",
    );
    let page = "BT /F1 10 Tf 40 250 Td (marked) Tj ET q 1 0 0 1 40 100 cm /Fm Do Q \
                q 40 40 200 20 re W n BT /F1 10 Tf 40 45 Td (shown) Tj 0 50 Td (CLIPPED) Tj ET Q \
                q 40 80 200 0.4 re W n 40 70 200 20 re f Q \
                BT /F1 10 Tf 40 20 Td (free) Tj ET";
    let base = one_page(page, "/XObject << /Fm 6 0 R >>", "", &[form]);
    let new = redact(&base, &[letters(0, 6, 41.0)]);
    for word in ["marked", "HIDDEN", "CLIPPED"] {
        assert!(!has(&new.bytes, word), "{word}");
    }
    for word in ["inside", "shown", "free"] {
        assert!(has(&new.bytes, word), "{word}");
    }
    assert!(new.counts.outside >= 2, "{:?}", new.counts);
    // A thin line that is made by a frame can be seen.
    assert!(content(&new.bytes).contains("40 70 200 20 re"), "it stays");
}

#[test]
fn reading_threads_and_notes_of_a_printer_go_from_every_page() {
    let page = |contents: usize, more: &str| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {contents} 0 R \
             /Resources << /Font << /F1 5 0 R >> >> {more} >>"
        )
    };
    let base = pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /Threads [8 0 R] /DPartRoot 10 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 6 0 R] /Count 2 >>".into(),
        page(4, ""),
        stream("", "BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET"),
        FONT.into(),
        page(7, "/B [9 0 R] /DPart 11 0 R"),
        stream("", "0 0 10 10 re f"),
        "<< /Type /Thread /F 9 0 R /I << /Title (THREAD) >> >>".into(),
        "<< /Type /Bead /T 8 0 R /N 9 0 R /V 9 0 R /P 6 0 R /R [0 0 9 9] >>".into(),
        "<< /Type /DPartRoot /DPartRootNode 11 0 R >>".into(),
        "<< /Type /DPart /Parent 10 0 R /Start 6 0 R /DPM << /Name (PRINTER) >> >>".into(),
    ]);
    let new = redact(&base, &[letters(0, 6, 91.0)]);
    for word in ["THREAD", "PRINTER", "/Bead", "/DPart"] {
        assert!(!has(&new.bytes, word), "{word}");
    }
}

#[test]
fn a_page_with_a_damaged_font_does_not_become_a_picture() {
    let base = |file: &str| {
        one_page(
            "BT /F2 10 Tf 40 200 Td (abc) Tj ET",
            &format!(
                "/Font << /F2 << /Type /Font /Subtype /TrueType /BaseFont /Own \
                 /FirstChar 97 /LastChar 99 /Widths [600 600 600] \
                 /FontDescriptor << /Type /FontDescriptor /FontName /Own /Flags 32 {file} >> >> >>"
            ),
            "",
            &[stream("", "This is not a font.")],
        )
    };
    let options = RedactOptions {
        pictures: [0].into(),
        ..RedactOptions::default()
    };
    let marked = [letters(0, 1, 91.0)];
    let broken = base("/FontFile2 6 0 R");
    assert_eq!(
        try_redact(&broken, &marked).unwrap_err(),
        RedactError::Unreadable(vec![0])
    );
    assert_eq!(
        with(&broken, &marked, &options).unwrap_err(),
        RedactError::NotDrawn(0)
    );
    // Text without any font is not shown, and nobody would know that it was there.
    for (font, resources) in [
        ("/F9", "/Font << /F1 5 0 R >>"),
        (
            "/F2",
            "/Font << /F2 << /Type /Font /Subtype /Type0 /BaseFont /None >> >>",
        ),
    ] {
        let content = format!("BT {font} 10 Tf 40 200 Td (abc) Tj ET");
        let lost = one_page(&content, resources, "", &[]);
        assert_eq!(
            with(&lost, &marked, &options).unwrap_err(),
            RedactError::NotDrawn(0),
            "{font}"
        );
    }
    // Without a file, every app shows a font of its own.
    let new = with(&base(""), &marked, &options).unwrap();
    assert_eq!(new.counts.flat_pages, 1);
}

/// Two pages with hidden things on the second, and some that can be seen.
fn with_hidden_things() -> Vec<u8> {
    let page = |contents: usize, more: &str| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {contents} 0 R \
             /Resources << /Font << /F1 5 0 R >> >> {more} >>"
        )
    };
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [8 0 R 9 0 R 12 0 R 15 0 R] \
         /CO [8 0 R 9 0 R] >> >>"
            .to_string(),
        "<< /Type /Pages /Kids [3 0 R 6 0 R] /Count 2 >>".into(),
        page(4, ""),
        stream("", "BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET"),
        FONT.into(),
        page(
            7,
            "/Annots [9 0 R 10 0 R 11 0 R 13 0 R 14 0 R 16 0 R 17 0 R 18 0 R \
             << /Type /Annot /Subtype /Text /F 2 /Rect [9 9 20 20] /Contents (DIRECT) >>]",
        ),
        stream("", "0 0 10 10 re f"),
        // No box on any page.
        "<< /FT /Tx /T (none) /V (NOBOX) >>".into(),
        // Its box is hidden.
        "<< /Type /Annot /Subtype /Widget /FT /Tx /T (hides) /V (HIDES) /TU (TIPTEXT) /F 2 \
         /Rect [10 100 60 120] /AP << /N 19 0 R >> >>"
            .into(),
        "<< /Type /Annot /Subtype /Text /F 2 /Rect [70 100 90 120] /Contents (COMMENT) >>".into(),
        // An answer has the flag, but is shown with its comment.
        "<< /Type /Annot /Subtype /Text /F 30 /IRT 14 0 R /Rect [70 50 90 70] \
         /Contents (answer) >>"
            .into(),
        // One value with a box that is shown and one that is not.
        "<< /FT /Tx /T (both) /V (visible) /Kids [13 0 R 16 0 R] >>".into(),
        "<< /Type /Annot /Subtype /Widget /Parent 12 0 R /F 4 /Rect [100 100 160 120] >>".into(),
        "<< /Type /Annot /Subtype /Text /F 4 /Rect [70 50 90 70] /Contents (remark) >>".into(),
        // Beyond the page.
        "<< /FT /Tx /T (far) /V (FARAWAY) /Kids [17 0 R] >>".into(),
        "<< /Type /Annot /Subtype /Widget /Parent 12 0 R /F 32 /Rect [200 100 260 120] >>".into(),
        "<< /Type /Annot /Subtype /Widget /Parent 15 0 R /F 4 /Rect [900 100 960 120] >>".into(),
        // The form does not know it.
        "<< /Type /Annot /Subtype /Widget /FT /Tx /T (lost) /V (ORPHAN) /F 2 \
         /Rect [10 10 60 30] >>"
            .into(),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 50 20] /Resources << >>",
            "0 0 5 5 re f % LOOKS",
        ),
    ])
}

#[test]
fn what_nobody_can_see_goes_from_the_whole_file_unless_it_is_kept() {
    let base = with_hidden_things();
    assert!(extras(&open(&base)).hidden);
    let gone = [
        "NOBOX", "HIDES", "TIPTEXT", "COMMENT", "FARAWAY", "ORPHAN", "DIRECT", "LOOKS",
    ];
    let stay = ["visible", "remark", "answer", "(hides)"];
    let marked = [letters(0, 6, 91.0)];
    let new = redact(&base, &marked);
    for word in gone {
        assert!(!has(&new.bytes, word), "{word}");
    }
    for word in stay {
        assert!(has(&new.bytes, word), "{word}");
    }
    assert_eq!(new.counts.hidden, 6, "{:?}", new.counts);
    assert!(!extras(&open(&new.bytes)).hidden, "nothing is left to say");

    let keep = RedactOptions {
        keep_hidden: true,
        ..RedactOptions::default()
    };
    let new = with(&base, &marked, &keep).unwrap();
    for word in gone.iter().chain(&stay) {
        assert!(has(&new.bytes, word), "{word}");
    }
    assert_eq!(new.counts.hidden, 0);
}

#[test]
fn a_list_in_a_list_does_not_keep_a_removed_picture() {
    let picture = "/Type /XObject /Subtype /Image /Width 4 /Height 4 /ColorSpace /DeviceGray \
                   /BitsPerComponent 8";
    let letter =
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 10 10] /FontMatrix [0.1 0 0 0.1 0 0] \
                  /CharProcs << /a 9 0 R >> /Resources << /XObject << /Im 6 0 R >> >> \
                  /Encoding << /Type /Encoding /Differences [97 /a] >> \
                  /FirstChar 97 /LastChar 97 /Widths [10] >>";
    let base = one_page(
        "q 80 0 0 80 40 120 cm /Im Do Q /Fm Do BT /F3 10 Tf 300 20 Td (a) Tj ET",
        "/XObject << /Im 6 0 R /Fm 7 0 R >> /Font << /F3 8 0 R >>",
        "",
        &[
            stream(picture, "ABCDEFGHIJKLMNOP"),
            // It names the picture twice, and draws neither.
            stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 400 300] /Resources \
                 << /XObject << /Im 6 0 R /Same 10 0 R >> /Pattern << /P 11 0 R >> >>",
                "/Pattern cs /P scn 0 0 1 rg 300 10 20 20 re f",
            ),
            letter.into(),
            stream("", "10 0 0 0 10 10 d1 0 0 10 10 re f"),
            stream(picture, "ABCDEFGHIJKLMNOP"),
            stream(
                "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 9 9] \
                 /XStep 9 /YStep 9 /Resources << /XObject << /Im 6 0 R >> >>",
                "/Im Do",
            ),
        ],
    );
    let new = redact(&base, &[area(41.0, 101.0, 38.0, 18.0)]);
    assert!(!has(&new.bytes, "ABCD") && !new.elsewhere);
}

/// The same check as the fuzz target makes, on files that are the same each time.
#[test]
fn nothing_marked_is_left_in_files_made_at_random() {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let (mut clean, mut refused) = (0, Vec::new());
    for _ in 0..160 {
        let data: Vec<u8> = (0..300)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect();
        match check(&data) {
            Came::Nothing => {}
            Came::Clean => clean += 1,
            Came::Refused(why) => refused.push(why),
        }
    }
    // It must not pass because everything is refused.
    assert!(clean > 0 && refused.is_empty(), "{clean} {refused:?}");
}

fn shared_words(entry: &str) -> Vec<u8> {
    let page = |c: usize| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {c} 0 R \
             /Resources 7 0 R >>"
        )
    };
    pdf(&[
        CATALOG.to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        page(5),
        page(6),
        stream(
            "",
            "/Span /MC0 BDC BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET EMC",
        ),
        stream("", "0 0 10 10 re f"),
        format!("<< /Font << /F1 8 0 R >> /Properties << /MC0 {entry} >> >>"),
        FONT.into(),
        "<< /ActualText (SECRET) >>".into(),
    ])
}

fn as_picture() -> RedactOptions {
    RedactOptions {
        pictures: [0].into(),
        ..RedactOptions::default()
    }
}

#[test]
fn words_in_a_shared_list_go_too() {
    for entry in ["<< /ActualText (SECRET) >>", "9 0 R"] {
        for options in [RedactOptions::default(), as_picture()] {
            let new = with(&shared_words(entry), &[letters(0, 6, 91.0)], &options).unwrap();
            assert!(!has(&new.bytes, "SECRET"), "{entry}");
        }
    }
}

#[test]
fn words_in_a_list_above_the_pages_go_too() {
    let page = |c: usize| {
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {c} 0 R >>")
    };
    let base = |second: &str| {
        pdf(&[
            CATALOG.to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /Resources << /Font << /F1 7 0 R >> \
             /Properties << /MC0 << /E (SECRET) >> >> >> >>"
                .into(),
            page(5),
            page(6),
            stream(
                "",
                "/Span /MC0 BDC BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET EMC",
            ),
            stream("", second),
            FONT.into(),
        ])
    };
    let marked = [letters(0, 6, 91.0)];
    let new = redact(&base("BT /F1 10 Tf 40 200 Td (second) Tj ET"), &marked);
    assert!(!has(&new.bytes, "SECRET"));
    assert_eq!(text(&new.bytes, 1).trim(), "second");
    // Words that belong to something on another page stay with it.
    // The letters over a scan are there to be searched, so they count too.
    for how in ["", "3 Tr"] {
        let said = format!("/Span /MC0 BDC BT /F1 10 Tf {how} 40 200 Td (second) Tj ET EMC");
        let new = redact(&base(&said), &marked);
        assert!(has(&new.bytes, "SECRET"), "{how}");
    }
    // But not when they belong to nothing.
    for inside in ["", "BT /F1 10 Tf () Tj [() 5] TJ ET"] {
        assert_eq!(
            try_redact(&base(&format!("/Span /MC0 BDC {inside} EMC")), &marked).unwrap_err(),
            RedactError::Unreadable(vec![1]),
            "{inside}"
        );
    }
}

/// Two layers, 6 and 7, and one page. Things from 8 on are `more`.
fn layered(set: &str, content: &str, resources: &str, extra: &str, more: &[String]) -> Vec<u8> {
    let mut objects = vec![
        format!(
            "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [6 0 R 7 0 R] \
             /D << {set} >> >> >>"
        ),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
             /Resources << /Font << /F1 5 0 R >> {resources} >> {extra} >>"
        ),
        stream("", content),
        FONT.into(),
        "<< /Type /OCG /Name (One) >>".into(),
        "<< /Type /OCG /Name (Two) /Usage << /View << /ViewState /OFF >> \
         /Print << /PrintState /OFF >> /Zoom << /min 2 >> >> >>"
            .into(),
    ];
    objects.extend_from_slice(more);
    pdf(&objects)
}

#[test]
fn a_hidden_layer_beside_the_mark_does_not_repeat_it() {
    let content = "BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET \
                   /OC /L1 BDC BT /F1 10 Tf 40 50 Td (SECRET) Tj ET EMC";
    let rule = |about: &str| format!("/AS [<< {about} /OCGs [7 0 R] >>]");
    let any = "/Type /OCMD /OCGs [6 0 R 7 0 R]";
    let one_off = "/OFF [6 0 R]";
    for (set, layer, stays) in [
        (one_off.to_string(), "6 0 R", false),
        (one_off.to_string(), "7 0 R", true),
        ("/BaseState /OFF /ON [7 0 R]".into(), "6 0 R", false),
        ("/BaseState /OFF /ON [7 0 R]".into(), "7 0 R", true),
        // Rules about what a layer is for do nothing on the screen.
        (rule("/Event /View /Category [/View]"), "7 0 R", true),
        (rule("/Event /Print /Category [/Print]"), "7 0 R", true),
        (rule("/Event /View /Category [/Zoom]"), "7 0 R", true),
        // Several layers decide.
        (one_off.into(), &format!("<< {any} >>"), true),
        (one_off.into(), &format!("<< {any} /P /AllOn >>"), false),
        (one_off.into(), &format!("<< {any} /P /AnyOff >>"), true),
        (one_off.into(), &format!("<< {any} /P /AllOff >>"), false),
        (one_off.into(), &format!("<< {any} /P /Else >>"), true),
        (one_off.into(), "<< /Type /OCMD /VE [/Not 7 0 R] >>", true),
        (
            one_off.into(),
            "<< /Type /OCMD /VE [/And 7 0 R [/Not 6 0 R]] >>",
            true,
        ),
        (one_off.into(), "<< /Type /OCMD /VE [/Else 7 0 R] >>", true),
    ] {
        let list = "/Properties << /L1 8 0 R >>";
        let (list, more) = if layer.ends_with('R') {
            (format!("/Properties << /L1 {layer} >>"), Vec::new())
        } else {
            (list.to_string(), vec![layer.to_string()])
        };
        let base = layered(&set, content, &list, "", &more);
        assert_eq!(extras(&open(&base)).hidden, !stays, "{set} {layer}");
        let new = redact(&base, &[letters(0, 6, 91.0)]);
        assert_eq!(has(&new.bytes, "SECRET"), stays, "{set} {layer}");
        assert_eq!(new.counts.layers, usize::from(!stays), "{set} {layer}");
        assert!(!extras(&open(&new.bytes)).hidden, "{set} {layer}");
        let keep = RedactOptions {
            keep_hidden: true,
            ..RedactOptions::default()
        };
        let new = with(&base, &[letters(0, 6, 91.0)], &keep).unwrap();
        assert!(has(&new.bytes, "SECRET"), "{set} {layer}");
    }
}

#[test]
fn what_the_window_shows_is_not_removed_as_hidden() {
    let content = "BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET \
                   /OC /L1 BDC BT /F1 10 Tf 40 50 Td (VISIBLE) Tj ET EMC";
    let rule = |c: &str| format!("/AS [<< /Event /View /Category [/{c}] /OCGs [7 0 R] >>]");
    for (set, layer) in [
        (rule("Zoom"), "7 0 R"),
        (rule("View"), "7 0 R"),
        (String::new(), "<< /Type /OCMD /VE [/Not 7 0 R] >>"),
        (
            "/OFF [6 0 R]".into(),
            "<< /Type /OCMD /OCGs [6 0 R 7 0 R] /P /Else >>",
        ),
    ] {
        let (list, more) = if layer.ends_with('R') {
            (format!("/Properties << /L1 {layer} >>"), vec![])
        } else {
            (
                "/Properties << /L1 8 0 R >>".to_string(),
                vec![layer.to_string()],
            )
        };
        let base = layered(&set, content, &list, "", &more);
        assert!(text(&base, 0).contains("VISIBLE"), "{set} {layer}");
        let new = redact(&base, &[letters(0, 6, 91.0)]);
        assert!(text(&new.bytes, 0).contains("VISIBLE"), "{set} {layer}");
        assert_eq!(new.counts.layers, 0);
        // It can be marked like everything else.
        let new = redact(&base, &[letters(0, 7, 241.0)]);
        assert!(!has(&new.bytes, "VISIBLE"), "{set} {layer}");
    }
}

/// Two pages that call the first and the second layer by the same name. The second draws
/// something that has no lists of its own.
#[test]
fn a_drawing_that_is_hidden_on_one_page_and_shown_on_another_is_refused() {
    let base = |second: &str, drawn: &str| {
        let page = |contents: usize, layer: &str| {
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {contents} 0 R \
                 /Resources << /Font << /F1 5 0 R >> /Properties << /L1 {layer} >> \
                 /XObject << /Fm1 10 0 R >> >> >>"
            )
        };
        pdf(&[
            "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [6 0 R 7 0 R] \
             /D << /OFF [6 0 R] >> >> >>"
                .to_string(),
            "<< /Type /Pages /Kids [3 0 R 8 0 R] /Count 2 >>".into(),
            page(4, "6 0 R"),
            stream(
                "",
                &format!("BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET {drawn}"),
            ),
            FONT.into(),
            "<< /Type /OCG /Name (One) >>".into(),
            "<< /Type /OCG /Name (Two) >>".into(),
            page(9, second),
            stream("", "/Fm1 Do"),
            stream(
                "/Type /XObject /Subtype /Form /BBox [0 0 400 300]",
                "/OC /L1 BDC BT /F1 10 Tf 40 200 Td (INNER) Tj ET EMC",
            ),
        ])
    };
    let marked = [letters(0, 6, 91.0)];
    let drawn = "q 1 0 0 1 0 -100 cm /Fm1 Do Q";
    let shown = base("7 0 R", drawn);
    assert!(text(&shown, 1).contains("INNER"));
    assert_eq!(
        try_redact(&shown, &marked).unwrap_err(),
        RedactError::Unreadable(vec![0, 1])
    );
    // Hidden wherever it is drawn.
    let new = redact(&base("6 0 R", drawn), &marked);
    assert!(!has(&new.bytes, "INNER"));
    // The first page has it in its list and does not draw it.
    let new = redact(&base("7 0 R", ""), &marked);
    assert!(text(&new.bytes, 1).contains("INNER"));
    assert!(!text(&new.bytes, 0).contains("xxxxxx"));
}

#[test]
fn only_the_look_that_is_shown_hides_a_comment() {
    let form = "/Type /XObject /Subtype /Form /BBox [0 0 20 20] /Resources << >>";
    let base = |now: &str| {
        layered(
            "/OFF [6 0 R]",
            "BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET",
            "",
            "/Annots [8 0 R]",
            &[
                format!(
                    "<< /Type /Annot /Subtype /Square /F 4 /Rect [70 130 90 150] \
                     /Contents (REMARK) /AS /{now} /AP << /N << /A 9 0 R /B 10 0 R >> >> >>"
                ),
                stream(form, "0 0 5 5 re f % SHOWN"),
                stream(&format!("{form} /OC 6 0 R"), "0 0 6 6 re f % UNSEEN"),
            ],
        )
    };
    let marked = [letters(0, 6, 91.0)];
    let new = redact(&base("A"), &marked);
    assert!(has(&new.bytes, "REMARK") && has(&new.bytes, "SHOWN"));
    assert!(!has(&new.bytes, "UNSEEN"), "but the other look goes");
    assert!(!extras(&open(&new.bytes)).hidden, "nothing is left to say");
    let new = redact(&base("B"), &marked);
    assert!(!has(&new.bytes, "REMARK") && !has(&new.bytes, "UNSEEN"));
}

/// A layer that the comment or the field itself names does nothing when it has a look.
#[test]
fn a_look_that_is_shown_keeps_a_comment_or_a_field_on_a_hidden_layer() {
    let form = "/Type /XObject /Subtype /Form /BBox [0 0 20 20] /Resources << >>";
    for kind in [
        "/Subtype /Stamp /Contents (REMARK)",
        "/Subtype /Widget /FT /Tx /T (a) /V (REMARK)",
    ] {
        let base = |look: &str| {
            layered(
                "/OFF [6 0 R]",
                "BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET",
                "",
                "/Annots [8 0 R]",
                &[
                    format!(
                        "<< /Type /Annot {kind} /F 4 /OC 6 0 R /Rect [70 130 90 150] {look} >>"
                    ),
                    stream(form, "0 0 5 5 re f % SHOWN"),
                ],
            )
        };
        let marked = [letters(0, 6, 91.0)];
        let new = redact(&base("/AP << /N 9 0 R >>"), &marked);
        assert!(
            has(&new.bytes, "REMARK") && has(&new.bytes, "SHOWN"),
            "{kind}"
        );
        assert_eq!(new.counts.hidden, 0, "{kind}");
        let new = redact(&base(""), &marked);
        assert!(!has(&new.bytes, "REMARK"), "{kind}");
    }
}

/// Two pages that show the same drawing without lists of its own. Only the first knows the layer
/// it names, so what is on it is shown on the second.
#[test]
fn a_shown_shape_is_never_taken_out_as_hidden() {
    for inner in [
        "0 0 50 50 re f",
        "q 1 0 0 RG 4 w 0 0 m 50 50 l S Q",
        "q 0 0 50 50 re W n 1 0 0 rg 0 0 90 90 re f Q",
    ] {
        match try_redact(&hidden_on_one_page(inner), &[letters(0, 6, 91.0)]) {
            Ok(new) => assert!(has(&new.bytes, inner), "{inner}"),
            Err(why) => assert_eq!(why, RedactError::Unreadable(vec![1]), "{inner}"),
        }
    }
}

/// Two pages with one drawing. What it has is on a layer that is off for the first page, and the
/// second does not know that layer, so it shows it.
fn hidden_on_one_page(inner: &str) -> Vec<u8> {
    let page = |contents: usize, list: &str| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {contents} 0 R \
             /Resources << /Font << /F1 5 0 R >> {list} /XObject << /Fm1 9 0 R >> >> >>"
        )
    };
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [6 0 R] \
         /D << /OFF [6 0 R] >> >> >>"
            .to_string(),
        "<< /Type /Pages /Kids [3 0 R 7 0 R] /Count 2 >>".into(),
        page(4, "/Properties << /L1 6 0 R >>"),
        stream("", "BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET"),
        FONT.into(),
        "<< /Type /OCG /Name (One) >>".into(),
        page(8, ""),
        stream("", "/Fm1 Do"),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 400 300]",
            &format!("/OC /L1 BDC {inner} EMC"),
        ),
    ])
}

/// A page that becomes a picture is drawn from the file as it was, with all that it shows.
#[test]
fn the_picture_of_a_page_has_every_shown_shape() {
    let shape = "0 0 50 50 re f";
    let drawn = std::cell::Cell::new(0);
    let draw = |doc: &Document, page: usize, scale: f64| {
        assert_eq!(page, 1);
        let there = doc.raw_pdf().objects().into_iter().any(|o| match o {
            Object::Stream(s) => s.decoded_data().is_ok_and(|d| find(&d, shape)),
            _ => false,
        });
        assert!(
            there,
            "the shape that the page shows is in the file to draw"
        );
        drawn.set(drawn.get() + 1);
        white(doc, page, scale)
    };
    let options = RedactOptions {
        pictures: [1].into(),
        ..RedactOptions::default()
    };
    let edit = EditSession::open(hidden_on_one_page(shape), Limits::standalone()).unwrap();
    let new = edit
        .redact(&[letters(0, 6, 91.0)], &options, Some(&draw))
        .unwrap();
    assert_eq!((drawn.get(), new.counts.flat_pages), (1, 1));
    // It is only in the picture now.
    assert!(!has(&new.bytes, shape) && !has(&new.bytes, "xxxxxx"));
}

/// The box is in the pixels of the picture, whatever the page showed below it.
#[test]
fn a_marked_word_is_black_in_the_picture_of_its_page() {
    // Every dot of the page has a colour that says where it was.
    let draw = |doc: &Document, page: usize, scale: f64| {
        let mut picture = white(doc, page, scale)?;
        for (i, dot) in picture.rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *dot = [200 + (i % 50) as u8, 100, 100 + (i % 7) as u8, 255];
        }
        Some(picture)
    };
    let options = RedactOptions {
        pictures: [1].into(),
        ..RedactOptions::default()
    };
    let word = "BT /F1 10 Tf 40 200 Td (SECRET) Tj ET";
    let marked = RedactArea {
        page: 1,
        ..letters(0, 6, 91.0)
    };
    let edit = EditSession::open(hidden_on_one_page(word), Limits::standalone()).unwrap();
    let new = edit.redact(&[marked], &options, Some(&draw)).unwrap();
    assert!(!has(&new.bytes, "SECRET"));

    let doc = open(&new.bytes);
    let picture = doc
        .raw_pdf()
        .objects()
        .into_iter()
        .find_map(|o| match o {
            Object::Stream(s) if s.dict().contains_key(b"Width") => Some(s),
            _ => None,
        })
        .unwrap();
    let side = |key: &[u8]| picture.dict().get::<usize>(key).unwrap();
    let (wide, high) = (side(b"Width"), side(b"Height"));
    let pixels = picture.decoded_data().unwrap();
    let dots = pixels.len() / wide / high;
    assert_eq!(dots * wide * high, pixels.len());
    let scale = 300.0 / 72.0;
    let (mut black, mut kept) = (0, 0);
    for (i, dot) in pixels.chunks_exact(dots).enumerate() {
        let (x, y) = ((i % wide) as f32 / scale, (i / wide) as f32 / scale);
        let r = marked.rect;
        if x >= r.x && x < r.x + r.w - 0.3 && y >= r.y && y < r.y + r.h - 0.3 {
            // A picture that is kept smaller can be off by a shade.
            assert!(dot.iter().all(|c| *c < 12), "{dot:?} at {x} {y}");
            black += 1;
        } else if x < r.x - 6.0 || x > r.x + r.w + 6.0 || y < r.y - 6.0 || y > r.y + r.h + 6.0 {
            assert!(dot[0] > 90, "{dot:?} at {x} {y}");
            kept += 1;
        }
    }
    assert!(black > 5000 && kept > 1_000_000, "{black} {kept}");
}

/// What a hidden layer has on a page with shapes, frames and colours goes without a question.
#[test]
fn shapes_beside_a_hidden_layer_stay_as_they_are() {
    let content = "BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET q 10 10 200.123456 100 re W n \
                   0.25 0.5 0.75 rg 1.5 0 0 1.5 3.3333333 7 cm 0 0 40 40 re f \
                   /OC /L1 BDC q 5 5 9 9 re W n BT /F1 10 Tf 40 50 Td (SECRET) Tj ET \
                   1 1 8 8 re f Q 0.1 0.2 0.3 rg EMC \
                   [3 1] 0 d 2 w 0 0 m 10.7 20.9 30 40 50 60 c S Q /Pattern cs /P1 scn \
                   50 50 60 60 re f";
    let base = layered(
        "/OFF [6 0 R]",
        content,
        "/Properties << /L1 6 0 R >> /Pattern << /P1 8 0 R >>",
        "",
        &[stream(
            "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 8 8] /XStep 8 \
             /YStep 8 /Resources << /Properties << /L1 6 0 R >> >>",
            "0 1 0 rg 0 0 3 3 re f /OC /L1 BDC 1 0 0 rg 5 5 2 2 re f % INNER\nEMC",
        )],
    );
    let new = redact(&base, &[letters(0, 6, 91.0)]);
    assert!(!has(&new.bytes, "SECRET") && !has(&new.bytes, "INNER"));
    assert!(has(&new.bytes, "0 0 3 3 re"));
}

/// The other pages of a scan keep the letters that make it searchable, with their words.
#[test]
fn the_same_word_behind_another_scan_is_no_reason_to_refuse() {
    let scan =
        "/Span << /ActualText (common) >> BDC BT 3 Tr /F1 10 Tf 40 200 Td (common) Tj ET EMC";
    let page = |contents: usize| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {contents} 0 R \
             /Resources << /Font << /F1 7 0 R >> >> >>"
        )
    };
    let base = pdf(&[
        CATALOG.to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        page(5),
        page(6),
        stream("", scan),
        stream("", scan),
        FONT.into(),
    ]);
    let new = redact(&base, &[letters(0, 6, 91.0)]);
    assert!(!text(&new.bytes, 0).contains("common"));
    assert!(text(&new.bytes, 1).contains("common"));
}

#[test]
fn comments_without_a_size_or_beyond_the_page_go_from_every_page() {
    let note = |more: &str| format!("<< /Type /Annot /Subtype /Text /F 4 {more} >>");
    let base = pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 6 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> /Annots [12 0 R] >>"
            .into(),
        stream("", "BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET"),
        FONT.into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 7 0 R \
         /Annots [8 0 R 9 0 R 10 0 R 11 0 R] >>"
            .into(),
        stream("", "0 0 10 10 re f"),
        note("/Rect [50 50 50 50] /Contents (NOSIZE)"),
        note("/Rect [900 50 920 70] /Contents (BEYOND)"),
        note("/Rect [50 50 70 70] /Contents (remark)"),
        // Some apps give answers no size.
        note("/Rect [0 0 0 0] /IRT 10 0 R /Contents (answer)"),
        note("/Rect [60 60 60 60] /Contents (SAMEPAGE)"),
    ]);
    assert!(extras(&open(&base)).hidden);
    let gone = ["NOSIZE", "BEYOND", "SAMEPAGE"];
    let marked = [letters(0, 6, 91.0)];
    let new = redact(&base, &marked);
    for word in gone {
        assert!(!has(&new.bytes, word), "{word}");
    }
    assert!(has(&new.bytes, "remark") && has(&new.bytes, "answer"));
    assert_eq!(new.counts.hidden, 3);
    assert!(!extras(&open(&new.bytes)).hidden, "nothing is left to say");
    let keep = RedactOptions {
        keep_hidden: true,
        ..RedactOptions::default()
    };
    let new = with(&base, &marked, &keep).unwrap();
    for word in gone {
        assert!(has(&new.bytes, word), "{word}");
    }
}

#[test]
fn pictures_drawings_and_comments_on_a_hidden_layer_go_too() {
    let image = "/Type /XObject /Subtype /Image /Width 6 /Height 1 /BitsPerComponent 8 \
                 /ColorSpace /DeviceGray";
    let form = "/Type /XObject /Subtype /Form /BBox [0 0 400 300]";
    let base = layered(
        "/OFF [6 0 R]",
        "BT /F1 10 Tf 40 200 Td (xxxxxx) Tj ET /Im1 Do /Fm1 Do /Fm2 Do \
         /OC /L1 BDC /Im2 Do 0.1 0.2 0.3 rg EMC 0 0 5 5 re f",
        "/Properties << /L1 6 0 R >> \
         /XObject << /Im1 8 0 R /Fm1 9 0 R /Fm2 10 0 R /Im2 11 0 R /Im3 8 0 R >>",
        "/Annots [12 0 R 13 0 R 15 0 R]",
        &[
            stream(&format!("{image} /OC 6 0 R"), "PICTUR"),
            stream(&format!("{form} /OC 6 0 R"), "0 0 1 1 re f % DRAWING"),
            // Without lists of its own, it uses those of the page.
            stream(
                form,
                "0 0 9 9 re f /OC /L1 BDC BT /F1 10 Tf 9 9 Td (INNER) Tj ET EMC",
            ),
            stream(image, "SECOND"),
            "<< /Type /Annot /Subtype /Text /F 4 /OC 6 0 R /Rect [70 100 90 120] \
             /Contents (COMMENT) >>"
                .into(),
            "<< /Type /Annot /Subtype /Square /F 4 /Rect [70 130 90 150] /Contents (LOOKED) \
             /AP << /N 14 0 R >> >>"
                .into(),
            stream(&format!("{form} /OC 6 0 R"), "0 0 2 2 re f % LOOK"),
            "<< /Type /Annot /Subtype /Text /F 4 /OC 7 0 R /Rect [70 50 90 70] \
             /Contents (remark) >>"
                .into(),
        ],
    );
    let gone = ["PICTUR", "DRAWING", "INNER", "SECOND", "COMMENT", "LOOK"];
    for word in gone {
        assert!(has(&base, word), "{word}");
    }
    let marked = [letters(0, 6, 91.0)];
    for options in [RedactOptions::default(), as_picture()] {
        // A picture of the page would lack the comment that has no look.
        if !options.pictures.is_empty() {
            assert_eq!(
                with(&base, &marked, &options).unwrap_err(),
                RedactError::NotDrawn(0)
            );
            continue;
        }
        let new = with(&base, &marked, &options).unwrap();
        for word in gone {
            assert!(!has(&new.bytes, word), "{word}");
        }
        assert!(has(&new.bytes, "remark") && has(&new.bytes, "0 0 9 9 re"));
        // The colour it set is still the one of what follows.
        assert!(has(&new.bytes, "0.1 0.2 0.3 rg"));
        assert!(!extras(&open(&new.bytes)).hidden, "nothing is left to say");
    }
}

#[test]
fn what_follows_a_hidden_word_stays_in_place_or_the_page_is_refused() {
    let list = "/Properties << /L1 6 0 R >>";
    let marked = [letters(0, 6, 91.0)];
    let base = |after: &str| {
        let content = format!(
            "BT /F1 10 Tf 40 200 Td (xxxxxx yyy) Tj /OC /L1 BDC 0 -20 Td (SECRET) Tj {after} ET"
        );
        layered("/OFF [6 0 R]", &content, list, "", &[])
    };
    let good = base("EMC 5 -20 Td (after) Tj");
    let new = redact(&good, &marked);
    assert!(!has(&new.bytes, "SECRET"));
    let (before, after) = (places(&good, 0), places(&new.bytes, 0));
    let last = |all: &[(String, Rect)]| all.last().unwrap().clone();
    assert_eq!(last(&before).0, last(&after).0);
    assert!((last(&before).1.x - last(&after).1.x).abs() < 0.6);
    assert!((last(&before).1.y - last(&after).1.y).abs() < 0.6);
    // The place of the next word would tell how long the hidden one was, and a layer without an
    // end hides nobody knows what.
    for bad in ["EMC (after) Tj", "0 -20 Td (after) Tj"] {
        assert_eq!(
            try_redact(&base(bad), &marked).unwrap_err(),
            RedactError::Unreadable(vec![0]),
            "{bad}"
        );
        assert!(!has(
            &with(&base(bad), &marked, &as_picture()).unwrap().bytes,
            "SECRET"
        ));
    }
}

#[test]
fn a_picture_does_not_lack_drawings_or_values() {
    let content = "BT /F1 10 Tf 40 200 Td (abc) Tj ET";
    let drawn = format!("{content} /X Do");
    let annot = |what: &str| {
        let annot = format!("<< /Type /Annot {what} /F 4 /Rect [40 40 120 60] >>");
        one_page(content, "", "/Annots [6 0 R]", &[annot])
    };
    let look = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 80 20]",
        "0 0 9 9 re f",
    );
    let marked = [letters(0, 1, 91.0)];
    for (base, whole) in [
        (
            one_page(
                &drawn,
                "/XObject << /X 6 0 R >>",
                "",
                &[stream("/Type /XObject /Subtype /PS", "x")],
            ),
            false,
        ),
        (one_page(&drawn, "", "", &[]), false),
        (annot("/Subtype /Widget /FT /Tx /T (a) /V (VALUE)"), false),
        (annot("/Subtype /Widget /FT /Tx /T (a)"), true),
        (
            annot("/Subtype /Widget /FT /Btn /T (a) /V /Off /AS /Off"),
            true,
        ),
        (annot("/Subtype /Text /Contents (remark)"), false),
        (annot("/Subtype /Link"), true),
        (
            one_page(
                content,
                "",
                "/Annots [6 0 R]",
                &[
                    "<< /Type /Annot /Subtype /Square /F 4 /Rect [40 40 120 60] \
                     /AP << /N 7 0 R >> >>"
                        .into(),
                    look,
                ],
            ),
            true,
        ),
    ] {
        let new = with(&base, &marked, &as_picture());
        if whole {
            assert_eq!(new.unwrap().counts.flat_pages, 1);
        } else {
            assert_eq!(new.unwrap_err(), RedactError::NotDrawn(0));
        }
    }
}

/// Without its font, Arabic would be drawn with one that has no Arabic letters.
#[test]
fn a_picture_does_not_lack_arabic_letters_without_a_font() {
    let map = stream(
        "",
        "/CIDInit /ProcSet findresource begin 12 dict begin begincmap \
         1 begincodespacerange <0000> <FFFF> endcodespacerange \
         3 beginbfchar <0003> <0020> <0024> <0041> <0101> <0627> endbfchar \
         endcmap end end",
    );
    let numbered = |codes: &str| {
        one_page(
            &format!("BT /F2 10 Tf 40 200 Td <{codes}> Tj ET"),
            "/Font << /F2 << /Type /Font /Subtype /Type0 /BaseFont /Own /Encoding /Identity-H \
             /DescendantFonts [<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Own /DW 600 \
             /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> \
             /FontDescriptor << /Type /FontDescriptor /FontName /Own /Flags 32 >> >>] \
             /ToUnicode 6 0 R >> >>",
            "",
            std::slice::from_ref(&map),
        )
    };
    let named = |name: &str| {
        one_page(
            "BT /F2 10 Tf 40 200 Td (a b) Tj ET",
            &format!(
                "/Font << /F2 << /Type /Font /Subtype /TrueType /BaseFont /Own /FirstChar 97 \
                 /LastChar 98 /Widths [600 600] /Encoding << /Differences [97 /{name}] >> \
                 /FontDescriptor << /Type /FontDescriptor /FontName /Own /Flags 32 >> >> >>"
            ),
            "",
            &[],
        )
    };
    let marked = [letters(0, 1, 91.0)];
    for (base, whole) in [
        (numbered("002400030024"), true),
        // One letter is enough.
        (numbered("002400030101"), false),
        // Nobody knows which letter it is.
        (numbered("002400030105"), false),
        (named("eacute"), true),
        (named("uni0627"), false),
        (named("afii57415"), false),
    ] {
        let new = with(&base, &marked, &as_picture());
        if whole {
            assert_eq!(new.unwrap().counts.flat_pages, 1);
        } else {
            assert_eq!(new.unwrap_err(), RedactError::NotDrawn(0));
        }
    }
}

/// `REDACT_LONG` in the log of CI: a long file, three of its pages as pictures, and a layer that
/// is off on every page.
#[test]
#[ignore = "measures"]
fn time_to_black_out_in_a_long_file() {
    const PAGES: usize = 600;
    for layer in [false, true] {
        long_file(PAGES, layer);
    }
}

fn long_file(pages: usize, layer: bool) {
    let kids: String = (0..pages).map(|i| format!("{} 0 R ", 4 + 2 * i)).collect();
    let set = format!(
        "/OCProperties << /OCGs [{0} 0 R] /D << /OFF [{0} 0 R] >> >>",
        4 + 2 * pages
    );
    let list = format!("/Properties << /L1 {} 0 R >>", 4 + 2 * pages);
    let (set, list) = if layer { (&*set, &*list) } else { ("", "") };
    let hidden = if layer {
        "/OC /L1 BDC BT /F1 6 Tf 40 20 Td (Hidden words) Tj ET EMC"
    } else {
        ""
    };
    let mut objects = vec![
        format!("<< /Type /Catalog /Pages 2 0 R {set} >>"),
        format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>"),
        FONT.into(),
    ];
    for i in 0..pages {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {} 0 R \
             /Resources << /Font << /F1 3 0 R >> {list} >> >>",
            5 + 2 * i
        ));
        let lines: String = (0..40)
            .map(|n| {
                format!(
                    "BT /F1 6 Tf 40 {} Td (Page {i} line {n} of many words) Tj ET ",
                    280 - 6 * n
                )
            })
            .collect();
        objects.push(stream("", &format!("{lines}{hidden}")));
    }
    objects.push("<< /Type /OCG /Name (One) >>".into());
    let base = pdf(&objects);
    for pictures in [vec![], vec![0], vec![0, 1, 2]] {
        let options = RedactOptions {
            pictures: pictures.iter().copied().collect(),
            ..RedactOptions::default()
        };
        let start = std::time::Instant::now();
        with(&base, &[letters(0, 3, 14.0)], &options).unwrap();
        println!(
            "REDACT_LONG pages={pages} layer={layer} pictures={} ms={}",
            pictures.len(),
            start.elapsed().as_millis()
        );
    }
}

/// A few kilobytes that become two megabytes.
fn heavy(dict: &str) -> String {
    let small = miniz_oxide::deflate::compress_to_vec_zlib(&vec![b' '; 2 << 20], 9);
    let hex: String = small.iter().map(|b| format!("{b:02x}")).collect();
    stream(
        &format!("{dict} /Filter [/ASCIIHexDecode /FlateDecode]"),
        &format!("{hex}>"),
    )
}

/// The other way to write bytes as text. It takes less room, so what packs well still does.
fn ascii85(data: &[u8]) -> String {
    let mut out = String::new();
    for part in data.chunks(4) {
        let mut word = [0u8; 4];
        word[..part.len()].copy_from_slice(part);
        let mut rest = u32::from_be_bytes(word);
        let mut signs = [0u8; 5];
        for sign in signs.iter_mut().rev() {
            *sign = b'!' + (rest % 85) as u8;
            rest /= 85;
        }
        out.extend(signs[..=part.len()].iter().map(|&sign| char::from(sign)));
    }
    out + "~>"
}

/// One page with a secret, and others with these entries. Their objects begin with number 6, and
/// `more` follow them.
fn beside(others: &[String], more: &[String]) -> Vec<u8> {
    let kids: String = (0..others.len())
        .map(|i| format!("{} 0 R ", i + 6))
        .collect();
    let mut objects = vec![
        CATALOG.to_string(),
        format!(
            "<< /Type /Pages /Kids [3 0 R {kids}] /Count {} >>",
            others.len() + 1
        ),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .into(),
        stream("", "BT /F1 10 Tf 40 200 Td (SECRET) Tj ET"),
        FONT.into(),
    ];
    objects.extend(
        others.iter().map(|other| {
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] {other} >>")
        }),
    );
    objects.extend_from_slice(more);
    pdf(&objects)
}

const FORM: &str = "/Type /XObject /Subtype /Form /BBox [0 0 9 9]";
const DOT: &str = "/Type /XObject /Subtype /Image /Width 1 /Height 1";

/// What can be too large in the lists of a page: what it is, the lists, the content that uses it,
/// and the object itself, which has number 7.
fn large_parts() -> Vec<(&'static str, &'static str, &'static str, String)> {
    vec![
        (
            "a drawing",
            "/Resources << /XObject << /Big 7 0 R >> >>",
            "/Big Do",
            heavy(FORM),
        ),
        (
            "a drawing named like an attached file",
            "/Resources << /XObject << /EF 7 0 R >> >>",
            "/EF Do",
            heavy(FORM),
        ),
        (
            "a drawing that says it is in another file",
            "/Resources << /XObject << /Big 7 0 R >> >>",
            "/Big Do",
            heavy(&format!("{FORM} /F (other.pdf)")),
        ),
        (
            "a font that calls itself a picture",
            "/Resources << /Font << /XObject << /Type /Font /Subtype /TrueType \
             /BaseFont /Big /FontDescriptor << /Type /FontDescriptor /FontName /Big \
             /Flags 4 /FontFile2 7 0 R >> >> >> >>",
            "BT /XObject 9 Tf 40 100 Td (a) Tj ET",
            heavy(DOT),
        ),
        (
            "the table of a font",
            "/Resources << /Font << /F2 << /Type /Font /Subtype /Type1 /BaseFont /Courier \
             /ToUnicode 7 0 R >> >> >>",
            "BT /F2 9 Tf 40 100 Td (a) Tj ET",
            heavy(DOT),
        ),
    ]
}

fn is_too_large(came: Result<Redacted, RedactError>, what: &str) {
    assert_eq!(came.err(), Some(RedactError::TooLarge), "{what}");
}

/// What is too large to be read is not taken for empty, on whatever page it is and whatever it
/// says that it is.
#[test]
fn a_file_with_something_too_large_is_refused() {
    let mut cases = vec![
        ("contents", "/Contents 7 0 R".to_string(), vec![heavy("")]),
        (
            "the look of a comment",
            "/Annots [<< /Type /Annot /Subtype /Stamp /Rect [9 9 50 50] \
             /AP << /N << /On 7 0 R >> >> >>]"
                .into(),
            vec![heavy(DOT)],
        ),
    ];
    for (what, lists, used, large) in large_parts() {
        let page = format!("/Contents 8 0 R {lists}");
        cases.push((what, page, vec![large, stream("", used)]));
    }
    for (what, page, more) in cases {
        let base = beside(&[page], &more);
        is_too_large(try_redact(&base, &[letters(0, 6, 91.0)]), what);
        // The person cannot get past it by making the page a picture either.
        let options = RedactOptions {
            pictures: [0, 1].into(),
            ..RedactOptions::default()
        };
        is_too_large(with(&base, &[letters(0, 6, 91.0)], &options), what);
    }
}

/// The size of the largest stream in the file, unpacked. The reader does not unpack one that says it
/// is in another file, so this does it with the bytes that are here. It fails for what it cannot
/// unpack, and passes over nothing.
fn largest_part(bytes: &[u8]) -> usize {
    let mut most = 0;
    for object in open(bytes).raw_pdf().objects() {
        let Object::Stream(part) = object else {
            continue;
        };
        let mut data = part.raw_data().into_owned();
        for filter in part.filters() {
            data = match filter {
                Filter::AsciiHexDecode => {
                    let digits = data.iter().filter_map(|&b| char::from(b).to_digit(16));
                    let digits: Vec<u8> = digits.map(|digit| digit as u8).collect();
                    let byte = |two: &[u8]| two[0] * 16 + two.get(1).unwrap_or(&0);
                    digits.chunks(2).map(byte).collect()
                }
                Filter::FlateDecode => miniz_oxide::inflate::decompress_to_vec_zlib(&data).unwrap(),
                _ => panic!("a stream that is packed in another way"),
            };
        }
        most = most.max(data.len());
    }
    most
}

/// The same parts are no reason to refuse a file where no page uses them. Black-out never works on
/// the file itself: it first writes a copy with only what the pages use, and everything that it
/// reads and that is in the new file comes from there. So what is not read is not kept either, and
/// nobody believes that something is gone that is still in the file.
#[test]
fn what_no_page_uses_is_left_out_and_not_refused() {
    const MOST: usize = 1 << 20;
    for (what, lists, _, large) in large_parts() {
        for (page, more) in [
            (lists.to_string(), vec![large.clone()]),
            (
                format!("/Contents 8 0 R {lists}"),
                vec![large, stream("", "0 0 9 9 re f")],
            ),
        ] {
            let base = beside(&[page], &more);
            assert!(largest_part(&base) > MOST, "{what}: it is there before");
            let new = try_redact(&base, &[letters(0, 6, 91.0)]);
            let new = new.unwrap_or_else(|error| panic!("{what}: {error:?}"));
            assert_eq!(new.counts.letters, 6, "{what}");
            assert!(!has(&new.bytes, "SECRET"), "{what}");
            let left = largest_part(&new.bytes);
            assert!(left < MOST, "{what}: it is still there, {left}");
        }
    }
}

/// Black-out does not read them, or has other rules for them.
#[test]
fn attached_files_and_pictures_may_unpack_to_much() {
    let attached = "/Annots [<< /Type /Annot /Subtype /FileAttachment /Rect [10 10 30 30] \
                    /FS << /Type /Filespec /F (name.txt) /EF << /F 7 0 R >> >> >>]";
    let white = "/Type /XObject /Subtype /Image /Width 2048 /Height 1024 /BitsPerComponent 8 \
                 /ColorSpace /DeviceGray";
    for (other, large) in [
        (attached, heavy("/Type /EmbeddedFile")),
        (
            "/Contents 8 0 R /Resources << /XObject << /White 7 0 R >> >>",
            heavy(white),
        ),
    ] {
        let paint = stream("", "q 90 0 0 90 9 9 cm /White Do Q");
        let base = beside(&[other.into()], &[large, paint]);
        let new = redact(&base, &[letters(0, 6, 91.0)]);
        assert_eq!(new.counts.letters, 6);
        assert!(!has(&new.bytes, "SECRET"));
    }
}

/// Many programs write the table that says where each letter is in the font in its full size. It is
/// nearly all zeros, and packs like an attack.
#[test]
fn a_font_with_a_full_letter_table_is_no_reason_to_refuse() {
    let mut table = vec![0u8; 131_072];
    for (glyph, letter) in (0x20..0x7f_usize).chain(0x621..0x64b).enumerate() {
        table[letter * 2 + 1] = glyph as u8 + 1;
    }
    let try_with = |table: &[u8]| {
        let small = ascii85(&miniz_oxide::deflate::compress_to_vec_zlib(table, 9));
        let most = Limits::standalone().max_stream_expansion_ratio;
        assert!(small.len() * most < table.len(), "{}", small.len());
        let page = "/Contents 10 0 R /Resources << /Font << /F2 7 0 R >> >>";
        let more = [
            "<< /Type /Font /Subtype /Type0 /BaseFont /Mixed /Encoding /Identity-H \
             /DescendantFonts [8 0 R] >>"
                .into(),
            "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Mixed /CIDToGIDMap 9 0 R \
             /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> >>"
                .into(),
            stream("/Filter [/ASCII85Decode /FlateDecode]", &small),
            // A font that no page uses would not be looked at.
            stream("", "BT /F2 12 Tf 40 100 Td <0041> Tj ET"),
        ];
        try_redact(&beside(&[page.into()], &more), &[letters(0, 6, 91.0)])
    };
    let new = try_with(&table).unwrap();
    assert_eq!(new.counts.letters, 6);
    assert!(!has(&new.bytes, "SECRET"));
    // No font needs more than that.
    table.push(0);
    is_too_large(try_with(&table), "one byte more");
}

/// The structure of a document names its pictures too, but not everything that it names is one.
#[test]
fn a_blank_scan_may_be_named_by_the_structure() {
    let white = "/Type /XObject /Subtype /Image /Width 2048 /Height 1024 /BitsPerComponent 8 \
                 /ColorSpace /DeviceGray";
    let base = |named: String| {
        pdf(&[
            "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 6 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
             /Resources << /Font << /F1 5 0 R >> /XObject << /White 8 0 R >> >> >>"
                .into(),
            stream(
                "",
                "q 90 0 0 90 9 9 cm /White Do Q BT /F1 10 Tf 40 200 Td (SECRET) Tj ET",
            ),
            FONT.into(),
            "<< /Type /StructTreeRoot /K 7 0 R >>".into(),
            "<< /Type /StructElem /S /Figure /P 6 0 R /Pg 3 0 R \
             /K << /Type /OBJR /Obj 9 0 R >> >>"
                .into(),
            heavy(white),
            named,
        ])
    };
    let new = redact(&base(heavy(white)), &[letters(0, 6, 91.0)]);
    assert_eq!(new.counts.letters, 6);
    assert!(!has(&new.bytes, "SECRET"));
    let came = try_redact(&base(heavy("/Type /Other")), &[letters(0, 6, 91.0)]);
    is_too_large(came, "not a picture");
}

fn tight(bytes: &[u8], areas: &[RedactArea], limits: Limits) -> Result<Redacted, RedactError> {
    let edit = EditSession::open(bytes.to_vec(), limits).unwrap();
    edit.redact(areas, &RedactOptions::default(), None)
}

#[test]
fn pages_that_share_a_large_part_have_a_limit_together() {
    let limits = Limits {
        max_stream_bytes: 600_000,
        max_total_decompressed_bytes: 1_200_000,
        ..Limits::standalone()
    };
    // It is not packed, so nothing is wrong with the part itself.
    let part: String = (0..60).map(|i| format!("{i:>990} 0 m n\n")).collect();
    let run = |pages: usize, times: usize| {
        let at = 6 + pages;
        let contents = format!("/Contents [{}]", format!("{at} 0 R ").repeat(times));
        let base = beside(&vec![contents; pages], &[stream("", &part)]);
        tight(&base, &[letters(0, 6, 91.0)], limits)
    };
    let new = run(3, 5).unwrap();
    assert!(!has(&new.bytes, "SECRET"));
    assert_eq!(run(40, 5).unwrap_err(), RedactError::TooLarge, "together");
    assert_eq!(run(1, 20).unwrap_err(), RedactError::TooLarge, "one page");
}

/// Two bytes in the file take many more when they are read as a value.
#[test]
fn a_page_with_too_many_values_or_letters_is_refused() {
    let limits = Limits {
        max_ops_per_page: 1_000,
        ..Limits::standalone()
    };
    let run = |values: usize, letters_on_it: usize| {
        let content = format!(
            "BT /F1 1 Tf [{}] TJ ({}) Tj ET",
            "0 ".repeat(values),
            "a".repeat(letters_on_it)
        );
        let other = "/Contents 7 0 R /Resources << /Font << /F1 5 0 R >> >>";
        let base = beside(&[other.into()], &[stream("", &content)]);
        tight(&base, &[letters(0, 6, 91.0)], limits)
    };
    assert!(run(3_000, 500).is_ok());
    assert_eq!(run(9_000, 1).unwrap_err(), RedactError::TooLarge);
    assert_eq!(run(1, 2_000).unwrap_err(), RedactError::TooLarge);
}

/// A drawing that something is taken out of is written anew for each page.
#[test]
fn copies_of_a_drawing_have_a_limit_together() {
    let limits = Limits {
        max_total_decompressed_bytes: 1_200_000,
        ..Limits::standalone()
    };
    let shapes: String = (0..3_000)
        .map(|i| format!("{} 10 1 1 re f\n", i % 300))
        .collect();
    let form = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 400 300] \
         /Resources << /Font << /F1 5 0 R >> >>",
        &format!("{shapes}BT /F1 10 Tf 40 200 Td (HEADER) Tj ET"),
    );
    let run = |pages: usize| {
        let at = 6 + pages;
        let other = format!(
            "/Contents {} 0 R /Resources << /XObject << /Top {at} 0 R >> >>",
            at + 1
        );
        let more = [form.clone(), stream("", "/Top Do")];
        let base = beside(&vec![other; pages], &more);
        let areas: Vec<RedactArea> = (0..=pages)
            .map(|page| RedactArea {
                page,
                ..letters(0, 6, 91.0)
            })
            .collect();
        tight(&base, &areas, limits)
    };
    let new = run(3).unwrap();
    assert_eq!(new.counts.letters, 24);
    assert!(!has(&new.bytes, "HEADER"));
    match run(40).unwrap_err() {
        RedactError::Unreadable(pages) => assert!(pages.len() > 1 && !pages.contains(&1)),
        other => panic!("{other}"),
    }
}

#[test]
fn sanitize_rewrites_the_file_and_respects_independent_choices() {
    use wathaeq_core::security::HiddenInformation;
    let mut source = pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /Metadata 6 0 R /OpenAction 7 0 R /Names << /EmbeddedFiles << /Names [(report) 8 0 R] >> >> /AcroForm << /Fields [12 0 R] >> /Outlines 13 0 R /MarkInfo << /Marked true >> /StructTreeRoot 15 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> /Annots [10 0 R 11 0 R 12 0 R 16 0 R] /PieceInfo << /App << /Private (PRIVATE_MARK) >> >> >>".into(),
        stream("", "BT /F1 10 Tf 40 200 Td (VISIBLE_MARK) Tj ET"),
        FONT.into(),
        stream("/Type /Metadata /Subtype /XML","<author>XMP_MARK</author>"),
        "<< /S /JavaScript /JS (SCRIPT_MARK) >>".into(),
        "<< /Type /Filespec /F (report.txt) /EF << /F 9 0 R >> >>".into(),
        stream("/Type /EmbeddedFile","ATTACHED_MARK"),
        "<< /Subtype /Text /Rect [5 5 25 25] /Contents (COMMENT_MARK) /Popup 11 0 R >>".into(),
        "<< /Subtype /Popup /Rect [5 5 25 25] /Parent 10 0 R /Contents (POPUP_MARK) >>".into(),
        "<< /Subtype /Widget /FT /Tx /T (Name) /V (FIELD_MARK) /Rect [30 30 90 60] /AA << /K 7 0 R >> >>".into(),
        "<< /Type /Outlines /First 14 0 R /Last 14 0 R /Count 1 >>".into(),
        "<< /Title (BOOKMARK_MARK) /Parent 13 0 R /Dest [3 0 R /Fit] >>".into(),
        "<< /Type /StructTreeRoot /K [] /Alt (STRUCT_MARK) >>".into(),
        "<< /Subtype /FileAttachment /FS 8 0 R /Rect [1 1 5 5] >>".into(),
        "(ORPHAN_MARK)".into(),
        "<< /Author (OLDER_MARK) >>".into(),
    ]);
    let prev = String::from_utf8_lossy(&source)
        .split_once("startxref\n")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap()
        .to_owned();
    append(
        &mut source,
        18,
        &["<< /Author (AUTHOR_MARK) >>"],
        &format!("/Info 18 0 R /Prev {prev}"),
    );
    let edit = EditSession::open(source.clone(), Limits::standalone()).unwrap();
    let all = edit.hidden_information().unwrap();
    assert_eq!(
        all,
        HiddenInformation {
            metadata: true,
            comments: true,
            files: true,
            forms: true,
            layers: false,
            bookmarks: true,
            structure: true
        }
    );
    let untouched = edit.sanitized(HiddenInformation::default(), false).unwrap();
    let expanded = inside(&untouched);
    assert!(find(&expanded, "AUTHOR_MARK") && find(&expanded, "COMMENT_MARK"));
    assert!(!find(&expanded, "ORPHAN_MARK") && !find(&expanded, "OLDER_MARK"));
    let only_comments = edit
        .sanitized(
            HiddenInformation {
                comments: true,
                ..Default::default()
            },
            false,
        )
        .unwrap();
    let kept = inside(&only_comments);
    assert!(!find(&kept, "COMMENT_MARK") && !find(&kept, "POPUP_MARK"));
    for marker in ["AUTHOR_MARK", "ATTACHED_MARK", "FIELD_MARK", "SCRIPT_MARK"] {
        assert!(find(&kept, marker), "{marker}");
    }
    let clean = edit.sanitized(all, false).unwrap();
    let expanded = inside(&clean);
    for marker in [
        "AUTHOR_MARK",
        "XMP_MARK",
        "PRIVATE_MARK",
        "SCRIPT_MARK",
        "ATTACHED_MARK",
        "COMMENT_MARK",
        "POPUP_MARK",
        "FIELD_MARK",
        "BOOKMARK_MARK",
        "STRUCT_MARK",
        "OLDER_MARK",
        "ORPHAN_MARK",
    ] {
        assert!(find(&source, marker));
        assert!(
            !find(&clean, marker) && !find(&expanded, marker),
            "{marker}"
        );
    }
    assert!(find(&expanded, "VISIBLE_MARK"));
    assert_eq!(clean.windows(9).filter(|w| *w == b"startxref").count(), 1);
    assert!(!find(&clean, "/Prev"));
    assert!(!edit.is_dirty());
}

#[test]
fn sanitize_hidden_layer_removes_the_drawing_from_decoded_streams() {
    let content = "BT /F1 10 Tf 40 200 Td (VISIBLE) Tj ET /OC /L1 BDC BT /F1 10 Tf 40 50 Td (LAYER_MARK) Tj ET EMC";
    let source = layered(
        "/OFF [6 0 R]",
        content,
        "/Properties << /L1 6 0 R >>",
        "",
        &[],
    );
    let edit = EditSession::open(source, Limits::standalone()).unwrap();
    let found = edit.hidden_information().unwrap();
    assert!(found.layers);
    let clean = edit.sanitized(found, false).unwrap();
    assert!(!find(&clean, "LAYER_MARK") && !has(&clean, "LAYER_MARK"));
    assert!(has(&clean, "VISIBLE"));
    let plain = EditSession::open(one_page("", "", "", &[]), Limits::standalone()).unwrap();
    assert_eq!(plain.hidden_information().unwrap(), Default::default());
}
