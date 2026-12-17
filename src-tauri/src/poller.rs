//! The poll loop: collect every server and Grafana concurrently, publish
//! the results to the frontend, and update notifications and the tray.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{Notify, watch};
use tokio::task::{Id, JoinSet};

use crate::clock::Moment;
use crate::config::{AppConfig, ConfigStore, ServerConfig, ServerName, Thresholds};
use crate::error::error_chain;
use crate::grafana::{AlertSource, TokenEpoch};
use crate::k8s::K8sBackend;
use crate::metrics::{
    Alert, AlertsUpdate, Health, MetricLevel, MetricsUpdate, PodStatus, ServerReport,
    USAGE_METRICS, newly_firing, online_usage, worst_alert_level, worst_level_with,
};
use crate::ssh::SshBackend;
use crate::tray::{TrayIconKind, TrayState};

/// Upper bound on one server's collection, connect included.
const COLLECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Grace window before flushing partial server updates when one slow or
/// unreachable server is holding up a poll cycle. Normal polls finish well
/// within this window and emit a single `metrics-update`.
const PARTIAL_PUBLISH_DELAY: Duration = Duration::from_secs(2);

/// Consecutive failures after which a server is skipped for a while.
const BACKOFF_THRESHOLD: u32 = 3;
const BACKOFF_DURATION: Duration = Duration::from_mins(2);

/// How long a cluster that needs a login is left alone unless a login
/// lifts it. Arbitrary: long enough that an ignored expired session starts
/// a browser sign-in only every so often, short enough that a transient
/// failure (VPN down, a slow API server timing out a plugin cluster)
/// recovers by itself.
const LOGIN_HOLD: Duration = Duration::from_mins(10);

/// How long an observed pod restart keeps the tray in the restart state,
/// matching `RECENT_RESTART_MS` in the frontend.
const RECENT_RESTART_WINDOW: Duration = Duration::from_hours(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackoffDecision {
    Ready,
    Hold,
    Expired,
}

fn backoff_decision(count: u32, elapsed: Duration) -> BackoffDecision {
    if count < BACKOFF_THRESHOLD {
        return BackoffDecision::Ready;
    }
    if elapsed < BACKOFF_DURATION {
        return BackoffDecision::Hold;
    }
    BackoffDecision::Expired
}

/// Crit always wins over a restart badge so a critical outage or hot cluster
/// is never downgraded to the restart badge.
fn tray_icon_kind(level: MetricLevel, restarts: bool) -> TrayIconKind {
    match (level, restarts) {
        (MetricLevel::Crit, _) => TrayIconKind::Crit,
        (_, true) => TrayIconKind::Restart,
        (MetricLevel::Warn, false) => TrayIconKind::Warn,
        (MetricLevel::Ok, false) => TrayIconKind::Default,
    }
}

/// Tray input after a Grafana poll. A fetch error is unknown, not
/// all-clear: keep the last successful list across consecutive failures.
fn tray_alerts_after_grafana<'a>(
    fetch: Option<&'a AlertsUpdate>,
    last_good: &'a [Alert],
) -> &'a [Alert] {
    match fetch {
        None => &[],
        Some(update) if update.source_error.is_none() => &update.alerts,
        Some(_) => last_good,
    }
}

struct FailureState {
    /// The config the failures were seen with; an edit starts afresh.
    server: ServerConfig,
    count: u32,
    last_attempt: Instant,
    /// The last offline report, so servers held in backoff still report
    /// why they are offline and whether a login may help.
    last_report: ServerReport,
}

impl FailureState {
    fn new(server: ServerConfig, report: ServerReport) -> Self {
        Self {
            server,
            count: 1,
            last_attempt: Instant::now(),
            last_report: report,
        }
    }

    fn record(&mut self, report: ServerReport) {
        self.count = self.count.saturating_add(1);
        self.last_attempt = Instant::now();
        self.last_report = report;
    }
}

#[derive(Debug, Default)]
struct RetryPending {
    /// Servers whose backoff AND cached backend should be reset (e.g. after
    /// `k8s_login` renews credentials).
    reconnect: HashSet<ServerName>,
    /// Manual refresh: clear non-login backoff across all servers and read
    /// everything again, without dropping healthy connections or RBAC caches.
    refresh_all: bool,
}

/// Servers to contact on the next poll even when held in backoff. Shared by
/// `k8s_login` / `refresh_now` (which add) and the poller (which drains).
#[derive(Debug, Default)]
pub(crate) struct RetryNow(Mutex<RetryPending>);

impl RetryNow {
    pub(crate) fn request(&self, name: ServerName) {
        // The state stays valid whatever panicked while it was held.
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        pending.reconnect.insert(name);
    }

    pub(crate) fn request_all(&self) {
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        pending.refresh_all = true;
    }

