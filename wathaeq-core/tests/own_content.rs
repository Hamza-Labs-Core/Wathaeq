// SPDX-License-Identifier: MPL-2.0
//! New files hold only what belongs to their own pages, also when the pages of the old file share
//! one list of pictures, fonts and drawings.
use std::fmt::Write as _;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use wathaeq_core::{
    apply_bates_batch, extract_pages, extract_pages_checked, impose_for_print, merge_sources,
    split_document, split_every_n, strip_wathaeq_overlays, BatesConfig, Document, EditSession,
    Limits, MergeInput, OverlayLayer, PageSize, PrintOptions, Rect, RedactArea, RedactOptions,
    SaveMode, SaveOptions, SplitBy, WatermarkConfig, WatermarkContent,
};

/// What only the second page draws. Every picture here has 16 bytes.
const SECOND: &str = "SECRET-OF-PAGE-2";
/// What the first page draws: itself, in a drawing without a list, and in one with the list of
/// all pages.
const FIRST: [&str; 3] = ["PICTURE-1-ITSELF", "PICTURE-1-INSIDE", "PICTURE-1-LISTED"];

const LIST: &str = "<< /Font << /F1 8 0 R /F2 14 0 R >> /XObject << /Im1 9 0 R /Im2 10 0 R \
                    /Fm1 11 0 R /Fm2 12 0 R /Im3 13 0 R /Im4 15 0 R >> >>";

fn stream(entries: &str, data: &str) -> String {
    format!(
        "<< {entries} /Length {} >>\nstream\n{data}\nendstream",
        data.len()
    )
}

fn picture(data: &str) -> String {
    stream(
        "/Type /XObject /Subtype /Image /Width 4 /Height 4 /ColorSpace /DeviceGray \
         /BitsPerComponent 8",
        data,
    )
}

/// Two pages. `catalog`, `first` and `second` are more entries, `extra` more content of the
/// first page and `more` more objects, from number 16.
struct Book {
    inherited: bool,
    catalog: &'static str,
    first: &'static str,
    second: &'static str,
    extra: &'static str,
    more: Vec<String>,
}

impl Book {
    fn new(inherited: bool) -> Self {
        Self {
            inherited,
            catalog: "",
            first: "",
            second: "",
            extra: "",
            more: Vec::new(),
        }
    }

