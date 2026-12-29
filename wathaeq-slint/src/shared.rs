// SPDX-License-Identifier: MPL-2.0
//! What Wathaeq shares with the other Maktab apps: the Settings window, whose language, theme and
//! dark page are one choice for all of them, and the help window with the guide of `docs/guide`.

use crate::{ViewerWindow, APP};
#[cfg(feature = "winit")]
use maktab_kit::drops::{Drag, Listener};
use maktab_kit::settings::{self, Look};
use maktab_kit::shared::{Choices, Language, Theme};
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
            theme: Some(Theme::Light),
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
    in_arabic()
}

/// Whether the app is in Arabic now. For the thread of the windows only.
pub fn in_arabic() -> bool {
    settings::look().is_some_and(|look| look.rtl)
}

/// What the Settings window says too when a choice could not be kept, in English and Arabic.
const NOT_KEPT: [&str; 2] = [
    "Changed in this app only. It could not be saved for the other Maktab apps.",
    "تغيّر في هذا التطبيق فقط. تعذّر حفظه لباقي تطبيقات مكتب.",
];

/// Say after a command that its choice counts here only, until one is kept again.
pub(crate) fn say_kept(win: &ViewerWindow, kept: bool) {
    if !kept {
        tracing::warn!("a choice could not be kept for the other apps");
        // The command can just have changed the language.
        win.set_error_text(NOT_KEPT[usize::from(win.get_rtl())].into());
    } else if NOT_KEPT.contains(&win.get_error_text().as_str()) {
        win.set_error_text("".into());
    }
}

/// A version from before the shared settings closed for the update to this one, with these on
/// screen. They count only where no Maktab app has a choice yet. That version always started light
/// and in English, whatever the system said, so only dark and Arabic were chosen by someone.
pub(crate) fn hand_over(dark: bool, rtl: bool) {
    settings::start(Choices {
        language: rtl.then_some(Language::Arabic),
        theme: dark.then_some(Theme::Dark),
        ..Choices::default()
    });
}

/// Take the events of the native window. Slint keeps one filter for them, and a second one replaces
/// the first. So this is the only place that sets it, and always with all of [`window_event`].
#[cfg(feature = "winit")]
pub(crate) fn listen(win: &ViewerWindow, dragged: impl FnMut(&ViewerWindow, Drag) + 'static) {
    use slint::winit_030::{EventResult, WinitWindowAccessor};
    let drops = Listener::new(win, dragged);
    let weak = win.as_weak();
    win.window().on_winit_window_event(move |_, event| {
        if let Some(win) = weak.upgrade() {
            window_event(&win, &drops, event);
        }
        EventResult::Propagate
    });
}

/// What Wathaeq does with an event of the native window.
#[cfg(feature = "winit")]
#[doc(hidden)]
pub fn window_event(
    win: &ViewerWindow,
    drops: &Listener,
    event: &slint::winit_030::winit::event::WindowEvent,
) {
    use slint::winit_030::winit::event::{ElementState, MouseButton, TouchPhase, WindowEvent};
    let waiting = win.global::<crate::Waiting>();
    let moved = |to: &slint::winit_030::winit::dpi::PhysicalPosition<f64>| {
        let to = to.to_logical::<f32>(f64::from(win.window().scale_factor()));
        waiting.set_pointer_x(to.x);
        waiting.set_pointer_y(to.y);
    };
    // Pages say themselves that they are pressed. The buttons in the grid do not.
    let pressed = || {
        let (x, y) = (waiting.get_pointer_x(), waiting.get_pointer_y());
        waiting.set_held(win.invoke_in_grid(x, y));
    };
    match event {
        // Known before the fields lose the keys to the help window.
        WindowEvent::Focused(active) => {
            win.global::<crate::Typing>().set_active(*active);
            if !active && waiting.get_held() {
                waiting.set_left(true);
            }
        }
        WindowEvent::CursorMoved { position, .. } => {
            moved(position);
            // Whoever comes back has let go of the button elsewhere.
            if waiting.get_left() && win.global::<crate::Typing>().get_active() {
                waiting.set_left(false);
                waiting.set_held(false);
            }
        }
        WindowEvent::MouseInput {
            state,
            button: MouseButton::Left,
            ..
        } => {
            waiting.set_left(false);
            match state {
                ElementState::Pressed => pressed(),
                ElementState::Released => waiting.set_held(false),
            }
        }
        WindowEvent::Touch(touch) => match touch.phase {
            TouchPhase::Started => {
                moved(&touch.location);
                pressed();
            }
            TouchPhase::Ended | TouchPhase::Cancelled => waiting.set_held(false),
            TouchPhase::Moved => {}
        },
        _ => {}
    }
    drops.hear(event);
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
        opened: crate::tabs::reading::settings,
    }
    #[cfg(feature = "winit")]
    listen(win, |_, _| {});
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
