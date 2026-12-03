//! Permission-aware collection of non-pod Kubernetes resources:
//! Deployments, `StatefulSets`, `DaemonSets`, `CronJobs`, Services, PVCs, and
//! metadata-only `ConfigMap` counts.
//!
//! Every list runs from the API server watch cache (`resourceVersion=0`)
//! within a tight budget using lean deserialization types that skip heavy
//! fields like `PodTemplateSpec`. When watching multiple namespaces, cluster-wide
//! `Api::all` lists are tried first and grouped by namespace; any kind that
//! returns `403 Forbidden` at cluster scope is remembered for the client and
//! falls back to per-namespace listing, where per-namespace `403`s are also
//! remembered.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use k8s_openapi::api::core::v1::ConfigMap;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use kube::api::{Api, ListParams, ObjectMeta};
use kube::core::NamespaceResourceScope;
use kube::{Client, Resource};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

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

macro_rules! impl_namespaced_resource {
    ($ty:ty, $kind:literal, $group:literal, $version:literal, $plural:literal) => {
        impl Resource for $ty {
            type DynamicType = ();
            type Scope = NamespaceResourceScope;

            fn kind(_dt: &()) -> Cow<'_, str> {
                $kind.into()
            }
            fn group(_dt: &()) -> Cow<'_, str> {
                $group.into()
            }
            fn version(_dt: &()) -> Cow<'_, str> {
                $version.into()
            }
            fn plural(_dt: &()) -> Cow<'_, str> {
                $plural.into()
            }
            fn meta(&self) -> &ObjectMeta {
                &self.metadata
            }
            fn meta_mut(&mut self) -> &mut ObjectMeta {
                &mut self.metadata
            }
        }
    };
}

impl_namespaced_resource!(DeploymentItem, "Deployment", "apps", "v1", "deployments");
impl_namespaced_resource!(StatefulSetItem, "StatefulSet", "apps", "v1", "statefulsets");
impl_namespaced_resource!(DaemonSetItem, "DaemonSet", "apps", "v1", "daemonsets");
impl_namespaced_resource!(CronJobItem, "CronJob", "batch", "v1", "cronjobs");
impl_namespaced_resource!(ServiceItem, "Service", "", "v1", "services");
impl_namespaced_resource!(
    PvcItem,
    "PersistentVolumeClaim",
    "",
    "v1",
    "persistentvolumeclaims"
);

/// Resource kinds already refused (`403 Forbidden`) for one namespace or at
/// cluster scope under the current client.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one refusal flag per independent Kubernetes API resource kind"
)]
pub(super) struct ResourceRefusals {
    pub(super) deployments: bool,
    pub(super) statefulsets: bool,
    pub(super) daemonsets: bool,
    pub(super) cronjobs: bool,
    pub(super) services: bool,
    pub(super) pvcs: bool,
    pub(super) configmaps: bool,
}

impl ResourceRefusals {
    /// True only when every single auxiliary resource kind returned `403`.
    pub(super) const fn all_forbidden(self) -> bool {
        self.deployments
            && self.statefulsets
            && self.daemonsets
            && self.cronjobs
            && self.services
            && self.pvcs
            && self.configmaps
    }
}

/// Output of cluster-wide (`Api::all`) auxiliary resource collection.
#[derive(Default)]
pub(super) struct ClusterResources {
    /// Resources collected at cluster scope, grouped by watched namespace.
    pub(super) by_namespace: HashMap<String, NamespaceResources>,
    /// Updated cluster-scope `403 Forbidden` flags.
    pub(super) cluster_refused: ResourceRefusals,
    /// Kinds that succeeded at cluster scope and do not need per-namespace
    /// fallback queries.
    pub(super) covered: ResourceRefusals,
    /// Raw cluster-wide services when `Api::<ServiceItem>::all` succeeded,
    /// available for Prometheus auto-discovery without re-listing services.
    pub(super) services: Option<Vec<ServiceItem>>,
}

