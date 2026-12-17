//! What one poll reads of each watched namespace: its pods and their usage,
//! and, less often, their events and the namespace's other resources.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use kube::api::Api;
use kube::{Client, Resource};
use tokio::sync::Semaphore;
use tokio::task::{JoinError, JoinSet};

use super::error::K8sError;
use super::events::fetch_pod_events;
use super::list::{ListError, cached, list_within, namespace_of};
use super::metrics_api::PodMetrics as PodMetricsSample;
use super::pods::{PodItem, Trouble, has_new_trouble, troubles};
use super::resources::{self, NamespaceFound};
use super::{METRICS_API_BUDGET, PODS_BUDGET, active_pods};

/// Maximum number of namespaces polled concurrently per cluster so clusters
/// with dozens of auto-discovered namespaces stay lightweight on sockets and
/// API server load.
const MAX_CONCURRENT_NAMESPACES: usize = 8;

/// Time allowed for events read because of new trouble. They come after the
/// namespace's other requests, and an incident must not take the cluster
/// offline by making them slow.
const TROUBLE_EVENTS_BUDGET: Duration = Duration::from_secs(3);

/// When to read a namespace's events.
pub(super) enum ReadEvents {
    Now,
    /// Only when a pod is in trouble that it was not in before, as given: its
    /// notification is raised once and should say why.
    OnNewTrouble(HashMap<String, Trouble>),
    Never,
}

/// What to read of one namespace, and what a cluster-wide list already has.
pub(super) struct NamespaceRequest {
    pub(super) name: String,
    /// Already listed across the cluster.
    pub(super) pods: Option<Vec<PodItem>>,
    pub(super) samples: Option<Vec<PodMetricsSample>>,
    /// Listing pods is known to be refused here.
    pub(super) pods_refused: bool,
    pub(super) read_samples: bool,
    pub(super) events: ReadEvents,
    /// The resources to complete, `None` when not read this poll.
    pub(super) resources: Option<NamespaceFound>,
}

/// One namespace as read this poll.
pub(super) struct NamespaceListing {
    pub(super) name: String,
    pub(super) pods: Result<Vec<PodItem>, PodsError>,
    /// Usage samples, `None` when not read this poll.
    pub(super) samples: Option<Result<Vec<PodMetricsSample>, ListError>>,
    /// Latest event per pod, `None` when not read this poll.
    pub(super) events: Option<Result<HashMap<String, String>, K8sError>>,
    /// A pod is in new trouble and the events that explain it could not be read.
    pub(super) unexplained: bool,
    pub(super) resources: Option<NamespaceFound>,
}

impl NamespaceListing {
    /// Whether events or other resources that were asked for are missing and
    /// may be there next time.
    pub(super) fn misses_details(&self) -> bool {
        let events = match &self.events {
            None
            | Some(
                Ok(_)
                | Err(K8sError::ListEvents {
                    source: ListError::Forbidden,
                    ..
                }),
            ) => false,
            Some(Err(_)) => true,
        };
        events
            || self
                .resources
                .as_ref()
                .is_some_and(NamespaceFound::is_partial)
    }
}

/// Why a namespace has no pod listing.
#[derive(Debug)]
pub(super) enum PodsError {
    Forbidden,
    Failed(K8sError),
}

/// Read every namespace in `requests` concurrently (bounded by
/// [`MAX_CONCURRENT_NAMESPACES`] and `limit`), one listing each, in order.
pub(super) async fn fetch_namespaces(
    client: &Client,
    requests: Vec<NamespaceRequest>,
    limit: &Arc<Semaphore>,
) -> Vec<NamespaceListing> {
    let names: Vec<String> = requests.iter().map(|r| r.name.clone()).collect();
    let turns = Arc::new(Semaphore::new(MAX_CONCURRENT_NAMESPACES));
    let fetches = requests.into_iter().map(|request| {
        let client = client.clone();
        let turns = Arc::clone(&turns);
        let limit = Arc::clone(limit);
        async move {
            let _turn = turns.acquire_owned().await.ok();
            fetch_namespace(&client, request, &limit).await
        }
    });
    join_ordered(fetches, |index, source| NamespaceListing {
        name: names[index].clone(),
        pods: Err(PodsError::Failed(K8sError::NamespaceTask {
            namespace: names[index].clone(),
            source,
        })),
        samples: None,
        events: None,
        unexplained: false,
        resources: None,
    })
    .await
}

