// SPDX-License-Identifier: MPL-2.0
//! Changing the outline: titles, order and depth, and what must not change with them.
use wathaeq_core::{
    Allowed, BookmarkMove, Document, EditSession, Error, Limits, Protection, SaveMode,
};

/// Four pages. "One" with "One a" and "Web" under it, "Two" with a colour, a named place, and a
/// title for a page that the file does not have.
fn sample() -> Vec<u8> {
    let page = |n: usize| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 {}] >>",
            400 + n
        )
    };
    let bodies = [
        "<< /Type /Catalog /Pages 2 0 R /Outlines 7 0 R /Dests << /here [6 0 R /Fit] >> >>".into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R 6 0 R] /Count 4 >>".into(),
        page(0),
        page(1),
        page(2),
        page(3),
        "<< /Type /Outlines /First 8 0 R /Last 13 0 R /Count 4 >>".into(),
        "<< /Title (One) /Parent 7 0 R /Next 11 0 R /First 9 0 R /Last 10 0 R /Count -2 /Dest [3 0 R /XYZ 10 350 0] >>".into(),
        "<< /Title (One a) /Parent 8 0 R /Next 10 0 R /Dest [4 0 R /FitH 300] >>".into(),
        "<< /Title (Web) /Parent 8 0 R /Prev 9 0 R /A << /S /URI /URI (https://example.org/a) >> >>".into(),
        "<< /Title (Two) /Parent 7 0 R /Prev 8 0 R /Next 12 0 R /C [1 0 0] /F 2 /Dest [5 0 R /Fit] >>".into(),
        "<< /Title (Named) /Parent 7 0 R /Prev 11 0 R /Next 13 0 R /Dest /here >>".into(),
        "<< /Title (Lost) /Parent 7 0 R /Prev 12 0 R /Dest [99 0 R /Fit] >>".to_string(),
    ];
    let mut out = String::from("%PDF-1.7\n");
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in bodies.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out += &format!("{} 0 obj\n{body}\nendobj\n", i + 1);
    }
    let start = out.len();
    let size = bodies.len() + 1;
    out += &format!(
        "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
    );
    out.into_bytes()
}

fn session() -> EditSession {
    EditSession::open(sample(), Limits::attachment()).unwrap()
}

/// The outline as text: two spaces for a level, and the page a title leads to.
fn shown(doc: &Document) -> Vec<String> {
    let line = |item: &wathaeq_core::OutlineItem| {
        let page = item.page.map_or("-".into(), |p| p.to_string());
        format!("{}{} {page}", "  ".repeat(item.depth), item.title)
    };
    doc.outline().iter().map(line).collect()
}

/// What is shown, and that both ways to save say the same.
fn now(edit: &EditSession) -> Vec<String> {
    let live = shown(&edit.live_document().unwrap());
    for mode in [SaveMode::Incremental, SaveMode::Compact] {
        let saved = edit.save_bytes(mode).unwrap();
        if mode == SaveMode::Incremental {
            assert!(saved.starts_with(&sample()), "the original stays as it was");
        }
        let doc = Document::open(saved, Limits::attachment()).unwrap();
        assert_eq!(shown(&doc), live, "{mode:?}");
        assert_eq!(doc.page_count(), edit.page_count());
    }
    live
}

const BEFORE: [&str; 6] = [
    "One 0",
    "  One a 1",
    "  Web -",
    "Two 2",
    "Named 3",
    "Lost -",
];

#[test]
fn a_new_title_comes_after_the_chosen_one_and_goes_to_its_place() {
    let mut edit = session();
    assert_eq!(shown(&edit.live_document().unwrap()), BEFORE);
    let title = "الفصل 2:\n Part two";
    assert_eq!(
        edit.add_bookmark(Some(0), title, 2, Some((12.0, 345.5)))
            .unwrap(),
        3
    );
    let last = edit.add_bookmark(None, "End", 3, None).unwrap();
    assert_eq!(last, 7);
    assert_eq!(
        now(&edit),
        [
            "One 0",
            "  One a 1",
            "  Web -",
            "الفصل 2: Part two 2",
            "Two 2",
            "Named 3",
            "Lost -",
            "End 3"
        ]
    );
    let live = edit.live_document().unwrap();
    assert_eq!(live.outline()[3].at, Some((12.0, 345.5)));
    assert_eq!(live.outline()[0].at, Some((10.0, 350.0)));
    assert_eq!(live.outline()[1].at, Some((0.0, 300.0)));
    edit.undo();
    edit.undo();
    assert!(!edit.is_dirty());
    assert_eq!(shown(&edit.live_document().unwrap()), BEFORE);
    edit.redo();
    assert_eq!(now(&edit)[3], "الفصل 2: Part two 2");
    for empty in ["", " \n\t", "\u{7}"] {
        assert!(edit.add_bookmark(None, empty, 0, None).is_err());
    }
    assert!(edit.add_bookmark(None, "x", 4, None).is_err());
    assert!(edit.add_bookmark(Some(99), "x", 0, None).is_err());
}

#[test]
fn what_else_a_title_holds_stays_when_it_gets_another_name() {
    let mut edit = session();
    edit.rename_bookmark(3, "Second").unwrap();
    edit.rename_bookmark(2, "Site").unwrap();
    assert_eq!(
        now(&edit),
        [
            "One 0",
            "  One a 1",
            "  Site -",
            "Second 2",
            "Named 3",
            "Lost -"
        ]
    );
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    let added = String::from_utf8_lossy(&saved[sample().len()..]).into_owned();
    for kept in [
        "https://example.org/a",
        "/C",
        "/F 2",
        "/here",
        "/XYZ",
        "/Count -2",
    ] {
        assert!(added.contains(kept), "{kept} in {added}");
    }
    assert!(edit.rename_bookmark(6, "x").is_err());
}

