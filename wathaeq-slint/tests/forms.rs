// SPDX-License-Identifier: MPL-2.0
//! Filling in a form through the real window: keyboard, pointer, dates, saving, closing.
mod common;

use common::{
    click, find, key, on_ui_thread, picture, pump, sample_form, settle, type_text, wait_until,
};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle, Model,
};
use std::path::PathBuf;
use wathaeq_core::{EditSession, FieldValue, Form, Limits};
use wathaeq_slint::{CloseAnswer, CloseQuestion, FormBox, Forms, Markup, Typing, ViewerWindow};

fn open(rtl: bool) -> (ViewerWindow, common::Saved) {
    let title = if rtl {
        "تسجيل.pdf"
    } else {
        "Registration.pdf"
    };
    let (ui, saved) = common::window(sample_form::bytes(rtl, 0), title, rtl);
    // Its first frame, which a person always sees first.
    settle(ui.window());
    ui.invoke_focus_viewer();
    settle(ui.window());
    (ui, saved)
}

fn boxed(ui: &ViewerWindow, label: &str) -> FormBox {
    let forms = ui.global::<Forms>();
    forms
        .invoke_boxes(0, forms.get_version())
        .iter()
        .find(|b| b.label == label)
        .unwrap_or_else(|| panic!("no field {label}"))
}

fn focus(ui: &ViewerWindow, label: &str) {
    ui.global::<Forms>().invoke_focus(boxed(ui, label).place);
    settle(ui.window());
}

fn press(ui: &ViewerWindow, text: impl Into<slint::SharedString>) {
    key(ui.window(), text);
    settle(ui.window());
}

fn read(bytes: &[u8]) -> Form {
    EditSession::open(bytes.to_vec(), Limits::standalone())
        .unwrap()
        .form()
}

fn value(form: &Form, label: &str) -> String {
    let field = form.fields.iter().find(|f| f.label == label);
    field
        .unwrap_or_else(|| panic!("no field {label}"))
        .text
        .clone()
}

#[test]
fn a_form_is_filled_in_with_the_keyboard_and_saved() {
    on_ui_thread(|| {
        for (rtl, name) in [(false, "Sara Haddad"), (true, "سارة حدّاد")] {
            let w = sample_form::words(rtl);
            let (ui, saved) = open(rtl);
            let forms = ui.global::<Forms>();
            assert!(forms.get_available() && forms.get_focused() == -1);

            // Tab enters the form at its first field and typing goes there.
            press(&ui, Key::Tab);
            assert_eq!(forms.get_focused(), boxed(&ui, w.name).place);
            type_text(ui.window(), name);
            assert_eq!(forms.get_draft(), name);
            assert!(!ui.get_dirty(), "nothing is written while typing");
            press(&ui, Key::Tab);
            assert_eq!(boxed(&ui, w.name).text, name);
            assert!(ui.get_dirty());

            // The field order follows the page: the date is next, and back again.
            assert_eq!(forms.get_focused(), boxed(&ui, w.birth).place);
            press(&ui, Key::Backtab);
            assert_eq!(forms.get_focused(), boxed(&ui, w.name).place);
            press(&ui, Key::Tab);
            type_text(ui.window(), "5-3-27");
            press(&ui, Key::Return);
            assert_eq!(boxed(&ui, w.birth).text, "05/03/2027");

            // Saving takes in what is still being typed.
            focus(&ui, w.email);
            type_text(ui.window(), "sara@example.com");
            ui.invoke_organize_save(false, false);
            let files = saved.borrow();
            assert_eq!(files.len(), 1);
            assert!(files[0].starts_with(&sample_form::bytes(rtl, 0)));
            let form = read(&files[0]);
            assert_eq!(value(&form, w.name), name);
            assert_eq!(value(&form, w.birth), "05/03/2027");
            assert_eq!(value(&form, w.email), "sara@example.com");
            let _ = ui.hide();
        }
    });
}

