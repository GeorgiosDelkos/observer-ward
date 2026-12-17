//! Kubernetes Metrics API types that are not in k8s-openapi.

use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use kube::api::ObjectMeta;
use serde::{Deserialize, Serialize};

use super::error::QuantityParseError;
use super::list::lean_resource;
use super::quantity::parse_resources;
use crate::metrics::Resources;

/// What a node or a container is using now.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub(super) struct UsageSample {
    cpu: Quantity,
    memory: Quantity,
}

impl UsageSample {
    pub(super) fn resources(&self) -> Result<Resources, QuantityParseError> {
        parse_resources(&self.cpu, &self.memory)
    }

    #[cfg(test)]
    pub(super) fn new(cpu: &str, memory: &str) -> Self {
        Self {
            cpu: Quantity(cpu.to_string()),
            memory: Quantity(memory.to_string()),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub(super) struct NodeMetrics {
    pub(super) metadata: ObjectMeta,
    pub(super) usage: UsageSample,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub(super) struct PodMetrics {
    pub(super) metadata: ObjectMeta,
    pub(super) containers: Vec<ContainerMetrics>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub(super) struct ContainerMetrics {
    pub(super) usage: UsageSample,
}

lean_resource!(
    NodeMetrics,
    ClusterResourceScope,
    "metrics.k8s.io" / "v1beta1",
    "NodeMetrics",
    "nodes"
);
lean_resource!(
    PodMetrics,
    NamespaceResourceScope,
    "metrics.k8s.io" / "v1beta1",
    "PodMetrics",
    "pods"
);

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use super::*;

    #[test]
    fn parse_pod_metrics() {
        let json = r#"{
            "metadata": {
                "name": "nginx-abc123",
                "namespace": "default"
            },
            "containers": [
                {
                    "name": "nginx",
                    "usage": { "cpu": "50m", "memory": "128Mi" }
                },
                {
                    "name": "sidecar",
                    "usage": { "cpu": "10m", "memory": "64Mi" }
                }
            ]
        }"#;
        let pm: PodMetrics = serde_json::from_str(json).expect("parse pod metrics");

        assert_eq!(pm.metadata.name.as_deref(), Some("nginx-abc123"));
        assert_eq!(pm.containers.len(), 2);
        assert_eq!(pm.containers[0].usage.cpu.0, "50m");
        assert_eq!(pm.containers[0].usage.memory.0, "128Mi");
        assert_eq!(pm.containers[1].usage.cpu.0, "10m");
        assert_eq!(pm.containers[1].usage.memory.0, "64Mi");
    }

    #[test]
    fn parse_pod_metrics_empty_containers() {
        let json = r#"{
            "metadata": { "name": "init-pod" },
            "containers": []
        }"#;
        let pm: PodMetrics = serde_json::from_str(json).expect("parse pod metrics");

        assert_eq!(pm.metadata.name.as_deref(), Some("init-pod"));
        assert!(pm.containers.is_empty());
    }

    // -- NodeMetrics JSON parsing --

    #[test]
    fn parse_node_metrics_usage() {
        let json = r#"{
            "metadata": {
                "name": "worker-1"
            },
            "usage": {
                "cpu": "250m",
                "memory": "1024Mi"
            }
        }"#;
        let nm: NodeMetrics = serde_json::from_str(json).expect("parse node metrics");

        assert_eq!(nm.metadata.name.as_deref(), Some("worker-1"));
        assert_eq!(nm.usage.cpu.0, "250m");
        assert_eq!(nm.usage.memory.0, "1024Mi");
    }
}