    fn take(&self) -> RetryPending {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// A server's live connection, holding the config it was built from.
enum Backend {
    Ssh(Box<SshBackend>),
    K8s(Box<K8sBackend>),
}

impl Backend {
    fn new(server: &ServerConfig) -> Self {
        match server {
            ServerConfig::Ssh(target) => Backend::Ssh(Box::new(SshBackend::new(target.clone()))),
            ServerConfig::K8s(target) => Backend::K8s(Box::new(K8sBackend::new(target.clone()))),
        }
    }

    /// Take `server` if this backend connects where it does, adopting its
    /// watched namespaces, hidden workloads and Prometheus service. Any
    /// other edit means a fresh connection.
    fn adopt(&mut self, server: &ServerConfig) -> bool {
        match (self, server) {
            (Backend::Ssh(backend), ServerConfig::Ssh(target)) => {
                backend.target().same_connection(target)
            }
            (Backend::K8s(backend), ServerConfig::K8s(target)) => {
                let same = backend.target().same_connection(target);
                if same {
                    backend.set_target(target.clone());
                }
                same
            }
            (Backend::Ssh(_), ServerConfig::K8s(_)) | (Backend::K8s(_), ServerConfig::Ssh(_)) => {
                false
            }
        }
    }

    /// Collect one report. Errors are rendered with their cause chain here,
    /// the last point where they are typed.
    async fn collect(&mut self, name: ServerName) -> ServerReport {
        match self {
            Backend::Ssh(backend) => ServerReport::Ssh {
                name,
                health: match backend.collect().await {
                    Ok(metrics) => Health::Online { metrics },
                    Err(e) => offline_health(error_chain(&e), false),
                },
            },
            Backend::K8s(backend) => ServerReport::K8s {
                name,
                health: match backend.collect().await {
                    Ok(metrics) => Health::Online { metrics },
                    Err(e) => offline_health(error_chain(&e), e.needs_login()),
                },
            },
        }
    }
}

fn offline_health<T>(error: String, needs_login: bool) -> Health<T> {
    Health::Offline { error, needs_login }
}

/// An offline report of the right kind for `server`, for a failure no
/// login can fix (a timeout, a panicked task).
fn offline_report(server: &ServerConfig, error: String) -> ServerReport {
    let name = server.name().clone();
    match server {
        ServerConfig::Ssh(_) => ServerReport::Ssh {
            name,
            health: offline_health(error, false),
        },
        ServerConfig::K8s(_) => ServerReport::K8s {
            name,
            health: offline_health(error, false),
        },
    }
}

/// Backends and failure tracking for the configured servers.
#[derive(Default)]
struct ServerPool {
    backends: HashMap<ServerName, Backend>,
    failures: HashMap<ServerName, FailureState>,
}

/// What a collection task hands back: the backend to reuse (dropped on
/// timeout, as its connection state is unknown) and the report.
type TaskOutput = (Option<Backend>, ServerReport);

impl ServerPool {
    /// Forget servers that are no longer configured.
    fn retain(&mut self, servers: &[ServerConfig]) {
        let active: HashSet<&str> = servers.iter().map(|s| s.name().as_str()).collect();
        self.backends
            .retain(|name, _| active.contains(name.as_str()));
        self.failures
            .retain(|name, _| active.contains(name.as_str()));
    }

    /// Spawn collection tasks for all non-backoff servers. Returns the cached
    /// offline reports of servers held in backoff, the running task set, and
    /// the task-ID-to-server lookup table.
    fn spawn_poll<'a>(
        &mut self,
        servers: &'a [ServerConfig],
    ) -> (
        Vec<ServerReport>,
        JoinSet<TaskOutput>,
        HashMap<Id, &'a ServerConfig>,
    ) {
        let mut backoff_reports = Vec::new();
        let mut tasks: JoinSet<TaskOutput> = JoinSet::new();
        let mut task_servers: HashMap<Id, &ServerConfig> = HashMap::with_capacity(servers.len());

        for server in servers {
            if let Some(last_report) = self.backoff_report(server) {
                backoff_reports.push(last_report);
                continue;
            }
            let backend = self.take_backend(server);
            let id = tasks.spawn(collect_task(server.clone(), backend)).id();
            task_servers.insert(id, server);
        }

        (backoff_reports, tasks, task_servers)
    }

    /// Record the outcome of one completed collection task and keep its
    /// reusable backend, if returned.
    fn finish_task(
        &mut self,
        server: &ServerConfig,
        outcome: Result<TaskOutput, tokio::task::JoinError>,
    ) -> ServerReport {
        let report = match outcome {
            Ok((backend, report)) => {
                if let Some(backend) = backend {
                    self.backends.insert(server.name().clone(), backend);
                }
                report
            }
            Err(e) => {
                tracing::error!("poll task for {} failed: {e}", server.name());
                offline_report(server, format!("metrics collection failed: {e}"))
            }
        };
        self.record(server, &report);
        report
    }

    /// Contact servers named in `retry` on this poll past any backoff.
    /// Login retries also drop the cached backend so freshly renewed
    /// credentials take effect and re-probe RBAC; manual refreshes only clear
    /// non-login backoff so healthy connections stay pooled and credential
    /// plugins waiting for a login do not open unexpected browser windows.
    fn retry_now(&mut self, retry: &RetryNow) {
        let pending = retry.take();
        if pending.refresh_all {
            self.failures
                .retain(|_, state| needs_login(&state.last_report));
            for backend in self.backends.values_mut() {
                match backend {
                    Backend::K8s(k8s) => k8s.expire_readings(),
                    Backend::Ssh(_) => {}
                }
            }
        }
        for name in pending.reconnect {
            self.failures.remove(&name);
            self.backends.remove(&name);
        }
    }

    /// The last offline report if `server` is in backoff. An expired
    /// backoff resets the counter for a fresh set of attempts, and so does
    /// any change to the server's connection: a corrected entry (removed
    /// and re-added under the same name) must be contacted right away.
    fn backoff_report(&mut self, server: &ServerConfig) -> Option<ServerReport> {
        let state = self.failures.get_mut(server.name())?;
        if !state.server.same_connection(server) {
            self.failures.remove(server.name());
            return None;
        }
        // A login is the likely fix, and polling again would run the
        // credential plugin again, which may start another browser sign-in.
        // `k8s_login` lifts this early through `retry_now`.
        if needs_login(&state.last_report) && state.last_attempt.elapsed() < LOGIN_HOLD {
            return Some(state.last_report.clone());
        }
        match backoff_decision(state.count, state.last_attempt.elapsed()) {
            BackoffDecision::Ready => None,
            BackoffDecision::Hold => Some(state.last_report.clone()),
            BackoffDecision::Expired => {
                state.count = 0;
                None
            }
        }
    }

    fn take_backend(&mut self, server: &ServerConfig) -> Backend {
        match self.backends.remove(server.name()) {
            Some(mut backend) => {
                if backend.adopt(server) {
                    backend
                } else {
                    Backend::new(server)
                }
            }
            None => Backend::new(server),
        }
    }

    fn record(&mut self, server: &ServerConfig, report: &ServerReport) {
        match report.offline_error() {
            None => {
                self.failures.remove(server.name());
            }
            Some(error) => {
                tracing::warn!("failed to collect metrics for {}: {error}", server.name());
                if let Some(state) = self.failures.get_mut(server.name()) {
                    state.record(report.clone());
                } else {
                    let state = FailureState::new(server.clone(), report.clone());
                    self.failures.insert(server.name().clone(), state);
                }
            }
        }
    }
}

/// Sort `reports` into the order of `servers`. Tasks finish in any order;
/// this keeps the payload and the notification order stable.
fn order_by_config(reports: &mut [ServerReport], servers: &[ServerConfig]) {
    let position: HashMap<&str, usize> = servers
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name().as_str(), i))
        .collect();
    reports.sort_by_key(|r| position.get(r.name().as_str()).copied());
}

async fn collect_task(server: ServerConfig, mut backend: Backend) -> TaskOutput {
    let name = server.name().clone();
    let Ok(report) = tokio::time::timeout(COLLECT_TIMEOUT, backend.collect(name)).await else {
        let report = timeout_report(&server, &backend);
        // Unlike SSH (whose channel state is unknown after cancellation),
        // `kube::Client` handles cancelled HTTP futures cleanly; keeping the
        // backend preserves learned RBAC refusals across an isolated timeout,
        // while `record_timeout` clears network baselines and triggers a client
        // rebuild on exec-plugin clusters or repeated timeouts.
        let kept = match backend {
            Backend::K8s(mut k8s) => {
                k8s.record_timeout();
                Some(Backend::K8s(k8s))
            }
            Backend::Ssh(_) => None,
        };
        return (kept, report);
    };
    (Some(backend), report)
}

/// The report for a poll that ran out of time. A credential plugin waiting
/// for a browser sign-in holds the poll this way: kubectl-bao (see
/// `k8s::exec_auth`) does not read `spec.interactive`, so it signs in even
/// when polled. Such a cluster offers a login and is held for
/// [`LOGIN_HOLD`], so it is not polled into another sign-in meanwhile; for
/// an unreachable cluster the login is a quick no-op followed by a retry.
fn timeout_report(server: &ServerConfig, backend: &Backend) -> ServerReport {
    let error = format!("timed out collecting metrics for {}", server.name());
    match backend {
        Backend::K8s(k8s) if k8s.uses_credential_plugin() => ServerReport::K8s {
            name: server.name().clone(),
            health: offline_health(
                format!("{error}; its credential plugin may be waiting for a sign-in"),
                true,
            ),
        },
        Backend::K8s(_) | Backend::Ssh(_) => offline_report(server, error),
    }
}

/// Whether `report` asks for a login, which holds the cluster for
/// [`LOGIN_HOLD`] unless a login lifts it sooner.
fn needs_login(report: &ServerReport) -> bool {
    matches!(
        report,
        ServerReport::K8s {
            health: Health::Offline {
                needs_login: true,
                ..
            },
            ..
        }
    )
}

/// Drop the pods each cluster in `config` hides, before the reports reach
/// the tray, notifier, or UI, so a hidden pod affects none of them.
fn hide_workloads(reports: &mut [ServerReport], config: &AppConfig) {
    for report in reports {
        let ServerReport::K8s {
            name,
            health: Health::Online { metrics },
        } = report
        else {
            continue;
        };
        if let Some(ServerConfig::K8s(target)) = config.server(name.as_str()) {
            metrics.hide(target);
        }
    }
}

/// Replace the cached value. The slot holds a value replaced wholesale, so
/// a poisoned lock cannot hide a half-written state.
fn store<T>(slot: &Mutex<Option<T>>, value: Option<T>) {
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = value;
}

/// A desktop notification to show.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Notice {
    title: String,
    body: String,
}

