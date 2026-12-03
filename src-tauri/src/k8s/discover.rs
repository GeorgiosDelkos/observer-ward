//! Dynamic discovery of accessible namespaces and in-cluster Prometheus
//! services for exec-auth (`OpenBao` / `kubectl-bao`) and `auto_discover`
//! clusters.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use k8s_openapi::api::core::v1::Namespace;
use kube::Client;
use kube::api::{Api, ListParams};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::config::PrometheusService;

use super::prometheus;
use super::resources::{ServiceItem, ServicePortItem};

/// Budget for listing cluster namespaces during auto-discovery.
const DISCOVER_NS_BUDGET: Duration = Duration::from_secs(6);

/// Budget for listing services when probing for an in-cluster Prometheus.
const DISCOVER_PROM_LIST_BUDGET: Duration = Duration::from_secs(5);

/// Timeout for probing one candidate Prometheus service through the API proxy.
const PROM_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Maximum number of candidate Prometheus services probed per connection.
const MAX_PROM_PROBES: usize = 3;

/// Cap on per-namespace service listings when cluster-wide service listing is
/// forbidden.
const MAX_SERVICE_NAMESPACES: usize = 12;

/// Outcome of listing cluster namespaces for auto-discovery.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NamespaceDiscovery {
    Listed(Vec<String>),
    /// Credentials cannot list cluster-scoped `Namespace` objects.
    Forbidden,
    /// Transient error or timeout (already logged).
    Failed,
}

/// List all namespaces visible to `client`, sorted alphabetically, from the
/// API server watch cache (`resourceVersion=0`).
pub(super) async fn discover_namespaces(
    client: &Client,
    limit: &Arc<Semaphore>,
) -> NamespaceDiscovery {
    let _permit = limit.acquire().await.ok();
    let api: Api<Namespace> = Api::all(client.clone());
    let params = ListParams::default().match_any();
    let list = api.list_metadata(&params);
    let Ok(listed) = tokio::time::timeout(DISCOVER_NS_BUDGET, list).await else {
        tracing::warn!("listing namespaces for auto-discovery timed out");
        return NamespaceDiscovery::Failed;
    };
    match listed {
        Ok(list) => {
            let mut names: Vec<String> = list
                .items
                .into_iter()
                .filter_map(|ns| ns.metadata.name)
                .collect();
            names.sort();
            NamespaceDiscovery::Listed(names)
        }
        Err(kube::Error::Api(status)) if status.is_forbidden() => NamespaceDiscovery::Forbidden,
        Err(e) => {
            tracing::warn!(
                "cannot list namespaces for auto-discovery: {}",
                crate::error::error_chain(&e)
            );
            NamespaceDiscovery::Failed
        }
    }
}

/// Combine discovered, configured, and kubeconfig-default namespaces while
/// skipping any namespace previously rejected with `403 Forbidden`.
pub(super) fn merge_namespace_names(
    discovered: &[String],
    configured: &[String],
    context_ns: Option<&str>,
    forbidden: &HashSet<String>,
) -> Vec<String> {
    let mut names = BTreeSet::new();
    for ns in discovered.iter().chain(configured) {
        if !forbidden.contains(ns.as_str()) {
            names.insert(ns.clone());
        }
    }
    if let Some(ns) = context_ns
        && !forbidden.contains(ns)
    {
        names.insert(ns.to_string());
    }
    names.into_iter().collect()
}

