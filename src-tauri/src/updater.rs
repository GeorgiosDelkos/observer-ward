//! In-app update checks and signed bundle replacement via GitHub Releases.
//!
//! Uses `tauri-plugin-updater` to fetch `latest.json` from GitHub Releases,
//! verify the minisign signature (and signed version) against the public key
//! embedded in `tauri.conf.json`, replace the macOS `.app` bundle, and restart
//! the application.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::config::ConfigStore;
use crate::error::error_chain;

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

/// Minimum interval between download progress events unless progress jumps
/// significantly, keeping IPC traffic light during large downloads.
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(120);

/// Brief pause after install succeeds so the `installing` event and command
/// response flush to the UI before `AppHandle::restart` relaunches the app.
const RESTART_DELAY: Duration = Duration::from_millis(200);

/// Failure categories for update operations returned across the IPC boundary.
#[derive(Debug, thiserror::Error)]
pub(crate) enum UpdateError {
    #[error("an update check or installation is already in progress")]
    Busy,
    #[error("Observer Ward is already up to date")]
    AlreadyUpToDate,
    #[error("failed to check for updates")]
    Check(#[source] tauri_plugin_updater::Error),
    #[error("failed to install update")]
    Install(#[source] tauri_plugin_updater::Error),
}

/// Snapshot of the updater state shared between `get_update_status` and the
/// `update-status` event.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct UpdateSnapshot {
    pub(crate) current_version: String,
    pub(crate) last_checked_ms: Option<u64>,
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
        notes: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub_date: Option<String>,
        release_url: String,
    },
    /// Downloading the signed `.app.tar.gz` bundle.
    Downloading {
        version: String,
        downloaded: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
    },
    /// Signature verified and bundle replaced; restarting the app.
    Installing { version: String },
    /// Manual check or install failed; `release_url` provides a manual fallback.
    Error {
        message: String,
        release_url: String,
    },
}

/// Coordinates background and manual update checks, caches the latest
/// [`Update`] handle for one-click installation, and broadcasts state changes.
pub(crate) struct UpdateManager {
    snapshot: Mutex<UpdateSnapshot>,
    /// Serializes check and install operations and holds the last discovered
    /// `Update` so installing does not require a second manifest fetch.
    pending: tokio::sync::Mutex<Option<Update>>,
}

impl UpdateManager {
    #[must_use]
    pub(crate) fn new(current_version: String) -> Self {
        Self {
            snapshot: Mutex::new(UpdateSnapshot {
                current_version,
                last_checked_ms: None,
                state: UpdatePhase::Idle,
            }),
            pending: tokio::sync::Mutex::new(None),
        }
    }

