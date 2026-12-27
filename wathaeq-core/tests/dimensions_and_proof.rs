// SPDX-License-Identifier: MPL-2.0
//! Read the PDF objects independently of the comment list, including indirect group targets.
use hayro_syntax::object::{Array, Dict, Name, String as PdfString};
use wathaeq_core::{
    create,
    marks::{Measurement, Unit},
    Document, EditSession, Limits, MarkKind, NewMark, PageSize, SaveMode,
};

fn blank() -> EditSession {
    let limits = Limits::standalone();
    EditSession::open(create::blank(1, PageSize::Letter, limits).unwrap(), limits).unwrap()
}

fn mark(kind: MarkKind) -> NewMark {
    NewMark {
        kind,
        quads: vec![[70., 205., 150., 205., 70., 190., 150., 190.]],
        color: [20, 100, 150],
        text: "تعديل ٣".into(),
        author: "Reviewer".into(),
        date: "D:20261227101010Z".into(),
    }
}

fn path(unit: Unit, scale: f64) -> Measurement {
    Measurement {
        points: vec![[40., 40.], [112., 40.]],
        unit,
        scale,
        points_per_unit: 1.,
    }
}

fn check_name(d: &Dict<'_>, key: &[u8], expected: &[u8]) {
    assert_eq!(d.get::<Name<'_>>(key).unwrap().as_ref(), expected);
}
fn annots(doc: &Document) -> Vec<Dict<'_>> {
    doc.raw_pdf().pages()[0]
        .raw()
        .get::<Array<'_>>(b"Annots")
        .unwrap()
        .filter_iter::<Dict<'_>>()
        .collect()
}

#[test]
fn scale_uses_physical_point_size_and_squares_only_for_area() {
    for (unit, inch) in [
        (Unit::Millimetres, 25.4),
        (Unit::Centimetres, 2.54),
        (Unit::Metres, 0.0254),
        (Unit::Inches, 1.),
        (Unit::Feet, 1. / 12.),
        (Unit::Points, 72.),
    ] {
        let mut m = path(unit, 50.);
        m.points_per_unit = 2.;
        assert!((m.value(MarkKind::Distance).unwrap() - inch * 100.).abs() < 1e-8);
        m.points.extend([[112., 112.], [40., 112.]]);
        assert!((m.value(MarkKind::Perimeter).unwrap() - inch * 300.).abs() < 1e-8);
        let area = m.value(MarkKind::Area).unwrap();
        assert!((area - (inch * 100.).powi(2)).abs() < 1e-6);
        m.points.reverse();
        assert_eq!(m.value(MarkKind::Area).unwrap(), area);
    }
    let mut m = path(Unit::Millimetres, 1.);
    assert_eq!(m.label(MarkKind::Distance, true).unwrap(), "٢٥٫٤ مم");
    assert_eq!(m.label(MarkKind::Distance, false).unwrap(), "25.4 mm");
    m.points.push([112., 112.]);
    assert_eq!(m.label(MarkKind::Area, true).unwrap(), "٣٢٢٫٥٨ مم²");
    m.unit = Unit::Metres;
    assert_ne!(m.label(MarkKind::Area, false).unwrap(), "0 m²");
}

#[test]
fn bad_geometry_and_ratios_leave_history_untouched() {
    let mut edit = blank();
    let mut m = path(Unit::Feet, 1.);
    assert!(edit
        .add_measurement(0, mark(MarkKind::Area), m.clone(), false)
        .is_err());
    for bad in [0., -1., f64::INFINITY, f64::NAN] {
        m.scale = bad;
        assert!(edit
            .add_measurement(0, mark(MarkKind::Distance), m.clone(), false)
            .is_err());
    }
    m.scale = 1.;
    for p in [[40., 40.], [f64::NAN, 2.], [0., f64::INFINITY]] {
        m.points[1] = p;
        assert!(edit
            .add_measurement(0, mark(MarkKind::Distance), m.clone(), false)
            .is_err());
    }
    m.points = vec![[1., 2.]; 4097];
    assert!(m.value(MarkKind::Perimeter).is_err());
    assert!(!edit.can_undo());
    assert!(edit.marks().0.is_empty());
}

