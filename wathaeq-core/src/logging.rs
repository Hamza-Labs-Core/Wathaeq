// SPDX-License-Identifier: MPL-2.0
//! Structured tracing and rolling file logging for standalone Wathaeq.
//!
//! Never log document contents, filesystem paths, passwords, form values, or key material.

use std::path::{Path, PathBuf};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

/// Maximum number of rotated daily log files retained on disk.
const MAX_LOG_FILES: usize = 7;

/// Guard that flushes background file logs when dropped.
pub struct LogGuard {
    _guard: WorkerGuard,
    log_dir: PathBuf,
}

impl LogGuard {
    /// Directory where rolling log files are written.
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }
}

/// Default per-user log directory for Wathaeq.
pub fn default_log_dir(app_name: &str) -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local).join(app_name).join("logs");
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        return PathBuf::from(xdg).join(app_name).join("logs");
    }
    if let Ok(home) = std::env::var("HOME") {
        #[cfg(target_os = "macos")]
        {
            return PathBuf::from(home)
                .join("Library")
                .join("Logs")
                .join(app_name);
        }
        #[cfg(not(target_os = "macos"))]
        {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join(app_name)
                .join("logs");
        }
    }
    std::env::temp_dir().join(app_name).join("logs")
}

/// Initialize structured tracing writing to a bounded daily rolling log file inside `log_dir`.
///
/// Safe to call even if a global subscriber is already installed (e.g. in tests or host apps);
/// in that case initialization is a no-op and returns `Ok(None)`.
pub fn init_file_logging(log_dir: PathBuf, file_prefix: &str) -> std::io::Result<Option<LogGuard>> {
    std::fs::create_dir_all(&log_dir)?;
    let file_appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(file_prefix)
        .max_log_files(MAX_LOG_FILES)
        .build(&log_dir)
        .map_err(|e| std::io::Error::other(format!("rolling log init failed: {e}")))?;
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("wathaeq=info,wathaeq_core=info,wathaeq_render=info,wathaeq_slint=info")
    });

    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_target(true)
        .with_writer(non_blocking);

    if tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .try_init()
        .is_ok()
    {
        tracing::info!(max_files = MAX_LOG_FILES, "wathaeq file logging initialized");
        Ok(Some(LogGuard {
            _guard: guard,
            log_dir,
        }))
    } else {
        Ok(None)
    }
}
