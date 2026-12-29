// SPDX-License-Identifier: MPL-2.0
//! The commands that switch the theme and the language say so when the other apps do not get it.
use maktab_kit::settings;
use maktab_kit::shared::{Choices, Language, Store, Theme};
use wathaeq_slint::{command_name, new_window, palette_items, ViewerWindow};

const SAID: [&str; 2] = [
    "Changed in this app only. It could not be saved for the other Maktab apps.",
    "تغيّر في هذا التطبيق فقط. تعذّر حفظه لباقي تطبيقات مكتب.",
];

fn run(ui: &ViewerWindow, name: &str) {
    let item = palette_items()
        .into_iter()
        .find(|item| command_name(item.id) == Some(name))
        .unwrap();
    ui.invoke_command(item.id);
}

#[test]
fn a_switch_that_could_not_be_kept_says_so_in_the_language_of_the_window() {
    let home = std::env::temp_dir().join(format!("wathaeq-not-kept-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_file(&home);
    // A file is where the folder of the settings has to be, so nothing can be written there.
    std::fs::write(&home, "in the way").unwrap();
    settings::start_in(
        Some(Store::at(&home)),
        Choices {
            language: Some(Language::English),
            theme: Some(Theme::Light),
            ..Choices::default()
        },
    );
    i_slint_backend_testing::init_no_event_loop();
    let ui = new_window().unwrap();
    assert!(!ui.get_rtl() && !ui.get_dark());

    // It still counts in this window.
    run(&ui, "theme");
    assert!(ui.get_dark());
    assert_eq!(ui.get_error_text(), SAID[0]);
    run(&ui, "language");
    assert!(ui.get_rtl());
    assert_eq!(ui.get_error_text(), SAID[1]);
    run(&ui, "theme");
    assert!(!ui.get_dark());
    assert_eq!(ui.get_error_text(), SAID[1]);

    // Once it is kept, the line goes and both choices are there for the other apps.
    std::fs::remove_file(&home).unwrap();
    run(&ui, "language");
    assert!(!ui.get_rtl());
    assert_eq!(ui.get_error_text(), "");
    let kept = Store::at(&home).read().unwrap();
    assert_eq!(kept.language, Some(Language::English));
    assert_eq!(kept.theme, Some(Theme::Light));

    // What the window says about something else stays.
    ui.set_error_text("Something else".into());
    run(&ui, "theme");
    assert_eq!(ui.get_error_text(), "Something else");
    let _ = std::fs::remove_dir_all(&home);
}
