# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

## [0.3.0] - 2026-12-17

### Added

- Namespace pages show how full each pod's volumes are: a Disk column (the fullest volume of the pod), the bytes used across the namespace in the summary, one line per claim in the opened pod, and a percentage per claim in the Volumes list. This covers Ceph RBD and CephFS claims, and Postgres clusters with separate data and WAL volumes
- A node's pod list shows each pod's disk use
- TLS connections (Kubernetes, Grafana) offer the post-quantum hybrid `X25519MLKEM768` first
- A warning in the log when an SSH host negotiates a key exchange that is not post-quantum

### Changed

- `metrics-update` payload: a pod has `volumes` (each `{ claim, usage }`) instead of `pvc`, and each entry of the namespace's `pvcs` has `usage`
- A volume that nothing measured shows "–" instead of 0%
- The app uses one font, Inter, instead of Geist and Geist Mono
- The logo in the popover is the tray icon
- Clusters get fewer requests. Node and pod status, CPU and memory are read on every poll as before; disk, network and volume figures at most every 30 s; events, requested capacity and other resources at most every 60 s. A pod that starts failing has its events read at once, and a reading that missed something is repeated on the next three polls. Refresh now reads everything
- The cluster-wide pod lists are made on every poll only when more than 4 namespaces are watched; below that each namespace is listed on its own
- Lists that show current state are answered from the API server's cache instead of etcd
- Closing the popover no longer starts a poll, and opening it starts one only when the figures are older than the "While open" interval
- `metrics-update` payload: a cluster has `allocatable`, summed over its nodes
- russh 0.66 and the other Rust dependencies of the group update. russh 0.66 puts each algorithm behind a Cargo feature, so ML-KEM, ECDSA and AES are now named explicitly

### Fixed

- A pod's volumes were added together, so a full WAL volume could stay green. The fullest volume now decides
- A full volume or node disk now colours the pod or node in the popover, as it already did the tray, also when the metrics API has no CPU and memory sample
- Offline notifications for clusters use the display name
- Opening the popover no longer clears the tray icon's warning colour while the problem lasts
- Events that could not be read in time no longer replace the ones shown with nothing
- Network rates count each byte once: the traffic of a host's or node's uplinks, not also that of the bridges, VLANs and container interfaces it passes through. On EKS the pods' `eni*` interfaces are left out, also when Prometheus is the source
- Network rates from kubelet stats are measured between the kubelet's own sample times, not between polls, so a sample read twice no longer shows as 0 or as a spike
- An SSH host has CPU and network figures from the first poll after it connects, measured once the login has settled (about 5 s). A host slow to log in shows its average CPU since boot first, and its current figures from the next poll
- Opening the popover after the computer slept reads everything again
- A namespace whose pods or metrics cannot be read shows "–" for CPU and memory instead of 0

## [0.2.0] - 2026-12-06

### Added

