//! Observer Ward — tray dashboard for Kubernetes, SSH hosts, and Grafana alerts.

mod commands;
mod config;
mod error;
mod grafana;
mod k8s;
mod metrics;
mod poller;
mod ssh;
mod terminal;
mod tray;
mod updater;

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use tauri_plugin_autostart::MacosLauncher;
use tokio::sync::Notify;

use commands::{
    LatestAlerts, LatestMetrics, RetryState, TokenEpochState, UpdateState, UpdateWakeState,
    WakeState, add_server, check_for_updates, copy_to_clipboard, delete_grafana_token, get_config,
    get_latest_alerts, get_latest_metrics, get_update_status, has_grafana_token, hide_workload,
    inspect_kubeconfig, install_update, k8s_login, list_namespaces, open_pod_logs,
    open_ssh_terminal, open_url, pick_kubeconfig, pick_ssh_key, quit_app, refresh_now,
    remove_server, rename_server, resize_window, save_settings, set_grafana_token, set_prometheus,
    show_workload, test_grafana_connection, unwatch_namespace, update_server,
};
use config::ConfigStore;
use grafana::TokenEpoch;
use poller::{Poller, PollerHandles, RetryNow};
use tray::setup_tray_and_window;
use updater::UpdateManager;

fn builder_with_plugins() -> tauri::Builder<tauri::Wry> {
    tauri::Builder::default()
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state == tauri_plugin_global_shortcut::ShortcutState::Pressed {
                        tray::toggle_popover(app);
                    }
                })
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
}

/// Run the Observer Ward application.
///
/// # Errors
///
/// Returns an error if the config directory cannot be determined, the
/// Tauri runtime fails to start, or the tray icon cannot be created.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_target(cfg!(debug_assertions))
        .with_max_level(tracing::Level::INFO)
        .init();

    // Record the opt-out before AppKit enables automatic-termination
    // support for the hidden popover. See `disable_automatic_termination`.
    #[cfg(target_os = "macos")]
    tray::disable_automatic_termination();

    let config_path = config::config_path()?;
    let initial_config = config::load_config_or_default(&config_path);
    let initial_shortcut = initial_config.global_shortcut.clone();
    let config = Arc::new(ConfigStore::new(config_path, initial_config));
    let is_window_visible = Arc::new(AtomicBool::new(false));
    let poll_wake = Arc::new(Notify::new());
    let token_epoch = Arc::new(TokenEpoch::default());
    let retry = Arc::new(RetryNow::default());
    let latest_metrics = Arc::new(Mutex::new(None));
    let latest_alerts = Arc::new(Mutex::new(None));
    let updater = Arc::new(UpdateManager::new(env!("CARGO_PKG_VERSION").to_string()));
    let update_wake = Arc::new(Notify::new());

    builder_with_plugins()
        .manage(Arc::clone(&config))
        .manage(WakeState(Arc::clone(&poll_wake)))
        .manage(TokenEpochState(Arc::clone(&token_epoch)))
        .manage(RetryState(Arc::clone(&retry)))
        .manage(LatestMetrics(Arc::clone(&latest_metrics)))
        .manage(LatestAlerts(Arc::clone(&latest_alerts)))
        .manage(UpdateState(Arc::clone(&updater)))
        .manage(UpdateWakeState(Arc::clone(&update_wake)))
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_settings,
            add_server,
            update_server,
            pick_kubeconfig,
            pick_ssh_key,
            inspect_kubeconfig,
            list_namespaces,
            k8s_login,
            remove_server,
            rename_server,
            hide_workload,
            show_workload,
            set_prometheus,
            unwatch_namespace,
            resize_window,
            open_ssh_terminal,
            open_pod_logs,
            copy_to_clipboard,
            set_grafana_token,
            has_grafana_token,
            delete_grafana_token,
            test_grafana_connection,
            get_latest_metrics,
            get_latest_alerts,
            get_update_status,
            check_for_updates,
            install_update,
            open_url,
            refresh_now,
            quit_app,
        ])
        .setup(move |app| {
            setup_tray_and_window(app, &is_window_visible, &poll_wake)?;
            if let Some(hotkey) = initial_shortcut.as_deref()
                && let Err(e) = tray::apply_global_shortcut(app.handle(), Some(hotkey), None)
            {
                tracing::warn!("could not register global shortcut '{hotkey}': {e}");
            }

            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            updater::spawn_background_loop(
                app.handle().clone(),
                Arc::clone(&config),
                updater,
                update_wake,
            );

            let mut poller = Poller::new(PollerHandles {
                app_handle: app.handle().clone(),
                config,
                is_visible: is_window_visible,
                wake: poll_wake,
                token_epoch,
                retry,
                latest_metrics,
                latest_alerts,
            });
            tauri::async_runtime::spawn(async move { poller.run().await });

            Ok(())
        })
        .run(tauri::generate_context!())?;

    Ok(())
}