enum ResourceOutcome<T> {
    Ok(T),
    Forbidden,
    /// Not attempted because it was already skipped/refused.
    Skipped,
    /// Attempted and hit a timeout or non-403 error; do not fan out
    /// per-namespace retries on the same poll.
    Failed,
}

async fn list_kind_namespaced<K>(
    client: &Client,
    namespace: &str,
    skip: bool,
    limit: &Arc<Semaphore>,
) -> ResourceOutcome<Vec<K>>
where
    K: Resource<Scope = NamespaceResourceScope>
        + Clone
        + serde::de::DeserializeOwned
        + std::fmt::Debug,
    <K as Resource>::DynamicType: Default,
{
    if skip {
        return ResourceOutcome::Skipped;
    }
    let _permit = limit.acquire().await.ok();
    let api: Api<K> = Api::namespaced(client.clone(), namespace);
    let params = ListParams::default().match_any();
    let Ok(listed) = tokio::time::timeout(RESOURCES_BUDGET, api.list(&params)).await else {
        return ResourceOutcome::Skipped;
    };
    match listed {
        Ok(list) => ResourceOutcome::Ok(list.items),
        Err(kube::Error::Api(status)) if status.is_forbidden() => ResourceOutcome::Forbidden,
        Err(e) => {
            tracing::debug!(
                "skipping {} list in {namespace}: {}",
                K::kind(&K::DynamicType::default()),
                crate::error::error_chain(&e)
            );
            ResourceOutcome::Skipped
        }
    }
}

async fn list_kind_all<K>(
    client: &Client,
    skip: bool,
    limit: &Arc<Semaphore>,
) -> ResourceOutcome<Vec<K>>
where
    K: Resource + Clone + serde::de::DeserializeOwned + std::fmt::Debug,
    <K as Resource>::DynamicType: Default,
{
    if skip {
        return ResourceOutcome::Skipped;
    }
    let _permit = limit.acquire().await.ok();
    let api: Api<K> = Api::all(client.clone());
    let params = ListParams::default().match_any();
    let Ok(listed) = tokio::time::timeout(RESOURCES_BUDGET, api.list(&params)).await else {
        return ResourceOutcome::Failed;
    };
    match listed {
        Ok(list) => ResourceOutcome::Ok(list.items),
        Err(kube::Error::Api(status)) if status.is_forbidden() => ResourceOutcome::Forbidden,
        Err(e) => {
            tracing::debug!(
                "skipping cluster-wide {} list: {}",
                K::kind(&K::DynamicType::default()),
                crate::error::error_chain(&e)
            );
            ResourceOutcome::Failed
        }
    }
}

async fn count_configmaps_namespaced(
    client: &Client,
    namespace: &str,
    skip: bool,
    limit: &Arc<Semaphore>,
) -> ResourceOutcome<u32> {
    if skip {
        return ResourceOutcome::Skipped;
    }
    let _permit = limit.acquire().await.ok();
    let api: Api<ConfigMap> = Api::namespaced(client.clone(), namespace);
    let params = ListParams::default().match_any();
    // Metadata-only list: never transfer ConfigMap data payloads.
    let Ok(listed) = tokio::time::timeout(RESOURCES_BUDGET, api.list_metadata(&params)).await
    else {
        return ResourceOutcome::Skipped;
    };
    match listed {
        Ok(list) => ResourceOutcome::Ok(u32::try_from(list.items.len()).unwrap_or(u32::MAX)),
        Err(kube::Error::Api(status)) if status.is_forbidden() => ResourceOutcome::Forbidden,
        Err(e) => {
            tracing::debug!(
                "skipping ConfigMap list in {namespace}: {}",
                crate::error::error_chain(&e)
            );
            ResourceOutcome::Skipped
        }
    }
}

