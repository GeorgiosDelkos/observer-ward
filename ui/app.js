// Entry point: navigation, the click/keyboard dispatch, menus and sheets,
// window sizing, and the Tauri events that feed the model.

import { escapeHtml, percentText } from "./js/format.js";
import { mountAdd, mountEdit, mountSettings } from "./js/forms.js";
import {
  attention,
  dismissAllNotifications,
  dismissNotification,
  dismissUpdateError,
  dismissUpdateVersion,
  displayName,
  errorOf,
  hasCapacity,
  hasResources,
  hiddenOf,
  ingestAlerts,
  ingestMetrics,
  ingestUpdate,
  isAutoDiscover,
  metricsOf,
  restoreAllNotifications,
  restoreNotification,
  serverConfig,
  setConfig,
  splitNotifications,
  state,
} from "./js/model.js";
import {
  bottom,
  clusterPage,
  clusterTop,
  filterNotifications,
  homePage,
  homeTop,
  namespacePage,
  namespaceTop,
  notificationsPage,
  notificationsTop,
  subTop,
  updateLive,
} from "./js/view.js";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const WIN_WIDTH = 400;
const MIN_HEIGHT = 160;
const MAX_HEIGHT = 720;
/** Room around a sheet taller than the page it covers. */
const SHEET_MARGIN = 24;
const DISMISSED_UPDATE_KEY = "observer-ward.dismissed-update";

const els = {
  win: document.getElementById("win"),
  top: document.getElementById("top"),
  filterBar: document.getElementById("filter-bar"),
  filterInput: document.getElementById("filter-input"),
  filterClear: document.getElementById("filter-clear"),
  page: document.getElementById("page"),
  content: document.getElementById("content"),
  bottom: document.getElementById("bottom"),
  menu: document.getElementById("menu"),
  overlay: document.getElementById("overlay"),
  sheet: document.getElementById("sheet"),
};

/**
 * Where the popover is. `open` is the expanded node or pod row; `backStack`
 * stores route snapshots for detours (add, edit, settings, notifications, and
 * jumping from a notification item) so Back returns cleanly without loops.
 */
const nav = {
  page: "home",
  cluster: null,
  namespace: null,
  edit: null,
  tab: "nodes",
  open: null,
  notifFilter: "all",
  filter: "",
  filterOpen: false,
};

const backStack = [];

const DEPTH = { home: 0, notifications: 1, cluster: 1, settings: 1, add: 2, edit: 2, namespace: 2 };
const FORM_PAGES = new Set(["add", "edit", "settings"]);
const FILTER_PAGES = new Set(["cluster", "namespace", "notifications"]);

/** Whether the tray popover is currently visible; the window starts hidden. */
let popoverVisible = false;
/** True when backend events arrived while hidden and need a render on show. */
let renderDirty = false;
/** 1Hz live-timestamp interval, active only while the popover is visible. */
let liveTimer = null;
/** Last fitted window height sent over IPC to avoid redundant resizes. */
let lastFittedHeight = null;
/** Live handle for syncing update progress into the open Settings form. */
let settingsHandle = null;
/** Prevents duplicate concurrent `install_update` clicks from the Overview banner. */
let installingUpdate = false;

function setPopoverVisible(visible) {
  popoverVisible = visible;
  els.win.classList.toggle("window-hidden", !visible);
  if (visible) {
    if (renderDirty) {
      renderDirty = false;
      if (nav.page === "settings") {
        settingsHandle?.syncUpdate(state.update, { skipResize: true });
      }
      render();
    } else {
      updateLive();
    }
    if (liveTimer === null) {
      liveTimer = setInterval(updateLive, 1000);
    }
  } else if (liveTimer !== null) {
    clearInterval(liveTimer);
    liveTimer = null;
  }
}

// ── Rendering ───────────────────────────────────

/**
 * Re-render the data page and the chrome. Forms keep their DOM, and so
 * does a page with a rename in progress: the rename re-renders when it
 * ends. Focus and scroll survive a refresh; navigation focuses the new
 * page's first control.
 */
function render({ direction = null } = {}) {
  renderDirty = false;
  validateNav();
  const issues = attention();
  const { active, dismissed } = splitNotifications(issues);
  if (active.length === 0) {
    nav.notifFilter = "all";
  }
  if (nav.page === "notifications" && issues.length === 0 && (nav.filterOpen || nav.filter)) {
    nav.filter = "";
    nav.filterOpen = false;
  }
  syncFilterBar(issues.length > 0);
  const focus = direction ? null : focusKey(document.activeElement);
  const editing = Boolean(els.win.querySelector("input.rename"));
  if (!FORM_PAGES.has(nav.page) && !editing) {
    const scroll = direction ? 0 : els.page.scrollTop;
    els.top.innerHTML = topHtml(active, dismissed);
    els.content.innerHTML = pageHtml(active, dismissed);
    els.page.scrollTop = scroll;
  }
  els.bottom.innerHTML = bottom(active, dismissed, nav.page);
  els.win.classList.toggle("troubled", active.some((i) => i.level === "crit"));
  if (direction) {
    animate(direction);
    if (!FORM_PAGES.has(nav.page)) {
      els.top.querySelector("button")?.focus({ preventScroll: true });
    }
  } else {
    restoreFocus(focus);
  }
  resize();
  // A row opened by navigation (a notification item, a node cell) may sit
  // below the fold; bring it into view once the window has its height.
  if (direction && nav.open) {
    const item = els.content.querySelector(`[data-key="${CSS.escape(nav.open)}"]`)?.closest(".item");
    requestAnimationFrame(() => scrollPageTo(item));
  }
}