    fn file(&self) -> Vec<u8> {
        let (tree, page) = if self.inherited {
            ("/Resources 7 0 R", "")
        } else {
            ("", "/Resources 7 0 R")
        };
        let form = "/Type /XObject /Subtype /Form /BBox [0 0 1 1]";
        let page = |more: &str, content: usize| {
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents {content} 0 R \
                 {page} {more} >>"
            )
        };
        let mut objects = vec![
            format!("<< /Type /Catalog /Pages 2 0 R {} >>", self.catalog),
            format!("<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 {tree} >>"),
            page(self.first, 4),
            stream(
                "",
                &format!(
                    "BT /F1 12 Tf 20 180 Td (Leaf 1) Tj ET\n\
                     q 50 0 0 50 20 20 cm /Im1 Do Q\n\
                     q 50 0 0 50 90 20 cm /Fm1 Do Q\n\
                     q 50 0 0 50 20 90 cm /Fm2 Do Q\n%{}\n{}",
                    " ".repeat(9000),
                    self.extra
                ),
            ),
            page(self.second, 6),
            stream(
                "",
                "BT /F1 12 Tf 20 180 Td (Leaf 2) Tj ET\nq 50 0 0 50 20 20 cm /Im2 Do Q",
            ),
            LIST.into(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            picture(FIRST[0]),
            picture(SECOND),
            stream(form, "/Im3 Do"),
            stream(&format!("{form} /Resources 7 0 R"), "/Im4 Do"),
            picture(FIRST[1]),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into(),
            picture(FIRST[2]),
        ];
        objects.extend_from_slice(&self.more);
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
}

/// Everything in a file, also what is packed.
fn unpacked(bytes: &[u8]) -> Vec<u8> {
    let mut all = bytes.to_vec();
    let key = b"stream";
    for at in 0..bytes.len().saturating_sub(key.len()) {
        if !bytes[at..].starts_with(key) {
            continue;
        }
        let data = &bytes[at + key.len()..];
        let data = data.strip_prefix(b"\r").unwrap_or(data);
        let data = data.strip_prefix(b"\n").unwrap_or(data);
        if let Ok(data) = miniz_oxide::inflate::decompress_to_vec_zlib(data) {
            all.push(b'\n');
            all.extend(data);
        }
    }
    all
}

fn holds(bytes: &[u8], what: &str) -> bool {
    let all = unpacked(bytes);
    all.windows(what.len()).any(|w| w == what.as_bytes())
}

fn open(bytes: &[u8]) -> Document {
    Document::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

fn session(bytes: &[u8]) -> EditSession {
    EditSession::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

fn save(edit: &EditSession, mode: SaveMode) -> Vec<u8> {
    let new = edit
        .save_checked(SaveOptions {
            mode,
            ..Default::default()
        })
        .unwrap();
    assert!(!new.unclear);
    new.bytes
}

/// One empty page.
fn blank() -> EditSession {
    let mut edit = session(&Book::new(false).file());
    edit.insert_blank_pages(0, 1, PageSize::A4).unwrap();
    edit.delete_pages(&[1, 2]).unwrap();
    session(&save(&edit, SaveMode::Compact))
}

fn without_second(bytes: &[u8]) -> Vec<u8> {
    let mut edit = session(bytes);
    edit.delete_pages(&[1]).unwrap();
    save(&edit, SaveMode::Compact)
}

fn has_only_first(bytes: &[u8], what: &str) {
    assert!(!holds(bytes, SECOND), "{what}: the second page came along");
    for own in FIRST {
        assert!(holds(bytes, own), "{what}: {own} is missing");
    }
    let doc = open(bytes);
    let texts: Vec<_> = (0..doc.page_count())
        .map(|i| doc.page_text(i).unwrap().text.clone())
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("Leaf 1")),
        "{what}: {texts:?}"
    );
}

#[test]
fn a_page_leaves_the_pictures_of_the_others_behind() {
    for inherited in [false, true] {
        let old = Book::new(inherited).file();
        let doc = open(&old);
        let both = extract_pages(&doc, &[0, 1]).unwrap();
        assert!(holds(&both, SECOND) && holds(&both, "Helvetica"));

        let new = extract_pages_checked(&doc, &[0]).unwrap();
        assert!(!new.unclear);
        has_only_first(&new.bytes, "extracted");
        assert!(holds(&new.bytes, "Helvetica"), "a font of both pages");
        assert!(!holds(&new.bytes, "Courier"), "a font of no page");
        let new = extract_pages(&doc, &[1]).unwrap();
        assert!(holds(&new, SECOND) && holds(&new, "Helvetica"));
        assert!(FIRST.iter().all(|own| !holds(&new, own)));

        let lists = SplitBy::Lists(vec!["1".into(), "2".into()]);
        for by in [SplitBy::Pages(1), SplitBy::Size(1), lists] {
            let mut parts = Vec::new();
            split_document(&doc, &by, |part, bytes, _| {
                assert!(!part.unclear);
                parts.push(bytes);
                std::ops::ControlFlow::Continue(())
            })
            .unwrap();
            assert_eq!(parts.len(), 2);
            has_only_first(&parts[0], "a part");
            assert!(holds(&parts[1], SECOND));
        }
        has_only_first(
            &split_every_n(&doc, 1).unwrap()[0],
            "the first of the parts",
        );
        let merged = merge_sources(
            &[MergeInput::Pdf {
                doc: &doc,
                pages: Some(&[0]),
                bookmark_title: "One".into(),
            }],
            Limits::standalone(),
        );
        has_only_first(&merged.unwrap(), "merged");
    }
}

#[test]
fn an_inserted_page_brings_only_its_own_content() {
    for inherited in [false, true] {
        let other = Arc::new(open(&Book::new(inherited).file()));
        let mut edit = blank();
        edit.insert_from_document(1, other, Some(&[0])).unwrap();
        for mode in [SaveMode::Incremental, SaveMode::Compact] {
            let new = save(&edit, mode);
            assert_eq!(open(&new).page_count(), 2);
            has_only_first(&new, "inserted");
        }
    }
}

#[test]
fn a_compact_save_takes_deleted_pages_out() {
    for inherited in [false, true] {
        let old = Book::new(inherited).file();
        has_only_first(&without_second(&old), "deleted");
        let mut edit = session(&old);
        edit.delete_pages(&[1]).unwrap();
        let small = edit
            .smaller(false, &AtomicBool::new(false), &mut |_| {})
            .unwrap();
        assert!(!small.unclear);
        has_only_first(&small.bytes, "smaller");

        // The other way of saving keeps it, as it says. A later compact one takes it out.
        let kept = save(&edit, SaveMode::Incremental);
        assert!(holds(&kept, SECOND));
        has_only_first(&save(&session(&kept), SaveMode::Compact), "deleted before");

        let area = RedactArea {
            page: 0,
            rect: Rect {
                x: 18.0,
                y: 5.0,
                w: 60.0,
                h: 20.0,
            },
        };
        for edit in [edit, session(&kept)] {
            let new = edit
                .redact(&[area], &RedactOptions::default(), None)
                .unwrap();
            assert!(!new.unclear);
            assert!(!holds(&new.bytes, SECOND), "blacked out");
            assert!(holds(&new.bytes, FIRST[0]), "blacked out");
        }
    }
}

#[test]
fn a_page_as_a_stamp_or_on_a_sheet_brings_only_its_own_content() {
    let old = Book::new(true).file();
    let sheet = impose_for_print(&open(&old), Some(&[0]), PrintOptions::default()).unwrap();
    assert!(!holds(&sheet, SECOND));
    assert!(FIRST.iter().all(|own| holds(&sheet, own)));

    let mut edit = blank();
    edit.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
        content: WatermarkContent::PdfPage {
            bytes: old,
            page_index: 0,
        },
        ..Default::default()
    }))
    .unwrap();
    let new = save(&edit, SaveMode::Compact);
    assert!(!holds(&new, SECOND));
    assert!(FIRST.iter().all(|own| holds(&new, own)));
}

