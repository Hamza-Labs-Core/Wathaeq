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
    let content = "BT /F1 10 Tf 40 200 Td (VISIBLE) Tj ET \
                   /OC /L1 BDC BT /F1 10 Tf 40 100 Td (SECRET) Tj ET EMC \
                   /OC /L2 BDC BT /F1 10 Tf 40 50 Td (OTHER) Tj ET EMC";
    pdf(&[
        format!(
            "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [6 0 R 7 0 R] \
             /D << {set} >> >> >>"
        ),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> /Properties << /L1 6 0 R /L2 7 0 R >> >> >>"
            .into(),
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
    let lock = |allowed| {
        let mut edit = EditSession::open(sample(), Limits::standalone()).unwrap();
        let protection = Protection::new("", "owner", allowed).unwrap();
        edit.protect(Some(protection)).unwrap();
        edit.save_bytes(SaveMode::Compact).unwrap()
    };
    let locked = lock(Allowed {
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

    let kept = lock(Allowed {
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
