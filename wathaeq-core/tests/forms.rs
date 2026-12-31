// SPDX-License-Identifier: MPL-2.0
//! Filling in forms: what is read, what is written, what is refused.

use std::sync::Arc;
use wathaeq_core::{
    EditNotice, EditSession, FieldFormat, FieldKind, FieldProblem, FieldValue, FormField, Limits,
    SaveMode,
};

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

/// One page whose fields are objects 5.. and whose AcroForm has `acro` added.
fn form(acro: &str, page: &str, annots: usize, fields: &[&str]) -> Vec<u8> {
    let refs: String = (0..annots).map(|i| format!("{} 0 R ", i + 5)).collect();
    let mut objects = vec![
        format!(
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [{refs}] /DA (/Helv 0 Tf 0 g) \
             /DR << /Font << /Helv 4 0 R >> >> /Kept (yes) {acro} >> >>"
        ),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [{refs}] {page} >>"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".into(),
    ];
    objects.extend(fields.iter().map(|f| f.to_string()));
    pdf(&objects)
}

fn open(bytes: &[u8]) -> EditSession {
    EditSession::open(bytes.to_vec(), Limits::standalone()).unwrap()
}

fn field<'a>(fields: &'a [FormField], label: &str) -> &'a FormField {
    fields
        .iter()
        .find(|f| f.label == label)
        .unwrap_or_else(|| panic!("no field {label}"))
}

fn fill(edit: &mut EditSession, label: &str, value: FieldValue) -> Result<bool, FieldProblem> {
    let id = field(&edit.form().fields, label).id;
    edit.fill_field(id, value, &font()).unwrap()
}

fn text(t: &str) -> FieldValue {
    FieldValue::Text(t.into())
}