#[test]
fn boxes_and_lists_take_keys_and_clicks() {
    on_ui_thread(|| {
        let w = sample_form::words(false);
        let (ui, _) = open(false);
        let forms = ui.global::<Forms>();
        // Scrolls down to it.
        focus(&ui, "Tuesday");
        click(ui.window(), "Tuesday");
        settle(ui.window());
        assert!(boxed(&ui, "Tuesday").on);
        press(&ui, " ");
        assert!(!boxed(&ui, "Tuesday").on);
        press(&ui, " ");

        // One level at a time.
        let on = |ui: &ViewerWindow| -> Vec<bool> {
            let forms = ui.global::<Forms>();
            let boxes = forms.invoke_boxes(0, forms.get_version());
            boxes.iter().filter(|b| b.kind == 3).map(|b| b.on).collect()
        };
        let first = boxed(&ui, w.level).place;
        for (step, expected) in [(0, [true, false, false]), (2, [false, false, true])] {
            forms.invoke_focus(first + step);
            settle(ui.window());
            press(&ui, " ");
            assert_eq!(on(&ui), expected);
        }

        // Up and down choose a city; its first letter does too.
        focus(&ui, w.city);
        press(&ui, Key::DownArrow);
        assert_eq!(boxed(&ui, w.city).text, "Dubai");
        press(&ui, Key::DownArrow);
        assert_eq!(boxed(&ui, w.city).text, "Cairo");
        press(&ui, Key::Return);
        assert!(forms.get_menu());
        click(ui.window(), "Rabat");
        settle(ui.window());
        assert_eq!(boxed(&ui, w.city).text, "Rabat");
        assert!(!forms.get_menu());
        press(&ui, "a");
        assert_eq!(boxed(&ui, w.city).text, "Amman");

        // Undo goes back one value, and clearing empties everything in one step.
        ui.invoke_organize_undo();
        assert_eq!(boxed(&ui, w.city).text, "Rabat");
        click(ui.window(), "Clear form");
        assert_eq!(boxed(&ui, w.city).text, "");
        assert!(!boxed(&ui, "Tuesday").on && on(&ui) == [false; 3]);
        ui.invoke_organize_undo();
        assert_eq!(boxed(&ui, w.city).text, "Rabat");
        assert!(boxed(&ui, "Tuesday").on);
        let _ = ui.hide();
    });
}

#[test]
fn a_value_that_does_not_fit_is_explained_and_never_lost() {
    on_ui_thread(|| {
        let w = sample_form::words(false);
        let (ui, saved) = open(false);
        let forms = ui.global::<Forms>();
        focus(&ui, w.birth);
        type_text(ui.window(), "soon");
        press(&ui, Key::Tab);
        assert_eq!(forms.get_focused(), boxed(&ui, w.birth).place);
        assert_eq!(forms.get_draft(), "soon");
        assert_eq!(forms.get_problem(), "Write a date here as 25/03/2027.");

        // Neither saving nor closing drops it without a word.
        ui.invoke_organize_save(false, false);
        assert!(saved.borrow().is_empty());
        let question = ui.global::<CloseQuestion>();
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        assert!(ui.window().is_visible() && question.get_open());
        question.invoke_answer(CloseAnswer::Save);
        settle(ui.window());
        assert!(ui.window().is_visible() && saved.borrow().is_empty());

        // The keyboard is back in the field, where Esc puts back what was there.
        press(&ui, Key::Escape);
        assert_eq!((forms.get_focused(), ui.get_dirty()), (-1, false));

        // The arrows and the calendar write dates that fit.
        focus(&ui, w.birth);
        type_text(ui.window(), "28/02/2027");
        press(&ui, Key::UpArrow);
        assert_eq!(boxed(&ui, w.birth).text, "01/03/2027");
        press(&ui, Key::PageDown);
        assert_eq!(boxed(&ui, w.birth).text, "01/02/2027");
        click(ui.window(), "Choose a date");
        settle(ui.window());
        assert!(forms.get_menu());
        click(ui.window(), "14 February 2027");
        settle(ui.window());
        assert_eq!(boxed(&ui, w.birth).text, "14/02/2027");

        ui.window().dispatch_event(WindowEvent::CloseRequested);
        question.invoke_answer(CloseAnswer::Discard);
        wait_until("closed window", || !ui.window().is_visible());
        assert!(saved.borrow().is_empty());
    });
}

