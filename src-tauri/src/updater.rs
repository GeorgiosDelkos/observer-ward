//! In-app update checks and signed bundle replacement via GitHub Releases.
//!
//! Uses `tauri-plugin-updater` to fetch `latest.json` from GitHub Releases,
//! verify the minisign signature (and signed version) against the public key
//! embedded in `tauri.conf.json`, replace the macOS `.app` bundle, and restart
//! the application.

use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::sync::Notify;

use crate::config::ConfigStore;
use crate::error::error_chain;
use crate::tray::NativeDialogGuard;

/// Base GitHub Releases URL used for release notes links and manual fallback.
const RELEASES_BASE_URL: &str = "https://github.com/GeorgiosDelkos/observer-ward/releases";

/// Event name emitted to the frontend whenever the updater state changes.
pub(crate) const UPDATE_STATUS_EVENT: &str = "update-status";

/// Delay after launch before the first automatic background check so startup
/// and initial cluster/host polls stay responsive.
const INITIAL_CHECK_DELAY: Duration = Duration::from_secs(15);

/// Cadence of automatic background update checks when enabled.
const CHECK_INTERVAL: Duration = Duration::from_hours(24);

/// HTTP timeout for fetching `latest.json`.
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);

/// TCP/TLS connect timeout applied to all updater HTTP requests.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Per-read socket timeout so a stalled bundle download never wedges the updater.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Hard upper bound on downloading a release archive.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_mins(5);

/// Minimum interval between download progress events unless progress jumps
/// significantly, keeping IPC traffic light during large downloads.
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(120);

/// Brief pause after install succeeds so the `restarting` event and command
/// response flush to the UI before `AppHandle::restart` relaunches the app.
const RESTART_DELAY: Duration = Duration::from_millis(200);

/// Failure categories for update operations returned across the IPC boundary.
#[derive(Debug, thiserror::Error)]
pub(crate) enum UpdateError {
    #[error("an update check or installation is already in progress")]
    Busy,
    #[error("Observer Ward is already up to date")]
    AlreadyUpToDate,
    #[error(
        "In-app updates only work from the installed .app bundle; download the release from GitHub instead."
    )]
    Unbundled,
    #[error("update download timed out; check your network connection and try again")]
    DownloadTimeout,
    #[error("{0}")]
    Failed(String),
    #[error("update install task failed")]
    Task(#[from] tokio::task::JoinError),
}

/// Snapshot of the updater state shared between `get_update_status` and the
/// `update-status` event.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct UpdateSnapshot {
    pub(crate) current_version: String,
    pub(crate) state: UpdatePhase,
}

/// Lifecycle phase of the in-app updater.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum UpdatePhase {
    /// No check has completed yet since launch.
    Idle,
    /// Contacting GitHub Releases for `latest.json`.
    Checking,
    /// Running the latest published version.
    UpToDate,
    /// A newer signed release is ready to install.
    Available {
        version: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub_date: Option<String>,
        release_url: String,
    },
    /// Downloading and verifying the signed `.app.tar.gz` bundle.
    Downloading {
        version: String,
        downloaded: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
    },
    /// Signature verified; extracting and replacing the `.app` bundle on disk.
    Installing { version: String },
    /// Bundle replaced on disk; relaunching the application.
    Restarting { version: String },
    /// Manual check or install failed; `release_url` provides a manual fallback.
    Error {
        message: String,
        release_url: String,
    },
}

impl UpdatePhase {
    fn is_install_in_progress(&self) -> bool {
        matches!(
            self,
            Self::Downloading { .. } | Self::Installing { .. } | Self::Restarting { .. }
        )
    }
}

/// Coordinates background and manual update checks, caches the latest
/// [`Update`] handle for one-click installation, and broadcasts state changes.
pub(crate) struct UpdateManager {
    snapshot: Mutex<UpdateSnapshot>,
    /// Serializes check and install operations and holds the last discovered
    /// `Update` so installing does not require a second manifest fetch.
    pending: tokio::sync::Mutex<Option<Update>>,
    /// Set when an interactive check joins an in-flight background check so
    /// errors are surfaced to the caller instead of being silently suppressed.
    promote_to_interactive: AtomicBool,
}

