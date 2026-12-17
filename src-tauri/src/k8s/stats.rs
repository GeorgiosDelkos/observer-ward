//! Kubelet `/stats/summary` types and node-stats collection.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kube::Client;
use serde::Deserialize;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::interfaces::{Interface, uplink_bytes};
use crate::metrics::{Capacity, NetSample};

use super::error::K8sError;

// -- Kubelet stats summary types --

#[derive(Debug, Deserialize)]
pub(super) struct StatsSummary {
    node: NodeStats,
    #[serde(default)]
    pods: Vec<PodStatsSummary>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct NodeStats {
    fs: Option<FsStats>,
    network: Option<NetworkStats>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FsStats {
    used_bytes: Option<u64>,
    capacity_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct NetworkStats {
    /// When the kubelet read the counters, up to about 15 s ago.
    time: Option<Time>,
    rx_bytes: Option<u64>,
    tx_bytes: Option<u64>,
    #[serde(default)]
    interfaces: Vec<InterfaceStats>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InterfaceStats {
    name: String,
    rx_bytes: Option<u64>,
    tx_bytes: Option<u64>,
}

impl NetworkStats {
    /// The kubelet's own totals: those of `eth0`, when there is one.
    fn totals(&self) -> Option<(u64, u64)> {
        (self.rx_bytes.is_some() || self.tx_bytes.is_some())
            .then(|| (self.rx_bytes.unwrap_or(0), self.tx_bytes.unwrap_or(0)))
    }

    fn uplinks(&self) -> Option<(u64, u64)> {
        let interfaces: Vec<Interface<'_>> = self
            .interfaces
            .iter()
            .map(|i| Interface {
                name: &i.name,
                rx_bytes: i.rx_bytes.unwrap_or(0),
                tx_bytes: i.tx_bytes.unwrap_or(0),
            })
            .collect();
        uplink_bytes(&interfaces)
    }

    /// `bytes` at the moment the kubelet read them, so a rate covers the time
    /// the counters do and not the time between two requests.
    fn sample(&self, (rx_bytes, tx_bytes): (u64, u64), fetched_at: Duration) -> NetSample {
        let read_at = self
            .time
            .as_ref()
            .and_then(|time| Duration::try_from(time.0.as_duration()).ok())
            .filter(|at| !at.is_zero());
        NetSample {
            rx_bytes,
            tx_bytes,
            at: read_at.unwrap_or(fetched_at),
        }
    }

    /// A node's traffic: all its uplinks, as `eth0` may be one of several.
    fn node_sample(&self, fetched_at: Duration) -> Option<NetSample> {
        let bytes = self.uplinks().or_else(|| self.totals())?;
        Some(self.sample(bytes, fetched_at))
    }

    /// A pod's traffic. A host-network pod has no totals and reads as its
    /// node.
    fn pod_sample(&self, fetched_at: Duration) -> Option<NetSample> {
        let bytes = self.totals().or_else(|| self.uplinks())?;
        Some(self.sample(bytes, fetched_at))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PodStatsSummary {
    pod_ref: PodRef,
    #[serde(default)]
    volume: Vec<VolumeStats>,
    network: Option<NetworkStats>,
}

#[derive(Debug, Deserialize)]
pub(super) struct PodRef {
    name: String,
    namespace: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct VolumeStats {
    used_bytes: Option<u64>,
    capacity_bytes: Option<u64>,
    pvc_ref: Option<PvcRef>,
}

#[derive(Debug, Deserialize)]
pub(super) struct PvcRef {
    name: String,
}

/// A filesystem's usage. Needs both figures and a positive capacity, so a
/// partial summary reads as unknown rather than as empty or full.
fn known_capacity(used_bytes: Option<u64>, capacity_bytes: Option<u64>) -> Option<Capacity> {
    Some(Capacity {
        used_bytes: used_bytes?,
        capacity_bytes: capacity_bytes.filter(|&c| c > 0)?,
    })
}

const NODE_STATS_TIMEOUT: Duration = Duration::from_secs(8);

/// Overall deadline across all nodes in a cluster so large clusters with
/// firewalled/hanging kubelets cannot exhaust `COLLECT_TIMEOUT` in sequential
/// semaphore waves.
const NODE_STATS_OVERALL_BUDGET: Duration = Duration::from_secs(10);

/// Dedicated concurrency cap for optional kubelet `/stats/summary` calls so
/// slow kubelets never starve critical cluster-wide API lists.
const MAX_CONCURRENT_NODE_STATS: usize = 8;

/// Percent-encode a URL path segment so a node name cannot alter the
/// kubelet proxy path. Kubernetes node names are DNS-1123, but the
/// proxy URL is still interpolated.
pub(super) fn encode_path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                use std::fmt::Write as _;
                // Writing to a String cannot fail.
                let _infallible = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// A node's kubelet summary paired with the requested Kubernetes node name
/// and when that node answered, since the Unix epoch.
#[derive(Debug)]
pub(super) struct FetchedNodeStats {
    pub(super) node_name: String,
    pub(super) fetched_at: Duration,
    pub(super) summary: StatsSummary,
}

/// Cumulative pod network counters and PVC usage of one watched namespace.
#[derive(Debug, Default)]
pub(super) struct WatchedPodStats {
    pub(super) pod_net: HashMap<String, NetSample>,
    /// Keyed by claim name.
    pub(super) pvc: HashMap<String, Capacity>,
}

/// Per-node cumulative network counters, keyed by node name. Computing rates per node prevents a single
/// timed-out or newly added node from causing a phantom cluster-wide spike.
pub(super) fn extract_node_network(summaries: &[FetchedNodeStats]) -> HashMap<String, NetSample> {
    summaries
        .iter()
        .filter_map(|fetched| {
            let net = fetched.summary.node.network.as_ref()?;
            let sample = net.node_sample(fetched.fetched_at)?;
            Some((fetched.node_name.clone(), sample))
        })
        .collect()
}

/// Each node's root filesystem, keyed by node name. A node with a partial
/// summary is left out, so it cannot skew the cluster disk percentage.
pub(super) fn node_disks(summaries: &[FetchedNodeStats]) -> HashMap<String, Capacity> {
    summaries
        .iter()
        .filter_map(|fetched| {
            let fs = fetched.summary.node.fs.as_ref()?;
            let disk = known_capacity(fs.used_bytes, fs.capacity_bytes)?;
            Some((fetched.node_name.clone(), disk))
        })
        .collect()
}

/// Extract pod network counters and PVC usage for every namespace in `watched`
/// in a single O(pods) pass over all node summaries.
pub(super) fn extract_watched_pod_figures(
    summaries: &[FetchedNodeStats],
    watched: &HashSet<&str>,
) -> HashMap<String, WatchedPodStats> {
    let mut by_ns: HashMap<String, WatchedPodStats> = HashMap::with_capacity(watched.len());

    for fetched in summaries {
        for pod in &fetched.summary.pods {
            let ns = pod.pod_ref.namespace.as_str();
            if !watched.contains(ns) {
                continue;
            }
            let ns_stats = by_ns.entry(ns.to_string()).or_default();

            let sample = pod
                .network
                .as_ref()
                .and_then(|net| net.pod_sample(fetched.fetched_at));
            if let Some(sample) = sample {
                ns_stats.pod_net.insert(pod.pod_ref.name.clone(), sample);
            }

            // Several pods can mount one claim, each reporting the same
            // filesystem, so a claim is recorded once, never summed.
            for volume in &pod.volume {
                if let Some(claim) = &volume.pvc_ref
                    && let Some(usage) = known_capacity(volume.used_bytes, volume.capacity_bytes)
                {
                    ns_stats.pvc.insert(claim.name.clone(), usage);
                }
            }
        }
    }

    by_ns
}

/// Fetch the kubelet stats summary for a single node via the
/// node proxy API.
pub(super) async fn fetch_node_stats(
    client: &Client,
    node_name: &str,
) -> Result<StatsSummary, K8sError> {
    let encoded = encode_path_segment(node_name);
    let url = format!("/api/v1/nodes/{encoded}/proxy/stats/summary");

    let request = http::Request::get(&url)
        .body(Vec::new())
        .map_err(|source| K8sError::BuildStatsRequest {
            node: node_name.to_string(),
            source,
        })?;

    client
        .request::<StatsSummary>(request)
        .await
        .map_err(|source| K8sError::FetchNodeStats {
            node: node_name.to_string(),
            source: Box::new(source),
        })
}

fn unix_now() -> Duration {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
}

/// Kubelet stats of a poll's nodes.
#[derive(Debug)]
pub(super) enum StatsList {
    /// The nodes that answered. One that refused is left out silently,
    /// one that failed otherwise is logged and left out.
    Summaries(Vec<FetchedNodeStats>),
    /// Every node refused (no `nodes/proxy` permission); nothing logged.
    Forbidden,
}

/// Fetch kubelet stats summaries from the given cluster nodes.
///
/// Nodes are fetched concurrently with a dedicated concurrency cap
/// ([`MAX_CONCURRENT_NODE_STATS`]) and an overall deadline
/// ([`NODE_STATS_OVERALL_BUDGET`]) so large clusters with firewalled or slow
/// kubelets never starve cluster-wide API lists or push the poll past
/// `COLLECT_TIMEOUT`. Individual node failures are logged and skipped rather
/// than aborting the entire operation, except refusals: when every node
/// refused, the result is [`StatsList::Forbidden`] for the caller to report
/// once. Refusals mixed with other failures (or aborts) are not a verdict, so
/// the next poll tries again.
pub(super) async fn fetch_all_node_stats(client: &Client, node_names: &[String]) -> StatsList {
    let limit = Arc::new(Semaphore::new(MAX_CONCURRENT_NODE_STATS));
    let mut tasks = JoinSet::new();

    for name in node_names {
        if name.is_empty() {
            continue;
        }
        let client = client.clone();
        let name = name.clone();
        let limit = Arc::clone(&limit);
        tasks.spawn(async move {
            let _permit = limit.acquire_owned().await.ok();
            match tokio::time::timeout(NODE_STATS_TIMEOUT, fetch_node_stats(&client, &name)).await {
                Ok(Ok(summary)) => Ok(FetchedNodeStats {
                    node_name: name,
                    fetched_at: unix_now(),
                    summary,
                }),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(super::error::K8sError::NodeStatsTimeout { node: name }),
            }
        });
    }

    let tasks_spawned = tasks.len();
    let deadline = tokio::time::Instant::now() + NODE_STATS_OVERALL_BUDGET;
    let mut summaries = Vec::with_capacity(node_names.len());
    let mut refused = 0_usize;
    loop {
        let Ok(next) = tokio::time::timeout_at(deadline, tasks.join_next()).await else {
            let pending = tasks.len();
            tracing::warn!(
                "kubelet node stats exceeded {NODE_STATS_OVERALL_BUDGET:?}; \
                 keeping {}/{tasks_spawned} nodes and aborting {pending} remaining",
                summaries.len()
            );
            tasks.abort_all();
            break;
        };
        let Some(result) = next else {
            break;
        };
        match result {
            Ok(Ok(summary)) => summaries.push(summary),
            Ok(Err(K8sError::FetchNodeStats { source, .. })) if matches!(&*source, kube::Error::Api(status) if status.is_forbidden()) =>
            {
                refused += 1;
            }
            Ok(Err(e)) => {
                tracing::warn!("skipping node stats: {}", crate::error::error_chain(&e));
            }
            Err(e) => {
                tracing::warn!("node stats task panicked: {e}");
            }
        }
    }

    if refused > 0 && refused == tasks_spawned {
        return StatsList::Forbidden;
    }
    StatsList::Summaries(summaries)
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use super::*;

    fn bytes(samples: &HashMap<String, NetSample>, pod: &str) -> Option<(u64, u64)> {
        samples.get(pod).map(|s| (s.rx_bytes, s.tx_bytes))
    }

    fn fetched_json(node_name: &str, json: &str) -> FetchedNodeStats {
        FetchedNodeStats {
            node_name: node_name.to_string(),
            fetched_at: unix_now(),
            summary: serde_json::from_str(json).expect("parse stats"),
        }
    }

    #[test]
    fn extract_node_network_keys_per_requested_node() {
        let a = fetched_json(
            "n1",
            r#"{"node": {"nodeName": "n1", "network": {"rxBytes": 1, "txBytes": 2}}}"#,
        );
        let b = fetched_json(
            "n2",
            r#"{"node": {"network": {"rxBytes": 10, "txBytes": 20}}}"#,
        );
        let no_network = fetched_json("n3", r#"{"node": {}}"#);

        let samples = extract_node_network(&[a, b, no_network]);

        assert_eq!(bytes(&samples, "n1"), Some((1, 2)));
        assert_eq!(bytes(&samples, "n2"), Some((10, 20)));
        assert!(!samples.contains_key("n3"));
    }

    #[test]
    fn a_node_counts_every_uplink_at_the_kubelet_s_sample_time() {
        let node = fetched_json(
            "n1",
            r#"{"node": {"network": {
                "time": "1970-01-01T00:01:40Z",
                "name": "eth0", "rxBytes": 100, "txBytes": 10,
                "interfaces": [
                    {"name": "eth0", "rxBytes": 100, "txBytes": 10},
                    {"name": "eth1", "rxBytes": 50, "txBytes": 5},
                    {"name": "cali1", "rxBytes": 9, "txBytes": 9}
                ]
            }}}"#,
        );

        let sample = extract_node_network(&[node])["n1"];

        assert_eq!((sample.rx_bytes, sample.tx_bytes), (150, 15));
        assert_eq!(sample.at, Duration::from_secs(100));
    }

    #[test]
    fn node_disks_are_keyed_by_node_name_and_skip_partial_fs() {
        let named = fetched_json(
            "n1",
            r#"{"node": {"nodeName": "n1", "fs": {"usedBytes": 10, "capacityBytes": 100}}}"#,
        );
        let fallback_name = fetched_json(
            "n-fallback",
            r#"{"node": {"fs": {"usedBytes": 1, "capacityBytes": 2}}}"#,
        );
        let partial_fs = fetched_json(
            "n-partial",
            r#"{"node": {"nodeName": "n-partial", "fs": {"usedBytes": 50}}}"#,
        );
        let zero_cap = fetched_json(
            "n-zero",
            r#"{"node": {"nodeName": "n-zero", "fs": {"usedBytes": 0, "capacityBytes": 0}}}"#,
        );
        let no_fs = fetched_json("n2", r#"{"node": {"nodeName": "n2"}}"#);
        let summaries = [named, fallback_name, partial_fs, zero_cap, no_fs];

        let disks = node_disks(&summaries);

        assert_eq!(
            disks,
            HashMap::from([
                (
                    "n1".to_string(),
                    Capacity {
                        used_bytes: 10,
                        capacity_bytes: 100
                    }
                ),
                (
                    "n-fallback".to_string(),
                    Capacity {
                        used_bytes: 1,
                        capacity_bytes: 2
                    }
                ),
            ])
        );
    }

    #[test]
    fn pvc_usage_is_keyed_by_claim_once_per_namespace() {
        let summary = fetched_json(
            "n1",
            r#"{"node": {}, "pods": [
                {"podRef": {"name": "db-0", "namespace": "prod"}, "volume": [
                    {"usedBytes": 5, "capacityBytes": 10, "pvcRef": {"name": "data"}},
                    {"usedBytes": 1, "capacityBytes": 2, "pvcRef": {"name": "wal"}},
                    {"capacityBytes": 2, "pvcRef": {"name": "partial"}},
                    {"usedBytes": 99, "capacityBytes": 99}
                ]},
                {"podRef": {"name": "backup", "namespace": "prod"}, "volume": [
                    {"usedBytes": 5, "capacityBytes": 10, "pvcRef": {"name": "data"}}
                ]},
                {"podRef": {"name": "db-0", "namespace": "other"}, "volume": [
                    {"usedBytes": 7, "capacityBytes": 7, "pvcRef": {"name": "c"}}
                ]}
            ]}"#,
        );

        let by_ns = extract_watched_pod_figures(&[summary], &HashSet::from(["prod"]));

        let usage = |used_bytes, capacity_bytes| Capacity {
            used_bytes,
            capacity_bytes,
        };
        assert_eq!(by_ns.len(), 1);
        assert_eq!(
            by_ns["prod"].pvc,
            HashMap::from([
                ("data".to_string(), usage(5, 10)),
                ("wal".to_string(), usage(1, 2)),
            ])
        );
    }

    #[test]
    fn encode_path_segment_leaves_dns_names() {
        assert_eq!(encode_path_segment("worker-1.prod"), "worker-1.prod");
    }

    #[test]
    fn encode_path_segment_escapes_slash() {
        assert_eq!(encode_path_segment("a/b"), "a%2Fb");
    }

    // -- Kubelet stats JSON parsing --

    #[test]
    fn parse_stats_summary_full() {
        let json = r#"{
            "node": {
                "fs": {
                    "usedBytes": 50000000000,
                    "capacityBytes": 100000000000
                },
                "network": {
                    "rxBytes": 123456789,
                    "txBytes": 987654321
                }
            }
        }"#;
        let summary: StatsSummary = serde_json::from_str(json).expect("parse stats");

        let fs = summary.node.fs.expect("fs present");
        assert_eq!(fs.used_bytes, Some(50_000_000_000));
        assert_eq!(fs.capacity_bytes, Some(100_000_000_000));

        let net = summary.node.network.expect("network present");
        assert_eq!(net.rx_bytes, Some(123_456_789));
        assert_eq!(net.tx_bytes, Some(987_654_321));
    }

    #[test]
    fn parse_stats_summary_missing_optional_fields() {
        let json = r#"{
            "node": {
                "fs": {
                    "usedBytes": null,
                    "capacityBytes": null
                },
                "network": null
            }
        }"#;
        let summary: StatsSummary = serde_json::from_str(json).expect("parse stats");

        let fs = summary.node.fs.expect("fs present");
        assert_eq!(fs.used_bytes, None);
        assert_eq!(fs.capacity_bytes, None);
        assert!(summary.node.network.is_none());
    }

    #[test]
    fn parse_stats_summary_no_fs_no_network() {
        let json = r#"{"node": {}}"#;
        let summary: StatsSummary = serde_json::from_str(json).expect("parse stats");

        assert!(summary.node.fs.is_none());
        assert!(summary.node.network.is_none());
    }

    #[test]
    fn parse_stats_summary_extra_fields_ignored() {
        let json = r#"{
            "node": {
                "nodeName": "worker-1",
                "cpu": {"usageNanoCores": 500000000},
                "memory": {"usageBytes": 4294967296},
                "fs": {
                    "usedBytes": 10000000000,
                    "capacityBytes": 50000000000,
                    "availableBytes": 40000000000,
                    "inodes": 3276800,
                    "inodesFree": 3000000
                },
                "network": {
                    "name": "eth0",
                    "rxBytes": 1000000,
                    "txBytes": 2000000,
                    "rxErrors": 0,
                    "txErrors": 0
                },
                "systemContainers": []
            }
        }"#;
        let summary: StatsSummary = serde_json::from_str(json).expect("parse stats");

        let fs = summary.node.fs.expect("fs present");
        assert_eq!(fs.used_bytes, Some(10_000_000_000));
        assert_eq!(fs.capacity_bytes, Some(50_000_000_000));

        let net = summary.node.network.expect("network present");
        assert_eq!(net.rx_bytes, Some(1_000_000));
        assert_eq!(net.tx_bytes, Some(2_000_000));
    }

    #[test]
    fn parse_stats_summary_partial_fs() {
        let json = r#"{
            "node": {
                "fs": {
                    "usedBytes": 5000000000
                },
                "network": {
                    "txBytes": 100
                }
            }
        }"#;
        let summary: StatsSummary = serde_json::from_str(json).expect("parse stats");

        let fs = summary.node.fs.expect("fs present");
        assert_eq!(fs.used_bytes, Some(5_000_000_000));
        assert_eq!(fs.capacity_bytes, None);

        let net = summary.node.network.expect("network present");
        assert_eq!(net.rx_bytes, None);
        assert_eq!(net.tx_bytes, Some(100));
    }

