// SPDX-License-Identifier: MPL-2.0
//! Text typed straight onto a page: what is written, what can be changed later, what is refused.

use std::path::PathBuf;
use wathaeq_core::{
    measure_text, untypable_letters, Document, EditSession, Limits, Mark, MarkKind, Quad, Rect,
    SaveMode, MAX_MARK_TEXT, TEXT_SIZES,
};

const RED: [u8; 3] = [179, 38, 30];
const BLUE: [u8; 3] = [31, 63, 168];
const DATE: &str = "D:20261224101500Z";

fn sample() -> Vec<u8> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    std::fs::read(root.join("../docs/samples/agreement-en.pdf")).unwrap()
}

fn open(bytes: &[u8]) -> EditSession {
    EditSession::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

/// A box that is just wide enough, with its top left corner here.
fn place(doc: &Document, page: usize, x: f32, y: f32, text: &str, size: f32) -> Quad {
    let (w, h) = measure_text(text, size, None).unwrap();
    doc.display_quad(page, Rect { x, y, w, h }).unwrap()
}

fn typed(edit: &EditSession) -> Vec<Mark> {
    let mut marks = edit.marks().0;
    marks.retain(|m| m.size.is_some());
    marks
}

fn has(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

fn near(a: &Quad, b: &Quad) -> bool {
    a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.2)
}

#[test]
fn typed_text_is_appended_read_back_and_changed_later() {
    let base = sample();
    for text in [
        "Paid in full",
        "Approved ✓ محمد ﷺ الله ﷻ",
        "دُفع المبلغ كاملًا 250",
        "One\nTwo\n\nثلاثة",
    ] {
        let mut edit = open(&base);
        let quad = place(edit.base_document(), 0, 60.0, 90.0, text, 16.0);
        edit.add_text(0, quad, text, 16.0, RED, "Reader", DATE)
            .unwrap();
        let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
        assert!(saved.starts_with(&base), "the file before is untouched");
        assert!(has(&saved, "/FreeTextTypewriter"));

        let mut again = open(&saved);
        let found = typed(&again);
        assert_eq!(found.len(), 1, "{text}");
        let mark = &found[0];
        assert_eq!(mark.kind, MarkKind::TextBox);
        assert_eq!((mark.text.as_str(), mark.size), (text, Some(16.0)));
        assert_eq!((mark.color, mark.author.as_str()), (Some(RED), "Reader"));
        assert!(near(&mark.quads[0], &quad), "{:?} {quad:?}", mark.quads[0]);

        // Every part of it can still be changed after the file was opened again.
        let quad = place(again.base_document(), 0, 80.0, 200.0, "Now this هذا", 22.5);
        let id = mark.id;
        assert!(again
            .change_text(id, quad, "Now this هذا", 22.5, BLUE, DATE)
            .unwrap());
        assert!(!again
            .change_text(id, quad, "Now this هذا", 22.5, BLUE, DATE)
            .unwrap());
        let last = again.save_bytes(SaveMode::Incremental).unwrap();
        assert!(last.starts_with(&saved));
        let found = typed(&open(&last));
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].text.as_str(), found[0].size, found[0].color),
            ("Now this هذا", Some(22.5), Some(BLUE))
        );
        assert!(near(&found[0].quads[0], &quad));

        // And it can be taken away.
        let mut gone = open(&last);
        gone.delete_mark(found[0].id).unwrap();
        let without = gone.save_bytes(SaveMode::Incremental).unwrap();
        assert!(typed(&open(&without)).is_empty());
    }
}

#[test]
fn every_step_can_be_undone() {
    let mut edit = open(&sample());
    let quad = place(edit.base_document(), 0, 60.0, 90.0, "First", 14.0);
    let id = edit
        .add_text(0, quad, "First", 14.0, RED, "", DATE)
        .unwrap();
    edit.change_text(id, quad, "Second", 14.0, RED, DATE)
        .unwrap();
    // The list at the side changes the words in the same way.
    edit.edit_mark(id, None, Some("Third one"), DATE).unwrap();
    let words = |edit: &EditSession| typed(edit).first().map(|m| m.text.clone());
    assert_eq!(words(&edit).as_deref(), Some("Third one"));
    for left in [Some("Second"), Some("First"), None] {
        assert!(edit.undo());
        assert_eq!(words(&edit).as_deref(), left);
    }
    assert!(edit.redo());
    assert_eq!(words(&edit).as_deref(), Some("First"));
}

