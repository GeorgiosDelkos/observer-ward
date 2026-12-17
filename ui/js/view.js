// Renderers for the data pages: overview, notifications, cluster, namespace.
// Each returns HTML for the window's three regions from the state and the
// navigation. Interactive elements carry `data-action` (and the ids they
// act on); app.js dispatches on it.

import {
  age,
  bytesShort,
  capacity,
  cores,
  cpuCapacity,
  downloadSize,
  escapeHtml,
  fullPercent,
  kindBadge,
  middle,
  level,
  ofCeiling,
  percentText,
  rate,
} from "./format.js";
import {
  clusterLevel,
  clusters,
  displayName,
  errorOf,
  hasCapacity,
  hasResources,
  hasAvailableUpdate,
  hiddenOf,
  hostLevel,
  hosts,
  isAutoDiscover,
  metricsOf,
  namespaceLevel,
  needsLogin,
  nodeLevel,
  podDiskPercent,
  podKey,
  podLevel,
  pvcLevel,
  recentlyRestarted,
  resourceCount,
  serverConfig,
  showUpdateBanner,
  state,
  updatePhase,
  updateProgressPercent,
  workloadLevel,
  workloads,
} from "./model.js";

// ── Icons ───────────────────────────────────────

const svg = (body, extra = "") =>
  `<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true" ${extra}>${body}</svg>`;

const ICONS = {
  chev: svg('<path d="M6 3.5 10.5 8 6 12.5" stroke-width="1.6"/>', 'class="chev"'),
  external: svg('<path d="M6.5 3.5h6v6M12.5 3.5 5 11" stroke-width="1.5"/>', 'class="chev"'),
  back: svg('<path d="M10 3.5 5.5 8 10 12.5" stroke-width="1.8"/>'),
  plus: svg('<path d="M8 3v10M3 8h10" stroke-width="1.8"/>'),
  bell: svg('<path d="M12 6.5a4 4 0 0 0-8 0c0 3.2-1.4 4.4-1.8 4.8h11.6c-.4-.4-1.8-1.6-1.8-4.8Z" stroke-width="1.5"/><path d="M6.6 13.3a1.6 1.6 0 0 0 2.8 0" stroke-width="1.5"/>'),
  check: svg('<path d="M3.5 8.5 6.5 11.5 12.5 4.5" stroke-width="1.7"/>'),
  checkAll: svg('<path d="M1.8 8.5 4.5 11.2 10 5" stroke-width="1.5"/><path d="M6.8 10.6 7.5 11.2 14.2 4.5" stroke-width="1.5"/>'),
  restore: svg('<path d="M4.2 5.2H8.8a3.8 3.8 0 1 1 0 7.6H5.5" stroke-width="1.5"/><path d="M6.2 3 4 5.2l2.2 2.2" stroke-width="1.5"/>'),
  search: svg('<circle cx="7.2" cy="7.2" r="4.2" stroke-width="1.5"/><path d="m10.5 10.5 3 3" stroke-width="1.6"/>'),
  more: svg('<circle cx="3.5" cy="8" r="1.1" fill="currentColor" stroke="none"/><circle cx="8" cy="8" r="1.1" fill="currentColor" stroke="none"/><circle cx="12.5" cy="8" r="1.1" fill="currentColor" stroke="none"/>'),
  gear: svg('<circle cx="8" cy="8" r="2.2" stroke-width="1.5"/><path d="M8 1.8v1.6M8 12.6v1.6M1.8 8h1.6M12.6 8h1.6M3.6 3.6l1.1 1.1M11.3 11.3l1.1 1.1M3.6 12.4l1.1-1.1M11.3 4.7l1.1-1.1" stroke-width="1.5"/>'),
  power: svg('<path d="M8 2v5.5" stroke-width="1.6"/><path d="M4.6 4.4a5 5 0 1 0 6.8 0" stroke-width="1.6"/>'),
  update: svg('<path d="M8 12.5v-8M4.5 7.5 8 4l3.5 3.5" stroke-width="1.6"/>'),
};

// ── Shared pieces ───────────────────────────────

const dot = (lvl) => `<span class="dot ${lvl}"></span>`;

function micro(percent) {
  const width = Math.max(0, Math.min(100, percent ?? 0));
  return `<span class="micro"><i class="${level(width)}" style="width:${width}%"></i></span>`;
}

/** A list cell's usage bar, or a dash when the figure is not known. */
function microCell(percent) {
  return percent == null ? '<span class="r num">–</span>' : micro(percent);
}

/** A list cell's percentage, coloured once it needs a look; a dash when not known. */
function percentCell(percent, title) {
  const lvl = percent == null ? "ok" : level(percent);
  const text = percent == null ? "–" : `${percentText(percent)}%`;
  return `<span class="r num${lvl === "ok" ? "" : ` ${lvl}`}" title="${escapeHtml(title)}">${text}</span>`;
}

/** Used and total bytes of a disk, or why there are none. */
function diskText(usage) {
  return usage ? capacity(usage.used_bytes, usage.capacity_bytes) : "no usage reported";
}

function bar(label, percent) {
  return `<div class="bar"><span class="label">${label}</span>${micro(percent)}<span class="num">${percentText(percent)}%</span></div>`;
}

const LEVEL_COLOR = { ok: "var(--ok)", warn: "var(--warn)", crit: "var(--crit)" };

/** A ring gauge: usage arc over a faint requested arc, the value centred. */
function ring(label, percent, requested, caption) {
  const r = 27;
  const c = 2 * Math.PI * r;
  const arc = (pct, stroke, cls = "") =>
    `<circle class="${cls}" cx="32" cy="32" r="${r}" fill="none" stroke="${stroke}" stroke-width="5" stroke-linecap="round" stroke-dasharray="${(c * Math.min(100, pct)) / 100} ${c}"/>`;
  const reqArc = requested == null ? "" : arc(requested, "rgba(255,255,255,0.3)");
  const title = requested == null ? "" : ` title="${Math.round(requested)}% requested"`;
  return `<div class="gauge"${title}>
    <div class="ring"><svg viewBox="0 0 64 64" aria-hidden="true">
      <circle cx="32" cy="32" r="${r}" fill="none" stroke="rgba(255,255,255,0.06)" stroke-width="5"/>
      ${reqArc}${arc(Math.max(percent, 1.5), LEVEL_COLOR[level(percent)], "arc")}
    </svg><span class="pct"><span>${percentText(percent)}<small>%</small></span></span></div>
    <div class="g-cap"><span class="label">${label}</span><span class="v">${caption}</span></div>
  </div>`;
}

