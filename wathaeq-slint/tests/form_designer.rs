// SPDX-License-Identifier: MPL-2.0
//! Making a form through the real window, in English and in Arabic.
mod common;

use common::{click, key, on_ui_thread, press_button, settle, text_starting, tick, type_text};
use i_slint_core::{
    accessibility::AccessibleStringProperty,
    items::{AccessibleRole, ItemRc},
    lengths::LogicalRect,
    window::WindowInner,
};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle, LogicalSize, Model,
};
use std::{ops::ControlFlow, path::PathBuf};
use wathaeq_core::{EditSession, FieldKind, Form, FormField, Limits};
use wathaeq_slint::{FormBox, Forms, Tabs, ViewerWindow};

// The numbers of the tools.
const TEXT: i32 = 0;
const TICK: i32 = 1;
const DROP_DOWN: i32 = 2;
const DATE: i32 = 3;
const SIGNATURE: i32 = 4;
const MOVE: i32 = 5;
const REMOVE: i32 = 6;
const RADIO: i32 = 7;
const LIST: i32 = 8;

fn open(rtl: bool) -> (ViewerWindow, common::Saved) {
    let title = if rtl { "طلب.pdf" } else { "Order.pdf" };
    let (ui, saved) = common::window(common::pages(&["One", "Two"]), title, rtl);
    let size = LogicalSize::new(1200., 800.);
    ui.window().set_size(size);
    ui.window().dispatch_event(WindowEvent::Resized { size });
    settle(ui.window());
    ui.invoke_focus_viewer();
    settle(ui.window());
    (ui, saved)
}

fn boxes(ui: &ViewerWindow, page: i32) -> Vec<FormBox> {
    let forms = ui.global::<Forms>();
    forms
        .invoke_boxes(page, forms.get_version())
        .iter()
        .collect()
}

fn boxed(ui: &ViewerWindow, label: &str) -> FormBox {
    (0..2)
        .flat_map(|page| boxes(ui, page))
        .find(|b| b.label == label)
        .unwrap_or_else(|| panic!("no field {label}"))
}

/// One button of a group.
fn radio(ui: &ViewerWindow, group: &str, option: &str) -> FormBox {
    (0..2)
        .flat_map(|page| boxes(ui, page))
        .find(|b| b.label == group && b.option == option)
        .unwrap_or_else(|| panic!("no button {option} in {group}"))
}

fn press(ui: &ViewerWindow, text: impl Into<slint::SharedString>) {
    key(ui.window(), text);
    settle(ui.window());
}

/// What the designer asks for besides the name, and nothing of what was set before.
fn settings(ui: &ViewerWindow, about: &str, required: bool, read_only: bool) {
    let forms = ui.global::<Forms>();
    forms.set_design_about(about.into());
    forms.set_design_required(required);
    forms.set_design_read_only(read_only);
    forms.set_design_multiline(false);
    forms.set_design_multiple(false);
    forms.set_design_editable(false);
    forms.set_design_limit("".into());
}

fn design(ui: &ViewerWindow, kind: i32, name: &str, options: &str, place: &str) {
    let forms = ui.global::<Forms>();
    forms.invoke_design(kind, name.into(), options.into(), place.into());
    settle(ui.window());
}

fn made(ui: &ViewerWindow, kind: i32, name: &str, options: &str, place: &str) {
    design(ui, kind, name, options, place);
    assert_eq!(ui.global::<Forms>().get_problem(), "", "{name}");
}

fn read(bytes: &[u8]) -> Form {
    EditSession::open(bytes.to_vec(), Limits::standalone())
        .unwrap()
        .form()
}

fn field<'a>(form: &'a Form, label: &str) -> &'a FormField {
    form.fields
        .iter()
        .find(|f| f.label == label)
        .unwrap_or_else(|| panic!("no field {label}"))
}