#[test]
fn long_text_is_broken_to_the_width_it_gets() {
    let text = "These words need more than one line when the box is not wide";
    let (natural, one) = measure_text(text, 12.0, None).unwrap();
    let (w, h) = measure_text(text, 12.0, Some(120.0)).unwrap();
    assert!(
        natural > 300.0 && w <= 120.1 && h > one * 2.5,
        "{natural} {w} {h}"
    );
    // The size it was given is enough for the same lines again.
    assert_eq!(measure_text(text, 12.0, Some(w)).unwrap(), (w, h));

    let mut edit = open(&sample());
    let r = Rect {
        x: 60.0,
        y: 90.0,
        w,
        // The height follows from the lines.
        h: 5.0,
    };
    let quad = edit.base_document().display_quad(0, r).unwrap();
    edit.add_text(0, quad, text, 12.0, RED, "", DATE).unwrap();
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    let mark = typed(&open(&saved)).remove(0);
    let high = (mark.quads[0][5] - mark.quads[0][1]).abs() as f32;
    assert!((high - h).abs() < 0.3, "{high} {h}");
}

#[test]
fn text_on_a_page_that_is_turned_later_keeps_its_place_on_the_paper() {
    let mut edit = open(&sample());
    let quad = place(edit.base_document(), 0, 60.0, 90.0, "Upright", 14.0);
    let id = edit
        .add_text(0, quad, "Upright", 14.0, RED, "", DATE)
        .unwrap();
    edit.rotate_pages(&[0], 90).unwrap();
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    let mark = typed(&open(&saved)).remove(0);
    assert!(near(&mark.quads[0], &quad), "{:?} {quad:?}", mark.quads[0]);
    // Text typed on the turned page is upright there.
    edit.delete_mark(id).unwrap();
    let mut turned = open(&edit.save_bytes(SaveMode::Compact).unwrap());
    let quad = place(turned.base_document(), 0, 60.0, 90.0, "Upright", 14.0);
    turned
        .add_text(0, quad, "Upright", 14.0, RED, "", DATE)
        .unwrap();
    let saved = turned.save_bytes(SaveMode::Incremental).unwrap();
    let mark = typed(&open(&saved)).remove(0);
    assert!(near(&mark.quads[0], &quad), "{:?} {quad:?}", mark.quads[0]);
}

#[test]
fn what_cannot_be_typed_is_refused_before_anything_changes() {
    assert!(untypable_letters("Plain, وعربي 123").unwrap().is_empty());
    assert_eq!(untypable_letters("a 漢 b 漢 \u{FDFA}").unwrap(), ['漢']);
    let mut edit = open(&sample());
    let quad = place(edit.base_document(), 0, 60.0, 90.0, "a", 14.0);
    let error = edit
        .add_text(0, quad, "✓ 漢 ﷺ", 14.0, RED, "", DATE)
        .unwrap_err();
    assert!(error.to_string().contains('漢'));
    for text in ["", "  \n ", "a 漢 b"] {
        assert!(
            edit.add_text(0, quad, text, 14.0, RED, "", DATE).is_err(),
            "{text:?}"
        );
    }
    assert!(edit
        .add_text(0, quad, "a", f32::NAN, RED, "", DATE)
        .is_err());
    assert!(edit.add_text(99, quad, "a", 14.0, RED, "", DATE).is_err());
    assert!(!edit.is_dirty() && !edit.can_undo());
    // A size out of range is brought into it.
    edit.add_text(0, quad, "a", 9000.0, RED, "", DATE).unwrap();
    assert_eq!(typed(&edit)[0].size, Some(TEXT_SIZES.1));
}

#[test]
fn signs_use_their_own_advances_and_wrap() {
    let measure = |s: &str| measure_text(s, 20.0, None).unwrap();
    let (plain, height) = measure("A");
    for (sign, advance) in [("ﷺ", 1217.0), ("ﷻ", 1098.0), ("✓", 829.0)] {
        let (mixed, _) = measure(&format!("A{sign}"));
        assert!((mixed - plain - advance * 0.02).abs() < 0.11);
        let words = format!("A{sign} A{sign}");
        assert!(measure_text(&words, 20.0, Some(mixed + 1.0)).unwrap().1 > height);
    }
}

#[test]
fn typed_words_are_found_after_the_file_was_opened_again() {
    let mut edit = open(&sample());
    let text = "Zebra crossing\nاستُلمت الزرافة أمس\nApproved ✓ محمد ﷺ الله ﷻ";
    let quad = place(edit.base_document(), 0, 60.0, 90.0, text, 14.0);
    edit.add_text(0, quad, text, 14.0, RED, "", DATE).unwrap();
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    let doc = Document::open(saved, Limits::standalone()).unwrap();
    for word in [
        "Zebra crossing",
        "zebra",
        "ﷺ",
        "ﷻ",
        "✓",
        "الزرافة",
        "استلمت الزرافة",
    ] {
        let found = doc.search(word);
        assert_eq!(found.len(), 1, "{word}");
        assert_eq!(found[0].page, 0);
    }
}