/** Area sparkline of a percentage series, ending in a dot. */
function spark(series, percent, id) {
  const values = series?.length > 1 ? series : [percent, percent];
  const w = 132;
  const h = 28;
  const max = Math.max(10, ...values) * 1.15;
  const points = values.map((v, i) => [(i / (values.length - 1)) * w, h - (v / max) * h]);
  const line = points.map(([x, y], i) => `${i ? "L" : "M"}${x.toFixed(1)} ${y.toFixed(1)}`).join(" ");
  const [ex, ey] = points[points.length - 1];
  const color = LEVEL_COLOR[level(percent)];
  return `<svg class="spark" viewBox="0 0 ${w} ${h}" aria-hidden="true">
    <defs><linearGradient id="g-${id}" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="${color}" stop-opacity="0.28"/><stop offset="1" stop-color="${color}" stop-opacity="0"/>
    </linearGradient></defs>
    <path d="M0 ${h} L${line.slice(1)} L${w} ${h} Z" fill="url(#g-${id})"/>
    <path d="${line}" fill="none" stroke="${color}" stroke-width="1.5" filter="url(#glow)"/>
    <g transform="translate(${ex} ${ey})" stroke="${color}"><circle r="2.5" fill="${color}" stroke="none" filter="url(#glow)"/></g>
  </svg>`;
}

function liveText() {
  if (state.syncing) {
    return "Syncing";
  }
  if (!state.updatedAt) {
    return "Waiting";
  }
  const seconds = Math.max(0, Math.round((Date.now() - state.updatedAt) / 1000));
  return seconds < 2 ? "Live" : `Live · ${seconds}s`;
}

function livePill() {
  return `<button class="live" id="live" data-action="refresh" title="Refresh now (⌘R)" aria-label="Refresh now"><span class="pulse${state.syncing ? " busy" : ""}"></span><span id="live-text">${liveText()}</span></button>`;
}

export function updateLive() {
  const text = document.getElementById("live-text");
  if (text) {
    text.textContent = liveText();
  }
}

export function subTop({ title, sub, action = "", rename = "" }) {
  const renameAttr = rename ? ` data-rename="${escapeHtml(rename)}"` : "";
  return `<button class="round" data-action="back" aria-label="Back">${ICONS.back}</button>
    <span class="title grow"><b${renameAttr}>${escapeHtml(title)}</b><span>${escapeHtml(sub)}</span></span>${action}`;
}

function moreButton(action, attrs) {
  return `<button class="round" data-action="${action}" ${attrs} aria-label="More actions">${ICONS.more}</button>`;
}

export function bottom(active, dismissed = [], currentPage = "home") {
  const sources = state.servers.length;
  const sourcesText = `${sources} ${sources === 1 ? "source" : "sources"}`;
  const count = active.length;
  const tone = count === 0 ? "" : active.some((i) => i.level === "crit") ? " crit" : " warn";
  const issuesText = count > 0
    ? `${count} ${count === 1 ? "issue" : "issues"}`
    : dismissed.length > 0
      ? `all clear (${dismissed.length} ack)`
      : "all clear";
  const ariaLabel = count > 0
    ? `Notifications: ${count} active ${count === 1 ? "issue" : "issues"}`
    : dismissed.length > 0
      ? `Notifications: all clear, ${dismissed.length} acknowledged`
      : "Notifications: all clear";
  const dotEl = count > 0 ? `<span class="foot-dot${tone}" aria-hidden="true"></span>` : "";
  const isNotif = currentPage === "notifications";
  const current = isNotif ? ' aria-current="page"' : "";
  const title = isNotif
    ? "Viewing notifications"
    : count > 0
      ? `Open notifications (${issuesText})`
      : "Open notifications";
  const updateReady = hasAvailableUpdate();
  const settingsLabel = updateReady ? "Settings (update available)" : "Settings";
  const settingsDot = updateReady ? '<span class="gear-dot" aria-hidden="true"></span>' : "";
  return `<span class="foot-left">
      <span class="foot-text">${sourcesText}</span>
      <span class="foot-sep" aria-hidden="true">·</span>
      <button class="foot-issues${tone}" data-action="notifications" data-slot="bottom" aria-label="${ariaLabel}" title="${title}"${current}>${dotEl}${issuesText}</button>
    </span>
    <span class="foot-actions">
      <button class="round${updateReady ? " has-update" : ""}" data-action="settings" aria-label="${settingsLabel}" title="${settingsLabel}">${ICONS.gear}${settingsDot}</button>
      <button class="round" data-action="quit" aria-label="Quit Observer Ward" title="Quit">${ICONS.power}</button>
    </span>`;
}

// ── Overview ────────────────────────────────────

export function homeTop(active = []) {
  return `<span class="mark" aria-hidden="true"></span><span class="brand grow">Observer Ward</span>
    ${livePill()}
    ${bellButton(active)}
    <button class="round" data-action="add" aria-label="Add a cluster or host" title="Add a cluster or host">${ICONS.plus}</button>`;
}

function bellButton(active) {
  const count = active.length;
  const tone = count === 0 ? "" : active.some((i) => i.level === "crit") ? " crit" : " warn";
  const badgeText = count > 99 ? "99+" : String(count);
  const badge = count > 0 ? `<span class="bell-badge${tone}" aria-hidden="true">${badgeText}</span>` : "";
  const label = count === 0
    ? "Notifications (all clear)"
    : `Notifications (${count} ${count === 1 ? "issue" : "issues"})`;
  return `<button class="round bell${tone}" data-action="notifications" data-slot="top" aria-label="${label}" title="${label}">${ICONS.bell}${badge}</button>`;
}