#[test]
fn titles_move_with_those_under_them() {
    let mut edit = session();
    use BookmarkMove::{Down, In, Out, Up};
    assert_eq!(edit.move_bookmark(0, Down).unwrap(), Some(1));
    assert_eq!(
        now(&edit),
        [
            "Two 2",
            "One 0",
            "  One a 1",
            "  Web -",
            "Named 3",
            "Lost -"
        ]
    );
    assert_eq!(edit.move_bookmark(1, In).unwrap(), Some(1));
    assert_eq!(
        now(&edit),
        [
            "Two 2",
            "  One 0",
            "    One a 1",
            "    Web -",
            "Named 3",
            "Lost -"
        ]
    );
    assert_eq!(edit.move_bookmark(2, Out).unwrap(), Some(3));
    assert_eq!(
        now(&edit),
        [
            "Two 2",
            "  One 0",
            "    Web -",
            "  One a 1",
            "Named 3",
            "Lost -"
        ]
    );
    assert_eq!(edit.move_bookmark(4, Up).unwrap(), Some(0));
    assert_eq!(now(&edit)[..2], ["Named 3", "Two 2"]);
    let revision = edit.revision();
    for (index, to) in [(0, Up), (0, In), (0, Out), (5, Down)] {
        assert_eq!(
            edit.move_bookmark(index, to).unwrap(),
            None,
            "{index} {to:?}"
        );
    }
    assert_eq!(
        edit.revision(),
        revision,
        "nothing to undo for what did not happen"
    );
}

#[test]
fn deleting_takes_the_titles_under_it_and_can_leave_none() {
    let mut edit = session();
    edit.delete_bookmark(0).unwrap();
    assert_eq!(now(&edit), ["Two 2", "Named 3", "Lost -"]);
    for _ in 0..3 {
        edit.delete_bookmark(0).unwrap();
    }
    assert!(now(&edit).is_empty());
    assert_eq!(edit.add_bookmark(None, "New", 1, None).unwrap(), 0);
    assert_eq!(now(&edit), ["New 1"]);
}

#[test]
fn changed_titles_follow_their_pages() {
    let mut edit = session();
    edit.add_bookmark(None, "Mine", 1, None).unwrap();
    edit.move_pages(&[1], 4).unwrap();
    assert_eq!(
        now(&edit),
        [
            "One 0",
            "  One a 3",
            "  Web -",
            "Two 1",
            "Named 2",
            "Lost -",
            "Mine 3"
        ]
    );
    // Its page goes: the title goes, and what was under it stays.
    edit.delete_pages(&[0]).unwrap();
    assert_eq!(
        now(&edit),
        ["One a 2", "Web -", "Two 0", "Named 1", "Lost -", "Mine 2"]
    );
    edit.rename_bookmark(5, "Still mine").unwrap();
    edit.rename_bookmark(0, "First").unwrap();
    assert_eq!(
        now(&edit),
        [
            "First 2",
            "Web -",
            "Two 0",
            "Named 1",
            "Lost -",
            "Still mine 2"
        ]
    );

    // The pages first, then the titles.
    let mut edit = session();
    edit.delete_pages(&[0]).unwrap();
    let before = shown(&edit.live_document().unwrap());
    edit.rename_bookmark(before.len() - 1, "Last").unwrap();
    let after = now(&edit);
    assert_eq!(after.len(), before.len());
    assert_eq!(after[..after.len() - 1], before[..before.len() - 1]);
    assert!(after[after.len() - 1].starts_with("Last"));
}

#[test]
fn a_file_that_allows_no_changes_keeps_its_titles() {
    let word: String = (0..8u32).map(|i| char::from(b'a' + i as u8)).collect();
    for (change, comment) in [(false, true), (true, false)] {
        let mut edit = session();
        let allowed = Allowed {
            change,
            comment,
            ..Allowed::default()
        };
        let owner = word.to_uppercase();
        edit.protect(Some(Protection::new(&word, &owner, allowed).unwrap()))
            .unwrap();
        let bytes = edit.save_bytes(SaveMode::Compact).unwrap();
        let doc = Document::open_with(bytes.clone(), Some(&word), Limits::attachment()).unwrap();
        let mut edit = EditSession::try_from_document(doc.into(), bytes).unwrap();
        let changed = edit.rename_bookmark(0, "Other");
        if change {
            changed.unwrap();
        } else {
            assert!(matches!(changed, Err(Error::EncryptionUnsupported(_))));
            assert!(!edit.is_dirty());
        }
    }
}

#[test]
fn a_title_view_shares_the_pdf_and_matches_both_writers() {
    let mut edit = session();
    let original = edit.live_document().unwrap();
    edit.rename_bookmark(1, "  New   name  ").unwrap();
    let renamed = edit.bookmark_view(&original, Some).unwrap();
    assert!(std::ptr::eq(original.raw_pdf(), renamed.raw_pdf()));
    assert_eq!(shown(&renamed), now(&edit));
    assert_eq!(shown(&original), BEFORE);
    let added = edit
        .add_bookmark(Some(0), "After", 2, Some((12., 345.5)))
        .unwrap();
    let view = edit
        .bookmark_view(&renamed, |i| Some(if i >= added { i + 1 } else { i }))
        .unwrap();
    assert_eq!(shown(&view), now(&edit));
    assert_eq!(view.outline()[added].at, Some((12., 345.5)));
    assert!(edit.undo());
    assert_eq!(shown(&renamed), now(&edit));
    assert!(edit.redo());
    assert_eq!(shown(&view), now(&edit));
}
