// SPDX-License-Identifier: MPL-2.0
//! Real desktop tabs and Settings, with a history folder of their own.
mod common;

use common::{find, on_ui_thread, press_button, sample_book, settle, tabbed};
use i_slint_backend_testing::{AccessibleLiveness, ElementHandle};
use maktab_kit::{
    settings,
    shared::{Choices, Language, Theme},
};
use slint::{
    platform::{Key, WindowEvent},
    ComponentHandle,
};
use std::{fs, path::PathBuf};
use wathaeq_slint::{MaktabSettings, SettingsWindow};

struct Folder(PathBuf);
impl Folder {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("wathaeq-reading-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn book(&self, pages: usize) -> PathBuf {
        let path = self.0.join("private-title.pdf");
        fs::write(&path, sample_book::bytes(false, pages, "")).unwrap();
        path
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn close_reopen_then_restart_with_a_shorter_book() {
    on_ui_thread(|| {
        let folder = Folder::new("restart");
        let path = folder.book(10);
        let (ui, tabs, _, _) = tabbed(false);
        tabs.reading_folder(folder.0.clone());
        tabs.open(path.clone());
        settle(ui.window());
        ui.set_zoom(1.5);
        ui.invoke_come_back(6, 120., 0., false);
        settle(ui.window());
        assert_eq!(ui.get_current_page(), 6);
        let offset = ui.get_page_offset();
        assert!((offset - 120.).abs() < 1.);
        ui.invoke_focus_viewer();
        let control = Key::Control;
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: control.into(),
        });
        common::key(ui.window(), "w");
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: control.into(),
        });
        settle(ui.window());
        assert!(tabs.path().is_none());
        let data = fs::read_to_string(folder.0.join("reading-places")).unwrap();
        assert_eq!(data.split_ascii_whitespace().nth(2), Some("6"));
        assert!(!data.contains("private-title") && !data.contains("%PDF"));
        tabs.open(path.clone());
        settle(ui.window());
        // Check both the initial layout and the final viewport report. A stale
        // report from the empty tab used to replace the saved page with page 1.
        assert_eq!(ui.get_current_page(), 6);
        common::wait_until("the restored book to finish layout", || {
            !ui.get_restoring_place()
        });
        settle(ui.window());
        assert_eq!((ui.get_current_page(), ui.get_zoom()), (6, 1.5));
        assert!((ui.get_page_offset() - offset).abs() < 1.);
        assert!(
            ElementHandle::find_by_accessible_label(&ui, "Resumed reading on page 6.")
                .any(|item| item.accessible_live_region() == Some(AccessibleLiveness::Polite))
        );
        ui.set_zoom(-1.);
        ui.invoke_come_back(8, 0., 0., false);
        settle(ui.window());
        tabs.finish();
        ui.hide().unwrap();
        drop(tabs);
        drop(ui);

        let (ui, tabs, _, _) = tabbed(true);
        tabs.restore(vec![path.clone()], 0);
        settle(ui.window());
        common::wait_until("the restarted book to finish layout", || {
            !ui.get_restoring_place()
        });
        settle(ui.window());
        assert_eq!((ui.get_current_page(), ui.get_zoom()), (8, -1.));
        tabs.close(0);
        folder.book(3);
        tabs.open(path);
        settle(ui.window());
        common::wait_until("the shorter book to finish layout", || {
            !ui.get_restoring_place()
        });
        settle(ui.window());
        assert_eq!(ui.get_current_page(), 3);
        assert!(find(ui.window(), "استؤنفت القراءة من الصفحة 3.").is_some());
        ui.hide().unwrap();
    });
}

#[test]
fn clear_and_disable_in_settings_in_both_languages_and_themes() {
    on_ui_thread(|| {
        let folder = Folder::new("settings");
        let path = folder.book(10);
        let (ui, tabs, _, _) = tabbed(false);
        tabs.reading_folder(folder.0.clone());
        for (language, switch, clear, done) in [
            (
                Language::English,
                "Remember last reading place",
                "Clear saved reading places",
                "Reading places cleared.",
            ),
            (
                Language::Arabic,
                "تذكّر آخر موضع للقراءة",
                "مسح مواضع القراءة المحفوظة",
                "مُسحت مواضع القراءة.",
            ),
        ] {
            for theme in [Theme::Light, Theme::Dark] {
                settings::change(Choices {
                    language: Some(language),
                    theme: Some(theme),
                    ..Choices::default()
                });
                tabs.open(path.clone());
                settle(ui.window());
                ui.invoke_jump(4, 0.);
                tabs.close(0);
                ui.global::<MaktabSettings>().invoke_open();
                let panel = settings::window::<SettingsWindow>().unwrap();
                panel.window().set_size(slint::LogicalSize::new(600., 800.));
                settle(panel.window());
                let toggle = || {
                    ElementHandle::find_by_accessible_label(&panel, switch)
                        .find(|item| item.accessible_checked().is_some())
                        .unwrap()
                };
                let checked = || toggle().accessible_checked();
                assert_eq!(checked(), Some(true));
                press_button(panel.window(), clear);
                settle(panel.window());
                assert!(ElementHandle::find_by_accessible_label(&panel, done)
                    .any(|item| item.accessible_live_region() == Some(AccessibleLiveness::Polite)));
                assert_eq!(checked(), Some(true));
                panel.hide().unwrap();
                tabs.open(path.clone());
                settle(ui.window());
                assert_eq!(ui.get_current_page(), 1);
                ui.invoke_jump(3, 0.);
                tabs.close(0);
                ui.global::<MaktabSettings>().invoke_open();
                settle(panel.window());
                toggle().invoke_accessible_default_action();
                assert_eq!(checked(), Some(false));
                panel.hide().unwrap();
                tabs.open(path.clone());
                settle(ui.window());
                assert_eq!(ui.get_current_page(), 1);
                ui.invoke_jump(5, 0.);
                tabs.close(0);
                assert_eq!(
                    fs::read_to_string(folder.0.join("reading-places")).unwrap(),
                    "off\n"
                );
                ui.global::<MaktabSettings>().invoke_open();
                settle(panel.window());
                toggle().invoke_accessible_default_action();
                assert_eq!(checked(), Some(true));
                panel.hide().unwrap();
                tabs.open(path.clone());
                settle(ui.window());
                assert_eq!(ui.get_current_page(), 1);
                tabs.close(0);
            }
        }
        ui.hide().unwrap();
    });
}
