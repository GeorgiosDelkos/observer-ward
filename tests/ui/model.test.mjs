import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";

import {
  addsNamespaces,
  attention,
  clusterLevel,
  dismissAllNotifications,
  dismissNotification,
  dismissUpdateError,
  dismissUpdateVersion,
  displayName,
  hasAvailableUpdate,
  hasResources,
  ingestAlerts,
  ingestMetrics,
  ingestUpdate,
  isAutoDiscover,
  isDismissed,
  metricsOf,
  namespaceLevel,
  podDiskPercent,
  recentlyRestarted,
  resourceCount,
  restoreAllNotifications,
  restoreNotification,
  setConfig,
  showsResources,
  showUpdateBanner,
  splitNotifications,
  state,
  updateMessage,
  updateProgress,
  updateProgressPercent,
  workloads,
} from "../../ui/js/model.js";

function pod(name, extra = {}) {
  return {
    name,
    workload: { kind: "Deployment", name: name.split("-")[0] },
    status: "Running",
    restart_count: 0,
    start_time: null,
    last_event: null,
    node: "n1",
    usage: { cpu_percent: 10, memory_percent: 10, disk_percent: 0, cpu_millicores: 100, memory_bytes: 1 },
    net: null,
    volumes: [],
    ...extra,
  };
}

function node(name, extra = {}) {
  return {
    name,
    roles: [],
    ready: true,
    unschedulable: false,
    problems: [],
    kubelet_version: null,
    allocatable: { cpu_millicores: 4000, memory_bytes: 8 },
    usage: { cpu_percent: 10, memory_percent: 10, disk_percent: 10, cpu_millicores: 400, memory_bytes: 1 },
    disk: null,
    ...extra,
  };
}

function cluster({ totals = 10, nodes = [node("n1")], namespaces }) {
  return {
    kind: "k8s",
    name: "prod",
    status: "online",
    metrics: {
      cpu_percent: totals,
      memory_percent: totals,
      disk_percent: totals,
      cpu_millicores: 0,
      memory_bytes: 0,
      net: null,
      disk: { used_bytes: 0, capacity_bytes: 0 },
      requested: null,
      nodes,
      namespaces,
    },
  };
}

const host = { kind: "ssh", name: "bastion", status: "online", metrics: { cpu_percent: 5, memory_percent: 5, disk_percent: 5, net: null } };

beforeEach(() => {
  state.reports = new Map();
  state.alerts = null;
  state.history.clear();
  state.restarts.clear();
  state.dismissed.clear();
  setConfig({
    servers: [
      {
        type: "k8s",
        name: "prod",
        context: "prod",
        kubeconfig: null,
        namespaces: [{ name: "default", hidden: [{ kind: "Deployment", name: "secret" }] }, { name: "s3" }],
      },
      { type: "ssh", name: "bastion", host: "h", port: 22, user: "u", key_path: "/k" },
    ],
    grafana: null,
  });
});

test("an SSH host survives a second update", () => {
  ingestMetrics({ servers: [host] });
  ingestMetrics({ servers: [host] });

  assert.equal(metricsOf("bastion").cpu_percent, 5);
});

test("a namespace that failed to list keeps its last pods, marked stale", () => {
  const listed = [{ name: "default", pods: [pod("api-1")] }, { name: "s3", pods: [pod("minio-0")] }];
  ingestMetrics({ servers: [cluster({ namespaces: listed })] });

  const failed = [{ name: "default", pods: null }, { name: "s3", pods: [] }];
  ingestMetrics({ servers: [cluster({ namespaces: failed })] });

  const [ns, s3] = metricsOf("prod").namespaces;
  assert.equal(ns.stale, true);
  assert.deepEqual(ns.pods.map((p) => p.name), ["api-1"]);
  assert.deepEqual(s3.pods, [], "a listed empty namespace is authoritative");
});