#[test]
fn dimension_dictionaries_survive_recovery_and_both_save_modes() {
    for mode in [SaveMode::Incremental, SaveMode::Compact] {
        let mut edit = blank();
        let mut m = path(Unit::Inches, 12.);
        edit.add_measurement(0, mark(MarkKind::Distance), m.clone(), false)
            .unwrap();
        m.points.push([112., 112.]);
        edit.add_measurement(0, mark(MarkKind::Perimeter), m.clone(), false)
            .unwrap();
        edit.add_measurement(0, mark(MarkKind::Area), m, true)
            .unwrap();
        assert!(edit.undo());
        assert_eq!(edit.marks().0.len(), 2);
        assert!(edit.redo());
        let copy = edit.recovery_bytes(None).unwrap();
        let recovered = EditSession::from_recovery(&copy, None, Limits::standalone()).unwrap();
        let bytes = recovered.save_bytes(mode).unwrap();
        let doc = Document::open(bytes.clone(), Limits::standalone()).unwrap();
        let entries = annots(&doc);
        assert_eq!(entries.len(), 3);
        for (i, (subtype, intent)) in [
            ("Line", "LineDimension"),
            ("PolyLine", "PolyLineDimension"),
            ("Polygon", "PolygonDimension"),
        ]
        .iter()
        .enumerate()
        {
            let d = &entries[i];
            check_name(d, b"Subtype", subtype.as_bytes());
            check_name(d, b"IT", intent.as_bytes());
            let key: &[u8] = if i == 0 { b"L" } else { b"Vertices" };
            let points = d
                .get::<Array<'_>>(key)
                .unwrap()
                .iter::<f64>()
                .collect::<Vec<_>>();
            assert_eq!(
                points,
                &[40., 40., 112., 40., 112., 112.][..if i == 0 { 4 } else { 6 }]
            );
            assert!(d.get::<Dict<'_>>(b"AP").unwrap().get_ref(b"N").is_some());
            let scale = d.get::<Dict<'_>>(b"Measure").unwrap();
            check_name(&scale, b"Type", b"Measure");
            check_name(&scale, b"Subtype", b"RL");
            assert_eq!(
                scale.get::<PdfString<'_>>(b"R").unwrap().as_bytes(),
                b"1 in = 12 in"
            );
            for (key, c) in [(b"X", 1. / 6.), (b"D", 1.), (b"A", 1.)] {
                let format = scale
                    .get::<Array<'_>>(key)
                    .unwrap()
                    .iter::<Dict<'_>>()
                    .next()
                    .unwrap();
                check_name(&format, b"Type", b"NumberFormat");
                assert!((format.get::<f64>(b"C").unwrap() - c).abs() < 1e-6);
                assert!(format.contains_key(b"U"));
            }
        }
        let reopened = EditSession::open(bytes, Limits::standalone()).unwrap();
        let marks = reopened.marks().0;
        assert_eq!(
            marks.iter().map(|m| m.kind).collect::<Vec<_>>(),
            [MarkKind::Distance, MarkKind::Perimeter, MarkKind::Area]
        );
        assert_eq!(marks[2].text, "٧٢ بوصة²");
    }
}

#[test]
fn replacing_text_is_one_comment_but_two_linked_pdf_objects() {
    for mode in [SaveMode::Incremental, SaveMode::Compact] {
        let mut edit = blank();
        for kind in [MarkKind::Caret, MarkKind::Squiggly, MarkKind::ReplaceText] {
            let mut m = mark(kind);
            if kind != MarkKind::Caret {
                m.quads.push([70., 180., 130., 180., 70., 165., 130., 165.]);
            }
            edit.add_mark(0, m).unwrap();
        }
        assert!(edit.undo());
        assert_eq!(edit.marks().0.len(), 2);
        assert!(edit.redo());
        let saved = edit.save_bytes(mode).unwrap();
        let doc = Document::open(saved.clone(), Limits::standalone()).unwrap();
        let a = annots(&doc);
        assert_eq!(a.len(), 4);
        for (i, name) in ["Caret", "Squiggly", "StrikeOut", "Caret"]
            .iter()
            .enumerate()
        {
            check_name(&a[i], b"Subtype", name.as_bytes());
            assert!(a[i].get::<Dict<'_>>(b"AP").unwrap().get_ref(b"N").is_some());
            if i == 1 || i == 2 {
                assert_eq!(
                    a[i].get::<Array<'_>>(b"QuadPoints")
                        .unwrap()
                        .iter::<f64>()
                        .count(),
                    16
                );
            } else {
                assert!(!a[i].contains_key(b"QuadPoints"));
                check_name(&a[i], b"Sy", b"None");
            }
        }
        check_name(&a[3], b"RT", b"Group");
        assert_eq!(
            a[3].get_ref(b"IRT").unwrap().obj_number,
            a[2].obj_id().unwrap().obj_number
        );
        assert!(!a[0].contains_key(b"IRT"));
        let mut reopened = EditSession::open(saved, Limits::standalone()).unwrap();
        let list = reopened.marks().0;
        assert_eq!(list.len(), 3);
        assert_eq!(list[2].kind, MarkKind::ReplaceText);
        assert_eq!(list[2].text, "تعديل ٣");
        assert!(reopened.replies(list[2].id).is_empty());
        reopened.delete_mark(list[2].id).unwrap();
        assert_eq!(annots(&reopened.live_document().unwrap()).len(), 2);
        assert!(reopened.undo());
        assert_eq!(annots(&reopened.live_document().unwrap()).len(), 4);
        assert!(reopened.redo());
        assert_eq!(annots(&reopened.live_document().unwrap()).len(), 2);
    }
}

#[test]
fn compact_save_does_not_round_a_small_metric_scale_to_zero() {
    let mut edit = blank();
    edit.add_measurement(
        0,
        mark(MarkKind::Distance),
        path(Unit::Metres, 0.001),
        false,
    )
    .unwrap();
    let doc = Document::open(
        edit.save_bytes(SaveMode::Compact).unwrap(),
        Limits::standalone(),
    )
    .unwrap();
    let m = annots(&doc)[0].get::<Dict<'_>>(b"Measure").unwrap();
    let x = m
        .get::<Array<'_>>(b"X")
        .unwrap()
        .iter::<Dict<'_>>()
        .next()
        .unwrap();
    let factor = x.get::<f64>(b"C").unwrap();
    assert!((factor - 0.001 * Unit::Metres.per_point()).abs() < 1e-12);
}
