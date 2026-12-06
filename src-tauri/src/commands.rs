//! Tauri IPC commands invoked by the frontend.
//!
//! Anything that touches the disk or the Keychain is an `async` command
//! and runs the blocking part on the blocking pool: a non-async Tauri
//! command runs on the main thread, where a Keychain prompt or slow disk
//! would freeze the UI.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use tauri::State;
use tauri_plugin_dialog::DialogExt;
use tokio::sync::Notify;

use crate::config::{
    self, AppConfig, ConfigError, ConfigStore, GrafanaConfig, K8sTarget, ServerConfig, Settings,
    WorkloadRef,
};
use crate::error::error_chain;
use crate::grafana::{self, GrafanaError, TokenEpoch};
use crate::k8s::{self, K8sError};
use crate::metrics::{AlertsUpdate, MetricsUpdate};
use crate::poller::RetryNow;
use crate::terminal::{self, TerminalError};
use crate::tray::NativeDialogGuard;
use crate::updater::{UpdateError, UpdateManager, UpdateSnapshot};

pub(crate) struct WakeState(pub(crate) Arc<Notify>);
pub(crate) struct TokenEpochState(pub(crate) Arc<TokenEpoch>);
pub(crate) struct RetryState(pub(crate) Arc<RetryNow>);
pub(crate) struct LatestMetrics(pub(crate) Arc<Mutex<Option<Arc<MetricsUpdate>>>>);
pub(crate) struct LatestAlerts(pub(crate) Arc<Mutex<Option<Arc<AlertsUpdate>>>>);
pub(crate) struct UpdateState(pub(crate) Arc<UpdateManager>);
pub(crate) struct UpdateWakeState(pub(crate) Arc<Notify>);