impl UpdateManager {
    #[must_use]
    pub(crate) fn new(current_version: String) -> Self {
        Self {
            snapshot: Mutex::new(UpdateSnapshot {
                current_version,
                state: UpdatePhase::Idle,
            }),
            pending: tokio::sync::Mutex::new(None),
            promote_to_interactive: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub(crate) fn snapshot(&self) -> UpdateSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_phase(&self, app: &AppHandle, phase: UpdatePhase) -> UpdateSnapshot {
        let next = {
            let mut guard = self.snapshot.lock().unwrap_or_else(PoisonError::into_inner);
            guard.state = phase;
            guard.clone()
        };
        if let Err(err) = app.emit(UPDATE_STATUS_EVENT, &next) {
            tracing::warn!("failed to emit {UPDATE_STATUS_EVENT}: {err}");
        }
        next
    }

    /// Check GitHub Releases for a newer signed version.
    ///
    /// When `interactive` is `false` (scheduled background check), transient
    /// network errors or missing releases are logged and do not overwrite the
    /// visible UI state with an error unless an interactive caller joined the
    /// in-flight check.
    pub(crate) async fn check(&self, app: &AppHandle, interactive: bool) -> UpdateSnapshot {
        let Ok(mut pending) = self.pending.try_lock() else {
            if !interactive || self.snapshot().state.is_install_in_progress() {
                return self.snapshot();
            }
            // A background check is already in flight: promote it to
            // interactive and wait for it to finish rather than returning a
            // stale Idle snapshot.
            self.promote_to_interactive.store(true, Ordering::Release);
            self.set_phase(app, UpdatePhase::Checking);
            let _wait = self.pending.lock().await;
            return self.snapshot();
        };

        self.promote_to_interactive.store(false, Ordering::Release);
        if interactive {
            self.set_phase(app, UpdatePhase::Checking);
        }

        let result = fetch_update(app).await;
        let show_errors = interactive || self.promote_to_interactive.swap(false, Ordering::AcqRel);

        match result {
            Ok(Some(update)) => {
                let version = update.version.clone();
                let pub_date = update.date.map(|date| pub_date_label(&date.to_string()));
                let release_url = release_url_for(Some(&version));
                *pending = Some(update);
                tracing::info!("update available: v{version}");
                self.set_phase(
                    app,
                    UpdatePhase::Available {
                        version,
                        pub_date,
                        release_url,
                    },
                )
            }
            Ok(None) => {
                *pending = None;
                tracing::info!("application is up to date");
                self.set_phase(app, UpdatePhase::UpToDate)
            }
            Err(err) => {
                tracing::warn!("update check failed: {}", error_chain(&err));
                if show_errors {
                    self.set_phase(
                        app,
                        UpdatePhase::Error {
                            message: friendly_error(&err),
                            release_url: release_url_for(None),
                        },
                    )
                } else {
                    self.snapshot()
                }
            }
        }
    }

    /// Resolve the cached pending [`Update`], or fetch a fresh manifest if none
    /// was cached yet.
    async fn resolve_pending_update(
        &self,
        app: &AppHandle,
        pending: &mut Option<Update>,
    ) -> Result<Update, UpdateError> {
        if let Some(cached) = pending.clone() {
            return Ok(cached);
        }
        match fetch_update(app).await {
            Ok(Some(found)) => {
                *pending = Some(found.clone());
                Ok(found)
            }
            Ok(None) => {
                self.set_phase(app, UpdatePhase::UpToDate);
                Err(UpdateError::AlreadyUpToDate)
            }
            Err(err) => {
                let message = friendly_error(&err);
                self.set_phase(
                    app,
                    UpdatePhase::Error {
                        message: message.clone(),
                        release_url: release_url_for(None),
                    },
                );
                Err(UpdateError::Failed(message))
            }
        }
    }

    /// Download, verify, and install the available update, then restart the app.
    ///
    /// # Errors
    ///
    /// Returns [`UpdateError::Busy`] if another check/install is running,
    /// [`UpdateError::Unbundled`] when running outside a macOS `.app` bundle,
    /// [`UpdateError::AlreadyUpToDate`] if no newer release exists, or
    /// [`UpdateError::DownloadTimeout`] / [`UpdateError::Failed`] on failure.
    pub(crate) async fn install(&self, app: &AppHandle) -> Result<(), UpdateError> {
        let mut pending = self.pending.try_lock().map_err(|_| UpdateError::Busy)?;
        let update = self.resolve_pending_update(app, &mut pending).await?;
        let version = update.version.clone();
        let release_url = release_url_for(Some(&version));

        #[cfg(target_os = "macos")]
        if !running_from_macos_app_bundle() {
            let err = UpdateError::Unbundled;
            self.set_phase(
                app,
                UpdatePhase::Error {
                    message: err.to_string(),
                    release_url,
                },
            );
            return Err(err);
        }

        let bytes = self
            .download_verified(app, &update, &version, &release_url)
            .await?;

        self.set_phase(
            app,
            UpdatePhase::Installing {
                version: version.clone(),
            },
        );

        // Hold the native dialog guard while replacing the bundle: on macOS,
        // `tauri-plugin-updater` may invoke an AppleScript admin prompt if
        // `/Applications` is not writable by the current user.
        let dialog_guard = NativeDialogGuard::open(app);
        let update_for_install = update.clone();
        let install_result = tokio::task::spawn_blocking(move || update_for_install.install(bytes))
            .await
            .map_err(UpdateError::Task)?;
        drop(dialog_guard);

        match install_result {
            Ok(()) => {
                *pending = None;
                self.set_phase(
                    app,
                    UpdatePhase::Restarting {
                        version: version.clone(),
                    },
                );
                tracing::info!("update v{version} installed; restarting");
                let restart_handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(RESTART_DELAY).await;
                    restart_handle.restart();
                });
                Ok(())
            }
            Err(err) => {
                tracing::warn!("update v{version} install failed: {}", error_chain(&err));
                let message = friendly_error(&err);
                self.set_phase(
                    app,
                    UpdatePhase::Error {
                        message: message.clone(),
                        release_url,
                    },
                );
                Err(UpdateError::Failed(message))
            }
        }
    }