    #[must_use]
    pub(crate) fn snapshot(&self) -> UpdateSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_phase(
        &self,
        app: &AppHandle,
        phase: UpdatePhase,
        record_check_time: bool,
    ) -> UpdateSnapshot {
        let next = {
            let mut guard = self.snapshot.lock().unwrap_or_else(PoisonError::into_inner);
            if record_check_time {
                guard.last_checked_ms = Some(now_epoch_ms());
            }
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
    /// visible UI state with an error.
    pub(crate) async fn check(&self, app: &AppHandle, interactive: bool) -> UpdateSnapshot {
        let Ok(mut pending) = self.pending.try_lock() else {
            // An update check or installation is already running; return its
            // current snapshot instead of queuing a duplicate request.
            return self.snapshot();
        };

        if interactive {
            self.set_phase(app, UpdatePhase::Checking, false);
        }

        let result = fetch_update(app).await;
        match result {
            Ok(Some(update)) => {
                let version = update.version.clone();
                let notes = normalize_notes(update.body.as_deref());
                let pub_date = update.date.map(|date| pub_date_label(&date.to_string()));
                let release_url = release_url_for(Some(&version));
                *pending = Some(update);
                tracing::info!("update available: v{version}");
                self.set_phase(
                    app,
                    UpdatePhase::Available {
                        version,
                        notes,
                        pub_date,
                        release_url,
                    },
                    true,
                )
            }
            Ok(None) => {
                *pending = None;
                tracing::info!("application is up to date");
                self.set_phase(app, UpdatePhase::UpToDate, true)
            }
            Err(err) => {
                tracing::warn!("update check failed: {}", error_chain(&err));
                if interactive {
                    self.set_phase(
                        app,
                        UpdatePhase::Error {
                            message: friendly_error(&err),
                            release_url: release_url_for(None),
                        },
                        true,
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
                self.set_phase(app, UpdatePhase::UpToDate, true);
                Err(UpdateError::AlreadyUpToDate)
            }
            Err(err) => {
                self.set_phase(
                    app,
                    UpdatePhase::Error {
                        message: friendly_error(&err),
                        release_url: release_url_for(None),
                    },
                    true,
                );
                Err(UpdateError::Check(err))
            }
        }
    }

    /// Download, verify, and install the available update, then restart the app.
    ///
    /// # Errors
    ///
    /// Returns [`UpdateError::Busy`] if another check/install is running,
    /// [`UpdateError::AlreadyUpToDate`] if no newer release exists, or
    /// [`UpdateError::Check`] / [`UpdateError::Install`] on failure.
    pub(crate) async fn install(&self, app: &AppHandle) -> Result<(), UpdateError> {
        let mut pending = self.pending.try_lock().map_err(|_| UpdateError::Busy)?;
        let update = self.resolve_pending_update(app, &mut pending).await?;

        let version = update.version.clone();
        let release_url = release_url_for(Some(&version));
        self.set_phase(
            app,
            UpdatePhase::Downloading {
                version: version.clone(),
                downloaded: 0,
                total: None,
            },
            false,
        );

        let tracker = Mutex::new(ProgressTracker::new());
        let app_for_chunk = app.clone();
        let version_for_chunk = version.clone();
        let app_for_finish = app.clone();
        let version_for_finish = version.clone();

        let install_result = Box::pin(update.download_and_install(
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
                    false,
                );
            },
            move || {
                self.set_phase(
                    &app_for_finish,
                    UpdatePhase::Installing {
                        version: version_for_finish.clone(),
                    },
                    false,
                );
            },
        ))
        .await;

        match install_result {
            Ok(()) => {
                *pending = None;
                self.set_phase(
                    app,
                    UpdatePhase::Installing {
                        version: version.clone(),
                    },
                    false,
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
                self.set_phase(
                    app,
                    UpdatePhase::Error {
                        message: friendly_error(&err),
                        release_url,
                    },
                    false,
                );
                Err(UpdateError::Install(err))
            }
        }
    }
}

/// Start the background update checker loop.
///
/// Waits briefly after launch, then checks once a day while
/// `auto_check_updates` is enabled in config.
pub(crate) fn spawn_background_loop(
    app: AppHandle,
    config: Arc<ConfigStore>,
    updater: Arc<UpdateManager>,
) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(INITIAL_CHECK_DELAY).await;
        loop {
            if config.snapshot().await.auto_check_updates {
                updater.check(&app, false).await;
            }
            tokio::time::sleep(CHECK_INTERVAL).await;
        }
    });
}

async fn fetch_update(app: &AppHandle) -> tauri_plugin_updater::Result<Option<Update>> {
    let updater = app.updater_builder().timeout(CHECK_TIMEOUT).build()?;
    Box::pin(updater.check()).await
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
    if total.is_some_and(|expected| next_bytes >= expected) {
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

/// Trim release notes and collapse empty notes to `None`.
#[must_use]
fn normalize_notes(body: Option<&str>) -> Option<String> {
    body.map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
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
            format!("No release asset found for this Mac ({target}).")
        }
        tauri_plugin_updater::Error::FailedToDetermineExtractPath => {
            "Cannot replace an unbundled build; download the release from GitHub instead."
                .to_string()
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

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use std::time::Duration;

    use super::{
        PROGRESS_EMIT_INTERVAL, UpdateManager, UpdatePhase, friendly_error, normalize_notes,
        pub_date_label, release_url_for, should_emit_progress,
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
    fn normalize_notes_drops_blank_bodies() {
        assert_eq!(normalize_notes(None), None);
        assert_eq!(normalize_notes(Some("   \n\t ")), None);
        assert_eq!(
            normalize_notes(Some("  Bug fixes\n")),
            Some("Bug fixes".to_string())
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
    }

    #[test]
    fn friendly_error_formats_common_updater_failures() {
        assert!(
            friendly_error(&tauri_plugin_updater::Error::ReleaseNotFound)
                .contains("No published release")
        );
        assert!(
            friendly_error(&tauri_plugin_updater::Error::FailedToDetermineExtractPath)
                .contains("unbundled")
        );
        assert!(
            friendly_error(&tauri_plugin_updater::Error::TempDirNotOnSameMountPoint)
                .contains("/Applications")
        );
    }

    #[test]
    fn snapshot_serializes_tagged_update_phase() {
        let manager = UpdateManager::new("0.1.0".to_string());
        let json = serde_json::to_value(manager.snapshot()).expect("serialize");
        assert_eq!(json["current_version"], "0.1.0");
        assert_eq!(json["state"]["status"], "idle");

        let available = UpdatePhase::Available {
            version: "0.2.0".to_string(),
            notes: Some("Auto-updater support".to_string()),
            pub_date: Some("2026-12-06".to_string()),
            release_url: release_url_for(Some("0.2.0")),
        };
        let available_json = serde_json::to_value(available).expect("serialize");
        assert_eq!(available_json["status"], "available");
        assert_eq!(available_json["version"], "0.2.0");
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
