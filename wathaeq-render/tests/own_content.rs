// SPDX-License-Identifier: MPL-2.0
//! Pages look the same in a new file that has only what they use.
use std::fmt::Write as _;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use wathaeq_core::{
    extract_pages, extract_pages_checked, impose_for_print, merge_sources, Document, EditSession,
    Limits, MergeInput, PrintOptions, SaveMode, SaveOptions,
};
use wathaeq_render::{render_checked, RenderOptions};

/// Everything that a page can name in a list, directly and through something else in it.
const CONTENT: &str = "/OC /L1 BDC EMC /DeviceRGB cs 1 0 0 sc 10 10 30 30 re f\n\
    /Own cs 0.5 sc 50 10 30 30 re f\n\
    /Pattern cs /Tiles scn 90 10 60 30 re f\n\
    /Pattern cs /Blend scn 10 50 60 30 re f\n\
    q /Half gs 0 0 1 rg 80 50 30 30 re f Q\n\
    q /Mask gs 0 0.5 0 rg 120 50 60 30 re f Q\n\
    q 10 90 60 30 re W n /Fade sh Q\n\
    q 40 0 0 40 80 90 cm /Photo Do Q\n\
    q 1 0 0 1 130 90 cm /Outer Do Q\n\
    BT /Text 14 Tf 10 170 Td (Shared) Tj /Drawn 14 Tf (aa) Tj ET\n\
    q 20 0 0 20 100 150 cm BI /W 2 /H 1 /BPC 8 /CS /Inline ID \x01\x7f EI Q\n\
    q /WithFont gs BT 130 150 Td (Set) Tj ET Q";

fn stream(entries: &str, data: &str) -> String {
    format!(
        "<< {entries} /Length {} >>\nstream\n{data}\nendstream",
        data.len()
    )
}

fn book(inherited: bool) -> Vec<u8> {
    let (tree, page) = if inherited {
        ("/Resources 7 0 R", "")
    } else {
        ("", "/Resources 7 0 R")
    };
    let page = |content: usize, more: &str| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents {content} 0 R \
             {page} {more} >>"
        )
    };
    let form = "/Type /XObject /Subtype /Form /BBox [0 0 200 200]";
    let picture = "/Type /XObject /Subtype /Image /Width 2 /Height 2 /BitsPerComponent 8";
    let ramp = "/FunctionType 2 /Domain [0 1] /N 1";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        format!("<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 {tree} >>"),
        page(4, "/Annots [20 0 R]"),
        stream("", CONTENT),
        page(6, ""),
        stream("", "BT /Text 20 Tf 10 100 Td (Second) Tj ET /Other Do"),
        "<< /ColorSpace << /Own 8 0 R /Unused 9 0 R /Soft 25 0 R /Inline 26 0 R >> \
         /Pattern << /Tiles 10 0 R /Blend 11 0 R >> \
         /ExtGState << /Half << /ca 0.5 >> /Mask 12 0 R /WithFont << /Font [16 0 R 14] >> >> \
         /Shading << /Fade 13 0 R >> \
         /XObject << /Photo 14 0 R /Outer 15 0 R /Inner 17 0 R /Other 18 0 R /Dot 19 0 R \
         /Letter 27 0 R >> \
         /Font << /Text 16 0 R /Drawn 22 0 R >> \
         /Properties << /L1 << /Kind /Plain >> >> >>"
            .into(),
        format!("[/Separation /Spot /DeviceRGB << {ramp} /C0 [1 1 1] /C1 [0.8 0.2 0.6] >>]"),
        format!("[/Separation /None /DeviceRGB << {ramp} /C0 [1 1 1] /C1 [0 0 0] >>]"),
        stream(
            "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 10 10] \
             /XStep 10 /YStep 10 /Resources << >>",
            "0.2 0.6 0.9 rg 0 0 5 5 re f",
        ),
        "<< /Type /Pattern /PatternType 2 /Shading 13 0 R >>".into(),
        "<< /Type /ExtGState /SMask << /Type /Mask /S /Luminosity /G 21 0 R >> >>".into(),
        format!(
            "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [10 0 70 0] /Extend [true true] \
             /Function << {ramp} /C0 [1 1 0] /C1 [0 0 1] >> >>"
        ),
        stream(&format!("{picture} /ColorSpace /Own"), "\x01\x50\x7f\x20"),
        stream(form, "/Inner Do q 20 0 0 20 0 30 cm /Dot Do Q"),
        // Not Helvetica: that is what text gets when its font is not in the list.
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into(),
        stream(form, "/Own cs 1 sc 0 0 20 20 re f"),
        stream(&format!("{picture} /ColorSpace /DeviceGray"), "abcd"),
        stream(
            &format!("{picture} /ColorSpace /DeviceGray"),
            "\x01\x50\x7f\x20",
        ),
        "<< /Type /Annot /Subtype /Stamp /Rect [150 150 190 190] /F 4 /P 3 0 R \
         /AP << /N 23 0 R >> >>"
            .into(),
        stream(
            &format!("{form} /Group << /S /Transparency /CS /DeviceGray >>"),
            "/Soft cs 0.4 sc 120 50 30 30 re f",
        ),
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] /FirstChar 97 /LastChar 97 \
         /Widths [1000] /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs << /a 24 0 R >> \
         /Encoding << /Type /Encoding /Differences [97 /a] >> >>"
            .into(),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 40 40] /Resources 7 0 R",
            "/Own cs 0.7 sc 0 0 40 40 re f",
        ),
        stream("", "1000 0 d0 q 800 0 0 800 0 0 cm /Letter Do Q"),
        format!("[/Separation /Mask /DeviceRGB << {ramp} /C0 [1 1 1] /C1 [0 0.9 0] >>]"),
        format!("[/Separation /Small /DeviceRGB << {ramp} /C0 [1 1 0] /C1 [0 0.9 0.9] >>]"),
        stream(
            &format!("{picture} /ColorSpace /DeviceGray"),
            "\x20\x60\x10\x70",
        ),
    ];
    file(&objects)
}

