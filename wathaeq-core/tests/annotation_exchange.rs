// SPDX-License-Identifier: MPL-2.0
//! Replies, pen marks, shapes and stamps in XFDF, FDF and W3C Web Annotations: nothing that a
//! format can carry gets lost, and what it cannot carry is counted.
#![cfg(feature = "write-text")]

use std::collections::BTreeSet;
use wathaeq_core::marks::{
    exchange::{export, export_session, export_web, export_web_session, import, Export},
    Drawing, Mark, MarkId, Measurement, Unit, MAX_LISTED_MARKS,
};
use wathaeq_core::{
    untypable_letters, EditSession, Limits, MarkKind, NewMark, Quad, ReviewState, SaveMode,
};

const DATE: &str = "D:20261230101500Z";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Format {
    Xfdf,
    Fdf,
    Web,
}
const FORMATS: [Format; 3] = [Format::Xfdf, Format::Fdf, Format::Web];
const SAVES: [SaveMode; 2] = [SaveMode::Incremental, SaveMode::Compact];

fn pdf(objects: &[&str]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let (xref, size) = (out.len(), objects.len() + 1);
    out.extend_from_slice(
        format!("xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n")
            .as_bytes(),
    );
    out
}

fn blank() -> Vec<u8> {
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] >>",
    ])
}

/// A page as other apps leave it after a review.
fn reviewed() -> Vec<u8> {
    pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [4 0 R 5 0 R 6 0 R 7 0 R \
         8 0 R 9 0 R 10 0 R 11 0 R 12 0 R 13 0 R 14 0 R 15 0 R 16 0 R 17 0 R] >>",
        "<< /Type /Annot /Subtype /Text /NM (note-1) /Rect [20 250 40 270] /C [1 0.5 0] \
         /T (Sara) /M (D:20261230101500Z) /Contents (Check <this> & that) >>",
        "<< /Type /Annot /Subtype /Text /NM (reply-1) /IRT 4 0 R /RT /R /Rect [20 250 40 270] \
         /T (Omar) /M (D:20261230111500Z) /Contents (Done) >>",
        "<< /Type /Annot /Subtype /Text /NM (reply-2) /IRT 5 0 R /Rect [20 250 40 270] \
         /T (Sara) /M (D:20261230121500Z) /Contents (Thanks) >>",
        "<< /Type /Annot /Subtype /Text /NM (state-1) /IRT 4 0 R /F 30 /Rect [20 250 40 270] \
         /T (Omar) /StateModel (Review) /State (Accepted) /Contents (Accepted set by Omar) >>",
        "<< /Type /Annot /Subtype /Highlight /NM (high-1) /Rect [50 200 150 220] /C [1 1 0] \
         /QuadPoints [50 220 150 220 50 200 150 200] /T (Sara) /Contents () >>",
        "<< /Type /Annot /Subtype /Underline /NM (under-1) /Rect [50 170 150 190] /C [0 0 1] \
         /QuadPoints [50 190 150 190 50 170 150 170] /T (Sara) /Contents (Why?) >>",
        "<< /Type /Annot /Subtype /StrikeOut /NM (strike-1) /Rect [50 140 150 160] /C [1 0 0] \
         /QuadPoints [50 160 150 160 50 140 150 140] /T (Sara) /Contents (Drop) >>",
        // Two strokes, and an answer to them.
        "<< /Type /Annot /Subtype /Ink /NM (ink-1) /Rect [200 200 260 240] /C [0 0.4 0.8] \
         /InkList [[202 202 220.125 230.5 240 210] [245 212 258 238]] /BS << /W 2 >> /CA 0.5 \
         /T (Sara) /M (D:20261230101500Z) /Contents (Here) >>",
        "<< /Type /Annot /Subtype /Text /NM (reply-3) /IRT 11 0 R /Rect [200 200 260 240] \
         /T (Omar) /M (D:20261230131500Z) /Contents (Which one?) >>",
        "<< /Type /Annot /Subtype /Square /NM (square-1) /Rect [280 200 340 240] /C [1 0 0] \
         /IC [1 1 0.8] /BS << /W 2 >> /RD [1 1 1 1] /T (Sara) /Contents () >>",
        "<< /Type /Annot /Subtype /Circle /NM (circle-1) /Rect [280 140 340 180] /C [1 0 0] \
         /T (Sara) /Contents (Round) >>",
        "<< /Type /Annot /Subtype /Line /NM (line-1) /Rect [195 135 265 185] /C [0 0 0] \
         /L [200 140 260 180] /LE [/None /OpenArrow] /T (Sara) /Contents (There) >>",
        "<< /Type /Annot /Subtype /Polygon /NM (poly-1) /Rect [49 49 101 101] /C [0 0.6 0] \
         /Vertices [50 50 100 50 75 100] /T (Sara) /Contents (Triangle) >>",
        "<< /Type /Annot /Subtype /Stamp /NM (stamp-1) /Name /Approved /Rect [200 40 320 80] \
         /C [0 0.5 0] /T (Sara) /M (D:20261230101500Z) >>",
    ])
}

fn open(bytes: &[u8]) -> EditSession {
    EditSession::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

fn share(edit: &EditSession, format: Format) -> Export {
    let rows = edit.marks().0;
    match format {
        Format::Xfdf => export_session(edit, &rows, false),
        Format::Fdf => export_session(edit, &rows, true),
        Format::Web => export_web_session(edit, &rows),
    }
    .unwrap()
}

/// Kind, words, author, date and place in the list of the comment that it answers.
type Seen = (MarkKind, String, String, String, Option<usize>);

fn seen(edit: &EditSession) -> Vec<Seen> {
    let rows = edit.marks().0;
    let place = |id: MarkId| rows.iter().position(|m| m.id == id).unwrap();
    rows.iter()
        .map(|m| {
            let to = m.answers.map(place);
            (m.kind, m.text.clone(), m.author.clone(), m.date.clone(), to)
        })
        .collect()
}

/// The name of every annotation with the one that it answers.
fn names(bytes: &[u8], format: Format) -> BTreeSet<(String, String)> {
    let text = std::str::from_utf8(bytes).unwrap();
    let between = |all: &str, before: &str, after: &str| {
        let rest = all.split_once(before).map(|(_, rest)| rest);
        rest.and_then(|rest| Some(rest.split_once(after)?.0.to_owned()))
            .unwrap_or_default()
    };
    match format {
        Format::Xfdf => text
            .split(" page=")
            .skip(1)
            .map(|a| {
                (
                    between(a, " name=\"", "\""),
                    between(a, " inreplyto=\"", "\""),
                )
            })
            .collect(),
        Format::Fdf => text
            .split("/Type /Annot")
            .skip(1)
            .map(|a| (between(a, "/NM <", ">"), between(a, "/IRT <", ">")))
            .collect(),
        Format::Web => {
            let page: serde_json::Value = serde_json::from_slice(bytes).unwrap();
            let items = page["items"].as_array().unwrap().iter();
            let id = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_owned();
            items.map(|i| (id(&i["id"]), id(&i["target"]))).collect()
        }
    }
}

fn near(a: &[f64], b: &[f64]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.05)
}

