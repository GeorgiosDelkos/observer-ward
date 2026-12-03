//! Kubernetes Metrics API + kubelet stats collection.
//!
//! One backend per cluster. Nodes, node metrics and kubelet stats are read
//! once per poll and reported both per node and as cluster totals; pods,
//! events and Jobs are read for each watched namespace over the same
//! connection. Credentials that may not list nodes (a namespace-scoped
//! account) get the namespaces alone.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use k8s_openapi::api::core::v1::{Namespace, Node, Pod};
use kube::Client;
use kube::api::{Api, ListParams};
use kube::config::Kubeconfig;
use tokio::sync::Semaphore;
use tokio::task::{JoinError, JoinSet};

use crate::config::{K8sTarget, PrometheusService};
use crate::metrics::{
    ClusterCapacity, ClusterMetrics, NamespaceMetrics, NamespaceResources, NetRate, NetSample,
    NodeMetrics, PodMetrics, Requested, ResourceUsage, Resources, Usage,
};

mod discover;
mod error;
mod events;
mod exec_auth;
mod figures;
mod jobs;
mod kubeconfig;
mod metrics_api;
mod nodes;
mod pods;
mod prometheus;
mod quantity;
mod requests;
mod resources;
mod stats;

pub(crate) use error::K8sError;
pub(crate) use exec_auth::{login, stderr_summary};
pub(crate) use kubeconfig::{KubeconfigSummary, inspect, validate_server};

use events::fetch_pod_events;
use figures::{HostFigures, NamespaceFigures, PvcUsage, rates_since};
use jobs::{JobList, JobOwners, list_job_owners};
use metrics_api::{NodeMetrics as NodeMetricsSample, PodMetrics as PodMetricsSample};
use nodes::{node_metrics, node_totals};
use pods::pvc_by_pod;
use pods::{PodContext, assemble_pods, jobs_of};
use quantity::{parse_cpu_quantity, parse_memory_quantity};
use requests::{RequestList, list_requests};
use stats::{
    ClusterTotals, StatsList, StatsSummary, cluster_totals, extract_pod_network, extract_pod_pvc,
    fetch_all_node_stats, node_disks,
};

const KUBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const KUBE_READ_TIMEOUT: Duration = Duration::from_secs(20);

/// Maximum number of namespaces polled concurrently per cluster so clusters
/// with dozens of auto-discovered namespaces stay lightweight on sockets and
/// API server load.
const MAX_CONCURRENT_NAMESPACES: usize = 8;

/// Per-namespace budget for listing pods and pod metrics.
const PODS_BUDGET: Duration = Duration::from_secs(8);

/// Auto-discovery state for an in-cluster Prometheus service under the current
/// client. Reset whenever the client is rebuilt or the user edits `prometheus`.
#[derive(Debug, Default)]
enum PrometheusDiscovery {
    #[default]
    Pending,
    Found(PrometheusService),
    None,
}

/// CPU (fractional cores) and memory (bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct CpuMem {
    cpu: f64,
    mem: u64,
}

impl CpuMem {
    fn resources(self) -> Resources {
        Resources {
            cpu_millicores: self.cpu * 1000.0,
            memory_bytes: self.mem,
        }
    }

    /// The larger of `self` and `other`, per resource.
    fn max(self, other: Self) -> Self {
        Self {
            cpu: self.cpu.max(other.cpu),
            mem: self.mem.max(other.mem),
        }
    }
}

impl std::iter::Sum for CpuMem {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::default(), |total, next| Self {
            cpu: total.cpu + next.cpu,
            mem: total.mem.saturating_add(next.mem),
        })
    }
}

/// Kubernetes backend for one cluster: node totals and per-node reports,
/// plus one card per pod in each watched namespace.
pub(crate) struct K8sBackend {
    target: K8sTarget,
    client: Option<Client>,
    prev_net: Option<NetSample>,
    /// Keyed by namespace name; only watched namespaces are kept.
    namespaces: HashMap<String, NamespaceState>,
    /// What the current client was refused; cleared when the client is
    /// rebuilt, since new credentials may be allowed more.
    refused: Refusals,
    /// The last Prometheus query failed and that was logged; cleared by the
    /// next success, so a lasting failure is logged once.
    prometheus_failing: bool,
    /// The context's user runs a kubeconfig exec credential plugin. Set
    /// when connecting, before the plugin first runs, so a poll that times
    /// out while the plugin waits can still be told apart.
    credential_plugin: bool,
    /// Default namespace configured on the kubeconfig context, used as a
    /// fallback seed when cluster-wide namespace listing is forbidden.
    context_namespace: Option<String>,
    /// Auto-discovered Prometheus service for exec-auth / `auto_discover`
    /// clusters when `target.prometheus` is unset and kubelet stats are
    /// forbidden.
    discovered_prometheus: PrometheusDiscovery,
}

/// Cluster-wide reads the current client was refused, packed into a bitmask.
#[derive(Debug, Default)]
struct Refusals(u8);

impl Refusals {
    /// Listing pods in all namespaces; not retried until reconnect.
    const REQUESTS: u8 = 1 << 0;
    /// Listing nodes, which was logged. Unlike the others the node list is
    /// still requested every poll: with nothing else required, it is what
    /// notices expired credentials or an unreachable cluster, since failed
    /// namespace listings only degrade.
    const NODES: u8 = 1 << 1;
    /// Kubelet stats on every node (no `nodes/proxy`); not retried until
    /// reconnect.
    const STATS: u8 = 1 << 2;
    /// Cluster-wide `list namespaces` for auto-discovery; not retried until
    /// reconnect.
    const NAMESPACES: u8 = 1 << 3;
    /// Cluster-wide `metrics.k8s.io/nodes`; not retried until reconnect.
    const NODE_METRICS: u8 = 1 << 4;

    fn has(&self, bit: u8) -> bool {
        self.0 & bit != 0
    }

    fn set(&mut self, bit: u8) {
        self.0 |= bit;
    }

    fn clear(&mut self, bit: u8) {
        self.0 &= !bit;
    }
}

/// Per-namespace reads refused (`403`/`404`) under the current client, packed
/// into a bitmask. Reset on reconnect.
#[derive(Debug, Clone, Copy, Default)]
struct NamespaceRefusals(u8);

impl NamespaceRefusals {
    const JOBS: u8 = 1 << 0;
    /// Listing pods returned `403 Forbidden`; skips pod & event fetches for
    /// this namespace until reconnect while still reading allowed resources.
    const PODS: u8 = 1 << 1;
    /// `metrics.k8s.io/pods` returned `403`/`404`; pods are still listed with
    /// `usage: None`.
    const POD_METRICS: u8 = 1 << 2;
    /// Listing pod events returned `403 Forbidden`.
    const EVENTS: u8 = 1 << 3;
    /// Both pods and all auxiliary resource kinds were refused/unreadable in
    /// auto-discover mode; skips the entire namespace until reconnect.
    const NAMESPACE: u8 = 1 << 4;

    fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }

    fn set(&mut self, bit: u8) {
        self.0 |= bit;
    }
}

/// What a backend remembers about one watched namespace between polls.
#[derive(Default)]
struct NamespaceState {
    prev_pod_net: HashMap<String, NetSample>,
    /// From the last Job list, kept until a Job with pods is missing from it.
    job_owners: JobOwners,
    /// Per-namespace pod/event/job/metrics refusals under the current client.
    refused: NamespaceRefusals,
    /// Auxiliary resource kinds refused in this namespace.
    resources_refused: resources::ResourceRefusals,
}

/// Where a poll's disk, network and PVC figures came from, before they are
/// turned into [`HostFigures`].
enum HostSource {
    Prometheus(prometheus::Reading),
    Kubelet(StatsList),
    /// No Prometheus is set and kubelet stats are refused or have no nodes.
    Unavailable,
}

/// Outcome of listing pods (and optionally pod metrics) for one namespace.
enum PodListing {
    Listed {
        samples: Vec<PodMetricsSample>,
        specs: Vec<Pod>,
        metrics_forbidden: bool,
    },
    /// Listing pods itself returned `403 Forbidden`.
    Forbidden,
    Failed(K8sError),
}

/// One namespace's pod listing, events, and optional auxiliary resources, read
/// concurrently with the other namespaces.
struct NamespaceListing {
    name: String,
    pods: PodListing,
    events: HashMap<String, String>,
    events_forbidden: bool,
    resources: Option<NamespaceResources>,
    resources_refused: resources::ResourceRefusals,
}

/// Per-namespace flags passed into concurrent namespace fetch tasks.
#[derive(Clone, Copy, Default)]
struct NamespaceFetchOpts {
    refused: NamespaceRefusals,
    collect_resources: bool,
    resources_refused: resources::ResourceRefusals,
}

impl K8sBackend {
    pub(crate) fn new(target: K8sTarget) -> Self {
        Self {
            target,
            client: None,
            prev_net: None,
            namespaces: HashMap::new(),
            refused: Refusals::default(),
            prometheus_failing: false,
            credential_plugin: false,
            context_namespace: None,
            discovered_prometheus: PrometheusDiscovery::Pending,
        }
    }

    /// Take an edited target for the same cluster (see
    /// [`K8sTarget::same_connection`]): watched namespaces, hidden
    /// workloads and the Prometheus service may change without a new
    /// connection. A new Prometheus service starts afresh: its failures are
    /// logged again, and kubelet stats are tried again when it is cleared.
    pub(crate) fn set_target(&mut self, target: K8sTarget) {
        if target.prometheus != self.target.prometheus {
            self.prometheus_failing = false;
            self.refused.clear(Refusals::STATS);
            self.discovered_prometheus = PrometheusDiscovery::Pending;
        }
        self.target = target;
    }

