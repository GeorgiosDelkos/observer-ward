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

use k8s_openapi::api::core::v1::Namespace;
use kube::Client;
use kube::api::{Api, ListParams};
use kube::config::Kubeconfig;
use tokio::sync::Semaphore;

use crate::clock::Moment;
use crate::config::{K8sTarget, PrometheusService};
use crate::error::error_chain;
use crate::metrics::{
    ClusterCapacity, ClusterMetrics, NamespaceMetrics, NamespaceResources, PodMetrics, Requested,
    ResourceUsage, Resources, Usage,
};

mod discover;
mod error;
mod events;
mod exec_auth;
mod figures;
mod jobs;
mod kubeconfig;
mod list;
mod metrics_api;
mod namespaces;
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

use figures::{HostFigures, NamespaceFigures, NetCounters, total_rate};
use jobs::{JobOwners, list_job_owners};
use list::{ListError, cached, list_names, list_within};
use metrics_api::{NodeMetrics as NodeMetricsSample, PodMetrics as PodMetricsSample};
use namespaces::{
    NamespaceListing, NamespaceRequest, PodsError, ReadEvents, by_namespace, fetch_namespaces,
    join_ordered,
};
use nodes::{NodeItem, node_metrics, node_totals};
use pods::{PodContext, PodItem, Trouble, assemble_pods, jobs_of, troubles};
use requests::total_requests;
use resources::{Found, Kinds, NamespaceFound, ServiceItem};
use stats::{
    FetchedNodeStats, StatsList, extract_node_network, extract_watched_pod_figures,
    fetch_all_node_stats, node_disks,
};

const KUBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const KUBE_READ_TIMEOUT: Duration = Duration::from_secs(20);

/// Cap on simultaneous in-flight HTTP/1.1 requests per cluster across node
/// stats, cluster-wide lists, and per-namespace fetches so a single cluster
/// never opens a TLS connection storm against the API server.
const MAX_INFLIGHT_REQUESTS: usize = 16;

/// Budget for listing cluster nodes.
const NODES_BUDGET: Duration = Duration::from_secs(12);

/// Budget for reading `metrics.k8s.io/nodes` or `metrics.k8s.io/pods`.
/// `metrics-server` is an aggregated `APIService` that can hang or return 503
/// independently of the core API server; keeping a tight budget prevents it
/// from stalling or failing the cluster poll.
const METRICS_API_BUDGET: Duration = Duration::from_secs(5);

/// Budget for one pod list, of a namespace or of the whole cluster.
const PODS_BUDGET: Duration = Duration::from_secs(8);

/// Budget for listing namespaces for the add form.
const NAMESPACES_BUDGET: Duration = Duration::from_secs(20);

/// Parameters for listing every pod that has not succeeded, of a namespace or
/// of the cluster: finished Jobs can leave thousands behind, and nothing shows
/// them. Failed and unscheduled Pending pods are included.
fn active_pods() -> ListParams {
    cached().fields("status.phase!=Succeeded")
}

/// Above this many watched namespaces, one cluster-wide pod list costs the API
/// server less than one list per namespace. Below it, that list would mostly
/// carry pods nobody watches.
const MANY_NAMESPACES: usize = 4;

/// How often disk, network and volume figures are read. The kubelet measures
/// them every 10-60 s, and its summary lists every pod of the node.
const HOST_EVERY: Duration = Duration::from_secs(30);

/// How many readings in a row that miss something are repeated on the next
/// poll. After that the gap is taken to last, such as a node whose kubelet
/// never answers.
const RETRIES: u32 = 3;

/// How often events, other resources and the cluster's requests are read.
/// They change slowly and cost the most: events are served from etcd, not from
/// the API server's cache, and requests need every pod in the cluster.
const DETAILS_EVERY: Duration = Duration::from_mins(1);

/// How long an auto-discovered namespace list is reused before re-querying
/// `/api/v1/namespaces`. Saves a cluster-wide metadata list on every 10 s poll.
const NAMESPACE_DISCOVERY_TTL: Duration = Duration::from_secs(60);

/// How long to wait before retrying Prometheus auto-discovery after an
/// unsuccessful attempt (e.g. a transient timeout during startup).
const PROMETHEUS_REDISCOVERY_COOLDOWN: Duration = Duration::from_mins(10);

/// Consecutive non-auth errors before rebuilding the cached `kube::Client`
/// (and clearing RBAC refusal caches). Preserves learned refusals across an
/// isolated 5xx blip while still recovering from persistent failures.
const CLIENT_REBUILD_ERRORS: u32 = 2;

/// Outcome of an optional Prometheus auto-discovery step within a poll.
enum DiscoveryOutcome {
    Skipped,
    Found(PrometheusService),
    NotFound,
}

impl From<Option<PrometheusService>> for DiscoveryOutcome {
    fn from(service: Option<PrometheusService>) -> Self {
        match service {
            Some(service) => Self::Found(service),
            None => Self::NotFound,
        }
    }
}

/// Auto-discovery state for an in-cluster Prometheus service under the current
/// client. Reset whenever the client is rebuilt or the user edits `prometheus`.
#[derive(Debug, Default)]
enum PrometheusDiscovery {
    #[default]
    Pending,
    Found(PrometheusService),
    /// No reachable Prometheus found at this instant; retried after
    /// [`PROMETHEUS_REDISCOVERY_COOLDOWN`].
    NoneSince(Instant),
}

/// When something that is not read on every poll is due again.
#[derive(Debug, Default)]
struct Refresh {
    /// When it was last read, how long that lasts, and the nodes and
    /// namespaces it covers: a reading of others does not answer for these.
    last: Option<(Moment, Duration, Vec<String>)>,
    /// Readings of these in a row that missed something.
    misses: u32,
}

impl Refresh {
    fn is_due(&self, covers: &[String]) -> bool {
        self.last
            .as_ref()
            .is_none_or(|(read, lasts, of)| read.elapsed() >= *lasts || of != covers)
    }

    /// Note a reading of `covers`, good for `every`. One that is not
    /// `complete` is due again on the next poll, up to [`RETRIES`] times.
    fn done(&mut self, every: Duration, covers: Vec<String>, complete: bool) {
        let same = self.last.as_ref().is_some_and(|(_, _, of)| *of == covers);
        let before = if same { self.misses } else { 0 };
        self.misses = if complete {
            0
        } else {
            before.saturating_add(1)
        };
        let lasts = if (1..=RETRIES).contains(&self.misses) {
            Duration::ZERO
        } else {
            every
        };
        self.last = Some((Moment::now(), lasts, covers));
    }

    fn expire(&mut self) {
        self.last = None;
    }
}

/// Kubernetes backend for one cluster: node totals and per-node reports,
/// plus one card per pod in each watched namespace.
pub(crate) struct K8sBackend {
    target: K8sTarget,
    client: Option<Client>,
    /// Per-node cumulative network counters from the previous kubelet poll.
    /// Computing rates per node prevents a single timed-out or autoscaled node
    /// from causing a phantom cluster-wide spike.
    node_net: NetCounters,
    /// The last disk, network and volume figures, reused between readings.
    host: Arc<HostFigures>,
    host_refresh: Refresh,
    /// For events, other resources and requests.
    details_refresh: Refresh,
    /// What the cluster's pods reserve, as last read. `None` when unknown.
    requested: Option<Resources>,
    /// Keyed by namespace name; only watched namespaces are kept.
    namespaces: HashMap<String, NamespaceState>,
    /// What the current client was refused; cleared when the client is
    /// rebuilt, since new credentials may be allowed more.
    refused: Refusals,
    /// Auxiliary resource kinds refused (`403`) at cluster scope (`Api::all`);
    /// those kinds fall back to per-namespace listing.
    cluster_resources_refused: Kinds,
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
    /// Cached cluster-wide namespace list for `auto_discover` mode, valid for
    /// [`NAMESPACE_DISCOVERY_TTL`].
    discovered_namespaces: Option<(Instant, Vec<String>)>,
    /// Auto-discovered Prometheus service for exec-auth / `auto_discover`
    /// clusters when `target.prometheus` is unset and kubelet stats are
    /// forbidden.
    discovered_prometheus: PrometheusDiscovery,
    /// Consecutive non-auth collection errors on the current client.
    consecutive_errors: u32,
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
    /// `metrics.k8s.io` returned `404 Not Found` (metrics-server not
    /// installed); skips both node and pod metrics cluster-wide until reconnect.
    const METRICS_API_ABSENT: u8 = 1 << 5;
    /// Cluster-wide `metrics.k8s.io/pods` (`Api::all`) returned `403`; falls
    /// back to per-namespace pod metrics.
    const POD_METRICS_ALL: u8 = 1 << 6;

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
    /// Both pods and all auxiliary resource kinds returned `403 Forbidden` in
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
    pod_net: NetCounters,
    /// From the last Job list, kept until a Job with pods is missing from it.
    job_owners: JobOwners,
    /// What was wrong with each pod on the last poll that listed them.
    troubles: HashMap<String, Trouble>,
    /// Latest event per pod, as last read.
    events: HashMap<String, String>,
    /// Auxiliary resources as last read, without volume usage.
    resources: Option<NamespaceResources>,
    /// Per-namespace pod/event/job/metrics refusals under the current client.
    refused: NamespaceRefusals,
    /// Auxiliary resource kinds refused in this namespace.
    resources_refused: Kinds,
}

/// Where a poll's disk, network and PVC figures came from, before they are
/// turned into [`HostFigures`].
enum HostSource {
    Prometheus(prometheus::Reading),
    Kubelet(StatsList),
    /// No Prometheus is set and kubelet stats are refused or have no nodes.
    Unavailable,
}

