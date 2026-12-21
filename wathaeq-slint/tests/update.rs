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
    ComponentHandle, LogicalPosition, LogicalSize, SharedString,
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
    window_editable_with_update_backend, window_locked_editable_with_update_backend, KitText,
    Session, UpdatePhase,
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
        Arc::new(Self {
            check_calls: AtomicUsize::new(0),
            handoff_calls: AtomicUsize::new(0),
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
            |_img, _extra| Ok(()),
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
            |_img, _extra| Ok(()),
            cfg,
            false,
            backend.clone(),
        )
        .unwrap();
        ui.set_organize_mode(true);
        ui.show().unwrap();
        ui.window().set_size(LogicalSize::new(1280., 860.));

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
            |_img, _extra| Ok(()),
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
            |_img, _extra| Ok(()),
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
            |_img, _extra| Ok(()),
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
            |_img, _extra| Ok(()),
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
            |_img, _extra| Ok(()),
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
            ui.get_update_message().contains("مجلد تثبيت وثائق"),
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
            |_img, _extra| Ok(()),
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
