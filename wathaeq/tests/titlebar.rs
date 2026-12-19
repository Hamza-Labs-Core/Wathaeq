// SPDX-License-Identifier: MPL-2.0
//! Drives the Maktab title bar with real pointer and key events (headless software renderer):
//! every control must be reachable with the mouse, the command field must run existing viewer
//! commands by click and by Ctrl+K, and the window buttons must sit at the edge, mirrored in
//! Arabic.

use slint::platform::{
    self,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    Key, PointerEventButton, WindowEvent,
};
use slint::{ComponentHandle, LogicalPosition, Model, PhysicalSize};
use std::cell::RefCell;
use std::rc::Rc;
use wathaeq_slint::{new_window, palette_commands, ViewerWindow};

struct Headless(Rc<MinimalSoftwareWindow>);

impl platform::Platform for Headless {
    fn create_window_adapter(
        &self,
    ) -> Result<Rc<dyn platform::WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

fn send(ui: &ViewerWindow, event: WindowEvent) {
    ui.window().dispatch_event(event);
    platform::update_timers_and_animations();
}

fn tap(ui: &ViewerWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    send(ui, WindowEvent::PointerMoved { position });
    send(
        ui,
        WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        },
    );
    send(
        ui,
        WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        },
    );
}

fn keys(ui: &ViewerWindow, text: &str) {
    for c in text.chars() {
        let text: slint::SharedString = c.into();
        send(ui, WindowEvent::KeyPressed { text: text.clone() });
        send(ui, WindowEvent::KeyReleased { text });
    }
}

/// The first row is always the in-document search for the query; step to the first command.
fn run_first_command(ui: &ViewerWindow) {
    keys(ui, &String::from(char::from(Key::DownArrow)));
    enter(ui);
}

fn enter(ui: &ViewerWindow) {
    keys(ui, &String::from(char::from(Key::Return)));
}

fn ctrl_k(ui: &ViewerWindow) {
    send(
        ui,
        WindowEvent::KeyPressed {
            text: Key::Control.into(),
        },
    );
    keys(ui, "k");
    send(
        ui,
        WindowEvent::KeyReleased {
            text: Key::Control.into(),
        },
    );
}

#[test]
fn title_bar_reaches_existing_commands() {
    let surface = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(Headless(surface.clone()))).unwrap();

    let ui = new_window().unwrap();
    ui.set_doc_title("Supply_Agreement.pdf".into());
    ui.set_pages(4);
    ui.set_can_save(true);
    ui.set_on_device(true);
    ui.show().unwrap();
    ui.window().set_size(PhysicalSize::new(1440, 900));
    surface.draw_if_needed(|_| {});

    let log = Rc::new(RefCell::new(Vec::<String>::new()));
    macro_rules! record {
        ($setter:ident, $name:expr) => {{
            let log = Rc::clone(&log);
            ui.$setter(move || log.borrow_mut().push($name.to_string()));
        }};
    }
    record!(on_minimize_window, "minimize");
    record!(on_toggle_maximize_window, "maximize");
    record!(on_close_window, "close");
    record!(on_drag_window, "drag");
    record!(on_open_suite_site, "site");
    {
        let log = Rc::clone(&log);
        ui.on_launch_app(move |i| log.borrow_mut().push(format!("launch {i}")));
    }
    {
        let log = Rc::clone(&log);
        ui.on_organize_save(move |_, _| log.borrow_mut().push("save".into()));
    }
    let take = || std::mem::take(&mut *log.borrow_mut());

    // The command field opens the palette by click, and runs a filtered existing command.
    assert!(!ui.get_palette_open());
    tap(&ui, 720., 20.);
    assert!(
        ui.get_palette_open(),
        "clicking the command field opens the palette"
    );
    keys(&ui, "night");
    run_first_command(&ui);
    assert!(!ui.get_palette_open());
    assert!(ui.get_invert_paper(), "palette ran Night paper");

    // ... and by Ctrl+K; Escape closes it without running anything.
    ctrl_k(&ui);
    assert!(ui.get_palette_open(), "Ctrl+K opens the palette");
    keys(&ui, &String::from(char::from(Key::Escape)));
    assert!(!ui.get_palette_open());
    ctrl_k(&ui);
    keys(&ui, "single");
    run_first_command(&ui);
    assert!(ui.get_single_page_mode(), "palette ran Single page");

    // Start zone (LTR): the app button opens the suite switcher; quick save saves.
    tap(&ui, 30., 20.);
    assert!(
        ui.get_switcher_open(),
        "the app icon opens the suite switcher"
    );
    // Nosos is not installed: the switcher points to the Maktab site instead.
    tap(&ui, 120., 131.);
    assert!(!ui.get_switcher_open());
    assert_eq!(take(), ["site"]);
    ui.set_suite_installed(Rc::new(slint::VecModel::from(vec![true; 7])).into());
    tap(&ui, 30., 20.);
    tap(&ui, 120., 131.);
    assert_eq!(take(), ["launch 1"], "an installed sibling launches");
    tap(&ui, 30., 20.);
    tap(&ui, 700., 500.);
    assert!(
        !ui.get_switcher_open(),
        "a click outside closes the switcher"
    );
    tap(&ui, 166., 20.);
    assert_eq!(take(), ["save"], "quick save");

    // End zone (LTR): theme and language pills, then the window buttons at the edge.
    tap(&ui, 1241., 20.);
    assert!(ui.get_dark(), "the theme pill switches the theme");
    tap(&ui, 1241., 20.);
    assert!(!ui.get_dark());
    for x in [1414., 1380., 1346., 1100., 1100.] {
        tap(&ui, x, 20.);
    }
    assert_eq!(take(), ["close", "maximize", "minimize", "drag", "drag"]);
    tap(&ui, 1300., 20.);
    assert!(ui.get_rtl(), "the language pill switches to Arabic");

    // Arabic mirrors the bar: window buttons at the left edge, app button at the right.
    for x in [26., 60., 94., 400., 400.] {
        tap(&ui, x, 20.);
    }
    assert_eq!(take(), ["close", "maximize", "minimize", "drag", "drag"]);
    tap(&ui, 213., 20.);
    assert!(ui.get_dark(), "the Arabic theme pill");
    tap(&ui, 1300., 20.);
    assert_eq!(take(), ["save"], "the Arabic quick save");
    tap(&ui, 1405., 20.);
    assert!(ui.get_switcher_open(), "the Arabic app button");
    tap(&ui, 700., 500.);
    tap(&ui, 147., 20.);
    assert!(!ui.get_rtl(), "the English pill switches back");

    // The palette lists commands in either language and leads with in-document search.
    let all = palette_commands("", false, false, true);
    assert!(all.iter().any(|c| c.id == "save"));
    assert!(!all.iter().any(|c| c.id == "delete-pages"), "organize-only");
    let ar = palette_commands("تكبير", true, false, false);
    assert_eq!(ar[0].id, "find-query");
    assert!(ar.iter().any(|c| c.id == "zoom-in"));
    assert!(palette_commands("zoom", true, true, false)
        .iter()
        .any(|c| c.id == "zoom-out"));
    assert_eq!(
        ui.get_palette_items().row_count(),
        palette_commands("single", false, false, true).len()
    );
}