/// The path of the pen mark in the saved file.
fn ink(edit: &EditSession) -> Vec<Vec<f64>> {
    use hayro_syntax::object::{Array, Dict};
    let doc = edit.live_document().unwrap();
    let annots = doc.raw_pdf().pages()[0]
        .raw()
        .get::<Array<'_>>(b"Annots")
        .unwrap();
    let list = annots
        .filter_iter::<Dict<'_>>()
        .find_map(|d| d.get::<Array<'_>>(b"InkList"))
        .unwrap();
    list.iter::<Array<'_>>()
        .map(|stroke| stroke.iter::<f64>().collect())
        .collect()
}

#[test]
fn a_whole_review_survives_two_round_trips_in_each_format() {
    let source = open(&reviewed());
    let rows = source.marks().0;
    assert_eq!(rows.len(), 13);
    for format in FORMATS {
        let first = share(&source, format);
        assert_eq!((first.exported, first.skipped), (13, 0), "{format:?}");
        // The decision is there as well.
        assert_eq!(names(&first.bytes, format).len(), 14, "{format:?}");

        for mode in [SaveMode::Incremental, SaveMode::Compact] {
            let mut target = open(&blank());
            assert_eq!(import(&mut target, &first.bytes).unwrap(), 13, "{format:?}");
            assert_eq!(import(&mut target, &first.bytes).unwrap(), 0, "{format:?}");
            let live = seen(&target);
            assert!(target.undo());
            assert!(target.marks().0.is_empty(), "one step takes all of it back");
            assert!(target.redo());

            let mut saved = open(&target.save_bytes(mode).unwrap());
            assert_eq!(seen(&saved), live, "{format:?}");
            let strokes = ink(&saved);
            assert_eq!(strokes.len(), 2);
            assert!(near(&strokes[0], &[202., 202., 220.125, 230.5, 240., 210.]));
            assert!(near(&strokes[1], &[245., 212., 258., 238.]));
            let second = share(&saved, format);
            assert_eq!((second.exported, second.skipped), (13, 0), "{format:?}");
            assert_eq!(
                names(&second.bytes, format),
                names(&first.bytes, format),
                "every annotation keeps its name, and a reply its comment"
            );
            for bytes in [&first.bytes, &second.bytes] {
                assert_eq!(import(&mut saved, bytes).unwrap(), 0, "{format:?}");
            }

            let mut again = open(&blank());
            assert_eq!(import(&mut again, &second.bytes).unwrap(), 13);
            assert_eq!(seen(&again), live, "{format:?}");
            for (a, b) in again.marks().0.iter().zip(&saved.marks().0) {
                // A reply is not drawn, so its colour is not saved.
                assert!(a.color == b.color || a.answers.is_some());
                assert_eq!((a.state, &a.state_by), (b.state, &b.state_by));
                assert!(near(a.quads.as_flattened(), b.quads.as_flattened()));
            }
        }

        // The same file has all of it already, although another app made it.
        let mut same = open(&reviewed());
        assert_eq!(import(&mut same, &first.bytes).unwrap(), 0, "{format:?}");
        assert!(!same.is_dirty());
    }
}

#[test]
fn what_comes_back_is_what_was_drawn() {
    let first = share(&open(&reviewed()), Format::Xfdf);
    let mut target = open(&blank());
    import(&mut target, &first.bytes).unwrap();
    let rows = target.marks().0;
    let find = |kind: MarkKind| rows.iter().find(|m| m.kind == kind).unwrap();
    let movable = |edit: &EditSession| -> Vec<(MarkKind, bool, bool)> {
        let rows = edit.marks().0;
        let own = rows.iter().filter(|m| m.kind != MarkKind::Note);
        own.map(|m| (m.kind, m.can_move, m.can_recolor)).collect()
    };
    let saved = open(&target.save_bytes(SaveMode::Incremental).unwrap());
    assert_eq!(movable(&target), movable(&saved));

    let note = rows.iter().position(|m| m.kind == MarkKind::Note).unwrap();
    assert_eq!(rows[note].text, "Check <this> & that");
    assert_eq!(rows[note].state, ReviewState::Accepted);
    assert_eq!(rows[note].state_by, "Omar");
    let answers: Vec<&str> = rows
        .iter()
        .filter(|m| m.answers == Some(rows[note].id))
        .map(|m| m.text.as_str())
        .collect();
    assert_eq!(answers, ["Done", "Thanks"]);
    let about_ink = rows.iter().find(|m| m.text == "Which one?").unwrap();
    assert_eq!(about_ink.answers, Some(find(MarkKind::Ink).id));

    assert_eq!(find(MarkKind::Ink).color, Some([0, 102, 204]));
    // An arrowhead of any shape is an arrow, and the polygon has no tool of its own.
    assert_eq!(find(MarkKind::Arrow).text, "There");
    assert_eq!(find(MarkKind::Other).text, "Triangle");
    let square = find(MarkKind::Rectangle);
    let frame = [280., 240., 340., 240., 280., 200., 340., 200.];
    assert!(near(square.quads.as_flattened(), &frame));
    assert!(rows.iter().any(|m| m.kind == MarkKind::Oval));
    let stamp = find(MarkKind::Stamp);
    assert_eq!(stamp.text, "Approved");
    assert!(near(&stamp.quads[0][..2], &[200., 80.]));
}

fn new(kind: MarkKind, text: &str) -> NewMark {
    NewMark {
        kind,
        quads: vec![[60., 120., 180., 120., 60., 96., 180., 96.]],
        color: [200, 30, 30],
        text: text.into(),
        author: "ليلى".into(),
        date: DATE.into(),
    }
}

fn path(points: &[[f64; 2]]) -> Drawing {
    Drawing {
        points: points.to_vec(),
        width: 3.,
        opacity: 0.75,
        fill: Some([240, 240, 90]),
    }
}

#[test]
fn drawings_of_this_app_go_out_as_they_were_moved_last() {
    let mut edit = open(&blank());
    let strokes = vec![
        vec![[20., 20.], [40., 60.3], [55., 21.]],
        vec![[60., 30.], [70., 35.]],
    ];
    let mark = new(MarkKind::Ink, "خط");
    let pen = edit.add_ink(0, mark, strokes, 3., 0.75).unwrap();
    for (kind, ends) in [
        (MarkKind::Line, [[100., 20.], [150., 20.]]),
        (MarkKind::Arrow, [[150., 40.], [100., 60.]]),
        (MarkKind::Rectangle, [[250., 90.], [200., 20.]]),
        (MarkKind::Oval, [[260., 20.], [330., 90.]]),
    ] {
        edit.add_drawing(0, new(kind, ""), path(&ends)).unwrap();
    }
    // The tools have no such path, and a pen mark is not made of anything else.
    let triangle = path(&[[1., 1.], [9., 1.], [5., 9.]]);
    assert!(edit
        .add_drawing(0, new(MarkKind::Other, ""), triangle)
        .is_err());
    let line = vec![vec![[1., 1.], [9., 1.]]];
    assert!(edit
        .add_ink(0, new(MarkKind::Line, ""), line, 1., 1.)
        .is_err());
    for text in ["معتمد", "نسخة 42"] {
        // The page was turned when these were added.
        let mut mark = new(MarkKind::Stamp, text);
        let x = 200. + text.len() as f64;
        mark.quads = vec![[x, 120., x, 240., x + 28., 120., x + 28., 240.]];
        edit.add_label(0, mark, 16.).unwrap();
    }
    edit.add_reply(pen, "حسنًا", "Omar", DATE).unwrap();
    let before = share(&edit, Format::Xfdf);

    // The names are the same once the file is saved, also for a mark that is moved then.
    let mut edit = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
    let after = share(&edit, Format::Xfdf);
    assert_eq!(
        names(&before.bytes, Format::Xfdf),
        names(&after.bytes, Format::Xfdf)
    );
    let pen = edit.marks().0[0].clone();
    assert_eq!(pen.kind, MarkKind::Ink);
    let place: Quad = [120., 250., 220., 250., 120., 150., 220., 150.];
    assert!(edit.move_mark(pen.id, place, DATE).unwrap());

    for format in FORMATS {
        let file = share(&edit, format);
        assert_eq!((file.exported, file.skipped), (8, 0), "{format:?}");
        let mut target = open(&blank());
        assert_eq!(import(&mut target, &file.bytes).unwrap(), 8, "{format:?}");
        let (old, new) = (edit.marks().0, target.marks().0);
        assert_eq!(new[1].answers, Some(new[0].id));
        for (a, b) in old.iter().zip(&new).filter(|(a, _)| a.answers.is_none()) {
            assert_eq!((a.kind, &a.text, a.color), (b.kind, &b.text, b.color));
            assert_eq!(a.size, b.size, "{format:?} {}", a.text);
            assert!(
                near(a.quads.as_flattened(), b.quads.as_flattened()),
                "{a:?} {b:?}"
            );
        }
        for (a, b) in ink(&edit).iter().zip(&ink(&target)) {
            assert!(near(a, b), "{format:?}");
        }
        assert_eq!(import(&mut edit, &file.bytes).unwrap(), 0, "{format:?}");
    }
}

#[test]
fn marks_that_are_not_transferred_are_counted_with_their_replies() {
    let mut edit = open(&blank());
    edit.add_mark(0, new(MarkKind::Note, "kept")).unwrap();
    let text = edit
        .add_text(
            0,
            new(MarkKind::Note, "").quads[0],
            "typed",
            12.,
            [0; 3],
            "",
            DATE,
        )
        .unwrap();
    edit.add_reply(text, "about the typed text", "Omar", DATE)
        .unwrap();
    let line = Measurement {
        points: vec![[40., 40.], [112., 40.]],
        unit: Unit::Millimetres,
        scale: 1.,
        points_per_unit: 1.,
    };
    edit.add_measurement(0, new(MarkKind::Distance, ""), line, false)
        .unwrap();
    let place = [300., 60., 320., 60., 300., 40., 320., 40.];
    edit.attach_file("figures.csv", b"1,2".to_vec().into(), Some((0, place)))
        .unwrap();

    let all = edit.marks().0;
    assert_eq!(all.len(), 5);
    let (kept, rest): (Vec<Mark>, Vec<Mark>) = all.iter().cloned().partition(|m| m.text == "kept");
    for fdf in [false, true] {
        let some = export_session(&edit, &all, fdf).unwrap();
        assert_eq!((some.exported, some.skipped), (1, 4));
        let whole = export_session(&edit, &kept, fdf).unwrap();
        assert_eq!((whole.exported, whole.skipped), (1, 0));
        let none = export_session(&edit, &rest, fdf).unwrap();
        assert_eq!((none.exported, none.skipped), (0, 4));
        assert!(export_session(&edit, &[], fdf).is_err());
    }
    let some = export_web_session(&edit, &all).unwrap();
    assert_eq!((some.exported, some.skipped), (1, 4));
    let none = export_web_session(&edit, &rest).unwrap();
    assert_eq!((none.exported, none.skipped), (0, 4));
    assert!(export_web_session(&edit, &[]).is_err());

    // A list that was filtered has replies without their comments.
    let note = kept[0].id;
    edit.add_reply(note, "alone", "Omar", DATE).unwrap();
    let alone: Vec<Mark> = edit.marks().0;
    let alone: Vec<Mark> = alone.into_iter().filter(|m| m.text == "alone").collect();
    let none = export_session(&edit, &alone, false).unwrap();
    assert_eq!((none.exported, none.skipped), (0, 1));
}

#[test]
fn a_stamp_that_is_only_a_picture_is_not_passed_off_as_words() {
    let bytes = String::from_utf8(reviewed()).unwrap();
    // The same length, so that the table of the file stays right.
    let custom = bytes.replace("/Name /Approved", "/Name /#23Photo1");
    assert_eq!(custom.len(), bytes.len() + 1);
    let custom = custom.replace("(stamp-1)", "(stamp1)");
    let edit = open(custom.as_bytes());
    assert_eq!(edit.marks().0.len(), 13);
    for format in FORMATS {
        let file = share(&edit, format);
        assert_eq!((file.exported, file.skipped), (12, 1), "{format:?}");
    }
}

const NOTE: &str =
    r#"<text page="0" rect="20,20,40,40" name="a" title="Sara"><contents>One</contents></text>"#;

fn file(more: &str) -> String {
    format!(r#"<xfdf xmlns="http://ns.adobe.com/xfdf/"><annots>{NOTE}{more}</annots></xfdf>"#)
}

#[test]
fn replies_find_their_comment_whatever_the_order_and_never_become_notes() {
    let reply = |name: &str, to: &str, more: &str| {
        format!(
            r#"<text page="0" rect="20,20,40,40" name="{name}" inreplyto="{to}" title="Omar" date="{DATE}"{more}><contents>{name}</contents></text>"#
        )
    };
    let list = [
        // In a circle, and to something that is nowhere.
        reply("x", "y", ""),
        reply("y", "x", ""),
        reply("lost", "nowhere", ""),
        // To a reply that comes later, and to a decision.
        reply("c", "b", ""),
        reply("b", "a", ""),
        reply("d", "done", ""),
        reply("done", "a", r#" statemodel="Review" state="Completed""#),
        reply("tick", "a", r#" statemodel="Marked" state="Marked""#),
        reply("part", "a", r#" replyType="group""#),
    ];
    let bytes = file(&list.concat());
    let mut edit = open(&blank());
    assert_eq!(import(&mut edit, bytes.as_bytes()).unwrap(), 4);
    let rows = edit.marks().0;
    assert_eq!(rows[0].text, "One");
    assert_eq!(rows[0].state, ReviewState::Completed);
    let texts: Vec<&str> = rows[1..].iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["c", "b", "d"]);
    assert!(rows[1..].iter().all(|m| m.answers == Some(rows[0].id)));

    // A colleague sends only the answer. It finds the comment in the document.
    let mut saved = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
    let more = file(&reply("e", "a", "")).replace(NOTE, "");
    assert_eq!(import(&mut saved, more.as_bytes()).unwrap(), 1);
    assert_eq!(import(&mut saved, more.as_bytes()).unwrap(), 0);
    let rows = saved.marks().0;
    assert_eq!(rows.last().unwrap().answers, Some(rows[0].id));

    // A decision that was made since is not taken back by the old file.
    let id = rows[0].id;
    saved
        .set_review_state(id, ReviewState::Rejected, "Omar", DATE)
        .unwrap();
    assert_eq!(import(&mut saved, bytes.as_bytes()).unwrap(), 0);
    assert_eq!(saved.marks().0[0].state, ReviewState::Rejected);
}

#[test]
fn two_people_may_have_used_the_same_name() {
    // The last ones are as long as a name may be.
    for name in ["a".to_owned(), "n".repeat(256), "ن".repeat(256)] {
        let own = |bytes: String| bytes.replace(r#""a""#, &format!(r#""{name}""#));
        let one = own(file(""));
        let reply = r#"<text page="0" rect="20,20,40,40" name="r" inreplyto="a"><contents>to it</contents></text>"#;
        let two = own(file(reply)).replace("20,20,40,40", "60,60,80,80");
        let two = two.replace("One", "Two");
        let three = one.replace("One", "Three");
        let mut edit = open(&blank());
        assert_eq!(import(&mut edit, one.as_bytes()).unwrap(), 1);
        assert_eq!(import(&mut edit, two.as_bytes()).unwrap(), 2);
        assert_eq!(import(&mut edit, three.as_bytes()).unwrap(), 1);
        let rows = edit.marks().0;
        let second = rows.iter().find(|m| m.text == "Two").unwrap();
        let answer = rows.iter().find(|m| m.text == "to it").unwrap();
        assert_eq!(answer.answers, Some(second.id));
        let all = named(&edit);
        assert_eq!(all.len(), 4);
        assert!(all.iter().all(|(name, _)| name.chars().count() <= 256));

        // Two of them got another name, and are still known.
        let saved = SAVES.map(|mode| open(&edit.save_bytes(mode).unwrap()));
        for mut edit in [edit].into_iter().chain(saved) {
            for bytes in [&one, &two, &three] {
                assert_eq!(import(&mut edit, bytes.as_bytes()).unwrap(), 0);
            }
            assert_eq!(named(&edit), all);
            for format in FORMATS {
                let first = share(&edit, format);
                assert_eq!(names(&first.bytes, format).len(), 4, "{format:?}");
                assert_eq!(import(&mut edit, &first.bytes).unwrap(), 0, "{format:?}");
                let mut target = open(&blank());
                assert_eq!(import(&mut target, &first.bytes).unwrap(), 4);
                assert_eq!(seen(&target), seen(&edit));
            }
        }
    }
}

/// Makes a file with a comment of this name.
type Write<'a> = &'a dyn Fn(&str) -> String;

/// Only the app itself says that a name stands for another one.
#[test]
fn names_that_differ_by_a_number_are_two_names() {
    let note = |name: &str| file("").replace(r#""a""#, &format!(r#""{name}""#));
    let reply = |name: &str| {
        file(&format!(
            r#"<text name="{name}" inreplyto="a" title="Omar" date="{DATE}"><contents>+1</contents></text>"#
        ))
    };
    // How many comments there are before the second of the two comes.
    let kinds: [(Write, usize); 2] = [(&note, 1), (&reply, 2)];
    for (write, count) in kinds {
        for [first, second] in [["n", "n.1"], ["n.1", "n"], ["n.1", "n.2"]] {
            let (first, second) = (write(first), write(second));
            let mut edit = open(&blank());
            assert_eq!(import(&mut edit, first.as_bytes()).unwrap(), count);
            assert_eq!(import(&mut edit, second.as_bytes()).unwrap(), 1, "{second}");
            let all = named(&edit);
            assert_eq!(all.len(), count + 1);
            let saved = SAVES.map(|mode| open(&edit.save_bytes(mode).unwrap()));
            for mut edit in [edit].into_iter().chain(saved) {
                assert_eq!(import(&mut edit, first.as_bytes()).unwrap(), 0);
                assert_eq!(import(&mut edit, second.as_bytes()).unwrap(), 0);
                assert_eq!(edit.marks().0.len(), count + 1);
                assert_eq!(named(&edit), all);
            }
        }
    }
}

/// What came without a name is still without one when the file is opened again.
#[test]
fn comments_that_came_without_names_are_known_when_they_get_some() {
    let own = r##"<highlight page="0" rect="50,200,150,220" coords="50,220,150,220,50,200,150,200" color="#FFFF00" name="x1" title="Sara"/><text page="0" rect="60,60,80,80" name="x2"><contents>Two</contents></text><caret page="0" rect="90,60,99,80" name="x3"><contents>and</contents></caret><ink page="0" rect="0,0,90,90" name="x4"><inklist><gesture>10,10;50,60.123456</gesture><gesture>60,60;80,20</gesture></inklist></ink><square page="0" rect="200,20,260,60" width="2" color="#FF0000" name="x5"/><polygon page="0" rect="0,0,99,99" name="x6"><vertices>150,50;190,50;170,90</vertices></polygon><stamp page="0" rect="200,100,320,140" icon="Approved" color="#008000" name="x7"/><text name="x8" inreplyto="a" title="Omar"><contents>Yes</contents></text>"##;
    let named = file(own);
    let mut plain = named.clone();
    for i in 1..=8 {
        plain = plain.replace(&format!(r#" name="x{i}""#), "");
    }
    assert!(!plain.contains(r#""x"#));
    let mut edit = open(&blank());
    assert_eq!(import(&mut edit, plain.as_bytes()).unwrap(), 9);
    let shared = FORMATS.map(|format| share(&edit, format));
    let saved = SAVES.map(|mode| open(&edit.save_bytes(mode).unwrap()));
    for mut edit in [edit].into_iter().chain(saved) {
        assert_eq!(import(&mut edit, plain.as_bytes()).unwrap(), 0);
        assert_eq!(import(&mut edit, named.as_bytes()).unwrap(), 0);
        assert_eq!(import(&mut edit, named.as_bytes()).unwrap(), 0);
        for file in &shared {
            assert_eq!(import(&mut edit, &file.bytes).unwrap(), 0);
        }
        assert_eq!(edit.marks().0.len(), 9);
        // The drawings and the stamp are still those of this app.
        let own = edit.marks().0;
        let own = own.iter().filter(|m| m.can_move);
        assert!(own.count() >= 3);
    }
}

#[test]
fn new_elements_keep_to_the_limits_of_the_xml_reader() {
    let mut edit = open(&blank());
    let ink = |attributes: &str, gesture: &str| {
        file(&format!(
            r#"<ink page="0" rect="0,0,90,90" name="i"{attributes}><inklist><gesture>{gesture}</gesture></inklist></ink>"#
        ))
    };
    let mut spaces = String::new();
    for i in 0..65 {
        spaces += &format!(" xmlns:p{i}='urn:example:{i}'");
    }
    let mut attributes = String::new();
    for i in 0..4_100 {
        attributes += &format!(" a{i}='1'");
    }
    let entity = ink("", "&e;");
    for bad in [
        ink(&spaces, "10,10;20,20"),
        ink(&attributes, "10,10;20,20"),
        format!("<!DOCTYPE xfdf [<!ENTITY e \"10,10;20,20\">]>{entity}"),
        // Far off the page, and a page that is not there.
        ink("", "10,10;20,99999999"),
        ink("", "10,10;20,20").replace(r#"<ink page="0""#, r#"<ink page="7""#),
    ] {
        assert!(import(&mut edit, bad.as_bytes()).is_err());
        assert!(edit.marks().0.is_empty() && !edit.is_dirty());
    }

    // More points than a mark may have. The note beside it is still of use.
    let long = "1,1;2,2;".repeat(20_000);
    assert_eq!(import(&mut edit, ink("", &long).as_bytes()).unwrap(), 1);
    // One touch of the pen is a dot.
    assert_eq!(import(&mut edit, ink("", "30,30").as_bytes()).unwrap(), 1);
    assert_eq!(edit.marks().0[1].kind, MarkKind::Ink);
}

#[test]
fn a_reply_in_the_web_format_targets_its_annotation() {
    let file = share(&open(&reviewed()), Format::Web);
    let page: serde_json::Value = serde_json::from_slice(&file.bytes).unwrap();
    let items = page["items"].as_array().unwrap();
    let find = |text: &str| {
        let mut all = items.iter();
        all.find(|i| i["body"]["value"] == text).unwrap()
    };
    let reply = find("Done");
    assert_eq!(reply["motivation"], "replying");
    assert_eq!(reply["target"], find("Check <this> & that")["id"]);
    let selectors = find("Here")["target"]["selector"].as_array().unwrap();
    assert_eq!(selectors[0]["type"], "FragmentSelector");
    assert_eq!(selectors[1]["type"], "SvgSelector");
    let path = selectors[1]["value"].as_str().unwrap();
    assert_eq!(path.matches('M').count(), 2, "{path}");

    // From an app that knows only the standard.
    let foreign = br##"{"type":"AnnotationPage","items":[
        {"id":"https://example.org/2","type":"Annotation","motivation":"replying","body":{"type":"TextualBody","value":"Yes"},"target":"https://example.org/1"},
        {"id":"https://example.org/1","type":"Annotation","motivation":"commenting","body":{"type":"TextualBody","value":"Really?"},"target":"urn:x#page=1&xywh=10,15,20,20"}]}"##;
    let mut edit = open(&blank());
    assert_eq!(import(&mut edit, foreign).unwrap(), 2);
    let rows = edit.marks().0;
    assert_eq!(rows[1].answers, Some(rows[0].id));
    let names = names(&share(&edit, Format::Web).bytes, Format::Web);
    assert!(names.contains(&(
        "https://example.org/2".into(),
        "https://example.org/1".into()
    )));
}

/// Hosts that only have the list of comments call these, and nothing about them may change.
#[test]
fn a_list_alone_is_exported_as_it_always_was() {
    let edit = open(&reviewed());
    let rows = edit.marks().0;
    let doc = edit.live_document().unwrap();
    let drawings: Vec<Mark> = rows
        .iter()
        .filter(|m| m.kind == MarkKind::Other)
        .cloned()
        .collect();
    assert_eq!(drawings.len(), 6);
    let files: [Vec<u8>; 3] = [
        export(&rows, false).unwrap(),
        export(&rows, true).unwrap(),
        export_web(&doc, &rows).unwrap(),
    ];
    for bytes in files {
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(!text.contains(" name=") && !text.contains("/NM") && !text.contains("replying"));
        let mut target = open(&blank());
        assert_eq!(import(&mut target, &bytes).unwrap(), 4);
        assert_eq!(import(&mut target, &bytes).unwrap(), 0);
        // Without names, what looks the same is the same.
        let mut same = open(&reviewed());
        assert_eq!(import(&mut same, &bytes).unwrap(), 0, "{text}");
    }
    assert!(export(&drawings, false).is_err() && export(&drawings, true).is_err());
    assert!(export(&[], false).is_err() && export_web(&doc, &[]).is_err());
}

/// The names of what is in a session, with those of what it answers.
fn named(edit: &EditSession) -> BTreeSet<(String, String)> {
    names(&share(edit, Format::Xfdf).bytes, Format::Xfdf)
}

#[test]
fn comments_with_names_of_their_own_stay_apart_although_they_look_the_same() {
    let mark = |name: &str, color: &str| {
        format!(
            r##"<highlight page="0" rect="50,200,150,220" coords="50,220,150,220,50,200,150,200" color="{color}" name="{name}" title="Sara"/><text page="0" name="to-{name}" inreplyto="{name}" title="Omar" date="{DATE}"><contents>Why?</contents></text>"##
        )
    };
    let list = [
        mark("h1", "#FFFF00"),
        mark("h2", "#00FF00"),
        mark("h3", "#0000FF"),
        mark("h4", "#0000FF"),
    ];
    let bytes = format!("<xfdf><annots>{}</annots></xfdf>", list.concat());
    let mut edit = open(&blank());
    assert_eq!(import(&mut edit, bytes.as_bytes()).unwrap(), 8);
    let all: BTreeSet<(String, String)> = ["h1", "h2", "h3", "h4"]
        .iter()
        .flat_map(|h| {
            [
                (h.to_string(), String::new()),
                (format!("to-{h}"), h.to_string()),
            ]
        })
        .collect();
    assert_eq!(named(&edit), all);
    assert_eq!(import(&mut edit, bytes.as_bytes()).unwrap(), 0);

    let mut saved = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
    for format in FORMATS {
        let first = share(&edit, format);
        assert_eq!((first.exported, first.skipped), (8, 0), "{format:?}");
        assert_eq!(import(&mut saved, &first.bytes).unwrap(), 0, "{format:?}");
        let mut target = open(&blank());
        assert_eq!(import(&mut target, &first.bytes).unwrap(), 8, "{format:?}");
        assert_eq!(import(&mut target, &first.bytes).unwrap(), 0, "{format:?}");
        assert_eq!(named(&target), all, "{format:?}");
    }
    // A mark without a name can turn out to be one with a name.
    let plain = bytes.replace(" name=\"h1\"", "");
    let mut target = open(&blank());
    assert_eq!(import(&mut target, plain.as_bytes()).unwrap(), 7);
    assert_eq!(import(&mut target, plain.as_bytes()).unwrap(), 0);
    assert_eq!(import(&mut target, bytes.as_bytes()).unwrap(), 1);
    assert_eq!(import(&mut target, bytes.as_bytes()).unwrap(), 0);
}

#[test]
fn replies_with_names_of_their_own_stay_apart_although_they_say_the_same() {
    let reply = |name: &str| {
        format!(
            r#"<text name="{name}" inreplyto="a" title="Omar" date="{DATE}"><contents>+1</contents></text>"#
        )
    };
    let bytes = file(&[reply("r1"), reply("r2")].concat());
    let mut edit = open(&blank());
    assert_eq!(import(&mut edit, bytes.as_bytes()).unwrap(), 3);
    assert_eq!(import(&mut edit, bytes.as_bytes()).unwrap(), 0);
    for format in FORMATS {
        let first = share(&edit, format);
        let mut target = open(&blank());
        assert_eq!(import(&mut target, &first.bytes).unwrap(), 3, "{format:?}");
        let mut target = open(&target.save_bytes(SaveMode::Compact).unwrap());
        assert_eq!(import(&mut target, &first.bytes).unwrap(), 0, "{format:?}");
        assert_eq!(import(&mut target, bytes.as_bytes()).unwrap(), 0);
        assert_eq!(named(&target), named(&edit));
    }
}

#[test]
fn an_answer_that_comes_alone_in_the_web_format_finds_its_comment() {
    let whole = share(&open(&reviewed()), Format::Web);
    let page: serde_json::Value = serde_json::from_slice(&whole.bytes).unwrap();
    let items = page["items"].as_array().unwrap();
    let note = items
        .iter()
        .find(|i| i["body"]["value"] == "Check <this> & that")
        .unwrap();
    let iri = note["id"].as_str().unwrap();
    assert!(iri.starts_with("urn:wathaeq:annotation:"), "{iri}");
    let about = |motivation: &str| {
        let mut all = items.iter();
        all.find(|i| i["motivation"] == motivation && i["target"] == iri)
            .unwrap()
    };
    let (reply, decision) = (about("replying"), about("assessing"));

    // Another copy of the document, with the note alone.
    let base = pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [4 0 R] >>",
        "<< /Type /Annot /Subtype /Text /NM (note-1) /Rect [20 250 40 270] /T (Sara) \
         /Contents (Check <this> & that) >>",
    ]);
    let list = serde_json::json!({"type": "AnnotationPage", "items": [reply, decision]});
    let files = [
        vec![reply.to_string(), decision.to_string()],
        vec![list.to_string()],
    ];
    for files in files {
        let mut edit = open(&base);
        let mut count = 0;
        for file in &files {
            count += import(&mut edit, file.as_bytes()).unwrap();
        }
        assert_eq!(count, 2);
        let mut saved = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
        for edit in [&mut edit, &mut saved] {
            for file in &files {
                assert_eq!(import(edit, file.as_bytes()).unwrap(), 0);
            }
            let rows = edit.marks().0;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[1].answers, Some(rows[0].id));
            assert_eq!(rows[0].state, ReviewState::Accepted);
            assert_eq!(rows[0].state_by, "Omar");
        }
    }
}

/// A note named `a`, and what people decided about it one after the other. What is said about it
/// names no page.
fn decided(format: Format, list: Said) -> Vec<u8> {
    let each = |write: &dyn Fn(usize, &str, &str) -> String| -> String {
        let list = list.iter().enumerate();
        list.map(|(i, (author, state))| write(i, author, state))
            .collect()
    };
    match format {
        Format::Xfdf => file(&each(&|i, author, state| {
            format!(
                r#"<text name="s{i}" inreplyto="a" title="{author}" statemodel="Review" state="{state}"/>"#
            )
        }))
        .into_bytes(),
        Format::Fdf => {
            let list = each(&|i, author, state| {
                format!(
                    "<< /Subtype /Text /NM (s{i}) /IRT (a) /T ({author}) /StateModel (Review) \
                     /State ({state}) >>\n"
                )
            });
            format!(
                "%FDF-1.2\n1 0 obj\n<< /FDF << /Annots [\n<< /Subtype /Text /Page 0 \
                 /Rect [20 20 40 40] /NM (a) /T (Sara) /Contents (One) >>\n{list}] >> >>\nendobj\n\
                 trailer\n<< /Root 1 0 R >>\n%%EOF\n"
            )
            .into_bytes()
        }
        Format::Web => {
            let mut items = vec![serde_json::json!({
                "id": "urn:x:a", "type": "Annotation", "motivation": "commenting",
                "body": {"type": "TextualBody", "value": "One"},
                "target": "urn:x#page=1&xywh=20,260,20,20"
            })];
            for (i, (author, state)) in list.iter().enumerate() {
                items.push(serde_json::json!({
                    "id": format!("urn:x:s{i}"), "type": "Annotation", "motivation": "assessing",
                    "body": {"type": "TextualBody", "value": state},
                    "creator": {"type": "Person", "name": author},
                    "target": "urn:x:a",
                    "urn:wathaeq:pdfMarkup": {"state": state}
                }));
            }
            serde_json::to_vec(&serde_json::json!({"type": "AnnotationPage", "items": items}))
                .unwrap()
        }
    }
}

/// Who said what, one after the other.
type Said<'a> = &'a [(&'a str, &'a str)];

#[test]
fn the_last_decision_counts_and_what_was_decided_here_stands() {
    let cases: [(Said, ReviewState, &str); 6] = [
        (
            &[("Sara", "Accepted"), ("Omar", "Rejected")],
            ReviewState::Rejected,
            "Omar",
        ),
        (
            &[("Sara", "Accepted"), ("Sara", "None")],
            ReviewState::None,
            "",
        ),
        (
            &[("Sara", "Accepted"), ("Omar", "Rejected"), ("Omar", "None")],
            ReviewState::Accepted,
            "Sara",
        ),
        // Sara spoke last, although she spoke before Omar as well.
        (
            &[
                ("Sara", "Accepted"),
                ("Omar", "Rejected"),
                (" Sara ", "Completed"),
            ],
            ReviewState::Completed,
            "Sara",
        ),
        // Nobody knows what that says, so it takes nothing back.
        (
            &[("Sara", "Accepted"), ("Sara", "InvalidState")],
            ReviewState::Accepted,
            "Sara",
        ),
        (&[("Sara", "InvalidState")], ReviewState::None, ""),
    ];
    for format in FORMATS {
        for (list, state, by) in cases {
            let mut edit = open(&blank());
            let bytes = decided(format, list);
            assert_eq!(import(&mut edit, &bytes).unwrap(), 1, "{format:?} {list:?}");
            assert_eq!(import(&mut edit, &bytes).unwrap(), 0, "{format:?} {list:?}");
            let saved = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
            for edit in [&edit, &saved] {
                let rows = edit.marks().0;
                assert_eq!(rows.len(), 1, "{format:?} {list:?}");
                assert_eq!(rows[0].state, state, "{format:?} {list:?}");
                assert_eq!(rows[0].state_by, by, "{format:?} {list:?}");
            }
        }
        let mut edit = open(&blank());
        import(&mut edit, &decided(format, &[])).unwrap();
        let id = edit.marks().0[0].id;
        edit.set_review_state(id, ReviewState::Cancelled, "Huda", DATE)
            .unwrap();
        let later = decided(format, &[("Omar", "Rejected"), ("Huda", "None")]);
        assert_eq!(import(&mut edit, &later).unwrap(), 0, "{format:?}");
        assert_eq!(edit.marks().0[0].state, ReviewState::Cancelled);
    }
}

#[test]
fn long_comments_are_whole_in_fdf_or_refused() {
    for text in [
        "ع".repeat(5_000),
        "a".repeat(32_000),
        "😀".repeat(4_000),
        "😀".repeat(32_000),
    ] {
        let mut edit = open(&blank());
        edit.add_mark(0, new(MarkKind::Note, &text)).unwrap();
        let bytes = share(&edit, Format::Fdf).bytes;
        let mut target = open(&blank());
        assert_eq!(import(&mut target, &bytes).unwrap(), 1);
        assert!(target.marks().0[0].text == text, "{}", text.len());
        assert_eq!(import(&mut target, &bytes).unwrap(), 0);
        // The PDF has all of it as well.
        for mode in SAVES {
            let saved = target.save_bytes(mode).unwrap();
            for limits in [Limits::standalone(), Limits::attachment()] {
                let mut saved = EditSession::open(saved.clone(), limits).unwrap();
                let read = saved.marks().0[0].text.clone();
                assert!(read == text, "{} {}", read.len(), text.len());
                assert_eq!(import(&mut saved, &bytes).unwrap(), 0);
            }
        }
    }

    let fdf = |note: &str, more: &str| {
        format!(
            "%FDF-1.2\n1 0 obj\n<< /FDF << /Annots [ << /Subtype /Text {note} \
             /Rect [20 20 40 40] /NM (a) >> {more} ] >> >>\nendobj\ntrailer\n<< >>\n%%EOF\n"
        )
    };
    let count = |bytes: String| import(&mut open(&blank()), bytes.as_bytes());
    let long = "a".repeat(32_001);
    assert!(count(fdf(&format!("/Page 0 /Contents ({long})"), "")).is_err());
    let long = "D83DDE00".repeat(32_002);
    assert!(count(fdf(&format!("/Page 0 /Contents <FEFF{long}>"), "")).is_err());
    let long = "a".repeat(16 * 1024 + 1);
    assert!(count(fdf(&format!("/Page 0 /T ({long})"), "")).is_err());

    // An answer is where its comment is. A page that is there has to be one.
    let reply = "<< /Subtype /Text /IRT (a) /Contents (Yes) >>";
    assert_eq!(count(fdf("/Page 0", reply)).unwrap(), 2);
    assert!(count(fdf("", reply)).is_err());
    let reply = "<< /Subtype /Text /IRT (a) /Page (x) /Contents (Yes) >>";
    assert!(count(fdf("/Page 0", reply)).is_err());
    let reply = r#"<text inreplyto="a"><contents>Yes</contents></text>"#;
    assert_eq!(count(file(reply)).unwrap(), 2);
    assert!(count(file(&reply.replace("inreplyto", "page=\"x\" inreplyto"))).is_err());
    assert!(count(file(r#"<text rect="1,1,9,9"/>"#)).is_err());
    // What is not read does not need one either.
    for other in [
        "<< /Subtype /Link /Rect [1 1 9 9] >>",
        "<< /Subtype /FileAttachment /Rect [1 1 9 9] >>",
        "<< /Subtype /Stamp /Name /Seal /Rect [1 1 9 9] >>",
    ] {
        assert_eq!(count(fdf("/Page 0", other)).unwrap(), 1, "{other}");
    }
    for other in ["<link/>", "<sound page=\"x\"/>", "<stamp icon=\"Seal\"/>"] {
        assert_eq!(count(file(other)).unwrap(), 1, "{other}");
    }
}

/// A small file can say the same long thing in many places.
#[test]
fn many_comments_that_share_one_long_text_are_bounded() {
    const PAGES: usize = 20;
    const EACH: usize = 4;
    let text = PAGES + 3;
    let kids: String = (0..PAGES).map(|i| format!("{} 0 R ", i + 3)).collect();
    let note =
        format!("<< /Type /Annot /Subtype /Text /Rect [20 20 40 40] /Contents {text} 0 R >> ");
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {PAGES} >>"),
    ];
    for _ in 0..PAGES {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [{}] >>",
            note.repeat(EACH)
        ));
    }
    objects.push(format!("({})", "a".repeat(128 * 1024)));
    let objects: Vec<&str> = objects.iter().map(String::as_str).collect();
    let bytes = pdf(&objects);
    // The most of one comment, of a page and of a document.
    for (limits, page, all) in [
        (Limits::attachment(), 256 * 1024, 4 * 1024 * 1024),
        (Limits::standalone(), 2 * 1024 * 1024, 16 * 1024 * 1024),
    ] {
        let mut edit = EditSession::open(bytes.clone(), limits).unwrap();
        let (rows, capped) = edit.marks();
        assert_eq!(rows.len(), PAGES * EACH);
        assert_eq!(rows[0].text.len(), 4 * 32_000 + 8);
        let mut pages = [0; PAGES];
        for m in &rows {
            assert!(m.text.len() <= rows[0].text.len());
            pages[m.page] += m.text.len();
        }
        assert!(pages.iter().all(|sum| *sum <= page), "{pages:?}");
        assert!(pages.iter().sum::<usize>() <= all, "{pages:?}");

        let files = [
            export_session(&edit, &rows, false),
            export_session(&edit, &rows, true),
            export_web_session(&edit, &rows),
        ];
        // Only the smaller limits cut something that was not too long on its own.
        assert_eq!(capped, limits.max_page_text_bytes == 256 * 1024);
        if capped {
            assert!(files.iter().all(Result::is_err));
            assert!(import(&mut edit, file("").as_bytes()).is_err());
            assert!(!edit.is_dirty());
        } else {
            for file in files {
                let file = file.unwrap();
                assert_eq!((file.exported, file.skipped), (0, PAGES * EACH));
            }
            assert_eq!(import(&mut edit, file("").as_bytes()).unwrap(), 1);
        }
    }
}

/// Each of these is short enough, and all of them together are not.
#[test]
fn comments_that_are_too_much_together_are_not_exported_in_part() {
    let build = |pages: usize, each: usize, text: &str| {
        let kids: String = (0..pages).map(|i| format!("{} 0 R ", i + 3)).collect();
        let at = pages + 3;
        let note =
            format!("<< /Type /Annot /Subtype /Text /Rect [20 20 40 40] /Contents {at} 0 R >> ");
        // What is hidden or says nothing takes no room.
        let hidden = note.replace("/Subtype /Text", "/Subtype /Text /F 2");
        let state = note.replace("/Subtype /Text", "/Subtype /Text /StateModel (Marked)");
        let empty = note.replace(&format!("{at} 0 R"), "()");
        let list = [hidden, state, note.repeat(each), empty].concat();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>"),
        ];
        for _ in 0..pages {
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [{list}] >>"
            ));
        }
        objects.push(text.to_owned());
        let objects: Vec<&str> = objects.iter().map(String::as_str).collect();
        pdf(&objects)
    };
    let ascii = format!("({})", "a".repeat(32_000));
    let arabic = format!("<FEFF{}>", "0639".repeat(32_000));
    // A page has room for 256 KiB of them, and a document for 4 MiB.
    for (pages, each, text, whole) in [
        (1, 8, &ascii, true),
        (1, 9, &ascii, false),
        (1, 4, &arabic, true),
        (1, 5, &arabic, false),
        (16, 8, &ascii, true),
        (17, 8, &ascii, false),
    ] {
        let bytes = build(pages, each, text);
        let mut edit = EditSession::open(bytes.clone(), Limits::attachment()).unwrap();
        let (rows, capped) = edit.marks();
        assert_eq!(rows.len(), pages * (each + 1));
        assert_eq!(capped, !whole, "{pages} {each}");
        let files = [
            export_session(&edit, &rows, false),
            export_session(&edit, &rows, true),
            export_web_session(&edit, &rows),
        ];
        for file in files {
            assert_eq!(file.is_ok(), whole, "{pages} {each}");
            if let Ok(file) = file {
                assert_eq!((file.exported, file.skipped), (rows.len(), 0));
            }
        }
        // Not even those that are whole, because nobody would know about the others.
        let first = export_session(&edit, &rows[..1], false);
        assert_eq!(first.is_ok(), whole, "{pages} {each}");
        let added = import(&mut edit, file("").as_bytes());
        assert_eq!(added.is_ok(), whole, "{pages} {each}");

        // The larger limits have room for all of it.
        let edit = EditSession::open(bytes, Limits::standalone()).unwrap();
        let (rows, capped) = edit.marks();
        assert!(!capped);
        let file = export_session(&edit, &rows, false).unwrap();
        assert_eq!((file.exported, file.skipped), (rows.len(), 0));
    }
}

/// So many notes on each page. The first page has a replaced text as well when that is asked for,
/// which takes two annotations and is one comment.
fn noted(pages: &[usize], replaced: bool) -> EditSession {
    let count = pages.len();
    let kids: String = (0..count).map(|i| format!("{} 0 R ", i + 3)).collect();
    let (strike, caret) = (count + 3, count + 4);
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {count} >>"),
    ];
    for (i, notes) in pages.iter().enumerate() {
        let mut list =
            "<< /Type /Annot /Subtype /Text /Rect [20 20 40 40] /Contents (x) >> ".repeat(*notes);
        if replaced && i == 0 {
            list += &format!("{strike} 0 R {caret} 0 R");
        }
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [{list}] >>"
        ));
    }
    objects.push(
        "<< /Type /Annot /Subtype /StrikeOut /Rect [50 140 150 160] \
         /QuadPoints [50 160 150 160 50 140 150 140] >>"
            .to_owned(),
    );
    objects.push(format!(
        "<< /Type /Annot /Subtype /Caret /Rect [150 140 155 160] /Contents (new) \
         /IRT {strike} 0 R /RT /Group >>"
    ));
    let objects: Vec<&str> = objects.iter().map(String::as_str).collect();
    open(&pdf(&objects))
}