#[test]
fn a_field_is_made_with_the_controls_of_the_designer() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, saved) = open(rtl);
            let forms = ui.global::<Forms>();
            let say = |en: &'static str, ar: &'static str| if rtl { ar } else { en };
            forms.set_designing(true);
            settle(ui.window());

            // The name has the keyboard. Periods are welcome in it.
            type_text(ui.window(), "applicant.notes");
            click(ui.window(), say("Description", "الوصف"));
            type_text(ui.window(), say("Your notes", "ملاحظاتك"));
            tick(ui.window(), say("Required", "مطلوب"));
            tick(ui.window(), say("Several lines", "عدة أسطر"));
            click(ui.window(), say("Maximum length", "الحد الأقصى للأحرف"));
            type_text(ui.window(), "٢٠");
            settle(ui.window());
            press_button(ui.window(), say("Add field", "إضافة حقل"));
            settle(ui.window());
            assert_eq!(forms.get_problem(), "");
            let notes = boxed(&ui, say("Your notes", "ملاحظاتك"));
            assert_eq!((notes.kind, notes.limit), (1, 20));
            assert!(notes.required && notes.multiline && notes.empty);

            // The same name again. The reason is beside it, and nothing changes.
            press_button(ui.window(), say("Add field", "إضافة حقل"));
            settle(ui.window());
            let problem = forms.get_problem();
            assert!(!problem.is_empty());
            assert!(text_starting(ui.window(), &problem).is_some());
            assert_eq!(boxes(&ui, 0).len(), 1);

            // Another kind of field asks for other things.
            click(ui.window(), say("Radio button", "زر اختيار"));
            settle(ui.window());
            assert_eq!(forms.get_design_kind(), RADIO);
            assert_eq!(forms.get_problem(), "");
            assert!(common::find(ui.window(), say("Option", "الخيار")).is_some());
            assert!(common::find(ui.window(), say("Several lines", "عدة أسطر")).is_none());
            click(ui.window(), say("Drop-down", "قائمة منسدلة"));
            settle(ui.window());
            assert!(common::find(ui.window(), say("Allow other text", "السماح بنص آخر")).is_some());

            ui.invoke_organize_save(false, false);
            let form = read(&saved.borrow()[0]);
            let notes = field(&form, say("Your notes", "ملاحظاتك"));
            assert_eq!(notes.max_len, Some(20));
            assert!(notes.required && notes.multiline && notes.described);
            let _ = ui.hide();
        }
    });
}

#[test]
fn the_kinds_of_field_follow_the_arrow_keys() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = open(rtl);
            let forms = ui.global::<Forms>();
            forms.set_designing(true);
            settle(ui.window());
            // From the name back over the close button to the kinds.
            press(&ui, Key::Backtab);
            press(&ui, Key::Backtab);
            let right = slint::SharedString::from(Key::RightArrow);
            let left = slint::SharedString::from(Key::LeftArrow);
            let (on, back) = if rtl { (left, right) } else { (right, left) };
            assert_eq!(forms.get_design_kind(), TEXT);
            for kind in [TICK, RADIO, LIST, DROP_DOWN, DATE, SIGNATURE, MOVE, REMOVE] {
                press(&ui, on.clone());
                assert_eq!(forms.get_design_kind(), kind);
            }
            press(&ui, back);
            assert_eq!(forms.get_design_kind(), MOVE);
            press(&ui, Key::Home);
            assert_eq!(forms.get_design_kind(), TEXT);
            press(&ui, Key::End);
            assert_eq!(forms.get_design_kind(), REMOVE);
            let _ = ui.hide();
        }
    });
}

