// SPDX-License-Identifier: MPL-2.0
//! Highlights and notes: what is written, what is kept, what is refused.

use std::sync::Arc;
use wathaeq_core::text::SourcePaint;
use wathaeq_core::{
    Document, EditNotice, EditSession, Limits, MarkKind, NewMark, PageSize, Rect, ReviewState,
    SaveMode, SignPicture,
};

/// A small PDF from object bodies 1.., with a classic xref table.
fn pdf(objects: &[&str]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn stream(data: &str) -> String {
    format!("<< /Length {} >>\nstream\n{data}\nendstream", data.len())
}

const FONT: &str = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>";
const PAGES: &str = "<< /Type /Pages /Kids [3 0 R] /Count 1 >>";

fn page(extra: &str) -> String {
    format!(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> /Custom (kept) /UserUnit 1.00000012 {extra} >>"
    )
}

fn simple() -> Vec<u8> {
    let content = stream("BT /F1 20 Tf 40 200 Td (Marked words) Tj ET");
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>",
        PAGES,
        &page(""),
        &content,
        FONT,
    ])
}

fn open(bytes: &[u8]) -> EditSession {
    EditSession::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

fn mark(doc: &Document, page: usize, kind: MarkKind, r: Rect) -> NewMark {
    NewMark {
        kind,
        quads: vec![doc.display_quad(page, r).unwrap()],
        color: [255, 226, 102],
        text: "ملاحظة: check this".into(),
        author: "Reader".into(),
        date: "D:20261223101500Z".into(),
    }
}

const WORD: Rect = Rect {
    x: 40.0,
    y: 80.0,
    w: 70.0,
    h: 24.0,
};

fn contains(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[test]
fn marks_are_appended_as_standard_annotations_and_read_back() {
    let base = simple();
    let mut edit = open(&base);
    let doc = edit.live_document().unwrap();
    for kind in [
        MarkKind::Highlight,
        MarkKind::Underline,
        MarkKind::StrikeOut,
        MarkKind::Note,
    ] {
        edit.add_mark(0, mark(&doc, 0, kind, WORD)).unwrap();
    }
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert!(saved.starts_with(&base), "the original bytes must stay");
    let tail = &saved[base.len()..];
    for needle in [
        "/Subtype /Highlight",
        "/Subtype /Underline",
        "/Subtype /StrikeOut",
        "/Subtype /Text",
        "/QuadPoints",
        "/AP << /N",
        "/BM /Multiply",
        "/Custom (kept)",
        "/UserUnit 1.00000012",
    ] {
        assert!(contains(tail, needle), "missing {needle}");
    }
    // A blend inside a transparency group would not reach the text below.
    assert!(!contains(tail, "/Group"));

    for bytes in [saved, edit.save_bytes(SaveMode::Compact).unwrap()] {
        let again = open(&bytes);
        let (marks, capped) = again.marks();
        assert!(!capped);
        assert_eq!(marks.len(), 4);
        for m in &marks {
            assert_eq!(m.text, "ملاحظة: check this");
            assert_eq!(m.author, "Reader");
            assert_eq!(m.color, Some([255, 226, 102]));
            assert!(m.can_delete && m.can_edit_text && m.can_recolor);
            let shown = again
                .live_document()
                .unwrap()
                .quad_display(0, &m.quads[0])
                .unwrap();
            assert!((shown.x - WORD.x).abs() < 0.1 && (shown.y - WORD.y).abs() < 0.1);
            assert!((shown.w - WORD.w).abs() < 0.1 && (shown.h - WORD.h).abs() < 0.1);
        }
    }
}

#[test]
fn undo_redo_edit_and_delete_leave_nothing_behind() {
    let base = simple();
    let mut edit = open(&base);
    let doc = edit.live_document().unwrap();
    let id = edit
        .add_mark(0, mark(&doc, 0, MarkKind::Highlight, WORD))
        .unwrap();
    assert!(edit.is_dirty());
    assert!(edit
        .edit_mark(id, Some([1, 2, 3]), Some("second\r\nline\u{7}"), "D:2027")
        .unwrap());
    assert!(!edit
        .edit_mark(id, Some([1, 2, 3]), Some("second\nline"), "D:2028")
        .unwrap());
    let (marks, _) = edit.marks();
    assert_eq!(
        (marks[0].color, marks[0].text.as_str()),
        (Some([1, 2, 3]), "second\nline")
    );
    assert!(edit.undo());
    assert_eq!(edit.marks().0[0].color, Some([255, 226, 102]));
    assert!(edit.redo());
    edit.delete_mark(id).unwrap();
    assert!(edit.marks().0.is_empty());
    assert!(edit.delete_mark(id).is_err());
    assert!(edit.save_bytes(SaveMode::Incremental).is_ok());
    while edit.undo() {}
    assert!(!edit.is_dirty());
    assert!(edit.marks().0.is_empty());
    assert!(std::sync::Arc::ptr_eq(
        &edit.live_document().unwrap(),
        edit.base_document()
    ));
}

fn foreign() -> Vec<u8> {
    let content = stream("BT /F1 20 Tf 40 200 Td (Marked words) Tj ET");
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>",
        PAGES,
        &page("/Annots 6 0 R"),
        &content,
        FONT,
        "[7 0 R 8 0 R 9 0 R 10 0 R 11 0 R << /Type /Annot /Subtype /Square /Rect [5 5 50 50] /C [0 0 1] /Contents (direct) >> 12 0 R 13 0 R]",
        // Written around the box, from the bottom left, as the standard's figure shows.
        "<< /Type /Annot /Subtype /Highlight /Rect [40 196 110 220] /QuadPoints [40 196 110 196 110 220 40 220] /C [1 1 0] /CA 0.5 /Contents (old) /RC (<b>old</b>) /T (Someone) /Popup 8 0 R /XYZ_Private [1 2 3] >>",
        "<< /Type /Annot /Subtype /Popup /Rect [200 200 300 280] /Parent 7 0 R >>",
        "<< /Type /Annot /Subtype /Text /Rect [40 196 60 216] /IRT 7 0 R /Contents (a reply) >>",
        "<< /Type /Annot /Subtype /Link /Rect [0 0 40 40] /A << /S /URI /URI (https://example.com) >> >>",
        "<< /Type /Annot /Subtype /VendorThing /Rect [1 1 2 2] /Blob (keep me) >>",
        "<< /Type /Annot /Subtype /Underline /Rect [40 100 90 120] /F 132 /Contents (locked) >>",
        "<< /Type /Annot /Subtype /Text /Rect [0 0 10 10] /IRT 7 0 R /StateModel (Review) /State (Accepted) >>",
    ])
}