test("unwatched namespaces and hidden workloads are dropped", () => {
  const namespaces = [
    { name: "default", pods: [pod("api-1"), pod("secret-1")] },
    { name: "kube-system", pods: [pod("dns-1")] },
  ];
  ingestMetrics({ servers: [cluster({ namespaces })] });

  const shown = metricsOf("prod").namespaces;
  assert.deepEqual(shown.map((n) => n.name), ["default"]);
  assert.deepEqual(shown[0].pods.map((p) => p.name), ["api-1"]);
});

test("only a rising restart count flags a pod", () => {
  const at = (count) => [{ name: "s3", pods: [pod("gw-1", { restart_count: count })] }];
  ingestMetrics({ servers: [cluster({ namespaces: at(5) })] });
  assert.equal(recentlyRestarted("prod/s3/gw-1"), false, "lifetime restarts are history");

  ingestMetrics({ servers: [cluster({ namespaces: at(6) })] });
  assert.equal(recentlyRestarted("prod/s3/gw-1"), true);

  const titles = attention().map((i) => i.title);
  assert.ok(titles.includes("gw-1 restarted 6 times"), titles.join(" | "));
});

test("cluster health reads the flattened totals, nodes and pods", () => {
  ingestMetrics({ servers: [cluster({ totals: 90, namespaces: [] })] });
  assert.equal(clusterLevel("prod"), "crit", "totals at 90%");

  ingestMetrics({ servers: [cluster({ nodes: [node("n1", { problems: ["DiskPressure"] })], namespaces: [] })] });
  assert.equal(clusterLevel("prod"), "crit", "a pressured node");

  ingestMetrics({ servers: [cluster({ namespaces: [{ name: "s3", pods: [pod("gw-1", { status: "Pending" })] }] })] });
  assert.equal(clusterLevel("prod"), "warn", "a pending pod");
});

test("a cluster without node access is judged by its pods and records no history", () => {
  // Credentials that may not list nodes: the backend sends namespaces only.
  const report = { kind: "k8s", name: "prod", status: "online", metrics: { namespaces: [{ name: "s3", pods: [pod("gw-1")] }] } };
  ingestMetrics({ servers: [report] });

  assert.equal(clusterLevel("prod"), "ok", "missing totals are not NaN or zero-crit");
  assert.equal(state.history.has("prod"), false);
  assert.deepEqual(attention(), []);

  const hot = { ...report, metrics: { namespaces: [{ name: "s3", pods: [pod("gw-1", { status: "CrashLoopBackOff" })] }] } };
  ingestMetrics({ servers: [hot] });
  assert.equal(clusterLevel("prod"), "crit", "pods still count");
});

test("attention lists critical items before warnings, each with a destination", () => {
  const namespaces = [{ name: "s3", pods: [pod("gw-1", { status: "Pending" }), pod("db-0", { status: "CrashLoopBackOff" })] }];
  const nodes = [node("n1", { ready: false })];
  ingestMetrics({ servers: [cluster({ nodes, namespaces }), { kind: "ssh", name: "bastion", status: "offline", error: "refused" }] });

  const items = attention();
  assert.deepEqual(items.map((i) => i.level), ["crit", "crit", "crit"]);
  assert.deepEqual(items.map((i) => i.title), ["n1 is not ready", "db-0: CrashLoopBackOff", "bastion is offline"]);
  assert.deepEqual(items[0].go, { page: "cluster", cluster: "prod", tab: "nodes", open: "n1" });
  assert.deepEqual(items[1].go, { page: "namespace", cluster: "prod", namespace: "s3", open: "db-0" });
});

test("pods group by workload, both sorted naturally", () => {
  const groups = workloads([pod("web-10"), pod("api-2"), pod("web-9"), pod("api-10")]);

  assert.deepEqual(groups.map((g) => g.name), ["api", "web"]);
  assert.deepEqual(groups[1].pods.map((p) => p.name), ["web-9", "web-10"]);
});