#[derive(Debug, Clone)]
struct RestartRecord {
    cluster: ServerName,
    count: u32,
    raised_at: Option<Instant>,
}

/// Tracks pod restart-count increases over [`RECENT_RESTART_WINDOW`] so the
/// tray icon and notifications react only to restarts observed while running,
/// matching the UI's attention list rather than lifetime `restart_count > 0`.
#[derive(Default)]
struct RestartTracker {
    pods: HashMap<String, RestartRecord>,
}

impl RestartTracker {
    /// Fold in the current poll's reports and return `(pod_label, count)` for
    /// every pod whose restart count rose since the last observation.
    fn observe(&mut self, reports: &[ServerReport], now: Instant) -> Vec<(String, u32)> {
        let mut seen = HashSet::new();
        let mut preserved_clusters = HashSet::new();
        let mut preserved_ns_prefixes = Vec::new();
        let mut restarted = Vec::new();

        for report in reports {
            match report {
                ServerReport::K8s {
                    name,
                    health: Health::Online { metrics },
                } => {
                    for ns in &metrics.namespaces {
                        let Some(pods) = &ns.pods else {
                            preserved_ns_prefixes.push(format!("{name}/{}/", ns.name));
                            continue;
                        };
                        for pod in pods {
                            let key = format!("{name}/{}/{}", ns.name, pod.name);
                            seen.insert(key.clone());
                            let entry = self.pods.entry(key.clone());
                            match entry {
                                std::collections::hash_map::Entry::Vacant(slot) => {
                                    slot.insert(RestartRecord {
                                        cluster: name.clone(),
                                        count: pod.restart_count,
                                        raised_at: None,
                                    });
                                }
                                std::collections::hash_map::Entry::Occupied(mut slot) => {
                                    let rec = slot.get_mut();
                                    if pod.restart_count > rec.count {
                                        rec.raised_at = Some(now);
                                        restarted.push((key, pod.restart_count));
                                    } else if pod.restart_count < rec.count {
                                        // Pod was recreated cleanly under the same name (e.g.
                                        // StatefulSet): clear any prior restart badge.
                                        rec.raised_at = None;
                                    }
                                    rec.count = pod.restart_count;
                                }
                            }
                        }
                    }
                }
                ServerReport::K8s {
                    name,
                    health: Health::Offline { .. },
                } => {
                    preserved_clusters.insert(name.clone());
                }
                ServerReport::Ssh { .. } => {}
            }
        }

        self.pods.retain(|key, rec| {
            seen.contains(key)
                || preserved_clusters.contains(&rec.cluster)
                || preserved_ns_prefixes
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
        });

        restarted
    }

    fn has_recent(&self, now: Instant) -> bool {
        self.pods.values().any(|rec| {
            rec.raised_at
                .is_some_and(|at| now.saturating_duration_since(at) < RECENT_RESTART_WINDOW)
        })
    }
}

/// Decides which notifications a cycle raises. State is tracked even
/// while notifications are off, so enabling them does not replay every
/// warning and alert already showing.
#[derive(Default)]
struct Notifier {
    /// Last levels of each online card. A card that goes offline or
    /// disappears is dropped, so it notifies again when it returns.
    levels: HashMap<String, [MetricLevel; USAGE_METRICS.len()]>,
    /// Servers currently offline, so an outage notifies once per transition.
    offline_servers: HashSet<ServerName>,
    /// Unhealthy nodes keyed by `(cluster, node_name)` -> last problem summary.
    unhealthy_nodes: HashMap<(ServerName, String), String>,
    /// Failing pods keyed by `(cluster, "namespace/pod")` -> last failing status.
    failing_pods: HashMap<(ServerName, String), PodStatus>,
    /// Active alert fingerprints from the last successful Grafana fetch.
    alert_fingerprints: HashSet<String>,
}

impl Notifier {
    /// A notice for every metric whose level rose since the last cycle.
    fn metric_notices_with(
        &mut self,
        reports: &[ServerReport],
        thresholds: Thresholds,
        display_names: &HashMap<&str, &str>,
    ) -> Vec<Notice> {
        let mut notices = Vec::new();
        let mut levels = HashMap::with_capacity(self.levels.len());

        for (label, usage) in online_usage(reports) {
            let now = usage.levels_with(thresholds);
            let prev = self
                .levels
                .get(&label)
                .copied()
                .unwrap_or([MetricLevel::Ok; USAGE_METRICS.len()]);
            let shown = format_display_label(&label, display_names);
            for (((metric, level), prev), value) in USAGE_METRICS
                .iter()
                .zip(now)
                .zip(prev)
                .zip(usage.percents())
            {
                if level > prev {
                    notices.push(Notice {
                        title: format!("{shown}: {metric} {}", level.label()),
                        body: format!("{metric} at {value:.0}%"),
                    });
                }
            }
            levels.insert(label, now);
        }

        // A namespace whose pods could not be listed says nothing about
        // them: keep their levels so the next good listing does not
        // re-announce every pod that is still hot.
        for report in reports {
            let ServerReport::K8s {
                name,
                health: Health::Online { metrics },
            } = report
            else {
                continue;
            };
            for namespace in metrics.namespaces.iter().filter(|ns| ns.pods.is_none()) {
                let prefix = format!("{name}/{}/", namespace.name);
                for (label, level) in &self.levels {
                    if label.starts_with(&prefix) {
                        levels.insert(label.clone(), *level);
                    }
                }
            }
        }

        self.levels = levels;
        notices
    }

    #[cfg(test)]
    fn metric_notices(&mut self, reports: &[ServerReport]) -> Vec<Notice> {
        self.metric_notices_with(reports, Thresholds::default(), &HashMap::new())
    }