function updateBanner() {
  if (!showUpdateBanner()) {
    return "";
  }
  const phase = updatePhase();
  if (phase.status === "downloading") {
    const pct = updateProgressPercent(phase.downloaded, phase.total);
    const detail = pct != null
      ? `${pct}% · ${downloadSize(phase.downloaded)} / ${downloadSize(phase.total)}`
      : phase.downloaded > 0
        ? downloadSize(phase.downloaded)
        : "Starting download…";
    const width = pct ?? 28;
    return `<section class="card update-banner" aria-label="Downloading update">
      <div class="u-head">
        <span class="u-ico" aria-hidden="true">${ICONS.update}</span>
        <span class="u-txt">
          <b>Downloading v${escapeHtml(phase.version)}…</b>
          <span>${escapeHtml(detail)}</span>
        </span>
      </div>
      <span class="micro u-bar"><i class="iris${pct == null ? " indeterminate" : ""}" style="width:${width}%"></i></span>
    </section>`;
  }
  if (phase.status === "installing") {
    return `<section class="card update-banner" aria-label="Installing update">
      <div class="u-head">
        <span class="u-ico" aria-hidden="true">${ICONS.update}</span>
        <span class="u-txt">
          <b>Installing v${escapeHtml(phase.version)}…</b>
          <span>Replacing application bundle…</span>
        </span>
      </div>
      <span class="micro u-bar"><i class="iris indeterminate" style="width:36%"></i></span>
    </section>`;
  }
  if (phase.status === "restarting") {
    return `<section class="card update-banner" aria-label="Restarting Observer Ward">
      <div class="u-head">
        <span class="u-ico" aria-hidden="true">${ICONS.update}</span>
        <span class="u-txt">
          <b>Restarting…</b>
          <span>Launching Observer Ward v${escapeHtml(phase.version)}.</span>
        </span>
      </div>
      <span class="micro u-bar"><i class="iris" style="width:100%"></i></span>
    </section>`;
  }
  if (phase.status === "error") {
    return `<section class="card update-banner error" aria-label="Update failed">
      <div class="u-head">
        <span class="u-ico error" aria-hidden="true">!</span>
        <span class="u-txt">
          <b>Update failed</b>
          <span class="u-err-msg">${escapeHtml(phase.message || "Could not complete update.")}</span>
        </span>
        <button class="u-close" data-action="dismiss-update-error" title="Dismiss" aria-label="Dismiss update error">×</button>
      </div>
      <div class="u-actions">
        <button class="pill primary" data-action="install-update">Retry</button>
        <button class="pill" data-action="open-url" data-url="${escapeHtml(phase.release_url)}">Open GitHub Releases</button>
      </div>
    </section>`;
  }
  const subtitle = phase.pub_date
    ? `v${phase.version} · ${phase.pub_date}`
    : `v${phase.version}`;
  return `<section class="card update-banner" aria-label="Update available">
    <div class="u-head">
      <span class="u-ico" aria-hidden="true">${ICONS.update}</span>
      <span class="u-txt">
        <b>Update available</b>
        <span>${escapeHtml(subtitle)}</span>
      </span>
      <button class="u-close" data-action="dismiss-update" data-version="${escapeHtml(phase.version)}" title="Remind me later" aria-label="Dismiss update banner">×</button>
    </div>
    <div class="u-actions">
      <button class="pill primary" data-action="install-update">Update &amp; restart</button>
      <button class="pill" data-action="open-url" data-url="${escapeHtml(phase.release_url)}">Release notes</button>
    </div>
  </section>`;
}

export function homePage() {
  const banner = updateBanner();
  if (state.servers.length === 0) {
    return `${banner}<div class="empty">
      <span class="mark big" aria-hidden="true"></span>
      <b>Nothing to watch yet</b>
      <p>Add a Kubernetes cluster or an SSH host to see its health here.</p>
      <button class="pill primary" data-action="add">Add a cluster or host</button>
    </div>`;
  }
  const parts = [];
  if (banner) {
    parts.push(banner);
  }
  const k8s = clusters();
  if (k8s.length > 0) {
    parts.push(sectionLabel("Clusters", k8s.length), ...k8s.map(clusterCard));
  }
  const ssh = hosts();
  if (ssh.length > 0) {
    parts.push(sectionLabel("Hosts", ssh.length), ...ssh.map(hostCard));
  }
  return parts.join("");
}

function sectionLabel(text, count, tone = "") {
  const cls = tone ? ` ${tone}` : "";
  return `<div class="sec"><span class="label${cls}">${text}</span><span class="count">${count}</span></div>`;
}

// ── Notifications ───────────────────────────────

function matchesNotification(item, term) {
  const severity = item.level === "crit" ? "critical" : "warning";
  return (item.title ?? "").toLowerCase().includes(term)
    || (item.detail ?? "").toLowerCase().includes(term)
    || (item.category ?? "").toLowerCase().includes(term)
    || severity.includes(term);
}

/**
 * Filter active and acknowledged notifications using the active severity tab
 * and inline search term. Shared by the page, header bulk controls, and actions.
 */
export function filterNotifications(nav, active, dismissed) {
  const term = (nav.filter ?? "").trim().toLowerCase();
  const sev = active.length > 0 ? (nav.notifFilter ?? "all") : "all";
  const critAll = active.filter((i) => i.level === "crit");
  const warnAll = active.filter((i) => i.level === "warn");
  const byTerm = (list) => (term ? list.filter((i) => matchesNotification(i, term)) : list);
  const crit = sev === "warn" ? [] : byTerm(critAll);
  const warn = sev === "crit" ? [] : byTerm(warnAll);
  const visibleActive = [...crit, ...warn];
  const bySev = (list) => (sev === "all" ? list : list.filter((i) => i.level === sev));
  const shownDismissed = byTerm(bySev(dismissed));
  const filtered = Boolean(term) || sev !== "all";
  return { term, sev, critAll, warnAll, crit, warn, visibleActive, shownDismissed, filtered };
}

export function notificationsTop(nav, active, dismissed) {
  const { critAll, warnAll, visibleActive, filtered } = filterNotifications(nav, active, dismissed);
  const subParts = [];
  if (critAll.length > 0) {
    subParts.push(`${critAll.length} critical`);
  }
  if (warnAll.length > 0) {
    subParts.push(`${warnAll.length} ${warnAll.length === 1 ? "warning" : "warnings"}`);
  }
  if (subParts.length === 0) {
    subParts.push("All clear");
  }
  if (dismissed.length > 0) {
    subParts.push(`${dismissed.length} ack`);
  }
  const hasAny = active.length > 0 || dismissed.length > 0;
  const filtering = hasAny && Boolean(nav.filterOpen || nav.filter);
  const filterBtn = hasAny
    ? `<button class="round${filtering ? " active" : ""}" data-action="toggle-filter" aria-label="Filter notifications" aria-pressed="${filtering}" title="Filter notifications (/)">${ICONS.search}</button>`
    : "";
  const ackLabel = filtered ? "Acknowledge shown notifications" : "Acknowledge all notifications";
  const ackTitle = filtered ? "Acknowledge shown" : "Acknowledge all";
  const bulkBtn = visibleActive.length > 0
    ? `<button class="round" data-action="dismiss-all" aria-label="${ackLabel}" title="${ackTitle}">${ICONS.checkAll}</button>`
    : "";
  return subTop({
    title: "Notifications",
    sub: subParts.join(" · "),
    action: `${filterBtn}${bulkBtn}`,
  });
}

