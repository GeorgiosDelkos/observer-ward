// App state and everything derived from it: per-card history, restart
// tracking, health levels, and notifications. No DOM here.

import { downloadSize, fullPercent, level, setThresholds, worse } from "./format.js";

const HISTORY_MAX = 20;

/** A restart this recent puts the pod on the attention list. */
const RECENT_RESTART_MS = 60 * 60 * 1000;

/** Pod statuses that mean the pod is not doing its job. */
const FAILED_STATUSES = new Set([
  "CrashLoopBackOff",
  "ImagePullBackOff",
  "ErrImagePull",
  "OOMKilled",
  "Failed",
  "Unknown",
]);

export const state = {
  /** `servers` from the config, in config order. */
  servers: [],
  grafanaEnabled: false,
  /** Server name -> latest report, with namespaces filtered to the config. */
  reports: new Map(),
  /** Latest `alerts-update` payload, or null before the first one. */
  alerts: null,
  /** Cluster name -> { cpu, mem, disk } arrays of recent total percentages. */
  history: new Map(),
  /** Pod key -> { cluster, count, raisedAt }; raisedAt is when it last rose. */
  restarts: new Map(),
  updatedAt: 0,
  syncing: false,
  /** Clusters whose credential-plugin login is running. */
  loggingIn: new Set(),
  /** Notification id -> scope ({ server?, grafanaAlert? }) acknowledged by the user. */
  dismissed: new Map(),
  /** Latest `update-status` snapshot from the backend, or null before init. */
  update: null,
  /** Version whose overview update banner was dismissed via "Later". */
  dismissedUpdateVersion: null,
  /** Whether the user dismissed the latest overview update error banner. */
  dismissedUpdateError: false,
};

export function setConfig(config) {
  state.servers = config.servers ?? [];
  state.grafanaEnabled = Boolean(config.grafana?.enabled && config.grafana?.url);
  setThresholds(config.warn_threshold, config.crit_threshold);
  // Drop reports of servers no longer configured, and namespaces no
  // longer watched, right away rather than at the next poll.
  const reports = new Map();
  for (const [name, report] of state.reports) {
    const server = serverConfig(name);
    if (server) {
      reports.set(name, filtered(report, server));
    }
  }
  state.reports = reports;
  pruneDismissed();
}

export function serverConfig(name) {
  return state.servers.find((s) => s.name === name) ?? null;
}

/** A server's user-facing label from config: `display_name` when set, else `name`. */
export function displayName(name) {
  return serverConfig(name)?.display_name || name;
}

export function clusters() {
  return state.servers.filter((s) => s.type === "k8s");
}

export function hosts() {
  return state.servers.filter((s) => s.type === "ssh");
}

/** Online metrics of server `name`, or null while offline or not yet polled. */
export function metricsOf(name) {
  const report = state.reports.get(name);
  return report?.status === "online" ? report.metrics : null;
}

export function errorOf(name) {
  const report = state.reports.get(name);
  return report?.status === "offline" ? report.error ?? "offline" : null;
}

/** Whether cluster `name` is offline because its credential plugin failed, so a login may help. */
export function needsLogin(name) {
  const report = state.reports.get(name);
  return report?.status === "offline" && report.needs_login === true;
}

export function hiddenOf(cluster, namespace) {
  const server = serverConfig(cluster);
  return server?.namespaces?.find((ns) => ns.name === namespace)?.hidden ?? [];
}

/** Whether cluster `name` dynamically discovers all accessible namespaces. */
export function isAutoDiscover(name) {
  const server = serverConfig(name);
  if (server?.auto_discover === false) {
    return false;
  }
  return Boolean(server?.auto_discover || metricsOf(name)?.auto_discover);
}

/** Whether a namespace report carries auxiliary Kubernetes resources. */
export function hasResources(ns) {
  return resourceCount(ns) > 0;
}

/** Total count of discovered auxiliary resources in a namespace. */
export function resourceCount(ns) {
  const r = ns?.resources;
  if (!r) {
    return 0;
  }
  return (r.workloads?.length ?? 0)
    + (r.services?.length ?? 0)
    + (r.pvcs?.length ?? 0)
    + (r.configmaps ?? 0);
}

/**
 * Whether a namespace page shows its resources rather than its pods: when
 * asked to by `tab`, or when the pods cannot be listed.
 */