/// Every way a command can fail. Typed up to the IPC boundary, where it
/// serializes as its full cause chain, the string the frontend shows.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CommandError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    K8s(#[from] K8sError),
    #[error(transparent)]
    Grafana(#[from] GrafanaError),
    #[error(transparent)]
    Terminal(#[from] TerminalError),
    #[error(transparent)]
    Update(#[from] UpdateError),
    #[error("server '{0}' not found")]
    UnknownServer(String),
    #[error("cluster '{server}' does not watch namespace '{namespace}'")]
    UnknownNamespace { server: String, namespace: String },
    #[error("'{0}' watches no other namespace; remove the cluster instead")]
    LastNamespace(String),
    #[error("server '{name}' is not {expected} server")]
    WrongServerKind {
        name: String,
        expected: &'static str,
    },
    #[error("file picker closed without a result")]
    PickerClosed,
    #[error("selected file is not a local path")]
    NotLocalPath,
    #[error("background task failed")]
    Task(#[from] tokio::task::JoinError),
    #[error("failed to {action}")]
    Window {
        action: &'static str,
        #[source]
        source: tauri::Error,
    },
    #[error("clipboard write failed")]
    Clipboard,
    #[error("url must be http(s)")]
    UrlScheme,
    #[error("failed to open url")]
    OpenUrl(#[source] std::io::Error),
    #[error("invalid or unavailable global shortcut")]
    GlobalShortcut(#[from] tauri_plugin_global_shortcut::Error),
}

impl Serialize for CommandError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&error_chain(self))
    }
}

type CommandResult<T> = Result<T, CommandError>;

/// Run blocking work off the async runtime and the main thread.
async fn blocking<T, E>(work: impl FnOnce() -> Result<T, E> + Send + 'static) -> CommandResult<T>
where
    T: Send + 'static,
    E: Into<CommandError> + Send + 'static,
{
    tokio::task::spawn_blocking(work).await?.map_err(Into::into)
}

#[tauri::command]
pub(crate) async fn get_config(store: State<'_, Arc<ConfigStore>>) -> CommandResult<AppConfig> {
    Ok(store.snapshot().await)
}

#[tauri::command]
pub(crate) async fn save_settings(
    app: tauri::AppHandle,
    store: State<'_, Arc<ConfigStore>>,
    wake: State<'_, WakeState>,
    update_wake: State<'_, UpdateWakeState>,
    settings: Settings,
) -> CommandResult<AppConfig> {
    // A disabled connection is not polled, so its URL is not checked.
    if let Some(grafana) = settings.grafana.as_ref().filter(|g| g.enabled) {
        grafana::validate_url(&grafana.url)?;
    }
    // Validate config invariants (intervals, thresholds) before touching OS
    // global shortcuts so an invalid form never churns the active hotkey.
    let current = store.snapshot().await;
    let mut candidate = current.clone();
    settings.clone().apply_to(&mut candidate);
    candidate.validate_change_from(&current)?;

    let previous_auto_updates = current.auto_check_updates;
    let previous = current.global_shortcut;
    let next_shortcut = settings.global_shortcut.clone();
    if next_shortcut != previous {
        crate::tray::apply_global_shortcut(&app, next_shortcut.as_deref(), previous.as_deref())?;
    }
    let next = match store
        .update(|config| {
            settings.apply_to(config);
            Ok::<_, CommandError>(())
        })
        .await
    {
        Ok(next) => next,
        Err(err) => {
            if next_shortcut != previous {
                let _ = crate::tray::apply_global_shortcut(&app, previous.as_deref(), None);
            }
            return Err(err);
        }
    };
    wake.0.notify_one();
    if !previous_auto_updates && next.auto_check_updates {
        update_wake.0.notify_one();
    }
    Ok(next)
}

/// Update an existing cluster or SSH host in place without losing its position,
/// `display_name`, `prometheus` setting, or hidden workloads.
#[tauri::command]
pub(crate) async fn update_server(
    store: State<'_, Arc<ConfigStore>>,
    wake: State<'_, WakeState>,
    original_name: String,
    server: ServerConfig,
) -> CommandResult<AppConfig> {
    let existing = store.snapshot().await;
    let Some(before) = existing.server(&original_name) else {
        return Err(CommandError::UnknownServer(original_name));
    };
    if let (ServerConfig::K8s(prev), ServerConfig::K8s(next)) = (before, &server)
        && (prev.kubeconfig != next.kubeconfig || prev.context != next.context)
    {
        validate_new_server(&server).await?;
    }
    let next = store
        .update(|config| apply_server_edit(config, &original_name, server))
        .await?;
    wake.0.notify_one();
    Ok(next)
}

fn apply_server_edit(
    config: &mut AppConfig,
    original_name: &str,
    mut updated: ServerConfig,
) -> CommandResult<()> {
    if updated.name().as_str() != original_name {
        return Err(ConfigError::Invalid {
            reason: "server name cannot be changed during edit; use rename instead".to_string(),
        }
        .into());
    }
    if let ServerConfig::K8s(next) = &updated {
        let duplicate_cluster = config.servers.iter().find_map(|s| match s {
            ServerConfig::K8s(other)
                if other.name.as_str() != original_name && other.same_cluster(next) =>
            {
                Some(other.name.as_str())
            }
            ServerConfig::K8s(_) | ServerConfig::Ssh(_) => None,
        });
        if let Some(existing_name) = duplicate_cluster {
            return Err(ConfigError::Invalid {
                reason: format!(
                    "context '{}' is already configured under cluster '{existing_name}'",
                    next.context
                ),
            }
            .into());
        }
    }
    let Some(slot) = config
        .servers
        .iter_mut()
        .find(|s| s.name().as_str() == original_name)
    else {
        return Err(CommandError::UnknownServer(original_name.to_string()));
    };
    match (&*slot, &mut updated) {
        (ServerConfig::K8s(prev), ServerConfig::K8s(next)) => {
            next.validate_namespaces()?;
            if next.display_name.is_none() {
                next.display_name.clone_from(&prev.display_name);
            }
            if next.prometheus.is_none() {
                next.prometheus.clone_from(&prev.prometheus);
            }
            // Carry over hidden workloads for namespaces that remain watched.
            for ns in &mut next.namespaces {
                if let Some(old_ns) = prev.namespace(&ns.name) {
                    ns.hidden.extend(old_ns.hidden.iter().cloned());
                }
            }
            // In auto-discover mode, hidden-workload slots live in `namespaces`;
            // keep any previously stored hidden rules when switching/staying on.
            if next.auto_discover == Some(true) {
                for old_ns in &prev.namespaces {
                    if !old_ns.hidden.is_empty() && next.namespace(&old_ns.name).is_none() {
                        next.namespaces.push(old_ns.clone());
                    }
                }
            }
        }
        (ServerConfig::Ssh(prev), ServerConfig::Ssh(next)) => {
            if next.display_name.is_none() {
                next.display_name.clone_from(&prev.display_name);
            }
        }
        (ServerConfig::K8s(_), ServerConfig::Ssh(_)) => {
            return Err(wrong_kind(original_name.to_string(), "a Kubernetes"));
        }
        (ServerConfig::Ssh(_), ServerConfig::K8s(_)) => {
            return Err(wrong_kind(original_name.to_string(), "an SSH"));
        }
    }
    *slot = updated;
    Ok(())
}

/// Set or clear the user-facing `display_name` of server `name`, persisted in
/// `config.json` so notifications, attention rows, and cards stay in sync.
#[tauri::command]
pub(crate) async fn rename_server(
    store: State<'_, Arc<ConfigStore>>,
    name: String,
    display_name: Option<String>,
) -> CommandResult<AppConfig> {
    store
        .update(|config| {
            let server = config
                .servers
                .iter_mut()
                .find(|s| s.name().as_str() == name)
                .ok_or_else(|| CommandError::UnknownServer(name.clone()))?;
            server.set_display_name(display_name);
            Ok(())
        })
        .await
}

/// Probe a Grafana connection from Settings before saving and return the
/// number of currently active alerts.
#[tauri::command]
pub(crate) async fn test_grafana_connection(
    store: State<'_, Arc<ConfigStore>>,
    grafana: GrafanaConfig,
    token: Option<String>,
) -> CommandResult<usize> {
    let saved_url = store.snapshot().await.grafana.map(|g| g.url);
    Ok(grafana::test_connection(&grafana, token, saved_url.as_deref()).await?)
}

/// Add a server; see [`AppConfig::add_server`] for a context that is
/// already configured.
#[tauri::command]
pub(crate) async fn add_server(
    store: State<'_, Arc<ConfigStore>>,
    wake: State<'_, WakeState>,
    server: ServerConfig,
) -> CommandResult<AppConfig> {
    validate_new_server(&server).await?;
    let next = store
        .update(|config| config.add_server(server).map_err(CommandError::from))
        .await?;
    wake.0.notify_one();
    Ok(next)
}

/// Stop watching `namespace` of cluster `server`, with its hidden
/// workloads. The last namespace is not removed: removing the cluster says
/// that more plainly.
#[tauri::command]
pub(crate) async fn unwatch_namespace(
    store: State<'_, Arc<ConfigStore>>,
    wake: State<'_, WakeState>,
    server: String,
    namespace: String,
) -> CommandResult<AppConfig> {
    let next = store
        .update(|config| unwatch(config, server, &namespace))
        .await?;
    wake.0.notify_one();
    Ok(next)
}

fn unwatch(config: &mut AppConfig, server: String, namespace: &str) -> CommandResult<()> {
    let target = k8s_target_mut(config, &server)?;
    if target.namespace(namespace).is_none() {
        return Err(unknown_namespace(server, namespace));
    }
    if target.namespaces.len() == 1 {
        return Err(CommandError::LastNamespace(server));
    }
    target.namespaces.retain(|ns| ns.name != namespace);
    Ok(())
}

/// Reject entries the poller could never connect with (a mistyped
/// kubeconfig path or context) instead of saving a server that only ever
/// shows "offline". SSH entries are checked by connecting, not here.
async fn validate_new_server(server: &ServerConfig) -> CommandResult<()> {
    match server {
        ServerConfig::K8s(target) => {
            k8s::validate_server(target.kubeconfig.clone(), target.context.clone()).await?;
            Ok(())
        }
        ServerConfig::Ssh(_) => Ok(()),
    }
}

#[tauri::command]
pub(crate) async fn remove_server(
    store: State<'_, Arc<ConfigStore>>,
    wake: State<'_, WakeState>,
    name: String,
) -> CommandResult<AppConfig> {
    let next = store
        .update(|config| {
            let before = config.servers.len();
            config.servers.retain(|s| s.name().as_str() != name);
            if config.servers.len() == before {
                return Err(CommandError::UnknownServer(name));
            }
            Ok(())
        })
        .await?;
    wake.0.notify_one();
    Ok(next)
}

/// Stop showing, counting, and raising threshold notifications for the
/// pods of `workload` in `namespace` of cluster `server`. Hiding an
/// already hidden workload is a no-op.
#[tauri::command]
pub(crate) async fn hide_workload(
    store: State<'_, Arc<ConfigStore>>,
    wake: State<'_, WakeState>,
    latest: State<'_, LatestMetrics>,
    server: String,
    namespace: String,
    workload: WorkloadRef,
) -> CommandResult<AppConfig> {
    let allow_dynamic = discovered_namespace(&latest, &server, &namespace);
    let next = store
        .update(|config| {
            hidden_mut(config, server, &namespace, allow_dynamic)?.insert(workload);
            Ok::<_, CommandError>(())
        })
        .await?;
    wake.0.notify_one();
    Ok(next)
}

/// Undo [`hide_workload`]. Showing a workload that is not hidden is a
/// no-op.
#[tauri::command]
pub(crate) async fn show_workload(
    store: State<'_, Arc<ConfigStore>>,
    wake: State<'_, WakeState>,
    latest: State<'_, LatestMetrics>,
    server: String,
    namespace: String,
    workload: WorkloadRef,
) -> CommandResult<AppConfig> {
    let allow_dynamic = discovered_namespace(&latest, &server, &namespace);
    let next = store
        .update(|config| unhide_workload(config, server, &namespace, &workload, allow_dynamic))
        .await?;
    wake.0.notify_one();
    Ok(next)
}

/// Remove `workload` from `namespace`'s hidden set. In `auto_discover` mode,
/// avoids inserting an empty `WatchedNamespace` and prunes the entry once its
/// hidden set becomes empty so `config.json` does not retain stale namespaces.
fn unhide_workload(
    config: &mut AppConfig,
    server: String,
    namespace: &str,
    workload: &WorkloadRef,
    allow_dynamic: bool,
) -> CommandResult<()> {
    let target = k8s_target_mut(config, &server)?;
    if let Some(pos) = target.namespaces.iter().position(|ns| ns.name == namespace) {
        target.namespaces[pos].hidden.remove(workload);
        if target.auto_discover == Some(true) && target.namespaces[pos].hidden.is_empty() {
            target.namespaces.remove(pos);
        }
        return Ok(());
    }
    if target.auto_discover == Some(true) || allow_dynamic {
        return Ok(());
    }
    Err(unknown_namespace(server, namespace))
}

/// Read cluster `server`'s disk, network and PVC figures from the
/// Prometheus `service` (`namespace/service:port`), or from kubelet stats
/// again when `service` is `None` or blank.
#[tauri::command]
pub(crate) async fn set_prometheus(
    store: State<'_, Arc<ConfigStore>>,
    wake: State<'_, WakeState>,
    server: String,
    service: Option<String>,
) -> CommandResult<AppConfig> {
    let service = prometheus_field(service)?;
    let next = store
        .update(|config| {
            k8s_target_mut(config, &server)?.prometheus = service;
            Ok::<_, CommandError>(())
        })
        .await?;
    wake.0.notify_one();
    Ok(next)
}

/// The Prometheus service a form field names: `None` when blank.
fn prometheus_field(
    field: Option<String>,
) -> Result<Option<config::PrometheusService>, ConfigError> {
    field
        .filter(|text| !text.trim().is_empty())
        .map(|text| text.parse())
        .transpose()
}

/// Whether `namespace` appeared in the latest auto-discovered poll for `server`.
fn discovered_namespace(latest: &LatestMetrics, server: &str, namespace: &str) -> bool {
    let guard = latest.0.lock().unwrap_or_else(PoisonError::into_inner);
    guard.as_deref().is_some_and(|update| {
        update.servers.iter().any(|report| match report {
            crate::metrics::ServerReport::K8s {
                name,
                health: crate::metrics::Health::Online { metrics },
            } if name.as_str() == server && metrics.auto_discover => {
                metrics.namespaces.iter().any(|ns| ns.name == namespace)
            }
            crate::metrics::ServerReport::K8s { .. } | crate::metrics::ServerReport::Ssh { .. } => {
                false
            }
        })
    })
}

/// The hidden workloads of `namespace` in cluster `server`. For auto-discover
/// clusters (or namespaces discovered dynamically on an exec-auth cluster),
/// creates the `WatchedNamespace` entry on demand so hiding works on any
/// discovered namespace.
fn hidden_mut<'a>(
    config: &'a mut AppConfig,
    server: String,
    namespace: &str,
    allow_dynamic: bool,
) -> CommandResult<&'a mut BTreeSet<WorkloadRef>> {
    let target = k8s_target_mut(config, &server)?;
    if let Some(pos) = target.namespaces.iter().position(|ns| ns.name == namespace) {
        return Ok(&mut target.namespaces[pos].hidden);
    }
    if (target.auto_discover == Some(true) || allow_dynamic)
        && !namespace.trim().is_empty()
        && !namespace.contains('/')
    {
        target.namespaces.push(config::WatchedNamespace {
            name: namespace.to_string(),
            hidden: BTreeSet::new(),
        });
        // Just pushed above; index is guaranteed valid.
        let last = target.namespaces.len() - 1;
        return Ok(&mut target.namespaces[last].hidden);
    }
    Err(unknown_namespace(server, namespace))
}

fn k8s_target_mut<'a>(config: &'a mut AppConfig, server: &str) -> CommandResult<&'a mut K8sTarget> {
    match config
        .servers
        .iter_mut()
        .find(|s| s.name().as_str() == server)
    {
        Some(ServerConfig::K8s(target)) => Ok(target),
        Some(ServerConfig::Ssh(_)) => Err(wrong_kind(server.to_string(), "a Kubernetes")),
        None => Err(CommandError::UnknownServer(server.to_string())),
    }
}