#[test]
fn radio_buttons_on_two_pages_are_one_required_field() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, saved) = open(rtl);
            let forms = ui.global::<Forms>();
            let (group, one, two, three) = if rtl {
                ("الدفع.الطريقة", "بطاقة", "تحويل مصرفي", "نقدًا")
            } else {
                ("payment.method", "Card", "Bank transfer", "Cash")
            };
            settings(&ui, "", true, false);
            made(&ui, RADIO, group, one, "30 90 16 16");
            made(&ui, RADIO, group, two, "30 120 16 16");
            ui.invoke_jump(1, 0.);
            made(&ui, RADIO, group, three, "٣٠ ٩٠ ١٦ ١٦");
            settings(&ui, "", true, false);
            ui.invoke_jump(0, 0.);
            made(&ui, TEXT, "payment.name", "", "30 150 120 24");
            assert_eq!((boxes(&ui, 0).len(), boxes(&ui, 1).len()), (3, 1));
            // The group counts once.
            assert_eq!(
                forms.get_missing(),
                if rtl {
                    "بقي حقلان مطلوبان."
                } else {
                    "2 required fields are empty."
                }
            );

            forms.invoke_toggle(radio(&ui, group, one).place);
            forms.invoke_toggle(radio(&ui, group, three).place);
            settle(ui.window());
            assert!(radio(&ui, group, three).on && !radio(&ui, group, one).on);
            let one_left = if rtl {
                "بقي حقل مطلوب واحد."
            } else {
                "1 required field is empty."
            };
            assert_eq!(forms.get_missing(), one_left);

            // A name alone is not enough to move one of several buttons.
            design(&ui, MOVE, group, "", "200 90 16 16");
            assert_ne!(forms.get_problem(), "");
            made(&ui, MOVE, group, one, "200 90 16 16");
            assert!((radio(&ui, group, one).x - 200.).abs() < 0.1);
            assert!((radio(&ui, group, two).x - 30.).abs() < 0.1);

            // Without the chosen button nothing is chosen, and the group is missing again.
            ui.invoke_jump(1, 0.);
            made(&ui, REMOVE, group, three, "");
            assert!(boxes(&ui, 1).is_empty());
            assert_ne!(forms.get_missing(), one_left);
            ui.invoke_organize_undo();
            settle(ui.window());
            assert!(radio(&ui, group, three).on);
            assert_eq!(forms.get_missing(), one_left);
            ui.invoke_organize_redo();
            settle(ui.window());
            assert!(boxes(&ui, 1).is_empty());

            // The group goes as a whole.
            ui.invoke_organize_undo();
            settle(ui.window());
            ui.invoke_jump(0, 0.);
            made(&ui, REMOVE, group, "", "");
            assert_eq!((boxes(&ui, 0).len(), boxes(&ui, 1).len()), (1, 0));
            ui.invoke_organize_undo();
            ui.invoke_organize_save(true, false);
            let form = read(&saved.borrow()[0]);
            let saved = field(&form, group);
            assert_eq!((saved.kind, saved.widgets.len()), (FieldKind::Radio, 3));
            assert_eq!(saved.widgets[saved.on.unwrap()].option, three);
            let _ = ui.hide();
        }
    });
}

#[test]
fn lists_and_drop_downs_are_made_and_filled_in() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, saved) = open(rtl);
            let forms = ui.global::<Forms>();
            let (days, items, city, cities, other) = if rtl {
                (
                    "طلب.الأيام",
                    "الأحد، الاثنين، الثلاثاء",
                    "طلب.المدينة",
                    "عمّان، القاهرة",
                    "دبي",
                )
            } else {
                (
                    "order.days",
                    "Sunday, Monday, Tuesday",
                    "order.city",
                    "Amman, Cairo",
                    "Dubai",
                )
            };
            settings(&ui, "", false, false);
            forms.set_design_multiple(true);
            made(&ui, LIST, days, items, "30 80 120 70");
            settings(&ui, "", false, false);
            forms.set_design_editable(true);
            made(&ui, DROP_DOWN, city, cities, "200 80 120 24");
            assert_eq!((boxed(&ui, days).kind, boxed(&ui, city).kind), (4, 5));
            assert!(boxed(&ui, city).typed && !boxed(&ui, days).typed);

            forms.invoke_focus(boxed(&ui, days).place);
            settle(ui.window());
            assert!(forms.get_multiple());
            assert_eq!(forms.get_options().row_count(), 3);
            forms.invoke_choose(2);
            forms.invoke_choose(0);
            forms.invoke_focus(boxed(&ui, city).place);
            settle(ui.window());
            type_text(ui.window(), other);
            press(&ui, Key::Return);
            assert_eq!(boxed(&ui, city).text, other);

            ui.invoke_organize_save(false, false);
            let form = read(&saved.borrow()[0]);
            let days = field(&form, days);
            assert!(days.multiple);
            assert_eq!(days.items, [0, 2]);
            let city = field(&form, city);
            assert!(city.editable && city.options.len() == 2);
            assert_eq!(city.text, other);
            let _ = ui.hide();
        }
    });
}

