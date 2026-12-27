// SPDX-License-Identifier: MPL-2.0
//! Signed in-app self-update controller for Wathaeq (وثائق), built on `maktab_kit::update`.
//!
//! Connects `ViewerWindow` through a single production binding path to:
//! - Quiet background checks (~5s after startup for installed builds, then `Recheck` schedule)
//! - Manual "Check for updates" from the command palette and About dialog in all window modes
//! - "Update now", which updates every open window and brings its document back. The windows agree
//!   through `maktab_kit::update::peers`: each one asks about its unsaved changes, and nothing
//!   closes until all of them have agreed
//! - Install-directory guards that keep saves and exports out of the managed installation folder

use crate::{
    exports::Exports, tabs::NextTab, CloseAnswer, CloseQuestion, Markup, PageLayout, PageView,
    TabSet, Tabs, Typing, UpdatePhase, ViewerWindow,
};
use maktab_kit::update::{
    decode_hex, default_install_dir, peers::Answer, reopen, verifying_key_from_bytes,
    AuthenticodePolicy, InstallMode, Lang, UpdateConfig, UpdateController, UpdateError, UpdateHost,
    UpdatePhase as Phase, UpdateView,
};
mod scripted;
pub use maktab_kit::update::{path_is_inside_dir, scan_install_dir_safety, InstallDirSafety};
pub use scripted::UpdateBackend;
use slint::{CloseRequestResponse, ComponentHandle};
use std::{
    cell::{Cell, RefCell},
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Committed Ed25519 public verification key for `Hamza-Labs-Core/Wathaeq` releases.
pub const RELEASE_PUB_HEX: &str = include_str!("../../packaging/release.pub");

/// GitHub repository slug hosting signed `release.json` feeds and installers.
pub const GITHUB_REPO: &str = "Hamza-Labs-Core/Wathaeq";

/// English application name matching `.github/workflows/release.yml` and `maktab-setup`.
pub const APP_NAME: &str = "Wathaeq";

/// Arabic application name matching `.github/workflows/release.yml`.
pub const APP_NAME_AR: &str = "وثائق";

/// Packaged Unix executable filename inside `.tar.gz` archives.
pub const UNIX_BINARY_NAME: &str = "wathaeq";

/// Delay after startup before running the first silent background update check.
pub const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(5);

fn log_update_event(log_file: Option<&Path>, level: &str, event: &str, detail: &str) {
    match level {
        "ERROR" => tracing::error!(event, detail, "wathaeq::update"),
        "WARN" => tracing::warn!(event, detail, "wathaeq::update"),
        "DEBUG" => tracing::debug!(event, detail, "wathaeq::update"),
        _ => tracing::info!(event, detail, "wathaeq::update"),
    }
    let Some(path) = log_file else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let clean_detail: String = detail
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(512)
        .collect();
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut file) = opts.open(path) {
        let _ = writeln!(file, "{ts} [{level}] wathaeq.{event}: {clean_detail}");
    }
}

/// Decodes and validates the 64-hex Ed25519 release public key.
pub fn parse_release_public_key(hex: &str) -> Result<[u8; 32], UpdateError> {
    let bytes = decode_hex::<32>(hex.trim())?;
    let _ = verifying_key_from_bytes(&bytes)?;
    Ok(bytes)
}

/// Builds the production [`UpdateConfig`] for Wathaeq with the embedded Ed25519
/// public key, strict Windows Authenticode verification, and `staging_dir/update.log`.
pub fn default_update_config() -> Result<UpdateConfig, UpdateError> {
    build_update_config(env!("CARGO_PKG_VERSION"), RELEASE_PUB_HEX)
}

/// Builds an [`UpdateConfig`] for Wathaeq from an explicit version and hex public key.
pub fn build_update_config(
    current_version: &str,
    release_pub_hex: &str,
) -> Result<UpdateConfig, UpdateError> {
    let verifying_key = parse_release_public_key(release_pub_hex)?;
    let mut config = UpdateConfig::for_github_repo(
        APP_NAME,
        APP_NAME_AR,
        current_version,
        GITHUB_REPO,
        verifying_key,
    )?;
    config.authenticode_policy = AuthenticodePolicy::RequireValid;
    Ok(config)
}

/// Returns the default per-user managed installation directory for Wathaeq, if available.
pub fn default_managed_install_dir() -> Option<PathBuf> {
    default_install_dir(APP_NAME).ok()
}

/// Returns `true` if `path` equals or resides inside `dir` (delegating to
/// [`maktab_kit::update::path_is_inside_dir`], which resolves symlinks, `.` / `..`,
/// parent chains, and Windows case-insensitivity / verbatim prefixes).
pub fn is_path_inside_dir(path: &Path, dir: &Path) -> bool {
    path_is_inside_dir(path, dir)
}

/// Returns whether `exe` resides inside `install_dir`.
pub fn is_installed_executable(exe: &Path, install_dir: &Path) -> bool {
    path_is_inside_dir(exe, install_dir)
}

fn current_exe_is_installed(install_dir: &Path) -> bool {
    std::env::current_exe()
        .ok()
        .is_some_and(|exe| is_installed_executable(&exe, install_dir))
}

/// Returns a safe fallback directory outside `install_dir` for default saves/exports when
/// the source PDF itself lives inside the managed Wathaeq installation directory.
pub fn fallback_user_output_dir(install_dir: &Path) -> PathBuf {
    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            candidates.push(profile.join("Documents"));
            candidates.push(profile.join("Desktop"));
            candidates.push(profile);
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            candidates.push(home.join("Documents"));
            candidates.push(home.join("Desktop"));
            candidates.push(home);
        }
    }
    candidates.push(std::env::temp_dir());

    for dir in candidates {
        if dir.is_dir() && !is_path_inside_dir(&dir, install_dir) {
            return dir;
        }
    }
    std::env::temp_dir()
}

/// Resolves the default directory for saving/exporting outputs next to `base_path`,
/// guaranteeing the chosen directory NEVER defaults inside `install_dir`.
pub fn safe_default_output_dir(base_path: &Path, install_dir: Option<&Path>) -> PathBuf {
    let parent = base_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Some(managed) = install_dir {
        if is_path_inside_dir(parent, managed) {
            return fallback_user_output_dir(managed);
        }
    }
    parent.to_path_buf()
}

/// Rejects saving or exporting a user file inside the managed Wathaeq installation
/// directory, which in-app updates replace atomically.
pub fn validate_output_path_outside_install_dir(
    target: &Path,
    install_dir: &Path,
    rtl: bool,
) -> Result<(), String> {
    if is_path_inside_dir(target, install_dir) {
        tracing::warn!("refused saving or exporting inside managed Wathaeq install directory");
        return Err(if rtl {
            "لا يمكن الحفظ أو التصدير داخل مجلد تثبيت «وثائق» لأن التحديثات تستبدله. اختر مجلدًا آخر."
                .to_string()
        } else {
            "Refusing to save or export inside the Wathaeq installation directory because updates replace it. Choose another folder."
                .to_string()
        });
    }
    Ok(())
}

