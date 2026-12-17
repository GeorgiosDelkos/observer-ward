// The add and edit pages. Unlike the data pages they own their DOM while
// open: a metrics update must not re-render a half-filled form.

import { escapeHtml } from "./format.js";
import { formFooter, formKit, toggle } from "./form-kit.js";
import { clusters, isAutoDiscover, serverConfig } from "./model.js";
import { clusterServer, hostServer, slashError } from "./validate.js";

const { invoke } = window.__TAURI__.core;

// ── Shared fields ───────────────────────────────

function textInput(id, { value = "", placeholder = "", list = "" } = {}) {
  return `<input id="${id}" type="text" value="${escapeHtml(value)}" placeholder="${escapeHtml(placeholder)}"${list ? ` list="${list}"` : ""} autocomplete="off" spellcheck="false">`;
}

function field(id, label, options) {
  return `<div class="field"><label for="${id}">${label}</label>${textInput(id, options)}</div>`;
}

/** A path field with a file picker, `browse` naming which one. */
function pathField(id, label, browse, options) {
  return `<div class="field"><label for="${id}">${label}</label>
    <div class="with-button">${textInput(id, options)}
    <button type="button" class="pill" data-browse="${browse}">Browse</button></div></div>`;
}

function clusterFields({ kubeconfig, context } = {}) {
  return `${pathField("f-kubeconfig", "Kubeconfig", "kubeconfig", { value: kubeconfig ?? "", placeholder: "~/.kube/config" })}
    ${field("f-context", "Context", { value: context ?? "", placeholder: "prod-ctx", list: "f-contexts" })}
    <datalist id="f-contexts"></datalist>`;
}

function autoDiscoverField(checked = false) {
  return `<div class="srow"><label for="f-auto-discover">Auto-discover allowed namespaces</label>${toggle("f-auto-discover", checked)}</div>`;
}

const NAMESPACE_FIELD = `<div class="field" id="f-ns-field"><label for="f-ns-filter">Namespaces <span class="hint" id="f-ns-count"></span></label>
  ${textInput("f-ns-filter", { placeholder: "Filter, or type one and press Enter" })}
  <div class="ns-chips" id="f-ns-chips"></div>
  <span class="hint" id="f-ns-state"></span></div>`;

function hostFields({ host, port, user, key_path: keyPath } = {}) {
  return `<div class="field split">
      <div><label for="f-host">Host</label>${textInput("f-host", { value: host ?? "", placeholder: "10.0.1.50" })}</div>
      <div class="port"><label for="f-port">Port</label><input id="f-port" type="number" value="${escapeHtml(port ?? 22)}" min="1" max="65535"></div>
    </div>
    ${field("f-user", "User", { value: user ?? "", placeholder: "deploy" })}
    ${pathField("f-key", "Private key", "key", { value: keyPath ?? "", placeholder: "~/.ssh/id_ed25519 (optional; uses ssh-agent)" })}`;
}

// ── Shared behaviour ────────────────────────────

/** Numbers async loads: each call starts one and returns whether it is still the latest. */
function latest() {
  let count = 0;
  return () => {
    count += 1;
    const mine = count;
    return () => mine === count;
  };
}

/** Let the user pick a file for `input`; the path, or null when none was picked. */
async function browse(kit, command, input) {
  kit.showError("");
  const buttons = kit.el.querySelectorAll("[data-browse]");
  // One picker at a time: the backend's blur guard is per dialog.
  for (const b of buttons) {
    b.disabled = true;
  }
  try {
    const path = await invoke(command, { current: input.value.trim() || null });
    if (path) {
      input.value = path;
    }
    return path;
  } catch (err) {
    kit.showError(String(err));
    return null;
  } finally {
    for (const b of buttons) {
      b.disabled = false;
    }
  }
}

/** Save what `build` makes of the form with `command`, then hand over the new config. */
function saveWith(kit, build, command, args, onSaved) {
  kit.onSubmit(async () => {
    const { server, error } = build();
    if (error) {
      kit.showError(error);
      return;
    }
    onSaved(await invoke(command, { ...args, server }));
  });
}

