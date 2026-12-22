// SPDX-License-Identifier: MPL-2.0
//! End-to-end UI and controller integration tests for the hardened signed in-app
//! self-updater in `ViewerWindow` (injected directly into the SINGLE production
//! binding path — never binding a second updater).

use i_slint_core::{
    accessibility::AccessibleStringProperty,
    input::{InternalKeyEvent, KeyEventType},
    items::ItemRc,
    window::WindowInner,
};
use maktab_kit::update::{
    AuthenticodePolicy, Lang, ReleaseAsset, StagedUpdate, TransferCause, TransferError,
    UpdateConfig, UpdateError,
};
use pdf_writer::{Pdf, Rect as WriterRect, Ref};
use slint::{
    platform::{Key, PointerEventButton, WindowEvent},
    ComponentHandle, LogicalPosition, LogicalSize, Model, SharedString,
};
use std::{
    ops::ControlFlow,
    panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use wathaeq_core::Limits;
use wathaeq_slint::{
    new_window_with_update_backend,
    update::{
        is_path_inside_dir, parse_release_public_key, safe_default_output_dir,
        validate_output_path_outside_install_dir, UpdateBackend, RELEASE_PUB_HEX,
    },
    window_editable_with_update_backend, window_editable_with_update_backend_and_spawner,
    window_locked_editable_with_update_backend, KitText, Session, UpdatePhase,
};

type UiJob = Box<dyn FnOnce() + Send>;

/// Runs each test on a single dedicated Slint UI thread where
/// `init_integration_test_with_system_time()` is initialized once.
fn run_on_ui_thread(f: impl FnOnce() + Send + 'static) {
    static UI_TX: OnceLock<mpsc::Sender<UiJob>> = OnceLock::new();
    let tx = UI_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<UiJob>();
        std::thread::Builder::new()
            .name("wathaeq-update-test-ui".into())
            .spawn(move || {
                i_slint_backend_testing::init_integration_test_with_system_time();
                while let Ok(job) = rx.recv() {
                    job();
                }
            })
            .expect("failed to spawn Slint test UI thread");
        tx
    });
    let (done_tx, done_rx) = mpsc::channel();
    tx.send(Box::new(move || {
        let res = catch_unwind(AssertUnwindSafe(f));
        let _ = done_tx.send(res);
    }))
    .expect("Slint test UI thread exited unexpectedly");
    if let Err(payload) = done_rx.recv().expect("Slint test UI thread panicked") {
        resume_unwind(payload);
    }
}

fn pump() {
    let _ = slint::quit_event_loop();
    let _ = slint::run_event_loop();
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) {
    let started = Instant::now();
    while !pred() {
        assert!(
            started.elapsed() < timeout,
            "timed out after {timeout:?} waiting for UI/update state"
        );
        pump();
        std::thread::sleep(Duration::from_millis(5));
    }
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

fn type_text(window: &slint::Window, text: &str) {
    for c in text.chars() {
        key(window, c);
    }
}

fn send_ime(window: &slint::Window, preedit: &str, commit: &str) {
    let mut event = InternalKeyEvent {
        event_type: if commit.is_empty() {
            KeyEventType::UpdateComposition
        } else {
            KeyEventType::CommitComposition
        },
        preedit_text: preedit.into(),
        ..Default::default()
    };
    event.key_event.text = commit.into();
    window.dispatch_event(WindowEvent::internal(event));
}

fn unique_test_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("wathaeq-update-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_pdf(pages: usize) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let catalog = Ref::new(1);
    let pages_ref = Ref::new(2);
    let kids: Vec<Ref> = (0..pages).map(|i| Ref::new(3 + i as i32)).collect();
    pdf.catalog(catalog).pages(pages_ref);
    pdf.pages(pages_ref)
        .kids(kids.iter().copied())
        .count(pages as i32);
    for kid in kids {
        let mut page = pdf.page(kid);
        page.media_box(WriterRect::new(0.0, 0.0, 400.0, 500.0));
        page.parent(pages_ref);
    }
    pdf.finish()
}

fn sample_session(pages: usize) -> Session {
    Session::open_with_limits(
        sample_pdf(pages),
        Limits::standalone(),
        "Contract.pdf".to_string(),
    )
    .expect("open sample pdf session")
}

fn test_config(base_dir: &Path) -> UpdateConfig {
    let key = parse_release_public_key(RELEASE_PUB_HEX).unwrap();
    let mut cfg = UpdateConfig::with_dirs(
        "Wathaeq",
        "وثائق",
        "0.1.6",
        "https://github.com/Hamza-Labs-Core/Wathaeq/releases/latest/download/release.json",
        key,
        base_dir.join("install"),
        base_dir.join("staging"),
    );
    cfg.authenticode_policy = AuthenticodePolicy::RequireValid;
    cfg
}

fn sample_staged(version: &str) -> StagedUpdate {
    StagedUpdate {
        version: version.to_owned(),
        target: "windows-x64".to_owned(),
        path: PathBuf::from("WathaeqSetup-test.exe"),
        asset: ReleaseAsset {
            size: 1024,
            sha256: "0".repeat(64),
            url: None,
            filename: None,
        },
    }
}

type CheckFn = Box<
    dyn FnMut(
            &UpdateConfig,
            &AtomicBool,
            &AtomicBool,
        ) -> Result<Option<StagedUpdate>, TransferError>
        + Send,
>;
type HandoffFn = Box<
    dyn FnMut(&UpdateConfig, &StagedUpdate, Lang, Option<&Path>) -> Result<(), UpdateError> + Send,
>;

struct ScriptedBackend {
    check_calls: AtomicUsize,
    handoff_calls: AtomicUsize,
    in_place: bool,
    check_fn: Mutex<CheckFn>,
    handoff_fn: Mutex<HandoffFn>,
}

impl ScriptedBackend {
    fn new(
        check_fn: impl FnMut(
                &UpdateConfig,
                &AtomicBool,
                &AtomicBool,
            ) -> Result<Option<StagedUpdate>, TransferError>
            + Send
            + 'static,
        handoff_fn: impl FnMut(&UpdateConfig, &StagedUpdate, Lang, Option<&Path>) -> Result<(), UpdateError>
            + Send
            + 'static,
    ) -> Arc<Self> {
        Self::with_mode(false, check_fn, handoff_fn)
    }

    fn new_in_place(
        check_fn: impl FnMut(
                &UpdateConfig,
                &AtomicBool,
                &AtomicBool,
            ) -> Result<Option<StagedUpdate>, TransferError>
            + Send
            + 'static,
        handoff_fn: impl FnMut(&UpdateConfig, &StagedUpdate, Lang, Option<&Path>) -> Result<(), UpdateError>
            + Send
            + 'static,
    ) -> Arc<Self> {
        Self::with_mode(true, check_fn, handoff_fn)
    }

    fn with_mode(
        in_place: bool,
        check_fn: impl FnMut(
                &UpdateConfig,
                &AtomicBool,
                &AtomicBool,
            ) -> Result<Option<StagedUpdate>, TransferError>
            + Send
            + 'static,
        handoff_fn: impl FnMut(&UpdateConfig, &StagedUpdate, Lang, Option<&Path>) -> Result<(), UpdateError>
            + Send
            + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            check_calls: AtomicUsize::new(0),
            handoff_calls: AtomicUsize::new(0),
            in_place,
            check_fn: Mutex::new(Box::new(check_fn)),
            handoff_fn: Mutex::new(Box::new(handoff_fn)),
        })
    }
}

