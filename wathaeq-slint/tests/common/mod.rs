// SPDX-License-Identifier: MPL-2.0
//! A real window to test, with nothing behind it but memory.
#![allow(dead_code)] // Each test program uses its own part of this.

pub mod sample_book;
pub mod sample_form;

use i_slint_core::{
    accessibility::AccessibleStringProperty,
    items::{AccessibleRole, ItemRc},
    window::WindowInner,
};
use maktab_kit::update::{StagedUpdate, TransferError, UpdateConfig};
use slint::{
    platform::{PointerEventButton, WindowEvent},
    ComponentHandle, LogicalPosition, LogicalSize, SharedString,
};
use std::{
    cell::{Cell, RefCell},
    ops::ControlFlow,
    panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{atomic::AtomicBool, mpsc, Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use wathaeq_core::Limits;
use wathaeq_slint::{
    update::{parse_release_public_key, UpdateBackend, RELEASE_PUB_HEX},
    window_editable_with_update_backend, window_with_tabs_and_update_backend, ExportTarget,
    Session, TabSet, ViewerWindow,
};

type UiJob = Box<dyn FnOnce() + Send>;

/// Slint keeps its state per thread, so every test runs on the same one.
pub fn on_ui_thread(f: impl FnOnce() + Send + 'static) {
    static UI: OnceLock<mpsc::Sender<UiJob>> = OnceLock::new();
    let tx = UI.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<UiJob>();
        std::thread::spawn(move || {
            if std::env::var_os("WATHAEQ_SHOTS").is_some() {
                use i_slint_backend_testing::{TestingBackend, TestingBackendOptions};
                slint::platform::set_platform(Box::new(TestingBackend::new(
                    TestingBackendOptions {
                        renderer_name: Some("software".into()),
                        mock_time: false,
                        threading: true,
                    },
                )))
                .unwrap();
            } else {
                i_slint_backend_testing::init_integration_test_with_system_time();
            }
            while let Ok(job) = rx.recv() {
                job();
            }
        });
        tx
    });
    let (done, result) = mpsc::channel();
    tx.send(Box::new(move || {
        // The test harness shows only what the test's own thread says.
        let said = Arc::new(Mutex::new(String::new()));
        let hook = Arc::clone(&said);
        std::panic::set_hook(Box::new(move |info| {
            *hook.lock().unwrap() = info.to_string();
        }));
        let failed = catch_unwind(AssertUnwindSafe(f)).is_err();
        let _ = std::panic::take_hook();
        let _ = done.send(failed.then(|| said.lock().unwrap().clone()));
    }))
    .unwrap();
    if let Some(message) = result.recv().unwrap() {
        eprintln!("{message}");
        resume_unwind(Box::new(message));
    }
}

pub fn pump() {
    let _ = slint::quit_event_loop();
    let _ = slint::run_event_loop();
}

/// Let the window catch up with a change. Drawing a frame makes elements that just came into
/// view; nothing is drawn here, so walk through them instead.
pub fn settle(window: &slint::Window) {
    for _ in 0..2 {
        pump();
        let _ = find(window, "\0");
    }
    pump();
}

pub fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "no {what}");
        pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub struct NoUpdates;
impl UpdateBackend for NoUpdates {
    fn check_and_stage(
        &self,
        _: &UpdateConfig,
        _: &AtomicBool,
        _: &AtomicBool,
    ) -> Result<Option<StagedUpdate>, TransferError> {
        Ok(None)
    }
}

pub type Saved = Rc<RefCell<Vec<Vec<u8>>>>;

pub fn update_config() -> UpdateConfig {
    let base = std::env::temp_dir().join(format!("wathaeq-window-{}", std::process::id()));
    UpdateConfig::with_dirs(
        "Wathaeq",
        "وثائق",
        "0.1.6",
        "https://example.invalid/release.json",
        parse_release_public_key(RELEASE_PUB_HEX).unwrap(),
        base.join("install"),
        base.join("staging"),
    )
}

/// What was saved, by the name of the file it came from.
pub type SavedFiles = Rc<RefCell<Vec<(String, Vec<u8>)>>>;
/// What the window asked to keep for the next start.
pub type Kept = Rc<RefCell<Option<(Vec<PathBuf>, usize)>>>;

/// Said when a save fails.
pub const DISK_FULL: &str = "The disk is full, so the file was not saved.";

/// An empty window for several files.
pub fn tabbed(rtl: bool) -> (ViewerWindow, Rc<TabSet>, SavedFiles, Kept) {
    tabbed_on(rtl, Rc::default())
}