fn contains(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

const NAME: &str = "<< /Type /Annot /Subtype /Widget /FT /Tx /T (name) /TU (Full name) /Ff 2 \
     /Rect [20 250 220 270] /MK << /BC [0 0 0] /BG [1 1 1] >> /RV (old) /Custom 7 >>";

fn all_kinds() -> Vec<u8> {
    form(
        "",
        "",
        9,
        &[
            NAME,
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (when) /Rect [20 220 220 240] \
             /AA << /F << /S /JavaScript /JS (AFDate_FormatEx\\(\"dd/mm/yyyy\"\\);) >> >> >>",
            "<< /Type /Annot /Subtype /Widget /FT /Btn /T (agree) /Rect [20 190 34 204] /AS /Off \
             /AP << /N << /Ja 4 0 R /Off 4 0 R >> >> >>",
            "<< /Type /Annot /Subtype /Widget /Parent 14 0 R /Rect [20 160 34 174] /AS /b >>",
            "<< /Type /Annot /Subtype /Widget /Parent 14 0 R /Rect [40 160 54 174] /AS /Off >>",
            "<< /Type /Annot /Subtype /Widget /FT /Ch /Ff 131072 /T (city) /V (dxb) \
             /Rect [20 130 220 150] /Opt [[(dxb) (Dubai)] [(cai) (Cairo)]] >>",
            "<< /Type /Annot /Subtype /Widget /FT /Ch /Ff 2097152 /T (days) \
             /Rect [20 60 120 120] /Opt [(Sunday) (Monday) (Tuesday)] /I [1] /V (Monday) >>",
            "<< /Type /Annot /Subtype /Widget /FT /Tx /Ff 1 /T (locked) /V (fixed) \
             /Rect [240 250 380 270] >>",
            "<< /Type /Annot /Subtype /Widget /FT /Tx /Ff 4096 /T (notes) /DV (start) /V (start) \
             /Rect [240 60 380 240] >>",
            "<< /FT /Btn /Ff 32768 /T (size) /V /Off /Kids [8 0 R 9 0 R] >>",
        ],
    )
}

#[test]
fn every_kind_of_field_is_filled_in_and_read_back() {
    let bytes = all_kinds();
    let mut edit = open(&bytes);
    let before = edit.form();
    assert_eq!(before.fields.len(), 8);
    let name = field(&before.fields, "Full name");
    assert!(name.required && name.is_empty() && name.described);
    let size = field(&before.fields, "size");
    assert_eq!((size.kind, size.widgets.len()), (FieldKind::Radio, 2));
    let city = field(&before.fields, "city");
    assert_eq!((city.kind, city.text.as_str()), (FieldKind::Combo, "Dubai"));
    assert_eq!(field(&before.fields, "days").items, [1]);
    assert_eq!(
        field(&before.fields, "when").format,
        FieldFormat::Date("dd/mm/yyyy".into())
    );
    assert_eq!(before.order.len(), 8, "every box but the locked one");

    assert_eq!(
        fill(&mut edit, "Full name", text("سارة Ahmed (2)")),
        Ok(true)
    );
    assert_eq!(fill(&mut edit, "when", text("5-3-27")), Ok(true));
    assert_eq!(fill(&mut edit, "agree", FieldValue::On(Some(0))), Ok(true));
    assert_eq!(fill(&mut edit, "size", FieldValue::On(Some(1))), Ok(true));
    assert_eq!(fill(&mut edit, "city", text("Cairo")), Ok(true));
    assert_eq!(
        fill(&mut edit, "days", FieldValue::Items(vec![2, 0])),
        Ok(true)
    );
    assert_eq!(fill(&mut edit, "notes", text("one\r\ntwo")), Ok(true));
    assert_eq!(fill(&mut edit, "notes", text("one\ntwo")), Ok(false));

    let out = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert!(out.starts_with(&bytes), "the original stays at the front");
    let added = &out[bytes.len()..];
    assert!(contains(added, "/Custom 7"), "what is not understood stays");
    assert!(!contains(added, "/RV"), "the old formatted twin is gone");
    assert!(
        contains(added, "(cai)"),
        "the stored value, not the shown one"
    );
    assert!(contains(added, "/Ja"), "the box's own name for on");
    assert!(contains(added, "/FontFile2"));
    assert!(
        added.len() < 40_000,
        "only the letters used: {}",
        added.len()
    );

    for saved in [out, edit.save_bytes(SaveMode::Compact).unwrap()] {
        let form = open(&saved).form();
        let get = |l: &str| field(&form.fields, l).clone();
        assert_eq!(get("Full name").text, "سارة Ahmed (2)");
        assert_eq!(get("when").text, "05/03/2027");
        assert_eq!(get("agree").on, Some(0));
        assert_eq!(get("size").on, Some(1));
        assert_eq!(get("city").text, "Cairo");
        assert_eq!(get("days").items, [0, 2]);
        assert_eq!(get("notes").text, "one\ntwo");
        assert_eq!(get("locked").text, "fixed");
    }
}

#[test]
fn wrong_values_are_explained_and_change_nothing() {
    let mut edit = open(&all_kinds());
    assert_eq!(
        fill(&mut edit, "when", text("31/02/2027")),
        Err(FieldProblem::Date("dd/mm/yyyy".into()))
    );
    assert_eq!(
        fill(&mut edit, "locked", text("x")),
        Err(FieldProblem::ReadOnly)
    );
    assert_eq!(
        fill(&mut edit, "city", text("Paris")),
        Err(FieldProblem::ReadOnly)
    );
    assert_eq!(
        fill(&mut edit, "Full name", text("漢")),
        Err(FieldProblem::Letter('漢'))
    );
    assert!(!edit.is_dirty());
}

#[test]
fn undo_redo_and_clear_go_through_whole_steps() {
    let mut edit = open(&all_kinds());
    fill(&mut edit, "Full name", text("A")).unwrap();
    fill(&mut edit, "Full name", text("B")).unwrap();
    assert!(edit.undo());
    assert_eq!(field(&edit.form().fields, "Full name").text, "A");
    assert!(edit.redo());
    fill(&mut edit, "notes", text("changed")).unwrap();
    assert!(edit.clear_form(&font()).unwrap());
    let form = edit.form();
    assert!(field(&form.fields, "Full name").is_empty());
    assert!(field(&form.fields, "city").is_empty());
    assert_eq!(
        field(&form.fields, "notes").text,
        "start",
        "its starting value"
    );
    assert_eq!(field(&form.fields, "locked").text, "fixed");
    assert!(!edit.clear_form(&font()).unwrap(), "nothing left to clear");
    let again = open(&edit.save_bytes(SaveMode::Incremental).unwrap()).form();
    assert!(field(&again.fields, "city").is_empty());
    assert!(field(&again.fields, "days").is_empty());
    assert!(edit.undo());
    assert_eq!(field(&edit.form().fields, "Full name").text, "B");
}

#[test]
fn bundled_signs_in_a_field_keep_their_value_and_unicode_map() {
    let mut edit = open(&all_kinds());
    let id = field(&edit.form().fields, "Full name").id;
    let value = "OK ✓ محمد ﷺ الله ﷻ";
    let bundled = Arc::from(wathaeq_core::ARABIC_FONT);
    assert_eq!(
        edit.fill_field(id, text(value), &bundled).unwrap(),
        Ok(true)
    );
    let out = edit.save_bytes(SaveMode::Incremental).unwrap();
    let live = open(&out);
    assert_eq!(field(&live.form().fields, "Full name").text, value);
    let doc = live.live_document().unwrap();
    let xref = doc.raw_pdf().xref();
    assert!((1..200)
        .filter_map(|n| {
            xref.get::<hayro_syntax::object::Stream<'_>>(
                hayro_syntax::object::ObjectIdentifier::new(n, 0),
            )
        })
        .filter_map(|s| s
            .decoded()
            .ok()
            .map(|d| String::from_utf8_lossy(&d).into_owned()))
        .any(|map| map.contains("beginbfchar")
            && ["<FDFA>", "<FDFB>", "<2713>"]
                .iter()
                .all(|code| map.contains(*code))));
}

#[test]
fn filled_text_is_drawn_and_can_be_read_from_the_page() {
    let mut edit = open(&all_kinds());
    fill(&mut edit, "Full name", text("سلام")).unwrap();
    let out = edit.save_bytes(SaveMode::Incremental).unwrap();
    let live = open(&out);
    let doc = live.live_document().unwrap();
    let info = doc.raw_pdf();
    // The saved appearance maps its shaped letters back to the typed ones.
    let xref = info.xref();
    let maps: Vec<String> = (1..200)
        .filter_map(|n| {
            xref.get::<hayro_syntax::object::Stream<'_>>(
                hayro_syntax::object::ObjectIdentifier::new(n, 0),
            )
        })
        .filter_map(|s| {
            s.decoded()
                .ok()
                .map(|d| String::from_utf8_lossy(&d).into_owned())
        })
        .filter(|s| s.contains("beginbfchar"))
        .collect();
    assert_eq!(maps.len(), 1, "one font for the whole form");
    for letter in ["0633", "0645"] {
        assert!(maps[0].contains(letter), "{letter}");
    }
}

#[test]
fn turned_boxes_comb_cells_and_damaged_settings_are_drawn() {
    let bytes = form(
        "",
        "",
        4,
        &[
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (turned) /Rect [20 100 40 280] \
             /MK << /R 90 >> >>",
            "<< /Type /Annot /Subtype /Widget /FT /Tx /Ff 16777216 /MaxLen 4 /T (cells) \
             /Rect [60 250 160 270] >>",
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (odd) /DA (/None -1e99 Tf x y z rg) \
             /MK 5 /BS 6 /Q 9 /MaxLen -3 /Rect [60 200 160 220] >>",
            "<< /Type /Annot /Subtype /Widget /FT /Tx /Ff 4096 /T (tiny) /Rect [60 180 63 183] >>",
        ],
    );
    let mut edit = open(&bytes);
    assert_eq!(fill(&mut edit, "turned", text("sideways")), Ok(true));
    assert_eq!(
        fill(&mut edit, "cells", text("12345")),
        Err(FieldProblem::TooLong(4))
    );
    assert_eq!(fill(&mut edit, "cells", text("1234")), Ok(true));
    assert_eq!(fill(&mut edit, "odd", text("ok")), Ok(true));
    assert_eq!(
        fill(&mut edit, "tiny", text(&"many words ".repeat(400))),
        Ok(true)
    );
    let out = edit.save_bytes(SaveMode::Incremental).unwrap();
    assert!(contains(&out, "/Matrix"));
    assert_eq!(field(&open(&out).form().fields, "odd").text, "ok");
}

#[test]
fn boxes_of_one_name_share_a_value_and_rows_follow_the_document() {
    let bytes = form(
        "",
        "/Tabs /R",
        3,
        &[
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (a) /Rect [200 250 300 270] >>",
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (b) /Rect [20 251 120 271] >>",
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (a) /Rect [20 200 120 220] >>",
        ],
    );
    let mut edit = open(&bytes);
    let form = edit.form();
    assert_eq!(form.fields.len(), 2);
    assert_eq!(form.order, [(1, 0), (0, 0), (0, 1)]);
    fill(&mut edit, "a", text("both")).unwrap();
    let out = edit.save_bytes(SaveMode::Incremental).unwrap();
    let added = String::from_utf8_lossy(&out[bytes.len()..]).into_owned();
    assert_eq!(added.matches("/V (both)").count(), 2);
}

#[test]
fn adobe_copies_are_dropped_and_adobe_only_forms_are_named() {
    let bytes = form("/XFA (old values)", "", 1, &[NAME]);
    let mut edit = open(&bytes);
    assert!(edit.form().second_copy && !edit.drops_second_copy());
    fill(&mut edit, "Full name", text("New")).unwrap();
    assert!(edit.drops_second_copy());
    let saved = open(&edit.save_bytes(SaveMode::Incremental).unwrap());
    assert!(!saved.form().second_copy);
    assert_eq!(field(&saved.form().fields, "Full name").text, "New");
    let compact = edit.save_bytes(SaveMode::Compact).unwrap();
    assert!(contains(&bytes, "/Kept"));
    assert!(!open(&compact).form().second_copy);

    let shell = form("/XFA (all of it)", "", 0, &[]);
    let form = open(&shell).form();
    assert!(form.adobe_only && form.fields.is_empty());
}

#[test]
fn certified_forms_can_be_filled_in_when_the_author_allows_it() {
    for (level, notice) in [
        (1, EditNotice::Certified(1)),
        (2, EditNotice::Free),
        (3, EditNotice::Free),
    ] {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> \
             /Perms << /DocMDP 5 0 R >> >>"
                .to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [4 0 R] >>".into(),
            NAME.into(),
        ];
        objects.push(format!(
            "<< /Type /Sig /Filter /Adobe.PPKLite /Contents <3000> /ByteRange [0 0 0 0] \
             /Reference [<< /TransformMethod /DocMDP /TransformParams << /P {level} >> >>] >>"
        ));
        assert_eq!(open(&pdf(&objects)).fill_notice(), notice);
    }
}