    #[test]
    fn parse_stats_summary_with_pod_volumes() {
        let json = r#"{
            "node": {
                "fs": { "usedBytes": 100, "capacityBytes": 200 }
            },
            "pods": [
                {
                    "podRef": {
                        "name": "web-0",
                        "namespace": "default"
                    },
                    "volume": [
                        {
                            "usedBytes": 5000000000,
                            "capacityBytes": 10000000000,
                            "pvcRef": { "name": "data-web-0" }
                        },
                        {
                            "usedBytes": 100,
                            "capacityBytes": 200
                        }
                    ]
                },
                {
                    "podRef": {
                        "name": "worker-1",
                        "namespace": "default"
                    },
                    "volume": []
                }
            ]
        }"#;
        let summary: StatsSummary = serde_json::from_str(json).expect("parse stats");

        assert_eq!(summary.pods.len(), 2);
        assert_eq!(summary.pods[0].pod_ref.name, "web-0");
        assert_eq!(summary.pods[0].volume.len(), 2);
        assert_eq!(summary.pods[0].volume[0].used_bytes, Some(5_000_000_000));
        assert!(summary.pods[0].volume[0].pvc_ref.is_some());
        assert!(summary.pods[0].volume[1].pvc_ref.is_none());
        assert!(summary.pods[1].volume.is_empty());
    }

    #[test]
    fn parse_stats_summary_without_pods_field() {
        let json = r#"{"node": {}}"#;
        let summary: StatsSummary = serde_json::from_str(json).expect("parse stats");
        assert!(summary.pods.is_empty());
    }

    // -- Pod network deserialization --

    #[test]
    fn parse_pod_stats_with_network() {
        let json = r#"{
            "node": {},
            "pods": [
                {
                    "podRef": {
                        "name": "web-0",
                        "namespace": "default"
                    },
                    "volume": [],
                    "network": {
                        "rxBytes": 1000000,
                        "txBytes": 2000000
                    }
                },
                {
                    "podRef": {
                        "name": "worker-1",
                        "namespace": "default"
                    },
                    "volume": []
                }
            ]
        }"#;
        let summary: StatsSummary = serde_json::from_str(json).expect("parse stats");

        assert_eq!(summary.pods.len(), 2);
        let net = summary.pods[0].network.as_ref().expect("network present");
        assert_eq!(net.rx_bytes, Some(1_000_000));
        assert_eq!(net.tx_bytes, Some(2_000_000));
        assert!(summary.pods[1].network.is_none());
    }

    #[test]
    fn extract_pod_network_filters_namespace() {
        let json = r#"{
            "node": {},
            "pods": [
                {
                    "podRef": {
                        "name": "app-0",
                        "namespace": "prod"
                    },
                    "volume": [],
                    "network": {
                        "rxBytes": 100,
                        "txBytes": 200
                    }
                },
                {
                    "podRef": {
                        "name": "app-1",
                        "namespace": "staging"
                    },
                    "volume": [],
                    "network": {
                        "rxBytes": 300,
                        "txBytes": 400
                    }
                }
            ]
        }"#;
        let summary = fetched_json("n1", json);
        let by_ns = extract_watched_pod_figures(&[summary], &HashSet::from(["prod"]));
        let result = &by_ns["prod"].pod_net;

        assert_eq!(result.len(), 1);
        assert_eq!(bytes(result, "app-0"), Some((100, 200)));
        assert!(!result.contains_key("app-1"));
    }

    #[test]
    fn extract_pod_network_host_networked_sums_physical_interfaces() {
        let json = r#"{
            "node": {},
            "pods": [
                {
                    "podRef": {
                        "name": "gateway-0",
                        "namespace": "default"
                    },
                    "volume": [],
                    "network": {
                        "time": "2026-01-01T00:00:00Z",
                        "name": "",
                        "interfaces": [
                            {
                                "name": "enp97s0f0np0",
                                "rxBytes": 1000000,
                                "txBytes": 2000000
                            },
                            {
                                "name": "enp129s0f0np0",
                                "rxBytes": 500000,
                                "txBytes": 300000
                            },
                            {
                                "name": "enp97s0f0np0.100",
                                "rxBytes": 4444444,
                                "txBytes": 4444444
                            },
                            {
                                "name": "eth0.200",
                                "rxBytes": 3333333,
                                "txBytes": 3333333
                            },
                            {
                                "name": "bond0",
                                "rxBytes": 9999999,
                                "txBytes": 9999999
                            },
                            {
                                "name": "vxlan.calico",
                                "rxBytes": 8888888,
                                "txBytes": 8888888
                            },
                            {
                                "name": "cali09618ca5ab3",
                                "rxBytes": 7777777,
                                "txBytes": 7777777
                            }
                        ]
                    }
                }
            ]
        }"#;
        let summary = fetched_json("n1", json);
        let by_ns = extract_watched_pod_figures(&[summary], &HashSet::from(["default"]));
        let result = &by_ns["default"].pod_net;

        assert_eq!(result.len(), 1);
        // Only physical NICs (no VLAN sub-interfaces, bonds, or CNI veths) are summed.
        assert_eq!(bytes(result, "gateway-0"), Some((1_500_000, 2_300_000)));
    }

    #[test]
    fn extract_pod_network_missing_network() {
        let json = r#"{
            "node": {},
            "pods": [
                {
                    "podRef": {
                        "name": "no-net",
                        "namespace": "default"
                    },
                    "volume": []
                }
            ]
        }"#;
        let summary = fetched_json("n1", json);
        let by_ns = extract_watched_pod_figures(&[summary], &HashSet::from(["default"]));
        let result = by_ns.get("default").map(|s| &s.pod_net);

        assert!(result.is_none_or(HashMap::is_empty));
    }
}
