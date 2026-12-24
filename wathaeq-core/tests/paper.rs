// SPDX-License-Identifier: MPL-2.0
//! What is hidden stays off the paper and out of the file, and what an author
//! forbids stays forbidden after a change.

#[allow(dead_code)]
mod random_marks;

use random_marks::{find, inside, pdf, stream};
use std::sync::Arc;
use wathaeq_core::print::{arrange, write_sheets, NotPrinted, PaperDocument, SheetOptions};
use wathaeq_core::{
    Allowed, Document, EditSession, Error, Limits, OverlayLayer, PrintScale, Protection, SaveMode,
    WatermarkConfig, WatermarkContent,
};

const FONT: &str = "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>";

fn open(bytes: Vec<u8>) -> Arc<Document> {
    Arc::new(Document::open(bytes, Limits::standalone()).unwrap())
}

/// Nobody needs a password to open the file, and nobody knows that of its owner.
fn lock(allowed: Allowed) -> Protection {
    let owner: String = ('a'..='h').collect();
    Protection::new(&String::new(), &owner, allowed).unwrap()
}

/// The file that is printed and saved.
fn printed(doc: &Arc<Document>) -> Vec<u8> {
    let sizes: Vec<_> = doc.pages().iter().map(|p| (p.width, p.height)).collect();
    let all: Vec<usize> = (0..sizes.len()).collect();
    let sheets = arrange(&sizes, &all, &SheetOptions::default());
    let paper = PaperDocument::new(doc).unwrap();
    write_sheets(&paper, &sheets, PrintScale::Fit, "", false, &|| false).unwrap()
}

/// The text of the first page, without spaces.
fn text(doc: &Document) -> String {
    let page = doc.page_text(0).unwrap();
    page.text.split_whitespace().collect()
}

/// One page with a word on layer 6, one on layer 7, and one on none.
fn layered(set: &str, layer: &str) -> Vec<u8> {
    layered_from("4 0 R", set, layer)
}

fn layered_from(contents: &str, set: &str, layer: &str) -> Vec<u8> {
    let content = "BT /F1 10 Tf 40 200 Td (VISIBLE) Tj ET \
                   /OC /L1 BDC BT /F1 10 Tf 40 100 Td (SECRET) Tj ET EMC \
                   /OC /L2 BDC BT /F1 10 Tf 40 50 Td (OTHER) Tj ET EMC";
    pdf(&[
        format!(
            "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [6 0 R 7 0 R] \
             /D << {set} >> >> >>"
        ),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {contents} \
             /Resources << /Font << /F1 5 0 R >> /Properties << /L1 6 0 R /L2 7 0 R >> >> >>"
        ),
        stream("", content),
        FONT.into(),
        format!("<< /Type /OCG /Name (Prices) {layer} >>"),
        "<< /Type /OCG /Name (Two) >>".into(),
    ])
}

#[test]
fn a_layer_that_is_off_is_not_in_the_printed_file() {
    let print = |state: &str| format!("/Usage << /Print << /PrintState /{state} >> >>");
    let rule = "/AS [<< /Event /Print /Category [/Print] /OCGs [6 0 R] >>]";
    let screen = "/AS [<< /Event /View /Category [/Print] /OCGs [6 0 R] >>]";
    for (set, layer, is_printed) in [
        ("/OFF [6 0 R]".to_string(), String::new(), false),
        ("/BaseState /OFF /ON [7 0 R]".into(), String::new(), false),
        ("/ON [6 0 R]".into(), String::new(), true),
        // What is only for the screen, and what is only for paper.
        (rule.into(), print("OFF"), false),
        (format!("/OFF [6 0 R] {rule}"), print("ON"), true),
        // Without a rule for printing the state of the file counts.
        (screen.into(), print("OFF"), true),
        ("/OFF [6 0 R]".into(), print("ON"), false),
    ] {
        let new = printed(&open(layered(&set, &layer)));
        let all = inside(&new);
        assert!(find(&all, "VISIBLE") && find(&all, "OTHER"), "{set}");
        assert_eq!(find(&all, "SECRET"), is_printed, "{set} {layer}");
        // Another app shows all that is left.
        assert!(!find(&all, "OCG") && !find(&all, "Prices"), "{set}");
        let shown = text(&open(new));
        assert!(shown.contains("VISIBLE") && shown.contains("OTHER"));
        assert_eq!(shown.contains("SECRET"), is_printed, "{set} {layer}");
    }
}

#[test]
fn watermarks_go_where_they_are_for() {
    let mut edit = EditSession::open(layered("", ""), Limits::standalone()).unwrap();
    for (word, on_screen) in [("SCREENONLY", true), ("PAPERONLY", false)] {
        let mark = WatermarkConfig {
            content: WatermarkContent::Text {
                text: word.into(),
                font_size: 20.,
                color: [0.4; 3],
            },
            angle_deg: 0.,
            show_on_screen: on_screen,
            show_on_print: !on_screen,
            ..WatermarkConfig::default()
        };
        edit.add_overlay(OverlayLayer::Watermark(mark)).unwrap();
    }
    let new = open(printed(&edit.live_document().unwrap()));
    let shown = text(&new);
    assert!(shown.contains("PAPERONLY"), "{shown}");
    assert!(!shown.contains("SCREENONLY"), "{shown}");
}