export function notificationsPage(nav, active, dismissed) {
  if (active.length === 0 && dismissed.length === 0) {
    return `<div class="card empty notif-empty">
      <span class="clear-badge" aria-hidden="true">${ICONS.check}</span>
      <b>All clear</b>
      <p>Every watched cluster, node, pod, host, and alert is healthy.</p>
    </div>`;
  }

  const { term, sev, critAll, warnAll, crit, warn, shownDismissed, filtered } =
    filterNotifications(nav, active, dismissed);

  const parts = [];
  if (active.length > 0) {
    parts.push(`<div class="seg" role="group" aria-label="Filter notifications by severity">
      <button data-action="notif-filter" data-sev="all" aria-pressed="${sev === "all"}">All <span class="n">${active.length}</span></button>
      <button data-action="notif-filter" data-sev="crit" aria-pressed="${sev === "crit"}">Critical <span class="n${critAll.length ? " crit" : ""}">${critAll.length}</span></button>
      <button data-action="notif-filter" data-sev="warn" aria-pressed="${sev === "warn"}">Warning <span class="n${warnAll.length ? " warn" : ""}">${warnAll.length}</span></button>
    </div>`);
  }

  if (crit.length > 0) {
    parts.push(
      sectionLabel("Critical", crit.length, "crit"),
      `<div class="card alert crit">${crit.map((item) => notifRow(item, false)).join("")}</div>`,
    );
  }
  if (warn.length > 0) {
    parts.push(
      sectionLabel("Warning", warn.length, "warn"),
      `<div class="card alert warn">${warn.map((item) => notifRow(item, false)).join("")}</div>`,
    );
  }

  if (active.length === 0 && dismissed.length > 0 && !term) {
    parts.push(`<div class="card notif-caught-up">
      <span class="clear-badge sm" aria-hidden="true">${ICONS.check}</span>
      <span class="caught-up-txt"><b>All caught up</b><span>${dismissed.length} acknowledged ${dismissed.length === 1 ? "item" : "items"} below</span></span>
    </div>`);
  } else if (crit.length === 0 && warn.length === 0 && active.length > 0) {
    const emptyMsg = term
      ? `No active notifications match “${escapeHtml(term)}”.`
      : sev === "crit"
        ? "No critical notifications."
        : "No warning notifications.";
    parts.push(`<div class="card"><p class="wait">${emptyMsg}</p></div>`);
  }

  if (shownDismissed.length > 0) {
    const restoreLabel = filtered ? "Restore shown" : "Restore all";
    parts.push(
      `<div class="sec"><span class="label">Acknowledged</span><button class="sec-action" data-action="restore-all">${restoreLabel}</button></div>`,
      `<div class="card notif-muted">${shownDismissed.map((item) => notifRow(item, true)).join("")}</div>`,
    );
  } else if (term && crit.length === 0 && warn.length === 0 && active.length === 0) {
    parts.push(`<div class="card"><p class="wait">No notifications match “${escapeHtml(term)}”.</p></div>`);
  }

  return parts.join("");
}

function notifRow(item, isAck) {
  const go = item.go ? ` data-go='${escapeHtml(JSON.stringify(item.go))}'` : "";
  const url = item.url ? ` data-url="${escapeHtml(item.url)}"` : "";
  const clickable = Boolean(item.go || item.url);
  const tag = clickable ? "button" : "div";
  const action = item.go ? ' data-action="go"' : item.url ? ' data-action="open-url"' : "";
  const idAttr = clickable ? ` data-id="${escapeHtml(item.id)}"` : "";
  const externalAria = item.url && !item.go
    ? ` aria-label="${escapeHtml(`${item.title} — ${item.detail} (opens in browser)`)}"`
    : "";
  const trail = item.go ? ICONS.chev : item.url ? ICONS.external : "";
  const actAction = isAck ? "restore" : "dismiss";
  const actLabel = isAck ? `Restore ${item.title}` : `Acknowledge ${item.title}`;
  const actTitle = isAck ? "Restore" : "Acknowledge";
  const actIcon = isAck ? ICONS.restore : ICONS.check;
  return `<div class="n-row${isAck ? " ack" : ""}">
    <${tag} class="n-main"${action}${idAttr}${go}${url}${externalAria}>
      <span class="a-ico ${item.level}" aria-hidden="true">${item.icon}</span>
      <span class="a-txt">
        <b title="${escapeHtml(item.title)}">${escapeHtml(item.title)}</b>
        <span class="n-detail" title="${escapeHtml(item.detail)}">${escapeHtml(item.detail)}</span>
      </span>
      ${trail}
    </${tag}>
    <button class="n-act" data-action="${actAction}" data-id="${escapeHtml(item.id)}" aria-label="${escapeHtml(actLabel)}" title="${actTitle}">${actIcon}</button>
  </div>`;
}

function clusterCard(server) {
  const name = server.name;
  const lvl = clusterLevel(name);
  // The context only adds information when it differs from the name.
  const context = server.context === name ? "" : server.context;
  const head = `<button class="card-top" data-action="cluster" data-cluster="${escapeHtml(name)}">
    ${dot(lvl)}<b>${escapeHtml(displayName(name))}</b><span class="ctx">${escapeHtml(context)}</span>${ICONS.chev}</button>`;
  const error = errorOf(name);
  if (error) {
    const login = needsLogin(name) ? `<div class="actions pad">${loginButton(name)}</div>` : "";
    return `<div class="card">${head}<p class="err">${escapeHtml(error)}</p>${login}</div>`;
  }
  const metrics = metricsOf(name);
  if (!metrics) {
    return `<div class="card">${head}<p class="wait">Waiting for the first poll…</p></div>`;
  }
  const nodeBlock = hasCapacity(metrics)
    ? `<div class="gauges">${clusterRings(metrics)}</div>
    ${nodeStrip(name, metrics.nodes)}`
    : "";
  const emptyNsText = metrics.namespace_list_forbidden
    ? "Cannot list namespaces (403); add namespaces manually."
    : "No accessible namespaces found.";
  const nsBlock = metrics.namespaces.length > 0
    ? `<div class="list">${nsColumns("Pods")}${metrics.namespaces.map((ns) => nsRow(name, ns, false)).join("")}</div>`
    : `<p class="wait">${emptyNsText}</p>`;
  return `<div class="card">${head}
    ${nodeBlock}
    ${nsBlock}
  </div>`;
}

/** Runs the cluster's credential plugin, which may open the browser to sign in. */
function loginButton(name) {
  const busy = state.loggingIn.has(name);
  const label = busy ? "Waiting for sign-in…" : "Log in";
  return `<button class="pill primary" data-action="login" data-cluster="${escapeHtml(name)}"${busy ? " disabled" : ""}>${label}</button>`;
}

function clusterRings(metrics) {
  const req = metrics.requested;
  const allocatable = allocatableOf(metrics.nodes);
  const cpuCaption = allocatable ? cpuCapacity(metrics.cpu_millicores, allocatable.cpu) : cores(metrics.cpu_millicores);
  const memCaption = allocatable ? capacity(metrics.memory_bytes, allocatable.mem) : bytesShort(metrics.memory_bytes);
  const diskCaption = metrics.disk.capacity_bytes > 0
    ? capacity(metrics.disk.used_bytes, metrics.disk.capacity_bytes)
    : "no stats";
  return [
    ring("CPU", metrics.cpu_percent, req?.cpu_percent ?? null, cpuCaption),
    ring("MEM", metrics.memory_percent, req?.memory_percent ?? null, memCaption),
    ring("DISK", metrics.disk_percent, null, diskCaption),
  ].join("");
}