test("an offline poll keeps history and restart flags; removal drops them", () => {
  const at = (count) => [{ name: "s3", pods: [pod("gw-1", { restart_count: count })] }];
  ingestMetrics({ servers: [cluster({ namespaces: at(1) })] });
  ingestMetrics({ servers: [cluster({ namespaces: at(2) })] });
  assert.equal(recentlyRestarted("prod/s3/gw-1"), true);

  ingestMetrics({ servers: [{ kind: "k8s", name: "prod", status: "offline", error: "timeout" }] });
  assert.equal(recentlyRestarted("prod/s3/gw-1"), true, "a blip does not clear it");
  assert.equal(state.history.get("prod").cpu.length, 2, "history kept while offline");

  setConfig({ servers: [], grafana: null });
  ingestMetrics({ servers: [] });
  assert.equal(state.history.size, 0);
  assert.equal(state.restarts.size, 0);
  assert.equal(metricsOf("prod"), null, "a removed cluster's report is dropped at once");
});

test("history is kept for clusters only", () => {
  ingestMetrics({ servers: [cluster({ namespaces: [{ name: "s3", pods: [pod("gw-1")] }] }), host] });

  assert.deepEqual([...state.history.keys()], ["prod"]);
});

test("a namespace that never listed is not called stale", () => {
  const offline = { kind: "k8s", name: "prod", status: "offline", error: "x" };
  ingestMetrics({ servers: [offline] });
  ingestMetrics({ servers: [cluster({ namespaces: [{ name: "s3", pods: null }] })] });

  const [s3] = metricsOf("prod").namespaces;
  assert.equal(s3.pods, null);
  assert.equal(s3.stale, undefined);

  ingestMetrics({ servers: [cluster({ namespaces: [{ name: "s3", pods: [pod("gw-1")] }] })] });
  ingestMetrics({ servers: [cluster({ namespaces: [{ name: "s3", pods: null }] })] });
  assert.equal(metricsOf("prod").namespaces[0].stale, true);
});

test("auto-discover keeps all discovered namespaces while still filtering hidden workloads", () => {
  const report = cluster({
    namespaces: [
      {
        name: "default",
        pods: [pod("api-1"), pod("secret-1")],
        resources: {
          workloads: [
            { kind: "Deployment", name: "api", ready: 1, desired: 1 },
            { kind: "Deployment", name: "secret", ready: 0, desired: 2 },
          ],
          services: [{ name: "api", kind: "ClusterIP", ports: ["80/TCP"] }],
          pvcs: [],
          configmaps: 3,
        },
      },
      { name: "team-a", pods: [pod("worker-1")] },
    ],
  });
  report.metrics.auto_discover = true;
  ingestMetrics({ servers: [report] });

  assert.equal(isAutoDiscover("prod"), true);
  const shown = metricsOf("prod").namespaces;
  assert.deepEqual(shown.map((n) => n.name), ["default", "team-a"]);
  assert.deepEqual(shown[0].pods.map((p) => p.name), ["api-1"]);
  assert.deepEqual(shown[0].resources.workloads.map((w) => w.name), ["api"]);
  assert.equal(hasResources(shown[0]), true);
  assert.equal(resourceCount(shown[0]), 5);
  assert.equal(hasResources(shown[1]), false);
  assert.equal(clusterLevel("prod"), "ok", "hidden degraded workload does not raise cluster health");
});

test("degraded workloads and pending or lost PVCs raise namespace health and attention", () => {
  const report = cluster({
    namespaces: [
      {
        name: "default",
        pods: [pod("api-1")],
        resources: {
          workloads: [
            { kind: "Deployment", name: "api", ready: 1, desired: 3 },
            { kind: "CronJob", name: "nightly", ready: 0, desired: 0, suspended: false },
          ],
          services: [],
          pvcs: [
            { name: "data-0", phase: "Lost", capacity: "20Gi" },
            { name: "cache-0", phase: "Pending", capacity: "5Gi" },
          ],
        },
      },
    ],
  });
  report.metrics.auto_discover = true;
  ingestMetrics({ servers: [report] });

  const [ns] = metricsOf("prod").namespaces;
  assert.equal(namespaceLevel("prod", ns), "crit");
  const items = attention();
  assert.deepEqual(items.map((i) => i.level), ["crit", "warn", "warn"]);
  assert.deepEqual(items.map((i) => i.title), [
    "PVC data-0 is lost",
    "PVC cache-0 is pending",
    "api: 1/3 ready",
  ]);
  assert.deepEqual(items[0].go, { page: "namespace", cluster: "prod", namespace: "default", tab: "resources" });
});

