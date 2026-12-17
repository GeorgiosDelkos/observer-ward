//! Data the poller sends to the frontend, and the level logic that drives
//! the tray icon and notifications.
//!
//! Each server kind gets its own metrics type, so a field that only means
//! something for pods cannot appear, zeroed, on an SSH host; and an
//! offline server carries its error instead of a row of zeros.

use std::collections::{BTreeMap, HashSet};
use std::hash::BuildHasher;
use std::time::Duration;

use serde::Serialize;

use crate::config::{K8sTarget, ServerName, Thresholds, WorkloadRef};

/// Event payload sent to the frontend as `metrics-update`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct MetricsUpdate {
    pub(crate) servers: Vec<ServerReport>,
}

/// One configured server's result for a poll cycle.
///
/// JSON: `{"kind": "ssh"|"k8s", "name": ..., "status": "online",
/// "metrics": {...}}` or `{..., "status": "offline", "error": "..."}`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum ServerReport {
    Ssh {
        name: ServerName,
        #[serde(flatten)]
        health: Health<HostMetrics>,
    },
    K8s {
        name: ServerName,
        #[serde(flatten)]
        health: Health<ClusterMetrics>,
    },
}

impl ServerReport {
    #[must_use]
    pub(crate) fn name(&self) -> &ServerName {
        match self {
            ServerReport::Ssh { name, .. } | ServerReport::K8s { name, .. } => name,
        }
    }

    /// Why the server is offline, `None` while it is online.
    #[must_use]
    pub(crate) fn offline_error(&self) -> Option<&str> {
        match self {
            ServerReport::Ssh { health, .. } => health.offline_error(),
            ServerReport::K8s { health, .. } => health.offline_error(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub(crate) enum Health<T> {
    Online {
        metrics: T,
    },
    /// Why the last poll failed, rendered with its cause chain.
    Offline {
        error: String,
        /// A cluster's credential plugin failed, so signing in again (the
        /// `k8s_login` command) may bring it back. Always false for hosts.
        needs_login: bool,
    },
}

impl<T> Health<T> {
    fn offline_error(&self) -> Option<&str> {
        match self {
            Health::Offline { error, .. } => Some(error),
            Health::Online { .. } => None,
        }
    }
}

/// The three percentages every card shows as bars.
#[expect(
    clippy::struct_field_names,
    reason = "the field names are the JSON the frontend reads"
)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub(crate) struct Usage {
    pub(crate) cpu_percent: f64,
    pub(crate) memory_percent: f64,
    pub(crate) disk_percent: f64,
}

/// Network throughput between two polls. `None` in a metrics struct
/// until there have been two samples to compare.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub(crate) struct NetRate {
    pub(crate) rx_bytes_per_sec: u64,
    pub(crate) tx_bytes_per_sec: u64,
}

/// Cumulative byte counters at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NetSample {
    pub(crate) rx_bytes: u64,
    pub(crate) tx_bytes: u64,
    /// When the counters were read, on the clock of whoever read them: only
    /// the time between two samples of one source means anything.
    pub(crate) at: Duration,
}

impl NetSample {
    /// Throughput from `prev` to `self`. A counter that went backwards
    /// (reboot, interface reset) reads as zero rather than wrapping.
    #[must_use]
    pub(crate) fn rate_since(&self, prev: &NetSample) -> Option<NetRate> {
        let elapsed = self.at.checked_sub(prev.at)?.as_secs_f64();
        if elapsed <= 0.0 {
            return None;
        }
        Some(NetRate {
            rx_bytes_per_sec: per_second(self.rx_bytes.saturating_sub(prev.rx_bytes), elapsed),
            tx_bytes_per_sec: per_second(self.tx_bytes.saturating_sub(prev.tx_bytes), elapsed),
        })
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a byte delta over positive seconds is finite and non-negative; \
              f64 -> u64 saturates and sub-byte precision is irrelevant"
)]
fn per_second(bytes: u64, seconds: f64) -> u64 {
    (bytes as f64 / seconds) as u64
}

/// `part / whole` as a percentage, 0 when `whole` is 0.
#[must_use]
pub(crate) fn percent(part: f64, whole: f64) -> f64 {
    if whole > 0.0 {
        part / whole * 100.0
    } else {
        0.0
    }
}

/// Used and total bytes of a filesystem or volume.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Capacity {
    pub(crate) used_bytes: u64,
    pub(crate) capacity_bytes: u64,
}

impl Capacity {
    #[expect(
        clippy::cast_precision_loss,
        reason = "byte counts fit comfortably in f64 for a percentage"
    )]
    #[must_use]
    pub(crate) fn percent(&self) -> f64 {
        percent(self.used_bytes as f64, self.capacity_bytes as f64)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct HostMetrics {
    #[serde(flatten)]
    pub(crate) usage: Usage,
    pub(crate) net: Option<NetRate>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// One cluster: its nodes and their totals, and the pods of each watched
/// namespace.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ClusterMetrics {
    /// `None` when the credentials may not list nodes (a namespace-scoped
    /// account): every total is a share of node capacity, so none can be
    /// shown. Flattened, so JSON has the totals and `nodes` beside
    /// `namespaces`, or neither.
    #[serde(flatten)]
    pub(crate) capacity: Option<ClusterCapacity>,
    /// In the order the cluster's config lists them (or sorted when
    /// auto-discovered).
    pub(crate) namespaces: Vec<NamespaceMetrics>,
    /// True when namespaces are discovered dynamically from what the cluster's
    /// credentials can read (e.g. `OpenBao` / exec-auth clusters).
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) auto_discover: bool,
    /// True when auto-discovery is active but cluster-wide `list namespaces`
    /// returned `403 Forbidden`, so the UI can let the user add namespaces
    /// manually instead of trapping them at an empty list.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) namespace_list_forbidden: bool,
}

