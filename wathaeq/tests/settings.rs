// SPDX-License-Identifier: MPL-2.0
//! Settings and help in the Wathaeq window: how they open, that language and theme are one choice
//! for all Maktab apps, and that help asks in Wathaeq before it opens a web page.

use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use maktab_kit::settings;
use maktab_kit::shared::{Choices, Language, Store, Theme};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, SharedString};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use wathaeq_slint::{
    new_window, start_settings, HelpWindow, KitText, MaktabHelp, SettingsWindow, Tokens,
    ViewerWindow,
};

fn wait(ms: u64) {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
}

fn show(ui: &ViewerWindow) {
    ui.on_launch(|_| {});
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1440., 900.));
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    wait(1);
}

fn window() -> ViewerWindow {
    i_slint_backend_testing::init_no_event_loop();
    let ui = new_window().unwrap();
    show(&ui);
    ui
}

fn choose(language: Language, theme: Theme) -> Choices {
    Choices {
        language: Some(language),
        theme: Some(theme),
        ..Choices::default()
    }
}

fn press<T: ComponentHandle>(ui: &T, keys: &[SharedString]) {
    for text in keys.iter().cloned() {
        ui.window().dispatch_event(WindowEvent::KeyPressed { text });
    }
    for text in keys.iter().rev().cloned() {
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }
    wait(1);
}

fn button<T: ComponentHandle>(ui: &T, label: &str) -> ElementHandle {
    ElementHandle::find_by_accessible_label(ui, label)
        .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
        .unwrap_or_else(|| panic!("a button {label:?}"))
}

fn click<T: ComponentHandle>(ui: &T, label: &str) {
    let element = button(ui, label);
    let (p, s) = (element.absolute_position(), element.size());
    let position = LogicalPosition::new(p.x + s.width / 2., p.y + s.height / 2.);
    let button = PointerEventButton::Left;
    for event in [
        WindowEvent::PointerMoved { position },
        WindowEvent::PointerPressed { position, button },
        WindowEvent::PointerReleased { position, button },
    ] {
        ui.window().dispatch_event(event);
    }
    wait(1);
}

/// Open the command field, type `query` and run the first command after the search row.
fn run_command(ui: &ViewerWindow, query: &str) {
    press(ui, &[Key::Control.into(), "k".into()]);
    for c in query.chars() {
        press(ui, &[c.into()]);
    }
    press(ui, &[Key::DownArrow.into()]);
    press(ui, &[Key::Return.into()]);
}

/// Whether the Settings or help window shows. Closes it for the next try.
fn shows<T: ComponentHandle + 'static>() -> bool {
    settings::window::<T>().is_some_and(|window| {
        let shown = window.window().is_visible();
        window.hide().unwrap();
        shown
    })
}

#[test]
fn settings_and_help_open_from_buttons_keys_and_commands() {
    let ui = window();
    for (language, words) in [
        (Language::English, ["Settings", "Help"]),
        (Language::Arabic, ["الإعدادات", "المساعدة"]),
    ] {
        settings::change(choose(language, Theme::Dark));
        wait(1);
        assert_eq!(ui.global::<KitText>().get_settings(), words[0]);
        assert!(!shows::<SettingsWindow>() && !shows::<HelpWindow>());

        click(&ui, words[0]);
        assert!(shows::<SettingsWindow>(), "the gear, {language:?}");
        // The key of the comma types a letter on an Arabic keyboard.
        let comma = if language == Language::Arabic {
            "و"
        } else {
            ","
        };
        press(&ui, &[Key::Control.into(), comma.into()]);
        assert!(shows::<SettingsWindow>(), "Ctrl+,, {language:?}");
        run_command(&ui, words[0]);
        assert!(shows::<SettingsWindow>(), "the command, {language:?}");

        click(&ui, words[1]);
        assert!(shows::<HelpWindow>(), "the Help button, {language:?}");
        press(&ui, &[Key::F1.into()]);
        assert!(shows::<HelpWindow>(), "F1, {language:?}");
        run_command(&ui, words[1]);
        assert!(shows::<HelpWindow>(), "the Help command, {language:?}");
    }
}

