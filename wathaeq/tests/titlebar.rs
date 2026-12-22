// SPDX-License-Identifier: MPL-2.0
//! Drives the Maktab-Kit title bar of the Wathaeq window with pointer and key events through the
//! window event API (never the system cursor), in English and Arabic: every title-bar control
//! must answer, the command field must run the viewer's existing commands by click and by
//! Ctrl+K, and its first row must search the document.

use i_slint_backend_testing::{ElementHandle, ElementRoot};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{CloseRequestResponse, ComponentHandle, LogicalPosition, LogicalSize, SharedString};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use wathaeq_slint::{
    command_name, new_window, palette_commands, KitText, Tokens, ViewerWindow, FIND_QUERY,
};

const WIDTH: f32 = 1440.;
const HEIGHT: f32 = 900.;

struct Bed {
    ui: ViewerWindow,
    log: Rc<RefCell<Vec<String>>>,
}

fn bed() -> Bed {
    i_slint_backend_testing::init_no_event_loop();
    let ui = new_window().unwrap();
    ui.set_doc_title("Supply_Agreement.pdf".into());
    ui.set_pages(4);
    ui.set_can_save(true);
    ui.set_on_device(true);
    let log = Rc::new(RefCell::new(Vec::<String>::new()));
    // Record every window action, then run it as the app does.
    let (l, weak) = (Rc::clone(&log), ui.as_weak());
    ui.on_chrome(move |action| {
        l.borrow_mut().push(action.to_string());
        maktab_kit::window::act(&weak.unwrap(), &action);
    });
    // Never start another app or a browser from a test.
    let l = Rc::clone(&log);
    ui.on_launch(move |i| l.borrow_mut().push(format!("launch{i}")));
    let l = Rc::clone(&log);
    ui.on_organize_save(move |_, _| l.borrow_mut().push("save".into()));
    let l = Rc::clone(&log);
    ui.on_organize_redo(move || l.borrow_mut().push("redo".into()));
    let l = Rc::clone(&log);
    ui.on_find(move |text, back| {
        l.borrow_mut().push(format!("find {text} {back}"));
        -1
    });
    let l = Rc::clone(&log);
    ui.window().on_close_requested(move || {
        l.borrow_mut().push("close-requested".into());
        CloseRequestResponse::KeepWindowShown
    });
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(WIDTH, HEIGHT));
    Bed { ui, log }
}

impl Bed {
    /// Run pending change handlers and timers, as the event loop does between events.
    fn settle(&self) {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
    }

    fn set_rtl(&self, rtl: bool) {
        self.ui.set_rtl(rtl);
        self.settle();
    }

    fn send(&self, event: WindowEvent) {
        self.ui.window().dispatch_event(event);
    }

    fn tap(&self, x: f32, y: f32) {
        let position = LogicalPosition::new(x, y);
        self.send(WindowEvent::PointerMoved { position });
        self.send(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        self.send(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
    }

    /// The one element with this label. Title-bar controls win over viewer controls of the same
    /// name (in Arabic, Maximize and the viewer's Zoom in are both "تكبير").
    fn element(&self, label: &str) -> ElementHandle {
        let found: Vec<_> = ElementHandle::find_by_accessible_label(&self.ui, label).collect();
        let in_bar: Vec<_> = found
            .iter()
            .filter(|e| e.absolute_position().y < 40.)
            .cloned()
            .collect();
        let found = if found.len() > 1 { in_bar } else { found };
        assert_eq!(found.len(), 1, "one element labelled {label:?}");
        found.into_iter().next().unwrap()
    }

    fn present(&self, label: &str) -> bool {
        ElementHandle::find_by_accessible_label(&self.ui, label)
            .next()
            .is_some()
    }

    /// (left, top, right, bottom) of the element with this label.
    fn rect(&self, label: &str) -> (f32, f32, f32, f32) {
        let e = self.element(label);
        let (p, s) = (e.absolute_position(), e.size());
        (p.x, p.y, p.x + s.width, p.y + s.height)
    }

    fn click(&self, label: &str) {
        let (l, t, r, b) = self.rect(label);
        self.tap((l + r) / 2., (t + b) / 2.);
    }

    fn key(&self, text: impl Into<SharedString>) {
        let text = text.into();
        self.send(WindowEvent::KeyPressed { text: text.clone() });
        self.send(WindowEvent::KeyReleased { text });
    }

    fn type_text(&self, text: &str) {
        for c in text.chars() {
            self.key(c);
        }
    }

    fn ctrl_k(&self) {
        self.send(WindowEvent::KeyPressed {
            text: Key::Control.into(),
        });
        self.key("k");
        self.send(WindowEvent::KeyReleased {
            text: Key::Control.into(),
        });
    }

    /// Open the command field with Ctrl+K, type `query`, step past the in-document search row to
    /// the first matching command, and run it.
    fn run_command(&self, query: &str) {
        self.ctrl_k();
        assert!(self.palette_open(), "Ctrl+K opens the command field");
        self.type_text(query);
        self.key(Key::DownArrow);
        self.key(Key::Return);
        assert!(!self.palette_open(), "running a command closes the field");
    }

    fn palette_open(&self) -> bool {
        self.present(&self.text().get_type_command())
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.borrow_mut())
    }

    fn text(&self) -> KitText<'_> {
        self.ui.global::<KitText>()
    }