#[test]
fn broken_forms_are_read_without_trouble() {
    // A field that is its own parent, one without a place, one that is not a dictionary.
    let bytes = form(
        "",
        "",
        4,
        &[
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (loop) /Parent 5 0 R /Rect [1 1 90 20] >>",
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (nowhere) >>",
            "42",
            "<< /Type /Annot /Subtype /Widget /FT /Ch /T (empty) /Opt [[] 3 null] /V 9 \
             /Rect [1 30 90 90] >>",
        ],
    );
    let mut edit = open(&bytes);
    assert_eq!(edit.form().fields.len(), 2);
    fill(&mut edit, "loop", text("fine")).unwrap();
    fill(&mut edit, "empty", FieldValue::Items(vec![0, 99])).unwrap();
    edit.save_bytes(SaveMode::Incremental).unwrap();
}

#[test]
fn a_list_in_any_script_can_be_chosen_from_and_saved() {
    let bytes = form(
        "",
        "",
        1,
        &[
            "<< /Type /Annot /Subtype /Widget /FT /Ch /T (country) /Rect [20 60 220 120] \
             /Opt [(Egypt) <FEFF0420043E044104410438044F>] >>",
        ],
    );
    let mut edit = open(&bytes);
    // The bundled font of the app, which has no Cyrillic letters.
    let bundled: Arc<[u8]> = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../wathaeq-slint/assets/fonts/Alexandria-UI.ttf"),
    )
    .unwrap()
    .into();
    let id = field(&edit.form().fields, "country").id;
    // Taken or refused with a reason, it must never stop the file from being saved.
    let _ = edit
        .fill_field(id, FieldValue::Items(vec![0]), &bundled)
        .unwrap();
    assert!(edit.live_document().is_ok());
    assert!(edit.save_bytes(SaveMode::Incremental).is_ok());
}