#[test]
fn long_text_is_refused_and_never_cut() {
    let mut edit = open(&sample());
    let quad = place(edit.base_document(), 0, 60.0, 90.0, "a", 14.0);
    let id = edit.add_text(0, quad, "a", 14.0, RED, "", DATE).unwrap();
    let long = "ab ".repeat(MAX_MARK_TEXT / 3 + 1);
    assert!(edit.add_text(0, quad, &long, 4.0, RED, "", DATE).is_err());
    assert!(edit.edit_mark(id, None, Some(&long), DATE).is_err());
    assert_eq!(typed(&edit).len(), 1);
    assert_eq!(typed(&edit)[0].text, "a");
    // Every kind of line break that a paste can bring.
    edit.edit_mark(id, None, Some("1\r\n2\u{2028}3\u{2029}4"), DATE)
        .unwrap();
    assert_eq!(typed(&edit)[0].text, "1\n2\n3\n4");
}

#[test]
fn text_boxes_of_other_apps_stay_theirs() {
    let mut edit = open(&sample());
    let quad = place(edit.base_document(), 0, 60.0, 90.0, "Mine", 14.0);
    edit.add_text(0, quad, "Mine", 14.0, RED, "", DATE).unwrap();
    let mut saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    // The same box under the name that another app would give it.
    let name = b"wathaeq-text-";
    let at = saved.windows(name.len()).position(|w| w == name).unwrap();
    saved[at..at + 7].copy_from_slice(b"another");
    let other = open(&saved);
    let marks = other.marks().0;
    let mark = marks.iter().find(|m| m.kind == MarkKind::TextBox).unwrap();
    assert_eq!((mark.size, mark.can_edit_text), (None, false));
}

#[test]
fn typed_text_survives_in_the_copy_of_unsaved_changes() {
    let mut edit = open(&sample());
    let quad = place(edit.base_document(), 0, 60.0, 90.0, "Kept", 14.0);
    edit.add_text(0, quad, "Kept", 14.0, RED, "", DATE).unwrap();
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    // One that is in the file and was changed, and a new one.
    let mut edit = open(&saved);
    let id = typed(&edit)[0].id;
    edit.change_text(id, quad, "Changed", 18.0, BLUE, DATE)
        .unwrap();
    edit.add_text(0, quad, "New", 9.0, RED, "", DATE).unwrap();
    let copy = edit.recovery_bytes(None).unwrap();
    let back = EditSession::from_recovery(&copy, None, Limits::standalone()).unwrap();
    let mut found: Vec<_> = typed(&back).into_iter().map(|m| (m.text, m.size)).collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        found,
        [
            ("Changed".to_string(), Some(18.0)),
            ("New".to_string(), Some(9.0))
        ]
    );
}

#[test]
fn callouts_and_stamps_keep_their_appearance_and_intent_when_edited() {
    use wathaeq_core::NewMark;
    for (kind, text, tag) in [
        (MarkKind::Callout, "راجع الفقرة 2", "/FreeTextCallout"),
        (MarkKind::Stamp, "معتمد", "/Approved"),
        (MarkKind::Stamp, "Draft", "/Draft"),
        (MarkKind::Stamp, "نسخة 42 ✓", "/Custom"),
        (MarkKind::Callout, "محمد ﷺ", "/FreeTextCallout"),
    ] {
        let mut edit = open(&sample());
        let quad = place(edit.base_document(), 0, 70., 80., text, 16.);
        edit.add_label(
            0,
            NewMark {
                kind,
                quads: vec![quad],
                text: text.into(),
                author: "Reviewer".into(),
                date: DATE.into(),
                color: RED,
            },
            16.,
        )
        .unwrap();
        let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
        for key in [tag, "/AP", "/Subtype /Form", "/Font"] {
            assert!(has(&bytes, key), "{key}");
        }
        if kind == MarkKind::Callout {
            assert!(has(&bytes, "/CL") && has(&bytes, "/RD"));
        }
        let mut reopened = open(&bytes);
        let mark = typed(&reopened).remove(0);
        assert_eq!((mark.kind, mark.text.as_str()), (kind, text));
        reopened
            .change_text(mark.id, mark.quads[0], "OK", 16., BLUE, DATE)
            .unwrap();
        let saved = reopened.save_bytes(SaveMode::Incremental).unwrap();
        let after = typed(&open(&saved)).remove(0);
        assert_eq!(
            (after.kind, after.text.as_str(), after.color),
            (kind, "OK", Some(BLUE))
        );
        if kind == MarkKind::Callout {
            assert!(has(&saved[bytes.len()..], "/CL"));
        }
    }
}