#[test]
fn a_read_only_field_is_there_and_takes_nothing() {
    on_ui_thread(|| {
        let (ui, saved) = open(false);
        let forms = ui.global::<Forms>();
        settings(&ui, "Set by the office", false, true);
        made(&ui, TEXT, "office.code", "", "30 80 120 24");
        settings(&ui, "", false, false);
        made(&ui, DATE, "order.due", "", "30 110 120 24");
        made(&ui, SIGNATURE, "order.sign", "", "30 140 120 40");
        // Only the date can be filled in here.
        let shown: Vec<_> = boxes(&ui, 0).into_iter().map(|b| b.label).collect();
        assert_eq!(shown, ["order.due"]);
        assert!(boxed(&ui, "order.due").date);
        assert_eq!(forms.get_missing(), "");
        made(&ui, MOVE, "office.code", "", "200 80 120 24");
        ui.invoke_organize_save(false, false);
        let form = read(&saved.borrow()[0]);
        assert!(field(&form, "Set by the office").read_only);
        let _ = ui.hide();
    });
}

#[test]
fn what_is_wrong_is_said_in_the_language_of_the_window() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = open(rtl);
            let forms = ui.global::<Forms>();
            settings(&ui, "", false, false);
            made(&ui, TEXT, "user.name", "", "30 80 120 24");
            made(&ui, RADIO, "user.kind", "A", "30 110 16 16");
            let place = "30 140 120 24";
            let deep = ["a"; 17].join(".");
            let mut said = Vec::new();
            for (kind, name, options, place) in [
                (TEXT, "user..mail", "", place),
                (TEXT, deep.as_str(), "", place),
                (TEXT, "user.name", "", place),
                (TEXT, "user.name.first", "", place),
                (RADIO, "user.kind", "", place),
                (RADIO, "user.kind", "A", place),
                (LIST, "user.list", "A, A", place),
                (TEXT, "user.far", "", "390 140 120 24"),
                (TEXT, "user.far", "", "30 140 120"),
                (REMOVE, "user.gone", "", ""),
            ] {
                design(&ui, kind, name, options, place);
                let problem = forms.get_problem().to_string();
                assert!(!problem.is_empty(), "{name} {options}");
                let arabic = problem.chars().any(|c| matches!(c, 'ا'..='ي'));
                assert_eq!(arabic, rtl, "{problem}");
                // Names are not repeated, so that a picture of the window tells nothing.
                assert!(!problem.contains("user"), "{problem}");
                said.push(problem);
            }
            // A length that is no number is not left out quietly.
            forms.set_design_limit("ten".into());
            design(&ui, TEXT, "user.far", "", place);
            said.push(forms.get_problem().to_string());
            assert!(said.iter().all(|s| !s.is_empty()));
            let different: std::collections::BTreeSet<_> = said.iter().collect();
            assert_eq!(different.len(), said.len(), "{said:#?}");
            assert_eq!(boxes(&ui, 0).len(), 2);

            // The next field that is right clears it.
            settings(&ui, "", false, false);
            made(&ui, TICK, "user.agree", "", place);
            assert_eq!(boxes(&ui, 0).len(), 3);
            let _ = ui.hide();
        }
    });
}

/// Where an item is in the window.
fn place_of(item: &ItemRc) -> LogicalRect {
    let g = item.geometry();
    LogicalRect::new(item.map_to_native_window(g.origin), g.size)
}