fn unknown_namespace(server: String, namespace: &str) -> CommandError {
    CommandError::UnknownNamespace {
        server,
        namespace: namespace.to_string(),
    }
}

/// Show a native file picker for a kubeconfig and return the chosen path,
/// or `None` if the user cancelled. `current` is the path already in the
/// form; the picker opens in its folder, else in `~/.kube`.
#[tauri::command]
pub(crate) async fn pick_kubeconfig(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    current: Option<String>,
) -> CommandResult<Option<PathBuf>> {
    let fallback = dirs::home_dir().map(|home| home.join(".kube"));
    let start_dir = config::picker_start_dir(current.as_deref(), fallback.as_deref());
    pick_file_path(&app, &window, "Select kubeconfig", start_dir).await
}

/// Like [`pick_kubeconfig`], for an SSH private key; falls back to `~/.ssh`.
#[tauri::command]
pub(crate) async fn pick_ssh_key(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    current: Option<String>,
) -> CommandResult<Option<PathBuf>> {
    let fallback = dirs::home_dir().map(|home| home.join(".ssh"));
    let start_dir = config::picker_start_dir(current.as_deref(), fallback.as_deref());
    pick_file_path(&app, &window, "Select SSH private key", start_dir).await
}

/// Run a native single-file picker while keeping the popover open, then
/// hand key focus back to it.
async fn pick_file_path(
    app: &tauri::AppHandle,
    window: &tauri::WebviewWindow,
    title: &str,
    start_dir: Option<PathBuf>,
) -> CommandResult<Option<PathBuf>> {
    let mut dialog = app.dialog().file().set_title(title);
    if let Some(dir) = start_dir {
        dialog = dialog.set_directory(dir);
    }

    let (tx, rx) = tokio::sync::oneshot::channel();
    let guard = NativeDialogGuard::open(app);
    dialog.pick_file(move |picked| {
        // Sending fails only if the command future was dropped, in which
        // case nobody is waiting for the answer.
        if tx.send(picked).is_err() {
            tracing::debug!("file picker answered after its command was dropped");
        }
    });
    let picked = rx.await.map_err(|_| CommandError::PickerClosed)?;
    drop(guard);

    if let Err(e) = window.set_focus() {
        tracing::warn!("failed to refocus window after file picker: {e}");
    }

    picked
        .map(|file| file.into_path().map_err(|_| CommandError::NotLocalPath))
        .transpose()
}

