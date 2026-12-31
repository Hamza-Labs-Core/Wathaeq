// SPDX-License-Identifier: MPL-2.0
//! Making form fields: names in groups, radio buttons, lists and what each field asks for.
#![cfg(feature = "write-text")]

use hayro_syntax::object::{
    Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Stream, String as PdfString,
};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use wathaeq_core::{
    forms::exchange::{export, import, Format, Rejection},
    security::decode_pdf_string,
    DesignProblem, Document, EditSession, Error, FieldDesign, FieldFormat, FieldKind, FieldProblem,
    FieldShape, FieldTool, FieldValue, Form, FormField, Limits, Rect, SaveMode, MAX_FIELD_TEXT,
};

const MODES: [SaveMode; 2] = [SaveMode::Compact, SaveMode::Incremental];

fn font() -> Arc<[u8]> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../wathaeq-slint/tests/NotoNaskhArabic.ttf");
    std::fs::read(path).unwrap().into()
}

/// A small PDF from object bodies 1.., with a classic xref table.
fn pdf(objects: &[String]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in objects.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let (start, size) = (out.len(), objects.len() + 1);
    out.extend_from_slice(
        format!("xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n")
            .as_bytes(),
    );
    out
}

fn open(bytes: &[u8]) -> EditSession {
    EditSession::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

/// Empty pages of 400 by 300 points.
fn blank(pages: usize) -> EditSession {
    let kids: String = (0..pages).map(|i| format!("{} 0 R ", i + 3)).collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {pages} >>"),
    ];
    for _ in 0..pages {
        objects.push("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] >>".into());
    }
    open(&pdf(&objects))
}

fn at(x: f32, y: f32) -> Rect {
    Rect {
        x,
        y,
        w: 100.,
        h: 20.,
    }
}

fn plain() -> FieldDesign {
    FieldDesign::new(FieldShape::Text { multiline: false })
}

fn button(option: &str) -> FieldDesign {
    FieldDesign::new(FieldShape::Radio {
        option: option.into(),
    })
}

fn words(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn list(items: &[&str], multiple: bool) -> FieldDesign {
    FieldDesign::new(FieldShape::List {
        options: words(items),
        multiple,
    })
}

fn combo(items: &[&str], editable: bool) -> FieldDesign {
    FieldDesign::new(FieldShape::Combo {
        options: words(items),
        editable,
    })
}

fn make(edit: &mut EditSession, page: usize, name: &str, design: FieldDesign, place: Rect) {
    edit.design_field(page, name, FieldTool::Field(design), place, false)
        .unwrap_or_else(|e| panic!("{name}: {e}"));
}

/// The reason for a refusal, which leaves everything as it was.
fn refused(edit: &mut EditSession, page: usize, name: &str, tool: FieldTool) -> DesignProblem {
    let before = (edit.revision(), edit.form());
    let why = match edit.design_field(page, name, tool, at(10., 270.), false) {
        Err(Error::FieldDesign(why)) => why,
        other => panic!("{name}: {other:?}"),
    };
    assert_eq!(before, (edit.revision(), edit.form()));
    why
}

fn field<'a>(form: &'a Form, label: &str) -> &'a FormField {
    form.fields
        .iter()
        .find(|f| f.label == label)
        .unwrap_or_else(|| panic!("no field {label}"))
}

fn fill(edit: &mut EditSession, label: &str, value: FieldValue) -> Result<bool, FieldProblem> {
    let id = field(&edit.form(), label).id;
    edit.fill_field(id, value, &font()).unwrap()
}

fn text(t: &str) -> FieldValue {
    FieldValue::Text(t.into())
}

/// The place of a radio button in its group.
fn place_of(edit: &EditSession, group: &str, option: &str) -> usize {
    let form = edit.form();
    let widgets = &field(&form, group).widgets;
    widgets.iter().position(|w| w.option == option).unwrap()
}

fn choose(edit: &mut EditSession, group: &str, option: &str) {
    let at = place_of(edit, group, option);
    assert_eq!(fill(edit, group, FieldValue::On(Some(at))), Ok(true));
}

fn chosen(form: &Form, group: &str) -> Option<String> {
    let group = field(form, group);
    group.on.map(|i| group.widgets[i].option.clone())
}

fn refs(array: &Array<'_>) -> Vec<ObjectIdentifier> {
    let each = array.raw_iter().map(|item| match item {
        MaybeRef::Ref(r) => ObjectIdentifier::from(r),
        MaybeRef::NotRef(_) => panic!("a field that is not an object of its own"),
    });
    each.collect()
}

/// The full names of the fields and how many boxes each has. On the way, every field knows its
/// parent, every box is on exactly one page, nothing points nowhere and nothing runs.
fn tree(bytes: &[u8]) -> BTreeMap<String, usize> {
    let doc = Document::open(bytes.to_vec(), Limits::standalone()).unwrap();
    let xref = doc.raw_pdf().xref();
    let catalog = xref.get::<Dict<'_>>(xref.root_id()).unwrap();

    let mut seen = HashSet::new();
    let mut waiting = vec![Object::Dict(catalog.clone())];
    while let Some(object) = waiting.pop() {
        let mut inside: Vec<MaybeRef<Object<'_>>> = Vec::new();
        let dict = match &object {
            Object::Array(a) => {
                inside.extend(a.raw_iter());
                None
            }
            Object::Dict(d) => Some(d),
            Object::Stream(s) => Some(s.dict()),
            _ => None,
        };
        if let Some(d) = dict {
            // The states of a box can have any name, so only what can act is looked at.
            let acts =
                d.contains_key(b"Subtype") || d.contains_key(b"T") || d.contains_key(b"Pages");
            for action in [&b"A"[..], b"AA", b"OpenAction"] {
                assert!(!acts || !d.contains_key(action), "an action in the file");
            }
            assert!(!d.contains_key(b"JS"), "a script in the file");
            inside.extend(d.entries().map(|(_, value)| value));
        }
        for item in inside {
            match item {
                MaybeRef::NotRef(o) => waiting.push(o),
                MaybeRef::Ref(r) => {
                    let id = ObjectIdentifier::from(r);
                    if seen.insert(id) {
                        let there = xref.get::<Object<'_>>(id);
                        waiting.push(there.unwrap_or_else(|| panic!("{id:?} is gone")));
                    }
                }
            }
        }
    }

    let mut on_pages = Vec::new();
    for page in doc.raw_pdf().pages().iter() {
        let own = page.raw().obj_id();
        let Some(annots) = page.raw().get::<Array<'_>>(b"Annots") else {
            continue;
        };
        for id in refs(&annots) {
            let d = xref.get::<Dict<'_>>(id).unwrap();
            if d.get::<Name<'_>>(b"Subtype").unwrap().as_ref() == b"Widget" {
                assert_eq!(d.get_ref(b"P").map(ObjectIdentifier::from), own);
                on_pages.push(id);
            }
        }
    }

    let mut names = BTreeMap::new();
    let mut boxes = Vec::new();
    let fields = catalog
        .get::<Dict<'_>>(b"AcroForm")
        .and_then(|a| a.get::<Array<'_>>(b"Fields"));
    let mut waiting: Vec<(ObjectIdentifier, Option<ObjectIdentifier>, String)> = Vec::new();
    if let Some(fields) = fields {
        waiting.extend(
            refs(&fields)
                .into_iter()
                .map(|id| (id, None, String::new())),
        );
    }
    while let Some((id, parent, above)) = waiting.pop() {
        let d = xref.get::<Dict<'_>>(id).unwrap();
        assert_eq!(d.get_ref(b"Parent").map(ObjectIdentifier::from), parent);
        let own = d.get::<PdfString<'_>>(b"T");
        let name = match own.map(|t| decode_pdf_string(t.as_bytes())) {
            None => above,
            Some(part) => {
                assert!(!part.contains('.'), "a part of a name holds one level");
                if above.is_empty() {
                    part
                } else {
                    format!("{above}.{part}")
                }
            }
        };
        match d.get::<Array<'_>>(b"Kids") {
            Some(kids) => {
                let kids = refs(&kids);
                assert!(!kids.is_empty(), "an empty group stayed");
                waiting.extend(kids.into_iter().map(|k| (k, Some(id), name.clone())));
            }
            None => {
                *names.entry(name).or_insert(0) += 1;
                boxes.push(id);
            }
        }
    }
    boxes.sort();
    on_pages.sort();
    assert_eq!(boxes, on_pages);
    names
}

fn names(items: &[(&str, usize)]) -> BTreeMap<String, usize> {
    items.iter().map(|(n, c)| (n.to_string(), *c)).collect()
}

/// Read something of the only field in the file, the first one in its tree.
fn first_field<T>(bytes: &[u8], read: impl FnOnce(&Dict<'_>) -> T) -> T {
    let doc = Document::open(bytes.to_vec(), Limits::standalone()).unwrap();
    let xref = doc.raw_pdf().xref();
    let form = xref
        .get::<Dict<'_>>(xref.root_id())
        .and_then(|c| c.get::<Dict<'_>>(b"AcroForm"))
        .unwrap();
    let fields = form.get::<Array<'_>>(b"Fields").unwrap();
    let field = fields.iter::<Dict<'_>>().next().unwrap();
    read(&field)
}

// ---- Names ------------------------------------------------------------------------------------

#[test]
fn names_with_periods_put_fields_into_groups() {
    let parts = [
        ("applicant.address.city", "سارة"),
        ("applicant.address.street", "12 Nile St."),
        ("applicant.name", "Sara Haddad"),
        ("مقدّم الطلب.الاسم الكامل", "سارة حدّاد"),
        ("single", "alone"),
    ];
    let mut edit = blank(1);
    for (i, (name, _)) in parts.iter().enumerate() {
        make(&mut edit, 0, name, plain(), at(10., 10. + 40. * i as f32));
    }
    for (name, value) in parts {
        // Without a description screen readers say the whole name.
        assert_eq!(fill(&mut edit, name, text(value)), Ok(true));
    }
    for mode in MODES {
        let bytes = edit.save_bytes(mode).unwrap();
        assert_eq!(tree(&bytes), names(&parts.map(|(name, _)| (name, 1))));
        let form = open(&bytes).form();
        assert_eq!(form.fields.len(), parts.len());
        for (name, value) in parts {
            assert_eq!(field(&form, name).text, value);
        }
    }
    // A field without a group stays a field of the form itself, with its box in one object.
    let mut edit = blank(1);
    make(&mut edit, 0, "single", plain(), at(10., 10.));
    let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    first_field(&bytes, |d| {
        assert!(!d.contains_key(b"Parent") && !d.contains_key(b"Kids"));
        assert!(d.contains_key(b"Rect") && d.contains_key(b"FT"));
    });
}

#[test]
fn a_file_with_groups_of_its_own_takes_more_fields() {
    let bytes = pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] /Kept (yes) >> >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [6 0 R] >>".into(),
        "<< /T (applicant) /Kids [5 0 R] /Custom 7 >>".into(),
        "<< /T (address) /Parent 4 0 R /Kids [6 0 R] >>".into(),
        "<< /Type /Annot /Subtype /Widget /FT /Tx /T (city) /TU (City) /Parent 5 0 R /P 3 0 R \
         /Rect [10 200 110 220] >>"
            .into(),
    ]);
    let mut edit = open(&bytes);
    make(&mut edit, 0, "applicant.name", plain(), at(10., 10.));
    make(&mut edit, 0, "applicant.address.zip", plain(), at(10., 40.));
    edit.design_field(
        0,
        "applicant.address.city",
        FieldTool::Move,
        at(200., 10.),
        false,
    )
    .unwrap();
    for mode in MODES {
        let saved = edit.save_bytes(mode).unwrap();
        let all = [
            ("applicant.address.city", 1),
            ("applicant.address.zip", 1),
            ("applicant.name", 1),
        ];
        assert_eq!(tree(&saved), names(&all));
        first_field(&saved, |d| assert_eq!(d.get::<i32>(b"Custom"), Some(7)));
    }
}