async fn fetch_namespace(
    client: &Client,
    request: NamespaceRequest,
    limit: &Semaphore,
) -> NamespaceListing {
    let NamespaceRequest {
        name,
        pods,
        samples,
        pods_refused,
        read_samples,
        events: read_events,
        resources,
    } = request;
    // Without pods there is nothing to measure and nothing to explain.
    let no_pods = pods.as_ref().map_or(pods_refused, Vec::is_empty);

    let pods = async {
        match pods {
            Some(pods) => Ok(pods),
            None if pods_refused => Err(PodsError::Forbidden),
            None => list_pods(client, &name, limit).await,
        }
    };
    let samples = async {
        match samples {
            Some(samples) => Some(Ok(samples)),
            None if no_pods || !read_samples => None,
            None => {
                let api: Api<PodMetricsSample> = Api::namespaced(client.clone(), &name);
                Some(list_within(METRICS_API_BUDGET, limit, api.list(&cached())).await)
            }
        }
    };
    let events = async {
        match &read_events {
            ReadEvents::Now if no_pods => Some(Ok(HashMap::new())),
            ReadEvents::Now => Some(list_events(client, &name, limit).await),
            ReadEvents::OnNewTrouble(_) | ReadEvents::Never => None,
        }
    };
    let resources = async {
        let base = resources?;
        Some(
            Box::pin(resources::fetch_namespace_resources(
                client, &name, base, limit,
            ))
            .await,
        )
    };
    let (pods, samples, mut events, resources) = tokio::join!(pods, samples, events, resources);
    let mut unexplained = false;
    if let (ReadEvents::OnNewTrouble(before), Ok(pods)) = (&read_events, &pods)
        && has_new_trouble(before, &troubles(pods))
    {
        let read = list_events(client, &name, limit);
        events = tokio::time::timeout(TROUBLE_EVENTS_BUDGET, read).await.ok();
        unexplained = !matches!(events, Some(Ok(_)));
    }
    NamespaceListing {
        name,
        pods,
        samples,
        events,
        unexplained,
        resources,
    }
}

async fn list_events(
    client: &Client,
    namespace: &str,
    limit: &Semaphore,
) -> Result<HashMap<String, String>, K8sError> {
    let _permit = limit.acquire().await.ok();
    fetch_pod_events(client, namespace).await
}

async fn list_pods(
    client: &Client,
    namespace: &str,
    limit: &Semaphore,
) -> Result<Vec<PodItem>, PodsError> {
    let api: Api<PodItem> = Api::namespaced(client.clone(), namespace);
    list_within(PODS_BUDGET, limit, api.list(&active_pods()))
        .await
        .map_err(|e| match e {
            ListError::Forbidden => PodsError::Forbidden,
            source @ (ListError::NotFound | ListError::Timeout | ListError::Api(_)) => {
                PodsError::Failed(K8sError::ListPods {
                    namespace: namespace.to_string(),
                    source,
                })
            }
        })
}

/// `items` of a cluster-wide list by namespace, for the `watched` ones.
pub(super) fn by_namespace<T: Resource>(
    items: Vec<T>,
    watched: &HashSet<&str>,
) -> HashMap<String, Vec<T>> {
    let mut grouped: HashMap<String, Vec<T>> = HashMap::with_capacity(watched.len());
    for item in items {
        let namespace = namespace_of(item.meta());
        if watched.contains(namespace) {
            let namespace = namespace.to_string();
            grouped.entry(namespace).or_default().push(item);
        }
    }
    grouped
}

/// Run `futures` concurrently, each on its own task, and return their
/// outputs in input order. A future that panics yields `failed(index,
/// error)` in its place, so the output always has one entry per input.
pub(super) async fn join_ordered<T, F>(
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