    /// Download the signed archive with throttled progress reporting and a hard
    /// timeout. `Update::download` verifies the minisign signature (and signed
    /// version) before returning the bytes.
    async fn download_verified(
        &self,
        app: &AppHandle,
        update: &Update,
        version: &str,
        release_url: &str,
    ) -> Result<Vec<u8>, UpdateError> {
        self.set_phase(
            app,
            UpdatePhase::Downloading {
                version: version.to_string(),
                downloaded: 0,
                total: None,
            },
        );

        let tracker = Mutex::new(ProgressTracker::new());
        let app_for_chunk = app.clone();
        let version_for_chunk = version.to_string();

        let download_fut = Box::pin(update.download(
            move |chunk_len, total| {
                let Ok(chunk_bytes) = u64::try_from(chunk_len) else {
                    return;
                };
                let downloaded = {
                    let mut progress = tracker.lock().unwrap_or_else(PoisonError::into_inner);
                    if !progress.record(chunk_bytes, total, Instant::now()) {
                        return;
                    }
                    progress.downloaded
                };
                self.set_phase(
                    &app_for_chunk,
                    UpdatePhase::Downloading {
                        version: version_for_chunk.clone(),
                        downloaded,
                        total,
                    },
                );
            },
            || {},
        ));

        match tokio::time::timeout(DOWNLOAD_TIMEOUT, download_fut).await {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(err)) => {
                tracing::warn!("update v{version} download failed: {}", error_chain(&err));
                let message = friendly_error(&err);
                self.set_phase(
                    app,
                    UpdatePhase::Error {
                        message: message.clone(),
                        release_url: release_url.to_string(),
                    },
                );
                Err(UpdateError::Failed(message))
            }
            Err(_) => {
                tracing::warn!("update v{version} download timed out");
                let err = UpdateError::DownloadTimeout;
                self.set_phase(
                    app,
                    UpdatePhase::Error {
                        message: err.to_string(),
                        release_url: release_url.to_string(),
                    },
                );
                Err(err)
            }
        }
    }
}

/// Start the background update checker loop.
///
/// Waits briefly after launch, then checks once a day (or immediately when
/// woken after `auto_check_updates` is enabled in Settings) while
/// `auto_check_updates` is enabled in config.
pub(crate) fn spawn_background_loop(
    app: AppHandle,
    config: Arc<ConfigStore>,
    updater: Arc<UpdateManager>,
    wake: Arc<Notify>,
) {
    tauri::async_runtime::spawn(async move {
        tokio::select! {
            () = tokio::time::sleep(INITIAL_CHECK_DELAY) => {}
            () = wake.notified() => {}
        }
        loop {
            if config.snapshot().await.auto_check_updates {
                updater.check(&app, false).await;
            }
            tokio::select! {
                () = tokio::time::sleep(CHECK_INTERVAL) => {}
                () = wake.notified() => {}
            }
        }
    });
}

