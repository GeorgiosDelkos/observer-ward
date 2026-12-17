# Observer Ward

Tray-based Kubernetes and SSH monitoring dashboard built with Tauri 2 + vanilla JS.

## Quick Reference

| Component | Path | Language |
|-----------|------|----------|
| Backend | `src-tauri/src/` | Rust |
| Frontend | `ui/` | JS/HTML/CSS |
| Config file | `~/Library/Application Support/observer-ward/config.json` (macOS) | JSON |
| Tauri config | `src-tauri/tauri.conf.json` | JSON |

## Build & Test

```sh
cd src-tauri
cargo test                                          # run all tests
cargo fmt --all -- --check                          # format check
cargo clippy --all-targets --all-features -- -D warnings  # lint

# from repo root (not src-tauri):
cargo tauri dev                                     # run in dev mode
cargo tauri build                                   # production build
```

## Architecture

**Backend modules:**

- `lib.rs` -- crate root, Tauri builder, `run()`
- `commands.rs` -- Tauri IPC commands
- `tray.rs` -- tray icon, popover show/hide, blur grace
- `terminal.rs` -- open ssh/kubectl in Warp or Terminal.app
- `config.rs` -- `AppConfig`/`ServerConfig` models, `ConfigStore` (validated, serialized writes), JSON persistence
- `error.rs` -- error-chain formatting at the Tauri command boundary
- `metrics.rs` -- `ServerReport` (per-kind `Health<HostMetrics|ClusterMetrics>`, clusters hold `namespaces` with their pods, and `capacity` (totals and `nodes`) unless nodes are forbidden; an offline report says whether a login may help), levels, alert types
- `poller.rs` -- async poll loop with failure tracking and backoff; a cluster that needs a login is not polled again until `k8s_login` succeeds
- `k8s.rs` + `k8s/` -- one backend per cluster: Metrics API + kubelet stats, per-node reports (`k8s/nodes.rs`), cluster-wide requests (`k8s/requests.rs`), pods per watched namespace; namespaces only when nodes are forbidden. `k8s/exec_auth.rs` runs exec credential plugins (kubectl-bao): login-shell PATH, non-interactive in polls, interactive in `k8s_login`. Exec-auth and `auto_discover` clusters automatically discover accessible namespaces and an in-cluster Prometheus (`k8s/discover.rs`) plus allowed namespace resources (Deployments, StatefulSets, DaemonSets, CronJobs, Services, PVCs, ConfigMap count in `k8s/resources.rs`), skipping `403 Forbidden` items silently. Disk, network and PVC figures (`k8s/figures.rs`) come from kubelet stats (`k8s/stats.rs`, needs `nodes/proxy`) or, when the cluster sets or discovers `prometheus`, from Prometheus through the service proxy (`k8s/prometheus.rs`). Volume usage is kept per claim and a pod is rated by its fullest volume, never by their sum
- Cluster load: `K8sBackend` reads nodes, pods and CPU/memory on every poll, host figures every `HOST_EVERY` (30 s), and events, other resources and requests every `DETAILS_EVERY` (60 s), each kept in a `Refresh`, which repeats an incomplete reading on the next `RETRIES` polls; `expire_readings` (manual refresh) makes all due. Cluster-wide pod lists run on every poll only above `MANY_NAMESPACES`. `k8s/list.rs` holds the list helpers (`cached` answers from the API server's watch cache; events always reach etcd) and `ListError`; `k8s/namespaces.rs` reads the watched namespaces
- `clock.rs` -- `Moment`: elapsed time that counts the time the computer slept, which `Instant` does not on macOS; use it for the age of readings
- `interfaces.rs` -- which network interfaces count towards a host's or node's traffic (uplinks only)
- `ssh.rs` + `ssh/` -- SSH remote command parsing (top/free/df/proc). ML-KEM key exchange depends on the russh features named in `Cargo.toml`; TLS gets it from the `rustls` `prefer-post-quantum` feature. Tests assert the TLS order; see `SECURITY.md`
- `grafana.rs` -- Grafana Alertmanager firing alerts; token in Keychain
- `updater.rs` -- `UpdateManager`, launch + daily update checks against GitHub Releases `latest.json`, minisign-verified bundle installation (`requireSignedVersion`), `update-status` event stream

**Frontend:** Vanilla JS as native ES modules, no build step. `ui/js/model.js` holds state and derived health (no DOM); `view.js` renders the overview, cluster and namespace pages as HTML strings with `data-action` attributes that `app.js` dispatches; `forms.js` (add, edit) and `settings.js` own their pages (a metrics update never re-renders a form), share `form-kit.js`, and check input with the DOM-free `validate.js`. Receives `metrics-update`, `poll-start`, `alerts-update`, `update-status`, and `popover-visibility` events (animations and the 1s live timer pause while hidden). Pure modules are tested with `node --test tests/ui/*.test.mjs`.

**Design ("Night Glass"):** structure (row heights, window inset, corners, controls) on a 4px grid and inner spacing on an even 2px scale; all text on one 22px edge (8px page inset + 14px card padding); concentric corners (window 24, card 16, inner list 10, control 8); borders as inset box-shadows so they never shift the text edge; colour only for state (mint/amber/coral) and iris for interactive. Native macOS blur comes from `windowEffects` (`hudWindow`) in `tauri.conf.json`. One font, Inter, for everything, with tabular digits; it is bundled in `ui/fonts/` because the CSP only allows `'self'`. The logo (`mark` in `view.js`) is the tray icon as a vector; change both together. Verify layout changes visually before calling them done.

Poll intervals: foreground (popover open, default 10s) and background (hidden, default 300s). Do not attach an NSMenu to the tray icon (macOS 27 swallows left-click). Remove confirmation is an in-window overlay, never `window.confirm`. A `K8sTarget` is one cluster (kubeconfig + context) watching several namespaces; legacy one-namespace entries merge on load (`AppConfig::merge_clusters`). Pods are hidden by owning workload per namespace (`WatchedNamespace.hidden`), filtered in the poller so hidden pods never reach the tray, notifier, or UI.

**Data flow:** Poll loop -> collect metrics per server -> emit Tauri event -> frontend re-renders.

## Conventions

- Strict lints: `unsafe_code = "forbid"`, `unreachable_pub`, and clippy denies `unwrap`, `expect`, `panic`, `todo`, `dbg!`, `print`
- `tracing` for logging (no `println!`)
- `ServerConfig` is a tagged enum (`type` field in JSON)
- Metric thresholds: green < 60%, amber 60-85%, red >= 85%
- No `..` imports. `super` is allowed inside a concept module (`k8s/`, `ssh/`) for siblings. No wildcard matches on crate enums.
- Tests colocated in each module (`#[cfg(test)]`)