export function showsResources(ns, tab) {
  return hasResources(ns) && (tab === "resources" || (!ns.pods && tab !== "pods"));
}

/** The report of one namespace of `cluster`, or null. */
export function namespaceOf(cluster, namespace) {
  return metricsOf(cluster)?.namespaces?.find((ns) => ns.name === namespace) ?? null;
}

/** Whether namespaces are added to `cluster` by hand: it finds none by itself. */
export function addsNamespaces(cluster) {
  const metrics = metricsOf(cluster);
  return !isAutoDiscover(cluster)
    || Boolean(metrics?.namespace_list_forbidden)
    || metrics?.namespaces?.length === 0;
}

export function podKey(cluster, namespace, pod) {
  return `${cluster}/${namespace}/${pod}`;
}

// ── Ingest ──────────────────────────────────────

/** Take a `metrics-update` payload. */
export function ingestMetrics(update) {
  const previous = state.reports;
  const reports = new Map();
  const seen = new Set();
  const now = Date.now();

  for (const report of update.servers ?? []) {
    const server = serverConfig(report.name);
    if (!server) {
      continue;
    }
    const next = filtered(keepListedPods(report, previous.get(report.name)), server);
    reports.set(report.name, next);
    if (next.status !== "online" || server.type !== "k8s") {
      continue;
    }
    // Only cluster totals are drawn as history.
    if (hasCapacity(next.metrics)) {
      record(report.name, next.metrics);
    }
    for (const ns of next.metrics.namespaces ?? []) {
      for (const pod of ns.pods ?? []) {
        const key = podKey(report.name, ns.name, pod.name);
        seen.add(key);
        trackRestarts(key, report.name, pod.restart_count, now);
      }
    }
  }

  state.reports = reports;
  // An offline cluster keeps its history and restart flags for when it
  // returns; a removed one, or a pod no longer listed, is gone.
  for (const key of state.history.keys()) {
    if (!reports.has(key)) {
      state.history.delete(key);
    }
  }
  for (const [key, entry] of state.restarts) {
    if (!seen.has(key) && reports.get(entry.cluster)?.status !== "offline") {
      state.restarts.delete(key);
    }
  }
  state.updatedAt = now;
  state.syncing = false;
  pruneDismissed();
}

export function ingestAlerts(update) {
  state.alerts = update;
  pruneDismissed();
}

// ── Updates ─────────────────────────────────────

export function ingestUpdate(snapshot) {
  state.update = snapshot ?? null;
  if (snapshot?.state?.status !== "error") {
    state.dismissedUpdateError = false;
  }
}

export function dismissUpdateVersion(version) {
  state.dismissedUpdateVersion = version || null;
}

export function dismissUpdateError() {
  state.dismissedUpdateError = true;
}

export function updatePhase() {
  return state.update?.state ?? null;
}

/**
 * How far an update being installed is, as a bar: `{ percent, indeterminate }`,
 * or null while none is.
 */
export function updateProgress(phase) {
  if (phase?.status === "downloading") {
    const percent = updateProgressPercent(phase.downloaded, phase.total);
    return { percent: percent ?? 28, indeterminate: percent === null };
  }
  if (phase?.status === "installing") {
    return { percent: 36, indeterminate: true };
  }
  return phase?.status === "restarting" ? { percent: 100, indeterminate: false } : null;
}

/** "50% · 5.0 MB / 10.0 MB", as much of it as is known; "" before the first byte. */
export function downloadDetail({ downloaded, total }) {
  const percent = updateProgressPercent(downloaded, total);
  if (percent !== null) {
    return `${percent}% · ${downloadSize(downloaded)} / ${downloadSize(total)}`;
  }
  return downloaded > 0 ? downloadSize(downloaded) : "";
}

/** What an update phase says in one line, or "" when there is nothing to say. */
export function updateMessage(phase) {
  switch (phase.status) {
    case "checking":
      return "Checking GitHub Releases…";
    case "up_to_date":
      return "You’re on the latest version.";
    case "available":
      return `Version v${phase.version} is available${phase.pub_date ? ` (${phase.pub_date})` : ""}.`;
    case "downloading":
      return `Downloading v${phase.version}… ${downloadDetail(phase)}`.trim();
    case "installing":
      return `Installing v${phase.version}… Replacing application bundle.`;
    case "restarting":
      return `Restarting into Observer Ward v${phase.version}…`;
    case "error":
      return phase.message || "Update check failed.";
    default:
      return "";
  }
}

