//! Persisted app configuration: model, validation, and JSON storage.

use std::borrow::Borrow;
use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Accepted foreground poll interval, matching the settings form.
const FOREGROUND_POLL_SECS: std::ops::RangeInclusive<u64> = 5..=120;

/// Accepted background poll interval, matching the settings form.
const BACKGROUND_POLL_SECS: std::ops::RangeInclusive<u64> = 30..=600;

/// Accepted threshold percentages (`warn` must be strictly less than `crit`).
const WARN_THRESHOLD_RANGE: std::ops::RangeInclusive<u8> = 1..=98;
const CRIT_THRESHOLD_RANGE: std::ops::RangeInclusive<u8> = 2..=99;

/// Warning and critical usage thresholds, in percent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Thresholds {
    pub(crate) warn: f64,
    pub(crate) crit: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            warn: f64::from(default_warn_threshold()),
            crit: f64::from(default_crit_threshold()),
        }
    }
}

/// Terminal emulator used for `ssh` and `kubectl logs` commands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TerminalApp {
    #[default]
    Terminal,
    Warp,
    ITerm2,
    Ghostty,
    WezTerm,
}

impl<'de> Deserialize<'de> for TerminalApp {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        let normalized = raw.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "terminal" | "terminal.app" => Ok(Self::Terminal),
            "warp" => Ok(Self::Warp),
            "iterm2" | "iterm" => Ok(Self::ITerm2),
            "ghostty" => Ok(Self::Ghostty),
            "wezterm" => Ok(Self::WezTerm),
            other => {
                tracing::warn!("unknown terminal '{other}' in config; falling back to Terminal");
                Ok(Self::default())
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AppConfig {
    #[serde(default = "default_foreground_poll")]
    pub(crate) foreground_poll_secs: u64,
    #[serde(default = "default_background_poll")]
    pub(crate) background_poll_secs: u64,
    #[serde(default = "default_warn_threshold")]
    pub(crate) warn_threshold: u8,
    #[serde(default = "default_crit_threshold")]
    pub(crate) crit_threshold: u8,
    #[serde(default)]
    pub(crate) terminal: TerminalApp,
    /// Optional global shortcut (e.g. `CmdOrCtrl+Shift+O`) that toggles the
    /// popover from anywhere. Unset by default.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_trimmed_option"
    )]
    pub(crate) global_shortcut: Option<String>,
    #[serde(default)]
    pub(crate) servers: Vec<ServerConfig>,
    #[serde(default)]
    pub(crate) notifications_enabled: bool,
    #[serde(default = "default_auto_check_updates")]
    pub(crate) auto_check_updates: bool,
    #[serde(default)]
    pub(crate) grafana: Option<GrafanaConfig>,
}

fn default_foreground_poll() -> u64 {
    10
}

fn default_background_poll() -> u64 {
    300
}

fn default_warn_threshold() -> u8 {
    60
}

fn default_crit_threshold() -> u8 {
    85
}

fn default_auto_check_updates() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            foreground_poll_secs: default_foreground_poll(),
            background_poll_secs: default_background_poll(),
            warn_threshold: default_warn_threshold(),
            crit_threshold: default_crit_threshold(),
            terminal: TerminalApp::default(),
            global_shortcut: None,
            servers: Vec::new(),
            notifications_enabled: false,
            auto_check_updates: default_auto_check_updates(),
            grafana: None,
        }
    }
}

impl AppConfig {
    /// Effective usage thresholds, clamped so a hand-edited config stays
    /// ordered (`warn < crit`) and in range.
    #[must_use]
    pub(crate) fn thresholds(&self) -> Thresholds {
        let crit = self
            .crit_threshold
            .clamp(*CRIT_THRESHOLD_RANGE.start(), *CRIT_THRESHOLD_RANGE.end());
        let warn = self
            .warn_threshold
            .clamp(*WARN_THRESHOLD_RANGE.start(), crit.saturating_sub(1));
        Thresholds {
            warn: f64::from(warn),
            crit: f64::from(crit),
        }
    }
    /// Poll interval while the popover is open. Clamped, since a file
    /// edited by hand may hold any value.
    #[must_use]
    pub(crate) fn foreground_interval(&self) -> Duration {
        Duration::from_secs(clamp_to(self.foreground_poll_secs, &FOREGROUND_POLL_SECS))
    }

    /// Poll interval while the popover is hidden. Clamped like
    /// [`Self::foreground_interval`].
    #[must_use]
    pub(crate) fn background_interval(&self) -> Duration {
        Duration::from_secs(clamp_to(self.background_poll_secs, &BACKGROUND_POLL_SECS))
    }

    /// The server named `name`, if any.
    #[must_use]
    pub(crate) fn server(&self, name: &str) -> Option<&ServerConfig> {
        self.servers.iter().find(|s| s.name().as_str() == name)
    }

    pub(crate) fn server_mut(&mut self, name: &str) -> Option<&mut ServerConfig> {
        self.servers.iter_mut().find(|s| s.name().as_str() == name)
    }