test("zero configmaps do not show an empty resources tab, and explicit auto_discover: false opts out", () => {
  assert.equal(hasResources({ name: "empty", pods: [], resources: { workloads: [], services: [], pvcs: [], configmaps: 0 } }), false);

  setConfig({
    servers: [
      {
        type: "k8s",
        name: "prod",
        context: "prod",
        kubeconfig: null,
        auto_discover: false,
        namespaces: [{ name: "default" }],
      },
    ],
    grafana: null,
  });
  const report = cluster({
    namespaces: [
      { name: "default", pods: [pod("api-1")] },
      { name: "extra", pods: [pod("x-1")] },
    ],
  });
  report.metrics.auto_discover = true;
  ingestMetrics({ servers: [report] });
  assert.equal(isAutoDiscover("prod"), false);
  assert.deepEqual(metricsOf("prod").namespaces.map((n) => n.name), ["default"]);
});

test("config display_name and custom thresholds flow into health and attention", () => {
  setConfig({
    warn_threshold: 70,
    crit_threshold: 90,
    servers: [
      { type: "ssh", name: "bastion", display_name: "Prod Bastion", host: "h", port: 22, user: "u" },
      { type: "k8s", name: "prod", display_name: "Production", context: "prod", kubeconfig: null, namespaces: [{ name: "default" }] },
    ],
    grafana: null,
  });
  assert.equal(displayName("bastion"), "Prod Bastion");
  assert.equal(displayName("unknown"), "unknown");

  // 85% is below custom crit_threshold (90%) -> warn, not crit.
  ingestMetrics({
    servers: [
      { kind: "ssh", name: "bastion", status: "offline", error: "timeout" },
      cluster({ totals: 85, namespaces: [] }),
    ],
  });
  assert.equal(clusterLevel("prod"), "warn");
  assert.equal(attention()[0].title, "Prod Bastion is offline");
});

test("notifications can be acknowledged, restored, and pruned when resolved", () => {
  const namespaces = [{ name: "s3", pods: [pod("db-0", { status: "CrashLoopBackOff" })] }];
  const nodes = [node("n1", { problems: ["DiskPressure"] })];
  ingestMetrics({ servers: [cluster({ nodes, namespaces })] });

  const items = attention();
  assert.equal(items.length, 2);
  assert.ok(items.every((i) => typeof i.id === "string" && i.id.length > 0));
  assert.deepEqual(items.map((i) => i.category), ["Node", "Pod"]);

  dismissNotification(items[0].id);
  assert.equal(isDismissed(items[0].id), true);
  let split = splitNotifications(attention());
  assert.equal(split.active.length, 1);
  assert.equal(split.dismissed.length, 1);
  assert.equal(split.dismissed[0].title, "n1: DiskPressure");

  // Resolving the node pressure prunes its dismissed id; a later recurrence resurfaces as active.
  ingestMetrics({ servers: [cluster({ nodes: [node("n1")], namespaces })] });
  assert.equal(isDismissed(items[0].id), false);
  ingestMetrics({ servers: [cluster({ nodes, namespaces })] });
  split = splitNotifications(attention());
  assert.equal(split.active.length, 2);
  assert.equal(split.dismissed.length, 0);

  // Bulk dismiss and restore.
  dismissAllNotifications();
  split = splitNotifications(attention());
  assert.equal(split.active.length, 0);
  assert.equal(split.dismissed.length, 2);

  restoreNotification(items[1].id);
  split = splitNotifications(attention());
  assert.equal(split.active.length, 1);
  assert.equal(split.dismissed.length, 1);

  restoreAllNotifications();
  split = splitNotifications(attention());
  assert.equal(split.active.length, 2);
  assert.equal(split.dismissed.length, 0);
});