fn slint_phase(phase: Phase) -> UpdatePhase {
    match phase {
        Phase::Idle => UpdatePhase::Idle,
        Phase::Checking => UpdatePhase::Checking,
        Phase::Downloading => UpdatePhase::Downloading,
        Phase::Latest => UpdatePhase::Latest,
        Phase::Available => UpdatePhase::Available,
        Phase::Paused => UpdatePhase::Paused,
        Phase::Blocked => UpdatePhase::Blocked,
        Phase::Waiting => UpdatePhase::Waiting,
        Phase::Closing => UpdatePhase::Closing,
        Phase::Failed => UpdatePhase::Failed,

        Phase::RelaunchFailed => UpdatePhase::RelaunchFailed,
    }
}
// Setup carries unowned entries over without following nested links.
fn unsafe_install_root(dir: &std::path::Path) -> bool {
    use maktab_kit::update::owned_tree::{is_symlink_or_reparse, normalize_root_path};
    match std::fs::symlink_metadata(normalize_root_path(dir)) {
        Ok(meta) => !meta.is_dir() || is_symlink_or_reparse(&meta),
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
    }
}

fn format_manual_reopen_after_update(lang: Lang) -> String {
    match lang {
        Lang::Ar => {
            "ثُبّت التحديث، لكن تعذّرت إعادة فتح التطبيق تلقائيًا. أغلقه وأعد فتحه لاستخدام الإصدار الجديد."
                .to_owned()
        }
        Lang::En => {
            "The update was installed, but Wathaeq could not reopen automatically. Close and reopen Wathaeq to use the new version."
                .to_owned()
        }
    }
}

/// An update waits for this window's answer.
struct Asked(Answer);

/// Queued files or typed text that saving the document would leave out.
fn has_unapplied(ui: &ViewerWindow) -> bool {
    crate::close::has_left_out(ui)
        // Letters still being composed are in no property yet.
        || ui.get_organize_mode() && ui.get_inline_editor_focused() && crate::composing::active(ui.window())
}

