import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";

import { dismissUpdateVersion, ingestMetrics, ingestUpdate, setConfig, state } from "../../ui/js/model.js";
import {
  bottom,
  clusterPage,
  filterNotifications,
  homePage,
  homeTop,
  namespacePage,
  notificationsPage,
  notificationsTop,
} from "../../ui/js/view.js";

const CRIT_NODE = {
  id: "node-problems:prod/db-2:DiskPressure",
  category: "Node",
  level: "crit",
  icon: "!",
  title: "db-2: DiskPressure",
  detail: "prod-eu",
  go: { page: "cluster", cluster: "prod", tab: "nodes", open: "db-2" },
};

const WARN_POD = {
  id: "pod-restart:prod/storage/gateway-1:4",
  category: "Pod",
  level: "warn",
  icon: "↻",
  title: "gateway-1 restarted 4 times",
  detail: "prod-eu / storage · Warning: BackOff",
  go: { page: "namespace", cluster: "prod", namespace: "storage", open: "gateway-1" },
};

const WARN_GRAFANA = {
  id: "grafana:fp-1:warning",
  category: "Grafana",
  level: "warn",
  icon: "◆",
  title: "Checkout5xxHigh",
  detail: "5xx rate > 1.5%",
  url: "https://grafana.internal/alerting",
  go: null,
};

beforeEach(() => {
  state.reports = new Map();
  state.alerts = null;
  state.history.clear();
  state.restarts.clear();
  state.dismissed.clear();
  ingestUpdate(null);
  dismissUpdateVersion(null);
  setConfig({
    servers: [
      { type: "k8s", name: "prod", context: "prod", kubeconfig: null, namespaces: [{ name: "storage" }] },
    ],
    grafana: null,
  });
});

test("filterNotifications matches full severity words, category, title, and detail", () => {
  const active = [CRIT_NODE, WARN_POD, WARN_GRAFANA];
  const dismissed = [WARN_POD];

  assert.equal(filterNotifications({ notifFilter: "all", filter: "critical" }, active, []).visibleActive.length, 1);
  assert.equal(filterNotifications({ notifFilter: "all", filter: "warning" }, active, []).visibleActive.length, 2);
  assert.equal(filterNotifications({ notifFilter: "all", filter: "grafana" }, active, []).visibleActive.length, 1);
  assert.equal(filterNotifications({ notifFilter: "crit", filter: "" }, active, dismissed).shownDismissed.length, 0);
  assert.equal(filterNotifications({ notifFilter: "warn", filter: "" }, active, dismissed).shownDismissed.length, 1);
});

test("notificationsTop hides bulk acknowledge when filtered view is empty and labels filtered bulk action", () => {
  const emptyWarnTop = notificationsTop({ notifFilter: "warn", filter: "" }, [CRIT_NODE], []);
  assert.equal(emptyWarnTop.includes('data-action="dismiss-all"'), false);

  const filteredTop = notificationsTop({ notifFilter: "crit", filter: "" }, [CRIT_NODE, WARN_POD], []);
  assert.ok(filteredTop.includes("Acknowledge shown notifications"));

  const unfilteredTop = notificationsTop({ notifFilter: "all", filter: "" }, [CRIT_NODE, WARN_POD], []);
  assert.ok(unfilteredTop.includes("Acknowledge all notifications"));
});

test("notificationsPage renders All clear, grouped sections, and external link labels", () => {
  const emptyHtml = notificationsPage({ notifFilter: "all", filter: "" }, [], []);
  assert.ok(emptyHtml.includes("All clear"));

  const html = notificationsPage({ notifFilter: "all", filter: "" }, [CRIT_NODE, WARN_GRAFANA], [WARN_POD]);
  assert.ok(html.includes(">Critical<"));
  assert.ok(html.includes(">Warning<"));
  assert.ok(html.includes(">Acknowledged<"));
  assert.ok(html.includes("(opens in browser)"));
  assert.ok(html.includes('aria-hidden="true"'));
  assert.ok(html.includes(`data-id="${CRIT_NODE.id}"`));
});

test("homeTop bell badge and footer bottom button carry disambiguating slots and labels", () => {
  const many = Array.from({ length: 105 }, (_, i) => ({ ...WARN_POD, id: `p-${i}` }));
  const topHtml = homeTop(many);
  assert.ok(topHtml.includes('data-slot="top"'));
  assert.ok(topHtml.includes(">99+<"));
  assert.ok(topHtml.includes('class="mark" aria-hidden="true"><svg'), "the tray icon as logo");

  const footHtml = bottom([CRIT_NODE], [], "notifications");
  assert.ok(footHtml.includes('data-slot="bottom"'));
  assert.ok(footHtml.includes('aria-current="page"'));
  assert.ok(footHtml.includes('aria-label="Notifications: 1 active issue"'));
});