/// What a cluster's nodes report: totals and each node.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ClusterCapacity {
    // Totals over the nodes with a metrics-server sample, against their
    // allocatable capacity.
    #[serde(flatten)]
    pub(crate) usage: ResourceUsage,
    pub(crate) net: Option<NetRate>,
    pub(crate) disk: Capacity,
    /// What the cluster's pods reserve, as a share of allocatable. `None`
    /// when pods cannot be listed across all namespaces.
    pub(crate) requested: Option<Requested>,
    /// Summed over the nodes that report it; zero when none does.
    pub(crate) allocatable: Resources,
    /// Sorted by name.
    pub(crate) nodes: Vec<NodeMetrics>,
}

impl ClusterMetrics {
    /// Every listed pod with its namespace.
    pub(crate) fn pods(&self) -> impl Iterator<Item = (&str, &PodMetrics)> {
        self.namespaces.iter().flat_map(|namespace| {
            let pods = namespace.pods.iter().flatten();
            pods.map(|pod| (namespace.name.as_str(), pod))
        })
    }

    /// Drop every namespace `target` no longer watches (when not in
    /// auto-discover mode), and the pods and resource summaries of every
    /// workload it hides in the rest. A namespace unwatched while a poll was
    /// running must not notify or reach the tray.
    pub(crate) fn hide(&mut self, target: &K8sTarget) {
        let keep_discovered = target.auto_discover != Some(false)
            && (self.auto_discover || target.auto_discover == Some(true));
        if !keep_discovered {
            self.namespaces
                .retain(|ns| target.namespace(&ns.name).is_some());
        }
        for namespace in &mut self.namespaces {
            let Some(watched) = target.namespace(&namespace.name) else {
                continue;
            };
            if let Some(pods) = &mut namespace.pods {
                pods.retain(|pod| !watched.hidden.contains(&pod.workload));
            }
            if let Some(resources) = &mut namespace.resources {
                resources.workloads.retain(|w| {
                    !watched
                        .hidden
                        .iter()
                        .any(|h| h.kind == w.kind.as_str() && h.name == w.name)
                });
                if resources.is_empty() {
                    namespace.resources = None;
                }
            }
        }
    }
}

/// CPU and memory reserved by the requests of every pod placed on a node
/// and not finished, against the allocatable capacity of the nodes that
/// report it. The scheduler
/// places pods by requests, so a cluster can idle at low usage and still
/// have no room for a new pod.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct Requested {
    pub(crate) cpu_percent: f64,
    pub(crate) memory_percent: f64,
}

/// CPU in millicores and memory in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub(crate) struct Resources {
    pub(crate) cpu_millicores: f64,
    pub(crate) memory_bytes: u64,
}

impl Resources {
    #[must_use]
    pub(crate) fn plus(self, other: Resources) -> Resources {
        Resources {
            cpu_millicores: self.cpu_millicores + other.cpu_millicores,
            memory_bytes: self.memory_bytes.saturating_add(other.memory_bytes),
        }
    }

    /// The larger of both, per resource.
    #[must_use]
    pub(crate) fn max(self, other: Resources) -> Resources {
        Resources {
            cpu_millicores: self.cpu_millicores.max(other.cpu_millicores),
            memory_bytes: self.memory_bytes.max(other.memory_bytes),
        }
    }

    /// CPU and memory percentages of `self` against `whole`; disk is left
    /// at 0 for the caller to fill in.
    #[must_use]
    pub(crate) fn share_of(&self, whole: &Resources) -> Usage {
        #[expect(
            clippy::cast_precision_loss,
            reason = "byte counts fit comfortably in f64 for a percentage"
        )]
        let memory_percent = percent(self.memory_bytes as f64, whole.memory_bytes as f64);
        Usage {
            cpu_percent: percent(self.cpu_millicores, whole.cpu_millicores),
            memory_percent,
            disk_percent: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct NodeMetrics {
    pub(crate) name: String,
    /// From `node-role.kubernetes.io/<role>` labels, e.g. `control-plane`.
    pub(crate) roles: Vec<String>,
    /// The `Ready` condition is `True`.
    pub(crate) ready: bool,
    /// Cordoned: no new pods are scheduled here.
    pub(crate) unschedulable: bool,
    /// Conditions that are `True` and mean trouble.
    pub(crate) problems: Vec<NodeProblem>,
    pub(crate) kubelet_version: Option<String>,
    /// `None` when the node reports no allocatable CPU and memory.
    pub(crate) allocatable: Option<Resources>,
    /// Against allocatable, with the root filesystem as disk. `None` when
    /// metrics-server has no sample for the node.
    pub(crate) usage: Option<ResourceUsage>,
    /// The node's root filesystem. `None` when its kubelet stats failed.
    pub(crate) disk: Option<Capacity>,
}

impl NodeMetrics {
    /// What the node is rated by: its sample, or its disk alone while
    /// metrics-server has no sample for it.
    #[must_use]
    pub(crate) fn rated_usage(&self) -> Option<Usage> {
        let disk = self.disk.as_ref().map(Capacity::percent);
        rated(self.usage.map(|sample| sample.usage), disk)
    }
}

/// `sample`, which counts the disk already, or `disk_percent` alone without
/// one: a full disk matters whether or not metrics-server answers.
fn rated(sample: Option<Usage>, disk_percent: Option<f64>) -> Option<Usage> {
    sample.or_else(|| {
        Some(Usage {
            disk_percent: disk_percent?,
            ..Usage::default()
        })
    })
}

/// A node condition that is `True` when something is wrong. Serialized
/// with Kubernetes' own spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum NodeProblem {
    MemoryPressure,
    DiskPressure,
    #[serde(rename = "PIDPressure")]
    PidPressure,
    NetworkUnavailable,
}

impl NodeProblem {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::MemoryPressure => "MemoryPressure",
            Self::DiskPressure => "DiskPressure",
            Self::PidPressure => "PIDPressure",
            Self::NetworkUnavailable => "NetworkUnavailable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct NamespaceMetrics {
    pub(crate) name: String,
    /// `None` when listing them failed: the UI must then keep the previous
    /// cards, not treat the namespace as empty.
    pub(crate) pods: Option<Vec<PodMetrics>>,
    /// Additional allowed Kubernetes resources in this namespace (workloads,
    /// services, PVCs, `ConfigMap` count). Omitted when none were readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) resources: Option<NamespaceResources>,
}