/// Worker thread spawner used by the in-app updater (injectable for deterministic spawn-failure tests).
#[doc(hidden)]
pub type WorkerSpawner =
    Arc<dyn Fn(&str, Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<()> + Send + Sync>;

pub(crate) fn default_worker_spawner() -> WorkerSpawner {
    Arc::new(|name, job| {
        std::thread::Builder::new()
            .name(name.to_string())
            .spawn(job)
            .map(|_| ())
    })
}

enum Action {
    Check,
    Install,
    Dismiss,
    Refresh,
    Poll,
}
type Driver = Rc<dyn Fn(Action)>;

struct UpdateRuntime {
    window: slint::Weak<ViewerWindow>,
    config: UpdateConfig,
    document: RefCell<Option<PathBuf>>,
    active_exports: Arc<Exports>,
    installing_flag: Arc<AtomicBool>,
    initiating: Cell<bool>,
    driver: RefCell<Option<Driver>>,
    timer: slint::Timer,
    /// The files of this window, when it can hold several.
    tabs: SharedTabs,
    /// The list of tabs written for an update that waits for the other windows.
    kept: RefCell<Option<PathBuf>>,
    /// Typed words that don't fit their field when the question opened. Closing drops them.
    stuck: Cell<bool>,
    asked: RefCell<Option<Asked>>,
    /// The person was shown that the update waits for the files or the print job of this window.
    shown: Cell<bool>,
    /// A print job was held back while the update waited, and its window is still open.
    held: Cell<bool>,
    asked_timer: slint::Timer,
}

struct Host(std::rc::Weak<UpdateRuntime>);

impl UpdateHost for Host {
    fn language(&self) -> Lang {
        Lang::from_rtl(
            self.0
                .upgrade()
                .and_then(|rt| rt.window.upgrade())
                .is_some_and(|ui| ui.get_rtl()),
        )
    }

    fn render(&self, view: UpdateView) {
        let Some(rt) = self.0.upgrade() else { return };
        let Some(ui) = rt.window.upgrade() else {
            return;
        };
        if !view.installing && rt.initiating.replace(false) {
            rt.log("WARN", "handoff_stopped", "update did not complete");
        }
        // Keep edits and Save enabled until this window has answered Prepare.
        let replaced = view.phase == Phase::RelaunchFailed && view.version.is_empty();
        let leaving = rt.is_frozen() && !rt.initiating.get();
        let phase = if leaving {
            UpdatePhase::Closing
        } else if replaced {
            // After replacement only Dismiss is safe.
            UpdatePhase::Latest
        } else {
            slint_phase(view.phase)
        };
        let message = if leaving {
            rt.config
                .format_status(&maktab_kit::update::StatusState::Closing, self.language())
        } else if replaced {
            format_manual_reopen_after_update(self.language())
        } else {
            view.message
        };
        ui.set_update_phase(phase);
        ui.set_update_message(message.into());
        ui.set_update_version(if phase == UpdatePhase::Available {
            view.version.into()
        } else {
            Default::default()
        });
        ui.set_update_busy(
            leaving || (view.busy && !matches!(view.phase, Phase::Idle | Phase::RelaunchFailed)),
        );
    }

    fn prepare(&self, answer: Answer) {
        let Some(rt) = self.0.upgrade() else { return };
        *rt.asked.borrow_mut() = Some(Asked(answer));
        rt.shown.set(false);
        rt.held.set(false);
        rt.consider();
        if rt.asked.borrow().is_some() {
            let weak = Rc::downgrade(&rt);
            let often = Duration::from_millis(100);
            rt.asked_timer
                .start(slint::TimerMode::Repeated, often, move || {
                    if let Some(rt) = weak.upgrade() {
                        rt.consider();
                    }
                });
        }
    }

    fn release(&self) {
        let Some(rt) = self.0.upgrade() else { return };
        rt.refuse_update();
        if let Some(list) = rt.kept.take() {
            let _ = fs::remove_file(list);
        }
        if let Some(tabs) = rt.tabs() {
            tabs.stay_after_update();
        }
        rt.freeze(false);
    }

    fn exit(&self) {
        if let Some(rt) = self.0.upgrade() {
            rt.log("INFO", "handoff_succeeded", "closing for update");
            rt.shutdown();
            if let Some(ui) = rt.window.upgrade() {
                let _ = ui.hide();
            }
            let _ = slint::quit_event_loop();
        }
    }
}

impl UpdateRuntime {
    fn tabs(&self) -> Option<Rc<TabSet>> {
        self.tabs.borrow().upgrade()
    }

    fn log(&self, level: &str, event: &str, detail: &str) {
        log_update_event(self.config.log_file.as_deref(), level, event, detail);
    }

    fn shutdown(&self) {
        self.timer.stop();
        self.asked_timer.stop();
        self.asked.take();
        self.driver.take();
        self.log(
            "INFO",
            "shutdown",
            "cancelling any active update worker on shutdown",
        );
    }

    fn send(&self, action: Action) {
        let driver = self.driver.borrow().clone();
        if let Some(driver) = driver {
            driver(action);
        }
    }

    fn phase(&self) -> Option<UpdatePhase> {
        self.window.upgrade().map(|ui| ui.get_update_phase())
    }

    fn trigger_manual_check(&self) {
        if self.initiating.get() || self.is_frozen() {
            self.log("INFO", "manual_check_rejected", "installation in progress");
            return;
        }
        self.log("INFO", "manual_check", "manual update check requested");
        self.send(Action::Check);
    }

    fn trigger_retry(&self) {
        if self.phase() == Some(UpdatePhase::Blocked) {
            self.trigger_install()
        } else {
            self.trigger_manual_check()
        }
    }

    fn trigger_install(&self) {
        if self.is_frozen()
            || self.initiating.get()
            || self.asked.borrow().is_some()
            || !matches!(
                self.phase(),
                Some(UpdatePhase::Available | UpdatePhase::Blocked | UpdatePhase::RelaunchFailed)
            )
        {
            return;
        }
        self.initiating.set(true);
        self.log("INFO", "handoff_started", "asking open windows");
        self.send(Action::Install);
    }

    fn trigger_dismiss(&self) {
        match self.phase() {
            Some(UpdatePhase::Closing) => {
                self.log(
                    "INFO",
                    "dismiss_rejected_installing",
                    "installation in progress",
                );
                return;
            }
            Some(UpdatePhase::Checking | UpdatePhase::Downloading) => {
                self.log("INFO", "user_cancelled_check", "cancelling transfer")
            }
            _ => tracing::info!("dismissing update banner"),
        }
        self.send(Action::Dismiss);
    }
    /// Answer the update as soon as nothing would be lost, or ask the user.
    fn consider(&self) {
        let Some(ui) = self.window.upgrade() else {
            return;
        };
        if self.asked.borrow().is_none() {
            self.asked_timer.stop();
            return;
        }
        // Pages being exported are finished first.
        let exporting = self.active_exports.busy();
        // So is a save that waits for its drive, a job on its way to the printer, or a PDF to its
        // file.
        if exporting
            || ui.global::<Tabs>().get_saves_waiting() > 0
            || crate::print_window::busy(&ui)
        {
            return;
        }
        // A changed choice drops the held job. The wish to print ends only with the window.
        let printing = ui.global::<crate::PrintState>().get_open();
        let held = crate::print::is_held(&ui) || (self.held.get() && printing);
        if held != self.held.replace(held) {
            ui.set_update_waits_for_print(held);
            if !held {
                self.shown.set(false);
            }
        }
        if held {
            // The window says that nothing was printed yet, and why.
            if !self.shown.replace(true) {
                crate::close::raise(&ui);
            }
            return;
        }
        if crate::waiting::holds_update(&ui) {
            // The update can have been started in another window.
            if !self.shown.replace(true) {
                // Files wait behind the print window, and so does the way to cancel them.
                crate::print_window::dismiss(&ui);
                crate::close::raise(&ui);
            }
            return;
        }
        // An idle print window makes room for the question.
        crate::print_window::dismiss(&ui);
        let tabs = self.tabs();
        // The user let the changes of this tab go when the update asked about them.
        let let_go = tabs.as_ref().is_some_and(|tabs| tabs.is_let_go());
        let question = ui.global::<CloseQuestion>();
        if !let_go && !(question.get_open() && question.get_updating()) {
            // The words of an open note belong to the file as well.
            self.stuck.set(ui.invoke_finish_typing());
            if !ui.global::<Markup>().get_question().is_empty() {
                // A comment still waits for an answer about a signed file.
                if !question.get_updating() {
                    question.set_updating(true);
                    crate::close::raise(&ui);
                }
                return;
            }
        }
        // The answer is about the update, also when closing the tab had asked before.
        ui.global::<Tabs>().set_closing_tab(false);
        let changes = !let_go && (ui.get_dirty() || self.stuck.get());
        if !changes && (let_go || !has_unapplied(&ui)) {
            // The other tabs come one at a time. The timer asks about the one that shows now.
            question.set_open(false);
            match tabs
                .as_ref()
                .map_or(NextTab::None, |tabs| tabs.show_next_for_update())
            {
                NextTab::None => self.agree_to_update(),
                NextTab::Shown => {}
                // The window says why. Other windows must not wait for an answer to nothing.
                NextTab::Stuck => self.refuse_update(),
            }
            return;
        }
        let asks = !question.get_open() || !question.get_updating();
        question.set_updating(true);
        question.set_warning(ui.invoke_save_warning());
        question.set_unapplied(!changes);
        crate::close::name_left_out(&ui);
        if let Some(tabs) = &tabs {
            if asks {
                question.invoke_count(tabs.left_to_ask(true));
            }
        }
        if asks {
            // Menus close first, and give the keyboard back before the question takes it.
            crate::close::raise(&ui);
            question.invoke_show();
        }
    }

    /// The user answered the question. False if no update waits for it.
    fn answer_question(&self, answer: CloseAnswer) -> bool {
        let Some(ui) = self.window.upgrade() else {
            return false;
        };
        if self.asked.borrow().is_none() {
            return false;
        }
        match answer {
            CloseAnswer::Discard => match self.tabs() {
                Some(tabs) => {
                    // The field that was typed in is of the file that is let go.
                    ui.global::<Typing>().set_place(0);
                    ui.global::<CloseQuestion>().set_open(false);
                    tabs.let_go();
                    self.consider();
                }
                None => self.agree_to_update(),
            },
            CloseAnswer::Cancel => {
                self.refuse_update();
                // Leaving a field would drop letters that are still being composed.
                if !ui.get_inline_editor_focused() {
                    ui.invoke_give_keys_back();
                }
            }
            CloseAnswer::Save => {
                ui.global::<CloseQuestion>().set_open(false);
                // The question already said what saving does to a signed file.
                let saved =
                    ui.invoke_save_answered(ui.get_save_compact(), ui.get_allow_decrypt_save());
                if !saved || ui.get_dirty() {
                    // Not saved. The window stays, with the reason shown.
                    self.refuse_update();
                    ui.invoke_give_keys_back();
                } else {
                    ui.global::<Typing>().set_place(0);
                    if ui.global::<CloseQuestion>().get_unread() {
                        // There is something to read about the new file. The changes are saved,
                        // so the next update is not held up by them.
                        self.refuse_update();
                        ui.invoke_give_keys_back();
                    } else {
                        self.consider();
                    }
                }
            }
        }
        true
    }

    /// The window may close. Its documents come back as they are on disk.
    fn agree_to_update(&self) {
        let Some(ui) = self.window.upgrade() else {
            return;
        };
        if let Some(Asked(answer)) = self.asked.take() {
            self.end_question(&ui);
            let document = match self.tabs() {
                Some(tabs) => self.keep(tabs.left()),
                None => {
                    let shown = ui.get_pages() > 0 || ui.get_password_required();
                    let file = self.document.borrow().clone();
                    file.filter(|_| shown).map(|file| (file, view(&ui)))
                }
            };
            self.freeze(true);
            answer.ready(document);
        }
    }

    /// What the update brings back for this window: its one file, or a list of its tabs.
    fn keep(&self, left: Left) -> Option<(PathBuf, String)> {
        let (file, place) = left.files.get(left.current)?.clone();
        if left.files.len() == 1 && place == left.window {
            return Some((file, place));
        }
        let folder = self.config.staging_dir.join(TABS_FOLDER);
        match write_left(&folder, &left) {
            Ok(list) => {
                self.kept.replace(Some(list.clone()));
                Some((list, String::new()))
            }
            Err(error) => {
                tracing::warn!(%error, "could not keep the list of tabs for the update");
                // The window that comes back says that others are missing.
                let next_time = if left.window.ends_with(NEXT_TIME) {
                    NEXT_TIME
                } else {
                    ""
                };
                let place = if place.is_empty() {
                    &left.window
                } else {
                    &place
                };
                Some((file, format!("{place}{TABS_LOST}{next_time}")))
            }
        }
    }

    /// The user cancelled, or the update ended while the question was open.
    fn refuse_update(&self) {
        if let Some(Asked(answer)) = self.asked.take() {
            answer.refuse();
            if let Some(tabs) = self.tabs() {
                tabs.stay_after_update();
            }
            if let Some(ui) = self.window.upgrade() {
                self.end_question(&ui);
            }
        }
    }

    fn end_question(&self, ui: &ViewerWindow) {
        self.asked_timer.stop();
        self.held.set(false);
        ui.set_update_waits_for_print(false);
        let question = ui.global::<CloseQuestion>();
        if question.get_updating() {
            question.set_open(false);
            question.set_updating(false);
            question.set_unapplied(false);
            question.set_total(0);
        }
    }

    fn freeze(&self, frozen: bool) {
        let was = self.installing_flag.swap(frozen, Ordering::SeqCst);
        if let Some(ui) = self.window.upgrade() {
            ui.set_update_installing(frozen);
            // A peer may agree asynchronously, long after its Prepare callback.
            if frozen && !self.initiating.get() {
                self.send(Action::Refresh);
            }
            if was && !frozen {
                ui.invoke_focus_viewer();
            }
        }
    }

    fn is_frozen(&self) -> bool {
        self.installing_flag.load(Ordering::SeqCst)
    }

    fn may_close(&self) -> bool {
        self.refuse_update();
        if self.is_frozen() && self.initiating.get() {
            self.log(
                "INFO",
                "close_blocked_installing",
                "the window stays until its update is over",
            );
            return false;
        }
        true
    }
}
pub(crate) type SharedTabs = Rc<RefCell<std::rc::Weak<TabSet>>>;

/// Shows how the exports of one file ended.
pub(crate) type Drain = Rc<dyn Fn()>;

/// Shared updater state bound once to a [`ViewerWindow`] by the single production
/// window constructor.
pub(crate) struct WindowUpdaterBinding {
    pub(crate) installing_flag: Arc<AtomicBool>,
    pub(crate) active_exports: Arc<Exports>,
    /// Tell the window how exports ended, also those of files that are not showing now.
    pub(crate) export_drains: Rc<RefCell<Vec<Drain>>>,
    /// Set by a window that holds several files.
    pub(crate) tabs: SharedTabs,
    pub(crate) copying: Rc<crate::selection::Copying>,

    state: Option<Rc<UpdateRuntime>>,
}
impl WindowUpdaterBinding {
    pub(crate) fn document_is(&self, path: PathBuf) {
        if let Some(state) = &self.state {
            state.document.replace(Some(path));
        }
    }
    pub(crate) fn opened_by_hand(&self, path: &Path) {
        if let Some(state) = &self.state {
            let config = &state.config;
            reopen::opened(config, path);
            for list in take_from_lists(&config.staging_dir.join(TABS_FOLDER), path) {
                reopen::opened(config, &list);
            }
        }
    }
}

thread_local! {
    static SAVED_AS: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// A save sink calls this with the file it wrote. That file, not the one opened first, is what an
/// update brings back.
pub fn saved_as(path: &Path) {
    SAVED_AS.set(Some(path.to_path_buf()));
}

pub(crate) fn take_saved_as() -> Option<PathBuf> {
    SAVED_AS.take()
}

/// Where the user is in the document and how it looks: page, how far into it, zoom, sideways
/// position, rotation, one page at a time, sidebar, organizer, theme, language, inverted paper,
/// page appearance and whether it applies to all pages, two pages with their cover and direction,
/// selection, and [`SHARED`]. [`restore_window`] and [`restore_place`] bring it back.
pub(crate) fn view(ui: &ViewerWindow) -> String {
    let page = ui.global::<PageView>();
    let layout = ui.global::<PageLayout>();
    format!(
        "{} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {} {}{SHARED}",
        ui.get_current_page(),
        ui.get_page_offset(),
        ui.get_zoom(),
        ui.get_sideways(),
        ui.get_rotation(),
        ui.get_single_page_mode(),
        ui.get_sidebar_open(),
        ui.get_organize_mode(),
        ui.get_dark(),
        ui.get_rtl(),
        ui.get_invert_paper(),
        page.get_choice(),
        page.get_force(),
        layout.get_two(),
        layout.get_cover(),
        layout.get_from_right(),
        ui.invoke_selected_range(),
    )
}

/// What [`view`] wrote.
struct Seen {
    page: i32,
    offset: f32,
    zoom: f32,
    sideways: f32,
    rotation: i32,
    single: bool,
    sidebar: bool,
    organize: bool,
    // The shared settings have the theme, language and page now, and another app may have changed
    // them during the update. These count only from a version before that.
    dark: bool,
    rtl: bool,
    invert: bool,
    _paper: i32,
    force: bool,
    /// Two pages, with a cover, from the right. Versions before two pages did not save these.
    layout: Option<(bool, bool, bool)>,
    selection: Option<(i32, i32, i32)>,
}

impl Seen {
    /// `None` for damaged data, which changes nothing.
    fn read(data: &str) -> Option<Self> {
        fn next<T: std::str::FromStr>(parts: &mut std::str::Split<'_, char>) -> Option<T> {
            parts.next()?.parse().ok()
        }
        let mut parts = data.split(' ');
        let p = &mut parts;
        let mut seen = Self {
            page: next(p)?,
            offset: next::<f32>(p).filter(|v| v.is_finite())?,
            zoom: next::<f32>(p).filter(|v| v.is_finite())?,
            sideways: next::<f32>(p).filter(|v| v.is_finite())?,
            rotation: next::<i32>(p).filter(|r| [0, 90, 180, 270].contains(r))?,
            single: next(p)?,
            sidebar: next(p)?,
            organize: next(p)?,
            dark: next(p)?,
            rtl: next(p)?,
            invert: next(p)?,
            _paper: next::<i32>(p).filter(|id| {
                id.checked_abs()
                    .and_then(maktab_kit::paper::theme)
                    .is_some()
            })?,
            force: next(p)?,
            layout: None,
            selection: None,
        };
        let mut ahead = p.clone();
        let layout = (next(&mut ahead), next(&mut ahead), next(&mut ahead));
        if let (Some(two), Some(cover), Some(from_right)) = layout {
            *p = ahead;
            seen.layout = Some((two, cover, from_right));
        }
        if let (Some(page), Some(from), Some(to)) = (next(p), next(p), next(p)) {
            seen.selection = Some((page, from, to));
        }
        Some(seen)
    }
}

/// Bring back what all files of a window share: the look of the pages. Language, theme and dark
/// page come from the shared settings, as in every start of the app. A version that did not have
/// them yet hands its own over.
pub(crate) fn restore_window(ui: &ViewerWindow, data: &str) {
    let Some(seen) = Seen::read(data) else { return };
    if !data.contains(SHARED) {
        crate::shared::hand_over(seen.dark, seen.rtl);
    }
    // Night paper is for the light theme only.
    ui.set_invert_paper(seen.invert && !ui.get_dark());
    ui.global::<PageView>().set_force(seen.force);
}

/// Bring back where the user was in the file that is showing.
pub(crate) fn restore_place(ui: &ViewerWindow, data: &str) {
    let Some(seen) = Seen::read(data) else { return };
    if ui.get_pages() == 0 {
        return;
    }
    // Zero fits the width of the window, and less than that the whole page.
    ui.set_zoom(match seen.zoom {
        z if z > 0. => z.clamp(0.25, 8.),
        z if z < 0. => -1.,
        _ => 0.,
    });
    if let Some((true, cover, from_right)) = seen.layout {
        let layout = ui.global::<PageLayout>();
        layout.set_two(true);
        // The first time asks the document how it reads, which must not win here.
        layout.invoke_changed_layout();
        layout.set_cover(cover);
        layout.set_from_right(from_right);
        layout.invoke_changed_layout();
    }
    ui.set_rotation(seen.rotation);
    ui.set_single_page_mode(seen.single);
    ui.set_sidebar_open(seen.sidebar);
    ui.set_organize_mode(seen.organize);
    ui.invoke_come_back(
        seen.page.clamp(1, ui.get_pages()),
        seen.offset.clamp(-1e6, 1e6),
        seen.sideways.clamp(0., 1.),
        ui.get_invert_paper(),
    );
    if let Some((page, from, to)) = seen.selection {
        ui.invoke_select_range_again(page, from, to);
    }
}

/// What the window says when an update could not bring documents back. Without names, it is not
/// known which.
pub(crate) fn not_reopened(files: &[PathBuf], rtl: bool) -> String {
    // Isolate each name so its own direction cannot reorder the sentence.
    let names: Vec<_> = files
        .iter()
        .filter_map(|file| file.file_name())
        .map(|name| {
            let name = name.to_string_lossy();
            if rtl {
                format!("«\u{2068}{name}\u{2069}»")
            } else {
                format!("“\u{2068}{name}\u{2069}”")
            }
        })
        .collect();
    match (names.is_empty(), rtl) {
        (false, true) => format!("تعذّر فتح {} من جديد بعد التحديث.", names.join(" و")),
        (false, false) => format!("Could not reopen {} after the update.", names.join(", ")),
        (true, true) => "تعذّر فتح بعض المستندات من جديد بعد التحديث.".into(),
        (true, false) => "Some documents could not be reopened after the update.".into(),
    }
}

/// The files of a window that closes for an update.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Left {
    /// The [`view`] of the window, for what its files share. Ends with [`NEXT_TIME`] if the
    /// window also opens its files again the next time.
    pub window: String,
    /// Each file with the [`view`] of it, in the order of the tabs.
    pub files: Vec<(PathBuf, String)>,
    pub current: usize,
}

/// In the [`view`] of every version with the shared settings. There the theme and language on
/// screen can be those of the system, which nobody chose.
const SHARED: &str = " shared-settings";
pub(crate) const NEXT_TIME: &str = " next-time";
/// In the [`view`] of a window whose other files could not be kept.
pub(crate) const TABS_LOST: &str = " tabs-lost";

/// The Kit keeps one file for each window. For a window with several, that file is a list in this
/// folder beside its own records.
const TABS_FOLDER: &str = "open-tabs";
const TABS_LIST: &str = "tabs";
/// Far more than any list of tabs.
const MOST_LIST: u64 = 1024 * 1024;

/// A link could lead reading and deleting to other files.
fn own_folder(folder: &Path) -> bool {
    use maktab_kit::update::owned_tree::is_symlink_or_reparse;
    folder
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir() && !is_symlink_or_reparse(&m))
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Option<&[u8]> {
    Some(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))
}
#[cfg(unix)]
fn bytes_path(bytes: &[u8]) -> Option<PathBuf> {
    let name: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(bytes);
    Some(name.into())
}
#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Option<&[u8]> {
    path.to_str().map(str::as_bytes)
}
#[cfg(not(unix))]
fn bytes_path(bytes: &[u8]) -> Option<PathBuf> {
    std::str::from_utf8(bytes).ok().map(PathBuf::from)
}