    /// Add `server`. A Kubernetes entry for a kubeconfig context that is
    /// already configured adds its namespaces to that cluster instead, and
    /// its own name is not used: one cluster is one connection and one card.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Invalid`] for a Kubernetes entry with a bad namespace
    /// list, or [`ConfigError::AlreadyWatched`] when its cluster already
    /// watches every namespace of `server`; nothing changes then.
    pub(crate) fn add_server(&mut self, server: ServerConfig) -> Result<(), ConfigError> {
        if let ServerConfig::K8s(target) = &server {
            target.validate_namespaces()?;
        }
        if let ServerConfig::K8s(target) = &server
            && let Some(existing) = self.cluster_mut(target)
        {
            let changes_auto =
                target.auto_discover.is_some() && target.auto_discover != existing.auto_discover;
            let all_watched = target
                .namespaces
                .iter()
                .all(|ns| existing.namespace(&ns.name).is_some());
            if !changes_auto && all_watched {
                let namespaces = if target.namespaces.is_empty() {
                    "all allowed namespaces".to_string()
                } else {
                    target
                        .namespaces
                        .iter()
                        .map(|ns| ns.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                return Err(ConfigError::AlreadyWatched {
                    cluster: existing.name.clone(),
                    namespaces,
                });
            }
        }
        self.insert(server);
        Ok(())
    }

    /// Join Kubernetes entries that share a kubeconfig context into the
    /// first of them, which keeps its name and position. Older files hold
    /// one entry per namespace, so each poll read the same nodes once per
    /// namespace and showed them as separate clusters.
    pub(crate) fn merge_clusters(&mut self) {
        for server in std::mem::take(&mut self.servers) {
            self.insert(server);
        }
    }

    /// Push `server`, or fold it into the cluster for its context.
    fn insert(&mut self, server: ServerConfig) {
        let target = match server {
            ServerConfig::K8s(target) => target,
            ServerConfig::Ssh(_) => {
                self.servers.push(server);
                return;
            }
        };
        match self.cluster_mut(&target) {
            Some(existing) => {
                if target.auto_discover.is_some() {
                    existing.auto_discover = target.auto_discover;
                }
                for namespace in target.namespaces {
                    existing.watch(namespace);
                }
                if existing.prometheus.is_none() {
                    existing.prometheus = target.prometheus;
                }
            }
            None => self.servers.push(ServerConfig::K8s(target)),
        }
    }

    /// The configured cluster for `target`'s kubeconfig context.
    fn cluster_mut(&mut self, target: &K8sTarget) -> Option<&mut K8sTarget> {
        self.servers.iter_mut().find_map(|s| match s {
            ServerConfig::K8s(existing) if existing.same_cluster(target) => Some(existing),
            ServerConfig::K8s(_) | ServerConfig::Ssh(_) => None,
        })
    }

    /// Check the config invariants a write must keep (poll intervals in the form's
    /// range; unique server names without `/`), but only for what differs
    /// from `previous`: changed intervals and servers that were not there
    /// before. A legacy file (a `/` in a name, a hand-edited interval) must
    /// not block unrelated edits such as removing a different server. The
    /// Grafana URL is checked separately, by `grafana::validate_url`, when
    /// settings are saved.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Invalid`] or [`ConfigError::DuplicateServer`] for the
    /// first new violation.
    pub(crate) fn validate_change_from(&self, previous: &AppConfig) -> Result<(), ConfigError> {
        let intervals_changed = self.foreground_poll_secs != previous.foreground_poll_secs
            || self.background_poll_secs != previous.background_poll_secs;
        if intervals_changed {
            check_intervals(self)?;
        }
        let thresholds_changed = self.warn_threshold != previous.warn_threshold
            || self.crit_threshold != previous.crit_threshold;
        if thresholds_changed {
            check_thresholds(self)?;
        }

        for server in &self.servers {
            // Only the name is checked, so a server already there under the
            // same name (say, with a workload newly hidden) needs no check,
            // and a legacy name must not block that edit.
            if count_named(previous, server.name()) == 0 {
                server.name().validate()?;
            }
            // A name shared by more servers than before is a new duplicate,
            // even when the added entry is an exact copy of an existing one.
            let name = server.name();
            if count_named(self, name) > count_named(previous, name).max(1) {
                return Err(ConfigError::DuplicateServer(name.clone()));
            }
            if let ServerConfig::K8s(target) = server
                && namespaces_changed(target, previous)
            {
                target.validate_namespaces()?;
            }
        }
        Ok(())
    }
}

/// Whether `target`'s namespace list differs from the entry of the same
/// name in `previous` (or there is none). Hiding a workload keeps the list.
fn namespaces_changed(target: &K8sTarget, previous: &AppConfig) -> bool {
    match previous.server(target.name.as_str()) {
        Some(ServerConfig::K8s(before)) => {
            before.auto_discover != target.auto_discover
                || !before
                    .namespaces
                    .iter()
                    .map(|ns| &ns.name)
                    .eq(target.namespaces.iter().map(|ns| &ns.name))
        }
        Some(ServerConfig::Ssh(_)) | None => true,
    }
}

fn count_named(config: &AppConfig, name: &ServerName) -> usize {
    config.servers.iter().filter(|s| s.name() == name).count()
}

fn check_intervals(config: &AppConfig) -> Result<(), ConfigError> {
    if !FOREGROUND_POLL_SECS.contains(&config.foreground_poll_secs) {
        return Err(invalid(format!(
            "foreground poll interval must be {}-{} seconds",
            FOREGROUND_POLL_SECS.start(),
            FOREGROUND_POLL_SECS.end()
        )));
    }
    if !BACKGROUND_POLL_SECS.contains(&config.background_poll_secs) {
        return Err(invalid(format!(
            "background poll interval must be {}-{} seconds",
            BACKGROUND_POLL_SECS.start(),
            BACKGROUND_POLL_SECS.end()
        )));
    }
    Ok(())
}

fn check_thresholds(config: &AppConfig) -> Result<(), ConfigError> {
    if !WARN_THRESHOLD_RANGE.contains(&config.warn_threshold) {
        return Err(invalid(format!(
            "warn threshold must be {}-{}%",
            WARN_THRESHOLD_RANGE.start(),
            WARN_THRESHOLD_RANGE.end()
        )));
    }
    if !CRIT_THRESHOLD_RANGE.contains(&config.crit_threshold) {
        return Err(invalid(format!(
            "critical threshold must be {}-{}%",
            CRIT_THRESHOLD_RANGE.start(),
            CRIT_THRESHOLD_RANGE.end()
        )));
    }
    if config.warn_threshold >= config.crit_threshold {
        return Err(invalid(
            "warn threshold must be lower than critical threshold".to_string(),
        ));
    }
    Ok(())
}

fn clamp_to(value: u64, range: &std::ops::RangeInclusive<u64>) -> u64 {
    value.clamp(*range.start(), *range.end())
}

fn invalid(reason: String) -> ConfigError {
    ConfigError::Invalid { reason }
}

/// A configured server's name: its identity in the config, the poller
/// and the UI.
///
/// Pod cards are keyed `cluster/pod` in the UI, so a `/` in a cluster
/// name would make those keys ambiguous; [`Self::validate`] rejects it.
/// Deserialization does not validate, so a config written before the
/// rule existed still loads; every write validates.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct ServerName(String);

impl ServerName {
    #[must_use]
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// # Errors
    ///
    /// [`ConfigError::Invalid`] if the name is blank or contains `/`.
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        if self.0.trim().is_empty() {
            return Err(invalid("server name must not be empty".to_string()));
        }
        if self.0.contains('/') {
            return Err(invalid(format!(
                "server name '{}' must not contain '/'",
                self.0
            )));
        }
        Ok(())
    }
}

impl fmt::Display for ServerName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Borrow<str> for ServerName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl From<&str> for ServerName {
    fn from(name: &str) -> Self {
        Self(name.to_string())
    }
}

/// Connection details for a single Grafana instance whose alerts the
/// app displays. The API token is NOT stored here: it lives in the OS
/// keychain, keyed by `name` (see `grafana::read_token`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct GrafanaConfig {
    /// Display label and keychain key for this connection.
    pub(crate) name: String,
    /// Base URL, e.g. `https://grafana.internal` (no trailing path).
    pub(crate) url: String,
    /// Verify TLS certificates. Defaults to true; set false only for a
    /// self-signed instance you trust.
    #[serde(default = "default_verify_tls")]
    pub(crate) verify_tls: bool,
    #[serde(default)]
    pub(crate) enabled: bool,
}

fn default_verify_tls() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum ServerConfig {
    K8s(K8sTarget),
    Ssh(SshTarget),
}

/// A Kubernetes cluster: which kubeconfig context to use and which of its
/// namespaces to watch. One entry per cluster, so nodes are polled once
/// however many namespaces are watched.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "K8sTargetFile")]
pub(crate) struct K8sTarget {
    pub(crate) name: ServerName,
    /// Optional user-facing label shown in the UI and notifications.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) display_name: Option<String>,
    /// `None` uses `$KUBECONFIG` / `~/.kube/config`. May start with `~/`.
    pub(crate) kubeconfig: Option<PathBuf>,
    pub(crate) context: String,
    /// In display order. A write keeps at least one (with unique names) unless
    /// `auto_discover` is explicitly enabled (`Some(true)`), in which case
    /// namespaces are discovered on every poll and this list only holds
    /// hidden-workload rules (and optional fallback namespaces if listing
    /// namespaces is forbidden).
    pub(crate) namespaces: Vec<WatchedNamespace>,
    /// Where node disk, network and PVC figures come from when set, in
    /// place of kubelet stats (which need `nodes/proxy`). Omitted from the
    /// file when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prometheus: Option<PrometheusService>,
    /// Automatically discover and monitor every accessible namespace and its
    /// allowed resources on each poll. `None` follows the cluster's auth
    /// method (`true` for exec-auth / `OpenBao` clusters, `false` otherwise);
    /// `Some(false)` explicitly opts out even for exec-auth clusters. Omitted
    /// from the file when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) auto_discover: Option<bool>,
}

/// A Prometheus server inside the cluster, queried through the Kubernetes
/// API's service proxy, so it needs `get` on `services/proxy` in its
/// namespace and nothing else. Written `namespace/service:port`, as in
/// `monitoring/prometheus-server:80`; the port may be a number or the
/// service's port name (`monitoring/prometheus-k8s:web`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(into = "String")]
pub(crate) struct PrometheusService {
    pub(crate) namespace: String,
    pub(crate) service: String,
    /// A number from 1 to 65535, or a port name.
    pub(crate) port: String,
}