#[test]
fn names_are_checked_before_anything_changes() {
    let mut edit = blank(1);
    make(&mut edit, 0, "user.name", plain(), at(10., 10.));
    make(&mut edit, 0, "alone", plain(), at(10., 40.));
    let deep = ["a"; 17].join(".");
    let long = "a".repeat(257);
    for (name, why) in [
        ("", DesignProblem::Name),
        ("  \t ", DesignProblem::Name),
        (".", DesignProblem::Name),
        (".user", DesignProblem::Name),
        ("user.", DesignProblem::Name),
        ("user..mail", DesignProblem::Name),
        ("user. .mail", DesignProblem::Name),
        ("user.ma\nil", DesignProblem::Name),
        (long.as_str(), DesignProblem::Name),
        (deep.as_str(), DesignProblem::Depth),
        // A field cannot hold others, and a group is no field.
        ("alone.more", DesignProblem::Group),
        ("user.name.first", DesignProblem::Group),
        ("user", DesignProblem::Group),
        ("user.name", DesignProblem::Taken),
        ("alone", DesignProblem::Taken),
    ] {
        let tool = FieldTool::Field(plain());
        assert_eq!(refused(&mut edit, 0, name, tool), why, "{name:?}");
    }
    // The tools without settings still make fields without groups only.
    assert_eq!(
        refused(&mut edit, 0, "a.b", FieldTool::Text),
        DesignProblem::Name
    );
    for tool in [FieldTool::Move, FieldTool::Remove] {
        for (name, why) in [
            ("gone", DesignProblem::Missing),
            ("user.gone", DesignProblem::Missing),
            ("user", DesignProblem::Group),
        ] {
            assert_eq!(refused(&mut edit, 0, name, tool.clone()), why, "{name:?}");
        }
    }
    // Exactly as long and as deep as allowed.
    make(&mut edit, 0, &"b".repeat(256), plain(), at(10., 70.));
    make(&mut edit, 0, &["c"; 16].join("."), plain(), at(10., 100.));
    let count = tree(&edit.save_bytes(SaveMode::Incremental).unwrap()).len();
    assert_eq!(count, 4);
}

#[test]
fn moving_and_removing_follow_the_full_name() {
    let mut edit = blank(2);
    make(&mut edit, 0, "a.b.one", plain(), at(10., 10.));
    make(&mut edit, 0, "a.b.two", plain(), at(10., 40.));
    make(&mut edit, 0, "a.three", plain(), at(10., 70.));
    make(&mut edit, 1, "far", plain(), at(10., 10.));
    assert_eq!(fill(&mut edit, "a.b.one", text("first")), Ok(true));
    assert_eq!(fill(&mut edit, "a.b.two", text("second")), Ok(true));

    edit.design_field(0, "a.b.one", FieldTool::Move, at(200., 200.), false)
        .unwrap();
    let form = edit.form();
    assert_eq!(field(&form, "a.b.one").text, "first");
    let quad = field(&form, "a.b.one").widgets[0].quad;
    // The page is 300 points high and measured from its bottom.
    for (is, wanted) in [
        (quad[0], 200.),
        (quad[1], 100.),
        (quad[6], 300.),
        (quad[7], 80.),
    ] {
        assert!((is - wanted).abs() < 0.01, "{quad:?}");
    }
    assert_eq!(form.fields[form.order[2].0].label, "a.b.one");

    // A field is moved and removed on the page where it is.
    for tool in [FieldTool::Move, FieldTool::Remove] {
        assert_eq!(refused(&mut edit, 0, "far", tool), DesignProblem::Missing);
    }

    let all = [("a.b.one", 1), ("a.b.two", 1), ("a.three", 1), ("far", 1)];
    let saved = |edit: &EditSession| tree(&edit.save_bytes(SaveMode::Incremental).unwrap());
    let gone = |edit: &mut EditSession, name: &str| {
        edit.design_field(0, name, FieldTool::Remove, at(0., 0.), false)
            .unwrap();
    };
    assert_eq!(saved(&edit), names(&all));
    gone(&mut edit, "a.b.one");
    assert_eq!(saved(&edit), names(&all[1..]));
    assert_eq!(field(&edit.form(), "a.b.two").text, "second");
    // The last field of a group takes the group with it, and a group above that is empty too.
    gone(&mut edit, "a.b.two");
    assert_eq!(saved(&edit), names(&all[2..]));
    gone(&mut edit, "a.three");
    assert_eq!(saved(&edit), names(&all[3..]));
    // So the name is free again.
    make(&mut edit, 0, "a", plain(), at(10., 10.));
    assert_eq!(saved(&edit), names(&[("a", 1), ("far", 1)]));

    for _ in 0..4 {
        edit.undo();
    }
    assert_eq!(saved(&edit), names(&all));
    assert_eq!(field(&edit.form(), "a.b.one").text, "first");
    edit.redo();
    assert_eq!(saved(&edit), names(&all[1..]));
    for mode in MODES {
        let form = open(&edit.save_bytes(mode).unwrap()).form();
        assert_eq!(field(&form, "a.b.two").text, "second");
    }
}

// ---- Radio buttons ----------------------------------------------------------------------------

#[test]
fn radio_buttons_make_one_group_across_pages() {
    for rtl in [false, true] {
        let mut edit = blank(2);
        for (option, page, y) in [
            ("Card", 0, 10.),
            ("Bank transfer", 0, 40.),
            ("نقدًا", 1, 10.),
        ] {
            let design = FieldDesign {
                required: true,
                description: "طريقة الدفع".into(),
                ..button(option)
            };
            let place = Rect {
                w: 16.,
                h: 16.,
                ..at(20., y)
            };
            edit.design_field(page, "payment.method", FieldTool::Field(design), place, rtl)
                .unwrap();
        }
        let label = "طريقة الدفع";
        let form = edit.form();
        assert_eq!(form.fields.len(), 1);
        let group = field(&form, label);
        assert_eq!(group.kind, FieldKind::Radio);
        assert!(group.required && group.is_empty() && group.described);
        let options: Vec<_> = group
            .widgets
            .iter()
            .map(|w| (w.option.as_str(), w.page))
            .collect();
        assert_eq!(
            options,
            [
                ("Card", Some(0)),
                ("Bank transfer", Some(0)),
                ("نقدًا", Some(1))
            ]
        );
        for option in ["Card", "نقدًا"] {
            choose(&mut edit, label, option);
            assert_eq!(chosen(&edit.form(), label).as_deref(), Some(option));
        }
        // One of them stays on.
        assert_eq!(
            fill(&mut edit, label, FieldValue::On(None)),
            Err(FieldProblem::ReadOnly)
        );
        for mode in MODES {
            let bytes = edit.save_bytes(mode).unwrap();
            assert_eq!(tree(&bytes), names(&[("payment.method", 3)]));
            let mut again = open(&bytes);
            assert_eq!(chosen(&again.form(), label).as_deref(), Some("نقدًا"));
            choose(&mut again, label, "Bank transfer");
            let bytes = again.save_bytes(SaveMode::Incremental).unwrap();
            assert_eq!(
                chosen(&open(&bytes).form(), label).as_deref(),
                Some("Bank transfer")
            );
        }
    }
}