    pub(crate) fn target(&self) -> &K8sTarget {
        &self.target
    }

    /// Whether the cluster's credentials come from an exec plugin, which may
    /// be waiting for a sign-in when a poll times out.
    pub(crate) fn uses_credential_plugin(&self) -> bool {
        self.credential_plugin
    }

    /// Whether this cluster automatically discovers all accessible namespaces,
    /// in-cluster Prometheus, and auxiliary namespace resources. Explicit
    /// config (`Some(true)` / `Some(false)`) always wins; `None` defaults to
    /// `true` for exec-auth (`OpenBao` / `kubectl-bao`) clusters.
    fn auto_discover_enabled(&self) -> bool {
        self.target.auto_discover.unwrap_or(self.credential_plugin)
    }

    /// Collect node reports, cluster totals and pod cards. Any failure
    /// drops the client so the next poll rebuilds it from the kubeconfig
    /// (picking up refreshed credentials).
    ///
    /// # Errors
    ///
    /// [`K8sError`] if the client cannot be built, listing nodes fails
    /// other than by a refusal, or listing node metrics fails other than by
    /// `403`/`404`. Pod, event, Job and request listing failures only degrade
    /// the result.
    pub(crate) async fn collect(&mut self) -> Result<ClusterMetrics, K8sError> {
        let client = if let Some(client) = &self.client {
            client.clone()
        } else {
            // New credentials may be allowed what the old ones were not.
            self.refused = Refusals::default();
            self.discovered_prometheus = PrometheusDiscovery::Pending;
            for state in self.namespaces.values_mut() {
                state.refused = NamespaceRefusals::default();
                state.resources_refused = resources::ResourceRefusals::default();
            }
            let kubeconfig = load_kubeconfig(self.target.kubeconfig.clone()).await?;
            self.credential_plugin = exec_auth::uses_plugin(&kubeconfig, &self.target.context);
            self.context_namespace =
                kubeconfig::context_namespace(&kubeconfig, &self.target.context);
            build_client(kubeconfig, &self.target.context).await?
        };
        let result = self
            .collect_with(&client)
            .await
            .map_err(exec_auth::plugin_failure);
        self.client = result.is_ok().then_some(client);
        result
    }

    async fn collect_with(&mut self, client: &Client) -> Result<ClusterMetrics, K8sError> {
        let auto_discover = self.auto_discover_enabled();
        let watched = self.resolve_watched_namespaces(client, auto_discover).await;

        let Some(nodes) = self.read_nodes(client).await? else {
            self.maybe_discover_prometheus(client, &watched, true).await;
            let fetch_opts = self.namespace_fetch_opts(&watched, auto_discover);
            let (listings, source) = tokio::join!(
                fetch_namespaces(client, &watched, &fetch_opts),
                self.fetch_host(client, &[], &watched),
            );
            let figures = self.host_figures(source, &watched);
            let namespaces = self
                .namespace_reports(client, listings, &figures, &[], auto_discover)
                .await;
            return Ok(ClusterMetrics {
                capacity: None,
                namespaces,
                auto_discover,
                namespace_list_forbidden: auto_discover && self.refused.has(Refusals::NAMESPACES),
            });
        };

        if self.refused.has(Refusals::STATS) {
            self.maybe_discover_prometheus(client, &watched, false)
                .await;
        }
        let fetch_opts = self.namespace_fetch_opts(&watched, auto_discover);
        let skip_node_metrics = self.refused.has(Refusals::NODE_METRICS);
        let (mut source, node_usage, requests, listings) = tokio::join!(
            self.fetch_host(client, &nodes, &watched),
            fetch_node_usage(client, skip_node_metrics),
            self.read_requests(client),
            fetch_namespaces(client, &watched, &fetch_opts),
        );
        let node_usage = self.resolve_node_usage(node_usage)?;
        // When kubelet stats were just refused for the first time in
        // auto-discover mode, probe for an in-cluster Prometheus immediately
        // so this poll already gets disk/network/PVC figures.
        if matches!(source, HostSource::Kubelet(StatsList::Forbidden))
            && auto_discover
            && self.target.prometheus.is_none()
        {
            self.refused.set(Refusals::STATS);
            if let Some(service) = self
                .maybe_discover_prometheus(client, &watched, false)
                .await
            {
                let names: Vec<String> = nodes
                    .iter()
                    .filter_map(|n| n.metadata.name.clone())
                    .collect();
                source = HostSource::Prometheus(
                    prometheus::host_figures(client, &service, &names, &watched).await,
                );
            }
        }
        let figures = self.host_figures(source, &watched);
        let nodes = node_metrics(&nodes, &node_usage, &figures.node_disks);
        let totals = node_totals(&nodes);
        let namespaces = self
            .namespace_reports(client, listings, &figures, &nodes, auto_discover)
            .await;

        let disk = figures.cluster_disk();
        let capacity = ClusterCapacity {
            usage: ResourceUsage {
                usage: Usage {
                    disk_percent: disk.percent(),
                    ..totals.usage
                },
                used: totals.used,
            },
            net: figures.cluster_net,
            disk,
            requested: self.requested(requests, &totals.allocatable),
            nodes,
        };
        Ok(ClusterMetrics {
            capacity: Some(capacity),
            namespaces,
            auto_discover,
            namespace_list_forbidden: auto_discover && self.refused.has(Refusals::NAMESPACES),
        })
    }

    fn resolve_node_usage(
        &mut self,
        outcome: NodeMetricsList,
    ) -> Result<HashMap<String, CpuMem>, K8sError> {
        match outcome {
            NodeMetricsList::Listed(map) => Ok(map),
            NodeMetricsList::Forbidden => {
                if !self.refused.has(Refusals::NODE_METRICS) {
                    tracing::warn!(
                        "node metrics unavailable for {} (metrics.k8s.io/nodes): \
                         showing nodes without CPU/memory samples",
                        self.target.name
                    );
                    self.refused.set(Refusals::NODE_METRICS);
                }
                Ok(HashMap::new())
            }
            NodeMetricsList::Failed(e) => Err(e),
        }
    }

    /// Namespaces to poll this cycle: configured ones in manual mode, or every
    /// accessible namespace (excluding ones already refused with `403`) in
    /// auto-discover mode.
    async fn resolve_watched_namespaces(
        &mut self,
        client: &Client,
        auto_discover: bool,
    ) -> Vec<String> {
        let configured: Vec<String> = self
            .target
            .namespaces
            .iter()
            .map(|ns| ns.name.clone())
            .collect();
        if !auto_discover {
            return configured;
        }

        let forbidden: HashSet<String> = self
            .namespaces
            .iter()
            .filter(|(_, state)| state.refused.has(NamespaceRefusals::NAMESPACE))
            .map(|(name, _)| name.clone())
            .collect();

        let discovered = if self.refused.has(Refusals::NAMESPACES) {
            Vec::new()
        } else {
            match discover::discover_namespaces(client).await {
                discover::NamespaceDiscovery::Listed(names) => names,
                discover::NamespaceDiscovery::Forbidden => {
                    tracing::warn!(
                        "no permission to list namespaces of {}: watching configured/default namespaces",
                        self.target.name
                    );
                    self.refused.set(Refusals::NAMESPACES);
                    Vec::new()
                }
                discover::NamespaceDiscovery::Failed => self
                    .namespaces
                    .iter()
                    .filter(|(_, state)| !state.refused.has(NamespaceRefusals::NAMESPACE))
                    .map(|(name, _)| name.clone())
                    .collect(),
            }
        };

        discover::merge_namespace_names(
            &discovered,
            &configured,
            self.context_namespace.as_deref(),
            &forbidden,
        )
    }

    fn namespace_fetch_opts(
        &self,
        watched: &[String],
        collect_resources: bool,
    ) -> Vec<NamespaceFetchOpts> {
        watched
            .iter()
            .map(|ns| {
                let state = self.namespaces.get(ns);
                NamespaceFetchOpts {
                    refused: state.map_or_default(|s| s.refused),
                    collect_resources,
                    resources_refused: state.map_or_default(|s| s.resources_refused),
                }
            })
            .collect()
    }

    /// Run in-cluster Prometheus discovery at most once per client when
    /// auto-discovery is active and no explicit Prometheus is configured.
    async fn maybe_discover_prometheus(
        &mut self,
        client: &Client,
        watched: &[String],
        nodes_forbidden: bool,
    ) -> Option<PrometheusService> {
        if !self.auto_discover_enabled() || self.target.prometheus.is_some() {
            return None;
        }
        if !nodes_forbidden && !self.refused.has(Refusals::STATS) {
            return None;
        }
        match &self.discovered_prometheus {
            PrometheusDiscovery::Found(service) => Some(service.clone()),
            PrometheusDiscovery::None => None,
            PrometheusDiscovery::Pending => {
                let found = discover::discover_prometheus(client, watched).await;
                self.discovered_prometheus = match &found {
                    Some(service) => PrometheusDiscovery::Found(service.clone()),
                    None => PrometheusDiscovery::None,
                };
                found
            }
        }
    }

    fn active_prometheus(&self) -> Option<&PrometheusService> {
        self.target
            .prometheus
            .as_ref()
            .or(match &self.discovered_prometheus {
                PrometheusDiscovery::Found(service) => Some(service),
                PrometheusDiscovery::Pending | PrometheusDiscovery::None => None,
            })
    }

