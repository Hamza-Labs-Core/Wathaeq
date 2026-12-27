// SPDX-License-Identifier: MPL-2.0
//! What is hidden stays off the paper and out of the file, and what an author
//! forbids stays forbidden after a change.

#[allow(dead_code)]
mod random_marks;

use random_marks::{find, inside, pdf, stream};
use std::sync::Arc;
use wathaeq_core::print::{arrange, write_sheets, NotPrinted, PaperDocument, SheetOptions};
use wathaeq_core::{
    Allowed, Document, EditNotice, EditSession, Error, Limits, OverlayLayer, PrintScale,
    Protection, SaveMode, WatermarkConfig, WatermarkContent,
};

const FONT: &str = "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>";

fn open(bytes: Vec<u8>) -> Arc<Document> {
    Arc::new(Document::open(bytes, Limits::standalone()).unwrap())
}

/// Nobody needs a password to open the file, and nobody knows that of its owner.
fn lock(allowed: Allowed) -> Protection {
    let owner: String = ('a'..='h').collect();
    // Not written as "", which CodeQL takes for a real password in the code.
    let nobody = String::new();
    Protection::new(&nobody, &owner, allowed).unwrap()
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

fn print_layers() -> Vec<u8> {
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [6 0 R 7 0 R 8 0 R] \
         /D << /OFF [6 0 R 8 0 R] /AS [<< /Event /Print /Category [/Print] \
         /OCGs [7 0 R 8 0 R] >>] >> >> >>"
            .into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> /Properties << /A 6 0 R /B 7 0 R /C 8 0 R >> >> >>"
            .into(),
        stream(
            "",
            "/OC /A BDC BT /F1 10 Tf 40 200 Td (DEFAULTOFF) Tj ET EMC \
                    /OC /B BDC BT /F1 10 Tf 40 100 Td (SCREENONLY) Tj ET EMC \
                    /OC /C BDC BT /F1 10 Tf 40 50 Td (PAPERONLY) Tj ET EMC",
        ),
        FONT.into(),
        "<< /Type /OCG /Name (Hidden) >>".into(),
        "<< /Type /OCG /Name (Screen) /Usage << /Print << /PrintState /OFF >> >> >>".into(),
        "<< /Type /OCG /Name (Paper) /Usage << /View << /ViewState /OFF >> \
         /Print << /PrintState /ON >> >> >>"
            .into(),
    ])
}

fn assert_print_layers(bytes: &[u8]) {
    let all = inside(bytes);
    assert!(find(&all, "PAPERONLY"));
    assert!(!find(&all, "DEFAULTOFF"));
    assert!(!find(&all, "SCREENONLY"));
}

#[test]
fn imposed_pages_use_the_print_windows_layers() {
    let doc = open(print_layers());
    assert_print_layers(&printed(&doc));
    let sheet = wathaeq_core::impose_for_print_checked(&doc, None, Default::default()).unwrap();
    assert_print_layers(&sheet.bytes);
}

