// SPDX-License-Identifier: MPL-2.0
//! New files hold only what belongs to their own pages, also when the pages of the old file share
//! one list of pictures, fonts and drawings.
use std::fmt::Write as _;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use wathaeq_core::{
    apply_bates_batch, extract_pages, extract_pages_checked, impose_for_print,
    impose_for_print_checked, merge_sources, split_document, split_every_n, strip_wathaeq_overlays,
    strip_wathaeq_overlays_checked, BatesConfig, Document, EditSession, Limits, MergeInput,
    OverlayLayer, PageSize, PrintOptions, Rect, RedactArea, RedactOptions, SaveMode, SaveOptions,
    SplitBy, WatermarkConfig, WatermarkContent,
};

/// What only the second page draws. Every picture here has 16 bytes.
const SECOND: &str = "SECRET-OF-PAGE-2";
/// What the first page draws: itself, in a drawing without a list, and in one with the list of
/// all pages.
const FIRST: [&str; 3] = ["PICTURE-1-ITSELF", "PICTURE-1-INSIDE", "PICTURE-1-LISTED"];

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

/// Two pages. `catalog`, `first` and `second` are more entries, `fonts`, `pictures` and `tables` more
/// of the list of all pages, `extra` more content of the first page and `more` more objects, from
/// number 16.
struct Book {
    inherited: bool,
    /// The second page is still in the file, but not among its pages.
    deleted: bool,
    fonts: &'static str,
    pictures: &'static str,
    tables: &'static str,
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
            deleted: false,
            fonts: "",
            pictures: "",
            tables: "",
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
            if self.deleted {
                format!("<< /Type /Pages /Kids [3 0 R] /Count 1 {tree} >>")
            } else {
                format!("<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 {tree} >>")
            },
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
            format!(
                "<< /Font << /F1 8 0 R /F2 14 0 R {} >> /XObject << /Im1 9 0 R /Im2 10 0 R \
                 /Fm1 11 0 R /Fm2 12 0 R /Im3 13 0 R /Im4 15 0 R {} >> {} >>",
                self.fonts, self.pictures, self.tables
            ),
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

/// New files with the first page and without the second one, made in every way.
fn every_way(old: &[u8]) -> Vec<(&'static str, Vec<u8>)> {
    let doc = Arc::new(open(old));
    let mut out = vec![("extracted", extract_pages(&doc, &[0]).unwrap())];
    for by in [SplitBy::Pages(1), SplitBy::Size(1), SplitBy::Bookmarks] {
        let mut parts = Vec::new();
        split_document(&doc, &by, |_, bytes, _| {
            parts.push(bytes);
            std::ops::ControlFlow::Continue(())
        })
        .unwrap();
        // Not every file has bookmarks.
        if parts.len() == 2 {
            out.push(("a part", parts.remove(0)));
        }
    }
    let input = MergeInput::Pdf {
        doc: &doc,
        pages: Some(&[0]),
        bookmark_title: String::new(),
    };
    let merged = merge_sources(&[input], Limits::standalone()).unwrap();
    out.push(("merged", merged));
    let mut edit = blank();
    edit.insert_from_document(1, doc.clone(), Some(&[0]))
        .unwrap();
    out.push(("inserted", save(&edit, SaveMode::Compact)));
    out.push(("inserted at the end", save(&edit, SaveMode::Incremental)));
    let mut edit = session(old);
    edit.delete_pages(&[1]).unwrap();
    out.push(("deleted", save(&edit, SaveMode::Compact)));
    let kept = session(&save(&edit, SaveMode::Incremental));
    out.push(("deleted before", save(&kept, SaveMode::Compact)));
    out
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
    let sheet =
        |page| impose_for_print_checked(&doc, Some(&[page]), PrintOptions::default()).unwrap();
    assert!(sheet(0).unclear && !sheet(1).unclear);
    let stripped = strip_wathaeq_overlays_checked(&doc, None, false);
    assert!(stripped.unwrap().unclear);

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

#[test]
fn bates_reports_incomplete_reads_for_each_file() {
    let mut book = Book::new(false);
    let clear = open(&book.file());
    book.extra = "/Im1 Do (never closed";
    let broken = open(&book.file());
    let docs = [(&broken, "broken.pdf"), (&clear, "clear.pdf")];
    let (outputs, log) =
        apply_bates_batch(&docs, &BatesConfig::default(), Limits::standalone()).unwrap();

    assert_eq!(outputs.len(), 2);
    assert_eq!(log.entries[0].document, "broken.pdf");
    assert!(log.entries[0].unclear);
    assert!(!log.entries[1].unclear);
}

/// Fields of one page and of both, a group of buttons, and all values a second time.
fn form(inherited: bool) -> Book {
    let mut book = Book::new(inherited);
    book.catalog = "/AcroForm << /Fields [16 0 R 17 0 R 18 0 R 24 0 R] /XFA 21 0 R \
                    /CO [16 0 R 17 0 R 23 0 R] /DA (/F1 9 Tf) /DR 7 0 R >>";
    book.first = "/Annots [16 0 R 19 0 R 25 0 R]";
    book.second = "/Annots [22 0 R 20 0 R 26 0 R]";
    let place = "/Type /Annot /Subtype /Widget /Rect [100 100 180 120]";
    book.more = vec![
        format!("<< {place} /P 3 0 R /FT /Tx /T (one) /V (VALUE-ON-FIRST) >>"),
        "<< /FT /Tx /T (two) /V (VALUE-ON-SECOND) /Kids [22 0 R] >>".into(),
        "<< /FT /Tx /T (both) /V (VALUE-ON-BOTH) /Kids [19 0 R 20 0 R] >>".into(),
        format!("<< {place} /P 3 0 R /Parent 18 0 R >>"),
        format!("<< {place} /P 5 0 R /Parent 18 0 R >>"),
        stream("", "<xdp>VALUES-OF-THE-WHOLE-FORM</xdp>"),
        format!("<< {place} /P 5 0 R /Parent 17 0 R >>"),
        // Only the order of calculations names it.
        "<< /FT /Tx /T (none) /V (VALUE-OF-NO-PAGE) >>".into(),
        "<< /FT /Btn /Ff 32768 /T (group) /V /CHOICE-ON-FIRST /Kids [25 0 R 26 0 R] >>".into(),
        format!(
            "<< {place} /P 3 0 R /Parent 24 0 R /AS /CHOICE-ON-FIRST \
             /AP << /N << /CHOICE-ON-FIRST 11 0 R /Off 11 0 R >> >> >>"
        ),
        format!(
            "<< {place} /P 5 0 R /Parent 24 0 R /AS /Off \
             /AP << /N << /CHOICE-ON-SECOND 11 0 R /Off 11 0 R >> >> >>"
        ),
    ];
    book
}

fn has_only_first_values(new: &[u8], what: &str) {
    for other in [
        SECOND,
        "VALUE-ON-SECOND",
        "VALUES-OF-THE-WHOLE-FORM",
        "VALUE-OF-NO-PAGE",
        "CHOICE-ON-SECOND",
        "Courier",
    ] {
        assert!(!holds(new, other), "{what}: {other}");
    }
    for own in ["VALUE-ON-FIRST", "VALUE-ON-BOTH", "CHOICE-ON-FIRST"] {
        assert!(holds(new, own), "{what}: {own} is missing");
    }
}

#[test]
fn a_form_leaves_the_values_of_other_pages_behind() {
    for inherited in [false, true] {
        let mut book = form(inherited);
        let old = book.file();
        let both = extract_pages(&open(&old), &[0, 1]).unwrap();
        for value in ["VALUE-ON-SECOND", "CHOICE-ON-SECOND"] {
            assert!(holds(&both, value), "{value}");
        }
        for (what, new) in every_way(&old) {
            has_only_first_values(&new, what);
        }
        // Earlier versions left the second copy of the values when they deleted a page.
        book.deleted = true;
        let old = book.file();
        let new = save(&session(&old), SaveMode::Compact);
        has_only_first_values(&new, "deleted by an earlier version");
        let doc = open(&old);
        let new = strip_wathaeq_overlays(&doc, None).unwrap();
        has_only_first_values(&new, "without overlays");
        let numbers = BatesConfig::default();
        let new = apply_bates_batch(&[(&doc, "a.pdf")], &numbers, Limits::standalone());
        has_only_first_values(&new.unwrap().0[0], "numbered");
    }
}

#[test]
fn a_page_that_was_only_replaced_does_not_count_as_deleted() {
    let button = "/Type /Annot /Subtype /Widget /Rect [100 100 180 120]";
    let place = format!("{button} /FT /Tx /T (one)");
    // The old page is still in the file, with the same field or with the one before it.
    for second in ["/Annots [16 0 R 22 0 R]", "/Annots [19 0 R 22 0 R]"] {
        let mut book = Book::new(false);
        book.deleted = true;
        book.catalog = "/AcroForm << /Fields [16 0 R 17 0 R 20 0 R] /XFA 18 0 R >> \
                        /PieceInfo << /App << /Private (NOTES) >> >>";
        book.first = "/Annots [16 0 R 21 0 R]";
        book.second = second;
        book.more = vec![
            format!("<< {place} /P 3 0 R /V (VALUE-ON-FIRST) >>"),
            "<< /FT /Tx /T (hidden) /V (VALUE-WITHOUT-PLACE) >>".into(),
            stream("", "<xdp>VALUES-OF-THE-WHOLE-FORM</xdp>"),
            format!("<< {place} /P 5 0 R /V (VALUE-BEFORE) >>"),
            "<< /FT /Btn /Ff 32768 /T (group) /V /CHOICE-ON-FIRST /Kids [21 0 R 22 0 R] >>".into(),
            format!("<< {button} /P 3 0 R /Parent 20 0 R /AS /CHOICE-ON-FIRST >>"),
            format!("<< {button} /P 5 0 R /Parent 20 0 R /AS /CHOICE-ON-SECOND >>"),
        ];
        let old = book.file();
        let doc = open(&old);
        let numbers = BatesConfig::default();
        let numbered = apply_bates_batch(&[(&doc, "a.pdf")], &numbers, Limits::standalone());
        for new in [
            save(&session(&old), SaveMode::Compact),
            strip_wathaeq_overlays(&doc, None).unwrap(),
            numbered.unwrap().0.remove(0),
        ] {
            for text in [
                "VALUE-ON-FIRST",
                "VALUE-WITHOUT-PLACE",
                "CHOICE-ON-FIRST",
                "VALUES-OF-THE-WHOLE-FORM",
                "NOTES",
            ] {
                assert!(holds(&new, text), "{second}: {text}");
            }
            for text in [SECOND, "VALUE-BEFORE", "CHOICE-ON-SECOND"] {
                assert!(!holds(&new, text), "{second}: {text}");
            }
        }
    }
}

#[test]
fn a_form_keeps_the_font_that_it_types_with() {
    let form = "/AcroForm << /Fields [16 0 R] /DR 7 0 R >>";
    let page = "/Annots [16 0 R]";
    for (catalog, first) in [
        (
            "/AcroForm << /Fields [16 0 R] /DR 7 0 R /DA (/F2 9 Tf) >>",
            page,
        ),
        (
            "/AcroForm << /Fields [16 0 R] /DR 7 0 R /DA (/F#32 9 Tf) >>",
            page,
        ),
        (
            form,
            "/Annots [16 0 R << /Type /Annot /Subtype /Widget /FT /Tx /T (two) \
             /Rect [100 150 180 170] /DA (0 g /F2 9 Tf) >>]",
        ),
    ] {
        let mut book = Book::new(false);
        (book.catalog, book.first) = (catalog, first);
        book.more = vec![
            "<< /Type /Annot /Subtype /Widget /Rect [100 100 180 120] /P 3 0 R \
                          /FT /Tx /T (one) /V (VALUE) >>"
                .into(),
        ];
        let new = extract_pages(&open(&book.file()), &[0]).unwrap();
        assert!(holds(&new, "Courier"), "{catalog} {first}");
        assert!(!holds(&new, SECOND));
    }
    let mut book = Book::new(false);
    (book.catalog, book.first) = (form, page);
    book.more = vec![
        "<< /Type /Annot /Subtype /Widget /Rect [100 100 180 120] /P 3 0 R /FT /Tx \
                      /T (one) >>"
            .into(),
    ];
    let new = extract_pages(&open(&book.file()), &[0]).unwrap();
    assert!(!holds(&new, "Courier"), "no field names it");
}

/// What is said about the second page, or about all of them.
const SAID: [&str; 9] = [
    "TITLE-OF-SECOND",
    "PART-OF-SECOND",
    "DESCRIBES-SECOND",
    "HEADING-OF-ALL",
    "SECOND-RECIPIENT",
    "RECIPIENTS-OF-ALL",
    "NOTES-ON-ALL-PAGES",
    "RIGHTS-ON-ALL-PAGES",
    "THREAD-OF-SECOND",
];

#[test]
fn what_the_document_says_about_other_pages_stays_behind() {
    let mut book = Book::new(false);
    book.catalog = "/Outlines 16 0 R /AcroForm << /Fields [20 0 R] /SigFlags 3 >> \
                    /StructTreeRoot 22 0 R /DPartRoot 26 0 R /Perms << /UR3 28 0 R >> \
                    /PieceInfo << /App << /Private (NOTES-ON-ALL-PAGES) >> >> \
                    /Threads [29 0 R 31 0 R]";
    book.first = "/Annots [20 0 R] /DPart 32 0 R /B [34 0 R]";
    book.second = "/DPart 33 0 R /B [30 0 R 35 0 R]";
    let texts = [
        "<< /Type /Outlines /First 17 0 R /Last 18 0 R /Count 3 >>",
        "<< /Title (TITLE-OF-FIRST) /Parent 16 0 R /Next 18 0 R /Dest [3 0 R /Fit] >>",
        "<< /Title (PART-OF-SECOND) /Parent 16 0 R /Prev 17 0 R /First 19 0 R /Last 19 0 R \
         /Count 1 >>",
        "<< /Title (TITLE-OF-SECOND) /Parent 18 0 R /Dest [5 0 R /Fit] >>",
        // A signature for some fields names the catalog of its time.
        "<< /Type /Annot /Subtype /Widget /Rect [100 100 180 120] /P 3 0 R /FT /Sig \
         /T (signed) /V 21 0 R >>",
        "<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /adbe.pkcs7.detached /Name (SIGNER) \
         /ByteRange [0 0 0 0] /Contents <00> /Reference [<< /Type /SigRef \
         /TransformMethod /FieldMDP /Data 1 0 R /TransformParams << /Type /TransformParams \
         /V /1.2 /Action /Include /Fields [(signed)] >> >>] >>",
        "<< /Type /StructTreeRoot /K 23 0 R >>",
        "<< /S /Document /P 22 0 R /K [24 0 R 25 0 R] /T (HEADING-OF-ALL) >>",
        "<< /S /Figure /P 23 0 R /Pg 3 0 R /K 0 /Alt (DESCRIBES-FIRST) >>",
        "<< /S /Figure /P 23 0 R /Pg 5 0 R /K 0 /Alt (DESCRIBES-SECOND) >>",
        "<< /Type /DPartRoot /DPartRootNode 27 0 R >>",
        "<< /Type /DPart /Parent 26 0 R /DParts [[32 0 R 33 0 R]] \
         /DPM << /Name (RECIPIENTS-OF-ALL) >> >>",
        "<< /Type /Sig /Name (RIGHTS-ON-ALL-PAGES) >>",
        "<< /Type /Thread /I << /Title (THREAD-OF-SECOND) >> /F 30 0 R >>",
        "<< /Type /Bead /T 29 0 R /N 30 0 R /V 30 0 R /P 5 0 R /R [0 0 9 9] >>",
        "<< /Type /Thread /I << /Title (THREAD-OF-BOTH) >> /F 34 0 R >>",
        "<< /Type /DPart /Parent 27 0 R /Start 3 0 R /End 3 0 R \
         /DPM << /Name (FIRST-RECIPIENT) >> >>",
        "<< /Type /DPart /Parent 27 0 R /Start 5 0 R /End 5 0 R \
         /DPM << /Name (SECOND-RECIPIENT) >> >>",
        "<< /Type /Bead /T 31 0 R /N 35 0 R /V 35 0 R /P 3 0 R /R [0 0 9 9] >>",
        "<< /Type /Bead /N 34 0 R /V 34 0 R /P 5 0 R /R [0 0 9 9] >>",
    ];
    book.more = texts.map(String::from).to_vec();
    let old = book.file();
    let whole = save(&session(&old), SaveMode::Compact);
    for text in SAID {
        assert!(holds(&whole, text), "nothing was deleted: {text}");
    }
    let mut split_at_titles = 0;
    split_document(&open(&old), &SplitBy::Bookmarks, |_, _, _| {
        split_at_titles += 1;
        std::ops::ControlFlow::Continue(())
    })
    .unwrap();
    assert_eq!(split_at_titles, 2);
    for (what, new) in every_way(&old) {
        has_only_first(&new, what);
        for text in SAID {
            assert!(!holds(&new, text), "{what}: {text}");
        }
        assert!(holds(&new, "SIGNER"), "{what}: the field came along");
    }
}

#[test]
fn bookmarks_of_a_page_deleted_before_stay_behind() {
    let mut book = Book::new(false);
    book.deleted = true;
    book.catalog = "/Outlines 16 0 R /Dests << /gone [5 0 R /Fit] /here [3 0 R /Fit] >>";
    book.more = [
        "<< /Type /Outlines /First 17 0 R /Last 22 0 R /Count 6 >>",
        "<< /Title (TITLE-OF-FIRST) /Parent 16 0 R /Next 18 0 R /Dest [3 0 R /Fit] >>",
        "<< /Title (PART-OF-BOTH) /Parent 16 0 R /Prev 17 0 R /Next 21 0 R /First 19 0 R \
         /Last 20 0 R /Count 2 >>",
        "<< /Title (TITLE-OF-SECOND) /Parent 18 0 R /Next 20 0 R /Dest [5 0 R /Fit] >>",
        "<< /Title (NAMED-FIRST) /Parent 18 0 R /Prev 19 0 R /Dest /here >>",
        "<< /Title (NAMED-SECOND) /Parent 16 0 R /Prev 18 0 R /Next 22 0 R \
         /A << /S /GoTo /D /gone >> >>",
        "<< /Title (WEB-PAGE) /Parent 16 0 R /Prev 21 0 R \
         /A << /S /URI /URI (https://example.com/) >> >>",
    ]
    .map(String::from)
    .to_vec();
    let old = book.file();
    let doc = open(&old);
    let numbers = BatesConfig::default();
    let numbered = apply_bates_batch(&[(&doc, "a.pdf")], &numbers, Limits::standalone());
    for (what, new) in [
        ("compact", save(&session(&old), SaveMode::Compact)),
        (
            "without overlays",
            strip_wathaeq_overlays(&doc, None).unwrap(),
        ),
        ("numbered", numbered.unwrap().0.remove(0)),
    ] {
        for text in ["TITLE-OF-SECOND", "NAMED-SECOND"] {
            assert!(!holds(&new, text), "{what}: {text}");
        }
        for text in [
            "TITLE-OF-FIRST",
            "PART-OF-BOTH",
            "NAMED-FIRST",
            "WEB-PAGE",
            "https://example.com/",
        ] {
            assert!(holds(&new, text), "{what}: {text} is missing");
        }
    }
}

#[test]
fn lists_of_patterns_letters_and_comments_count_too() {
    for inherited in [false, true] {
        let mut book = Book::new(inherited);
        book.fonts = "/F3 17 0 R";
        book.pictures = "/Im5 22 0 R";
        book.tables =
            "/ColorSpace << /DefaultGray [/Separation /DEFAULT-COLOUR /DeviceGray 18 0 R] \
                       /Mine [/Separation /UNUSED-COLOUR /DeviceGray 18 0 R] >> \
                       /Pattern << /P1 16 0 R >>";
        book.first = "/Annots [20 0 R]";
        book.extra = "/Pattern cs /P1 scn 0 0 9 9 re f BT /F3 9 Tf 100 5 Td (a) Tj ET";
        book.more = vec![
            stream(
                "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 9 9] \
                 /XStep 9 /YStep 9 /Resources 7 0 R",
                "/Im1 Do",
            ),
            "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1 1] /FirstChar 97 /LastChar 97 \
             /Widths [1] /FontMatrix [1 0 0 1 0 0] /CharProcs << /a 19 0 R >> /Resources 7 0 R \
             /Encoding << /Type /Encoding /Differences [97 /a] >> >>"
                .into(),
            "<< /FunctionType 2 /Domain [0 1] /N 1 /C0 [1] /C1 [0] >>".into(),
            stream("", "1 0 d0 /Im1 Do"),
            "<< /Type /Annot /Subtype /Stamp /Rect [150 5 190 45] /P 3 0 R /AP << /N 21 0 R >> >>"
                .into(),
            stream("/Type /XObject /Subtype /Form /BBox [0 0 1 1]", "/Im5 Do"),
            picture("PICTURE-1-ON-TOP"),
        ];
        for (what, new) in every_way(&book.file()) {
            has_only_first(&new, what);
            assert!(!holds(&new, "UNUSED-COLOUR"), "{what}");
            for own in ["DEFAULT-COLOUR", "PICTURE-1-ON-TOP", "Type3"] {
                assert!(holds(&new, own), "{what}: {own} is missing");
            }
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