impl HostSource {
    /// Whether something that may answer next time is missing, for a reading
    /// of `nodes` nodes.
    fn is_partial(&self, nodes: usize) -> bool {
        match self {
            Self::Prometheus(reading) => reading.failure.is_some(),
            Self::Kubelet(StatsList::Summaries(stats)) => stats.len() < nodes,
            Self::Kubelet(StatsList::Forbidden) | Self::Unavailable => false,
        }
    }
}

/// How to read disk, network and PVC figures.
struct HostPlan {
    prometheus: Option<PrometheusService>,
    /// Look for a Prometheus when none is known.
    discover: bool,
    kubelet: bool,
}

/// What every step of one poll needs.
struct Poll<'a> {
    client: &'a Client,
    limit: &'a Arc<Semaphore>,
    watched: &'a [String],
    auto_discover: bool,
    /// Events, other resources and requests are read on this poll.
    details: bool,
}

/// A list that was made on this poll, or `None` when it was not.
type MaybeListed<T> = Option<Result<Vec<T>, ListError>>;

/// What the cluster-wide lists found, for the namespaces to reuse.
#[derive(Default)]
struct ClusterLists {
    pods: Option<HashMap<String, Vec<PodItem>>>,
    samples: Option<HashMap<String, Vec<PodMetricsSample>>>,
    resources: Option<Found>,
    /// `metrics-server` is failing right now, so asking it once per namespace
    /// would only add load.
    metrics_failing: bool,
}

impl K8sBackend {
    pub(crate) fn new(target: K8sTarget) -> Self {
        Self {
            target,
            client: None,
            node_net: NetCounters::default(),
            host: Arc::default(),
            host_refresh: Refresh::default(),
            details_refresh: Refresh::default(),
            requested: None,
            namespaces: HashMap::new(),
            refused: Refusals::default(),
            cluster_resources_refused: Kinds::default(),
            prometheus_failing: false,
            credential_plugin: false,
            context_namespace: None,
            discovered_namespaces: None,
            discovered_prometheus: PrometheusDiscovery::Pending,
            consecutive_errors: 0,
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
            self.host_refresh.expire();
        }
        if target.auto_discover != self.target.auto_discover {
            self.discovered_namespaces = None;
            self.details_refresh.expire();
        }
        self.target = target;
    }

    /// Read everything again on the next poll, also what is usually read
    /// less often: someone asked for a refresh.
    pub(crate) fn expire_readings(&mut self) {
        self.host_refresh.expire();
        self.details_refresh.expire();
        self.discovered_namespaces = None;
    }

    pub(crate) fn target(&self) -> &K8sTarget {
        &self.target
    }

    /// Whether the cluster's credentials come from an exec plugin, which may
    /// be waiting for a sign-in when a poll times out.
    pub(crate) fn uses_credential_plugin(&self) -> bool {
        self.credential_plugin
    }

    /// Drop kubelet network counter baselines after a poll timeout so the
    /// next successful poll does not average across the timed-out gap.
    pub(crate) fn clear_net_baselines(&mut self) {
        self.node_net.clear();
        for state in self.namespaces.values_mut() {
            state.pod_net.clear();
        }
    }

    /// Record a poll-level `COLLECT_TIMEOUT` cancellation. Preserves learned
    /// RBAC caches across an isolated timeout on non-plugin clusters, while
    /// forcing a client rebuild after repeated timeouts or on exec-plugin
    /// clusters (where the plugin or client cert may need refreshing).
    pub(crate) fn record_timeout(&mut self) {
        self.clear_net_baselines();
        self.consecutive_errors = self.consecutive_errors.saturating_add(1);
        if self.credential_plugin || self.consecutive_errors >= CLIENT_REBUILD_ERRORS {
            self.client = None;
        }
    }

    /// Whether this cluster automatically discovers all accessible namespaces,
    /// in-cluster Prometheus, and auxiliary namespace resources. Explicit
    /// config (`Some(true)` / `Some(false)`) always wins; `None` defaults to
    /// `true` for exec-auth (`OpenBao` / `kubectl-bao`) clusters.
    fn auto_discover_enabled(&self) -> bool {
        self.target.auto_discover.unwrap_or(self.credential_plugin)
    }

    fn reset_client_state(&mut self) {
        self.client = None;
        self.refused = Refusals::default();
        self.cluster_resources_refused = Kinds::default();
        self.discovered_prometheus = PrometheusDiscovery::Pending;
        self.consecutive_errors = 0;
        self.expire_readings();
        for state in self.namespaces.values_mut() {
            state.refused = NamespaceRefusals::default();
            state.resources_refused = Kinds::default();
        }
    }

    /// Collect node reports, cluster totals and pod cards. Rebuilds the
    /// client on authentication/credential/transport failures (or repeated
    /// consecutive errors), while preserving learned RBAC caches across an
    /// isolated transient 5xx blip.
    ///
    /// # Errors
    ///
    /// [`K8sError`] if the client cannot be built, listing nodes fails
    /// other than by a refusal, or authentication fails. Pod, event, Job,
    /// `metrics-server`, and request listing failures only degrade the result.
    pub(crate) async fn collect(&mut self) -> Result<ClusterMetrics, K8sError> {
        let client = if let Some(client) = &self.client {
            client.clone()
        } else {
            // New credentials may be allowed what the old ones were not.
            self.reset_client_state();
            let kubeconfig = load_kubeconfig(self.target.kubeconfig.clone()).await?;
            self.credential_plugin = exec_auth::uses_plugin(&kubeconfig, &self.target.context);
            self.context_namespace =
                kubeconfig::context_namespace(&kubeconfig, &self.target.context);
            build_client(kubeconfig, &self.target.context).await?
        };
        let result = Box::pin(self.collect_with(&client))
            .await
            .map_err(exec_auth::plugin_failure);
        match &result {
            Ok(_) => {
                self.consecutive_errors = 0;
                self.client = Some(client);
            }
            Err(err) => {
                self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                if should_rebuild_client(err) || self.consecutive_errors >= CLIENT_REBUILD_ERRORS {
                    self.client = None;
                } else {
                    // Keep the client and its RBAC caches across a single
                    // transient 5xx/timeout, but drop stale network baselines.
                    self.clear_net_baselines();
                    self.client = Some(client);
                }
            }
        }
        result
    }

    async fn collect_with(&mut self, client: &Client) -> Result<ClusterMetrics, K8sError> {
        let auto_discover = self.auto_discover_enabled();
        let limit = Arc::new(Semaphore::new(MAX_INFLIGHT_REQUESTS));

        // Overlap namespace discovery and node listing instead of paying two
        // sequential API round-trips on every poll.
        let need_ns_discovery = auto_discover
            && !self.refused.has(Refusals::NAMESPACES)
            && self
                .discovered_namespaces
                .as_ref()
                .is_none_or(|(at, _)| at.elapsed() >= NAMESPACE_DISCOVERY_TTL);
        let (ns_discovery, nodes) = tokio::join!(
            async {
                if need_ns_discovery {
                    Some(discover::discover_namespaces(client, &limit).await)
                } else {
                    None
                }
            },
            list_all::<NodeItem>(client, NODES_BUDGET, &limit),
        );

        let watched = self.resolve_watched_namespaces(auto_discover, ns_discovery);
        let nodes = self.resolve_nodes(nodes)?;
        let poll = Poll {
            client,
            limit: &limit,
            watched: &watched,
            auto_discover,
            details: self.details_refresh.is_due(&watched),
        };
        Box::pin(self.collect_cluster(&poll, nodes)).await
    }

    /// Everything after the node list: `nodes` is `None` when the credentials
    /// may not list them, and then nothing else is asked cluster-wide.
    async fn collect_cluster(
        &mut self,
        poll: &Poll<'_>,
        nodes: Option<Vec<NodeItem>>,
    ) -> Result<ClusterMetrics, K8sError> {
        let mut node_names: Vec<String> = nodes
            .iter()
            .flatten()
            .filter_map(|n| n.metadata.name.clone())
            .collect();
        // Some API servers list from their cache in no fixed order, and the
        // same nodes in another order are no reason to read them again.
        node_names.sort();
        let host_covers = [node_names.as_slice(), poll.watched].concat();
        let host_due = self.host_refresh.is_due(&host_covers);

        let mut lists = ClusterLists::default();
        let mut node_usage = HashMap::new();
        let mut host = None;
        if nodes.is_some() {
            // When this poll lists the cluster's Services anyway, look for
            // Prometheus among those afterwards instead of listing them twice.
            let plan = self.host_plan(true);
            let host_now = host_due && !(plan.discover && self.lists_cluster_resources(poll));
            let (read, usage, cluster_lists) = tokio::join!(
                async {
                    if host_now {
                        Some(Box::pin(fetch_host(poll, plan, &node_names, None)).await)
                    } else {
                        None
                    }
                },
                self.fetch_node_usage(poll),
                Box::pin(self.fetch_cluster_lists(poll)),
            );
            host = read;
            let metrics_failing;
            (node_usage, metrics_failing) = self.resolve_node_usage(usage)?;
            lists = self.resolve_cluster_lists(poll, cluster_lists);
            lists.metrics_failing |= metrics_failing;
        }
        if let Some((_, HostSource::Kubelet(StatsList::Forbidden))) = &host {
            self.refused.set(Refusals::STATS);
            if self.host_plan(true).discover {
                host = None;
            } else {
                tracing::warn!(
                    "no permission to read kubelet stats of {} (nodes/proxy): disk and network \
                     figures need a Prometheus service set for the cluster",
                    self.target.name
                );
            }
        }

        let plan = self.host_plan(nodes.is_some());
        let services = lists.resources.as_mut().and_then(|r| r.services.take());
        let (listings, late_host) = tokio::join!(
            fetch_namespaces(
                poll.client,
                self.namespace_requests(poll, lists),
                poll.limit
            ),
            async {
                if host_due && host.is_none() {
                    Some(Box::pin(fetch_host(poll, plan, &node_names, services.as_deref())).await)
                } else {
                    None
                }
            },
        );
        if let Some((discovered, source)) = host.or(late_host) {
            self.record_prometheus_discovery(discovered);
            let partial = source.is_partial(node_names.len());
            self.host = Arc::new(self.host_figures(source, poll.watched));
            // One kubelet sample gives no rate, so take the second right away.
            let complete = !partial && !self.node_net.lacks_a_rate();
            self.host_refresh.done(HOST_EVERY, host_covers, complete);
        }
        if poll.details {
            let complete = !listings.iter().any(NamespaceListing::misses_details);
            self.details_refresh
                .done(DETAILS_EVERY, poll.watched.to_vec(), complete);
        }

        let figures = Arc::clone(&self.host);
        let capacity = nodes.map(|nodes| self.capacity(&nodes, &node_usage, &figures));
        let namespaces = self
            .namespace_reports(poll, listings, &figures, capacity.as_ref())
            .await;
        Ok(ClusterMetrics {
            capacity,
            namespaces,
            auto_discover: poll.auto_discover,
            namespace_list_forbidden: poll.auto_discover && self.refused.has(Refusals::NAMESPACES),
        })
    }

