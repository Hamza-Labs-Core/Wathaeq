// SPDX-License-Identifier: MPL-2.0
//! Closing a window with unsaved changes: the question, its three answers, and a failed save.
use i_slint_core::{accessibility::AccessibleStringProperty, items::ItemRc, window::WindowInner};
use maktab_kit::update::{StagedUpdate, TransferError, UpdateConfig};
use slint::{
    platform::{Key, PointerEventButton, WindowEvent},
    ComponentHandle, LogicalPosition, LogicalSize, SharedString,
};
use std::{
    cell::{Cell, RefCell},
    ops::ControlFlow,
    panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
    path::PathBuf,
    rc::Rc,
    sync::{atomic::AtomicBool, mpsc, Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use wathaeq_core::{encode_png, Document, Limits};
use wathaeq_slint::{
    update::{parse_release_public_key, UpdateBackend, RELEASE_PUB_HEX},
    window_editable_with_update_backend, CloseAnswer, CloseQuestion, CloseWaits, Numbering,
    Protecting, Session, Signing, Splitting, ViewerWindow,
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
    files: RefCell<Vec<Vec<u8>>>,
    full: Cell<bool>,
}

fn window(rtl: bool) -> (ViewerWindow, Rc<Disk>) {
    let lang = if rtl { "ar" } else { "en" };
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../docs/samples/agreement-{lang}.pdf"));
    let base = std::env::temp_dir().join(format!("wathaeq-close-{}", std::process::id()));
    let config = UpdateConfig::with_dirs(
        "Wathaeq",
        "وثائق",
        "0.1.6",
        "https://example.invalid/release.json",
        parse_release_public_key(RELEASE_PUB_HEX).unwrap(),
        base.join("install"),
        base.join("staging"),
    );
    let disk = Rc::new(Disk::default());
    let sink = Rc::clone(&disk);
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
        move |bytes, _, _| {
            if sink.full.get() {
                return Err("Save failed (StorageFull)".into());
            }
            sink.files.borrow_mut().push(bytes);
            Ok("Saved".into())
        },
        |_, _| Ok(String::new()),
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

/// What the system close button and the title bar's own both end in.
fn close(ui: &ViewerWindow) {
    ui.window().dispatch_event(WindowEvent::CloseRequested);
    pump();
}

/// Everything on the window is made and has taken the keyboard if it wants it.
fn settle(ui: &ViewerWindow) {
    for _ in 0..3 {
        pump();
        let _ = find(ui.window(), "\0");
    }
}

fn asking(ui: &ViewerWindow) -> bool {
    let open = ui.global::<CloseQuestion>().get_open();
    let text = if ui.get_rtl() {
        "أتريد حفظ التغييرات قبل الإغلاق؟"
    } else {
        "Save your changes before closing?"
    };
    assert_eq!(find(ui.window(), text).is_some(), open);
    open
}

/// The question does not take the pointer at first, so that a double-click answers nothing.
fn wait_for_the_pointer() {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(700) {
        pump();
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn gone(ui: &ViewerWindow) {
    wait_until("closed window", || !ui.window().is_visible());
}

#[test]
fn finish_export_is_accessible_and_escape_cancels_the_close() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = window(rtl);
            let question = ui.global::<CloseQuestion>();
            question.set_progress(" 1 / 3".into());
            question.invoke_wait_for(CloseWaits::Files);
            settle(&ui);
            assert!(find(
                ui.window(),
                if rtl {
                    "إكمال وإغلاق"
                } else {
                    "Finish and close"
                }
            )
            .is_some());
            key(ui.window(), Key::Return);
            settle(&ui);
            assert!(question.get_finishing());
            key(ui.window(), Key::Escape);
            settle(&ui);
            assert!(!question.get_finishing() && ui.window().is_visible());
            ui.hide().unwrap();
        }
    });
}

#[test]
fn a_window_without_changes_closes_at_once() {
    on_ui_thread(|| {
        let (ui, disk) = window(false);
        close(&ui);
        assert!(!ui.window().is_visible());

        // Undone and saved changes are no changes either.
        let (ui, saved) = window(false);
        ui.invoke_organize_insert_blank();
        ui.invoke_organize_undo();
        assert!(!ui.get_dirty());
        close(&ui);
        assert!(!ui.window().is_visible());

        let (ui, _) = window(true);
        ui.invoke_organize_insert_blank();
        ui.invoke_organize_save(false, false);
        close(&ui);
        assert!(!ui.window().is_visible());
        assert!(disk.files.borrow().is_empty() && saved.files.borrow().is_empty());
    });
}

/// Asked to close once more, the window does not take that for an answer.
#[test]
fn closing_again_answers_nothing() {
    on_ui_thread(|| {
        let (ui, disk) = window(false);
        ui.invoke_organize_insert_blank();
        for _ in 0..3 {
            close(&ui);
            assert!(asking(&ui) && ui.window().is_visible() && ui.get_dirty());
            wait_for_the_pointer();
        }
        key(ui.window(), Key::Escape);
        pump();
        assert!(!asking(&ui) && ui.window().is_visible() && ui.get_dirty());
        assert!(disk.files.borrow().is_empty());
        ui.hide().unwrap();
    });
}

/// What was typed, ticked or drawn in a panel and not applied is not dropped without a word.
#[test]
fn a_panel_that_was_changed_is_asked_about() {
    on_ui_thread(|| {
        let panels = [
            "", "password", "limits", "numbers", "place", "look", "pages", "sign",
        ];
        for (panel, changes) in panels.into_iter().flat_map(|p| [(p, false), (p, true)]) {
            let (ui, _) = window(false);
            match panel {
                "password" | "limits" => ui.global::<Protecting>().invoke_start(),
                "sign" => ui.global::<Signing>().invoke_start(),
                _ => {}
            }
            pump();
            if changes {
                match panel {
                    "password" => ui.global::<Protecting>().set_password("abc".into()),
                    "limits" => ui.global::<Protecting>().set_copy(false),
                    "numbers" => ui.global::<Numbering>().set_header("Draft".into()),
                    "place" => ui.global::<Numbering>().set_place(2),
                    "look" => ui.global::<Numbering>().set_look(1),
                    "pages" => ui.global::<Splitting>().set_lists("1; 2".into()),
                    "sign" => {
                        let pad = ui.global::<Signing>();
                        for (step, x) in [(0, 10.), (1, 40.), (2, 90.)] {
                            pad.invoke_pen(step, x, 20.);
                        }
                    }
                    _ => {}
                }
            }
            let asks = changes && !panel.is_empty();
            let question = ui.global::<CloseQuestion>();
            // Closing again answers nothing here either.
            for _ in 0..2 {
                close(&ui);
                assert_eq!(ui.window().is_visible(), asks, "{panel}");
                assert_eq!(question.get_open() && question.get_unapplied(), asks);
            }
            if !asks {
                continue;
            }
            question.invoke_answer(CloseAnswer::Cancel);
            pump();
            assert!(ui.window().is_visible() && !question.get_open());
            match panel {
                "password" => assert_eq!(ui.global::<Protecting>().get_password(), "abc"),
                "limits" => assert!(!ui.global::<Protecting>().get_copy()),
                "numbers" => assert_eq!(ui.global::<Numbering>().get_header(), "Draft"),
                "place" => assert_eq!(ui.global::<Numbering>().get_place(), 2),
                "look" => assert_eq!(ui.global::<Numbering>().get_look(), 1),
                "pages" => assert_eq!(ui.global::<Splitting>().get_lists(), "1; 2"),
                _ => assert!(!ui.global::<Signing>().get_strokes().is_empty()),
            }
            close(&ui);
            assert!(question.get_open());
            question.invoke_answer(CloseAnswer::Discard);
            gone(&ui);
        }
    });
}

/// A key answers when it is let go. Held down, it would go on in the field that has the keyboard
/// next, or close the panel with what is typed there.
#[test]
fn a_key_that_is_held_down_answers_the_bar_only_once() {
    on_ui_thread(|| {
        for typed in [true, false] {
            let (ui, _) = window(false);
            let panel = ui.global::<Protecting>();
            if typed {
                // The first field has the keyboard.
                ui.invoke_run_command("password".into());
                settle(&ui);
                for letter in "abc".chars() {
                    key(ui.window(), letter);
                }
                assert_eq!(panel.get_password(), "abc");
            } else {
                ui.set_watermark_text("Draft 7".into());
            }
            let question = ui.global::<CloseQuestion>();
            close(&ui);
            settle(&ui);
            assert!(question.get_open() && question.get_unapplied());
            let down = if typed { Key::Escape } else { Key::Return };
            let text = SharedString::from(down);
            let window = ui.window();
            window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            for _ in 0..3 {
                window.dispatch_event(WindowEvent::KeyPressRepeated { text: text.clone() });
                settle(&ui);
            }
            assert!(question.get_open());
            window.dispatch_event(WindowEvent::KeyReleased { text });
            settle(&ui);
            assert!(!question.get_open() && window.is_visible());
            assert_eq!(panel.get_open(), typed);
            assert_eq!(panel.get_password(), if typed { "abc" } else { "" });
            ui.hide().unwrap();
        }
    });
}

/// Cmd+Q on macOS ends in the `ask-to-quit` callback of the app menu.
#[test]
fn quitting_asks_like_the_close_button() {
    on_ui_thread(|| {
        let (ui, _) = window(false);
        ui.invoke_organize_insert_blank();
        ui.invoke_ask_to_quit();
        wait_until("question", || ui.global::<CloseQuestion>().get_open());
        assert!(ui.window().is_visible());
        ui.invoke_organize_undo();
        ui.invoke_ask_to_quit();
        gone(&ui);
    });
}

/// Saving leaves out a watermark that is typed and not applied, so a bar asks.
#[test]
fn text_that_is_not_applied_is_asked_about() {
    on_ui_thread(|| {
        for (rtl, back, on) in [
            (false, "Go back", "Close anyway"),
            (true, "العودة إلى المستند", "الإغلاق على أي حال"),
        ] {
            let (ui, disk) = window(rtl);
            ui.set_watermark_text("Draft 7".into());
            let question = ui.global::<CloseQuestion>();
            for answer in [back, on] {
                close(&ui);
                assert!(question.get_open() && question.get_unapplied());
                assert!(!question.get_updating() && !ui.get_unsaved_open());
                assert!(ui.window().is_visible());
                pump();
                if answer == on {
                    // The second click of a double-click is no answer.
                    click(ui.window(), answer);
                    pump();
                    assert!(question.get_open() && ui.window().is_visible());
                    wait_for_the_pointer();
                }
                click(ui.window(), answer);
                pump();
                assert!(!question.get_open());
                assert_eq!(ui.get_watermark_text(), "Draft 7");
            }
            gone(&ui);

            // Changed behind the bar: the changes have the question that offers to save.
            let (ui, _) = window(rtl);
            ui.set_watermark_text("Draft 7".into());
            close(&ui);
            ui.invoke_organize_insert_blank();
            wait_for_the_pointer();
            click(ui.window(), on);
            wait_until("question", || ui.get_unsaved_open());
            assert!(ui.window().is_visible());
            key(ui.window(), Key::Escape);
            let _ = ui.hide();
            assert!(disk.files.borrow().is_empty());
        }
    });
}

#[test]
fn save_writes_the_changes_then_closes() {
    on_ui_thread(|| {
        for (rtl, answer) in [(false, "Save"), (true, "حفظ")] {
            let (ui, disk) = window(rtl);
            let pages = ui.get_pages();
            ui.invoke_organize_insert_blank();
            close(&ui);
            assert!(ui.window().is_visible() && asking(&ui));
            // The title bar has a Save of its own, so the answer goes through the keyboard,
            // where the question's Save has the focus.
            assert!(find(ui.window(), answer).is_some());
            // A key that is held down answers nothing.
            for text in [Key::Return, Key::Space].map(SharedString::from) {
                ui.window()
                    .dispatch_event(WindowEvent::KeyPressRepeated { text });
            }
            assert!(asking(&ui) && disk.files.borrow().is_empty());
            // Keep editing is in the middle, in reading order.
            let middle = if rtl {
                "متابعة التحرير"
            } else {
                "Keep editing"
            };
            let last = if rtl {
                "تجاهل التغييرات"
            } else {
                "Discard changes"
            };
            let x = |label| find(ui.window(), label).unwrap().0;
            assert_eq!(x(middle) < x(last), !rtl);
            key(ui.window(), Key::Return);
            gone(&ui);
            let files = disk.files.borrow();
            assert_eq!(files.len(), 1);
            let saved = Document::open(files[0].clone(), Limits::attachment()).unwrap();
            assert_eq!(saved.page_count() as i32, pages + 1);
        }
    });
}

#[test]
fn discard_closes_without_writing() {
    on_ui_thread(|| {
        for (rtl, answer) in [(false, "Discard changes"), (true, "تجاهل التغييرات")] {
            let (ui, disk) = window(rtl);
            ui.invoke_organize_insert_blank();
            close(&ui);
            assert!(asking(&ui));
            // The second click of a double-click.
            click(ui.window(), answer);
            pump();
            assert!(asking(&ui) && ui.window().is_visible());
            wait_for_the_pointer();
            click(ui.window(), answer);
            gone(&ui);
            assert!(disk.files.borrow().is_empty());
        }
    });
}

#[test]
fn keep_editing_keeps_the_window_and_the_changes() {
    on_ui_thread(|| {
        for (rtl, answer) in [(false, "Keep editing"), (true, "متابعة التحرير")] {
            let (ui, disk) = window(rtl);
            ui.invoke_organize_insert_blank();
            let pages = ui.get_pages();
            for with_key in [false, true] {
                close(&ui);
                assert!(asking(&ui));
                // Asking to close again changes nothing.
                close(&ui);
                assert!(asking(&ui));
                if with_key {
                    key(ui.window(), Key::Escape);
                } else {
                    wait_for_the_pointer();
                    click(ui.window(), answer);
                }
                pump();
                assert!(ui.window().is_visible() && !asking(&ui));
                assert!(ui.get_dirty());
                assert_eq!(ui.get_pages(), pages);
            }
            assert!(disk.files.borrow().is_empty());
            // The keyboard is back in the document: Ctrl+S reaches it.
            let text = SharedString::from(Key::Control);
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            key(ui.window(), "s");
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
            assert_eq!(disk.files.borrow().len(), 1);
            ui.hide().unwrap();
        }
    });
}

/// The window can close while a menu is open, with Alt+F4 or from the taskbar.
#[test]
fn an_open_menu_closes_before_the_question_comes() {
    on_ui_thread(|| {
        let (ui, disk) = window(false);
        let window = ui.window();
        let menus = || WindowInner::from_pub(window).active_popups().iter().count();
        ui.invoke_organize_insert_blank();
        ui.invoke_show_palette();
        pump();
        assert_eq!(menus(), 1);
        close(&ui);
        assert!(asking(&ui));
        assert_eq!(menus(), 0, "the menu is over the question");
        key(window, Key::Escape);
        pump();
        assert!(!asking(&ui) && window.is_visible());
        // The keyboard is back in the document.
        let text = SharedString::from(Key::Control);
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        key(window, "s");
        window.dispatch_event(WindowEvent::KeyReleased { text });
        assert_eq!(disk.files.borrow().len(), 1);
        ui.hide().unwrap();
    });
}

#[test]
fn a_failed_save_keeps_the_window_open() {
    on_ui_thread(|| {
        let (ui, disk) = window(false);
        ui.invoke_organize_insert_blank();
        disk.full.set(true);
        close(&ui);
        key(ui.window(), Key::Return);
        for _ in 0..5 {
            pump();
        }
        assert!(ui.window().is_visible() && !asking(&ui));
        assert!(ui.get_dirty());
        // The reason stays, also when a page finishes drawing meanwhile.
        ui.window().set_size(LogicalSize::new(1300., 850.));
        for _ in 0..20 {
            pump();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(ui.get_error_text(), "Save failed (StorageFull)");
        // Room again: the same way out works.
        disk.full.set(false);
        close(&ui);
        assert!(asking(&ui));
        key(ui.window(), Key::Return);
        gone(&ui);
        assert_eq!(disk.files.borrow().len(), 1);
    });
}

#[test]
fn the_question_goes_away_when_nothing_is_left_to_save() {
    on_ui_thread(|| {
        let (ui, _) = window(false);
        ui.invoke_organize_insert_blank();
        close(&ui);
        assert!(asking(&ui));
        ui.invoke_organize_undo();
        wait_until("closed question", || {
            !ui.global::<CloseQuestion>().get_open()
        });
        assert!(ui.window().is_visible());
        close(&ui);
        assert!(!ui.window().is_visible());
    });
}

#[test]
fn the_language_can_change_while_the_question_is_open() {
    on_ui_thread(|| {
        let (ui, disk) = window(false);
        ui.invoke_organize_insert_blank();
        close(&ui);
        assert!(asking(&ui));
        ui.set_rtl(true);
        pump();
        assert!(asking(&ui));
        // The keyboard is still in the question, and on Keep editing now.
        key(ui.window(), Key::Tab);
        key(ui.window(), Key::Return);
        pump();
        assert!(!asking(&ui) && ui.window().is_visible());
        assert!(ui.get_dirty() && disk.files.borrow().is_empty());
        ui.hide().unwrap();
    });
}

/// `retina-{ar,en}-close{,-files}-{dark,light}.png`, made on CI beside the other pictures.
#[test]
#[ignore = "writes pictures to WATHAEQ_SHOTS"]
fn screenshots() {
    let Some(dir) = std::env::var_os("WATHAEQ_SHOTS").map(PathBuf::from) else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    on_ui_thread(move || {
        for (lang, rtl, files) in [
            ("ar", true, false),
            ("en", false, false),
            ("ar", true, true),
            ("en", false, true),
        ] {
            let (ui, _) = window(rtl);
            let paper = ui.global::<wathaeq_slint::PageView>();
            paper.on_remember(|_| {});
            let kind = if files {
                // As the window asks while files are being written.
                let question = ui.global::<CloseQuestion>();
                question.invoke_wait_for(CloseWaits::Files);
                pump();
                "close-files"
            } else {
                ui.invoke_organize_insert_blank();
                close(&ui);
                assert!(asking(&ui));
                "close"
            };
            let size = LogicalSize::new(1440., 900.);
            let scale_factor = 2.;
            ui.window()
                .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
            ui.window().set_size(size.to_physical(scale_factor));
            ui.window().dispatch_event(WindowEvent::Resized { size });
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
                std::fs::write(dir.join(format!("retina-{lang}-{kind}-{theme}.png")), png).unwrap();
            }
            let _ = ui.hide();
        }
    });
}

#[test]
fn mark_preview_is_non_destructive_in_both_languages_and_themes() {
    on_ui_thread(|| {
        for rtl in [false, true] {
            let (ui, _) = window(rtl);
            ui.set_dark(rtl);
            ui.set_organize_mode(true);
            ui.set_inspector_open(true);
            pump();
            let label = |en, ar| if rtl { ar } else { en };
            assert!(find(ui.window(), label("Picture", "صورة")).is_some());
            click(ui.window(), label("Background", "خلفية"));
            pump();
            assert_eq!(ui.get_mark_kind(), 2);
            assert!(find(ui.window(), label("Preview", "معاينة")).is_some());
            ui.set_mark_color("#FF00".into());
            ui.invoke_try_mark(true);
            assert!(!ui.get_dirty());
            assert!(!ui.get_error_text().is_empty());
            ui.set_mark_color("#CDE9FF".into());
            pump();
            ui.invoke_try_mark(false);
            assert!(ui.get_mark_ready());
            assert!(!ui.get_dirty());
            ui.invoke_try_mark(true);
            assert!(ui.get_dirty());
            assert!(!ui.get_mark_ready());
            let path =
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../docs/samples/agreement-en.pdf");
            ui.invoke_mark_chosen(path.to_str().unwrap().into());
            assert!(ui.get_mark_pdf());
            ui.set_mark_page("٠".into());
            ui.invoke_try_mark(false);
            assert!(!ui.get_mark_ready());
            ui.set_mark_page("١".into());
            pump();
            ui.invoke_try_mark(false);
            assert!(ui.get_mark_ready(), "{}", ui.get_error_text());
            let _ = ui.hide();
        }
    });
}