    fn tokens(&self) -> Tokens<'_> {
        self.ui.global::<Tokens>()
    }
}

#[test]
fn title_bar_reaches_existing_commands() {
    let bed = bed();
    assert_eq!(
        bed.tokens().get_accent(),
        maktab_kit::App::Wathaeq.accent(),
        "the Wathaeq accent"
    );
    for rtl in [false, true] {
        bed.set_rtl(rtl);
        assert_eq!(
            bed.tokens().get_rtl(),
            rtl,
            "the chrome follows the viewer's language"
        );
        bed.take();
        let t = bed.text();

        // The window buttons sit at the window edge, mirrored in Arabic.
        let close = bed.rect(&t.get_close());
        let maximize = bed.rect(&t.get_maximize());
        let minimize = bed.rect(&t.get_minimize());
        if rtl {
            assert!(close.0 <= 8., "close at the left edge: {close:?}");
            assert!(close.2 <= maximize.0 && maximize.2 <= minimize.0);
        } else {
            assert!(close.2 >= WIDTH - 8., "close at the right edge: {close:?}");
            assert!(close.0 >= maximize.2 && maximize.0 >= minimize.2);
        }
        // The app button, at the start edge, names Wathaeq.
        let app = format!(
            "{} · {}",
            if rtl { "وثائق" } else { "Wathaeq" },
            t.get_switch_apps()
        );
        let switcher = bed.rect(&app);
        if rtl {
            assert!(
                switcher.2 >= WIDTH - 16.,
                "app button at the right: {switcher:?}"
            );
        } else {
            assert!(switcher.0 <= 16., "app button at the left: {switcher:?}");
        }

        // Window buttons.
        bed.click(&t.get_minimize());
        assert_eq!(bed.take(), ["minimize"], "rtl={rtl}");
        bed.click(&t.get_maximize());
        assert_eq!(bed.take(), ["maximize"], "rtl={rtl}");
        assert!(bed.ui.window().is_maximized(), "maximize, rtl={rtl}");
        bed.click(&t.get_restore());
        assert_eq!(bed.take(), ["maximize"]);
        assert!(!bed.ui.window().is_maximized(), "restore, rtl={rtl}");
        // Close goes through the window's close request.
        bed.click(&t.get_close());
        assert_eq!(bed.take(), ["close"]);
        bed.settle();
        assert_eq!(bed.take(), ["close-requested"], "rtl={rtl}");

        // The document title, and the saved state only while it holds.
        assert!(bed.present(&format!("{}: Supply_Agreement.pdf", t.get_document_title())));
        assert!(
            bed.present(&t.get_saved()),
            "saved on this device, rtl={rtl}"
        );
        bed.ui.set_dirty(true);
        assert!(!bed.present(&t.get_saved()));
        assert!(bed.present(&t.get_unsaved()));
        bed.ui.set_dirty(false);

        // Since Maktab-Kit 0.3, save, theme and language are icons: no visible word for them
        // is left in the title bar, only the icon buttons named by their tooltips.
        for word in [t.get_save(), t.get_theme(), t.get_language()] {
            let in_bar = ElementHandle::find_by_accessible_label(&bed.ui, &word)
                .filter(|e| e.absolute_position().y < 40.)
                .count();
            assert_eq!(in_bar, 0, "no {word:?} label in the title bar, rtl={rtl}");
        }

        // The theme pill switches the viewer and the chrome together.
        let dark = bed.ui.get_dark();
        bed.click(&t.get_theme_hint());
        assert_eq!(bed.ui.get_dark(), !dark, "theme pill, rtl={rtl}");
        assert_eq!(bed.tokens().get_dark(), !dark);
        // The language pill switches the viewer's language, and back.
        bed.click(&t.get_language_hint());
        assert_eq!(bed.ui.get_rtl(), !rtl, "language pill, rtl={rtl}");
        bed.set_rtl(rtl);
        let t = bed.text();

        // Quick save runs the viewer's save.
        bed.click(&t.get_save_hint());
        assert_eq!(bed.take(), ["save"], "quick save, rtl={rtl}");

        // The command field opens by click and runs a filtered existing command.
        bed.click(&t.get_command_field_label());
        assert!(bed.palette_open(), "the command field opens, rtl={rtl}");
        bed.key(Key::Escape);
        assert!(!bed.palette_open(), "Escape closes it");
        bed.ui.global::<wathaeq_slint::PageView>().on_remember(|_| {});
        bed.ui.set_dark(true);
        bed.run_command(if rtl { "رمادي" } else { "Graphite" });
        assert_eq!(bed.ui.get_paper_mode(), 1);
        bed.run_command(if rtl {
            "صفحة بيضاء"
        } else {
            "White page"
        });
        assert_eq!(bed.ui.get_paper_mode(), 0);
        bed.ui.set_dark(false);
        let single = bed.ui.get_single_page_mode();
        bed.run_command(if rtl { "صفحة واحدة" } else { "single" });
        assert_eq!(
            bed.ui.get_single_page_mode(),
            !single,
            "Single page, rtl={rtl}"
        );
        bed.run_command(if rtl { "حفظ" } else { "save" });
        assert_eq!(bed.take(), ["save"], "Save, rtl={rtl}");
        bed.run_command("ctrl+y");
        assert_eq!(
            bed.take(),
            ["redo"],
            "a shortcut finds its command, rtl={rtl}"
        );

        // The first row searches the document for the typed text.
        bed.ctrl_k();
        bed.type_text("Supply");
        bed.key(Key::Return);
        assert_eq!(
            bed.take(),
            ["find Supply false"],
            "in-document search, rtl={rtl}"
        );

        // The switcher lists the suite; a pick goes to the launch callback.
        bed.click(&app);
        assert!(
            bed.present(&t.get_switcher_title()),
            "switcher open, rtl={rtl}"
        );
        let nosos = if rtl { "نصوص" } else { "Nosos" };
        let row = bed
            .ui
            .root_element()
            .query_descendants()
            .match_predicate(move |e| e.accessible_label().is_some_and(|l| l.starts_with(nosos)))
            .find_first()
            .expect("Nosos row in the switcher");
        // The popup is its own surface, 38px below the bar's top, 236px wide, flush with the
        // start zone's edge.
        let (p, s) = (row.absolute_position(), row.size());
        let left = if rtl { WIDTH - 10. - 236. } else { 10. };
        bed.tap(left + p.x + s.width / 2., 38. + p.y + s.height / 2.);
        assert_eq!(bed.take(), ["launch1"], "switcher pick, rtl={rtl}");

        // Empty bar space reports plain clicks, which the kit pairs into maximize.
        let (l, _, r, _) = bed.rect(&t.get_command_field_label());
        let x = if rtl { r + 14. } else { l - 14. };
        bed.tap(x, 20.);
        assert_eq!(bed.take(), ["click"], "empty bar, rtl={rtl}");
        std::thread::sleep(maktab_kit::window::DOUBLE_CLICK);
    }

    // The command list: the viewer's existing commands in either language, page-organizer
    // commands only while organizing, Save only with a save destination, led by in-document
    // search.
    let all = palette_commands("", false, true);
    assert!(all.iter().any(|c| command_name(c.id) == Some("save")));
    assert!(!palette_commands("", false, false)
        .iter()
        .any(|c| command_name(c.id) == Some("save")));
    assert!(!all
        .iter()
        .any(|c| command_name(c.id) == Some("delete-pages")));
    assert!(palette_commands("", true, false)
        .iter()
        .any(|c| command_name(c.id) == Some("delete-pages")));
    let ar = palette_commands("تكبير", false, false);
    assert_eq!(ar[0].id, FIND_QUERY);
    assert!(ar.iter().any(|c| command_name(c.id) == Some("zoom-in")));
}

#[test]
fn ctrl_k_reaches_the_command_field_from_the_document() {
    let bed = bed();
    // Focus in the document, as after reading it.
    bed.tap(WIDTH / 2., HEIGHT - 100.);
    bed.ctrl_k();
    assert!(bed.palette_open(), "Ctrl+K");
    bed.key(Key::Escape);
    // Ctrl with the letter of the K key in the Arabic layout.
    bed.send(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    bed.key("ن");
    bed.send(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
    assert!(bed.palette_open(), "Ctrl+ن");
}

#[test]
fn edges_resize_the_window_unless_maximized() {
    let bed = bed();
    for (x, y) in [
        (WIDTH / 2., HEIGHT - 1.),
        (WIDTH - 1., HEIGHT / 2.),
        (1., HEIGHT - 1.),
    ] {
        bed.tap(x, y);
    }
    assert_eq!(bed.take(), ["resize1", "resize3", "resize6"]);
    bed.ui.window().set_maximized(true);
    bed.tap(WIDTH / 2., HEIGHT - 1.);
    assert!(!bed.take().iter().any(|a| a.starts_with("resize")));
}