    /// Notices for health transitions aligned with the UI's "Needs attention":
    /// servers going offline, nodes becoming `NotReady` or pressured, pods
    /// entering a failing status, and observed pod restarts.
    fn health_notices(
        &mut self,
        reports: &[ServerReport],
        restarted_pods: &[(String, u32)],
        display_names: &HashMap<&str, &str>,
    ) -> Vec<Notice> {
        let mut notices = Vec::new();
        let mut next_offline = HashSet::new();
        let mut next_nodes = HashMap::new();
        let mut next_pods = HashMap::new();
        let mut preserved_ns = Vec::new();

        let shown_server = |name: &ServerName| -> String {
            display_names
                .get(name.as_str())
                .copied()
                .unwrap_or(name.as_str())
                .to_string()
        };

        for report in reports {
            let name = report.name();
            if let Some(error) = report.offline_error() {
                next_offline.insert(name.clone());
                if !self.offline_servers.contains(name) {
                    notices.push(Notice {
                        title: format!("{} is offline", shown_server(name)),
                        body: error.to_string(),
                    });
                }
            }
            if let ServerReport::K8s {
                health: Health::Online { metrics },
                ..
            } = report
            {
                self.collect_cluster_health_notices(
                    name,
                    &shown_server(name),
                    metrics,
                    &mut next_nodes,
                    &mut next_pods,
                    &mut preserved_ns,
                    &mut notices,
                );
            }
        }

        // Preserve node/pod failure state across transient cluster outages and
        // failed pod listings so reconnecting does not replay existing alerts.
        for ((cluster, node), summary) in &self.unhealthy_nodes {
            if next_offline.contains(cluster) {
                next_nodes.insert((cluster.clone(), node.clone()), summary.clone());
            }
        }
        for ((cluster, pod_path), &status) in &self.failing_pods {
            let preserve_ns = preserved_ns
                .iter()
                .any(|(c, prefix)| c == cluster && pod_path.starts_with(prefix));
            if next_offline.contains(cluster) || preserve_ns {
                next_pods.insert((cluster.clone(), pod_path.clone()), status);
            }
        }

        // Suppress repeated "restarted" notices while a pod is already tracked
        // as failing (e.g. CrashLoopBackOff backoff retries).
        let failing_labels: HashSet<String> = next_pods
            .keys()
            .map(|(cluster, pod_path)| format!("{cluster}/{pod_path}"))
            .collect();
        for (label, count) in restarted_pods {
            if failing_labels.contains(label) {
                continue;
            }
            let shown = format_display_label(label, display_names);
            notices.push(Notice {
                title: format!("{shown} restarted"),
                body: if *count == 1 {
                    "1 restart".to_string()
                } else {
                    format!("{count} restarts")
                },
            });
        }

        self.offline_servers = next_offline;
        self.unhealthy_nodes = next_nodes;
        self.failing_pods = next_pods;
        notices
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper splitting K8s node/pod notice loops out of health_notices"
    )]
    fn collect_cluster_health_notices(
        &self,
        name: &ServerName,
        display: &str,
        metrics: &crate::metrics::ClusterMetrics,
        next_nodes: &mut HashMap<(ServerName, String), String>,
        next_pods: &mut HashMap<(ServerName, String), PodStatus>,
        preserved_ns: &mut Vec<(ServerName, String)>,
        notices: &mut Vec<Notice>,
    ) {
        for node in metrics
            .capacity
            .iter()
            .flat_map(|capacity| capacity.nodes.iter())
        {
            let Some(summary) = node_issue(node) else {
                continue;
            };
            let key = (name.clone(), node.name.clone());
            if self.unhealthy_nodes.get(&key) != Some(&summary) {
                notices.push(Notice {
                    title: format!("{display} node {}: {summary}", node.name),
                    body: format!("Node {} requires attention", node.name),
                });
            }
            next_nodes.insert(key, summary);
        }
        for ns in &metrics.namespaces {
            let Some(pods) = &ns.pods else {
                preserved_ns.push((name.clone(), format!("{}/", ns.name)));
                continue;
            };
            for pod in pods {
                let Some(status) = pod.status.filter(|s| s.is_failing()) else {
                    continue;
                };
                let pod_path = format!("{}/{}", ns.name, pod.name);
                let key = (name.clone(), pod_path);
                if self.failing_pods.get(&key) != Some(&status) {
                    notices.push(Notice {
                        title: format!("{display}/{}/{}: {}", ns.name, pod.name, status.as_str()),
                        body: pod
                            .last_event
                            .clone()
                            .unwrap_or_else(|| status.as_str().to_string()),
                    });
                }
                next_pods.insert(key, status);
            }
        }
    }

    /// A notice for every active alert not seen in the last fetch.
    fn alert_notices(&mut self, alerts: &[Alert]) -> Vec<Notice> {
        let notices = newly_firing(&self.alert_fingerprints, alerts)
            .into_iter()
            .map(|alert| Notice {
                title: format!("Grafana {}: {}", alert.severity.label(), alert.name),
                body: if alert.summary.is_empty() {
                    alert.name.clone()
                } else {
                    alert.summary.clone()
                },
            })
            .collect();
        self.alert_fingerprints = alerts
            .iter()
            .filter(|a| a.state == crate::metrics::AlertState::Active)
            .map(|a| a.fingerprint.clone())
            .collect();
        notices
    }

    fn forget_alerts(&mut self) {
        self.alert_fingerprints.clear();
    }
}

fn node_issue(node: &crate::metrics::NodeMetrics) -> Option<String> {
    if !node.ready {
        Some("Not ready".to_string())
    } else if !node.problems.is_empty() {
        Some(
            node.problems
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        )
    } else {
        None
    }
}

/// Replace the leading server name in a notification label (`server`,
/// `server node <n>`, or `server/ns/pod`) with its configured `display_name`.
/// Uses longest-prefix matching against `display_names` so legacy cluster names
/// containing `/` or `" node "` still resolve unambiguously.
fn format_display_label(label: &str, display_names: &HashMap<&str, &str>) -> String {
    if let Some(&display) = display_names.get(label) {
        return display.to_string();
    }
    let mut best: Option<(usize, &str, &str)> = None;
    for (&server, &display) in display_names {
        let matched = label
            .strip_prefix(server)
            .filter(|rest| rest.starts_with('/') || rest.starts_with(" node "));
        if let Some(rest) = matched
            && best.is_none_or(|(len, _, _)| server.len() > len)
        {
            best = Some((server.len(), display, rest));
        }
    }
    if let Some((_, display, rest)) = best {
        return format!("{display}{rest}");
    }
    label.to_string()
}

fn display_name_map(config: &AppConfig) -> HashMap<&str, &str> {
    config
        .servers
        .iter()
        .map(|s| (s.name().as_str(), s.display_name()))
        .collect()
}

/// Inputs the poll loop needs from Tauri setup. Bundled so `Poller::new`
/// stays within the positional-argument limit.
pub(crate) struct PollerHandles {
    pub(crate) app_handle: AppHandle,
    pub(crate) config: Arc<ConfigStore>,
    pub(crate) is_visible: watch::Receiver<bool>,
    pub(crate) wake: Arc<Notify>,
    pub(crate) token_epoch: Arc<TokenEpoch>,
    pub(crate) retry: Arc<RetryNow>,
    pub(crate) latest_metrics: Arc<Mutex<Option<Arc<MetricsUpdate>>>>,
    pub(crate) latest_alerts: Arc<Mutex<Option<Arc<AlertsUpdate>>>>,
}

pub(crate) struct Poller {
    is_visible: watch::Receiver<bool>,
    wake: Arc<Notify>,
    retry: Arc<RetryNow>,
    servers: ServerPool,
    alerts: AlertSource,
    publisher: Publisher,
}

/// Owns the publication, notification, and tray state separately from
/// `ServerPool` and `AlertSource` so `Poller::cycle` can poll both
/// concurrently while publishing partial server or alert updates immediately.
struct Publisher {
    app: AppHandle,
    config: Arc<ConfigStore>,
    /// Most recent report per configured server, used to publish partial
    /// snapshots when one slow server is still timing out.
    last_reports: HashMap<ServerName, ServerReport>,
    restarts: RestartTracker,
    notifier: Notifier,
    last_good_alerts: Option<Arc<AlertsUpdate>>,
    last_alert_level: MetricLevel,
    prev_tray: Option<TrayIconKind>,
    latest_metrics: Arc<Mutex<Option<Arc<MetricsUpdate>>>>,
    latest_alerts: Arc<Mutex<Option<Arc<AlertsUpdate>>>>,
}

impl Poller {
    pub(crate) fn new(handles: PollerHandles) -> Self {
        Self {
            is_visible: handles.is_visible,
            wake: handles.wake,
            retry: handles.retry,
            servers: ServerPool::default(),
            alerts: AlertSource::new(handles.token_epoch),
            publisher: Publisher {
                app: handles.app_handle,
                config: handles.config,
                last_reports: HashMap::new(),
                restarts: RestartTracker::default(),
                notifier: Notifier::default(),
                last_good_alerts: None,
                last_alert_level: MetricLevel::Ok,
                prev_tray: None,
                latest_metrics: handles.latest_metrics,
                latest_alerts: handles.latest_alerts,
            },
        }
    }

    pub(crate) async fn run(&mut self) {
        loop {
            let pace = self.cycle().await;
            wait_for_next(Moment::now(), pace, &mut self.is_visible, &self.wake).await;
        }
    }