    /// Read disk, network and PVC figures from where the target says:
    /// explicit or auto-discovered Prometheus when present, else kubelet stats
    /// of `nodes` unless those were refused before.
    async fn fetch_host(&self, client: &Client, nodes: &[Node], watched: &[String]) -> HostSource {
        if let Some(service) = self.active_prometheus() {
            let names: Vec<String> = nodes
                .iter()
                .filter_map(|n| n.metadata.name.clone())
                .collect();
            let reading = prometheus::host_figures(client, service, &names, watched).await;
            return HostSource::Prometheus(reading);
        }
        if self.refused.has(Refusals::STATS) || nodes.is_empty() {
            return HostSource::Unavailable;
        }
        HostSource::Kubelet(fetch_all_node_stats(client, nodes).await)
    }

    /// Turn what [`Self::fetch_host`] read into this poll's figures: rates
    /// from kubelet counters against the last poll's, and a refusal or a
    /// Prometheus failure logged once. Kubelet counters are dropped on any
    /// other source, so a later kubelet poll does not average over the gap.
    fn host_figures(&mut self, source: HostSource, watched: &[String]) -> HostFigures {
        if !matches!(source, HostSource::Kubelet(StatsList::Summaries(_))) {
            self.prev_net = None;
            for state in self.namespaces.values_mut() {
                state.prev_pod_net.clear();
            }
        }
        match source {
            HostSource::Prometheus(prometheus::Reading { figures, failure }) => {
                match failure {
                    None => self.prometheus_failing = false,
                    Some(e) => {
                        // If an auto-discovered Prometheus disappears (404/403),
                        // re-discover on the next poll instead of sticking to it.
                        if self.target.prometheus.is_none()
                            && matches!(
                                &e,
                                K8sError::QueryPrometheus { source, .. }
                                    if matches!(&**source, kube::Error::Api(s) if s.is_not_found() || s.is_forbidden())
                            )
                        {
                            self.discovered_prometheus = PrometheusDiscovery::Pending;
                        }
                        if !self.prometheus_failing {
                            tracing::warn!(
                                "missing disk or network figures for {}: {}",
                                self.target.name,
                                crate::error::error_chain(&e)
                            );
                            self.prometheus_failing = true;
                        }
                    }
                }
                figures
            }
            HostSource::Kubelet(StatsList::Summaries(stats)) => {
                self.kubelet_figures(&stats, watched)
            }
            HostSource::Kubelet(StatsList::Forbidden) => {
                tracing::warn!(
                    "no permission to read kubelet stats of {} (nodes/proxy): disk and network \
                     figures need a Prometheus service set for the cluster",
                    self.target.name
                );
                self.refused.set(Refusals::STATS);
                HostFigures::default()
            }
            HostSource::Unavailable => HostFigures::default(),
        }
    }

    /// Figures from kubelet stats. Network counters become rates against
    /// the previous poll's counters, which are kept for the next one.
    fn kubelet_figures(&mut self, stats: &[StatsSummary], watched: &[String]) -> HostFigures {
        let mut figures = HostFigures {
            node_disks: node_disks(stats),
            cluster_net: self.net_rate(&cluster_totals(stats)),
            namespaces: HashMap::new(),
        };
        let now = Instant::now();
        for namespace in watched {
            let samples = extract_pod_network(stats, namespace, now);
            let state = self.namespaces.entry(namespace.clone()).or_default();
            let pod_net = rates_since(&samples, &state.prev_pod_net);
            state.prev_pod_net = samples;
            figures.namespaces.insert(
                namespace.clone(),
                NamespaceFigures {
                    pod_net,
                    pvc: PvcUsage::ByPod(extract_pod_pvc(stats, namespace)),
                },
            );
        }
        figures
    }

    /// The cluster's nodes, or `None` when listing them is refused. A
    /// refusal is logged once per client.
    async fn read_nodes(&mut self, client: &Client) -> Result<Option<Vec<Node>>, K8sError> {
        let nodes_api: Api<Node> = Api::all(client.clone());
        match nodes_api.list(&ListParams::default()).await {
            Ok(nodes) => Ok(Some(nodes.items)),
            Err(kube::Error::Api(status)) if status.is_forbidden() => {
                if !self.refused.has(Refusals::NODES) {
                    tracing::warn!(
                        "no permission to list nodes of {}: showing its namespaces only",
                        self.target.name
                    );
                    self.refused.set(Refusals::NODES);
                }
                Ok(None)
            }
            Err(source) => Err(K8sError::ListNodes(Box::new(source))),
        }
    }

    /// One report per accessible listing, in listing order. Forgets namespaces
    /// no longer watched (keeping `pods_forbidden` markers in auto-discover
    /// mode so refused namespaces are not re-queried until reconnect) and
    /// refreshes Job owners first, so hidden cron job runs are matched.
    async fn namespace_reports(
        &mut self,
        client: &Client,
        listings: Vec<NamespaceListing>,
        figures: &HostFigures,
        nodes: &[NodeMetrics],
        auto_discover: bool,
    ) -> Vec<NamespaceMetrics> {
        self.namespaces.retain(|name, state| {
            (auto_discover && state.refused.has(NamespaceRefusals::NAMESPACE))
                || listings.iter().any(|listing| listing.name == *name)
        });
        self.resolve_jobs(client, &listings).await;
        listings
            .into_iter()
            .filter_map(|listing| self.namespace_metrics(listing, figures, nodes, auto_discover))
            .collect()
    }

    /// Requests across the cluster, unless that was refused before.
    async fn read_requests(&self, client: &Client) -> RequestList {
        if self.refused.has(Refusals::REQUESTS) {
            return RequestList::Forbidden;
        }
        list_requests(client).await
    }

    /// `requests` as a share of `allocatable`. A refusal is logged once and
    /// remembered until the client is rebuilt.
    fn requested(&mut self, requests: RequestList, allocatable: &Resources) -> Option<Requested> {
        match requests {
            RequestList::Requested(requested) => {
                let share = requested.resources().share_of(allocatable);
                Some(Requested {
                    cpu_percent: share.cpu_percent,
                    memory_percent: share.memory_percent,
                })
            }
            RequestList::Forbidden => {
                if !self.refused.has(Refusals::REQUESTS) {
                    tracing::warn!(
                        "no permission to list pods in all namespaces of {}: \
                         requested capacity is not shown",
                        self.target.name
                    );
                    self.refused.set(Refusals::REQUESTS);
                }
                None
            }
            RequestList::Failed => None,
        }
    }

    /// Cluster network throughput since the last poll.
    fn net_rate(&mut self, totals: &ClusterTotals) -> Option<NetRate> {
        let now = NetSample {
            rx_bytes: totals.rx_bytes,
            tx_bytes: totals.tx_bytes,
            at: Instant::now(),
        };
        let net = self.prev_net.and_then(|prev| now.rate_since(&prev));
        self.prev_net = Some(now);
        net
    }

    /// Pod cards and auxiliary resources for one namespace. In auto-discover
    /// mode a `403 Forbidden` pod listing is remembered and omitted silently
    /// (unless auxiliary resources were readable). A transient failure leaves
    /// `pods` as `None`, so the UI keeps the cards it has.
    fn namespace_metrics(
        &mut self,
        listing: NamespaceListing,
        figures: &HostFigures,
        nodes: &[NodeMetrics],
        auto_discover: bool,
    ) -> Option<NamespaceMetrics> {
        let NamespaceListing {
            name,
            pods,
            events,
            events_forbidden,
            resources,
            resources_refused,
        } = listing;
        {
            let state = self.namespaces.entry(name.clone()).or_default();
            state.resources_refused = resources_refused;
            if events_forbidden {
                state.refused.set(NamespaceRefusals::EVENTS);
            }
        }
        let pods = match pods {
            PodListing::Listed {
                samples,
                specs,
                metrics_forbidden,
            } => {
                if metrics_forbidden {
                    self.namespaces
                        .entry(name.clone())
                        .or_default()
                        .refused
                        .set(NamespaceRefusals::POD_METRICS);
                }
                let figures = figures.namespaces.get(&name);
                Some(self.pod_cards(&name, &samples, &specs, figures, &events, nodes))
            }
            PodListing::Forbidden => {
                let state = self.namespaces.entry(name.clone()).or_default();
                let already_logged = state.refused.has(NamespaceRefusals::PODS);
                state.refused.set(NamespaceRefusals::PODS);
                if auto_discover && resources.is_none() {
                    state.refused.set(NamespaceRefusals::NAMESPACE);
                    return None;
                }
                if !auto_discover && !already_logged {
                    tracing::warn!("no permission to list pods in {}/{name}", self.target.name);
                }
                None
            }
            PodListing::Failed(e) => {
                tracing::warn!(
                    "failed to collect pod metrics for {}/{name}: {}",
                    self.target.name,
                    crate::error::error_chain(&e)
                );
                None
            }
        };
        Some(NamespaceMetrics {
            name,
            pods,
            resources,
        })
    }