test("homePage and bottom surface available updates, download/install/restart progress, and errors", () => {
  assert.equal(homePage().includes("update-banner"), false);
  assert.equal(bottom([], [], "home").includes("gear-dot"), false);

  // Empty state (0 servers) still prepends the update banner cleanly.
  setConfig({ servers: [], grafana: null });
  ingestUpdate({
    current_version: "0.1.0",
    state: {
      status: "available",
      version: "0.2.0",
      pub_date: "2026-12-06",
      release_url: "https://github.com/GeorgiosDelkos/observer-ward/releases/tag/v0.2.0",
    },
  });

  const availHome = homePage();
  assert.ok(availHome.includes("Update available"));
  assert.ok(availHome.includes("Nothing to watch yet"));
  assert.ok(availHome.includes("v0.2.0 · 2026-12-06"));
  assert.ok(availHome.includes('data-action="install-update"'));
  assert.ok(availHome.includes('data-action="dismiss-update"'));
  assert.ok(bottom([], [], "home").includes("gear-dot"));
  assert.ok(bottom([], [], "home").includes("Settings (update available)"));

  dismissUpdateVersion("0.2.0");
  assert.equal(homePage().includes("update-banner"), false);
  // Footer gear dot stays visible so the user can still update from Settings.
  assert.ok(bottom([], [], "home").includes("gear-dot"));

  // Unknown total shows indeterminate progress bar and clean initial text.
  ingestUpdate({
    current_version: "0.1.0",
    state: { status: "downloading", version: "0.2.0", downloaded: 0, total: null },
  });
  const startingHtml = homePage();
  assert.ok(startingHtml.includes("Starting download…"));
  assert.ok(startingHtml.includes("indeterminate"));

  ingestUpdate({
    current_version: "0.1.0",
    state: {
      status: "downloading",
      version: "0.2.0",
      downloaded: 5 * 1024 * 1024,
      total: 10 * 1024 * 1024,
    },
  });
  const dlHome = homePage();
  assert.ok(dlHome.includes("Downloading v0.2.0"));
  assert.ok(dlHome.includes("50% · 5.0 MB / 10.0 MB"));

  ingestUpdate({
    current_version: "0.1.0",
    state: { status: "installing", version: "0.2.0" },
  });
  assert.ok(homePage().includes("Installing v0.2.0"));
  assert.ok(homePage().includes("Replacing application bundle"));

  ingestUpdate({
    current_version: "0.1.0",
    state: { status: "restarting", version: "0.2.0" },
  });
  assert.ok(homePage().includes("Restarting…"));
  assert.ok(homePage().includes("Launching Observer Ward v0.2.0"));

  ingestUpdate({
    current_version: "0.1.0",
    state: {
      status: "error",
      message: "Move Observer Ward to /Applications before updating.",
      release_url: "https://github.com/GeorgiosDelkos/observer-ward/releases/tag/v0.2.0",
    },
  });
  const errHome = homePage();
  assert.ok(errHome.includes("Update failed"));
  assert.ok(errHome.includes('data-action="dismiss-update-error"'));
  assert.ok(errHome.includes("Open GitHub Releases"));
  assert.equal(bottom([], [], "home").includes("gear-dot"), false);
});

/** A cluster whose Postgres pods mount `volumes` in namespace `db`. */
function ingestPostgres(volumes, resources) {
  setConfig({
    servers: [{ type: "k8s", name: "prod", context: "prod", kubeconfig: null, namespaces: [{ name: "db" }, { name: "web" }] }],
    grafana: null,
  });
  const base = {
    status: "Running", restart_count: 0, start_time: null, last_event: null, node: "n1", net: null, usage: null,
  };
  ingestMetrics({
    servers: [{
      kind: "k8s",
      name: "prod",
      status: "online",
      metrics: {
        cpu_percent: 0, memory_percent: 0, disk_percent: 0, cpu_millicores: 0, memory_bytes: 0,
        net: null, requested: null, disk: { used_bytes: 0, capacity_bytes: 0 },
        nodes: [{
          name: "n1", roles: [], ready: true, unschedulable: false, problems: [], kubelet_version: null,
          allocatable: null, usage: null, disk: null,
        }],
        namespaces: [
          { name: "db", pods: [{ ...base, name: "pg-1", workload: { kind: "Cluster", name: "pg" }, volumes }], resources },
          { name: "web", pods: [{ ...base, name: "web-1", workload: { kind: "Deployment", name: "web" }, volumes: [] }] },
        ],
      },
    }],
  });
}

const GIB = 1024 ** 3;