async fn fetch_update(app: &AppHandle) -> tauri_plugin_updater::Result<Option<Update>> {
    let updater = app
        .updater_builder()
        .timeout(CHECK_TIMEOUT)
        .configure_client(|builder| {
            builder
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_TIMEOUT)
        })
        .build()?;
    Box::pin(updater.check()).await
}

/// Verify the current executable lives inside a macOS `*.app/Contents/MacOS/`
/// bundle. `tauri-plugin-updater` falls back to swapping the executable's parent
/// directory when `Contents/MacOS` is absent, which would wipe `target/debug`
/// during `cargo tauri dev`.
#[cfg(target_os = "macos")]
fn running_from_macos_app_bundle() -> bool {
    std::env::current_exe().is_ok_and(|exe| is_macos_app_bundle_exe(&exe))
}

#[cfg(any(target_os = "macos", test))]
fn is_macos_app_bundle_exe(exe: &Path) -> bool {
    let Some(macos_dir) = exe.parent() else {
        return false;
    };
    let Some(contents_dir) = macos_dir.parent() else {
        return false;
    };
    let Some(app_dir) = contents_dir.parent() else {
        return false;
    };
    macos_dir.file_name() == Some(OsStr::new("MacOS"))
        && contents_dir.file_name() == Some(OsStr::new("Contents"))
        && app_dir.extension() == Some(OsStr::new("app"))
        && app_dir.file_stem().is_some_and(|stem| !stem.is_empty())
}

/// Tracks downloaded bytes and rate-limits progress UI updates.
struct ProgressTracker {
    downloaded: u64,
    last_emitted_bytes: u64,
    last_emit: Option<Instant>,
}

impl ProgressTracker {
    fn new() -> Self {
        Self {
            downloaded: 0,
            last_emitted_bytes: 0,
            last_emit: None,
        }
    }

    fn record(&mut self, chunk: u64, total: Option<u64>, now: Instant) -> bool {
        self.downloaded = self.downloaded.saturating_add(chunk);
        let should_emit = should_emit_progress(
            self.last_emitted_bytes,
            self.downloaded,
            total,
            self.last_emit
                .map(|prev| now.saturating_duration_since(prev)),
        );
        if should_emit {
            self.last_emitted_bytes = self.downloaded;
            self.last_emit = Some(now);
        }
        should_emit
    }
}

fn should_emit_progress(
    prev_bytes: u64,
    next_bytes: u64,
    total: Option<u64>,
    elapsed: Option<Duration>,
) -> bool {
    let Some(elapsed) = elapsed else {
        return true;
    };
    if total.is_some_and(|expected| expected > 0 && next_bytes >= expected) {
        return true;
    }
    if elapsed >= PROGRESS_EMIT_INTERVAL {
        return true;
    }
    // Emit immediately if we crossed a 2% step on a known total.
    if let Some(expected) = total.filter(|&n| n > 0) {
        let prev_pct = prev_bytes.saturating_mul(100) / expected;
        let next_pct = next_bytes.saturating_mul(100) / expected;
        if next_pct >= prev_pct.saturating_add(2) {
            return true;
        }
    }
    false
}

/// GitHub Release page URL for `version` (normalizing an optional leading `v`),
/// or `/releases/latest` when no specific version is known.
#[must_use]
fn release_url_for(version: Option<&str>) -> String {
    match version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(raw) => {
            let trimmed = raw.strip_prefix('v').unwrap_or(raw);
            format!("{RELEASES_BASE_URL}/tag/v{trimmed}")
        }
        None => format!("{RELEASES_BASE_URL}/latest"),
    }
}

/// Extract the `YYYY-MM-DD` date prefix from a formatted timestamp when present.
#[must_use]
fn pub_date_label(formatted: &str) -> String {
    let trimmed = formatted.trim();
    if let Some(date) = trimmed.get(..10)
        && date.as_bytes().get(4) == Some(&b'-')
        && date.as_bytes().get(7) == Some(&b'-')
    {
        return date.to_string();
    }
    trimmed.to_string()
}