/// List the contexts in a kubeconfig (the default one when `path` is
/// `None`) so the form can offer them instead of free-typed names.
#[tauri::command]
pub(crate) async fn inspect_kubeconfig(
    path: Option<PathBuf>,
) -> CommandResult<k8s::KubeconfigSummary> {
    Ok(k8s::inspect(path).await?)
}

/// List the namespaces a kubeconfig context can see (the default
/// kubeconfig when `kubeconfig` is `None`), for the add form's picker.
#[tauri::command]
pub(crate) async fn list_namespaces(
    kubeconfig: Option<PathBuf>,
    context: String,
) -> CommandResult<Vec<String>> {
    Ok(k8s::list_namespaces(kubeconfig, &context).await?)
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "tauri::command macro injects WebviewWindow by value"
)]
pub(crate) fn resize_window(
    window: tauri::WebviewWindow,
    width: f64,
    height: f64,
) -> CommandResult<()> {
    window
        .set_size(tauri::LogicalSize::new(width, height))
        .map_err(|source| CommandError::Window {
            action: "resize window",
            source,
        })?;
    crate::tray::reanchor_popover(&window);
    Ok(())
}

/// Open an interactive `ssh` session to the saved server `name`. Only the
/// name crosses the IPC boundary; host, user and key come from config.
#[tauri::command]
pub(crate) async fn open_ssh_terminal(
    store: State<'_, Arc<ConfigStore>>,
    name: String,
) -> CommandResult<()> {
    let config = store.snapshot().await;
    let target = match config.server(&name) {
        Some(ServerConfig::Ssh(target)) => target,
        Some(ServerConfig::K8s(_)) => return Err(wrong_kind(name, "an SSH")),
        None => return Err(CommandError::UnknownServer(name)),
    };
    terminal::run_in_terminal(config.terminal, &terminal::ssh_command(target)?)?;
    Ok(())
}