/// A list with only some of the comments says so, and nothing is exported or imported by it.
#[test]
fn more_comments_than_are_listed_are_not_exported_in_part() {
    const MOST: usize = MAX_LISTED_MARKS;
    for pages in [&[MOST + 1][..], &[MOST / 2 + 1, MOST / 2 + 1], &[MOST, 1]] {
        let mut edit = noted(pages, false);
        let (rows, capped) = edit.marks();
        assert!(capped, "{pages:?}");
        assert_eq!(rows.len(), MOST);
        assert!(export_session(&edit, &rows[..1], false).is_err());
        assert!(export_session(&edit, &rows[..1], true).is_err());
        assert!(export_web_session(&edit, &rows[..1]).is_err());
        assert!(import(&mut edit, file("").as_bytes()).is_err());
        assert!(!edit.is_dirty());
    }
    // As many as fit are all of them, also with more pages to come.
    let whole: [(&[usize], bool); 4] = [
        (&[MOST], false),
        (&[MOST / 2, MOST / 2], false),
        (&[MOST, 0], false),
        (&[MOST - 1], true),
    ];
    for (pages, replaced) in whole {
        let edit = noted(pages, replaced);
        let (rows, capped) = edit.marks();
        assert_eq!((rows.len(), capped), (MOST, false), "{pages:?}");
        assert!(export_session(&edit, &rows[..1], false).is_ok());
        assert!(export_web_session(&edit, &rows[..1]).is_ok());
    }

    // What was added or deleted since counts as well.
    let mut edit = noted(&[MOST], false);
    let rows = edit.marks().0;
    edit.add_mark(0, new(MarkKind::Note, "One more")).unwrap();
    assert!(edit.marks().1);
    assert!(export_session(&edit, &rows[..1], false).is_err());
    edit.delete_mark(rows[1].id).unwrap();
    assert!(!edit.marks().1);
    assert!(export_session(&edit, &rows[..1], false).is_ok());
}

