// SPDX-License-Identifier: MPL-2.0
//! Making form fields: names in groups, radio buttons, lists and what each field asks for.
#![cfg(feature = "write-text")]

use hayro_syntax::object::{
    Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Stream, String as PdfString,
};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use wathaeq_core::{
    forms::exchange::{export, import, Format},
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
