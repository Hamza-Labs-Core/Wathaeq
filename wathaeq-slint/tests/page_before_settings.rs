// SPDX-License-Identifier: MPL-2.0
//! The page a reader chose before Wathaeq shared its settings with the other Maktab apps.
use maktab_kit::settings;
use maktab_kit::shared::{Choices, Store, Theme};
use std::time::Duration;
use wathaeq_slint::new_window;

// The only test here, because it points the settings folders of the whole process elsewhere.
#[test]
fn a_white_page_chosen_before_the_shared_settings_stays_white() {
    let home = std::env::temp_dir().join(format!("wathaeq-old-page-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let old = home.join("Maktab").join("Wathaeq");
    std::fs::create_dir_all(&old).unwrap();
    for name in ["APPDATA", "XDG_CONFIG_HOME"] {
        std::env::set_var(name, &home);
    }
    // Not the choices of the person at this computer.
    for name in ["LOCALAPPDATA", "HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"] {
        std::env::set_var(name, home.join("own"));
    }

    // White, another dark page, a damaged file, which is no choice, and no file.
    for (i, (kept, mode)) in [(Some("-1"), 0), (Some("2"), 2), (Some("?"), 1), (None, 1)]
        .into_iter()
        .enumerate()
    {
        let file = old.join("page-view");
        match kept {
            Some(text) => std::fs::write(&file, text).unwrap(),
            None => std::fs::remove_file(&file).unwrap(),
        }
        let shared = home.join(format!("shared-{i}"));
        // Settings are kept per thread, so each start of the app is a thread of its own.
        std::thread::spawn(move || {
            i_slint_backend_testing::init_no_event_loop();
            let store = Store::at(&shared);
            assert!(store.read().is_err(), "no shared settings yet");
            settings::start_in(Some(Store::at(&shared)), Choices::default());
            settings::for_this_run(Choices {
                theme: Some(Theme::Dark),
                ..Choices::default()
            });
            let ui = new_window().unwrap();
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
            assert_eq!(ui.get_paper_mode(), mode, "the old file says {kept:?}");
            // From now on it is the choice of all Maktab apps.
            let white = store
                .read()
                .unwrap_or_default()
                .dark_pages
                .map(|dark| !dark);
            let chosen = (mode != 1).then_some(mode == 0);
            assert_eq!(white, chosen, "the old file says {kept:?}");
        })
        .join()
        .unwrap();
    }
    let _ = std::fs::remove_dir_all(&home);
}
