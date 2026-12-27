// SPDX-License-Identifier: MPL-2.0
//! Keyboard access and accessible names in both window directions.
mod common;
use common::{find, key, on_ui_thread, settle};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle,
};
use wathaeq_slint::DocumentProperties;

#[test]
fn shortcut_labels_cancel_and_apply() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = common::window(
                include_bytes!("../../docs/samples/agreement-en.pdf").to_vec(),
                "example.pdf",
                rtl,
            );
            ui.invoke_focus_viewer();
            let w = ui.window();
            settle(w);
            let text: slint::SharedString = Key::Control.into();
            w.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            key(w, if rtl { "ي" } else { "d" });
            w.dispatch_event(WindowEvent::KeyReleased { text });
            settle(w);
            let sheet = ui.global::<DocumentProperties>();
            assert!(sheet.get_open() && sheet.get_editable());
            for (en, ar) in [
                ("Document Properties", "خصائص المستند"),
                ("Title", "العنوان"),
                ("Author", "المؤلف"),
                ("Subject", "الموضوع"),
                ("Keywords", "الكلمات المفتاحية"),
                ("Apply", "تطبيق"),
            ] {
                assert!(find(w, if rtl { ar } else { en }).is_some(), "{en}");
            }
            sheet.set_title("Discard".into());
            key(w, Key::Escape);
            settle(w);
            assert!(!sheet.get_open() && !ui.get_dirty());
            ui.invoke_run_command("properties".into());
            settle(w);
            assert_ne!(sheet.get_title(), "Discard");
            sheet.set_title("وثيقة".into());
            sheet.invoke_apply();
            assert!(!sheet.get_open() && ui.get_dirty());
            ui.invoke_run_command("properties".into());
            assert_eq!(sheet.get_title(), "وثيقة");
            ui.hide().unwrap();
        }
    });
}

#[test]
fn signed_documents_require_consent_before_apply() {
    on_ui_thread(|| {
        let (ui, _) = common::window(common::sample_form::bytes(false, 2), "signed.pdf", false);
        ui.invoke_run_command("properties".into());
        settle(ui.window());
        let sheet = ui.global::<DocumentProperties>();
        assert!(sheet.get_signed() && !sheet.get_confirmed());
        assert!(find(
            ui.window(),
            "Changing properties will invalidate existing digital signatures."
        )
        .is_some());
        sheet.set_title("An edit".into());
        sheet.invoke_apply();
        assert!(!ui.get_dirty() && sheet.get_open());
        common::click(ui.window(), "I understand, enable editing");
        assert!(sheet.get_confirmed());
        sheet.invoke_apply();
        assert!(ui.get_dirty() && !sheet.get_open());
        ui.hide().unwrap();
    });
}