#[test]
fn comments_from_other_apps_are_listed_changed_and_deleted_without_losing_anything() {
    let base = foreign();
    let mut edit = open(&base);
    let (marks, _) = edit.marks();
    let texts: Vec<&str> = marks.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["old", "a reply", "direct", "locked"]);
    assert_eq!(marks[0].color, Some([255, 255, 0]));
    let shown = edit
        .live_document()
        .unwrap()
        .quad_display(0, &marks[0].quads[0])
        .unwrap();
    assert!((shown.y - 80.0).abs() < 0.01 && (shown.h - 24.0).abs() < 0.01);
    // Normalized: the first corner is the top left one.
    assert_eq!(marks[0].quads[0][..2], [40.0, 220.0]);
    assert!(!marks[3].can_delete && !marks[3].can_edit_text && !marks[3].can_recolor);
    assert!(edit.delete_mark(marks[3].id).is_err());
    assert!(!marks[2].can_recolor && marks[2].can_edit_text);

    edit.edit_mark(marks[0].id, Some([0, 255, 0]), Some("new"), "D:2027")
        .unwrap();
    edit.edit_mark(marks[2].id, None, Some("direct too"), "D:2027")
        .unwrap();
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    let tail = &saved[base.len()..];
    assert!(contains(tail, "/XYZ_Private [1 2 3]"));
    assert!(contains(tail, "/ca 0.5"));
    assert!(!contains(tail, "/RC"));
    assert!(contains(tail, "/Popup 8 0 R"));
    assert!(contains(tail, "11 0 R"));
    let again = open(&saved);
    let texts: Vec<String> = again.marks().0.into_iter().map(|m| m.text).collect();
    assert_eq!(texts, ["new", "a reply", "direct too", "locked"]);
    assert_eq!(again.marks().0[0].author, "Someone");

    // Deleting takes the pop-up and the reply along, and only those.
    assert_eq!(edit.replies(marks[0].id), [marks[1].id]);
    assert!(edit.replies(marks[1].id).is_empty() && edit.replies(marks[2].id).is_empty());
    edit.delete_mark(marks[0].id).unwrap();
    let left: Vec<String> = edit.marks().0.into_iter().map(|m| m.text).collect();
    assert_eq!(
        left,
        ["direct too", "locked"],
        "the list is what a save keeps"
    );
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    let again = open(&saved);
    let texts: Vec<String> = again.marks().0.into_iter().map(|m| m.text).collect();
    assert_eq!(texts, ["direct too", "locked"]);
    let tail = &saved[base.len()..];
    assert!(contains(tail, "/Annots [10 0 R 11 0 R"));
    assert_eq!(
        again.live_document().unwrap().page_links(0).unwrap().len(),
        1
    );
}