    /// Re-list the Jobs of each namespace where a Job with pods is not in
    /// the last list (a new cron job run), bounded by
    /// [`MAX_CONCURRENT_NAMESPACES`]. Elsewhere the last list still answers.
    async fn resolve_jobs(&mut self, client: &Client, listings: &[NamespaceListing]) {
        let stale = self.stale_jobs(listings);
        let limit = Arc::new(Semaphore::new(MAX_CONCURRENT_NAMESPACES));
        let lists = stale.iter().map(|(namespace, wanted)| {
            let client = client.clone();
            let namespace = namespace.clone();
            let wanted = wanted.clone();
            let limit = Arc::clone(&limit);
            async move {
                let _permit = limit.acquire_owned().await.ok();
                let wanted: HashSet<&str> = wanted.iter().map(String::as_str).collect();
                list_job_owners(&client, &namespace, &wanted).await
            }
        });
        let lists = join_ordered(lists, |_, e| {
            tracing::warn!("job listing task failed: {e}");
            JobList::Failed
        })
        .await;

        for ((namespace, _), list) in stale.into_iter().zip(lists) {
            let state = self.namespaces.entry(namespace.clone()).or_default();
            match list {
                JobList::Owners(owners) => state.job_owners = owners,
                JobList::Forbidden => {
                    tracing::warn!(
                        "no permission to list jobs in {}/{namespace}: \
                         hidden cron jobs are matched by run name only",
                        self.target.name
                    );
                    state.refused.set(NamespaceRefusals::JOBS);
                }
                JobList::Failed => {}
            }
        }
    }

    /// Each listed namespace whose pods name a Job the last Job list did
    /// not have, with those Jobs; namespaces where listing Jobs was refused
    /// are left out.
    fn stale_jobs(&self, listings: &[NamespaceListing]) -> Vec<(String, HashSet<String>)> {
        listings
            .iter()
            .filter_map(|listing| {
                let PodListing::Listed { specs, .. } = &listing.pods else {
                    return None;
                };
                let wanted = jobs_of(specs);
                let state = self.namespaces.get(&listing.name);
                let forbidden = state.is_some_and(|s| s.refused.has(NamespaceRefusals::JOBS));
                let known = wanted
                    .iter()
                    .all(|job| state.is_some_and(|s| s.job_owners.contains_key(*job)));
                let wanted = wanted.into_iter().map(str::to_string).collect();
                (!known && !forbidden).then(|| (listing.name.clone(), wanted))
            })
            .collect()
    }

    fn pod_cards(
        &mut self,
        namespace: &str,
        samples: &[PodMetricsSample],
        specs: &[Pod],
        figures: Option<&NamespaceFigures>,
        events: &HashMap<String, String>,
        nodes: &[NodeMetrics],
    ) -> Vec<PodMetrics> {
        let none = NamespaceFigures::default();
        let figures = figures.unwrap_or(&none);
        let by_claim;
        let pvc = match &figures.pvc {
            PvcUsage::ByPod(pvc) => pvc,
            PvcUsage::ByClaim(claims) => {
                by_claim = pvc_by_pod(specs, claims);
                &by_claim
            }
        };
        let unhidden = BTreeSet::new();
        let hidden = self
            .target
            .namespace(namespace)
            .map_or(&unhidden, |ns| &ns.hidden);
        let state = self.namespaces.entry(namespace.to_string()).or_default();

        assemble_pods(
            samples,
            specs,
            &PodContext {
                nodes,
                pvc,
                net: &figures.pod_net,
                events,
                hidden,
                job_owners: &state.job_owners,
            },
        )
    }
}

/// Build a `kube::Client` for `context` of the kubeconfig at `path` (the
/// default one when `None`). Exec credential plugins run non-interactively
/// with the login-shell PATH (see `exec_auth`).
async fn connect(path: Option<PathBuf>, context: &str) -> Result<Client, K8sError> {
    let kubeconfig = load_kubeconfig(path).await?;
    build_client(kubeconfig, context).await
}

/// [`connect`], with `login_path` as the PATH of exec plugins.
#[cfg(test)]
async fn connect_with(
    path: Option<PathBuf>,
    context: &str,
    login_path: Option<&str>,
) -> Result<Client, K8sError> {
    let kubeconfig = load_kubeconfig(path).await?;
    build_client_with(kubeconfig, context, login_path).await
}

/// The kubeconfig at `path`, or the default one when `None`.
async fn load_kubeconfig(path: Option<PathBuf>) -> Result<Kubeconfig, K8sError> {
    tokio::task::spawn_blocking(move || kubeconfig::load(path.as_deref()))
        .await
        .map_err(K8sError::KubeconfigTask)?
}

/// Build a client for `context`. The login shell runs for PATH only when
/// the context's user has an exec plugin.
async fn build_client(kubeconfig: Kubeconfig, context: &str) -> Result<Client, K8sError> {
    let login_path = if exec_auth::uses_plugin(&kubeconfig, context) {
        exec_auth::login_path().await
    } else {
        None
    };
    build_client_with(kubeconfig, context, login_path).await
}

/// [`build_client`], with `login_path` as the PATH of exec plugins.
async fn build_client_with(
    mut kubeconfig: Kubeconfig,
    context: &str,
    login_path: Option<&str>,
) -> Result<Client, K8sError> {
    exec_auth::prepare_for_polling(&mut kubeconfig, login_path);
    let mut config = kubeconfig::build_config(kubeconfig, context).await?;
    config.connect_timeout = Some(KUBE_CONNECT_TIMEOUT);
    config.read_timeout = Some(KUBE_READ_TIMEOUT);

    // Building the client runs an exec plugin once, synchronously, so it
    // goes to the blocking pool (kube runs later refreshes there itself).
    tokio::task::spawn_blocking(move || Client::try_from(config))
        .await
        .map_err(K8sError::KubeconfigTask)?
        .map_err(|source| exec_auth::plugin_failure(K8sError::CreateClient(Box::new(source))))
}

/// Names of the namespaces `context` can list, sorted, so the add form
/// can offer them instead of free-typed names.
///
/// # Errors
///
/// [`K8sError`] if the client cannot be built or listing namespaces fails
/// (an account limited to some namespaces may not list them at all).
pub(crate) async fn list_namespaces(
    kubeconfig: Option<PathBuf>,
    context: &str,
) -> Result<Vec<String>, K8sError> {
    let client = connect(kubeconfig, context).await?;
    let api: Api<Namespace> = Api::all(client);
    let list = api
        .list_metadata(&ListParams::default())
        .await
        .map_err(|source| exec_auth::plugin_failure(K8sError::ListNamespaces(Box::new(source))))?;
    let mut names: Vec<String> = list
        .items
        .into_iter()
        .filter_map(|ns| ns.metadata.name)
        .collect();
    names.sort();
    Ok(names)
}

/// Pod lists, events, and optional auxiliary resources of every namespace in
/// `names`, concurrently (bounded by [`MAX_CONCURRENT_NAMESPACES`]), one
/// listing per name in the order given. A task that panics counts as a failed
/// pod listing, so the UI and the notifier treat it like one. Events are
/// decoration: a failed or forbidden event list leaves the namespace without
/// them.
async fn fetch_namespaces(
    client: &Client,
    names: &[String],
    opts: &[NamespaceFetchOpts],
) -> Vec<NamespaceListing> {
    let limit = Arc::new(Semaphore::new(MAX_CONCURRENT_NAMESPACES));
    let fetches = names.iter().zip(opts).map(|(name, &opt)| {
        let client = client.clone();
        let name = name.clone();
        let limit = Arc::clone(&limit);
        async move {
            let _permit = limit.acquire_owned().await.ok();
            let pods_fut = async {
                if opt.refused.has(NamespaceRefusals::PODS) {
                    PodListing::Forbidden
                } else {
                    fetch_pod_lists(
                        &client,
                        &name,
                        opt.refused.has(NamespaceRefusals::POD_METRICS),
                    )
                    .await
                }
            };
            let events_fut = async {
                if opt.refused.has(NamespaceRefusals::PODS)
                    || opt.refused.has(NamespaceRefusals::EVENTS)
                {
                    return Ok(HashMap::new());
                }
                fetch_pod_events(&client, &name).await
            };
            let resources_fut = async {
                if opt.collect_resources {
                    resources::fetch_namespace_resources(&client, &name, opt.resources_refused)
                        .await
                } else {
                    (None, opt.resources_refused)
                }
            };
            let (pods, events, (resources, resources_refused)) =
                tokio::join!(pods_fut, events_fut, resources_fut);
            let (events, events_forbidden) = match events {
                Ok(map) => (map, false),
                Err(K8sError::ListEvents { ref source, .. })
                    if matches!(&**source, kube::Error::Api(status) if status.is_forbidden()) =>
                {
                    (HashMap::new(), true)
                }
                Err(e) => {
                    tracing::warn!(
                        "failed to fetch pod events in {name}: {}",
                        crate::error::error_chain(&e)
                    );
                    (HashMap::new(), false)
                }
            };
            NamespaceListing {
                name,
                pods,
                events,
                events_forbidden,
                resources,
                resources_refused,
            }
        }
    });
    join_ordered(fetches, |index, source| NamespaceListing {
        name: names[index].clone(),
        pods: PodListing::Failed(K8sError::NamespaceTask {
            namespace: names[index].clone(),
            source,
        }),
        events: HashMap::new(),
        events_forbidden: false,
        resources: None,
        resources_refused: opts
            .get(index)
            .copied()
            .unwrap_or_default()
            .resources_refused,
    })
    .await
}

