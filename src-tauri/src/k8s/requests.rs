//! CPU and memory reserved by pod requests across the whole cluster, plus
//! single-shot cluster-wide pod fetching so watched namespaces reuse the
//! same response instead of listing pods a second time.
//!
//! The scheduler places a pod only where its requests fit in what is left
//! of a node's allocatable capacity, so this, not usage, says whether the
//! cluster has room. It needs every pod in every namespace, which a
//! namespace-scoped account may not be allowed to list: then the figure is
//! simply absent and each watched namespace lists its own pods instead.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use kube::Client;
use kube::api::{Api, ListParams};
use tokio::sync::Semaphore;

use super::CpuMem;
use super::error::QuantityParseError;
use super::pods::{ContainerItem, PodItem};
use super::quantity::{parse_cpu_quantity, parse_memory_quantity};

/// Time allowed for the cluster-wide pod list. The figure is optional, so
/// a slow list must not push the whole cluster poll past its timeout.
const REQUESTS_BUDGET: Duration = Duration::from_secs(8);

/// Every non-succeeded pod in the cluster. Includes Failed and unscheduled
/// Pending pods so watched namespaces can reuse this exact listing without
/// issuing per-namespace pod queries; [`is_holding_pod`] filters down to
/// scheduled non-failed pods when summing cluster requests.
const ACTIVE_PODS: &str = "status.phase!=Succeeded";

/// The outcome of summing requests across the cluster.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum RequestList {
    Requested(CpuMem),
    /// Listing pods in all namespaces is not allowed; asking again will not
    /// help until the credentials change.
    Forbidden,
    /// A transient failure or timeout, already logged; retry next poll.
    Failed,
}

/// Outcome of a single cluster-wide pod list used for both cluster requests
/// and watched namespace pod cards.
pub(super) enum ClusterPods {
    Listed {
        requested: CpuMem,
        by_namespace: HashMap<String, Vec<PodItem>>,
    },
    /// Listing pods in all namespaces returned `403 Forbidden`.
    Forbidden,
    /// Transient failure or timeout (already logged); caller falls back to
    /// per-namespace pod listings.
    Failed,
}

/// Fetch all non-succeeded pods once from the watch cache (`resourceVersion=0`),
/// summing cluster-wide requests for scheduled non-failed pods and retaining
/// pods belonging to `watched` namespaces.
pub(super) async fn fetch_cluster_pods(
    client: &Client,
    watched: &HashSet<&str>,
    limit: &Arc<Semaphore>,
) -> ClusterPods {
    let _permit = limit.acquire().await.ok();
    let api: Api<PodItem> = Api::all(client.clone());
    let params = ListParams::default().fields(ACTIVE_PODS).match_any();
    let Ok(listed) = tokio::time::timeout(REQUESTS_BUDGET, api.list(&params)).await else {
        tracing::warn!("listing cluster pods ran out of time; retrying next poll");
        return ClusterPods::Failed;
    };
    match listed {
        Ok(list) => {
            let mut requested = CpuMem::default();
            let mut by_namespace: HashMap<String, Vec<PodItem>> =
                HashMap::with_capacity(watched.len());
            for pod in list.items {
                if is_holding_pod(&pod) {
                    let req = pod_requests(&pod);
                    requested.cpu += req.cpu;
                    requested.mem = requested.mem.saturating_add(req.mem);
                }
                if let Some(ns) = pod.metadata.namespace.as_deref()
                    && watched.contains(ns)
                {
                    by_namespace.entry(ns.to_string()).or_default().push(pod);
                }
            }
            ClusterPods::Listed {
                requested,
                by_namespace,
            }
        }
        Err(kube::Error::Api(status)) if status.is_forbidden() => ClusterPods::Forbidden,
        Err(e) => {
            tracing::warn!(
                "cannot list cluster pods, retrying next poll: {}",
                crate::error::error_chain(&e)
            );
            ClusterPods::Failed
        }
    }
}