#[test]
fn replies_and_decisions_are_written_as_the_standard_says_and_read_back() {
    let base = foreign();
    let mut edit = open(&base);
    let marks = edit.marks().0;
    // A decision without a name, made by the other app.
    assert_eq!(
        (marks[0].state, marks[0].state_by.as_str()),
        (ReviewState::Accepted, "")
    );
    assert_eq!(
        (marks[0].answers, marks[1].answers),
        (None, Some(marks[0].id))
    );
    let date = "D:20261223101500Z";

    // An answer to a reply joins the thread. So does one to a comment without an object number.
    let second = edit
        .add_reply(marks[1].id, "نعم\r\nyes", " سارة ", date)
        .unwrap();
    edit.add_reply(marks[2].id, "inside", "", date).unwrap();
    assert!(edit
        .set_review_state(marks[2].id, ReviewState::Completed, "Sara", date)
        .unwrap());
    // The same person deciding the same again changes nothing.
    assert!(!edit
        .set_review_state(marks[2].id, ReviewState::Completed, "Sara", date)
        .unwrap());
    // On a locked comment as well: it is not changed.
    edit.add_reply(marks[3].id, "to locked", "", date).unwrap();
    // On a comment that is itself new, with an answer.
    let doc = edit.live_document().unwrap();
    let own = edit
        .add_mark(0, mark(&doc, 0, MarkKind::Note, WORD))
        .unwrap();
    edit.add_reply(own, "own", "Sara", date).unwrap();
    edit.set_review_state(own, ReviewState::Rejected, "Sara", date)
        .unwrap();
    let order = [
        "old",
        "a reply",
        "نعم\nyes",
        "direct",
        "inside",
        "locked",
        "to locked",
        "ملاحظة: check this",
        "own",
    ];
    let check = |edit: &EditSession| {
        let marks = edit.marks().0;
        let texts: Vec<&str> = marks.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(texts, order);
        assert_eq!(marks[2].author, "سارة");
        assert_eq!(marks[2].answers, Some(marks[0].id));
        assert!(marks[2].can_edit_text && marks[2].can_delete && !marks[2].can_recolor);
        assert_eq!(
            (marks[3].state, marks[3].state_by.as_str()),
            (ReviewState::Completed, "Sara")
        );
        assert_eq!(marks[6].answers, Some(marks[5].id));
        assert_eq!(
            (marks[7].state, marks[8].answers),
            (ReviewState::Rejected, Some(marks[7].id))
        );
    };
    check(&edit);

    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert!(saved.starts_with(&base));
    let tail = &saved[base.len()..];
    assert!(contains(tail, "/IRT 7 0 R") && contains(tail, "/RT /R") && contains(tail, "/F 28"));
    assert!(contains(tail, "/StateModel (Review)") && contains(tail, "/State (Completed)"));
    assert!(contains(tail, "(Completed set by Sara)") && contains(tail, "/F 30"));
    check(&open(&saved));
    check(&open(&edit.save_bytes(SaveMode::Compact).unwrap()));
    assert!(
        open(&saved)
            .live_document()
            .unwrap()
            .page_links(0)
            .unwrap()
            .len()
            == 1
    );

    // A second decision answers the first one of the same person, and is the one that counts.
    let mut again = open(&saved);
    let id = again.marks().0[3].id;
    again
        .set_review_state(id, ReviewState::None, "Sara", date)
        .unwrap();
    let marks = again.marks().0;
    assert_eq!(
        (marks[3].state, marks[3].state_by.as_str()),
        (ReviewState::None, "")
    );
    let twice = again.save_bytes(SaveMode::Incremental).unwrap();
    assert_eq!(open(&twice).marks().0[3].state, ReviewState::None);
    // Taken back before saving: nothing of it is written.
    again
        .set_review_state(id, ReviewState::Accepted, "Sara", date)
        .unwrap();
    again
        .set_review_state(id, ReviewState::Completed, "Sara", date)
        .unwrap();
    assert_eq!(again.marks().0[3].state, ReviewState::Completed);
    let tail = again.save_bytes(SaveMode::Incremental).unwrap()[saved.len()..].to_vec();
    assert!(!contains(&tail, "/StateModel"));

    // A comment takes every reply along, old and new, and the decisions about it.
    assert_eq!(edit.replies(edit.marks().0[0].id).len(), 2);
    assert_eq!(edit.replies(own).len(), 1);
    edit.delete_mark(second).unwrap();
    assert!(edit.undo());
    check(&edit);
    for id in [edit.marks().0[0].id, own] {
        edit.delete_mark(id).unwrap();
    }
    let texts: Vec<String> = edit.marks().0.into_iter().map(|m| m.text).collect();
    assert_eq!(texts, order[3..7]);
    let left = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
    let texts: Vec<String> = left.marks().0.into_iter().map(|m| m.text).collect();
    assert_eq!(texts, order[3..7]);
    while edit.undo() {}
    assert_eq!(edit.save_bytes(SaveMode::Incremental).unwrap(), base);
}

#[test]
fn strange_answers_never_hide_a_comment() {
    let note =
        |n: &str| format!("<< /Type /Annot /Subtype /Text /Rect [0 0 20 20] /Contents (c) {n} >>");
    let content = stream("BT /F1 20 Tf 40 200 Td (Marked words) Tj ET");
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        PAGES.into(),
        page("/Annots [6 0 R 7 0 R 8 0 R 9 0 R 10 0 R 11 0 R 12 0 R]"),
        content,
        FONT.into(),
    ];
    for answers in [
        "/IRT 7 0 R",
        "/IRT 6 0 R",
        "/IRT 8 0 R",
        "/IRT 99 0 R",
        "/IRT 3 0 R",
        // Only grouped with another, not an answer to it.
        "/IRT 9 0 R /RT /Group",
        "/IRT 9 0 R /StateModel (Marked) /State (Marked)",
    ] {
        objects.push(note(answers));
    }
    let objects: Vec<&str> = objects.iter().map(String::as_str).collect();
    let mut edit = open(&pdf(&objects));
    let marks = edit.marks().0;
    assert_eq!(marks.len(), 6);
    assert!(marks
        .iter()
        .all(|m| m.answers.is_none() && m.state == ReviewState::None));
    edit.add_reply(marks[0].id, "r", "", "").unwrap();
    let again = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
    assert_eq!(again.marks().0.len(), 7);
}