/// Run `futures` concurrently, each on its own task, and return their
/// outputs in input order. A future that panics yields `failed(index,
/// error)` in its place, so the output always has one entry per input.
async fn join_ordered<T, F>(
    futures: impl IntoIterator<Item = F>,
    failed: impl Fn(usize, JoinError) -> T,
) -> Vec<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let mut tasks = JoinSet::new();
    let mut index_of = HashMap::new();
    for (index, future) in futures.into_iter().enumerate() {
        index_of.insert(tasks.spawn(future).id(), index);
    }

    let mut outputs: Vec<Option<T>> = std::iter::repeat_with(|| None)
        .take(index_of.len())
        .collect();
    while let Some(joined) = tasks.join_next_with_id().await {
        let (id, output) = match joined {
            Ok((id, output)) => (id, Ok(output)),
            Err(e) => (e.id(), Err(e)),
        };
        let Some(&index) = index_of.get(&id) else {
            continue;
        };
        outputs[index] = Some(output.unwrap_or_else(|e| failed(index, e)));
    }
    // Every spawned task is joined exactly once, so every slot is filled.
    outputs.into_iter().flatten().collect()
}

async fn fetch_pod_lists(client: &Client, namespace: &str, skip_pod_metrics: bool) -> PodListing {
    let pods_api: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let params = ListParams::default().match_any();
    let metrics_fut = async {
        if skip_pod_metrics {
            return Ok(None);
        }
        let metrics_api: Api<PodMetricsSample> = Api::namespaced(client.clone(), namespace);
        metrics_api.list(&params).await.map(Some)
    };
    let Ok((samples, specs)) = tokio::time::timeout(PODS_BUDGET, async {
        tokio::join!(metrics_fut, pods_api.list(&params))
    })
    .await
    else {
        return PodListing::Failed(K8sError::ListPodsTimeout {
            namespace: namespace.to_string(),
        });
    };

    let specs = match specs {
        Ok(list) => list.items,
        Err(kube::Error::Api(status)) if status.is_forbidden() => return PodListing::Forbidden,
        Err(source) => {
            return PodListing::Failed(K8sError::ListPods {
                namespace: namespace.to_string(),
                source: Box::new(source),
            });
        }
    };

    let (samples, metrics_forbidden) = match samples {
        Ok(Some(list)) => (list.items, false),
        Ok(None) => (Vec::new(), false),
        Err(kube::Error::Api(status)) if status.is_forbidden() || status.is_not_found() => {
            (Vec::new(), true)
        }
        Err(source) => {
            return PodListing::Failed(K8sError::ListPodMetrics {
                namespace: namespace.to_string(),
                source: Box::new(source),
            });
        }
    };

    PodListing::Listed {
        samples,
        specs,
        metrics_forbidden,
    }
}

/// Outcome of reading `metrics.k8s.io/nodes`.
enum NodeMetricsList {
    Listed(HashMap<String, CpuMem>),
    /// Credentials cannot read node metrics (`403`) or `metrics-server` is not
    /// installed (`404`); nodes still render without CPU/memory samples.
    Forbidden,
    Failed(K8sError),
}

/// CPU and memory each node is using now, from the Metrics API, keyed by
/// node name.
async fn fetch_node_usage(client: &Client, skip: bool) -> NodeMetricsList {
    if skip {
        return NodeMetricsList::Listed(HashMap::new());
    }
    let metrics_api: Api<NodeMetricsSample> = Api::all(client.clone());
    let node_metrics = match metrics_api.list(&ListParams::default()).await {
        Ok(list) => list,
        Err(kube::Error::Api(status)) if status.is_forbidden() || status.is_not_found() => {
            return NodeMetricsList::Forbidden;
        }
        Err(source) => return NodeMetricsList::Failed(K8sError::ListNodeMetrics(Box::new(source))),
    };

    let mut usage = HashMap::with_capacity(node_metrics.items.len());
    for sample in &node_metrics {
        let Some(name) = sample.metadata.name.clone() else {
            continue;
        };
        let cpu = match parse_cpu_quantity(&sample.usage.cpu) {
            Ok(v) => v,
            Err(e) => return NodeMetricsList::Failed(e.into()),
        };
        let mem = match parse_memory_quantity(&sample.usage.memory) {
            Ok(v) => v,
            Err(e) => return NodeMetricsList::Failed(e.into()),
        };
        usage.insert(name, CpuMem { cpu, mem });
    }
    NodeMetricsList::Listed(usage)
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::config::{K8sTarget, PrometheusService, WatchedNamespace};
    use crate::metrics::Capacity;

    #[tokio::test]
    async fn join_ordered_keeps_input_order_and_reports_panics_in_place() {
        let futures = [30_u64, 0, 10]
            .into_iter()
            .enumerate()
            .map(|(i, delay)| async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                assert_ne!(i, 1, "namespace task blew up");
                Ok::<usize, usize>(i)
            });

        let outputs = join_ordered(futures, |index, _| Err(index)).await;

        assert_eq!(outputs, [Ok(0), Err(1), Ok(2)]);
    }

    /// kube builds its rustls config with `ClientConfig::builder()`, which
    /// panics when no process default provider is installed and rustls is
    /// built with two (kube without its `aws-lc-rs` feature keeps `ring` next
    /// to reqwest's aws-lc-rs). Nothing fails at build time, so this builds a
    /// real client. `Client::try_from` creates the TLS config without
    /// connecting, so no server is needed.
    #[tokio::test]
    async fn client_builds_with_one_crypto_provider() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("kubeconfig.yaml");
        let kubeconfig = r#"
apiVersion: v1
kind: Config
clusters:
- name: "local"
  cluster:
    server: "https://127.0.0.1:1"
users:
- name: "local"
  user:
    token: "test"
contexts:
- name: "local"
  context:
    user: "local"
    cluster: "local"