fn file(objects: &[String]) -> Vec<u8> {
    let mut out = String::from("%PDF-1.7\n");
    let mut table = String::from("0000000000 65535 f \n");
    for (i, object) in objects.iter().enumerate() {
        writeln!(table, "{:010} 00000 n ", out.len()).unwrap();
        write!(out, "{} 0 obj\n{object}\nendobj\n", i + 1).unwrap();
    }
    let (count, start) = (objects.len() + 1, out.len());
    write!(
        out,
        "xref\n0 {count}\n{table}trailer\n<< /Size {count} /Root 1 0 R >>\n\
         startxref\n{start}\n%%EOF\n"
    )
    .unwrap();
    out.into_bytes()
}

fn open(bytes: &[u8]) -> Document {
    Document::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

fn drawn(bytes: &[u8], page: usize) -> Vec<u8> {
    let go = AtomicBool::new(false);
    let picture = render_checked(&open(bytes), page, 2.0, RenderOptions::default(), &go).unwrap();
    assert!(!picture.partial);
    picture.rgba.to_vec()
}

#[test]
fn pages_look_the_same_with_only_what_they_use() {
    for inherited in [false, true] {
        let old = book(inherited);
        let (first, second) = (drawn(&old, 0), drawn(&old, 1));
        assert_ne!(first, second);
        let doc = open(&old);
        for (page, look) in [(0, &first), (1, &second)] {
            let new = extract_pages_checked(&doc, &[page]).unwrap();
            assert!(!new.unclear);
            assert!(drawn(&new.bytes, 0) == *look, "extracted {page}");

            let mut edit = EditSession::open(old.clone(), Limits::standalone()).unwrap();
            edit.delete_pages(&[1 - page]).unwrap();
            let mut added = EditSession::open(book(false), Limits::standalone()).unwrap();
            added
                .insert_from_document(1, Arc::new(open(&old)), Some(&[page]))
                .unwrap();
            for mode in [SaveMode::Compact, SaveMode::Incremental] {
                let options = SaveOptions {
                    mode,
                    ..Default::default()
                };
                let new = edit.save_bytes_with_options(options).unwrap();
                assert!(drawn(&new, 0) == *look, "{mode:?} without {page}");
                let new = added.save_bytes_with_options(options).unwrap();
                assert!(drawn(&new, 1) == *look, "{mode:?} inserted {page}");
            }
        }
        // Every kind of thing in the list really is drawn.
        let words = String::from_utf8(old.clone()).unwrap();
        for text in ["(Shared)", "(Set)"] {
            assert_eq!(words.matches(text).count(), 1);
            let empty = format!("({})", " ".repeat(text.len() - 2));
            let empty = words.replace(text, &empty);
            assert!(drawn(empty.as_bytes(), 0) != first, "{text}");
        }
        for name in [
            "/Own",
            "/Soft",
            "/Inline",
            "/Tiles",
            "/Blend",
            "/Half",
            "/Mask",
            "/WithFont",
            "/Fade",
            "/Photo",
            "/Inner",
            "/Dot",
            "/Letter",
            "/Text",
            "/Drawn",
        ] {
            let mut other = String::from_utf8(old.clone()).unwrap();
            let start = other.find("<< /ColorSpace <<").unwrap();
            let end = start + other[start..].find("endobj").unwrap();
            let gone = format!("/{} ", "Z".repeat(name.len() - 1));
            let list = other[start..end].replace(&format!("{name} "), &gone);
            other.replace_range(start..end, &list);
            assert!(drawn(other.as_bytes(), 0) != first, "{name}");
        }
    }
}

/// Two pages, each with a red part on a layer that is off and a blue one on a layer that is on.
fn layered(settings: &str) -> Vec<u8> {
    let page = |content: usize| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents {content} 0 R \
             /Resources << /Properties << /Hidden 7 0 R /Shown 8 0 R >> >> >>"
        )
    };
    let content = "/OC /Hidden BDC 1 0 0 rg 20 20 60 60 re f EMC\n\
                   /OC /Shown BDC 0 0 1 rg 100 100 60 60 re f EMC";
    file(&[
        format!("<< /Type /Catalog /Pages 2 0 R {settings} >>"),
        "<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>".into(),
        page(4),
        stream("", content),
        page(6),
        stream("", content),
        "<< /Type /OCG /Name (Answers) >>".into(),
        "<< /Type /OCG /Name (Questions) >>".into(),
    ])
}