impl UpdateBackend for ScriptedBackend {
    fn check_and_stage(
        &self,
        config: &UpdateConfig,
        asked: &AtomicBool,
        cancelled: &AtomicBool,
    ) -> Result<Option<StagedUpdate>, TransferError> {
        self.check_calls.fetch_add(1, Ordering::SeqCst);
        let mut f = self.check_fn.lock().unwrap();
        f(config, asked, cancelled)
    }

    fn handoff(
        &self,
        config: &UpdateConfig,
        staged: &StagedUpdate,
        lang: Lang,
        relaunch_document: Option<&Path>,
    ) -> Result<(), UpdateError> {
        self.handoff_calls.fetch_add(1, Ordering::SeqCst);
        let mut f = self.handoff_fn.lock().unwrap();
        f(config, staged, lang, relaunch_document)
    }

    fn handoff_replaces_in_place(&self) -> bool {
        self.in_place
    }
}

#[test]
fn palette_and_about_dialog_reach_manual_check_in_all_modes_and_languages() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("palette-about");
        let cfg = test_config(&dir);

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(None),
            move |_cfg, _staged, _lang, _doc| Ok(()),
        );

        let ui = window_editable_with_update_backend(
            sample_session(2),
            false,
            Some(dir.join("Contract.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1200., 840.));

        assert_eq!(ui.get_update_phase(), UpdatePhase::Idle);

        // 1. Command palette in EN Reader mode and AR Organize mode.
        for (rtl, organize, expected_calls) in [(false, false, 1), (true, true, 2)] {
            ui.set_rtl(rtl);
            ui.set_organize_mode(organize);
            pump();
            let t = ui.global::<KitText>();
            click(ui.window(), &t.get_command_field_label());
            type_text(ui.window(), &t.get_check_for_updates());
            // Row 0 is in-document search, row 1 is "Check for updates".
            key(ui.window(), Key::DownArrow);
            key(ui.window(), Key::Return);
            wait_until(Duration::from_secs(5), || {
                backend.check_calls.load(Ordering::SeqCst) == expected_calls
                    && ui.get_update_phase() == UpdatePhase::Latest
            });
            let expected_msg = if rtl {
                "لديك أحدث إصدار."
            } else {
                "You have the latest version."
            };
            assert_eq!(ui.get_update_message().as_str(), expected_msg);
        }

        // 2. Even with custom-chrome off (no TitleBar/palette), About dialog exposes Check for updates.
        ui.set_rtl(false);
        ui.set_organize_mode(false);
        ui.set_custom_chrome(false);
        ui.invoke_dismiss_update();
        pump();
        assert_eq!(ui.get_update_phase(), UpdatePhase::Idle);

        click(ui.window(), "About Wathaeq");
        pump();
        let t = ui.global::<KitText>();
        click(ui.window(), &t.get_check_for_updates());
        wait_until(Duration::from_secs(5), || {
            backend.check_calls.load(Ordering::SeqCst) == 3
                && ui.get_update_phase() == UpdatePhase::Latest
        });

        let _ = ui.hide();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn delayed_handoff_blocks_close_requested_freezes_edits_and_ime_and_rejects_overlap() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("delayed-handoff");
        let cfg = test_config(&dir);
        let log_file = cfg.log_file.clone().unwrap();

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<Result<(), UpdateError>>();
        let release_rx = Mutex::new(release_rx);
        let entered_tx = Mutex::new(Some(entered_tx));
        let saves = Arc::new(AtomicUsize::new(0));
        let saves_c = saves.clone();

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                release_rx.lock().unwrap().recv().unwrap()
            },
        );

        let ui = window_editable_with_update_backend(
            sample_session(2),
            false,
            Some(dir.join("Contract.pdf")),
            move |_bytes, _compact, _extra| {
                saves_c.fetch_add(1, Ordering::SeqCst);
                Ok("Saved".into())
            },
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.set_organize_mode(true);
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1280., 1600.));

        // 1. Check for updates -> Available.
        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });
        assert_eq!(backend.check_calls.load(Ordering::SeqCst), 1);

        // 2. Click "Update now" on clean document -> Closing + frozen.
        let t = ui.global::<KitText>();
        click(ui.window(), &t.get_update_now());
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("handoff worker should start");
        assert_eq!(ui.get_update_phase(), UpdatePhase::Closing);
        assert!(ui.get_update_busy());
        assert!(ui.get_update_installing());
        assert!(!ui.get_viewer_has_focus());

        // 3. Real WindowEvent::CloseRequested during delayed handoff MUST return KeepWindowShown!
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        pump();
        assert!(
            ui.window().is_visible(),
            "real CloseRequested during update handoff MUST keep window shown"
        );

        // 4. Attempt organizer edits, keyboard shortcuts, IME composition, save, and overlapping checks.
        let wm_before = ui.get_watermark_text().to_string();
        ui.invoke_focus_viewer();
        assert!(
            !ui.get_viewer_has_focus(),
            "focus-viewer must not restore editing focus while installing"
        );
        type_text(ui.window(), "BLOCKED");
        send_ime(ui.window(), "وث", "");
        send_ime(ui.window(), "", "وثائق");
        ui.invoke_organize_rotate(90);
        ui.invoke_organize_insert_blank();
        ui.invoke_organize_delete_page(0);
        ui.invoke_organize_apply_watermark("STALE".into(), 0.5, 45, false, false);
        ui.invoke_organize_apply_bates("B-".into(), 1);
        ui.invoke_organize_save(false, false);
        ui.invoke_run_command("insert-blank".into());
        ui.invoke_run_command("save".into());

        // Overlapping manual check, retry, dismiss, duplicate install must ALL be rejected!
        ui.invoke_run_command("check-updates".into());
        ui.invoke_check_updates();
        ui.invoke_retry_update();
        ui.invoke_dismiss_update();
        ui.invoke_install_update();
        pump();

        assert_eq!(ui.get_pages(), 2, "page count must remain unchanged");
        assert!(!ui.get_dirty(), "document must stay clean during freeze");
        assert_eq!(ui.get_watermark_text().as_str(), wm_before);
        assert_eq!(saves.load(Ordering::SeqCst), 0);
        assert_eq!(backend.check_calls.load(Ordering::SeqCst), 1);
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 1);
        assert_eq!(ui.get_update_phase(), UpdatePhase::Closing);

        // 5. Release handoff with Ok(()) -> window hides cleanly.
        release_tx.send(Ok(())).unwrap();
        wait_until(Duration::from_secs(5), || !ui.window().is_visible());

        // Diagnostic log file inside staging_dir/update.log captured the full lifecycle.
        let log_text = std::fs::read_to_string(&log_file).unwrap_or_default();
        assert!(log_text.contains("handoff_started"), "log: {log_text}");
        assert!(
            log_text.contains("close_blocked_installing"),
            "log: {log_text}"
        );
        assert!(
            log_text.contains("manual_check_rejected"),
            "log: {log_text}"
        );
        assert!(
            log_text.contains("dismiss_rejected_installing"),
            "log: {log_text}"
        );
        assert!(log_text.contains("handoff_succeeded"), "log: {log_text}");

        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn handoff_failure_unfreezes_and_restores_editing() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("handoff-failure");
        let cfg = test_config(&dir);

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<Result<(), UpdateError>>();
        let release_rx = Mutex::new(release_rx);
        let entered_tx = Mutex::new(Some(entered_tx));

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                release_rx.lock().unwrap().recv().unwrap()
            },
        );

        let ui = window_editable_with_update_backend(
            sample_session(2),
            false,
            Some(dir.join("Contract.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.set_organize_mode(true);
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1200., 820.));

        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        ui.invoke_install_update();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(ui.get_update_installing());

        // Handoff fails -> unfreezes viewer, stays visible, surfaces RelaunchFailed.
        release_tx
            .send(Err(UpdateError::LaunchFailed("spawn failed".into())))
            .unwrap();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::RelaunchFailed
        });
        assert!(!ui.get_update_installing());
        assert!(!ui.get_update_busy());
        assert!(ui.window().is_visible());

        // Editing works again immediately after unfreeze!
        ui.invoke_organize_insert_blank();
        assert_eq!(ui.get_pages(), 3);
        assert!(ui.get_dirty());

        let _ = ui.hide();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn pre_exit_dirty_revalidation_aborts_exit_and_unfreezes() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("revalidation-abort");
        let cfg = test_config(&dir);

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<Result<(), UpdateError>>();
        let release_rx = Mutex::new(release_rx);
        let entered_tx = Mutex::new(Some(entered_tx));

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                release_rx.lock().unwrap().recv().unwrap()
            },
        );

        let ui = window_editable_with_update_backend(
            sample_session(2),
            false,
            Some(dir.join("Contract.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1200., 820.));

        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        ui.invoke_install_update();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(ui.get_update_installing());

        // Simulate unexpected dirty mutation right before handoff completes.
        ui.set_dirty(true);
        release_tx.send(Ok(())).unwrap();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Blocked
        });
        assert!(
            ui.window().is_visible(),
            "window must NOT close when pre-exit revalidation sees unsaved edits"
        );
        assert!(!ui.get_update_installing());
        assert!(!ui.get_update_busy());

        let _ = ui.hide();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn dirty_blocked_then_save_then_palette_check_stays_available_without_auto_install() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("dirty-save-check");
        let cfg = test_config(&dir);
        let saved_pdf = dir.join("Contract-edited.pdf");
        let saved_pdf_c = saved_pdf.clone();

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| Ok(()),
        );

        let ui = window_editable_with_update_backend(
            sample_session(2),
            false,
            Some(dir.join("Contract.pdf")),
            move |bytes, _compact, _extra| {
                std::fs::write(&saved_pdf_c, bytes).map_err(|e| e.to_string())?;
                Ok("Saved".into())
            },
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.set_organize_mode(true);
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1200., 820.));

        // 1. Stage available update.
        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        // 2. Make an unsaved edit -> Update now must block safely.
        ui.invoke_organize_rotate(90);
        assert!(ui.get_dirty());
        let t = ui.global::<KitText>();
        click(ui.window(), &t.get_update_now());
        assert_eq!(ui.get_update_phase(), UpdatePhase::Blocked);
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);

        // 3. Save the edited PDF cleanly.
        ui.invoke_organize_save(false, false);
        assert!(!ui.get_dirty());
        assert!(saved_pdf.is_file());

        // 4. Palette "Check for updates" MUST restore Available and NEVER auto-install!
        click(ui.window(), &t.get_command_field_label());
        type_text(ui.window(), &t.get_check_for_updates());
        key(ui.window(), Key::DownArrow);
        key(ui.window(), Key::Return);
        pump();

        assert_eq!(ui.get_update_phase(), UpdatePhase::Available);
        assert_eq!(ui.get_update_version().as_str(), "0.2.0");
        assert_eq!(
            backend.handoff_calls.load(Ordering::SeqCst),
            0,
            "palette Check for updates must NOT auto-install"
        );
        assert!(ui.window().is_visible());

        // 5. Explicit "Update now" click now proceeds cleanly.
        click(ui.window(), &t.get_update_now());
        wait_until(Duration::from_secs(5), || !ui.window().is_visible());
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn password_dialog_open_blocks_update_handoff_until_unlocked() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("password-dialog");
        let cfg = test_config(&dir);

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| Ok(()),
        );

        let ui = window_locked_editable_with_update_backend(
            sample_pdf(1),
            Limits::standalone(),
            "Locked.pdf".to_string(),
            false,
            Some(dir.join("Locked.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1200., 820.));
        assert!(ui.get_password_required());

        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        // Password dialog is open -> handoff must block cleanly.
        ui.invoke_install_update();
        assert_eq!(ui.get_update_phase(), UpdatePhase::Blocked);
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);
        assert!(ui.window().is_visible());

        let _ = ui.hide();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn queued_completion_before_dismiss_is_rejected_and_active_check_cancels_cleanly() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("queued-dismiss");
        let cfg = test_config(&dir);
        let log_file = cfg.log_file.clone().unwrap();

        let (finished_tx, finished_rx) = mpsc::channel::<()>();
        let finished_tx = Mutex::new(Some(finished_tx));
        let entered = Arc::new(AtomicUsize::new(0));
        let cancelled_seen = Arc::new(AtomicUsize::new(0));
        let entered_c = entered.clone();
        let cancelled_c = cancelled_seen.clone();

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, cancelled| {
                let call = entered_c.fetch_add(1, Ordering::SeqCst) + 1;
                if call == 1 {
                    // First call finishes immediately and queues its completion on the event loop
                    // BEFORE the UI thread runs dismiss-update!
                    if let Some(tx) = finished_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    Ok(Some(sample_staged("0.2.0")))
                } else {
                    // Second call blocks cooperatively until cancelled.
                    let started = Instant::now();
                    while !cancelled.load(Ordering::SeqCst) {
                        assert!(
                            started.elapsed() < Duration::from_secs(5),
                            "expected cooperative cancellation flag to be set"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    cancelled_c.fetch_add(1, Ordering::SeqCst);
                    Err(TransferError {
                        error: UpdateError::Cancelled,
                        cause: TransferCause::Stalled,
                    })
                }
            },
            move |_cfg, _staged, _lang, _doc| Ok(()),
        );

        let ui = new_window_with_update_backend(cfg, false, None, backend.clone()).unwrap();
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1120., 800.));

        // 1. Start manual check; wait for worker to finish & queue event-loop completion WITHOUT pumping!
        ui.invoke_check_updates();
        assert_eq!(ui.get_update_phase(), UpdatePhase::Checking);
        finished_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first worker should return before dismiss");
        // Give the worker a moment to enqueue `upgrade_in_event_loop`.
        std::thread::sleep(Duration::from_millis(25));

        // Dismiss BEFORE pumping the queued completion: bumps check_generation & cancels!
        ui.invoke_dismiss_update();
        assert_eq!(ui.get_update_phase(), UpdatePhase::Idle);

        // Wait deterministically for the queued completion to run on the event loop and be
        // rejected as stale (never resurrecting Available).
        wait_until(Duration::from_secs(5), || {
            std::fs::read_to_string(&log_file)
                .unwrap_or_default()
                .contains("check_stale_discarded")
        });
        assert_eq!(
            ui.get_update_phase(),
            UpdatePhase::Idle,
            "completion queued before dismiss must NOT resurrect Available banner"
        );
        assert!(ui.get_update_message().is_empty());

        // 2. Start a second check and cancel via the user-reachable Cancel button on the banner.
        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            entered.load(Ordering::SeqCst) == 2 && ui.get_update_phase() == UpdatePhase::Checking
        });
        click(ui.window(), "Cancel update check");
        wait_until(Duration::from_secs(5), || {
            cancelled_seen.load(Ordering::SeqCst) == 1 && ui.get_update_phase() == UpdatePhase::Idle
        });
        assert!(!ui.get_update_busy());
        assert!(ui.get_update_message().is_empty());

        let _ = ui.hide();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn install_dir_guard_blocks_update_handoff_and_save_export_inside_install_dir() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("install-dir-guard");
        let cfg = test_config(&dir);
        let install_dir = cfg.install_dir.clone();
        std::fs::create_dir_all(&install_dir).unwrap();

        let pdf_in_install = install_dir.join("UserDoc.pdf");
        std::fs::write(&pdf_in_install, sample_pdf(1)).unwrap();

        // 1. Default save/export dir for a PDF inside install_dir MUST redirect outside install_dir,
        //    and explicit validation MUST reject writing inside install_dir.
        let safe_dir = safe_default_output_dir(&pdf_in_install, Some(&install_dir));
        assert!(!is_path_inside_dir(&safe_dir, &install_dir));
        assert!(validate_output_path_outside_install_dir(
            &install_dir.join("UserDoc-edited.pdf"),
            &install_dir,
            false
        )
        .is_err());

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| Ok(()),
        );

        // 2. Open a PDF located inside the managed install_dir -> handoff MUST block!
        let ui = window_editable_with_update_backend(
            sample_session(1),
            false,
            Some(pdf_in_install),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1120., 800.));

        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        let t = ui.global::<KitText>();
        click(ui.window(), &t.get_update_now());
        assert_eq!(ui.get_update_phase(), UpdatePhase::Blocked);
        assert!(
            ui.get_update_message().contains("installation folder"),
            "got: {}",
            ui.get_update_message()
        );
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);
        assert!(ui.window().is_visible());

        // Switching language to Arabic re-localizes the install-dir block notice cleanly.
        ui.set_rtl(true);
        pump();
        assert!(
            ui.get_update_message().contains("مجلد تثبيت «وثائق»"),
            "got: {}",
            ui.get_update_message()
        );

        let _ = ui.hide();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn keyboard_banner_shortcuts_pumped_before_modifier_release_focus_and_restore_cleanly() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("keyboard-modifiers");
        let cfg = test_config(&dir);

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| Ok(()),
        );

        let ui = window_editable_with_update_backend(
            sample_session(2),
            false,
            Some(dir.join("Contract.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1200., 820.));
        ui.invoke_focus_viewer();

        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        // 1. Alt+U pressed AND event loop pumped BEFORE Alt is released (verifying zero synthetic Tab timer race!).
        assert!(ui.get_viewer_has_focus());
        let alt: SharedString = Key::Alt.into();
        let u_key: SharedString = "u".into();
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: alt.clone() });
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: u_key.clone(),
        });
        // Pump while Alt is STILL held!
        pump();
        std::thread::sleep(Duration::from_millis(15));
        pump();
        assert!(
            ui.get_update_banner_has_focus(),
            "Alt+U must focus banner synchronously even when pumped before modifier release"
        );
        assert!(!ui.get_viewer_has_focus());
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: u_key });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: alt });
        pump();
        assert!(ui.get_update_banner_has_focus());

        // 2. Escape restores focus back to the viewer.
        key(ui.window(), Key::Escape);
        assert!(ui.get_viewer_has_focus());
        assert!(!ui.get_update_banner_has_focus());

        // 3. F6 focuses banner -> Tab onto Update now -> Return triggers real install handoff!
        key(ui.window(), Key::F6);
        assert!(ui.get_update_banner_has_focus());
        key(ui.window(), Key::Tab);
        key(ui.window(), Key::Return);
        wait_until(Duration::from_secs(5), || !ui.window().is_visible());
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn unrelated_nested_pdf_in_install_dir_blocks_handoff_and_revalidation() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("nested-pdf-install-dir");
        let cfg = test_config(&dir);
        let install_dir = cfg.install_dir.clone();
        let nested_dir = install_dir.join("archive").join("nested");
        std::fs::create_dir_all(&nested_dir).unwrap();

        let external_pdf = dir.join("ExternalContract.pdf");
        std::fs::write(&external_pdf, sample_pdf(1)).unwrap();
        let unrelated_nested_pdf = nested_dir.join("TaxReturn.PDF");
        std::fs::write(&unrelated_nested_pdf, sample_pdf(1)).unwrap();

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<Result<(), UpdateError>>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(release_rx);

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                release_rx.lock().unwrap().recv().unwrap()
            },
        );

        let ui = window_editable_with_update_backend(
            sample_session(1),
            false,
            Some(external_pdf),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1120., 800.));

        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        // 1. External doc is open, but unrelated nested PDF exists in install_dir -> MUST block!
        let t = ui.global::<KitText>();
        click(ui.window(), &t.get_update_now());
        assert_eq!(ui.get_update_phase(), UpdatePhase::Blocked);
        assert!(ui.get_update_message().contains("installation folder"));
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);

        // 2. Remove nested PDF -> handoff now starts; add a new PDF inside install_dir during
        //    handoff -> pre-exit revalidation MUST abort exit and unfreeze!
        std::fs::remove_file(&unrelated_nested_pdf).unwrap();
        ui.invoke_retry_update();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("handoff should start once install_dir has no PDFs");
        assert!(ui.get_update_installing());

        let late_pdf = install_dir.join("late").join("dropped.pdf");
        std::fs::create_dir_all(late_pdf.parent().unwrap()).unwrap();
        std::fs::write(&late_pdf, sample_pdf(1)).unwrap();
        release_tx.send(Ok(())).unwrap();

        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Blocked
        });
        assert!(ui.window().is_visible());
        assert!(!ui.get_update_installing());
        assert!(ui.get_update_message().contains("installation folder"));

        let _ = ui.hide();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn delayed_and_overlapping_exports_protect_handoff_until_all_finish() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("overlapping-exports");
        let cfg = test_config(&dir);

        let (exp1_entered_tx, exp1_entered_rx) = mpsc::channel::<()>();
        let (exp1_release_tx, exp1_release_rx) = mpsc::channel::<()>();
        let (exp1_done_tx, exp1_done_rx) = mpsc::channel::<()>();
        let (exp2_entered_tx, exp2_entered_rx) = mpsc::channel::<()>();
        let (exp2_release_tx, exp2_release_rx) = mpsc::channel::<()>();
        let exp1_entered_tx = Mutex::new(Some(exp1_entered_tx));
        let exp1_release_rx = Mutex::new(exp1_release_rx);
        let exp1_done_tx = Mutex::new(Some(exp1_done_tx));
        let exp2_entered_tx = Mutex::new(Some(exp2_entered_tx));
        let exp2_release_rx = Mutex::new(exp2_release_rx);
        let export_invocations = Arc::new(AtomicUsize::new(0));
        let export_invocations_c = export_invocations.clone();

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| Ok(()),
        );

        let ui = window_editable_with_update_backend(
            sample_session(1),
            false,
            Some(dir.join("Contract.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            move |_img, _extra| {
                let n = export_invocations_c.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    if let Some(tx) = exp1_entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = exp1_release_rx.lock().unwrap().recv();
                    if let Some(tx) = exp1_done_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                } else if n == 2 {
                    if let Some(tx) = exp2_entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = exp2_release_rx.lock().unwrap().recv();
                }
                Ok(String::new())
            },
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1120., 800.));

        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        // 1. Delayed export #1 blocks handoff cleanly.
        ui.invoke_organize_export_images(0, 72, false, false);
        exp1_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("export #1 should enter sink");
        ui.invoke_install_update();
        assert_eq!(ui.get_update_phase(), UpdatePhase::Blocked);
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);

        // 2. Start overlapping export #2 while export #1 is still in sink; release export #1 so
        //    its ExportFlightGuard drops while export #2 holds the single shared AtomicUsize > 0!
        ui.invoke_organize_export_images(0, 72, false, false);
        exp1_release_tx.send(()).unwrap();
        exp1_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("export #1 should finish");
        exp2_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("export #2 should enter sink");
        // Give export #1 thread a moment to drop its ExportFlightGuard completely.
        std::thread::sleep(Duration::from_millis(25));

        ui.invoke_retry_update();
        assert_eq!(
            ui.get_update_phase(),
            UpdatePhase::Blocked,
            "export #2 must stay protected after export #1 finishes"
        );
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);

        // 3. Release export #2 and wait until drain_export completes -> handoff now succeeds!
        exp2_release_tx.send(()).unwrap();
        wait_until(Duration::from_secs(5), || {
            ui.get_status().contains("Exported")
        });
        // Give export #2 worker thread a moment to drop its ExportFlightGuard after sending outcome.
        std::thread::sleep(Duration::from_millis(25));
        ui.invoke_retry_update();
        wait_until(Duration::from_secs(5), || !ui.window().is_visible());
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn inline_edit_ime_composition_blocks_handoff_and_organizer_controls_freeze() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("inline-ime-freeze");
        let cfg = test_config(&dir);

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<Result<(), UpdateError>>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(release_rx);

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                release_rx.lock().unwrap().recv().unwrap()
            },
        );

        let ui = window_editable_with_update_backend(
            sample_session(2),
            false,
            Some(dir.join("Contract.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.set_organize_mode(true);
        ui.set_inspector_open(true);
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1280., 1600.));

        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        // 1. Focus the Watermark inline LineEdit and begin active IME preedit composition.
        click(ui.window(), "Watermark text");
        assert!(ui.get_inline_editor_focused());
        send_ime(ui.window(), "وث", "");
        pump();

        // Clicking Update now MUST block WITHOUT stealing focus (which would discard IME preedit)!
        let t = ui.global::<KitText>();
        click(ui.window(), &t.get_update_now());
        assert_eq!(ui.get_update_phase(), UpdatePhase::Blocked);
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);
        assert!(
            ui.get_inline_editor_focused(),
            "blocking handoff must NOT steal focus and drop active IME preedit"
        );

        // 2. Commit IME composition into the inline editor, then move focus back to viewer
        //    WITHOUT applying the watermark edit -> unapplied inline edit MUST still block!
        send_ime(ui.window(), "", "وثائق");
        pump();
        assert!(ui.get_watermark_text().contains("وثائق"));
        assert!(ui.get_inline_edit_dirty());
        ui.invoke_focus_viewer();
        assert!(!ui.get_inline_editor_focused());
        assert!(ui.get_has_unresolved_inline_edits());

        ui.invoke_retry_update();
        assert_eq!(ui.get_update_phase(), UpdatePhase::Blocked);
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);

        // 3. Apply Watermark and Save -> now clean and ready for handoff!
        click(ui.window(), "Apply Watermark");
        assert!(!ui.get_inline_edit_dirty());
        assert!(ui.get_dirty());
        ui.invoke_organize_save(false, false);
        assert!(!ui.get_dirty());
        assert!(!ui.get_has_unresolved_inline_edits());

        // 4. Start delayed handoff -> verify organizer watermark/crop/export controls are frozen!
        ui.invoke_retry_update();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("handoff should start once inline edit is applied and saved");
        assert!(ui.get_update_installing());

        let angle_before = ui.get_watermark_angle();
        let behind_before = ui.get_watermark_behind();
        let tile_before = ui.get_watermark_tile();
        let crop_before = (
            ui.get_crop_left(),
            ui.get_crop_top(),
            ui.get_crop_right(),
            ui.get_crop_bottom(),
        );
        let fmt_before = ui.get_export_format();
        let dpi_before = ui.get_export_dpi();
        let trans_before = ui.get_export_transparent();
        let gray_before = ui.get_export_grayscale();
        let wm_before = ui.get_watermark_text().to_string();

        click(ui.window(), "Watermark angle −45°");
        click(ui.window(), "Watermark angle 0°");
        click(ui.window(), "Behind content");
        click(ui.window(), "Tile across the page");
        click(ui.window(), "Export as JPEG");
        click(ui.window(), "300 dpi");
        click(ui.window(), "Transparent background");
        click(ui.window(), "Grayscale");
        // Attempt dragging inside the visual crop stage while frozen.
        if let Some((cx, cy)) = find(ui.window(), "Apply Visual Crop") {
            let drag_start = LogicalPosition::new(cx, cy - 110.0);
            let drag_end = LogicalPosition::new(cx + 40.0, cy - 80.0);
            ui.window().dispatch_event(WindowEvent::PointerMoved {
                position: drag_start,
            });
            ui.window().dispatch_event(WindowEvent::PointerPressed {
                position: drag_start,
                button: PointerEventButton::Left,
            });
            ui.window()
                .dispatch_event(WindowEvent::PointerMoved { position: drag_end });
            ui.window().dispatch_event(WindowEvent::PointerReleased {
                position: drag_end,
                button: PointerEventButton::Left,
            });
        }
        click(ui.window(), "Watermark text");
        type_text(ui.window(), "FROZEN");
        send_ime(ui.window(), "تجميد", "");
        send_ime(ui.window(), "", "تجميد");
        pump();

        assert_eq!(ui.get_watermark_angle(), angle_before);
        assert_eq!(ui.get_watermark_behind(), behind_before);
        assert_eq!(ui.get_watermark_tile(), tile_before);
        assert_eq!(
            (
                ui.get_crop_left(),
                ui.get_crop_top(),
                ui.get_crop_right(),
                ui.get_crop_bottom(),
            ),
            crop_before
        );
        assert_eq!(ui.get_export_format(), fmt_before);
        assert_eq!(ui.get_export_dpi(), dpi_before);
        assert_eq!(ui.get_export_transparent(), trans_before);
        assert_eq!(ui.get_export_grayscale(), gray_before);
        assert_eq!(ui.get_watermark_text().as_str(), wm_before);

        // 5. Simulate an inline edit turning dirty before exit -> pre-exit revalidation aborts exit!
        ui.set_watermark_text("LATE-UNAPPLIED".into());
        release_tx.send(Ok(())).unwrap();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Blocked
        });
        assert!(ui.window().is_visible());
        assert!(!ui.get_update_installing());

        let _ = ui.hide();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn worker_spawn_failure_recovers_synchronously_without_freezing() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("spawn-failure");
        let cfg = test_config(&dir);
        let log_file = cfg.log_file.clone().unwrap();

        let fail_check = Arc::new(AtomicBool::new(true));
        let fail_handoff = Arc::new(AtomicBool::new(true));
        let fail_check_c = fail_check.clone();
        let fail_handoff_c = fail_handoff.clone();

        let spawner: wathaeq_slint::update::WorkerSpawner = Arc::new(move |name, job| {
            if name == "wathaeq-update-check" && fail_check_c.load(Ordering::SeqCst) {
                return Err(std::io::Error::other(
                    "simulated check thread spawn failure",
                ));
            }
            if name == "wathaeq-update-handoff" && fail_handoff_c.load(Ordering::SeqCst) {
                return Err(std::io::Error::other(
                    "simulated handoff thread spawn failure",
                ));
            }
            std::thread::Builder::new()
                .name(name.to_string())
                .spawn(job)
                .map(|_| ())
        });

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| Ok(()),
        );

        let ui = window_editable_with_update_backend_and_spawner(
            sample_session(2),
            false,
            Some(dir.join("Contract.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
            spawner,
        )
        .unwrap();
        ui.set_organize_mode(true);
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1120., 800.));

        // 1. Check worker spawn failure recovers synchronously to Failed (not stuck in Checking).
        ui.invoke_check_updates();
        assert_eq!(ui.get_update_phase(), UpdatePhase::Failed);
        assert!(!ui.get_update_busy());
        assert!(!ui.get_update_installing());

        // 2. Allow check worker spawn -> stages 0.2.0, then fail handoff worker spawn!
        fail_check.store(false, Ordering::SeqCst);
        ui.invoke_retry_update();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        ui.invoke_install_update();
        assert_eq!(ui.get_update_phase(), UpdatePhase::RelaunchFailed);
        assert!(
            !ui.get_update_installing(),
            "handoff spawn failure must immediately unfreeze update-installing"
        );
        assert!(!ui.get_update_busy());
        assert!(ui.window().is_visible());

        // Editing works immediately after synchronous unfreeze!
        ui.invoke_organize_insert_blank();
        assert_eq!(ui.get_pages(), 3);

        // CloseRequested is NOT blocked after spawn failure recovery!
        ui.window().dispatch_event(WindowEvent::CloseRequested);
        pump();
        assert!(!ui.window().is_visible());

        let log_text = std::fs::read_to_string(&log_file).unwrap_or_default();
        assert!(log_text.contains("check_spawn_failed"), "log: {log_text}");
        assert!(log_text.contains("handoff_spawn_failed"), "log: {log_text}");

        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn f6_and_alt_u_refuse_banner_focus_transfer_while_inline_editor_or_ime_is_focused() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("f6-alt-u-ime-guard");
        let cfg = test_config(&dir);

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| Ok(()),
        );

        let ui = window_editable_with_update_backend(
            sample_session(2),
            false,
            Some(dir.join("Contract.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.set_organize_mode(true);
        ui.set_inspector_open(true);
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1280., 1600.));

        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        // 1. Focus the Watermark inline LineEdit and begin active IME preedit composition.
        click(ui.window(), "Watermark text");
        assert!(ui.get_inline_editor_focused());
        send_ime(ui.window(), "وث", "");
        pump();

        // F6 MUST NOT steal focus from the inline editor / discard IME preedit!
        key(ui.window(), Key::F6);
        pump();
        assert!(
            ui.get_inline_editor_focused(),
            "F6 must not steal focus from an active inline editor"
        );
        assert!(
            !ui.get_update_banner_has_focus(),
            "F6 must not focus update banner while inline editor is focused"
        );

        // Alt+U MUST NOT steal focus from the inline editor either!
        let alt: SharedString = Key::Alt.into();
        let u_key: SharedString = "u".into();
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: alt.clone() });
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: u_key.clone(),
        });
        pump();
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: u_key });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: alt });
        pump();
        assert!(
            ui.get_inline_editor_focused(),
            "Alt+U must not steal focus from an active inline editor"
        );
        assert!(!ui.get_update_banner_has_focus());

        // Direct programmatic focus-update-banner() must also refuse while inline editor is focused.
        assert!(!ui.invoke_focus_update_banner());
        assert!(ui.get_inline_editor_focused());

        // Commit IME text and verify it still lands cleanly in the inline editor!
        send_ime(ui.window(), "", "وثائق");
        pump();
        assert!(
            ui.get_watermark_text().contains("وثائق"),
            "IME composition must survive blocked F6/Alt+U shortcuts"
        );

        // 2. Also verify search field focus blocks F6/Alt+U!
        click(ui.window(), "Find in document (Ctrl+F)");
        assert!(ui.get_inline_editor_focused());
        key(ui.window(), Key::F6);
        pump();
        assert!(ui.get_inline_editor_focused());
        assert!(!ui.get_update_banner_has_focus());

        // 3. Once focus explicitly leaves inline editors back to the viewer, F6 works again!
        ui.invoke_focus_viewer();
        pump();
        assert!(!ui.get_inline_editor_focused());
        key(ui.window(), Key::F6);
        pump();
        assert!(ui.get_update_banner_has_focus());

        let _ = ui.hide();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn insert_and_merge_inline_fields_stay_dirty_until_callbacks_succeed() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("insert-merge-dirty-callback");
        let cfg = test_config(&dir);

        let valid_pdf_path = dir.join("extra-doc.pdf");
        std::fs::write(&valid_pdf_path, sample_pdf(2)).unwrap();
        let missing_pdf_path = dir.join("does-not-exist.pdf");

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<Result<(), UpdateError>>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(release_rx);

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                release_rx.lock().unwrap().recv().unwrap()
            },
        );

        let ui = window_editable_with_update_backend(
            sample_session(1),
            false,
            Some(dir.join("Contract.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.set_organize_mode(true);
        ui.set_inspector_open(true);
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1280., 1800.));

        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        // 1. Type a missing file path & page range into insert/merge inline fields -> dirty!
        let bad_path_str = missing_pdf_path.to_string_lossy().to_string();
        ui.set_insert_source_path(bad_path_str.clone().into());
        ui.set_insert_page_range("1".into());
        assert!(ui.get_inline_edit_dirty());
        assert!(ui.get_has_unresolved_inline_edits());

        // Clicking Insert Here fails (missing file) -> MUST keep inline_edit_dirty = true and preserve input!
        click(ui.window(), "Insert Here");
        pump();
        assert!(!ui.get_error_text().is_empty());
        assert_eq!(ui.get_insert_source_path().as_str(), bad_path_str);
        assert_eq!(ui.get_insert_page_range().as_str(), "1");
        assert!(
            ui.get_inline_edit_dirty(),
            "failed Insert Here callback must NOT clear inline_edit_dirty"
        );

        // Clicking Add to the merge queue also fails -> MUST stay dirty and block update handoff!
        click(ui.window(), "Add to the merge queue");
        pump();
        assert!(!ui.get_error_text().is_empty());
        assert!(
            ui.get_inline_edit_dirty(),
            "failed Add to merge queue callback must NOT clear inline_edit_dirty"
        );
        ui.invoke_install_update();
        assert_eq!(ui.get_update_phase(), UpdatePhase::Blocked);
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);

        // 2. Point to a real PDF with invalid page range -> still fails & stays dirty!
        let good_path_str = valid_pdf_path.to_string_lossy().to_string();
        ui.set_insert_source_path(good_path_str.clone().into());
        ui.set_insert_page_range("99".into());
        click(ui.window(), "Insert Here");
        pump();
        assert!(!ui.get_error_text().is_empty());
        assert!(
            ui.get_inline_edit_dirty(),
            "invalid page range must keep inline_edit_dirty = true"
        );

        // 3. Fix range to valid "1" and click Add to merge queue -> succeeds & clears inline_edit_dirty!
        ui.set_insert_page_range("1".into());
        click(ui.window(), "Add to the merge queue");
        pump();
        assert!(ui.get_error_text().is_empty());
        assert!(
            !ui.get_inline_edit_dirty(),
            "successful Add to merge queue must mark insert/merge fields clean"
        );
        assert_eq!(ui.get_merge_sources().row_count(), 1);
        ui.invoke_organize_merge_remove(0);
        pump();

        // 4. Edit range to "2" -> dirty again -> click Insert Here -> succeeds & clears inline_edit_dirty!
        ui.set_insert_page_range("2".into());
        assert!(ui.get_inline_edit_dirty());
        click(ui.window(), "Insert Here");
        pump();
        assert!(ui.get_error_text().is_empty());
        assert!(
            !ui.get_inline_edit_dirty(),
            "successful Insert Here must mark insert/merge fields clean"
        );
        assert!(ui.get_dirty());

        // 5. Save and start delayed handoff -> while update-installing is true, invoking
        //    organize_insert_from_file / organize_merge_add is blocked and leaves new input dirty!
        ui.invoke_organize_save(false, false);
        assert!(!ui.get_dirty());
        ui.invoke_retry_update();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("handoff should start once clean");
        assert!(ui.get_update_installing());

        ui.set_insert_source_path(good_path_str.clone().into());
        ui.set_insert_page_range("1-2".into());
        assert!(ui.get_inline_edit_dirty());
        ui.invoke_organize_insert_from_file(good_path_str.clone().into(), "1-2".into(), 0);
        ui.invoke_organize_merge_add(good_path_str.into(), "1-2".into());
        assert!(
            ui.get_inline_edit_dirty(),
            "callbacks blocked during update-installing must keep inline_edit_dirty = true"
        );

        // Releasing handoff must abort exit cleanly on pre-exit revalidation!
        release_tx.send(Ok(())).unwrap();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Blocked
        });
        assert!(ui.window().is_visible());

        let _ = ui.hide();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn export_images_surfaces_chosen_destination_path_in_ui_status() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("export-status-path");
        let cfg = test_config(&dir);
        let fallback_docs = dir.join("Documents");
        std::fs::create_dir_all(&fallback_docs).unwrap();
        let fallback_docs_c = fallback_docs.clone();

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(None),
            move |_cfg, _staged, _lang, _doc| Ok(()),
        );

        let ui = window_editable_with_update_backend(
            sample_session(2),
            false,
            Some(dir.join("Contract.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            move |img, _extra| {
                let dest = fallback_docs_c.join(format!("inside-page-{:04}-1.png", img.page + 1));
                std::fs::write(&dest, &img.bytes).map_err(|e| e.to_string())?;
                Ok(dest.display().to_string())
            },
            cfg,
            false,
            backend,
        )
        .unwrap();
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1120., 800.));

        // Export 2 pages -> status surfaces chosen destination path AND count!
        ui.invoke_organize_export_images(0, 72, false, false);
        let expected_first = fallback_docs
            .join("inside-page-0001-1.png")
            .display()
            .to_string();
        wait_until(Duration::from_secs(5), || {
            ui.get_status().contains("Exported 2 page images:")
        });
        assert!(
            ui.get_status().contains(&expected_first),
            "UI status must surface actual exported destination path; got: {}",
            ui.get_status()
        );
        assert!(
            ui.get_status().contains("(+1 more)"),
            "multi-page export status should indicate additional pages; got: {}",
            ui.get_status()
        );

        // Select a single page and export in RTL Arabic -> surfaces exact single destination path!
        ui.set_rtl(true);
        ui.invoke_select_range("1".into());
        ui.invoke_organize_export_images(0, 72, false, false);
        wait_until(Duration::from_secs(5), || {
            ui.get_status().contains("صُدّرت صفحة واحدة كصورة:")
        });
        assert!(
            ui.get_status().contains(&expected_first),
            "Arabic UI status must surface actual exported destination path; got: {}",
            ui.get_status()
        );

        let _ = ui.hide();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn install_dir_safety_scanner_blocks_handoff_on_exported_png_and_symlinks() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("install-dir-safety-ui");
        let cfg = test_config(&dir);
        let install_dir = cfg.install_dir.clone();
        std::fs::create_dir_all(install_dir.join("bin")).unwrap();
        std::fs::write(install_dir.join("bin").join("wathaeq.bin"), b"ok").unwrap();

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<Result<(), UpdateError>>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(release_rx);

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                release_rx.lock().unwrap().recv().unwrap()
            },
        );

        let ui = window_editable_with_update_backend(
            sample_session(1),
            false,
            Some(dir.join("Outside.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1120., 800.));

        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        // 1. Exported PNG inside install_dir blocks handoff immediately.
        let exported_png = install_dir.join("bin").join("page-0001.png");
        std::fs::write(&exported_png, b"\x89PNG").unwrap();
        ui.invoke_install_update();
        assert_eq!(ui.get_update_phase(), UpdatePhase::Blocked);
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);
        std::fs::remove_file(&exported_png).unwrap();

        // 2. Nested non-PDF symlink/junction inside install_dir blocks handoff immediately.
        let outside_dir = dir.join("outside-target");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let nested_link = install_dir.join("bin").join("linked-target");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_dir, &nested_link).unwrap();
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let out = std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(&nested_link)
                .arg(&outside_dir)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .expect("invoke cmd mklink /J");
            assert!(out.status.success());
        }
        ui.invoke_retry_update();
        assert_eq!(ui.get_update_phase(), UpdatePhase::Blocked);
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);
        #[cfg(unix)]
        {
            std::fs::remove_file(&nested_link).unwrap();
        }
        #[cfg(windows)]
        {
            std::fs::remove_dir(&nested_link).unwrap();
        }

        // 3. Clean install_dir proceeds, and if a user export lands inside install_dir before
        //    pre-exit revalidation completes, exit is aborted cleanly!
        ui.invoke_retry_update();
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("clean install dir should allow handoff");
        std::fs::write(install_dir.join("late-export.webp"), b"RIFF").unwrap();
        release_tx.send(Ok(())).unwrap();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Blocked
        });
        assert!(ui.window().is_visible());
        assert!(!ui.get_update_installing());

        let _ = ui.hide();
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn in_place_handoff_clears_staged_and_prevents_reinstall_or_relaunch() {
    run_on_ui_thread(|| {
        // 1. In-place replacement succeeds while a file appears inside install_dir during handoff:
        //    MUST skip post-replacement install-dir re-blocking and exit cleanly without retrying.
        let dir1 = unique_test_dir("in-place-skip-post-install-scan");
        let cfg1 = test_config(&dir1);
        let install_dir1 = cfg1.install_dir.clone();
        std::fs::create_dir_all(&install_dir1).unwrap();

        let (entered1_tx, entered1_rx) = mpsc::channel::<()>();
        let (release1_tx, release1_rx) = mpsc::channel::<Result<(), UpdateError>>();
        let entered1_tx = Mutex::new(Some(entered1_tx));
        let release1_rx = Mutex::new(release1_rx);

        let backend1 = ScriptedBackend::new_in_place(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| {
                if let Some(tx) = entered1_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                release1_rx.lock().unwrap().recv().unwrap()
            },
        );

        let ui1 = window_editable_with_update_backend(
            sample_session(1),
            false,
            Some(dir1.join("Outside.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg1,
            false,
            backend1.clone(),
        )
        .unwrap();
        ui1.show().unwrap();
        ui1.window().set_size(LogicalSize::new(1120., 800.));

        ui1.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui1.get_update_phase() == UpdatePhase::Available
        });
        ui1.invoke_install_update();
        entered1_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Simulate post-replacement file inside install_dir -> MUST NOT re-block after replacement!
        std::fs::write(install_dir1.join("late.pdf"), sample_pdf(1)).unwrap();
        release1_tx.send(Ok(())).unwrap();
        wait_until(Duration::from_secs(5), || !ui1.window().is_visible());
        assert_eq!(backend1.handoff_calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir1);

        // 2. In-place replacement succeeds while dirty became true mid-handoff:
        //    MUST unfreeze and keep open WITHOUT a retryable staged update (no second handoff!).
        let dir2 = unique_test_dir("in-place-dirty-no-retry");
        let cfg2 = test_config(&dir2);
        let (entered2_tx, entered2_rx) = mpsc::channel::<()>();
        let (release2_tx, release2_rx) = mpsc::channel::<Result<(), UpdateError>>();
        let entered2_tx = Mutex::new(Some(entered2_tx));
        let release2_rx = Mutex::new(release2_rx);

        let backend2 = ScriptedBackend::new_in_place(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| {
                if let Some(tx) = entered2_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                release2_rx.lock().unwrap().recv().unwrap()
            },
        );

        let ui2 = window_editable_with_update_backend(
            sample_session(1),
            false,
            Some(dir2.join("Outside.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg2,
            false,
            backend2.clone(),
        )
        .unwrap();
        ui2.show().unwrap();
        ui2.window().set_size(LogicalSize::new(1120., 800.));

        ui2.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui2.get_update_phase() == UpdatePhase::Available
        });
        ui2.invoke_install_update();
        entered2_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        ui2.set_dirty(true);
        release2_tx.send(Ok(())).unwrap();
        wait_until(Duration::from_secs(5), || {
            !ui2.get_update_installing() && ui2.get_update_phase() == UpdatePhase::Idle
        });
        assert!(ui2.window().is_visible());
        assert_eq!(backend2.handoff_calls.load(Ordering::SeqCst), 1);

        // Clearing dirty and invoking install/retry MUST NEVER reinstall or relaunch!
        ui2.set_dirty(false);
        ui2.invoke_install_update();
        pump();
        assert_eq!(
            backend2.handoff_calls.load(Ordering::SeqCst),
            1,
            "cleared staged update after in-place handoff must never reinstall"
        );
        let _ = ui2.hide();
        let _ = std::fs::remove_dir_all(&dir2);

        // 3. LaunchFailed on in-place backend clears staged so Retry/Install cannot reinstall.
        let dir3 = unique_test_dir("in-place-launch-failed-no-retry");
        let cfg3 = test_config(&dir3);
        let backend3 = ScriptedBackend::new_in_place(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| Err(UpdateError::LaunchFailed("exec error".into())),
        );

        let ui3 = window_editable_with_update_backend(
            sample_session(1),
            false,
            Some(dir3.join("Outside.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg3,
            false,
            backend3.clone(),
        )
        .unwrap();
        ui3.show().unwrap();
        ui3.window().set_size(LogicalSize::new(1120., 800.));

        ui3.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui3.get_update_phase() == UpdatePhase::Available
        });
        ui3.invoke_install_update();
        wait_until(Duration::from_secs(5), || {
            !ui3.get_update_installing() && ui3.get_update_phase() == UpdatePhase::Latest
        });
        assert!(
            ui3.get_update_message().as_str().contains("reopen"),
            "post-replacement LaunchFailed must show manual-reopen notice: {}",
            ui3.get_update_message()
        );
        assert_eq!(backend3.handoff_calls.load(Ordering::SeqCst), 1);

        // Dismissible notice hides cleanly and Retry/Install cannot reinstall or re-check.
        ui3.invoke_install_update();
        ui3.invoke_retry_update();
        pump();
        assert_eq!(
            backend3.handoff_calls.load(Ordering::SeqCst),
            1,
            "LaunchFailed must clear staged so install cannot reinstall or relaunch"
        );
        ui3.invoke_dismiss_update();
        assert_eq!(ui3.get_update_phase(), UpdatePhase::Idle);
        let _ = ui3.hide();
        let _ = std::fs::remove_dir_all(&dir3);
    });
}