/** Whether a newer release is available, downloading, installing, or restarting. */
export function hasAvailableUpdate() {
  const phase = updatePhase();
  return phase?.status === "available" || updateProgress(phase) !== null;
}

/** Whether the overview update banner should be visible. */
export function showUpdateBanner() {
  const phase = updatePhase();
  if (!phase) {
    return false;
  }
  if (updateProgress(phase)) {
    return true;
  }
  if (phase.status === "error") {
    return !state.dismissedUpdateError;
  }
  return phase.status === "available" && phase.version !== state.dismissedUpdateVersion;
}

/** Download completion percentage (0–100) when total size is known, else null. */
export function updateProgressPercent(downloaded, total) {
  if (!Number.isFinite(total) || total <= 0) {
    return null;
  }
  return Math.max(0, Math.min(100, Math.round(((downloaded ?? 0) / total) * 100)));
}

/** A namespace whose pods could not be listed keeps its last pods. */
function keepListedPods(report, before) {
  if (report.kind !== "k8s" || report.status !== "online" || before?.status !== "online") {
    return report;
  }
  const namespaces = report.metrics.namespaces.map((ns) => {
    if (Array.isArray(ns.pods)) {
      return ns;
    }
    const last = before.metrics.namespaces.find((b) => b.name === ns.name);
    // Stale only when there is an earlier list to show.
    return { ...ns, pods: last?.pods ?? null, stale: Boolean(last?.pods) };
  });
  return { ...report, metrics: { ...report.metrics, namespaces } };
}

/** Keep only watched namespaces (or all discovered namespaces in auto-discover
 * mode) and pods/resources of workloads not hidden: the backend filters too,
 * this covers a poll already running during an edit. */
function filtered(report, server) {
  if (report.status !== "online" || server.type !== "k8s") {
    return report;
  }
  const autoDiscover = server.auto_discover !== false
    && Boolean(report.metrics.auto_discover || server.auto_discover);
  const applyHidden = (ns, hidden) => {
    const pods = Array.isArray(ns.pods)
      ? (hidden?.length
        ? ns.pods.filter((p) => !hidden.some((w) => w.kind === p.workload.kind && w.name === p.workload.name))
        : ns.pods)
      : null;
    if (!ns.resources || !hidden?.length) {
      return { ...ns, pods };
    }
    const workloads = (ns.resources.workloads ?? []).filter(
      (w) => !hidden.some((h) => h.kind === w.kind && h.name === w.name),
    );
    return { ...ns, pods, resources: { ...ns.resources, workloads } };
  };
  const namespaces = [];
  if (autoDiscover) {
    const hiddenByNs = new Map((server.namespaces ?? []).map((w) => [w.name, w.hidden ?? []]));
    for (const ns of report.metrics.namespaces ?? []) {
      namespaces.push(applyHidden(ns, hiddenByNs.get(ns.name)));
    }
  } else {
    for (const watched of server.namespaces) {
      const ns = report.metrics.namespaces?.find((n) => n.name === watched.name);
      if (!ns) {
        continue;
      }
      namespaces.push(applyHidden(ns, watched.hidden));
    }
  }
  return { ...report, metrics: { ...report.metrics, namespaces } };
}

function record(key, usage) {
  const h = state.history.get(key) ?? { cpu: [], mem: [], disk: [] };
  push(h.cpu, usage.cpu_percent);
  push(h.mem, usage.memory_percent);
  push(h.disk, usage.disk_percent);
  state.history.set(key, h);
}

function push(series, value) {
  series.push(Number.isFinite(value) ? value : 0);
  if (series.length > HISTORY_MAX) {
    series.shift();
  }
}

function trackRestarts(key, cluster, count, now) {
  const before = state.restarts.get(key);
  let raisedAt = before?.raisedAt ?? 0;
  if (before && count > before.count) {
    raisedAt = now;
  } else if (before && count < before.count) {
    raisedAt = 0;
  }
  state.restarts.set(key, { cluster, count, raisedAt });
}

// ── Health ──────────────────────────────────────

/**
 * Whether a cluster report carries node totals and nodes. Credentials that may not list
 * nodes get only namespaces: the totals and `nodes` keys are then absent, not zero.
 */