/** Attributes that, with `data-action`, identify a control across renders. */
const FOCUS_IDS = ["key", "cluster", "namespace", "tab", "host", "pod", "previous", "id", "sev", "slot"];

/** A selector for the focused control, or null when focus is elsewhere. */
function focusKey(el) {
  const control = el?.closest?.("[data-action]");
  if (!control || !els.win.contains(control)) {
    return null;
  }
  const ids = FOCUS_IDS.filter((id) => control.dataset[id] !== undefined)
    .map((id) => `[data-${id}="${CSS.escape(control.dataset[id])}"]`)
    .join("");
  return `[data-action="${CSS.escape(control.dataset.action)}"]${ids}`;
}

function restoreFocus(selector) {
  if (selector && !els.win.contains(document.activeElement)) {
    els.win.querySelector(selector)?.focus({ preventScroll: true });
  }
}

/** Scroll only the page (never the window shell) so `el` sits near its top. */
function scrollPageTo(el) {
  if (!el) {
    return;
  }
  const page = els.page.getBoundingClientRect();
  const target = el.getBoundingClientRect();
  els.page.scrollTop += target.top - page.top - 8;
}

function topHtml(active, dismissed) {
  switch (nav.page) {
    case "notifications":
      return notificationsTop(nav, active, dismissed);
    case "cluster":
      return clusterTop(nav);
    case "namespace":
      return namespaceTop(nav);
    default:
      return homeTop(active);
  }
}

function pageHtml(active, dismissed) {
  switch (nav.page) {
    case "notifications":
      return notificationsPage(nav, active, dismissed);
    case "cluster":
      return clusterPage(nav);
    case "namespace":
      return namespacePage(nav);
    default:
      return homePage();
  }
}

function namespaceExists(cluster, namespace) {
  if (!serverConfig(cluster)) {
    return false;
  }
  const configured = serverConfig(cluster)?.namespaces?.some((ns) => ns.name === namespace);
  if (configured) {
    return true;
  }
  const auto = isAutoDiscover(cluster);
  const metrics = metricsOf(cluster);
  // Keep the user on the namespace page while an auto-discovered cluster
  // is offline or awaiting its first poll so the offline/login card shows.
  return auto && (!metrics || metrics.namespaces.some((ns) => ns.name === namespace));
}

function isRouteValid(route) {
  if (route.page === "edit") {
    return Boolean(serverConfig(route.edit));
  }
  if (route.page === "cluster") {
    return Boolean(route.cluster && serverConfig(route.cluster));
  }
  if (route.page === "namespace") {
    return Boolean(route.cluster && route.namespace && namespaceExists(route.cluster, route.namespace));
  }
  return true;
}

/** A page whose cluster or namespace went away falls back a level. */
function validateNav() {
  for (let i = backStack.length - 1; i >= 0; i -= 1) {
    if (!isRouteValid(backStack[i])) {
      backStack.splice(i, 1);
    }
  }
  if (nav.page === "home") {
    backStack.length = 0;
  }
  if (nav.page === "edit" && !serverConfig(nav.edit)) {
    Object.assign(nav, { page: "home", cluster: null, namespace: null, edit: null, open: null });
    backStack.length = 0;
    return;
  }
  if (nav.cluster && !serverConfig(nav.cluster)) {
    if (nav.page === "settings" || nav.page === "notifications") {
      Object.assign(nav, { cluster: null, namespace: null });
    } else {
      Object.assign(nav, { page: "home", cluster: null, namespace: null, edit: null, open: null });
      backStack.length = 0;
    }
  }
  if (nav.page === "namespace" && !namespaceExists(nav.cluster, nav.namespace)) {
    Object.assign(nav, { page: "cluster", namespace: null, tab: "nodes", open: null });
  }
}

function animate(direction) {
  els.page.classList.remove("enter", "back");
  // Force a reflow so the same animation can run again.
  void els.page.offsetWidth;
  els.page.classList.add(direction);
}