async fn count_configmaps_all(
    client: &Client,
    watched: &HashSet<&str>,
    skip: bool,
    limit: &Arc<Semaphore>,
) -> ResourceOutcome<HashMap<String, u32>> {
    if skip {
        return ResourceOutcome::Skipped;
    }
    let _permit = limit.acquire().await.ok();
    let api: Api<ConfigMap> = Api::all(client.clone());
    let params = ListParams::default().match_any();
    let Ok(listed) = tokio::time::timeout(RESOURCES_BUDGET, api.list_metadata(&params)).await
    else {
        return ResourceOutcome::Failed;
    };
    match listed {
        Ok(list) => {
            let mut counts: HashMap<String, u32> = HashMap::new();
            for item in list.items {
                if let Some(ns) = item.metadata.namespace.as_deref()
                    && watched.contains(ns)
                {
                    let count = counts.entry(ns.to_string()).or_insert(0);
                    *count = count.saturating_add(1);
                }
            }
            ResourceOutcome::Ok(counts)
        }
        Err(kube::Error::Api(status)) if status.is_forbidden() => ResourceOutcome::Forbidden,
        Err(e) => {
            tracing::debug!(
                "skipping cluster-wide ConfigMap list: {}",
                crate::error::error_chain(&e)
            );
            ResourceOutcome::Failed
        }
    }
}

/// Group one cluster-wide list outcome into `by_namespace` for watched
/// namespaces, updating `covered` or `refused`.
fn fold_cluster_items<T>(
    outcome: ResourceOutcome<Vec<T>>,
    watched: &HashSet<&str>,
    by_namespace: &mut HashMap<String, NamespaceResources>,
    covered: &mut bool,
    refused: &mut bool,
    namespace_of: impl Fn(&T) -> Option<&str>,
    push: impl Fn(&mut NamespaceResources, &T),
) -> Option<Vec<T>> {
    match outcome {
        ResourceOutcome::Ok(items) => {
            *covered = true;
            for item in &items {
                if let Some(ns) = namespace_of(item)
                    && watched.contains(ns)
                {
                    push(by_namespace.entry(ns.to_string()).or_default(), item);
                }
            }
            Some(items)
        }
        ResourceOutcome::Forbidden => {
            *refused = true;
            None
        }
        ResourceOutcome::Failed => {
            // Suppress per-namespace fan-out for this poll after a cluster-wide
            // timeout or 5xx; next poll will retry cluster-wide.
            *covered = true;
            None
        }
        ResourceOutcome::Skipped => None,
    }
}