export function hasCapacity(metrics) {
  return Array.isArray(metrics.nodes);
}

function usageLevel(usage) {
  if (!usage) {
    return "ok";
  }
  return level(Math.max(usage.cpu_percent, usage.memory_percent, usage.disk_percent));
}

export function nodeLevel(node) {
  if (!node.ready || node.problems.length > 0) {
    return "crit";
  }
  return usageLevel(nodeUsage(node));
}

/** What a node is rated by: its sample, or its disk alone without one. */
function nodeUsage(node) {
  return node.usage ?? (node.disk ? { cpu_percent: 0, memory_percent: 0, disk_percent: fullPercent(node.disk) } : null);
}

export function recentlyRestarted(key) {
  const entry = state.restarts.get(key);
  return Boolean(entry?.raisedAt && Date.now() - entry.raisedAt < RECENT_RESTART_MS);
}

/**
 * How full a pod's fullest volume is, or null when none reports usage. Never
 * the sum: a full WAL volume would disappear behind a large data volume.
 */
export function podDiskPercent(pod) {
  const percents = (pod.volumes ?? []).filter((v) => v.usage).map((v) => fullPercent(v.usage));
  return percents.length > 0 ? Math.max(...percents) : null;
}

/** What a pod is rated by: its sample, with its fullest volume as disk. */
function podUsage(pod) {
  return {
    cpu_percent: pod.usage?.cpu_percent ?? 0,
    memory_percent: pod.usage?.memory_percent ?? 0,
    disk_percent: podDiskPercent(pod) ?? 0,
  };
}

export function podLevel(cluster, namespace, pod) {
  if (FAILED_STATUSES.has(pod.status)) {
    return "crit";
  }
  let result = usageLevel(podUsage(pod));
  if (pod.status === "Pending" || recentlyRestarted(podKey(cluster, namespace, pod.name))) {
    result = worse(result, "warn");
  }
  return result;
}

export function workloadLevel(w) {
  if (w.kind === "CronJob" || w.suspended || w.desired === 0) {
    return "ok";
  }
  return w.ready < w.desired ? "warn" : "ok";
}

export function pvcLevel(pvc) {
  if (pvc.phase === "Lost") {
    return "crit";
  }
  if (pvc.phase === "Pending") {
    return "warn";
  }
  return "ok";
}

export function namespaceLevel(cluster, ns) {
  let result = (ns.pods ?? []).reduce(
    (worst, pod) => worse(worst, podLevel(cluster, ns.name, pod)),
    "ok",
  );
  const res = ns.resources;
  if (res) {
    for (const w of res.workloads ?? []) {
      result = worse(result, workloadLevel(w));
    }
    for (const pvc of res.pvcs ?? []) {
      result = worse(result, pvcLevel(pvc));
    }
  }
  return result;
}

/** A cluster's health: offline, its totals, nodes, and watched pods. */
export function clusterLevel(name) {
  if (errorOf(name)) {
    return "crit";
  }
  const metrics = metricsOf(name);
  if (!metrics) {
    return "idle";
  }
  // Cluster totals are flattened into the metrics object, like a host's.
  let result = hasCapacity(metrics) ? usageLevel(metrics) : "ok";
  for (const node of metrics.nodes ?? []) {
    result = worse(result, nodeLevel(node));
  }
  for (const ns of metrics.namespaces) {
    result = worse(result, namespaceLevel(name, ns));
  }
  return result;
}

export function hostLevel(name) {
  if (errorOf(name)) {
    return "crit";
  }
  const metrics = metricsOf(name);
  return metrics ? usageLevel(metrics) : "idle";
}

/** Pods grouped by owning workload, workloads A-Z, pods A-Z. */
export function workloads(pods) {
  const groups = new Map();
  for (const pod of pods ?? []) {
    const key = `${pod.workload.kind}/${pod.workload.name}`;
    if (!groups.has(key)) {
      groups.set(key, { kind: pod.workload.kind, name: pod.workload.name, pods: [] });
    }
    groups.get(key).pods.push(pod);
  }
  const byName = (a, b) => a.name.localeCompare(b.name, undefined, { numeric: true });
  const list = [...groups.values()].sort(byName);
  for (const group of list) {
    group.pods.sort(byName);
  }
  return list;
}

// ── Notifications ───────────────────────────────