/// The same, and saving fails while the disk is `full`.
pub fn tabbed_on(rtl: bool, full: Rc<Cell<bool>>) -> (ViewerWindow, Rc<TabSet>, SavedFiles, Kept) {
    let (saved, kept) = (SavedFiles::default(), Kept::default());
    let (sink, keep) = (Rc::clone(&saved), Rc::clone(&kept));
    let (ui, tabs) = window_with_tabs_and_update_backend(
        rtl,
        Limits::attachment(),
        move |path: PathBuf, _| {
            let (sink, full) = (Rc::clone(&sink), Rc::clone(&full));
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (
                move |bytes: Vec<u8>, _: bool, _: &[PathBuf]| {
                    if full.get() {
                        return Err(DISK_FULL.to_string());
                    }
                    sink.borrow_mut().push((name.clone(), bytes));
                    Ok("Saved".to_string())
                },
                |_, _: &ExportTarget| Ok(String::new()),
            )
        },
        move |files| *keep.borrow_mut() = files.map(|(paths, i)| (paths.to_vec(), i)),
        update_config(),
        false,
        Arc::new(NoUpdates),
    )
    .unwrap();
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1440., 900.));
    settle(ui.window());
    (ui, tabs, saved, kept)
}

/// An editable window that keeps what it saves.
pub fn window(bytes: Vec<u8>, title: &str, rtl: bool) -> (ViewerWindow, Saved) {
    let session = Session::open_with_limits(bytes, Limits::attachment(), title.into());
    window_of(session.unwrap(), rtl)
}

/// The same for a file that is open already.
pub fn window_of(session: Session, rtl: bool) -> (ViewerWindow, Saved) {
    let saved = Saved::default();
    let sink = Rc::clone(&saved);
    let ui = window_editable_with_update_backend(
        session,
        rtl,
        None,
        move |bytes, _, _| {
            sink.borrow_mut().push(bytes);
            Ok("Saved".into())
        },
        |_, _| Ok(String::new()),
        update_config(),
        false,
        Arc::new(NoUpdates),
    )
    .unwrap();
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1440., 900.));
    pump();
    (ui, saved)
}

pub fn find(window: &slint::Window, label: &str) -> Option<(f32, f32)> {
    find_where(window, label, |_| true)
}

/// Click a box to tick, also when a button has the same name.
pub fn tick(window: &slint::Window, label: &str) {
    let at = find_where(window, label, |role| role == AccessibleRole::Checkbox)
        .unwrap_or_else(|| panic!("no box labelled {label:?}"));
    tap(window, at);
}

/// Click a button, also when a heading or a group has the same name.
pub fn press_button(window: &slint::Window, label: &str) {
    let at = find_where(window, label, |role| role == AccessibleRole::Button)
        .unwrap_or_else(|| panic!("no button labelled {label:?}"));
    tap(window, at);
}

/// For this long after a job was held back the print window takes no click: one that was on its
/// way is no answer to what it says. The Kit waits 0.7 seconds.
pub const READING: Duration = Duration::from_secs(1);

fn find_where(
    window: &slint::Window,
    label: &str,
    wanted: impl Fn(AccessibleRole) -> bool,
) -> Option<(f32, f32)> {
    let inner = WindowInner::from_pub(window);
    let visit = |root: ItemRc| {
        root.visit_descendants(|item| {
            let named = item
                .accessible_string_property(AccessibleStringProperty::Label)
                .is_some_and(|s| s == label);
            if named && item.is_visible() && wanted(item.accessible_role()) {
                let at = item.geometry().center();
                let middle = item.map_to_native_window(at);
                ControlFlow::Break((middle.x, middle.y))
            } else {
                ControlFlow::Continue(())
            }
        })
    };
    visit(ItemRc::new_root(inner.component())).or_else(|| {
        let popups: Vec<_> = inner
            .active_popups()
            .iter()
            .map(|popup| popup.component.clone())
            .collect();
        popups
            .into_iter()
            .find_map(|popup| visit(ItemRc::new_root(popup)))
    })
}

/// A text on the window that begins like this.
pub fn text_starting(window: &slint::Window, start: &str) -> Option<String> {
    let root = ItemRc::new_root(WindowInner::from_pub(window).component());
    let mut fullest: Option<String> = None;
    root.visit_descendants(|item| {
        let label = item.accessible_string_property(AccessibleStringProperty::Label);
        if let Some(label) = label.filter(|l| l.starts_with(start) && item.is_visible()) {
            if fullest.as_ref().is_none_or(|f| f.len() < label.len()) {
                fullest = Some(label.to_string());
            }
        }
        ControlFlow::<()>::Continue(())
    });
    fullest
}