#[test]
fn a_decision_about_a_new_reply_can_be_saved() {
    let mut edit = open(&foreign());
    let first = edit.marks().0[0].id;
    let date = "D:20261223101500Z";
    let reply = edit.add_reply(first, "done", "Sara", date).unwrap();
    assert!(edit
        .set_review_state(reply, ReviewState::Completed, "Sara", date)
        .unwrap());
    edit.live_document().unwrap();
    for mode in [SaveMode::Incremental, SaveMode::Compact] {
        let again = open(&edit.save_bytes(mode).unwrap());
        let mark = again
            .marks()
            .0
            .into_iter()
            .find(|m| m.text == "done")
            .unwrap();
        assert_eq!(mark.state, ReviewState::Completed);
    }
}

#[test]
fn a_decision_is_recorded_under_the_name_of_who_made_it() {
    let date = "D:20261223101500Z";
    let mut edit = open(&foreign());
    let id = edit.marks().0[0].id;
    let said = |edit: &EditSession| {
        let mark = edit.marks().0.remove(0);
        (mark.state, mark.state_by)
    };
    assert!(edit
        .set_review_state(id, ReviewState::Accepted, "Omar", date)
        .unwrap());
    let mut edit = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
    let id = edit.marks().0[0].id;
    assert!(!edit
        .set_review_state(id, ReviewState::Accepted, "Omar", date)
        .unwrap());
    for state in [ReviewState::Rejected, ReviewState::Accepted] {
        assert!(edit.set_review_state(id, state, " Sara ", date).unwrap());
        assert_eq!(said(&edit), (state, "Sara".into()));
    }
    let again = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
    assert_eq!(said(&again), (ReviewState::Accepted, "Sara".into()));
    // A canceled comment is written the way the standard spells it.
    assert!(edit
        .set_review_state(id, ReviewState::Cancelled, "Sara", date)
        .unwrap());
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert!(contains(&saved, "/State (Cancelled)"));
    assert_eq!(said(&open(&saved)), (ReviewState::Cancelled, "Sara".into()));
}

#[test]
fn taking_a_decision_back_leaves_those_of_others() {
    let date = "D:20261223101500Z";
    let mut edit = open(&foreign());
    let id = edit.marks().0[2].id;
    let said = |edit: &EditSession| {
        let mark = edit.marks().0.remove(2);
        (mark.state, mark.state_by)
    };
    let omar = (ReviewState::Accepted, "Omar".to_string());
    assert!(edit
        .set_review_state(id, ReviewState::Accepted, "Omar", date)
        .unwrap());
    // Both before anything is saved, and with Omar's in the file.
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    for mut edit in [edit, open(&saved)] {
        let id = edit.marks().0[2].id;
        assert!(!edit
            .set_review_state(id, ReviewState::None, "Sara", date)
            .unwrap());
        assert!(edit
            .set_review_state(id, ReviewState::Accepted, "Sara", date)
            .unwrap());
        let both = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
        assert_eq!(said(&both), (ReviewState::Accepted, "Sara".into()));
        // Sara takes it back, at once or after saving.
        for mut edit in [edit, both] {
            let id = edit.marks().0[2].id;
            assert!(edit
                .set_review_state(id, ReviewState::None, "Sara", date)
                .unwrap());
            assert_eq!(said(&edit), omar);
            assert_eq!(
                said(&open(&edit.save_bytes(SaveMode::Incremental).unwrap())),
                omar
            );
            assert_eq!(
                said(&open(&edit.save_bytes(SaveMode::Compact).unwrap())),
                omar
            );
        }
    }
}