/// Whether `pod` holds node resources: placed on a node and not finished.
/// An unscheduled Pending pod holds none, and counting it would overstate a
/// full cluster.
fn is_holding_pod(pod: &PodItem) -> bool {
    let scheduled = pod
        .spec
        .as_ref()
        .and_then(|s| s.node_name.as_deref())
        .is_some_and(|n| !n.is_empty());
    if !scheduled {
        return false;
    }
    let phase = pod.status.as_ref().and_then(|s| s.phase.as_deref());
    !matches!(phase, Some("Succeeded" | "Failed"))
}

/// What the scheduler reserves for `pod`, per resource, plus the pod
/// overhead. This follows Kubernetes' `PodRequests`
/// (`k8s.io/component-helpers/resource`):
///
/// - App containers and native sidecars (init containers that restart
///   always) run together, so their requests add up.
/// - Init containers run one at a time, in order, each alongside the
///   sidecars started before it. The pod needs room for the largest of
///   those steps.
///
/// The reservation is the larger of the two. A pod-level request
/// (`spec.resources`, beta in Kubernetes 1.34) replaces the containers'
/// for its resource.
fn pod_requests(pod: &PodItem) -> CpuMem {
    let Some(spec) = &pod.spec else {
        return CpuMem::default();
    };

    let mut running: CpuMem = spec.containers.iter().map(container_requests).sum();
    let mut sidecars = CpuMem::default();
    let mut init_peak = CpuMem::default();
    for init in spec.init_containers.iter().flatten() {
        let requests = container_requests(init);
        let step = if init.restart_policy.as_deref() == Some("Always") {
            running = [running, requests].into_iter().sum();
            sidecars = [sidecars, requests].into_iter().sum();
            sidecars
        } else {
            [sidecars, requests].into_iter().sum()
        };
        init_peak = init_peak.max(step);
    }

    let containers = running.max(init_peak);

    let pod_level = spec.resources.as_ref().and_then(|r| r.requests.as_ref());
    let reserved = CpuMem {
        cpu: quantity(pod_level, "cpu", parse_cpu_quantity).unwrap_or(containers.cpu),
        mem: quantity(pod_level, "memory", parse_memory_quantity).unwrap_or(containers.mem),
    };
    [reserved, quantities(spec.overhead.as_ref())]
        .into_iter()
        .sum()
}

fn container_requests(container: &ContainerItem) -> CpuMem {
    quantities(
        container
            .resources
            .as_ref()
            .and_then(|r| r.requests.as_ref()),
    )
}

/// The `cpu` and `memory` entries of a resource map. A missing or
/// malformed one counts as zero, as the scheduler counts a missing one.
fn quantities(map: Option<&BTreeMap<String, Quantity>>) -> CpuMem {
    CpuMem {
        cpu: quantity(map, "cpu", parse_cpu_quantity).unwrap_or(0.0),
        mem: quantity(map, "memory", parse_memory_quantity).unwrap_or(0),
    }
}

/// The `resource` entry of a resource map, unless missing or malformed.
fn quantity<T>(
    map: Option<&BTreeMap<String, Quantity>>,
    resource: &str,
    parse: fn(&Quantity) -> Result<T, QuantityParseError>,
) -> Option<T> {
    map.and_then(|m| m.get(resource))
        .and_then(|q| parse(q).ok())
}

#[cfg(test)]
mod tests {
    use super::super::pods::{PodSpecItem, PodStatusItem, ResourceRequirementsItem};
    use super::*;

    fn container(cpu: &str, mem: &str) -> ContainerItem {
        ContainerItem {
            resources: Some(ResourceRequirementsItem {
                requests: Some(BTreeMap::from([
                    ("cpu".to_string(), Quantity(cpu.to_string())),
                    ("memory".to_string(), Quantity(mem.to_string())),
                ])),
                ..ResourceRequirementsItem::default()
            }),
            ..ContainerItem::default()
        }
    }

    fn pod(containers: Vec<ContainerItem>, init: Vec<ContainerItem>) -> PodItem {
        PodItem {
            spec: Some(PodSpecItem {
                containers,
                init_containers: Some(init),
                ..PodSpecItem::default()
            }),
            ..PodItem::default()
        }
    }