#[test]
fn a_shared_list_of_choices_is_not_copied_for_every_field() {
    const FIELDS: usize = 200;
    let mut objects: Vec<String> = (0..FIELDS)
        .map(|i| {
            format!(
                "<< /Type /Annot /Subtype /Widget /FT /Ch /T (f{i}) /Rect [1 1 90 20] \
                 /Opt {} 0 R >>",
                5 + FIELDS
            )
        })
        .collect();
    objects.push(format!("[{}]", "(x)".repeat(4_096)));
    let fields: Vec<&str> = objects.iter().map(String::as_str).collect();
    let edit = open(&form("", "", FIELDS, &fields));
    let options: usize = edit.form().fields.iter().map(|f| f.options.len()).sum();
    assert!(options <= 100_000, "{options} choices were kept");
}

#[test]
fn filling_in_a_certified_form_that_was_also_signed_is_asked_about() {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R 6 0 R] /SigFlags 3 >> \
         /Perms << /DocMDP 5 0 R >> >>",
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [4 0 R 6 0 R] >>",
        NAME,
        "<< /Type /Sig /Filter /Adobe.PPKLite /Contents <3000> /ByteRange [0 0 0 0] \
         /Reference [<< /TransformMethod /DocMDP /TransformParams << /P 2 >> >>] >>",
        "<< /Type /Annot /Subtype /Widget /FT /Sig /T (second) /V 7 0 R /Rect [0 0 0 0] >>",
        "<< /Type /Sig /Filter /Adobe.PPKLite /Contents <3000> /ByteRange [0 0 0 0] \
         /Reference [<< /TransformMethod /FieldMDP /TransformParams << /Action /All >> >>] >>",
    ]
    .map(String::from);
    assert_ne!(open(&pdf(&objects)).fill_notice(), EditNotice::Free);
}

#[test]
fn text_longer_than_the_field_is_never_cut_in_silence() {
    let bytes = form(
        "",
        "",
        1,
        &["<< /Type /Annot /Subtype /Widget /FT /Tx /T (code) /MaxLen 4 /Rect [20 60 220 80] >>"],
    );
    let mut edit = open(&bytes);
    assert!(fill(&mut edit, "code", text("12345")).is_err());
    assert_eq!(field(&edit.form().fields, "code").text, "");
}

#[test]
fn author_fill_move_remove_and_recover() {
    use wathaeq_core::{FieldTool::*, Rect};
    let mut e = open(&pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] >>".into(),
    ]));
    let at = |x, y| Rect {
        x,
        y,
        w: 100.,
        h: 20.,
    };
    for (name, tool, x, y) in [
        ("left", Text, 10., 10.),
        ("right", Tick, 200., 10.),
        ("day", Date, 10., 50.),
        ("city", Choice(vec!["A".into(), "B".into()]), 10., 90.),
        ("sign", Signature, 10., 130.),
    ] {
        e.design_field(0, name, tool, at(x, y), true).unwrap();
    }
    let f = e.form();
    assert_eq!(f.fields[f.order[0].0].label, "right");
    assert_eq!(f.scripted, 0);
    assert!(fill(&mut e, "day", text("bad")).is_err());
    assert!(fill(&mut e, "day", text("2027-03-25")).unwrap());
    assert!(fill(&mut e, "city", text("B")).unwrap());
    assert!(fill(&mut e, "right", FieldValue::On(Some(0))).unwrap());
    e.design_field(0, "left", Move, at(30., 180.), true)
        .unwrap();
    let copy = e.recovery_bytes(None).unwrap();
    let mut e = EditSession::from_recovery(&copy, None, Limits::standalone()).unwrap();
    for mode in [SaveMode::Compact, SaveMode::Incremental] {
        let bytes = e.save_bytes(mode).unwrap();
        assert!(!contains(&bytes, "JavaScript"));
        let mut saved = open(&bytes);
        let f = saved.form();
        assert_eq!(field(&f.fields, "right").on, Some(0));
        assert_eq!(field(&f.fields, "city").text, "B");
        assert_eq!(field(&f.fields, "day").text, "2027-03-25");
        assert_eq!(f.fields[f.order.last().unwrap().0].label, "left");
        saved
            .design_field(0, "sign", Remove, at(0., 0.), true)
            .unwrap();
    }
    e.design_field(0, "day", Remove, at(0., 0.), true).unwrap();
    assert_eq!(e.form().fields.len(), 3);
    e.undo();
    assert_eq!(e.form().fields.len(), 4);
}