/**
 * Everything that needs a look, worst first: offline sources, unhealthy
 * nodes, failing or restarting pods, anything at a critical threshold,
 * and firing Grafana alerts. Each item carries a stable `id` for
 * acknowledge/restore tracking and says where to go to see it.
 */
export function attention() {
  const items = [];
  for (const server of state.servers) {
    const label = displayName(server.name);
    const error = errorOf(server.name);
    if (error) {
      items.push({
        id: `offline:${server.name}`,
        category: server.type === "k8s" ? "Cluster" : "Host",
        level: "crit",
        icon: "!",
        title: `${label} is offline`,
        detail: error,
        go: server.type === "k8s" ? { page: "cluster", cluster: server.name } : null,
      });
      continue;
    }
    if (server.type === "k8s") {
      items.push(...clusterAttention(server.name));
    } else {
      items.push(...hostAttention(server.name));
    }
  }
  items.push(...alertAttention());
  const rank = { crit: 0, warn: 1 };
  return items.sort((a, b) => rank[a.level] - rank[b.level]);
}

function pruneDismissed() {
  if (state.dismissed.size === 0) {
    return;
  }
  const activeIds = new Set(attention().map((item) => item.id));
  for (const [id, scope] of state.dismissed) {
    if (activeIds.has(id)) {
      continue;
    }
    // Keep acknowledgements across transient offline blips (mirroring history/restarts)
    // and temporary Grafana fetch errors; prune immediately on removal or resolution.
    if (scope?.server && serverConfig(scope.server) && state.reports.get(scope.server)?.status !== "online") {
      continue;
    }
    if (scope?.grafanaAlert && state.grafanaEnabled && (!state.alerts || Boolean(state.alerts.source_error))) {
      continue;
    }
    state.dismissed.delete(id);
  }
}

export function dismissNotification(id, scope = null) {
  if (!id) {
    return;
  }
  const resolved = scope ?? attention().find((item) => item.id === id)?.scope ?? null;
  state.dismissed.set(id, resolved);
}

export function dismissAllNotifications(items = attention()) {
  for (const item of items) {
    state.dismissed.set(item.id, item.scope ?? null);
  }
}

export function restoreNotification(id) {
  state.dismissed.delete(id);
}

export function restoreAllNotifications(items = null) {
  if (Array.isArray(items)) {
    for (const item of items) {
      state.dismissed.delete(item.id);
    }
    return;
  }
  state.dismissed.clear();
}

export function isDismissed(id) {
  return state.dismissed.has(id);
}

/** Split current issues into active (unacknowledged) and acknowledged lists. */
export function splitNotifications(items = attention()) {
  const active = [];
  const dismissed = [];
  for (const item of items) {
    if (state.dismissed.has(item.id)) {
      dismissed.push(item);
    } else {
      active.push(item);
    }
  }
  return { active, dismissed };
}

function clusterAttention(cluster) {
  const metrics = metricsOf(cluster);
  if (!metrics) {
    return [];
  }
  const items = (metrics.nodes ?? []).map((node) => nodeAttention(cluster, node)).filter(Boolean);
  for (const ns of metrics.namespaces) {
    for (const pod of ns.pods ?? []) {
      const item = podAttention(cluster, ns.name, pod);
      if (item) {
        items.push(item);
      }
    }
    items.push(...resourceAttention(cluster, ns));
  }
  return items;
}

function nodeAttention(cluster, node) {
  const label = displayName(cluster);
  const issue = {
    scope: { server: cluster },
    category: "Node",
    level: "crit",
    icon: "!",
    detail: label,
    go: { page: "cluster", cluster, tab: "nodes", open: node.name },
  };
  const id = `${cluster}/${node.name}`;
  if (!node.ready) {
    return { ...issue, id: `node-ready:${id}`, title: `${node.name} is not ready` };
  }
  if (node.problems.length > 0) {
    return {
      ...issue,
      id: `node-problems:${id}:${[...node.problems].sort().join(",")}`,
      title: `${node.name}: ${node.problems.join(", ")}`,
    };
  }
  const usage = nodeUsage(node);
  return usageLevel(usage) === "crit"
    ? { ...issue, id: `node-usage:${id}`, icon: "▲", title: `${node.name} is near capacity`, detail: `${label} · ${hottest(usage)}` }
    : null;
}

