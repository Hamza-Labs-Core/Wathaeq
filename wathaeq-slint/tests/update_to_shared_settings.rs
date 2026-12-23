// SPDX-License-Identifier: MPL-2.0
//! The first update from a version that kept theme and language to itself.
use maktab_kit::settings;
use maktab_kit::shared::{Choices, Language, Store, Theme};
use std::path::PathBuf;
use wathaeq_core::Limits;
use wathaeq_render::ExportedPageImage;
use wathaeq_slint::{start_settings, window_after_update, ExportTarget};

/// What the versions before the shared settings wrote about a dark window in Arabic.
const DARK_ARABIC: &str = "1 0 0 0 0 false true false true true false 1 false false false false ";
/// The same about a window nobody changed: light and in English, whatever the system said.
const UNTOUCHED: &str = "1 0 0 0 0 false true false false false false 1 false false false false ";
/// Dark and in Arabic, from this version on. Nobody need have chosen what was on screen.
const SHARED: &str =
    "1 0 0 0 0 false true false true true false 1 false false false false  shared-settings";

const ENGLISH_LIGHT: Choices = Choices {
    language: Some(Language::English),
    theme: Some(Theme::Light),
    dark_page: None,
    dark_pages: None,
};

/// Start after an update, with `chosen` in the shared settings and `view` from the old window.
/// Returns whether the window is Arabic, whether it is dark, and what the settings say then.
fn start_after_update(
    name: &str,
    chosen: Option<Choices>,
    view: &'static str,
) -> (bool, bool, Choices) {
    let home = std::env::temp_dir().join(format!("wathaeq-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let folder = home.clone();
    // Settings are kept per thread, so each start of the app is a thread of its own.
    let seen = std::thread::spawn(move || {
        i_slint_backend_testing::init_no_event_loop();
        let store = Store::at(&folder);
        if let Some(chosen) = chosen {
            store.change(&chosen).unwrap();
        }
        settings::start_in(Some(Store::at(&folder)), Choices::default());
        // The file is gone, so the window also says something in its language.
        let ui = window_after_update(
            Some((folder.join("gone.pdf"), view.to_string())),
            false,
            start_settings(None),
            Limits::attachment(),
            |_: PathBuf, _| {
                (
                    |_: Vec<u8>, _: bool, _: &[PathBuf]| Ok(String::new()),
                    |_: ExportedPageImage, _: &ExportTarget| Ok(String::new()),
                )
            },
        )
        .unwrap();
        let said = ui.get_error_text();
        assert!(said.contains("gone.pdf"), "{said}");
        assert_eq!(said.starts_with("تعذّر"), ui.get_rtl(), "{said}");
        let kept = store.read().unwrap_or_default();
        (ui.get_rtl(), ui.get_dark(), kept)
    })
    .join()
    .unwrap();
    let _ = std::fs::remove_dir_all(&home);
    seen
}

#[test]
fn the_language_and_theme_of_an_older_version_are_handed_over() {
    let (arabic, dark, kept) = start_after_update("handed-over", None, DARK_ARABIC);
    assert!(arabic && dark);
    assert_eq!(kept.language, Some(Language::Arabic));
    assert_eq!(kept.theme, Some(Theme::Dark));
}

#[test]
fn the_defaults_of_an_older_version_are_not_a_choice() {
    let (_, _, kept) = start_after_update("untouched", None, UNTOUCHED);
    assert_eq!((kept.language, kept.theme), (None, None));
}

#[test]
fn a_shared_choice_wins_over_an_older_version() {
    let (arabic, dark, kept) = start_after_update("chosen", Some(ENGLISH_LIGHT), DARK_ARABIC);
    assert!(!arabic && !dark);
    assert_eq!(kept.language, ENGLISH_LIGHT.language);
    assert_eq!(kept.theme, ENGLISH_LIGHT.theme);

    // Only one of the two is chosen: the other is handed over.
    let only_light = Choices {
        language: None,
        ..ENGLISH_LIGHT
    };
    let (arabic, dark, kept) = start_after_update("light", Some(only_light), DARK_ARABIC);
    assert!(arabic && !dark);
    assert_eq!(kept.language, Some(Language::Arabic));
    assert_eq!(kept.theme, Some(Theme::Light));
}

#[test]
fn later_updates_do_not_turn_the_systems_look_into_a_choice() {
    let (_, _, kept) = start_after_update("later", None, SHARED);
    assert_eq!((kept.language, kept.theme), (None, None));
}
