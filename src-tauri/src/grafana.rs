//! Read-only Grafana alert ingestion: fetches the currently-active
//! alerts from a Grafana instance's Alertmanager-compatible API and
//! maps them onto the app's `Alert` domain type.
//!
//! Transport (reqwest) and wire parsing (`serde_json` over the
//! Alertmanager v2 schema) are kept separate so the parser is unit
//! testable without a network: `fetch_alerts` does I/O and delegates the
//! body to the pure `parse_alerts`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reqwest::{StatusCode, Url};
use serde::Deserialize;

use crate::config::GrafanaConfig;
use crate::metrics::{Alert, AlertSeverity, AlertState, AlertsUpdate};

/// Keychain service name under which Grafana tokens are stored, keyed by
/// the connection's `name`.
const KEYCHAIN_SERVICE: &str = "observer-ward.grafana";

/// Ceiling on the alerts response body. A few hundred alerts are tens of
/// KB; this bounds memory if the endpoint misbehaves.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Upper bound on one poll, keychain read included. The HTTP client has
/// its own 20s limit; this also covers a Keychain prompt nobody answers.
const POLL_TIMEOUT: Duration = Duration::from_secs(30);

/// Failure categories for Grafana alert ingestion. Each variant keeps
/// its underlying cause in the source chain, so the poll loop can render
/// it with `error::error_chain` at the edge.
#[derive(Debug, thiserror::Error)]
pub(crate) enum GrafanaError {
    #[error("no Grafana API token stored for connection '{name}'")]
    MissingToken { name: String },
    #[error("keychain access failed")]
    Keychain(#[source] keyring_core::Error),
    #[error("keychain task failed")]
    KeychainTask(#[source] tokio::task::JoinError),
    #[error("invalid Grafana URL {url}")]
    InvalidUrl {
        url: String,
        #[source]
        source: url::ParseError,
    },
    #[error("Grafana URL {url} must use http or https")]
    UnsupportedScheme { url: String },
    #[error("failed to build the Grafana HTTP client")]
    Client(#[source] reqwest::Error),
    #[error("request to Grafana failed")]
    Http(#[source] reqwest::Error),
    #[error("Grafana returned HTTP status {code}")]
    Status { code: u16 },
    #[error("timed out polling Grafana")]
    Timeout,
    #[error("Grafana response exceeded {limit} bytes")]
    BodyTooLarge { limit: usize },
    #[error("failed to parse the Grafana alert response")]
    Parse(#[source] serde_json::Error),
    #[error("enter a token to test a different Grafana host before saving")]
    TokenRequiredForNewHost,
}

// -- Keychain --------------------------------------------------------------

#[cfg(target_os = "macos")]
fn keychain_store() -> Result<&'static apple_native_keyring_store::keychain::Store, GrafanaError> {
    use std::sync::OnceLock;

    use apple_native_keyring_store::keychain::Store;

    static STORE: OnceLock<Arc<Store>> = OnceLock::new();

    if let Some(store) = STORE.get() {
        return Ok(store.as_ref());
    }
    let store = Store::new().map_err(GrafanaError::Keychain)?;
    Ok(STORE.get_or_init(|| store).as_ref())
}

#[cfg(target_os = "macos")]
fn keychain_entry(name: &str) -> Result<keyring_core::Entry, GrafanaError> {
    use keyring_core::api::CredentialStoreApi as _;

    keychain_store()?
        .build(KEYCHAIN_SERVICE, name, None)
        .map_err(GrafanaError::Keychain)
}

#[cfg(not(target_os = "macos"))]
fn keychain_entry(_name: &str) -> Result<keyring_core::Entry, GrafanaError> {
    Err(GrafanaError::Keychain(keyring_core::Error::NoDefaultStore))
}

/// Read the stored API token for the connection named `name`.
///
/// Blocking: the macOS Keychain may show a prompt. Call from a blocking
/// context.
///
/// # Errors
///
/// [`GrafanaError::MissingToken`] if none is stored, or
/// [`GrafanaError::Keychain`] if the keychain cannot be accessed.
pub(crate) fn read_token(name: &str) -> Result<String, GrafanaError> {
    match keychain_entry(name)?.get_password() {
        Ok(token) => Ok(token),
        Err(keyring_core::Error::NoEntry) => Err(GrafanaError::MissingToken {
            name: name.to_string(),
        }),
        Err(source) => Err(GrafanaError::Keychain(source)),
    }
}

/// Store `token` for `name`, replacing any previous one. Blocking.
///
/// # Errors
///
/// [`GrafanaError::Keychain`] if the keychain cannot be written.
pub(crate) fn store_token(name: &str, token: &str) -> Result<(), GrafanaError> {
    keychain_entry(name)?
        .set_password(token)
        .map_err(GrafanaError::Keychain)
}

/// Remove the token for `name`. Removing a token that was never stored
/// succeeds. Blocking.
///
/// # Errors
///
/// [`GrafanaError::Keychain`] if the keychain cannot be written.
pub(crate) fn delete_token(name: &str) -> Result<(), GrafanaError> {
    match keychain_entry(name)?.delete_credential() {
        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
        Err(source) => Err(GrafanaError::Keychain(source)),
    }
}

/// Whether a token is stored for `name`, without returning it. Blocking.
///
/// # Errors
///
/// [`GrafanaError::Keychain`] if the keychain cannot be read.
pub(crate) fn has_token(name: &str) -> Result<bool, GrafanaError> {
    match read_token(name) {
        Ok(_) => Ok(true),
        Err(GrafanaError::MissingToken { .. }) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Bumped whenever the app writes or deletes a token, so the poller knows
/// its cached copy is stale without reading the keychain every cycle.
#[derive(Debug, Default)]
pub(crate) struct TokenEpoch(AtomicU64);

impl TokenEpoch {
    pub(crate) fn bump(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }

    fn current(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }
}

// -- Wire format -----------------------------------------------------------

/// Alertmanager v2 `GettableAlert`, only the fields the app uses.
/// `#[serde(default)]` tolerates instances that omit optional members.
#[derive(Debug, Deserialize)]
struct GettableAlert {
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
    #[serde(rename = "startsAt", default)]
    starts_at: String,
    #[serde(rename = "generatorURL")]
    generator_url: Option<String>,
    #[serde(default)]
    fingerprint: String,
    #[serde(default)]
    status: AlertStatus,
}

#[derive(Debug, Deserialize, Default)]
struct AlertStatus {
    #[serde(default)]
    state: WireAlertState,
}

#[derive(Debug, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum WireAlertState {
    #[default]
    Active,
    Suppressed,
    Unprocessed,
    /// A state newer than this code; shown as firing rather than hidden.
    #[serde(other)]
    Other,
}

/// Grafana's fingerprint, or a stable stand-in built from the labels
/// (which identify an alert in Alertmanager). Without the stand-in every
/// fingerprint-less alert would share the key `""` and only the first
/// would ever notify.
fn fingerprint(raw: &GettableAlert) -> String {
    if !raw.fingerprint.is_empty() {
        return raw.fingerprint.clone();
    }
    let labels: Vec<String> = raw.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
    format!("labels:{}", labels.join(","))
}

fn to_alert(raw: GettableAlert) -> Alert {
    let fingerprint = fingerprint(&raw);
    let name = raw
        .labels
        .get("alertname")
        .cloned()
        .unwrap_or_else(|| "(unnamed)".to_string());
    let severity = AlertSeverity::from_label(raw.labels.get("severity").map(String::as_str));
    // Only "suppressed" means silenced/inhibited; anything else is
    // treated as actively firing.
    let state = match raw.status.state {
        WireAlertState::Suppressed => AlertState::Suppressed,
        WireAlertState::Active | WireAlertState::Unprocessed | WireAlertState::Other => {
            AlertState::Active
        }
    };
    let mut annotations = raw.annotations;
    Alert {
        fingerprint,
        name,
        severity,
        state,
        summary: annotations.remove("summary").unwrap_or_default(),
        description: annotations.remove("description").unwrap_or_default(),
        starts_at: raw.starts_at,
        labels: raw.labels,
        generator_url: raw.generator_url,
    }
}

/// Parse an Alertmanager v2 `/alerts` JSON array body into domain alerts.
///
/// # Errors
///
/// Returns [`GrafanaError::Parse`] if `body` is not a JSON array of
/// Alertmanager v2 alert objects.
fn parse_alerts(body: &[u8]) -> Result<Vec<Alert>, GrafanaError> {
    let raw: Vec<GettableAlert> = serde_json::from_slice(body).map_err(GrafanaError::Parse)?;
    Ok(raw.into_iter().map(to_alert).collect())
}

// -- HTTP client -----------------------------------------------------------

/// HTTP client bound to one Grafana instance and token.
struct GrafanaBackend {
    alerts_url: Url,
    verify_tls: bool,
    token: String,
    client: reqwest::Client,
}

impl GrafanaBackend {
    fn new(config: &GrafanaConfig, token: String) -> Result<Self, GrafanaError> {
        let alerts_url = alerts_url(&config.url)?;
        let client = reqwest::Client::builder()
            // verify_tls == false opts out of certificate validation for a
            // trusted self-signed instance; default config keeps it on.
            .tls_danger_accept_invalid_certs(!config.verify_tls)
            .connect_timeout(Duration::from_secs(10))
            // Covers the whole exchange, body included.
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(GrafanaError::Client)?;
        Ok(Self {
            alerts_url,
            verify_tls: config.verify_tls,
            token,
            client,
        })
    }

    fn matches(&self, config: &GrafanaConfig, token: &str) -> bool {
        alerts_url(&config.url).is_ok_and(|url| url == self.alerts_url)
            && self.verify_tls == config.verify_tls
            && self.token == token
    }

    async fn fetch_alerts(&self) -> Result<Vec<Alert>, GrafanaError> {
        let mut response = self
            .client
            .get(self.alerts_url.clone())
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(GrafanaError::Http)?;
        let status = response.status();
        if !status.is_success() {
            return Err(GrafanaError::Status {
                code: status.as_u16(),
            });
        }

        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(GrafanaError::Http)? {
            if body.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
                return Err(GrafanaError::BodyTooLarge {
                    limit: MAX_BODY_BYTES,
                });
            }
            body.extend_from_slice(&chunk);
        }
        parse_alerts(&body)
    }
}

/// The Grafana-embedded Alertmanager alerts endpoint (note the
/// `/api/alertmanager/grafana/...` prefix, not the raw Alertmanager
/// `/api/v2/alerts` path).
///
/// The request carries a bearer token, so it must use https; plain http
/// is allowed only to a loopback host, where nothing crosses the network.
fn alerts_url(base: &str) -> Result<Url, GrafanaError> {
    let joined = format!(
        "{}/api/alertmanager/grafana/api/v2/alerts",
        base.trim().trim_end_matches('/')
    );
    let url = Url::parse(&joined).map_err(|source| GrafanaError::InvalidUrl {
        url: redact_userinfo(base),
        source,
    })?;
    let loopback = match url.host() {
        Some(url::Host::Domain(domain)) => domain == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    match url.scheme() {
        "https" => Ok(url),
        "http" if loopback => Ok(url),
        _ => Err(GrafanaError::UnsupportedScheme {
            url: redact_userinfo(base),
        }),
    }
}

/// `base` with any `user:password@` replaced, for error messages shown in
/// the UI and logs.
fn redact_userinfo(base: &str) -> String {
    let Some((scheme, rest)) = base.split_once("://") else {
        return base.to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) => format!("{scheme}://***@{}", &rest[at + 1..]),
        None => base.to_string(),
    }
}

/// Check that `base` can form the alerts URL, so a bad URL is rejected
/// when saved rather than failing every poll.
///
/// # Errors
///
/// [`GrafanaError::InvalidUrl`] or [`GrafanaError::UnsupportedScheme`].
pub(crate) fn validate_url(base: &str) -> Result<(), GrafanaError> {
    alerts_url(base).map(drop)
}

/// Probe a Grafana connection from the settings form and return how many
/// active alerts it currently reports. Validates the URL before touching the
/// Keychain, wraps the entire operation (including Keychain prompts) in
/// [`POLL_TIMEOUT`], and refuses to send the stored Keychain token to an
/// unsaved host whose origin differs from `saved_url`.
///
/// # Errors
///
/// [`GrafanaError`] if URL validation, origin check, Keychain lookup, HTTP
/// fetch, or response parsing fails.
pub(crate) async fn test_connection(
    config: &GrafanaConfig,
    token_override: Option<String>,
    saved_url: Option<&str>,
) -> Result<usize, GrafanaError> {
    // Validate the URL before reading the Keychain so bad URLs fail fast.
    let target_url = alerts_url(&config.url)?;
    let trimmed_override = token_override
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());

    if trimmed_override.is_none() {
        let same_origin = saved_url
            .and_then(|u| alerts_url(u).ok())
            .is_some_and(|saved| saved.origin() == target_url.origin());
        if !same_origin {
            return Err(GrafanaError::TokenRequiredForNewHost);
        }
    }

    tokio::time::timeout(POLL_TIMEOUT, async {
        let token = if let Some(t) = trimmed_override {
            t
        } else {
            let name = config.name.clone();
            tokio::task::spawn_blocking(move || read_token(&name))
                .await
                .map_err(GrafanaError::KeychainTask)??
        };
        let backend = GrafanaBackend::new(config, token)?;
        let alerts = backend.fetch_alerts().await?;
        Ok(alerts
            .iter()
            .filter(|a| a.state == AlertState::Active)
            .count())
    })
    .await
    .map_err(|_| GrafanaError::Timeout)?
}

// -- Poll-loop source ------------------------------------------------------

/// Reads a token from the keychain. A plain function so tests can count
/// or delay reads without touching the real Keychain.
type TokenReader = fn(&str) -> Result<String, GrafanaError>;

/// The token last read from the keychain, and for which connection name
/// and epoch, so it is re-read only when something changed.
struct CachedToken {
    name: String,
    epoch: u64,
    token: String,
}

/// A keychain read in flight, kept across polls.
struct PendingRead {
    name: String,
    epoch: u64,
    handle: tokio::task::JoinHandle<Result<String, GrafanaError>>,
}

/// Owns everything the poll loop needs to fetch alerts: the cached token,
/// any keychain read in flight, the HTTP backend, and the epoch shared
/// with the token commands.
pub(crate) struct AlertSource {
    epoch: Arc<TokenEpoch>,
    read_token: TokenReader,
    token: Option<CachedToken>,
    pending_read: Option<PendingRead>,
    backend: Option<GrafanaBackend>,
}

impl AlertSource {
    pub(crate) fn new(epoch: Arc<TokenEpoch>) -> Self {
        Self::with_reader(epoch, read_token)
    }

    fn with_reader(epoch: Arc<TokenEpoch>, read_token: TokenReader) -> Self {
        Self {
            epoch,
            read_token,
            token: None,
            pending_read: None,
            backend: None,
        }
    }

    /// Fetch active alerts. `None` when no connection is configured or it
    /// is disabled. Failures come back as an update with `source_error`
    /// set, so the UI can show "unreachable" instead of "all clear".
    pub(crate) async fn poll(&mut self, config: Option<&GrafanaConfig>) -> Option<AlertsUpdate> {
        let Some(config) = config.filter(|c| c.enabled) else {
            self.token = None;
            self.backend = None;
            return None;
        };

        // Bounds the keychain read too: an unanswered Keychain prompt must
        // not hold up the metrics the poller publishes alongside alerts.
        let fetched = tokio::time::timeout(POLL_TIMEOUT, self.fetch(config))
            .await
            .unwrap_or(Err(GrafanaError::Timeout));
        let update = match fetched {
            Ok(alerts) => AlertsUpdate {
                alerts,
                source_error: None,
            },
            Err(e) => {
                self.note_failure(&e);
                AlertsUpdate {
                    alerts: Vec::new(),
                    source_error: Some(crate::error::error_chain(&e)),
                }
            }
        };
        Some(update)
    }

    /// A 401/403 may mean the token was rotated outside the app, so the
    /// next poll reads it from the keychain again.
    fn note_failure(&mut self, error: &GrafanaError) {
        if let GrafanaError::Status { code } = error
            && (*code == StatusCode::UNAUTHORIZED || *code == StatusCode::FORBIDDEN)
        {
            self.token = None;
        }
    }

    async fn fetch(&mut self, config: &GrafanaConfig) -> Result<Vec<Alert>, GrafanaError> {
        let token = self.token(&config.name).await?;

        let backend = match self.backend.take() {
            Some(backend) if backend.matches(config, &token) => backend,
            Some(_) | None => GrafanaBackend::new(config, token)?,
        };
        let result = backend.fetch_alerts().await;
        self.backend = Some(backend);
        result
    }

    /// The token for `name`, from the cache when the epoch is unchanged.
    async fn token(&mut self, name: &str) -> Result<String, GrafanaError> {
        let epoch = self.epoch.current();
        if let Some(cached) = &self.token
            && cached.name == name
            && cached.epoch == epoch
        {
            return Ok(cached.token.clone());
        }
        self.token = None;

        // A read still running from a timed-out poll (say, a Keychain
        // prompt left open) is awaited again rather than joined by another
        // blocking thread every cycle.
        let pending = match self.pending_read.take() {
            Some(pending) if pending.name == name && pending.epoch == epoch => pending,
            Some(_) | None => {
                let read = self.read_token;
                let owned_name = name.to_string();
                PendingRead {
                    name: name.to_string(),
                    epoch,
                    handle: tokio::task::spawn_blocking(move || read(&owned_name)),
                }
            }
        };
        // Cancellation-safe: the handle lives in `pending_read` while it is
        // awaited, so a dropped poll leaves it for the next one.
        let pending = self.pending_read.insert(pending);
        let joined = (&mut pending.handle).await;
        self.pending_read = None;
        let token = joined.map_err(GrafanaError::KeychainTask)??;

        self.token = Some(CachedToken {
            name: name.to_string(),
            epoch,
            token: token.clone(),
        });
        Ok(token)
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use super::*;

    use std::sync::atomic::AtomicUsize;

    fn parse(body: &str) -> Vec<Alert> {
        parse_alerts(body.as_bytes()).expect("parse")
    }

    fn config(url: &str) -> GrafanaConfig {
        GrafanaConfig {
            name: "home".to_string(),
            url: url.to_string(),
            verify_tls: true,
            enabled: true,
        }
    }

    #[test]
    fn parses_one_active_alert() {
        let alerts = parse(
            r#"[
            {
                "labels": {"alertname": "HighCPU", "severity": "critical", "instance": "web-1"},
                "annotations": {"summary": "CPU above 90%", "description": "web-1 at 95%"},
                "startsAt": "2026-06-15T10:00:00.000Z",
                "generatorURL": "https://grafana.internal/alerting/view",
                "fingerprint": "abc123",
                "status": {"state": "active"}
            }
        ]"#,
        );
        assert_eq!(alerts.len(), 1);
        let a = &alerts[0];
        assert_eq!(a.fingerprint, "abc123");
        assert_eq!(a.name, "HighCPU");
        assert_eq!(a.severity, AlertSeverity::Critical);
        assert_eq!(a.state, AlertState::Active);
        assert_eq!(a.summary, "CPU above 90%");
        assert_eq!(a.description, "web-1 at 95%");
        assert_eq!(
            a.generator_url.as_deref(),
            Some("https://grafana.internal/alerting/view")
        );
        assert_eq!(a.labels.get("instance").map(String::as_str), Some("web-1"));
    }

    #[test]
    fn alert_states_map_to_active_or_suppressed() {
        let state = |s: &str| {
            let body =
                format!(r#"[{{"labels": {{"alertname": "X"}}, "status": {{"state": "{s}"}}}}]"#);
            parse(&body)[0].state
        };
        assert_eq!(state("active"), AlertState::Active);
        assert_eq!(state("suppressed"), AlertState::Suppressed);
        assert_eq!(state("unprocessed"), AlertState::Active);
        assert_eq!(state("some-future-state"), AlertState::Active);
    }

    #[test]
    fn missing_fields_get_defaults() {
        let alerts = parse(r#"[{"labels": {"severity": "warning"}}]"#);
        let a = &alerts[0];
        assert_eq!(a.name, "(unnamed)");
        assert_eq!(a.state, AlertState::Active);
        assert_eq!(a.summary, "");
        assert_eq!(a.description, "");

        let alerts = parse(r#"[{"labels": {"alertname": "X"}}]"#);
        assert_eq!(alerts[0].severity, AlertSeverity::Unknown);
    }

    #[test]
    fn fingerprintless_alerts_get_distinct_label_keys() {
        let alerts = parse(
            r#"[
            {"labels": {"alertname": "A", "instance": "web-1"}},
            {"labels": {"alertname": "A", "instance": "web-2"}},
            {"labels": {"alertname": "A", "instance": "web-1"}, "fingerprint": ""}
        ]"#,
        );
        assert_ne!(alerts[0].fingerprint, alerts[1].fingerprint);
        assert_eq!(alerts[0].fingerprint, alerts[2].fingerprint);
        assert_ne!(alerts[0].fingerprint, "");
    }

    #[test]
    fn empty_and_invalid_bodies() {
        assert_eq!(parse("[]"), []);
        assert!(parse_alerts(b"not json").is_err());
    }

    #[test]
    fn parses_multiple_alerts_independently() {
        let alerts = parse(
            r#"[
            {
                "labels": {"alertname": "HighCPU", "severity": "critical"},
                "fingerprint": "fp1",
                "status": {"state": "active"}
            },
            {
                "labels": {"alertname": "DiskWarn", "severity": "warning"},
                "fingerprint": "fp2",
                "status": {"state": "suppressed"}
            }
        ]"#,
        );
        assert_eq!(alerts.len(), 2);
        assert_eq!(alerts[0].fingerprint, "fp1");
        assert_eq!(alerts[0].severity, AlertSeverity::Critical);
        assert_eq!(alerts[0].state, AlertState::Active);
        assert_eq!(alerts[1].fingerprint, "fp2");
        assert_eq!(alerts[1].severity, AlertSeverity::Warning);
        assert_eq!(alerts[1].state, AlertState::Suppressed);
    }

    #[test]
    fn backend_matches_endpoint_tls_and_token() {
        let cfg = config("https://grafana.internal");
        let backend = GrafanaBackend::new(&cfg, "token".to_string()).expect("build");

        assert!(backend.matches(&cfg, "token"));
        assert!(backend.matches(&config("https://grafana.internal/"), "token"));
        assert!(!backend.matches(&cfg, "rotated"));
        assert!(!backend.matches(&config("https://other.internal"), "token"));
        let insecure = GrafanaConfig {
            verify_tls: false,
            ..cfg
        };
        assert!(!backend.matches(&insecure, "token"));
    }

    #[test]
    fn alerts_url_requires_https_except_on_loopback() {
        let url = alerts_url("https://grafana.internal/").expect("valid");
        assert_eq!(
            url.as_str(),
            "https://grafana.internal/api/alertmanager/grafana/api/v2/alerts"
        );
        for local in [
            "http://localhost:3000",
            "http://127.0.0.1:3000",
            "http://[::1]:3000",
        ] {
            alerts_url(local).expect(local);
        }

        for refused in [
            "http://grafana.internal",
            "file:///etc/passwd",
            "ftp://g.internal",
        ] {
            assert!(
                matches!(
                    alerts_url(refused),
                    Err(GrafanaError::UnsupportedScheme { .. })
                ),
                "{refused}"
            );
        }
        assert!(matches!(
            alerts_url("grafana.internal"),
            Err(GrafanaError::InvalidUrl { .. })
        ));
    }

    #[test]
    fn url_errors_never_echo_credentials() {
        let err = alerts_url("http://admin:hunter2@grafana.internal/x").expect_err("http refused");

        let rendered = crate::error::error_chain(&err);

        assert!(!rendered.contains("hunter2"), "{rendered}");
        assert!(rendered.contains("***@grafana.internal/x"), "{rendered}");
        assert_eq!(
            redact_userinfo("https://g.internal/a@b"),
            "https://g.internal/a@b"
        );
    }

    #[tokio::test]
    async fn disabled_or_missing_config_yields_no_update() {
        let mut source = AlertSource::new(Arc::default());
        assert!(source.poll(None).await.is_none());

        let disabled = GrafanaConfig {
            enabled: false,
            ..config("https://grafana.internal")
        };
        assert!(source.poll(Some(&disabled)).await.is_none());
    }

    #[tokio::test]
    async fn token_is_read_once_until_the_epoch_moves() {
        static READS: AtomicUsize = AtomicUsize::new(0);
        #[expect(
            clippy::unnecessary_wraps,
            reason = "must match the TokenReader signature"
        )]
        fn reader(_: &str) -> Result<String, GrafanaError> {
            let n = READS.fetch_add(1, Ordering::SeqCst);
            Ok(format!("token-{n}"))
        }
        let epoch = Arc::new(TokenEpoch::default());
        let mut source = AlertSource::with_reader(Arc::clone(&epoch), reader);

        assert_eq!(source.token("home").await.expect("read"), "token-0");
        assert_eq!(source.token("home").await.expect("cached"), "token-0");
        assert_eq!(READS.load(Ordering::SeqCst), 1);

        epoch.bump();
        assert_eq!(source.token("home").await.expect("re-read"), "token-1");

        assert_eq!(source.token("other").await.expect("new name"), "token-2");
        assert_eq!(READS.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn unauthorized_response_forces_a_reread() {
        static READS: AtomicUsize = AtomicUsize::new(0);
        #[expect(
            clippy::unnecessary_wraps,
            reason = "must match the TokenReader signature"
        )]
        fn reader(_: &str) -> Result<String, GrafanaError> {
            READS.fetch_add(1, Ordering::SeqCst);
            Ok("token".to_string())
        }
        let mut source = AlertSource::with_reader(Arc::default(), reader);
        source.token("home").await.expect("read");

        source.note_failure(&GrafanaError::Status { code: 500 });
        source.token("home").await.expect("still cached");
        assert_eq!(READS.load(Ordering::SeqCst), 1);

        source.note_failure(&GrafanaError::Status { code: 401 });
        source.token("home").await.expect("re-read");
        assert_eq!(READS.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_read_left_running_by_a_timeout_is_reused() {
        static READS: AtomicUsize = AtomicUsize::new(0);
        #[expect(
            clippy::unnecessary_wraps,
            reason = "must match the TokenReader signature"
        )]
        fn slow_reader(_: &str) -> Result<String, GrafanaError> {
            READS.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(200));
            Ok("token".to_string())
        }
        let mut source = AlertSource::with_reader(Arc::default(), slow_reader);

        let first = tokio::time::timeout(Duration::from_millis(20), source.token("home")).await;
        assert!(first.is_err(), "the first poll times out mid-read");
        assert!(source.pending_read.is_some());

        assert_eq!(source.token("home").await.expect("joined"), "token");
        assert_eq!(READS.load(Ordering::SeqCst), 1, "no second blocking read");
        assert!(source.pending_read.is_none());
    }
}