/** Show the filter bar on pages that can filter, with a placeholder for what it filters. */
function syncFilterBar(hasNotifs = true) {
  const canFilter = FILTER_PAGES.has(nav.page) && (nav.page !== "notifications" || hasNotifs);
  const show = canFilter && (nav.filterOpen || nav.filter.length > 0);
  els.filterBar.hidden = !show;
  if (els.filterInput.value !== nav.filter) {
    els.filterInput.value = nav.filter;
  }
  let placeholder = "Filter…";
  if (nav.page === "cluster") {
    const metrics = metricsOf(nav.cluster);
    const showingNs = !metrics || !hasCapacity(metrics) || nav.tab === "namespaces";
    placeholder = showingNs ? "Filter namespaces…" : "Filter nodes…";
  } else if (nav.page === "namespace") {
    const ns = metricsOf(nav.cluster)?.namespaces?.find((n) => n.name === nav.namespace);
    const withRes = hasResources(ns);
    const defaultToRes = ns?.pods === null && withRes && nav.tab !== "pods";
    const showingRes = withRes && (nav.tab === "resources" || defaultToRes);
    placeholder = showingRes ? "Filter resources…" : "Filter pods…";
  } else if (nav.page === "notifications") {
    placeholder = "Filter notifications…";
  }
  els.filterInput.placeholder = placeholder;
}

function clearFilter() {
  const returnFocus = els.filterBar.contains(document.activeElement);
  nav.filter = "";
  nav.filterOpen = false;
  els.filterInput.value = "";
  render();
  if (returnFocus) {
    (els.top.querySelector('[data-action="toggle-filter"]') ?? els.top.querySelector("button"))
      ?.focus({ preventScroll: true });
  }
}

/** Fit the window to its content, between MIN_HEIGHT and MAX_HEIGHT. */
function resize() {
  const chrome = els.top.offsetHeight + els.filterBar.offsetHeight + els.bottom.offsetHeight;
  const pagePad = parseFloat(getComputedStyle(els.page).paddingBottom) || 0;
  let height = chrome + els.content.offsetHeight + pagePad;
  if (!els.overlay.hidden) {
    // scrollHeight: the sheet's own height is capped by the window it
    // is trying to grow.
    height = Math.max(height, els.sheet.scrollHeight + 2 * SHEET_MARGIN);
  }
  const fitted = Math.round(Math.min(MAX_HEIGHT, Math.max(MIN_HEIGHT, height)));
  if (fitted === lastFittedHeight) {
    return;
  }
  lastFittedHeight = fitted;
  invoke("resize_window", { width: WIN_WIDTH, height: fitted }).catch((err) => {
    lastFittedHeight = null;
    console.warn("resize_window failed:", err);
  });
}

// ── Navigation ──────────────────────────────────

function snapshotRoute() {
  return {
    page: nav.page,
    cluster: nav.cluster,
    namespace: nav.namespace,
    tab: nav.tab,
    notifFilter: nav.notifFilter,
  };
}

function pushBack() {
  if (!FORM_PAGES.has(nav.page)) {
    backStack.push(snapshotRoute());
  }
}

function go(next, { direction: forcedDirection = null, preserveTab = false } = {}) {
  const from = nav.page;
  const page = next.page ?? nav.page;
  const resets = {
    open: null,
    notifFilter: next.notifFilter ?? "all",
    filter: "",
    filterOpen: false,
    edit: page === "edit" ? (next.edit ?? nav.edit) : null,
  };
  if (page === "home") {
    Object.assign(resets, { cluster: null, namespace: null });
    backStack.length = 0;
  } else if (page === "cluster") {
    resets.namespace = null;
  } else if (page === "namespace" && !preserveTab && next.tab === undefined) {
    resets.tab = null;
  }
  Object.assign(nav, resets, next);
  closeMenu();
  if (nav.page !== "settings") {
    settingsHandle = null;
  }
  const direction = forcedDirection ?? (DEPTH[nav.page] >= DEPTH[from] ? "enter" : "back");
  if (nav.page === "add") {
    els.top.innerHTML = subTop({
      title: nav.cluster ? "Watch a namespace" : "Add a source",
      sub: nav.cluster ? displayName(nav.cluster) : "Kubernetes cluster or SSH host",
    });
    mountAdd(els.content, {
      cluster: nav.cluster,
      onAdded: (config) => {
        setConfig(config);
        goBack();
      },
      onResize: resize,
    });
  } else if (nav.page === "edit") {
    const target = serverConfig(nav.edit);
    els.top.innerHTML = subTop({
      title: `Edit ${displayName(nav.edit)}`,
      sub: target?.type === "k8s" ? "Kubernetes cluster" : "SSH host",
    });
    mountEdit(els.content, {
      name: nav.edit,
      onSaved: (config) => {
        setConfig(config);
        goBack();
      },
      onResize: resize,
    });
  } else if (nav.page === "settings") {
    els.top.innerHTML = subTop({
      title: "Settings",
      sub: state.update?.current_version ? `Observer Ward · v${state.update.current_version}` : "Observer Ward",
    });
    settingsHandle = mountSettings(els.content, {
      onSaved: (config) => {
        setConfig(config);
        goBack();
      },
      onResize: resize,
      initialUpdate: state.update,
    });
  }
  render({ direction });
}