    /// The node reports and their totals.
    fn capacity(
        &self,
        nodes: &[NodeItem],
        usage: &HashMap<String, Resources>,
        figures: &HostFigures,
    ) -> ClusterCapacity {
        let nodes = node_metrics(nodes, usage, &figures.node_disks);
        let totals = node_totals(&nodes);
        let disk = figures.cluster_disk();
        ClusterCapacity {
            usage: ResourceUsage {
                usage: Usage {
                    disk_percent: disk.percent(),
                    ..totals.usage
                },
                used: totals.used,
            },
            net: figures.cluster_net,
            disk,
            allocatable: totals.allocatable,
            requested: self.requested.map(|requested| {
                let share = requested.share_of(&totals.allocatable);
                Requested {
                    cpu_percent: share.cpu_percent,
                    memory_percent: share.memory_percent,
                }
            }),
            nodes,
        }
    }

    /// Whether this poll lists auxiliary resources across the cluster.
    fn lists_cluster_resources(&self, poll: &Poll<'_>) -> bool {
        poll.details
            && poll.auto_discover
            && poll.watched.len() > 1
            && self.cluster_resources_refused != Kinds::ALL
    }

    async fn fetch_node_usage(&self, poll: &Poll<'_>) -> MaybeListed<NodeMetricsSample> {
        if self.refused.has(Refusals::NODE_METRICS) {
            return None;
        }
        Some(list_all(poll.client, METRICS_API_BUDGET, poll.limit).await)
    }

    async fn fetch_cluster_lists(
        &self,
        poll: &Poll<'_>,
    ) -> (
        MaybeListed<PodItem>,
        MaybeListed<PodMetricsSample>,
        Option<Found>,
    ) {
        let many = poll.watched.len() > MANY_NAMESPACES;
        let pods = async {
            let wanted = many || poll.details || self.requested.is_none();
            if !wanted || self.refused.has(Refusals::REQUESTS) {
                return None;
            }
            let api: Api<PodItem> = Api::all(poll.client.clone());
            Some(list_within(PODS_BUDGET, poll.limit, api.list(&active_pods())).await)
        };
        let samples = async {
            let refused = self.refused.has(Refusals::POD_METRICS_ALL)
                || self.refused.has(Refusals::METRICS_API_ABSENT);
            if !many || refused {
                return None;
            }
            Some(list_all(poll.client, METRICS_API_BUDGET, poll.limit).await)
        };
        let resources = async {
            if !self.lists_cluster_resources(poll) {
                return None;
            }
            let refused = self.cluster_resources_refused;
            let watched = poll.watched_set();
            let fetch =
                resources::fetch_cluster_resources(poll.client, &watched, refused, poll.limit);
            Some(Box::pin(fetch).await)
        };
        tokio::join!(pods, samples, resources)
    }

    /// Note what the cluster-wide lists were refused, and group the rest by
    /// namespace.
    fn resolve_cluster_lists(
        &mut self,
        poll: &Poll<'_>,
        (pods, samples, resources): (
            MaybeListed<PodItem>,
            MaybeListed<PodMetricsSample>,
            Option<Found>,
        ),
    ) -> ClusterLists {
        let watched = poll.watched_set();
        let pods = pods.and_then(|listed| {
            let pods = self.resolve_cluster_pods(listed)?;
            Some(by_namespace(pods, &watched))
        });
        let mut metrics_failing = false;
        let samples = match samples {
            None => None,
            Some(Ok(samples)) => Some(by_namespace(samples, &watched)),
            Some(Err(ListError::Forbidden)) => {
                self.refused.set(Refusals::POD_METRICS_ALL);
                None
            }
            Some(Err(ListError::NotFound)) => {
                self.metrics_api_absent();
                None
            }
            Some(Err(e @ (ListError::Timeout | ListError::Api(_)))) => {
                tracing::warn!(
                    "pod metrics of {} unavailable, showing pods without usage: {}",
                    self.target.name,
                    error_chain(&e)
                );
                metrics_failing = true;
                None
            }
        };
        if let Some(found) = &resources {
            self.cluster_resources_refused = found.refused;
        }
        ClusterLists {
            pods,
            samples,
            resources,
            metrics_failing,
        }
    }

    /// Sum the requests of the cluster's pods and pass the pods on. A refusal
    /// is logged once and remembered until the client is rebuilt.
    fn resolve_cluster_pods(
        &mut self,
        listed: Result<Vec<PodItem>, ListError>,
    ) -> Option<Vec<PodItem>> {
        match listed {
            Ok(pods) => {
                self.requested = Some(total_requests(&pods));
                return Some(pods);
            }
            Err(ListError::Forbidden) => {
                tracing::warn!(
                    "no permission to list pods in all namespaces of {}: \
                     requested capacity is not shown",
                    self.target.name
                );
                self.refused.set(Refusals::REQUESTS);
            }
            Err(e @ (ListError::NotFound | ListError::Timeout | ListError::Api(_))) => {
                tracing::warn!(
                    "cannot list all pods of {}, so requested capacity is not shown: {}",
                    self.target.name,
                    error_chain(&e)
                );
            }
        }
        self.requested = None;
        None
    }

    /// `metrics.k8s.io` is not served, for nodes or for pods.
    fn metrics_api_absent(&mut self) {
        if !self.refused.has(Refusals::METRICS_API_ABSENT) {
            tracing::warn!(
                "metrics-server not installed on {} (metrics.k8s.io returned 404): \
                 skipping node and pod CPU/memory metrics until reconnect",
                self.target.name
            );
        }
        self.refused.set(Refusals::METRICS_API_ABSENT);
        self.refused.set(Refusals::NODE_METRICS);
    }

    /// `None` when the credentials may not list nodes.
    fn resolve_nodes(
        &mut self,
        listed: Result<Vec<NodeItem>, ListError>,
    ) -> Result<Option<Vec<NodeItem>>, K8sError> {
        match listed {
            Ok(nodes) => Ok(Some(nodes)),
            Err(ListError::Forbidden) => {
                if !self.refused.has(Refusals::NODES) {
                    tracing::warn!(
                        "no permission to list nodes of {}: showing its namespaces only",
                        self.target.name
                    );
                    self.refused.set(Refusals::NODES);
                }
                Ok(None)
            }
            Err(e @ (ListError::NotFound | ListError::Timeout | ListError::Api(_))) => {
                Err(K8sError::ListNodes(e))
            }
        }
    }

    /// CPU and memory each node is using now, keyed by node name, and whether
    /// metrics-server is failing. Only rejected credentials are an error: a
    /// slow or missing metrics-server costs the nodes their usage, not the
    /// cluster.
    fn resolve_node_usage(
        &mut self,
        listed: MaybeListed<NodeMetricsSample>,
    ) -> Result<(HashMap<String, Resources>, bool), K8sError> {
        let failing = match listed {
            None => false,
            Some(Ok(samples)) => return Ok((node_usage(samples), false)),
            Some(Err(ListError::Forbidden)) => {
                tracing::warn!(
                    "node metrics unavailable for {} (metrics.k8s.io/nodes): \
                     showing nodes without CPU/memory samples",
                    self.target.name
                );
                self.refused.set(Refusals::NODE_METRICS);
                false
            }
            Some(Err(ListError::NotFound)) => {
                self.metrics_api_absent();
                false
            }
            Some(Err(e)) if e.is_auth() => return Err(K8sError::ListNodeMetrics(e)),
            Some(Err(e @ (ListError::Timeout | ListError::Api(_)))) => {
                tracing::warn!(
                    "node metrics of {} unavailable, showing nodes without usage: {}",
                    self.target.name,
                    error_chain(&e)
                );
                true
            }
        };
        Ok((HashMap::new(), failing))
    }

    /// Namespaces to poll this cycle: configured ones in manual mode, or every
    /// accessible namespace (excluding ones already refused with `403`) in
    /// auto-discover mode.
    fn resolve_watched_namespaces(
        &mut self,
        auto_discover: bool,
        discovery: Option<Result<Vec<String>, ListError>>,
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

        match discovery {
            None => {}
            Some(Ok(names)) => self.discovered_namespaces = Some((Instant::now(), names)),
            Some(Err(ListError::Forbidden)) => {
                tracing::warn!(
                    "no permission to list namespaces of {}: watching configured/default namespaces",
                    self.target.name
                );
                self.refused.set(Refusals::NAMESPACES);
                self.discovered_namespaces = None;
            }
            Some(Err(e @ (ListError::NotFound | ListError::Timeout | ListError::Api(_)))) => {
                tracing::warn!(
                    "cannot list namespaces of {}: {}",
                    self.target.name,
                    error_chain(&e)
                );
            }
        }

        let discovered: Vec<String> = if self.refused.has(Refusals::NAMESPACES) {
            Vec::new()
        } else if let Some((_, cached)) = &self.discovered_namespaces {
            cached.clone()
        } else {
            self.namespaces
                .iter()
                .filter(|(_, state)| !state.refused.has(NamespaceRefusals::NAMESPACE))
                .map(|(name, _)| name.clone())
                .collect()
        };

        discover::merge_namespace_names(
            &discovered,
            &configured,
            self.context_namespace.as_deref(),
            &forbidden,
        )
    }

