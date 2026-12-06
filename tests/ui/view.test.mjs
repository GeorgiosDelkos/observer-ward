import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";

import { dismissUpdateVersion, ingestUpdate, setConfig, state } from "../../ui/js/model.js";
import {
  bottom,
  filterNotifications,
  homePage,
  homeTop,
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