function goBack() {
  while (backStack.length > 0) {
    const prev = backStack.pop();
    if (prev.page !== nav.page && isRouteValid(prev)) {
      go(prev, { direction: "back", preserveTab: true });
      return;
    }
  }
  switch (nav.page) {
    case "namespace":
      go({ page: "cluster", namespace: null, tab: "namespaces" }, { direction: "back" });
      break;
    default:
      go({ page: "home", cluster: null, namespace: null }, { direction: "back" });
  }
}

function moveNotificationFocus(el, action, currentId) {
  const keyboard = el.matches(":focus-visible");
  if (!keyboard) {
    return () => {};
  }
  const buttons = [...els.content.querySelectorAll(`[data-action="${action}"]`)];
  const index = buttons.findIndex((b) => b.dataset.id === currentId);
  const nextId = index >= 0
    ? (buttons[index + 1]?.dataset.id ?? buttons[index - 1]?.dataset.id ?? null)
    : null;
  return () => {
    const target = nextId
      ? els.content.querySelector(`[data-action="${action}"][data-id="${CSS.escape(nextId)}"]`)
      : null;
    (target ?? els.top.querySelector('[data-action="back"]'))?.focus({ preventScroll: true });
  };
}

// ── Actions ─────────────────────────────────────

const actions = {
  back: () => goBack(),
  notifications: () => {
    if (nav.page !== "notifications") {
      pushBack();
      go({ page: "notifications" }, { direction: "enter" });
    }
  },
  "notif-filter": (el) => {
    nav.notifFilter = el.dataset.sev;
    render();
  },
  "toggle-filter": () => {
    if (nav.filterOpen || nav.filter) {
      clearFilter();
    } else if (attention().length > 0) {
      nav.filterOpen = true;
      render();
      els.filterInput.focus();
      els.filterInput.select();
    }
  },
  dismiss: (el) => {
    const restoreNext = moveNotificationFocus(el, "dismiss", el.dataset.id);
    dismissNotification(el.dataset.id);
    render();
    restoreNext();
  },
  "dismiss-all": (el) => {
    const keyboard = el.matches(":focus-visible");
    const { active, dismissed } = splitNotifications(attention());
    const { visibleActive } = filterNotifications(nav, active, dismissed);
    dismissAllNotifications(visibleActive);
    render();
    if (keyboard) {
      (els.content.querySelector('[data-action="restore-all"]') ?? els.top.querySelector('[data-action="back"]'))
        ?.focus({ preventScroll: true });
    }
  },
  restore: (el) => {
    const restoreNext = moveNotificationFocus(el, "restore", el.dataset.id);
    restoreNotification(el.dataset.id);
    render();
    restoreNext();
  },
  "restore-all": (el) => {
    const keyboard = el.matches(":focus-visible");
    const { active, dismissed } = splitNotifications(attention());
    const { shownDismissed } = filterNotifications(nav, active, dismissed);
    restoreAllNotifications(shownDismissed);
    render();
    if (keyboard) {
      (els.top.querySelector('[data-action="dismiss-all"]') ?? els.top.querySelector('[data-action="back"]'))
        ?.focus({ preventScroll: true });
    }
  },
  add: () => {
    pushBack();
    go({ page: "add", cluster: null }, { direction: "enter" });
  },
  watch: (el) => {
    pushBack();
    go({ page: "add", cluster: el.dataset.cluster }, { direction: "enter" });
  },
  settings: () => {
    if (nav.page !== "settings") {
      pushBack();
      go({ page: "settings" }, { direction: "enter" });
    }
  },
  quit: () => invoke("quit_app").catch((err) => console.error("quit failed:", err)),
  cluster: (el) => go({ page: "cluster", cluster: el.dataset.cluster, tab: "nodes" }),
  namespace: (el) => go({ page: "namespace", cluster: el.dataset.cluster, namespace: el.dataset.namespace }),
  go: (el) => {
    if (nav.page === "notifications") {
      pushBack();
    }
    go(JSON.parse(el.dataset.go), { direction: "enter" });
  },
  tab: (el) => {
    Object.assign(nav, { tab: el.dataset.tab, open: null, filter: "", filterOpen: false });
    render();
  },
  toggle: (el) => {
    nav.open = nav.open === el.dataset.key ? null : el.dataset.key;
    render();
  },
  "open-url": (el) => invoke("open_url", { url: el.dataset.url }).catch(report),
  "install-update": () => installUpdate(),
  "dismiss-update": (el) => {
    const keyboard = el.matches(":focus-visible");
    const version = el.dataset.version;
    dismissUpdateVersion(version);
    try {
      if (version) {
        localStorage.setItem(DISMISSED_UPDATE_KEY, version);
      }
    } catch (err) {
      console.warn("failed to persist dismissed update version:", err);
    }
    render();
    if (keyboard) {
      (els.content.querySelector("button, [tabindex]") ?? els.top.querySelector("button"))
        ?.focus({ preventScroll: true });
    }
  },
  "dismiss-update-error": (el) => {
    const keyboard = el.matches(":focus-visible");
    dismissUpdateError();
    render();
    if (keyboard) {
      (els.content.querySelector("button, [tabindex]") ?? els.top.querySelector("button"))
        ?.focus({ preventScroll: true });
    }
  },
  copy: (el) => copy(el.dataset.text),
  login: (el) => login(el.dataset.cluster),
  logs: (el) => invoke("open_pod_logs", {
    server: el.dataset.cluster,
    namespace: el.dataset.namespace,
    pod: el.dataset.pod,
    previous: el.dataset.previous === "true",
  }).catch(report),
  refresh: () => refreshNow(),
  hide: (el) => hideWorkload(el.dataset.cluster, el.dataset.namespace, {
    kind: el.dataset.kind,
    name: el.dataset.workload,
  }),
  hidden: (el) => openHiddenSheet(el.dataset.cluster, el.dataset.namespace),
  "menu-cluster": (el) => openMenu(el, clusterMenu(el.dataset.cluster)),
  "menu-namespace": (el) => openMenu(el, namespaceMenu(el.dataset.cluster, el.dataset.namespace)),
  "menu-host": (el) => openMenu(el, hostMenu(el.dataset.host)),
};