#[test]
fn a_radio_group_holds_its_value_and_its_buttons_their_looks() {
    let mut edit = blank(1);
    make(&mut edit, 0, "size", button("Small"), at(10., 10.));
    make(&mut edit, 0, "size", button("Large"), at(10., 40.));
    let look = |bytes: &[u8]| {
        first_field(bytes, |group| {
            assert_eq!(group.get::<Name<'_>>(b"FT").unwrap().as_ref(), b"Btn");
            // Radio buttons of which one stays on.
            assert_eq!(group.get::<i32>(b"Ff"), Some((1 << 15) | (1 << 14)));
            assert!(group.contains_key(b"TU") && !group.contains_key(b"Rect"));
            let kids = group.get::<Array<'_>>(b"Kids").unwrap();
            let states = kids
                .iter::<Dict<'_>>()
                .map(|kid| {
                    assert!(!kid.contains_key(b"T") && !kid.contains_key(b"FT"));
                    let normal = kid
                        .get::<Dict<'_>>(b"AP")
                        .and_then(|a| a.get::<Dict<'_>>(b"N"))
                        .unwrap();
                    assert_eq!(normal.keys().count(), 2);
                    for state in normal.keys() {
                        let drawn = normal.get::<Stream<'_>>(state.as_ref()).unwrap();
                        let drawn = drawn.decoded().unwrap();
                        // Round, in curves.
                        assert!(drawn.windows(3).any(|w| w == b" c "));
                    }
                    kid.get::<Name<'_>>(b"AS").unwrap().as_str().to_string()
                })
                .collect::<Vec<_>>();
            let value = group.get::<Name<'_>>(b"V").unwrap().as_str().to_string();
            (value, states)
        })
    };
    let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert_eq!(look(&bytes), ("Off".to_string(), words(&["Off", "Off"])));
    choose(&mut edit, "size", "Large");
    let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert_eq!(
        look(&bytes),
        ("Large".to_string(), words(&["Off", "Large"]))
    );
    // Another button joins the group without a change to what is chosen.
    make(&mut edit, 0, "size", button("Medium"), at(10., 70.));
    let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert_eq!(
        look(&bytes),
        ("Large".to_string(), words(&["Off", "Large", "Off"]))
    );
}

#[test]
fn radio_buttons_move_and_go_one_at_a_time() {
    let mut edit = blank(2);
    for (option, page, y) in [("A", 0, 10.), ("B", 0, 40.), ("C", 1, 10.)] {
        make(&mut edit, page, "vote.first", button(option), at(10., y));
    }
    make(&mut edit, 0, "vote.note", plain(), at(10., 100.));
    let group = "vote.first";
    choose(&mut edit, group, "C");

    assert_eq!(
        refused(&mut edit, 0, group, FieldTool::Move),
        DesignProblem::OptionNeeded
    );
    for tool in [FieldTool::MoveOption, FieldTool::RemoveOption] {
        for (name, option, why) in [
            (group, "D", DesignProblem::Missing),
            // It is on the other page.
            (group, "C", DesignProblem::Missing),
            ("vote.note", "A", DesignProblem::Missing),
        ] {
            assert_eq!(refused(&mut edit, 0, name, tool(option.into())), why);
        }
    }
    let quad = |edit: &EditSession, option: &str| {
        let at = place_of(edit, group, option);
        field(&edit.form(), group).widgets[at].quad
    };
    let still = quad(&edit, "B");
    edit.design_field(
        0,
        group,
        FieldTool::MoveOption("A".into()),
        at(200., 200.),
        false,
    )
    .unwrap();
    assert!((quad(&edit, "A")[0] - 200.).abs() < 0.01);
    assert_eq!(quad(&edit, "B"), still);
    assert_eq!(chosen(&edit.form(), group).as_deref(), Some("C"));

    let remove = |edit: &mut EditSession, page: usize, option: &str| {
        let tool = FieldTool::RemoveOption(option.into());
        edit.design_field(page, group, tool, at(0., 0.), false)
            .unwrap();
    };
    // A button that is not chosen leaves the choice alone.
    remove(&mut edit, 0, "B");
    assert_eq!(chosen(&edit.form(), group).as_deref(), Some("C"));
    // The chosen one takes the value of the group with it.
    remove(&mut edit, 1, "C");
    assert_eq!(chosen(&edit.form(), group), None);
    for mode in MODES {
        let bytes = edit.save_bytes(mode).unwrap();
        assert_eq!(tree(&bytes), names(&[("vote.first", 1), ("vote.note", 1)]));
        assert_eq!(chosen(&open(&bytes).form(), group), None);
    }
    edit.undo();
    assert_eq!(chosen(&edit.form(), group).as_deref(), Some("C"));
    edit.redo();
    // The last button is the group.
    remove(&mut edit, 0, "A");
    let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert_eq!(tree(&bytes), names(&[("vote.note", 1)]));
}

#[test]
fn a_radio_group_is_removed_from_every_page_at_once() {
    let mut edit = blank(3);
    for (option, page) in [("A", 0), ("B", 1), ("C", 2)] {
        make(&mut edit, page, "vote.first", button(option), at(10., 10.));
        make(
            &mut edit,
            page,
            "vote.first",
            button(&option.repeat(2)),
            at(10., 40.),
        );
    }
    choose(&mut edit, "vote.first", "BB");
    edit.design_field(1, "vote.first", FieldTool::Remove, at(0., 0.), false)
        .unwrap();
    assert!(edit.form().fields.is_empty());
    for mode in MODES {
        assert!(tree(&edit.save_bytes(mode).unwrap()).is_empty());
    }
    edit.undo();
    assert_eq!(edit.form().fields[0].widgets.len(), 6);
    assert_eq!(chosen(&edit.form(), "vote.first").as_deref(), Some("BB"));
}

#[test]
fn options_of_a_radio_group_are_told_apart() {
    let mut edit = blank(1);
    make(&mut edit, 0, "size", button("Small"), at(10., 10.));
    make(&mut edit, 0, "note", plain(), at(10., 40.));
    let long = "x".repeat(128);
    for (name, option, why) in [
        ("size", "Small", DesignProblem::OptionTaken),
        ("size", " Small ", DesignProblem::OptionTaken),
        ("size", "", DesignProblem::Option),
        ("size", "   ", DesignProblem::Option),
        // The state of a button that is not on.
        ("size", "Off", DesignProblem::Option),
        ("size", "a\u{7}b", DesignProblem::Option),
        ("size", long.as_str(), DesignProblem::Option),
        ("note", "Small", DesignProblem::Taken),
        ("size.more", "Small", DesignProblem::Group),
    ] {
        let tool = FieldTool::Field(button(option));
        assert_eq!(refused(&mut edit, 0, name, tool), why, "{name} {option:?}");
    }
    let tool = FieldTool::Field(plain());
    assert_eq!(refused(&mut edit, 0, "size", tool), DesignProblem::Taken);
}

#[test]
fn removing_a_group_keeps_changes_to_the_comments_after_it() {
    let radio = |page: usize, state: &str| {
        format!(
            "<< /Type /Annot /Subtype /Widget /Parent 5 0 R /P {page} 0 R /AS /Off \
             /Rect [10 10 30 30] /AP << /N << /Off 12 0 R /{state} 12 0 R >> >> >>"
        )
    };
    let note = |words: &str| {
        format!("<< /Type /Annot /Subtype /Text /Contents ({words}) /Rect [100 100 120 120] >>")
    };
    let bytes = pdf(&[
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [5 0 R] >> >>".into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [6 0 R 7 0 R 10 0 R] >>"
            .into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [8 0 R 9 0 R 11 0 R] >>"
            .into(),
        "<< /FT /Btn /Ff 49152 /T (vote) /V /Off /Kids [6 0 R 7 0 R 8 0 R 9 0 R] >>".into(),
        radio(3, "A"),
        radio(3, "B"),
        radio(4, "C"),
        radio(4, "D"),
        note("one"),
        note("two"),
        "<< /Type /XObject /Subtype /Form /BBox [0 0 20 20] /Length 0 >>\nstream\n\nendstream"
            .into(),
    ]);
    let mut edit = open(&bytes);
    let notes = edit.marks().0;
    assert_eq!(notes.len(), 2);
    for (note, words) in notes.iter().zip(["first note", "second note"]) {
        edit.edit_mark(note.id, None, Some(words), "D:20261231100000Z")
            .unwrap();
    }
    edit.design_field(0, "vote", FieldTool::Remove, at(0., 0.), false)
        .unwrap();
    for mode in MODES {
        let bytes = edit.save_bytes(mode).unwrap();
        assert!(tree(&bytes).is_empty());
        let read: Vec<_> = open(&bytes).marks().0.into_iter().map(|m| m.text).collect();
        assert_eq!(read, ["first note", "second note"]);
    }
}

// ---- Radio buttons that name their options in a list ------------------------------------------

/// What a radio group holds, by the order of its buttons.
#[derive(Debug, PartialEq)]
struct Group {
    /// The list of options, when it has one.
    list: Option<Vec<String>>,
    value: Option<String>,
    start: Option<String>,
    /// The name of the state in which each button is on, and the state it is in.
    states: Vec<(String, String)>,
}

/// The first radio group in a file. It is the first field, or the first one inside it.
fn radio_group(bytes: &[u8]) -> Group {
    fn read(group: &Dict<'_>) -> Group {
        let name = |d: &Dict<'_>, key: &[u8]| {
            d.get::<Name<'_>>(key)
                .map(|n| String::from_utf8(n.as_ref().to_vec()).unwrap())
        };
        let list = group.get::<Array<'_>>(b"Opt").map(|a| {
            let words: Vec<_> = a
                .iter::<PdfString<'_>>()
                .map(|s| {
                    let text = decode_pdf_string(s.as_bytes());
                    // Letters that are not Latin are UTF-16 with a mark in front.
                    assert_eq!(!text.is_ascii(), s.as_bytes().starts_with(&[0xFE, 0xFF]));
                    text
                })
                .collect();
            assert_eq!(words.len(), a.raw_iter().count());
            words
        });
        let kids = group.get::<Array<'_>>(b"Kids").unwrap();
        let states = kids.iter::<Dict<'_>>().map(|kid| {
            let looks = kid.get::<Dict<'_>>(b"AP").unwrap();
            let normal = looks.get::<Dict<'_>>(b"N").unwrap();
            let on = |d: &Dict<'_>| {
                let mut all = d.keys().map(|k| k.as_ref().to_vec());
                let on = all.find(|k| k != b"Off").unwrap();
                String::from_utf8(on).unwrap()
            };
            if let Some(down) = looks.get::<Dict<'_>>(b"D") {
                assert_eq!(on(&down), on(&normal));
            }
            (on(&normal), name(&kid, b"AS").unwrap())
        });
        Group {
            list,
            value: name(group, b"V"),
            start: name(group, b"DV"),
            states: states.collect(),
        }
    }
    first_field(bytes, |field| {
        if field.contains_key(b"FT") {
            read(field)
        } else {
            let kids = field.get::<Array<'_>>(b"Kids").unwrap();
            read(&kids.iter::<Dict<'_>>().next().unwrap())
        }
    })
}

/// `on` has the name of the state of each button and whether it is on.
fn states(on: &[(&str, bool)]) -> Vec<(String, String)> {
    on.iter()
        .map(|(name, on)| {
            (
                name.to_string(),
                if *on { *name } else { "Off" }.to_string(),
            )
        })
        .collect()
}

/// The group `paint.colour` of another app, with these states. `above` is in the group of fields
/// around it, and `own` in the radio group itself.
fn painted(above: &str, own: &str, names: &[&str], chosen: &str) -> Vec<u8> {
    let first = 7;
    let kids: String = (0..names.len())
        .map(|i| format!("{} 0 R ", first + 2 * i))
        .collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [{kids}] >>"),
        format!("<< /T (paint) {above} /Kids [5 0 R] >>"),
        format!("<< /FT /Btn /Ff 49152 /T (colour) /Parent 4 0 R {own} /Kids [{kids}] >>"),
        "<< /Type /XObject /Subtype /Form /BBox [0 0 20 20] /Length 0 >>\nstream\n\nendstream"
            .into(),
    ];
    for (i, name) in names.iter().enumerate() {
        let (looks, y) = (first + 2 * i + 1, 10 + 30 * i);
        let state = if *name == chosen { *name } else { "Off" };
        objects.push(format!(
            "<< /Type /Annot /Subtype /Widget /Parent 5 0 R /P 3 0 R /AS /{state} \
             /Rect [10 {y} 30 {}] /AP << /N {looks} 0 R /D << /Off 6 0 R /{name} 6 0 R >> >> >>",
            y + 20
        ));
        // The looks can be an object of their own.
        objects.push(format!("<< /{name} 6 0 R /Off 6 0 R >>"));
    }
    // The last object is nothing, for what points to it.
    objects.push("null".into());
    pdf(&objects)
}

/// Red, green and blue in Arabic, as a file holds them.
const COLOURS: &str = "[<FEFF0623062D06450631> (Green) <FEFF0623063206310642>]";
const RED: &str = "أحمر";
const BLUE: &str = "أزرق";

fn remove_option(edit: &mut EditSession, name: &str, option: &str) {
    let tool = FieldTool::RemoveOption(option.into());
    edit.design_field(0, name, tool, at(0., 0.), false).unwrap();
}

#[test]
fn options_in_arabic_are_a_list_of_unicode_text() {
    let mut edit = blank(1);
    let options = ["نقدًا", "Card", "تحويل مصرفي"];
    for (i, option) in options.iter().enumerate() {
        make(
            &mut edit,
            0,
            "pay",
            button(option),
            at(10., 10. + 30. * i as f32),
        );
    }
    let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    let mut wanted = Group {
        list: Some(words(&options)),
        value: Some("Off".into()),
        start: None,
        // Readers have to find these names, so they are plain numbers.
        states: states(&[("0", false), ("1", false), ("2", false)]),
    };
    assert_eq!(radio_group(&bytes), wanted);
    let shown: Vec<_> = field(&edit.form(), "pay")
        .widgets
        .iter()
        .map(|w| w.option.clone())
        .collect();
    assert_eq!(shown, options);

    choose(&mut edit, "pay", "تحويل مصرفي");
    wanted.value = Some("2".into());
    wanted.states = states(&[("0", false), ("1", false), ("2", true)]);
    for mode in MODES {
        let bytes = edit.save_bytes(mode).unwrap();
        assert_eq!(radio_group(&bytes), wanted);
        let mut again = open(&bytes);
        assert_eq!(chosen(&again.form(), "pay").as_deref(), Some("تحويل مصرفي"));
        choose(&mut again, "pay", "نقدًا");
        let bytes = again.save_bytes(SaveMode::Incremental).unwrap();
        assert_eq!(radio_group(&bytes).value.as_deref(), Some("0"));
        assert_eq!(chosen(&open(&bytes).form(), "pay").as_deref(), Some("نقدًا"));
    }
    // The words of a button are its name here too.
    for option in options {
        let tool = FieldTool::Field(button(option));
        assert_eq!(
            refused(&mut edit, 0, "pay", tool),
            DesignProblem::OptionTaken
        );
    }
}

