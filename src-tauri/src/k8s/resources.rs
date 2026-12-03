//! Permission-aware collection of non-pod Kubernetes resources per namespace:
//! Deployments, `StatefulSets`, `DaemonSets`, `CronJobs`, Services, PVCs, and
//! metadata-only `ConfigMap` counts.
//!
//! Every list runs from the API server watch cache (`resourceVersion=0`)
//! within a tight budget. Any `403 Forbidden` resource type is remembered per
//! namespace for the current client so it is never re-requested until
//! credentials refresh.

use std::time::Duration;

use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, StatefulSet};
use k8s_openapi::api::batch::v1::CronJob;
use k8s_openapi::api::core::v1::{ConfigMap, PersistentVolumeClaim, Service};
use kube::Client;
use kube::api::{Api, ListParams};

use crate::metrics::{
    NamespaceResources, PvcPhase, PvcSummary, ServiceSummary, WorkloadKind, WorkloadSummary,
};

/// Upper bound on listing auxiliary resources for one namespace.
const RESOURCES_BUDGET: Duration = Duration::from_secs(5);

/// Resource kinds already refused (`403 Forbidden`) for one namespace under
/// the current client.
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

enum ResourceOutcome<T> {
    Ok(T),
    Forbidden,
    Skipped,
}

async fn list_kind<K>(client: &Client, namespace: &str, skip: bool) -> ResourceOutcome<Vec<K>>
where
    K: kube::Resource<Scope = kube::core::NamespaceResourceScope>
        + Clone
        + serde::de::DeserializeOwned
        + std::fmt::Debug,
    <K as kube::Resource>::DynamicType: Default,
{
    if skip {
        return ResourceOutcome::Skipped;
    }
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

async fn count_configmaps(client: &Client, namespace: &str, skip: bool) -> ResourceOutcome<u32> {
    if skip {
        return ResourceOutcome::Skipped;
    }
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

/// Fetch every permitted auxiliary resource kind in `namespace`, updating
/// `refused` with any newly forbidden kinds.
pub(super) async fn fetch_namespace_resources(
    client: &Client,
    namespace: &str,
    mut refused: ResourceRefusals,
) -> (Option<NamespaceResources>, ResourceRefusals) {
    let (deployments, statefulsets, daemonsets, cronjobs, services, pvcs, configmaps) = tokio::join!(
        list_kind::<Deployment>(client, namespace, refused.deployments),
        list_kind::<StatefulSet>(client, namespace, refused.statefulsets),
        list_kind::<DaemonSet>(client, namespace, refused.daemonsets),
        list_kind::<CronJob>(client, namespace, refused.cronjobs),
        list_kind::<Service>(client, namespace, refused.services),
        list_kind::<PersistentVolumeClaim>(client, namespace, refused.pvcs),
        count_configmaps(client, namespace, refused.configmaps),
    );

    let mut out = NamespaceResources::default();

    match deployments {
        ResourceOutcome::Ok(items) => {
            out.workloads
                .extend(items.iter().filter_map(summarize_deployment));
        }
        ResourceOutcome::Forbidden => refused.deployments = true,
        ResourceOutcome::Skipped => {}
    }
    match statefulsets {
        ResourceOutcome::Ok(items) => {
            out.workloads
                .extend(items.iter().filter_map(summarize_statefulset));
        }
        ResourceOutcome::Forbidden => refused.statefulsets = true,
        ResourceOutcome::Skipped => {}
    }
    match daemonsets {
        ResourceOutcome::Ok(items) => {
            out.workloads
                .extend(items.iter().filter_map(summarize_daemonset));
        }
        ResourceOutcome::Forbidden => refused.daemonsets = true,
        ResourceOutcome::Skipped => {}
    }
    match cronjobs {
        ResourceOutcome::Ok(items) => {
            out.workloads
                .extend(items.iter().filter_map(summarize_cronjob));
        }
        ResourceOutcome::Forbidden => refused.cronjobs = true,
        ResourceOutcome::Skipped => {}
    }
    match services {
        ResourceOutcome::Ok(items) => {
            out.services = items.iter().filter_map(summarize_service).collect();
        }
        ResourceOutcome::Forbidden => refused.services = true,
        ResourceOutcome::Skipped => {}
    }
    match pvcs {
        ResourceOutcome::Ok(items) => {
            out.pvcs = items.iter().filter_map(summarize_pvc).collect();
        }
        ResourceOutcome::Forbidden => refused.pvcs = true,
        ResourceOutcome::Skipped => {}
    }
    match configmaps {
        ResourceOutcome::Ok(count) => out.configmaps = (count > 0).then_some(count),
        ResourceOutcome::Forbidden => refused.configmaps = true,
        ResourceOutcome::Skipped => {}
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

fn summarize_deployment(dep: &Deployment) -> Option<WorkloadSummary> {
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

fn summarize_statefulset(sts: &StatefulSet) -> Option<WorkloadSummary> {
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

fn summarize_daemonset(ds: &DaemonSet) -> Option<WorkloadSummary> {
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

fn summarize_cronjob(cj: &CronJob) -> Option<WorkloadSummary> {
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

fn summarize_service(svc: &Service) -> Option<ServiceSummary> {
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

fn summarize_pvc(pvc: &PersistentVolumeClaim) -> Option<PvcSummary> {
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

    use k8s_openapi::api::apps::v1::{
        DaemonSetStatus, DeploymentSpec, DeploymentStatus, StatefulSetSpec, StatefulSetStatus,
    };
    use k8s_openapi::api::batch::v1::{CronJobSpec, CronJobStatus};
    use k8s_openapi::api::core::v1::{
        ObjectReference, PersistentVolumeClaimSpec, PersistentVolumeClaimStatus, ServicePort,
        ServiceSpec, VolumeResourceRequirements,
    };
    use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
    use kube::api::ObjectMeta;

    use super::*;

    #[test]
    fn summarizes_workloads() {
        let dep = Deployment {
            metadata: ObjectMeta {
                name: Some("api".to_string()),
                ..ObjectMeta::default()
            },
            spec: Some(DeploymentSpec {
                replicas: Some(3),
                ..DeploymentSpec::default()
            }),
            status: Some(DeploymentStatus {
                ready_replicas: Some(2),
                ..DeploymentStatus::default()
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

        let sts = StatefulSet {
            metadata: ObjectMeta {
                name: Some("db".to_string()),
                ..ObjectMeta::default()
            },
            spec: Some(StatefulSetSpec {
                replicas: Some(2),
                ..StatefulSetSpec::default()
            }),
            status: Some(StatefulSetStatus {
                ready_replicas: Some(2),
                ..StatefulSetStatus::default()
            }),
        };
        assert_eq!(
            summarize_statefulset(&sts).expect("sts").kind,
            WorkloadKind::StatefulSet
        );

        let ds = DaemonSet {
            metadata: ObjectMeta {
                name: Some("agent".to_string()),
                ..ObjectMeta::default()
            },
            status: Some(DaemonSetStatus {
                desired_number_scheduled: 4,
                number_ready: 3,
                ..DaemonSetStatus::default()
            }),
            ..DaemonSet::default()
        };
        assert_eq!(summarize_daemonset(&ds).expect("ds").ready, 3);

        let cj = CronJob {
            metadata: ObjectMeta {
                name: Some("sweep".to_string()),
                ..ObjectMeta::default()
            },
            spec: Some(CronJobSpec {
                suspend: Some(true),
                ..CronJobSpec::default()
            }),
            status: Some(CronJobStatus {
                active: Some(vec![ObjectReference::default()]),
                ..CronJobStatus::default()
            }),
        };
        let cj_summary = summarize_cronjob(&cj).expect("cj");
        assert!(cj_summary.suspended);
        assert_eq!(cj_summary.ready, 1);
    }

    #[test]
    fn summarizes_services_and_pvcs() {
        let svc = Service {
            metadata: ObjectMeta {
                name: Some("web".to_string()),
                ..ObjectMeta::default()
            },
            spec: Some(ServiceSpec {
                type_: Some("LoadBalancer".to_string()),
                ports: Some(vec![ServicePort {
                    port: 443,
                    protocol: Some("TCP".to_string()),
                    ..ServicePort::default()
                }]),
                ..ServiceSpec::default()
            }),
            ..Service::default()
        };
        assert_eq!(
            summarize_service(&svc).expect("svc"),
            ServiceSummary {
                name: "web".to_string(),
                kind: "LoadBalancer".to_string(),
                ports: vec!["443/TCP".to_string()],
            }
        );

        let pvc = PersistentVolumeClaim {
            metadata: ObjectMeta {
                name: Some("data".to_string()),
                ..ObjectMeta::default()
            },
            spec: Some(PersistentVolumeClaimSpec {
                resources: Some(VolumeResourceRequirements {
                    requests: Some(BTreeMap::from([(
                        "storage".to_string(),
                        Quantity("20Gi".to_string()),
                    )])),
                    ..VolumeResourceRequirements::default()
                }),
                ..PersistentVolumeClaimSpec::default()
            }),
            status: Some(PersistentVolumeClaimStatus {
                phase: Some("Pending".to_string()),
                ..PersistentVolumeClaimStatus::default()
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
}