/// The first item inside `root` with one of these names that is this kind of control.
fn inside(root: &ItemRc, labels: &[&str], role: AccessibleRole) -> Option<ItemRc> {
    let mut found = None;
    root.visit_descendants(|item| {
        let named = item
            .accessible_string_property(AccessibleStringProperty::Label)
            .is_some_and(|l| labels.contains(&l.as_str()));
        if named && item.accessible_role() == role {
            found = Some(item.clone());
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    found
}

fn designer(ui: &ViewerWindow) -> ItemRc {
    let root = ItemRc::new_root(WindowInner::from_pub(ui.window()).component());
    let names = ["AcroForm Designer", "مصمم AcroForm"];
    inside(&root, &names, AccessibleRole::Groupbox).expect("no designer")
}

fn control(ui: &ViewerWindow, label: &str, role: AccessibleRole) -> Option<ItemRc> {
    inside(&designer(ui), &[label], role)
}

fn control_at(ui: &ViewerWindow, label: &str, role: AccessibleRole) -> LogicalRect {
    let item = control(ui, label, role).unwrap_or_else(|| panic!("no control {label}"));
    place_of(&item)
}

fn tap(ui: &ViewerWindow, label: &str, role: AccessibleRole) {
    let middle = control_at(ui, label, role).center();
    common::tap(ui.window(), (middle.x, middle.y));
    settle(ui.window());
}

/// All that can be typed or ticked in the designer, for every kind of field that asks for it.
fn asked(ui: &ViewerWindow, rtl: bool) -> Vec<(i32, &'static str, String)> {
    use AccessibleRole::{Checkbox, TextInput};
    let forms = ui.global::<Forms>();
    let kind = forms.get_design_kind();
    let mut out = Vec::new();
    for tool in [TEXT, RADIO, LIST, DROP_DOWN] {
        forms.set_design_kind(tool);
        settle(ui.window());
        for (en, ar, role) in [
            ("Field name", "اسم الحقل", TextInput),
            ("Description", "الوصف", TextInput),
            ("Maximum length", "الحد الأقصى للأحرف", TextInput),
            ("Option", "الخيار", TextInput),
            ("Choices", "الخيارات", TextInput),
            ("Left in points", "المسافة من اليسار بالنقاط", TextInput),
            ("Top in points", "المسافة من الأعلى بالنقاط", TextInput),
            ("Width in points", "العرض بالنقاط", TextInput),
            ("Height in points", "الارتفاع بالنقاط", TextInput),
            ("Required", "مطلوب", Checkbox),
            ("Read-only", "للقراءة فقط", Checkbox),
            ("Several lines", "عدة أسطر", Checkbox),
            ("Several choices", "عدة خيارات", Checkbox),
            ("Allow other text", "السماح بنص آخر", Checkbox),
        ] {
            let label = if rtl { ar } else { en };
            let Some(item) = control(ui, label, role) else {
                continue;
            };
            let what = if role == Checkbox {
                AccessibleStringProperty::Checked
            } else {
                AccessibleStringProperty::Value
            };
            let value = item.accessible_string_property(what).unwrap_or_default();
            out.push((tool, en, value.to_string()));
        }
    }
    forms.set_design_kind(kind);
    settle(ui.window());
    out
}

/// Fill in everything the designer asks for, and get a refusal.
fn ask_for_all(ui: &ViewerWindow, rtl: bool) {
    let say = |en: &'static str, ar: &'static str| if rtl { ar } else { en };
    let forms = ui.global::<Forms>();
    let write = |en: &'static str, ar: &'static str, text: &str| {
        tap(ui, say(en, ar), AccessibleRole::TextInput);
        type_text(ui.window(), text);
        settle(ui.window());
    };
    let toggle = |en: &'static str, ar: &'static str| {
        tick(ui.window(), say(en, ar));
        settle(ui.window());
    };
    forms.set_design_kind(TEXT);
    settle(ui.window());
    write("Field name", "اسم الحقل", "mine..alone");
    write("Description", "الوصف", "Only here");
    write("Maximum length", "الحد الأقصى للأحرف", "12");
    write("Left in points", "المسافة من اليسار بالنقاط", "7");
    write("Top in points", "المسافة من الأعلى بالنقاط", "7");
    write("Width in points", "العرض بالنقاط", "7");
    write("Height in points", "الارتفاع بالنقاط", "7");
    toggle("Required", "مطلوب");
    toggle("Read-only", "للقراءة فقط");
    toggle("Several lines", "عدة أسطر");
    forms.set_design_kind(LIST);
    settle(ui.window());
    write("Choices", "الخيارات", "One");
    toggle("Several choices", "عدة خيارات");
    forms.set_design_kind(DROP_DOWN);
    settle(ui.window());
    toggle("Allow other text", "السماح بنص آخر");
    forms.set_design_kind(RADIO);
    settle(ui.window());
    write("Option", "الخيار", "Mine");
    press_button(ui.window(), say("Add field", "إضافة حقل"));
    settle(ui.window());
    assert_ne!(forms.get_problem(), "");
}

struct Folder(PathBuf);
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn what_was_asked_for_in_one_document_is_not_in_the_next() {
    on_ui_thread(|| {
        let folder = std::env::temp_dir().join(format!("wathaeq-designer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let folder = Folder(folder);
        let [first, second] = ["First.pdf", "Second.pdf"].map(|name| {
            let path = folder.0.join(name);
            std::fs::write(&path, common::pages(&["One", "Two"])).unwrap();
            path
        });
        for rtl in [false, true] {
            let (ui, tabs, _, _) = common::tabbed(rtl);
            tabs.open(first.clone());
            settle(ui.window());
            let forms = ui.global::<Forms>();
            forms.set_designing(true);
            settle(ui.window());
            let fresh = asked(&ui, rtl);
            let seen: std::collections::BTreeSet<_> = fresh.iter().map(|(_, l, _)| *l).collect();
            assert_eq!(seen.len(), 14, "{fresh:?}");

            ask_for_all(&ui, rtl);
            let full = asked(&ui, rtl);
            for ((kind, label, now), (_, _, before)) in full.iter().zip(&fresh) {
                assert_ne!(now, before, "{kind} {label}");
            }
            let clean = |when: &str| {
                assert_eq!(forms.get_design_kind(), TEXT, "{when}");
                assert_eq!(forms.get_problem(), "", "{when}");
                assert!(!forms.get_at_design(), "{when}");
                assert_eq!(asked(&ui, rtl), fresh, "{when}");
            };
            // Another file.
            tabs.open(second.clone());
            settle(ui.window());
            clean("opened");
            // A field made there has nothing of the first file.
            forms.invoke_design(TEXT, "office".into(), "".into(), "30 80 120 24".into());
            settle(ui.window());
            assert_eq!(forms.get_problem(), "");
            let made = boxed(&ui, "office");
            assert_eq!(made.limit, 0);
            assert!(!made.required && !made.multiline);

            // Back again, and on to the file that is left when one is closed.
            ask_for_all(&ui, rtl);
            tabs.select(0);
            settle(ui.window());
            clean("selected");
            ask_for_all(&ui, rtl);
            tabs.close(0);
            settle(ui.window());
            assert_eq!(ui.global::<Tabs>().get_items().row_count(), 1);
            clean("closed");
            let _ = ui.hide();
        }
    });
}

#[test]
fn the_designer_fits_the_smallest_window() {
    use AccessibleRole::{Button, Checkbox, RadioButton, Text, TextInput};
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = open(rtl);
            let forms = ui.global::<Forms>();
            let say = |en: &'static str, ar: &'static str| if rtl { ar } else { en };
            // With a field that is still empty, the bar of the form is there too.
            settings(&ui, "", true, false);
            made(&ui, TEXT, "first", "", "30 80 120 24");
            let resize = |width: f32, height: f32| {
                let size = LogicalSize::new(width, height);
                ui.window().set_size(size);
                ui.window().dispatch_event(WindowEvent::Resized { size });
                settle(ui.window());
            };
            resize(640., 420.);
            forms.set_designing(true);
            settle(ui.window());

            // Below the kinds of field, where the rest can scroll.
            let shown = |label: &str, role: AccessibleRole| {
                let panel = place_of(&designer(&ui));
                let at = control_at(&ui, label, role);
                assert!(
                    at.min_y() >= panel.min_y() + 43.
                        && at.max_y() <= panel.max_y()
                        && at.min_x() >= panel.min_x()
                        && at.max_x() <= panel.max_x(),
                    "{label} at {at:?} in {panel:?}"
                );
                at
            };
            let name = (say("Field name", "اسم الحقل"), TextInput);
            let about = (say("Description", "الوصف"), TextInput);
            let option = (say("Option", "الخيار"), TextInput);
            let toggles = [
                (say("Required", "مطلوب"), Checkbox),
                (say("Read-only", "للقراءة فقط"), Checkbox),
            ];
            let place = [
                say("Left in points", "المسافة من اليسار بالنقاط"),
                say("Top in points", "المسافة من الأعلى بالنقاط"),
                say("Width in points", "العرض بالنقاط"),
                say("Height in points", "الارتفاع بالنقاط"),
            ]
            .map(|label| (label, TextInput));
            let add = (say("Add field", "إضافة حقل"), Button);
            let limit = (say("Maximum length", "الحد الأقصى للأحرف"), TextInput);
            let lines = (say("Several lines", "عدة أسطر"), Checkbox);
            let choices = (say("Choices", "الخيارات"), TextInput);
            let several = (say("Several choices", "عدة خيارات"), Checkbox);
            let text = [
                &[name, about, limit][..],
                &toggles,
                &[lines],
                &place,
                &[add],
            ]
            .concat();
            let radio = [&[name, about, option][..], &toggles, &place, &[add]].concat();
            let list = [
                &[name, about, choices][..],
                &toggles,
                &[several],
                &place,
                &[add],
            ]
            .concat();
            let to_move = [&[name, option][..], &place, &[(say("Move", "نقل"), Button)]].concat();
            let to_remove = [name, option, (say("Remove", "حذف"), Button)].to_vec();
            for (number, tool, controls) in [
                (TEXT, say("Text", "نص"), &text),
                (RADIO, say("Radio button", "زر اختيار"), &radio),
                (LIST, say("List box", "قائمة"), &list),
                (MOVE, say("Move field", "نقل حقل"), &to_move),
                (REMOVE, say("Remove field", "حذف حقل"), &to_remove),
            ] {
                tap(&ui, tool, RadioButton);
                assert_eq!(forms.get_design_kind(), number);
                let panel = place_of(&designer(&ui));
                assert!(panel.min_y() >= 0. && panel.min_x() >= 0. && panel.max_x() <= 640.);
                // The page keeps a part of the window.
                assert!(panel.max_y() <= 420. - 120., "{panel:?}");

                tap(&ui, name.0, name.1);
                if number == TEXT {
                    type_text(ui.window(), "a..b");
                    settle(ui.window());
                }
                for (i, (label, role)) in controls.iter().enumerate() {
                    if i > 0 {
                        press(&ui, Key::Tab);
                    }
                    let at = shown(label, *role);
                    // The keyboard is there, and nowhere else.
                    let window = WindowInner::from_pub(ui.window());
                    let holder = window.focus_item.borrow().upgrade().unwrap();
                    let middle = place_of(&holder).center();
                    assert!(
                        (at.min_y()..=at.max_y()).contains(&middle.y)
                            && at.intersects(&place_of(&holder)),
                        "{label} at {at:?}, the keyboard at {middle:?}"
                    );
                }
                // The button has the keyboard. What is wrong comes into view.
                press(&ui, Key::Return);
                let problem = forms.get_problem();
                assert!(!problem.is_empty(), "{tool}");
                shown(&problem, Text);
            }

            // With more room everything is there at once.
            tap(&ui, say("Text", "نص"), RadioButton);
            resize(1200., 800.);
            for (label, role) in &text {
                shown(label, *role);
            }
            let _ = ui.hide();
        }
    });
}