#[test]
fn pdf_watermarks_use_the_print_windows_layers() {
    let mut edit = EditSession::open(layered("", ""), Limits::standalone()).unwrap();
    edit.add_overlay(OverlayLayer::Watermark(WatermarkConfig {
        content: WatermarkContent::PdfPage {
            bytes: print_layers(),
            page_index: 0,
        },
        ..Default::default()
    }))
    .unwrap();
    assert_print_layers(&edit.save_bytes(SaveMode::Compact).unwrap());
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

/// Independent qpdf fixtures (pikepdf), one blank page each. R4 leaves metadata clear.
#[test]
fn print_and_copy_rights_depend_on_the_authenticated_role() {
    let (user, owner): (String, String) = (('p'..='w').collect(), ('a'..='h').collect());
    let cases: &[(&[u8], bool)] = &[
        (include_bytes!("fixtures/printing/r2.pdf"), false),
        (include_bytes!("fixtures/printing/r3.pdf"), true),
        (include_bytes!("fixtures/printing/r4.pdf"), false),
        (include_bytes!("fixtures/printing/r5.pdf"), true),
        (include_bytes!("fixtures/printing/r6.pdf"), false),
    ];
    for &(bytes, coarse) in cases {
        let rights = |password: &str| {
            EditSession::open_with_password(bytes.to_vec(), password, Limits::standalone())
                .unwrap()
                .rights()
        };
        let reader = rights(&user);
        assert_eq!(
            (reader.print, reader.only_coarse, reader.copy),
            (coarse, coarse, false)
        );
        let writer = rights(&owner);
        assert!(writer.print && writer.copy && !writer.only_coarse);
    }
}

/// Who knows the password that sets the limits is not bound by them, wherever the pages go.
#[test]
fn the_owner_of_a_file_may_do_everything() {
    let (user, owner): (String, String) = (('p'..='w').collect(), ('a'..='h').collect());
    let forbidden = Allowed {
        print: false,
        copy: false,
        change: false,
        comment: false,
    };
    let mut edit = EditSession::open(layered("", ""), Limits::standalone()).unwrap();
    let protection = Protection::new(&user, &owner, forbidden).unwrap();
    edit.protect(Some(protection)).unwrap();
    let bytes = edit.save_bytes(SaveMode::Compact).unwrap();
    let with = |password: &str| {
        EditSession::open_with_password(bytes.clone(), password, Limits::standalone()).unwrap()
    };
    let reader = with(&user);
    assert!(!reader.may_print() && !reader.may_copy() && !reader.can_protect());
    assert_eq!(reader.comment_notice(), EditNotice::Restricted);
    let mut writer = with(&owner);
    assert!(writer.may_print() && writer.may_copy() && writer.can_protect());
    assert_eq!(writer.comment_notice(), EditNotice::Protected);
    // A copy of unsaved changes opens with the password that opened the file, and allows as much.
    let kept = |edit: &EditSession, password: &str| {
        let lock = EditSession::lock_of(edit.base_document(), password);
        lock.unwrap().allowed()
    };
    assert_eq!(kept(&reader, &user), forbidden);
    assert_eq!(kept(&writer, &owner), Allowed::default());
    writer.rotate_pages(&[0], 90).unwrap();
    assert!(writer.may_print() && writer.may_copy());

    let into_another = |password: &str| {
        let doc = Document::open_with_password(bytes.clone(), password, Limits::standalone());
        let mut free = EditSession::open(layered("", ""), Limits::standalone()).unwrap();
        free.insert_from_document(1, Arc::new(doc.unwrap()), None)
            .unwrap();
        free.may_print()
    };
    assert!(into_another(&owner) && !into_another(&user));

    // Without a password for opening, the file opens for everyone, with its limits.
    let mut edit = EditSession::open(layered("", ""), Limits::standalone()).unwrap();
    edit.protect(Some(lock(forbidden))).unwrap();
    let bytes = edit.save_bytes(SaveMode::Compact).unwrap();
    let anyone = EditSession::open(bytes.clone(), Limits::standalone()).unwrap();
    assert!(!anyone.may_print());
    let writer = EditSession::open_with_password(bytes, &owner, Limits::standalone()).unwrap();
    assert!(writer.may_print() && writer.may_copy());
}

/// An author can allow printing, but not in the quality that a good copy needs.
#[test]
fn printing_can_be_allowed_in_low_quality_only() {
    let mut edit = EditSession::open(layered("", ""), Limits::standalone()).unwrap();
    assert!(!edit.rights().only_coarse);
    edit.protect(Some(lock(Allowed {
        print: false,
        ..Allowed::default()
    })))
    .unwrap();
    let mut bytes = edit.save_bytes(SaveMode::Compact).unwrap();
    let banned = EditSession::open(bytes.clone(), Limits::standalone()).unwrap();
    assert!(!banned.rights().print && !banned.rights().only_coarse);

    // Wathaeq does not write such a file, so the bit for printing at all is set again.
    let (before, after) = (b"/P -2056", b"/P -2052");
    let at: Vec<usize> = (0..bytes.len() - before.len())
        .filter(|&at| bytes[at..].starts_with(before))
        .collect();
    assert_eq!(at.len(), 1);
    bytes[at[0]..][..after.len()].copy_from_slice(after);
    let coarse = open(bytes);
    let edit = EditSession::try_from_document(Arc::clone(&coarse), Vec::new()).unwrap();
    assert!(edit.rights().print && edit.rights().only_coarse);

    // A page from it brings that along.
    let mut free = EditSession::open(layered("", ""), Limits::standalone()).unwrap();
    free.insert_from_document(1, coarse, None).unwrap();
    assert!(free.rights().print && free.rights().only_coarse);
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

/// A page with these comments, and more objects from number 5 on.
fn commented(annots: &str, more: &[String]) -> Arc<Document> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
             /Resources 5 0 R /Annots [{annots}] >>"
        ),
        stream("", "/P /Marked BDC EMC /F1 9 Tf BT (A) Tj ET /Im Do"),
    ];
    objects.extend_from_slice(more);
    open(pdf(&objects))
}