#[test]
fn an_arabic_option_joins_a_group_with_latin_ones() {
    let mut edit = blank(1);
    // An option can look like the number of another button.
    for (i, option) in ["1", "Large"].iter().enumerate() {
        make(
            &mut edit,
            0,
            "size",
            button(option),
            at(10., 10. + 30. * i as f32),
        );
    }
    choose(&mut edit, "size", "Large");
    let before = radio_group(&edit.save_bytes(SaveMode::Incremental).unwrap());
    // Latin options stay the names of the states.
    assert_eq!(before.list, None);
    assert_eq!(before.states, states(&[("1", false), ("Large", true)]));

    make(&mut edit, 0, "size", button("كبير جدًا"), at(10., 100.));
    let after = Group {
        list: Some(words(&["1", "Large", "كبير جدًا"])),
        value: Some("1".into()),
        start: None,
        states: states(&[("0", false), ("1", true), ("2", false)]),
    };
    for mode in MODES {
        let bytes = edit.save_bytes(mode).unwrap();
        assert_eq!(radio_group(&bytes), after);
        assert_eq!(
            chosen(&open(&bytes).form(), "size").as_deref(),
            Some("Large")
        );
    }
    edit.undo();
    let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert_eq!(radio_group(&bytes), before);
    edit.redo();
    for option in ["1", "كبير جدًا", "Large"] {
        choose(&mut edit, "size", option);
        assert_eq!(chosen(&edit.form(), "size").as_deref(), Some(option));
    }
}

#[test]
fn a_list_of_options_follows_the_buttons_that_stay() {
    let own = format!("/Opt {COLOURS} /V /2 /DV /1");
    let bytes = painted("", &own, &["0", "1", "2"], "2");
    let list = [RED, "Green", BLUE];
    let start = open(&bytes);
    let form = start.form();
    let group = field(&form, "colour");
    let shown: Vec<_> = group.widgets.iter().map(|w| w.option.clone()).collect();
    assert_eq!(shown, list);
    assert_eq!(chosen(&form, "colour").as_deref(), Some(BLUE));

    // Which one goes, and what the group and its starting value are then.
    for (gone, value, begin, on) in [
        (0, Some(BLUE), Some("Green"), [false, true]),
        (1, Some(BLUE), None, [false, true]),
        (2, None, Some("Green"), [false, false]),
    ] {
        let mut left = list.to_vec();
        left.remove(gone);
        let state = |option: Option<&str>| {
            option.map(|o| left.iter().position(|l| *l == o).unwrap().to_string())
        };
        let wanted = Group {
            list: Some(words(&left)),
            value: state(value).or(Some("Off".into())),
            start: state(begin),
            states: states(&[("0", on[0]), ("1", on[1])]),
        };
        let mut edit = open(&bytes);
        remove_option(&mut edit, "paint.colour", list[gone]);
        for mode in MODES {
            let saved = edit.save_bytes(mode).unwrap();
            assert_eq!(tree(&saved), names(&[("paint.colour", 2)]));
            assert_eq!(radio_group(&saved), wanted, "without {gone}");
            let mut again = open(&saved);
            assert_eq!(chosen(&again.form(), "colour").as_deref(), value);
            if begin.is_some() {
                assert!(again.clear_form(&font()).unwrap());
                assert_eq!(chosen(&again.form(), "colour").as_deref(), begin);
            }
        }
        edit.undo();
        let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
        assert_eq!(radio_group(&saved), radio_group(&bytes));
    }
}

#[test]
fn a_list_can_say_what_the_states_say() {
    let own = "/Opt [(Red) (Green) (Blue)] /V /Blue /DV /Red";
    let bytes = painted("", own, &["Red", "Green", "Blue"], "Blue");
    let mut edit = open(&bytes);
    remove_option(&mut edit, "paint.colour", "Green");
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    let left = Group {
        list: Some(words(&["Red", "Blue"])),
        value: Some("Blue".into()),
        start: Some("Red".into()),
        states: states(&[("Red", false), ("Blue", true)]),
    };
    assert_eq!(radio_group(&saved), left);
    // Another button gets a number, so the others do too.
    make(&mut edit, 0, "paint.colour", button("أسود"), at(200., 10.));
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    let more = Group {
        list: Some(words(&["Red", "Blue", "أسود"])),
        value: Some("1".into()),
        start: Some("0".into()),
        states: states(&[("0", false), ("1", true), ("2", false)]),
    };
    assert_eq!(radio_group(&saved), more);
    assert_eq!(
        chosen(&open(&saved).form(), "colour").as_deref(),
        Some("Blue")
    );
}

#[test]
fn a_list_that_does_not_fit_its_buttons_is_left_alone() {
    let numbers = ["0", "1", "2"];
    let list = format!("/Opt {COLOURS}");
    for (above, own, on) in [
        // Too few, and too many.
        ("", "/Opt [(Red) (Green)]", numbers),
        ("", "/Opt [(Red) (Green) (Blue) (Black)]", numbers),
        // It belongs to all fields of the group around.
        (list.as_str(), "", numbers),
        // Names that are neither places in the list nor what the list says.
        ("", list.as_str(), ["a", "b", "c"]),
        ("", list.as_str(), ["1", "0", "2"]),
        // Not a list of texts.
        ("", "/Opt [(Red) 5 (Blue)]", numbers),
        ("", "/Opt [(Red) [(g) (Green)] (Blue)]", numbers),
        ("", "/Opt (Red)", numbers),
    ] {
        let bytes = painted(above, own, &on, on[2]);
        let mut edit = open(&bytes);
        let shown: Vec<_> = field(&edit.form(), "colour")
            .widgets
            .iter()
            .map(|w| w.option.clone())
            .collect();
        for option in ["Red", RED, on[0], shown[0].as_str(), "Purple"] {
            let tool = FieldTool::RemoveOption(option.into());
            let why = refused(&mut edit, 0, "paint.colour", tool);
            assert_eq!(why, DesignProblem::Refused, "{own} {option}");
        }
        for option in ["Purple", "بنفسجي"] {
            let tool = FieldTool::Field(button(option));
            let why = refused(&mut edit, 0, "paint.colour", tool);
            assert_eq!(why, DesignProblem::Refused, "{own} {option}");
        }
        // As a whole it can go.
        edit.design_field(0, "paint.colour", FieldTool::Remove, at(0., 0.), false)
            .unwrap();
        assert!(edit.form().fields.is_empty());
    }
    // A list that is too short says nothing about any button.
    let bytes = painted("", "/Opt [(Red) (Green)]", &numbers, "2");
    let form = open(&bytes).form();
    assert_eq!(chosen(&form, "colour").as_deref(), Some("2"));
}

#[test]
fn a_value_from_outside_the_group_is_not_turned_into_another() {
    // The buttons would get other names, and the value above them would then mean another one.
    let own = format!("/Opt {COLOURS}");
    let bytes = painted("/V /2", &own, &["0", "1", "2"], "2");
    let tool = FieldTool::RemoveOption(RED.into());
    let why = refused(&mut open(&bytes), 0, "paint.colour", tool);
    assert_eq!(why, DesignProblem::Refused);

    let bytes = painted("/DV /Red", "", &["Red", "Green"], "Red");
    let tool = FieldTool::Field(button("أزرق"));
    let why = refused(&mut open(&bytes), 0, "paint.colour", tool);
    assert_eq!(why, DesignProblem::Refused);
}

#[test]
fn a_value_above_the_group_does_not_outlive_its_button() {
    let own = format!("/Opt {COLOURS}");
    let numbers = ["0", "1", "2"];
    let latin = ["Red", "Green"];
    for (above, own, names, option) in [
        // The other buttons keep their numbers, and the value above would mean none of them.
        ("/V /2", own.as_str(), &numbers[..], BLUE),
        ("/DV /2", own.as_str(), &numbers[..], BLUE),
        // It means none of them already.
        ("/V /7", own.as_str(), &numbers[..], BLUE),
        // Without a list too.
        ("/V /Green", "", &latin[..], "Green"),
        ("/DV /Green", "", &latin[..], "Green"),
        // What the group gives up would let the one above through.
        ("/DV /Red", "/DV /Green", &latin[..], "Green"),
    ] {
        let bytes = painted(above, own, names, names[0]);
        let mut edit = open(&bytes);
        let tool = FieldTool::RemoveOption(option.into());
        let why = refused(&mut edit, 0, "paint.colour", tool);
        assert_eq!(why, DesignProblem::Refused, "{above} {own}");
        let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
        assert_eq!(radio_group(&saved), radio_group(&bytes));
    }
    // One more button must not become the one that is chosen.
    let mut edit = open(&painted("/V /3", &own, &numbers, "0"));
    let tool = FieldTool::Field(button("Black"));
    let why = refused(&mut edit, 0, "paint.colour", tool);
    assert_eq!(why, DesignProblem::Refused);

    // A value above that still means the same button is no reason to refuse, and neither is one
    // that the group does not use.
    let chosen_here = format!("{own} /V /0");
    for (above, own) in [("/V /0", &own), ("/V /Off", &own), ("/V /2", &chosen_here)] {
        let mut edit = open(&painted(above, own, &numbers, "0"));
        remove_option(&mut edit, "paint.colour", BLUE);
        let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
        let left = radio_group(&saved);
        assert_eq!(left.list, Some(words(&[RED, "Green"])), "{above}");
        assert_eq!(left.states, states(&[("0", true), ("1", false)]));
        assert_eq!(chosen(&open(&saved).form(), "colour").as_deref(), Some(RED));
    }
}

#[test]
fn a_value_of_null_is_no_value() {
    let numbers = ["0", "1", "2"];
    // Null itself, an object that is null, and one that is not there.
    for null in ["null", "13 0 R", "99 0 R"] {
        for (above, own, option) in [
            // The starting value above means the green button, which gets another number.
            ("/DV /1".to_string(), format!("/DV {null} /V /2"), RED),
            ("/V /1".into(), format!("/V {null} /DV /2"), RED),
            // It means the button that goes.
            ("/DV /2".into(), format!("/DV {null} /V /0"), BLUE),
            ("/V /2".into(), format!("/V {null}"), BLUE),
        ] {
            let own = format!("/Opt {COLOURS} {own}");
            let bytes = painted(&above, &own, &numbers, "2");
            let mut edit = open(&bytes);
            let tool = FieldTool::RemoveOption(option.into());
            let why = refused(&mut edit, 0, "paint.colour", tool);
            assert_eq!(why, DesignProblem::Refused, "{above} {own}");
        }
        // Null hides nothing, and it is nothing to protect either.
        for (above, own) in [
            (format!("/V {null} /DV {null}"), "/V /0 /DV /2".to_string()),
            ("/V /0".into(), format!("/V {null} /DV {null}")),
            (format!("/V {null}"), format!("/V {null}")),
        ] {
            let own = format!("/Opt {COLOURS} {own}");
            let mut edit = open(&painted(&above, &own, &numbers, "0"));
            remove_option(&mut edit, "paint.colour", BLUE);
            let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
            let left = radio_group(&saved);
            assert_eq!(left.list, Some(words(&[RED, "Green"])), "{above} {own}");
            assert_eq!(left.start, None);
            assert_eq!(chosen(&open(&saved).form(), "colour").as_deref(), Some(RED));
        }
    }
}