current-context: "local"
"#;
        std::fs::write(&path, kubeconfig).expect("write test kubeconfig");

        connect(Some(path), "local").await.expect("client builds");
    }

    /// The request lines a stub API server has seen.
    type Seen = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    /// A plain-HTTP stand-in for an API server. `route` maps each request
    /// line to a status line and a JSON body. Returns its URL and the
    /// request lines it has seen.
    fn serve(route: impl Fn(&str) -> (String, String) + Send + 'static) -> (String, Seen) {
        use std::io::{BufRead, BufReader, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stub API");
        let url = format!("http://{}", listener.local_addr().expect("stub address"));
        let seen = Seen::default();
        let log = std::sync::Arc::clone(&seen);
        // Detached: it serves until the test process exits.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(&stream);
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let mut header = String::new();
                while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                    header.clear();
                }
                let (status, body) = route(&request_line);
                log.lock()
                    .expect("stub log lock")
                    .push(request_line.trim_end().to_string());
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = (&stream).write_all(response.as_bytes());
            }
        });
        (url, seen)
    }

    /// A failure as the API server sends it: kube reads the code from the
    /// body, not the status line.
    fn failure(status: &str) -> (String, String) {
        let code = &status[..3];
        let body = format!(
            r#"{{"kind":"Status","apiVersion":"v1","metadata":{{}},"status":"Failure","code":{code},"message":"refused"}}"#
        );
        (status.to_string(), body)
    }

    fn list(items: &str) -> (String, String) {
        let body =
            format!(r#"{{"kind":"List","apiVersion":"v1","metadata":{{}},"items":[{items}]}}"#);
        ("200 OK".to_string(), body)
    }

    /// A stub API server that answers the node list with `nodes` (an HTTP
    /// status line), lists namespaces `b` and `a`, and answers every other
    /// list with no items. Returns its URL.
    fn serve_api(nodes: &'static str) -> String {
        let (url, _) = serve(move |request| {
            if request.contains(" /api/v1/nodes") {
                failure(nodes)
            } else if request.contains(" /api/v1/namespaces?")
                || request.contains(" /api/v1/namespaces ")
            {
                list(r#"{"metadata":{"name":"b"}},{"metadata":{"name":"a"}}"#)
            } else {
                list("")
            }
        });
        url
    }

    /// A Prometheus answer: one series per `(labels, value)`.
    fn vector(series: &[(&str, &str)]) -> (String, String) {
        let result: Vec<String> = series
            .iter()
            .map(|(labels, value)| format!(r#"{{"metric":{{{labels}}},"value":[0,"{value}"]}}"#))
            .collect();
        let body = format!(
            r#"{{"status":"success","data":{{"resultType":"vector","result":[{}]}}}}"#,
            result.join(",")
        );
        ("200 OK".to_string(), body)
    }

    /// Answers for a Prometheus with node `n1` and pod `default/web`
    /// mounting claim `data`, plus series that must be ignored: a host
    /// outside the cluster, a deleted node and a pod in an unwatched
    /// namespace. Matched by the first metric name a query contains, so the
    /// disk-used query (size minus free) is matched by `free` first.
    fn prometheus_route(request: &str) -> (String, String) {
        let answers: [(&str, &[(&str, &str)]); 8] = [
            (
                "node_filesystem_free_bytes",
                &[(r#""node":"n1""#, "60"), (r#""node":"old-worker""#, "1")],
            ),
            (
                "node_filesystem_size_bytes",
                &[
                    (r#""node":"n1""#, "100"),
                    (r#""node":"old-worker""#, "500"),
                    ("", "5"),
                ],
            ),
            ("node_network_receive", &[(r#""node":"n1""#, "1000.4")]),
            ("node_network_transmit", &[(r#""node":"n1""#, "2000")]),
            (
                "container_network_receive",
                &[
                    (r#""namespace":"default","pod":"web""#, "10"),
                    (r#""namespace":"other","pod":"x""#, "99"),
                ],
            ),
            (
                "container_network_transmit",
                &[(r#""namespace":"default","pod":"web""#, "20")],
            ),
            (
                "kubelet_volume_stats_used_bytes",
                &[(
                    r#""namespace":"default","persistentvolumeclaim":"data""#,
                    "3",
                )],
            ),
            (
                "kubelet_volume_stats_capacity_bytes",
                &[(
                    r#""namespace":"default","persistentvolumeclaim":"data""#,
                    "30",
                )],
            ),
        ];
        if request.contains("query=vector%281%29") {
            return vector(&[("", "1")]);
        }
        answers
            .iter()
            .find(|(metric, _)| request.contains(metric))
            .map_or_else(|| vector(&[]), |(_, series)| vector(series))
    }

    fn prometheus_service() -> PrometheusService {
        "monitoring/prometheus-server:80"
            .parse()
            .expect("valid service")
    }

    #[tokio::test]
    async fn prometheus_figures_are_keyed_by_node_pod_and_claim() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, seen) = serve(prometheus_route);
        let client = connect(Some(token_kubeconfig(&dir, &url)), "ctx")
            .await
            .expect("client builds");

        let reading = prometheus::host_figures(
            &client,
            &prometheus_service(),
            &["n1".to_string()],
            &["default".to_string()],
        )
        .await;

        assert!(reading.failure.is_none(), "{:?}", reading.failure);
        let figures = reading.figures;

        let disk = Capacity {
            used_bytes: 60,
            capacity_bytes: 100,
        };
        assert_eq!(
            figures.node_disks,
            HashMap::from([("n1".to_string(), disk)])
        );
        assert_eq!(
            figures.cluster_net,
            Some(NetRate {
                rx_bytes_per_sec: 1000,
                tx_bytes_per_sec: 2000,
            })
        );
        let default = &figures.namespaces["default"];
        let web = default.pod_net.get("web").copied();
        assert_eq!(
            web.map(|n| (n.rx_bytes_per_sec, n.tx_bytes_per_sec)),
            Some((10, 20))
        );
        assert_eq!(default.pod_net.len(), 1, "unwatched namespace left out");
        let PvcUsage::ByClaim(claims) = &default.pvc else {
            unreachable!("Prometheus reports usage per claim");
        };
        assert_eq!(claims["data"].capacity_bytes, 30);

        let seen = seen.lock().expect("stub log lock");
        assert!(
            seen.iter()
                .all(|r| r.contains("/namespaces/monitoring/services/prometheus-server:80/proxy/")),
            "{seen:?}"
        );
        // The pod and PVC queries name the watched namespace, URL-encoded
        // as `namespace=~` followed by a backtick-quoted `default`.
        let matcher = "namespace%3D%7E%60default%60";
        let scoped = seen.iter().filter(|r| r.contains(matcher)).count();
        assert_eq!(scoped, 4, "{seen:?}");
    }

    #[tokio::test]
    async fn a_rejected_query_loses_only_its_own_figures() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, _) = serve(|request| {
            if request.contains("kubelet_volume_stats") {
                let body = r#"{"status":"error","errorType":"bad_data","error":"parse error"}"#;
                ("400 Bad Request".to_string(), body.to_string())
            } else {
                prometheus_route(request)
            }
        });
        let client = connect(Some(token_kubeconfig(&dir, &url)), "ctx")
            .await
            .expect("client builds");

        let reading = prometheus::host_figures(
            &client,
            &prometheus_service(),
            &["n1".to_string()],
            &["default".to_string()],
        )
        .await;

        assert!(
            matches!(&reading.failure, Some(K8sError::QueryPrometheus { service, .. })
                if service == "monitoring/prometheus-server:80"),
            "{:?}",
            reading.failure
        );
        assert_eq!(reading.figures.node_disks.len(), 1, "node disks still read");
        let default = &reading.figures.namespaces["default"];
        assert_eq!(default.pod_net.len(), 1, "pod network still read");
        assert!(matches!(&default.pvc, PvcUsage::ByClaim(claims) if claims.is_empty()));
    }

    /// Pod `web` in `default`, mounting claim `data`.
    const WEB_POD: &str = r#"{"metadata":{"name":"web","namespace":"default"},
        "spec":{"containers":[{"name":"c"}],
            "volumes":[{"name":"d","persistentVolumeClaim":{"claimName":"data"}}]},
        "status":{"phase":"Running"}}"#;

    /// One node, `n1`, with allocatable capacity.
    const NODE_LIST: &str =
        r#"{"metadata":{"name":"n1"},"status":{"allocatable":{"cpu":"4","memory":"8Gi"}}}"#;

    #[tokio::test]
    async fn a_cluster_with_prometheus_takes_disk_and_network_from_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, seen) = serve(|request| {
            if request.contains("/proxy/api/v1/query") {
                prometheus_route(request)
            } else if request.contains(" /api/v1/nodes") {
                list(NODE_LIST)
            } else if request.contains(" /api/v1/namespaces/default/pods") {
                list(WEB_POD)
            } else {
                list("")
            }
        });
        let mut backend = backend();
        backend.target.kubeconfig = Some(token_kubeconfig(&dir, &url));
        backend.target.prometheus = Some(prometheus_service());

        let metrics = backend.collect().await.expect("collects");

        let capacity = metrics.capacity.expect("nodes are listed");
        assert_eq!(capacity.disk.capacity_bytes, 100, "only listed nodes count");
        assert!(
            (capacity.usage.usage.disk_percent - 60.0).abs() < 1e-9,
            "the disk ring"
        );
        assert_eq!(capacity.nodes[0].disk.map(|d| d.used_bytes), Some(60));
        assert_eq!(capacity.net.map(|n| n.tx_bytes_per_sec), Some(2000));
        // The claim reaches the pod through its spec.
        let pods = metrics.namespaces[0].pods.as_deref().expect("pods listed");
        assert_eq!(pods[0].pvc.map(|c| c.capacity_bytes), Some(30));
        assert_eq!(pods[0].net.map(|n| n.rx_bytes_per_sec), Some(10));
        let seen = seen.lock().expect("stub log lock");
        assert!(
            !seen.iter().any(|r| r.contains("/stats/summary")),
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn refused_kubelet_stats_are_not_requested_again_until_reconnect() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, seen) = serve(|request| {
            if request.contains("/stats/summary") {
                failure("403 Forbidden")
            } else if request.contains(" /api/v1/nodes") {
                list(NODE_LIST)
            } else {
                list("")
            }
        });
        let mut backend = backend();
        backend.target.kubeconfig = Some(token_kubeconfig(&dir, &url));

        for _ in 0..2 {
            let metrics = backend.collect().await.expect("collects without stats");
            assert!(
                metrics
                    .capacity
                    .is_some_and(|c| c.disk == Capacity::default())
            );
        }

        let stats_requests = || {
            let seen = seen.lock().expect("stub log lock");
            seen.iter().filter(|r| r.contains("/stats/summary")).count()
        };
        assert_eq!(stats_requests(), 1);

        // Setting Prometheus and clearing it again, as after `nodes/proxy`
        // was granted, tries kubelet stats again without a reconnect.
        let mut with_prometheus = backend.target().clone();
        with_prometheus.prometheus = Some(prometheus_service());
        backend.set_target(with_prometheus);
        let mut cleared = backend.target().clone();
        cleared.prometheus = None;
        backend.set_target(cleared);
        backend.collect().await.expect("collects");
        assert_eq!(stats_requests(), 2);
    }

    #[tokio::test]
    async fn kubelet_rates_restart_after_a_spell_on_prometheus() {
        // The first kubelet poll after Prometheus must not compute a rate
        // against counters from before it, which would average over the
        // whole Prometheus period.
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, _) = serve(|request| {
            if request.contains("/stats/summary") {
                let body = r#"{"node":{"nodeName":"n1","network":{"rxBytes":100,"txBytes":100}}}"#;
                ("200 OK".to_string(), body.to_string())
            } else if request.contains("/proxy/api/v1/query") {
                prometheus_route(request)
            } else if request.contains(" /api/v1/nodes") {
                list(NODE_LIST)
            } else {
                list("")
            }
        });
        let mut backend = backend();
        backend.target.kubeconfig = Some(token_kubeconfig(&dir, &url));
        let net = |metrics: ClusterMetrics| metrics.capacity.and_then(|c| c.net);

        let kubelet = backend.target().clone();
        assert_eq!(
            net(backend.collect().await.expect("kubelet poll")),
            None,
            "one sample"
        );
        let steady = backend.collect().await.expect("kubelet poll");
        assert_eq!(
            net(steady).map(|n| n.rx_bytes_per_sec),
            Some(0),
            "a second kubelet sample gives a rate"
        );
        let mut prometheus = kubelet.clone();
        prometheus.prometheus = Some(prometheus_service());
        backend.set_target(prometheus);
        let on_prometheus = backend.collect().await.expect("Prometheus poll");
        assert!(net(on_prometheus).is_some(), "Prometheus has rates at once");
        backend.set_target(kubelet);
        let back = backend.collect().await.expect("kubelet poll");

        assert_eq!(net(back), None, "one kubelet sample has no rate yet");

        // Pod counters go too, not only the cluster's.
        let start = Instant::now();
        let sample = NetSample {
            rx_bytes: 1,
            tx_bytes: 1,
            at: start,
        };
        let state = backend.namespaces.entry("default".to_string()).or_default();
        state.prev_pod_net.insert("web".to_string(), sample);
        let reading = prometheus::Reading {
            figures: HostFigures::default(),
            failure: None,
        };
        backend.host_figures(HostSource::Prometheus(reading), &["default".to_string()]);
        assert!(backend.namespaces["default"].prev_pod_net.is_empty());
    }

    #[tokio::test]
    async fn no_nodes_is_no_refusal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, _) = serve(|_| list(""));
        let client = connect(Some(token_kubeconfig(&dir, &url)), "ctx")
            .await
            .expect("client builds");

        let stats = fetch_all_node_stats(&client, &[]).await;

        assert!(
            matches!(stats, StatsList::Summaries(ref s) if s.is_empty()),
            "{stats:?}"
        );
    }

    #[tokio::test]
    async fn stats_are_retried_when_a_refusal_comes_with_other_failures() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, seen) = serve(|request| {
            if request.contains("/nodes/n1/proxy/stats/summary") {
                failure("403 Forbidden")
            } else if request.contains("/stats/summary") {
                failure("500 Internal Server Error")
            } else if request.contains(" /api/v1/nodes") {
                list(&format!("{NODE_LIST},{}", NODE_LIST.replace("n1", "n2")))
            } else {
                list("")
            }
        });
        let mut backend = backend();
        backend.target.kubeconfig = Some(token_kubeconfig(&dir, &url));

        for _ in 0..2 {
            backend.collect().await.expect("collects without stats");
        }

        let seen = seen.lock().expect("stub log lock");
        let stats_requests = seen.iter().filter(|r| r.contains("/stats/summary")).count();
        assert_eq!(stats_requests, 4, "a down node is not a refusal: {seen:?}");
    }

    #[tokio::test]
    async fn expired_credentials_take_a_cluster_without_node_access_offline() {
        // With nodes forbidden every other call only degrades, so caching
        // the refusal would leave an expired session online with stale
        // pods, never offering a login.
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let expired = dir.path().join("expired");
        let plugin = dir.path().join("plugin");
        // The token is already expired, so kube runs the plugin before
        // every request.
        let script = format!(
            "#!/bin/sh\nif [ -e '{}' ]; then echo 'session expired' >&2; exit 1; fi\n\
             printf '%s' '{{\"apiVersion\":\"client.authentication.k8s.io/v1\",\
             \"kind\":\"ExecCredential\",\"status\":{{\"token\":\"t\",\
             \"expirationTimestamp\":\"2000-01-01T00:00:00Z\"}}}}'\n",
            expired.display()
        );
        std::fs::write(&plugin, script).expect("write plugin");
        std::fs::set_permissions(&plugin, std::fs::Permissions::from_mode(0o755))
            .expect("make plugin executable");
        let kubeconfig = dir.path().join("kubeconfig.yaml");
        let yaml = format!(
            "apiVersion: v1\nkind: Config\nclusters:\n- name: c\n  cluster:\n    \
             server: \"{}\"\nusers:\n- name: u\n  user:\n    exec:\n      \
             apiVersion: client.authentication.k8s.io/v1\n      command: \"{}\"\n\
             contexts:\n- name: ctx\n  context: {{cluster: c, user: u}}\n",
            serve_api("403 Forbidden"),
            plugin.display()
        );
        std::fs::write(&kubeconfig, yaml).expect("write kubeconfig");
        let mut backend = backend();
        backend.target.kubeconfig = Some(kubeconfig);

        let metrics = backend.collect().await.expect("namespaces only");
        assert!(backend.uses_credential_plugin());
        assert!(metrics.capacity.is_none());
        assert_eq!(metrics.namespaces[0].pods.as_deref(), Some(&[][..]));

        std::fs::write(&expired, "").expect("expire the session");
        let err = backend.collect().await.expect_err("credentials expired");
        assert!(err.needs_login(), "{}", crate::error::error_chain(&err));
    }

    /// A kubeconfig in `dir` whose context `ctx` reaches `server` with a
    /// static token.
    fn token_kubeconfig(dir: &tempfile::TempDir, server: &str) -> PathBuf {
        let path = dir.path().join("kubeconfig.yaml");
        let yaml = format!(
            "clusters:\n- name: c\n  cluster: {{server: \"{server}\"}}\n\
             users:\n- name: u\n  user: {{token: t}}\n\
             contexts:\n- name: ctx\n  context: {{cluster: c, user: u}}\n"
        );
        std::fs::write(&path, yaml).expect("write kubeconfig");
        path
    }

    #[tokio::test]
    async fn a_node_list_failure_other_than_a_refusal_takes_the_cluster_offline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut backend = backend();
        backend.target.kubeconfig = Some(token_kubeconfig(
            &dir,
            &serve_api("500 Internal Server Error"),
        ));

        let err = backend.collect().await.expect_err("nodes failed");

        assert!(matches!(err, K8sError::ListNodes(_)), "{err:?}");
        assert!(!backend.uses_credential_plugin());
    }

    #[tokio::test]
    async fn namespaces_are_listed_sorted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let kubeconfig = token_kubeconfig(&dir, &serve_api("403 Forbidden"));

        let names = list_namespaces(Some(kubeconfig), "ctx")
            .await
            .expect("namespaces");

        assert_eq!(names, ["a", "b"]);
    }

    #[tokio::test]
    async fn namespace_reports_keep_the_state_of_watched_namespaces_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let kubeconfig = token_kubeconfig(&dir, "https://127.0.0.1:1");
        let client = connect(Some(kubeconfig), "ctx")
            .await
            .expect("client builds");
        let mut backend = backend();
        for name in ["default", "unwatched"] {
            let state = backend.namespaces.entry(name.to_string()).or_default();
            state.refused.set(NamespaceRefusals::JOBS);
        }
        let listing = NamespaceListing {
            name: "default".to_string(),
            pods: PodListing::Listed {
                samples: Vec::new(),
                specs: Vec::new(),
                metrics_forbidden: false,
            },
            events: HashMap::new(),
            events_forbidden: false,
            resources: None,
            resources_refused: resources::ResourceRefusals::default(),
        };

        let reports = backend
            .namespace_reports(&client, vec![listing], &HostFigures::default(), &[], false)
            .await;

        assert_eq!(reports.len(), 1);
        let kept: Vec<&String> = backend.namespaces.keys().collect();
        assert_eq!(kept, ["default"]);
        assert!(
            backend.namespaces["default"]
                .refused
                .has(NamespaceRefusals::JOBS),
            "state kept"
        );
    }

    fn backend() -> K8sBackend {
        K8sBackend::new(K8sTarget {
            prometheus: None,
            auto_discover: None,
            name: "prod".into(),
            kubeconfig: None,
            context: "ctx".to_string(),
            namespaces: vec![WatchedNamespace {
                name: "default".to_string(),
                hidden: std::collections::BTreeSet::new(),
            }],
        })
    }

    #[test]
    fn requested_is_a_share_of_allocatable_and_a_refusal_is_remembered() {
        let mut backend = backend();
        let allocatable = Resources {
            cpu_millicores: 4000.0,
            memory_bytes: 8,
        };
        let requested = RequestList::Requested(CpuMem { cpu: 1.0, mem: 6 });

        assert_eq!(
            backend.requested(requested, &allocatable),
            Some(Requested {
                cpu_percent: 25.0,
                memory_percent: 75.0,
            })
        );
        assert!(!backend.refused.has(Refusals::REQUESTS));

        assert_eq!(backend.requested(RequestList::Failed, &allocatable), None);
        assert!(
            !backend.refused.has(Refusals::REQUESTS),
            "a failure is retried"
        );

        assert_eq!(
            backend.requested(RequestList::Forbidden, &allocatable),
            None
        );
        assert!(backend.refused.has(Refusals::REQUESTS), "a refusal is not");
    }

    /// A listing of `namespace` whose pods are each run by one Job.
    fn listing(namespace: &str, jobs: &[&str]) -> NamespaceListing {
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
        use kube::api::ObjectMeta;

        let specs = jobs
            .iter()
            .map(|job| Pod {
                metadata: ObjectMeta {
                    name: Some(format!("{job}-pod")),
                    owner_references: Some(vec![OwnerReference {
                        kind: "Job".to_string(),
                        name: (*job).to_string(),
                        controller: Some(true),
                        ..OwnerReference::default()
                    }]),
                    ..ObjectMeta::default()
                },
                ..Pod::default()
            })
            .collect();
        NamespaceListing {
            name: namespace.to_string(),
            pods: PodListing::Listed {
                samples: Vec::new(),
                specs,
                metrics_forbidden: false,
            },
            events: HashMap::new(),
            events_forbidden: false,
            resources: None,
            resources_refused: resources::ResourceRefusals::default(),
        }
    }

    #[test]
    fn only_namespaces_with_unknown_jobs_are_relisted() {
        let mut backend = backend();
        let known = backend.namespaces.entry("known".to_string()).or_default();
        known
            .job_owners
            .insert("backup-1".to_string(), Some("backup".to_string()));
        backend
            .namespaces
            .entry("refused".to_string())
            .or_default()
            .refused
            .set(NamespaceRefusals::JOBS);
        let mut failed = listing("failed", &["x-1"]);
        failed.pods = PodListing::Failed(K8sError::ListNodes(Box::new(
            kube::Error::LinesCodecMaxLineLengthExceeded,
        )));

        let stale = backend.stale_jobs(&[
            listing("known", &["backup-1"]),
            listing("new", &["sweep-7"]),
            listing("refused", &["sweep-8"]),
            listing("no-jobs", &[]),
            failed,
        ]);

        assert_eq!(
            stale,
            [("new".to_string(), HashSet::from(["sweep-7".to_string()]))]
        );
    }

    #[tokio::test]
    async fn auto_discover_watches_allowed_namespaces_skips_forbidden_and_collects_resources() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, seen) = serve(|request| {
            if request.contains(" /api/v1/nodes") {
                failure("403 Forbidden")
            } else if request.contains(" /api/v1/namespaces?")
                || request.contains(" /api/v1/namespaces ")
            {
                list(
                    r#"{"metadata":{"name":"allowed"}},{"metadata":{"name":"secret"}},{"metadata":{"name":"empty"}}"#,
                )
            } else if request.contains("/apis/metrics.k8s.io/")
                || request.contains("/namespaces/secret/")
            {
                failure("403 Forbidden")
            } else if request.contains("/api/v1/namespaces/allowed/pods") {
                list(WEB_POD)
            } else if request.contains("/apis/apps/v1/namespaces/allowed/deployments") {
                list(
                    r#"{"metadata":{"name":"web"},"spec":{"replicas":2},"status":{"readyReplicas":2}}"#,
                )
            } else if request.contains("/api/v1/namespaces/allowed/services") {
                list(
                    r#"{"metadata":{"name":"web-svc"},"spec":{"type":"ClusterIP","ports":[{"port":80,"protocol":"TCP"}]}}"#,
                )
            } else if request.contains("/api/v1/namespaces/allowed/persistentvolumeclaims") {
                list(
                    r#"{"metadata":{"name":"data"},"status":{"phase":"Bound","capacity":{"storage":"10Gi"}}}"#,
                )
            } else if request.contains("/api/v1/namespaces/allowed/configmaps") {
                list(r#"{"metadata":{"name":"cfg-1"}},{"metadata":{"name":"cfg-2"}}"#)
            } else {
                list("")
            }
        });

        let mut backend = K8sBackend::new(K8sTarget {
            prometheus: None,
            auto_discover: Some(true),
            name: "bao".into(),
            kubeconfig: Some(token_kubeconfig(&dir, &url)),
            context: "ctx".to_string(),
            namespaces: Vec::new(),
        });

        let metrics = backend.collect().await.expect("auto-discover poll");
        assert!(metrics.auto_discover);
        let ns_names: Vec<&str> = metrics.namespaces.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(ns_names, ["allowed", "empty"]);

        let allowed = &metrics.namespaces[0];
        assert_eq!(allowed.pods.as_deref().map(<[_]>::len), Some(1));
        let res = allowed.resources.as_ref().expect("resources collected");
        assert_eq!(res.workloads.len(), 1);
        assert_eq!(res.workloads[0].name, "web");
        assert_eq!(res.services.len(), 1);
        assert_eq!(res.pvcs.len(), 1);
        assert_eq!(res.configmaps, Some(2));

        // Second poll must not re-query the forbidden `secret` namespace.
        let before_secret = seen
            .lock()
            .expect("lock")
            .iter()
            .filter(|r| r.contains("/namespaces/secret/"))
            .count();
        backend.collect().await.expect("second poll");
        let after_secret = seen
            .lock()
            .expect("lock")
            .iter()
            .filter(|r| r.contains("/namespaces/secret/"))
            .count();
        assert_eq!(before_secret, after_secret, "forbidden namespace skipped");
    }

    #[tokio::test]
    async fn auto_discover_probes_prometheus_when_kubelet_stats_are_forbidden() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, seen) = serve(|request| {
            if request.contains("/stats/summary") {
                failure("403 Forbidden")
            } else if request.contains("/proxy/api/v1/query") {
                prometheus_route(request)
            } else if request.contains(" /api/v1/nodes") {
                list(NODE_LIST)
            } else if request.contains(" /api/v1/namespaces?")
                || request.contains(" /api/v1/namespaces ")
            {
                list(r#"{"metadata":{"name":"default"}},{"metadata":{"name":"monitoring"}}"#)
            } else if request.contains(" /api/v1/services") {
                list(
                    r#"{"metadata":{"name":"prometheus-server","namespace":"monitoring","labels":{"app.kubernetes.io/name":"prometheus"}},"spec":{"ports":[{"name":"http","port":80,"protocol":"TCP"}]}}"#,
                )
            } else if request.contains("/namespaces/default/pods") {
                list(WEB_POD)
            } else {
                list("")
            }
        });

        let mut backend = K8sBackend::new(K8sTarget {
            prometheus: None,
            auto_discover: Some(true),
            name: "bao".into(),
            kubeconfig: Some(token_kubeconfig(&dir, &url)),
            context: "ctx".to_string(),
            namespaces: Vec::new(),
        });

        let metrics = backend
            .collect()
            .await
            .expect("collects via discovered prom");
        let capacity = metrics.capacity.expect("capacity present");
        assert_eq!(capacity.disk.capacity_bytes, 100);
        assert_eq!(capacity.net.map(|n| n.tx_bytes_per_sec), Some(2000));

        // Second poll reuses the cached discovered service without re-listing services.
        let svc_lists_before = seen
            .lock()
            .expect("lock")
            .iter()
            .filter(|r| r.contains(" /api/v1/services"))
            .count();
        backend.collect().await.expect("second poll");
        let svc_lists_after = seen
            .lock()
            .expect("lock")
            .iter()
            .filter(|r| r.contains(" /api/v1/services"))
            .count();
        assert_eq!(svc_lists_before, svc_lists_after);
    }

    #[tokio::test]
    async fn prometheus_probe_requires_vector_success_response() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = prometheus_service();

        let (ok_url, _) = serve(|request| {
            assert!(
                request.contains("query=vector%281%29"),
                "probe must query vector(1): {request}"
            );
            vector(&[("", "1")])
        });
        let ok_client = connect(Some(token_kubeconfig(&dir, &ok_url)), "ctx")
            .await
            .expect("client");
        assert!(prometheus::probe(&ok_client, &service).await);

        for bad_body in [
            r#"{"status":"success","data":{"resultType":"scalar","result":[1,"1"]}}"#,
            r#"{"status":"error","data":{}}"#,
            r#"{"data":{}}"#,
        ] {
            let body = bad_body.to_string();
            let (bad_url, _) = serve(move |_| ("200 OK".to_string(), body.clone()));
            let bad_client = connect(Some(token_kubeconfig(&dir, &bad_url)), "ctx")
                .await
                .expect("client");
            assert!(
                !prometheus::probe(&bad_client, &service).await,
                "must reject {bad_body}"
            );
        }
    }

    #[tokio::test]
    async fn pods_forbidden_with_readable_resources_survives_across_polls() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, seen) = serve(|request| {
            if request.contains(" /api/v1/nodes") {
                failure("403 Forbidden")
            } else if request.contains(" /api/v1/namespaces?")
                || request.contains(" /api/v1/namespaces ")
            {
                list(r#"{"metadata":{"name":"ops"}}"#)
            } else if request.contains("/api/v1/namespaces/ops/pods")
                || request.contains("/apis/metrics.k8s.io/")
            {
                failure("403 Forbidden")
            } else if request.contains("/apis/apps/v1/namespaces/ops/deployments") {
                list(
                    r#"{"metadata":{"name":"api"},"spec":{"replicas":2},"status":{"readyReplicas":2}}"#,
                )
            } else {
                list("")
            }
        });

        let mut backend = K8sBackend::new(K8sTarget {
            prometheus: None,
            auto_discover: Some(true),
            name: "bao".into(),
            kubeconfig: Some(token_kubeconfig(&dir, &url)),
            context: "ctx".to_string(),
            namespaces: Vec::new(),
        });

        let first = backend.collect().await.expect("poll 1");
        assert_eq!(first.namespaces.len(), 1);
        assert!(first.namespaces[0].pods.is_none());
        assert_eq!(
            first.namespaces[0]
                .resources
                .as_ref()
                .expect("resources")
                .workloads
                .len(),
            1
        );

        let pod_calls_before = seen
            .lock()
            .expect("lock")
            .iter()
            .filter(|r| r.contains("/api/v1/namespaces/ops/pods"))
            .count();

        let second = backend.collect().await.expect("poll 2");
        assert_eq!(
            second.namespaces.len(),
            1,
            "namespace with readable resources must survive poll 2"
        );
        let pod_calls_after = seen
            .lock()
            .expect("lock")
            .iter()
            .filter(|r| r.contains("/api/v1/namespaces/ops/pods"))
            .count();
        assert_eq!(
            pod_calls_before, pod_calls_after,
            "forbidden pods are not re-queried on poll 2"
        );
    }

    #[tokio::test]
    async fn node_metrics_forbidden_keeps_cluster_online() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, _) = serve(|request| {
            if request.contains("/apis/metrics.k8s.io/") {
                failure("403 Forbidden")
            } else if request.contains(" /api/v1/nodes") {
                list(NODE_LIST)
            } else if request.contains("/stats/summary") {
                failure("403 Forbidden")
            } else if request.contains("/api/v1/namespaces/default/pods") {
                list(WEB_POD)
            } else {
                list("")
            }
        });

        let mut backend = K8sBackend::new(K8sTarget {
            prometheus: None,
            auto_discover: Some(false),
            name: "prod".into(),
            kubeconfig: Some(token_kubeconfig(&dir, &url)),
            context: "ctx".to_string(),
            namespaces: vec![WatchedNamespace {
                name: "default".to_string(),
                hidden: std::collections::BTreeSet::new(),
            }],
        });

        let metrics = backend
            .collect()
            .await
            .expect("cluster stays online without metrics-server");
        let capacity = metrics.capacity.expect("nodes still listed");
        assert_eq!(capacity.nodes.len(), 1);
        assert!(capacity.nodes[0].usage.is_none());
        assert_eq!(
            metrics.namespaces[0].pods.as_deref().map(<[_]>::len),
            Some(1)
        );
    }
}
