// SPDX-License-Identifier: MPL-2.0
//! Signed in-app self-update controller for Wathaeq (وثائق), built on `maktab_kit::update`.
//!
//! Connects `ViewerWindow` through a single production binding path to:
//! - Quiet background checks (~5s after startup for installed builds, then `Recheck` schedule)
//! - Manual "Check for updates" from the command palette and About dialog in all window modes
//! - Full mutation/dialog/close freeze during async installer handoff + pre-exit revalidation
//! - Install-directory guards preventing user PDFs/exports from living inside the managed
//!   installation folder that updates replace atomically.

use crate::{UpdatePhase, ViewerWindow};
use maktab_kit::update::{
    awake, clock, decode_hex, default_install_dir, random_sample, recover_interrupted_install,
    verifying_key_from_bytes, AuthenticodePolicy, Gate, Lang, Recheck, StagedUpdate, StatusState,
    TransferCause, TransferError, UpdateConfig, UpdateError, Updater, RECHECK_TICK,
};
pub use maktab_kit::update::{path_is_inside_dir, scan_install_dir_safety, InstallDirSafety};
use slint::{CloseRequestResponse, ComponentHandle, Model};
use std::{
    cell::RefCell,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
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

/// Reason why install handoff was blocked safely.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockReason {
    /// Active document has unsaved edits, queued merges, open password dialog,
    /// active inline edit, or running background export.
    DirtyOrBusy,
    /// Active or saved PDF resides inside the managed Wathaeq installation directory
    /// that an in-app update replaces.
    InsideInstallDir,
}

/// Outcome of requesting an install handoff for the currently staged update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandoffDecision {
    /// Safe to hand off the staged update to the platform installer.
    Proceed(StagedUpdate),
    /// The active document has unsaved edits, an open password dialog, or a running export.
    BlockedDirty,
    /// An open or saved PDF resides inside the managed install directory.
    BlockedInstallDir,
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

    /// Executes the platform installer handoff for `staged`.
    fn handoff(
        &self,
        config: &UpdateConfig,
        staged: &StagedUpdate,
        lang: Lang,
        relaunch_document: Option<&Path>,
    ) -> Result<(), UpdateError>;

    /// Returns `true` when [`Self::handoff`] replaces the installed binary in place and
    /// launches the updated executable before returning (Unix/macOS), vs. spawning an external
    /// `--wait-pid` installer that waits for this process to exit (Windows / mock backends).
    fn handoff_replaces_in_place(&self) -> bool {
        false
    }
}

struct ProductionUpdateBackend {
    #[cfg(windows)]
    launched_installer: Mutex<Option<std::process::Child>>,
}