/// Fetch every permitted auxiliary resource kind cluster-wide (`Api::all`) in
/// one request per kind, grouping summaries into `watched` namespaces. Kinds
/// refused with `403` are recorded in `cluster_refused` so callers fall back
/// to per-namespace listing for only those kinds.
pub(super) async fn fetch_cluster_resources(
    client: &Client,
    watched: &HashSet<&str>,
    mut cluster_refused: ResourceRefusals,
    limit: &Arc<Semaphore>,
) -> ClusterResources {
    if watched.is_empty() || cluster_refused.all_forbidden() {
        return ClusterResources {
            cluster_refused,
            ..ClusterResources::default()
        };
    }

    let (deployments, statefulsets, daemonsets, cronjobs, services, pvcs, configmaps) = tokio::join!(
        list_kind_all::<DeploymentItem>(client, cluster_refused.deployments, limit),
        list_kind_all::<StatefulSetItem>(client, cluster_refused.statefulsets, limit),
        list_kind_all::<DaemonSetItem>(client, cluster_refused.daemonsets, limit),
        list_kind_all::<CronJobItem>(client, cluster_refused.cronjobs, limit),
        list_kind_all::<ServiceItem>(client, cluster_refused.services, limit),
        list_kind_all::<PvcItem>(client, cluster_refused.pvcs, limit),
        count_configmaps_all(client, watched, cluster_refused.configmaps, limit),
    );

    let mut by_namespace: HashMap<String, NamespaceResources> =
        HashMap::with_capacity(watched.len());
    let mut covered = ResourceRefusals::default();

    fold_cluster_items(
        deployments,
        watched,
        &mut by_namespace,
        &mut covered.deployments,
        &mut cluster_refused.deployments,
        |d| d.metadata.namespace.as_deref(),
        |res, d| res.workloads.extend(summarize_deployment(d)),
    );
    fold_cluster_items(
        statefulsets,
        watched,
        &mut by_namespace,
        &mut covered.statefulsets,
        &mut cluster_refused.statefulsets,
        |s| s.metadata.namespace.as_deref(),
        |res, s| res.workloads.extend(summarize_statefulset(s)),
    );
    fold_cluster_items(
        daemonsets,
        watched,
        &mut by_namespace,
        &mut covered.daemonsets,
        &mut cluster_refused.daemonsets,
        |d| d.metadata.namespace.as_deref(),
        |res, d| res.workloads.extend(summarize_daemonset(d)),
    );
    fold_cluster_items(
        cronjobs,
        watched,
        &mut by_namespace,
        &mut covered.cronjobs,
        &mut cluster_refused.cronjobs,
        |c| c.metadata.namespace.as_deref(),
        |res, c| res.workloads.extend(summarize_cronjob(c)),
    );
    let raw_services = fold_cluster_items(
        services,
        watched,
        &mut by_namespace,
        &mut covered.services,
        &mut cluster_refused.services,
        |s| s.metadata.namespace.as_deref(),
        |res, s| res.services.extend(summarize_service(s)),
    );
    fold_cluster_items(
        pvcs,
        watched,
        &mut by_namespace,
        &mut covered.pvcs,
        &mut cluster_refused.pvcs,
        |p| p.metadata.namespace.as_deref(),
        |res, p| res.pvcs.extend(summarize_pvc(p)),
    );
    match configmaps {
        ResourceOutcome::Ok(counts) => {
            covered.configmaps = true;
            for (ns, count) in counts {
                if count > 0 {
                    by_namespace.entry(ns).or_default().configmaps = Some(count);
                }
            }
        }
        ResourceOutcome::Forbidden => cluster_refused.configmaps = true,
        ResourceOutcome::Failed => covered.configmaps = true,
        ResourceOutcome::Skipped => {}
    }

    ClusterResources {
        by_namespace,
        cluster_refused,
        covered,
        services: raw_services,
    }
}