pub fn tap(window: &slint::Window, (x, y): (f32, f32)) {
    let position = LogicalPosition::new(x, y);
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
}

pub fn click(window: &slint::Window, label: &str) {
    let at = find(window, label).unwrap_or_else(|| panic!("no control labelled {label:?}"));
    tap(window, at);
}

pub fn key(window: &slint::Window, text: impl Into<SharedString>) {
    let text = text.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

pub fn type_text(window: &slint::Window, text: &str) {
    for c in text.chars() {
        key(window, c);
    }
}

/// Save the window as it looks at 2x, once its pages are drawn.
pub fn picture(ui: &ViewerWindow, file: &Path) {
    picture_at(ui, file, LogicalSize::new(1440., 900.), 2.);
}

/// The same for a window of another size.
#[allow(dead_code)]
pub fn picture_at(ui: &ViewerWindow, file: &Path, size: LogicalSize, scale_factor: f32) {
    ui.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
    ui.window().set_size(size.to_physical(scale_factor));
    ui.window().dispatch_event(WindowEvent::Resized { size });
    // Drawing asks the page worker for pages; draw again until they are in.
    for _ in 0..15 {
        ui.window().take_snapshot().unwrap();
        pump();
        std::thread::sleep(Duration::from_millis(100));
    }
    let shot = ui.window().take_snapshot().unwrap();
    let png = wathaeq_core::encode_png(shot.width(), shot.height(), shot.as_bytes()).unwrap();
    std::fs::write(file, png).unwrap();
}

/// Pages of 400 by 300 points with one line each, 40 points from the top. An empty string gives
/// a page without text.
pub fn pages(lines: &[&str]) -> Vec<u8> {
    cropped(lines, "", "")
}

/// The same with `extra` for every page and `more` drawn on it.
pub fn cropped(lines: &[&str], extra: &str, more: &str) -> Vec<u8> {
    page_fixture(lines, extra, more, false)
}

pub fn page_fixture(lines: &[&str], extra: &str, more: &str, pictures: bool) -> Vec<u8> {
    let kids: String = (0..lines.len())
        .map(|i| format!("{} 0 R ", 4 + 2 * i))
        .collect();
    let mut bodies = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", lines.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
    ];
    for (i, line) in lines.iter().enumerate() {
        let image = if pictures {
            format!("/XObject << /Photo {} 0 R >>", 4 + 2 * lines.len() + i)
        } else {
            String::new()
        };
        bodies.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] {extra} /Contents {} 0 R \
             /Resources << /Font << /F1 3 0 R >> {image} >> >>",
            5 + 2 * i
        ));
        let data = if line.is_empty() {
            more.to_string()
        } else {
            format!("BT /F1 20 Tf 40 250 Td ({line}) Tj ET {more}")
        };
        bodies.push(format!(
            "<< /Length {} >>\nstream\n{data}\nendstream",
            data.len()
        ));
    }
    if pictures {
        for _ in lines {
            bodies.push("<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length 3 >>\nstream\nRGB\nendstream".into());
        }
    }
    let mut out = String::from("%PDF-1.7\n");
    let mut table = String::from("0000000000 65535 f \n");
    for (i, body) in bodies.iter().enumerate() {
        table += &format!("{:010} 00000 n \n", out.len());
        out += &format!("{} 0 obj\n{body}\nendobj\n", i + 1);
    }
    let start = out.len();
    let size = bodies.len() + 1;
    out += &format!(
        "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n"
    );
    out.into_bytes()
}

/// Where the middle of a line of text is in the window.
pub fn line_at(ui: &ViewerWindow, line: &str) -> (f32, f32) {
    let mut at = None;
    wait_until(line, || {
        settle(ui.window());
        at = find(ui.window(), line);
        at.is_some()
    });
    at.unwrap()
}

pub fn move_to(ui: &ViewerWindow, (x, y): (f32, f32)) {
    let position = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
}

pub fn hold(ui: &ViewerWindow, (x, y): (f32, f32)) {
    move_to(ui, (x, y));
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: LogicalPosition::new(x, y),
        button: PointerEventButton::Left,
    });
}

pub fn let_go(ui: &ViewerWindow, (x, y): (f32, f32)) {
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: LogicalPosition::new(x, y),
        button: PointerEventButton::Left,
    });
}

/// Turn the wheel this many times. Below zero goes down the pages.
pub fn wheel(ui: &ViewerWindow, (x, y): (f32, f32), delta_y: f32, times: usize) {
    for _ in 0..times {
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(x, y),
            delta_x: 0.,
            delta_y,
        });
        settle(ui.window());
    }
}