#[test]
fn nothing_is_left_out_of_a_page_that_cannot_be_read() {
    let mut book = Book::new(false);
    book.extra = "/Im1 Do (never closed";
    let old = book.file();
    let doc = open(&old);
    let new = extract_pages_checked(&doc, &[0]).unwrap();
    assert!(new.unclear);
    assert!(holds(&new.bytes, SECOND), "nobody knows what it uses");
    assert!(!extract_pages_checked(&doc, &[1]).unwrap().unclear);

    let mut edit = session(&old);
    edit.delete_pages(&[1]).unwrap();
    let new = edit
        .save_checked(SaveOptions {
            mode: SaveMode::Compact,
            ..Default::default()
        })
        .unwrap();
    assert!(new.unclear);
    assert_eq!(open(&new.bytes).page_count(), 1);
}

/// A field on each page, one that is on both, and all values a second time.
fn form(inherited: bool) -> Vec<u8> {
    let mut book = Book::new(inherited);
    book.catalog = "/AcroForm << /Fields [16 0 R 17 0 R 18 0 R] /XFA 21 0 R /CO [16 0 R 17 0 R] \
                    /DA (/F1 9 Tf) /DR 7 0 R >>";
    book.first = "/Annots [16 0 R 19 0 R]";
    book.second = "/Annots [17 0 R 20 0 R]";
    let place = "/Type /Annot /Subtype /Widget /Rect [100 100 180 120]";
    book.more = vec![
        format!("<< {place} /P 3 0 R /FT /Tx /T (one) /V (VALUE-ON-FIRST) >>"),
        format!("<< {place} /P 5 0 R /FT /Tx /T (two) /V (VALUE-ON-SECOND) >>"),
        "<< /FT /Tx /T (both) /V (VALUE-ON-BOTH) /Kids [19 0 R 20 0 R] >>".into(),
        format!("<< {place} /P 3 0 R /Parent 18 0 R >>"),
        format!("<< {place} /P 5 0 R /Parent 18 0 R >>"),
        stream("", "<xdp>VALUES-OF-THE-WHOLE-FORM</xdp>"),
    ];
    book.file()
}