els.win.addEventListener("click", (e) => {
  const item = e.target.closest("[data-menu-item]");
  if (item) {
    runMenuItem(Number(item.dataset.menuItem));
    return;
  }
  if (!els.menu.hidden && !e.target.closest("#menu")) {
    closeMenu();
  }
  const el = e.target.closest("[data-action]");
  const action = el && actions[el.dataset.action];
  if (action && !el.closest("#overlay")) {
    e.preventDefault();
    action(el);
  }
});

function report(err) {
  console.error(err);
  flash(String(err));
}

/** A short-lived message at the bottom of the window. */
function flash(message) {
  const toast = document.createElement("div");
  toast.className = "toast";
  toast.setAttribute("role", "status");
  toast.textContent = message;
  els.win.append(toast);
  setTimeout(() => toast.remove(), 3200);
}

/** Request an immediate poll cycle, clearing non-login backoff. */
function refreshNow() {
  state.syncing = true;
  document.querySelector(".pulse")?.classList.add("busy");
  updateLive();
  invoke("refresh_now").catch((err) => {
    state.syncing = false;
    document.querySelector(".pulse")?.classList.remove("busy");
    updateLive();
    report(err);
  });
}

async function installUpdate() {
  if (installingUpdate) {
    return;
  }
  installingUpdate = true;
  try {
    await invoke("install_update");
  } catch (err) {
    // When the backend transitions into `UpdatePhase::Error`, the Overview
    // error banner (and Settings status) already displays the full error with
    // Retry + GitHub Releases actions; only toast if no error banner is shown.
    if (state.update?.state?.status !== "error") {
      report(err);
    }
  } finally {
    installingUpdate = false;
  }
}

/** Sign in through the cluster's credential plugin; the backend then polls it at once. */
async function login(cluster) {
  state.loggingIn.add(cluster);
  render();
  try {
    await invoke("k8s_login", { server: cluster });
    flash("Signed in");
  } catch (err) {
    report(err);
  } finally {
    state.loggingIn.delete(cluster);
    render();
  }
}

async function copy(text) {
  try {
    await invoke("copy_to_clipboard", { text });
    flash("Copied");
  } catch (err) {
    report(err);
  }
}

const shellQuote = (s) => `'${s.replaceAll("'", "'\\''")}'`;

function kubectlFor(cluster, namespace = null) {
  const server = serverConfig(cluster);
  let cmd = `kubectl --context ${shellQuote(server.context)}`;
  if (namespace) {
    cmd += ` -n ${shellQuote(namespace)}`;
  }
  if (server.kubeconfig) {
    cmd += ` --kubeconfig ${shellQuote(server.kubeconfig)}`;
  }
  return cmd;
}

function metricsSummary(name) {
  const m = metricsOf(name);
  if (!m) {
    return name;
  }
  return [
    name,
    `  CPU: ${percentText(m.cpu_percent)}%`,
    `  MEM: ${percentText(m.memory_percent)}%`,
    `  DISK: ${percentText(m.disk_percent)}%`,
  ].join("\n");
}

async function hideWorkload(cluster, namespace, workload) {
  try {
    const config = await invoke("hide_workload", { server: cluster, namespace, workload });
    setConfig(config);
    nav.open = null;
    render();
    flash(`Hid ${workload.kind.toLowerCase()} ${workload.name}`);
  } catch (err) {
    report(err);
  }
}

// ── Menus ───────────────────────────────────────

let menuItems = [];
/** The control that opened the menu, to take focus back when it closes. */
let menuReturn = null;