impl ProductionUpdateBackend {
    fn new() -> Self {
        Self {
            #[cfg(windows)]
            launched_installer: Mutex::new(None),
        }
    }
}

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

    fn handoff(
        &self,
        config: &UpdateConfig,
        staged: &StagedUpdate,
        lang: Lang,
        relaunch_document: Option<&Path>,
    ) -> Result<(), UpdateError> {
        #[cfg(windows)]
        {
            let mut guard = self
                .launched_installer
                .lock()
                .map_err(|_| UpdateError::Io("installer tracker lock poisoned".to_owned()))?;
            if let Some(child) = guard.as_mut() {
                match child.try_wait() {
                    Ok(None) => {
                        tracing::info!(
                            version = %staged.version,
                            "Windows maktab-setup installer already waiting on this PID; skipping duplicate launch"
                        );
                        return Ok(());
                    }
                    Ok(Some(_)) => {
                        *guard = None;
                    }
                    Err(err) => {
                        return Err(UpdateError::Io(format!(
                            "cannot query running Windows installer status: {err}"
                        )));
                    }
                }
            }
            let updater = Updater::new(config.clone());
            let result = run_platform_handoff(&updater, staged, lang, relaunch_document)?;
            if let maktab_kit::update::WindowsHandoffResult::Launched(child) = result {
                *guard = Some(child);
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let updater = Updater::new(config.clone());
            run_platform_handoff(&updater, staged, lang, relaunch_document)
        }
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

fn format_install_dir_blocked(lang: Lang) -> String {
    match lang {
        Lang::Ar => "انقل ملفات PDF وملفاتك أو احفظها خارج مجلد تثبيت «وثائق» قبل التحديث.".to_owned(),
        Lang::En => {
            "Move or save PDF and user files outside the Wathaeq installation folder before updating."
                .to_owned()
        }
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
/// scheduling, dirty-document & install-directory handoff guards, and bilingual
/// banner formatting.
#[derive(Debug)]
pub struct UpdateModel {
    config: UpdateConfig,
    recheck: Recheck,
    status: StatusState,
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
    block_reason: Option<BlockReason>,
}

impl UpdateModel {
    /// Creates a new [`UpdateModel`] in the idle state.
    pub fn new(config: UpdateConfig, installed: bool, lang: Lang) -> Self {
        Self {
            config,
            recheck: Recheck::new(),
            status: StatusState::Idle,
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
            block_reason: None,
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

    /// Returns the reason for the current `StatusState::Blocked` state, if any.
    pub fn block_reason(&self) -> Option<BlockReason> {
        self.block_reason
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
        let message = if self.status == StatusState::Blocked
            && self.block_reason == Some(BlockReason::InsideInstallDir)
        {
            format_install_dir_blocked(self.lang)
        } else {
            self.config.format_status(&self.status, self.lang)
        };
        BannerView {
            phase: status_to_phase(&self.status),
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
                self.block_reason = None;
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
                self.block_reason = None;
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
                self.block_reason = None;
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
        self.block_reason = None;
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
                self.block_reason = None;
                self.status = StatusState::Failed(error.message(self.lang));
                self.last_error = Some(error);
            }
            CheckKind::Background => {
                self.dismissed = false;
                self.block_reason = None;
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
                self.block_reason = None;
                self.status = StatusState::Available(version);
                self.dismissed = already_dismissed;
            }
            Ok(None) => {
                self.recheck.plan(now, TransferCause::Settled, sample);
                self.staged = None;
                self.last_error = None;
                self.block_reason = None;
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
                    self.block_reason = None;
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
                    self.block_reason = None;
                    self.dismissed = false;
                    self.status = StatusState::Paused;
                    return;
                }
                match kind {
                    CheckKind::Manual => {
                        self.dismissed = false;
                        self.block_reason = None;
                        self.status = StatusState::Failed(transfer_err.error.message(self.lang));
                        self.last_error = Some(transfer_err.error);
                    }
                    CheckKind::Background => {
                        // Stay completely silent when offline or unreachable on background checks.
                        self.last_error = None;
                        self.block_reason = None;
                        self.dismissed = false;
                        self.status = StatusState::Idle;
                    }
                }
            }
        }
    }

    /// Attempts to begin install handoff for the staged update, refusing safely
    /// if the active document has unsaved edits/dialogs/exports OR lives inside
    /// the managed installation directory.
    pub fn begin_handoff(
        &mut self,
        dirty_or_busy: bool,
        inside_install_dir: bool,
    ) -> HandoffDecision {
        if self.in_flight.is_some() || self.is_installing() {
            return HandoffDecision::Busy;
        }
        let Some(staged) = self.staged.clone() else {
            return HandoffDecision::NoStagedUpdate;
        };
        if dirty_or_busy {
            self.dismissed = false;
            self.last_error = None;
            self.block_reason = Some(BlockReason::DirtyOrBusy);
            self.status = StatusState::Blocked;
            return HandoffDecision::BlockedDirty;
        }
        if inside_install_dir {
            self.dismissed = false;
            self.last_error = None;
            self.block_reason = Some(BlockReason::InsideInstallDir);
            self.status = StatusState::Blocked;
            return HandoffDecision::BlockedInstallDir;
        }
        self.installing = true;
        self.dismissed = false;
        self.last_error = None;
        self.block_reason = None;
        self.status = StatusState::Closing;
        HandoffDecision::Proceed(staged)
    }

    /// Aborts an in-progress exit if final pre-exit revalidation detects unsaved
    /// changes, open dialogs/exports, or a document inside the managed install dir.
    pub fn handoff_aborted(&mut self, reason: BlockReason) {
        self.installing = false;
        self.dismissed = false;
        self.last_error = None;
        self.block_reason = Some(reason);
        self.status = StatusState::Blocked;
    }

    /// Records that an in-place update handoff has already replaced the installed
    /// binary and launched the updated process, clearing `staged` and disabling
    /// further checks/installs in this superseded process.
    pub fn handoff_completed(&mut self) {
        self.installing = false;
        self.replaced_in_place = true;
        self.staged = None;
        self.dismissed = false;
        self.last_error = None;
        self.block_reason = None;
        self.status = StatusState::Idle;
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
        self.block_reason = None;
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
        self.block_reason = None;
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

struct UpdateState {
    model: UpdateModel,
    check_generation: u64,
    active_asked: Option<Arc<AtomicBool>>,
    active_cancelled: Option<Arc<AtomicBool>>,
    shutdown: Arc<AtomicBool>,
    installing_flag: Arc<AtomicBool>,
    active_exports: Arc<AtomicUsize>,
    protected_paths: Vec<PathBuf>,
    backend: Arc<dyn UpdateBackend>,
}

impl UpdateState {
    fn sync_ui(&mut self, ui: &ViewerWindow) {
        self.model.set_lang(Lang::from_rtl(ui.get_rtl()));
        ui.set_update_installing(self.model.is_installing());
        let mut view = self.model.banner_view();
        if self.model.block_reason() == Some(BlockReason::InsideInstallDir) {
            let root = &self.model.config().install_dir;
            let name = self
                .protected_paths
                .iter()
                .find(|p| path_is_inside_dir(p, root))
                .unwrap_or(root)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            view.message = if ui.get_rtl() {
                format!("أغلق «{name}» في مجلد تثبيت «وثائق» ثم أعد المحاولة.")
            } else {
                format!("Close “{name}” in the installation folder, then try again.")
            };
        }
        ui.set_update_phase(view.phase);
        ui.set_update_message(view.message.as_str().into());
        ui.set_update_version(view.version.as_str().into());
        ui.set_update_busy(view.busy);
    }

    fn has_protected_path_inside_install_dir(&self) -> bool {
        let install_dir = &self.model.config().install_dir;
        if self
            .protected_paths
            .iter()
            .any(|p| path_is_inside_dir(p, install_dir))
        {
            return true;
        }
        unsafe_install_root(install_dir)
    }

    fn relaunch_document(&self) -> Option<PathBuf> {
        let install_dir = &self.model.config().install_dir;
        self.protected_paths
            .first()
            .filter(|p| !path_is_inside_dir(p, install_dir))
            .cloned()
    }
}

fn ui_is_dirty_or_blocking(ui: &ViewerWindow, active_exports: &AtomicUsize) -> bool {
    crate::close::has_changes(ui)
        || ui.get_password_required()
        || ui.get_merge_sources().row_count() > 0
        || ui.get_has_unresolved_inline_edits()
        || active_exports.load(Ordering::Acquire) != 0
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
    startup_timer: RefCell<Option<slint::Timer>>,
    recheck_timer: RefCell<Option<slint::Timer>>,
}

impl UpdateRuntime {
    fn shutdown(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.shutdown.store(true, Ordering::SeqCst);
            state.check_generation = state.check_generation.wrapping_add(1);
            if let Some(cancelled) = state.active_cancelled.take() {
                cancelled.store(true, Ordering::SeqCst);
            }
            state.active_asked = None;
            log_update_event(
                state.model.config().log_file.as_deref(),
                "INFO",
                "shutdown",
                "cancelling any active update worker on shutdown",
            );
        }
        *self.startup_timer.borrow_mut() = None;
        *self.recheck_timer.borrow_mut() = None;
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

    fn trigger_retry(&self) {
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

    fn trigger_install(&self) {
        let Some(ui) = self.window.upgrade() else {
            return;
        };
        let active_exports = {
            let Ok(state) = self.state.lock() else {
                return;
            };
            if state.model.is_installing() || state.model.in_flight().is_some() {
                log_update_event(
                    state.model.config().log_file.as_deref(),
                    "INFO",
                    "handoff_duplicate_rejected",
                    "check or installation handoff already in progress",
                );
                return;
            }
            Arc::clone(&state.active_exports)
        };

        // Never forcibly move focus out of an active inline editor (moving focus in Slint
        // drops uncommitted IME preedit instead of committing it); block safely instead.
        let inline_clean = ui.invoke_flush_inline_edits();
        let dirty_or_busy = !inline_clean || ui_is_dirty_or_blocking(&ui, &active_exports);
        let lang = Lang::from_rtl(ui.get_rtl());

        let decision = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            state.model.set_lang(lang);
            let inside_install_dir = state.has_protected_path_inside_install_dir();
            let decision = state.model.begin_handoff(dirty_or_busy, inside_install_dir);
            let log_file = state.model.config().log_file.clone();
            match &decision {
                HandoffDecision::BlockedDirty => {
                    log_update_event(
                        log_file.as_deref(),
                        "WARN",
                        "handoff_blocked_dirty",
                        "unsaved edits, inline edit/IME composition, queued merges, password dialog, or background export active",
                    );
                }
                HandoffDecision::BlockedInstallDir => {
                    log_update_event(
                        log_file.as_deref(),
                        "WARN",
                        "handoff_blocked_install_dir",
                        "active, saved, or existing PDF resides inside the managed Wathaeq install directory",
                    );
                }
                HandoffDecision::Proceed(staged) => {
                    state.installing_flag.store(true, Ordering::SeqCst);
                    log_update_event(
                        log_file.as_deref(),
                        "INFO",
                        "handoff_started",
                        &format!("version={} mutations_frozen=true", staged.version),
                    );
                }
                HandoffDecision::Busy | HandoffDecision::NoStagedUpdate => {}
            }
            state.sync_ui(&ui);
            decision
        };

        let HandoffDecision::Proceed(staged) = decision else {
            return;
        };

        let (config, shutdown, backend, relaunch_doc, weak_win, weak_state) = {
            let Ok(state) = self.state.lock() else {
                return;
            };
            (
                state.model.config().clone(),
                state.shutdown.clone(),
                state.backend.clone(),
                state.relaunch_document(),
                self.window.clone(),
                Arc::downgrade(&self.state),
            )
        };

        let replaced_in_place = backend.handoff_replaces_in_place();
        let staged_version = staged.version.clone();
        let spawn_res = (self.spawner)(
            "wathaeq-update-handoff",
            Box::new(move || {
                let _span = tracing::info_span!(
                    "wathaeq_update_handoff",
                    version = %staged.version,
                    target = %staged.target
                )
                .entered();
                if shutdown.load(Ordering::SeqCst) {
                    return;
                }
                let outcome = backend.handoff(&config, &staged, lang, relaunch_doc.as_deref());
                let _ = weak_win.upgrade_in_event_loop(move |ui| match outcome {
                    Ok(()) => {
                        // Defense-in-depth: revalidate clean state on the UI thread right before
                        // hiding/exiting so unsaved edits can never be lost. When `handoff`
                        // replaced the installation in place (Unix/macOS), clear `staged`
                        // immediately and skip post-replacement install-dir re-blocking so Retry
                        // can never reinstall or relaunch an already-installed update.
                        if let Some(state_arc) = weak_state.upgrade() {
                            if let Ok(mut state) = state_arc.lock() {
                                if replaced_in_place {
                                    state.model.handoff_completed();
                                    let dirty_now =
                                        ui_is_dirty_or_blocking(&ui, &state.active_exports);
                                    if dirty_now {
                                        state.installing_flag.store(false, Ordering::SeqCst);
                                        let log_file = state.model.config().log_file.clone();
                                        log_update_event(
                                            log_file.as_deref(),
                                            "WARN",
                                            "handoff_completed_kept_open_dirty",
                                            &format!(
                                                "version={} in-place update installed; unfreezing and keeping window open without retryable staged update",
                                                staged.version
                                            ),
                                        );
                                        state.sync_ui(&ui);
                                        return;
                                    }
                                    let log_file = state.model.config().log_file.clone();
                                    log_update_event(
                                        log_file.as_deref(),
                                        "INFO",
                                        "handoff_succeeded",
                                        &format!(
                                            "version={} in-place update installed; closing window cleanly",
                                            staged.version
                                        ),
                                    );
                                    state.shutdown.store(true, Ordering::SeqCst);
                                } else {
                                    let dirty_now =
                                        ui_is_dirty_or_blocking(&ui, &state.active_exports);
                                    let inside_dir_now =
                                        state.has_protected_path_inside_install_dir();
                                    if dirty_now || inside_dir_now {
                                        let reason = if dirty_now {
                                            BlockReason::DirtyOrBusy
                                        } else {
                                            BlockReason::InsideInstallDir
                                        };
                                        state.installing_flag.store(false, Ordering::SeqCst);
                                        state.model.handoff_aborted(reason);
                                        let log_file = state.model.config().log_file.clone();
                                        log_update_event(
                                            log_file.as_deref(),
                                            "WARN",
                                            "handoff_aborted_revalidation",
                                            &format!(
                                                "reason={reason:?}; aborting exit and unfreezing viewer"
                                            ),
                                        );
                                        state.sync_ui(&ui);
                                        return;
                                    }
                                    let log_file = state.model.config().log_file.clone();
                                    log_update_event(
                                        log_file.as_deref(),
                                        "INFO",
                                        "handoff_succeeded",
                                        &format!(
                                            "version={} closing window cleanly",
                                            staged.version
                                        ),
                                    );
                                    state.shutdown.store(true, Ordering::SeqCst);
                                }
                            }
                        }
                        let _ = ui.hide();
                        let _ = slint::quit_event_loop();
                    }
                    Err(err) => {
                        if let Some(state_arc) = weak_state.upgrade() {
                            if let Ok(mut state) = state_arc.lock() {
                                state.installing_flag.store(false, Ordering::SeqCst);
                                let log_file = state.model.config().log_file.clone();
                                log_update_event(
                                    log_file.as_deref(),
                                    "WARN",
                                    "handoff_failed",
                                    &format!(
                                        "version={} error={err}; unfreezing viewer",
                                        staged.version
                                    ),
                                );
                                state
                                    .model
                                    .handoff_failed_with_replacement(err, replaced_in_place);
                                state.sync_ui(&ui);
                            }
                        } else {
                            ui.set_update_installing(false);
                        }
                    }
                });
            }),
        );

        if let Err(err) = spawn_res {
            if let Ok(mut state) = self.state.lock() {
                state.installing_flag.store(false, Ordering::SeqCst);
                let log_file = state.model.config().log_file.clone();
                log_update_event(
                    log_file.as_deref(),
                    "ERROR",
                    "handoff_spawn_failed",
                    &format!("version={staged_version} error={err}; unfreezing viewer"),
                );
                state
                    .model
                    .handoff_failed(UpdateError::LaunchFailed(err.to_string()));
                state.sync_ui(&ui);
            } else {
                ui.set_update_installing(false);
                ui.set_update_busy(false);
            }
        }
    }

    fn trigger_dismiss(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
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

#[cfg(windows)]
fn run_platform_handoff(
    updater: &Updater,
    staged: &StagedUpdate,
    lang: Lang,
    _relaunch_document: Option<&Path>,
) -> Result<maktab_kit::update::WindowsHandoffResult, UpdateError> {
    let result = updater.handoff_windows_in_app(staged, lang)?;
    tracing::info!(
        version = %staged.version,
        ?result,
        "launched Windows maktab-setup in-app installer"
    );
    Ok(result)
}

#[cfg(not(windows))]
fn run_platform_handoff(
    updater: &Updater,
    staged: &StagedUpdate,
    lang: Lang,
    relaunch_document: Option<&Path>,
) -> Result<(), UpdateError> {
    let installed_dir = updater.handoff_unix_archive(staged, Some(Path::new(UNIX_BINARY_NAME)))?;
    let exe = installed_dir.join(UNIX_BINARY_NAME);
    tracing::info!(
        version = %staged.version,
        exe = %exe.display(),
        "installed Unix update archive; launching updated executable"
    );
    let mut cmd = std::process::Command::new(&exe);
    if let Some(doc) = relaunch_document {
        cmd.arg(lang.setup_flag()).arg(doc);
    }
    cmd.spawn()
        .map_err(|e| UpdateError::LaunchFailed(e.to_string()))?;
    Ok(())
}

/// Shared updater state bound once to a [`ViewerWindow`] by the single production
/// window constructor.
/// Shows how the exports of one file ended.
pub(crate) type Drain = Rc<dyn Fn()>;

pub(crate) struct WindowUpdaterBinding {
    pub(crate) installing_flag: Arc<AtomicBool>,
    pub(crate) active_exports: Arc<AtomicUsize>,
    /// Tell the window how exports ended, also those of files that are not showing now.
    pub(crate) export_drains: Rc<RefCell<Vec<Drain>>>,
    state: Option<Arc<Mutex<UpdateState>>>,
}

impl WindowUpdaterBinding {
    pub(crate) fn record_protected_path(&self, path: PathBuf) {
        if let Some(state_arc) = &self.state {
            if let Ok(mut state) = state_arc.lock() {
                if !state.protected_paths.iter().any(|p| p == &path) {
                    state.protected_paths.push(path);
                }
            }
        }
    }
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
    let close_guard = crate::close::CloseGuard::bind(ui);
    let installing_flag = Arc::new(AtomicBool::new(false));
    let active_exports = Arc::new(AtomicUsize::new(0));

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
                Arc::new(ProductionUpdateBackend::new()),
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
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut protected_paths = Vec::new();
    if let Some(p) = active_doc_path {
        protected_paths.push(p);
    }

    let state = Arc::new(Mutex::new(UpdateState {
        model: UpdateModel::new(config, installed, lang),
        check_generation: 0,
        active_asked: None,
        active_cancelled: None,
        shutdown: Arc::clone(&shutdown),
        installing_flag: Arc::clone(&installing_flag),
        active_exports: Arc::clone(&active_exports),
        protected_paths,
        backend,
    }));

    let runtime = Rc::new(UpdateRuntime {
        window: ui.as_weak(),
        state: Arc::clone(&state),
        spawner,
        startup_timer: RefCell::new(None),
        recheck_timer: RefCell::new(None),
    });

    if installed {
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

    // Freeze window close while `update-installing` is true (return KeepWindowShown), and ask
    // about unsaved changes; otherwise cancel any in-flight update workers cleanly before closing.
    let close_rt = Rc::clone(&runtime);
    let close_installing = Arc::clone(&installing_flag);
    let close_shutdown = Arc::clone(&shutdown);
    ui.window().on_close_requested(move || {
        if close_installing.load(Ordering::SeqCst) && !close_shutdown.load(Ordering::SeqCst) {
            if let Ok(st) = close_rt.state.try_lock() {
                log_update_event(
                    st.model.config().log_file.as_deref(),
                    "INFO",
                    "close_blocked_installing",
                    "returning KeepWindowShown while update installation handoff is active",
                );
            }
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
    fn handoff_blocks_dirty_and_install_dir_and_restores_available_on_manual_check() {
        let mut model = UpdateModel::new(test_config(), true, Lang::En);
        assert_eq!(
            model.request_manual_check(Duration::from_secs(5)),
            ManualCheckAction::StartWorker
        );
        let staged = sample_staged("0.2.0");
        model.finish_check(Duration::from_secs(6), 0, Ok(Some(staged.clone())));

        assert_eq!(model.banner_view().phase, UpdatePhase::Available);
        assert_eq!(model.banner_view().message, "Wathaeq 0.2.0 is available.");

        // Dirty blocks cleanly.
        assert_eq!(
            model.begin_handoff(true, false),
            HandoffDecision::BlockedDirty
        );
        assert_eq!(model.block_reason(), Some(BlockReason::DirtyOrBusy));
        assert_eq!(model.banner_view().phase, UpdatePhase::Blocked);
        assert_eq!(
            model.banner_view().message,
            "Finish saving before updating."
        );

        // Manual check while blocked restores Available without auto-installing!
        assert_eq!(
            model.request_manual_check(Duration::from_secs(10)),
            ManualCheckAction::RestoredAvailable
        );
        assert_eq!(model.banner_view().phase, UpdatePhase::Available);
        assert!(!model.is_installing());

        // File inside install dir blocks with bilingual install-dir warning!
        assert_eq!(
            model.begin_handoff(false, true),
            HandoffDecision::BlockedInstallDir
        );
        assert_eq!(model.block_reason(), Some(BlockReason::InsideInstallDir));
        assert!(model.banner_view().message.contains("installation folder"));
        model.set_lang(Lang::Ar);
        assert!(model.banner_view().message.contains("مجلد تثبيت «وثائق»"));

        // Clean + outside install dir proceeds!
        assert_eq!(
            model.begin_handoff(false, false),
            HandoffDecision::Proceed(staged)
        );
        assert!(model.is_installing());
        assert_eq!(model.banner_view().phase, UpdatePhase::Closing);

        // Checks and dismiss rejected while installing!
        assert_eq!(
            model.request_manual_check(Duration::from_secs(15)),
            ManualCheckAction::BlockedInstalling
        );
        let later = Duration::from_secs(15) + RECHECK_FLOOR + Duration::from_secs(10);
        assert!(!model.request_background_check(later, later));
        model.dismiss();
        assert_eq!(model.banner_view().phase, UpdatePhase::Closing);

        // Pre-exit abort unfreezes cleanly.
        model.handoff_aborted(BlockReason::DirtyOrBusy);
        assert!(!model.is_installing());
        assert_eq!(model.banner_view().phase, UpdatePhase::Blocked);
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
            model.begin_handoff(false, false),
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
            model.begin_handoff(false, false),
            HandoffDecision::Proceed(_)
        ));
    }

    #[test]
    fn in_place_handoff_completion_and_launch_failed_clear_staged_update() {
        let backend = ProductionUpdateBackend::new();
        assert_eq!(backend.handoff_replaces_in_place(), cfg!(not(windows)));

        // 1. handoff_completed clears staged, resets installing/status, and
        //    disables further checks/installs in the superseded process.
        let mut model = UpdateModel::new(test_config(), true, Lang::En);
        let t0 = Duration::from_secs(10);
        assert_eq!(
            model.request_manual_check(t0),
            ManualCheckAction::StartWorker
        );
        model.finish_check(
            t0 + Duration::from_secs(1),
            0,
            Ok(Some(sample_staged("0.2.0"))),
        );
        assert!(model.staged().is_some());
        assert!(matches!(
            model.begin_handoff(false, false),
            HandoffDecision::Proceed(_)
        ));
        assert!(model.is_installing());

        model.handoff_completed();
        assert!(!model.is_installing());
        assert!(model.staged().is_none());
        assert!(!model.is_blocked_with_staged());
        assert_eq!(*model.status(), StatusState::Idle);
        assert_eq!(model.banner_view().phase, UpdatePhase::Idle);
        assert_eq!(
            model.begin_handoff(false, false),
            HandoffDecision::NoStagedUpdate
        );
        assert_eq!(
            model.request_manual_check(t0 + Duration::from_secs(5)),
            ManualCheckAction::BlockedInstalling
        );
        assert!(!model
            .request_background_check(Duration::from_secs(100_000), Duration::from_secs(100_000)));

        // 2. Unix post-replacement LaunchFailed clears staged and disables further checks.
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
            unix_model.begin_handoff(false, false),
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
            unix_model.begin_handoff(false, false),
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