#[test]
fn required_fields_are_counted_and_found() {
    on_ui_thread(|| {
        let w = sample_form::words(true);
        let (ui, _) = open(true);
        let forms = ui.global::<Forms>();
        // Name, email, level and agreement.
        assert_eq!(forms.get_missing(), "بقيت 4 حقول مطلوبة.");
        for label in [w.name, w.email, w.level, w.agree, w.name] {
            forms.invoke_next_missing();
            settle(ui.window());
            assert_eq!(forms.get_focused(), boxed(&ui, label).place, "{label}");
        }
        type_text(ui.window(), "سارة");
        forms.invoke_next_missing();
        assert_eq!(forms.get_missing(), "بقيت 3 حقول مطلوبة.");
        let _ = ui.hide();
    });
}

#[test]
fn the_buttons_of_the_form_bar_are_at_its_end() {
    on_ui_thread(|| {
        for (rtl, labels) in [
            (false, ["Next required field", "Clear form"]),
            (true, ["الحقل المطلوب التالي", "مسح النموذج"]),
        ] {
            let (ui, _) = open(rtl);
            let wide = ui.window().size().width as f32 / ui.window().scale_factor();
            for label in labels {
                let (x, _) = find(ui.window(), label).expect(label);
                let from_end = if rtl { x } else { wide - x };
                assert!(from_end < 140., "{label} is {from_end} from the end");
            }
            let _ = ui.hide();
        }
    });
}

#[test]
fn a_certified_form_says_first_what_filling_in_breaks() {
    on_ui_thread(|| {
        let w = sample_form::words(false);
        // Level 2 allows filling in.
        let (ui, _) = common::window(sample_form::bytes(false, 2), "Certified.pdf", false);
        focus(&ui, w.name);
        type_text(ui.window(), "Sara");
        press(&ui, Key::Return);
        assert_eq!(ui.global::<Markup>().get_question(), "");
        assert_eq!(boxed(&ui, w.name).text, "Sara");
        let _ = ui.hide();

        // Level 1 allows nothing.
        let (ui, _) = common::window(sample_form::bytes(false, 1), "Certified.pdf", false);
        let marks = ui.global::<Markup>();
        for (answer, text) in [(0, ""), (1, "Sara")] {
            focus(&ui, w.name);
            type_text(ui.window(), "Sara");
            press(&ui, Key::Return);
            assert!(marks.get_question().contains("allows no changes"));
            assert!(!ui.get_dirty());
            marks.invoke_answer(answer);
            pump();
            assert_eq!(boxed(&ui, w.name).text, text);
        }
        let _ = ui.hide();
    });
}

#[test]
fn a_viewer_that_cannot_save_has_no_form() {
    on_ui_thread(|| {
        let session = wathaeq_slint::Session::open(sample_form::bytes(false, 0)).unwrap();
        let ui = wathaeq_slint::window(session, false).unwrap();
        ui.show().unwrap();
        settle(ui.window());
        assert!(!ui.global::<Forms>().get_available());
        assert!(find(ui.window(), "Clear form").is_none());
        let _ = ui.hide();
    });
}