/// Non-pod Kubernetes resources the credentials can read in a namespace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct NamespaceResources {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) workloads: Vec<WorkloadSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) services: Vec<ServiceSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) pvcs: Vec<PvcSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) configmaps: Option<u32>,
}

impl NamespaceResources {
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.workloads.is_empty()
            && self.services.is_empty()
            && self.pvcs.is_empty()
            && self.configmaps.is_none_or(|n| n == 0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) enum WorkloadKind {
    Deployment,
    StatefulSet,
    DaemonSet,
    CronJob,
}

impl WorkloadKind {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Deployment => "Deployment",
            Self::StatefulSet => "StatefulSet",
            Self::DaemonSet => "DaemonSet",
            Self::CronJob => "CronJob",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct WorkloadSummary {
    pub(crate) kind: WorkloadKind,
    pub(crate) name: String,
    /// Ready replicas (or active runs for a `CronJob`).
    pub(crate) ready: u32,
    /// Desired replicas (`0` for a `CronJob`).
    pub(crate) desired: u32,
    /// True for a suspended `CronJob`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) suspended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ServiceSummary {
    pub(crate) name: String,
    /// Kubernetes Service type (`ClusterIP`, `NodePort`, `LoadBalancer`, `ExternalName`).
    pub(crate) kind: String,
    /// Compact port specs such as `80/TCP`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) ports: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum PvcPhase {
    Bound,
    Pending,
    Lost,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PvcSummary {
    pub(crate) name: String,
    pub(crate) phase: PvcPhase,
    /// Reported capacity or requested storage (e.g. `10Gi`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) capacity: Option<String>,
    /// `None` while no running pod mounts the claim, or when its usage
    /// cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) usage: Option<Capacity>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct PodMetrics {
    pub(crate) name: String,
    /// What hiding this pod hides.
    pub(crate) workload: WorkloadRef,
    /// `None` when the pod reports no status yet.
    pub(crate) status: Option<PodStatus>,
    pub(crate) restart_count: u32,
    /// RFC 3339, second precision.
    pub(crate) start_time: Option<String>,
    /// Newest event, as `"{type}: {reason}"`.
    pub(crate) last_event: Option<String>,
    /// The node the pod is scheduled on; `None` while it is unscheduled.
    pub(crate) node: Option<String>,
    /// `None` when metrics-server has no sample for the pod yet.
    pub(crate) usage: Option<PodUsage>,
    pub(crate) net: Option<NetRate>,
    /// The volume claims the pod mounts, each once, in spec order.
    pub(crate) volumes: Vec<PodVolume>,
}

impl PodMetrics {
    /// What the pod is rated by: its sample with its fullest volume as disk,
    /// or the volume alone while metrics-server has no sample for it.
    #[must_use]
    pub(crate) fn rated_usage(&self) -> Option<Usage> {
        let disk = fullest_percent(&self.volumes);
        rated(self.usage.map(|sample| sample.usage), disk)
    }
}

/// One persistent volume claim a pod mounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PodVolume {
    pub(crate) claim: String,
    /// `None` when neither the kubelet nor Prometheus reports the claim.
    pub(crate) usage: Option<Capacity>,
}

/// The percentage of the fullest of `volumes`, `None` when none reports
/// usage. Never their sum: a full WAL volume would disappear behind a large
/// data volume, and it stops the database all the same.
#[must_use]
pub(crate) fn fullest_percent(volumes: &[PodVolume]) -> Option<f64> {
    volumes
        .iter()
        .filter_map(|volume| volume.usage.as_ref().map(Capacity::percent))
        .max_by(f64::total_cmp)
}

/// Usage from a metrics-server sample, as percentages and raw values.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct ResourceUsage {
    #[serde(flatten)]
    pub(crate) usage: Usage,
    #[serde(flatten)]
    pub(crate) used: Resources,
}

/// A pod's usage from its metrics-server sample: percentages of
/// `ceiling`, and raw values.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct PodUsage {
    #[serde(flatten)]
    pub(crate) usage: Usage,
    #[serde(flatten)]
    pub(crate) used: Resources,
    pub(crate) ceiling: Ceiling,
}

/// What a pod's CPU and memory percentages are shares of. The two may come
/// from different places: a pod can limit memory and not CPU.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct Ceiling {
    /// In millicores.
    pub(crate) cpu: Bound<f64>,
    /// In bytes.
    pub(crate) memory: Bound<u64>,
}

impl Ceiling {
    #[must_use]
    pub(crate) fn resources(&self) -> Resources {
        Resources {
            cpu_millicores: self.cpu.amount,
            memory_bytes: self.memory.amount,
        }
    }
}

/// One resource's ceiling and where it comes from.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub(crate) struct Bound<T> {
    pub(crate) amount: T,
    pub(crate) source: CeilingSource,
}

impl<T> Bound<T> {
    /// A ceiling set by the pod's own limit.
    pub(crate) fn limit(amount: T) -> Self {
        Self {
            amount,
            source: CeilingSource::Limit,
        }
    }
}

/// Where a pod's ceiling for one resource comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CeilingSource {
    /// The pod's limit, pod-level or summed over its containers.
    Limit,
    /// Without a limit, the pod may use whatever its node has free.
    Node,
    /// The pod's node is not known this poll; the cluster's allocatable
    /// stands in, which understates the pod.
    Cluster,
}

/// A pod's phase, or a container state specific enough to override it.
/// Serialized with Kubernetes' own spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum PodStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Unknown,
    CrashLoopBackOff,
    ImagePullBackOff,
    ErrImagePull,
    #[serde(rename = "OOMKilled")]
    OomKilled,
}