- End-to-end signed releases and in-app auto-updater (`tauri-plugin-updater` + `.github/workflows/release.yml`): automatic launch & daily update checks (`auto_check_updates` config toggle, default on), Overview update banner with live download progress and dismiss-per-version, **Settings → Updates** section with current version, manual **Check for updates**, **Update & restart**, and GitHub Release notes fallback, plus automated Apple Silicon `.dmg` + minisign-signed `.app.tar.gz` + `latest.json` publishing with `requireSignedVersion` enabled
- Dedicated **Notifications** view (opened via a severity-badged bell button in the Overview header or the clickable issues pill in the footer): groups active issues into **Critical** and **Warning** sections with severity filter tabs (`All` / `Critical` / `Warning`), inline quick filtering (`/` or search toggle), click-to-jump navigation that returns to Notifications on Back, and per-item or bulk **Acknowledge** / **Restore** actions (preserved across transient offline/Grafana blips and pruned automatically once resolved)
- A cluster can read node disk, node and pod network, and PVC usage from a Prometheus inside it (`prometheus: "namespace/service:port"` on the cluster, the port a number or a name, set from the cluster menu with "Prometheus…" or the `set_prometheus` command), through the API server's service proxy. It needs `services/proxy` in that namespace instead of `nodes/proxy`. A malformed value in the file is ignored with a warning, not a reason to set the config aside
- Night Glass popover: overview (cluster rings with requested capacity, node matrix, namespace rows, hosts), notifications page, cluster page (sparkline history, nodes with conditions and their pods, namespaces), and namespace page (pods grouped by workload with a ready count); native macOS blur behind the window, bundled Geist fonts
- Add form picks namespaces from the cluster (`list_namespaces` command) and can watch another namespace of an existing cluster
- UI unit tests for the model and formatting, run in CI with `node --test`
- Per-node reports: ready, cordoned, pressure conditions, roles, kubelet version, allocatable, and CPU/memory/disk usage; a node at a threshold now notifies on its own and colours the tray (one-node clusters count once, as the cluster)
- Requested CPU and memory across the cluster, against allocatable, when pods can be listed in all namespaces
- Each pod reports the node it runs on
- `unwatch_namespace` command
- The pod sheet shows what each usage bar is measured against, for example `1.6c of 16.0c · node` (pod `usage.ceiling.cpu` and `.memory`, each `{ amount, source }` with source `limit`, `node` or `cluster`)
- Pod-level resources (`spec.resources`, Kubernetes 1.34) count as the pod's limits and requests
- Kubeconfig exec credential plugins (kubectl-bao for OpenBao, aws, gke-gcloud-auth-plugin) work when the app starts from Finder or at login: they get the login shell's PATH, unless the kubeconfig sets one
- `k8s_login` command and a Log in button on a cluster whose credential plugin failed: it runs the plugin interactively (an OpenBao or OIDC sign-in in the browser), then polls the cluster at once, past any backoff. An offline report carries `needs_login`; such a cluster is not polled again until the login, so a plugin that ignores `spec.interactive` (kubectl-bao today) starts at most one browser sign-in per expiry. A poll that times out on a cluster with a credential plugin also offers the login
- A cluster whose credentials may not list nodes (a namespace-scoped account) shows its watched namespaces instead of going offline; its `metrics-update` payload then has no totals, `disk`, `net`, `requested` or `nodes`, and a pod without a limit has no usage rather than 0%

### Changed

- Removed the inline attention card from the top of the Overview page in favor of the dedicated Notifications view, keeping the main dashboard focused on cluster and host metrics
- A Kubernetes entry is one cluster watching several namespaces (`namespaces`, each with its own `hidden`); entries sharing a kubeconfig context merge on load, and adding a known context adds its namespace to that cluster. Nodes are polled once per cluster instead of once per namespace
- `metrics-update` cluster payload: `nodes`, `namespaces` (each with `pods`), and `requested` replace `pods` and `node_count`; notification labels are `cluster node <name>` and `cluster/namespace/pod`
- `hide_workload`, `show_workload` and `open_pod_logs` take a `namespace`
- The `metrics-update` payload is typed per server kind (`kind`, `status`, `metrics` or `error`), with pods nested inside their cluster
- `save_config_cmd` is replaced by `save_settings`, which never touches the server list; terminal commands take a server name instead of connection details
- Config changes are validated (new names unique and without `/`, changed poll intervals in range); the `poll_interval_secs` alias is gone
- Grafana token is cached and re-read only after a change or a 401/403
- Refused kubelet stats (`nodes/proxy`) are logged once and not requested again until the client reconnects, instead of one warning per node on every poll
- Polls run exec credential plugins non-interactively (`interactiveMode: Never`), so a background poll never opens a browser to sign in, and a failed plugin reports what it printed instead of kube's dump of its command and environment
- Grafana URLs must be https (http only for loopback), so the token never crosses the network in cleartext
- A host key that cannot be written to `known_hosts` is refused instead of accepted unrecorded
- CI runs the full `cargo deny check` (licenses, bans, sources, advisories)
- kube 5.1 (was 3.0), k8s-openapi 0.29 (was 0.27) and dirs 7 (was 6). kube parses kubeconfig files with serde_saphyr instead of the deprecated serde_yaml
- Tauri 2.12 (was 2.11), which brings tray-icon 0.25.1 and the dialog, notification, clipboard and autostart plugins up to date
- Grafana requests use reqwest 0.13 (was 0.12), the version Tauri already links, and verify certificates against the macOS trust store instead of the bundled webpki roots, so a CA trusted in Keychain Access now works
- TLS (kube, Grafana) uses aws-lc-rs, which russh already links, instead of ring, so the build carries one crypto library
- Rust toolchain pinned to 1.99.1 (was 1.98.0), which picks up the 1.98.1 fix for a vtable miscompile that crashed boxed async trait objects on aarch64-apple-darwin, and the 1.99.1 fix for x86_64 `extern "C"` functions returning `bool`