function resourceAttention(cluster, ns) {
  const res = ns.resources;
  if (!res) {
    return [];
  }
  const items = [];
  const scope = { server: cluster };
  const where = `${displayName(cluster)} / ${ns.name}`;
  const go = { page: "namespace", cluster, namespace: ns.name, tab: "resources" };
  for (const pvc of res.pvcs ?? []) {
    const lvl = pvcLevel(pvc);
    if (lvl !== "ok") {
      items.push({
        id: `pvc:${cluster}/${ns.name}/${pvc.name}:${pvc.phase}`,
        scope,
        category: "Volume",
        level: lvl,
        icon: "!",
        title: `PVC ${pvc.name} is ${pvc.phase.toLowerCase()}`,
        detail: where,
        go,
      });
    }
  }
  for (const w of res.workloads ?? []) {
    if (workloadLevel(w) !== "ok") {
      items.push({
        id: `workload:${cluster}/${ns.name}/${w.kind}/${w.name}`,
        scope,
        category: "Workload",
        level: "warn",
        icon: "!",
        title: `${w.name}: ${w.ready}/${w.desired} ready`,
        detail: `${where} · ${w.kind}`,
        go,
      });
    }
  }
  return items;
}

function podAttention(cluster, namespace, pod) {
  const where = `${displayName(cluster)} / ${namespace}`;
  const key = podKey(cluster, namespace, pod.name);
  const issue = {
    scope: { server: cluster },
    category: "Pod",
    level: "crit",
    icon: "!",
    detail: where,
    go: { page: "namespace", cluster, namespace, open: pod.name },
  };
  if (FAILED_STATUSES.has(pod.status)) {
    return { ...issue, id: `pod-status:${key}:${pod.status}`, title: `${pod.name}: ${pod.status}` };
  }
  const usage = podUsage(pod);
  if (usageLevel(usage) === "crit") {
    return {
      ...issue,
      id: `pod-usage:${key}`,
      icon: "▲",
      title: `${pod.name} is near its ceiling`,
      detail: `${where} · ${hottest(usage)}`,
    };
  }
  if (recentlyRestarted(key)) {
    const times = pod.restart_count === 1 ? "once" : `${pod.restart_count} times`;
    return {
      ...issue,
      id: `pod-restart:${key}:${pod.restart_count}`,
      level: "warn",
      icon: "↻",
      title: `${pod.name} restarted ${times}`,
      detail: pod.last_event ? `${where} · ${pod.last_event}` : where,
    };
  }
  return null;
}

function hostAttention(name) {
  const metrics = metricsOf(name);
  if (!metrics || usageLevel(metrics) !== "crit") {
    return [];
  }
  return [{
    id: `host-usage:${name}`,
    scope: { server: name },
    category: "Host",
    level: "crit",
    icon: "▲",
    title: `${displayName(name)} is near capacity`,
    detail: hottest(metrics),
    go: null,
  }];
}

function alertAttention() {
  if (!state.grafanaEnabled || !state.alerts) {
    return [];
  }
  if (state.alerts.source_error) {
    return [{
      id: "grafana-error",
      category: "Grafana",
      level: "warn",
      icon: "◌",
      title: "Grafana is unreachable",
      detail: state.alerts.source_error,
      go: null,
    }];
  }
  const seen = new Map();
  return (state.alerts.alerts ?? [])
    .filter((a) => a.state === "active" && (a.severity === "critical" || a.severity === "warning"))
    .map((a) => {
      const base = a.fingerprint
        ? `grafana:${a.fingerprint}:${a.severity}`
        : `grafana:${a.name}:${a.severity}:${a.summary ?? ""}:${a.generator_url ?? ""}`;
      const dup = (seen.get(base) ?? 0) + 1;
      seen.set(base, dup);
      return {
        id: dup === 1 ? base : `${base}#${dup}`,
        scope: { grafanaAlert: true },
        category: "Grafana",
        level: a.severity === "critical" ? "crit" : "warn",
        icon: "◆",
        title: a.name,
        detail: a.summary || "Grafana alert",
        url: a.generator_url ?? null,
        go: null,
      };
    });
}

function hottest(usage) {
  const metrics = [
    ["CPU", usage.cpu_percent],
    ["memory", usage.memory_percent],
    ["disk", usage.disk_percent],
  ];
  const [name, value] = metrics.reduce((a, b) => (b[1] > a[1] ? b : a));
  return `${name} ${Math.round(value)}%`;
}