function clusterMenu(cluster) {
  const error = errorOf(cluster);
  const metrics = metricsOf(cluster);
  const totals = metrics !== null && hasCapacity(metrics);
  const canAddNamespace = !isAutoDiscover(cluster)
    || Boolean(metrics?.namespace_list_forbidden)
    || metrics?.namespaces?.length === 0;
  return [
    { label: "Copy kubectl context", run: () => copy(kubectlFor(cluster)) },
    // A cluster without node access has no totals to copy.
    { label: "Copy metrics", run: () => copy(metricsSummary(cluster)), hidden: !totals },
    { label: "Copy error", run: () => copy(error), hidden: !error },
    { label: "Watch another namespace", hidden: !canAddNamespace, run: () => { pushBack(); go({ page: "add", cluster }, { direction: "enter" }); } },
    { label: "Edit cluster…", run: () => { pushBack(); go({ page: "edit", edit: cluster }, { direction: "enter" }); } },
    { label: "Prometheus…", run: () => openPrometheusSheet(cluster) },
    { label: "Remove cluster…", danger: true, run: () => confirmRemove(cluster, "cluster") },
  ];
}

function namespaceMenu(cluster, namespace) {
  const last = isAutoDiscover(cluster) || (serverConfig(cluster)?.namespaces?.length ?? 0) < 2;
  return [
    { label: "Copy kubectl command", run: () => copy(kubectlFor(cluster, namespace)) },
    {
      label: "Stop watching…",
      danger: true,
      hidden: last,
      run: () => confirmUnwatch(cluster, namespace),
    },
  ];
}

function hostMenu(host) {
  const error = errorOf(host);
  return [
    { label: "Open terminal", run: () => invoke("open_ssh_terminal", { name: host }).catch(report) },
    { label: "Copy metrics", run: () => copy(metricsSummary(host)), hidden: Boolean(error) },
    { label: "Copy error", run: () => copy(error), hidden: !error },
    { label: "Edit host…", run: () => { pushBack(); go({ page: "edit", edit: host }, { direction: "enter" }); } },
    { label: "Remove host…", danger: true, run: () => confirmRemove(host, "host") },
  ];
}

function openMenu(anchor, items) {
  menuItems = items.filter((item) => !item.hidden);
  els.menu.innerHTML = menuItems
    .map((item, i) => `<button class="menu-item${item.danger ? " danger" : ""}" data-menu-item="${i}" role="menuitem">${escapeHtml(item.label)}</button>`)
    .join("");
  els.menu.hidden = false;
  const win = els.win.getBoundingClientRect();
  const at = anchor.getBoundingClientRect();
  els.menu.style.top = `${at.bottom - win.top + 6}px`;
  els.menu.style.right = `${win.right - at.right}px`;
  menuReturn = focusKey(anchor);
  els.menu.querySelector("button")?.focus();
}

function closeMenu() {
  if (els.menu.hidden) {
    return;
  }
  const hadFocus = els.menu.contains(document.activeElement);
  els.menu.hidden = true;
  menuItems = [];
  if (hadFocus && menuReturn) {
    els.win.querySelector(menuReturn)?.focus({ preventScroll: true });
  }
}

function runMenuItem(index) {
  const item = menuItems[index];
  closeMenu();
  item?.run();
}

// ── Sheets ──────────────────────────────────────

/** The control focused when a sheet opened, to take focus back after. */
let sheetReturn = null;

/** Show a sheet over the page. Reopening an open sheet replaces it. */
function openSheet(html) {
  if (els.overlay.hidden) {
    sheetReturn = focusKey(document.activeElement);
  }
  closeMenu();
  els.sheet.innerHTML = html;
  els.overlay.hidden = false;
  resize();
  els.sheet.querySelector("[data-autofocus]")?.focus();
}

/** Close the sheet and refresh the page under it, which it may have changed. */
function closeSheet() {
  els.overlay.hidden = true;
  els.sheet.innerHTML = "";
  sheetConfirm = null;
  render();
  if (sheetReturn) {
    els.win.querySelector(sheetReturn)?.focus({ preventScroll: true });
  }
}

let sheetConfirm = null;

function confirmSheet({ title, body, confirm, run }) {
  sheetConfirm = run;
  openSheet(`<h2 id="sheet-title">${escapeHtml(title)}</h2><p>${escapeHtml(body)}</p>
    <p class="form-error" id="sheet-error" hidden></p>
    <div class="sheet-actions">
      <button class="pill" data-sheet="cancel" data-autofocus>Cancel</button>
      <button class="pill danger" data-sheet="confirm">${escapeHtml(confirm)}</button>
    </div>`);
}