test("an acknowledged pod restart resurfaces if the pod restarts again", () => {
  const at = (count) => [{ name: "s3", pods: [pod("gw-1", { restart_count: count })] }];
  ingestMetrics({ servers: [cluster({ namespaces: at(1) })] });
  ingestMetrics({ servers: [cluster({ namespaces: at(2) })] });

  const [first] = attention();
  dismissNotification(first.id);
  assert.equal(splitNotifications().active.length, 0);

  ingestMetrics({ servers: [cluster({ namespaces: at(3) })] });
  const split = splitNotifications();
  assert.equal(split.active.length, 1);
  assert.equal(split.active[0].title, "gw-1 restarted 3 times");
  assert.equal(split.dismissed.length, 0);
});

test("Grafana alerts have stable ids and prune when cleared", () => {
  setConfig({
    servers: [],
    grafana: { enabled: true, url: "https://grafana.internal" },
  });
  ingestAlerts({
    alerts: [
      { fingerprint: "fp-1", name: "HighErrorRate", severity: "critical", state: "active", summary: "5xx > 2%" },
      { fingerprint: "fp-2", name: "SlowQuery", severity: "warning", state: "active", summary: "p99 > 1s" },
    ],
  });
  const items = attention();
  assert.deepEqual(items.map((i) => i.id), ["grafana:fp-1:critical", "grafana:fp-2:warning"]);

  dismissNotification("grafana:fp-1:critical");
  assert.equal(splitNotifications().active.length, 1);

  ingestAlerts({ alerts: [] });
  assert.equal(isDismissed("grafana:fp-1:critical"), false);
});

test("transient offline blips and Grafana errors preserve acknowledgements; removal prunes them", () => {
  setConfig({
    servers: [
      {
        type: "k8s",
        name: "prod",
        context: "prod",
        kubeconfig: null,
        namespaces: [{ name: "s3" }],
      },
    ],
    grafana: { enabled: true, url: "https://grafana.internal" },
  });
  const nodes = [node("n1", { problems: ["MemoryPressure", "DiskPressure"] })];
  ingestMetrics({ servers: [cluster({ nodes, namespaces: [{ name: "s3", pods: [pod("api-1")] }] })] });
  ingestAlerts({
    alerts: [
      { fingerprint: "fp-1", name: "High5xx", severity: "critical", state: "active", summary: "err" },
    ],
  });

  const [nodeItem, alertItem] = attention();
  dismissNotification(nodeItem.id);
  dismissNotification(alertItem.id);
  assert.equal(splitNotifications().active.length, 0);

  // Brief cluster offline blip + Grafana fetch error must not forget prior acknowledgements.
  ingestMetrics({ servers: [{ kind: "k8s", name: "prod", status: "offline", error: "timeout" }] });
  ingestAlerts({ source_error: "502 bad gateway", alerts: [] });
  assert.equal(isDismissed(nodeItem.id), true);
  assert.equal(isDismissed(alertItem.id), true);

  // Cluster returns online with conditions in a different order; ID stays stable and acknowledged.
  const reorderedNodes = [node("n1", { problems: ["DiskPressure", "MemoryPressure"] })];
  ingestMetrics({ servers: [cluster({ nodes: reorderedNodes, namespaces: [{ name: "s3", pods: [pod("api-1")] }] })] });
  ingestAlerts({
    alerts: [
      { fingerprint: "fp-1", name: "High5xx", severity: "critical", state: "active", summary: "err" },
    ],
  });
  assert.equal(splitNotifications().active.length, 0);
  assert.equal(splitNotifications().dismissed.length, 2);

  // Removing the cluster and disabling Grafana prunes acknowledgements immediately.
  setConfig({ servers: [], grafana: null });
  assert.equal(state.dismissed.size, 0);
});