impl PodStatus {
    /// Statuses that mean the pod is broken (matches `FAILED_STATUSES` in the UI).
    #[must_use]
    pub(crate) const fn is_failing(self) -> bool {
        matches!(
            self,
            Self::CrashLoopBackOff
                | Self::ImagePullBackOff
                | Self::ErrImagePull
                | Self::OomKilled
                | Self::Failed
                | Self::Unknown
        )
    }

    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Running => "Running",
            Self::Succeeded => "Succeeded",
            Self::Failed => "Failed",
            Self::Unknown => "Unknown",
            Self::CrashLoopBackOff => "CrashLoopBackOff",
            Self::ImagePullBackOff => "ImagePullBackOff",
            Self::ErrImagePull => "ErrImagePull",
            Self::OomKilled => "OOMKilled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum MetricLevel {
    Ok,
    Warn,
    Crit,
}

impl MetricLevel {
    #[must_use]
    pub(crate) fn label(self) -> &'static str {
        match self {
            MetricLevel::Ok => "OK",
            MetricLevel::Warn => "WARNING",
            MetricLevel::Crit => "CRITICAL",
        }
    }
}

/// Classify a percentage against configurable `thresholds` (default: 60 / 85).
#[must_use]
pub(crate) fn classify_level_with(percent: f64, thresholds: Thresholds) -> MetricLevel {
    if percent >= thresholds.crit {
        MetricLevel::Crit
    } else if percent >= thresholds.warn {
        MetricLevel::Warn
    } else {
        MetricLevel::Ok
    }
}

/// Thresholds shared with the frontend bars: default green < 60, amber < 85.
#[cfg(test)]
#[must_use]
pub(crate) fn classify_level(percent: f64) -> MetricLevel {
    classify_level_with(percent, Thresholds::default())
}

/// The metric names, in the order of [`Usage::levels_with`].
pub(crate) const USAGE_METRICS: [&str; 3] = ["CPU", "MEM", "DISK"];

impl Usage {
    #[must_use]
    pub(crate) fn percents(&self) -> [f64; USAGE_METRICS.len()] {
        [self.cpu_percent, self.memory_percent, self.disk_percent]
    }

    #[must_use]
    pub(crate) fn levels_with(&self, thresholds: Thresholds) -> [MetricLevel; USAGE_METRICS.len()] {
        self.percents()
            .map(|value| classify_level_with(value, thresholds))
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn levels(&self) -> [MetricLevel; USAGE_METRICS.len()] {
        self.levels_with(Thresholds::default())
    }
}

/// Every online card's usage with the label used in notifications:
/// server names for hosts and clusters, `cluster node <name>` for nodes,
/// and `cluster/namespace/pod` for pods. A node label never looks like a
/// pod label, even under a legacy cluster name with `/`.
pub(crate) fn online_usage(reports: &[ServerReport]) -> impl Iterator<Item = (String, Usage)> + '_ {
    reports.iter().flat_map(|report| {
        let mut entries = Vec::new();
        match report {
            ServerReport::Ssh {
                name,
                health: Health::Online { metrics },
            } => entries.push((name.to_string(), metrics.usage)),
            ServerReport::K8s {
                name,
                health: Health::Online { metrics },
            } => {
                if let Some(capacity) = &metrics.capacity {
                    entries.push((name.to_string(), capacity.usage.usage));
                    // A one-node cluster's total is that node: one problem,
                    // one notification.
                    let nodes = if capacity.nodes.len() > 1 {
                        capacity.nodes.as_slice()
                    } else {
                        &[]
                    };
                    for node in nodes {
                        if let Some(usage) = node.rated_usage() {
                            entries.push((format!("{name} node {}", node.name), usage));
                        }
                    }
                }
                for (namespace, pod) in metrics.pods() {
                    if let Some(usage) = pod.rated_usage() {
                        entries.push((format!("{name}/{namespace}/{}", pod.name), usage));
                    }
                }
            }
            ServerReport::Ssh {
                health: Health::Offline { .. },
                ..
            }
            | ServerReport::K8s {
                health: Health::Offline { .. },
                ..
            } => {}
        }
        entries
    })
}

fn max_usage_level(worst: MetricLevel, usage: Usage, thresholds: Thresholds) -> MetricLevel {
    usage
        .levels_with(thresholds)
        .into_iter()
        .fold(worst, Ord::max)
}

#[must_use]
pub(crate) fn worst_level_with(reports: &[ServerReport], thresholds: Thresholds) -> MetricLevel {
    let mut worst = MetricLevel::Ok;
    for report in reports {
        match report {
            ServerReport::Ssh {
                health: Health::Online { metrics },
                ..
            } => worst = max_usage_level(worst, metrics.usage, thresholds),
            ServerReport::K8s {
                health: Health::Online { metrics },
                ..
            } => {
                if let Some(capacity) = &metrics.capacity {
                    worst = max_usage_level(worst, capacity.usage.usage, thresholds);
                    for node in &capacity.nodes {
                        if !node.ready || !node.problems.is_empty() {
                            return MetricLevel::Crit;
                        }
                        if capacity.nodes.len() > 1
                            && let Some(usage) = node.rated_usage()
                        {
                            worst = max_usage_level(worst, usage, thresholds);
                        }
                    }
                }
                for (_, pod) in metrics.pods() {
                    if let Some(status) = pod.status {
                        if status.is_failing() {
                            return MetricLevel::Crit;
                        }
                        if status == PodStatus::Pending {
                            worst = worst.max(MetricLevel::Warn);
                        }
                    }
                    if let Some(usage) = pod.rated_usage() {
                        worst = max_usage_level(worst, usage, thresholds);
                    }
                }
                for namespace in &metrics.namespaces {
                    let Some(res) = &namespace.resources else {
                        continue;
                    };
                    for workload in &res.workloads {
                        if workload.kind != WorkloadKind::CronJob
                            && !workload.suspended
                            && workload.desired > 0
                            && workload.ready < workload.desired
                        {
                            worst = worst.max(MetricLevel::Warn);
                        }
                    }
                    for pvc in &res.pvcs {
                        let pvc_lvl = match pvc.phase {
                            PvcPhase::Lost => MetricLevel::Crit,
                            PvcPhase::Pending => MetricLevel::Warn,
                            PvcPhase::Bound | PvcPhase::Unknown => MetricLevel::Ok,
                        };
                        worst = worst.max(pvc_lvl);
                    }
                }
            }
            ServerReport::Ssh {
                health: Health::Offline { .. },
                ..
            }
            | ServerReport::K8s {
                health: Health::Offline { .. },
                ..
            } => return MetricLevel::Crit,
        }
        if worst == MetricLevel::Crit {
            break;
        }
    }
    worst
}