    #[test]
    fn running_containers_sum_and_init_containers_take_the_max() {
        let requests = pod_requests(&pod(
            vec![container("250m", "1Gi"), container("250m", "1Gi")],
            vec![container("1", "512Mi"), container("100m", "256Mi")],
        ));

        assert!((requests.cpu - 1.0).abs() < 1e-9, "init needs a whole core");
        assert_eq!(requests.mem, 2 * 1024 * 1024 * 1024, "containers need 2Gi");
    }

    fn sidecar(cpu: &str, mem: &str) -> ContainerItem {
        ContainerItem {
            restart_policy: Some("Always".to_string()),
            ..container(cpu, mem)
        }
    }

    #[test]
    fn native_sidecars_add_to_the_running_containers() {
        let requests = pod_requests(&pod(
            vec![container("250m", "1Gi")],
            vec![sidecar("100m", "256Mi"), container("100m", "128Mi")],
        ));

        assert!((requests.cpu - 0.35).abs() < 1e-9);
        assert_eq!(requests.mem, (1024 + 256) * 1024 * 1024);
    }

    #[test]
    fn an_init_container_runs_beside_the_sidecars_started_before_it() {
        // The second init container runs with the first sidecar (1.5 cores)
        // but not the second; the app and both sidecars need only 0.7.
        let requests = pod_requests(&pod(
            vec![container("100m", "64Mi")],
            vec![
                sidecar("500m", "64Mi"),
                container("1", "64Mi"),
                sidecar("100m", "64Mi"),
            ],
        ));

        assert!((requests.cpu - 1.5).abs() < 1e-9);
        assert_eq!(requests.mem, 3 * 64 * 1024 * 1024);
    }

    #[test]
    fn a_pod_level_request_replaces_the_containers_for_its_resource() {
        let mut pod = pod(vec![container("250m", "1Gi")], Vec::new());
        if let Some(spec) = pod.spec.as_mut() {
            spec.resources = Some(ResourceRequirementsItem {
                requests: Some(BTreeMap::from([(
                    "cpu".to_string(),
                    Quantity("2".to_string()),
                )])),
                ..ResourceRequirementsItem::default()
            });
            spec.overhead = Some(BTreeMap::from([(
                "cpu".to_string(),
                Quantity("100m".to_string()),
            )]));
        }

        let requests = pod_requests(&pod);

        assert!((requests.cpu - 2.1).abs() < 1e-9, "overhead still adds");
        assert_eq!(requests.mem, 1024 * 1024 * 1024);
    }

    #[test]
    fn overhead_adds_and_missing_requests_count_as_zero() {
        let mut with_overhead = pod(vec![ContainerItem::default()], Vec::new());
        if let Some(spec) = with_overhead.spec.as_mut() {
            spec.overhead = Some(BTreeMap::from([(
                "cpu".to_string(),
                Quantity("100m".to_string()),
            )]));
        }

        let requests = pod_requests(&with_overhead);

        assert!((requests.cpu - 0.1).abs() < 1e-9);
        assert_eq!(requests.mem, 0);
        assert_eq!(pod_requests(&PodItem::default()), CpuMem::default());
    }

    #[test]
    fn holding_pod_requires_node_and_non_terminal_phase() {
        let make = |node: Option<&str>, phase: Option<&str>| PodItem {
            spec: Some(PodSpecItem {
                node_name: node.map(str::to_string),
                ..PodSpecItem::default()
            }),
            status: Some(PodStatusItem {
                phase: phase.map(str::to_string),
                ..PodStatusItem::default()
            }),
            ..PodItem::default()
        };

        assert!(is_holding_pod(&make(Some("n1"), Some("Running"))));
        assert!(is_holding_pod(&make(Some("n1"), Some("Pending"))));
        assert!(!is_holding_pod(&make(None, Some("Pending"))));
        assert!(!is_holding_pod(&make(Some(""), Some("Running"))));
        assert!(!is_holding_pod(&make(Some("n1"), Some("Failed"))));
        assert!(!is_holding_pod(&make(Some("n1"), Some("Succeeded"))));
    }
}