#[test]
fn a_group_has_no_more_options_than_can_be_read() {
    const MOST: usize = 4096;
    let numbers: Vec<String> = (0..MOST).map(|i| i.to_string()).collect();
    let numbers: Vec<&str> = numbers.iter().map(String::as_str).collect();
    let list: String = (0..MOST - 1).map(|i| format!("(c{i}) ")).collect();
    let own = format!("/Opt [{list}] /V /0");
    let mut edit = open(&painted("", &own, &numbers[..MOST - 1], "0"));
    // The last one that fits.
    make(&mut edit, 0, "paint.colour", button("أخير"), at(200., 10.));
    let form = edit.form();
    let group = field(&form, "colour");
    assert_eq!(group.widgets.len(), MOST);
    assert!(group.widgets.iter().any(|w| w.option == "أخير"));
    assert_eq!(chosen(&form, "colour").as_deref(), Some("c0"));
    // Reading so many buttons takes long, so the form is read once and the file after that.
    let full = |edit: &mut EditSession| {
        let before = edit.save_bytes(SaveMode::Incremental).unwrap();
        for option in ["Black", "أسود"] {
            let tool = FieldTool::Field(button(option));
            assert_eq!(
                edit.design_field(0, "paint.colour", tool, at(10., 270.), false),
                Err(Error::FieldDesign(DesignProblem::Refused))
            );
        }
        assert!(edit.save_bytes(SaveMode::Incremental).unwrap() == before);
    };
    full(&mut edit);
    // It can still be changed.
    remove_option(&mut edit, "paint.colour", "أخير");
    let left = radio_group(&edit.save_bytes(SaveMode::Incremental).unwrap());
    assert_eq!(left.list.unwrap().len(), MOST - 1);
    assert_eq!(left.states.len(), MOST - 1);
    assert_eq!(left.value.as_deref(), Some("0"));

    // Without a list the options have the same end.
    full(&mut open(&painted("", "", &numbers, "0")));
}

#[test]
fn buttons_with_the_same_words_are_not_mixed_up_in_data_files() {
    let with = |value: &str| {
        let own = format!("/Opt [(Same) (Same) (Other)] /V /{value}");
        open(&painted("", &own, &["0", "1", "2"], value))
    };
    let on = |edit: &EditSession| field(&edit.form(), "colour").on;
    let full = with("1");
    assert_eq!(on(&full), Some(1));

    // The name of the state says which one.
    let data = export(&full, Format::Fdf).unwrap();
    let shown = String::from_utf8(data.clone()).unwrap();
    assert!(shown.contains("/V /1 "), "{shown}");
    for value in ["Off", "0", "2"] {
        let mut copy = with(value);
        let report = import(&mut copy, &data, &font()).unwrap();
        assert_eq!((report.changed, report.rejected), (1, vec![]), "{value}");
        assert_eq!(on(&copy), Some(1));
        let bytes = copy.save_bytes(SaveMode::Incremental).unwrap();
        assert_eq!(radio_group(&bytes).value.as_deref(), Some("1"));
    }

    // The words alone do not, so nothing is guessed.
    let table = String::from_utf8(export(&full, Format::Csv).unwrap()).unwrap();
    assert!(table.contains("\"Same\""), "{table}");
    let xml = export(&full, Format::Xfdf).unwrap();
    assert!(String::from_utf8_lossy(&xml).contains("<value>Same</value>"));
    for data in [xml, shown.replace("/V /1 ", "/V (Same) ").into_bytes()] {
        for (value, now) in [("Off", None), ("2", Some(2))] {
            let mut copy = with(value);
            let report = import(&mut copy, &data, &font()).unwrap();
            let why = vec![("paint.colour".to_string(), Rejection::SameWords)];
            assert_eq!((report.changed, report.rejected), (0, why), "{value}");
            assert_eq!(on(&copy), now);
        }
        // One of the two that is chosen already has these words.
        for (value, now) in [("0", 0), ("1", 1)] {
            let mut copy = with(value);
            let report = import(&mut copy, &data, &font()).unwrap();
            assert_eq!((report.changed, report.rejected), (0, vec![]), "{value}");
            assert_eq!(on(&copy), Some(now));
        }
    }

    // Words that only one button has are enough.
    let mut copy = full;
    for format in [Format::Xfdf, Format::Fdf] {
        let data = export(&with("2"), format).unwrap();
        import(&mut copy, &data, &font()).unwrap();
        assert_eq!(on(&copy), Some(2));
        copy.undo();
        assert_eq!(on(&copy), Some(1));
    }
}

/// Radio buttons that can all be off, those of which one stays on, and check boxes.
const LOOSE: u32 = 32768;
const STAYS: u32 = 49152;
const BOXES: u32 = 0;

/// The group `paint.colour` with these flags, states and entries, and those of the group around
/// it. `value` is chosen.
fn flagged(flags: u32, above: &str, own: &str, names: &[&str], value: &str) -> EditSession {
    let bytes = painted(above, &format!("{own} /V /{value}"), names, value);
    let file = String::from_utf8(bytes).unwrap();
    // As long as before, for the places of the objects.
    open(
        file.replace("/Ff 49152", &format!("/Ff {flags:05}"))
            .as_bytes(),
    )
}

/// A group with these words, of which `value` is chosen.
fn listed(list: &str, flags: u32, value: &str) -> EditSession {
    let count = list.matches('(').count();
    let own = format!("/Opt [{list}]");
    flagged(flags, "", &own, &["0", "1", "2"][..count], value)
}

/// A radio group with these words. One button has to stay on, or not.
fn worded(list: &str, stays: bool, value: &str) -> EditSession {
    listed(list, if stays { STAYS } else { LOOSE }, value)
}

/// Take in the data, and tell what is chosen then and why anything was refused.
fn take_in(mut edit: EditSession, data: &[u8]) -> (usize, Option<usize>, Vec<Rejection>) {
    let report = import(&mut edit, data, &font()).unwrap();
    let on = field(&edit.form(), "colour").on;
    let why = report.rejected.into_iter().map(|(_, why)| why);
    (report.changed, on, why.collect())
}

fn written(edit: &EditSession, format: Format) -> String {
    String::from_utf8(export(edit, format).unwrap()).unwrap()
}

#[test]
fn a_button_can_have_the_word_off() {
    let in_hex = "<FEFF004F00660066>";
    for stays in [false, true] {
        // The word of one button only.
        let one = "(Off) (On)";
        let full = worded(one, stays, "0");
        let (xml, fdf) = (written(&full, Format::Xfdf), written(&full, Format::Fdf));
        assert!(xml.contains("<value>Off</value>"), "{xml}");
        assert!(fdf.contains(in_hex), "{fdf}");
        for data in [&xml, &fdf, &fdf.replace(in_hex, "(Off)")] {
            for value in ["1", "Off"] {
                let taken = take_in(worded(one, stays, value), data.as_bytes());
                assert_eq!(taken, (1, Some(0), vec![]), "{value} {data}");
            }
            let taken = take_in(worded(one, stays, "0"), data.as_bytes());
            assert_eq!(taken, (0, Some(0), vec![]), "{data}");
        }

        // The word of two buttons.
        let two = "(Off) (Off) (Other)";
        let full = worded(two, stays, "1");
        let (xml, fdf) = (written(&full, Format::Xfdf), written(&full, Format::Fdf));
        assert!(xml.contains("<value>Off</value>"), "{xml}");
        assert!(fdf.contains("/V /1 "), "{fdf}");
        let taken = take_in(worded(two, stays, "2"), fdf.as_bytes());
        assert_eq!(taken, (1, Some(1), vec![]));
        for data in [&xml, &fdf.replace("/V /1 ", "/V (Off) ")] {
            for (value, on) in [("2", Some(2)), ("Off", None)] {
                let taken = take_in(worded(two, stays, value), data.as_bytes());
                assert_eq!(taken, (0, on, vec![Rejection::SameWords]), "{value} {data}");
            }
            for (value, on) in [("0", 0), ("1", 1)] {
                let taken = take_in(worded(two, stays, value), data.as_bytes());
                assert_eq!(taken, (0, Some(on), vec![]), "{value} {data}");
            }
        }

        // The name of the state is no word of a button: nothing is chosen.
        let cleared = |on: usize| {
            if stays {
                (0, Some(on), vec![Rejection::Choice])
            } else {
                (1, None, vec![])
            }
        };
        let state = fdf.replace("/V /1 ", "/V /Off ");
        for list in [one, two] {
            let taken = take_in(worded(list, stays, "1"), state.as_bytes());
            assert_eq!(taken, cleared(1), "{list}");
            let taken = take_in(worded(list, stays, "Off"), state.as_bytes());
            assert_eq!(taken, (0, None, vec![]), "{list}");

            // What is written for a group without a choice does not mean one of its buttons.
            let none = worded(list, stays, "Off");
            for format in [Format::Xfdf, Format::Fdf] {
                let data = written(&none, format);
                let taken = take_in(worded(list, stays, "Off"), data.as_bytes());
                assert_eq!(taken, (0, None, vec![]), "{list} {data}");
                let taken = take_in(worded(list, stays, "1"), data.as_bytes());
                assert_eq!(taken, cleared(1), "{list} {data}");
            }
        }

        // Without such a button the word means what it always did.
        let plain = "(On) (Other)";
        let data = written(&worded(plain, stays, "Off"), Format::Xfdf);
        assert!(data.contains("<value>Off</value>"), "{data}");
        let taken = take_in(worded(plain, stays, "0"), data.as_bytes());
        assert_eq!(taken, cleared(0));
    }
}