#[test]
fn a_change_does_not_lift_what_the_author_forbids() {
    let sample = || layered("", "");
    let locked_file = |allowed| {
        let mut edit = EditSession::open(sample(), Limits::standalone()).unwrap();
        let protection = lock(allowed);
        edit.protect(Some(protection)).unwrap();
        edit.save_bytes(SaveMode::Compact).unwrap()
    };
    let locked = locked_file(Allowed {
        print: false,
        ..Allowed::default()
    });
    let mut edit = EditSession::open(locked.clone(), Limits::standalone()).unwrap();
    assert!(!edit.may_print() && edit.may_copy());
    edit.rotate_pages(&[0], 90).unwrap();
    // The document on screen is open, but its file is not.
    let live = edit.live_document().unwrap();
    assert!(!live.security_report().encryption.encrypted);
    assert!(!edit.may_print());

    // A page from such a file brings its limits along.
    let mut free = EditSession::open(sample(), Limits::standalone()).unwrap();
    assert!(free.may_print() && free.may_copy());
    free.insert_from_document(1, open(locked), None).unwrap();
    assert!(!free.may_print());

    let kept = locked_file(Allowed {
        copy: false,
        ..Allowed::default()
    });
    let edit = EditSession::open(kept, Limits::standalone()).unwrap();
    assert!(edit.may_print() && !edit.may_copy());
}

#[test]
fn what_is_not_printed_is_counted() {
    let look = stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 10 10]",
        "0 0 5 5 re f",
    );
    let annots = [
        // On paper.
        "/Subtype /Text /F 4 /AP << /N 6 0 R >>",
        "/Subtype /Widget /FT /Tx /F 4 /V (Mona) /AP << /N 6 0 R >>",
        // Not: no flag for printing, no picture.
        "/Subtype /Text /AP << /N 6 0 R >>",
        "/Subtype /Square /F 4",
        "/Subtype /Widget /FT /Tx /F 4 /V (Mona)",
        // Nothing to miss: empty, hidden, a link, an answer.
        "/Subtype /Widget /FT /Tx /F 4 /V ()",
        "/Subtype /Widget /FT /Tx /F 4",
        "/Subtype /Text /F 2",
        "/Subtype /Link",
        "/Subtype /Text /IRT 6 0 R",
        "/Subtype /Redact /F 4",
    ];
    let annots: String = annots
        .iter()
        .map(|a| format!("<< /Type /Annot /Rect [10 10 40 40] {a} >> "))
        .collect();
    let page = |contents: &str, more: &str| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {contents} {more} >>"
        )
    };
    let doc = open(pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        page("5 0 R", &format!("/Annots [{annots}]")),
        // Its contents are not in the file.
        page("9 0 R", ""),
        stream("", "0 0 50 50 re f"),
        look,
    ]));
    let paper = PaperDocument::new(&doc).unwrap();
    let missing = NotPrinted {
        comments: 2,
        fields: 1,
        marked: 1,
    };
    assert_eq!(paper.not_printed(&[0]), missing);
    assert_eq!(paper.not_printed(&[1]), NotPrinted::default());

    assert_eq!(paper.damaged(&[0, 1], &|| false).unwrap(), [1]);
    let stopped = paper.damaged(&[0, 1], &|| true);
    assert!(matches!(stopped, Err(Error::Cancelled)));
    let sizes = [(400., 300.); 2];
    let write = |pages: &[usize]| {
        let sheets = arrange(&sizes, pages, &SheetOptions::default());
        write_sheets(&paper, &sheets, PrintScale::Fit, "", false, &|| false)
    };
    assert!(write(&[0, 1]).is_err());
    assert!(write(&[0]).is_ok());
}