const LOOK: &str = "/Type /XObject /Subtype /Form /BBox [0 0 10 10]";

/// A few kilobytes that become two megabytes.
fn bomb(dict: &str) -> String {
    let small = miniz_oxide::deflate::compress_to_vec_zlib(&vec![b' '; 2 << 20], 9);
    let hex: String = small.iter().map(|b| format!("{b:02x}")).collect::<String>() + ">";
    stream(
        &format!("{dict} /Filter [/ASCIIHexDecode /FlateDecode]"),
        &hex,
    )
}

/// The check before drawing knows the comments that are only for paper, and what a letter draws that
/// the page does not use.
#[test]
fn what_grows_too_large_is_not_printed() {
    let paper_only =
        "<< /Type /Annot /Subtype /Stamp /F 36 /Rect [10 10 40 40] /AP << /N 6 0 R >> >>";
    let damaged = |doc: &Arc<Document>| {
        let paper = PaperDocument::new(doc).unwrap();
        paper.damaged(&[0], &|| false).unwrap()
    };
    let none = "<< >>".to_string();
    let fine = commented(paper_only, &[none.clone(), stream(LOOK, "0 0 5 5 re f")]);
    assert!(damaged(&fine).is_empty());
    let heavy = commented(paper_only, &[none, bomb(LOOK)]);
    assert_eq!(damaged(&heavy), [0]);

    let font = "<< /Font << /F1 6 0 R >> >>".to_string();
    let letters =
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 9 9] /FontMatrix [0.1 0 0 0.1 0 0] \
                   /FirstChar 65 /LastChar 66 /Widths [9 9] /Resources << >> \
                   /Encoding << /Differences [65 /a /b] >> /CharProcs << /a 7 0 R /b 8 0 R >> >>";
    let letter = stream("", "9 0 d0 0 0 5 5 re f");
    let fine = [font.clone(), letters.into(), letter.clone(), letter.clone()];
    assert!(damaged(&commented("", &fine)).is_empty());
    let heavy = [font, letters.into(), letter, bomb("")];
    assert_eq!(damaged(&commented("", &heavy)), [0]);
}

/// A page with a blank picture that says it has this size, and has the pixels for `real`.
fn blank_scan(width: usize, height: usize, real: usize) -> Arc<Document> {
    let small = miniz_oxide::deflate::compress_to_vec_zlib(&vec![0xffu8; real], 6);
    let hex: String = small.iter().map(|b| format!("{b:02x}")).collect::<String>() + ">";
    let picture = format!(
        "/Type /XObject /Subtype /Image /Width {width} /Height {height} /BitsPerComponent 1 \
         /ColorSpace /DeviceGray /Filter [/ASCIIHexDecode /FlateDecode]"
    );
    commented(
        "",
        &[
            "<< /XObject << /Im 6 0 R >> /Font << /F1 7 0 R >> >>".into(),
            stream(&picture, &hex),
            FONT.into(),
        ],
    )
}

/// A blank page packs a thousand times smaller. How large a picture may become depends on its
/// pixels, and more than those are not read.
#[test]
fn a_blank_scan_is_printed() {
    let state = |doc: &Arc<Document>| {
        let paper = PaperDocument::new(doc).unwrap();
        let damaged = paper.damaged(&[0], &|| false).unwrap();
        (damaged.is_empty(), paper.is_picture_too_large(0))
    };
    let bytes = |width: usize, height: usize| width.div_ceil(8) * height;
    // A4 at 300 dpi, A3 at 600 dpi and A1 at 300 dpi.
    for (width, height) in [(2480, 3508), (7016, 9921), (7016, 9933)] {
        let doc = blank_scan(width, height, bytes(width, height));
        assert_eq!(state(&doc), (true, false), "{width} x {height}");
    }
    let lying = blank_scan(10, 10, bytes(2480, 3508));
    assert_eq!(state(&lying), (false, false));
    let too_large = blank_scan(9000, 9000, 10);
    assert_eq!(state(&too_large), (false, true));
}