/// No path holds a zero byte, so one stands between the parts.
fn list_bytes(left: &Left) -> std::io::Result<Vec<u8>> {
    let mut data = format!("{}\0{}", left.current, left.window).into_bytes();
    for (path, place) in &left.files {
        let path = path_bytes(path).ok_or(std::io::ErrorKind::InvalidInput)?;
        for part in [path, place.as_bytes()] {
            data.push(0);
            data.extend(part);
        }
    }
    if data.len() as u64 > MOST_LIST {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    Ok(data)
}

fn write_left(folder: &Path, left: &Left) -> std::io::Result<PathBuf> {
    fs::create_dir_all(folder)?;
    if !own_folder(folder) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    // The Kit forgets a record after a day.
    let old = Duration::from_secs(48 * 60 * 60);
    for entry in folder.read_dir()?.flatten() {
        let age = entry.metadata().and_then(|m| m.modified()).ok();
        if age.is_some_and(|at| at.elapsed().is_ok_and(|age| age > old)) {
            let _ = fs::remove_file(entry.path());
        }
    }
    let data = list_bytes(left)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let name = format!("{}-{}.{TABS_LIST}", std::process::id(), now.as_nanos());
    let list = folder.join(name);
    wathaeq_core::write_atomic(&list, &data)?;
    Ok(list)
}

/// Whether this is a list of tabs, and not a document.
fn is_list(file: &Path) -> bool {
    file.extension().is_some_and(|e| e == TABS_LIST)
        && file
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|f| f == TABS_FOLDER)
}