impl std::str::FromStr for PrometheusService {
    type Err = ConfigError;

    fn from_str(text: &str) -> Result<Self, ConfigError> {
        let malformed = || {
            invalid(format!(
                "Prometheus service '{text}' must be namespace/service:port, with \
                 lowercase names of letters, digits and '-', and a port number or name"
            ))
        };
        let (namespace, rest) = text.trim().split_once('/').ok_or_else(malformed)?;
        let (service, port) = rest.split_once(':').ok_or_else(malformed)?;
        // All three end up in a URL path. Kubernetes names are DNS labels
        // of at most 63 characters; a port name is at most 15 and has a
        // letter, so it is never mistaken for a number.
        let label = |name: &str, max: usize| {
            (1..=max).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        let numbered = port.parse::<u16>().is_ok_and(|number| number > 0);
        let named = label(port, 15) && port.bytes().any(|b| b.is_ascii_lowercase());
        if !label(namespace, 63) || !label(service, 63) || !(numbered || named) {
            return Err(malformed());
        }
        Ok(Self {
            namespace: namespace.to_string(),
            service: service.to_string(),
            port: port.to_string(),
        })
    }
}

impl From<PrometheusService> for String {
    fn from(service: PrometheusService) -> Self {
        service.to_string()
    }
}

impl fmt::Display for PrometheusService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}:{}", self.namespace, self.service, self.port)
    }
}

impl K8sTarget {
    /// Whether `other` is the same configured entry, ignoring which
    /// namespaces it watches. Namespaces are read over the one connection,
    /// so watching another namespace or hiding a workload must not drop
    /// the connection or reset a backoff.
    #[must_use]
    pub(crate) fn same_connection(&self, other: &K8sTarget) -> bool {
        // Destructured so a new field must be classified here.
        let K8sTarget {
            name,
            display_name: _,
            kubeconfig: _,
            context: _,
            namespaces: _,
            // Read per poll from the target, over the same connection.
            prometheus: _,
            auto_discover: _,
        } = self;
        *name == other.name && self.same_cluster(other)
    }

    /// Whether `other` points at the same kubeconfig context, whatever
    /// either entry is named. Paths are compared with `~` expanded; a
    /// missing kubeconfig only matches another missing one, since what it
    /// falls back to depends on `$KUBECONFIG`.
    pub(crate) fn same_cluster(&self, other: &K8sTarget) -> bool {
        let path = |t: &K8sTarget| t.kubeconfig.as_deref().map(expand_tilde);
        self.context == other.context && path(self) == path(other)
    }

    /// The watched namespace named `name`.
    #[must_use]
    pub(crate) fn namespace(&self, name: &str) -> Option<&WatchedNamespace> {
        self.namespaces.iter().find(|ns| ns.name == name)
    }

    /// Watch `namespace`, or, when it is already watched, add its hidden
    /// workloads to the ones there.
    fn watch(&mut self, namespace: WatchedNamespace) {
        match self
            .namespaces
            .iter_mut()
            .find(|ns| ns.name == namespace.name)
        {
            Some(existing) => existing.hidden.extend(namespace.hidden),
            None => self.namespaces.push(namespace),
        }
    }

    /// # Errors
    ///
    /// [`ConfigError::Invalid`] without a namespace, or with one that is
    /// blank, contains `/`, or is listed twice.
    pub(crate) fn validate_namespaces(&self) -> Result<(), ConfigError> {
        if self.auto_discover != Some(true) && self.namespaces.is_empty() {
            return Err(invalid(format!(
                "cluster '{}' must watch at least one namespace",
                self.name
            )));
        }
        let mut seen = BTreeSet::new();
        for namespace in &self.namespaces {
            let name = namespace.name.as_str();
            // Pod keys in the UI are `cluster/namespace/pod`.
            if name.trim().is_empty() || name.contains('/') {
                return Err(invalid(format!(
                    "namespace '{name}' must not be empty or contain '/'"
                )));
            }
            if !seen.insert(name) {
                return Err(invalid(format!(
                    "namespace '{name}' is watched twice in '{}'",
                    self.name
                )));
            }
        }
        Ok(())
    }
}

/// One watched namespace and the workloads hidden in it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct WatchedNamespace {
    pub(crate) name: String,
    /// Workloads whose pods are not shown, counted in the tray, or raised
    /// as threshold notifications (Grafana alerts are not filtered).
    /// Omitted from the file when empty.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) hidden: BTreeSet<WorkloadRef>,
}

/// A [`K8sTarget`] as stored on disk. Files written before clusters held
/// several namespaces have one `namespace` with its `hidden` workloads
/// instead of `namespaces`; [`AppConfig::merge_clusters`] then joins the
/// entries that share a context.
#[derive(Deserialize)]
struct K8sTargetFile {
    name: ServerName,
    #[serde(default)]
    display_name: Option<String>,
    kubeconfig: Option<PathBuf>,
    context: String,
    #[serde(default)]
    namespaces: Vec<WatchedNamespace>,
    namespace: Option<String>,
    #[serde(default)]
    hidden: BTreeSet<WorkloadRef>,
    /// Parsed in `From<K8sTargetFile>`, where a bad value is dropped
    /// rather than failing the file.
    #[serde(default)]
    prometheus: Option<String>,
    #[serde(default)]
    auto_discover: Option<bool>,
}

impl From<K8sTargetFile> for K8sTarget {
    fn from(file: K8sTargetFile) -> Self {
        // A hand-edited typo in this optional field must not cost the whole
        // config: a file that fails to parse is set aside for defaults.
        let prometheus = file.prometheus.and_then(|text| {
            text.parse()
                .inspect_err(|e| {
                    tracing::warn!("ignoring the Prometheus service of {}: {e}", file.name);
                })
                .ok()
        });
        let display_name = clean_display_name(file.display_name)
            .filter(|label| label.as_str() != file.name.as_str());
        let mut target = Self {
            name: file.name,
            display_name,
            kubeconfig: file.kubeconfig,
            context: file.context,
            namespaces: Vec::new(),
            prometheus,
            auto_discover: file.auto_discover,
        };
        let legacy = file.namespace.map(|name| WatchedNamespace {
            name,
            hidden: file.hidden,
        });
        for namespace in file.namespaces.into_iter().chain(legacy) {
            target.watch(namespace);
        }
        target
    }
}

/// The workload a pod belongs to, which pods are hidden by: pod names
/// change on every restart and rollout, the workload's do not. A cron
/// job makes a new Job per run, so its pods resolve to the cron job when
/// the Job can be read, and to that one run's Job when it cannot.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) struct WorkloadRef {
    /// The Kubernetes kind (`Deployment`, `StatefulSet`, `Job`, a custom
    /// resource), or `Pod` for a pod without a controller.
    pub(crate) kind: String,
    /// Name of the owning object, or of the pod itself when `kind` is `Pod`.
    pub(crate) name: String,
}

/// Maximum characters allowed for a user-facing `display_name`.
pub(crate) const MAX_DISPLAY_NAME_CHARS: usize = 64;

/// Trim whitespace, drop ASCII/Unicode control characters, and cap length.
pub(crate) fn clean_display_name(raw: Option<String>) -> Option<String> {
    raw.map(|s| {
        s.chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .chars()
            .take(MAX_DISPLAY_NAME_CHARS)
            .collect::<String>()
    })
    .filter(|s| !s.is_empty())
}

