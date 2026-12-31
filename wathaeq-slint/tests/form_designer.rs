// SPDX-License-Identifier: MPL-2.0
//! Making a form through the real window, in English and in Arabic.
mod common;

use common::{click, key, on_ui_thread, press_button, settle, text_starting, tick, type_text};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle, LogicalSize, Model,
};
use wathaeq_core::{EditSession, FieldKind, Form, FormField, Limits};
use wathaeq_slint::{FormBox, Forms, ViewerWindow};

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