#[test]
fn what_the_list_shows_is_what_a_save_keeps() {
    let text = |more: &str| format!("<< /Type /Annot /Subtype /Text /Rect [0 0 20 20] {more} >>");
    let content = stream("BT /F1 20 Tf 40 200 Td (Marked words) Tj ET");
    let bytes = pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>",
        PAGES,
        &page("/Annots [6 0 R 7 0 R 8 0 R 9 0 R 10 0 R 11 0 R 12 0 R 13 0 R]"),
        &content,
        FONT,
        &text("/Contents (first)"),
        &text("/IRT 6 0 R /StateModel (Review) /State (Accepted)"),
        &text("/IRT 7 0 R /Contents (to the decision)"),
        &text("/IRT 6 0 R /F 2 /Contents (hidden)"),
        &text("/IRT 9 0 R /Contents (to the hidden one)"),
        // About the hidden comment, not about the first one.
        &text("/IRT 9 0 R /StateModel (Review) /State (Rejected)"),
        &text("/IRT 6 0 R /RT /Group /Contents (grouped)"),
        &text("/Contents (other)"),
    ]);
    let texts = |edit: &EditSession| -> Vec<String> {
        edit.marks().0.into_iter().map(|m| m.text).collect()
    };
    let mut edit = open(&bytes);
    let marks = edit.marks().0;
    let shown = [
        "first",
        "to the decision",
        "to the hidden one",
        "grouped",
        "other",
    ];
    assert_eq!(texts(&edit), shown);
    assert_eq!(marks[0].state, ReviewState::Accepted);
    assert!(marks[1..3].iter().all(|m| m.answers == Some(marks[0].id)));
    for (i, m) in marks.iter().enumerate() {
        let reply = edit
            .add_reply(m.id, &format!("new {i}"), "Sara", "")
            .unwrap();
        edit.set_review_state(m.id, ReviewState::Rejected, "Sara", "")
            .unwrap();
        edit.set_review_state(reply, ReviewState::Completed, "Sara", "")
            .unwrap();
    }
    assert_eq!(texts(&edit).len(), 10);
    assert_eq!(
        texts(&open(&edit.save_bytes(SaveMode::Incremental).unwrap())),
        texts(&edit)
    );
    assert_eq!(edit.replies(marks[0].id).len(), 7);
    edit.delete_mark(marks[0].id).unwrap();
    assert_eq!(texts(&edit), ["other", "new 4"]);
    for mode in [SaveMode::Incremental, SaveMode::Compact] {
        assert_eq!(
            texts(&open(&edit.save_bytes(mode).unwrap())),
            ["other", "new 4"]
        );
    }
    assert!(edit.undo());
    assert_eq!(texts(&edit).len(), 10);
}

#[test]
fn turned_and_cropped_pages_put_marks_where_they_are_seen() {
    for rotate in [0, 90, 180, 270] {
        let content = stream("BT /F1 20 Tf 60 200 Td (Marked words) Tj ET");
        let bytes = pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            PAGES,
            &page(&format!("/CropBox [30 20 330 280] /Rotate {rotate}")),
            &content,
            FONT,
        ]);
        let mut edit = open(&bytes);
        let doc = edit.live_document().unwrap();
        edit.add_mark(0, mark(&doc, 0, MarkKind::Highlight, WORD))
            .unwrap();
        edit.add_mark(0, mark(&doc, 0, MarkKind::Note, WORD))
            .unwrap();
        for m in edit.marks().0 {
            let r = edit
                .live_document()
                .unwrap()
                .quad_display(0, &m.quads[0])
                .unwrap();
            assert!(
                (r.x - WORD.x).abs() < 0.01
                    && (r.y - WORD.y).abs() < 0.01
                    && (r.w - WORD.w).abs() < 0.01
                    && (r.h - WORD.h).abs() < 0.01,
                "{rotate}: {r:?}"
            );
        }
    }
}

#[test]
fn marks_follow_their_pages_and_blank_pages_can_be_marked() {
    let mut edit = open(&simple());
    let doc = edit.live_document().unwrap();
    edit.add_mark(0, mark(&doc, 0, MarkKind::Highlight, WORD))
        .unwrap();
    edit.insert_blank_pages(0, 1, PageSize::A4).unwrap();
    assert_eq!(edit.marks().0[0].page, 1);
    let doc = edit.live_document().unwrap();
    edit.add_mark(0, mark(&doc, 0, MarkKind::Note, WORD))
        .unwrap();
    edit.rotate_pages(&[1], 90).unwrap();
    for mode in [SaveMode::Incremental, SaveMode::Compact] {
        let again = open(&edit.save_bytes(mode).unwrap());
        let (marks, _) = again.marks();
        assert_eq!(again.page_count(), 2);
        let kinds: Vec<_> = marks.iter().map(|m| (m.page, m.kind)).collect();
        assert_eq!(kinds, [(0, MarkKind::Note), (1, MarkKind::Highlight)]);
    }
    edit.delete_pages(&[1]).unwrap();
    assert_eq!(edit.marks().0.len(), 1);
    assert!(edit.undo());
    assert_eq!(edit.marks().0.len(), 2);
}

#[test]
fn a_file_saved_many_times_still_opens_with_every_mark() {
    let mut bytes = simple();
    for i in 0..40 {
        let mut edit = EditSession::open(bytes, Limits::attachment()).unwrap();
        let doc = edit.live_document().unwrap();
        let mut m = mark(&doc, 0, MarkKind::Highlight, WORD);
        m.text = format!("{i}");
        edit.add_mark(0, m).unwrap();
        bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    }
    let marks = EditSession::open(bytes, Limits::attachment())
        .unwrap()
        .marks()
        .0;
    let texts: Vec<String> = marks.into_iter().map(|m| m.text).collect();
    assert_eq!(texts, (0..40).map(|i| i.to_string()).collect::<Vec<_>>());
}