/** Wire up the host fields; returns what they spell for a host called `name`. */
function hostForm(kit) {
  kit.el.querySelector('[data-browse="key"]').addEventListener("click", () => browse(kit, "pick_ssh_key", kit.$("f-key")));
  const value = (id) => kit.$(id).value.trim();
  return (name) => hostServer({
    name,
    host: value("f-host"),
    port: value("f-port"),
    user: value("f-user"),
    keyPath: value("f-key"),
  });
}

/**
 * Wire up the cluster fields: the kubeconfig's contexts, the namespaces of
 * the picked context as chips, and the auto-discover switch, when there is
 * one. The caller decides what a new kubeconfig or context means.
 *
 * - `selected`: namespaces picked from the start.
 * - `watched()`: namespaces shown as picked and locked.
 * - `onKubeconfig(path)`, `onContext()`: the user changed one.
 * - `onRender()`: the chips or the switch changed.
 */
function clusterForm(kit, { selected = [], watched = () => [], onKubeconfig, onContext, onRender = () => {} }) {
  const { $, el, showError } = kit;
  const kubeconfig = $("f-kubeconfig");
  const context = $("f-context");
  const autoDiscover = $("f-auto-discover");
  const filter = $("f-ns-filter");
  const picked = new Set(selected);
  const listing = latest();
  const inspecting = latest();
  let available = [];

  const path = () => kubeconfig.value.trim() || null;
  const discovering = () => Boolean(autoDiscover?.checked);

  function render() {
    const locked = new Set(watched());
    const term = filter.value.trim().toLowerCase();
    const chips = [...new Set([...available, ...picked])]
      .filter((name) => !term || name.toLowerCase().includes(term))
      .sort()
      .map((name) => {
        const on = locked.has(name) || picked.has(name);
        const title = locked.has(name) ? "Already watched" : on ? "Selected" : "Select";
        return `<button type="button" class="ns-chip" data-ns="${escapeHtml(name)}" aria-pressed="${on}"${locked.has(name) ? " disabled" : ""}
          title="${title}">${escapeHtml(name)}</button>`;
      });
    const empty = available.length > 0 ? "No match. Press Enter to add it." : "Type a namespace and press Enter.";
    $("f-ns-chips").innerHTML = chips.join("") || `<span class="hint">${empty}</span>`;
    $("f-ns-count").textContent = picked.size > 0 ? `${picked.size} selected` : "";
    $("f-ns-field").hidden = discovering();
    onRender();
    kit.resized();
  }

  /** Forget the namespaces of the context picked before. */
  function clear() {
    listing();
    available = [];
    picked.clear();
    $("f-ns-state").textContent = "";
  }

  /**
   * List the context's namespaces. Not while auto-discover is on: an
   * exec-auth plugin (such as OpenBao's kubectl-bao) must not open a browser
   * mid-form.
   */
  async function load() {
    const current = listing();
    const ctx = context.value.trim();
    available = [];
    render(); // what is picked, while the cluster answers
    let note = "";
    if (ctx && !discovering()) {
      $("f-ns-state").textContent = "Loading namespaces…";
      try {
        const names = await invoke("list_namespaces", { kubeconfig: path(), context: ctx });
        if (!current()) {
          return;
        }
        available = names;
      } catch (err) {
        if (!current()) {
          return;
        }
        note = "Could not list namespaces; type them instead.";
        console.warn("list_namespaces failed:", err);
      }
    }
    $("f-ns-state").textContent = note;
    render();
  }

  /** Offer the contexts of the kubeconfig at `file`; null when it cannot be read or was replaced. */
  async function inspect(file) {
    const current = inspecting();
    let summary;
    try {
      summary = await invoke("inspect_kubeconfig", { path: file });
    } catch (err) {
      // The default kubeconfig is tried unasked: having none is fine.
      if (current() && file) {
        showError(String(err));
      }
      return null;
    }
    if (!current()) {
      return null;
    }
    showError("");
    $("f-contexts").innerHTML = summary.contexts
      .map((name) => `<option value="${escapeHtml(name)}"></option>`)
      .join("");
    return summary;
  }

  /** Pick the namespace typed in the filter, if any. Returns why it cannot be one, or "". */
  function addTyped() {
    const name = filter.value.trim();
    const error = slashError("namespace name", name);
    if (name && !error) {
      picked.add(name);
      filter.value = "";
      render();
    }
    return error;
  }

  el.addEventListener("click", async (e) => {
    const chip = e.target.closest(".ns-chip");
    if (chip) {
      const name = chip.dataset.ns;
      if (!picked.delete(name)) {
        picked.add(name);
      }
      render();
    } else if (e.target.closest('[data-browse="kubeconfig"]')) {
      const file = await browse(kit, "pick_kubeconfig", kubeconfig);
      if (file) {
        onKubeconfig(file);
      }
    }
  });
  kubeconfig.addEventListener("change", () => onKubeconfig(path()));
  context.addEventListener("change", () => onContext());
  autoDiscover?.addEventListener("change", () => {
    render();
    if (!discovering() && available.length === 0) {
      load();
    }
  });
  filter.addEventListener("input", render);
  filter.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      showError(addTyped());
    }
  });

  return {
    kubeconfig,
    context,
    autoDiscover,
    filter,
    path,
    render,
    clear,
    load,
    inspect,
    /** What the fields spell for a cluster called `name`. */
    build(name) {
      const error = discovering() ? "" : addTyped();
      return error ? { error } : clusterServer({
        name,
        kubeconfig: path(),
        context: context.value.trim(),
        autoDiscover: autoDiscover?.checked,
        namespaces: [...picked],
      });
    },
  };
}