#[test]
fn unrelated_range_selections_do_not_clear_unapplied_typed_range_dirty_state() {
    run_on_ui_thread(|| {
        let dir = unique_test_dir("range-selection-dirty");
        let cfg = test_config(&dir);

        let backend = ScriptedBackend::new(
            move |_cfg, _asked, _cancelled| Ok(Some(sample_staged("0.2.0"))),
            move |_cfg, _staged, _lang, _doc| Ok(()),
        );

        let ui = window_editable_with_update_backend(
            sample_session(4),
            false,
            Some(dir.join("Contract.pdf")),
            |_bytes, _compact, _extra| Ok("Saved".into()),
            |_img, _extra| Ok(String::new()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.set_organize_mode(true);
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1200., 840.));

        ui.invoke_check_updates();
        wait_until(Duration::from_secs(5), || {
            ui.get_update_phase() == UpdatePhase::Available
        });

        // 1. Type an invalid range into the range input and press Enter -> fails and stays dirty.
        click(ui.window(), "Select pages");
        type_text(ui.window(), "999-bad");
        key(ui.window(), Key::Return);
        pump();
        assert_eq!(ui.get_select_range_text().as_str(), "999-bad");
        assert!(!ui.get_error_text().is_empty());
        assert!(ui.get_range_edit_dirty());
        assert!(ui.get_inline_edit_dirty());

        // Move focus back to viewer so only range_edit_dirty keeps inline edits unresolved.
        ui.invoke_focus_viewer();
        pump();
        assert!(!ui.get_inline_editor_focused());
        assert!(ui.get_range_edit_dirty());
        assert!(ui.get_has_unresolved_inline_edits());

        // 2. Trigger Ctrl+A, command palette select-all, and every preset button while "999-bad"
        //    is still visible -> NONE of them may clear range_edit_dirty!
        let ctrl: SharedString = Key::Control.into();
        let a_key: SharedString = "a".into();
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: ctrl.clone() });
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: a_key.clone(),
        });
        pump();
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: a_key });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: ctrl });
        pump();
        assert_eq!(ui.get_selected_count(), 4);
        assert_eq!(ui.get_select_range_text().as_str(), "999-bad");
        assert!(
            ui.get_range_edit_dirty(),
            "Ctrl+A must NOT clear range-edit-dirty while invalid/unapplied typed range is visible"
        );

        for preset_label in [
            "Select all pages (Ctrl+A)",
            "Select even pages",
            "Select odd pages",
            "Select no pages",
        ] {
            click(ui.window(), preset_label);
            pump();
            assert_eq!(ui.get_select_range_text().as_str(), "999-bad");
            assert!(
                ui.get_range_edit_dirty(),
                "preset {preset_label:?} must NOT clear range-edit-dirty for stale typed range"
            );
        }

        ui.invoke_run_command("select-all".into());
        pump();
        assert!(ui.get_range_edit_dirty());

        // Update handoff MUST remain blocked while the unapplied/invalid typed range is present.
        ui.invoke_install_update();
        assert_eq!(ui.get_update_phase(), UpdatePhase::Blocked);
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);

        // 3. Replace with an unapplied valid range "1-2" without submitting -> clicking Even still
        //    keeps range_edit_dirty == true and blocks handoff!
        ui.set_select_range_text("1-2".into());
        pump();
        assert!(ui.get_range_edit_dirty());
        click(ui.window(), "Select even pages");
        pump();
        assert_eq!(ui.get_select_range_text().as_str(), "1-2");
        assert!(ui.get_range_edit_dirty());
        ui.invoke_retry_update();
        assert_eq!(ui.get_update_phase(), UpdatePhase::Blocked);
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 0);

        // 4. Submit the typed range "1-2" via Enter -> clears range_edit_dirty and allows handoff!
        click(ui.window(), "Select pages");
        key(ui.window(), Key::Return);
        pump();
        assert_eq!(ui.get_selected_count(), 2);
        assert!(!ui.get_range_edit_dirty());
        assert!(!ui.get_inline_edit_dirty());

        ui.invoke_focus_viewer();
        pump();
        assert!(!ui.get_has_unresolved_inline_edits());

        ui.invoke_retry_update();
        wait_until(Duration::from_secs(5), || !ui.window().is_visible());
        assert_eq!(backend.handoff_calls.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&dir);
    });
}