/** Allocatable summed over the nodes that report it, as the backend does. */
function allocatableOf(nodes) {
  let cpu = 0;
  let mem = 0;
  for (const node of nodes) {
    if (node.allocatable) {
      cpu += node.allocatable.cpu_millicores;
      mem += node.allocatable.memory_bytes;
    }
  }
  return cpu > 0 ? { cpu, mem } : null;
}

function nodeStrip(cluster, nodes) {
  const ready = nodes.filter((n) => n.ready).length;
  const cells = nodes.map((node) => {
    const u = node.usage;
    const tip = [
      node.name,
      ...(u ? [`cpu ${Math.round(u.cpu_percent)}%`, `mem ${Math.round(u.memory_percent)}%`] : ["no sample"]),
      ...(node.disk ? [`disk ${Math.round(fullPercent(node.disk))}%`] : []),
    ].join(" · ");
    return `<button class="cell ${nodeLevel(node)}${node.ready ? "" : " down"}" data-action="go"
      data-go='${escapeHtml(JSON.stringify({ page: "cluster", cluster, tab: "nodes", open: node.name }))}'
      title="${escapeHtml(tip)}" aria-label="${escapeHtml(tip)}"></button>`;
  });
  return `<div class="nodes"><span class="label">Nodes</span><span class="cells">${cells.join("")}</span><span class="ready">${ready}/${nodes.length}</span></div>`;
}

function nsColumns(first) {
  return `<div class="cols ns-grid"><span></span><span class="label l">Namespace</span><span class="label">${first}</span><span class="label">CPU</span><span class="label">Mem</span><span></span></div>`;
}

function nsTotals(ns) {
  const pods = ns.pods ?? [];
  let mc = 0;
  let mem = 0;
  // By claim: pods can share one.
  const claims = new Map();
  for (const pod of pods) {
    mc += pod.usage?.cpu_millicores ?? 0;
    mem += pod.usage?.memory_bytes ?? 0;
    for (const volume of pod.volumes ?? []) {
      claims.set(volume.claim, volume.usage?.used_bytes ?? null);
    }
  }
  const known = [...claims.values()].filter((used) => used !== null);
  const disk = known.length > 0 ? known.reduce((sum, used) => sum + used, 0) : null;
  const running = pods.filter((p) => p.status === "Running").length;
  return { count: pods.length, running, mc, mem, disk, hasVolumes: claims.size > 0 };
}

function nsRow(cluster, ns, readyColumn) {
  const t = nsTotals(ns);
  const restarting = (ns.pods ?? []).filter((p) => recentlyRestarted(podKey(cluster, ns.name, p.name))).length;
  const tag = restarting > 0 ? `<span class="tag warn" title="${restarting} restarted in the last hour">↻ ${restarting}</span>` : "";
  const first = readyColumn ? `${t.running}/${t.count}` : String(t.count);
  return `<button class="row ns-grid" data-action="namespace" data-cluster="${escapeHtml(cluster)}" data-namespace="${escapeHtml(ns.name)}">
    ${dot(ns.pods || hasResources(ns) ? namespaceLevel(cluster, ns) : "idle")}
    <span class="name">${escapeHtml(ns.name)}${tag}</span>
    <span class="r num">${ns.pods ? first : "–"}</span><span class="r num">${cores(t.mc)}</span><span class="r num">${bytesShort(t.mem)}</span>${ICONS.chev}</button>`;
}

function hostCard(server) {
  const name = server.name;
  const head = `<div class="card-top">${dot(hostLevel(name))}<b data-rename="${escapeHtml(name)}">${escapeHtml(displayName(name))}</b>
    <span class="ctx">${escapeHtml(`${server.user}@${server.host}`)}</span>
    <span class="grow"></span>${moreButton("menu-host", `data-host="${escapeHtml(name)}"`)}</div>`;
  const error = errorOf(name);
  if (error) {
    return `<div class="card">${head}<p class="err">${escapeHtml(error)}</p></div>`;
  }
  const m = metricsOf(name);
  if (!m) {
    return `<div class="card">${head}<p class="wait">Waiting for the first poll…</p></div>`;
  }
  const stat = (label, pct) => `<div class="hs"><div class="hs-top"><span class="label">${label}</span><span class="num">${percentText(pct)}%</span></div>${micro(pct)}</div>`;
  const net = m.net
    ? `<div class="net"><span class="label">Net</span><span class="num">↑ ${rate(m.net.tx_bytes_per_sec)}</span><span class="num">↓ ${rate(m.net.rx_bytes_per_sec)}</span></div>`
    : "";
  return `<div class="card">${head}
    <div class="host-stats">${stat("CPU", m.cpu_percent)}${stat("MEM", m.memory_percent)}${stat("DISK", m.disk_percent)}</div>${net}</div>`;
}

// ── Cluster ─────────────────────────────────────

export function clusterTop(nav) {
  const server = serverConfig(nav.cluster);
  const metrics = metricsOf(nav.cluster);
  const nodes = metrics && hasCapacity(metrics) ? ` · ${metrics.nodes.length} nodes` : "";
  return subTop({
    title: displayName(nav.cluster),
    sub: `${server?.context ?? ""}${nodes}`,
    rename: nav.cluster,
    action: moreButton("menu-cluster", `data-cluster="${escapeHtml(nav.cluster)}"`),
  });
}

export function clusterPage(nav) {
  const name = nav.cluster;
  const error = errorOf(name);
  if (error) {
    return `<div class="card"><p class="err big">${escapeHtml(error)}</p>
      <div class="actions pad">${needsLogin(name) ? loginButton(name) : ""}<button class="pill" data-action="copy" data-text="${escapeHtml(error)}">Copy error</button></div></div>`;
  }
  const metrics = metricsOf(name);
  if (!metrics) {
    return `<div class="card"><p class="wait">Waiting for the first poll…</p></div>`;
  }
  const term = (nav.filter ?? "").trim().toLowerCase();
  if (!hasCapacity(metrics)) {
    const filteredNs = term
      ? metrics.namespaces.filter((ns) => ns.name.toLowerCase().includes(term))
      : metrics.namespaces;
    return `<div class="card"><p class="wait">No access to nodes: showing namespaces only.</p></div>
      ${namespaceList(name, filteredNs, term)}`;
  }
  const nodesTab = nav.tab !== "namespaces";
  const filteredNodes = term
    ? metrics.nodes.filter((n) => matchesNode(n, term))
    : metrics.nodes;
  const filteredNs = term
    ? metrics.namespaces.filter((ns) => ns.name.toLowerCase().includes(term))
    : metrics.namespaces;
  const seg = `<div class="seg" role="group" aria-label="Cluster view">
    <button data-action="tab" data-tab="nodes" aria-pressed="${nodesTab}">Nodes <span class="n">${nodesTab ? filteredNodes.length : metrics.nodes.length}</span></button>
    <button data-action="tab" data-tab="namespaces" aria-pressed="${!nodesTab}">Namespaces <span class="n">${nodesTab ? metrics.namespaces.length : filteredNs.length}</span></button>
  </div>`;
  const body = nodesTab ? nodeList(name, filteredNodes, nav.open, term) : namespaceList(name, filteredNs, term);
  return `<div class="card"><div class="tele">${telemetry(name, metrics)}</div></div>${seg}${body}`;
}