/// No choice, the word Off and no words at all are three different things in data files. `group`
/// makes a group with these words and this value, in which one button has to stay on or not.
fn tells_apart(stays: bool, group: impl Fn(&str, &str) -> EditSession) {
    let place = |state: &str| state.parse::<usize>().ok();
    for (list, states) in [
        ("(Off) ()", &["Off", "0", "1"][..]),
        ("(Off) () (Yes)", &["Off", "0", "1", "2"][..]),
    ] {
        for &from in states {
            let full = group(list, from);
            let (xml, fdf) = (written(&full, Format::Xfdf), written(&full, Format::Fdf));
            let (in_xml, in_fdf) = match from {
                "Off" => (r#"<field name="paint.colour"/>"#, "/V /Off "),
                "0" => ("<value>Off</value>", "/V <FEFF004F00660066> "),
                "1" => ("<value></value>", "/V <FEFF> "),
                _ => ("<value>Yes</value>", "/V <FEFF005900650073> "),
            };
            assert!(xml.contains(in_xml), "{list} {from} {xml}");
            assert!(fdf.contains(in_fdf), "{list} {from} {fdf}");
            for data in [&xml, &fdf] {
                for &to in states {
                    let want = if from == to {
                        (0, place(from), vec![])
                    } else if stays && from == "Off" {
                        (0, place(to), vec![Rejection::Choice])
                    } else {
                        (1, place(from), vec![])
                    };
                    let taken = take_in(group(list, to), data.as_bytes());
                    assert_eq!(taken, want, "{list} {to} {data}");
                }
            }
            // A cell of a table has no way to tell them apart, whatever is chosen now.
            assert!(export(&full, Format::Csv).is_err(), "{list} {from}");
        }
    }

    // With one of the two words there is another way to write that nothing is chosen.
    for (list, none, first, second) in [
        ("(Off) (On)", "\"\"", "\"Off\"", "\"On\""),
        ("(On) ()", "\"Off\"", "\"On\"", "\"\""),
    ] {
        for (value, cell) in [("Off", none), ("0", first), ("1", second)] {
            let table = written(&group(list, value), Format::Csv);
            assert!(table.ends_with(&format!("\r\n{cell}\r\n")), "{table}");
        }
    }
    let data = written(&group("(On) ()", "Off"), Format::Xfdf);
    assert!(data.contains("<value>Off</value>"), "{data}");
    let taken = take_in(group("(On) ()", "1"), data.as_bytes());
    let cleared = if stays {
        (0, Some(1), vec![Rejection::Choice])
    } else {
        (1, None, vec![])
    };
    assert_eq!(taken, cleared);
}

#[test]
fn a_button_without_words_is_told_apart_from_no_button() {
    for flags in [LOOSE, STAYS] {
        tells_apart(flags == STAYS, |list, value| listed(list, flags, value));
    }
}

#[test]
fn check_boxes_have_the_words_of_their_list_too() {
    let edit = listed("(Off) ()", BOXES, "1");
    let form = edit.form();
    let boxes = field(&form, "colour");
    assert_eq!((boxes.kind, boxes.on), (FieldKind::CheckBox, Some(1)));
    // The words are for data files. On the page nothing names a check box but its label.
    assert!(boxes.widgets.iter().all(|w| w.option.is_empty()));
    tells_apart(false, |list, value| listed(list, BOXES, value));

    // One box, with words of its own and without.
    let own = "/Opt [<FEFF0646063906450021>]";
    for (own, in_xml, in_fdf) in [
        (own, "<value>نعم!</value>", "/V <FEFF0646063906450021> "),
        ("", "<value>0</value>", "/V /0 "),
    ] {
        let with = |value: &str| flagged(BOXES, "", own, &["0"], value);
        let (on, off) = (with("0"), with("Off"));
        let (xml, fdf) = (written(&on, Format::Xfdf), written(&on, Format::Fdf));
        assert!(xml.contains(in_xml), "{xml}");
        assert!(fdf.contains(in_fdf), "{fdf}");
        // The name of the state says it as well.
        let named = [
            xml.replace(in_xml, "<value>0</value>"),
            fdf.replace(in_fdf, "/V /0 "),
        ];
        for data in [&xml, &fdf, &named[0], &named[1]] {
            assert_eq!(take_in(with("Off"), data.as_bytes()), (1, Some(0), vec![]));
            assert_eq!(take_in(with("0"), data.as_bytes()), (0, Some(0), vec![]));
        }
        for format in [Format::Xfdf, Format::Fdf] {
            let data = written(&off, format);
            assert_eq!(take_in(with("0"), data.as_bytes()), (1, None, vec![]));
            assert_eq!(take_in(with("Off"), data.as_bytes()), (0, None, vec![]));
        }
        assert!(written(&off, Format::Csv).ends_with("\r\n\"Off\"\r\n"));

        // The file has the state, not the words.
        let mut copy = with("Off");
        import(&mut copy, xml.as_bytes(), &font()).unwrap();
        for mode in MODES {
            let saved = radio_group(&copy.save_bytes(mode).unwrap());
            assert_eq!(saved.value.as_deref(), Some("0"));
            assert_eq!(saved.states, states(&[("0", true)]));
        }
    }

    // The same words for two states do not say which one is meant.
    let same = |value: &str| listed("(Same) (Same) (Other)", BOXES, value);
    let (xml, fdf) = (
        written(&same("1"), Format::Xfdf),
        written(&same("1"), Format::Fdf),
    );
    assert!(fdf.contains("/V /1 "), "{fdf}");
    assert_eq!(take_in(same("Off"), fdf.as_bytes()), (1, Some(1), vec![]));
    let why = vec![Rejection::SameWords];
    assert_eq!(take_in(same("Off"), xml.as_bytes()), (0, None, why));
    assert_eq!(take_in(same("1"), xml.as_bytes()), (0, Some(1), vec![]));
}

#[test]
fn check_boxes_that_go_together_can_have_different_words() {
    let twins = |value: &str| flagged(BOXES, "", "/Opt [(One) (Two)]", &["Yes", "Yes"], value);
    let xml = written(&twins("Yes"), Format::Xfdf);
    assert!(xml.contains("<value>One</value>"), "{xml}");
    for data in [
        xml.clone(),
        xml.replace("One", "Two"),
        xml.replace("One", "Yes"),
    ] {
        // They are on already, whichever of them the words are for.
        let taken = take_in(twins("Yes"), data.as_bytes());
        assert_eq!(taken, (0, Some(0), vec![]), "{data}");

        let mut edit = twins("Off");
        let report = import(&mut edit, data.as_bytes(), &font()).unwrap();
        assert_eq!((report.changed, report.rejected), (1, vec![]), "{data}");
        let saved = radio_group(&edit.save_bytes(SaveMode::Incremental).unwrap());
        assert_eq!(saved.value.as_deref(), Some("Yes"));
        assert_eq!(saved.states, states(&[("Yes", true), ("Yes", true)]));
    }
}

/// Ways to say nothing under `/Opt` in a group of `painted` with this many buttons: no entry, null,
/// an object that is null, and one that is not there.
fn no_list(buttons: usize) -> [String; 4] {
    let last = format!("/Opt {} 0 R", 7 + 2 * buttons);
    ["".into(), "/Opt null".into(), last, "/Opt 99 0 R".into()]
}

#[test]
fn a_list_above_a_group_has_the_words_of_its_buttons() {
    let numbers = ["0", "1", "2"];
    for flags in [LOOSE, STAYS, BOXES] {
        for way in 0..4 {
            tells_apart(flags == STAYS, |list, value| {
                let count = list.matches('(').count();
                let (above, none) = (format!("/Opt [{list}]"), no_list(count));
                flagged(flags, &above, &none[way], &numbers[..count], value)
            });
        }

        // The nearest list counts, also when it does not fit. So does one above that does not.
        for (above, own, words) in [
            ("/Opt [(Off) ()]", "/Opt [(Near) (Far)]", "Far"),
            ("/Opt [(Off) ()]", "/Opt []", "1"),
            ("/Opt [(Off) ()]", "/Opt [(Near)]", "1"),
            ("/Opt [(Off) ()]", "/Opt (Near)", "1"),
            ("/Opt [(Off) () (Yes)]", "", "1"),
            ("/Opt [(Off)]", "/Opt null", "1"),
            ("/Opt null", "/Opt null", "1"),
        ] {
            let edit = flagged(flags, above, own, &numbers[..2], "1");
            let xml = written(&edit, Format::Xfdf);
            let value = format!("<value>{words}</value>");
            assert!(xml.contains(&value), "{above} {own} {xml}");
            let form = edit.form();
            let shown = field(&form, "colour").widgets[1].option.as_str();
            assert_eq!(shown, if flags == BOXES { "" } else { words });
        }
    }
}

#[test]
fn a_list_above_a_group_is_not_changed_for_it() {
    let above = format!("/Opt {COLOURS}");
    for own in no_list(3) {
        let bytes = painted(&above, &format!("{own} /V /2"), &["0", "1", "2"], "2");
        let mut edit = open(&bytes);
        assert_eq!(chosen(&edit.form(), "colour").as_deref(), Some(BLUE));
        // Its places are those of these buttons, and it can be the list of other groups too.
        for tool in [
            FieldTool::RemoveOption(RED.into()),
            FieldTool::RemoveOption(BLUE.into()),
            FieldTool::RemoveOption("2".into()),
            FieldTool::Field(button("Black")),
            FieldTool::Field(button("أسود")),
        ] {
            let why = refused(&mut edit, 0, "paint.colour", tool);
            assert_eq!(why, DesignProblem::Refused, "{own}");
        }
        // A new field would have it as well.
        let tool = FieldTool::Field(button("Large"));
        let why = refused(&mut edit, 0, "paint.size", tool);
        assert_eq!(why, DesignProblem::Group);

        // A button can move, by the words that are shown for it.
        let tool = FieldTool::MoveOption(RED.into());
        edit.design_field(0, "paint.colour", tool, at(200., 10.), false)
            .unwrap();
        let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
        assert_eq!(radio_group(&saved), radio_group(&bytes));
        assert_eq!(
            chosen(&open(&saved).form(), "colour").as_deref(),
            Some(BLUE)
        );
    }
}

#[test]
fn a_list_of_null_is_no_list() {
    for (above, own) in no_list(2).iter().zip(no_list(2)) {
        let bytes = painted(above, &format!("{own} /V /Red"), &["Red", "Green"], "Red");
        let mut edit = open(&bytes);
        remove_option(&mut edit, "paint.colour", "Green");
        let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
        let left = Group {
            list: None,
            value: Some("Red".into()),
            start: None,
            states: states(&[("Red", true)]),
        };
        assert_eq!(radio_group(&saved), left, "{own}");
        // The list that the group needs now takes the place of null.
        make(&mut edit, 0, "paint.colour", button(BLUE), at(200., 10.));
        make(&mut edit, 0, "paint.name", plain(), at(200., 50.));
        for mode in MODES {
            let saved = edit.save_bytes(mode).unwrap();
            let more = Group {
                list: Some(words(&["Red", BLUE])),
                value: Some("0".into()),
                start: None,
                states: states(&[("0", true), ("1", false)]),
            };
            assert_eq!(radio_group(&saved), more, "{own}");
            assert_eq!(
                chosen(&open(&saved).form(), "colour").as_deref(),
                Some("Red")
            );
        }
    }
}

/// Fields with these entries on one page, in a group with the entries `above`. Object 5 is `shared`.
fn grouped(above: &str, shared: &str, fields: &[String]) -> Vec<u8> {
    let kids: String = (0..fields.len())
        .map(|i| format!("{} 0 R ", i + 6))
        .collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [{kids}] >>"),
        format!("<< /T (all) {above} /Kids [{kids}] >>"),
        shared.into(),
    ];
    objects.extend(fields.iter().map(|own| {
        format!("<< /Type /Annot /Subtype /Widget /Parent 4 0 R /Rect [10 10 30 30] {own} >>")
    }));
    pdf(&objects)
}

#[test]
fn drop_downs_and_lists_have_the_choices_above_them() {
    let above = "/Opt [[(a) (Amman)] [(c) (Cairo)]]";
    for flags in [0, 131072] {
        let nothing = ["", "/Opt null", "/Opt 5 0 R", "/Opt 99 0 R"];
        let fields = nothing.iter().enumerate();
        let fields: Vec<_> = fields
            .map(|(i, own)| format!("/FT /Ch /Ff {flags} /T (city{i}) {own}"))
            .collect();
        let form = open(&grouped(above, "null", &fields)).form();
        assert_eq!(form.fields.len(), 4);
        for f in &form.fields {
            assert_eq!(f.options, ["Amman", "Cairo"], "{}", f.label);
            assert!(!f.read_only);
        }
    }
}

#[test]
fn a_long_list_above_many_boxes_does_not_use_up_the_form() {
    let long = format!("[{}]", "(AB) ".repeat(4096));
    let boxes: Vec<_> = (0..1000).map(|i| format!("/FT /Btn /T (b{i})")).collect();
    let form = open(&grouped("/Opt 5 0 R", &long, &boxes)).form();
    assert_eq!(form.fields.len(), boxes.len());
}

