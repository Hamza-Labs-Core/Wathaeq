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
    exports::Exports, tabs::NextTab, CloseAnswer, CloseQuestion, Markup, PageLayout, PageView, TabSet, Tabs,
    Typing, UpdatePhase, ViewerWindow,
};
use maktab_kit::update::{
    awake, clock, decode_hex, default_install_dir,
    peers::{self, Answer, Handoff, Initiator, Progress, Request, Stopped},
    random_sample, recover_interrupted_install, reopen, verifying_key_from_bytes,
    AuthenticodePolicy, Gate, Lang, Recheck, StagedUpdate, StatusState, TransferCause,
    TransferError, UpdateConfig, UpdateError, Updater, RECHECK_TICK,
};
pub use maktab_kit::update::{path_is_inside_dir, scan_install_dir_safety, InstallDirSafety};
use slint::{CloseRequestResponse, ComponentHandle};
use std::{
    cell::{Cell, RefCell},
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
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

/// Whether an update check was requested explicitly by the user or triggered
/// quietly by the background scheduler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckKind {
    Manual,
    Background,
}

/// Action to take after a manual check request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManualCheckAction {
    /// Start a new background worker thread for a manual check.
    StartWorker,
    /// An existing quiet background check was promoted to manual; signal its
    /// `asked` flag without spawning a duplicate worker or download.
    PromotedExisting,
    /// A manual check is already in flight; ignore duplicate trigger.
    AlreadyInFlight,
    /// A staged update was previously blocked; restored `Available` without
    /// auto-installing or starting a new worker.
    RestoredAvailable,
    /// An installation handoff is currently in progress; reject check.
    BlockedInstalling,
}

/// Outcome of requesting an install handoff for the currently staged update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandoffDecision {
    /// Ask every window, then install the staged update.
    Proceed(StagedUpdate),
    /// A check or install handoff is already in progress.
    Busy,
    /// No verified staged update is currently available.
    NoStagedUpdate,
}

/// Pure UI projection applied to `UpdateBanner` on `ViewerWindow`.
#[derive(Clone, Debug, PartialEq)]
pub struct BannerView {
    pub phase: UpdatePhase,
    pub message: String,
    pub version: String,
    pub busy: bool,
}

impl BannerView {
    fn hidden() -> Self {
        Self {
            phase: UpdatePhase::Idle,
            message: String::new(),
            version: String::new(),
            busy: false,
        }
    }
}

/// Injectable backend for update feed checks, downloads, and installer handoff.
///
/// Production code uses [`ProductionUpdateBackend`] backed by `maktab_kit::update::Updater`;
/// integration tests inject deterministic, delayed, failing, or cancellable fakes
/// directly into the single production window binding path.
pub trait UpdateBackend: Send + Sync + 'static {
    /// Checks the signed feed and downloads/verifies any newer release into staging,
    /// observing `asked` (manual promotion) and `cancelled` cooperatively.
    fn check_and_stage(
        &self,
        config: &UpdateConfig,
        asked: &AtomicBool,
        cancelled: &AtomicBool,
    ) -> Result<Option<StagedUpdate>, TransferError>;

    /// Asks every window through `initiator`, then installs `staged`. Tests call
    /// [`Initiator::update`] here with an installer of their own.
    fn install(
        &self,
        initiator: &Initiator,
        staged: &StagedUpdate,
        lang: Lang,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(Progress),
        check: &dyn Fn() -> Result<(), UpdateError>,
    ) -> Result<Handoff<()>, Stopped> {
        let exe = Path::new(UNIX_BINARY_NAME);
        initiator.install(staged, lang, exe, cancel, progress, check)
    }

    /// Returns `true` when [`Self::install`] replaces the installation directory in place before
    /// restarting (macOS / Linux archive swap), or `false` when an external setup process waits
    /// for this process to exit first (Windows).
    fn handoff_replaces_in_place(&self) -> bool {
        false
    }
}

struct ProductionUpdateBackend;

impl UpdateBackend for ProductionUpdateBackend {
    fn check_and_stage(
        &self,
        config: &UpdateConfig,
        asked: &AtomicBool,
        cancelled: &AtomicBool,
    ) -> Result<Option<StagedUpdate>, TransferError> {
        let updater = Updater::new(config.clone());
        updater.check_and_stage_with_cancel(asked, cancelled)
    }

    fn handoff_replaces_in_place(&self) -> bool {
        cfg!(not(windows))
    }
}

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