/// Tail the logs of `pod` in a namespace the saved cluster `server`
/// watches. When `previous` is true, shows the terminated container's logs.
#[tauri::command]
pub(crate) async fn open_pod_logs(
    store: State<'_, Arc<ConfigStore>>,
    latest: State<'_, LatestMetrics>,
    server: String,
    namespace: String,
    pod: String,
    previous: Option<bool>,
) -> CommandResult<()> {
    let config = store.snapshot().await;
    let target = match config.server(&server) {
        Some(ServerConfig::K8s(target)) => target,
        Some(ServerConfig::Ssh(_)) => return Err(wrong_kind(server, "a Kubernetes")),
        None => return Err(CommandError::UnknownServer(server)),
    };
    if target.namespace(&namespace).is_none()
        && target.auto_discover != Some(true)
        && !discovered_namespace(&latest, &server, &namespace)
    {
        return Err(unknown_namespace(server, &namespace));
    }
    let cmd = terminal::pod_logs_command(target, &namespace, &pod, previous.unwrap_or(false))?;
    terminal::run_in_terminal(config.terminal, &cmd)?;
    Ok(())
}

/// Trigger an immediate poll cycle, clearing non-login backoff so reachable
/// servers recover right away without waiting for the backoff timer.
#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "tauri::command macro requires owned State parameters"
)]
pub(crate) fn refresh_now(wake: State<'_, WakeState>, retry: State<'_, RetryState>) {
    retry.0.request_all();
    wake.0.notify_one();
}

/// Sign in to the saved cluster `server` through its kubeconfig's
/// credential plugin, which may open the browser (an `OpenBao` or OIDC
/// login), then poll the cluster at once, past any backoff. Returns when the
/// plugin finishes, at most a few minutes later.
#[tauri::command]
pub(crate) async fn k8s_login(
    store: State<'_, Arc<ConfigStore>>,
    wake: State<'_, WakeState>,
    retry: State<'_, RetryState>,
    server: String,
) -> CommandResult<()> {
    let config = store.snapshot().await;
    let target = match config.server(&server) {
        Some(ServerConfig::K8s(target)) => target,
        Some(ServerConfig::Ssh(_)) => return Err(wrong_kind(server, "a Kubernetes")),
        None => return Err(CommandError::UnknownServer(server)),
    };
    k8s::login(target.kubeconfig.clone(), target.context.clone()).await?;
    retry.0.request(target.name.clone());
    wake.0.notify_one();
    Ok(())
}