#[test]
fn a_damaged_file_is_marked_in_a_repaired_copy() {
    let mut bytes = foreign();
    let at = bytes.windows(9).rposition(|w| w == b"startxref").unwrap();
    bytes.truncate(at);
    bytes.extend_from_slice(b"startxref\n99999999\n%%EOF\n");
    let Ok(mut edit) = EditSession::open(bytes, Limits::standalone()) else {
        panic!("this damaged file opens for reading");
    };
    let doc = edit.live_document().unwrap();
    edit.add_mark(0, mark(&doc, 0, MarkKind::Highlight, WORD))
        .unwrap();
    assert!(edit.was_repaired());
    let again = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
    assert_eq!(again.marks().0.len(), 5);
    assert!(edit.undo());
    assert_eq!(edit.marks().0.len(), 4);
}

#[test]
fn certified_files_say_what_the_author_allows() {
    for (params, level) in [("/P 1", 1), ("/P 2", 2), ("/P 3", 3), ("", 2)] {
        let content = stream("BT /F1 20 Tf 40 200 Td (Marked words) Tj ET");
        let sig = format!(
            "<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /adbe.pkcs7.detached /Contents <3000> \
             /ByteRange [0 0 0 0] /Reference [<< /Type /SigRef /TransformMethod /DocMDP \
             /TransformParams << /Type /TransformParams {params} >> >>] >>"
        );
        let bytes = pdf(&[
            "<< /Type /Catalog /Pages 2 0 R /Perms << /DocMDP 6 0 R >> >>",
            PAGES,
            &page(""),
            &content,
            FONT,
            &sig,
        ]);
        let edit = open(&bytes);
        assert_eq!(edit.comment_notice(), EditNotice::Certified(level));
        assert!(!edit.comment_notice().is_refusal());
    }
    assert_eq!(open(&simple()).comment_notice(), EditNotice::Free);
}

#[test]
fn a_highlight_keeps_the_page_ready_for_dark_reading() {
    let mut edit = open(&simple());
    let doc = edit.live_document().unwrap();
    assert!(!doc.page_text(0).unwrap().complex_paint);
    edit.add_mark(0, mark(&doc, 0, MarkKind::Highlight, WORD))
        .unwrap();
    let live = edit.live_document().unwrap();
    let text = live.page_text(0).unwrap();
    assert!(!text.complex_paint);
    assert_eq!(text.text, doc.page_text(0).unwrap().text);
    let fill = text
        .paints
        .iter()
        .position(|(_, p)| matches!(p, SourcePaint::Fill([255, 226, 102])))
        .expect("the band is recorded");
    let first = text
        .paints
        .iter()
        .position(|(_, p)| matches!(p, SourcePaint::Text(_)))
        .unwrap();
    assert!(fill <= first, "the band lies beneath the letters");
}

#[test]
fn nothing_is_marked_without_an_area_or_page() {
    let mut edit = open(&simple());
    let doc = edit.live_document().unwrap();
    let good = mark(&doc, 0, MarkKind::Highlight, WORD);
    assert!(edit.add_mark(7, good.clone()).is_err());
    let mut bad = good.clone();
    bad.quads.clear();
    assert!(edit.add_mark(0, bad).is_err());
    let mut bad = good.clone();
    bad.quads[0][3] = f64::NAN;
    assert!(edit.add_mark(0, bad).is_err());
    let mut bad = good;
    bad.kind = MarkKind::Other;
    assert!(edit.add_mark(0, bad).is_err());
    assert!(!edit.is_dirty() && !edit.can_undo());
}

const HAND: &[u8] = include_bytes!("../../wathaeq-slint/assets/fonts/ArefRuqaa-Regular.ttf");

fn drawn() -> Arc<SignPicture> {
    Arc::new(
        SignPicture::Drawn {
            strokes: vec![
                vec![(10., 40.), (30., 10.), (50., 50.), (90., 20.)],
                vec![(f32::NAN, 1.)],
                vec![(100., 30.)],
            ],
            width: 2.4,
            ink: [31, 63, 168],
        }
        .checked()
        .unwrap(),
    )
}

fn typed(text: &str) -> wathaeq_core::Result<SignPicture> {
    SignPicture::Typed {
        text: text.into(),
        font: HAND.into(),
        ink: [0; 3],
    }
    .checked()
}

/// Two by one pixels, half clear.
fn png() -> Vec<u8> {
    wathaeq_core::encode_png(2, 1, &[255, 0, 0, 255, 0, 0, 0, 0]).unwrap()
}