/// An SSH host reached with key or `ssh-agent` authentication.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "SshTargetFile")]
pub(crate) struct SshTarget {
    pub(crate) name: ServerName,
    /// Optional user-facing label shown in the UI and notifications.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) display_name: Option<String>,
    pub(crate) host: String,
    #[serde(default = "default_ssh_port")]
    pub(crate) port: u16,
    pub(crate) user: String,
    /// Private key file. May start with `~/`. When omitted or blank,
    /// authentication uses `ssh-agent` (`$SSH_AUTH_SOCK`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) key_path: Option<PathBuf>,
}

#[derive(Deserialize)]
struct SshTargetFile {
    name: ServerName,
    #[serde(default)]
    display_name: Option<String>,
    host: String,
    #[serde(default = "default_ssh_port")]
    port: u16,
    user: String,
    #[serde(default, deserialize_with = "deserialize_optional_path")]
    key_path: Option<PathBuf>,
}

impl From<SshTargetFile> for SshTarget {
    fn from(file: SshTargetFile) -> Self {
        let display_name = clean_display_name(file.display_name)
            .filter(|label| label.as_str() != file.name.as_str());
        Self {
            name: file.name,
            display_name,
            host: file.host,
            port: file.port,
            user: file.user,
            key_path: file.key_path,
        }
    }
}

impl SshTarget {
    /// Whether `other` connects to the same host/user/key, ignoring visual
    /// metadata like `display_name`.
    #[must_use]
    pub(crate) fn same_connection(&self, other: &SshTarget) -> bool {
        let SshTarget {
            name,
            display_name: _,
            host,
            port,
            user,
            key_path,
        } = self;
        *name == other.name
            && *host == other.host
            && *port == other.port
            && *user == other.user
            && *key_path == other.key_path
    }
}

fn deserialize_trimmed_option<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}
fn deserialize_optional_path<'de, D>(deserializer: D) -> Result<Option<PathBuf>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from))
}

fn default_ssh_port() -> u16 {
    22
}

impl ServerConfig {
    #[must_use]
    pub(crate) fn name(&self) -> &ServerName {
        match self {
            ServerConfig::K8s(target) => &target.name,
            ServerConfig::Ssh(target) => &target.name,
        }
    }

    /// User-facing label: `display_name` when set, otherwise `name`.
    #[must_use]
    pub(crate) fn display_name(&self) -> &str {
        let custom = match self {
            ServerConfig::K8s(target) => target.display_name.as_deref(),
            ServerConfig::Ssh(target) => target.display_name.as_deref(),
        };
        custom
            .filter(|s| !s.is_empty())
            .unwrap_or(self.name().as_str())
    }

    pub(crate) fn set_display_name(&mut self, display_name: Option<String>) {
        let cleaned =
            clean_display_name(display_name).filter(|label| label.as_str() != self.name().as_str());
        match self {
            ServerConfig::K8s(target) => target.display_name = cleaned,
            ServerConfig::Ssh(target) => target.display_name = cleaned,
        }
    }

    /// Whether `other` connects to the same place; see
    /// [`K8sTarget::same_connection`] and [`SshTarget::same_connection`].
    #[must_use]
    pub(crate) fn same_connection(&self, other: &ServerConfig) -> bool {
        match (self, other) {
            (ServerConfig::K8s(a), ServerConfig::K8s(b)) => a.same_connection(b),
            (ServerConfig::Ssh(a), ServerConfig::Ssh(b)) => a.same_connection(b),
            (ServerConfig::K8s(_), ServerConfig::Ssh(_))
            | (ServerConfig::Ssh(_), ServerConfig::K8s(_)) => false,
        }
    }
}

/// Failure categories for config persistence and validation. I/O and
/// serde variants keep their cause in the source chain so the command
/// boundary can render the whole chain.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ConfigError {
    #[error("could not determine the user config directory")]
    NoConfigDir,
    #[error("failed to read config file {}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to create config directory {}", path.display())]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to write config file {}", path.display())]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse config file {}", path.display())]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to serialize config")]
    Serialize(#[source] serde_json::Error),
    #[error("failed to rename config file into place: {}", path.display())]
    Rename {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("config save task failed")]
    SaveTask(#[source] tokio::task::JoinError),
    #[error("invalid config: {reason}")]
    Invalid { reason: String },
    #[error("server '{0}' already exists")]
    DuplicateServer(ServerName),
    #[error("cluster '{cluster}' already watches {namespaces}")]
    AlreadyWatched {
        cluster: ServerName,
        namespaces: String,
    },
}

/// The settings-form fields, saved without touching the server list so
/// a settings save can never overwrite a server added in the meantime.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Settings {
    pub(crate) foreground_poll_secs: u64,
    pub(crate) background_poll_secs: u64,
    #[serde(default = "default_warn_threshold")]
    pub(crate) warn_threshold: u8,
    #[serde(default = "default_crit_threshold")]
    pub(crate) crit_threshold: u8,
    #[serde(default)]
    pub(crate) terminal: TerminalApp,
    #[serde(default, deserialize_with = "deserialize_trimmed_option")]
    pub(crate) global_shortcut: Option<String>,
    pub(crate) notifications_enabled: bool,
    #[serde(default = "default_auto_check_updates")]
    pub(crate) auto_check_updates: bool,
    pub(crate) grafana: Option<GrafanaConfig>,
}

impl Settings {
    pub(crate) fn apply_to(self, config: &mut AppConfig) {
        config.foreground_poll_secs = self.foreground_poll_secs;
        config.background_poll_secs = self.background_poll_secs;
        config.warn_threshold = self.warn_threshold;
        config.crit_threshold = self.crit_threshold;
        config.terminal = self.terminal;
        config.global_shortcut = self.global_shortcut;
        config.notifications_enabled = self.notifications_enabled;
        config.auto_check_updates = self.auto_check_updates;
        config.grafana = self.grafana;
    }
}

/// The live config and the file it is persisted to, shared by the IPC
/// commands and the poller.
///
/// An async mutex, held across the save, serializes writers: two
/// concurrent edits cannot both start from the same snapshot and have
/// the second silently drop the first.
pub(crate) struct ConfigStore {
    path: PathBuf,
    current: tokio::sync::Mutex<AppConfig>,
}

impl ConfigStore {
    #[must_use]
    pub(crate) fn new(path: PathBuf, config: AppConfig) -> Self {
        Self {
            path,
            current: tokio::sync::Mutex::new(config),
        }
    }

    pub(crate) async fn snapshot(&self) -> AppConfig {
        self.current.lock().await.clone()
    }

    /// Apply `edit` to a copy of the config, validate it, persist it, and
    /// only then make it current. Returns the new config.
    ///
    /// # Errors
    ///
    /// Whatever `edit` returns, or a [`ConfigError`] from validation or
    /// the save; on error the current config is unchanged.
    pub(crate) async fn update<E>(
        &self,
        edit: impl FnOnce(&mut AppConfig) -> Result<(), E>,
    ) -> Result<AppConfig, E>
    where
        E: From<ConfigError>,
    {
        let mut current = self.current.lock().await;
        let mut next = current.clone();
        edit(&mut next)?;
        next.validate_change_from(&current)?;

        let path = self.path.clone();
        let to_save = next.clone();
        tokio::task::spawn_blocking(move || save_config_to(&path, &to_save))
            .await
            .map_err(ConfigError::SaveTask)??;

        current.clone_from(&next);
        Ok(next)
    }
}

/// Expand a leading `~/` (or a lone `~`) to the user's home directory.
/// Other paths are returned unchanged.
#[must_use]
pub(crate) fn expand_tilde(path: &Path) -> PathBuf {
    let Ok(rest) = path.strip_prefix("~") else {
        return path.to_path_buf();
    };
    match dirs::home_dir() {
        Some(home) => home.join(rest),
        None => path.to_path_buf(),
    }
}