fn wrong_kind(name: String, expected: &'static str) -> CommandError {
    CommandError::WrongServerKind { name, expected }
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "tauri::command macro deserializes owned String parameters"
)]
pub(crate) fn copy_to_clipboard(text: String) -> CommandResult<()> {
    write_clipboard_text(&text)
}

#[cfg(target_os = "macos")]
fn write_clipboard_text(text: &str) -> CommandResult<()> {
    let pasteboard = objc2_app_kit::NSPasteboard::generalPasteboard();
    write_to_pasteboard(&pasteboard, text)
}

#[cfg(target_os = "macos")]
fn write_to_pasteboard(pasteboard: &objc2_app_kit::NSPasteboard, text: &str) -> CommandResult<()> {
    use objc2_foundation::NSString;

    pasteboard.clearContents();
    // `NSPasteboardTypeString` has been `"public.utf8-plain-text"` since
    // macOS 10.6; building the NSString avoids an unsafe extern static read.
    let data_type = NSString::from_str("public.utf8-plain-text");
    let value = NSString::from_str(text);
    if pasteboard.setString_forType(&value, &data_type) {
        Ok(())
    } else {
        Err(CommandError::Clipboard)
    }
}

#[cfg(not(target_os = "macos"))]
fn write_clipboard_text(_text: &str) -> CommandResult<()> {
    Err(CommandError::Clipboard)
}

#[tauri::command]
pub(crate) async fn set_grafana_token(
    wake: State<'_, WakeState>,
    epoch: State<'_, TokenEpochState>,
    name: String,
    token: String,
) -> CommandResult<()> {
    blocking(move || grafana::store_token(&name, &token)).await?;
    epoch.0.bump();
    wake.0.notify_one();
    Ok(())
}

/// Whether a token is stored. Never returns the secret itself.
#[tauri::command]
pub(crate) async fn has_grafana_token(name: String) -> CommandResult<bool> {
    blocking(move || grafana::has_token(&name)).await
}

#[tauri::command]
pub(crate) async fn delete_grafana_token(
    wake: State<'_, WakeState>,
    epoch: State<'_, TokenEpochState>,
    name: String,
) -> CommandResult<()> {
    blocking(move || grafana::delete_token(&name)).await?;
    epoch.0.bump();
    wake.0.notify_one();
    Ok(())
}

// The snapshot mutexes guard a plain value that is replaced wholesale, so
// a panic elsewhere cannot leave it half-written: recovering from poison
// is safe.

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "tauri::command macro requires owned State parameters"
)]
pub(crate) fn get_latest_metrics(state: State<'_, LatestMetrics>) -> Option<Arc<MetricsUpdate>> {
    state
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(Arc::clone)
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "tauri::command macro requires owned State parameters"
)]
pub(crate) fn get_latest_alerts(state: State<'_, LatestAlerts>) -> Option<Arc<AlertsUpdate>> {
    state
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(Arc::clone)
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "tauri::command macro requires owned State parameters"
)]
pub(crate) fn get_update_status(state: State<'_, UpdateState>) -> UpdateSnapshot {
    state.0.snapshot()
}

/// Manually check GitHub Releases for a newer signed version.
#[tauri::command]
pub(crate) async fn check_for_updates(
    app: tauri::AppHandle,
    state: State<'_, UpdateState>,
) -> CommandResult<UpdateSnapshot> {
    Ok(state.0.check(&app, true).await)
}

/// Download, verify, and install the available update, then restart the app.
#[tauri::command]
pub(crate) async fn install_update(
    app: tauri::AppHandle,
    state: State<'_, UpdateState>,
) -> CommandResult<()> {
    state.0.install(&app).await?;
    Ok(())
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "tauri::command macro requires owned parameters"
)]
pub(crate) fn quit_app(app: tauri::AppHandle) {
    app.exit(0);
}

/// Whether `url` uses an `http://` or `https://` scheme (case-insensitive per
/// RFC 3986), without allocating.
fn is_http_url(url: &str) -> bool {
    url.get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        || url
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
}