function matchesNode(node, term) {
  return node.name.toLowerCase().includes(term)
    || node.roles.some((r) => r.toLowerCase().includes(term))
    || node.problems.some((p) => p.toLowerCase().includes(term))
    || (node.kubelet_version ?? "").toLowerCase().includes(term);
}

function telemetry(name, metrics) {
  const history = state.history.get(name) ?? { cpu: [], mem: [], disk: [] };
  const allocatable = allocatableOf(metrics.nodes);
  const req = metrics.requested;
  const rows = [
    ["CPU", metrics.cpu_percent, history.cpu, allocatable ? cpuCapacity(metrics.cpu_millicores, allocatable.cpu) : cores(metrics.cpu_millicores), req?.cpu_percent],
    ["MEM", metrics.memory_percent, history.mem, allocatable ? capacity(metrics.memory_bytes, allocatable.mem) : bytesShort(metrics.memory_bytes), req?.memory_percent],
    ["DISK", metrics.disk_percent, history.disk, metrics.disk.capacity_bytes > 0 ? capacity(metrics.disk.used_bytes, metrics.disk.capacity_bytes) : "no stats", null],
  ];
  return rows.map(([label, pct, series, caption, requested]) => {
    const color = level(pct) === "ok" ? "" : ` style="color:${LEVEL_COLOR[level(pct)]}"`;
    const reqLine = requested == null ? "" : `<span>${Math.round(requested)}% requested</span>`;
    return `<div class="t-row"><span class="label">${label}</span>${spark(series, pct, `${label}`)}
      <span class="t-val"><b${color}>${percentText(pct)}%</b><span>${caption}</span>${reqLine}</span></div>`;
  }).join("");
}

function nodeList(cluster, nodes, open, term = "") {
  if (nodes.length === 0 && term) {
    return `<div class="card"><p class="wait">No nodes match “${escapeHtml(term)}”.</p></div>`;
  }
  const rows = nodes.map((node) => {
    const expanded = open === node.name;
    const u = node.usage;
    const pods = podsOnNode(cluster, node.name).length;
    return `<div class="item"><button class="row node-grid" data-action="toggle" data-key="${escapeHtml(node.name)}" aria-expanded="${expanded}">
      ${dot(nodeLevel(node))}<span class="name m" title="${escapeHtml(node.name)}">${escapeHtml(middle(node.name, 19))}</span>
      ${microCell(u?.cpu_percent)}${microCell(u?.memory_percent)}${microCell(node.disk && fullPercent(node.disk))}
      <span class="r num">${pods}</span></button>${expanded ? nodeDetail(cluster, node) : ""}</div>`;
  });
  return `<div class="card"><div class="list lead">
    <div class="cols node-grid"><span></span><span class="label l">Node</span><span class="label">CPU</span><span class="label">Mem</span><span class="label">Disk</span><span class="label">Pods</span></div>
    ${rows.join("")}</div></div>`;
}

/** Watched pods scheduled on `node`, as "namespace/pod", with how full their volumes are. */
function podsOnNode(cluster, node) {
  const metrics = metricsOf(cluster);
  const pods = [];
  for (const ns of metrics?.namespaces ?? []) {
    for (const pod of ns.pods ?? []) {
      if (pod.node === node) {
        const disk = podDiskPercent(pod);
        pods.push(`${ns.name}/${pod.name}${disk === null ? "" : ` ·\u00a0disk\u00a0${percentText(disk)}%`}`);
      }
    }
  }
  return pods;
}

function nodeDetail(cluster, node) {
  const chips = [
    `<span class="chip ${node.ready ? "ok" : "bad"}">${node.ready ? "Ready" : "Not ready"}</span>`,
    ...node.problems.map((p) => `<span class="chip bad">${escapeHtml(p)}</span>`),
    node.unschedulable ? '<span class="chip">Cordoned</span>' : "",
    ...node.roles.map((r) => `<span class="chip">${escapeHtml(r)}</span>`),
    node.kubelet_version ? `<span class="chip">${escapeHtml(node.kubelet_version)}</span>` : "",
  ].join("");
  const u = node.usage;
  const bars = usageBars(u, node.disk && fullPercent(node.disk), "node");
  const alloc = node.allocatable
    ? `${cores(node.allocatable.cpu_millicores)} · ${bytesShort(node.allocatable.memory_bytes)}`
    : "not reported";
  const usedLine = u ? `<dt>In use</dt><dd>${cores(u.cpu_millicores)} · ${bytesShort(u.memory_bytes)}</dd>` : "";
  const diskLine = `<dt>Disk</dt><dd>${diskText(node.disk)}</dd>`;
  const pods = podsOnNode(cluster, node.name);
  const podList = pods.length > 0 ? pods.map(escapeHtml).join("<br>") : "none in watched namespaces";
  return `<div class="detail"><div class="chips">${chips}</div>${bars}
    <dl class="kv"><dt>Allocatable</dt><dd>${alloc}</dd>${usedLine}${diskLine}<dt>Your pods</dt><dd>${podList}</dd></dl></div>`;
}

/** The bars of an opened node or pod; `disk` is null when it has none to show. */
function usageBars(usage, disk, what) {
  const sampled = usage ? `${bar("CPU", usage.cpu_percent)}${bar("MEM", usage.memory_percent)}` : "";
  const diskBar = disk == null ? "" : bar("DISK", disk);
  const missing = usage ? "" : `<p class="wait inline">No metrics sample for this ${what} yet.</p>`;
  const bars = sampled || diskBar ? `<div class="bars">${sampled}${diskBar}</div>` : "";
  return `${missing}${bars}`;
}