/// What an export writes can be imported, so a comment that is too long is left out and counted.
#[test]
fn comments_longer_than_an_import_takes_are_left_out() {
    let note = |more: &str, text: &str| {
        format!("<< /Type /Annot /Subtype /Text /Rect [20 250 40 270] {more} /Contents ({text}) >>")
    };
    let source = open(&pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] \
         /Annots [4 0 R 5 0 R 6 0 R 7 0 R 8 0 R] >>",
        &note("/NM (keep)", "Keep"),
        &note("/NM (good) /IRT 4 0 R", "Good"),
        &note("/NM (long-reply) /IRT 4 0 R", &"r".repeat(32_001)),
        &note("/NM (long-note)", &"a".repeat(32_001)),
        &note("/NM (orphan) /IRT 7 0 R", "Orphan"),
    ]));
    let (rows, capped) = source.marks();
    assert_eq!((rows.len(), capped), (5, false));
    let texts = |edit: &EditSession| -> Vec<String> {
        let rows = edit.marks().0;
        rows.into_iter().map(|m| m.text).collect()
    };
    for format in FORMATS {
        let file = share(&source, format);
        assert_eq!((file.exported, file.skipped), (2, 3), "{format:?}");
        let mut target = open(&blank());
        assert_eq!(import(&mut target, &file.bytes).unwrap(), 2, "{format:?}");
        assert_eq!(import(&mut target, &file.bytes).unwrap(), 0, "{format:?}");
        assert_eq!(texts(&target), ["Keep", "Good"]);
    }
    let doc = source.live_document().unwrap();
    for bytes in [
        export(&rows, false).unwrap(),
        export(&rows, true).unwrap(),
        export_web(&doc, &rows).unwrap(),
    ] {
        let mut target = open(&blank());
        assert_eq!(import(&mut target, &bytes).unwrap(), 1);
        assert_eq!(texts(&target), ["Keep"]);
    }
    let long: Vec<Mark> = rows.into_iter().filter(|m| m.text.len() > 32_000).collect();
    assert_eq!(long.len(), 2);
    assert!(export(&long, false).is_err() && export_web(&doc, &long).is_err());
}