#[test]
fn data_files_have_the_words_of_the_options() {
    let own = format!("/Opt {COLOURS} /V /Off");
    let empty = painted("", &own, &["0", "1", "2"], "");
    let mut full = open(&empty);
    choose(&mut full, "colour", RED);
    let in_hex = "<FEFF0623062D06450631>";
    for (format, words) in [
        (Format::Xfdf, "<value>أحمر</value>"),
        (Format::Fdf, in_hex),
        (Format::Csv, "\"أحمر\""),
    ] {
        let data = export(&full, format).unwrap();
        let shown = String::from_utf8(data.clone()).unwrap();
        assert!(shown.contains(words), "{shown}");
        if format == Format::Csv {
            continue;
        }
        let mut copy = open(&empty);
        let report = import(&mut copy, &data, &font()).unwrap();
        assert_eq!((report.changed, report.rejected), (1, vec![]));
        assert_eq!(chosen(&copy.form(), "colour").as_deref(), Some(RED));
        let bytes = copy.save_bytes(SaveMode::Incremental).unwrap();
        assert_eq!(radio_group(&bytes).value.as_deref(), Some("0"));
    }
    // Other apps write the name of the state.
    let data = String::from_utf8(export(&full, Format::Fdf).unwrap()).unwrap();
    for (value, now) in [
        ("/2", Some(BLUE)),
        ("(Green)", Some("Green")),
        ("(No)", None),
    ] {
        let mut copy = open(&empty);
        let report = import(&mut copy, data.replace(in_hex, value).as_bytes(), &font()).unwrap();
        assert_eq!(report.changed, usize::from(now.is_some()));
        assert_eq!(chosen(&copy.form(), "colour").as_deref(), now);
    }

    // The words of one button can be the state of another.
    let mut edit = blank(1);
    for (i, option) in ["1", "اثنان"].iter().enumerate() {
        let place = at(10., 10. + 30. * i as f32);
        make(&mut edit, 0, "count", button(option), place);
    }
    let empty = edit.save_bytes(SaveMode::Compact).unwrap();
    choose(&mut edit, "count", "1");
    for format in [Format::Xfdf, Format::Fdf] {
        let data = export(&edit, format).unwrap();
        let mut copy = open(&empty);
        import(&mut copy, &data, &font()).unwrap();
        assert_eq!(chosen(&copy.form(), "count").as_deref(), Some("1"));
    }
}

// ---- Lists ------------------------------------------------------------------------------------

#[test]
fn lists_show_their_choices_and_take_one_or_several() {
    let days = ["Sunday", "Monday", "Tuesday"];
    let mut edit = blank(1);
    let place = |x| Rect {
        h: 80.,
        ..at(x, 10.)
    };
    make(&mut edit, 0, "days.one", list(&days, false), place(10.));
    make(&mut edit, 0, "days.many", list(&days, true), place(200.));
    let form = edit.form();
    for (name, multiple) in [("days.one", false), ("days.many", true)] {
        let f = field(&form, name);
        assert_eq!((f.kind, f.multiple), (FieldKind::List, multiple));
        assert_eq!(f.options, days);
        assert!(f.is_empty());
    }
    assert_eq!(
        fill(&mut edit, "days.one", FieldValue::Items(vec![2, 1])),
        Ok(true)
    );
    assert_eq!(
        fill(&mut edit, "days.many", FieldValue::Items(vec![2, 0])),
        Ok(true)
    );
    for mode in MODES {
        let form = open(&edit.save_bytes(mode).unwrap()).form();
        assert_eq!(field(&form, "days.one").items, [1]);
        assert_eq!(field(&form, "days.many").items, [0, 2]);
    }

    // Before anyone fills it in, the paper has the choices already.
    let mut edit = blank(1);
    make(&mut edit, 0, "day", list(&days, false), place(10.));
    let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    first_field(&bytes, |d| {
        assert_eq!(d.get::<i32>(b"TI"), Some(0));
        let drawn = d
            .get::<Dict<'_>>(b"AP")
            .and_then(|a| a.get::<Stream<'_>>(b"N"))
            .unwrap();
        let drawn = String::from_utf8_lossy(&drawn.decoded().unwrap()).into_owned();
        for day in days {
            assert!(drawn.contains(&format!("({day}) Tj")), "{drawn}");
        }
    });
    let mut edit = blank(1);
    let arabic = ["الأحد", "الاثنين"];
    edit.design_field(
        0,
        "اليوم",
        FieldTool::Field(list(&arabic, true)),
        place(10.),
        true,
    )
    .unwrap();
    let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    first_field(&bytes, |d| {
        let drawn = d
            .get::<Dict<'_>>(b"AP")
            .and_then(|a| a.get::<Stream<'_>>(b"N"))
            .unwrap();
        let fonts = drawn
            .dict()
            .get::<Dict<'_>>(b"Resources")
            .and_then(|r| r.get::<Dict<'_>>(b"Font"))
            .unwrap();
        assert!(!fonts.is_empty());
    });
    assert_eq!(field(&open(&bytes).form(), "اليوم").options, arabic);
}

#[test]
fn drop_downs_take_their_choices_or_any_text() {
    let mut edit = blank(1);
    let cities = ["Amman", "القاهرة"];
    make(
        &mut edit,
        0,
        "city.fixed",
        combo(&cities, false),
        at(10., 10.),
    );
    make(
        &mut edit,
        0,
        "city.free",
        combo(&cities, true),
        at(10., 40.),
    );
    let form = edit.form();
    for (name, editable) in [("city.fixed", false), ("city.free", true)] {
        let f = field(&form, name);
        assert_eq!((f.kind, f.editable), (FieldKind::Combo, editable));
        assert_eq!(f.options, cities);
    }
    assert_eq!(
        fill(&mut edit, "city.fixed", text("Irbid")),
        Err(FieldProblem::ReadOnly)
    );
    assert_eq!(fill(&mut edit, "city.fixed", text("القاهرة")), Ok(true));
    assert_eq!(fill(&mut edit, "city.free", text("Irbid")), Ok(true));
    for mode in MODES {
        let form = open(&edit.save_bytes(mode).unwrap()).form();
        assert_eq!(field(&form, "city.fixed").text, "القاهرة");
        assert_eq!(field(&form, "city.free").text, "Irbid");
    }
}

#[test]
fn choices_are_checked() {
    let mut edit = blank(1);
    let long = "x".repeat(1025);
    for items in [
        &[] as &[&str],
        &["A", "A"],
        &["A", ""],
        &["A", "  "],
        &["A", "b\u{1}"],
        &["A", long.as_str()],
    ] {
        for design in [list(items, true), combo(items, true)] {
            let tool = FieldTool::Field(design);
            assert_eq!(refused(&mut edit, 0, "x", tool), DesignProblem::Choices);
        }
    }
    let many: Vec<String> = (0..4097).map(|i| i.to_string()).collect();
    let tool = FieldTool::Field(FieldDesign::new(FieldShape::Combo {
        options: many,
        editable: false,
    }));
    assert_eq!(refused(&mut edit, 0, "x", tool), DesignProblem::Choices);
}

// ---- What a field asks for --------------------------------------------------------------------

#[test]
fn text_fields_keep_their_lines_and_their_length() {
    let mut edit = blank(1);
    make(
        &mut edit,
        0,
        "form.notes",
        FieldDesign {
            description: "Anything else".into(),
            ..FieldDesign::new(FieldShape::Text { multiline: true })
        },
        Rect {
            h: 60.,
            ..at(10., 10.)
        },
    );
    make(
        &mut edit,
        0,
        "form.code",
        FieldDesign {
            required: true,
            max_len: Some(5),
            ..plain()
        },
        at(10., 100.),
    );
    let form = edit.form();
    let notes = field(&form, "Anything else");
    assert!(notes.multiline && notes.described && !notes.required);
    assert_eq!(notes.max_len, None);
    let code = field(&form, "form.code");
    assert!(!code.multiline && code.required && code.is_empty());
    assert_eq!(code.max_len, Some(5));

    assert_eq!(fill(&mut edit, "Anything else", text("one\ntwo")), Ok(true));
    assert_eq!(
        fill(&mut edit, "form.code", text("123456")),
        Err(FieldProblem::TooLong(5))
    );
    assert_eq!(fill(&mut edit, "form.code", text("12345")), Ok(true));
    for mode in MODES {
        let bytes = edit.save_bytes(mode).unwrap();
        assert_eq!(tree(&bytes), names(&[("form.code", 1), ("form.notes", 1)]));
        let form = open(&bytes).form();
        let notes = field(&form, "Anything else");
        assert!(notes.multiline);
        assert_eq!(notes.text, "one\ntwo");
        let code = field(&form, "form.code");
        assert!(code.required);
        assert_eq!((code.max_len, code.text.as_str()), (Some(5), "12345"));
    }
}

#[test]
fn every_kind_can_be_required_or_read_only_and_described() {
    let shapes = [
        ("Text", FieldShape::Text { multiline: false }),
        ("Tick", FieldShape::Tick),
        (
            "Radio",
            FieldShape::Radio {
                option: "Yes".into(),
            },
        ),
        (
            "List",
            FieldShape::List {
                options: words(&["A", "B"]),
                multiple: false,
            },
        ),
        (
            "Combo",
            FieldShape::Combo {
                options: words(&["A", "B"]),
                editable: false,
            },
        ),
        ("Date", FieldShape::Date),
    ];
    let mut edit = blank(2);
    for (page, locked) in [(0, false), (1, true)] {
        for (i, (name, shape)) in shapes.iter().enumerate() {
            let design = FieldDesign {
                shape: shape.clone(),
                description: format!("وصف {name} {page}"),
                required: !locked,
                read_only: locked,
                max_len: None,
            };
            let name = format!("page{page}.{name}");
            make(
                &mut edit,
                page,
                &name,
                design,
                at(10., 10. + 40. * i as f32),
            );
        }
    }
    for mode in MODES {
        let mut again = open(&edit.save_bytes(mode).unwrap());
        let form = again.form();
        assert_eq!(form.fields.len(), 2 * shapes.len());
        assert_eq!(form.scripted, 0);
        // Nobody can go to a field that takes nothing.
        assert_eq!(form.order.len(), shapes.len());
        for (name, _) in &shapes {
            let open = field(&form, &format!("وصف {name} 0"));
            assert!(open.required && !open.read_only && open.described);
            let locked = field(&form, &format!("وصف {name} 1"));
            assert!(locked.read_only && !locked.required);
        }
        assert_eq!(
            fill(&mut again, "وصف Text 1", text("x")),
            Err(FieldProblem::ReadOnly)
        );
        let date = field(&form, "وصف Date 0");
        assert_eq!(date.format, FieldFormat::Date("yyyy-mm-dd".into()));
        assert_eq!(fill(&mut again, "وصف Date 0", text("2027-03-25")), Ok(true));
        assert_eq!(
            fill(&mut again, "وصف Tick 0", FieldValue::On(Some(0))),
            Ok(true)
        );
    }
}

#[test]
fn a_signature_can_be_in_a_group() {
    let mut edit = blank(1);
    let place = Rect {
        w: 150.,
        h: 48.,
        ..at(40., 60.)
    };
    let sign = FieldDesign::new(FieldShape::Signature);
    make(&mut edit, 0, "approval.المدير", sign, place);
    let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert_eq!(tree(&bytes), names(&[("approval.المدير", 1)]));
    let slots = Document::open(bytes, Limits::standalone())
        .unwrap()
        .signature_slots();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].name, "approval.المدير");
    assert!(slots[0].is_open());
}

#[test]
fn settings_that_do_not_fit_are_refused() {
    let mut edit = blank(1);
    let with = |max_len: usize, shape: FieldShape| FieldDesign {
        max_len: Some(max_len),
        ..FieldDesign::new(shape)
    };
    let line = || FieldShape::Text { multiline: false };
    let described = |words: &str| FieldDesign {
        description: words.into(),
        ..plain()
    };
    for (design, why) in [
        (with(0, line()), DesignProblem::MaxLength),
        (with(MAX_FIELD_TEXT + 1, line()), DesignProblem::MaxLength),
        (with(5, FieldShape::Tick), DesignProblem::MaxLength),
        (with(5, FieldShape::Date), DesignProblem::MaxLength),
        (described(&"x".repeat(1025)), DesignProblem::Description),
        (described("a\u{1}b"), DesignProblem::Description),
    ] {
        let tool = FieldTool::Field(design);
        assert_eq!(refused(&mut edit, 0, "x", tool), why);
    }
    for (x, y, w, h) in [
        (-1., 10., 50., 20.),
        (10., 10., 5., 20.),
        (360., 10., 50., 20.),
        (10., 290., 50., 20.),
        (f32::NAN, 10., 50., 20.),
    ] {
        let tool = FieldTool::Field(plain());
        assert_eq!(
            edit.design_field(0, "x", tool, Rect { x, y, w, h }, false),
            Err(Error::FieldDesign(DesignProblem::Position))
        );
    }
    make(
        &mut edit,
        0,
        "x",
        with(MAX_FIELD_TEXT, line()),
        at(10., 10.),
    );
    assert_eq!(field(&edit.form(), "x").max_len, Some(MAX_FIELD_TEXT));
}

// ---- The looks of a box at another size -------------------------------------------------------

/// The looks of the boxes on the first page: the size each is drawn for, and what is drawn.
fn looks(bytes: &[u8]) -> Vec<([f64; 2], String)> {
    let doc = Document::open(bytes.to_vec(), Limits::standalone()).unwrap();
    let page = doc.raw_pdf().pages()[0].raw();
    let annots = page.get::<Array<'_>>(b"Annots").unwrap();
    let mut out = Vec::new();
    for widget in annots.iter::<Dict<'_>>() {
        let all = widget.get::<Dict<'_>>(b"AP").unwrap();
        let streams: Vec<Stream<'_>> = match all.get::<Stream<'_>>(b"N") {
            Some(one) => vec![one],
            None => {
                let states = all.get::<Dict<'_>>(b"N").unwrap();
                let each = states.keys().map(|k| states.get(k.as_ref()).unwrap());
                each.collect()
            }
        };
        for stream in streams {
            let r = stream
                .dict()
                .get::<hayro_syntax::object::Rect>(b"BBox")
                .unwrap();
            assert!(r.x0.abs() < 0.001 && r.y0.abs() < 0.001);
            let drawn = String::from_utf8_lossy(&stream.decoded().unwrap()).into_owned();
            out.push(([r.x1, r.y1], drawn));
        }
    }
    out
}