function confirmRemove(name, kind) {
  confirmSheet({
    title: `Remove ${displayName(name)}?`,
    body: kind === "cluster"
      ? "Stops watching this cluster and every namespace in it. Nothing changes on the cluster."
      : "Stops watching this host. Nothing changes on the host.",
    confirm: "Remove",
    run: async () => {
      const config = await invoke("remove_server", { name });
      setConfig(config);
      go({ page: "home", cluster: null, namespace: null });
    },
  });
}

function confirmUnwatch(cluster, namespace) {
  confirmSheet({
    title: `Stop watching ${namespace}?`,
    body: `Its pods leave ${displayName(cluster)}, and its hidden workloads are forgotten. Nothing changes on the cluster.`,
    confirm: "Stop watching",
    run: async () => {
      const config = await invoke("unwatch_namespace", { server: cluster, namespace });
      setConfig(config);
      go({ page: "cluster", namespace: null });
    },
  });
}

/** Where the cluster's disk and network figures come from: a Prometheus service, or kubelet stats. */
function openPrometheusSheet(cluster) {
  const current = serverConfig(cluster)?.prometheus ?? "";
  const fallbackNote = isAutoDiscover(cluster)
    ? "Leave it empty to auto-discover an in-cluster Prometheus or use kubelet stats."
    : "Leave it empty to use kubelet stats.";
  sheetConfirm = async () => {
    const service = els.sheet.querySelector("#sheet-prometheus").value.trim() || null;
    setConfig(await invoke("set_prometheus", { server: cluster, service }));
  };
  openSheet(`<h2 id="sheet-title">Prometheus for ${escapeHtml(displayName(cluster))}</h2>
    <p>Disk and network figures come from this Prometheus, through the cluster's service proxy, instead of kubelet stats. ${fallbackNote}</p>
    <div class="field"><label for="sheet-prometheus">Service</label>
      <input id="sheet-prometheus" type="text" placeholder="monitoring/prometheus-server:80" value="${escapeHtml(current)}"
        spellcheck="false" autocomplete="off" data-autofocus></div>
    <p class="form-error" id="sheet-error" hidden></p>
    <div class="sheet-actions">
      <button class="pill" data-sheet="cancel">Cancel</button>
      <button class="pill primary" data-sheet="confirm">Save</button>
    </div>`);
}

function openHiddenSheet(cluster, namespace) {
  sheetConfirm = null;
  const list = hiddenOf(cluster, namespace);
  const rows = list.length === 0
    ? '<li class="hint">Nothing hidden.</li>'
    : list.map((w) => `<li><span class="kind-name"><span class="label">${escapeHtml(w.kind)}</span>${escapeHtml(w.name)}</span>
        <button class="pill" data-sheet="show" data-kind="${escapeHtml(w.kind)}" data-workload="${escapeHtml(w.name)}">Show</button></li>`).join("");
  openSheet(`<h2 id="sheet-title">Hidden in ${escapeHtml(namespace)}</h2>
    <p>Hidden workloads are left out of the list, the tray and notifications. Grafana alerts about them still fire.</p>
    <ul class="hidden-list">${rows}</ul>
    <p class="form-error" id="sheet-error" hidden></p>
    <div class="sheet-actions"><button class="pill" data-sheet="cancel" data-autofocus>Done</button></div>`);
  els.sheet.dataset.cluster = cluster;
  els.sheet.dataset.namespace = namespace;
}

els.overlay.addEventListener("click", async (e) => {
  if (e.target === els.overlay) {
    closeSheet();
    return;
  }
  const button = e.target.closest("[data-sheet]");
  if (!button) {
    return;
  }
  const kind = button.dataset.sheet;
  if (kind === "cancel") {
    closeSheet();
    return;
  }
  button.disabled = true;
  try {
    if (kind === "confirm" && sheetConfirm) {
      await sheetConfirm();
      closeSheet();
    } else if (kind === "show") {
      const { cluster, namespace } = els.sheet.dataset;
      const workload = { kind: button.dataset.kind, name: button.dataset.workload };
      const config = await invoke("show_workload", { server: cluster, namespace, workload });
      setConfig(config);
      openHiddenSheet(cluster, namespace);
    }
  } catch (err) {
    // The sheet may have been closed while the request ran.
    const error = els.sheet.querySelector("#sheet-error");
    if (!error) {
      report(err);
      return;
    }
    error.textContent = String(err);
    error.hidden = false;
    button.disabled = false;
    resize();
  }
});

// ── Rename ──────────────────────────────────────