#[test]
fn a_form_leaves_the_values_of_other_pages_behind() {
    for inherited in [false, true] {
        let old = form(inherited);
        let doc = open(&old);
        let both = extract_pages(&doc, &[0, 1]).unwrap();
        let all = ["VALUE-ON-FIRST", "VALUE-ON-SECOND", "VALUE-ON-BOTH"];
        assert!(all.iter().all(|value| holds(&both, value)));

        let mut edit = session(&old);
        edit.delete_pages(&[1]).unwrap();
        let kept = save(&edit, SaveMode::Incremental);
        let merged = merge_sources(
            &[MergeInput::Pdf {
                doc: &doc,
                pages: Some(&[0]),
                bookmark_title: String::new(),
            }],
            Limits::standalone(),
        );
        for (what, new) in [
            ("extracted", extract_pages(&doc, &[0]).unwrap()),
            ("deleted", save(&edit, SaveMode::Compact)),
            ("deleted before", save(&session(&kept), SaveMode::Compact)),
            ("merged", merged.unwrap()),
        ] {
            assert!(!holds(&new, SECOND), "{what}");
            assert!(!holds(&new, "VALUE-ON-SECOND"), "{what}");
            assert!(!holds(&new, "VALUES-OF-THE-WHOLE-FORM"), "{what}");
            assert!(holds(&new, "VALUE-ON-FIRST"), "{what}");
            assert!(holds(&new, "VALUE-ON-BOTH"), "{what}");
            assert!(!holds(&new, "Courier"), "{what}: a font of no field");
        }
    }
}

#[test]
fn descriptions_of_a_deleted_page_go_with_it() {
    let mut book = Book::new(false);
    book.catalog = "/StructTreeRoot 16 0 R /MarkInfo << /Marked true >>";
    book.more = vec![
        "<< /Type /StructTreeRoot /K 17 0 R >>".into(),
        "<< /S /Document /P 16 0 R /K [18 0 R 19 0 R] /ActualText (TEXT-OF-ALL-PAGES) >>".into(),
        "<< /S /Figure /P 17 0 R /Pg 3 0 R /K 0 /Alt (DESCRIBES-FIRST) >>".into(),
        "<< /S /Figure /P 17 0 R /Pg 5 0 R /K 0 /Alt (DESCRIBES-SECOND) >>".into(),
    ];
    let old = book.file();
    assert!(holds(&old, "DESCRIBES-SECOND"));
    let mut edit = session(&old);
    let all = save(&edit, SaveMode::Compact);
    for text in ["DESCRIBES-FIRST", "DESCRIBES-SECOND", "TEXT-OF-ALL-PAGES"] {
        assert!(holds(&all, text), "nothing was deleted: {text}");
    }
    edit.delete_pages(&[1]).unwrap();
    let kept = save(&edit, SaveMode::Incremental);
    let doc = open(&kept);
    let numbered = [(&doc, "kept.pdf")];
    let (mut numbered, _) =
        apply_bates_batch(&numbered, &BatesConfig::default(), Limits::standalone()).unwrap();
    for new in [
        save(&edit, SaveMode::Compact),
        save(&session(&kept), SaveMode::Compact),
        strip_wathaeq_overlays(&doc, None).unwrap(),
        numbered.remove(0),
    ] {
        has_only_first(&new, "described");
        assert!(holds(&new, "DESCRIBES-FIRST"));
        assert!(!holds(&new, "DESCRIBES-SECOND"));
        assert!(!holds(&new, "TEXT-OF-ALL-PAGES"));
    }
}
