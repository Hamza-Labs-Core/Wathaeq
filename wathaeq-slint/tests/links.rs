// SPDX-License-Identifier: MPL-2.0
//! Exercise the same controls in both reading directions.
mod common;
use common::{key, on_ui_thread, pages, settle, window};
use slint::{platform::Key, ComponentHandle};
use wathaeq_core::{Document, Limits, LinkTarget};
use wathaeq_slint::{palette_commands, Linking};

#[test]
fn keyboard_changes_content_in_both_directions() {
    use wathaeq_core::{content::Item, EditSession};
    use wathaeq_slint::ContentEditor;
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, saved) = window(pages(&["First", "Last"]), "Content.pdf", rtl);
            ui.set_dark(rtl);
            ui.invoke_run_command("edit-content".into());
            settle(ui.window());
            let panel = ui.global::<ContentEditor>();
            assert!(panel.get_open());
            assert_eq!(panel.get_value(), "First");
            panel.set_value("Edited".into());
            key(ui.window(), Key::Return);
            settle(ui.window());
            assert!(ui.get_dirty());
            assert!(!panel.get_notice().is_empty());
            key(ui.window(), Key::Escape);
            settle(ui.window());
            assert!(!panel.get_open());
            ui.invoke_organize_save(false, false);
            settle(ui.window());
            let edit = EditSession::open(saved.borrow()[0].clone(), Limits::attachment()).unwrap();
            assert_eq!(edit.page_items(0).unwrap(), [Item::Text("Edited".into())]);
            assert_eq!(edit.page_items(1).unwrap(), [Item::Text("Last".into())]);
        }
    });
}

#[test]
fn only_editable_windows_offer_links() {
    for save in [false, true] {
        assert_eq!(
            palette_commands("Edit page content", false, save)
                .iter()
                .any(|r| r.en == "Edit page content"),
            save
        );
        assert_eq!(
            palette_commands("Edit links", false, save)
                .iter()
                .any(|r| r.en == "Edit links"),
            save
        );
    }
}

#[test]
fn keyboard_edits_and_removes_a_link_in_both_languages() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, saved) = window(pages(&["First", "Last"]), "Links.pdf", rtl);
            ui.set_dark(rtl);
            let panel = ui.global::<Linking>();
            let open = || {
                ui.invoke_run_command("edit-links".into());
                settle(ui.window());
                assert!(panel.get_open());
            };
            open();
            panel.set_area("10 10 50 20".into());
            panel.set_address("file:///test".into());
            key(ui.window(), Key::Return);
            settle(ui.window());
            assert!(!panel.get_problem().is_empty() && !ui.get_dirty());
            panel.set_address(if rtl { "٢" } else { "2" }.into());
            key(ui.window(), Key::Return);
            settle(ui.window());
            assert!(ui.get_dirty() && !panel.get_open());
            ui.invoke_organize_save(false, false);
            settle(ui.window());
            let doc = Document::open(saved.borrow()[0].clone(), Limits::attachment()).unwrap();
            assert_eq!(
                doc.page_links(0).unwrap()[0].target,
                LinkTarget::InternalPage(1)
            );
            open();
            panel.invoke_choose(0, 0);
            assert_eq!(panel.get_address(), "2");
            panel.set_address("https://example.org/".into());
            assert!(panel.invoke_apply(false));
            open();
            panel.invoke_choose(0, 0);
            assert_eq!(panel.get_address(), "https://example.org/");
            assert!(panel.invoke_apply(true));
            open();
            assert_eq!(panel.get_count(), 0);
            key(ui.window(), Key::Escape);
            settle(ui.window());
            assert!(!panel.get_open());
        }
    });
}

#[test]
fn selected_words_and_dragged_areas_become_clickable() {
    on_ui_thread(|| {
        let (ui, saved) = window(
            pages(&["Selected words", "Destination"]),
            "Words.pdf",
            false,
        );
        settle(ui.window());
        ui.invoke_select_all(0);
        ui.invoke_run_command("edit-links".into());
        let panel = ui.global::<Linking>();
        panel.set_address("2".into());
        assert!(panel.invoke_apply(false));
        ui.invoke_run_command("edit-links".into());
        panel.invoke_region(0, 120., 200., 40., 160., false);
        assert_eq!(panel.get_area(), "40 160 80 40");
        panel.set_address("https://example.org/".into());
        assert!(panel.invoke_apply(false));
        ui.invoke_run_command("edit-links".into());
        panel.invoke_region(0, 50., 175., 50., 175., true);
        assert_eq!(panel.get_address(), "https://example.org/");
        panel.invoke_close();
        ui.invoke_organize_save(false, false);
        settle(ui.window());
        let doc = Document::open(saved.borrow()[0].clone(), Limits::attachment()).unwrap();
        let first = doc.page_text(0).unwrap().glyphs[0].rect;
        assert_eq!(
            doc.link_at(0, first.x + first.w * 0.5, first.y + first.h * 0.5)
                .unwrap()
                .unwrap()
                .target,
            LinkTarget::InternalPage(1)
        );
        assert_eq!(
            doc.link_at(0, 50., 175.).unwrap().unwrap().target,
            LinkTarget::ExternalUri("https://example.org/".into())
        );
    });
}