    /// What to read of each watched namespace, given what `lists` already has.
    fn namespace_requests(
        &self,
        poll: &Poll<'_>,
        mut lists: ClusterLists,
    ) -> Vec<NamespaceRequest> {
        let no_samples = lists.metrics_failing || self.refused.has(Refusals::METRICS_API_ABSENT);
        let unknown = NamespaceState::default();
        let request = |name: &String| {
            let state = self.namespaces.get(name).unwrap_or(&unknown);
            let resources = (poll.details && poll.auto_discover).then(|| {
                let refused = state.resources_refused;
                NamespaceFound::from_cluster(lists.resources.as_mut(), name, refused)
            });
            // A namespace missing from a cluster-wide list has no pods.
            let pods = lists.pods.as_mut();
            let samples = lists.samples.as_mut();
            NamespaceRequest {
                name: name.clone(),
                pods: pods.map(|by_ns| by_ns.remove(name).unwrap_or_default()),
                samples: samples.map(|by_ns| by_ns.remove(name).unwrap_or_default()),
                pods_refused: state.refused.has(NamespaceRefusals::PODS),
                read_samples: !no_samples && !state.refused.has(NamespaceRefusals::POD_METRICS),
                events: if state.refused.has(NamespaceRefusals::EVENTS) {
                    ReadEvents::Never
                } else if poll.details {
                    ReadEvents::Now
                } else {
                    ReadEvents::OnNewTrouble(state.troubles.clone())
                },
                resources,
            }
        };
        poll.watched.iter().map(request).collect()
    }

    /// Whether in-cluster Prometheus discovery should run on this poll.
    fn should_probe_prometheus(&self, nodes_forbidden: bool) -> bool {
        if !self.auto_discover_enabled() || self.target.prometheus.is_some() {
            return false;
        }
        if !nodes_forbidden && !self.refused.has(Refusals::STATS) {
            return false;
        }
        match &self.discovered_prometheus {
            PrometheusDiscovery::Pending => true,
            PrometheusDiscovery::Found(_) => false,
            PrometheusDiscovery::NoneSince(at) => at.elapsed() >= PROMETHEUS_REDISCOVERY_COOLDOWN,
        }
    }

    fn record_prometheus_discovery(&mut self, discovered: DiscoveryOutcome) {
        match discovered {
            DiscoveryOutcome::Skipped => {}
            DiscoveryOutcome::Found(service) => {
                self.discovered_prometheus = PrometheusDiscovery::Found(service);
            }
            DiscoveryOutcome::NotFound => {
                self.discovered_prometheus = PrometheusDiscovery::NoneSince(Instant::now());
            }
        }
    }

    fn active_prometheus(&self) -> Option<&PrometheusService> {
        self.target
            .prometheus
            .as_ref()
            .or(match &self.discovered_prometheus {
                PrometheusDiscovery::Found(service) => Some(service),
                PrometheusDiscovery::Pending | PrometheusDiscovery::NoneSince(_) => None,
            })
    }

    /// How to read host figures now. Prometheus is looked for when nodes or
    /// kubelet stats are refused.
    fn host_plan(&self, nodes_listed: bool) -> HostPlan {
        HostPlan {
            prometheus: self.active_prometheus().cloned(),
            discover: self.should_probe_prometheus(!nodes_listed),
            kubelet: !self.refused.has(Refusals::STATS),
        }
    }

    /// Turn what host collection read into this poll's figures: rates
    /// from kubelet counters against the last poll's, and a Prometheus failure
    /// logged once. Kubelet counters are dropped on any other source, so a
    /// later kubelet poll does not average over the gap.
    fn host_figures(&mut self, source: HostSource, watched: &[String]) -> HostFigures {
        if !matches!(source, HostSource::Kubelet(StatsList::Summaries(_))) {
            self.clear_net_baselines();
        }
        match source {
            HostSource::Prometheus(prometheus::Reading { figures, failure }) => {
                match failure {
                    None => self.prometheus_failing = false,
                    Some(e) => self.prometheus_failed(&e),
                }
                figures
            }
            HostSource::Kubelet(StatsList::Summaries(stats)) => {
                self.kubelet_figures(&stats, watched)
            }
            HostSource::Kubelet(StatsList::Forbidden) | HostSource::Unavailable => {
                HostFigures::default()
            }
        }
    }