#[tauri::command]
#[expect(
    clippy::needless_pass_by_value,
    reason = "tauri::command macro requires owned parameters"
)]
pub(crate) fn open_url(url: String) -> CommandResult<()> {
    // http(s) only: refuse file://, custom schemes, or app launches. The
    // URL is passed to `open` as a single argv entry (no shell), so
    // query-string characters cannot be interpreted as shell syntax.
    if !is_http_url(&url) {
        return Err(CommandError::UrlScheme);
    }
    std::process::Command::new("open")
        .arg(&url)
        .spawn()
        .map_err(CommandError::OpenUrl)?;
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::panic,
    reason = "panicking on failure is standard in tests"
)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use super::{
        CommandError, apply_server_edit, hidden_mut, is_http_url, open_url, prometheus_field,
        unhide_workload, unwatch, validate_new_server,
    };
    use crate::config::{
        AppConfig, ConfigError, K8sTarget, ServerConfig, SshTarget, WatchedNamespace, WorkloadRef,
    };

    #[test]
    fn a_blank_prometheus_field_means_kubelet_stats() {
        for blank in [None, Some(String::new()), Some("   ".to_string())] {
            assert!(matches!(prometheus_field(blank), Ok(None)));
        }
        let set = prometheus_field(Some(" monitoring/prometheus-server:80 ".to_string()));
        assert!(matches!(set, Ok(Some(ref s)) if s.service == "prometheus-server"));
        assert!(prometheus_field(Some("prometheus-server".to_string())).is_err());
    }

    fn cluster(name: &str, context: &str, namespaces: &[&str]) -> ServerConfig {
        ServerConfig::K8s(K8sTarget {
            prometheus: None,
            auto_discover: None,
            name: name.into(),
            display_name: None,
            kubeconfig: None,
            context: context.to_string(),
            namespaces: namespaces
                .iter()
                .map(|ns| WatchedNamespace {
                    name: (*ns).to_string(),
                    hidden: BTreeSet::new(),
                })
                .collect(),
        })
    }

    fn bastion() -> ServerConfig {
        ServerConfig::Ssh(SshTarget {
            name: "bastion".into(),
            display_name: None,
            host: "10.0.1.50".to_string(),
            port: 22,
            user: "admin".to_string(),
            key_path: Some(PathBuf::from("/k")),
        })
    }

    fn watched(config: &AppConfig, server: &str) -> Vec<String> {
        match config.server(server) {
            Some(ServerConfig::K8s(target)) => {
                target.namespaces.iter().map(|ns| ns.name.clone()).collect()
            }
            other => panic!("no cluster {server}: {other:?}"),
        }
    }

    #[test]
    fn hidden_workloads_are_edited_on_the_named_namespace_only() {
        let mut config = AppConfig {
            servers: vec![cluster("prod", "prod", &["default", "s3"]), bastion()],
            ..AppConfig::default()
        };
        let api = WorkloadRef {
            kind: "Deployment".to_string(),
            name: "api".to_string(),
        };

        hidden_mut(&mut config, "prod".to_string(), "s3", false)
            .expect("watched namespace")
            .insert(api.clone());

        let Some(ServerConfig::K8s(prod)) = config.servers.first() else {
            unreachable!("fixture order");
        };
        assert!(prod.namespaces[0].hidden.is_empty());
        assert!(prod.namespaces[1].hidden.contains(&api));
        assert!(matches!(
            hidden_mut(&mut config, "prod".to_string(), "kube-system", false),
            Err(CommandError::UnknownNamespace { .. })
        ));
        // Auto-discovered namespaces create their hidden-workload slot on demand.
        hidden_mut(&mut config, "prod".to_string(), "discovered-ns", true)
            .expect("dynamic namespace")
            .insert(api.clone());
        assert!(matches!(
            hidden_mut(&mut config, "bastion".to_string(), "s3", false),
            Err(CommandError::WrongServerKind { .. })
        ));
        assert!(matches!(
            hidden_mut(&mut config, "nope".to_string(), "s3", false),
            Err(CommandError::UnknownServer(_))
        ));
    }

    #[test]
    fn unhide_workload_prunes_empty_namespace_in_auto_discover_mode() {
        let mut config = AppConfig {
            servers: vec![ServerConfig::K8s(K8sTarget {
                prometheus: None,
                auto_discover: Some(true),
                name: "bao".into(),
                display_name: None,
                kubeconfig: None,
                context: "bao".to_string(),
                namespaces: Vec::new(),
            })],
            ..AppConfig::default()
        };
        let api = WorkloadRef {
            kind: "Deployment".to_string(),
            name: "api".to_string(),
        };

        // Showing a workload that was never hidden does not create an empty entry.
        unhide_workload(&mut config, "bao".to_string(), "team-a", &api, true)
            .expect("no-op unhide");
        assert_eq!(watched(&config, "bao"), Vec::<String>::new());

        hidden_mut(&mut config, "bao".to_string(), "team-a", true)
            .expect("hide")
            .insert(api.clone());
        assert_eq!(watched(&config, "bao"), ["team-a"]);

        unhide_workload(&mut config, "bao".to_string(), "team-a", &api, true)
            .expect("unhide prunes empty entry");
        assert_eq!(watched(&config, "bao"), Vec::<String>::new());
    }

    #[test]
    fn unwatching_keeps_at_least_one_namespace() {
        let mut config = AppConfig {
            servers: vec![cluster("prod", "prod", &["default", "s3"])],
            ..AppConfig::default()
        };

        unwatch(&mut config, "prod".to_string(), "default").expect("two watched");

        assert_eq!(watched(&config, "prod"), ["s3"]);
        assert!(matches!(
            unwatch(&mut config, "prod".to_string(), "s3"),
            Err(CommandError::LastNamespace(_))
        ));
        assert!(matches!(
            unwatch(&mut config, "prod".to_string(), "default"),
            Err(CommandError::UnknownNamespace { .. })
        ));
    }

    #[tokio::test]
    async fn new_k8s_server_with_missing_kubeconfig_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("hippius1-oct.yaml");
        let mut server = cluster("hippius", "hippius", &["default"]);
        if let ServerConfig::K8s(target) = &mut server {
            target.kubeconfig = Some(missing.clone());
        }

        let err = validate_new_server(&server)
            .await
            .expect_err("missing kubeconfig must be rejected");

        let rendered = serde_json::to_value(&err).expect("serialize");
        let rendered = rendered.as_str().expect("errors serialize as strings");
        assert!(
            rendered.contains(&missing.display().to_string()),
            "{rendered}"
        );
    }

    #[tokio::test]
    async fn new_ssh_server_is_not_validated_up_front() {
        let server = ServerConfig::Ssh(SshTarget {
            name: "bastion".into(),
            display_name: None,
            host: "10.0.1.50".to_string(),
            port: 22,
            user: "admin".to_string(),
            key_path: Some(PathBuf::from("/does/not/exist")),
        });

        validate_new_server(&server)
            .await
            .expect("ssh entries are checked by connecting, not on add");
    }

    #[test]
    fn errors_serialize_with_their_cause_chain() {
        let err = CommandError::OpenUrl(std::io::Error::other("no browser"));

        let json = serde_json::to_value(&err).expect("serialize");

        assert_eq!(json, "failed to open url: no browser");
    }

    #[test]
    fn apply_server_edit_preserves_hidden_workloads_and_display_name() {
        let mut config = AppConfig {
            servers: vec![cluster("prod", "prod", &["default", "s3"]), bastion()],
            ..AppConfig::default()
        };
        let api = WorkloadRef {
            kind: "Deployment".to_string(),
            name: "api".to_string(),
        };
        hidden_mut(&mut config, "prod".to_string(), "s3", false)
            .expect("hide")
            .insert(api.clone());
        config.servers[0].set_display_name(Some("Production".to_string()));

        // Edit the cluster: change context and drop `default`, keeping `s3`.
        let edited = cluster("prod", "prod-v2", &["s3", "payments"]);
        apply_server_edit(&mut config, "prod", edited).expect("edit cluster");
        let ServerConfig::K8s(prod) = &config.servers[0] else {
            panic!("expected k8s");
        };
        assert_eq!(prod.context, "prod-v2");
        assert_eq!(prod.display_name.as_deref(), Some("Production"));
        assert!(prod.namespace("s3").expect("s3").hidden.contains(&api));
        assert!(prod.namespace("payments").is_some());

        // Switching kind is refused.
        assert!(matches!(
            apply_server_edit(&mut config, "prod", bastion()),
            Err(CommandError::Config(ConfigError::Invalid { .. }))
        ));
        let mut wrong_kind_same_name = bastion();
        if let ServerConfig::Ssh(ref mut s) = wrong_kind_same_name {
            s.name = "prod".into();
        }
        assert!(matches!(
            apply_server_edit(&mut config, "prod", wrong_kind_same_name),
            Err(CommandError::WrongServerKind { .. })
        ));

        // Editing a cluster to duplicate another cluster's (kubeconfig, context) is refused.
        config
            .servers
            .push(cluster("staging", "staging-ctx", &["default"]));
        let dup_ctx = cluster("staging", "prod-v2", &["default"]);
        assert!(matches!(
            apply_server_edit(&mut config, "staging", dup_ctx),
            Err(CommandError::Config(ConfigError::Invalid { .. }))
        ));
    }

    #[test]
    fn open_url_refuses_non_http_schemes() {
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ssh://box",
            "http:",
            "https:",
            "aaaaaa€",
            "",
        ] {
            assert!(!is_http_url(url), "{url:?}");
            assert!(matches!(
                open_url(url.to_string()),
                Err(CommandError::UrlScheme)
            ));
        }
        for allowed in [
            "https://grafana.internal/alerts",
            "http://localhost:3000",
            "HTTPS://GRAFANA.INTERNAL/ALERTS",
            "HtTp://127.0.0.1:3000",
        ] {
            assert!(is_http_url(allowed), "{allowed:?}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pasteboard_write_round_trips_utf8_text() {
        use objc2_app_kit::NSPasteboard;
        use objc2_foundation::NSString;

        let pb = NSPasteboard::pasteboardWithUniqueName();
        super::write_to_pasteboard(&pb, "kubectl logs -f 'api-1' — ✓").expect("write");
        let data_type = NSString::from_str("public.utf8-plain-text");
        let got = pb.stringForType(&data_type).expect("read back").to_string();
        assert_eq!(got, "kubectl logs -f 'api-1' — ✓");
    }
}