// ── Add ─────────────────────────────────────────

/**
 * Render the add page into `root`. `cluster`, when given, is an existing
 * cluster to watch another namespace of: its connection is fixed and only
 * namespaces are picked. `onSaved(config)` runs after a successful add.
 */
export function mountAdd(root, { cluster = null, onSaved, onResize }) {
  const fixed = cluster ? clusters().find((c) => c.name === cluster) : null;
  const kit = formKit(root, fixed ? watchHtml(fixed) : addHtml(), onResize);
  if (fixed) {
    const form = clusterForm(kit, { watched: () => names(fixed) });
    saveWith(kit, () => form.build(fixed.name), "add_server", {}, onSaved);
    form.load();
    form.filter.focus();
    return;
  }

  const { $, el } = kit;
  const name = $("f-name");
  let kind = "k8s";
  let execContexts = new Set();
  let autoDiscoverTouched = false;
  let nameTouched = false;

  /** The watched cluster with this connection, which the namespaces then join. */
  const existing = () => clusters().find(
    (c) => c.context === form.context.value.trim() && (c.kubeconfig ?? null) === form.path(),
  ) ?? null;

  const form = clusterForm(kit, {
    watched: () => names(existing()),
    onKubeconfig: loadContexts,
    onContext: contextChanged,
    onRender: () => {
      const known = existing();
      $("f-name-row").hidden = Boolean(known);
      $("f-target").textContent = known
        ? (known.auto_discover ? `Already auto-discovering ${known.name}` : `Adds to ${known.name}`)
        : "";
      $("f-auto-hint").hidden = !form.autoDiscover.checked;
      $("f-auto-hint").textContent = execContexts.has(form.context.value.trim())
        ? "Exec auth detected — all accessible namespaces, Prometheus, and allowed resources will be monitored automatically."
        : "All accessible namespaces, Prometheus, and allowed resources will be monitored automatically.";
    },
  });

  /** Suggest a name and auto-discover for the context, until the user sets them. */
  function contextChanged() {
    const ctx = form.context.value.trim();
    const exec = execContexts.has(ctx);
    if (!autoDiscoverTouched) {
      form.autoDiscover.checked = exec;
    }
    if (!nameTouched && !existing()) {
      name.value = exec && !ctx.includes("/") ? ctx : "";
    }
    form.clear();
    return form.load();
  }

  async function loadContexts(path) {
    const before = form.context.value;
    const summary = await form.inspect(path);
    if (!summary) {
      return;
    }
    execContexts = new Set(summary.exec_contexts ?? []);
    // Replace a context this kubeconfig does not define; keep one it does,
    // and one typed while it loaded.
    if (form.context.value === before && !summary.contexts.includes(form.context.value.trim())) {
      form.context.value = summary.current_context || summary.contexts[0] || "";
    }
    await contextChanged();
  }

  el.addEventListener("click", (e) => {
    const button = e.target.closest("[data-kind]");
    if (!button) {
      return;
    }
    kind = button.dataset.kind;
    for (const b of el.querySelectorAll("[data-kind]")) {
      b.setAttribute("aria-pressed", String(b === button));
    }
    $("f-k8s").hidden = kind !== "k8s";
    $("f-ssh").hidden = kind !== "ssh";
    kit.showError("");
  });
  form.autoDiscover.addEventListener("change", () => {
    autoDiscoverTouched = true;
  });
  name.addEventListener("input", () => {
    nameTouched = Boolean(name.value.trim());
  });

  const buildHost = hostForm(kit);
  const build = () => {
    const known = kind === "k8s" ? existing() : null;
    if (known) {
      return form.build(known.name);
    }
    const typed = (kind === "k8s" ? name : $("f-host-name")).value.trim();
    const error = slashError("name", typed);
    if (error) {
      return { error };
    }
    return kind === "k8s" ? form.build(typed) : buildHost(typed);
  };
  saveWith(kit, build, "add_server", {}, onSaved);

  form.render();
  loadContexts(null);
  name.focus();
}