/// `retina-{ar,en}-form-{dark,slate,warm-charcoal,light}.png`, made on CI beside the other
/// pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let w = sample_form::words(rtl);
            let mut edit =
                EditSession::open(sample_form::bytes(rtl, 0), Limits::standalone()).unwrap();
            let font = std::fs::read(
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/fonts/Alexandria-UI.ttf"),
            )
            .unwrap()
            .into();
            let name = if rtl {
                "سارة حدّاد"
            } else {
                "Sara Haddad"
            };
            let days = if rtl { "الثلاثاء" } else { "Tuesday" };
            for (label, value) in [
                (w.name, FieldValue::Text(name.into())),
                (w.email, FieldValue::Text("sara@example.com".into())),
                (w.city, FieldValue::Text(w.cities[2].into())),
                (w.level, FieldValue::On(Some(1))),
                (days, FieldValue::On(Some(0))),
            ] {
                let form = edit.form();
                let id = form.fields.iter().find(|f| f.label == label).unwrap().id;
                assert_eq!(
                    edit.fill_field(id, value, &font).unwrap(),
                    Ok(true),
                    "{label}"
                );
            }
            let bytes = edit
                .save_bytes(wathaeq_core::SaveMode::Incremental)
                .unwrap();
            let title = if rtl {
                "تسجيل.pdf"
            } else {
                "Registration.pdf"
            };
            let (ui, _) = common::window(bytes, title, rtl);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            focus(&ui, w.birth);
            type_text(ui.window(), "14/03/2027");
            press(&ui, Key::Return);
            click(
                ui.window(),
                if rtl {
                    "اختيار التاريخ"
                } else {
                    "Choose a date"
                },
            );
            pump();
            assert!(ui.global::<Forms>().get_menu());
            for (theme, choice) in [
                ("dark", 1),
                ("slate", 2),
                ("warm-charcoal", 3),
                ("light", -1),
            ] {
                ui.set_dark(choice > 0);
                paper.set_choice(choice);
                pump();
                picture(&ui, &dir.join(format!("retina-{lang}-form-{theme}.png")));
            }
            let _ = ui.hide();
        }
    });
}

/// Pages far away have no elements yet when the form jumps to them.
#[test]
fn a_field_on_a_page_never_seen_takes_what_is_typed() {
    on_ui_thread(|| {
        let w = sample_form::words(false);
        let form = sample_form::after(false, 0, 6);
        let (ui, _) = common::window(form, "Registration.pdf", false);
        settle(ui.window());
        ui.invoke_focus_viewer();
        settle(ui.window());
        press(&ui, Key::Tab);
        assert_eq!(ui.get_current_page(), 7);
        type_text(ui.window(), "Sara");
        press(&ui, Key::Tab);
        let forms = ui.global::<Forms>();
        let boxes = forms.invoke_boxes(6, forms.get_version());
        let name = boxes.iter().find(|b| b.label == w.name).unwrap();
        assert_eq!(name.text, "Sara");
        assert!(find(ui.window(), w.birth).is_some());
        let _ = ui.hide();
    });
}

#[test]
fn one_answer_keeps_every_field_typed_before_it() {
    on_ui_thread(|| {
        let w = sample_form::words(false);
        let (ui, _) = common::window(sample_form::bytes(false, 1), "Certified.pdf", false);
        let marks = ui.global::<Markup>();
        focus(&ui, w.name);
        type_text(ui.window(), "Sara");
        press(&ui, Key::Tab);
        type_text(ui.window(), "05/03/2027");
        press(&ui, Key::Tab);
        marks.invoke_answer(1);
        settle(ui.window());
        assert_eq!(boxed(&ui, w.name).text, "Sara");
        assert_eq!(boxed(&ui, w.birth).text, "05/03/2027");
        let _ = ui.hide();
    });
}

#[test]
fn a_save_waits_for_the_value_that_waits_for_an_answer() {
    on_ui_thread(|| {
        let w = sample_form::words(false);
        let (ui, saved) = common::window(sample_form::bytes(false, 1), "Certified.pdf", false);
        focus(&ui, w.name);
        type_text(ui.window(), "Sara");
        ui.invoke_organize_save(false, false);
        assert!(saved.borrow().is_empty(), "nothing is saved without the value");
        ui.global::<Markup>().invoke_answer(1);
        settle(ui.window());
        assert_eq!(value(&read(saved.borrow().last().unwrap()), w.name), "Sara");
        let _ = ui.hide();
    });
}

#[test]
fn turning_the_view_keeps_what_is_being_typed() {
    on_ui_thread(|| {
        let w = sample_form::words(false);
        let (ui, saved) = open(false);
        focus(&ui, w.name);
        type_text(ui.window(), "Sara");
        ui.set_rotation(90);
        settle(ui.window());
        ui.invoke_organize_save(false, false);
        assert_eq!(value(&read(saved.borrow().last().unwrap()), w.name), "Sara");
        let _ = ui.hide();
    });
}