/// Maps `maktab_kit::update::StatusState` to the Slint `UpdatePhase` enum.
pub fn status_to_phase(status: &StatusState) -> UpdatePhase {
    match status {
        StatusState::Idle => UpdatePhase::Idle,
        StatusState::Checking => UpdatePhase::Checking,
        StatusState::Downloading => UpdatePhase::Downloading,
        StatusState::Latest => UpdatePhase::Latest,
        StatusState::Available(_) => UpdatePhase::Available,
        StatusState::Paused => UpdatePhase::Paused,
        StatusState::Blocked => UpdatePhase::Blocked,
        StatusState::Waiting(_) => UpdatePhase::Waiting,
        StatusState::Closing => UpdatePhase::Closing,
        StatusState::RelaunchFailed => UpdatePhase::RelaunchFailed,
        StatusState::Failed(_) => UpdatePhase::Failed,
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

/// The last look at the install folder before it is replaced. Setup and the archive both keep the
/// user's own files in it, so those block nothing.
fn check_install_dir(install_dir: &Path) -> Result<(), UpdateError> {
    if unsafe_install_root(install_dir) {
        Err(UpdateError::UnsafePath(
            "invalid installation folder".to_owned(),
        ))
    } else {
        Ok(())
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

/// Pure, deterministic state machine for in-app update checks, background
/// scheduling, the update of every window, and bilingual banner formatting.
#[derive(Debug)]
pub struct UpdateModel {
    config: UpdateConfig,
    recheck: Recheck,
    status: StatusState,
    /// What "Update now" waits for in this window.
    step: Option<Progress>,
    /// Why the last "Update now" in this window did not happen.
    stopped: Option<Stopped>,
    /// Another window updates the app and this one agreed to close.
    leaving: bool,
    staged: Option<StagedUpdate>,
    in_flight: Option<CheckKind>,
    downloading: bool,
    installing: bool,
    replaced_in_place: bool,
    dismissed: bool,
    dismissed_version: Option<String>,
    installed: bool,
    startup_check_pending: bool,
    lang: Lang,
    last_error: Option<UpdateError>,
}

impl UpdateModel {
    /// Creates a new [`UpdateModel`] in the idle state.
    pub fn new(config: UpdateConfig, installed: bool, lang: Lang) -> Self {
        Self {
            config,
            recheck: Recheck::new(),
            status: StatusState::Idle,
            step: None,
            stopped: None,
            leaving: false,
            staged: None,
            in_flight: None,
            downloading: false,
            installing: false,
            replaced_in_place: false,
            dismissed: false,
            dismissed_version: None,
            installed,
            startup_check_pending: installed,
            lang,
            last_error: None,
        }
    }

    /// Returns the active [`UpdateConfig`].
    pub fn config(&self) -> &UpdateConfig {
        &self.config
    }

    /// Returns the current [`StatusState`].
    pub fn status(&self) -> &StatusState {
        &self.status
    }

    /// Returns the currently staged verified update, if any.
    pub fn staged(&self) -> Option<&StagedUpdate> {
        self.staged.as_ref()
    }

    /// Returns whether an update check is currently in flight.
    pub fn in_flight(&self) -> Option<CheckKind> {
        self.in_flight
    }

    /// Returns whether an install handoff is currently in progress.
    pub fn is_installing(&self) -> bool {
        self.installing || self.status == StatusState::Closing
    }

    /// Returns whether the banner is blocked with a staged update ready.
    pub fn is_blocked_with_staged(&self) -> bool {
        self.status == StatusState::Blocked && self.staged.is_some()
    }

    /// Returns whether "Update now" still waits for the windows. Once it
    /// replaces files it cannot be cancelled.
    pub fn can_cancel_install(&self) -> bool {
        self.installing && self.step != Some(Progress::Installing)
    }

    /// Returns the planned sleep-inclusive timestamp for the next scheduled background check.
    pub fn next_scheduled_check(&self) -> Option<Duration> {
        self.recheck.next_check()
    }

    /// Updates the display language and re-localizes any active error message.
    /// Returns `true` if the language changed.
    pub fn set_lang(&mut self, lang: Lang) -> bool {
        if self.lang == lang {
            return false;
        }
        self.lang = lang;
        if matches!(self.status, StatusState::Failed(_)) {
            if let Some(err) = &self.last_error {
                self.status = StatusState::Failed(err.message(lang));
            }
        }
        true
    }

    /// Projects the current state into `UpdateBanner` properties.
    pub fn banner_view(&self) -> BannerView {
        if self.leaving {
            return BannerView {
                phase: UpdatePhase::Closing,
                message: self.config.format_status(&StatusState::Closing, self.lang),
                version: String::new(),
                busy: true,
            };
        }
        if self.dismissed || self.status == StatusState::Idle {
            return BannerView::hidden();
        }
        if self.replaced_in_place && self.status == StatusState::RelaunchFailed {
            return BannerView {
                phase: UpdatePhase::Latest,
                message: format_manual_reopen_after_update(self.lang),
                version: String::new(),
                busy: false,
            };
        }
        let version = match &self.status {
            StatusState::Available(v) => v.clone(),
            _ => String::new(),
        };
        let busy = self.installing
            || self.in_flight == Some(CheckKind::Manual)
            || matches!(
                self.status,
                StatusState::Checking
                    | StatusState::Downloading
                    | StatusState::Waiting(_)
                    | StatusState::Closing
            );
        let message = match (&self.status, self.step, &self.stopped) {
            (StatusState::Closing, Some(step), _) => step.message(&self.config, self.lang),
            (StatusState::Blocked, _, Some(why)) => why.message(&self.config, self.lang),
            _ => self.config.format_status(&self.status, self.lang),
        };
        let phase = if self.can_cancel_install() {
            UpdatePhase::Waiting
        } else {
            status_to_phase(&self.status)
        };
        BannerView {
            phase,
            message,
            version,
            busy,
        }
    }

    /// Handles an explicit user request to check for updates (e.g. command palette or About).
    ///
    /// Never auto-installs a staged update and never starts a check while
    /// installation handoff is in progress.
    pub fn request_manual_check(&mut self, now: Duration) -> ManualCheckAction {
        if self.is_installing() || self.replaced_in_place {
            tracing::debug!(
                "ignoring manual update check while installation handoff is in progress or superseded"
            );
            return ManualCheckAction::BlockedInstalling;
        }
        if self.is_blocked_with_staged() {
            if let Some(staged) = &self.staged {
                tracing::info!(
                    version = %staged.version,
                    "restoring Available banner for already-staged update without auto-installing"
                );
                self.dismissed = false;
                self.dismissed_version = None;
                self.last_error = None;
                self.stopped = None;
                self.status = StatusState::Available(staged.version.clone());
                return ManualCheckAction::RestoredAvailable;
            }
        }
        self.dismissed = false;
        self.dismissed_version = None;
        self.startup_check_pending = false;
        self.recheck.record_manual(now);

        match self.in_flight {
            Some(CheckKind::Manual) => {
                tracing::debug!("ignoring duplicate manual update check while already in flight");
                ManualCheckAction::AlreadyInFlight
            }
            Some(CheckKind::Background) => {
                tracing::info!("promoting in-flight background update check to manual");
                self.in_flight = Some(CheckKind::Manual);
                self.last_error = None;
                self.stopped = None;
                self.status = if self.downloading {
                    StatusState::Downloading
                } else {
                    StatusState::Checking
                };
                ManualCheckAction::PromotedExisting
            }
            None => {
                self.in_flight = Some(CheckKind::Manual);
                self.downloading = false;
                self.last_error = None;
                self.stopped = None;
                self.status = StatusState::Checking;
                ManualCheckAction::StartWorker
            }
        }
    }

    /// Evaluates whether a quiet background check is due and permitted at `(now, awake)`.
    pub fn request_background_check(&mut self, now: Duration, awake_now: Duration) -> bool {
        if self.is_installing() || self.replaced_in_place {
            return false;
        }
        let is_due = self.recheck.due(now, awake_now)
            || (self.startup_check_pending && self.recheck.next_check().is_none());
        if !is_due {
            return false;
        }
        let gate = Gate {
            installed: self.installed,
            staged: self.staged.is_some(),
            busy: self.in_flight.is_some() || self.is_installing(),
            blocked: matches!(
                self.status,
                StatusState::Blocked
                    | StatusState::Paused
                    | StatusState::RelaunchFailed
                    | StatusState::Failed(_)
            ),
        };
        match self.recheck.allow_background(now, gate) {
            Ok(()) => {
                self.startup_check_pending = false;
                self.in_flight = Some(CheckKind::Background);
                self.downloading = false;
                true
            }
            Err(skip) => {
                tracing::debug!(?skip, "skipping background update check");
                false
            }
        }
    }

    /// Marks the active check as downloading a verified release payload.
    pub fn mark_downloading(&mut self) {
        if self.is_installing() {
            return;
        }
        self.downloading = true;
        if self.in_flight == Some(CheckKind::Manual) {
            self.status = StatusState::Downloading;
        }
    }

    /// Immediately cancels an active check/download on user dismiss without showing an error,
    /// preserving a normal future background recheck schedule (~`RECHECK_INTERVAL`).
    pub fn cancel_in_flight(&mut self, now: Duration, sample: u64) -> bool {
        if self.is_installing() || self.in_flight.is_none() {
            return false;
        }
        self.in_flight = None;
        self.downloading = false;
        self.startup_check_pending = false;
        self.recheck.plan(now, TransferCause::Settled, sample);
        self.last_error = None;
        self.stopped = None;
        self.dismissed = false;
        self.status = match &self.staged {
            Some(staged) => StatusState::Available(staged.version.clone()),
            None => StatusState::Idle,
        };
        true
    }

    /// Recovers synchronously when spawning the background check worker thread fails.
    pub fn check_spawn_failed(&mut self, now: Duration, sample: u64, error: UpdateError) {
        let kind = self.in_flight.take().unwrap_or(CheckKind::Manual);
        self.downloading = false;
        self.startup_check_pending = false;
        self.recheck.plan(now, TransferCause::Settled, sample);
        if self.is_installing() {
            return;
        }
        match kind {
            CheckKind::Manual => {
                self.dismissed = false;
                self.stopped = None;
                self.status = StatusState::Failed(error.message(self.lang));
                self.last_error = Some(error);
            }
            CheckKind::Background => {
                self.dismissed = false;
                self.stopped = None;
                self.last_error = None;
                self.status = match &self.staged {
                    Some(staged) => StatusState::Available(staged.version.clone()),
                    None => StatusState::Idle,
                };
            }
        }
    }

    /// Completes an in-flight check and schedules the next background recheck.
    pub fn finish_check(
        &mut self,
        now: Duration,
        sample: u64,
        result: Result<Option<StagedUpdate>, TransferError>,
    ) {
        let kind = self.in_flight.take().unwrap_or(CheckKind::Manual);
        self.downloading = false;
        self.startup_check_pending = false;
        if self.is_installing() {
            tracing::debug!("discarding late check completion while installation is in progress");
            return;
        }

        match result {
            Ok(Some(staged)) => {
                self.recheck.plan(now, TransferCause::Settled, sample);
                let version = staged.version.clone();
                let already_dismissed = kind == CheckKind::Background
                    && self.dismissed_version.as_deref() == Some(version.as_str());
                self.staged = Some(staged);
                self.last_error = None;
                self.stopped = None;
                self.status = StatusState::Available(version);
                self.dismissed = already_dismissed;
            }
            Ok(None) => {
                self.recheck.plan(now, TransferCause::Settled, sample);
                self.staged = None;
                self.last_error = None;
                self.stopped = None;
                self.dismissed_version = None;
                match kind {
                    CheckKind::Manual => {
                        self.dismissed = false;
                        self.status = StatusState::Latest;
                    }
                    CheckKind::Background => {
                        self.dismissed = false;
                        self.status = StatusState::Idle;
                    }
                }
            }
            Err(transfer_err) => {
                if transfer_err.error == UpdateError::Cancelled {
                    tracing::info!("update check cancelled cleanly");
                    self.recheck.plan(now, TransferCause::Settled, sample);
                    self.last_error = None;
                    self.stopped = None;
                    self.dismissed = false;
                    self.status = match &self.staged {
                        Some(staged) => StatusState::Available(staged.version.clone()),
                        None => StatusState::Idle,
                    };
                    return;
                }
                self.recheck.plan(now, transfer_err.cause, sample);
                if transfer_err.error == UpdateError::BackgroundPaused {
                    self.last_error = None;
                    self.stopped = None;
                    self.dismissed = false;
                    self.status = StatusState::Paused;
                    return;
                }
                match kind {
                    CheckKind::Manual => {
                        self.dismissed = false;
                        self.stopped = None;
                        self.status = StatusState::Failed(transfer_err.error.message(self.lang));
                        self.last_error = Some(transfer_err.error);
                    }
                    CheckKind::Background => {
                        // Stay completely silent when offline or unreachable on background checks.
                        self.last_error = None;
                        self.stopped = None;
                        self.dismissed = false;
                        self.status = StatusState::Idle;
                    }
                }
            }
        }
    }

    /// Begins the update of every window with the staged release. Unsaved
    /// changes are no concern here: each window, this one included, is asked.
    pub fn begin_handoff(&mut self) -> HandoffDecision {
        if self.in_flight.is_some() || self.is_installing() {
            return HandoffDecision::Busy;
        }
        let Some(staged) = self.staged.clone() else {
            return HandoffDecision::NoStagedUpdate;
        };
        self.installing = true;
        self.dismissed = false;
        self.step = None;
        self.stopped = None;
        self.last_error = None;
        self.status = StatusState::Closing;
        HandoffDecision::Proceed(staged)
    }

    /// Records what the running update waits for.
    pub fn handoff_progress(&mut self, step: Progress) {
        if self.installing {
            self.step = Some(step);
        }
    }

    /// Records why the update did not happen. The staged release is kept, so
    /// the user can try again, unless this process has been replaced.
    pub fn handoff_stopped(&mut self, why: Stopped, replaced_in_place: bool) {
        match why {
            Stopped::Failed(error) => {
                self.handoff_failed_with_replacement(error, replaced_in_place)
            }
            why => {
                self.installing = false;
                self.dismissed = false;
                self.last_error = None;
                self.stopped = Some(why);
                self.status = StatusState::Blocked;
            }
        }
    }

    /// Records a pre-replacement handoff failure without losing user state so
    /// the user can retry.
    pub fn handoff_failed(&mut self, error: UpdateError) {
        self.handoff_failed_with_replacement(error, false);
    }

    /// Records a handoff failure, distinguishing Unix post-replacement launch
    /// failure (`replaced_in_place == true`, which clears `staged` and disables
    /// further checks in the superseded process) from pre-replacement failure
    /// (`replaced_in_place == false`, which preserves retry semantics).
    pub fn handoff_failed_with_replacement(&mut self, error: UpdateError, replaced_in_place: bool) {
        self.installing = false;
        self.dismissed = false;
        self.stopped = None;
        match error {
            UpdateError::LaunchFailed(_) => {
                if replaced_in_place {
                    self.replaced_in_place = true;
                    self.staged = None;
                }
                self.last_error = None;
                self.status = StatusState::RelaunchFailed;
            }
            other => {
                self.status = StatusState::Failed(other.message(self.lang));
                self.last_error = Some(other);
            }
        }
    }

    /// Hides the banner cleanly when the user clicks Dismiss / Later.
    pub fn dismiss(&mut self) {
        if self.is_installing()
            || self.in_flight == Some(CheckKind::Manual)
            || matches!(self.status, StatusState::Closing | StatusState::Waiting(_))
        {
            return;
        }
        self.dismissed = true;
        self.stopped = None;
        match &self.status {
            StatusState::Available(v) => {
                self.dismissed_version = Some(v.clone());
            }
            StatusState::Blocked => {
                if let Some(staged) = &self.staged {
                    self.dismissed_version = Some(staged.version.clone());
                }
                self.status = StatusState::Idle;
                self.last_error = None;
            }
            _ => {
                self.status = StatusState::Idle;
                self.last_error = None;
            }
        }
    }
}

/// An update waits for this window's answer.
struct Asked(Answer);

struct UpdateState {
    model: UpdateModel,
    check_generation: u64,
    active_asked: Option<Arc<AtomicBool>>,
    active_cancelled: Option<Arc<AtomicBool>>,
    shutdown: Arc<AtomicBool>,
    /// Ends the "Update now" of this window.
    cancel_install: Arc<AtomicBool>,
    /// This window agreed to close: no edits until the update lets it go.
    installing_flag: Arc<AtomicBool>,
    active_exports: Arc<Exports>,
    /// The file that comes back after an update.
    document: Option<PathBuf>,
    backend: Arc<dyn UpdateBackend>,
}

impl UpdateState {
    fn sync_ui(&mut self, ui: &ViewerWindow) {
        self.model.set_lang(Lang::from_rtl(ui.get_rtl()));
        ui.set_update_installing(self.installing_flag.load(Ordering::SeqCst));
        let view = self.model.banner_view();
        ui.set_update_phase(view.phase);
        ui.set_update_message(view.message.as_str().into());
        ui.set_update_version(view.version.as_str().into());
        ui.set_update_busy(view.busy);
    }
}

/// Queued files or typed text that saving the document would leave out.
fn has_unapplied(ui: &ViewerWindow) -> bool {
    crate::close::has_left_out(ui)
        // Letters still being composed are in no property yet.
        || ui.get_organize_mode() && ui.get_inline_editor_focused()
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

struct UpdateRuntime {
    window: slint::Weak<ViewerWindow>,
    state: Arc<Mutex<UpdateState>>,
    spawner: WorkerSpawner,
    /// Keeps this window known to updates started in other windows.
    watch: RefCell<Option<peers::Watch>>,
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
    startup_timer: RefCell<Option<slint::Timer>>,
    recheck_timer: RefCell<Option<slint::Timer>>,
}

impl UpdateRuntime {
    fn tabs(&self) -> Option<Rc<TabSet>> {
        self.tabs.borrow().upgrade()
    }

    fn shutdown(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.shutdown.store(true, Ordering::SeqCst);
            state.check_generation = state.check_generation.wrapping_add(1);
            if let Some(cancelled) = state.active_cancelled.take() {
                cancelled.store(true, Ordering::SeqCst);
            }
            state.active_asked = None;
            state.cancel_install.store(true, Ordering::SeqCst);
            log_update_event(
                state.model.config().log_file.as_deref(),
                "INFO",
                "shutdown",
                "cancelling any active update worker on shutdown",
            );
        }
        *self.startup_timer.borrow_mut() = None;
        *self.recheck_timer.borrow_mut() = None;
        self.asked_timer.stop();
        self.asked.take();
        self.watch.take();
    }

    /// Register this window for updates of the app, once.
    fn initiator(self: &Rc<Self>) -> Option<Initiator> {
        let mut watch = self.watch.borrow_mut();
        if watch.is_none() {
            let config = self.state.lock().ok()?.model.config().clone();
            let weak = Rc::downgrade(self);
            *watch = Some(peers::watch(&config, move |request| {
                if let Some(rt) = weak.upgrade() {
                    rt.answer_update(request);
                }
            }));
        }
        watch.as_ref().map(peers::Watch::initiator)
    }

    /// An update, started here or in another window, wants to close this one.
    fn answer_update(self: &Rc<Self>, request: Request) {
        match request {
            Request::Prepare(answer) => {
                *self.asked.borrow_mut() = Some(Asked(answer));
                self.shown.set(false);
                self.held.set(false);
                self.consider();
                if self.asked.borrow().is_some() {
                    let weak = Rc::downgrade(self);
                    let often = Duration::from_millis(100);
                    self.asked_timer
                        .start(slint::TimerMode::Repeated, often, move || {
                            if let Some(rt) = weak.upgrade() {
                                rt.consider();
                            }
                        });
                }
            }
            Request::Release => {
                self.refuse_update();
                if let Some(list) = self.kept.take() {
                    let _ = fs::remove_file(list);
                }
                if let Some(tabs) = self.tabs() {
                    tabs.stay_after_update();
                }
                self.freeze(false);
            }
            Request::Close => self.leave("closing for an update started in another window"),
        }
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
        let exporting = self
            .state
            .lock()
            .is_ok_and(|state| state.active_exports.busy());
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
        let changes = !let_go && (ui.get_dirty() || self.stuck.get());
        if !changes && (let_go || !has_unapplied(&ui)) {
            // The other tabs come one at a time. The timer asks about the one that shows now.
            question.set_open(false);
            match tabs.as_ref().map_or(NextTab::None, |tabs| tabs.show_next_for_update()) {
                NextTab::None => self.agree_to_update(),
                NextTab::Shown => {}
                // The window says why. Other windows must not wait for an answer to nothing.
                NextTab::Stuck => self.refuse_update(),
            }
            return;
        }
        // The answer is about the update, also when closing the tab had asked before.
        ui.global::<Tabs>().set_closing_tab(false);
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
                    let file = self
                        .state
                        .lock()
                        .ok()
                        .and_then(|state| state.document.clone());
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
        let folder = {
            let state = self.state.lock().ok()?;
            state.model.config().staging_dir.join(TABS_FOLDER)
        };
        match write_left(&folder, &left) {
            Ok(list) => {
                self.kept.replace(Some(list.clone()));
                Some((list, String::new()))
            }
            Err(error) => {
                tracing::warn!(%error, "could not keep the list of tabs for the update");
                // The window that comes back says that others are missing.
                let next_time = if left.window.ends_with(NEXT_TIME) { NEXT_TIME } else { "" };
                let place = if place.is_empty() { &left.window } else { &place };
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
        let Some(ui) = self.window.upgrade() else {
            return;
        };
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let was = state.installing_flag.swap(frozen, Ordering::SeqCst);
        state.model.leaving = frozen && !state.model.is_installing();
        state.sync_ui(&ui);
        drop(state);
        if was && !frozen {
            ui.invoke_focus_viewer();
        }
    }

    fn is_frozen(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.installing_flag.load(Ordering::SeqCst))
    }

    /// The user closes the window. That also answers an update that waits for it. Only the
    /// window that runs the update has to stay until it is over.
    fn may_close(&self) -> bool {
        self.refuse_update();
        let Ok(state) = self.state.lock() else {
            return true;
        };
        let frozen = state.installing_flag.load(Ordering::SeqCst);
        if frozen && state.model.is_installing() && !state.shutdown.load(Ordering::SeqCst) {
            log_update_event(
                state.model.config().log_file.as_deref(),
                "INFO",
                "close_blocked_installing",
                "the window stays until its update is over",
            );
            return false;
        }
        true
    }

    /// Close the window without asking anything.
    fn leave(&self, why: &str) {
        if let Ok(state) = self.state.lock() {
            let log_file = state.model.config().log_file.clone();
            log_update_event(log_file.as_deref(), "INFO", "handoff_succeeded", why);
            state.shutdown.store(true, Ordering::SeqCst);
        }
        if let Some(ui) = self.window.upgrade() {
            let _ = ui.hide();
        }
        let _ = slint::quit_event_loop();
    }

    fn spawn_check(&self, kind: CheckKind) {
        let (config, gen, asked, check_cancelled, shutdown, backend, weak_win, weak_state) = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            state.check_generation = state.check_generation.wrapping_add(1);
            let gen = state.check_generation;
            let asked = Arc::new(AtomicBool::new(kind == CheckKind::Manual));
            let check_cancelled = Arc::new(AtomicBool::new(false));
            state.active_asked = Some(asked.clone());
            state.active_cancelled = Some(check_cancelled.clone());
            (
                state.model.config().clone(),
                gen,
                asked,
                check_cancelled,
                state.shutdown.clone(),
                state.backend.clone(),
                self.window.clone(),
                Arc::downgrade(&self.state),
            )
        };

        let spawn_asked = Arc::clone(&asked);
        let spawn_cancelled = Arc::clone(&check_cancelled);
        let spawn_res = (self.spawner)(
            "wathaeq-update-check",
            Box::new(move || {
                let _span = tracing::info_span!(
                    "wathaeq_update_check",
                    kind = ?kind,
                    gen,
                    version = %config.current_version
                )
                .entered();
                if shutdown.load(Ordering::SeqCst) {
                    tracing::debug!("update check cancelled before start (shutdown)");
                    return;
                }
                let result = if check_cancelled.load(Ordering::SeqCst) {
                    Err(TransferError {
                        error: UpdateError::Cancelled,
                        cause: TransferCause::Stalled,
                    })
                } else {
                    log_update_event(
                        config.log_file.as_deref(),
                        "INFO",
                        "check_started",
                        &format!(
                            "kind={kind:?} gen={gen} current_version={}",
                            config.current_version
                        ),
                    );
                    backend.check_and_stage(&config, &asked, &check_cancelled)
                };

                if shutdown.load(Ordering::SeqCst) {
                    tracing::debug!("update check dropped after window shutdown");
                    return;
                }

                let now = clock();
                let sample = random_sample();
                let _ = weak_win.upgrade_in_event_loop(move |ui| {
                    if let Some(state_arc) = weak_state.upgrade() {
                        if let Ok(mut state) = state_arc.lock() {
                            if state.shutdown.load(Ordering::SeqCst)
                                || state.check_generation != gen
                                || check_cancelled.load(Ordering::SeqCst)
                            {
                                log_update_event(
                                    state.model.config().log_file.as_deref(),
                                    "INFO",
                                    "check_stale_discarded",
                                    &format!(
                                        "gen={gen} active_gen={} cancelled={}",
                                        state.check_generation,
                                        check_cancelled.load(Ordering::SeqCst)
                                    ),
                                );
                                return;
                            }
                            if state
                                .active_asked
                                .as_ref()
                                .is_some_and(|a| Arc::ptr_eq(a, &asked))
                            {
                                state.active_asked = None;
                            }
                            if state
                                .active_cancelled
                                .as_ref()
                                .is_some_and(|c| Arc::ptr_eq(c, &check_cancelled))
                            {
                                state.active_cancelled = None;
                            }
                            let log_file = state.model.config().log_file.clone();
                            match &result {
                                Ok(Some(staged)) => {
                                    log_update_event(
                                        log_file.as_deref(),
                                        "INFO",
                                        "check_staged",
                                        &format!("version={}", staged.version),
                                    );
                                }
                                Ok(None) => {
                                    log_update_event(
                                        log_file.as_deref(),
                                        "INFO",
                                        "check_latest",
                                        "up to date",
                                    );
                                }
                                Err(err) if err.error == UpdateError::Cancelled => {
                                    log_update_event(
                                        log_file.as_deref(),
                                        "INFO",
                                        "check_cancelled",
                                        "cooperative cancellation",
                                    );
                                }
                                Err(err) => {
                                    log_update_event(
                                        log_file.as_deref(),
                                        "WARN",
                                        "check_failed",
                                        &format!("error={} cause={:?}", err.error, err.cause),
                                    );
                                }
                            }
                            state.model.finish_check(now, sample, result);
                            state.sync_ui(&ui);
                        }
                    }
                });
            }),
        );

        if let Err(err) = spawn_res {
            if let Ok(mut state) = self.state.lock() {
                state.check_generation = state.check_generation.wrapping_add(1);
                if state
                    .active_asked
                    .as_ref()
                    .is_some_and(|a| Arc::ptr_eq(a, &spawn_asked))
                {
                    state.active_asked = None;
                }
                if state
                    .active_cancelled
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, &spawn_cancelled))
                {
                    state.active_cancelled = None;
                }
                let log_file = state.model.config().log_file.clone();
                log_update_event(
                    log_file.as_deref(),
                    "ERROR",
                    "check_spawn_failed",
                    &format!("kind={kind:?} gen={gen} error={err}"),
                );
                state.model.check_spawn_failed(
                    clock(),
                    random_sample(),
                    UpdateError::Io(err.to_string()),
                );
                if let Some(ui) = self.window.upgrade() {
                    state.sync_ui(&ui);
                }
            } else if let Some(ui) = self.window.upgrade() {
                ui.set_update_busy(false);
            }
        }
    }

    fn trigger_manual_check(&self) {
        let action = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            let action = state.model.request_manual_check(clock());
            let log_file = state.model.config().log_file.clone();
            match action {
                ManualCheckAction::BlockedInstalling => {
                    log_update_event(
                        log_file.as_deref(),
                        "INFO",
                        "manual_check_rejected",
                        "installation handoff in progress",
                    );
                    return;
                }
                ManualCheckAction::RestoredAvailable => {
                    log_update_event(
                        log_file.as_deref(),
                        "INFO",
                        "manual_check_restored_available",
                        "restored staged update banner without auto-installing",
                    );
                }
                ManualCheckAction::PromotedExisting => {
                    if let Some(asked) = &state.active_asked {
                        asked.store(true, Ordering::SeqCst);
                    }
                }
                ManualCheckAction::StartWorker | ManualCheckAction::AlreadyInFlight => {}
            }
            if let Some(ui) = self.window.upgrade() {
                state.sync_ui(&ui);
            }
            action
        };
        if action == ManualCheckAction::StartWorker {
            self.spawn_check(CheckKind::Manual);
        }
    }

    fn trigger_retry(self: &Rc<Self>) {
        let retry_install = {
            let Ok(state) = self.state.lock() else {
                return;
            };
            if state.model.is_installing() {
                log_update_event(
                    state.model.config().log_file.as_deref(),
                    "INFO",
                    "banner_retry_rejected",
                    "installation handoff in progress",
                );
                return;
            }
            state.model.is_blocked_with_staged()
        };
        if retry_install {
            self.trigger_install();
        } else {
            self.trigger_manual_check();
        }
    }

    fn trigger_background_tick(&self) {
        let start = {
            let Ok(mut state) = self.state.try_lock() else {
                return;
            };
            if state.shutdown.load(Ordering::SeqCst) {
                return;
            }
            state.model.request_background_check(clock(), awake())
        };
        if start {
            self.spawn_check(CheckKind::Background);
        }
    }

    fn trigger_install(self: &Rc<Self>) {
        let Some(ui) = self.window.upgrade() else {
            return;
        };
        // Another window's update is already waiting for this one.
        if self.is_frozen() || self.asked.borrow().is_some() {
            return;
        }
        let Some(initiator) = self.initiator() else {
            return;
        };
        let lang = Lang::from_rtl(ui.get_rtl());
        let (staged, config, cancel, shutdown, backend) = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            state.model.set_lang(lang);
            let log_file = state.model.config().log_file.clone();
            let staged = match state.model.begin_handoff() {
                HandoffDecision::Proceed(staged) => staged,
                HandoffDecision::Busy => {
                    log_update_event(
                        log_file.as_deref(),
                        "INFO",
                        "handoff_duplicate_rejected",
                        "check or installation handoff already in progress",
                    );
                    return;
                }
                HandoffDecision::NoStagedUpdate => return,
            };
            state.cancel_install = Arc::new(AtomicBool::new(false));
            log_update_event(
                log_file.as_deref(),
                "INFO",
                "handoff_started",
                &format!("version={}", staged.version),
            );
            state.sync_ui(&ui);
            (
                staged,
                state.model.config().clone(),
                state.cancel_install.clone(),
                state.shutdown.clone(),
                state.backend.clone(),
            )
        };

        let weak_win = self.window.clone();
        let weak_state = Arc::downgrade(&self.state);
        let version = staged.version.clone();
        let spawn_res = (self.spawner)(
            "wathaeq-update-handoff",
            Box::new(move || {
                let _span = tracing::info_span!(
                    "wathaeq_update_handoff",
                    version = %staged.version,
                    target = %staged.target
                )
                .entered();
                let mut progress = |step| {
                    let weak_state = weak_state.clone();
                    let _ = weak_win.upgrade_in_event_loop(move |ui| {
                        if let Some(state) = weak_state.upgrade() {
                            if let Ok(mut state) = state.lock() {
                                state.model.handoff_progress(step);
                                state.sync_ui(&ui);
                            }
                        }
                    });
                };
                let result =
                    backend.install(&initiator, &staged, lang, &cancel, &mut progress, &|| {
                        check_install_dir(&config.install_dir)
                    });
                match result {
                    Ok(handoff) => {
                        // Setup waits for this process and opens the new version.
                        handoff.accepted();
                        log_update_event(
                            config.log_file.as_deref(),
                            "INFO",
                            "handoff_succeeded",
                            &format!("version={} closing window cleanly", staged.version),
                        );
                        shutdown.store(true, Ordering::SeqCst);
                        let _ = weak_win.upgrade_in_event_loop(|ui| {
                            let _ = ui.hide();
                            let _ = slint::quit_event_loop();
                        });
                    }
                    Err(why) => {
                        log_update_event(
                            config.log_file.as_deref(),
                            "WARN",
                            "handoff_stopped",
                            &format!("version={} reason={why:?}", staged.version),
                        );
                        let in_place = backend.handoff_replaces_in_place();
                        let _ = weak_win.upgrade_in_event_loop(move |ui| {
                            if let Some(state) = weak_state.upgrade() {
                                if let Ok(mut state) = state.lock() {
                                    // Editing starts again when the update lets go of this
                                    // window, which is `Request::Release`.
                                    state.model.handoff_stopped(why, in_place);
                                    state.sync_ui(&ui);
                                }
                            }
                        });
                    }
                }
            }),
        );
        if let Err(err) = spawn_res {
            if let Ok(mut state) = self.state.lock() {
                let log_file = state.model.config().log_file.clone();
                log_update_event(
                    log_file.as_deref(),
                    "ERROR",
                    "handoff_spawn_failed",
                    &format!("version={version} error={err}"),
                );
                state
                    .model
                    .handoff_failed(UpdateError::LaunchFailed(err.to_string()));
                state.sync_ui(&ui);
            }
        }
    }

    fn trigger_dismiss(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.model.can_cancel_install() {
            state.cancel_install.store(true, Ordering::SeqCst);
            return;
        }
        if state.model.is_installing() {
            log_update_event(
                state.model.config().log_file.as_deref(),
                "INFO",
                "dismiss_rejected_installing",
                "cannot dismiss banner while installation handoff is closing the app",
            );
            return;
        }
        if state.model.in_flight().is_some() {
            // Invalidate generation AND set cooperative cancellation so any completion
            // already queued on the event loop before dismiss is strictly rejected.
            state.check_generation = state.check_generation.wrapping_add(1);
            if let Some(cancelled) = state.active_cancelled.take() {
                cancelled.store(true, Ordering::SeqCst);
            }
            state.active_asked = None;
            state.model.cancel_in_flight(clock(), random_sample());
            log_update_event(
                state.model.config().log_file.as_deref(),
                "INFO",
                "user_cancelled_check",
                &format!(
                    "signalled cooperative cancellation and bumped check_generation={}",
                    state.check_generation
                ),
            );
            if let Some(ui) = self.window.upgrade() {
                state.sync_ui(&ui);
            }
            return;
        }
        tracing::info!("dismissing update banner");
        state.model.dismiss();
        if let Some(ui) = self.window.upgrade() {
            state.sync_ui(&ui);
        }
    }
}