#[cfg(test)]
#[must_use]
pub(crate) fn worst_level(reports: &[ServerReport]) -> MetricLevel {
    worst_level_with(reports, Thresholds::default())
}

/// Severity of a Grafana alert, derived from the conventional
/// `severity` label. A missing or unrecognized label maps to
/// `Unknown` so an alert is never silently dropped for lacking the
/// label.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum AlertSeverity {
    Critical,
    Warning,
    Info,
    Unknown,
}

impl AlertSeverity {
    /// Parse the `severity` label value, case-insensitively.
    #[must_use]
    pub(crate) fn from_label(value: Option<&str>) -> Self {
        match value {
            Some(v) if v.eq_ignore_ascii_case("critical") => AlertSeverity::Critical,
            Some(v) if v.eq_ignore_ascii_case("warning") => AlertSeverity::Warning,
            Some(v) if v.eq_ignore_ascii_case("info") => AlertSeverity::Info,
            Some(_) | None => AlertSeverity::Unknown,
        }
    }

    #[must_use]
    pub(crate) fn label(self) -> &'static str {
        match self {
            AlertSeverity::Critical => "CRITICAL",
            AlertSeverity::Warning => "WARNING",
            AlertSeverity::Info => "INFO",
            AlertSeverity::Unknown => "ALERT",
        }
    }
}

/// Whether an alert is actively firing or suppressed (silenced or
/// inhibited in Grafana). Suppressed alerts are shown but do not raise
/// the tray level or fire notifications.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum AlertState {
    Active,
    Suppressed,
}

/// A single Grafana alert as displayed by the app. `fingerprint` is
/// Grafana's stable per-alert identity, used as the notification dedup
/// key across poll cycles.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct Alert {
    pub(crate) fingerprint: String,
    pub(crate) name: String,
    pub(crate) severity: AlertSeverity,
    pub(crate) state: AlertState,
    pub(crate) summary: String,
    pub(crate) description: String,
    pub(crate) starts_at: String,
    pub(crate) labels: BTreeMap<String, String>,
    pub(crate) generator_url: Option<String>,
}

/// Event payload sent to the frontend as `alerts-update`.
/// `source_error` is `Some` when the fetch failed, so the UI can show an
/// "unreachable" state instead of a stale list.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct AlertsUpdate {
    pub(crate) alerts: Vec<Alert>,
    pub(crate) source_error: Option<String>,
}

/// Map an alert severity onto the tray-icon metric level so Grafana
/// alerts and self-collected metrics share one visual scale.
#[must_use]
pub(crate) fn severity_to_level(severity: AlertSeverity) -> MetricLevel {
    match severity {
        AlertSeverity::Critical => MetricLevel::Crit,
        AlertSeverity::Warning => MetricLevel::Warn,
        AlertSeverity::Info | AlertSeverity::Unknown => MetricLevel::Ok,
    }
}

/// Worst tray level across the active (non-suppressed) alerts.
#[must_use]
pub(crate) fn worst_alert_level(alerts: &[Alert]) -> MetricLevel {
    alerts
        .iter()
        .filter(|a| a.state == AlertState::Active)
        .map(|a| severity_to_level(a.severity))
        .max()
        .unwrap_or(MetricLevel::Ok)
}

/// Active alerts whose fingerprint is absent from `prev`: the set that
/// should raise a fresh notification this cycle.
#[must_use]
pub(crate) fn newly_firing<'a, S: BuildHasher>(
    prev: &HashSet<String, S>,
    alerts: &'a [Alert],
) -> Vec<&'a Alert> {
    alerts
        .iter()
        .filter(|a| a.state == AlertState::Active && !prev.contains(&a.fingerprint))
        .collect()
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::panic,
    reason = "panicking on failure is standard in tests"
)]
pub(crate) mod tests {
    use std::collections::BTreeSet;
    use std::time::Duration;

    use super::*;
    use crate::config::WatchedNamespace;

    pub(crate) fn usage(cpu: f64, memory: f64, disk: f64) -> Usage {
        Usage {
            cpu_percent: cpu,
            memory_percent: memory,
            disk_percent: disk,
        }
    }

    pub(crate) fn host(name: &str, usage: Usage) -> ServerReport {
        ServerReport::Ssh {
            name: name.into(),
            health: Health::Online {
                metrics: HostMetrics { usage, net: None },
            },
        }
    }

    pub(crate) fn offline(name: &str) -> ServerReport {
        ServerReport::Ssh {
            name: name.into(),
            health: Health::Offline {
                error: "connection refused".to_string(),
                needs_login: false,
            },
        }
    }

    pub(crate) fn pod(name: &str, restarts: u32, usage: Option<Usage>) -> PodMetrics {
        PodMetrics {
            name: name.to_string(),
            workload: WorkloadRef {
                kind: "Pod".to_string(),
                name: name.to_string(),
            },
            status: Some(PodStatus::Running),
            restart_count: restarts,
            start_time: None,
            last_event: None,
            node: None,
            usage: usage.map(|usage| PodUsage {
                usage,
                used: Resources::default(),
                ceiling: Ceiling {
                    cpu: Bound {
                        amount: 0.0,
                        source: CeilingSource::Limit,
                    },
                    memory: Bound {
                        amount: 0,
                        source: CeilingSource::Limit,
                    },
                },
            }),
            net: None,
            volumes: Vec::new(),
        }
    }