test("critical pod usage takes precedence over recent restart warning, and subset dismiss/restore works", () => {
  const mk = (count, cpu) => [{
    name: "s3",
    pods: [
      pod("hot-1", {
        restart_count: count,
        usage: { cpu_percent: cpu, memory_percent: 10, disk_percent: 0, cpu_millicores: 900, memory_bytes: 1 },
      }),
      pod("restart-1", { restart_count: count }),
    ],
  }];
  ingestMetrics({ servers: [cluster({ namespaces: mk(1, 95) })] });
  ingestMetrics({ servers: [cluster({ namespaces: mk(2, 95) })] });

  const items = attention();
  assert.equal(items.length, 2);
  assert.equal(items[0].level, "crit");
  assert.equal(items[0].title, "hot-1 is near its ceiling");
  assert.equal(items[1].level, "warn");
  assert.equal(items[1].title, "restart-1 restarted 2 times");

  // Dismiss only warnings (subset).
  dismissAllNotifications(items.filter((i) => i.level === "warn"));
  let split = splitNotifications();
  assert.deepEqual(split.active.map((i) => i.level), ["crit"]);
  assert.deepEqual(split.dismissed.map((i) => i.level), ["warn"]);

  // Restore subset.
  restoreAllNotifications(split.dismissed);
  split = splitNotifications();
  assert.equal(split.active.length, 2);
  assert.equal(split.dismissed.length, 0);
});

test("fingerprint-less duplicate Grafana alerts receive distinct ids", () => {
  setConfig({
    servers: [],
    grafana: { enabled: true, url: "https://grafana.internal" },
  });
  ingestAlerts({
    alerts: [
      { name: "DiskFull", severity: "warning", state: "active", summary: "node-a" },
      { name: "DiskFull", severity: "warning", state: "active", summary: "node-b" },
      { name: "DiskFull", severity: "warning", state: "active", summary: "node-b" },
    ],
  });
  const ids = attention().map((i) => i.id);
  assert.equal(new Set(ids).size, 3);
});

test("update banner visibility respects dismissed version, error dismissal, and progress clamping", () => {
  ingestUpdate(null);
  dismissUpdateVersion(null);
  assert.equal(hasAvailableUpdate(), false);
  assert.equal(showUpdateBanner(), false);

  ingestUpdate({
    current_version: "0.1.0",
    state: { status: "checking" },
  });
  assert.equal(hasAvailableUpdate(), false);
  assert.equal(showUpdateBanner(), false);

  ingestUpdate({
    current_version: "0.1.0",
    state: { status: "up_to_date" },
  });
  assert.equal(hasAvailableUpdate(), false);
  assert.equal(showUpdateBanner(), false);

  ingestUpdate({
    current_version: "0.1.0",
    state: {
      status: "available",
      version: "0.2.0",
      pub_date: "2026-12-06",
      release_url: "https://github.com/GeorgiosDelkos/observer-ward/releases/tag/v0.2.0",
    },
  });
  assert.equal(hasAvailableUpdate(), true);
  assert.equal(showUpdateBanner(), true);

  dismissUpdateVersion("0.2.0");
  assert.equal(hasAvailableUpdate(), true);
  assert.equal(showUpdateBanner(), false);

  // A newer version re-shows the banner.
  ingestUpdate({
    current_version: "0.1.0",
    state: {
      status: "available",
      version: "0.3.0",
      release_url: "https://github.com/GeorgiosDelkos/observer-ward/releases/tag/v0.3.0",
    },
  });
  assert.equal(showUpdateBanner(), true);

  // Downloading/installing/restarting always show even if that version was dismissed.
  dismissUpdateVersion("0.3.0");
  ingestUpdate({
    current_version: "0.1.0",
    state: { status: "downloading", version: "0.3.0", downloaded: 500, total: 1000 },
  });
  assert.equal(showUpdateBanner(), true);
  assert.equal(updateProgressPercent(500, 1000), 50);
  assert.equal(updateProgressPercent(1500, 1000), 100);
  assert.equal(updateProgressPercent(500, 0), null);
  assert.equal(updateProgressPercent(500, -1), null);
  assert.equal(updateProgressPercent(500, null), null);

  ingestUpdate({
    current_version: "0.1.0",
    state: { status: "restarting", version: "0.3.0" },
  });
  assert.equal(hasAvailableUpdate(), true);
  assert.equal(showUpdateBanner(), true);

  // Error banner is shown until dismissed, and clears on a non-error transition.
  ingestUpdate({
    current_version: "0.1.0",
    state: {
      status: "error",
      message: "Move Observer Ward to /Applications before updating.",
      release_url: "https://github.com/GeorgiosDelkos/observer-ward/releases/tag/v0.3.0",
    },
  });
  assert.equal(hasAvailableUpdate(), false);
  assert.equal(showUpdateBanner(), true);
  dismissUpdateError();
  assert.equal(showUpdateBanner(), false);
});

