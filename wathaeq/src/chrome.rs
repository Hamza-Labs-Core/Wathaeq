// SPDX-License-Identifier: MPL-2.0
//! Desktop wiring for the frameless Maktab title bar: moving, resizing and maximizing the
//! window through the windowing backend, and launching sibling Maktab apps that are installed.

use slint::winit_030::winit::window::ResizeDirection;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::ComponentHandle;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, Instant};
use wathaeq_slint::ViewerWindow;

/// The Maktab suite in switcher order. Index 4 is Wathaeq itself.
pub const SUITE: [&str; 7] = [
    "Maktab", "Nosos", "Jadawel", "Shara2e7", "Wathaeq", "Rosoom", "Bareed",
];
const WATHAEQ: usize = 4;
pub const SUITE_SITE: &str = "https://maktab.hamzalabs.dev";

/// Two presses on the empty title bar within this window count as a double-click.
const DOUBLE_CLICK: Duration = Duration::from_millis(450);

fn exe_names(app: &str) -> Vec<String> {
    let lower = app.to_lowercase();
    let mut names = vec![format!("{app}{}", std::env::consts::EXE_SUFFIX)];
    if lower != app {
        names.push(format!("{lower}{}", std::env::consts::EXE_SUFFIX));
    }
    names
}

/// Where a sibling app's executable may live: next to this executable first, then the
/// per-user install location the Maktab installers use.
fn candidates(app: &str, own_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = own_dir {
        for name in exe_names(app) {
            out.push(dir.join(name));
        }
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        if local.is_absolute() {
            let root = local.join("Programs").join(app);
            for name in exe_names(app) {
                out.push(root.join("current").join(&name));
                out.push(root.join(&name));
            }
        }
    }
    #[cfg(target_os = "linux")]
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        if home.is_absolute() {
            let root = home.join(".local/opt").join(app);
            for name in exe_names(app) {
                out.push(root.join("current").join(&name));
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        if home.is_absolute() {
            out.push(
                home.join("Applications")
                    .join(format!("{app}.app/Contents/MacOS/{app}")),
            );
            out.push(PathBuf::from(format!(
                "/Applications/{app}.app/Contents/MacOS/{app}"
            )));
        }
    }
    out
}

/// The installed executable of a sibling app, if there is one.
pub fn find_sibling(app: &str) -> Option<PathBuf> {
    let own = std::env::current_exe().ok();
    let own_dir = own.as_deref().and_then(Path::parent);
    candidates(app, own_dir)
        .into_iter()
        .find(|p| p.is_file() && own.as_deref() != Some(p.as_path()))
}

/// Installed flags for the suite switcher, in [`SUITE`] order. Wathaeq is always present.
pub fn installed_flags() -> Vec<bool> {
    SUITE
        .iter()
        .enumerate()
        .map(|(i, app)| i == WATHAEQ || find_sibling(app).is_some())
        .collect()
}

fn resize_direction(edge: i32) -> Option<ResizeDirection> {
    Some(match edge {
        0 => ResizeDirection::North,
        1 => ResizeDirection::South,
        2 => ResizeDirection::East,
        3 => ResizeDirection::West,
        4 => ResizeDirection::NorthEast,
        5 => ResizeDirection::NorthWest,
        6 => ResizeDirection::SouthEast,
        7 => ResizeDirection::SouthWest,
        _ => return None,
    })
}

/// Wire the title bar of `win` to the desktop window: drag to move (with Aero Snap), double-click
/// to maximize or restore, resize from every edge, and the suite switcher.
pub fn wire(win: &ViewerWindow, open_site: impl Fn(&str) + 'static) {
    win.set_suite_installed(std::rc::Rc::new(slint::VecModel::from(installed_flags())).into());

    let last_press: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
    let weak = win.as_weak();
    win.on_drag_window(move || {
        let Some(w) = weak.upgrade() else {
            return;
        };
        let now = Instant::now();
        let double = last_press
            .get()
            .is_some_and(|t| now.duration_since(t) <= DOUBLE_CLICK);
        if double {
            last_press.set(None);
            w.invoke_toggle_maximize_window();
            return;
        }
        last_press.set(Some(now));
        // The system move loop keeps Aero Snap and multi-monitor moves native.
        w.window().with_winit_window(|ww| {
            if let Err(err) = ww.drag_window() {
                tracing::debug!(%err, "window drag not available");
            }
        });
    });

    let weak = win.as_weak();
    win.on_resize_window(move |edge| {
        let (Some(w), Some(dir)) = (weak.upgrade(), resize_direction(edge)) else {
            return;
        };
        w.window().with_winit_window(|ww| {
            if let Err(err) = ww.drag_resize_window(dir) {
                tracing::debug!(%err, "window resize not available");
            }
        });
    });

    // Keep the maximize / restore glyph and the resize edges in step with the window, also when
    // the system maximizes it (Aero Snap, Win+Up).
    let weak = win.as_weak();
    win.window().on_winit_window_event(move |window, event| {
        if let slint::winit_030::winit::event::WindowEvent::Resized(_) = event {
            if let Some(w) = weak.upgrade() {
                let maximized = window.is_maximized();
                if w.get_is_maximized() != maximized {
                    w.set_is_maximized(maximized);
                }
            }
        }
        EventResult::Propagate
    });

    win.on_launch_app(|index| {
        let Some(app) = usize::try_from(index).ok().and_then(|i| SUITE.get(i)) else {
            return;
        };
        match find_sibling(app) {
            Some(exe) => {
                if let Err(err) = Command::new(&exe).spawn() {
                    tracing::warn!(app, kind = ?err.kind(), "failed to launch sibling app");
                }
            }
            None => tracing::info!(app, "sibling app is not installed"),
        }
    });

    win.on_open_suite_site(move || open_site(SUITE_SITE));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_look_next_to_the_exe_first() {
        let dir = PathBuf::from("app-dir");
        let found = candidates("Nosos", Some(&dir));
        assert_eq!(
            found[0],
            dir.join(format!("Nosos{}", std::env::consts::EXE_SUFFIX))
        );
        assert!(found.iter().any(|p| p
            .to_string_lossy()
            .ends_with(&format!("nosos{}", std::env::consts::EXE_SUFFIX))));
    }

    #[test]
    fn wathaeq_is_always_installed_and_edges_map_to_directions() {
        let flags = installed_flags();
        assert_eq!(flags.len(), SUITE.len());
        assert!(flags[WATHAEQ]);
        assert!((0..8).all(|e| resize_direction(e).is_some()));
        assert!(resize_direction(8).is_none());
    }
}