/// Directory a file picker opens in: the folder of the path already in the
/// form when that folder exists, else `fallback` (e.g. `~/.kube`) when it
/// exists, else `None` for the OS default.
#[must_use]
pub(crate) fn picker_start_dir(current: Option<&str>, fallback: Option<&Path>) -> Option<PathBuf> {
    let from_current = current
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| expand_tilde(Path::new(p)))
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .filter(|dir| dir.is_dir());
    if from_current.is_some() {
        return from_current;
    }

    fallback.filter(|dir| dir.is_dir()).map(Path::to_path_buf)
}

/// Returns the config file path: `<config dir>/observer-ward/config.json`,
/// i.e. `~/Library/Application Support/...` on macOS and
/// `~/.config/...` on Linux (`dirs::config_dir`).
///
/// # Errors
///
/// [`ConfigError::NoConfigDir`] if the platform config dir is unknown.
pub(crate) fn config_path() -> Result<PathBuf, ConfigError> {
    let config_dir = dirs::config_dir().ok_or(ConfigError::NoConfigDir)?;
    Ok(config_dir.join("observer-ward").join("config.json"))
}

/// Load the config at `path`, or the default when no file exists yet.
///
/// # Errors
///
/// Returns [`ConfigError`] if the file cannot be read or its contents
/// are not valid config JSON.
pub(crate) fn load_config_from(path: &Path) -> Result<AppConfig, ConfigError> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(AppConfig::default()),
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let mut config: AppConfig =
        serde_json::from_str(&contents).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
    // The merged shape reaches the file with the next save.
    config.merge_clusters();
    Ok(config)
}

/// Load the config, falling back to the default on any failure. A file
/// that exists but cannot be read or parsed is first copied aside to
/// `config.json.invalid`, so the next save cannot silently replace the
/// user's servers with the empty default.
#[must_use]
pub(crate) fn load_config_or_default(path: &Path) -> AppConfig {
    match load_config_from(path) {
        Ok(config) => config,
        Err(e) => {
            tracing::error!(
                "failed to load config, using defaults: {}",
                crate::error::error_chain(&e)
            );
            // NotFound already returned the default above, so any error means a
            // file exists that the next save would replace.
            preserve_invalid(path);
            AppConfig::default()
        }
    }
}

fn preserve_invalid(path: &Path) {
    let backup = path.with_extension("json.invalid");
    match std::fs::copy(path, &backup) {
        Ok(_) => tracing::warn!("kept the unreadable config as {}", backup.display()),
        Err(e) => tracing::error!(
            "could not back up unreadable config to {}: {e}",
            backup.display()
        ),
    }
}