### Fixed

- A pod's CPU and memory percent no longer uses its requests as the ceiling. A pod without a limit is measured against its node, so a busy pod with no limit no longer reads 100% or more and raises a false crit
- Pod limits and cluster requests follow Kubernetes' `PodLimits` and `PodRequests`. Native sidecars add to the app containers, a running init container is measured against its own step, and a zero limit is no limit
- SSH host-key check failed open when `known_hosts` was unreadable or had an unparseable entry for the host, or named the host only in a line russh skips (tabs, wildcards, `@revoked`)
- Tray click and blur grace windows used the wall clock and could swallow clicks after a clock step
- Memory limits stored as milli-bytes (e.g. `1.2Gi` canonicalised by the API server) were ignored
- Pod "last event" could be stale: events are now paged and compared across all timestamp fields
- Pod threshold notifications re-fired every poll
- Fingerprint-less Grafana alerts shared one dedup key
- Pods with only some containers capped showed inflated CPU/memory percentages
- An unparseable config file could be overwritten by defaults on the next save

### Security

- russh 0.65.2 (was 0.60.3): fixes RUSTSEC-2026-0492 to -0495 and the moderate and low russh advisories, including GHSA-9264-jvgf-6w2f (key-exchange callback ran before the host key was checked). Host keys are checked against `known_hosts` as before; a host certificate is refused
- crypto-bigint 0.7.11 fixes RUSTSEC-2026-0387 (secret-dependent timing in RSA and ECDSA arithmetic)
- rsa 0.10.0 (via russh) fixes RUSTSEC-2023-0071 (Marvin timing side-channel); its `deny.toml` ignore is gone
- tokio 1.54 (was 1.52) fixes RUSTSEC-2026-0386 (`AsyncFd::new` violated I/O safety)
- async-executor 1.14.1 replaces the yanked 1.14.0

## [0.1.0] - 2026-09-18

First tagged shape of the app: a macOS menu-bar dashboard for Kubernetes, SSH hosts, and Grafana alerts.

### Added

- Kubernetes cluster and per-pod metrics (Metrics API, restarts, PVC, events)
- SSH host metrics over key-based auth (`top` / `free` / `df` / `/proc/net/dev`)
- Grafana firing-alert ingestion; token in the OS keychain
- Tray popover with refined dark UI, dual poll intervals, autostart, threshold notifications
- In-app remove with confirmation; expanded pod lists capped to three visible rows and sorted A–Z

### Fixed

- macOS 27 tray left-click swallowed by an attached status-item menu; popover now opens on click, Quit lives in the footer
- Expand `~/` in SSH key and kubeconfig paths
- Keep Grafana tray severity across consecutive fetch errors
- Crit tray icon is not replaced by a lifetime pod restart count
- SSH add form no longer blocked by a hidden Kubernetes namespace field
- Window height includes the Grafana alerts section
- IPv6 SSH addresses are bracketed for both polling and Open Terminal