    /// One poll cycle. Returns how long to wait before the next.
    ///
    /// Server tasks and Grafana run concurrently. Grafana publishes as soon as
    /// it finishes, and if one server stalls past [`PARTIAL_PUBLISH_DELAY`],
    /// already-completed servers are flushed immediately rather than waiting
    /// up to [`COLLECT_TIMEOUT`] for the slowest server.
    async fn cycle(&mut self) -> Pace {
        let config = self.publisher.config.snapshot().await;
        self.servers.retain(&config.servers);
        let removed_any = self.publisher.retain_reports(&config.servers);
        // Re-evaluate the tray immediately against cached reports so threshold
        // edits in Settings update the menu-bar icon before network polls finish.
        self.publisher.refresh_tray_for_config(&config);
        self.servers.retry_now(&self.retry);
        self.publisher.emit("poll-start", ());

        let (backoff_reports, mut tasks, task_servers) = self.servers.spawn_poll(&config.servers);
        let mut dirty = removed_any || !backoff_reports.is_empty();
        for report in backoff_reports {
            self.publisher.record_report(report);
        }

        let mut alerts_fut = std::pin::pin!(self.alerts.poll(config.grafana.as_ref()));
        let mut alerts_done = false;

        // If no server tasks were spawned (all servers held in backoff, or
        // none configured), publish server state immediately rather than
        // waiting on a potentially slow Grafana fetch.
        if tasks.is_empty() && (dirty || config.servers.is_empty()) {
            self.publisher
                .publish_reports(&config.servers, config.notifications_enabled)
                .await;
            dirty = false;
        }

        let flush = tokio::time::sleep(PARTIAL_PUBLISH_DELAY);
        tokio::pin!(flush);
        let mut flush_armed = !tasks.is_empty();

        while !tasks.is_empty() || !alerts_done {
            tokio::select! {
                Some(joined) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                    let (id, outcome) = match joined {
                        Ok((id, output)) => (id, Ok(output)),
                        Err(e) => (e.id(), Err(e)),
                    };
                    let Some(&server) = task_servers.get(&id) else {
                        tracing::error!("poll task {id} finished but was never spawned");
                        continue;
                    };
                    let report = self.servers.finish_task(server, outcome);
                    self.publisher.record_report(report);
                    dirty = true;
                    if tasks.is_empty() {
                        // All servers finished: publish immediately so a slow
                        // or hanging Grafana fetch cannot delay server updates.
                        self.publisher
                            .publish_reports(&config.servers, config.notifications_enabled)
                            .await;
                        dirty = false;
                        flush_armed = false;
                    } else if !flush_armed {
                        flush
                            .as_mut()
                            .reset(tokio::time::Instant::now() + PARTIAL_PUBLISH_DELAY);
                        flush_armed = true;
                    }
                }
                alerts = &mut alerts_fut, if !alerts_done => {
                    alerts_done = true;
                    self.publisher
                        .publish_alerts(alerts, &config.servers, config.notifications_enabled)
                        .await;
                }
                () = &mut flush, if flush_armed && !tasks.is_empty() => {
                    if dirty {
                        self.publisher
                            .publish_reports(&config.servers, config.notifications_enabled)
                            .await;
                        dirty = false;
                        flush
                            .as_mut()
                            .reset(tokio::time::Instant::now() + PARTIAL_PUBLISH_DELAY);
                    } else {
                        flush_armed = false;
                    }
                }
            }
        }

        if dirty || config.servers.is_empty() {
            self.publisher
                .publish_reports(&config.servers, config.notifications_enabled)
                .await;
        }

        Pace {
            open: config.foreground_interval(),
            hidden: config.background_interval(),
        }
    }
}

/// How long to wait between polls while the popover is open, and while it is
/// hidden.
#[derive(Debug, Clone, Copy)]
struct Pace {
    open: Duration,
    hidden: Duration,
}

/// Return when the next poll is due after one that ended at `polled`: after the
/// interval for the popover as it is then, or at once on `wake`. Opening the
/// popover polls at once when the figures are older than its interval, and
/// hiding it only slows the pace down: nobody is looking, so it is no reason
/// to ask every server again.
async fn wait_for_next(
    polled: Moment,
    pace: Pace,
    visible: &mut watch::Receiver<bool>,
    wake: &Notify,
) {
    loop {
        let interval = if *visible.borrow_and_update() {
            pace.open
        } else {
            pace.hidden
        };
        tokio::select! {
            () = tokio::time::sleep(interval.saturating_sub(polled.elapsed())) => return,
            () = wake.notified() => return,
            Ok(()) = visible.changed() => {}
        }
    }
}

impl Publisher {
    fn retain_reports(&mut self, servers: &[ServerConfig]) -> bool {
        let before = self.last_reports.len();
        let active: HashSet<&str> = servers.iter().map(|s| s.name().as_str()).collect();
        self.last_reports
            .retain(|name, _| active.contains(name.as_str()));
        self.last_reports.len() != before
    }

    fn record_report(&mut self, report: ServerReport) {
        self.last_reports.insert(report.name().clone(), report);
    }

    fn ordered_reports(&self, servers: &[ServerConfig]) -> Vec<ServerReport> {
        let mut reports: Vec<ServerReport> = self.last_reports.values().cloned().collect();
        order_by_config(&mut reports, servers);
        reports
    }

    async fn publish_reports(&mut self, servers: &[ServerConfig], notifications_enabled: bool) {
        let mut reports = self.ordered_reports(servers);
        // Against the config as it is now, not as the poll started: a
        // workload hidden mid-poll must not notify or reach the tray. This
        // only removes pods; one shown mid-poll returns with the next poll,
        // which `show_workload` wakes at once.
        let live_config = self.config.snapshot().await;
        hide_workloads(&mut reports, &live_config);

        let now = Instant::now();
        let thresholds = live_config.thresholds();
        let display_names = display_name_map(&live_config);
        let restarted = self.restarts.observe(&reports, now);
        let mut notices = self
            .notifier
            .metric_notices_with(&reports, thresholds, &display_names);
        notices.extend(
            self.notifier
                .health_notices(&reports, &restarted, &display_names),
        );
        let update = Arc::new(MetricsUpdate { servers: reports });
        self.publish(&self.latest_metrics, "metrics-update", &update);
        if notifications_enabled {
            for notice in &notices {
                self.notify(notice);
            }
        }
        self.update_tray(&update.servers, self.last_alert_level, thresholds);
    }

    async fn publish_alerts(
        &mut self,
        alerts: Option<AlertsUpdate>,
        servers: &[ServerConfig],
        notifications_enabled: bool,
    ) {
        let alerts = alerts.map(Arc::new);
        let alert_notices = self.handle_alerts(alerts.as_ref());
        if notifications_enabled {
            for notice in &alert_notices {
                self.notify(notice);
            }
        }
        let last_good = self
            .last_good_alerts
            .as_deref()
            .map_or(&[][..], |good| good.alerts.as_slice());
        let tray_alerts = tray_alerts_after_grafana(alerts.as_deref(), last_good);
        self.last_alert_level = worst_alert_level(tray_alerts);
        let live_config = self.config.snapshot().await;
        let mut snapshot = self.ordered_reports(servers);
        hide_workloads(&mut snapshot, &live_config);
        self.update_tray(&snapshot, self.last_alert_level, live_config.thresholds());
    }

    /// Publish the Grafana result and return the notices it raises. A
    /// failed fetch is unknown, not "all clear", so it leaves the dedup
    /// state alone: recovery must not replay still-firing alerts as new.
    fn handle_alerts(&mut self, alerts: Option<&Arc<AlertsUpdate>>) -> Vec<Notice> {
        match alerts {
            None => {
                store(&self.latest_alerts, None);
                self.notifier.forget_alerts();
                self.last_good_alerts = None;
                Vec::new()
            }
            Some(update) => {
                self.publish(&self.latest_alerts, "alerts-update", update);
                if update.source_error.is_some() {
                    return Vec::new();
                }
                self.last_good_alerts = Some(Arc::clone(update));
                self.notifier.alert_notices(&update.alerts)
            }
        }
    }

    fn refresh_tray_for_config(&mut self, config: &AppConfig) {
        let mut snapshot = self.ordered_reports(&config.servers);
        hide_workloads(&mut snapshot, config);
        self.update_tray(&snapshot, self.last_alert_level, config.thresholds());
    }