/// Persist `config` to `path` atomically (write a temp file, then rename).
///
/// Blocking file IO: async callers should use `spawn_blocking`.
///
/// # Errors
///
/// Returns [`ConfigError`] if the directory cannot be created, the config
/// cannot be serialized, or the temp file cannot be written or renamed.
pub(crate) fn save_config_to(path: &Path, config: &AppConfig) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| ConfigError::CreateDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let json = serde_json::to_string_pretty(config).map_err(ConfigError::Serialize)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json).map_err(|source| ConfigError::Write {
        path: tmp.clone(),
        source,
    })?;
    std::fs::rename(&tmp, path).map_err(|source| ConfigError::Rename {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::panic,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use super::*;
    use std::fs;

    /// Validate `config` as a brand-new file: every server and both
    /// intervals count as changed.
    fn validate_fresh(config: &AppConfig) -> Result<(), ConfigError> {
        config.validate_change_from(&AppConfig {
            foreground_poll_secs: 0,
            background_poll_secs: 0,
            servers: Vec::new(),
            ..AppConfig::default()
        })
    }

    fn ssh(name: &str) -> ServerConfig {
        ServerConfig::Ssh(SshTarget {
            name: name.into(),
            display_name: None,
            host: "10.0.0.5".to_string(),
            port: 22,
            user: "deploy".to_string(),
            key_path: Some(PathBuf::from("/home/user/.ssh/id_ed25519")),
        })
    }

    fn k8s(name: &str) -> ServerConfig {
        ServerConfig::K8s(K8sTarget {
            prometheus: None,
            auto_discover: None,
            name: name.into(),
            display_name: None,
            kubeconfig: None,
            context: "ctx".to_string(),
            namespaces: vec![watched("default")],
        })
    }

    fn watched(name: &str) -> WatchedNamespace {
        WatchedNamespace {
            name: name.to_string(),
            hidden: BTreeSet::new(),
        }
    }

    fn target(server: &mut ServerConfig) -> &mut K8sTarget {
        match server {
            ServerConfig::K8s(target) => target,
            ServerConfig::Ssh(_) => panic!("k8s fixture"),
        }
    }

    fn deployment(name: &str) -> WorkloadRef {
        WorkloadRef {
            kind: "Deployment".to_string(),
            name: name.to_string(),
        }
    }

    #[test]
    fn hidden_workloads_round_trip_and_are_omitted_when_empty() {
        let json = serde_json::to_value(k8s("prod")).expect("serialize");
        assert!(json["namespaces"][0].get("hidden").is_none(), "{json}");

        let mut server = k8s("prod");
        target(&mut server).namespaces[0]
            .hidden
            .insert(deployment("api"));
        let json = serde_json::to_value(&server).expect("serialize");
        assert_eq!(
            json["namespaces"][0]["hidden"],
            serde_json::json!([{ "kind": "Deployment", "name": "api" }])
        );
        let back: ServerConfig = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, server);
    }

    #[test]
    fn namespace_edits_keep_the_connection() {
        let mut before = k8s("prod");
        let before = target(&mut before).clone();
        let mut edited = before.clone();
        edited.namespaces[0].hidden.insert(deployment("api"));
        edited.namespaces.push(watched("s3"));
        let mut moved = before.clone();
        moved.context = "other".to_string();

        assert!(before.same_connection(&edited));
        assert!(!before.same_connection(&moved));
        assert!(!k8s("prod").same_connection(&ssh("prod")));
    }

    #[test]
    fn editing_a_legacy_server_in_place_is_not_revalidated() {
        let previous = AppConfig {
            servers: vec![k8s("prod/eu")],
            ..AppConfig::default()
        };
        let mut next = previous.clone();
        target(&mut next.servers[0]).namespaces[0]
            .hidden
            .insert(deployment("api"));

        next.validate_change_from(&previous)
            .expect("hiding a workload on a legacy entry is allowed");
    }

    #[test]
    fn legacy_entries_of_one_context_merge_into_the_first() {
        let json = r#"{ "servers": [
            { "type": "k8s", "name": "hippius", "kubeconfig": null, "context": "hp",
              "namespace": "hippius",
              "hidden": [{ "kind": "Deployment", "name": "api" }] },
            { "type": "ssh", "name": "bastion", "host": "h", "user": "u", "key_path": "/k" },
            { "type": "k8s", "name": "S3", "kubeconfig": null, "context": "hp",
              "namespace": "s3", "prometheus": "monitoring/prometheus-server:80" },
            { "type": "k8s", "name": "other", "kubeconfig": null, "context": "elsewhere",
              "namespace": "s3" }
        ] }"#;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        fs::write(&path, json).expect("write");

        let config = load_config_from(&path).expect("load");

        let names: Vec<&str> = config.servers.iter().map(|s| s.name().as_str()).collect();
        assert_eq!(names, ["hippius", "bastion", "other"]);
        let Some(ServerConfig::K8s(hippius)) = config.server("hippius") else {
            panic!("merged cluster");
        };
        let namespaces: Vec<&str> = hippius.namespaces.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(namespaces, ["hippius", "s3"]);
        assert!(hippius.namespaces[0].hidden.contains(&deployment("api")));
        assert!(hippius.namespaces[1].hidden.is_empty());
        assert_eq!(
            hippius
                .prometheus
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
            Some("monitoring/prometheus-server:80"),
            "the first entry had none, so the merged one keeps the other's"
        );
    }

    #[test]
    fn prometheus_service_parses_round_trips_and_rejects_bad_input() {
        let service: PrometheusService = " monitoring/prometheus-server:9090 "
            .parse()
            .expect("valid");
        assert_eq!(
            (
                service.namespace.as_str(),
                service.service.as_str(),
                service.port.as_str()
            ),
            ("monitoring", "prometheus-server", "9090")
        );
        let named: PrometheusService = "monitoring/prometheus-k8s:web".parse().expect("named port");
        assert_eq!(named.port, "web");

        let mut server = k8s("prod");
        target(&mut server).prometheus = Some(service);
        let json = serde_json::to_value(&server).expect("serialize");
        assert_eq!(json["prometheus"], "monitoring/prometheus-server:9090");
        let back: ServerConfig = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, server);
        let unset = serde_json::to_value(k8s("prod")).expect("serialize");
        assert!(
            unset.get("prometheus").is_none(),
            "omitted when unset: {unset}"
        );

        for bad in [
            "",
            "prometheus-server:80",
            "monitoring/prometheus-server",
            "monitoring/prometheus-server:0",
            "monitoring/prometheus-server:65536",
            "monitoring/prometheus-server:HTTP",
            "monitoring/prometheus-server:a-port-name-too-long",
            "Monitoring/prometheus-server:80",
            "monitoring/prom/server:80",
            "monitoring/:80",
        ] {
            assert!(
                bad.parse::<PrometheusService>().is_err(),
                "{bad:?} accepted"
            );
        }
        // A typo in the file drops the field, not the config.
        let in_file = r#"{"type":"k8s","name":"p","kubeconfig":null,"context":"c",
            "namespaces":[{"name":"default"}],"prometheus":"nope"}"#;
        let mut server: ServerConfig = serde_json::from_str(in_file).expect("server kept");
        assert_eq!(target(&mut server).prometheus, None);
    }

    #[test]
    fn merging_a_namespace_watched_twice_keeps_both_hidden_sets() {
        let mut first = k8s("a");
        target(&mut first).namespaces[0]
            .hidden
            .insert(deployment("api"));
        let mut second = k8s("b");
        target(&mut second).namespaces[0]
            .hidden
            .insert(deployment("web"));
        let mut config = AppConfig {
            servers: vec![first, second],
            ..AppConfig::default()
        };

        config.merge_clusters();

        assert_eq!(config.servers.len(), 1);
        let merged = target(&mut config.servers[0]);
        assert_eq!(merged.namespaces.len(), 1);
        assert_eq!(
            merged.namespaces[0].hidden,
            BTreeSet::from([deployment("api"), deployment("web")])
        );
    }

    #[test]
    fn adding_a_known_context_watches_its_namespace_on_that_cluster() {
        let mut s3 = k8s("S3");
        target(&mut s3).namespaces = vec![watched("s3")];
        let mut staging = k8s("staging");
        target(&mut staging).context = "stage".to_string();
        let mut config = AppConfig {
            servers: vec![k8s("hippius"), ssh("bastion")],
            ..AppConfig::default()
        };

        config.add_server(s3.clone()).expect("new namespace");
        config.add_server(staging).expect("new context");

        let names: Vec<&str> = config.servers.iter().map(|s| s.name().as_str()).collect();
        assert_eq!(names, ["hippius", "bastion", "staging"]);
        let hippius = target(&mut config.servers[0]);
        let namespaces: Vec<&str> = hippius.namespaces.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(namespaces, ["default", "s3"]);

        let before = config.servers.clone();
        assert!(matches!(
            config.add_server(s3),
            Err(ConfigError::AlreadyWatched { cluster, .. }) if cluster.as_str() == "hippius"
        ));
        assert_eq!(config.servers, before, "a refused add changes nothing");

        let mut empty = k8s("empty");
        target(&mut empty).namespaces.clear();
        assert!(matches!(
            config.add_server(empty),
            Err(ConfigError::Invalid { .. })
        ));
        assert_eq!(config.servers, before);
    }

    #[test]
    fn kubeconfig_paths_match_with_tilde_expanded() {
        let home = dirs::home_dir().expect("home dir");
        let mut short = k8s("a");
        target(&mut short).kubeconfig = Some(PathBuf::from("~/.kube/prod"));
        let mut long = k8s("b");
        target(&mut long).kubeconfig = Some(home.join(".kube/prod"));
        target(&mut long).namespaces = vec![watched("s3")];
        let mut config = AppConfig {
            servers: vec![short, long, k8s("default-kubeconfig")],
            ..AppConfig::default()
        };

        config.merge_clusters();

        let names: Vec<&str> = config.servers.iter().map(|s| s.name().as_str()).collect();
        assert_eq!(names, ["a", "default-kubeconfig"]);
    }

    #[test]
    fn legacy_namespace_already_in_the_list_is_not_watched_twice() {
        let json = r#"{ "type": "k8s", "name": "prod", "kubeconfig": null, "context": "c",
            "namespaces": [{ "name": "s3" }],
            "namespace": "s3", "hidden": [{ "kind": "Deployment", "name": "api" }] }"#;

        let mut server: ServerConfig = serde_json::from_str(json).expect("deserialize");

        let prod = target(&mut server);
        assert_eq!(prod.namespaces.len(), 1);
        assert!(prod.namespaces[0].hidden.contains(&deployment("api")));
    }

    #[test]
    fn validate_rejects_bad_namespace_lists() {
        let mut config = AppConfig {
            servers: vec![k8s("prod")],
            ..AppConfig::default()
        };
        validate_fresh(&config).expect("valid");

        for namespaces in [
            vec![],
            vec![watched("")],
            vec![watched("a/b")],
            vec![watched("s3"), watched("s3")],
        ] {
            target(&mut config.servers[0]).namespaces = namespaces.clone();
            assert!(
                matches!(validate_fresh(&config), Err(ConfigError::Invalid { .. })),
                "{namespaces:?}"
            );
        }
    }

    #[test]
    fn picker_starts_in_folder_of_current_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let current = dir.path().join("does-not-need-to-exist.yaml");

        let start = picker_start_dir(Some(&current.display().to_string()), None);

        assert_eq!(start.as_deref(), Some(dir.path()));
    }

    #[test]
    fn picker_falls_back_only_to_an_existing_dir() {
        let home = tempfile::tempdir().expect("tempdir");
        let fallback = home.path().join(".ssh");

        assert_eq!(picker_start_dir(Some("  "), Some(&fallback)), None);

        fs::create_dir(&fallback).expect("create fallback dir");
        let missing_parent = home.path().join("gone").join("id_ed25519");

        let start = picker_start_dir(Some(&missing_parent.display().to_string()), Some(&fallback));

        assert_eq!(start, Some(fallback));
    }

    #[test]
    fn expand_tilde_leaves_absolute_and_relative_paths() {
        for path in ["/etc/ssh/id", "keys/id_ed25519", "", "~foo/.ssh/id"] {
            assert_eq!(expand_tilde(Path::new(path)), PathBuf::from(path));
        }
    }

    #[test]
    fn expand_tilde_prefixes_home() {
        let home = dirs::home_dir().expect("home dir");
        assert_eq!(
            expand_tilde(Path::new("~/.ssh/id_ed25519")),
            home.join(".ssh/id_ed25519")
        );
        assert_eq!(expand_tilde(Path::new("~")), home);
        assert_eq!(expand_tilde(Path::new("~/")), home);
    }

    #[test]
    fn server_json_shape_is_stable() {
        let json = serde_json::to_value(ssh("web-box")).expect("serialize");
        assert_eq!(json["type"], "ssh");
        assert_eq!(json["name"], "web-box");
        assert_eq!(json["host"], "10.0.0.5");
        assert_eq!(json["port"], 22);
        assert_eq!(json["user"], "deploy");
        assert_eq!(json["key_path"], "/home/user/.ssh/id_ed25519");

        let json = serde_json::to_value(k8s("prod")).expect("serialize");
        assert_eq!(json["type"], "k8s");
        assert_eq!(json["name"], "prod");
        assert!(json["kubeconfig"].is_null());
        assert_eq!(json["context"], "ctx");
        assert_eq!(
            json["namespaces"],
            serde_json::json!([{ "name": "default" }])
        );
        assert!(json.get("namespace").is_none());
    }

    #[test]
    fn deserialize_legacy_single_namespace_k8s_server() {
        let json = r#"{
            "type": "k8s",
            "name": "staging",
            "kubeconfig": "~/.kube/staging",
            "context": "staging-ctx",
            "namespace": "kube-system"
        }"#;
        let server: ServerConfig = serde_json::from_str(json).expect("deserialize");

        let ServerConfig::K8s(target) = server else {
            panic!("expected a k8s server, got {server:?}");
        };
        assert_eq!(target.name.as_str(), "staging");
        assert_eq!(target.kubeconfig, Some(PathBuf::from("~/.kube/staging")));
        assert_eq!(target.context, "staging-ctx");
        assert_eq!(target.namespaces, [watched("kube-system")]);
    }

    #[test]
    fn deserialize_ssh_server_default_port() {
        let json = r#"{
            "type": "ssh",
            "name": "bastion",
            "host": "bastion.example.com",
            "user": "admin",
            "key_path": "/root/.ssh/id_rsa"
        }"#;
        let server: ServerConfig = serde_json::from_str(json).expect("deserialize");

        let ServerConfig::Ssh(target) = server else {
            panic!("expected an ssh server, got {server:?}");
        };
        assert_eq!(target.port, 22);
    }

    #[test]
    fn unknown_server_type_returns_error() {
        let json = r#"{ "type": "docker", "name": "container-host" }"#;
        assert!(serde_json::from_str::<ServerConfig>(json).is_err());
    }

    #[test]
    fn empty_json_uses_defaults() {
        let config: AppConfig = serde_json::from_str("{}").expect("deserialize");

        assert_eq!(config.foreground_poll_secs, 10);
        assert_eq!(config.background_poll_secs, 300);
        assert_eq!(config.servers, []);
        assert!(config.grafana.is_none());
        validate_fresh(&config).expect("defaults are valid");
    }

    #[test]
    fn grafana_config_defaults_verify_tls_on() {
        let json =
            r#"{ "grafana": { "name": "home", "url": "https://g.internal", "enabled": true } }"#;
        let config: AppConfig = serde_json::from_str(json).expect("deserialize");

        let grafana = config.grafana.expect("grafana present");
        assert_eq!(grafana.name, "home");
        assert!(grafana.enabled);
        assert!(grafana.verify_tls);
    }

    #[test]
    fn validate_rejects_bad_names_and_duplicates() {
        let mut config = AppConfig {
            servers: vec![ssh("a"), k8s("b")],
            ..AppConfig::default()
        };
        validate_fresh(&config).expect("valid");

        config.servers.push(ssh("a"));
        assert!(matches!(
            validate_fresh(&config),
            Err(ConfigError::DuplicateServer(name)) if name.as_str() == "a"
        ));

        for bad in ["", "   ", "prod/eu"] {
            config.servers = vec![k8s(bad)];
            assert!(
                matches!(validate_fresh(&config), Err(ConfigError::Invalid { .. })),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn validate_rejects_out_of_range_intervals_and_accessors_clamp() {
        let config = AppConfig {
            foreground_poll_secs: 1,
            background_poll_secs: 100_000,
            ..AppConfig::default()
        };

        assert!(matches!(
            validate_fresh(&config),
            Err(ConfigError::Invalid { .. })
        ));
        assert_eq!(config.foreground_interval(), Duration::from_secs(5));
        assert_eq!(config.background_interval(), Duration::from_secs(600));
    }

    #[test]
    fn server_lookup_by_name() {
        let config = AppConfig {
            servers: vec![ssh("a"), k8s("b")],
            ..AppConfig::default()
        };

        assert!(matches!(config.server("b"), Some(ServerConfig::K8s(_))));
        assert!(config.server("c").is_none());
    }

    #[test]
    fn save_then_load_round_trips_through_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("config.json");
        let config = AppConfig {
            foreground_poll_secs: 15,
            background_poll_secs: 60,
            servers: vec![ssh("local"), k8s("cluster")],
            ..AppConfig::default()
        };

        save_config_to(&path, &config).expect("save");
        let loaded = load_config_from(&path).expect("load");

        assert_eq!(loaded.foreground_poll_secs, 15);
        assert_eq!(loaded.background_poll_secs, 60);
        assert_eq!(loaded.servers, config.servers);
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn load_missing_file_returns_default() {
        let dir = tempfile::tempdir().expect("tempdir");

        let config = load_config_from(&dir.path().join("config.json")).expect("load");

        assert_eq!(config.servers, []);
    }

    #[tokio::test]
    async fn store_update_persists_before_publishing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        let store = ConfigStore::new(path.clone(), AppConfig::default());

        let next = store
            .update(|c| {
                c.servers.push(ssh("a"));
                Ok::<_, ConfigError>(())
            })
            .await
            .expect("update");

        assert_eq!(next.servers.len(), 1);
        assert_eq!(store.snapshot().await.servers, next.servers);
        assert_eq!(load_config_from(&path).expect("load").servers, next.servers);
    }

    #[tokio::test]
    async fn store_update_rejected_by_validation_changes_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        let store = ConfigStore::new(path.clone(), AppConfig::default());

        let result = store
            .update(|c| {
                c.servers.push(k8s("prod/eu"));
                Ok::<_, ConfigError>(())
            })
            .await;

        assert!(matches!(result, Err(ConfigError::Invalid { .. })));
        assert_eq!(store.snapshot().await.servers, []);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn failed_save_leaves_the_current_config_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocker = dir.path().join("not-a-dir");
        fs::write(&blocker, "file where the config dir should be").expect("write");
        let store = ConfigStore::new(blocker.join("config.json"), AppConfig::default());

        let result = store
            .update(|c| {
                c.servers.push(ssh("a"));
                Ok::<_, ConfigError>(())
            })
            .await;

        assert!(matches!(result, Err(ConfigError::CreateDir { .. })));
        assert_eq!(store.snapshot().await.servers, []);
    }

    #[tokio::test]
    async fn concurrent_updates_do_not_lose_each_other() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        let store = std::sync::Arc::new(ConfigStore::new(path.clone(), AppConfig::default()));

        let edits = (0..8).map(|i| {
            let store = std::sync::Arc::clone(&store);
            tokio::spawn(async move {
                store
                    .update(|c| {
                        c.servers.push(ssh(&format!("s{i}")));
                        Ok::<_, ConfigError>(())
                    })
                    .await
            })
        });
        for edit in edits.collect::<Vec<_>>() {
            edit.await.expect("join").expect("update");
        }

        assert_eq!(store.snapshot().await.servers.len(), 8);
        assert_eq!(load_config_from(&path).expect("load").servers.len(), 8);
    }

    #[tokio::test]
    async fn legacy_entries_do_not_block_unrelated_edits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let legacy = AppConfig {
            foreground_poll_secs: 1,
            servers: vec![k8s("prod/eu"), ssh("other")],
            ..AppConfig::default()
        };
        let store = ConfigStore::new(dir.path().join("config.json"), legacy);

        let next = store
            .update(|c| {
                c.servers.retain(|s| s.name().as_str() != "other");
                c.servers.push(ssh("new"));
                Ok::<_, ConfigError>(())
            })
            .await
            .expect("unrelated edit succeeds despite legacy entries");

        assert_eq!(next.servers.len(), 2);

        let rejected = store
            .update(|c| {
                c.servers.push(ssh("new"));
                Ok::<_, ConfigError>(())
            })
            .await;
        assert!(matches!(rejected, Err(ConfigError::DuplicateServer(_))));

        let rejected = store
            .update(|c| {
                c.background_poll_secs = 5;
                Ok::<_, ConfigError>(())
            })
            .await;
        assert!(matches!(rejected, Err(ConfigError::Invalid { .. })));
    }

    #[test]
    fn unreadable_config_is_preserved_too() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        fs::write(&path, [0xff, 0xfe, b'{']).expect("write");

        assert!(matches!(
            load_config_from(&path),
            Err(ConfigError::Read { .. })
        ));
        let _ = load_config_or_default(&path);

        let backup = fs::read(path.with_extension("json.invalid")).expect("backup");
        assert_eq!(backup, [0xff, 0xfe, b'{']);
    }

    #[test]
    fn settings_leave_servers_alone() {
        let mut config = AppConfig {
            servers: vec![ssh("a")],
            ..AppConfig::default()
        };
        let settings = Settings {
            foreground_poll_secs: 20,
            background_poll_secs: 120,
            warn_threshold: 70,
            crit_threshold: 90,
            terminal: TerminalApp::ITerm2,
            global_shortcut: Some("CmdOrCtrl+Shift+O".to_string()),
            notifications_enabled: true,
            auto_check_updates: false,
            grafana: None,
        };

        settings.apply_to(&mut config);

        assert_eq!(config.foreground_poll_secs, 20);
        assert_eq!(config.warn_threshold, 70);
        assert_eq!(config.crit_threshold, 90);
        assert_eq!(config.terminal, TerminalApp::ITerm2);
        assert!(config.notifications_enabled);
        assert!(!config.auto_check_updates);
        assert_eq!(config.servers.len(), 1);
    }

    #[test]
    fn legacy_config_without_auto_check_updates_defaults_to_enabled() {
        let parsed: AppConfig =
            serde_json::from_str(r#"{"foreground_poll_secs": 15, "servers": []}"#)
                .expect("parse legacy config");
        assert!(parsed.auto_check_updates);
    }

    #[test]
    fn thresholds_validate_and_clamp_safely() {
        let base = AppConfig::default();
        let mut inverted = base.clone();
        inverted.warn_threshold = 85;
        inverted.crit_threshold = 85;
        assert!(inverted.validate_change_from(&base).is_err());

        let mut ok = base.clone();
        ok.warn_threshold = 70;
        ok.crit_threshold = 90;
        ok.validate_change_from(&base).expect("valid thresholds");
        let t = ok.thresholds();
        assert!((t.warn - 70.0).abs() < f64::EPSILON);
        assert!((t.crit - 90.0).abs() < f64::EPSILON);
    }

    #[test]
    fn display_name_falls_back_to_name_and_keeps_connection() {
        let mut server = ssh("bastion");
        assert_eq!(server.display_name(), "bastion");
        let original = server.clone();
        server.set_display_name(Some("  Prod Bastion  ".to_string()));
        assert_eq!(server.display_name(), "Prod Bastion");
        assert!(server.same_connection(&original));

        // Setting display_name equal to name clears it.
        server.set_display_name(Some("bastion".to_string()));
        assert_eq!(server.display_name(), "bastion");

        // Control chars are stripped, length is capped, and deserialization normalizes == name.
        server.set_display_name(Some(format!("Prod\n\r{}", "x".repeat(100))));
        assert!(!server.display_name().contains('\n'));
        assert_eq!(
            server.display_name().chars().count(),
            MAX_DISPLAY_NAME_CHARS
        );

        let same_name: ServerConfig = serde_json::from_str(
            r#"{"type":"ssh","name":"box","display_name":"box","host":"h","user":"u"}"#,
        )
        .expect("deserialize");
        assert!(
            serde_json::to_value(&same_name)
                .expect("json")
                .get("display_name")
                .is_none()
        );

        // Unknown terminal in a hand-edited config falls back to Terminal instead of failing load.
        let cfg: AppConfig =
            serde_json::from_str(r#"{"terminal":"iTerm2"}"#).expect("case-insensitive terminal");
        assert_eq!(cfg.terminal, TerminalApp::ITerm2);
        let fallback: AppConfig =
            serde_json::from_str(r#"{"terminal":"Alacritty"}"#).expect("unknown falls back");
        assert_eq!(fallback.terminal, TerminalApp::Terminal);
    }

    #[test]
    fn unparseable_config_is_reported_and_preserved() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        fs::write(&path, "{ not valid json }").expect("write");

        assert!(matches!(
            load_config_from(&path),
            Err(ConfigError::Parse { .. })
        ));

        let config = load_config_or_default(&path);

        assert_eq!(config.servers, []);
        let backup = fs::read_to_string(path.with_extension("json.invalid")).expect("backup");
        assert_eq!(backup, "{ not valid json }");
    }

    #[test]
    fn auto_discover_allows_empty_namespaces_and_round_trips() {
        let mut config = AppConfig::default();
        let mut server = k8s("bao");
        target(&mut server).namespaces.clear();
        target(&mut server).auto_discover = Some(true);

        let json = serde_json::to_value(&server).expect("serialize");
        assert_eq!(json["auto_discover"], true);
        assert!(
            serde_json::to_value(k8s("default-mode"))
                .expect("serialize")
                .get("auto_discover")
                .is_none(),
            "unset auto_discover should be omitted from JSON"
        );
        let mut opt_out = k8s("manual");
        target(&mut opt_out).auto_discover = Some(false);
        assert_eq!(
            serde_json::to_value(&opt_out).expect("serialize")["auto_discover"],
            false
        );
        let back: ServerConfig = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, server);

        let before = config.clone();
        config
            .add_server(server)
            .expect("add auto-discover cluster");
        config
            .validate_change_from(&before)
            .expect("valid without manual namespaces");

        // Adding the same cluster again with auto_discover upgrades the flag.
        let mut manual = k8s("existing");
        target(&mut manual).context = "ctx-2".to_string();
        config.add_server(manual.clone()).expect("add manual");
        target(&mut manual).namespaces.clear();
        target(&mut manual).auto_discover = Some(true);
        config
            .add_server(manual)
            .expect("upgrade existing cluster to auto_discover");
        let existing = config
            .servers
            .iter()
            .find_map(|s| match s {
                ServerConfig::K8s(t) if t.name.as_str() == "existing" => Some(t),
                ServerConfig::K8s(_) | ServerConfig::Ssh(_) => None,
            })
            .expect("existing cluster");
        assert_eq!(existing.auto_discover, Some(true));
    }

    #[test]
    fn ssh_key_path_is_optional_and_blank_reads_as_none() {
        for raw in [
            r#"{"type":"ssh","name":"a","host":"h","user":"u"}"#,
            r#"{"type":"ssh","name":"a","host":"h","user":"u","key_path":null}"#,
            r#"{"type":"ssh","name":"a","host":"h","user":"u","key_path":"   "}"#,
        ] {
            let parsed: ServerConfig = serde_json::from_str(raw).expect(raw);
            match parsed {
                ServerConfig::Ssh(target) => {
                    assert_eq!(target.key_path, None, "{raw}");
                    let out = serde_json::to_value(&target).expect("serialize");
                    assert!(
                        out.get("key_path").is_none(),
                        "unset key_path omitted from JSON"
                    );
                }
                ServerConfig::K8s(_) => panic!("expected ssh"),
            }
        }
    }
}