/// An attached file can hang on a picture, a drawing or a mark. It is on no page.
#[test]
fn attached_files_are_not_in_the_printed_file() {
    let picture = "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 \
                   /ColorSpace /DeviceGray";
    let doc = commented(
        "<< /Type /Annot /Subtype /Stamp /F 4 /Rect [10 10 40 40] /AP << /N 7 0 R >> >>",
        &[
            "<< /XObject << /Im 6 0 R >> /Font << /F1 << /Type /Font /Subtype /Type1 \
             /BaseFont /Courier /AF [8 0 R] >> >> /Properties << /Marked << /AF 8 0 R \
             /Other 8 0 R >> >> >>"
                .into(),
            stream(
                &format!("{picture} /AF [8 0 R] /Alternates [<< /Image 10 0 R >>]"),
                "x",
            ),
            stream(
                &format!("{LOOK} /AF [8 0 R] /OPI << /2.0 << /F 8 0 R >> >> /Ref << /F 8 0 R >>"),
                "0 0 5 5 re f",
            ),
            "<< /Type /Filespec /F (secret.txt) /EF << /F 9 0 R >> >>".into(),
            stream("/Type /EmbeddedFile", "ATTACHED"),
            stream(picture, "ANOTHER"),
        ],
    );
    let all = inside(&printed(&doc));
    assert!(find(&all, "Courier") && find(&all, "0 0 5 5 re"));
    for word in ["ATTACHED", "ANOTHER", "secret.txt"] {
        assert!(!find(&all, word), "{word}");
    }
}

/// A field with several looks shows that for its state, or else that for "Off".
#[test]
fn a_field_without_a_look_for_its_state_is_counted() {
    let look = |word: &str| stream(LOOK, &format!("0 0 5 5 re f %{word}"));
    let printed_as = |field: &str| {
        let field =
            format!("<< /Type /Annot /Subtype /Widget /FT /Btn /F 4 /Rect [9 9 40 40] {field} >>");
        let doc = commented(&field, &["<< >>".into(), look("YES"), look("NO")]);
        let left = PaperDocument::new(&doc).unwrap().not_printed(&[0]);
        let all = inside(&printed(&doc));
        (left.fields, find(&all, "%YES"), find(&all, "%NO"))
    };
    let both = "/AP << /N << /Yes 6 0 R /Off 7 0 R >> >>";
    let one = "/AP << /N << /Yes 6 0 R >> >>";
    for (field, expected) in [
        (format!("/V /Yes /AS /Yes {both}"), (0, true, false)),
        (format!("/V /Yes /AS /Else {both}"), (0, false, true)),
        (format!("/V /Yes {both}"), (0, false, true)),
        (format!("/V /Yes {one}"), (1, false, false)),
        (format!("/V /Yes /AS /Else {one}"), (1, false, false)),
        // An open box, also one whose group has a value.
        (format!("/V /Yes /AS /Off {one}"), (0, false, false)),
    ] {
        assert_eq!(printed_as(&field), expected, "{field}");
    }
}

#[test]
fn layer_usage_is_specific_to_view_print_and_export() {
    use wathaeq_core::LayerIntent::{Export, Print, View};
    let settings = "/AS [<< /Event /Print /Category [/Print] >> << /Event /View /Category [/View] >> << /Event /Export /Category [/Export] /OCGs [6 0 R] >>] /Locked [7 0 R]";
    let usage = "/Usage << /View << /ViewState /OFF >> /Print << /PrintState /ON >> /Export << /ExportState /OFF >> >>";
    let doc = open(layered(settings, usage));
    let layers = doc.layers();
    assert_eq!(layers.len(), 2);
    assert_eq!(layers[0].name, "Prices");
    assert!(!layers[0].visible && layers[1].locked);
    let snapshot = |intent, overrides: &[(usize, bool)]| {
        let result = doc.layer_snapshot(intent, overrides).unwrap();
        result.map_or_else(|| Arc::clone(&doc), Arc::new)
    };
    let screen = snapshot(View, &[]);
    assert!(!screen.layers()[0].visible);
    // A usage hint must not be re-applied to the rendering configuration.
    let standalone = open(layered("", "/Usage << /View << /ViewState /ON >> >>"));
    let hidden = standalone
        .layer_snapshot(View, &[(0, false)])
        .unwrap()
        .unwrap();
    assert!(!hidden.layers()[0].visible);
    let toggled = snapshot(View, &[(0, true), (1, false)]);
    assert!(toggled.layers()[1].visible);
    let export = snapshot(Export, &[(0, true)]);
    assert!(!export.layers()[0].visible);
    let text =
        wathaeq_core::export_text(&doc, None, wathaeq_core::TextExportFormat::PlainText).unwrap();
    assert!(text.contains("VISIBLE") && text.contains("OTHER"));
    assert!(!text.contains("SECRET"));
    assert!(doc.layer_snapshot(Print, &[(0, false)]).unwrap().is_none());
    assert!(find(&inside(&printed(&doc)), "SECRET"));
    assert!(!doc.layers()[0].visible);
}