impl Drop for UpdateRuntime {
    fn drop(&mut self) {
        self.shutdown();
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
    state: Option<Arc<Mutex<UpdateState>>>,
}

impl WindowUpdaterBinding {
    /// `path` is what this window shows, and what comes back after an update.
    pub(crate) fn document_is(&self, path: PathBuf) {
        if let Some(state) = &self.state {
            if let Ok(mut state) = state.lock() {
                state.document = Some(path);
            }
        }
    }

    /// The user opened this file by hand: an earlier update must not open it a second time.
    pub(crate) fn opened_by_hand(&self, path: &Path) {
        if let Some(state) = &self.state {
            if let Ok(state) = state.lock() {
                let config = state.model.config();
                reopen::opened(config, path);
                for list in take_from_lists(&config.staging_dir.join(TABS_FOLDER), path) {
                    reopen::opened(config, &list);
                }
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
            _paper: next::<i32>(p)
                .filter(|id| id.checked_abs().and_then(maktab_kit::paper::theme).is_some())?,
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
    folder.symlink_metadata().is_ok_and(|m| m.is_dir() && !is_symlink_or_reparse(&m))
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
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let name = format!("{}-{}.{TABS_LIST}", std::process::id(), now.as_nanos());
    let list = folder.join(name);
    wathaeq_core::write_atomic(&list, &data)?;
    Ok(list)
}

/// Whether this is a list of tabs, and not a document.
fn is_list(file: &Path) -> bool {
    file.extension().is_some_and(|e| e == TABS_LIST)
        && file.parent().and_then(Path::file_name).is_some_and(|f| f == TABS_FOLDER)
}

fn read_list(file: &Path) -> Option<Left> {
    use maktab_kit::update::owned_tree::is_symlink_or_reparse;
    let usual = |m: fs::Metadata| m.is_file() && !is_symlink_or_reparse(&m);
    if !own_folder(file.parent()?) || !file.symlink_metadata().is_ok_and(usual) {
        return None;
    }
    let mut data = Vec::new();
    fs::File::open(file).ok()?.take(MOST_LIST + 1).read_to_end(&mut data).ok()?;
    if data.len() as u64 > MOST_LIST {
        return None;
    }
    let mut parts = data.split(|b| *b == 0);
    let mut text = || parts.next().and_then(|t| std::str::from_utf8(t).ok());
    let current = text()?.parse().ok()?;
    let window = text()?.to_owned();
    let mut files = Vec::new();
    while let (Some(path), Some(place)) = (parts.next(), parts.next()) {
        files.push((bytes_path(path)?, std::str::from_utf8(place).ok()?.to_owned()));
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

    let (config, installed, active_doc_path, backend): (
        UpdateConfig,
        bool,
        Option<PathBuf>,
        Arc<dyn UpdateBackend>,
    ) = match setup {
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
            if let Err(err) = recover_interrupted_install(&config.install_dir, &config.app_name) {
                tracing::warn!(error = %err, "failed to recover interrupted install backup");
            }
            let installed = current_exe_is_installed(&config.install_dir);
            (
                config,
                installed,
                active_doc_path,
                Arc::new(ProductionUpdateBackend),
            )
        }
        UpdaterSetup::Custom {
            config,
            installed,
            active_doc_path,
            backend,
        } => (*config, installed, active_doc_path, backend),
    };

    let lang = Lang::from_rtl(ui.get_rtl());

    let state = Arc::new(Mutex::new(UpdateState {
        model: UpdateModel::new(config, installed, lang),
        check_generation: 0,
        active_asked: None,
        active_cancelled: None,
        shutdown: Arc::new(AtomicBool::new(false)),
        cancel_install: Arc::new(AtomicBool::new(false)),
        installing_flag: Arc::clone(&installing_flag),
        active_exports: Arc::clone(&active_exports),
        document: active_doc_path,
        backend,
    }));

    let tabs = SharedTabs::default();
    let runtime = Rc::new(UpdateRuntime {
        window: ui.as_weak(),
        state: Arc::clone(&state),
        spawner,
        watch: RefCell::new(None),
        tabs: Rc::clone(&tabs),
        kept: RefCell::new(None),
        stuck: Cell::new(false),
        asked: RefCell::new(None),
        shown: Cell::new(false),
        held: Cell::new(false),
        asked_timer: slint::Timer::default(),
        startup_timer: RefCell::new(None),
        recheck_timer: RefCell::new(None),
    });

    if installed {
        // Updates look only for windows started from the install folder.
        let _ = runtime.initiator();
        // Silent background check ~5s after startup.
        let startup = slint::Timer::default();
        let weak_rt = Rc::downgrade(&runtime);
        startup.start(
            slint::TimerMode::SingleShot,
            STARTUP_CHECK_DELAY,
            move || {
                if let Some(rt) = weak_rt.upgrade() {
                    rt.trigger_background_tick();
                }
            },
        );
        *runtime.startup_timer.borrow_mut() = Some(startup);

        // Ongoing 60s tick driving Maktab-Kit's 4h cadence, offline backoff, and sleep-wake.
        let recheck = slint::Timer::default();
        let weak_rt = Rc::downgrade(&runtime);
        recheck.start(slint::TimerMode::Repeated, RECHECK_TICK, move || {
            if let Some(rt) = weak_rt.upgrade() {
                rt.trigger_background_tick();
            }
        });
        *runtime.recheck_timer.borrow_mut() = Some(recheck);
    }

    let rt = Rc::clone(&runtime);
    ui.on_check_updates(move || rt.trigger_manual_check());
    let rt = Rc::clone(&runtime);
    ui.on_retry_update(move || rt.trigger_retry());
    let rt = Rc::clone(&runtime);
    ui.on_install_update(move || rt.trigger_install());
    let rt = Rc::clone(&runtime);
    ui.on_dismiss_update(move || rt.trigger_dismiss());

    // Keep update banner messages synchronized whenever UI language flips in any mode.
    let weak_rt = Rc::downgrade(&runtime);
    ui.on_update_lang_changed(move |rtl| {
        if let Some(rt) = weak_rt.upgrade() {
            if let Ok(mut st) = rt.state.try_lock() {
                if st.model.set_lang(Lang::from_rtl(rtl)) {
                    if let Some(win) = rt.window.upgrade() {
                        st.sync_ui(&win);
                    }
                }
            }
        }
    });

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
        state: Some(state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use maktab_kit::update::{
        build_windows_setup_args_for_options, ReleaseAsset, WindowsHandoffOptions, RECHECK_FLOOR,
        RECHECK_INTERVAL, RECHECK_JITTER,
    };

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

    fn test_config() -> UpdateConfig {
        let key = parse_release_public_key(RELEASE_PUB_HEX).unwrap();
        let mut cfg = UpdateConfig::with_dirs(
            APP_NAME,
            APP_NAME_AR,
            "0.1.6",
            "https://github.com/Hamza-Labs-Core/Wathaeq/releases/latest/download/release.json",
            key,
            PathBuf::from("/tmp/wathaeq-install"),
            PathBuf::from("/tmp/wathaeq-staging"),
        );
        cfg.authenticode_policy = AuthenticodePolicy::RequireValid;
        cfg
    }

    #[test]
    fn a_list_of_tabs_is_read_once_and_only_from_its_own_folder() {
        let root = std::env::temp_dir().join(format!("wathaeq-lists-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let folder = root.join(TABS_FOLDER);
        let file = |name: &str| std::path::absolute(root.join(name)).unwrap();
        let left = Left {
            window: "1 0".into(),
            files: vec![(file("a.pdf"), "2 0".into()), (file("عقد.pdf"), String::new())],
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
        assert_eq!(take_from_lists(&folder, &file("عقد.pdf")), std::slice::from_ref(&list));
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

    #[test]
    fn manual_up_to_date_shows_bilingual_status_while_auto_stays_silent() {
        let mut auto_model = UpdateModel::new(test_config(), true, Lang::En);
        assert!(auto_model.request_background_check(Duration::from_secs(5), Duration::from_secs(5)));
        assert_eq!(auto_model.banner_view().phase, UpdatePhase::Idle);
        auto_model.finish_check(Duration::from_secs(6), 0, Ok(None));
        assert_eq!(*auto_model.status(), StatusState::Idle);
        assert_eq!(auto_model.banner_view().phase, UpdatePhase::Idle);
        assert!(auto_model.banner_view().message.is_empty());

        let mut manual_model = UpdateModel::new(test_config(), false, Lang::En);
        assert_eq!(
            manual_model.request_manual_check(Duration::from_secs(10)),
            ManualCheckAction::StartWorker
        );
        assert_eq!(manual_model.banner_view().phase, UpdatePhase::Checking);
        assert!(manual_model.banner_view().busy);
        manual_model.finish_check(Duration::from_secs(11), 0, Ok(None));
        assert_eq!(*manual_model.status(), StatusState::Latest);
        let en_view = manual_model.banner_view();
        assert_eq!(en_view.phase, UpdatePhase::Latest);
        assert_eq!(en_view.message, "You have the latest version.");
        assert!(!en_view.busy);

        manual_model.set_lang(Lang::Ar);
        let ar_view = manual_model.banner_view();
        assert_eq!(ar_view.phase, UpdatePhase::Latest);
        assert_eq!(ar_view.message, "لديك أحدث إصدار.");
    }

    #[test]
    fn auto_offline_error_is_silent_and_manual_error_can_retry() {
        let mut bg = UpdateModel::new(test_config(), true, Lang::En);
        assert!(bg.request_background_check(Duration::from_secs(5), Duration::from_secs(5)));
        bg.finish_check(
            Duration::from_secs(6),
            0,
            Err(TransferError {
                error: UpdateError::Network("offline".into()),
                cause: TransferCause::Offline,
            }),
        );
        assert_eq!(bg.banner_view().phase, UpdatePhase::Idle);
        assert!(bg.banner_view().message.is_empty());

        let mut manual = UpdateModel::new(test_config(), false, Lang::En);
        assert_eq!(
            manual.request_manual_check(Duration::from_secs(10)),
            ManualCheckAction::StartWorker
        );
        manual.finish_check(
            Duration::from_secs(12),
            0,
            Err(TransferError {
                error: UpdateError::Network("offline".into()),
                cause: TransferCause::Offline,
            }),
        );
        let err_en = manual.banner_view();
        assert_eq!(err_en.phase, UpdatePhase::Failed);
        assert!(err_en
            .message
            .contains("Could not reach the update server."));
        assert!(!err_en.busy);

        manual.set_lang(Lang::Ar);
        let err_ar = manual.banner_view();
        assert_eq!(err_ar.phase, UpdatePhase::Failed);
        assert!(err_ar.message.contains("تعذّر الوصول إلى خادم التحديثات."));

        assert_eq!(
            manual.request_manual_check(Duration::from_secs(20)),
            ManualCheckAction::StartWorker
        );
        assert_eq!(manual.banner_view().phase, UpdatePhase::Checking);
    }

    #[test]
    fn an_update_waits_installs_and_can_be_tried_again() {
        let mut model = UpdateModel::new(test_config(), true, Lang::En);
        assert_eq!(model.begin_handoff(), HandoffDecision::NoStagedUpdate);
        assert_eq!(
            model.request_manual_check(Duration::from_secs(5)),
            ManualCheckAction::StartWorker
        );
        assert_eq!(model.begin_handoff(), HandoffDecision::Busy);
        let staged = sample_staged("0.2.0");
        model.finish_check(Duration::from_secs(6), 0, Ok(Some(staged.clone())));
        assert_eq!(model.banner_view().phase, UpdatePhase::Available);
        assert_eq!(model.banner_view().message, "Wathaeq 0.2.0 is available.");

        // While the windows are asked it can be cancelled.
        assert_eq!(model.begin_handoff(), HandoffDecision::Proceed(staged));
        assert!(model.is_installing() && model.can_cancel_install());
        model.handoff_progress(Progress::Asking);
        let asking = model.banner_view();
        assert_eq!(asking.phase, UpdatePhase::Waiting);
        assert_eq!(asking.message, "Checking the other Wathaeq windows…");
        assert!(asking.busy);

        // A cancelled one says so, and a manual check offers it again without installing.
        model.handoff_stopped(Stopped::Cancelled, false);
        assert!(!model.is_installing());
        assert_eq!(model.banner_view().phase, UpdatePhase::Blocked);
        assert_eq!(model.banner_view().message, "The update was canceled.");
        model.set_lang(Lang::Ar);
        assert_eq!(model.banner_view().message, "أُلغي التحديث.");
        assert_eq!(
            model.request_manual_check(Duration::from_secs(10)),
            ManualCheckAction::RestoredAvailable
        );
        assert_eq!(model.banner_view().phase, UpdatePhase::Available);
        assert!(!model.is_installing());

        // Once files are replaced, checks and dismiss are rejected.
        assert!(matches!(model.begin_handoff(), HandoffDecision::Proceed(_)));
        model.handoff_progress(Progress::Installing);
        assert!(!model.can_cancel_install());
        assert_eq!(model.banner_view().phase, UpdatePhase::Closing);
        assert_eq!(
            model.request_manual_check(Duration::from_secs(15)),
            ManualCheckAction::BlockedInstalling
        );
        let later = Duration::from_secs(15) + RECHECK_FLOOR + Duration::from_secs(10);
        assert!(!model.request_background_check(later, later));
        model.dismiss();
        assert_eq!(model.banner_view().phase, UpdatePhase::Closing);

        // A window that closes for another one's update says why it is frozen.
        let mut other = UpdateModel::new(test_config(), true, Lang::En);
        other.leaving = true;
        assert_eq!(other.banner_view().phase, UpdatePhase::Closing);
        assert_eq!(
            other.banner_view().message,
            "Closing Wathaeq to finish the update…"
        );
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

    #[test]
    fn cancelling_initial_check_preserves_scheduled_recheck_for_session() {
        // 1. Cancel initial startup background check via cancel_in_flight.
        let mut model = UpdateModel::new(test_config(), true, Lang::En);
        let t0 = Duration::from_secs(5);
        assert!(model.request_background_check(t0, t0));
        assert!(model.cancel_in_flight(t0 + Duration::from_secs(1), 0));
        assert_eq!(model.in_flight(), None);
        let next = model
            .next_scheduled_check()
            .expect("cancelling initial check must schedule a future recheck");
        let min_expected = t0 + Duration::from_secs(1) + RECHECK_INTERVAL - RECHECK_JITTER;
        let max_expected = t0 + Duration::from_secs(1) + RECHECK_INTERVAL + RECHECK_JITTER;
        assert!(
            next >= min_expected && next <= max_expected,
            "next={next:?} expected in [{min_expected:?}, {max_expected:?}]"
        );
        assert!(!model.request_background_check(
            next - Duration::from_secs(1),
            next - Duration::from_secs(1)
        ));
        assert!(
            model.request_background_check(next, next),
            "scheduled background check must still fire later in the session"
        );

        // 2. Cancel initial check via cooperative Cancelled completion.
        let mut model2 = UpdateModel::new(test_config(), true, Lang::En);
        assert_eq!(
            model2.request_manual_check(t0),
            ManualCheckAction::StartWorker
        );
        model2.finish_check(
            t0 + Duration::from_secs(2),
            0,
            Err(TransferError {
                error: UpdateError::Cancelled,
                cause: TransferCause::Stalled,
            }),
        );
        let next2 = model2
            .next_scheduled_check()
            .expect("cooperative cancel must preserve future scheduled recheck");
        assert!(next2 >= t0 + Duration::from_secs(2) + RECHECK_INTERVAL - RECHECK_JITTER);
        assert!(model2.request_background_check(next2, next2));
    }

    #[test]
    fn check_and_handoff_spawn_failure_model_recovery() {
        let mut model = UpdateModel::new(test_config(), true, Lang::En);
        let t0 = Duration::from_secs(10);
        assert_eq!(
            model.request_manual_check(t0),
            ManualCheckAction::StartWorker
        );
        model.check_spawn_failed(
            t0 + Duration::from_secs(1),
            0,
            UpdateError::Io("EAGAIN".into()),
        );
        assert_eq!(model.in_flight(), None);
        assert!(!model.banner_view().busy);
        assert_eq!(model.banner_view().phase, UpdatePhase::Failed);
        assert!(model.next_scheduled_check().is_some());

        // Retry succeeds and stages update, then handoff spawn failure unfreezes cleanly.
        assert_eq!(
            model.request_manual_check(t0 + Duration::from_secs(2)),
            ManualCheckAction::StartWorker
        );
        model.finish_check(
            t0 + Duration::from_secs(3),
            0,
            Ok(Some(sample_staged("0.2.0"))),
        );
        assert!(matches!(
            model.begin_handoff(),
            HandoffDecision::Proceed(_)
        ));
        assert!(model.is_installing());
        model.handoff_failed(UpdateError::LaunchFailed("spawn EAGAIN".into()));
        assert!(!model.is_installing());
        assert!(!model.banner_view().busy);
        assert_eq!(model.banner_view().phase, UpdatePhase::RelaunchFailed);
        // Pre-replacement spawn failure preserves staged so the user can retry.
        assert!(model.staged().is_some());
        assert!(matches!(
            model.begin_handoff(),
            HandoffDecision::Proceed(_)
        ));
    }

    #[test]
    fn a_failed_restart_after_replacement_clears_the_staged_update() {
        let backend = ProductionUpdateBackend;
        assert_eq!(backend.handoff_replaces_in_place(), cfg!(not(windows)));

        // Unix post-replacement LaunchFailed clears staged and disables further checks.
        let t0 = Duration::from_secs(10);
        let mut unix_model = UpdateModel::new(test_config(), true, Lang::En);
        assert_eq!(
            unix_model.request_manual_check(t0 + Duration::from_secs(5)),
            ManualCheckAction::StartWorker
        );
        unix_model.finish_check(
            t0 + Duration::from_secs(6),
            0,
            Ok(Some(sample_staged("0.3.0"))),
        );
        assert!(matches!(
            unix_model.begin_handoff(),
            HandoffDecision::Proceed(_)
        ));
        unix_model
            .handoff_failed_with_replacement(UpdateError::LaunchFailed("exec failed".into()), true);
        assert!(!unix_model.is_installing());
        assert!(unix_model.staged().is_none());
        assert!(!unix_model.is_blocked_with_staged());
        // Post-replacement relaunch failure presents a dismissible manual-reopen
        // notice (UpdatePhase::Latest, no Retry button) rather than RelaunchFailed.
        let unix_banner = unix_model.banner_view();
        assert_eq!(unix_banner.phase, UpdatePhase::Latest);
        assert!(
            unix_banner.message.contains("reopen"),
            "{}",
            unix_banner.message
        );
        assert!(!unix_banner.busy);
        unix_model.dismiss();
        assert_eq!(unix_model.banner_view().phase, UpdatePhase::Idle);
        assert_eq!(
            unix_model.begin_handoff(),
            HandoffDecision::NoStagedUpdate
        );
        assert_eq!(
            unix_model.request_manual_check(t0 + Duration::from_secs(10)),
            ManualCheckAction::BlockedInstalling
        );
        assert!(!unix_model
            .request_background_check(Duration::from_secs(100_000), Duration::from_secs(100_000)));
    }
}