#[test]
fn a_word_in_the_pdf_that_nobody_knows_takes_no_decision_back() {
    let cases = [
        (["Accepted", "InvalidState"], ReviewState::Accepted, "Sara"),
        (["Accepted", "None"], ReviewState::None, ""),
        (["InvalidState", "Rejected"], ReviewState::Rejected, "Sara"),
        (["InvalidState", "accepted"], ReviewState::None, ""),
    ];
    for (words, state, by) in cases {
        // Each is about the one before it, as other apps write them.
        let [first, second] = [(4, words[0]), (5, words[1])].map(|(to, word)| {
            format!(
                "<< /Type /Annot /Subtype /Text /Rect [20 250 40 270] /F 30 /IRT {to} 0 R \
                 /T (Sara) /StateModel (Review) /State ({word}) >>"
            )
        });
        let edit = open(&pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [4 0 R 5 0 R 6 0 R] >>",
            "<< /Type /Annot /Subtype /Text /Rect [20 250 40 270] /Contents (One) >>",
            &first,
            &second,
        ]));
        let rows = edit.marks().0;
        assert_eq!(rows.len(), 1, "{words:?}");
        assert_eq!((rows[0].state, rows[0].state_by.as_str()), (state, by));
    }
}

#[test]
fn many_strokes_and_deep_elements_are_bounded() {
    let count = |bytes: String| import(&mut open(&blank()), bytes.as_bytes());
    let ink = |gestures: String| {
        file(&format!(
            r#"<ink page="0" rect="0,0,90,90" name="i"><inklist>{gestures}</inklist></ink>"#
        ))
    };
    // Few points each, and more than a mark may have together. The note is still of use.
    let gestures = "<gesture>1,1;2,2;3,3</gesture>".repeat(11_000);
    assert_eq!(count(ink(gestures)).unwrap(), 1);
    // A dot is a line between two points.
    let gestures = "<gesture>5,5</gesture>".repeat(16_385);
    assert_eq!(count(ink(gestures)).unwrap(), 1);
    let gestures = "<gesture>5,5</gesture>".repeat(16_384);
    assert_eq!(count(ink(gestures)).unwrap(), 2);

    let deep = |n: usize| file(&format!("{}{}", "<x>".repeat(n), "</x>".repeat(n)));
    assert_eq!(count(deep(200)).unwrap(), 1);
    assert!(count(deep(300)).is_err());
    // Only what is inside something counts.
    assert_eq!(
        count(file(&"<x/><x a='1'/><x></x>".repeat(300))).unwrap(),
        1
    );
}