#[test]
fn every_kind_of_signature_is_placed_saved_moved_and_kept() {
    let arts = [
        drawn(),
        Arc::new(typed("  Sara Haddad\n").unwrap()),
        Arc::new(typed("سارة حدّاد").unwrap()),
        Arc::new(SignPicture::image(png(), Limits::standalone()).unwrap()),
    ];
    for art in arts {
        // Kept for next time, it is the same signature.
        let font: Arc<[u8]> = HAND.into();
        let kept = SignPicture::from_bytes(&art.to_bytes(), &font, Limits::standalone()).unwrap();
        assert!(kept == *art);
        let (w, h) = art.size().unwrap();
        assert!(w > 1.0 && h >= 1.0);
        assert!(Document::open(
            art.page(Limits::standalone()).unwrap(),
            Limits::standalone()
        )
        .is_ok());

        let base = simple();
        let mut edit = open(&base);
        let doc = edit.live_document().unwrap();
        let quad = doc.display_quad(0, WORD).unwrap();
        let id = edit
            .add_signature(0, quad, Arc::clone(&art), "Reader", "D:20261223101500Z")
            .unwrap();
        let mark = edit.marks().0.remove(0);
        assert!(mark.can_move && !mark.can_recolor && mark.kind == MarkKind::Signature);

        // Saved, opened again, moved, saved once more: only ever added to the end.
        let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
        assert!(saved.starts_with(&base));
        assert!(contains(&saved[base.len()..], "/Subtype /Stamp"));
        for word in ["/ByteRange", "/FT /Sig"] {
            assert!(
                !contains(&saved[base.len()..], word),
                "it is only a picture"
            );
        }
        let mut again = open(&saved);
        let mark = again.marks().0.remove(0);
        assert!(mark.can_move && mark.kind == MarkKind::Signature);
        let to = Rect {
            x: 200.0,
            y: 100.0,
            w: 140.0,
            h: 48.0,
        };
        let quad = doc.display_quad(0, to).unwrap();
        assert!(again.move_mark(mark.id, quad, "D:2027").unwrap());
        assert!(!again.move_mark(mark.id, quad, "D:2028").unwrap());
        let twice = again.save_bytes(SaveMode::Incremental).unwrap();
        assert!(twice.starts_with(&saved));
        let last = open(&twice);
        let mark = last.marks().0.remove(0);
        let r = last
            .live_document()
            .unwrap()
            .quad_display(0, &mark.quads[0])
            .unwrap();
        assert!((r.x - 200.0).abs() < 0.1 && (r.y - 100.0).abs() < 0.1);
        assert!((r.w - 140.0).abs() < 0.1 && (r.h - 48.0).abs() < 0.1);
        assert!(again.undo());
        assert!(!again.is_dirty());

        edit.delete_mark(id).unwrap();
        assert!(edit.marks().0.is_empty());
    }
}

#[test]
fn an_empty_or_unwritable_signature_is_refused() {
    assert!(typed(" \n ").is_err());
    assert!(typed("署名").is_err(), "the font has no such letters");
    let nothing = SignPicture::Drawn {
        strokes: vec![vec![], vec![(f32::INFINITY, 0.)]],
        width: 2.0,
        ink: [0; 3],
    };
    assert!(nothing.checked().is_err());
    assert!(SignPicture::image(b"not a picture".to_vec(), Limits::standalone()).is_err());
    let font: Arc<[u8]> = HAND.into();
    for bytes in [
        &b""[..],
        b"wathaeq-signature 1 drawn",
        b"wathaeq-signature 1 drawn 1 2 3 x\n1 2",
        b"wathaeq-signature 1 drawn 1 2 3 2\n1 two",
        b"wathaeq-signature 1 image\nbroken",
        b"wathaeq-signature 9 typed 1 2 3\nSara",
    ] {
        assert!(SignPicture::from_bytes(bytes, &font, Limits::standalone()).is_err());
    }
}