/// The sample form with the first `old` replaced by something of the same length.
fn swapped(old: &[u8], new: &[u8]) -> Vec<u8> {
    assert_eq!(old.len(), new.len());
    let mut form = sample_form::bytes(false, 0);
    let at = form.windows(old.len()).position(|part| part == old);
    let at = at.expect("the sample form holds it");
    form[at..at + old.len()].copy_from_slice(new);
    form
}

#[test]
fn removing_the_adobe_copy_is_asked_about_first() {
    on_ui_thread(|| {
        let w = sample_form::words(false);
        // The fields have their own text style, so the shared one makes room for the copy.
        let form = swapped(b"/DA (/F1 12 Tf 0 g) ", b"/XFA (old)          ");
        let (ui, saved) = common::window(form, "Registration.pdf", false);
        let marks = ui.global::<Markup>();
        for (answer, text) in [(0, ""), (1, "Sara")] {
            focus(&ui, w.name);
            type_text(ui.window(), "Sara");
            press(&ui, Key::Return);
            assert!(marks.get_question().contains("XFA"));
            assert!(!ui.get_dirty());
            marks.invoke_answer(answer);
            pump();
            assert_eq!(boxed(&ui, w.name).text, text);
        }
        // Asked once.
        focus(&ui, w.name);
        type_text(ui.window(), " Ali");
        press(&ui, Key::Return);
        assert_eq!(marks.get_question(), "");
        ui.invoke_organize_save(false, false);
        assert!(!read(saved.borrow().last().unwrap()).second_copy);
        let _ = ui.hide();
    });
}

#[test]
fn a_full_field_takes_no_more_letters() {
    on_ui_thread(|| {
        let w = sample_form::words(false);
        let form = swapped(
            b"/DA (/F1 12 Tf 0.12 0.18 0.24 rg)",
            b"/MaxLen 4 /DA (/F1 12 Tf 0 g)    ",
        );
        let (ui, _) = common::window(form, "Registration.pdf", false);
        assert_eq!(boxed(&ui, w.name).limit, 4);
        focus(&ui, w.name);
        type_text(ui.window(), "Sara Ahmed");
        press(&ui, Key::Backspace);
        type_text(ui.window(), "h");
        press(&ui, Key::Return);
        assert_eq!(boxed(&ui, w.name).text, "Sarh");
        assert_eq!(ui.global::<Forms>().get_problem(), "");
        let _ = ui.hide();
    });
}

/// Asks about a web address from the help window, looks where the keys are, and answers.
fn ask(ui: &ViewerWindow, answer: impl Into<slint::SharedString>) {
    let window = |active: bool| {
        ui.global::<Typing>().set_active(active);
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(active));
        settle(ui.window());
    };
    window(false);
    ui.set_pending_link_url("https://example.com/".into());
    window(true);
    assert!(!ui.get_pending_link_url().is_empty(), "the question shows");
    // Nothing that is typed now may end up in the field.
    type_text(ui.window(), "x");
    settle(ui.window());
    press(ui, answer);
    settle(ui.window());
    assert!(ui.get_pending_link_url().is_empty(), "it is answered");
}