#[test]
fn author_rejects_ambiguous_or_invalid_fields_without_changing_document() {
    use wathaeq_core::{FieldTool::*, Rect};
    let mut e = open(&form(
        "",
        "",
        1,
        &["<< /Subtype /Widget /FT /Tx /T (old) /Rect [0 0 50 20] >>"],
    ));
    let r = Rect {
        x: 10.,
        y: 10.,
        w: 80.,
        h: 22.,
    };
    let before = e.revision();
    for (name, tool) in [
        ("old", Text),
        ("", Tick),
        ("a.b", Date),
        ("list", Choice(vec![])),
        ("gone", Move),
    ] {
        assert!(e.design_field(0, name, tool, r, false).is_err());
    }
    assert!(e
        .design_field(0, "outside", Text, Rect { x: f32::NAN, ..r }, false)
        .is_err());
    assert_eq!(before, e.revision());
    e.design_field(0, "الاسم", Text, r, false).unwrap();
    let f = open(&e.save_bytes(SaveMode::Compact).unwrap()).form();
    assert_eq!(field(&f.fields, "الاسم").kind, FieldKind::Text);
    assert_eq!(field(&f.fields, "old").kind, FieldKind::Text);
}

#[test]
fn author_preserves_other_annotations_and_orders_widgets_for_browser_readers() {
    use hayro_syntax::object::{Array, Dict, String as PdfString};
    use wathaeq_core::{Document, FieldTool, Rect};
    for rtl in [false, true] {
        let mut e = open(&pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [4 0 R] >>".into(),
            "<< /Subtype /Text /Contents (Keep) /Rect [0 0 15 15] >>".into(),
        ]));
        for (name, x) in [("right", 210.), ("left", 10.)] {
            e.design_field(
                0,
                name,
                FieldTool::Text,
                Rect {
                    x,
                    y: 35.,
                    w: 85.,
                    h: 22.,
                },
                rtl,
            )
            .unwrap();
        }
        let doc = Document::open(
            e.save_bytes(SaveMode::Incremental).unwrap(),
            Limits::standalone(),
        )
        .unwrap();
        let raw = doc.raw_pdf().pages()[0].raw();
        let annots = raw.get::<Array<'_>>(b"Annots").unwrap();
        let mut a = annots.filter_iter::<Dict<'_>>();
        assert_eq!(
            a.next()
                .unwrap()
                .get::<PdfString<'_>>(b"Contents")
                .unwrap()
                .as_bytes(),
            b"Keep"
        );
        let expected = if rtl { "right" } else { "left" };
        assert_eq!(
            a.next()
                .unwrap()
                .get::<PdfString<'_>>(b"T")
                .unwrap()
                .as_bytes(),
            expected.as_bytes()
        );
        assert_eq!(a.count(), 1);
    }
}

#[test]
fn flatten_keeps_arabic_drawing_and_leaves_history_alone() {
    let mut edit = open(&form(
        "",
        "",
        1,
        &["<< /Type /Annot /Subtype /Widget /FT /Tx /T (Name) /Rect [20 20 200 60] >>"],
    ));
    let empty = edit.flattened(false, &false.into(), &mut |_| {}).unwrap();
    assert!(open(&empty).form().fields.is_empty());
    fill(&mut edit, "Name", text("سلام")).unwrap();
    let bytes = edit.flattened(false, &false.into(), &mut |_| {}).unwrap();
    assert!(open(&bytes).form().fields.is_empty());
    assert!(!contains(&bytes, "/AcroForm"));
    assert!(contains(&bytes, "/XObject"));
    assert!(edit.undo());
    assert!(edit.redo());
    assert_eq!(edit.form().fields[0].text, "سلام");
    assert!(edit.flattened(false, &true.into(), &mut |_| {}).is_err());
}

#[test]
fn flatten_refuses_to_drop_a_visible_value_without_a_drawing() {
    let edit = open(&form(
        "",
        "",
        1,
        &["<< /Subtype /Widget /FT /Tx /T (Name) /V (Alice) /Rect [20 20 200 60] >>"],
    ));
    assert!(edit.flattened(false, &false.into(), &mut |_| {}).is_err());
}

#[test]
fn dependent_totals_are_saved_and_undone_with_the_input() {
    let bytes = form("", "", 5, &[
        r#"<< /Subtype /Widget /FT /Tx /Ff 1 /T (Grand) /Rect [10 20 110 40] /AA << /C << /S /JavaScript /JS (event.value = this.getField("Subtotal").value * (2 + 1);) >> >> >>"#,
        r#"<< /Subtype /Widget /FT /Tx /Ff 1 /T (Subtotal) /Rect [10 50 110 70] /AA << /C << /S /JavaScript /JS (AFSimple_Calculate("SUM", new Array("A","B"));) >> >> >>"#,
        "<< /Subtype /Widget /FT /Tx /T (A) /Rect [10 80 110 100] >>",
        "<< /Subtype /Widget /FT /Tx /T (B) /V (4) /Rect [10 110 110 130] >>",
        "<< /Subtype /Widget /FT /Tx /T (Custom) /V (old) /Rect [10 140 110 160] /AA << /C << /S /JavaScript /JS (event.value = app.alert(1);) >> >> >>",
    ]);
    let mut edit = open(&bytes);
    assert_eq!(fill(&mut edit, "A", text("2")), Ok(true));
    assert_eq!(edit.form().review, ["Custom"]);
    assert_eq!(field(&edit.form().fields, "Grand").text, "18");
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    let reopened = open(&saved).form();
    assert_eq!(field(&reopened.fields, "Grand").text, "18");
    assert_eq!(field(&reopened.fields, "Subtotal").text, "6");
    assert_eq!(field(&reopened.fields, "Custom").text, "old");
    assert!(contains(&saved[bytes.len()..], "/AP"));
    assert!(edit.undo());
    assert_eq!(field(&edit.form().fields, "Grand").text, "");
}