function namespaceList(cluster, namespaces, term = "") {
  const metrics = metricsOf(cluster);
  const listForbidden = Boolean(metrics?.namespace_list_forbidden);
  const emptyText = term
    ? `No namespaces match “${escapeHtml(term)}”.`
    : listForbidden
      ? "Cannot list namespaces (403); add namespaces manually."
      : "No accessible namespaces found.";
  const card = namespaces.length > 0
    ? `<div class="card"><div class="list lead">${nsColumns("Ready")}${namespaces.map((ns) => nsRow(cluster, ns, true)).join("")}</div></div>`
    : `<div class="card"><p class="wait">${emptyText}</p></div>`;
  const unfilteredCount = metrics?.namespaces?.length ?? 0;
  const showManualAdd = !isAutoDiscover(cluster) || listForbidden || unfilteredCount === 0;
  const footer = showManualAdd
    ? `<button class="ghost" data-action="watch" data-cluster="${escapeHtml(cluster)}">+ Watch another namespace</button>`
    : '<p class="hint auto-note">Auto-discovering all allowed namespaces</p>';
  return `${card}${footer}`;
}

// ── Namespace ───────────────────────────────────

export function namespaceTop(nav) {
  return subTop({
    title: nav.namespace,
    sub: `${displayName(nav.cluster)} · namespace`,
    action: moreButton("menu-namespace", `data-cluster="${escapeHtml(nav.cluster)}" data-namespace="${escapeHtml(nav.namespace)}"`),
  });
}

export function namespacePage(nav) {
  const metrics = metricsOf(nav.cluster);
  const ns = metrics?.namespaces.find((n) => n.name === nav.namespace);
  const error = errorOf(nav.cluster);
  if (error) {
    const login = needsLogin(nav.cluster) ? `<div class="actions pad">${loginButton(nav.cluster)}</div>` : "";
    return `<div class="card"><p class="err big">${escapeHtml(error)}</p>${login}</div>`;
  }
  if (!ns) {
    return `<div class="card"><p class="wait">Waiting for the first poll…</p></div>`;
  }
  const t = nsTotals(ns);
  const restarting = (ns.pods ?? []).filter((p) => recentlyRestarted(podKey(nav.cluster, ns.name, p.name))).length;
  const summary = `<div class="card summary">
    <div><span class="label">Running</span><b>${t.running}</b></div>
    <div><span class="label">Restarts</span><b class="${restarting ? "warn" : ""}">${restarting}</b></div>
    <div><span class="label">CPU</span><b>${cores(t.mc)}</b></div>
    <div><span class="label">Mem</span><b>${bytesShort(t.mem)}</b></div>
    ${t.hasVolumes ? `<div><span class="label">Disk</span><b>${t.disk === null ? "–" : bytesShort(t.disk)}</b></div>` : ""}
  </div>`;
  const stale = ns.stale ? '<p class="note">Pods could not be listed this poll; showing the last list.</p>' : "";
  const withRes = hasResources(ns);
  const defaultToRes = ns.pods === null && withRes && nav.tab !== "pods";
  const resourcesTab = withRes && (nav.tab === "resources" || defaultToRes);
  const podsCount = ns.pods === null ? "–" : String(t.count);
  const seg = withRes
    ? `<div class="seg" role="group" aria-label="Namespace view">
        <button data-action="tab" data-tab="pods" aria-pressed="${!resourcesTab}">Pods <span class="n">${podsCount}</span></button>
        <button data-action="tab" data-tab="resources" aria-pressed="${resourcesTab}">Resources <span class="n">${resourceCount(ns)}</span></button>
      </div>`
    : "";
  const term = (nav.filter ?? "").trim().toLowerCase();
  const hidden = hiddenOf(nav.cluster, nav.namespace).length;
  const hiddenButton = hidden > 0
    ? `<button class="ghost" data-action="hidden" data-cluster="${escapeHtml(nav.cluster)}" data-namespace="${escapeHtml(nav.namespace)}">${hidden} hidden ${hidden === 1 ? "workload" : "workloads"}</button>`
    : "";
  if (resourcesTab) {
    return `${summary}${seg}${resourcesView(ns.resources, term)}${hiddenButton}`;
  }
  const filteredPods = Array.isArray(ns.pods) && term
    ? ns.pods.filter((p) => matchesPod(p, term))
    : ns.pods;
  const groups = workloads(filteredPods);
  const emptyPods = ns.pods === null
    ? "Pods could not be listed in this namespace."
    : term
      ? `No pods match “${escapeHtml(term)}”.`
      : "No pods to show in this namespace.";
  const body = groups.length > 0
    ? groups.map((group) => workloadCard(nav, group, t.hasVolumes)).join("")
    : `<div class="card"><p class="wait">${emptyPods}</p></div>`;
  return `${summary}${seg}${stale}${body}${hiddenButton}`;
}

function matchesPod(pod, term) {
  return pod.name.toLowerCase().includes(term)
    || pod.workload.name.toLowerCase().includes(term)
    || pod.workload.kind.toLowerCase().includes(term)
    || (pod.status ?? "").toLowerCase().includes(term)
    || (pod.node ?? "").toLowerCase().includes(term);
}

function resourcesView(res, term = "") {
  const match = (s) => !term || s.toLowerCase().includes(term);
  const wlList = (res.workloads ?? []).filter((w) => match(w.name) || match(w.kind));
  const svcList = (res.services ?? []).filter((s) => match(s.name) || match(s.kind));
  const pvcList = (res.pvcs ?? []).filter((p) => match(p.name) || match(p.phase));
  const parts = [];
  if (wlList.length > 0) {
    const rows = wlList.map((w) => {
      const lvl = workloadLevel(w);
      const status = w.kind === "CronJob"
        ? (w.suspended ? "suspended" : `${w.ready} active`)
        : `${w.ready}/${w.desired}`;
      const tone = lvl === "ok" ? "" : ` ${lvl}`;
      return `<div class="row static res-wl-grid">${dot(lvl)}<span class="kind" title="${escapeHtml(w.kind)}">${escapeHtml(kindBadge(w.kind))}</span>
        <span class="name m" title="${escapeHtml(w.name)}">${escapeHtml(w.name)}</span>
        <span class="r num${tone}">${escapeHtml(status)}</span></div>`;
    });
    parts.push(
      sectionLabel("Workloads", wlList.length),
      `<div class="card"><div class="list lead">${rows.join("")}</div></div>`,
    );
  }
  if (svcList.length > 0) {
    const rows = svcList.map((svc) => {
      const ports = svc.ports?.length ? svc.ports.slice(0, 2).join(", ") : "–";
      const allPorts = svc.ports?.join(", ") ?? "";
      return `<div class="row static res-svc-grid"><span class="name m" title="${escapeHtml(svc.name)}">${escapeHtml(svc.name)}</span>
        <span class="chip">${escapeHtml(svc.kind)}</span>
        <span class="r num" title="${escapeHtml(allPorts)}">${escapeHtml(ports)}</span></div>`;
    });
    parts.push(
      sectionLabel("Services", svcList.length),
      `<div class="card"><div class="list lead">${rows.join("")}</div></div>`,
    );
  }
  if (pvcList.length > 0) {
    const rows = pvcList.map((pvc) => {
      const lvl = pvcLevel(pvc);
      const tone = lvl === "ok" ? "" : ` ${lvl}`;
      return `<div class="row static res-pvc-grid">${dot(lvl)}<span class="name m" title="${escapeHtml(pvc.name)}">${escapeHtml(pvc.name)}</span>
        <span class="r num">${escapeHtml(pvc.capacity ?? "–")}</span>
        ${percentCell(pvc.usage ? fullPercent(pvc.usage) : null, diskText(pvc.usage))}
        <span class="r num${tone}">${escapeHtml(pvc.phase)}</span></div>`;
    });
    parts.push(
      sectionLabel("Volumes", pvcList.length),
      `<div class="card"><div class="list lead">${rows.join("")}</div></div>`,
    );
  }
  if (res.configmaps != null && !term) {
    parts.push(`<div class="card"><div class="srow"><span class="label">ConfigMaps</span><span class="num">${res.configmaps}</span></div></div>`);
  }
  if (parts.length === 0 && term) {
    return `<div class="card"><p class="wait">No resources match “${escapeHtml(term)}”.</p></div>`;
  }
  return parts.join("");
}