/// Discover a reachable in-cluster Prometheus service through the Kubernetes
/// API service proxy. Reuses `prefetched_services` when the poll already
/// listed cluster services, probes the top candidates concurrently, and aborts
/// lower-ranked probes as soon as no uncompleted rank can beat the best match.
pub(super) async fn discover_prometheus(
    client: &Client,
    namespaces: &[String],
    prefetched_services: Option<&[ServiceItem]>,
    limit: &Arc<Semaphore>,
) -> Option<PrometheusService> {
    let fetched;
    let services: &[ServiceItem] = if let Some(existing) = prefetched_services {
        existing
    } else {
        fetched = list_candidate_services(client, namespaces, limit).await;
        &fetched
    };
    let candidates: Vec<PrometheusService> = rank_prometheus_candidates(services)
        .into_iter()
        .take(MAX_PROM_PROBES)
        .collect();
    if candidates.is_empty() {
        return None;
    }

    let mut pending_ranks: u8 = 0;
    let mut tasks = JoinSet::new();
    for (rank, candidate) in candidates.into_iter().enumerate() {
        pending_ranks |= 1_u8 << rank;
        let client = client.clone();
        let limit = Arc::clone(limit);
        tasks.spawn(async move {
            let _permit = limit.acquire_owned().await.ok();
            let ok =
                tokio::time::timeout(PROM_PROBE_TIMEOUT, prometheus::probe(&client, &candidate))
                    .await
                    .unwrap_or(false);
            (rank, ok.then_some(candidate))
        });
    }

    let mut best: Option<(usize, PrometheusService)> = None;
    while let Some(joined) = tasks.join_next().await {
        if let Ok((rank, found)) = joined {
            pending_ranks &= !(1_u8 << rank);
            if let Some(candidate) = found
                && best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank)
            {
                best = Some((rank, candidate));
            }
            // If every rank better than `best_rank` has already finished, no
            // remaining task can beat `best`; abort them immediately.
            if let Some((best_rank, _)) = &best {
                let better_mask = (1_u8 << *best_rank) - 1;
                if pending_ranks & better_mask == 0 {
                    tasks.abort_all();
                    break;
                }
            }
        }
    }
    if let Some((_, service)) = best {
        tracing::info!("auto-discovered Prometheus service {service}");
        return Some(service);
    }
    None
}

/// Conventional monitoring namespaces tried as a fallback when both
/// cluster-wide `list services` and `list namespaces` are forbidden.
const FALLBACK_MONITORING_NAMESPACES: [&str; 4] = [
    "monitoring",
    "prometheus",
    "observability",
    "kube-prometheus-stack",
];

async fn list_candidate_services(
    client: &Client,
    namespaces: &[String],
    limit: &Arc<Semaphore>,
) -> Vec<ServiceItem> {
    let params = ListParams::default().match_any();
    {
        let _permit = limit.acquire().await.ok();
        let all: Api<ServiceItem> = Api::all(client.clone());
        match tokio::time::timeout(DISCOVER_PROM_LIST_BUDGET, all.list(&params)).await {
            Ok(Ok(list)) => return list.items,
            Ok(Err(kube::Error::Api(status))) if status.is_forbidden() => {
                // Only fall back to per-namespace service listing on 403; on a
                // timeout or 5xx, fanning out 12 more requests makes load worse.
            }
            Ok(Err(e)) => {
                tracing::debug!(
                    "skipping Prometheus service discovery after list failure: {}",
                    crate::error::error_chain(&e)
                );
                return Vec::new();
            }
            Err(_) => {
                tracing::debug!("skipping Prometheus service discovery after list timeout");
                return Vec::new();
            }
        }
    }

    // Fall back to searching accessible namespaces plus conventional
    // monitoring namespaces, prioritizing monitoring-like ones first.
    let mut unique: BTreeSet<&str> = namespaces.iter().map(String::as_str).collect();
    for fallback in FALLBACK_MONITORING_NAMESPACES {
        unique.insert(fallback);
    }
    let mut ordered: Vec<&str> = unique.into_iter().collect();
    ordered.sort_by_key(|ns| (!is_monitoring_namespace(ns), *ns));

    let mut tasks = JoinSet::new();
    for ns in ordered.into_iter().take(MAX_SERVICE_NAMESPACES) {
        let api: Api<ServiceItem> = Api::namespaced(client.clone(), ns);
        let params = params.clone();
        let limit = Arc::clone(limit);
        tasks.spawn(async move {
            let _permit = limit.acquire_owned().await.ok();
            tokio::time::timeout(DISCOVER_PROM_LIST_BUDGET, api.list(&params))
                .await
                .ok()
                .and_then(Result::ok)
                .map(|list| list.items)
                .unwrap_or_default()
        });
    }

    let mut services = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Ok(items) = joined {
            services.extend(items);
        }
    }
    services
}

