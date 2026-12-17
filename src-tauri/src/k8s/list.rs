//! Listing Kubernetes objects: the one way every list of the API server is
//! made, so each is bounded, cheap for the server, and fails the same way.

use std::time::Duration;

use kube::Resource;
use kube::api::{Api, ListParams, ObjectList, ObjectMeta};
use kube::client::AuthError;
use tokio::sync::Semaphore;

/// Why a list has no items to show.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ListError {
    /// The credentials may not list this; asking again will not help until
    /// they change.
    #[error("not allowed")]
    Forbidden,
    /// The server does not have this API.
    #[error("not found")]
    NotFound,
    #[error("timed out")]
    Timeout,
    #[error(transparent)]
    Api(Box<kube::Error>),
}

impl From<kube::Error> for ListError {
    fn from(source: kube::Error) -> Self {
        match source {
            kube::Error::Api(status) if status.is_forbidden() => Self::Forbidden,
            kube::Error::Api(status) if status.is_not_found() => Self::NotFound,
            source => Self::Api(Box::new(source)),
        }
    }
}

impl ListError {
    /// The credentials themselves were rejected or could not be obtained,
    /// which takes the cluster offline, unlike a failing API.
    pub(super) fn is_auth(&self) -> bool {
        match self {
            Self::Api(source) => is_auth_error(source),
            Self::Forbidden | Self::NotFound | Self::Timeout => false,
        }
    }
}

/// Parameters for a list from the API server's watch cache
/// (`resourceVersion=0`), which does not reach etcd.
pub(super) fn cached() -> ListParams {
    ListParams::default().match_any()
}

/// Run one `list` request within `budget`, as one of the requests `limit`
/// allows at a time. Waiting for a turn does not count against the budget.
pub(super) async fn list_within<T: Clone>(
    budget: Duration,
    limit: &Semaphore,
    list: impl Future<Output = kube::Result<ObjectList<T>>>,
) -> Result<Vec<T>, ListError> {
    let _permit = limit.acquire().await.ok();
    match tokio::time::timeout(budget, list).await {
        Ok(listed) => Ok(listed?.items),
        Err(_) => Err(ListError::Timeout),
    }
}

/// [`list_within`] for the names of every object `api` has, sorted, from a
/// metadata-only list.
pub(super) async fn list_names<K>(
    budget: Duration,
    limit: &Semaphore,
    api: &Api<K>,
) -> Result<Vec<String>, ListError>
where
    K: Resource + Clone + std::fmt::Debug + serde::de::DeserializeOwned,
{
    let params = cached();
    let items = list_within(budget, limit, api.list_metadata(&params)).await?;
    let mut names: Vec<String> = items
        .into_iter()
        .filter_map(|item| item.metadata.name)
        .collect();
    names.sort();
    Ok(names)
}

/// Whether `err` is an authentication or credential-plugin failure rather
/// than a failing API.
fn is_auth_error(err: &kube::Error) -> bool {
    if let kube::Error::Api(status) = err
        && status.code == 401
    {
        return true;
    }
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(current) = cause {
        if current.downcast_ref::<AuthError>().is_some() {
            return true;
        }
        cause = current.source();
    }
    false
}

/// The namespace `meta` is in, or "" without one.
pub(super) fn namespace_of(meta: &ObjectMeta) -> &str {
    meta.namespace.as_deref().unwrap_or_default()
}

/// Implement [`kube::Resource`] for a type with a `metadata` field that
/// deserializes only what is read of a Kubernetes kind.
macro_rules! lean_resource {
    ($ty:ty, $scope:ident, $group:literal / $version:literal, $kind:literal, $plural:literal) => {
        impl kube::Resource for $ty {
            type DynamicType = ();
            type Scope = kube::core::$scope;

            fn kind(_dt: &()) -> std::borrow::Cow<'_, str> {
                $kind.into()
            }
            fn group(_dt: &()) -> std::borrow::Cow<'_, str> {
                $group.into()
            }
            fn version(_dt: &()) -> std::borrow::Cow<'_, str> {
                $version.into()
            }
            fn plural(_dt: &()) -> std::borrow::Cow<'_, str> {
                $plural.into()
            }
            fn meta(&self) -> &kube::api::ObjectMeta {
                &self.metadata
            }
            fn meta_mut(&mut self) -> &mut kube::api::ObjectMeta {
                &mut self.metadata
            }
        }
    };
}
pub(super) use lean_resource;