els.win.addEventListener("dblclick", (e) => {
  const label = e.target.closest("[data-rename]");
  if (!label || label.querySelector("input")) {
    return;
  }
  const name = label.dataset.rename;
  const input = document.createElement("input");
  input.className = "rename";
  input.value = displayName(name);
  input.maxLength = 32;
  input.setAttribute("aria-label", `Display name for ${name}`);
  label.replaceChildren(input);
  input.focus();
  input.select();
  const initialLabel = displayName(name);
  let done = false;
  const finish = async (save) => {
    if (done) {
      return;
    }
    done = true;
    const nextLabel = input.value.trim();
    const shown = save ? (nextLabel || name) : initialLabel;
    // Restore text immediately so the label never flashes blank while IPC runs
    // or if the user double-clicks another server right away.
    label.textContent = shown;
    if (save && shown !== initialLabel) {
      try {
        const config = await invoke("rename_server", {
          name,
          displayName: nextLabel || null,
        });
        setConfig(config);
      } catch (err) {
        report(err);
      }
    }
    render();
  };
  input.addEventListener("blur", () => finish(true));
  input.addEventListener("keydown", (ev) => {
    if (ev.key === "Enter") {
      ev.preventDefault();
      finish(true);
    } else if (ev.key === "Escape") {
      ev.preventDefault();
      ev.stopPropagation();
      finish(false);
    }
  });
});

// ── Keyboard ────────────────────────────────────

els.filterInput.addEventListener("input", () => {
  nav.filter = els.filterInput.value;
  render();
});

els.filterClear.addEventListener("click", () => {
  clearFilter();
});

document.addEventListener("keydown", (e) => {
  if ((e.metaKey || e.ctrlKey) && !e.altKey && e.key.toLowerCase() === "r") {
    e.preventDefault();
    if (!e.repeat) {
      refreshNow();
    }
    return;
  }
  const typing = e.target?.matches?.("input, textarea, select");
  if (
    e.key === "/"
    && !typing
    && !e.metaKey
    && !e.ctrlKey
    && !e.altKey
    && els.menu.hidden
    && els.overlay.hidden
    && FILTER_PAGES.has(nav.page)
    && (nav.page !== "notifications" || attention().length > 0)
  ) {
    e.preventDefault();
    nav.filterOpen = true;
    render();
    els.filterInput.focus();
    els.filterInput.select();
    return;
  }
  if (e.key !== "Escape") {
    return;
  }
  if (!els.menu.hidden) {
    closeMenu();
  } else if (!els.overlay.hidden) {
    closeSheet();
  } else if (nav.filterOpen || nav.filter) {
    clearFilter();
  } else if (nav.page !== "home") {
    goBack();
  }
});

// Keep focus inside an open sheet.
els.overlay.addEventListener("keydown", (e) => {
  // Enter in a sheet's field saves, like its confirm button.
  if (e.key === "Enter" && e.target.matches("input")) {
    e.preventDefault();
    els.sheet.querySelector('[data-sheet="confirm"]:not([disabled])')?.click();
    return;
  }
  if (e.key !== "Tab") {
    return;
  }
  const controls = [...els.sheet.querySelectorAll("input, button:not([disabled])")];
  if (controls.length === 0) {
    return;
  }
  const index = controls.indexOf(document.activeElement);
  const step = e.shiftKey ? -1 : 1;
  e.preventDefault();
  controls[(index + step + controls.length) % controls.length].focus();
});

// ── Init ────────────────────────────────────────

async function init() {
  els.win.classList.add("window-hidden");
  try {
    dismissUpdateVersion(localStorage.getItem(DISMISSED_UPDATE_KEY));
  } catch (err) {
    console.warn("failed to read dismissed update version:", err);
  }
  // Register before any await so a tray click during startup is never missed.
  window.addEventListener("focus", () => {
    if (!popoverVisible) {
      setPopoverVisible(true);
    }
  });
  try {
    setConfig(await invoke("get_config"));
  } catch (err) {
    console.error("Failed to load config:", err);
  }
  render();

  await listen("popover-visibility", (event) => {
    setPopoverVisible(Boolean(event.payload));
  });
  if (document.hasFocus() && !popoverVisible) {
    setPopoverVisible(true);
  }
  await listen("poll-start", () => {
    state.syncing = true;
    if (popoverVisible) {
      document.querySelector(".pulse")?.classList.add("busy");
      updateLive();
    } else {
      renderDirty = true;
    }
  });
  await listen("metrics-update", (event) => {
    ingestMetrics(event.payload ?? {});
    if (popoverVisible) {
      render();
    } else {
      renderDirty = true;
    }
  });
  await listen("alerts-update", (event) => {
    ingestAlerts(event.payload ?? null);
    if (popoverVisible) {
      render();
    } else {
      renderDirty = true;
    }
  });
  await listen("update-status", (event) => {
    ingestUpdate(event.payload ?? null);
    if (popoverVisible) {
      if (nav.page === "settings") {
        settingsHandle?.syncUpdate(state.update, { skipResize: true });
      }
      render();
    } else {
      renderDirty = true;
    }
  });

  try {
    const latest = await invoke("get_latest_metrics");
    if (latest) {
      ingestMetrics(latest);
    }
    const alerts = await invoke("get_latest_alerts");
    if (alerts) {
      ingestAlerts(alerts);
    }
    const update = await invoke("get_update_status");
    if (update) {
      ingestUpdate(update);
    }
  } catch (err) {
    console.error("Failed to load cached results:", err);
  }
  render();
}

init();