#[test]
fn accessibility_repairs_a_missing_field_label_and_tab_order() {
    use hayro_syntax::object::{Array, Dict, Name, Object};

    let bytes = form(
        "",
        "",
        1,
        &["<< /Type /Annot /Subtype /Widget /FT /Tx /T (city) /Rect [20 60 220 80] >>"],
    );
    let mut review = open(&bytes).accessibility().unwrap();
    let index = review
        .items()
        .iter()
        .position(|item| item.role == "Field")
        .unwrap();
    assert!(review.findings.iter().any(|f| f.item == Some(index + 1)));
    review.edit(index, "Field", "المدينة").unwrap();
    let copy = review.repair("عنوان", "ar", true).unwrap();
    let reopened = open(&copy);

    // Follow both directions of the widget association, including compressed objects.
    let pdf = reopened.base_document().raw_pdf();
    let page = pdf.pages()[0].raw();
    assert_eq!(page.get::<Name<'_>>(b"Tabs").unwrap().as_str(), "S");
    let annots = page.get::<Array<'_>>(b"Annots").unwrap();
    let widget = annots.iter::<Dict<'_>>().next().unwrap();
    let key = widget.get::<i32>(b"StructParent").unwrap();
    let xref = pdf.xref();
    let catalog = xref.get::<Dict<'_>>(xref.root_id()).unwrap();
    let root = catalog.get::<Dict<'_>>(b"StructTreeRoot").unwrap();
    let tree = root.get::<Dict<'_>>(b"ParentTree").unwrap();
    let nums = tree.get::<Array<'_>>(b"Nums").unwrap();
    let mut entries = nums.iter::<Object<'_>>();
    assert_eq!(entries.next().unwrap().into_i32(), Some(key));
    let tag = entries.next().unwrap().into_dict().unwrap();
    assert_eq!(tag.get::<Name<'_>>(b"S").unwrap().as_str(), "Form");
    let objr = tag.get::<Dict<'_>>(b"K").unwrap();
    assert_eq!(objr.get::<Name<'_>>(b"Type").unwrap().as_str(), "OBJR");
    let target = objr.get::<Dict<'_>>(b"Obj").unwrap();
    assert_eq!(target.obj_id(), Some(widget.obj_id().unwrap()));

    let checked = reopened.accessibility().unwrap();
    assert!(checked
        .items()
        .iter()
        .any(|item| item.role == "Field" && item.description == "المدينة"));
    assert!(!checked
        .findings
        .iter()
        .any(|f| f.en.contains("Tab order") || f.en.contains("no label")));
}

#[test]
fn acrobat_data_uses_export_names_and_values_in_both_directions() {
    use wathaeq_core::forms::exchange::{export, import, Format, Rejection};
    let pdf = all_kinds();
    let mut source = open(&pdf);
    for (label, value) in [
        ("Full name", text("سارة & <A>")),
        ("city", text("Cairo")),
        ("days", FieldValue::Items(vec![0, 2])),
        ("agree", FieldValue::On(Some(0))),
        ("size", FieldValue::On(Some(1))),
        ("notes", text("first\nsecond")),
    ] {
        assert_eq!(fill(&mut source, label, value), Ok(true));
    }
    for format in [Format::Xfdf, Format::Fdf] {
        let data = export(&source, format).unwrap();
        match format {
            Format::Csv => unreachable!(),
            Format::Fdf => {
                assert!(data.starts_with(b"%FDF-1.2"));
                assert!(contains(&data, "/V /Ja"));
                assert!(contains(&data, "/V [<FEFF"));
            }
            Format::Xfdf => {
                assert!(contains(
                    &data,
                    r#"<field name="name"><value>سارة &amp; &lt;A&gt;"#
                ));
                assert!(contains(&data, r#"<field name="city"><value>cai</value>"#));
                assert!(!contains(&data, "Full name"));
            }
        }
        let mut target = open(&pdf);
        let report = import(&mut target, &data, &font()).unwrap();
        assert_eq!(report.changed, 6);
        assert_eq!(
            report.rejected,
            vec![("locked".into(), Rejection::Field(FieldProblem::ReadOnly))]
        );
        assert_eq!(target.form(), source.form());
        let bytes = target.save_bytes(SaveMode::Incremental).unwrap();
        assert_eq!(open(&bytes).form().fields, source.form().fields);
        assert!(target.undo());
        assert_eq!(target.form(), open(&pdf).form());
        assert!(!target.can_undo());
    }
}

#[test]
fn nested_and_indirect_acrobat_fields_and_partial_import() {
    use wathaeq_core::forms::exchange::{import, Rejection};
    let pdf = form(
        "",
        "",
        2,
        &[
            "<< /Subtype /Widget /FT /Tx /Parent 7 0 R /T (part) /Rect [10 10 90 30] /MaxLen 4 >>",
            "<< /Subtype /Widget /FT /Tx /T (code) /Rect [10 40 90 60] /MaxLen 3 >>",
            "<< /T (group) /Kids [5 0 R] >>",
        ],
    );
    let mut edit = open(&pdf);
    let fdf = b"%FDF-1.2\r\n%binary\r\n1 0 obj<</FDF<</Fields 2 0 R>>>>endobj\n2 0 obj [3 0 R <</T(code)/V(1234)>>] endobj\n3 0 obj <</T(group)/Kids [<</T(part)/V 4 0 R>>]>>endobj\n4 0 obj (a\\(b\\)) endobj\ntrailer<</Root 1 0 R>>\n%%EOF";
    let r = import(&mut edit, fdf, &font()).unwrap();
    assert_eq!(r.changed, 1);
    assert_eq!(field(&edit.form().fields, "part").text, "a(b)");
    assert_eq!(
        r.rejected,
        vec![("code".into(), Rejection::Field(FieldProblem::TooLong(3)))]
    );
    let xml = r#"<xfdf xmlns="http://ns.adobe.com/xfdf/"><fields><field name="group"><field name="part"><value>عمر</value></field></field></fields></xfdf>"#;
    assert_eq!(
        import(&mut edit, xml.as_bytes(), &font()).unwrap().changed,
        1
    );
    assert_eq!(field(&edit.form().fields, "part").text, "عمر");
}

#[test]
fn rejected_values_are_all_reported_and_malformed_data_never_edits() {
    use wathaeq_core::forms::exchange::{import, Rejection};
    let mut edit = open(&all_kinds());
    let xfdf = br#"<xfdf><fields>
        <field name="unknown"><value>?</value></field>
        <field name="city"><value>unlisted</value></field>
        <field name="days"><value>Monday</value><value>holiday</value></field>
        <field name="when"><value>yesterday</value></field>
        <field name="name"><value>A</value><value>B</value></field>
        <field name="agree"><value>bad</value></field>
        <field name="locked"><value>different</value></field>
        </fields></xfdf>"#;
    let report = import(&mut edit, xfdf, &font()).unwrap();
    assert_eq!(report.changed, 0);
    assert_eq!(report.rejected.len(), 7);
    assert!(matches!(report.rejected[0].1, Rejection::Unknown));
    assert!(matches!(report.rejected[1].1, Rejection::Choice));
    assert!(matches!(report.rejected[2].1, Rejection::Choice));
    assert!(matches!(
        report.rejected[3].1,
        Rejection::Field(FieldProblem::Date(_))
    ));
    assert!(matches!(report.rejected[4].1, Rejection::Type));
    let fdf = b"%FDF-1.2\n1 0 obj <</FDF<</Fields [<</T(name)/V /Yes>><</T(agree)/V [(Ja)]>>]>>>> endobj trailer<</Root 1 0 R>>";
    let rejected = import(&mut edit, fdf, &font()).unwrap().rejected;
    assert_eq!(
        rejected,
        vec![
            ("name".to_string(), Rejection::Type),
            ("agree".to_string(), Rejection::Type),
        ]
    );
    assert!(import(&mut edit, &xfdf[..xfdf.len() - 2], &font()).is_err());
    let cycle = b"%FDF-1.2\n1 0 obj <</FDF<</Fields [2 0 R]>>>> endobj 2 0 obj <</T(name)/Kids [2 0 R]>> endobj trailer<</Root 1 0 R>>";
    assert!(import(&mut edit, cycle, &font()).is_err());
    assert!(!edit.is_dirty());
}

#[test]
fn a_field_without_a_value_only_clears_buttons() {
    use wathaeq_core::forms::exchange::{import, Rejection};
    let mut edit = open(&all_kinds());
    for (label, value) in [
        ("Full name", text("Sara")),
        ("agree", FieldValue::On(Some(0))),
        ("size", FieldValue::On(Some(1))),
    ] {
        assert_eq!(fill(&mut edit, label, value), Ok(true));
    }
    let before = edit.form();
    let xfdf = br#"<xfdf><fields><field name="name"/><field name="city"/><field name="days"/>
        <field name="agree"/><field name="size"></field></fields></xfdf>"#;
    let report = import(&mut edit, xfdf, &font()).unwrap();
    assert_eq!(report.changed, 2);
    let rejected = ["name", "city", "days"].map(|name| (name.to_string(), Rejection::Type));
    assert_eq!(report.rejected, rejected);
    let after = edit.form();
    for label in ["agree", "size"] {
        assert_eq!(field(&after.fields, label).on, None, "{label}");
    }
    for label in ["Full name", "city", "days"] {
        let (was, is) = (field(&before.fields, label), field(&after.fields, label));
        assert_eq!((&was.text, &was.items), (&is.text, &is.items), "{label}");
    }
}

#[test]
fn spreadsheet_export_keeps_arabic_and_quotes_but_never_evaluates_answers() {
    use wathaeq_core::forms::exchange::{export, Format};
    let pdf = form("", "", 3, &[
        "<< /Subtype /Widget /FT /Tx /T (=label) /Rect [10 10 90 30] >>",
        "<< /Subtype /Widget /FT /Tx /T (secret) /Ff 4 /V (private) /Rect [10 40 90 60] >>",
        "<< /Subtype /Widget /FT /Tx /T (password) /Ff 8192 /V (hidden) /Rect [10 80 90 100] >>",
    ]);
    let mut edit = open(&pdf);
    fill(&mut edit, "=label", text("=1,\"اسم\"")).unwrap();
    let csv = String::from_utf8(export(&edit, Format::Csv).unwrap()).unwrap();
    assert_eq!(csv, "\u{feff}\"'=label\"\r\n\"'=1,\"\"اسم\"\"\"\r\n");
    for format in [Format::Xfdf, Format::Fdf] {
        let bytes = export(&edit, format).unwrap();
        let mut copy = open(&pdf);
        let report = wathaeq_core::forms::exchange::import(&mut copy, &bytes, &font()).unwrap();
        assert_eq!(report.changed, 1);
        assert!(report.rejected.is_empty());
    }
}

// ---- Fields for a certificate signature -----------------------------------------------------

fn blank_page() -> EditSession {
    open(&pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] >>".into(),
    ]))
}

/// Signs the slot with this name, with something that only looks like a signature.
fn sign_slot(pdf: &[u8], name: &str) -> Vec<u8> {
    use wathaeq_core::{signature::*, Document};
    let limits = Limits::standalone();
    let slots = Document::open(pdf.to_vec(), limits)
        .unwrap()
        .signature_slots();
    let slot = slots.iter().find(|s| s.name == name).unwrap();
    assert!(slot.is_open());
    let base = VerifiedBase::new(pdf.to_vec(), limits).unwrap();
    let prepared = prepare_slot(
        &base,
        slot,
        "20261217100000Z",
        Appearance::default(),
        SignatureStatement::default(),
        HexCapacity::KiB32,
    )
    .unwrap();
    embed(prepared, &[0x30, 3, 2, 1, 1]).unwrap().bytes
}

#[test]
fn authored_signature_tool_output_can_be_signed() {
    use wathaeq_core::{signature::inspect_signatures, Document, FieldTool, Rect};
    for name in ["sign", "توقيع المدير"] {
        let mut edit = blank_page();
        let place = Rect {
            x: 40.,
            y: 60.,
            w: 150.,
            h: 48.,
        };
        edit.design_field(0, name, FieldTool::Signature, place, false)
            .unwrap();
        let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
        let slots = Document::open(saved.clone(), Limits::standalone())
            .unwrap()
            .signature_slots();
        assert_eq!(slots.len(), 1);
        let r = slots[0].rect;
        for (is, wanted) in [(r.x, 40.), (r.y, 60.), (r.w, 150.), (r.h, 48.)] {
            assert!((is - wanted).abs() < 0.01, "{r:?}");
        }
        let signed = sign_slot(&saved, name);
        assert!(signed.starts_with(&saved));
        let report = inspect_signatures(&signed, Limits::standalone()).unwrap();
        assert_eq!(report.signatures.len(), 1);
        assert_eq!(report.signatures[0].field_name.as_deref(), Some(name));
        assert!(report.signatures[0].covers_whole_document);
        // The page has no second box, and the form no second field.
        let slots = Document::open(signed, Limits::standalone())
            .unwrap()
            .signature_slots();
        assert_eq!(slots.len(), 1);
        assert!(slots[0].signed);
    }
}

#[test]
fn mixed_text_checkbox_and_signature_form_preserves_fields() {
    use wathaeq_core::{FieldTool::*, Rect};
    let mut edit = blank_page();
    for (i, (name, tool)) in [
        ("name", Text),
        ("agree", Tick),
        ("city", Choice(vec!["Amman".into(), "Irbid".into()])),
        ("first", Signature),
        ("second", Signature),
    ]
    .into_iter()
    .enumerate()
    {
        let place = Rect {
            x: 20.,
            y: 10. + 50. * i as f32,
            w: 120.,
            h: 30.,
        };
        edit.design_field(0, name, tool, place, false).unwrap();
    }
    assert!(fill(&mut edit, "name", text("Sara")).unwrap());
    assert!(fill(&mut edit, "agree", FieldValue::On(Some(0))).unwrap());
    assert!(fill(&mut edit, "city", text("Irbid")).unwrap());
    let saved = edit.save_bytes(SaveMode::Incremental).unwrap();
    let one = sign_slot(&saved, "first");
    let both = sign_slot(&one, "second");
    for signed in [&one, &both] {
        assert!(signed.starts_with(&saved));
        let form = open(signed).form();
        assert_eq!(form.fields.len(), 3);
        assert_eq!(field(&form.fields, "name").text, "Sara");
        assert_eq!(field(&form.fields, "agree").on, Some(0));
        assert_eq!(field(&form.fields, "city").text, "Irbid");
    }
    let report = wathaeq_core::inspect_signatures(&both, Limits::standalone()).unwrap();
    assert_eq!(
        report.signatures[0].later_changes,
        wathaeq_core::ChangeClassification::AllowedFormOrSignature
    );
}