/// Names of Prometheus companion components that are not the Prometheus HTTP
/// query server.
const COMPANION_EXCLUSIONS: [&str; 10] = [
    "operator",
    "alertmanager",
    "pushgateway",
    "exporter",
    "blackbox",
    "adapter",
    "operated",
    "kube-state-metrics",
    "grafana",
    "webhook",
];

fn is_monitoring_namespace(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("monitor")
        || lower.contains("prom")
        || lower.contains("observ")
        || lower.contains("metric")
}

fn has_prometheus_label(service: &ServiceItem) -> bool {
    let Some(labels) = service.metadata.labels.as_ref() else {
        return false;
    };
    let is_prom = |v: &str| v == "prometheus" || v == "kube-prometheus-stack-prometheus";
    labels
        .get("app.kubernetes.io/name")
        .is_some_and(|v| is_prom(v))
        || labels.get("app").is_some_and(|v| is_prom(v))
}

fn is_companion_service(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    COMPANION_EXCLUSIONS.iter().any(|word| lower.contains(word))
}

/// Select the best HTTP query port for a Prometheus service.
fn pick_prometheus_port(ports: &[ServicePortItem]) -> Option<String> {
    let tcp_ports: Vec<&ServicePortItem> = ports
        .iter()
        .filter(|p| p.protocol.as_deref().unwrap_or("TCP") == "TCP" && p.port > 0)
        .collect();
    if tcp_ports.is_empty() {
        return None;
    }

    let preferred_name = |p: &&ServicePortItem| {
        p.name.as_deref().is_some_and(|name| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "http-web" | "web" | "http" | "prometheus" | "prom"
            )
        })
    };
    let preferred_port = |p: &&ServicePortItem| matches!(p.port, 9090 | 80 | 8080);

    let chosen = tcp_ports
        .iter()
        .find(|p| preferred_name(p))
        .or_else(|| tcp_ports.iter().find(|p| preferred_port(p)))
        .or_else(|| tcp_ports.first())?;
    u16::try_from(chosen.port).ok().map(|p| p.to_string())
}