#[test]
fn a_photo_taken_sideways_stands_upright() {
    let plain = wathaeq_core::encode_jpeg(16, 8, &[200; 16 * 8 * 4], 90).unwrap();
    for (big, turn, size) in [
        (true, 6, (8., 16.)),
        (false, 8, (8., 16.)),
        (true, 3, (16., 8.)),
    ] {
        let mut exif = b"Exif\0\0".to_vec();
        let n16 = |v: u16| {
            if big {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let n32 = |v: u32| {
            if big {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        exif.extend(if big { b"MM" } else { b"II" });
        exif.extend(n16(42));
        exif.extend(n32(8));
        exif.extend(n16(1));
        exif.extend(n16(0x0112));
        exif.extend(n16(3));
        exif.extend(n32(1));
        exif.extend(n16(turn));
        exif.extend([0; 6]);
        let mut photo = plain[..2].to_vec();
        photo.extend([0xFF, 0xE1]);
        photo.extend((exif.len() as u16 + 2).to_be_bytes());
        photo.extend(exif);
        photo.extend(&plain[2..]);
        let art = SignPicture::image(photo, Limits::standalone()).unwrap();
        assert_eq!(art.size().unwrap(), size);
    }
    let art = SignPicture::image(plain, Limits::standalone()).unwrap();
    assert_eq!(art.size().unwrap(), (16., 8.));
}

/// A signature as other apps export it: black ink, clear everywhere else.
fn clear_png(w: u32, h: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for x in 0..w {
        let y = h / 2 + (x % 40);
        rgba[((y * w + x) * 4 + 3) as usize] = 255;
    }
    wathaeq_core::encode_png(w, h, &rgba).unwrap()
}

#[test]
fn a_page_with_a_clear_signature_picture_still_opens() {
    let art = Arc::new(SignPicture::image(clear_png(1000, 400), Limits::attachment()).unwrap());
    let preview = Document::open(
        art.page(Limits::attachment()).unwrap(),
        Limits::attachment(),
    )
    .unwrap();
    let base = simple();
    let mut edit = open(&base);
    let quad = edit.live_document().unwrap().display_quad(0, WORD).unwrap();
    edit.add_signature(0, quad, art, "", "").unwrap();
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    let saved = Document::open(saved, Limits::standalone()).unwrap();
    for doc in [&preview, &saved] {
        let page = &doc.raw_pdf().pages()[0];
        let report = wathaeq_core::preflight_page(page, doc.limits(), None).unwrap();
        assert!(!report.has_render_violation(), "{:?}", report.violations);
    }
}

#[test]
fn a_signature_keeps_its_shape_when_moved_on_a_page_turned_later() {
    for turn in [90, 180, 270] {
        let mut edit = open(&simple());
        let quad = edit.live_document().unwrap().display_quad(0, WORD).unwrap();
        let id = edit.add_signature(0, quad, drawn(), "", "").unwrap();
        edit.rotate_pages(&[0], turn).unwrap();
        let doc = edit.live_document().unwrap();
        let seen = doc.quad_display(0, &edit.marks().0[0].quads[0]).unwrap();
        let to = Rect {
            x: seen.x + 5.0,
            ..seen
        };
        let quad = doc.display_quad(0, to).unwrap();
        let before = edit.marks().0[0].quads[0];
        assert!(edit.move_mark(id, quad, "").unwrap());
        let after = edit.marks().0[0].quads[0];
        // The line of writing runs the same way on the paper, and is as long.
        for i in 0..2 {
            let along = |q: &wathaeq_core::Quad| q[i + 2] - q[i];
            assert!((along(&before) - along(&after)).abs() < 0.1, "{turn}");
        }
    }
}

#[test]
fn a_large_picture_is_made_smaller_and_keeps_its_ink() {
    let art = SignPicture::image(clear_png(4000, 1200), Limits::attachment()).unwrap();
    let SignPicture::Image { image, .. } = &art else {
        panic!("a picture");
    };
    assert_eq!((image.width, image.height), (1334, 400));
    assert!(image.pixels.iter().all(|v| *v == 0));
    let alpha = image.alpha.as_ref().unwrap();
    assert!(alpha.iter().any(|a| *a > 60) && alpha.contains(&0));
}

#[test]
fn exchange_keeps_geometry_unicode_and_undo_across_reopen() {
    use wathaeq_core::marks::exchange::{export, import};
    let base = simple();
    let mut source = open(&base);
    let doc = source.live_document().unwrap();
    for kind in [
        MarkKind::Note,
        MarkKind::Highlight,
        MarkKind::Underline,
        MarkKind::StrikeOut,
    ] {
        let mut m = mark(&doc, 0, kind, WORD);
        m.author = "A & \"B\"".into();
        m.text.push_str("\n<طلب>");
        source.add_mark(0, m).unwrap();
    }
    for fdf in [false, true] {
        let bytes = export(&source, &source.marks().0, fdf).unwrap().bytes;
        let mut target = open(&base);
        assert_eq!(import(&mut target, &bytes).unwrap(), 4);
        assert_eq!(import(&mut target, &bytes).unwrap(), 0);
        target.undo();
        assert!(target.marks().0.is_empty());
        target.redo();
        let mut saved = open(&target.save_bytes(SaveMode::Incremental).unwrap());
        assert_eq!(import(&mut saved, &bytes).unwrap(), 0);
        for (a, b) in source.marks().0.iter().zip(saved.marks().0) {
            assert_eq!(
                (&a.kind, &a.text, &a.author, a.color),
                (&b.kind, &b.text, &b.author, b.color)
            );
            assert_eq!(a.quads, b.quads);
        }
    }
}

#[test]
fn adobe_namespace_and_bad_batches() {
    use wathaeq_core::marks::exchange::import;
    let mut target = open(&simple());
    let xfdf = r#"<xfdf xmlns="http://ns.adobe.com/xfdf/"><annots><text page="0" rect="1,2,21,22" title="ليلى"><contents>A &amp; B</contents><popup/></text></annots></xfdf>"#;
    for bad in [
        xfdf.replace("21", "NaN"),
        xfdf.replace("</annots>", r#"<text page="999" rect="1,2,3,4"/></annots>"#),
        "<html/>".into(),
    ] {
        assert!(import(&mut target, bad.as_bytes()).is_err());
        assert!(target.marks().0.is_empty());
    }
    assert_eq!(import(&mut target, xfdf.as_bytes()).unwrap(), 1);
    assert_eq!(target.marks().0[0].text, "A & B");
    assert_eq!(target.marks().0[0].author, "ليلى");
}

#[test]
fn refused_batch_preserves_the_previous_redo_branch() {
    let mut edit = open(&simple());
    let doc = edit.live_document().unwrap();
    let make = || mark(&doc, 0, MarkKind::Highlight, WORD);
    let original = edit.add_mark(0, make()).unwrap();
    let revision = edit.revision();
    assert!(edit.undo());
    assert!(edit.add_marks(vec![(0, make()), (1, make())]).is_err());
    assert!(!edit.is_dirty() && edit.marks().0.is_empty());
    assert!(edit.redo());
    assert_eq!(edit.revision(), revision);
    assert_eq!(edit.marks().0[0].id, original);
    assert!(!edit.redo());
}
