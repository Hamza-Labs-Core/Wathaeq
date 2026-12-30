// SPDX-License-Identifier: MPL-2.0
//! Replies, pen marks, shapes and stamps in XFDF, FDF and W3C Web Annotations: nothing that a
//! format can carry gets lost, and what it cannot carry is counted.
#![cfg(feature = "write-text")]

use std::collections::BTreeSet;
use wathaeq_core::marks::{
    exchange::{export, export_web, import, Export},
    Drawing, Mark, MarkId, Measurement, Unit,
};
use wathaeq_core::{EditSession, Limits, MarkKind, NewMark, Quad, ReviewState, SaveMode};

const DATE: &str = "D:20261230101500Z";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Format {
    Xfdf,
    Fdf,
    Web,
}
const FORMATS: [Format; 3] = [Format::Xfdf, Format::Fdf, Format::Web];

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
        Format::Xfdf => export(edit, &rows, false),
        Format::Fdf => export(edit, &rows, true),
        Format::Web => export_web(edit, &rows),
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

fn path(points: &[[f64; 2]], starts: &[usize]) -> Drawing {
    Drawing {
        points: points.to_vec(),
        width: 3.,
        opacity: 0.75,
        fill: Some([240, 240, 90]),
        starts: starts.to_vec(),
        closed: false,
    }
}

#[test]
fn drawings_of_this_app_go_out_as_they_were_moved_last() {
    let mut edit = open(&blank());
    let strokes = [[20., 20.], [40., 60.3], [55., 21.], [60., 30.], [70., 35.]];
    let mark = new(MarkKind::Ink, "خط");
    let pen = edit
        .add_drawing(0, mark, path(&strokes, &[3]))
        .expect("two strokes");
    for (kind, ends) in [
        (MarkKind::Line, [[100., 20.], [150., 20.]]),
        (MarkKind::Arrow, [[150., 40.], [100., 60.]]),
        (MarkKind::Rectangle, [[250., 90.], [200., 20.]]),
        (MarkKind::Oval, [[260., 20.], [330., 90.]]),
    ] {
        edit.add_drawing(0, new(kind, ""), path(&ends, &[]))
            .unwrap();
    }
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
        let some = export(&edit, &all, fdf).unwrap();
        assert_eq!((some.exported, some.skipped), (1, 4));
        let whole = export(&edit, &kept, fdf).unwrap();
        assert_eq!((whole.exported, whole.skipped), (1, 0));
        let none = export(&edit, &rest, fdf).unwrap();
        assert_eq!((none.exported, none.skipped), (0, 4));
        assert!(export(&edit, &[], fdf).is_err());
    }
    let some = export_web(&edit, &all).unwrap();
    assert_eq!((some.exported, some.skipped), (1, 4));
    let none = export_web(&edit, &rest).unwrap();
    assert_eq!((none.exported, none.skipped), (0, 4));
    assert!(export_web(&edit, &[]).is_err());

    // A list that was filtered has replies without their comments.
    let note = kept[0].id;
    edit.add_reply(note, "alone", "Omar", DATE).unwrap();
    let alone: Vec<Mark> = edit.marks().0;
    let alone: Vec<Mark> = alone.into_iter().filter(|m| m.text == "alone").collect();
    let none = export(&edit, &alone, false).unwrap();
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
    let mut edit = open(&blank());
    let reply = r#"<text page="0" rect="20,20,40,40" name="r" inreplyto="a"><contents>to it</contents></text>"#;
    let other = file(reply).replace("20,20,40,40", "60,60,80,80");
    let other = other.replace("One", "Two");
    assert_eq!(import(&mut edit, file("").as_bytes()).unwrap(), 1);
    assert_eq!(import(&mut edit, other.as_bytes()).unwrap(), 2);
    let rows = edit.marks().0;
    let two = rows.iter().find(|m| m.text == "Two").unwrap();
    let answer = rows.iter().find(|m| m.text == "to it").unwrap();
    assert_eq!(answer.answers, Some(two.id));
    for format in FORMATS {
        let first = share(&edit, format);
        assert_eq!(names(&first.bytes, format).len(), 3, "{format:?}");
        let mut target = open(&blank());
        assert_eq!(import(&mut target, &first.bytes).unwrap(), 3);
        assert_eq!(seen(&target), seen(&edit));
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
