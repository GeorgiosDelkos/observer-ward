//! CPU and memory reserved by pod requests across the whole cluster.
//!
//! The scheduler places a pod only where its requests fit in what is left
//! of a node's allocatable capacity, so this, not usage, says whether the
//! cluster has room. It needs every pod in every namespace, which a
//! namespace-scoped account may not be allowed to list: then the figure is
//! simply absent.

use std::collections::BTreeMap;

use k8s_openapi::apimachinery::pkg::api::resource::Quantity;

use super::error::QuantityParseError;
use super::pods::{ContainerItem, PodItem, containers_peak};
use super::quantity::{parse_cpu_quantity, parse_memory_quantity};
use crate::metrics::Resources;

/// What the pods in `pods` that hold node resources reserve together.
pub(super) fn total_requests(pods: &[PodItem]) -> Resources {
    pods.iter()
        .filter(|pod| is_holding_pod(pod))
        .map(pod_requests)
        .fold(Resources::default(), Resources::plus)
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

/// What the scheduler reserves for `pod`: its containers' requests (see
/// [`containers_peak`]), replaced per resource by a pod-level request
/// (`spec.resources`, beta in Kubernetes 1.34), plus the pod overhead.
fn pod_requests(pod: &PodItem) -> Resources {
    let Some(spec) = &pod.spec else {
        return Resources::default();
    };
    let containers = containers_peak(
        spec,
        Resources::default(),
        container_requests,
        Resources::plus,
        Resources::max,
    );
    let pod_level = spec.resources.as_ref().and_then(|r| r.requests.as_ref());
    let reserved = Resources {
        cpu_millicores: cpu_millicores(pod_level).unwrap_or(containers.cpu_millicores),
        memory_bytes: memory_bytes(pod_level).unwrap_or(containers.memory_bytes),
    };
    reserved.plus(resources_in(spec.overhead.as_ref()))
}

fn container_requests(container: &ContainerItem) -> Resources {
    let resources = container.resources.as_ref();
    resources_in(resources.and_then(|r| r.requests.as_ref()))
}

type ResourceMap = BTreeMap<String, Quantity>;

/// The `cpu` and `memory` entries of a resource map. A missing or
/// malformed one counts as zero, as the scheduler counts a missing one.
fn resources_in(map: Option<&ResourceMap>) -> Resources {
    Resources {
        cpu_millicores: cpu_millicores(map).unwrap_or(0.0),
        memory_bytes: memory_bytes(map).unwrap_or(0),
    }
}

fn cpu_millicores(map: Option<&ResourceMap>) -> Option<f64> {
    quantity(map, "cpu", parse_cpu_quantity).map(|cores| cores * 1000.0)
}

fn memory_bytes(map: Option<&ResourceMap>) -> Option<u64> {
    quantity(map, "memory", parse_memory_quantity)
}

/// The `resource` entry of a resource map, unless missing or malformed.
fn quantity<T>(
    map: Option<&ResourceMap>,
    resource: &str,
    parse: fn(&Quantity) -> Result<T, QuantityParseError>,
) -> Option<T> {
    parse(map?.get(resource)?).ok()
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

        assert!(
            (requests.cpu_millicores - 1000.0).abs() < 1e-9,
            "init needs a whole core"
        );
        assert_eq!(
            requests.memory_bytes,
            2 * 1024 * 1024 * 1024,
            "containers need 2Gi"
        );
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

        assert!((requests.cpu_millicores - 350.0).abs() < 1e-9);
        assert_eq!(requests.memory_bytes, (1024 + 256) * 1024 * 1024);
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

        assert!((requests.cpu_millicores - 1500.0).abs() < 1e-9);
        assert_eq!(requests.memory_bytes, 3 * 64 * 1024 * 1024);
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

        assert!(
            (requests.cpu_millicores - 2100.0).abs() < 1e-9,
            "overhead still adds"
        );
        assert_eq!(requests.memory_bytes, 1024 * 1024 * 1024);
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

        assert!((requests.cpu_millicores - 100.0).abs() < 1e-9);
        assert_eq!(requests.memory_bytes, 0);
        assert_eq!(pod_requests(&PodItem::default()), Resources::default());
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