    fn sampled(usage: Usage) -> ResourceUsage {
        ResourceUsage {
            usage,
            used: Resources::default(),
        }
    }

    /// A ready node with a metrics sample.
    pub(crate) fn node(name: &str, usage: Usage) -> NodeMetrics {
        NodeMetrics {
            name: name.to_string(),
            roles: Vec::new(),
            ready: true,
            unschedulable: false,
            problems: Vec::new(),
            kubelet_version: None,
            allocatable: None,
            usage: Some(sampled(usage)),
            disk: None,
        }
    }

    /// An online cluster without nodes, watching one namespace, `default`.
    pub(crate) fn cluster(name: &str, usage: Usage, pods: Option<Vec<PodMetrics>>) -> ServerReport {
        ServerReport::K8s {
            name: name.into(),
            health: Health::Online {
                metrics: ClusterMetrics {
                    capacity: Some(ClusterCapacity {
                        usage: sampled(usage),
                        net: None,
                        disk: Capacity::default(),
                        requested: None,
                        allocatable: Resources::default(),
                        nodes: Vec::new(),
                    }),
                    namespaces: vec![NamespaceMetrics {
                        name: "default".to_string(),
                        pods,
                        resources: None,
                    }],
                    auto_discover: false,
                    namespace_list_forbidden: false,
                },
            },
        }
    }

    pub(crate) fn metrics_mut(report: &mut ServerReport) -> &mut ClusterMetrics {
        match report {
            ServerReport::K8s {
                health: Health::Online { metrics },
                ..
            } => metrics,
            ServerReport::K8s { .. } | ServerReport::Ssh { .. } => {
                panic!("not an online cluster")
            }
        }
    }

    fn nodes_mut(report: &mut ServerReport) -> &mut Vec<NodeMetrics> {
        let capacity = metrics_mut(report).capacity.as_mut();
        &mut capacity.expect("cluster() reports capacity").nodes
    }