test("a pod is rated by its fullest volume, with or without a metrics sample", () => {
  const volumes = [
    { claim: "data-db-1", usage: { used_bytes: 100, capacity_bytes: 1000 } },
    { claim: "wal-db-1", usage: { used_bytes: 95, capacity_bytes: 100 } },
    { claim: "unread", usage: null },
  ];
  assert.equal(podDiskPercent(pod("db-1", { volumes })), 95);
  assert.equal(podDiskPercent(pod("db-1", { volumes: [volumes[2]] })), null);
  assert.equal(podDiskPercent(pod("web-1")), null);

  const namespaces = [{ name: "s3", pods: [pod("db-1", { volumes }), pod("db-2", { volumes, usage: null })] }];
  ingestMetrics({ servers: [cluster({ namespaces })] });

  assert.equal(clusterLevel("prod"), "crit");
  const items = attention();
  assert.deepEqual(items.map((i) => i.title), ["db-1 is near its ceiling", "db-2 is near its ceiling"]);
  assert.ok(items.every((i) => i.detail.endsWith("disk 95%")), items[0].detail);
});

test("a full node disk counts without a metrics sample", () => {
  const disk = { used_bytes: 95, capacity_bytes: 100 };
  ingestMetrics({ servers: [cluster({ nodes: [node("n1", { usage: null, disk })], namespaces: [] })] });

  assert.equal(clusterLevel("prod"), "crit");
  assert.ok(attention()[0].detail.endsWith("disk 95%"));
});

test("a namespace opens on its resources only when asked to or when its pods cannot be listed", () => {
  const resources = { services: [{ name: "web", kind: "ClusterIP" }] };
  assert.equal(showsResources({ pods: [], resources }, null), false);
  assert.equal(showsResources({ pods: [], resources }, "resources"), true);
  assert.equal(showsResources({ pods: null, resources }, null), true);
  assert.equal(showsResources({ pods: null, resources }, "pods"), false);
  assert.equal(showsResources({ pods: null }, "resources"), false);
  assert.equal(showsResources(null, "resources"), false);
});

test("namespaces are added by hand unless the cluster finds them", () => {
  assert.equal(addsNamespaces("prod"), true);
  const report = (extra) => {
    const online = cluster({ namespaces: [{ name: "a", pods: [] }] });
    Object.assign(online.metrics, { auto_discover: true }, extra);
    ingestMetrics({ servers: [online] });
  };
  setConfig({ servers: [{ type: "k8s", name: "prod", context: "prod", auto_discover: true, namespaces: [] }] });
  report({});
  assert.equal(addsNamespaces("prod"), false);
  report({ namespace_list_forbidden: true });
  assert.equal(addsNamespaces("prod"), true);
  report({ namespaces: [] });
  assert.equal(addsNamespaces("prod"), true);
});

test("an update says what it is doing and how far it is", () => {
  const downloading = { status: "downloading", version: "1.2.0", downloaded: 5 * 1024 * 1024, total: 10 * 1024 * 1024 };
  assert.deepEqual(updateProgress(downloading), { percent: 50, indeterminate: false });
  assert.equal(updateMessage(downloading), "Downloading v1.2.0… 50% · 5.0 MB / 10.0 MB");

  const unknown = { ...downloading, downloaded: 0, total: null };
  assert.equal(updateProgress(unknown).indeterminate, true);
  assert.equal(updateMessage(unknown), "Downloading v1.2.0…");

  assert.equal(updateProgress({ status: "restarting" }).percent, 100);
  assert.equal(updateProgress({ status: "available" }), null);
  assert.equal(updateProgress(null), null);
  assert.equal(updateMessage({ status: "error" }), "Update check failed.");
  assert.equal(updateMessage({ status: "idle" }), "");
});