/** The names of the namespaces `server` watches. */
const names = (server) => (server?.namespaces ?? []).map((ns) => ns.name);

function addHtml() {
  return `<form class="form" novalidate autocomplete="off">
    <div class="seg" role="group" aria-label="Source type">
      <button type="button" data-kind="k8s" aria-pressed="true">Kubernetes</button>
      <button type="button" data-kind="ssh" aria-pressed="false">SSH host</button>
    </div>
    <div id="f-k8s" class="card fields">
      <div id="f-name-row">${field("f-name", "Name", { placeholder: "prod" })}</div>
      ${clusterFields()}
      <p class="hint target" id="f-target"></p>
      ${autoDiscoverField()}
      <p class="hint target" id="f-auto-hint" hidden></p>
      ${NAMESPACE_FIELD}
    </div>
    <div id="f-ssh" class="card fields" hidden>
      ${field("f-host-name", "Name", { placeholder: "bastion" })}
      ${hostFields()}
    </div>
    ${formFooter("Add")}
  </form>`;
}

/** Only namespaces to pick; the connection is the watched cluster's. */
function watchHtml({ kubeconfig, context }) {
  return `<form class="form" novalidate autocomplete="off">
    <div class="card fields">
      <input type="hidden" id="f-kubeconfig" value="${escapeHtml(kubeconfig ?? "")}">
      <input type="hidden" id="f-context" value="${escapeHtml(context)}">
      ${NAMESPACE_FIELD}
    </div>
    ${formFooter("Watch namespaces")}
  </form>`;
}

// ── Edit ────────────────────────────────────────

/**
 * Render the edit form for an existing cluster or SSH host into `root`.
 * The backend keeps hidden workloads, `display_name`, and `prometheus`.
 */
export function mountEdit(root, { name, onSaved, onResize }) {
  const server = serverConfig(name);
  if (!server) {
    root.innerHTML = '<div class="card"><p class="err">Source not found.</p></div>';
    return;
  }
  const save = (kit, build) => saveWith(kit, () => build(name), "update_server", { originalName: name }, onSaved);
  if (server.type !== "k8s") {
    const kit = formKit(root, editHtml(hostFields(server)), onResize);
    save(kit, hostForm(kit));
    kit.$("f-host").focus();
    return;
  }

  const auto = isAutoDiscover(name);
  const kit = formKit(
    root,
    editHtml(`${clusterFields(server)}${autoDiscoverField(auto)}${NAMESPACE_FIELD}`),
    onResize,
  );
  const form = clusterForm(kit, {
    // With auto-discover the config's namespaces only hold hidden workloads,
    // not what to watch, so don't pre-select them if toggling off.
    selected: auto ? [] : names(server),
    onKubeconfig: (path) => {
      form.inspect(path);
      form.load();
    },
    onContext: () => form.load(),
  });
  save(kit, form.build);
  form.inspect(form.path());
  form.load();
  form.context.focus();
}

function editHtml(fields) {
  return `<form class="form" novalidate autocomplete="off">
    <div class="card fields">${fields}</div>
    ${formFooter("Save changes")}
  </form>`;
}