fn is_size(size: [f64; 2], w: f64, h: f64) -> bool {
    (size[0] - w).abs() < 0.01 && (size[1] - h).abs() < 0.01
}

/// Left, bottom, right and top of all curves that are drawn.
fn round_part(drawn: &str) -> [f64; 4] {
    let words: Vec<&str> = drawn.split_ascii_whitespace().collect();
    let mut edge = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
    let curves = words.iter().enumerate().filter(|(_, w)| **w == "c");
    for (i, _) in curves {
        let x: f64 = words[i - 2].parse().unwrap();
        let y: f64 = words[i - 1].parse().unwrap();
        edge = [
            edge[0].min(x),
            edge[1].min(y),
            edge[2].max(x),
            edge[3].max(y),
        ];
    }
    edge
}

#[test]
fn a_box_is_drawn_again_for_its_new_size() {
    let tall = Rect {
        x: 50.,
        y: 50.,
        w: 200.,
        h: 60.,
    };
    let several = FieldDesign::new(FieldShape::Text { multiline: true });
    let tick = FieldDesign::new(FieldShape::Tick);
    let date = FieldDesign::new(FieldShape::Date);
    let sign = FieldDesign::new(FieldShape::Signature);
    let days = list(&["Sunday", "Monday", "Tuesday"], true);
    let cases = [
        (plain(), Some(text("hello")), "(hello) Tj"),
        (plain(), Some(text("سارة")), "BT\n"),
        (plain(), None, ""),
        (several, Some(text("one\ntwo")), "(two) Tj"),
        (tick, Some(FieldValue::On(Some(0))), " f Q"),
        (date, Some(text("2027-03-25")), "(2027-03-25) Tj"),
        (days, Some(FieldValue::Items(vec![1])), "(Sunday) Tj"),
        (combo(&["Amman"], false), Some(text("Amman")), "(Amman) Tj"),
        (sign, None, ""),
    ];
    for (design, value, shows) in cases {
        // The value was just entered, or it is in the file.
        for saved in [false, true] {
            let what = format!("{:?} {saved}", design.shape);
            let mut edit = blank(1);
            make(&mut edit, 0, "box", design.clone(), at(10., 10.));
            if let Some(value) = &value {
                assert_eq!(fill(&mut edit, "box", value.clone()), Ok(true), "{what}");
            }
            if saved {
                edit = open(&edit.save_bytes(SaveMode::Compact).unwrap());
            }
            let before = edit.form();
            edit.design_field(0, "box", FieldTool::Move, tall, false)
                .unwrap();
            for (f, g) in before.fields.iter().zip(&edit.form().fields) {
                assert_eq!((&f.text, f.on, &f.items), (&g.text, g.on, &g.items));
            }
            for mode in MODES {
                let all = looks(&edit.save_bytes(mode).unwrap());
                assert!(!all.is_empty());
                for (size, drawn) in &all {
                    assert!(is_size(*size, 200., 60.), "{what}: {size:?}");
                    // A line of one point all around.
                    let line = "0.500 0.500 199.000 59.000 re";
                    assert!(drawn.contains(line), "{what}: {drawn}");
                }
                assert!(all.iter().any(|(_, d)| d.contains(shows)), "{what}");
            }
        }
    }
}

#[test]
fn a_radio_button_stays_round_at_any_size() {
    for options in [["One", "Two"], ["واحد", "اثنان"]] {
        for saved in [false, true] {
            let mut edit = blank(1);
            for (i, option) in options.iter().enumerate() {
                let place = Rect {
                    w: 16.,
                    h: 16.,
                    ..at(10., 10. + 30. * i as f32)
                };
                make(&mut edit, 0, "pick", button(option), place);
            }
            choose(&mut edit, "pick", options[1]);
            if saved {
                edit = open(&edit.save_bytes(SaveMode::Compact).unwrap());
            }
            for (i, option) in options.iter().enumerate() {
                let tool = FieldTool::MoveOption(option.to_string());
                let place = Rect {
                    w: 70.,
                    h: 40.,
                    ..at(10., 10. + 60. * i as f32)
                };
                edit.design_field(0, "pick", tool, place, false).unwrap();
            }
            assert_eq!(chosen(&edit.form(), "pick").as_deref(), Some(options[1]));
            for mode in MODES {
                let bytes = edit.save_bytes(mode).unwrap();
                let all = looks(&bytes);
                assert_eq!(all.len(), 4);
                for (size, drawn) in &all {
                    assert!(is_size(*size, 70., 40.), "{size:?}");
                    // As wide as it is high, in the middle.
                    for (is, wanted) in round_part(drawn).iter().zip([15., 0., 55., 40.]) {
                        assert!((is - wanted).abs() < 0.01, "{drawn}");
                    }
                }
                let form = open(&bytes).form();
                assert_eq!(chosen(&form, "pick").as_deref(), Some(options[1]));
            }
        }
    }
}

#[test]
fn looks_stay_when_the_size_does() {
    let drawing = |edit: &EditSession| {
        let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
        first_field(&bytes, |d| {
            let looks = d.get::<Dict<'_>>(b"AP").unwrap();
            looks.get_ref(b"N").map(ObjectIdentifier::from).unwrap()
        })
    };
    let mut edit = blank(1);
    make(&mut edit, 0, "note", plain(), at(10., 10.));
    let before = drawing(&edit);
    edit.design_field(0, "note", FieldTool::Move, at(200., 100.), false)
        .unwrap();
    assert_eq!(drawing(&edit), before);
    let wider = Rect {
        w: 120.,
        ..at(200., 100.)
    };
    edit.design_field(0, "note", FieldTool::Move, wider, false)
        .unwrap();
    assert_ne!(drawing(&edit), before);

    // What another app drew is not drawn over.
    let mut edit = open(&painted("", "", &["Red", "Green"], "Red"));
    let tool = FieldTool::MoveOption("Red".into());
    edit.design_field(0, "paint.colour", tool, at(200., 100.), false)
        .unwrap();
    let bytes = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert!(looks(&bytes)
        .iter()
        .all(|(size, _)| is_size(*size, 20., 20.)));
}

// ---- Data files -------------------------------------------------------------------------------

#[test]
fn made_fields_exchange_their_data() {
    let mut empty = blank(2);
    let place = |i: usize| at(10., 10. + 35. * i as f32);
    let tall = Rect {
        h: 60.,
        ..at(200., 10.)
    };
    make(&mut empty, 0, "طلب.الاسم", plain(), place(0));
    let notes = FieldDesign::new(FieldShape::Text { multiline: true });
    make(&mut empty, 0, "order.notes", notes, place(1));
    let agree = FieldDesign::new(FieldShape::Tick);
    make(&mut empty, 0, "order.agree", agree, place(2));
    make(&mut empty, 0, "order.pay", button("Card"), place(3));
    make(&mut empty, 1, "order.pay", button("نقدًا"), place(3));
    let days = list(&["Sunday", "الاثنين", "Tuesday"], true);
    make(&mut empty, 0, "order.days", days, tall);
    let city = combo(&["Amman", "Cairo"], true);
    make(&mut empty, 0, "order.city", city, place(5));
    let due = FieldDesign::new(FieldShape::Date);
    make(&mut empty, 0, "order.due", due, place(6));
    let empty = empty.save_bytes(SaveMode::Compact).unwrap();

    let mut full = open(&empty);
    for (label, value) in [
        ("طلب.الاسم", text("سارة حدّاد")),
        ("order.notes", text("one\ntwo")),
        ("order.agree", FieldValue::On(Some(0))),
        ("order.days", FieldValue::Items(vec![0, 1])),
        ("order.city", text("Irbid")),
        ("order.due", text("2027-03-25")),
    ] {
        assert_eq!(fill(&mut full, label, value), Ok(true), "{label}");
    }
    choose(&mut full, "order.pay", "نقدًا");
    let filled = full.form();
    for format in [Format::Xfdf, Format::Fdf] {
        let data = export(&full, format).unwrap();
        let mut copy = open(&empty);
        let report = import(&mut copy, &data, &font()).unwrap();
        assert!(report.rejected.is_empty(), "{:?}", report.rejected);
        assert_eq!(report.changed, 7);
        let read = copy.form();
        for f in &filled.fields {
            let g = field(&read, &f.label);
            assert_eq!(
                (&f.text, f.on, &f.items),
                (&g.text, g.on, &g.items),
                "{format:?}"
            );
        }
        // Nothing chosen is nothing to refuse.
        let none = export(&open(&empty), format).unwrap();
        let report = import(&mut open(&empty), &none, &font()).unwrap();
        assert_eq!((report.changed, report.rejected), (0, vec![]));
        // But a file cannot take back a choice that has to stay.
        let report = import(&mut copy, &none, &font()).unwrap();
        assert_eq!(report.rejected.len(), 1);
        assert_eq!(report.rejected[0].0, "order.pay");
    }
    let table = String::from_utf8(export(&full, Format::Csv).unwrap()).unwrap();
    for cell in [
        "\"طلب.الاسم\"",
        "\"order.pay\"",
        "\"سارة حدّاد\"",
        "\"نقدًا\"",
        "\"2027-03-25\"",
    ] {
        assert!(table.contains(cell), "{table}");
    }
}
