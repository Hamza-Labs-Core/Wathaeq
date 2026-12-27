// SPDX-License-Identifier: MPL-2.0
//! Exporting page images: one question before files are replaced, and the version in About.
use i_slint_core::{accessibility::AccessibleStringProperty, items::ItemRc, window::WindowInner};
use maktab_kit::update::{StagedUpdate, TransferError, UpdateConfig};
use slint::{
    platform::{Key, PointerEventButton, WindowEvent},
    ComponentHandle, LogicalPosition, LogicalSize, Model, SharedString,
};
use std::{
    cell::RefCell,
    ops::ControlFlow,
    panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
    path::PathBuf,
    rc::Rc,
    sync::{atomic::AtomicBool, mpsc, Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use wathaeq_core::{encode_png, Limits};
use wathaeq_slint::{
    update::{parse_release_public_key, UpdateBackend, RELEASE_PUB_HEX},
    window_editable_with_update_backend, ExportQuestion, Session, ViewerWindow,
};

type UiJob = Box<dyn FnOnce() + Send>;

/// Slint keeps its state per thread, so every test runs on the same one.
fn on_ui_thread(f: impl FnOnce() + Send + 'static) {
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

fn pump() {
    let _ = slint::quit_event_loop();
    let _ = slint::run_event_loop();
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "no {what}");
        pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct NoUpdates;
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

#[derive(Default)]
struct Disk {
    /// Page and whether it may replace a file, for each image written.
    images: Mutex<Vec<(usize, bool)>>,
    /// Whether errors are to be in Arabic, for each image written.
    arabic: Mutex<Vec<bool>>,
}

fn window(rtl: bool) -> (ViewerWindow, Arc<Disk>) {
    let lang = if rtl { "ar" } else { "en" };
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../docs/samples/agreement-{lang}.pdf"));
    let base = std::env::temp_dir().join(format!("wathaeq-export-{}", std::process::id()));
    let config = UpdateConfig::with_dirs(
        "Wathaeq",
        "وثائق",
        "0.1.6",
        "https://example.invalid/release.json",
        parse_release_public_key(RELEASE_PUB_HEX).unwrap(),
        base.join("install"),
        base.join("staging"),
    );
    let disk = Arc::new(Disk::default());
    let sink = Arc::clone(&disk);
    let title = if rtl {
        "توريد_المختبر.pdf"
    } else {
        "Studio-Equipment.pdf"
    };
    let ui = window_editable_with_update_backend(
        Session::open_with_limits(
            std::fs::read(path).unwrap(),
            Limits::attachment(),
            title.into(),
        )
        .unwrap(),
        rtl,
        None,
        |_, _, _| Ok("Saved".into()),
        move |image, target| {
            let mut images = sink.images.lock().unwrap();
            images.push((image.page, target.replace));
            sink.arabic.lock().unwrap().push(target.rtl);
            Ok(format!(
                "page-{}.{}",
                image.page + 1,
                image.format.extension()
            ))
        },
        config,
        false,
        Arc::new(NoUpdates),
    )
    .unwrap();
    ui.show().unwrap();
    ui.window().set_size(LogicalSize::new(1440., 900.));
    pump();
    (ui, disk)
}

fn find(window: &slint::Window, label: &str) -> Option<(f32, f32)> {
    let inner = WindowInner::from_pub(window);
    let visit = |root: ItemRc| {
        root.visit_descendants(|item| {
            let named = item
                .accessible_string_property(AccessibleStringProperty::Label)
                .is_some_and(|s| s == label);
            if named && item.is_visible() {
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

fn tap(window: &slint::Window, (x, y): (f32, f32)) {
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

fn click(window: &slint::Window, label: &str) {
    let at = find(window, label).unwrap_or_else(|| panic!("no control labelled {label:?}"));
    tap(window, at);
}

fn key(window: &slint::Window, text: impl Into<SharedString>) {
    let text = text.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

/// Two pages, both chosen for export.
fn two_pages(rtl: bool) -> (ViewerWindow, Arc<Disk>) {
    let (ui, disk) = window(rtl);
    ui.invoke_organize_insert_blank();
    ui.invoke_select_range("all".into());
    pump();
    (ui, disk)
}

fn export(ui: &ViewerWindow) {
    ui.invoke_organize_export_images(0, 72, false, false);
    pump();
}

fn asking(ui: &ViewerWindow) -> bool {
    ui.global::<ExportQuestion>().get_open()
}

fn written(disk: &Disk) -> Vec<(usize, bool)> {
    disk.images.lock().unwrap().clone()
}

#[test]
fn picture_saves_only_the_preview_without_replacing_or_cropping() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, disk) = two_pages(rtl);
            ui.set_crop_left(0.25);
            ui.set_crop_right(0.75);
            ui.invoke_picture(true);
            wait_until("picture", || !ui.get_picture_busy());
            assert_eq!(written(&disk), vec![(0, false)]);
            assert_eq!(*disk.arabic.lock().unwrap(), vec![rtl]);
            assert!(ui.get_status().contains("page-1.png"));
            assert_eq!(ui.get_selected_count(), 2);
            ui.hide().unwrap();
        }
    });
}

#[test]
fn an_export_that_replaces_nothing_asks_nothing() {
    on_ui_thread(|| {
        let (ui, disk) = two_pages(false);
        // No answer from the app, then an answer of none.
        for count in 1..=2 {
            export(&ui);
            assert!(!asking(&ui));
            wait_until("exported pages", || written(&disk).len() == 2 * count);
            wait_until("export report", || ui.get_status().contains("page-1.png"));
            ui.global::<ExportQuestion>().on_taken(|_, _| 0);
        }
        assert!(written(&disk).iter().all(|(_, replace)| !replace));
        ui.hide().unwrap();
    });
}

#[test]
fn an_export_speaks_the_language_of_the_moment_it_starts() {
    on_ui_thread(|| {
        let (ui, disk) = two_pages(false);
        for (i, rtl) in [false, true].into_iter().enumerate() {
            ui.set_rtl(rtl);
            pump();
            export(&ui);
            wait_until("export", || written(&disk).len() == 2 * (i + 1));
            wait_until("end of the export", || !ui.get_status().contains("…"));
        }
        assert_eq!(*disk.arabic.lock().unwrap(), [false, false, true, true]);
        let _ = ui.hide();
    });
}

#[test]
fn one_question_decides_for_the_whole_export() {
    on_ui_thread(|| {
        for (rtl, keep, replace, cancel, text) in [
            (
                false,
                "Keep both",
                "Replace",
                "Cancel",
                "Images with the same names are already in the folder.",
            ),
            (
                true,
                "الاحتفاظ بالكل",
                "استبدال",
                "إلغاء",
                "توجد في المجلد صور بالأسماء نفسها.",
            ),
        ] {
            let (ui, disk) = two_pages(rtl);
            let asked = Rc::new(RefCell::new(Vec::new()));
            let log = Rc::clone(&asked);
            ui.global::<ExportQuestion>().on_taken(move |pages, ext| {
                let pages: Vec<i32> = pages.iter().collect();
                log.borrow_mut().push((pages, ext.to_string()));
                1
            });

            // Cancel, by button and by key, writes nothing.
            for with_key in [false, true] {
                export(&ui);
                assert!(asking(&ui) && find(ui.window(), text).is_some());
                if with_key {
                    key(ui.window(), Key::Escape);
                } else {
                    click(ui.window(), cancel);
                }
                pump();
                assert!(!asking(&ui));
            }
            assert_eq!(asked.borrow()[0], (vec![0, 1], "png".to_string()));
            assert!(written(&disk).is_empty());

            // Return takes the answer that has the focus, which loses nothing.
            export(&ui);
            assert!(find(ui.window(), keep).is_some());
            key(ui.window(), Key::Return);
            wait_until("kept pages", || written(&disk).len() == 2);
            assert_eq!(written(&disk), [(0, false), (1, false)]);

            export(&ui);
            click(ui.window(), replace);
            wait_until("replaced pages", || written(&disk).len() == 4);
            assert_eq!(written(&disk)[2..], [(0, true), (1, true)]);
            assert_eq!(asked.borrow().len(), 4);
            ui.hide().unwrap();
        }
    });
}

#[test]
fn about_shows_the_version_and_copies_it() {
    on_ui_thread(|| {
        for (rtl, name, copy) in [
            (false, "Version", "Copy version"),
            (true, "الإصدار", "نسخ رقم الإصدار"),
        ] {
            let (ui, _) = window(rtl);
            let version = env!("CARGO_PKG_VERSION");
            let copied = Rc::new(RefCell::new(String::new()));
            let log = Rc::clone(&copied);
            ui.on_copy_text(move |text| *log.borrow_mut() = text.into());
            ui.invoke_run_command("about".into());
            pump();
            assert!(find(ui.window(), &format!("{name} {version}")).is_some());
            click(ui.window(), copy);
            assert_eq!(*copied.borrow(), version);
            ui.hide().unwrap();
        }
    });
}

/// The widest control with this name: a slider rather than the text above it.
fn widest(window: &slint::Window, label: &str) -> (f32, f32, f32) {
    let mut best = (0., 0., 0.);
    ItemRc::new_root(WindowInner::from_pub(window).component()).visit_descendants(|item| {
        let named = item
            .accessible_string_property(AccessibleStringProperty::Label)
            .is_some_and(|l| l == label);
        let area = item.geometry();
        if named && item.is_visible() && area.width() > best.2 {
            let at = item.map_to_native_window(area.origin);
            best = (at.x, at.y + area.height() / 2., area.width());
        }
        ControlFlow::<()>::Continue(())
    });
    best
}

#[test]
fn arabic_starts_from_the_right() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = window(rtl);
            let name = |en, ar| if rtl { ar } else { en };
            let x = |label| find(ui.window(), label).unwrap_or_else(|| panic!("no {label}")).0;
            // True when the first of two controls comes first in the reading direction.
            let before = |a, b| (x(a) < x(b)) != rtl;
            let sidebar = name("Sidebar", "الشريط الجانبي");
            let search = name("Find in document", "بحث في المستند");
            assert!(before(sidebar, search));
            assert!(before(search, name("About Wathaeq", "حول وثائق")));
            assert!(before(
                name("Previous page", "الصفحة السابقة"),
                name("Next page", "الصفحة التالية")
            ));

            ui.set_organize_mode(true);
            pump();
            let undo = name("Undo", "تراجع");
            assert!(before(name("Select pages", "تحديد صفحات"), undo));
            assert!(before(undo, name("Redo", "إعادة")));
            let (left, y, width) = widest(ui.window(), name("Opacity", "درجة العتامة"));
            assert!(width > 100., "{width}");
            // Short rows start at the same edge as the wide ones.
            let (at, _, wide) = widest(ui.window(), name("Apply Watermark", "تطبيق العلامة"));
            let gap = if rtl { left + width - at - wide } else { at - left };
            assert!(gap.abs() < 24., "{gap}");
            tap(ui.window(), (left + 12., y));
            let near_left = ui.get_watermark_opacity();
            tap(ui.window(), (left + width - 12., y));
            let near_right = ui.get_watermark_opacity();
            assert!((near_left - near_right).abs() > 0.9);
            assert_eq!(near_left > near_right, rtl);
            ui.hide().unwrap();
        }
    });
}

#[test]
fn the_first_watermark_follows_the_language() {
    on_ui_thread(|| {
        let (ui, _) = window(true);
        assert_eq!(ui.get_watermark_text(), "سري");
        ui.set_rtl(false);
        assert_eq!(ui.get_watermark_text(), "CONFIDENTIAL");
        assert!(!ui.get_inline_edit_dirty());
        // What the reader wrote stays, and counts as not applied yet.
        ui.set_watermark_text("Draft".into());
        assert!(ui.get_inline_edit_dirty());
        ui.set_rtl(true);
        assert_eq!(ui.get_watermark_text(), "Draft");
        ui.hide().unwrap();
    });
}

/// `retina-{ar,en}-{watermark,export}-{dark,light}.png`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl) in [("ar", true), ("en", false)] {
            let (ui, _) = window(rtl);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            ui.set_organize_mode(true);
            ui.global::<ExportQuestion>().on_taken(|_, _| 1);
            let watermark = ui.get_watermark_text();
            ui.invoke_organize_apply_watermark(watermark, 0.4, 45, false, false);
            let size = LogicalSize::new(1440., 900.);
            let scale_factor = 2.;
            ui.window()
                .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
            ui.window().set_size(size.to_physical(scale_factor));
            ui.window().dispatch_event(WindowEvent::Resized { size });
            for what in ["watermark", "export"] {
                if what == "export" {
                    export(&ui);
                    assert!(asking(&ui));
                }
                for (theme, dark) in [("dark", true), ("light", false)] {
                    ui.set_dark(dark);
                    paper.set_choice(if dark { 1 } else { -1 });
                    // Drawing asks the page worker for pages; draw again until they are in.
                    for _ in 0..15 {
                        ui.window().take_snapshot().unwrap();
                        pump();
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    let shot = ui.window().take_snapshot().unwrap();
                    let png = encode_png(shot.width(), shot.height(), shot.as_bytes()).unwrap();
                    std::fs::write(dir.join(format!("retina-{lang}-{what}-{theme}.png")), png).unwrap();
                }
            }
            let _ = ui.hide();
        }
    });
}