/// A comment on a layer that is off is not in the file, whether the layer is off everywhere or
/// only on paper.
#[test]
fn a_comment_on_a_hidden_layer_is_not_in_the_printed_file() {
    let look = |word: &str| {
        let lists = "/Resources << /Font << /F1 5 0 R >> >>";
        let words = format!("BT /F1 10 Tf 5 5 Td ({word}) Tj ET");
        stream(
            &format!("/Type /XObject /Subtype /Form /BBox [0 0 90 20] {lists}"),
            &words,
        )
    };
    let rule = "/AS [<< /Event /Print /Category [/Print] /OCGs [6 0 R] >>]";
    let usage = "/Usage << /Print << /PrintState /OFF >> >>";
    for (set, layer) in [("/OFF [6 0 R]", ""), (rule, usage)] {
        let doc = open(pdf(&[
            format!(
                "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [6 0 R] \
                 /D << {set} >> >> >>"
            ),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R /Annots [\
             << /Type /Annot /Subtype /Stamp /F 4 /Rect [10 10 100 30] /OC 6 0 R \
             /AP << /N 7 0 R >> >> \
             << /Type /Annot /Subtype /Stamp /F 4 /Rect [10 50 100 70] /AP << /N 8 0 R >> >>] >>"
                .into(),
            stream("", "0 0 5 5 re f"),
            FONT.into(),
            format!("<< /Type /OCG /Name (Prices) {layer} >>"),
            look("SECRET"),
            look("PLAIN"),
        ]));
        let all = inside(&printed(&doc));
        assert!(find(&all, "PLAIN"), "{set}");
        assert!(!find(&all, "SECRET"), "{set}");
        let paper = PaperDocument::new(&doc).unwrap();
        assert_eq!(paper.not_printed(&[0]), NotPrinted::default());
    }
}

/// Pages often share one list of pictures. Those of the other pages are not in the file.
#[test]
fn only_what_the_chosen_pages_draw_is_in_the_file() {
    let page = |contents: usize| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents {contents} 0 R \
             /Resources 9 0 R >>"
        )
    };
    let picture = |word: &str| {
        let size = word.len();
        stream(
            &format!(
                "/Type /XObject /Subtype /Image /Width {size} /Height 1 /BitsPerComponent 8 \
                 /ColorSpace /DeviceGray"
            ),
            word,
        )
    };
    let form = |more: &str, content: &str| {
        let kind = "/Type /XObject /Subtype /Form /BBox [0 0 400 300]";
        stream(&format!("{kind} {more}"), content)
    };
    let doc = open(pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".into(),
        page(6),
        page(7),
        page(8),
        stream("", "/Own Do /Shared Do"),
        stream("", "q 50 0 0 50 10 10 cm /Im2 Do Q"),
        stream("", "/Bad Do"),
        "<< /XObject << /Im1 10 0 R /Im2 11 0 R /Im3 12 0 R /Own 13 0 R /Shared 14 0 R \
         /Bad 15 0 R >> >>"
            .into(),
        picture("MARKERONE"),
        picture("MARKERTWO"),
        picture("MARKERTHREE"),
        // One with a list of its own, and one that uses that of the page.
        form(
            "/Resources << /XObject << /Im1 10 0 R /Im2 11 0 R >> >>",
            "q 50 0 0 50 10 10 cm /Im1 Do Q",
        ),
        form("", "q 50 0 0 50 80 10 cm /Im3 Do Q"),
        // Nobody can say what this one uses.
        form("/Filter /DCTDecode", "/Im2 Do"),
    ]));
    let paper = PaperDocument::new(&doc).unwrap();
    let write = |pages: &[usize]| {
        let sheets = arrange(&[(400., 300.); 3], pages, &SheetOptions::default());
        write_sheets(&paper, &sheets, PrintScale::Fit, "", false, &|| false)
    };
    let first = inside(&write(&[0]).unwrap());
    assert!(find(&first, "MARKERONE") && find(&first, "MARKERTHREE"));
    assert!(!find(&first, "MARKERTWO"));
    let second = inside(&write(&[1]).unwrap());
    assert!(find(&second, "MARKERTWO"));
    assert!(!find(&second, "MARKERONE") && !find(&second, "MARKERTHREE"));
    assert!(write(&[2]).is_err());
    assert_eq!(paper.damaged(&[0, 1, 2], &|| false).unwrap(), [2]);
}

/// What draws the pages passes over a missing part of them without a word.
#[test]
fn a_page_with_a_missing_part_is_damaged() {
    for set in ["", "/OFF [6 0 R]"] {
        let doc = open(layered_from("[4 0 R 99 0 R]", set, ""));
        let paper = PaperDocument::new(&doc).unwrap();
        assert_eq!(paper.damaged(&[0], &|| false).unwrap(), [0], "{set}");
    }
}

/// A page of another file that is used as a watermark brings its limits along.
#[test]
fn a_watermark_from_a_locked_file_keeps_its_limits() {
    let mut other = EditSession::open(layered("", ""), Limits::standalone()).unwrap();
    let allowed = Allowed {
        print: false,
        copy: false,
        ..Allowed::default()
    };
    let protection = lock(allowed);
    other.protect(Some(protection)).unwrap();
    let bytes = other.save_bytes(SaveMode::Compact).unwrap();
    let mut edit = EditSession::open(layered("", ""), Limits::standalone()).unwrap();
    assert!(edit.may_print() && edit.may_copy());
    let mark = WatermarkConfig {
        content: WatermarkContent::PdfPage {
            bytes,
            page_index: 0,
        },
        ..WatermarkConfig::default()
    };
    edit.add_overlay(OverlayLayer::Watermark(mark)).unwrap();
    assert!(!edit.may_print() && !edit.may_copy());
}
