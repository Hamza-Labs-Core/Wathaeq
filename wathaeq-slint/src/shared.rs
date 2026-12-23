// SPDX-License-Identifier: MPL-2.0
//! What Wathaeq shares with the other Maktab apps: the Settings window, whose language, theme and
//! dark page are one choice for all of them, and the help window with the guide of `docs/guide`.

use crate::{ViewerWindow, APP};
use maktab_kit::settings::{self, Look};
use maktab_kit::shared::{Choices, Language};
use slint::ComponentHandle;

/// The user guide, checked and embedded by `build.rs`.
static GUIDE: maktab_kit::guide::Source = include!(concat!(env!("OUT_DIR"), "/guide.rs"));

/// Where "Open online" finds the same guide.
const SITE: &str = "https://wathaeq.hamzalabs.dev";

/// Read the shared choices once. Tests keep theirs in memory, always start in English and light,
/// and never see or change those of the person at the computer.
fn start() {
    if settings::active() {
        return;
    }
    #[cfg(any(test, feature = "test-probe"))]
    settings::start_in(
        None,
        Choices {
            language: Some(Language::English),
            theme: Some(maktab_kit::shared::Theme::Light),
            ..Choices::default()
        },
    );
    #[cfg(not(any(test, feature = "test-probe")))]
    settings::start(Choices::default());
}

/// Read the shared settings before the first window, and say whether the app is in Arabic.
/// `arabic` is a language asked for on the command line. It counts for this run only.
pub fn start_settings(arabic: Option<bool>) -> bool {
    start();
    if let Some(arabic) = arabic {
        settings::for_this_run(Choices {
            language: Some(if arabic {
                Language::Arabic
            } else {
                Language::English
            }),
            ..Choices::default()
        });
    }
    settings::look().is_some_and(|look| look.rtl)
}

/// Give a window the shared Settings and help. From here on it follows the shared choices.
pub(crate) fn install(win: &ViewerWindow) {
    start();
    maktab_kit::install_settings! {
        ui: *win, app: APP, types: crate, window: SettingsWindow,
        applied: |ui: &ViewerWindow, look: &Look| {
            ui.set_dark(look.dark);
            ui.set_rtl(look.rtl);
        },
    }
    let weak = win.as_weak();
    maktab_kit::install_help! {
        ui: *win, app: APP, types: crate, guide: &GUIDE,
        site: SITE,
        // The same question as for a link in a document, in the window of the app.
        online: move |address: &str| {
            if let Some(win) = weak.upgrade() {
                crate::ask_to_open(&win, address);
                crate::close::raise(&win);
            }
        },
    }
}