/// Whether anything red and anything blue is drawn.
fn colours(bytes: &[u8], page: usize) -> (bool, bool) {
    let drawn = drawn(bytes, page);
    let has = |colour: [u8; 3]| {
        drawn
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[..3] == colour)
    };
    (has([255, 0, 0]), has([0, 0, 255]))
}

#[test]
fn layers_that_are_off_stay_off_in_new_files() {
    assert_eq!(colours(&layered(""), 0), (true, true));
    for settings in [
        "/OCProperties << /OCGs [7 0 R 8 0 R] /D << /OFF [7 0 R] \
         /Order [(All) [7 0 R 8 0 R]] >> >>",
        "/OCProperties << /OCGs [7 0 R 8 0 R] /D << /BaseState /OFF /ON [8 0 R] >> >>",
    ] {
        let old = layered(settings);
        let doc = open(&old);
        let hidden = |new: &[u8], what: &str| {
            for page in 0..open(new).page_count() {
                assert_eq!(colours(new, page), (false, true), "{what}, page {page}");
            }
        };
        hidden(&old, "the file itself");
        hidden(&extract_pages(&doc, &[0]).unwrap(), "extracted");
        hidden(
            &impose_for_print(&doc, Some(&[0]), PrintOptions::default()).unwrap(),
            "on a sheet",
        );
        let input = || MergeInput::Pdf {
            doc: &doc,
            pages: Some(&[1]),
            bookmark_title: String::new(),
        };
        let merged = merge_sources(&[input(), input()], Limits::standalone()).unwrap();
        hidden(&merged, "merged");

        let plain = extract_pages(&open(&book(false)), &[1]).unwrap();
        for mode in [SaveMode::Compact, SaveMode::Incremental] {
            let options = SaveOptions {
                mode,
                ..Default::default()
            };
            // Into a file that has layers, and into one that has none.
            let mut edit = EditSession::open(old.clone(), Limits::standalone()).unwrap();
            edit.insert_from_document(1, Arc::new(open(&old)), Some(&[0]))
                .unwrap();
            let new = edit.save_bytes_with_options(options).unwrap();
            assert_eq!(open(&new).page_count(), 3);
            hidden(&new, "inserted");
            let mut edit = EditSession::open(plain.clone(), Limits::standalone()).unwrap();
            edit.replace_pages(&[0], Arc::new(open(&old)), &[0])
                .unwrap();
            hidden(&edit.save_bytes_with_options(options).unwrap(), "replaced");
        }
    }
}