    #[test]
    fn hide_drops_only_pods_of_hidden_workloads_in_their_namespace() {
        let mut report = cluster(
            "prod",
            usage(0.0, 0.0, 0.0),
            Some(vec![pod("api-1", 0, None), pod("db-0", 0, None)]),
        );
        let metrics = metrics_mut(&mut report);
        metrics.namespaces.push(NamespaceMetrics {
            name: "s3".to_string(),
            pods: Some(vec![pod("api-1", 0, None)]),
            resources: None,
        });
        let api = metrics.namespaces[0].pods.as_ref().expect("pods")[0]
            .workload
            .clone();
        let target = K8sTarget {
            prometheus: None,
            auto_discover: None,
            name: "prod".into(),
            display_name: None,
            kubeconfig: None,
            context: "ctx".to_string(),
            namespaces: vec![
                WatchedNamespace {
                    name: "default".to_string(),
                    hidden: [api].into(),
                },
                WatchedNamespace {
                    name: "s3".to_string(),
                    hidden: BTreeSet::new(),
                },
            ],
        };

        metrics.hide(&target);

        let names: Vec<_> = metrics
            .pods()
            .map(|(ns, p)| format!("{ns}/{}", p.name))
            .collect();
        assert_eq!(names, ["default/db-0", "s3/api-1"]);

        metrics.namespaces[0].pods = None;
        metrics.hide(&target);
        assert!(
            metrics.namespaces[0].pods.is_none(),
            "a failed listing stays failed"
        );

        let mut unwatched = target;
        unwatched.namespaces.retain(|ns| ns.name != "s3");
        metrics.hide(&unwatched);
        let names: Vec<&str> = metrics.namespaces.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["default"], "unwatched mid-poll");
    }

    #[test]
    fn online_host_serializes_flat_status_and_metrics() {
        let json = serde_json::to_value(host("web-1", usage(42.5, 61.3, 78.0))).expect("json");

        assert_eq!(json["kind"], "ssh");
        assert_eq!(json["name"], "web-1");
        assert_eq!(json["status"], "online");
        assert_eq!(json["metrics"]["cpu_percent"], 42.5);
        assert_eq!(json["metrics"]["memory_percent"], 61.3);
        assert_eq!(json["metrics"]["disk_percent"], 78.0);
        assert!(json["metrics"]["net"].is_null());
        assert!(json.get("error").is_none());
    }

    #[test]
    fn offline_server_carries_only_its_error() {
        let json = serde_json::to_value(offline("bastion")).expect("json");

        assert_eq!(json["kind"], "ssh");
        assert_eq!(json["status"], "offline");
        assert_eq!(json["error"], "connection refused");
        assert!(json.get("metrics").is_none());
    }

    #[test]
    fn cluster_serializes_namespaces_with_pods_or_null() {
        let listed = cluster("prod", Usage::default(), Some(vec![pod("web", 2, None)]));
        let json = serde_json::to_value(listed).expect("json");
        assert_eq!(json["kind"], "k8s");
        let namespace = &json["metrics"]["namespaces"][0];
        assert_eq!(namespace["name"], "default");
        assert_eq!(namespace["pods"][0]["name"], "web");
        assert_eq!(namespace["pods"][0]["status"], "Running");
        assert_eq!(namespace["pods"][0]["restart_count"], 2);
        assert!(namespace["pods"][0]["usage"].is_null());
        assert!(json["metrics"]["requested"].is_null());

        let failed = cluster("prod", Usage::default(), None);
        let json = serde_json::to_value(failed).expect("json");
        assert!(json["metrics"]["namespaces"][0]["pods"].is_null());
    }

    #[test]
    fn cluster_without_node_access_reports_pods_but_no_totals() {
        // A namespace-scoped account: the UI tells "no node access" apart
        // from "zero nodes" by the missing keys, and the notifier must not
        // see a 0% total for the cluster.
        let hot_pod = pod("web", 0, Some(usage(95.0, 0.0, 0.0)));
        let mut report = cluster("prod", Usage::default(), Some(vec![hot_pod]));
        metrics_mut(&mut report).capacity = None;

        let json = serde_json::to_value(&report).expect("json");
        assert!(json["metrics"].get("nodes").is_none());
        assert!(json["metrics"].get("cpu_percent").is_none());
        assert!(json["metrics"].get("disk").is_none());
        assert_eq!(json["metrics"]["namespaces"][0]["pods"][0]["name"], "web");

        let reports = [report];
        let labels: Vec<String> = online_usage(&reports).map(|(label, _)| label).collect();
        assert_eq!(labels, ["prod/default/web"]);
    }

    #[test]
    fn node_serializes_flat_usage_and_kubernetes_problem_names() {
        let mut node = node("hp-07", usage(12.0, 39.0, 88.0));
        node.problems = vec![NodeProblem::DiskPressure, NodeProblem::PidPressure];
        node.usage = node.usage.map(|u| ResourceUsage {
            used: Resources {
                cpu_millicores: 6720.0,
                memory_bytes: 64,
            },
            ..u
        });

        let json = serde_json::to_value(&node).expect("json");

        assert_eq!(json["usage"]["disk_percent"], 88.0);
        assert_eq!(json["usage"]["cpu_millicores"], 6720.0);
        assert_eq!(json["usage"]["memory_bytes"], 64);
        assert_eq!(
            json["problems"],
            serde_json::json!(["DiskPressure", "PIDPressure"])
        );
    }

    #[test]
    fn pod_status_uses_kubernetes_spelling() {
        let json = serde_json::to_value([PodStatus::OomKilled, PodStatus::CrashLoopBackOff])
            .expect("json");
        assert_eq!(json, serde_json::json!(["OOMKilled", "CrashLoopBackOff"]));
    }

    #[test]
    fn classify_level_thresholds() {
        assert_eq!(classify_level(59.9), MetricLevel::Ok);
        assert_eq!(classify_level(60.0), MetricLevel::Warn);
        assert_eq!(classify_level(84.9), MetricLevel::Warn);
        assert_eq!(classify_level(85.0), MetricLevel::Crit);
    }

    #[test]
    fn worst_level_covers_hosts_clusters_pods_and_offline() {
        assert_eq!(worst_level(&[]), MetricLevel::Ok);
        assert_eq!(
            worst_level(&[host("a", usage(10.0, 70.0, 0.0))]),
            MetricLevel::Warn
        );
        assert_eq!(
            worst_level(&[host("a", usage(10.0, 70.0, 0.0)), offline("b")]),
            MetricLevel::Crit
        );

        let hot_pod = pod("web", 0, Some(usage(95.0, 0.0, 0.0)));
        let reports = [cluster(
            "prod",
            usage(10.0, 10.0, 10.0),
            Some(vec![hot_pod]),
        )];
        assert_eq!(worst_level(&reports), MetricLevel::Crit);
    }

    #[test]
    fn online_usage_labels_nodes_and_pods_with_their_cluster() {
        let mut report = cluster(
            "prod",
            Usage::default(),
            Some(vec![
                pod("web", 0, Some(Usage::default())),
                pod("idle", 0, None),
            ]),
        );
        let nodes = nodes_mut(&mut report);
        *nodes = vec![node("n1", usage(1.0, 1.0, 95.0))];
        let mut unsampled = node("n2", Usage::default());
        unsampled.usage = None;
        nodes.push(unsampled);
        let reports = [report];

        let labels: Vec<String> = online_usage(&reports).map(|(label, _)| label).collect();

        assert_eq!(labels, ["prod", "prod node n1", "prod/default/web"]);
        assert_eq!(worst_level(&reports), MetricLevel::Crit, "a full node disk");

        let [mut single] = reports;
        nodes_mut(&mut single).truncate(1);
        let labels: Vec<String> = online_usage(std::slice::from_ref(&single))
            .map(|(label, _)| label)
            .collect();
        assert_eq!(
            labels,
            ["prod", "prod/default/web"],
            "a lone node is the cluster total"
        );
    }

    #[test]
    fn a_full_disk_counts_without_a_metrics_sample() {
        let full = Capacity {
            used_bytes: 95,
            capacity_bytes: 100,
        };
        let mut db = pod("db-0", 0, None);
        db.volumes = vec![PodVolume {
            claim: "data-db-0".to_string(),
            usage: Some(full),
        }];
        let reports = [cluster("prod", Usage::default(), Some(vec![db]))];
        assert_eq!(worst_level(&reports), MetricLevel::Crit, "a pod's volume");
        let labels: Vec<String> = online_usage(&reports).map(|(label, _)| label).collect();
        assert_eq!(labels, ["prod", "prod/default/db-0"]);

        let mut report = cluster("prod", Usage::default(), None);
        let mut unsampled = node("n1", Usage::default());
        unsampled.usage = None;
        unsampled.disk = Some(full);
        *nodes_mut(&mut report) = vec![unsampled, node("n2", Usage::default())];
        assert_eq!(worst_level(&[report]), MetricLevel::Crit, "a node's disk");
    }

    #[test]
    fn worst_level_counts_offline_unhealthy_nodes_and_failing_pods() {
        assert_eq!(worst_level(&[offline("down")]), MetricLevel::Crit);

        let mut not_ready_cluster = cluster("prod", Usage::default(), Some(vec![]));
        let mut bad_node = node("n1", Usage::default());
        bad_node.ready = false;
        nodes_mut(&mut not_ready_cluster).push(bad_node);
        assert_eq!(worst_level(&[not_ready_cluster]), MetricLevel::Crit);

        let mut pressured = cluster("prod", Usage::default(), Some(vec![]));
        let mut p_node = node("n1", Usage::default());
        p_node.problems = vec![NodeProblem::DiskPressure];
        nodes_mut(&mut pressured).push(p_node);
        assert_eq!(worst_level(&[pressured]), MetricLevel::Crit);

        let mut crashing = pod("api-1", 0, None);
        crashing.status = Some(PodStatus::CrashLoopBackOff);
        assert_eq!(
            worst_level(&[cluster("prod", Usage::default(), Some(vec![crashing]))]),
            MetricLevel::Crit
        );

        let mut pending = pod("api-2", 0, None);
        pending.status = Some(PodStatus::Pending);
        assert_eq!(
            worst_level(&[cluster("prod", Usage::default(), Some(vec![pending]))]),
            MetricLevel::Warn
        );
    }

    #[test]
    fn net_rate_from_two_samples() {
        let prev = NetSample {
            rx_bytes: 1_000,
            tx_bytes: 5_000,
            at: Duration::ZERO,
        };
        let now = NetSample {
            rx_bytes: 3_000,
            tx_bytes: 4_000,
            at: Duration::from_secs(2),
        };

        assert_eq!(
            now.rate_since(&prev),
            Some(NetRate {
                rx_bytes_per_sec: 1_000,
                tx_bytes_per_sec: 0,
            })
        );
        assert_eq!(prev.rate_since(&prev), None, "zero elapsed time");
        assert_eq!(prev.rate_since(&now), None, "clock order reversed");
    }

    #[test]
    fn capacity_percent_handles_zero() {
        let full = Capacity {
            used_bytes: 50,
            capacity_bytes: 200,
        };
        assert!((full.percent() - 25.0).abs() < f64::EPSILON);
        assert!(Capacity::default().percent().abs() < f64::EPSILON);
    }

    #[test]
    fn severity_from_label_parses_known_values() {
        assert_eq!(
            AlertSeverity::from_label(Some("critical")),
            AlertSeverity::Critical
        );
        assert_eq!(
            AlertSeverity::from_label(Some("warning")),
            AlertSeverity::Warning
        );
        assert_eq!(AlertSeverity::from_label(Some("info")), AlertSeverity::Info);
        assert_eq!(
            AlertSeverity::from_label(Some("CRITICAL")),
            AlertSeverity::Critical
        );
        assert_eq!(
            AlertSeverity::from_label(Some("page")),
            AlertSeverity::Unknown
        );
        assert_eq!(AlertSeverity::from_label(None), AlertSeverity::Unknown);
    }

    #[test]
    fn severity_to_level_maps_to_tray_levels() {
        assert_eq!(
            severity_to_level(AlertSeverity::Critical),
            MetricLevel::Crit
        );
        assert_eq!(severity_to_level(AlertSeverity::Warning), MetricLevel::Warn);
        assert_eq!(severity_to_level(AlertSeverity::Info), MetricLevel::Ok);
        assert_eq!(severity_to_level(AlertSeverity::Unknown), MetricLevel::Ok);
    }

    pub(crate) fn make_alert(
        fingerprint: &str,
        severity: AlertSeverity,
        state: AlertState,
    ) -> Alert {
        Alert {
            fingerprint: fingerprint.to_string(),
            name: "Test".to_string(),
            severity,
            state,
            summary: String::new(),
            description: String::new(),
            starts_at: String::new(),
            labels: BTreeMap::new(),
            generator_url: None,
        }
    }

    #[test]
    fn worst_alert_level_ignores_suppressed() {
        assert_eq!(worst_alert_level(&[]), MetricLevel::Ok);
        let alerts = [
            make_alert("a", AlertSeverity::Warning, AlertState::Active),
            make_alert("b", AlertSeverity::Critical, AlertState::Suppressed),
        ];
        assert_eq!(worst_alert_level(&alerts), MetricLevel::Warn);
    }

    #[test]
    fn newly_firing_returns_only_new_active_alerts() {
        let prev: HashSet<String> = HashSet::from(["known".to_string()]);
        let alerts = vec![
            make_alert("known", AlertSeverity::Critical, AlertState::Active),
            make_alert("fresh", AlertSeverity::Warning, AlertState::Active),
            make_alert("muted", AlertSeverity::Critical, AlertState::Suppressed),
        ];
        let fired: Vec<&str> = newly_firing(&prev, &alerts)
            .iter()
            .map(|a| a.fingerprint.as_str())
            .collect();
        assert_eq!(fired, vec!["fresh"]);
    }

    #[test]
    fn alert_serializes_enums_lowercase() {
        let alert = make_alert("fp", AlertSeverity::Critical, AlertState::Active);
        let json = serde_json::to_value(&alert).expect("serialize");
        assert_eq!(json["severity"], "critical");
        assert_eq!(json["state"], "active");
    }

    #[test]
    fn worst_level_matches_online_usage_across_all_shapes() {
        let from_online_usage = |reports: &[ServerReport]| {
            online_usage(reports)
                .flat_map(|(_, u)| u.levels())
                .max()
                .unwrap_or(MetricLevel::Ok)
        };

        // Single-node cluster: lone node is excluded (total stands for it).
        let mut single_node = cluster("one", usage(10.0, 10.0, 10.0), Some(vec![]));
        nodes_mut(&mut single_node).push(node("n1", usage(95.0, 10.0, 10.0)));

        // Multi-node cluster: individual hot node raises the level.
        let mut multi_node = cluster("two", usage(10.0, 10.0, 10.0), Some(vec![]));
        nodes_mut(&mut multi_node).extend([
            node("n1", usage(10.0, 10.0, 10.0)),
            node("n2", usage(70.0, 10.0, 10.0)),
        ]);

        // Namespace-scoped cluster (`capacity: None`) with a hot pod.
        let mut ns_only = cluster(
            "ns",
            usage(0.0, 0.0, 0.0),
            Some(vec![pod("hot", 0, Some(usage(88.0, 10.0, 0.0)))]),
        );
        metrics_mut(&mut ns_only).capacity = None;

        // NaN usage must stay Ok on both paths.
        let nan_host = host("nan", usage(f64::NAN, 10.0, 10.0));

        let cases: [Vec<ServerReport>; 5] = [
            vec![],
            vec![single_node],
            vec![multi_node],
            vec![ns_only],
            vec![nan_host, host("ok", usage(20.0, 30.0, 40.0))],
        ];
        for reports in cases {
            assert_eq!(worst_level(&reports), from_online_usage(&reports));
        }
    }
}