#[test]
fn a_question_about_a_web_address_gives_the_keys_back() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let w = sample_form::words(rtl);
            let (ui, saved) = open(rtl);
            // A form field: Escape and Enter both leave the question, which starts on Cancel.
            focus(&ui, w.name);
            type_text(ui.window(), "Sara");
            ask(&ui, Key::Escape);
            // The next letters go on where the last ones ended, and replace nothing.
            type_text(ui.window(), " AliB");
            press(&ui, Key::LeftArrow);
            ask(&ui, Key::Return);
            type_text(ui.window(), " ");
            ui.invoke_organize_save(false, false);
            let name = value(&read(saved.borrow().last().unwrap()), w.name);
            assert_eq!(name, "Sara Ali B");

            // A comment.
            let marks = ui.global::<Markup>();
            marks.invoke_place_note(0, 520., 300.);
            settle(ui.window());
            type_text(ui.window(), "one");
            settle(ui.window());
            ask(&ui, Key::Escape);
            type_text(ui.window(), " two");
            settle(ui.window());
            assert_eq!(marks.get_draft(), "one two");

            // Any other field, such as the text of a watermark.
            let labels = if rtl {
                ["بحث في المستند", "نص العلامة المائية"]
            } else {
                ["Find in document", "Watermark text"]
            };
            for label in labels {
                ui.set_organize_mode(label == labels[1]);
                settle(ui.window());
                click(ui.window(), label);
                settle(ui.window());
                assert!(ui.get_inline_editor_focused(), "{label}");
                type_text(ui.window(), "abc");
                ask(&ui, Key::Escape);
                assert!(ui.get_inline_editor_focused(), "{label}");
                type_text(ui.window(), "def");
                settle(ui.window());
            }
            // The cursor stayed where it was.
            let watermark = ui.get_watermark_text();
            assert!(watermark.contains("abcdef"), "{watermark}");
            ui.set_organize_mode(false);
            settle(ui.window());

            // From the page, the keys go back to the page.
            ui.invoke_focus_viewer();
            settle(ui.window());
            ask(&ui, Key::Escape);
            assert!(!ui.get_inline_editor_focused());
            assert_eq!(marks.get_draft(), "one two");
            let _ = ui.hide();
        }
    });
}

/// The rules are the kit's, and tested there.
#[test]
fn the_arrows_home_and_end_follow_arabic_text_in_a_field() {
    on_ui_thread(|| {
        let w = sample_form::words(true);
        let (ui, _) = open(true);
        focus(&ui, w.name);
        type_text(ui.window(), "بحر");
        press(&ui, Key::Home);
        type_text(ui.window(), "م");
        // Over one letter, to the left.
        press(&ui, Key::LeftArrow);
        type_text(ui.window(), "و");
        press(&ui, Key::End);
        type_text(ui.window(), "ة");
        press(&ui, Key::Return);
        assert_eq!(boxed(&ui, w.name).text, "مبوحرة");
        let _ = ui.hide();
    });
}

#[test]
fn design_on_the_current_page_in_both_languages() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _saved) = open(rtl);
            let forms = ui.global::<Forms>();
            let name = if rtl {
                "رقم الطلب"
            } else {
                "Order number"
            };
            forms.invoke_design(0, name.into(), "".into(), "٣٠ ٤٠ ١٢٠ ٢٤".into());
            assert_eq!(boxed(&ui, name).kind, 1);
            forms.invoke_design(5, name.into(), "".into(), "50 60 120 24".into());
            assert!((boxed(&ui, name).x - 50.).abs() < 0.1);
            forms.invoke_design(6, name.into(), "".into(), "".into());
            assert!(!forms
                .invoke_boxes(0, forms.get_version())
                .iter()
                .any(|b| b.label == name));
        }
    });
}

#[test]
fn form_import_reports_each_rejection_in_the_chosen_language() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = open(rtl);
            let words = sample_form::words(rtl);
            let form = ui.global::<Forms>();
            let path =
                std::env::temp_dir().join(format!("wathaeq-exchange-{}.xfdf", std::process::id()));
            let xml = format!(
                r#"<xfdf><fields><field name="{}"><value>Sara</value></field><field name="{}"><value>xyz</value></field><field name="missing"><value>?</value></field></fields></xfdf>"#,
                words.name, words.city
            );
            std::fs::write(&path, xml).unwrap();
            form.invoke_exchange(false, path.to_str().unwrap().into());
            settle(ui.window());
            assert!(ui.get_dirty());
            let report = form.get_report();
            assert!(report.contains(words.city) && report.contains("missing"));
            assert!(report.contains(if rtl {
                "الخيارات"
            } else {
                "allowed choice"
            }));
            press(&ui, Key::Escape);
            assert!(form.get_report().is_empty());
            form.invoke_exchange(true, path.to_str().unwrap().into());
            assert!(std::fs::read_to_string(&path)
                .unwrap()
                .contains("<value>Sara</value>"));
            std::fs::remove_file(path).unwrap();
        }
    });
}
