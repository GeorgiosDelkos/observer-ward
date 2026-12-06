import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";

import { setConfig, state } from "../../ui/js/model.js";
import {
  bottom,
  filterNotifications,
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
