// SPDX-License-Identifier: MPL-2.0
//! Compare the live annotation layer with the saved file, including after a resize.
use std::sync::atomic::AtomicBool;
use wathaeq_core::{marks::Drawing, Document, EditSession, Limits, MarkKind, NewMark, SaveMode};
use wathaeq_render::{render_checked, RenderOptions};

fn pixels(doc: &Document) -> Vec<u8> {
    let image = render_checked(
        doc,
        0,
        1.,
        RenderOptions::default(),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(!image.partial);
    image.rgba.to_vec()
}

#[test]
fn review_paths_survive_recovery_undo_save_and_resize() {
    let base = include_bytes!("../../docs/samples/agreement-en.pdf");
    let open = |bytes| EditSession::open(bytes, Limits::standalone()).unwrap();
    let mut edit = open(base.to_vec());
    let plain = pixels(edit.base_document());
    // The agreement already contains a highlight and a free-text annotation.
    let original = edit.marks();
    let date = "D:20261226153000Z";
    for (kind, key) in [
        (MarkKind::Ink, "/InkList"),
        (MarkKind::Line, "/LE"),
        (MarkKind::Arrow, "/ClosedArrow"),
        (MarkKind::Rectangle, "/Square"),
        (MarkKind::Oval, "/Circle"),
    ] {
        let mut points = vec![[180., 200.], [60., 130.]];
        if kind == MarkKind::Ink {
            points.insert(1, [110., 230.]);
        }
        let mark = NewMark {
            kind,
            quads: Vec::new(),
            text: String::new(),
            author: String::new(),
            color: [255, 0, 0],
            date: date.into(),
        };
        let path = Drawing {
            points,
            width: 3.,
            opacity: 0.5,
            fill: Some([30, 200, 255]),
            starts: Vec::new(),
            closed: false,
        };
        let id = edit.add_drawing(0, mark, path).unwrap();
        assert!(edit.undo());
        assert_eq!(edit.marks(), original);
        assert!(edit.redo());
        assert!(edit.marks().0.iter().any(|m| m.id == id && m.kind == kind));
        let copy = edit.recovery_bytes(None).unwrap();
        let recovered = EditSession::from_recovery(&copy, None, Limits::standalone()).unwrap();
        let live = pixels(&recovered.live_document().unwrap());
        assert!(live != plain, "invisible {kind:?}");
        let bytes = recovered.save_bytes(SaveMode::Incremental).unwrap();
        let suffix = &bytes[base.len()..];
        for token in [key, "/AP", "/ExtGState", "/CA", "/ca", "/BBox", "/BS"] {
            assert!(
                suffix.windows(token.len()).any(|w| w == token.as_bytes()),
                "{token}"
            );
        }
        let mut again = open(bytes);
        assert!(pixels(again.base_document()) == live);
        let mark = again
            .marks()
            .0
            .into_iter()
            .find(|m| m.page == 0 && m.kind == kind)
            .expect("saved drawing");
        assert!(mark.can_move && mark.can_delete && mark.can_recolor);
        again
            .move_mark(
                mark.id,
                [210., 320., 400., 320., 210., 190., 400., 190.],
                date,
            )
            .unwrap();
        again
            .edit_mark(mark.id, Some([0, 0, 255]), None, date)
            .unwrap();
        let moved = open(again.save_bytes(SaveMode::Incremental).unwrap());
        assert!(pixels(moved.base_document()) != live);
        let recolored = moved
            .marks()
            .0
            .into_iter()
            .find(|m| m.id == mark.id)
            .expect("moved drawing");
        assert_eq!(recolored.color, Some([0, 0, 255]));
        again.delete_mark(mark.id).unwrap();
        assert!(pixels(&again.live_document().unwrap()) == plain);
        edit = open(base.to_vec());
    }
}