test("volume usage shows on the pod row, its detail, the node and the claim", () => {
  const usage = { used_bytes: 72 * GIB, capacity_bytes: 100 * GIB };
  const pvcs = [{ name: "pg-1", phase: "Bound", capacity: "100Gi", usage }, { name: "spare", phase: "Bound", capacity: "1Gi" }];
  ingestPostgres([{ claim: "pg-1", usage }, { claim: "pg-1-wal", usage: null }], { pvcs });
  const page = { page: "namespace", cluster: "prod", namespace: "db", tab: "pods", filter: "" };

  const closed = namespacePage({ ...page, open: null });
  assert.ok(closed.includes('<span class="label">Disk</span><b>72.0G</b>'));
  assert.ok(closed.includes('class="r num warn" title="pg-1: 72.0 / 100 GiB\npg-1-wal: no usage reported">72%</span>'), closed);

  // No CPU/memory sample: the disk still shows.
  const open = namespacePage({ ...page, open: "pg-1" });
  assert.ok(open.includes("No metrics sample for this pod yet."));
  assert.ok(open.includes('<span class="label">DISK</span>'));
  assert.ok(open.includes("<dt>Volumes</dt><dd>pg-1: 72.0 / 100 GiB<br>pg-1-wal: no usage reported</dd>"));

  const resources = namespacePage({ ...page, tab: "resources", open: null });
  assert.ok(resources.includes('title="72.0 / 100 GiB">72%</span>'));
  assert.ok(resources.includes('title="no usage reported">–</span>'));

  const node = clusterPage({ page: "cluster", cluster: "prod", tab: "nodes", open: "n1", filter: "" });
  assert.ok(node.includes("db/pg-1 ·\u00a0disk\u00a072%"));
  assert.ok(node.includes("<dt>Disk</dt><dd>no usage reported</dd>"));
});

test("unknown usage is a dash, never 0%, and pods without volumes get no disk column", () => {
  ingestPostgres([{ claim: "pg-1", usage: null }]);
  const page = { page: "namespace", cluster: "prod", tab: "pods", open: null, filter: "" };

  assert.ok(namespacePage({ ...page, namespace: "db" }).includes('title="pg-1: no usage reported">–</span>'));
  assert.equal(namespacePage({ ...page, namespace: "web" }).includes("Disk"), false);

  const nodes = clusterPage({ page: "cluster", cluster: "prod", tab: "nodes", open: null, filter: "" });
  assert.equal(nodes.includes('class="micro"><i class="ok" style="width:0%"'), false);
  assert.equal(homePage().includes("disk 0%"), false);
});

/** The cluster of `ingestPostgres` with other pods in `web` and other totals. */
function ingestWeb(pods, totals = {}) {
  ingestPostgres([]);
  const { metrics } = state.reports.get("prod");
  // Forget the pods listed so far: a failed list would show them again.
  state.reports = new Map();
  ingestMetrics({
    servers: [{ kind: "k8s", name: "prod", status: "online", metrics: { ...metrics, ...totals, namespaces: [{ name: "web", pods }] } }],
  });
}

const webPod = (name, usage, volumes = []) => ({
  name, usage, volumes, status: "Running", restart_count: 0, start_time: null, last_event: null, node: "n1", net: null,
  workload: { kind: "Deployment", name: "web" },
});

test("a namespace whose pods or samples are missing shows dashes, not zeroes", () => {
  const row = () => homePage().match(/data-namespace="web">[\s\S]*?<\/button>/)[0];
  const cells = () => [...row().matchAll(/class="r num">([^<]*)</g)].map((m) => m[1]);

  ingestWeb(null);
  assert.deepEqual(cells(), ["–", "–", "–"]);
  ingestWeb([webPod("web-1", null)]);
  assert.deepEqual(cells(), ["1", "–", "–"]);
  ingestWeb([]);
  assert.deepEqual(cells(), ["0", "0m", "0"]);
  ingestWeb([webPod("web-1", { cpu_percent: 1, memory_percent: 1, cpu_millicores: 250, memory_bytes: GIB }), webPod("web-2", null)]);
  assert.deepEqual(cells(), ["2", "250m", "1.0G"]);
});

test("a claim two pods share counts once, with the usage either reports", () => {
  const usage = { used_bytes: 3 * GIB, capacity_bytes: 10 * GIB };
  ingestWeb([
    webPod("web-1", null, [{ claim: "shared", usage }]),
    webPod("web-2", null, [{ claim: "shared", usage }]),
    webPod("web-3", null, [{ claim: "shared", usage: null }]),
  ]);
  const page = namespacePage({ page: "namespace", cluster: "prod", namespace: "web", tab: "pods", open: null, filter: "" });
  assert.ok(page.includes('<span class="label">Disk</span><b>3.0G</b>'));
});

test("cluster totals are shown against what the nodes allocate, on every page", () => {
  const totals = { cpu_millicores: 1500, memory_bytes: 2 * GIB };
  const pages = () => [homePage(), clusterPage({ page: "cluster", cluster: "prod", tab: "nodes", open: null, filter: "" })];

  ingestWeb([], { ...totals, allocatable: { cpu_millicores: 8000, memory_bytes: 16 * GIB } });
  for (const html of pages()) {
    assert.ok(html.includes("1.5 / 8 cores"));
    assert.ok(html.includes("2.0 / 16.0 GiB"));
  }

  ingestWeb([], { ...totals, allocatable: { cpu_millicores: 0, memory_bytes: 0 } });
  for (const html of pages()) {
    assert.ok(html.includes(">1.5c<"));
    assert.ok(html.includes(">2.0G<"));
  }
});