/// Filter and rank candidate Prometheus services, best match first.
pub(super) fn rank_prometheus_candidates(services: &[ServiceItem]) -> Vec<PrometheusService> {
    let mut scored: Vec<(bool, bool, usize, PrometheusService)> = services
        .iter()
        .filter_map(|svc| {
            let name = svc.metadata.name.as_deref()?;
            let namespace = svc.metadata.namespace.as_deref()?;
            if is_companion_service(name) {
                return None;
            }
            let labeled = has_prometheus_label(svc);
            let named = name.to_ascii_lowercase().contains("prometheus");
            if !labeled && !named {
                return None;
            }
            let spec = svc.spec.as_ref()?;
            // Kubernetes `services/proxy` cannot proxy headless or ExternalName services.
            if spec.cluster_ip.as_deref() == Some("None")
                || spec.type_.as_deref() == Some("ExternalName")
            {
                return None;
            }
            let ports = spec.ports.as_deref()?;
            let port = pick_prometheus_port(ports)?;
            let parsed: PrometheusService = format!("{namespace}/{name}:{port}").parse().ok()?;
            let in_mon_ns = is_monitoring_namespace(namespace);
            Some((!labeled, !in_mon_ns, name.len(), parsed))
        })
        .collect();

    scored.sort_by(|a, b| {
        (a.0, a.1, a.2, &a.3.namespace, &a.3.service).cmp(&(
            b.0,
            b.1,
            b.2,
            &b.3.namespace,
            &b.3.service,
        ))
    });
    scored.into_iter().map(|(_, _, _, svc)| svc).collect()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use kube::api::ObjectMeta;

    use super::super::resources::{ServiceItem, ServicePortItem, ServiceSpecItem};
    use super::{merge_namespace_names, rank_prometheus_candidates};

    fn service(
        namespace: &str,
        name: &str,
        labels: &[(&str, &str)],
        ports: &[(Option<&str>, i32)],
    ) -> ServiceItem {
        ServiceItem {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                namespace: Some(namespace.to_string()),
                labels: Some(
                    labels
                        .iter()
                        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                        .collect::<BTreeMap<_, _>>(),
                ),
                ..ObjectMeta::default()
            },
            spec: Some(ServiceSpecItem {
                ports: Some(
                    ports
                        .iter()
                        .map(|(pname, port)| ServicePortItem {
                            name: pname.map(str::to_string),
                            port: *port,
                            protocol: None,
                        })
                        .collect(),
                ),
                ..ServiceSpecItem::default()
            }),
        }
    }

    #[test]
    fn merge_namespaces_unions_and_excludes_forbidden() {
        let discovered = ["alpha", "kube-system", "prod"].map(String::from);
        let configured = ["prod", "staging"].map(String::from);
        let forbidden = HashSet::from(["kube-system".to_string()]);

        let merged = merge_namespace_names(&discovered, &configured, Some("app"), &forbidden);
        assert_eq!(merged, ["alpha", "app", "prod", "staging"]);
    }

    #[test]
    fn rank_prometheus_prefers_labeled_server_and_skips_companions() {
        let services = [
            service(
                "monitoring",
                "prometheus-operated",
                &[("app", "prometheus")],
                &[(Some("http-web"), 9090)],
            ),
            service(
                "monitoring",
                "prometheus-node-exporter",
                &[],
                &[(Some("metrics"), 9100)],
            ),
            service(
                "monitoring",
                "prometheus-postgres-exporter",
                &[],
                &[(Some("http"), 9187)],
            ),
            service(
                "monitoring",
                "kube-prometheus-stack-alertmanager",
                &[],
                &[(Some("http-web"), 9093)],
            ),
            service(
                "monitoring",
                "kube-prometheus-stack-kube-state-metrics",
                &[],
                &[(Some("http"), 8080)],
            ),
            service(
                "monitoring",
                "kube-prometheus-stack-grafana",
                &[],
                &[(Some("http"), 80)],
            ),
            service(
                "default",
                "my-prometheus",
                &[],
                &[(Some("metrics"), 9100), (Some("http"), 9090)],
            ),
            service(
                "monitoring",
                "kube-prometheus-stack-prometheus",
                &[("app.kubernetes.io/name", "prometheus")],
                &[(Some("reloader-web"), 8080), (Some("http-web"), 9090)],
            ),
            // Headless and ExternalName services cannot be proxied and must be skipped.
            ServiceItem {
                spec: Some(ServiceSpecItem {
                    cluster_ip: Some("None".to_string()),
                    ports: Some(vec![ServicePortItem {
                        name: Some("web".to_string()),
                        port: 9090,
                        protocol: None,
                    }]),
                    ..ServiceSpecItem::default()
                }),
                ..service("monitoring", "prometheus-headless", &[], &[])
            },
            ServiceItem {
                spec: Some(ServiceSpecItem {
                    type_: Some("ExternalName".to_string()),
                    ports: Some(vec![ServicePortItem {
                        name: Some("web".to_string()),
                        port: 9090,
                        protocol: None,
                    }]),
                    ..ServiceSpecItem::default()
                }),
                ..service("monitoring", "prometheus-ext", &[], &[])
            },
        ];

        let ranked: Vec<String> = rank_prometheus_candidates(&services)
            .into_iter()
            .map(|s| s.to_string())
            .collect();

        assert_eq!(
            ranked,
            [
                "monitoring/kube-prometheus-stack-prometheus:9090",
                "default/my-prometheus:9090",
            ]
        );
    }
}