/// Translate updater errors into concise, actionable messages for the UI.
#[must_use]
fn friendly_error(err: &tauri_plugin_updater::Error) -> String {
    match err {
        tauri_plugin_updater::Error::ReleaseNotFound => {
            "No published release found yet on GitHub.".to_string()
        }
        tauri_plugin_updater::Error::TargetNotFound(target) => {
            unsupported_target_message(std::slice::from_ref(target))
        }
        tauri_plugin_updater::Error::TargetsNotFound(targets) => {
            unsupported_target_message(targets)
        }
        tauri_plugin_updater::Error::FailedToDetermineExtractPath => {
            UpdateError::Unbundled.to_string()
        }
        tauri_plugin_updater::Error::TempDirNotOnSameMountPoint => {
            "Move Observer Ward to /Applications before updating.".to_string()
        }
        tauri_plugin_updater::Error::Minisign(_)
        | tauri_plugin_updater::Error::SignedVersionMismatch { .. }
        | tauri_plugin_updater::Error::MissingSignedVersion => {
            format!("Update signature verification failed: {err}")
        }
        other => error_chain(other),
    }
}

fn unsupported_target_message(targets: &[String]) -> String {
    if targets.iter().any(|t| t.contains("x86_64")) {
        "Prebuilt releases currently support Apple Silicon Macs only; see GitHub Releases."
            .to_string()
    } else if let Some(first) = targets.first() {
        format!("No release asset found for this Mac ({first}).")
    } else {
        "No release asset found for this Mac.".to_string()
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::{
        PROGRESS_EMIT_INTERVAL, ProgressTracker, UpdateManager, UpdatePhase, friendly_error,
        is_macos_app_bundle_exe, pub_date_label, release_url_for, should_emit_progress,
    };

    #[test]
    fn release_url_normalizes_optional_v_prefix() {
        assert_eq!(
            release_url_for(Some("0.2.0")),
            "https://github.com/GeorgiosDelkos/observer-ward/releases/tag/v0.2.0"
        );
        assert_eq!(
            release_url_for(Some("v0.2.0")),
            "https://github.com/GeorgiosDelkos/observer-ward/releases/tag/v0.2.0"
        );
        assert_eq!(
            release_url_for(Some("   ")),
            "https://github.com/GeorgiosDelkos/observer-ward/releases/latest"
        );
        assert_eq!(
            release_url_for(None),
            "https://github.com/GeorgiosDelkos/observer-ward/releases/latest"
        );
    }

    #[test]
    fn pub_date_label_extracts_iso_date() {
        assert_eq!(
            pub_date_label("2026-12-06 13:22:23.0 +00:00:00"),
            "2026-12-06"
        );
        assert_eq!(pub_date_label("2026-12-06T13:22:23Z"), "2026-12-06");
        assert_eq!(pub_date_label("custom"), "custom");
    }

    #[test]
    fn macos_app_bundle_guard_accepts_only_bundled_executables() {
        assert!(is_macos_app_bundle_exe(Path::new(
            "/Applications/Observer Ward.app/Contents/MacOS/observer-ward"
        )));
        assert!(is_macos_app_bundle_exe(Path::new(
            "/Users/georgios/Applications/Observer Ward.app/Contents/MacOS/observer-ward"
        )));
        assert!(!is_macos_app_bundle_exe(Path::new(
            "/Users/georgios/src/observer-ward/src-tauri/target/debug/observer-ward"
        )));
        assert!(!is_macos_app_bundle_exe(Path::new(
            "/usr/local/bin/observer-ward"
        )));
        assert!(!is_macos_app_bundle_exe(Path::new(
            "/Applications/.app/Contents/MacOS/observer-ward"
        )));
        assert!(!is_macos_app_bundle_exe(Path::new("observer-ward")));
    }

    #[test]
    fn progress_throttling_emits_first_step_interval_and_completion() {
        assert!(should_emit_progress(0, 1024, Some(100_000), None));
        assert!(!should_emit_progress(
            1024,
            1500,
            Some(100_000),
            Some(Duration::from_millis(10))
        ));
        assert!(should_emit_progress(
            1024,
            3500,
            Some(100_000),
            Some(Duration::from_millis(10))
        ));
        assert!(should_emit_progress(
            1024,
            1500,
            Some(100_000),
            Some(PROGRESS_EMIT_INTERVAL)
        ));
        assert!(should_emit_progress(
            99_000,
            100_000,
            Some(100_000),
            Some(Duration::from_millis(5))
        ));
        // Zero total must not trigger completion on every chunk.
        assert!(!should_emit_progress(
            100,
            200,
            Some(0),
            Some(Duration::from_millis(5))
        ));
    }

    #[test]
    fn progress_tracker_handles_unknown_totals_and_saturates() {
        let mut tracker = ProgressTracker::new();
        let start = Instant::now();
        assert!(tracker.record(1024, None, start));
        assert!(!tracker.record(512, None, start + Duration::from_millis(10)));
        assert!(tracker.record(512, None, start + PROGRESS_EMIT_INTERVAL));
        assert_eq!(tracker.downloaded, 2048);

        assert!(tracker.record(u64::MAX, Some(0), start + PROGRESS_EMIT_INTERVAL * 2));
        assert_eq!(tracker.downloaded, u64::MAX);
    }

    #[test]
    fn friendly_error_formats_common_updater_failures() {
        assert!(
            friendly_error(&tauri_plugin_updater::Error::ReleaseNotFound)
                .contains("No published release")
        );
        assert!(
            friendly_error(&tauri_plugin_updater::Error::TargetsNotFound(vec![
                "darwin-x86_64-app".to_string(),
                "darwin-x86_64".to_string(),
            ]))
            .contains("Apple Silicon")
        );
        assert!(
            friendly_error(&tauri_plugin_updater::Error::TargetNotFound(
                "darwin-aarch64".to_string()
            ))
            .contains("darwin-aarch64")
        );
        assert!(
            friendly_error(&tauri_plugin_updater::Error::FailedToDetermineExtractPath)
                .contains(".app bundle")
        );
        assert!(
            friendly_error(&tauri_plugin_updater::Error::TempDirNotOnSameMountPoint)
                .contains("/Applications")
        );
        assert!(
            friendly_error(&tauri_plugin_updater::Error::SignedVersionMismatch {
                signed: "0.1.0".to_string(),
                announced: "0.2.0".to_string(),
            })
            .contains("signature verification failed")
        );
        assert!(
            friendly_error(&tauri_plugin_updater::Error::MissingSignedVersion)
                .contains("signature verification failed")
        );
    }

    #[test]
    fn snapshot_serializes_tagged_update_phases() {
        let manager = UpdateManager::new("0.1.0".to_string());
        let json = serde_json::to_value(manager.snapshot()).expect("serialize");
        assert_eq!(json["current_version"], "0.1.0");
        assert_eq!(json["state"]["status"], "idle");

        let available = UpdatePhase::Available {
            version: "0.2.0".to_string(),
            pub_date: Some("2026-12-06".to_string()),
            release_url: release_url_for(Some("0.2.0")),
        };
        let available_json = serde_json::to_value(available).expect("serialize");
        assert_eq!(available_json["status"], "available");
        assert_eq!(available_json["version"], "0.2.0");

        let restarting = UpdatePhase::Restarting {
            version: "0.2.0".to_string(),
        };
        let restarting_json = serde_json::to_value(restarting).expect("serialize");
        assert_eq!(restarting_json["status"], "restarting");
    }

    #[test]
    fn cargo_and_tauri_conf_versions_match() {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json"))
            .expect("parse tauri.conf.json");
        assert_eq!(
            conf["version"].as_str(),
            Some(env!("CARGO_PKG_VERSION")),
            "Cargo.toml and tauri.conf.json versions must stay in sync so the updater never loops"
        );
    }

    #[test]
    fn updater_plugin_config_enforces_https_pubkey_and_signed_version() {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json"))
            .expect("parse tauri.conf.json");
        let updater = &conf["plugins"]["updater"];
        let pubkey = updater["pubkey"].as_str().expect("updater pubkey string");
        assert!(
            !pubkey.trim().is_empty(),
            "updater pubkey must be configured"
        );
        assert_eq!(updater["requireSignedVersion"].as_bool(), Some(true));
        let endpoints = updater["endpoints"]
            .as_array()
            .expect("updater endpoints array");
        assert_ne!(endpoints.len(), 0);
        for endpoint in endpoints {
            let url = endpoint.as_str().expect("endpoint string");
            assert!(
                url.starts_with("https://"),
                "updater endpoint must use https: {url}"
            );
        }
    }
}