#[test]
fn an_xfdf_file_is_never_larger_than_what_is_read_again() {
    let strokes = |shift: f64| -> Vec<Vec<[f64; 2]>> {
        (0..16_384)
            .map(|i| {
                let x = shift + f64::from(i % 128);
                let y = 10. + f64::from(i / 128);
                vec![[x, y], [x + 0.5, y + 0.5]]
            })
            .collect()
    };
    let mut edit = open(&blank());
    for shift in [10., 20., 30.] {
        edit.add_ink(0, new(MarkKind::Ink, ""), strokes(shift), 1., 1.)
            .unwrap();
    }
    let file = share(&edit, Format::Xfdf);
    assert_eq!((file.exported, file.skipped), (3, 0));
    assert_eq!(import(&mut open(&blank()), &file.bytes).unwrap(), 3);

    edit.add_ink(0, new(MarkKind::Ink, ""), strokes(40.), 1., 1.)
        .unwrap();
    let rows = edit.marks().0;
    assert!(export_session(&edit, &rows, false).is_err());
    // FDF has no such limit.
    assert_eq!(export_session(&edit, &rows, true).unwrap().exported, 4);
}

/// The limit is met exactly, with the document itself among the nodes.
#[test]
fn an_xfdf_file_with_as_many_nodes_as_can_be_is_read_again() {
    let strokes = |n: usize| vec![vec![[10., 10.], [20., 20.]]; n];
    let build = |last: usize| {
        let mut edit = open(&blank());
        for n in [16_384, 16_384, 16_384, last] {
            edit.add_ink(0, new(MarkKind::Ink, ""), strokes(n), 1., 1.)
                .unwrap();
        }
        edit.add_mark(0, new(MarkKind::Note, "a")).unwrap();
        edit
    };
    // Three for the file, three for the note, and three with two for each stroke for a pen mark.
    let last = (100_000 - 3 - 3 - 4 * 3) / 2 - 3 * 16_384;
    let edit = build(last);
    let file = share(&edit, Format::Xfdf);
    assert_eq!(file.exported, 5);
    assert_eq!(import(&mut open(&blank()), &file.bytes).unwrap(), 5);
    let edit = build(last + 1);
    assert!(export_session(&edit, &edit.marks().0, false).is_err());
}

#[test]
fn a_stamp_with_letters_that_the_font_lacks_does_not_cost_the_others() {
    let words = "承認";
    assert!(!untypable_letters(words).unwrap().is_empty());
    let stamp = format!(
        r##"<stamp page="0" rect="100,100,220,140" icon="Custom" color="#008000" name="s"><contents>{words}</contents></stamp><text inreplyto="s" name="r"><contents>Yes</contents></text>"##
    );
    let mut edit = open(&blank());
    let bytes = file(&stamp);
    assert_eq!(import(&mut edit, bytes.as_bytes()).unwrap(), 3);
    let mut saved = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
    for edit in [&mut edit, &mut saved] {
        assert_eq!(import(edit, bytes.as_bytes()).unwrap(), 0);
        let rows = edit.marks().0;
        let mark = rows.iter().find(|m| m.kind == MarkKind::Stamp).unwrap();
        assert_eq!((mark.text.as_str(), mark.size), (words, None));
        assert!(!mark.can_edit_text && !mark.can_move && !mark.can_recolor);
        let file = share(edit, Format::Fdf);
        assert_eq!((file.exported, file.skipped), (3, 0));
    }
}