    fn update_tray(
        &mut self,
        reports: &[ServerReport],
        alert_level: MetricLevel,
        thresholds: Thresholds,
    ) {
        let Some(tray) = self.app.try_state::<TrayState>() else {
            return;
        };
        if tray.take_icon_reset() {
            self.prev_tray = None;
        }

        let level = worst_level_with(reports, thresholds).max(alert_level);
        let kind = tray_icon_kind(level, self.restarts.has_recent(Instant::now()));
        if self.prev_tray != Some(kind) {
            tray.show_kind(kind);
            self.prev_tray = Some(kind);
        }
    }

    /// Cache `value` for the frontend's initial fetch, then emit it.
    fn publish<T: Serialize>(&self, slot: &Mutex<Option<Arc<T>>>, event: &str, value: &Arc<T>) {
        store(slot, Some(Arc::clone(value)));
        self.emit(event, value.as_ref());
    }

    fn emit<T: Serialize + Clone>(&self, event: &str, payload: T) {
        if let Err(e) = self.app.emit(event, payload) {
            tracing::warn!("failed to emit {event}: {e}");
        }
    }

    fn notify(&self, notice: &Notice) {
        use tauri_plugin_notification::NotificationExt;

        if let Err(e) = self
            .app
            .notification()
            .builder()
            .title(&notice.title)
            .body(&notice.body)
            .show()
        {
            tracing::warn!("failed to show notification '{}': {e}", notice.title);
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use super::*;
    use crate::config::{K8sTarget, SshTarget, WatchedNamespace, WorkloadRef};
    use crate::metrics::tests::{cluster, host, make_alert, metrics_mut, offline, pod, usage};
    use crate::metrics::{AlertSeverity, AlertState, NamespaceMetrics, PodMetrics, Usage};
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    const PACE: Pace = Pace {
        open: Duration::from_secs(10),
        hidden: Duration::from_mins(5),
    };

    /// How many seconds [`wait_for_next`] takes when the popover is `open` and
    /// `then` happens meanwhile.
    async fn seconds_to_next(open: bool, then: impl AsyncFn(&watch::Sender<bool>, &Notify)) -> u64 {
        let (visible, mut is_visible) = watch::channel(open);
        let wake = Notify::new();
        let start = tokio::time::Instant::now();
        tokio::join!(
            wait_for_next(Moment::now(), PACE, &mut is_visible, &wake),
            then(&visible, &wake),
        );
        start.elapsed().as_secs()
    }

    async fn pass(seconds: u64) {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_popover_sets_the_pace_and_closing_it_polls_nothing() {
        let idle = async |_: &watch::Sender<bool>, _: &Notify| {};
        assert_eq!(seconds_to_next(true, idle).await, 10);
        assert_eq!(seconds_to_next(false, idle).await, 300);

        let close = async |visible: &watch::Sender<bool>, _: &Notify| {
            pass(4).await;
            visible.send_replace(false);
        };
        assert_eq!(seconds_to_next(true, close).await, 300);

        let reopen = async |visible: &watch::Sender<bool>, _: &Notify| {
            pass(4).await;
            visible.send_replace(true);
        };
        assert_eq!(seconds_to_next(false, reopen).await, 10, "still fresh");

        let open_later = async |visible: &watch::Sender<bool>, _: &Notify| {
            pass(100).await;
            visible.send_replace(true);
        };
        assert_eq!(seconds_to_next(false, open_later).await, 100, "at once");

        let refresh = async |_: &watch::Sender<bool>, wake: &Notify| {
            pass(2).await;
            wake.notify_one();
        };
        assert_eq!(seconds_to_next(false, refresh).await, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn opening_the_popover_after_a_night_asleep_polls_at_once() {
        let polled = Moment::now().then_slept(Duration::from_hours(8));
        let (_visible, mut is_visible) = watch::channel(true);
        let start = tokio::time::Instant::now();
        wait_for_next(polled, PACE, &mut is_visible, &Notify::new()).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[test]
    fn backoff_ready_below_threshold() {
        assert_eq!(
            backoff_decision(BACKOFF_THRESHOLD - 1, Duration::from_secs(0)),
            BackoffDecision::Ready
        );
    }

    #[test]
    fn backoff_holds_inside_window() {
        assert_eq!(
            backoff_decision(BACKOFF_THRESHOLD, Duration::from_secs(1)),
            BackoffDecision::Hold
        );
    }

    #[test]
    fn backoff_expires_at_window() {
        assert_eq!(
            backoff_decision(BACKOFF_THRESHOLD, BACKOFF_DURATION),
            BackoffDecision::Expired
        );
    }

    #[test]
    fn tray_icon_crit_beats_restart() {
        assert_eq!(tray_icon_kind(MetricLevel::Crit, true), TrayIconKind::Crit);
    }

    #[test]
    fn tray_icon_restart_when_not_crit() {
        assert_eq!(tray_icon_kind(MetricLevel::Ok, true), TrayIconKind::Restart);
        assert_eq!(
            tray_icon_kind(MetricLevel::Warn, true),
            TrayIconKind::Restart
        );
        assert_eq!(tray_icon_kind(MetricLevel::Warn, false), TrayIconKind::Warn);
        assert_eq!(
            tray_icon_kind(MetricLevel::Ok, false),
            TrayIconKind::Default
        );
    }

    fn sample_alert(name: &str) -> Alert {
        make_alert(
            &format!("fp-{name}"),
            AlertSeverity::Critical,
            AlertState::Active,
        )
    }

    #[test]
    fn tray_alerts_success_replaces_last_good() {
        let fresh = vec![sample_alert("new")];
        let update = AlertsUpdate {
            alerts: fresh.clone(),
            source_error: None,
        };
        let last_good = vec![sample_alert("old")];
        assert_eq!(tray_alerts_after_grafana(Some(&update), &last_good), fresh);
    }

    #[test]
    fn tray_alerts_error_keeps_last_good() {
        let last_good = vec![sample_alert("firing")];
        let failed = AlertsUpdate {
            alerts: Vec::new(),
            source_error: Some("timeout".to_string()),
        };
        assert_eq!(
            tray_alerts_after_grafana(Some(&failed), &last_good),
            last_good
        );
        assert_eq!(tray_alerts_after_grafana(Some(&failed), &[]), []);
    }

    #[test]
    fn tray_alerts_disabled_grafana_is_empty() {
        let last_good = vec![sample_alert("stale")];
        assert_eq!(tray_alerts_after_grafana(None, &last_good), []);
    }

    #[test]
    fn failure_state_keeps_the_latest_report_for_backoff_rows() {
        let server = ssh_server("bastion", "h");
        let mut state = FailureState::new(server.clone(), offline("bastion"));

        let timeout = "timed out collecting metrics for bastion".to_string();
        state.record(offline_report(&server, timeout));

        assert_eq!(state.count, 2);
        assert_eq!(
            state.last_report.offline_error(),
            Some("timed out collecting metrics for bastion")
        );
    }

    #[test]
    fn a_cluster_needing_login_is_held_until_a_retry_or_the_hold_ends() {
        let mut pool = ServerPool::default();
        let server = k8s_server("prod", []);
        let expired = ServerReport::K8s {
            name: "prod".into(),
            health: Health::Offline {
                error: "credential plugin failed: session expired".to_string(),
                needs_login: true,
            },
        };
        pool.record(&server, &expired);
        // Long past any backoff: another poll would run the plugin again.
        let state = pool.failures.get_mut("prod").expect("recorded");
        state.last_attempt = Instant::now()
            .checked_sub(BACKOFF_DURATION * 2)
            .expect("the clock is past two backoffs");

        assert!(matches!(
            pool.backoff_report(&server),
            Some(ServerReport::K8s {
                health: Health::Offline {
                    needs_login: true,
                    ..
                },
                ..
            })
        ));

        let retry = RetryNow::default();
        retry.request("other".into());
        pool.retry_now(&retry);
        assert!(
            pool.backoff_report(&server).is_some(),
            "only the named server"
        );

        pool.backends.insert("prod".into(), Backend::new(&server));
        retry.request("prod".into());
        pool.retry_now(&retry);
        assert!(pool.backoff_report(&server).is_none());
        assert!(
            !pool.backends.contains_key("prod"),
            "explicit retry drops cached backend so fresh credentials take effect"
        );

        // Without a login, the hold ends by itself.
        pool.record(&server, &expired);
        let state = pool.failures.get_mut("prod").expect("recorded");
        state.last_attempt = Instant::now()
            .checked_sub(LOGIN_HOLD)
            .expect("the clock is past one hold");
        assert!(pool.backoff_report(&server).is_none(), "the hold expired");
    }

    fn ssh_server(name: &str, host: &str) -> ServerConfig {
        ServerConfig::Ssh(SshTarget {
            name: name.into(),
            display_name: None,
            host: host.to_string(),
            port: 22,
            user: "ops".to_string(),
            key_path: Some(PathBuf::from("/k")),
        })
    }

    #[test]
    fn pool_records_failures_and_clears_on_success() {
        let mut pool = ServerPool::default();
        let server = ssh_server("bastion", "10.0.0.1");

        for _ in 0..BACKOFF_THRESHOLD {
            pool.record(&server, &offline("bastion"));
        }
        let held = pool.backoff_report(&server);
        assert_eq!(
            held.as_ref().and_then(ServerReport::offline_error),
            Some("connection refused")
        );

        pool.record(&server, &host("bastion", usage(1.0, 1.0, 1.0)));
        assert!(pool.backoff_report(&server).is_none());
    }

    #[test]
    fn edited_server_is_not_held_in_the_old_backoff() {
        let mut pool = ServerPool::default();
        let broken = ssh_server("bastion", "10.0.0.1");
        for _ in 0..BACKOFF_THRESHOLD {
            pool.record(&broken, &offline("bastion"));
        }

        let fixed = ssh_server("bastion", "10.0.0.2");

        assert!(pool.backoff_report(&fixed).is_none());
        assert!(pool.backoff_report(&broken).is_none(), "state was reset");
    }

    /// A cluster watching `default`, with `hidden` hidden there.
    fn k8s_server(name: &str, hidden: impl IntoIterator<Item = WorkloadRef>) -> ServerConfig {
        ServerConfig::K8s(K8sTarget {
            prometheus: None,
            auto_discover: None,
            name: name.into(),
            display_name: None,
            kubeconfig: None,
            context: "ctx".to_string(),
            namespaces: vec![WatchedNamespace {
                name: "default".to_string(),
                hidden: hidden.into_iter().collect(),
            }],
        })
    }

    #[tokio::test]
    async fn a_timed_out_cluster_offers_login_only_when_a_plugin_signs_it_in() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let plugin = dir.path().join("plugin");
        std::fs::write(&plugin, "#!/bin/sh\nexit 1\n").expect("write plugin");
        std::fs::set_permissions(&plugin, std::fs::Permissions::from_mode(0o755))
            .expect("make plugin executable");
        let kubeconfig = dir.path().join("kubeconfig.yaml");
        let yaml = format!(
            "clusters:\n- name: c\n  cluster: {{server: \"https://127.0.0.1:1\"}}\n\
             users:\n- name: u\n  user:\n    exec:\n      \
             apiVersion: client.authentication.k8s.io/v1\n      command: \"{}\"\n\
             contexts:\n- name: ctx\n  context: {{cluster: c, user: u}}\n",
            plugin.display()
        );
        std::fs::write(&kubeconfig, yaml).expect("write kubeconfig");
        let ServerConfig::K8s(mut target) = k8s_server("prod", []) else {
            unreachable!("k8s_server builds a cluster");
        };
        target.kubeconfig = Some(kubeconfig);
        let server = ServerConfig::K8s(target);

        let mut backend = Backend::new(&server);
        // Fails at once; what matters is that the backend saw the plugin.
        let _ = backend.collect("prod".into()).await;

        assert!(needs_login(&timeout_report(&server, &backend)));
        let fresh = Backend::new(&server);
        assert!(!needs_login(&timeout_report(&server, &fresh)));
        let host = ssh_server("bastion", "h");
        assert!(!needs_login(&timeout_report(&host, &Backend::new(&host))));
    }

    /// The workload of the `pod` fixture named `name`.
    fn pod_workload(name: &str) -> WorkloadRef {
        WorkloadRef {
            kind: "Pod".to_string(),
            name: name.to_string(),
        }
    }

    #[test]
    fn hiding_a_workload_keeps_the_backoff_and_the_backend() {
        let mut pool = ServerPool::default();
        let server = k8s_server("prod", []);
        for _ in 0..BACKOFF_THRESHOLD {
            pool.record(&server, &offline("prod"));
        }

        let hiding = k8s_server("prod", [pod_workload("api-1")]);

        assert!(pool.backoff_report(&hiding).is_some());

        let hidden_of = |backend: &Backend| match backend {
            Backend::K8s(k8s) => k8s.target().namespaces[0].hidden.clone(),
            Backend::Ssh(_) => BTreeSet::from([pod_workload("not a k8s backend")]),
        };
        let mut backend = Backend::new(&server);
        assert!(backend.adopt(&hiding));
        assert_eq!(hidden_of(&backend), BTreeSet::from([pod_workload("api-1")]));
        assert!(
            backend.adopt(&server),
            "showing it again keeps the backend too"
        );
        assert_eq!(hidden_of(&backend), BTreeSet::new());
    }

    #[test]
    fn hidden_pods_reach_neither_tray_nor_notifier() {
        let mut reports = [cluster(
            "prod",
            usage(1.0, 1.0, 1.0),
            Some(vec![
                pod("api-1", 7, Some(usage(99.0, 99.0, 0.0))),
                pod("db-0", 0, Some(usage(1.0, 1.0, 0.0))),
            ]),
        )];
        let config = AppConfig {
            servers: vec![k8s_server("prod", [pod_workload("api-1")])],
            ..AppConfig::default()
        };

        hide_workloads(&mut reports, &config);

        assert_eq!(
            worst_level_with(&reports, Thresholds::default()),
            MetricLevel::Ok
        );
        let labels: Vec<String> = online_usage(&reports).map(|(label, _)| label).collect();
        assert_eq!(labels, ["prod", "prod/default/db-0"]);
    }

    #[test]
    fn restart_tracker_flags_only_recent_deltas_and_expires() {
        let mut tracker = RestartTracker::default();
        let t0 = Instant::now();
        let at = |count| {
            [cluster(
                "prod",
                Usage::default(),
                Some(vec![pod("gw", count, None)]),
            )]
        };

        // First sight with historical restarts is baseline, not a fresh restart.
        assert_eq!(tracker.observe(&at(5), t0), []);
        assert!(!tracker.has_recent(t0));

        // Restart count rises: flagged immediately.
        let t1 = t0 + Duration::from_secs(10);
        let delta = tracker.observe(&at(6), t1);
        assert_eq!(delta, [("prod/default/gw".to_string(), 6)]);
        assert!(tracker.has_recent(t1));

        // Still flagged inside the window, cleared once window elapses.
        assert!(tracker.has_recent(t1 + Duration::from_secs(3_599)));
        assert!(!tracker.has_recent(t1 + RECENT_RESTART_WINDOW));

        // Recreated cleanly under the same name (count drops to 0): badge clears immediately.
        let t2 = t1 + Duration::from_secs(30);
        assert_eq!(tracker.observe(&at(0), t2), []);
        assert!(!tracker.has_recent(t2));
    }

    #[test]
    fn health_notices_fire_once_per_offline_node_or_pod_transition() {
        let mut notifier = Notifier::default();
        let names = HashMap::from([("prod", "Production")]);
        let down = [offline("prod")];
        let first = notifier.health_notices(&down, &[], &names);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].title, "Production is offline");
        assert_eq!(notifier.health_notices(&down, &[], &names), []);

        let mut crashing = pod("api-1", 2, None);
        crashing.status = Some(PodStatus::CrashLoopBackOff);
        let healthy_restarted = pod("worker-0", 1, None);
        let bad = [cluster(
            "prod",
            Usage::default(),
            Some(vec![crashing, healthy_restarted]),
        )];
        // CrashLoopBackOff suppresses redundant "restarted" spam for the same pod,
        // while a running pod that restarted still notifies.
        let pod_notices = notifier.health_notices(
            &bad,
            &[
                ("prod/default/api-1".to_string(), 2),
                ("prod/default/worker-0".to_string(), 1),
            ],
            &names,
        );
        let titles: Vec<&str> = pod_notices.iter().map(|n| n.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Production/default/api-1: CrashLoopBackOff",
                "Production/default/worker-0 restarted"
            ]
        );
        assert_eq!(notifier.health_notices(&bad, &[], &names), []);

        // A transient offline cluster blip must not replay existing failing pods on reconnect.
        let k8s_down = [ServerReport::K8s {
            name: "prod".into(),
            health: Health::Offline {
                error: "timeout".to_string(),
                needs_login: false,
            },
        }];
        let _ = notifier.health_notices(&k8s_down, &[], &names);
        assert_eq!(notifier.health_notices(&bad, &[], &names), []);
    }

    #[test]
    fn format_display_label_handles_legacy_slashes_and_spaces() {
        let names = HashMap::from([
            ("eu", "Short"),
            ("eu/prod", "EU Prod"),
            ("my node 1", "Primary"),
        ]);
        assert_eq!(
            format_display_label("eu/prod/default/api-1", &names),
            "EU Prod/default/api-1"
        );
        assert_eq!(
            format_display_label("my node 1 node worker-0", &names),
            "Primary node worker-0"
        );
        assert_eq!(format_display_label("eu/prod", &names), "EU Prod");
    }

    #[test]
    fn manual_refresh_clears_normal_backoff_but_keeps_login_hold() {
        let mut pool = ServerPool::default();
        let ssh = ssh_server("bastion", "10.0.0.1");
        for _ in 0..BACKOFF_THRESHOLD {
            pool.record(&ssh, &offline("bastion"));
        }
        let k8s = k8s_server("prod", []);
        pool.record(
            &k8s,
            &ServerReport::K8s {
                name: "prod".into(),
                health: Health::Offline {
                    error: "expired".to_string(),
                    needs_login: true,
                },
            },
        );
        assert!(pool.backoff_report(&ssh).is_some());
        assert!(pool.backoff_report(&k8s).is_some());

        let retry = RetryNow::default();
        retry.request_all();
        pool.retry_now(&retry);

        assert!(
            pool.backoff_report(&ssh).is_none(),
            "normal backoff cleared"
        );
        assert!(
            pool.backoff_report(&k8s).is_some(),
            "login hold preserved until explicit login"
        );
    }

    #[test]
    fn reports_follow_config_order() {
        let servers = [
            ssh_server("a", "h"),
            ssh_server("b", "h"),
            ssh_server("c", "h"),
        ];
        let mut reports = vec![offline("c"), offline("a"), offline("b")];

        order_by_config(&mut reports, &servers);

        let names: Vec<&str> = reports.iter().map(|r| r.name().as_str()).collect();
        assert_eq!(names, ["a", "b", "c"]);
    }

    #[test]
    fn panicked_or_timed_out_tasks_report_the_right_kind() {
        let report = offline_report(&ssh_server("a", "h"), "boom".to_string());
        assert!(matches!(
            report,
            ServerReport::Ssh {
                health: Health::Offline { ref error, needs_login: false },
                ..
            } if error == "boom"
        ));
    }

    #[test]
    fn pod_levels_survive_a_failed_pod_listing() {
        let mut notifier = Notifier::default();
        let hot = [cluster(
            "prod",
            usage(1.0, 1.0, 1.0),
            Some(vec![pod("web", 0, Some(usage(95.0, 1.0, 1.0)))]),
        )];
        assert_eq!(notifier.metric_notices(&hot).len(), 1);

        notifier.metric_notices(&[cluster("prod", usage(1.0, 1.0, 1.0), None)]);

        assert!(
            notifier.metric_notices(&hot).is_empty(),
            "no repeat after a listing gap"
        );
    }

    #[test]
    fn only_the_namespace_that_failed_to_list_keeps_its_pod_levels() {
        let hot = || Some(usage(95.0, 1.0, 1.0));
        let two_namespaces = |default: Option<Vec<PodMetrics>>, s3: Option<Vec<PodMetrics>>| {
            let mut report = cluster("prod", usage(1.0, 1.0, 1.0), default);
            metrics_mut(&mut report).namespaces.push(NamespaceMetrics {
                name: "s3".to_string(),
                pods: s3,
                resources: None,
            });
            [report]
        };
        let mut notifier = Notifier::default();
        let both_hot = two_namespaces(
            Some(vec![pod("web", 0, hot())]),
            Some(vec![pod("db", 0, hot())]),
        );
        assert_eq!(notifier.metric_notices(&both_hot).len(), 2);

        // `default` fails to list; `s3` lists with its pod cooled down.
        notifier.metric_notices(&two_namespaces(None, Some(vec![pod("db", 0, None)])));

        let notices = notifier.metric_notices(&both_hot);
        let titles: Vec<&str> = notices.iter().map(|n| n.title.as_str()).collect();
        assert_eq!(
            titles,
            ["prod/s3/db: CPU CRITICAL"],
            "default's level was kept, s3's was forgotten"
        );
    }

    #[test]
    fn metric_notices_fire_once_per_rise() {
        let mut notifier = Notifier::default();

        let hot = [host("web", usage(90.0, 10.0, 10.0))];
        let first = notifier.metric_notices(&hot);
        assert_eq!(
            first,
            [Notice {
                title: "web: CPU CRITICAL".to_string(),
                body: "CPU at 90%".to_string(),
            }]
        );
        assert!(notifier.metric_notices(&hot).is_empty(), "no repeat");

        notifier.metric_notices(&[offline("web")]);
        assert_eq!(
            notifier.metric_notices(&hot).len(),
            1,
            "re-fires after recovery"
        );
    }

    #[test]
    fn pod_levels_persist_between_cycles() {
        // Pod entries used to be pruned every cycle by a cleanup that only
        // knew server names, so a hot pod notified on every poll.
        let mut notifier = Notifier::default();
        let reports = [cluster(
            "prod",
            usage(1.0, 1.0, 1.0),
            Some(vec![pod("web", 0, Some(usage(1.0, 95.0, 1.0)))]),
        )];

        let first = notifier.metric_notices(&reports);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].title, "prod/default/web: MEM CRITICAL");
        assert_eq!(notifier.metric_notices(&reports), []);
    }

    #[test]
    fn alert_notices_only_for_new_active_alerts() {
        let mut notifier = Notifier::default();
        let mut muted = sample_alert("muted");
        muted.state = AlertState::Suppressed;
        let alerts = [sample_alert("a"), muted];

        let first = notifier.alert_notices(&alerts);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].title, "Grafana CRITICAL: Test");
        assert_eq!(notifier.alert_notices(&alerts), []);

        notifier.forget_alerts();
        assert_eq!(notifier.alert_notices(&alerts).len(), 1);
    }
}
