//! Permission-aware collection of non-pod Kubernetes resources:
//! Deployments, `StatefulSets`, `DaemonSets`, `CronJobs`, Services, PVCs, and
//! metadata-only `ConfigMap` counts.
//!
//! Every list uses lean deserialization types that skip heavy fields like
//! `PodTemplateSpec`. When watching several namespaces, each kind is listed
//! across the cluster first and grouped by namespace; a kind that is refused
//! there is remembered for the client and listed per namespace instead,
//! where refusals are also remembered.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use k8s_openapi::api::core::v1::ConfigMap;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use kube::api::{Api, ObjectMeta};
use kube::core::{NamespaceResourceScope, PartialObjectMeta};
use kube::{Client, Resource};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use super::list::{ListError, cached, lean_resource, list_within, namespace_of};
use crate::metrics::{
    NamespaceResources, PvcPhase, PvcSummary, ServiceSummary, WorkloadKind, WorkloadSummary,
};

/// Upper bound on listing one auxiliary resource kind.
const RESOURCES_BUDGET: Duration = Duration::from_secs(5);

// -- Lean deserialization types (skip PodTemplateSpec, status.conditions, etc.) --

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeploymentItem {
    #[serde(default)]
    metadata: ObjectMeta,
    #[serde(default)]
    spec: Option<ReplicasSpec>,
    #[serde(default)]
    status: Option<ReadyReplicasStatus>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StatefulSetItem {
    #[serde(default)]
    metadata: ObjectMeta,
    #[serde(default)]
    spec: Option<ReplicasSpec>,
    #[serde(default)]
    status: Option<ReadyReplicasStatus>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReplicasSpec {
    #[serde(default)]
    replicas: Option<i32>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadyReplicasStatus {
    #[serde(default)]
    ready_replicas: Option<i32>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct DaemonSetItem {
    #[serde(default)]
    metadata: ObjectMeta,
    #[serde(default)]
    status: Option<DaemonSetStatusItem>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct DaemonSetStatusItem {
    #[serde(default)]
    desired_number_scheduled: i32,
    #[serde(default)]
    number_ready: i32,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CronJobItem {
    #[serde(default)]
    metadata: ObjectMeta,
    #[serde(default)]
    spec: Option<CronJobSpecItem>,
    #[serde(default)]
    status: Option<CronJobStatusItem>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CronJobSpecItem {
    #[serde(default)]
    suspend: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CronJobStatusItem {
    #[serde(default)]
    active: Option<Vec<ActiveJobRef>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct ActiveJobRef {}

/// Lean deserialization view of `core/v1 Service`, also reused by Prometheus
/// service discovery so Services are never listed twice.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ServiceItem {
    #[serde(default)]
    pub(super) metadata: ObjectMeta,
    #[serde(default)]
    pub(super) spec: Option<ServiceSpecItem>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ServiceSpecItem {
    #[serde(default, rename = "clusterIP")]
    pub(super) cluster_ip: Option<String>,
    #[serde(default, rename = "type")]
    pub(super) type_: Option<String>,
    #[serde(default)]
    pub(super) ports: Option<Vec<ServicePortItem>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ServicePortItem {
    #[serde(default)]
    pub(super) name: Option<String>,
    #[serde(default)]
    pub(super) port: i32,
    #[serde(default)]
    pub(super) protocol: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PvcItem {
    #[serde(default)]
    metadata: ObjectMeta,
    #[serde(default)]
    spec: Option<PvcSpecItem>,
    #[serde(default)]
    status: Option<PvcStatusItem>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PvcSpecItem {
    #[serde(default)]
    resources: Option<PvcResourcesItem>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PvcResourcesItem {
    #[serde(default)]
    requests: Option<BTreeMap<String, Quantity>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PvcStatusItem {
    #[serde(default)]
    phase: Option<String>,
    #[serde(default)]
    capacity: Option<BTreeMap<String, Quantity>>,
}

lean_resource!(
    DeploymentItem,
    NamespaceResourceScope,
    "apps" / "v1",
    "Deployment",
    "deployments"
);
lean_resource!(
    StatefulSetItem,
    NamespaceResourceScope,
    "apps" / "v1",
    "StatefulSet",
    "statefulsets"
);
lean_resource!(
    DaemonSetItem,
    NamespaceResourceScope,
    "apps" / "v1",
    "DaemonSet",
    "daemonsets"
);
lean_resource!(
    CronJobItem,
    NamespaceResourceScope,
    "batch" / "v1",
    "CronJob",
    "cronjobs"
);
lean_resource!(
    ServiceItem,
    NamespaceResourceScope,
    "" / "v1",
    "Service",
    "services"
);
lean_resource!(
    PvcItem,
    NamespaceResourceScope,
    "" / "v1",
    "PersistentVolumeClaim",
    "persistentvolumeclaims"
);

/// A set of the resource kinds read here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Kinds(u8);

impl Kinds {
    const DEPLOYMENTS: Self = Self(1 << 0);
    const STATEFULSETS: Self = Self(1 << 1);
    const DAEMONSETS: Self = Self(1 << 2);
    const CRONJOBS: Self = Self(1 << 3);
    const SERVICES: Self = Self(1 << 4);
    const PVCS: Self = Self(1 << 5);
    const CONFIGMAPS: Self = Self(1 << 6);
    pub(super) const ALL: Self = Self((1 << 7) - 1);

    const fn of(workload: WorkloadKind) -> Self {
        match workload {
            WorkloadKind::Deployment => Self::DEPLOYMENTS,
            WorkloadKind::StatefulSet => Self::STATEFULSETS,
            WorkloadKind::DaemonSet => Self::DAEMONSETS,
            WorkloadKind::CronJob => Self::CRONJOBS,
        }
    }

    const fn has(self, kind: Self) -> bool {
        self.0 & kind.0 != 0
    }

    #[must_use]
    const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

/// What one round of lists found, in one namespace or across the cluster.
#[derive(Default)]
pub(super) struct Found {
    by_namespace: HashMap<String, NamespaceResources>,
    /// Kinds the credentials may not list, the ones skipped for that reason
    /// included.
    pub(super) refused: Kinds,
    /// Kinds whose list failed some other way, so nothing is known of them.
    failed: Kinds,
    /// Every Service listed, also those in unwatched namespaces, so finding
    /// Prometheus does not list them again.
    pub(super) services: Option<Vec<ServiceItem>>,
}

impl Found {
    /// Add one kind's list. Items outside `watched` are left out.
    fn add<K: Resource>(
        &mut self,
        kind: Kinds,
        listed: Option<Result<Vec<K>, ListError>>,
        scope: Scope<'_>,
        add: impl Fn(&mut NamespaceResources, &K),
    ) -> Option<Vec<K>> {
        match listed? {
            Ok(items) => {
                for item in &items {
                    let namespace = scope.namespace.unwrap_or_else(|| namespace_of(item.meta()));
                    if scope.watched.contains(namespace) {
                        add(
                            self.by_namespace.entry(namespace.to_string()).or_default(),
                            item,
                        );
                    }
                }
                Some(items)
            }
            Err(ListError::Forbidden) => {
                self.refused = self.refused.with(kind);
                None
            }
            Err(e) => {
                tracing::debug!(
                    "skipping a resource list in {}: {}",
                    scope.namespace.unwrap_or("all namespaces"),
                    crate::error::error_chain(&e)
                );
                self.failed = self.failed.with(kind);
                None
            }
        }
    }
}

/// Where to list: in `namespace`, or across the cluster when `None`.
#[derive(Clone, Copy)]
struct Scope<'a> {
    namespace: Option<&'a str>,
    watched: &'a HashSet<&'a str>,
}

/// List one kind, `unless` told not to.
async fn list_kind<K>(
    client: &Client,
    scope: Scope<'_>,
    unless: bool,
    limit: &Semaphore,
) -> Option<Result<Vec<K>, ListError>>
where
    K: Resource<DynamicType = (), Scope = NamespaceResourceScope>
        + Clone
        + serde::de::DeserializeOwned
        + std::fmt::Debug,
{
    if unless {
        return None;
    }
    let api: Api<K> = api_in(client, scope);
    Some(list_within(RESOURCES_BUDGET, limit, api.list(&cached())).await)
}

/// [`list_kind`] for `ConfigMap`s, metadata only: their data payloads are
/// never transferred.
async fn list_configmaps(
    client: &Client,
    scope: Scope<'_>,
    unless: bool,
    limit: &Semaphore,
) -> Option<Result<Vec<PartialObjectMeta<ConfigMap>>, ListError>> {
    if unless {
        return None;
    }
    let api: Api<ConfigMap> = api_in(client, scope);
    Some(list_within(RESOURCES_BUDGET, limit, api.list_metadata(&cached())).await)
}

fn api_in<K>(client: &Client, scope: Scope<'_>) -> Api<K>
where
    K: Resource<DynamicType = (), Scope = NamespaceResourceScope>,
{
    match scope.namespace {
        Some(namespace) => Api::namespaced(client.clone(), namespace),
        None => Api::all(client.clone()),
    }
}

/// List every kind not in `skip` concurrently.
async fn fetch(client: &Client, scope: Scope<'_>, skip: Kinds, limit: &Semaphore) -> Found {
    let (deployments, statefulsets, daemonsets, cronjobs, services, pvcs, configmaps) = tokio::join!(
        list_kind::<DeploymentItem>(client, scope, skip.has(Kinds::DEPLOYMENTS), limit),
        list_kind::<StatefulSetItem>(client, scope, skip.has(Kinds::STATEFULSETS), limit),
        list_kind::<DaemonSetItem>(client, scope, skip.has(Kinds::DAEMONSETS), limit),
        list_kind::<CronJobItem>(client, scope, skip.has(Kinds::CRONJOBS), limit),
        list_kind::<ServiceItem>(client, scope, skip.has(Kinds::SERVICES), limit),
        list_kind::<PvcItem>(client, scope, skip.has(Kinds::PVCS), limit),
        list_configmaps(client, scope, skip.has(Kinds::CONFIGMAPS), limit),
    );

    let mut found = Found::default();
    found.add(Kinds::DEPLOYMENTS, deployments, scope, |to, item| {
        to.workloads.extend(summarize_deployment(item));
    });
    found.add(Kinds::STATEFULSETS, statefulsets, scope, |to, item| {
        to.workloads.extend(summarize_statefulset(item));
    });
    found.add(Kinds::DAEMONSETS, daemonsets, scope, |to, item| {
        to.workloads.extend(summarize_daemonset(item));
    });
    found.add(Kinds::CRONJOBS, cronjobs, scope, |to, item| {
        to.workloads.extend(summarize_cronjob(item));
    });
    found.services = found.add(Kinds::SERVICES, services, scope, |to, item| {
        to.services.extend(summarize_service(item));
    });
    found.add(Kinds::PVCS, pvcs, scope, |to, item| {
        to.pvcs.extend(summarize_pvc(item));
    });
    found.add(Kinds::CONFIGMAPS, configmaps, scope, |to, _| {
        to.configmaps = Some(to.configmaps.unwrap_or(0).saturating_add(1));
    });
    found
}

/// List every kind across the cluster in one request each, keeping what is in
/// the `watched` namespaces. Kinds already `refused` are not asked for again.
pub(super) async fn fetch_cluster_resources(
    client: &Client,
    watched: &HashSet<&str>,
    refused: Kinds,
    limit: &Semaphore,
) -> Found {
    let scope = Scope {
        namespace: None,
        watched,
    };
    let mut found = Box::pin(fetch(client, scope, refused, limit)).await;
    found.refused = found.refused.with(refused);
    found
}

/// One namespace's resources, and which kinds are missing from them.
#[derive(Debug, Clone, Default)]
pub(super) struct NamespaceFound {
    resources: NamespaceResources,
    /// Kinds listed across the cluster, whether or not that succeeded: after
    /// a timeout or 5xx there, asking per namespace would only add load.
    covered: Kinds,
    failed: Kinds,
    pub(super) refused: Kinds,
}

impl NamespaceFound {
    /// `namespace`'s part of a cluster-wide round, if there was one. `refused`
    /// are the kinds already refused in the namespace itself.
    pub(super) fn from_cluster(
        cluster: Option<&mut Found>,
        namespace: &str,
        refused: Kinds,
    ) -> Self {
        let Some(cluster) = cluster else {
            return Self {
                refused,
                ..Self::default()
            };
        };
        Self {
            resources: cluster.by_namespace.remove(namespace).unwrap_or_default(),
            covered: Kinds::ALL.without(cluster.refused),
            failed: cluster.failed,
            refused,
        }
    }

    /// True only when every kind is refused, in the namespace and across the
    /// cluster.
    pub(super) fn all_refused(&self) -> bool {
        self.refused == Kinds::ALL
    }

    /// Whether a kind is missing that may be there next time.
    pub(super) fn is_partial(&self) -> bool {
        self.failed != Kinds::default()
    }

    /// The resources, `None` without any. A kind whose list failed keeps the
    /// items it had in `last`: they are not gone, only unknown for now.
    pub(super) fn or_last(self, last: Option<&NamespaceResources>) -> Option<NamespaceResources> {
        let Self {
            mut resources,
            failed,
            ..
        } = self;
        if let Some(last) = last {
            let workloads = last.workloads.iter();
            resources
                .workloads
                .extend(workloads.filter(|w| failed.has(Kinds::of(w.kind))).cloned());
            if failed.has(Kinds::SERVICES) {
                resources.services.clone_from(&last.services);
            }
            if failed.has(Kinds::PVCS) {
                resources.pvcs.clone_from(&last.pvcs);
            }
            if failed.has(Kinds::CONFIGMAPS) {
                resources.configmaps = last.configmaps;
            }
        }
        resources
            .workloads
            .sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
        resources.services.sort_by(|a, b| a.name.cmp(&b.name));
        resources.pvcs.sort_by(|a, b| a.name.cmp(&b.name));
        (!resources.is_empty()).then_some(resources)
    }
}

/// List the kinds `base` does not have yet in `namespace`, adding them to it.
pub(super) async fn fetch_namespace_resources(
    client: &Client,
    namespace: &str,
    mut base: NamespaceFound,
    limit: &Semaphore,
) -> NamespaceFound {
    let scope = Scope {
        namespace: Some(namespace),
        watched: &HashSet::from([namespace]),
    };
    let skip = base.refused.with(base.covered);
    let mut found = Box::pin(fetch(client, scope, skip, limit)).await;
    if let Some(here) = found.by_namespace.remove(namespace) {
        base.resources.workloads.extend(here.workloads);
        base.resources.services.extend(here.services);
        base.resources.pvcs.extend(here.pvcs);
        base.resources.configmaps = here.configmaps.or(base.resources.configmaps);
    }
    base.refused = base.refused.with(found.refused);
    base.failed = base.failed.with(found.failed);
    base
}

fn non_neg_u32(v: Option<i32>) -> u32 {
    v.and_then(|n| u32::try_from(n).ok()).unwrap_or(0)
}

fn summarize_deployment(dep: &DeploymentItem) -> Option<WorkloadSummary> {
    let (spec, status) = (dep.spec.as_ref(), dep.status.as_ref());
    summarize_replicated(WorkloadKind::Deployment, &dep.metadata, spec, status)
}

fn summarize_statefulset(sts: &StatefulSetItem) -> Option<WorkloadSummary> {
    let (spec, status) = (sts.spec.as_ref(), sts.status.as_ref());
    summarize_replicated(WorkloadKind::StatefulSet, &sts.metadata, spec, status)
}

/// A workload with a replica count, which Kubernetes defaults to 1.
fn summarize_replicated(
    kind: WorkloadKind,
    metadata: &ObjectMeta,
    spec: Option<&ReplicasSpec>,
    status: Option<&ReadyReplicasStatus>,
) -> Option<WorkloadSummary> {
    Some(WorkloadSummary {
        kind,
        name: metadata.name.clone()?,
        ready: non_neg_u32(status.and_then(|s| s.ready_replicas)),
        desired: spec
            .and_then(|s| s.replicas)
            .map_or(1, |replicas| u32::try_from(replicas).unwrap_or(0)),
        suspended: false,
    })
}

fn summarize_daemonset(ds: &DaemonSetItem) -> Option<WorkloadSummary> {
    let name = ds.metadata.name.clone()?;
    let status = ds.status.as_ref();
    let desired = non_neg_u32(status.map(|s| s.desired_number_scheduled));
    let ready = non_neg_u32(status.map(|s| s.number_ready));
    Some(WorkloadSummary {
        kind: WorkloadKind::DaemonSet,
        name,
        ready,
        desired,
        suspended: false,
    })
}

fn summarize_cronjob(cj: &CronJobItem) -> Option<WorkloadSummary> {
    let name = cj.metadata.name.clone()?;
    let suspended = cj.spec.as_ref().and_then(|s| s.suspend).unwrap_or(false);
    let active = cj
        .status
        .as_ref()
        .and_then(|s| s.active.as_ref())
        .map_or(0, |list| u32::try_from(list.len()).unwrap_or(u32::MAX));
    Some(WorkloadSummary {
        kind: WorkloadKind::CronJob,
        name,
        ready: active,
        desired: 0,
        suspended,
    })
}

fn summarize_service(svc: &ServiceItem) -> Option<ServiceSummary> {
    let name = svc.metadata.name.clone()?;
    let spec = svc.spec.as_ref();
    let kind = spec
        .and_then(|s| s.type_.clone())
        .unwrap_or_else(|| "ClusterIP".to_string());
    let ports = spec
        .and_then(|s| s.ports.as_deref())
        .unwrap_or_default()
        .iter()
        .map(|p| {
            let proto = p.protocol.as_deref().unwrap_or("TCP");
            format!("{}/{proto}", p.port)
        })
        .collect();
    Some(ServiceSummary { name, kind, ports })
}

fn summarize_pvc(pvc: &PvcItem) -> Option<PvcSummary> {
    let name = pvc.metadata.name.clone()?;
    let phase = match pvc
        .status
        .as_ref()
        .and_then(|s| s.phase.as_deref())
        .unwrap_or("")
    {
        "Bound" => PvcPhase::Bound,
        "Pending" => PvcPhase::Pending,
        "Lost" => PvcPhase::Lost,
        _ => PvcPhase::Unknown,
    };
    let capacity = pvc
        .status
        .as_ref()
        .and_then(|s| s.capacity.as_ref())
        .and_then(|m| m.get("storage"))
        .or_else(|| {
            pvc.spec
                .as_ref()
                .and_then(|s| s.resources.as_ref())
                .and_then(|r| r.requests.as_ref())
                .and_then(|m| m.get("storage"))
        })
        .map(|q| q.0.clone());
    Some(PvcSummary {
        name,
        phase,
        capacity,
        usage: None,
    })
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use std::collections::BTreeMap;

    use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
    use kube::api::ObjectMeta;

    use super::*;

    #[test]
    fn summarizes_workloads() {
        let dep = DeploymentItem {
            metadata: ObjectMeta {
                name: Some("api".to_string()),
                ..ObjectMeta::default()
            },
            spec: Some(ReplicasSpec { replicas: Some(3) }),
            status: Some(ReadyReplicasStatus {
                ready_replicas: Some(2),
            }),
        };
        assert_eq!(
            summarize_deployment(&dep).expect("dep"),
            WorkloadSummary {
                kind: WorkloadKind::Deployment,
                name: "api".to_string(),
                ready: 2,
                desired: 3,
                suspended: false,
            }
        );

        let sts = StatefulSetItem {
            metadata: ObjectMeta {
                name: Some("db".to_string()),
                ..ObjectMeta::default()
            },
            spec: Some(ReplicasSpec { replicas: Some(2) }),
            status: Some(ReadyReplicasStatus {
                ready_replicas: Some(2),
            }),
        };
        assert_eq!(
            summarize_statefulset(&sts).expect("sts").kind,
            WorkloadKind::StatefulSet
        );

        let ds = DaemonSetItem {
            metadata: ObjectMeta {
                name: Some("agent".to_string()),
                ..ObjectMeta::default()
            },
            status: Some(DaemonSetStatusItem {
                desired_number_scheduled: 4,
                number_ready: 3,
            }),
        };
        assert_eq!(summarize_daemonset(&ds).expect("ds").ready, 3);

        let cj = CronJobItem {
            metadata: ObjectMeta {
                name: Some("sweep".to_string()),
                ..ObjectMeta::default()
            },
            spec: Some(CronJobSpecItem {
                suspend: Some(true),
            }),
            status: Some(CronJobStatusItem {
                active: Some(vec![ActiveJobRef {}]),
            }),
        };
        let cj_summary = summarize_cronjob(&cj).expect("cj");
        assert!(cj_summary.suspended);
        assert_eq!(cj_summary.ready, 1);
    }

    #[test]
    fn summarizes_services_and_pvcs() {
        let svc = ServiceItem {
            metadata: ObjectMeta {
                name: Some("web".to_string()),
                ..ObjectMeta::default()
            },
            spec: Some(ServiceSpecItem {
                type_: Some("LoadBalancer".to_string()),
                ports: Some(vec![ServicePortItem {
                    port: 443,
                    protocol: Some("TCP".to_string()),
                    ..ServicePortItem::default()
                }]),
                ..ServiceSpecItem::default()
            }),
        };
        assert_eq!(
            summarize_service(&svc).expect("svc"),
            ServiceSummary {
                name: "web".to_string(),
                kind: "LoadBalancer".to_string(),
                ports: vec!["443/TCP".to_string()],
            }
        );

        let pvc = PvcItem {
            metadata: ObjectMeta {
                name: Some("data".to_string()),
                ..ObjectMeta::default()
            },
            spec: Some(PvcSpecItem {
                resources: Some(PvcResourcesItem {
                    requests: Some(BTreeMap::from([(
                        "storage".to_string(),
                        Quantity("20Gi".to_string()),
                    )])),
                }),
            }),
            status: Some(PvcStatusItem {
                phase: Some("Pending".to_string()),
                capacity: None,
            }),
        };
        assert_eq!(
            summarize_pvc(&pvc).expect("pvc"),
            PvcSummary {
                name: "data".to_string(),
                phase: PvcPhase::Pending,
                capacity: Some("20Gi".to_string()),
                usage: None,
            }
        );
    }

    #[test]
    fn deserializes_real_k8s_resource_json_skipping_pod_templates() {
        let dep: DeploymentItem = serde_json::from_str(
            r#"{
                "metadata": {"name": "api", "namespace": "prod"},
                "spec": {"replicas": 3, "template": {"spec": {"containers": [{"name": "a", "env": []}]}}},
                "status": {"readyReplicas": 2, "conditions": []}
            }"#,
        )
        .expect("deployment");
        let ds: DaemonSetItem = serde_json::from_str(
            r#"{
                "metadata": {"name": "agent", "namespace": "kube-system"},
                "status": {"desiredNumberScheduled": 5, "numberReady": 4}
            }"#,
        )
        .expect("daemonset");
        let cj: CronJobItem = serde_json::from_str(
            r#"{
                "metadata": {"name": "nightly", "namespace": "prod"},
                "spec": {"suspend": false, "schedule": "0 0 * * *"},
                "status": {"active": [{"name": "nightly-1", "uid": "u1"}]}
            }"#,
        )
        .expect("cronjob");
        let svc: ServiceItem = serde_json::from_str(
            r#"{
                "metadata": {"name": "prom", "namespace": "monitoring"},
                "spec": {"clusterIP": "10.96.0.10", "type": "ClusterIP", "ports": [{"name": "http-web", "port": 9090, "protocol": "TCP"}]}
            }"#,
        )
        .expect("service");
        let pvc: PvcItem = serde_json::from_str(
            r#"{
                "metadata": {"name": "pg-data", "namespace": "prod"},
                "spec": {"resources": {"requests": {"storage": "50Gi"}}},
                "status": {"phase": "Bound", "capacity": {"storage": "50Gi"}}
            }"#,
        )
        .expect("pvc");

        assert_eq!(summarize_deployment(&dep).expect("dep").ready, 2);
        assert_eq!(summarize_daemonset(&ds).expect("ds").desired, 5);
        assert_eq!(summarize_cronjob(&cj).expect("cj").ready, 1);
        assert_eq!(
            svc.spec.as_ref().and_then(|s| s.cluster_ip.as_deref()),
            Some("10.96.0.10")
        );
        assert_eq!(
            summarize_pvc(&pvc).expect("pvc").capacity.as_deref(),
            Some("50Gi")
        );
    }

    fn workload(kind: WorkloadKind, name: &str, ready: u32) -> WorkloadSummary {
        WorkloadSummary {
            kind,
            name: name.to_string(),
            ready,
            desired: 1,
            suspended: false,
        }
    }

    #[test]
    fn a_kind_that_failed_keeps_its_last_items_and_others_are_replaced() {
        let last = NamespaceResources {
            workloads: vec![
                workload(WorkloadKind::Deployment, "api", 0),
                workload(WorkloadKind::StatefulSet, "db", 1),
            ],
            configmaps: Some(3),
            ..NamespaceResources::default()
        };
        let found = NamespaceFound {
            resources: NamespaceResources {
                workloads: vec![workload(WorkloadKind::Deployment, "api", 1)],
                ..NamespaceResources::default()
            },
            failed: Kinds::STATEFULSETS,
            ..NamespaceFound::default()
        };

        let resources = found.or_last(Some(&last)).expect("workloads");

        assert_eq!(
            resources.workloads,
            [
                workload(WorkloadKind::Deployment, "api", 1),
                workload(WorkloadKind::StatefulSet, "db", 1),
            ]
        );
        assert_eq!(resources.configmaps, None, "listed, and there are none");
        assert_eq!(NamespaceFound::default().or_last(Some(&last)), None);
    }
}