    fn prometheus_failed(&mut self, error: &K8sError) {
        // If an auto-discovered Prometheus disappears (404/403), look for
        // another one instead of sticking to it.
        if self.target.prometheus.is_none()
            && matches!(
                error,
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
                error_chain(error)
            );
            self.prometheus_failing = true;
        }
    }

    /// Figures from kubelet stats. Network counters become rates per node
    /// and per pod against the previous poll's counters, in a single pass.
    fn kubelet_figures(&mut self, stats: &[FetchedNodeStats], watched: &[String]) -> HostFigures {
        let node_rates = self.node_net.advance(extract_node_network(stats));
        let mut figures = HostFigures {
            node_disks: node_disks(stats),
            cluster_net: total_rate(&node_rates),
            namespaces: HashMap::with_capacity(watched.len()),
        };

        let watched_set: HashSet<&str> = watched.iter().map(String::as_str).collect();
        let mut by_ns = extract_watched_pod_figures(stats, &watched_set);
        for namespace in watched {
            let pod_stats = by_ns.remove(namespace).unwrap_or_default();
            let state = self.namespaces.entry(namespace.clone()).or_default();
            figures.namespaces.insert(
                namespace.clone(),
                NamespaceFigures {
                    pod_net: state.pod_net.advance(pod_stats.pod_net),
                    pvc: pod_stats.pvc,
                },
            );
        }
        figures
    }

    /// One report per accessible listing, in listing order. Forgets namespaces
    /// no longer watched (keeping `NAMESPACE` refusal markers in auto-discover
    /// mode so refused namespaces are not re-queried until reconnect) and
    /// refreshes Job owners first, so hidden cron job runs are matched.
    async fn namespace_reports(
        &mut self,
        poll: &Poll<'_>,
        listings: Vec<NamespaceListing>,
        figures: &HostFigures,
        capacity: Option<&ClusterCapacity>,
    ) -> Vec<NamespaceMetrics> {
        self.namespaces.retain(|name, state| {
            (poll.auto_discover && state.refused.has(NamespaceRefusals::NAMESPACE))
                || listings.iter().any(|listing| listing.name == *name)
        });
        self.resolve_jobs(poll, &listings).await;
        listings
            .into_iter()
            .filter_map(|listing| {
                self.namespace_metrics(listing, figures, capacity, poll.auto_discover)
            })
            .collect()
    }

    /// Pod cards and auxiliary resources for one namespace. In auto-discover
    /// mode a `403 Forbidden` pod listing with all auxiliary resource kinds
    /// also refused is remembered and omitted silently. A transient failure
    /// leaves `pods` as `None`, so the UI keeps the cards it has.
    fn namespace_metrics(
        &mut self,
        listing: NamespaceListing,
        figures: &HostFigures,
        capacity: Option<&ClusterCapacity>,
        auto_discover: bool,
    ) -> Option<NamespaceMetrics> {
        let NamespaceListing {
            name,
            pods,
            samples,
            events,
            unexplained,
            resources,
        } = listing;
        let cluster = &self.target.name;
        let state = self.namespaces.entry(name.clone()).or_default();

        // Trouble not explained yet stays new, so the next poll asks again,
        // until a details poll reads the events anyway.
        if let Ok(pods) = &pods
            && !unexplained
        {
            state.troubles = troubles(pods);
        }
        if !auto_discover {
            // No longer read, after auto-discover was turned off.
            state.resources = None;
        }
        let mut all_refused = state.resources_refused == Kinds::ALL;
        if let Some(found) = resources {
            all_refused = found.all_refused();
            state.resources_refused = found.refused;
            state.resources = found.or_last(state.resources.as_ref());
        }
        match events {
            None => {}
            Some(Ok(events)) => state.events = events,
            Some(Err(K8sError::ListEvents {
                source: ListError::Forbidden,
                ..
            })) => {
                state.refused.set(NamespaceRefusals::EVENTS);
                // Nothing will replace them, so they would never go away.
                state.events.clear();
            }
            Some(Err(e)) => {
                tracing::warn!("failed to fetch pod events in {name}: {}", error_chain(&e));
            }
        }
        let no_figures = NamespaceFigures::default();
        let figures = figures.namespaces.get(&name).unwrap_or(&no_figures);
        let mut resources = state.resources.clone();
        for claim in resources.iter_mut().flat_map(|r| &mut r.pvcs) {
            claim.usage = figures.pvc.get(&claim.name).copied();
        }

        let pods = match pods {
            Ok(pods) => {
                let samples = self.resolve_samples(&name, samples);
                Some(self.pod_cards(&name, &samples, &pods, figures, capacity))
            }
            Err(PodsError::Forbidden) => {
                let already_logged = state.refused.has(NamespaceRefusals::PODS);
                state.refused.set(NamespaceRefusals::PODS);
                if auto_discover && resources.is_none() {
                    // Only permanently skip the namespace when every auxiliary
                    // resource kind also returned 403; an empty allowed
                    // namespace or a transient timeout must be retried.
                    if all_refused {
                        state.refused.set(NamespaceRefusals::NAMESPACE);
                    }
                    return None;
                }
                if !auto_discover && !already_logged {
                    tracing::warn!("no permission to list pods in {cluster}/{name}");
                }
                None
            }
            Err(PodsError::Failed(e)) => {
                tracing::warn!(
                    "failed to list pods in {cluster}/{name}: {}",
                    error_chain(&e)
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

    /// The usage samples of a namespace's pods, none when metrics-server did
    /// not have them, noting a refusal.
    fn resolve_samples(
        &mut self,
        namespace: &str,
        listed: MaybeListed<PodMetricsSample>,
    ) -> Vec<PodMetricsSample> {
        match listed {
            None => {}
            Some(Ok(samples)) => return samples,
            Some(Err(ListError::Forbidden)) => {
                let state = self.namespaces.entry(namespace.to_string()).or_default();
                state.refused.set(NamespaceRefusals::POD_METRICS);
            }
            Some(Err(ListError::NotFound)) => self.metrics_api_absent(),
            Some(Err(e @ (ListError::Timeout | ListError::Api(_)))) => {
                tracing::warn!(
                    "pod metrics unavailable in {namespace}, showing pods without usage: {}",
                    error_chain(&e)
                );
            }
        }
        Vec::new()
    }

    /// Re-list the Jobs of each namespace where a Job with active pods is not
    /// in the last list (a new cron job run). Elsewhere the last list still
    /// answers.
    async fn resolve_jobs(&mut self, poll: &Poll<'_>, listings: &[NamespaceListing]) {
        let stale = self.stale_jobs(listings);
        let lists = stale.iter().cloned().map(|(namespace, wanted)| {
            let client = poll.client.clone();
            let limit = Arc::clone(poll.limit);
            async move { list_job_owners(&client, &namespace, &wanted, &limit).await }
        });
        // Nothing is known of the Jobs of a listing that panicked, as after a
        // timeout.
        let lists = join_ordered(lists, |_, e| {
            tracing::error!("job listing task failed: {e}");
            Err(ListError::Timeout)
        })
        .await;

        for ((namespace, _), list) in stale.into_iter().zip(lists) {
            let state = self.namespaces.entry(namespace.clone()).or_default();
            match list {
                Ok(owners) => state.job_owners = owners,
                Err(ListError::Forbidden) => {
                    tracing::warn!(
                        "no permission to list jobs in {}/{namespace}: \
                         hidden cron jobs are matched by run name only",
                        self.target.name
                    );
                    state.refused.set(NamespaceRefusals::JOBS);
                }
                Err(e @ (ListError::NotFound | ListError::Timeout | ListError::Api(_))) => {
                    tracing::warn!(
                        "cannot list jobs in {}/{namespace}, retrying next poll: {}",
                        self.target.name,
                        error_chain(&e)
                    );
                }
            }
        }
    }

    /// Each listed namespace whose active pods name a Job the last Job list
    /// did not have, with those Jobs; namespaces where listing Jobs was
    /// refused are left out.
    fn stale_jobs(&self, listings: &[NamespaceListing]) -> Vec<(String, HashSet<String>)> {
        listings
            .iter()
            .filter_map(|listing| {
                let wanted = jobs_of(listing.pods.as_ref().ok()?);
                let state = self.namespaces.get(&listing.name);
                let settled = state.is_some_and(|s| {
                    s.refused.has(NamespaceRefusals::JOBS)
                        || wanted.iter().all(|job| s.job_owners.contains_key(*job))
                });
                let wanted: HashSet<String> = wanted.into_iter().map(str::to_string).collect();
                (!wanted.is_empty() && !settled).then(|| (listing.name.clone(), wanted))
            })
            .collect()
    }

    fn pod_cards(
        &self,
        namespace: &str,
        samples: &[PodMetricsSample],
        pods: &[PodItem],
        figures: &NamespaceFigures,
        capacity: Option<&ClusterCapacity>,
    ) -> Vec<PodMetrics> {
        let unhidden = BTreeSet::new();
        let unknown = NamespaceState::default();
        let state = self.namespaces.get(namespace).unwrap_or(&unknown);
        assemble_pods(
            samples,
            pods,
            &PodContext {
                nodes: capacity.map_or(&[], |c| &c.nodes),
                cluster_allocatable: capacity
                    .map(|c| c.allocatable)
                    .filter(|total| *total != Resources::default()),
                pvc: &figures.pvc,
                net: &figures.pod_net,
                events: &state.events,
                hidden: self
                    .target
                    .namespace(namespace)
                    .map_or(&unhidden, |ns| &ns.hidden),
                job_owners: &state.job_owners,
            },
        )
    }
}

impl Poll<'_> {
    fn watched_set(&self) -> HashSet<&str> {
        self.watched.iter().map(String::as_str).collect()
    }
}

/// Whether `err` requires rebuilding `kube::Client` (credential expiry, auth
/// rejection, or transport failure) vs an isolated transient API server error
/// (`5xx`, `429` APF throttling, `408` timeout) where keeping the client
/// preserves learned RBAC caches.
fn should_rebuild_client(err: &K8sError) -> bool {
    match err {
        K8sError::ListNodes(ListError::Timeout) => false,
        K8sError::ListNodes(ListError::Api(source))
        | K8sError::ListNodeMetrics(ListError::Api(source)) => match &**source {
            kube::Error::Api(status) => {
                !(status.code >= 500 || status.code == 429 || status.code == 408)
            }
            _ => true,
        },
        _ => true,
    }
}

/// Every object of one kind in the cluster.
async fn list_all<K>(
    client: &Client,
    budget: Duration,
    limit: &Semaphore,
) -> Result<Vec<K>, ListError>
where
    K: kube::Resource<DynamicType = ()> + Clone + std::fmt::Debug + serde::de::DeserializeOwned,
{
    let api: Api<K> = Api::all(client.clone());
    list_within(budget, limit, api.list(&cached())).await
}

/// CPU and memory per node name. A malformed sample is logged and left out.
fn node_usage(samples: Vec<NodeMetricsSample>) -> HashMap<String, Resources> {
    samples
        .into_iter()
        .filter_map(|sample| {
            let name = sample.metadata.name?;
            let used = sample
                .usage
                .resources()
                .inspect_err(|e| {
                    tracing::warn!("ignoring metrics of node {name}: {}", error_chain(e));
                })
                .ok()?;
            Some((name, used))
        })
        .collect()
}

/// Read host figures as `plan` says: from its Prometheus, or one found now
/// (among `services` when they are already listed), else from the kubelets.
async fn fetch_host(
    poll: &Poll<'_>,
    plan: HostPlan,
    nodes: &[String],
    services: Option<&[ServiceItem]>,
) -> (DiscoveryOutcome, HostSource) {
    let (discovered, service) = if plan.prometheus.is_some() {
        (DiscoveryOutcome::Skipped, plan.prometheus)
    } else if plan.discover {
        let found =
            discover::discover_prometheus(poll.client, poll.watched, services, poll.limit).await;
        (DiscoveryOutcome::from(found.clone()), found)
    } else {
        (DiscoveryOutcome::Skipped, None)
    };
    let source = if let Some(service) = service {
        HostSource::Prometheus(
            prometheus::host_figures(poll.client, &service, nodes, poll.watched).await,
        )
    } else if plan.kubelet && !nodes.is_empty() {
        HostSource::Kubelet(fetch_all_node_stats(poll.client, nodes).await)
    } else {
        HostSource::Unavailable
    };
    (discovered, source)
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
    list_names(NAMESPACES_BUDGET, &Semaphore::new(1), &api)
        .await
        .map_err(|e| exec_auth::plugin_failure(K8sError::ListNamespaces(e)))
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
    use crate::metrics::{Capacity, NetRate, NetSample};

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

    /// rustls sends a key share only for its first group, and by default lists
    /// the hybrid last, so a server would pick a classical exchange. The
    /// `prefer-post-quantum` feature puts it first for every TLS client here:
    /// kube, Grafana and the updater share this provider.
    #[test]
    fn tls_offers_post_quantum_key_exchange_first() {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let groups: Vec<_> = provider.kx_groups.iter().map(|g| g.name()).collect();

        assert_eq!(groups.first(), Some(&rustls::NamedGroup::X25519MLKEM768));
        assert!(groups.contains(&rustls::NamedGroup::X25519), "{groups:?}");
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
        assert_eq!(default.pvc["data"].capacity_bytes, 30);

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
        assert!(default.pvc.is_empty());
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
            } else if request.contains(" /api/v1/pods")
                || request.contains(" /api/v1/namespaces/default/pods")
            {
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
        let volume = &pods[0].volumes[0];
        assert_eq!(volume.claim, "data");
        assert_eq!(volume.usage.map(|c| c.capacity_bytes), Some(30));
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
        let sample = NetSample {
            rx_bytes: 1,
            tx_bytes: 1,
            at: Duration::ZERO,
        };
        let state = backend.namespaces.entry("default".to_string()).or_default();
        state
            .pod_net
            .advance(HashMap::from([("web".to_string(), sample)]));
        let reading = prometheus::Reading {
            figures: HostFigures::default(),
            failure: None,
        };
        backend.host_figures(HostSource::Prometheus(reading), &["default".to_string()]);
        assert!(!backend.namespaces["default"].pod_net.lacks_a_rate());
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
            backend.expire_readings();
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

    /// A backend watching `namespaces` namespaces of a stub cluster with one
    /// node, where `default` has the pod `web`, and the sorted paths it asked
    /// for since the last look.
    fn watched_cluster(
        dir: &tempfile::TempDir,
        namespaces: usize,
    ) -> (K8sBackend, impl Fn() -> Vec<String> + use<>) {
        watched_cluster_but(dir, namespaces, |_| None)
    }

    /// [`watched_cluster`], answering what `route` does not leave to it.
    fn watched_cluster_but<R>(
        dir: &tempfile::TempDir,
        namespaces: usize,
        route: R,
    ) -> (K8sBackend, impl Fn() -> Vec<String> + use<R>)
    where
        R: Fn(&str) -> Option<(String, String)> + Send + 'static,
    {
        let (url, seen) = serve(move |request| {
            if let Some(answer) = route(request) {
                answer
            } else if request.contains("/stats/summary") {
                let body = r#"{"node":{"fs":{"usedBytes":1,"capacityBytes":4}}}"#;
                ("200 OK".to_string(), body.to_string())
            } else if request.contains(" /api/v1/nodes") {
                list(NODE_LIST)
            } else if request.contains("/pods?") && !request.contains("metrics.k8s.io") {
                list(WEB_POD)
            } else if request.contains("/events?") {
                list(
                    r#"{"involvedObject":{"kind":"Pod","name":"web"},"type":"Warning","reason":"BackOff"}"#,
                )
            } else {
                list("")
            }
        });
        let mut backend = backend();
        backend.target.kubeconfig = Some(token_kubeconfig(dir, &url));
        backend.target.auto_discover = Some(false);
        backend.target.namespaces = ["default", "b", "c", "d", "e", "f"][..namespaces]
            .iter()
            .map(|name| WatchedNamespace {
                name: (*name).to_string(),
                hidden: BTreeSet::new(),
            })
            .collect();
        let asked = move || {
            let mut seen = seen.lock().expect("stub log lock");
            let mut paths: Vec<String> = seen
                .drain(..)
                .filter_map(|line| {
                    let path = line.split_whitespace().nth(1)?;
                    Some(path.split('?').next()?.to_string())
                })
                .collect();
            paths.sort();
            paths
        };
        (backend, asked)
    }

    /// What every poll needs, with one namespace watched.
    const STEADY: [&str; 4] = [
        "/api/v1/namespaces/default/pods",
        "/api/v1/nodes",
        "/apis/metrics.k8s.io/v1beta1/namespaces/default/pods",
        "/apis/metrics.k8s.io/v1beta1/nodes",
    ];

    #[tokio::test]
    async fn slow_changing_readings_are_reused_between_polls() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut backend, asked) = watched_cluster(&dir, 1);

        let first = backend.collect().await.expect("first poll");
        let everything = asked();
        for path in [
            "/api/v1/pods",
            "/api/v1/namespaces/default/events",
            "/api/v1/nodes/n1/proxy/stats/summary",
        ] {
            assert!(everything.iter().any(|p| p == path), "{everything:?}");
        }

        let second = backend.collect().await.expect("second poll");
        assert_eq!(asked(), STEADY);
        assert_eq!(second, first, "what was not read again is still shown");
        let pod = &second.namespaces[0].pods.as_ref().expect("pods")[0];
        assert_eq!(pod.last_event.as_deref(), Some("Warning: BackOff"));
        let capacity = second.capacity.expect("capacity");
        assert_eq!(capacity.disk.capacity_bytes, 4);
        assert!(capacity.requested.is_some());

        backend.expire_readings();
        backend.collect().await.expect("refreshed poll");
        assert_eq!(asked(), everything, "a refresh reads everything");

        // A namespace added in the settings is read in full at once.
        let mut target = backend.target().clone();
        target.namespaces.push(WatchedNamespace {
            name: "b".to_string(),
            hidden: BTreeSet::new(),
        });
        backend.set_target(target);
        backend
            .collect()
            .await
            .expect("poll with another namespace");
        let paths = asked();
        assert!(paths.iter().any(|p| p == "/api/v1/pods"), "{paths:?}");
    }

    const EVENTS_PATH: &str = "/api/v1/namespaces/default/events";

    /// `web`, waiting to be started again after a crash.
    const CRASHED_POD: &str = r#"{"metadata":{"name":"web","namespace":"default"},
        "spec":{"containers":[{"name":"c"}]},
        "status":{"phase":"Running","containerStatuses":[
            {"name":"c","restartCount":1,"state":{"waiting":{"reason":"CrashLoopBackOff"}}}]}}"#;

    #[tokio::test]
    async fn a_pod_that_starts_failing_has_its_events_read_at_once() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().expect("tempdir");
        let crashed = Arc::new(AtomicBool::new(false));
        let etcd_down = Arc::new(AtomicBool::new(false));
        let (flag, down) = (Arc::clone(&crashed), Arc::clone(&etcd_down));
        let (mut backend, asked) = watched_cluster_but(&dir, 1, move |request| {
            if request.contains("/events?") && down.load(Ordering::Relaxed) {
                return Some(failure("500 Internal Server Error"));
            }
            let pods = request.contains("/pods?") && !request.contains("metrics.k8s.io");
            (pods && flag.load(Ordering::Relaxed)).then(|| list(CRASHED_POD))
        });
        let mut reads_events = async || {
            backend.collect().await.expect("poll");
            asked().iter().any(|path| path == EVENTS_PATH)
        };

        assert!(reads_events().await, "the first poll reads everything");
        assert!(!reads_events().await);
        crashed.store(true, Ordering::Relaxed);
        etcd_down.store(true, Ordering::Relaxed);
        assert!(reads_events().await, "web just failed");
        etcd_down.store(false, Ordering::Relaxed);
        assert!(reads_events().await, "nothing explained it yet");
        assert!(!reads_events().await, "and it fails as before");
    }

    #[tokio::test]
    async fn events_that_may_no_longer_be_read_are_forgotten() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().expect("tempdir");
        let revoked = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&revoked);
        let (mut backend, _) = watched_cluster_but(&dir, 1, move |request| {
            (request.contains("/events?") && flag.load(Ordering::Relaxed))
                .then(|| failure("403 Forbidden"))
        });
        let mut last_event = async || {
            backend.expire_readings();
            let metrics = backend.collect().await.expect("poll");
            let pods = metrics.namespaces[0].pods.as_ref().expect("pods");
            pods[0].last_event.clone()
        };

        assert_eq!(last_event().await.as_deref(), Some("Warning: BackOff"));
        revoked.store(true, Ordering::Relaxed);
        assert_eq!(last_event().await, None);
        assert_eq!(last_event().await, None, "not asked for again");
    }

    #[tokio::test]
    async fn a_failed_disk_reading_is_repeated_on_the_next_polls_but_not_for_ever() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().expect("tempdir");
        let down = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&down);
        let (mut backend, asked) = watched_cluster_but(&dir, 1, move |request| {
            (request.contains("/stats/summary") && flag.load(Ordering::Relaxed))
                .then(|| failure("500 Internal Server Error"))
        });
        let mut poll = async || {
            let metrics = backend.collect().await.expect("poll");
            let read = asked().iter().any(|path| path.ends_with("/stats/summary"));
            let disk = metrics.capacity.expect("capacity").disk.capacity_bytes;
            (read, disk)
        };

        assert_eq!(poll().await, (true, 0));
        down.store(false, Ordering::Relaxed);
        assert_eq!(poll().await, (true, 4), "back on the next poll");
        assert_eq!(poll().await, (false, 4));

        down.store(true, Ordering::Relaxed);
        backend.expire_readings();
        let mut reads = 0;
        for _ in 0..2 * RETRIES {
            backend.collect().await.expect("poll");
            reads += asked()
                .iter()
                .filter(|path| path.ends_with("/stats/summary"))
                .count();
        }
        assert_eq!(reads, RETRIES as usize + 1, "a lasting gap is left");
    }

    #[tokio::test]
    async fn failed_events_are_read_again_on_the_next_polls_but_not_for_ever() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().expect("tempdir");
        let down = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&down);
        // Already failing on the first poll, which reads the events anyway.
        let (mut backend, asked) = watched_cluster_but(&dir, 1, move |request| {
            if request.contains("/events?") {
                return flag
                    .load(Ordering::Relaxed)
                    .then(|| failure("500 Internal Server Error"));
            }
            let pods = request.contains("/pods?") && !request.contains("metrics.k8s.io");
            pods.then(|| list(CRASHED_POD))
        });

        let mut reads = 0;
        for _ in 0..2 * RETRIES {
            backend.collect().await.expect("poll");
            reads += asked().iter().filter(|path| *path == EVENTS_PATH).count();
        }
        assert_eq!(reads, RETRIES as usize + 1, "a lasting failure is left");

        backend.expire_readings();
        backend.collect().await.expect("poll");
        down.store(false, Ordering::Relaxed);
        let metrics = backend.collect().await.expect("poll");
        let pods = metrics.namespaces[0].pods.as_ref().expect("pods");
        assert_eq!(pods[0].last_event.as_deref(), Some("Warning: BackOff"));
        asked();
        backend.collect().await.expect("poll");
        assert!(!asked().iter().any(|path| path == EVENTS_PATH));
    }

    #[tokio::test]
    async fn nodes_listed_in_another_order_are_not_read_again() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().expect("tempdir");
        let swapped = AtomicBool::new(false);
        let (mut backend, asked) = watched_cluster_but(&dir, 1, move |request| {
            let nodes = request.contains(" /api/v1/nodes") && !request.contains("/proxy/");
            nodes.then(|| {
                let n2 = NODE_LIST.replace("n1", "n2");
                if swapped.fetch_xor(true, Ordering::Relaxed) {
                    list(&format!("{n2},{NODE_LIST}"))
                } else {
                    list(&format!("{NODE_LIST},{n2}"))
                }
            })
        });

        backend.collect().await.expect("first poll");
        asked();
        backend.collect().await.expect("second poll");
        assert_eq!(asked(), STEADY);
    }

    /// Kubelets measure at their own pace, so one node can have its second
    /// sample polls before another has.
    #[tokio::test]
    async fn network_is_read_until_every_node_has_a_rate() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let dir = tempfile::tempdir().expect("tempdir");
        let poll = Arc::new(AtomicU32::new(0));
        let step = Arc::clone(&poll);
        let (mut backend, asked) = watched_cluster_but(&dir, 1, move |request| {
            let step = step.load(Ordering::Relaxed);
            let stats = |second: u32| {
                let body = format!(
                    r#"{{"node":{{"network":{{"time":"2026-01-01T00:00:{second:02}Z","rxBytes":{},"txBytes":0}}}}}}"#,
                    second * 100
                );
                ("200 OK".to_string(), body)
            };
            if request.contains("/nodes/n1/proxy/") {
                Some(stats(step * 10))
            } else if request.contains("/nodes/n2/proxy/") {
                Some(stats(step / 2 * 10))
            } else if request.contains(" /api/v1/nodes") {
                let n2 = NODE_LIST.replace("n1", "n2");
                Some(list(&format!("{NODE_LIST},{n2}")))
            } else {
                None
            }
        });

        let mut rates = Vec::new();
        for step in 0..4 {
            poll.store(step, Ordering::Relaxed);
            let net = backend
                .collect()
                .await
                .expect("poll")
                .capacity
                .and_then(|c| c.net);
            let read = asked().iter().any(|path| path.ends_with("/stats/summary"));
            rates.push((read, net.map(|net| net.rx_bytes_per_sec)));
        }
        assert_eq!(
            rates,
            [
                (true, None),
                (true, Some(100)),
                (true, Some(200)),
                (false, Some(200)),
            ]
        );
    }

    #[tokio::test]
    async fn turning_auto_discover_off_drops_the_resources_it_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut backend, _) = watched_cluster_but(&dir, 1, |request| {
            request.contains("/deployments").then(|| {
                list(
                    r#"{"metadata":{"name":"api","namespace":"default"},"spec":{"replicas":1},"status":{}}"#,
                )
            })
        });
        let mut target = backend.target().clone();
        target.auto_discover = Some(true);
        backend.set_target(target.clone());
        let metrics = backend.collect().await.expect("auto-discover poll");
        assert!(metrics.namespaces[0].resources.is_some());

        target.auto_discover = Some(false);
        backend.set_target(target);
        let metrics = backend.collect().await.expect("manual poll");
        assert_eq!(metrics.namespaces[0].resources, None);
    }

    #[test]
    fn a_reading_from_before_the_computer_slept_is_due() {
        let nodes = ["n1".to_string()];
        let mut refresh = Refresh::default();
        refresh.done(HOST_EVERY, nodes.to_vec(), true);
        assert!(!refresh.is_due(&nodes));
        refresh.last = refresh
            .last
            .map(|(read, lasts, of)| (read.then_slept(Duration::from_hours(8)), lasts, of));
        assert!(refresh.is_due(&nodes));
    }

    #[tokio::test]
    async fn many_namespaces_share_one_pod_list() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut backend, asked) = watched_cluster(&dir, MANY_NAMESPACES + 1);

        backend.collect().await.expect("first poll");
        asked();
        backend.collect().await.expect("second poll");

        assert_eq!(
            asked(),
            [
                "/api/v1/nodes",
                "/api/v1/pods",
                "/apis/metrics.k8s.io/v1beta1/nodes",
                "/apis/metrics.k8s.io/v1beta1/pods",
            ]
        );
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
        let watched = ["default".to_string()];
        let poll = Poll {
            client: &client,
            limit: &Arc::new(Semaphore::new(MAX_INFLIGHT_REQUESTS)),
            watched: &watched,
            auto_discover: false,
            details: true,
        };

        let reports = backend
            .namespace_reports(
                &poll,
                vec![listing("default", &[])],
                &HostFigures::default(),
                None,
            )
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

    /// A backend for the stub API server at `url`, watching every namespace
    /// it can find.
    fn discovering_backend(dir: &tempfile::TempDir, url: &str) -> K8sBackend {
        let mut backend = backend();
        backend.target.kubeconfig = Some(token_kubeconfig(dir, url));
        backend.target.auto_discover = Some(true);
        backend.target.namespaces = Vec::new();
        backend
    }

    fn backend() -> K8sBackend {
        K8sBackend::new(K8sTarget {
            prometheus: None,
            auto_discover: None,
            name: "prod".into(),
            display_name: None,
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
        let node: NodeItem = serde_json::from_str(NODE_LIST).expect("node");
        let pod: PodItem = serde_json::from_str(
            r#"{"metadata":{"name":"web"},"spec":{"nodeName":"n1","containers":[
                {"resources":{"requests":{"cpu":"1","memory":"6Gi"}}}]}}"#,
        )
        .expect("pod");
        let shown = |backend: &K8sBackend| {
            let nodes = std::slice::from_ref(&node);
            let capacity = backend.capacity(nodes, &HashMap::new(), &HostFigures::default());
            capacity.requested
        };

        assert!(backend.resolve_cluster_pods(Ok(vec![pod])).is_some());
        assert_eq!(
            shown(&backend),
            Some(Requested {
                cpu_percent: 25.0,
                memory_percent: 75.0,
            })
        );

        backend.resolve_cluster_pods(Err(ListError::Timeout));
        assert_eq!(shown(&backend), None);
        assert!(
            !backend.refused.has(Refusals::REQUESTS),
            "a failure is retried"
        );

        backend.resolve_cluster_pods(Err(ListError::Forbidden));
        assert_eq!(shown(&backend), None);
        assert!(backend.refused.has(Refusals::REQUESTS), "a refusal is not");
    }

    /// A listing of `namespace` whose pods are each run by one Job.
    fn listing(namespace: &str, jobs: &[&str]) -> NamespaceListing {
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
        use kube::api::ObjectMeta;

        let specs = jobs
            .iter()
            .map(|job| PodItem {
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
                ..PodItem::default()
            })
            .collect();
        NamespaceListing {
            name: namespace.to_string(),
            pods: Ok(specs),
            samples: None,
            events: None,
            unexplained: false,
            resources: None,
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
        failed.pods = Err(PodsError::Failed(K8sError::ListNodes(ListError::Timeout)));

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

        let mut backend = discovering_backend(&dir, &url);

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
            } else if request.contains(" /api/v1/pods")
                || request.contains("/namespaces/default/pods")
            {
                list(WEB_POD)
            } else {
                list("")
            }
        });

        let mut backend = discovering_backend(&dir, &url);

        let metrics = backend
            .collect()
            .await
            .expect("collects via discovered prom");
        let capacity = metrics.capacity.expect("capacity present");
        assert_eq!(capacity.disk.capacity_bytes, 100);
        assert_eq!(capacity.net.map(|n| n.tx_bytes_per_sec), Some(2000));

        // Poll 1 reused the cluster-wide Service list for Prometheus discovery
        // instead of listing services a second time, and poll 2 reuses the
        // cached discovered service without probing `vector(1)` again.
        let (svc_lists_poll1, probes_before) = {
            let log = seen.lock().expect("lock");
            (
                log.iter()
                    .filter(|r| r.contains(" /api/v1/services"))
                    .count(),
                log.iter()
                    .filter(|r| r.contains("query=vector%281%29"))
                    .count(),
            )
        };
        assert_eq!(
            svc_lists_poll1, 1,
            "services listed once across resources and discovery"
        );
        assert_eq!(probes_before, 1);

        backend.collect().await.expect("second poll");
        let probes_after = seen
            .lock()
            .expect("lock")
            .iter()
            .filter(|r| r.contains("query=vector%281%29"))
            .count();
        assert_eq!(
            probes_before, probes_after,
            "cached Prometheus is not re-probed"
        );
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

        let mut backend = discovering_backend(&dir, &url);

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
            } else if request.contains(" /api/v1/pods")
                || request.contains("/api/v1/namespaces/default/pods")
            {
                list(WEB_POD)
            } else {
                list("")
            }
        });

        let mut backend = backend();
        backend.target.kubeconfig = Some(token_kubeconfig(&dir, &url));
        backend.target.auto_discover = Some(false);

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

    #[tokio::test]
    async fn metrics_server_503_keeps_cluster_online_and_preserves_pod_specs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, _) = serve(|request| {
            if request.contains("/apis/metrics.k8s.io/") {
                failure("503 Service Unavailable")
            } else if request.contains(" /api/v1/nodes") {
                list(NODE_LIST)
            } else if request.contains("/stats/summary") {
                failure("403 Forbidden")
            } else if request.contains(" /api/v1/pods")
                || request.contains("/api/v1/namespaces/default/pods")
            {
                list(WEB_POD)
            } else {
                list("")
            }
        });

        let mut backend = backend();
        backend.target.kubeconfig = Some(token_kubeconfig(&dir, &url));

        let metrics = backend
            .collect()
            .await
            .expect("transient metrics-server 503 must not take cluster offline");
        let capacity = metrics.capacity.expect("nodes still listed");
        assert_eq!(capacity.nodes.len(), 1);
        assert!(capacity.nodes[0].usage.is_none());
        let pods = metrics.namespaces[0]
            .pods
            .as_deref()
            .expect("pod specs preserved despite metrics-server 503");
        assert_eq!(pods.len(), 1);
        assert_eq!(pods[0].name, "web");
        assert!(pods[0].usage.is_none());
    }

    #[tokio::test]
    async fn partial_node_stats_dropout_does_not_cause_network_spike() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().expect("tempdir");
        let poll = Arc::new(AtomicUsize::new(0));
        let poll_ref = Arc::clone(&poll);
        let (url, _) = serve(move |request| {
            if request.contains("/nodes/n1/proxy/stats/summary") {
                let step = poll_ref.load(Ordering::Relaxed) as u64;
                let rx = 1_000 + step * 100;
                let body = format!(
                    r#"{{"node":{{"nodeName":"n1","network":{{"rxBytes":{rx},"txBytes":{rx}}}}}}}"#
                );
                ("200 OK".to_string(), body)
            } else if request.contains("/nodes/n2/proxy/stats/summary") {
                let step = poll_ref.load(Ordering::Relaxed);
                if step == 1 {
                    failure("500 Internal Server Error")
                } else {
                    let rx = 1_000_000_000_u64 + (step as u64) * 100;
                    let body = format!(
                        r#"{{"node":{{"nodeName":"n2","network":{{"rxBytes":{rx},"txBytes":{rx}}}}}}}"#
                    );
                    ("200 OK".to_string(), body)
                }
            } else if request.contains(" /api/v1/nodes") {
                list(&format!("{NODE_LIST},{}", NODE_LIST.replace("n1", "n2")))
            } else {
                list("")
            }
        });

        let mut backend = backend();
        backend.target.kubeconfig = Some(token_kubeconfig(&dir, &url));

        // Poll 0: baseline for n1 and n2.
        poll.store(0, Ordering::Relaxed);
        backend.collect().await.expect("poll 0");

        // Poll 1: n2 fails; n1 still computes a clean rate. One sample gives no
        // rate, so this one is not put off.
        tokio::time::sleep(Duration::from_millis(50)).await;
        poll.store(1, Ordering::Relaxed);
        let p1 = backend.collect().await.expect("poll 1");
        let r1 = p1.capacity.and_then(|c| c.net).expect("n1 rate present");
        assert!(r1.rx_bytes_per_sec < 100_000, "unexpected spike: {r1:?}");

        // Poll 2: n2 returns with its 1 GB lifetime counter; must NOT spike.
        tokio::time::sleep(Duration::from_millis(50)).await;
        poll.store(2, Ordering::Relaxed);
        backend.expire_readings();
        let p2 = backend.collect().await.expect("poll 2");
        let r2 = p2.capacity.and_then(|c| c.net).expect("n1 rate present");
        assert!(
            r2.rx_bytes_per_sec < 100_000,
            "returning node must not cause phantom spike: {r2:?}"
        );
    }

    #[tokio::test]
    async fn empty_namespace_with_forbidden_pods_is_not_permanently_poisoned() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().expect("tempdir");
        let has_deployment = Arc::new(AtomicBool::new(false));
        let has_dep_ref = Arc::clone(&has_deployment);
        let (url, _) = serve(move |request| {
            if request.contains(" /api/v1/nodes") {
                failure("403 Forbidden")
            } else if request.contains(" /api/v1/namespaces?")
                || request.contains(" /api/v1/namespaces ")
            {
                list(r#"{"metadata":{"name":"team-a"}}"#)
            } else if request.contains("/api/v1/namespaces/team-a/pods")
                || request.contains("/apis/metrics.k8s.io/")
            {
                failure("403 Forbidden")
            } else if request.contains("/apis/apps/v1/namespaces/team-a/deployments") {
                if has_dep_ref.load(Ordering::Relaxed) {
                    list(
                        r#"{"metadata":{"name":"api"},"spec":{"replicas":1},"status":{"readyReplicas":1}}"#,
                    )
                } else {
                    list("")
                }
            } else {
                list("")
            }
        });

        let mut backend = discovering_backend(&dir, &url);

        let first = backend.collect().await.expect("poll 1");
        assert!(first.namespaces.is_empty(), "empty on poll 1");

        // Deployment created later in team-a must appear on poll 2 because
        // team-a was empty, not 403-forbidden across all resource kinds.
        has_deployment.store(true, Ordering::Relaxed);
        backend.expire_readings();
        let second = backend.collect().await.expect("poll 2");
        assert_eq!(second.namespaces.len(), 1);
        assert_eq!(second.namespaces[0].name, "team-a");
        assert_eq!(
            second.namespaces[0]
                .resources
                .as_ref()
                .expect("resources")
                .workloads[0]
                .name,
            "api"
        );
    }

    #[tokio::test]
    async fn cluster_wide_coalescing_avoids_per_namespace_pod_and_resource_lists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, seen) = serve(|request| {
            if request.contains(" /api/v1/nodes") {
                list(NODE_LIST)
            } else if request.contains("/stats/summary") {
                failure("403 Forbidden")
            } else if request.contains(" /api/v1/namespaces?")
                || request.contains(" /api/v1/namespaces ")
            {
                list(r#"{"metadata":{"name":"a"}},{"metadata":{"name":"b"}}"#)
            } else if request.contains(" /api/v1/pods") {
                list(
                    r#"{"metadata":{"name":"pod-a","namespace":"a"},"spec":{"nodeName":"n1","containers":[{"name":"c"}]},"status":{"phase":"Running"}}"#,
                )
            } else if request.contains(" /apis/apps/v1/deployments") {
                list(
                    r#"{"metadata":{"name":"dep-b","namespace":"b"},"spec":{"replicas":2},"status":{"readyReplicas":2}}"#,
                )
            } else {
                list("")
            }
        });

        let mut backend = discovering_backend(&dir, &url);

        let metrics = backend.collect().await.expect("collects");
        assert_eq!(metrics.namespaces.len(), 2);
        assert_eq!(
            metrics.namespaces[0].pods.as_deref().map(<[_]>::len),
            Some(1)
        );
        assert_eq!(
            metrics.namespaces[1]
                .resources
                .as_ref()
                .expect("dep in b")
                .workloads[0]
                .name,
            "dep-b"
        );

        let log = seen.lock().expect("lock");
        assert_eq!(
            log.iter().filter(|r| r.contains(" /api/v1/pods")).count(),
            1,
            "one cluster-wide pod list: {log:?}"
        );
        assert!(
            !log.iter().any(|r| r.contains("/api/v1/namespaces/a/pods")
                || r.contains("/api/v1/namespaces/b/pods")),
            "no per-namespace pod lists: {log:?}"
        );
        assert!(
            !log.iter().any(|r| r.contains("/namespaces/a/deployments")
                || r.contains("/namespaces/b/deployments")),
            "no per-namespace deployment lists: {log:?}"
        );
    }

    #[tokio::test]
    async fn prometheus_http_200_error_status_is_reported_as_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, _) = serve(|_| {
            (
                "200 OK".to_string(),
                r#"{"status":"error","error":"query timeout","data":{}}"#.to_string(),
            )
        });
        let client = connect(Some(token_kubeconfig(&dir, &url)), "ctx")
            .await
            .expect("client");

        let reading =
            prometheus::host_figures(&client, &prometheus_service(), &["n1".to_string()], &[])
                .await;

        assert!(
            matches!(reading.failure, Some(K8sError::PrometheusStatus { .. })),
            "{:?}",
            reading.failure
        );

        let (null_url, _) = serve(|_| {
            (
                "200 OK".to_string(),
                r#"{"status":"error","error":"null payload","data":null}"#.to_string(),
            )
        });
        let null_client = connect(Some(token_kubeconfig(&dir, &null_url)), "ctx")
            .await
            .expect("client");
        let null_reading = prometheus::host_figures(
            &null_client,
            &prometheus_service(),
            &["n1".to_string()],
            &[],
        )
        .await;
        assert!(
            matches!(
                null_reading.failure,
                Some(K8sError::PrometheusStatus { .. })
            ),
            "{:?}",
            null_reading.failure
        );
    }

    #[tokio::test]
    async fn cluster_503_on_metrics_and_resources_does_not_fan_out_per_namespace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (url, seen) = serve(|request| {
            if request.contains(" /api/v1/nodes") {
                list(NODE_LIST)
            } else if request.contains("/stats/summary") {
                failure("403 Forbidden")
            } else if request.contains(" /api/v1/namespaces?")
                || request.contains(" /api/v1/namespaces ")
            {
                list(r#"{"metadata":{"name":"a"}},{"metadata":{"name":"b"}}"#)
            } else if request.contains("/apis/metrics.k8s.io/")
                || request.contains("/apis/apps/v1/deployments")
            {
                failure("503 Service Unavailable")
            } else if request.contains(" /api/v1/pods") {
                list(
                    r#"{"metadata":{"name":"pod-a","namespace":"a"},"spec":{"nodeName":"n1","containers":[{"name":"c"}]},"status":{"phase":"Running"}}"#,
                )
            } else {
                list("")
            }
        });

        let mut backend = discovering_backend(&dir, &url);

        backend.collect().await.expect("collects despite 503s");

        let log = seen.lock().expect("lock");
        assert!(
            !log.iter()
                .any(|r| r.contains("/apis/metrics.k8s.io/v1beta1/namespaces/")),
            "must not fan out per-namespace pod metrics after cluster 503: {log:?}"
        );
        assert!(
            !log.iter().any(|r| r.contains("/apis/apps/v1/namespaces/")),
            "must not fan out per-namespace deployments after cluster 503: {log:?}"
        );
    }

    #[test]
    fn should_rebuild_client_treats_429_408_and_5xx_as_transient() {
        let api_err = |code: u16| {
            let status = kube::core::Status::failure("err", "Reason").with_code(code);
            K8sError::ListNodes(ListError::Api(Box::new(kube::Error::Api(Box::new(status)))))
        };

        assert!(!should_rebuild_client(&K8sError::ListNodes(
            ListError::Timeout
        )));
        assert!(!should_rebuild_client(&api_err(408)));
        assert!(!should_rebuild_client(&api_err(429)));
        assert!(!should_rebuild_client(&api_err(503)));
        assert!(should_rebuild_client(&api_err(401)));
    }
}