#[test]
fn language_and_theme_are_one_choice_for_all_maktab_apps() {
    let folder = std::env::temp_dir().join(format!("wathaeq-settings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    let another_app = Store::at(&folder);
    settings::start_in(
        Some(Store::at(&folder)),
        choose(Language::English, Theme::Light),
    );
    let ui = window();
    let look = |ui: &ViewerWindow| {
        wait(1);
        let tokens = ui.global::<Tokens>();
        assert_eq!(tokens.get_dark(), ui.get_dark());
        assert_eq!(tokens.get_rtl(), ui.get_rtl());
        (ui.get_rtl(), ui.get_dark())
    };
    assert_eq!(look(&ui), (false, false));

    // Another app changes both; the open window follows and a new one starts so.
    another_app
        .change(&choose(Language::Arabic, Theme::Dark))
        .unwrap();
    settings::refresh();
    assert_eq!(look(&ui), (true, true));
    assert_eq!(look(&new_window().unwrap()), (true, true));

    // The commands of Wathaeq change it for the others too.
    run_command(&ui, "تبديل المظهر");
    run_command(&ui, "Switch language");
    assert_eq!(look(&ui), (false, false));
    let kept = another_app.read().unwrap();
    assert_eq!(kept.language, Some(Language::English));
    assert_eq!(kept.theme, Some(Theme::Light));

    // `--lang=ar` counts for this run and is not kept. The next choice replaces it.
    assert!(start_settings(Some(true)));
    assert_eq!(look(&ui), (true, false));
    assert_eq!(
        another_app.read().unwrap().language,
        Some(Language::English)
    );
    settings::change(choose(Language::English, Theme::Light));
    assert_eq!(look(&ui), (false, false));
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn help_asks_in_wathaeq_before_it_opens_the_website() {
    i_slint_backend_testing::init_no_event_loop();
    // Without a document, as after a plain start.
    let (ui, _tabs) = wathaeq_slint::window_with_tabs(
        start_settings(None),
        wathaeq_core::Limits::standalone(),
        |_: PathBuf, _| {
            (
                |_: Vec<u8>, _: bool, _: &[PathBuf]| Ok(String::new()),
                |_: wathaeq_render::ExportedPageImage, _: &wathaeq_slint::ExportTarget| {
                    Ok(String::new())
                },
            )
        },
        |_| {},
    )
    .unwrap();
    show(&ui);
    let opened = Rc::new(RefCell::new(Vec::new()));
    let list = Rc::clone(&opened);
    ui.on_link(move |address| list.borrow_mut().push(address.to_string()));

    let site = "https://wathaeq.hamzalabs.dev";
    for (language, guide, answers) in [
        (Language::English, "/guide/", ["Cancel", "Open"]),
        (Language::Arabic, "/ar/guide/", ["إلغاء", "فتح"]),
    ] {
        settings::change(choose(language, Theme::Light));
        wait(1);
        press(&ui, &[Key::F1.into()]);
        let help = settings::window::<HelpWindow>().expect("help opens without a document");
        for answer in answers {
            help.global::<MaktabHelp>().invoke_online();
            wait(1);
            let address = ui.get_pending_link_url();
            assert!(address.starts_with(&format!("{site}{guide}")), "{address}");
            assert!(!ui.get_pending_link_warning());
            assert!(opened.borrow().is_empty(), "nothing opens unasked");
            // The bar is above the page; the box of the empty window has its own Open below it.
            let bar = ElementHandle::find_by_accessible_label(&ui, answer)
                .min_by(|a, b| a.absolute_position().y.total_cmp(&b.absolute_position().y))
                .unwrap();
            bar.invoke_accessible_default_action();
            wait(1);
            assert!(ui.get_pending_link_url().is_empty());
        }
        assert_eq!(opened.take().len(), 1, "only Open opens it");
        help.hide().unwrap();
    }
}