/** One workload's pods. `disk` adds the volume column, for the whole namespace at once so cards line up. */
function workloadCard(nav, group, disk) {
  const running = group.pods.filter((p) => p.status === "Running").length;
  const short = group.kind === "CronJob" || group.kind === "Job";
  const worst = group.pods.reduce(
    (w, p) => (podLevel(nav.cluster, nav.namespace, p) === "ok" ? w : "warn"),
    "ok",
  );
  const ready = short ? `${running} running` : `${running}/${group.pods.length}`;
  const rows = group.pods.map((pod) => podRow(nav, group, pod, disk)).join("");
  return `<div class="card"><div class="wl-top"><span class="kind" title="${escapeHtml(group.kind)}">${escapeHtml(kindBadge(group.kind))}</span>
    <b>${escapeHtml(group.name)}</b><span class="ready ${worst === "ok" ? "" : "warn"}">${ready}</span></div>
    <div class="list">${disk ? POD_COLUMNS : ""}${rows}</div></div>`;
}

const POD_COLUMNS = `<div class="cols pod-grid disk"><span></span><span class="label l">Pod</span><span class="label">Age</span><span class="label">CPU</span><span class="label">Mem</span><span class="label">Disk</span></div>`;

/** A cron job's pods are named <cron job>-<run>-<suffix>; the run reads better. */
function podLabel(group, pod) {
  if (group.kind === "CronJob") {
    const parts = pod.name.split("-");
    if (parts.length >= 2) {
      return `run ${parts[parts.length - 2]}`;
    }
  }
  return pod.name;
}

/** Every volume of `pod` with its usage, one per line. */
function volumeLines(pod) {
  return (pod.volumes ?? []).map((v) => `${v.claim}: ${diskText(v.usage)}`);
}

function podRow(nav, group, pod, disk) {
  const expanded = nav.open === pod.name;
  const lvl = pod.status === "Succeeded" ? "idle" : podLevel(nav.cluster, nav.namespace, pod);
  const restarts = pod.restart_count > 0 ? `<span class="tag ${recentlyRestarted(podKey(nav.cluster, nav.namespace, pod.name)) ? "warn" : ""}">${pod.restart_count}×</span>` : "";
  return `<div class="item"><button class="row pod-grid${disk ? " disk" : ""}" data-action="toggle" data-key="${escapeHtml(pod.name)}" aria-expanded="${expanded}">
    ${dot(lvl)}<span class="name m" title="${escapeHtml(pod.name)}">${escapeHtml(middle(podLabel(group, pod), restarts ? 18 : 22))}${restarts}</span>
    <span class="age">${age(pod.start_time)}</span>
    <span class="r num">${pod.usage ? cores(pod.usage.cpu_millicores) : "–"}</span>
    <span class="r num">${pod.usage ? bytesShort(pod.usage.memory_bytes) : "–"}</span>
    ${disk ? percentCell(podDiskPercent(pod), volumeLines(pod).join("\n") || "no volumes") : ""}</button>
    ${expanded ? podDetail(nav, pod) : ""}</div>`;
}

function podDetail(nav, pod) {
  const u = pod.usage;
  const bars = usageBars(u, podDiskPercent(pod), "pod");
  const volumes = volumeLines(pod);
  const rows = [
    u ? `<dt>CPU</dt><dd>${ofCeiling(u.cpu_millicores, u.ceiling.cpu, cores)}</dd>` : "",
    u ? `<dt>Memory</dt><dd>${ofCeiling(u.memory_bytes, u.ceiling.memory, bytesShort)}</dd>` : "",
    `<dt>Status</dt><dd>${escapeHtml(pod.status ?? "unknown")}${pod.restart_count ? ` · ${pod.restart_count} restarts` : ""}</dd>`,
    pod.node ? `<dt>Node</dt><dd>${escapeHtml(pod.node)}</dd>` : "<dt>Node</dt><dd>not scheduled</dd>",
    volumes.length > 0 ? `<dt>${volumes.length === 1 ? "Volume" : "Volumes"}</dt><dd>${volumes.map(escapeHtml).join("<br>")}</dd>` : "",
    pod.net ? `<dt>Network</dt><dd>↑ ${rate(pod.net.tx_bytes_per_sec)} · ↓ ${rate(pod.net.rx_bytes_per_sec)}</dd>` : "",
    `<dt>Pod</dt><dd>${escapeHtml(pod.name)}</dd>`,
  ].join("");
  const event = pod.last_event ? `<div class="event">● ${escapeHtml(pod.last_event)}</div>` : "";
  const ids = `data-cluster="${escapeHtml(nav.cluster)}" data-namespace="${escapeHtml(nav.namespace)}"`;
  const hasPrevious = pod.restart_count > 0 || pod.status === "CrashLoopBackOff";
  const prevBtn = hasPrevious
    ? `<button class="pill" data-action="logs" ${ids} data-pod="${escapeHtml(pod.name)}" data-previous="true">Prev logs</button>`
    : "";
  return `<div class="detail">${bars}<dl class="kv">${rows}</dl>${event}
    <div class="actions">
      <button class="pill primary" data-action="logs" ${ids} data-pod="${escapeHtml(pod.name)}">Logs</button>
      ${prevBtn}
      <button class="pill" data-action="hide" ${ids} data-kind="${escapeHtml(pod.workload.kind)}" data-workload="${escapeHtml(pod.workload.name)}">Hide ${escapeHtml(pod.workload.kind.toLowerCase())}</button>
    </div></div>`;
}