/// Fetch every permitted auxiliary resource kind in `namespace` that was not
/// already `covered` by a cluster-wide fetch, merging into `base` and updating
/// `refused` with any newly forbidden kinds.
pub(super) async fn fetch_namespace_resources(
    client: &Client,
    namespace: &str,
    mut refused: ResourceRefusals,
    covered: ResourceRefusals,
    base: Option<NamespaceResources>,
    limit: &Arc<Semaphore>,
) -> (Option<NamespaceResources>, ResourceRefusals) {
    let mut out = base.unwrap_or_default();

    let (deployments, statefulsets, daemonsets, cronjobs, services, pvcs, configmaps) = tokio::join!(
        list_kind_namespaced::<DeploymentItem>(
            client,
            namespace,
            refused.deployments || covered.deployments,
            limit,
        ),
        list_kind_namespaced::<StatefulSetItem>(
            client,
            namespace,
            refused.statefulsets || covered.statefulsets,
            limit,
        ),
        list_kind_namespaced::<DaemonSetItem>(
            client,
            namespace,
            refused.daemonsets || covered.daemonsets,
            limit,
        ),
        list_kind_namespaced::<CronJobItem>(
            client,
            namespace,
            refused.cronjobs || covered.cronjobs,
            limit,
        ),
        list_kind_namespaced::<ServiceItem>(
            client,
            namespace,
            refused.services || covered.services,
            limit,
        ),
        list_kind_namespaced::<PvcItem>(client, namespace, refused.pvcs || covered.pvcs, limit),
        count_configmaps_namespaced(
            client,
            namespace,
            refused.configmaps || covered.configmaps,
            limit,
        ),
    );

    match deployments {
        ResourceOutcome::Ok(items) => {
            out.workloads
                .extend(items.iter().filter_map(summarize_deployment));
        }
        ResourceOutcome::Forbidden => refused.deployments = true,
        ResourceOutcome::Skipped | ResourceOutcome::Failed => {}
    }
    match statefulsets {
        ResourceOutcome::Ok(items) => {
            out.workloads
                .extend(items.iter().filter_map(summarize_statefulset));
        }
        ResourceOutcome::Forbidden => refused.statefulsets = true,
        ResourceOutcome::Skipped | ResourceOutcome::Failed => {}
    }
    match daemonsets {
        ResourceOutcome::Ok(items) => {
            out.workloads
                .extend(items.iter().filter_map(summarize_daemonset));
        }
        ResourceOutcome::Forbidden => refused.daemonsets = true,
        ResourceOutcome::Skipped | ResourceOutcome::Failed => {}
    }
    match cronjobs {
        ResourceOutcome::Ok(items) => {
            out.workloads
                .extend(items.iter().filter_map(summarize_cronjob));
        }
        ResourceOutcome::Forbidden => refused.cronjobs = true,
        ResourceOutcome::Skipped | ResourceOutcome::Failed => {}
    }
    match services {
        ResourceOutcome::Ok(items) => {
            out.services = items.iter().filter_map(summarize_service).collect();
        }
        ResourceOutcome::Forbidden => refused.services = true,
        ResourceOutcome::Skipped | ResourceOutcome::Failed => {}
    }
    match pvcs {
        ResourceOutcome::Ok(items) => {
            out.pvcs = items.iter().filter_map(summarize_pvc).collect();
        }
        ResourceOutcome::Forbidden => refused.pvcs = true,
        ResourceOutcome::Skipped | ResourceOutcome::Failed => {}
    }
    match configmaps {
        ResourceOutcome::Ok(count) => out.configmaps = (count > 0).then_some(count),
        ResourceOutcome::Forbidden => refused.configmaps = true,
        ResourceOutcome::Skipped | ResourceOutcome::Failed => {}
    }

    out.workloads
        .sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
    out.services.sort_by(|a, b| a.name.cmp(&b.name));
    out.pvcs.sort_by(|a, b| a.name.cmp(&b.name));

    let resources = (!out.is_empty()).then_some(out);
    (resources, refused)
}

fn non_neg_u32(v: Option<i32>) -> u32 {
    v.and_then(|n| u32::try_from(n).ok()).unwrap_or(0)
}

fn summarize_deployment(dep: &DeploymentItem) -> Option<WorkloadSummary> {
    let name = dep.metadata.name.clone()?;
    let desired = dep
        .spec
        .as_ref()
        .and_then(|s| s.replicas)
        .map_or(1, |r| u32::try_from(r).unwrap_or(0));
    let ready = non_neg_u32(dep.status.as_ref().and_then(|s| s.ready_replicas));
    Some(WorkloadSummary {
        kind: WorkloadKind::Deployment,
        name,
        ready,
        desired,
        suspended: false,
    })
}

fn summarize_statefulset(sts: &StatefulSetItem) -> Option<WorkloadSummary> {
    let name = sts.metadata.name.clone()?;
    let desired = sts
        .spec
        .as_ref()
        .and_then(|s| s.replicas)
        .map_or(1, |r| u32::try_from(r).unwrap_or(0));
    let ready = non_neg_u32(sts.status.as_ref().and_then(|s| s.ready_replicas));
    Some(WorkloadSummary {
        kind: WorkloadKind::StatefulSet,
        name,
        ready,
        desired,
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
}