fn read_list(file: &Path) -> Option<Left> {
    use maktab_kit::update::owned_tree::is_symlink_or_reparse;
    let usual = |m: fs::Metadata| m.is_file() && !is_symlink_or_reparse(&m);
    if !own_folder(file.parent()?) || !file.symlink_metadata().is_ok_and(usual) {
        return None;
    }
    let mut data = Vec::new();
    fs::File::open(file)
        .ok()?
        .take(MOST_LIST + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() as u64 > MOST_LIST {
        return None;
    }
    let mut parts = data.split(|b| *b == 0);
    let mut text = || parts.next().and_then(|t| std::str::from_utf8(t).ok());
    let current = text()?.parse().ok()?;
    let window = text()?.to_owned();
    let mut files = Vec::new();
    while let (Some(path), Some(place)) = (parts.next(), parts.next()) {
        files.push((
            bytes_path(path)?,
            std::str::from_utf8(place).ok()?.to_owned(),
        ));
    }
    Some(Left {
        window,
        files,
        current,
    })
}

/// The files that the record of an update stands for. `None` for a list that cannot be read.
/// A list is read once.
pub(crate) fn read_left(file: PathBuf, view: String) -> Option<Left> {
    if !is_list(&file) {
        return Some(Left {
            window: view.clone(),
            files: vec![(file, view)],
            current: 0,
        });
    }
    let left = read_list(&file);
    if file.parent().is_some_and(own_folder) {
        let _ = fs::remove_file(&file);
    }
    left
}

/// The user opened this file by hand, so no list that still waits opens it a second time.
/// Returns the lists that had no other file.
fn take_from_lists(folder: &Path, path: &Path) -> Vec<PathBuf> {
    let Ok(path) = std::path::absolute(path) else {
        return vec![];
    };
    if !own_folder(folder) {
        return vec![];
    }
    let mut empty = Vec::new();
    for list in folder.read_dir().into_iter().flatten().flatten() {
        let list = list.path();
        let Some(mut left) = is_list(&list).then(|| read_list(&list)).flatten() else {
            continue;
        };
        let Some(at) = left.files.iter().position(|(file, _)| *file == path) else {
            continue;
        };
        left.files.remove(at);
        if at < left.current {
            left.current -= 1;
        }
        if let Ok(data) = list_bytes(&left) {
            let _ = wathaeq_core::write_atomic(&list, &data);
        }
        if left.files.is_empty() {
            empty.push(list);
        }
    }
    empty
}

/// Configuration choice for the single production window binding path.
pub(crate) enum UpdaterSetup {
    Production {
        active_doc_path: Option<PathBuf>,
    },
    Custom {
        config: Box<UpdateConfig>,
        installed: bool,
        active_doc_path: Option<PathBuf>,
        backend: Arc<dyn UpdateBackend>,
    },
}

fn controller_driver(
    config: UpdateConfig,
    installed: bool,
    host: impl UpdateHost,
) -> Result<Driver, UpdateError> {
    let controller = UpdateController::new(
        config,
        installed,
        InstallMode::Platform(UNIX_BINARY_NAME.into()),
        host,
    )?;
    Ok(Rc::new(move |action| match action {
        Action::Check => controller.check(),
        Action::Install => controller.install(),
        Action::Dismiss => controller.dismiss(),
        Action::Refresh => controller.refresh(),
        Action::Poll => controller.poll(),
    }))
}

/// Single production binding path attaching the signed in-app updater, language sync,
/// timers, and `on_close_requested` freeze guard to `ui`.
pub(crate) fn bind_window_updater_with_spawner(
    ui: &ViewerWindow,
    setup: UpdaterSetup,
    spawner: WorkerSpawner,
) -> WindowUpdaterBinding {
    let installing_flag = Arc::new(AtomicBool::new(false));
    let active_exports = Arc::<Exports>::default();
    let close_guard = crate::close::CloseGuard::bind(ui, Arc::clone(&active_exports));

    let (config, installed, active_doc_path, backend) = match setup {
        UpdaterSetup::Production { active_doc_path } => {
            let config = match default_update_config() {
                Ok(cfg) => cfg,
                Err(err) => {
                    tracing::warn!(error = %err, "could not initialize in-app updater config");
                    return WindowUpdaterBinding {
                        installing_flag,
                        active_exports,
                        export_drains: Rc::default(),
                        tabs: Rc::default(),
                        copying: Rc::default(),
                        state: None,
                    };
                }
            };
            let installed = current_exe_is_installed(&config.install_dir);
            (config, installed, active_doc_path, None)
        }
        UpdaterSetup::Custom {
            config,
            installed,
            active_doc_path,
            backend,
        } => (*config, installed, active_doc_path, Some(backend)),
    };
    let tabs = SharedTabs::default();
    let runtime = Rc::new(UpdateRuntime {
        window: ui.as_weak(),
        config: config.clone(),
        document: RefCell::new(active_doc_path),
        active_exports: active_exports.clone(),
        installing_flag: installing_flag.clone(),
        initiating: Cell::new(false),
        driver: RefCell::new(None),
        timer: slint::Timer::default(),
        tabs: Rc::clone(&tabs),
        kept: RefCell::new(None),
        stuck: Cell::new(false),
        asked: RefCell::new(None),
        shown: Cell::new(false),
        held: Cell::new(false),
        asked_timer: slint::Timer::default(),
    });
    let weak = Rc::downgrade(&runtime);
    let host = Host(weak.clone());
    let delay = installed && backend.is_none();
    let driver: Option<Driver> = if let Some(backend) = backend {
        Some(scripted::driver(config, backend, spawner, Rc::new(host)))
    } else {
        match controller_driver(config, installed, host) {
            Ok(driver) => Some(driver),
            Err(error) => {
                tracing::warn!(%error, "could not start in-app updater");
                None
            }
        }
    };
    if let Some(driver) = driver {
        runtime.driver.replace(Some(driver));
        // The first poll starts the quiet check. Leave two ticks for peer requests
        // with a five-second deadline. Manual actions bypass the startup delay.
        let start = std::time::Instant::now();
        let tick = Duration::from_millis(150);
        runtime
            .timer
            .start(slint::TimerMode::Repeated, tick, move || {
                if let Some(rt) = weak.upgrade() {
                    if !delay
                        || start.elapsed() + 2 * tick >= STARTUP_CHECK_DELAY
                        || rt.phase() != Some(UpdatePhase::Idle)
                    {
                        rt.send(Action::Poll);
                    }
                }
            });
    }
    let rt = Rc::clone(&runtime);
    ui.on_check_updates(move || rt.trigger_manual_check());
    let rt = Rc::clone(&runtime);
    ui.on_retry_update(move || rt.trigger_retry());
    let rt = Rc::clone(&runtime);
    ui.on_install_update(move || rt.trigger_install());
    let rt = Rc::clone(&runtime);
    ui.on_dismiss_update(move || rt.trigger_dismiss());

    let rt = runtime.clone();
    ui.on_update_lang_changed(move |_| rt.send(Action::Refresh));
    // The question answers an update that waits for this window, or else the close request.
    let rt = Rc::clone(&runtime);
    let guard = Rc::clone(&close_guard);
    ui.global::<CloseQuestion>().on_answer(move |answer| {
        if !rt.answer_question(answer) {
            guard.answer(answer);
        }
    });

    // The window that installs an update stays until that is over, and unsaved changes are asked
    // about; otherwise cancel any in-flight update workers cleanly before closing.
    let close_rt = Rc::clone(&runtime);
    ui.window().on_close_requested(move || {
        if !close_rt.may_close() {
            return CloseRequestResponse::KeepWindowShown;
        }
        let response = close_guard.response();
        if response == CloseRequestResponse::HideWindow {
            close_rt.shutdown();
        }
        response
    });

    WindowUpdaterBinding {
        installing_flag,
        active_exports,
        export_drains: Rc::default(),
        tabs,
        copying: Rc::default(),
        state: Some(runtime),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use maktab_kit::update::{build_windows_setup_args_for_options, WindowsHandoffOptions};

    #[test]
    fn shared_controller_keeps_offline_checks_quiet_and_relocalizes_manual_errors() {
        use maktab_kit::update::Connection;
        struct Offline {
            rtl: Rc<Cell<bool>>,
            view: Rc<RefCell<Option<UpdateView>>>,
        }
        impl UpdateHost for Offline {
            fn language(&self) -> Lang {
                Lang::from_rtl(self.rtl.get())
            }
            fn connection(&self) -> Connection {
                Connection::Offline
            }
            fn render(&self, view: UpdateView) {
                self.view.replace(Some(view));
            }
            fn prepare(&self, _: Answer) {
                panic!("unexpected install")
            }
            fn exit(&self) {
                panic!("unexpected exit")
            }
        }
        let root = std::env::temp_dir().join(format!("wathaeq-offline-{}", std::process::id()));
        let cfg = UpdateConfig::with_dirs(
            APP_NAME,
            APP_NAME_AR,
            "0.1.6",
            "https://example.invalid/release.json",
            parse_release_public_key(RELEASE_PUB_HEX).unwrap(),
            root.join("install"),
            root.join("stage"),
        );
        let rtl = Rc::new(Cell::new(false));
        let view = Rc::new(RefCell::new(None));
        let drive = controller_driver(
            cfg,
            true,
            Offline {
                rtl: rtl.clone(),
                view: view.clone(),
            },
        )
        .unwrap();
        let current = || view.borrow().clone().unwrap();
        drive(Action::Poll);
        assert_eq!(slint_phase(current().phase), UpdatePhase::Idle);
        drive(Action::Check);
        let english = current();
        assert_eq!(slint_phase(english.phase), UpdatePhase::Failed);
        assert!(!english.busy && !english.message.is_empty());
        rtl.set(true);
        drive(Action::Refresh);
        assert_ne!(english.message, current().message);
        drive(Action::Dismiss);
        assert_eq!(current().phase, Phase::Idle);
        drop(drive);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_list_of_tabs_is_read_once_and_only_from_its_own_folder() {
        let root = std::env::temp_dir().join(format!("wathaeq-lists-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let folder = root.join(TABS_FOLDER);
        let file = |name: &str| std::path::absolute(root.join(name)).unwrap();
        let left = Left {
            window: "1 0".into(),
            files: vec![
                (file("a.pdf"), "2 0".into()),
                (file("عقد.pdf"), String::new()),
            ],
            current: 1,
        };
        let list = write_left(&folder, &left).unwrap();
        assert_eq!(read_left(list.clone(), String::new()), Some(left.clone()));
        assert!(!list.exists());
        assert_eq!(read_left(list, String::new()), None);

        // A file opened by hand is taken out, and the tab that was showing stays the same.
        let list = write_left(&folder, &left).unwrap();
        assert!(take_from_lists(&folder, &file("other.pdf")).is_empty());
        assert!(take_from_lists(&folder, &file("a.pdf")).is_empty());
        let rest = read_list(&list).unwrap();
        assert_eq!((rest.files, rest.current), (left.files[1..].to_vec(), 0));
        assert_eq!(
            take_from_lists(&folder, &file("عقد.pdf")),
            std::slice::from_ref(&list)
        );
        assert!(read_list(&list).unwrap().files.is_empty());

        // Neither too large nor through a link.
        fs::write(&list, vec![b'1'; MOST_LIST as usize + 1]).unwrap();
        assert_eq!(read_list(&list), None);
        let large = Left {
            window: "1".repeat(MOST_LIST as usize),
            ..Left::default()
        };
        assert!(write_left(&folder, &large).is_err());
        #[cfg(unix)]
        {
            let list = write_left(&folder, &left).unwrap();
            let other = root.join("other");
            fs::rename(&folder, &other).unwrap();
            std::os::unix::fs::symlink(&other, &folder).unwrap();
            assert_eq!(read_left(list.clone(), String::new()), None);
            assert!(list.exists());
            assert!(write_left(&folder, &left).is_err());
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn release_pub_decodes_to_valid_ed25519_key_and_builds_require_valid_config() {
        assert_eq!(RELEASE_PUB_HEX.trim().len(), 64);
        assert_eq!(
            RELEASE_PUB_HEX.trim(),
            "b7ff5b5ef64168a0338436de7e5b97017e73e613df98d78c722ab3e2fa5988db"
        );
        let key_bytes = parse_release_public_key(RELEASE_PUB_HEX)
            .expect("packaging/release.pub must decode to a valid 32-byte Ed25519 key");
        let verifying_key = verifying_key_from_bytes(&key_bytes)
            .expect("decoded bytes must form a valid Ed25519 VerifyingKey");
        assert_eq!(verifying_key.as_bytes(), &key_bytes);

        let cfg = build_update_config("0.1.6", RELEASE_PUB_HEX)
            .expect("UpdateConfig::for_github_repo must succeed");
        assert_eq!(cfg.app_name, "Wathaeq");
        assert_eq!(cfg.app_name_ar, "وثائق");
        assert_eq!(cfg.verifying_key, key_bytes);
        assert_eq!(cfg.authenticode_policy, AuthenticodePolicy::RequireValid);
        assert_eq!(
            cfg.feed_url,
            "https://github.com/Hamza-Labs-Core/Wathaeq/releases/latest/download/release.json"
        );
        assert!(cfg
            .log_file
            .as_ref()
            .is_some_and(|p| p.ends_with("update.log")));
    }

    #[cfg(windows)]
    fn create_windows_junction(target: &Path, link: &Path) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("invoke cmd mklink /J");
        assert!(
            out.status.success(),
            "mklink /J failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[cfg(windows)]
    fn try_create_windows_file_symlink(target: &Path, link: &Path) -> bool {
        match std::os::windows::fs::symlink_file(target, link) {
            Ok(()) => true,
            Err(e) if e.raw_os_error() == Some(1314) => false,
            Err(e) => panic!("unexpected symlink_file error: {e}"),
        }
    }

    #[test]
    fn install_dir_path_guards_block_nested_traversal_and_redirect_default_dir() {
        let dir =
            std::env::temp_dir().join(format!("wathaeq-install-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let install_dir = dir.join("Programs").join("Wathaeq");
        fs::create_dir_all(&install_dir).unwrap();

        let direct = install_dir.join("secret.pdf");
        let nested = install_dir.join("sub").join("draft-edited.pdf");
        let traversal_inside = install_dir.join("sub").join("..").join("escaped.pdf");
        let traversal_outside = install_dir.join("..").join("outside.pdf");
        let sibling = dir.join("Programs").join("WathaeqBackup").join("ok.pdf");

        assert!(path_is_inside_dir(&direct, &install_dir));
        assert!(path_is_inside_dir(&nested, &install_dir));
        assert!(path_is_inside_dir(&traversal_inside, &install_dir));
        assert!(
            !path_is_inside_dir(&traversal_outside, &install_dir),
            "path traversing above install_dir via .. must not be treated as inside"
        );
        assert!(
            !path_is_inside_dir(&sibling, &install_dir),
            "sibling prefix directory WathaeqBackup must NOT match Wathaeq"
        );
        assert_eq!(
            is_path_inside_dir(&direct, &install_dir),
            path_is_inside_dir(&direct, &install_dir)
        );

        #[cfg(windows)]
        {
            let upper_direct = PathBuf::from(direct.to_string_lossy().to_uppercase());
            assert!(
                path_is_inside_dir(&upper_direct, &install_dir),
                "Windows containment must be case-insensitive"
            );
            let sub_nonexistent_parent = install_dir
                .join("nonexistent-sub")
                .join("..")
                .join("draft.pdf");
            assert!(
                path_is_inside_dir(&sub_nonexistent_parent, &install_dir),
                "Windows Win32 .. collapse across nonexistent segment must stay inside"
            );
        }

        // Symlink/junction escaping from inside install_dir or pointing into install_dir.
        let outside_dir = dir.join("Outside");
        fs::create_dir_all(&outside_dir).unwrap();
        #[cfg(unix)]
        {
            let link_into = outside_dir.join("link-into-install");
            std::os::unix::fs::symlink(&install_dir, &link_into).unwrap();
            assert!(path_is_inside_dir(
                &link_into.join("nested.pdf"),
                &install_dir
            ));
            let link_out = install_dir.join("link-out");
            std::os::unix::fs::symlink(&outside_dir, &link_out).unwrap();
            assert!(
                path_is_inside_dir(&link_out, &install_dir),
                "symlink leaf residing inside install_dir must be treated as inside"
            );
            assert!(
                !path_is_inside_dir(&link_out.join("file.pdf"), &install_dir),
                "target resolved outside install_dir via directory symlink is outside"
            );
        }
        #[cfg(windows)]
        {
            let junc_into = outside_dir.join("junc-into-install");
            create_windows_junction(&install_dir, &junc_into);
            assert!(path_is_inside_dir(
                &junc_into.join("nested.pdf"),
                &install_dir
            ));
            let _ = fs::remove_dir(&junc_into);
        }

        assert!(validate_output_path_outside_install_dir(&direct, &install_dir, false).is_err());
        assert!(validate_output_path_outside_install_dir(&nested, &install_dir, true).is_err());
        assert!(validate_output_path_outside_install_dir(&sibling, &install_dir, false).is_ok());

        let safe_dir = safe_default_output_dir(&direct, Some(&install_dir));
        assert!(
            !path_is_inside_dir(&safe_dir, &install_dir),
            "default output dir must never resolve inside install_dir: {}",
            safe_dir.display()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_in_app_handoff_args_include_quiet_wait_pid_and_relaunch() {
        let opts =
            WindowsHandoffOptions::for_in_app_update(Lang::En, AuthenticodePolicy::RequireValid);
        let args = build_windows_setup_args_for_options(opts);
        assert!(args.iter().any(|a| a == "--quiet"));
        assert!(args.iter().any(|a| a == "--lang=en"));
        assert!(args.iter().any(|a| a == "--wait-pid"));
        assert!(args.iter().any(|a| a == "--relaunch"));
    }

    #[test]
    fn install_dir_safety_scanner_rejects_nested_pdfs_exports_and_root_or_nested_symlinks() {
        let dir =
            std::env::temp_dir().join(format!("wathaeq-safety-scan-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let install_dir = dir.join("install");

        // 1. Non-existent install_dir is Clean.
        assert_eq!(
            scan_install_dir_safety(&install_dir),
            InstallDirSafety::Clean
        );

        use maktab_kit::update::owned_tree::{write_manifest, DEFAULT_MAX_MANIFEST_BYTES};
        std::fs::create_dir_all(&install_dir).unwrap();
        std::fs::write(install_dir.join("Wathaeq.exe"), b"bin").unwrap();
        std::fs::write(install_dir.join("Wathaeq.ico"), b"icon").unwrap();
        std::fs::write(install_dir.join("uninstall.exe"), b"uninst").unwrap();
        write_manifest(&install_dir, DEFAULT_MAX_MANIFEST_BYTES).unwrap();
        assert!(!unsafe_install_root(&install_dir));
        assert_eq!(
            scan_install_dir_safety(&install_dir),
            InstallDirSafety::Clean
        );

        // 3. Nested case-insensitive .PDF file -> ContainsUserFiles.
        let nested_pdf = install_dir
            .join("resources")
            .join("sub")
            .join("Invoice.PDF");
        fs::create_dir_all(nested_pdf.parent().unwrap()).unwrap();
        fs::write(&nested_pdf, b"%PDF-1.7").unwrap();
        assert!(matches!(
            scan_install_dir_safety(&install_dir),
            InstallDirSafety::ContainsUserFiles(ref files) if files.contains(&nested_pdf)
        ));
        assert!(!unsafe_install_root(&install_dir));
        fs::remove_file(&nested_pdf).unwrap();
        assert_eq!(
            scan_install_dir_safety(&install_dir),
            InstallDirSafety::Clean
        );

        // 4. Exported image (.png / .webp) -> ContainsUserFiles.
        let exported_png = install_dir.join("resources").join("page-0001.png");
        fs::write(&exported_png, b"\x89PNG").unwrap();
        assert!(matches!(
            scan_install_dir_safety(&install_dir),
            InstallDirSafety::ContainsUserFiles(ref files) if files.contains(&exported_png)
        ));
        fs::remove_file(&exported_png).unwrap();

        // 5. Inspection failure (install_dir is a regular file) -> Incomplete (fail closed).
        let not_a_dir = dir.join("not-a-dir.bin");
        fs::write(&not_a_dir, b"file").unwrap();
        assert!(matches!(
            scan_install_dir_safety(&not_a_dir),
            InstallDirSafety::Incomplete(_)
        ));

        // 6. Root symlink / junction AND nested non-PDF symlink / junction -> Incomplete!
        let external_target_dir = dir.join("external-target");
        fs::create_dir_all(&external_target_dir).unwrap();
        let external_bin = external_target_dir.join("tool.bin");
        fs::write(&external_bin, b"non-pdf").unwrap();

        #[cfg(unix)]
        {
            let root_symlink = dir.join("root-symlink");
            std::os::unix::fs::symlink(&install_dir, &root_symlink).unwrap();
            assert!(matches!(
                scan_install_dir_safety(&root_symlink),
                InstallDirSafety::Incomplete(_)
            ));

            let nested_link = install_dir.join("resources").join("linked.bin");
            std::os::unix::fs::symlink(&external_bin, &nested_link).unwrap();
            assert!(matches!(
                scan_install_dir_safety(&install_dir),
                InstallDirSafety::Incomplete(_)
            ));
            fs::remove_file(&nested_link).unwrap();
            fs::remove_file(&root_symlink).unwrap();
        }
        #[cfg(windows)]
        {
            let root_junction = dir.join("root-junction");
            create_windows_junction(&install_dir, &root_junction);
            assert!(matches!(
                scan_install_dir_safety(&root_junction),
                InstallDirSafety::Incomplete(_)
            ));
            let _ = fs::remove_dir(&root_junction);

            let nested_junction = install_dir.join("resources").join("linked-dir");
            create_windows_junction(&external_target_dir, &nested_junction);
            assert!(matches!(
                scan_install_dir_safety(&install_dir),
                InstallDirSafety::Incomplete(_)
            ));
            let _ = fs::remove_dir(&nested_junction);

            let nested_file_link = install_dir.join("resources").join("linked.bin");
            if try_create_windows_file_symlink(&external_bin, &nested_file_link) {
                assert!(matches!(
                    scan_install_dir_safety(&install_dir),
                    InstallDirSafety::Incomplete(_)
                ));
                let _ = fs::remove_file(&nested_file_link);
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
