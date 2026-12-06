// The add and settings pages. Unlike the data pages they own their DOM
// while open: a metrics update must not re-render a half-filled form.

import { downloadSize, escapeHtml } from "./format.js";
import { clusters, isAutoDiscover, serverConfig, updateProgressPercent } from "./model.js";

const { invoke } = window.__TAURI__.core;

const GRAFANA_CONN_NAME = "default";

// ── Add ─────────────────────────────────────────

/**
 * Render the add page into `root`. `cluster`, when given, is an existing
 * cluster to watch another namespace of: its connection is fixed and only
 * namespaces are picked. `onAdded(config)` runs after a successful add,
 * `onResize()` whenever the form's height may have changed.
 */
export function mountAdd(root, { cluster = null, onAdded, onResize }) {
  const fixed = cluster ? clusters().find((c) => c.name === cluster) : null;
  root.innerHTML = addHtml(fixed);
  // Listeners and lookups use the form this mount created, never `root`:
  // the page container is reused, so anything bound to it would outlive
  // the form, and a late async load would write into another page.
  const formEl = root.querySelector("form");
  const $ = (id) => formEl.querySelector(`#${id}`);

  const form = {
    kind: "k8s",
    available: [],
    selected: new Set(),
    execContexts: new Set(),
    autoDiscoverTouched: false,
    nameTouched: false,
    seq: 0,
  };

  const kubeconfig = $("f-kubeconfig");
  const context = $("f-context");
  const filter = $("f-ns-filter");
  const autoDiscover = $("f-auto-discover");
  const error = $("f-error");

  function isExecContext() {
    return form.execContexts.has(context.value.trim());
  }

  function syncAutoDiscover({ fromContextChange = false } = {}) {
    if (fixed || !autoDiscover) {
      return;
    }
    const ctx = context.value.trim();
    const exec = isExecContext();
    if (fromContextChange && !form.autoDiscoverTouched) {
      autoDiscover.checked = exec;
    }
    if (fromContextChange && !form.nameTouched && !existing()) {
      $("f-name").value = exec && ctx && !ctx.includes("/") ? ctx : "";
    }
    const enabled = autoDiscover.checked;
    $("f-ns-field").hidden = enabled;
    const hint = $("f-auto-hint");
    if (hint) {
      hint.hidden = !enabled;
      hint.textContent = enabled
        ? (exec
          ? "Exec auth detected — all accessible namespaces, Prometheus, and allowed resources will be monitored automatically."
          : "All accessible namespaces, Prometheus, and allowed resources will be monitored automatically.")
        : "";
    }
    onResize();
  }

  function showError(message) {
    error.textContent = message;
    error.hidden = !message;
    onResize();
  }

  function existing() {
    const path = kubeconfig.value.trim() || null;
    const ctx = context.value.trim();
    return clusters().find((c) => c.context === ctx && (c.kubeconfig ?? null) === path) ?? null;
  }

  function renderChips() {
    const known = existing();
    const watched = new Set(known?.namespaces.map((ns) => ns.name) ?? []);
    const term = filter.value.trim().toLowerCase();
    const names = new Set([...form.available, ...form.selected]);
    const chips = [...names]
      .filter((name) => !term || name.toLowerCase().includes(term))
      .sort()
      .map((name) => {
        const on = watched.has(name) || form.selected.has(name);
        const locked = watched.has(name);
        return `<button type="button" class="ns-chip" data-ns="${escapeHtml(name)}" aria-pressed="${on}"${locked ? " disabled" : ""}
          title="${locked ? "Already watched" : on ? "Selected" : "Select"}">${escapeHtml(name)}</button>`;
      });
    $("f-ns-chips").innerHTML = chips.length > 0
      ? chips.join("")
      : `<span class="hint">${form.available.length > 0 ? "No match. Press Enter to add it." : "Type a namespace and press Enter."}</span>`;
    const hint = $("f-target");
    if (hint && !fixed) {
      hint.textContent = known
        ? (known.auto_discover ? `Already auto-discovering ${known.name}` : `Adds to ${known.name}`)
        : "";
      $("f-name-row").hidden = Boolean(known);
    }
    $("f-ns-count").textContent = form.selected.size > 0 ? `${form.selected.size} selected` : "";
    onResize();
  }

  async function loadNamespaces() {
    form.seq += 1;
    const seq = form.seq;
    const ctx = context.value.trim();
    form.available = [];
    if (!ctx) {
      renderChips();
      return;
    }
    $("f-ns-state").textContent = "Loading namespaces…";
    try {
      const names = await invoke("list_namespaces", {
        kubeconfig: kubeconfig.value.trim() || null,
        context: ctx,
      });
      if (seq !== form.seq) {
        return;
      }
      form.available = names;
      $("f-ns-state").textContent = "";
    } catch (err) {
      if (seq !== form.seq) {
        return;
      }
      $("f-ns-state").textContent = "Could not list namespaces; type them instead.";
      console.warn("list_namespaces failed:", err);
    }
    renderChips();
  }

  async function loadContexts(path, { quiet }) {
    form.seq += 1;
    const seq = form.seq;
    let summary;
    try {
      summary = await invoke("inspect_kubeconfig", { path });
    } catch (err) {
      if (seq === form.seq && !quiet) {
        showError(String(err));
      }
      return;
    }
    if (seq !== form.seq) {
      return;
    }
    showError("");
    form.execContexts = new Set(summary.exec_contexts ?? []);
    form.available = [];
    form.selected.clear();
    $("f-ns-state").textContent = "";
    $("f-contexts").innerHTML = summary.contexts
      .map((name) => `<option value="${escapeHtml(name)}"></option>`)
      .join("");
    // Replace a context this kubeconfig does not define; keep one it does.
    if (!summary.contexts.includes(context.value.trim())) {
      context.value = summary.current_context || summary.contexts[0] || "";
    }
    syncAutoDiscover({ fromContextChange: true });
    // Skip probing the API while auto-discover is active so exec-auth plugins
    // (such as OpenBao / kubectl-bao) never pop open a browser mid-form.
    if (autoDiscover?.checked) {
      renderChips();
      return;
    }
    await loadNamespaces();
  }

  async function browse(command, input) {
    showError("");
    const buttons = formEl.querySelectorAll("[data-browse]");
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
      showError(String(err));
      return null;
    } finally {
      for (const b of buttons) {
        b.disabled = false;
      }
    }
  }

  function setKind(kind) {
    form.kind = kind;
    for (const b of formEl.querySelectorAll("[data-kind]")) {
      b.setAttribute("aria-pressed", String(b.dataset.kind === kind));
    }
    $("f-k8s").hidden = kind !== "k8s";
    $("f-ssh").hidden = kind !== "ssh";
    showError("");
  }

  function addTyped() {
    const name = filter.value.trim();
    if (!name) {
      return true;
    }
    if (name.includes("/")) {
      showError("A namespace name cannot contain '/'.");
      return false;
    }
    form.selected.add(name);
    filter.value = "";
    renderChips();
    return true;
  }

  formEl.addEventListener("click", async (e) => {
    const kindButton = e.target.closest("[data-kind]");
    if (kindButton) {
      setKind(kindButton.dataset.kind);
      return;
    }
    const chip = e.target.closest(".ns-chip");
    if (chip && !chip.disabled) {
      const name = chip.dataset.ns;
      if (form.selected.has(name)) {
        form.selected.delete(name);
      } else {
        form.selected.add(name);
      }
      renderChips();
      return;
    }
    const browseButton = e.target.closest("[data-browse]");
    if (browseButton?.dataset.browse === "kubeconfig") {
      const path = await browse("pick_kubeconfig", kubeconfig);
      if (path) {
        await loadContexts(path, { quiet: false });
      }
    } else if (browseButton?.dataset.browse === "key") {
      await browse("pick_ssh_key", $("f-key"));
    }
  });

  kubeconfig?.addEventListener("change", () => {
    const path = kubeconfig.value.trim() || null;
    loadContexts(path, { quiet: !path });
  });
  context?.addEventListener("change", () => {
    form.seq += 1;
    form.available = [];
    form.selected.clear();
    $("f-ns-state").textContent = "";
    syncAutoDiscover({ fromContextChange: true });
    if (autoDiscover?.checked) {
      renderChips();
    } else {
      loadNamespaces();
    }
  });
  autoDiscover?.addEventListener("change", () => {
    form.autoDiscoverTouched = true;
    syncAutoDiscover();
    if (!autoDiscover.checked && form.available.length === 0) {
      loadNamespaces();
    }
  });
  $("f-name")?.addEventListener("input", () => {
    form.nameTouched = Boolean($("f-name").value.trim());
  });
  filter.addEventListener("input", renderChips);
  filter.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      addTyped();
    }
  });

  formEl.addEventListener("submit", async (e) => {
    e.preventDefault();
    if (form.kind === "k8s" && !autoDiscover?.checked && filter.value.trim() && !addTyped()) {
      return;
    }
    const built = form.kind === "k8s" ? buildCluster() : buildHost();
    if (built.error) {
      showError(built.error);
      return;
    }
    const submit = $("f-submit");
    submit.disabled = true;
    try {
      const config = await invoke("add_server", { server: built.server });
      onAdded(config);
    } catch (err) {
      showError(String(err));
    } finally {
      submit.disabled = false;
    }
  });

  function buildCluster() {
    const ctx = context.value.trim();
    const known = existing();
    const name = known ? known.name : $("f-name").value.trim();
    if (!name) {
      return { error: "Give the cluster a name." };
    }
    if (name.includes("/")) {
      return { error: "A name cannot contain '/'." };
    }
    if (!ctx) {
      return { error: "Pick a context." };
    }
    const auto = !fixed && Boolean(autoDiscover?.checked);
    if (!auto && form.selected.size === 0) {
      return { error: "Pick at least one namespace to watch." };
    }
    const server = {
      type: "k8s",
      name,
      kubeconfig: kubeconfig.value.trim() || null,
      context: ctx,
      namespaces: auto ? [] : [...form.selected].map((ns) => ({ name: ns })),
    };
    if (!fixed) {
      server.auto_discover = auto;
    }
    return { server };
  }

  function buildHost() {
    const value = (id) => $(id).value.trim();
    const port = Number.parseInt(value("f-port"), 10);
    const missing = [["f-host-name", "a name"], ["f-host", "a host"], ["f-user", "a user"]]
      .find(([id]) => !value(id));
    if (missing) {
      return { error: `Fill in ${missing[1]}.` };
    }
    if (value("f-host-name").includes("/")) {
      return { error: "A name cannot contain '/'." };
    }
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      return { error: "The port must be between 1 and 65535." };
    }
    return {
      server: {
        type: "ssh",
        name: value("f-host-name"),
        host: value("f-host"),
        port,
        user: value("f-user"),
        key_path: value("f-key") || null,
      },
    };
  }

  if (fixed) {
    kubeconfig.value = fixed.kubeconfig ?? "";
    context.value = fixed.context;
    loadNamespaces();
  } else {
    // The default kubeconfig's contexts, quietly: having none is fine.
    loadContexts(null, { quiet: true });
  }
  setKind("k8s");
  renderChips();
  (fixed ? filter : $("f-name")).focus();
}

function addHtml(fixed) {
  const kindSwitch = fixed
    ? ""
    : `<div class="seg" role="group" aria-label="Source type">
        <button type="button" data-kind="k8s" aria-pressed="true">Kubernetes</button>
        <button type="button" data-kind="ssh" aria-pressed="false">SSH host</button>
      </div>`;
  const connection = fixed
    ? `<input type="hidden" id="f-kubeconfig"><input type="hidden" id="f-context"><datalist id="f-contexts"></datalist>`
    : `<div class="field" id="f-name-row"><label for="f-name">Name</label><input id="f-name" type="text" placeholder="prod" autocomplete="off" spellcheck="false"></div>
       <div class="field"><label for="f-kubeconfig">Kubeconfig</label>
         <div class="with-button"><input id="f-kubeconfig" type="text" placeholder="~/.kube/config" spellcheck="false">
         <button type="button" class="pill" data-browse="kubeconfig">Browse</button></div></div>
       <div class="field"><label for="f-context">Context</label>
         <input id="f-context" type="text" list="f-contexts" placeholder="prod-ctx" spellcheck="false"><datalist id="f-contexts"></datalist></div>
       <p class="hint target" id="f-target"></p>`;
  const autoToggle = fixed
    ? ""
    : `<div class="srow"><label for="f-auto-discover">Auto-discover allowed namespaces</label>
         <label class="toggle"><input type="checkbox" id="f-auto-discover"><span></span></label></div>
       <p class="hint target" id="f-auto-hint" hidden></p>`;
  return `<form class="form" novalidate autocomplete="off">
    ${kindSwitch}
    <div id="f-k8s" class="card fields">
      ${connection}
      ${autoToggle}
      <div class="field" id="f-ns-field"><label for="f-ns-filter">Namespaces <span class="hint" id="f-ns-count"></span></label>
        <input id="f-ns-filter" type="text" placeholder="Filter, or type one and press Enter" spellcheck="false">
        <div class="ns-chips" id="f-ns-chips"></div>
        <span class="hint" id="f-ns-state"></span></div>
    </div>
    <div id="f-ssh" class="card fields" hidden>
      <div class="field"><label for="f-host-name">Name</label><input id="f-host-name" type="text" placeholder="bastion" spellcheck="false"></div>
      <div class="field split">
        <div><label for="f-host">Host</label><input id="f-host" type="text" placeholder="10.0.1.50" spellcheck="false"></div>
        <div class="port"><label for="f-port">Port</label><input id="f-port" type="number" value="22" min="1" max="65535"></div>
      </div>
      <div class="field"><label for="f-user">User</label><input id="f-user" type="text" placeholder="deploy" spellcheck="false"></div>
      <div class="field"><label for="f-key">Private key</label>
        <div class="with-button"><input id="f-key" type="text" placeholder="~/.ssh/id_ed25519 (optional; uses ssh-agent)" spellcheck="false">
        <button type="button" class="pill" data-browse="key">Browse</button></div></div>
    </div>
    <p class="form-error" id="f-error" role="alert" hidden></p>
    <button type="submit" class="pill primary wide" id="f-submit">${fixed ? "Watch namespaces" : "Add"}</button>
  </form>`;
}

// ── Edit ────────────────────────────────────────

/**
 * Render the edit form for an existing cluster or SSH host into `root`.
 * Preserves hidden workloads, `display_name`, and `prometheus` on the backend.
 */
export function mountEdit(root, { name, onSaved, onResize }) {
  const existing = serverConfig(name);
  if (!existing) {
    root.innerHTML = '<div class="card"><p class="err">Source not found.</p></div>';
    return;
  }
  const isK8s = existing.type === "k8s";
  const initialAuto = isK8s && isAutoDiscover(existing.name);
  root.innerHTML = editHtml(existing, initialAuto);
  const formEl = root.querySelector("form");
  const $ = (id) => formEl.querySelector(`#${id}`);
  const error = $("e-error");

  function showError(message) {
    error.textContent = message;
    error.hidden = !message;
    onResize();
  }

  async function browse(command, input) {
    showError("");
    const buttons = formEl.querySelectorAll("[data-browse]");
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
      showError(String(err));
      return null;
    } finally {
      for (const b of buttons) {
        b.disabled = false;
      }
    }
  }

  if (isK8s) {
    const kubeconfig = $("e-kubeconfig");
    const context = $("e-context");
    const autoDiscover = $("e-auto-discover");
    const filter = $("e-ns-filter");
    const form = {
      available: [],
      // In auto-discover mode `existing.namespaces` holds hidden-workload slots,
      // not manually watched namespaces, so don't pre-select them if toggling off.
      selected: new Set(initialAuto ? [] : (existing.namespaces ?? []).map((ns) => ns.name)),
      ctxSeq: 0,
      nsSeq: 0,
    };

    function syncAuto() {
      const enabled = autoDiscover.checked;
      $("e-ns-field").hidden = enabled;
      if (formEl.isConnected) {
        onResize();
      }
    }

    function renderChips() {
      const term = filter.value.trim().toLowerCase();
      const names = new Set([...form.available, ...form.selected]);
      const chips = [...names]
        .filter((n) => !term || n.toLowerCase().includes(term))
        .sort()
        .map((n) => {
          const on = form.selected.has(n);
          return `<button type="button" class="ns-chip" data-ns="${escapeHtml(n)}" aria-pressed="${on}">${escapeHtml(n)}</button>`;
        });
      $("e-ns-chips").innerHTML = chips.length > 0
        ? chips.join("")
        : '<span class="hint">Type a namespace and press Enter.</span>';
      $("e-ns-count").textContent = form.selected.size > 0 ? `${form.selected.size} selected` : "";
      if (formEl.isConnected) {
        onResize();
      }
    }

    async function loadNamespaces() {
      form.nsSeq += 1;
      const seq = form.nsSeq;
      const ctx = context.value.trim();
      form.available = [];
      if (!ctx || autoDiscover.checked) {
        $("e-ns-state").textContent = "";
        renderChips();
        return;
      }
      $("e-ns-state").textContent = "Loading namespaces…";
      try {
        const names = await invoke("list_namespaces", {
          kubeconfig: kubeconfig.value.trim() || null,
          context: ctx,
        });
        if (seq !== form.nsSeq) {
          return;
        }
        form.available = names;
        $("e-ns-state").textContent = "";
      } catch {
        if (seq !== form.nsSeq) {
          return;
        }
        $("e-ns-state").textContent = "Could not list namespaces; type them instead.";
      }
      renderChips();
    }

    async function loadContexts(path) {
      form.ctxSeq += 1;
      const seq = form.ctxSeq;
      try {
        const summary = await invoke("inspect_kubeconfig", { path });
        if (seq !== form.ctxSeq) {
          return;
        }
        $("e-contexts").innerHTML = summary.contexts
          .map((c) => `<option value="${escapeHtml(c)}"></option>`)
          .join("");
      } catch (err) {
        if (seq === form.ctxSeq && path) {
          showError(String(err));
        }
      }
    }

    function addTyped() {
      const n = filter.value.trim();
      if (!n) {
        return true;
      }
      if (n.includes("/")) {
        showError("A namespace name cannot contain '/'.");
        return false;
      }
      form.selected.add(n);
      filter.value = "";
      renderChips();
      return true;
    }

    formEl.addEventListener("click", async (e) => {
      const chip = e.target.closest(".ns-chip");
      if (chip) {
        const n = chip.dataset.ns;
        if (form.selected.has(n)) {
          form.selected.delete(n);
        } else {
          form.selected.add(n);
        }
        renderChips();
        return;
      }
      if (e.target.closest('[data-browse="kubeconfig"]')) {
        const path = await browse("pick_kubeconfig", kubeconfig);
        if (path) {
          await loadContexts(path);
          await loadNamespaces();
        }
      }
    });

    kubeconfig.addEventListener("change", () => {
      const path = kubeconfig.value.trim() || null;
      loadContexts(path);
      loadNamespaces();
    });
    context.addEventListener("change", () => loadNamespaces());
    autoDiscover.addEventListener("change", () => {
      syncAuto();
      if (!autoDiscover.checked && form.available.length === 0) {
        loadNamespaces();
      }
    });
    filter.addEventListener("input", renderChips);
    filter.addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        addTyped();
      }
    });

    formEl.addEventListener("submit", async (e) => {
      e.preventDefault();
      showError("");
      if (!autoDiscover.checked && filter.value.trim() && !addTyped()) {
        return;
      }
      const ctx = context.value.trim();
      if (!ctx) {
        showError("Pick a context.");
        return;
      }
      const auto = autoDiscover.checked;
      if (!auto && form.selected.size === 0) {
        showError("Pick at least one namespace to watch.");
        return;
      }
      const submit = $("e-submit");
      submit.disabled = true;
      try {
        const config = await invoke("update_server", {
          originalName: existing.name,
          server: {
            type: "k8s",
            name: existing.name,
            kubeconfig: kubeconfig.value.trim() || null,
            context: ctx,
            auto_discover: auto,
            namespaces: auto ? [] : [...form.selected].map((ns) => ({ name: ns })),
          },
        });
        onSaved(config);
      } catch (err) {
        showError(String(err));
      } finally {
        submit.disabled = false;
      }
    });

    syncAuto();
    renderChips();
    loadContexts(existing.kubeconfig ?? null);
    if (!autoDiscover.checked) {
      loadNamespaces();
    }
    context.focus();
  } else {
    formEl.addEventListener("click", async (e) => {
      if (e.target.closest('[data-browse="key"]')) {
        await browse("pick_ssh_key", $("e-key"));
      }
    });

    formEl.addEventListener("submit", async (e) => {
      e.preventDefault();
      showError("");
      const val = (id) => $(id).value.trim();
      const port = Number.parseInt(val("e-port"), 10);
      if (!val("e-host") || !val("e-user")) {
        showError("Fill in host and user.");
        return;
      }
      if (!Number.isInteger(port) || port < 1 || port > 65535) {
        showError("The port must be between 1 and 65535.");
        return;
      }
      const submit = $("e-submit");
      submit.disabled = true;
      try {
        const config = await invoke("update_server", {
          originalName: existing.name,
          server: {
            type: "ssh",
            name: existing.name,
            host: val("e-host"),
            port,
            user: val("e-user"),
            key_path: val("e-key") || null,
          },
        });
        onSaved(config);
      } catch (err) {
        showError(String(err));
      } finally {
        submit.disabled = false;
      }
    });

    $("e-host").focus();
  }
}

function editHtml(server, initialAuto = false) {
  if (server.type === "k8s") {
    const checked = initialAuto ? " checked" : "";
    return `<form class="form" novalidate autocomplete="off">
      <div class="card fields">
        <div class="field"><label for="e-kubeconfig">Kubeconfig</label>
          <div class="with-button"><input id="e-kubeconfig" type="text" placeholder="~/.kube/config" value="${escapeHtml(server.kubeconfig ?? "")}" spellcheck="false">
          <button type="button" class="pill" data-browse="kubeconfig">Browse</button></div></div>
        <div class="field"><label for="e-context">Context</label>
          <input id="e-context" type="text" list="e-contexts" value="${escapeHtml(server.context ?? "")}" spellcheck="false"><datalist id="e-contexts"></datalist></div>
        <div class="srow"><label for="e-auto-discover">Auto-discover allowed namespaces</label>
          <label class="toggle"><input type="checkbox" id="e-auto-discover"${checked}><span></span></label></div>
        <div class="field" id="e-ns-field"><label for="e-ns-filter">Namespaces <span class="hint" id="e-ns-count"></span></label>
          <input id="e-ns-filter" type="text" placeholder="Filter, or type one and press Enter" spellcheck="false">
          <div class="ns-chips" id="e-ns-chips"></div>
          <span class="hint" id="e-ns-state"></span></div>
      </div>
      <p class="form-error" id="e-error" role="alert" hidden></p>
      <button type="submit" class="pill primary wide" id="e-submit">Save changes</button>
    </form>`;
  }
  return `<form class="form" novalidate autocomplete="off">
    <div class="card fields">
      <div class="field split">
        <div><label for="e-host">Host</label><input id="e-host" type="text" value="${escapeHtml(server.host ?? "")}" spellcheck="false"></div>
        <div class="port"><label for="e-port">Port</label><input id="e-port" type="number" value="${escapeHtml(String(server.port ?? 22))}" min="1" max="65535"></div>
      </div>
      <div class="field"><label for="e-user">User</label><input id="e-user" type="text" value="${escapeHtml(server.user ?? "")}" spellcheck="false"></div>
      <div class="field"><label for="e-key">Private key</label>
        <div class="with-button"><input id="e-key" type="text" placeholder="~/.ssh/id_ed25519 (optional; uses ssh-agent)" value="${escapeHtml(server.key_path ?? "")}" spellcheck="false">
        <button type="button" class="pill" data-browse="key">Browse</button></div></div>
    </div>
    <p class="form-error" id="e-error" role="alert" hidden></p>
    <button type="submit" class="pill primary wide" id="e-submit">Save changes</button>
  </form>`;
}

// ── Settings ────────────────────────────────────

/** Render the settings page into `root`; `onSaved()` runs after a save. */
export function mountSettings(root, { onSaved, onResize, initialUpdate = null }) {
  root.innerHTML = settingsHtml();
  // Everything is looked up in this form, which outlives a page change
  // only as a detached node: late loads then write nowhere.
  const formEl = root.querySelector("form");
  const $ = (id) => formEl.querySelector(`#${id}`);
  const error = $("s-error");
  const grafanaStatus = $("s-grafana-status");
  const updateFeedback = $("s-update-feedback");
  const updateStatus = $("s-update-status");
  const updateProgress = $("s-update-progress");
  const updateFill = $("s-update-fill");
  const checkBtn = $("s-check-update");
  const installBtn = $("s-install-update");
  const releaseBtn = $("s-release-notes");
  const versionLabel = $("s-version");
  let tokenStored = false;
  let clearPending = false;
  let updateSyncSeq = 0;
  let liveUpdateSeen = false;

  function setStatus(text, isError = false) {
    grafanaStatus.textContent = text;
    grafanaStatus.className = isError ? "form-error inline" : "hint inline";
    grafanaStatus.hidden = !text;
    if (formEl.isConnected) {
      onResize();
    }
  }

  function showUpdateError(message) {
    updateProgress.hidden = true;
    updateFill.classList.remove("indeterminate");
    updateFill.style.width = "0%";
    updateStatus.textContent = message;
    updateStatus.className = "form-error inline";
    updateStatus.hidden = false;
    updateFeedback.hidden = false;
    if (formEl.isConnected) {
      onResize();
    }
  }

  function syncUpdate(snapshot, { skipResize = false, fromEvent = false } = {}) {
    if (!formEl.isConnected || !snapshot) {
      return;
    }
    if (fromEvent) {
      liveUpdateSeen = true;
    }
    updateSyncSeq += 1;
    if (snapshot.current_version) {
      versionLabel.textContent = `v${snapshot.current_version}`;
    }
    const phase = snapshot.state ?? { status: "idle" };
    const status = phase.status;
    const installing = status === "downloading" || status === "installing" || status === "restarting";
    const busy = status === "checking" || installing;

    checkBtn.disabled = busy;
    checkBtn.hidden = installing;
    checkBtn.textContent = status === "checking" ? "Checking…" : "Check for updates";

    installBtn.hidden = status !== "available" && !installing;
    installBtn.disabled = installing;
    installBtn.textContent = status === "downloading"
      ? "Downloading…"
      : status === "installing"
        ? "Installing…"
        : status === "restarting"
          ? "Restarting…"
          : "Update & restart";

    const hasUrl = Boolean(phase.release_url) && (status === "available" || status === "error");
    releaseBtn.hidden = !hasUrl;
    if (hasUrl) {
      releaseBtn.dataset.url = phase.release_url;
      releaseBtn.textContent = status === "error" ? "Open GitHub Releases" : "Release notes";
    }

    if (status === "downloading") {
      const pct = updateProgressPercent(phase.downloaded, phase.total);
      updateProgress.hidden = false;
      updateFill.classList.toggle("indeterminate", pct == null);
      updateFill.style.width = `${pct ?? 28}%`;
      const detail = pct != null
        ? `${pct}% · ${downloadSize(phase.downloaded)} / ${downloadSize(phase.total)}`
        : phase.downloaded > 0
          ? downloadSize(phase.downloaded)
          : "starting…";
      updateStatus.textContent = `Downloading v${phase.version}… ${detail}`;
      updateStatus.className = "hint inline";
      updateStatus.hidden = false;
      updateFeedback.hidden = false;
    } else if (status === "installing") {
      updateProgress.hidden = false;
      updateFill.classList.add("indeterminate");
      updateFill.style.width = "36%";
      updateStatus.textContent = `Installing v${phase.version}… Replacing application bundle.`;
      updateStatus.className = "hint inline";
      updateStatus.hidden = false;
      updateFeedback.hidden = false;
    } else if (status === "restarting") {
      updateProgress.hidden = false;
      updateFill.classList.remove("indeterminate");
      updateFill.style.width = "100%";
      updateStatus.textContent = `Restarting into Observer Ward v${phase.version}…`;
      updateStatus.className = "hint inline";
      updateStatus.hidden = false;
      updateFeedback.hidden = false;
    } else {
      updateProgress.hidden = true;
      updateFill.classList.remove("indeterminate");
      updateFill.style.width = "0%";
      if (status === "checking") {
        updateStatus.textContent = "Checking GitHub Releases…";
        updateStatus.className = "hint inline";
        updateStatus.hidden = false;
        updateFeedback.hidden = false;
      } else if (status === "up_to_date") {
        updateStatus.textContent = "You’re on the latest version.";
        updateStatus.className = "hint inline";
        updateStatus.hidden = false;
        updateFeedback.hidden = false;
      } else if (status === "available") {
        const suffix = phase.pub_date ? ` (${phase.pub_date})` : "";
        updateStatus.textContent = `Version v${phase.version} is available${suffix}.`;
        updateStatus.className = "hint inline";
        updateStatus.hidden = false;
        updateFeedback.hidden = false;
      } else if (status === "error") {
        updateStatus.textContent = phase.message || "Update check failed.";
        updateStatus.className = "form-error inline";
        updateStatus.hidden = false;
        updateFeedback.hidden = false;
      } else {
        updateStatus.textContent = "";
        updateStatus.hidden = true;
        updateFeedback.hidden = true;
      }
    }
    if (!skipResize) {
      onResize();
    }
  }

  function syncTokenControls() {
    const activeToken = tokenStored && !clearPending;
    $("s-token").placeholder = activeToken ? "Stored · leave blank to keep" : "Service account token";
    $("s-clear-token").hidden = !activeToken;
    if (formEl.isConnected) {
      onResize();
    }
  }

  function parseWholeNumber(id) {
    const raw = $(id).value.trim();
    return /^\d+$/.test(raw) ? Number.parseInt(raw, 10) : Number.NaN;
  }

  formEl.addEventListener("click", async (e) => {
    const testBtn = e.target.closest("#s-test-grafana");
    if (testBtn) {
      const url = $("s-url").value.trim();
      if (!url) {
        setStatus("Enter a Grafana URL first.", true);
        return;
      }
      const typedToken = $("s-token").value.trim();
      if (clearPending && !typedToken) {
        setStatus("Token is marked for removal; enter a new token to test.", true);
        return;
      }
      testBtn.disabled = true;
      setStatus("Testing connection…");
      try {
        const count = await invoke("test_grafana_connection", {
          grafana: {
            name: GRAFANA_CONN_NAME,
            url,
            verify_tls: $("s-tls").checked,
            enabled: true,
          },
          token: typedToken || null,
        });
        setStatus(`Connected · ${count} active ${count === 1 ? "alert" : "alerts"}`);
      } catch (err) {
        setStatus(String(err), true);
      } finally {
        testBtn.disabled = false;
      }
      return;
    }

    const clearBtn = e.target.closest("#s-clear-token");
    if (clearBtn) {
      // Defer Keychain deletion until Save so cancelling out of Settings never
      // breaks live Grafana alert polling.
      clearPending = true;
      syncTokenControls();
      setStatus("Stored token will be removed when you Save.");
      return;
    }

    if (e.target.closest("#s-check-update")) {
      liveUpdateSeen = true;
      checkBtn.disabled = true;
      checkBtn.textContent = "Checking…";
      try {
        const snapshot = await invoke("check_for_updates");
        syncUpdate(snapshot, { fromEvent: true });
      } catch (err) {
        checkBtn.disabled = false;
        checkBtn.textContent = "Check for updates";
        showUpdateError(String(err));
      }
      return;
    }

    if (e.target.closest("#s-install-update")) {
      liveUpdateSeen = true;
      const beforeSeq = updateSyncSeq;
      installBtn.disabled = true;
      try {
        await invoke("install_update");
      } catch (err) {
        // Only apply a local fallback if the backend rejected before emitting
        // a new `update-status` event (e.g. `Busy` while another check ran).
        if (formEl.isConnected && updateSyncSeq === beforeSeq) {
          installBtn.disabled = false;
          showUpdateError(String(err));
        }
      }
      return;
    }

    const openReleaseBtn = e.target.closest("#s-release-notes");
    if (openReleaseBtn?.dataset.url) {
      invoke("open_url", { url: openReleaseBtn.dataset.url }).catch((err) => {
        showUpdateError(String(err));
      });
    }
  });

  // Bound before the slow loads below, so Enter never submits natively.
  formEl.addEventListener("submit", async (e) => {
    e.preventDefault();
    error.hidden = true;
    const fg = parseWholeNumber("s-fg");
    const bg = parseWholeNumber("s-bg");
    const warn = parseWholeNumber("s-warn");
    const crit = parseWholeNumber("s-crit");
    const fgOk = fg >= 5 && fg <= 120;
    const bgOk = bg >= 30 && bg <= 600;
    const warnOk = warn >= 1 && warn <= 98;
    const critOk = crit >= 2 && crit <= 99;
    const orderOk = !warnOk || !critOk || warn < crit;
    $("s-fg").classList.toggle("invalid", !fgOk);
    $("s-bg").classList.toggle("invalid", !bgOk);
    $("s-warn").classList.toggle("invalid", !warnOk || !orderOk);
    $("s-crit").classList.toggle("invalid", !critOk || !orderOk);
    if (!fgOk || !bgOk) {
      error.textContent = "Open refreshes every 5–120 s; hidden every 30–600 s.";
      error.hidden = false;
      onResize();
      return;
    }
    if (!warnOk || !critOk || !orderOk) {
      error.textContent = "Warn threshold (1–98%) must be lower than critical (2–99%).";
      error.hidden = false;
      onResize();
      return;
    }
    const url = $("s-url").value.trim();
    const settings = {
      foreground_poll_secs: fg,
      background_poll_secs: bg,
      warn_threshold: warn,
      crit_threshold: crit,
      terminal: $("s-terminal").value || "terminal",
      global_shortcut: $("s-shortcut").value.trim() || null,
      notifications_enabled: $("s-notify").checked,
      auto_check_updates: $("s-auto-update").checked,
      grafana: url
        ? { name: GRAFANA_CONN_NAME, url, verify_tls: $("s-tls").checked, enabled: $("s-grafana").checked }
        : null,
    };
    try {
      // The token first: if the Keychain refuses it, nothing is saved,
      // rather than a URL that then polls without a token.
      const token = $("s-token").value.trim();
      if (url && token) {
        await invoke("set_grafana_token", { name: GRAFANA_CONN_NAME, token });
        tokenStored = true;
        clearPending = false;
      }
      const config = await invoke("save_settings", { settings });
      if (((!url && tokenStored) || (clearPending && !token)) && tokenStored) {
        // Clearing Grafana or confirming Clear token removes the Keychain entry.
        await invoke("delete_grafana_token", { name: GRAFANA_CONN_NAME }).catch((err) => {
          console.warn("delete_grafana_token failed:", err);
        });
        tokenStored = false;
        clearPending = false;
      }
      await invoke($("s-login").checked ? "plugin:autostart|enable" : "plugin:autostart|disable");
      onSaved(config);
    } catch (err) {
      error.textContent = String(err);
      error.hidden = false;
      if (formEl.isConnected) {
        syncTokenControls();
        onResize();
      }
    }
  });

  loadSettings($, error).then((hasToken) => {
    tokenStored = hasToken;
    if (formEl.isConnected) {
      syncTokenControls();
    }
  });

  if (initialUpdate) {
    syncUpdate(initialUpdate, { skipResize: true });
  }
  invoke("get_update_status")
    .then((snapshot) => {
      if (!liveUpdateSeen) {
        syncUpdate(snapshot);
      }
    })
    .catch((err) => console.warn("get_update_status failed:", err));

  return {
    syncUpdate: (snapshot, opts = {}) => syncUpdate(snapshot, { ...opts, fromEvent: true }),
  };
}

/** Fill the settings form from the config, the Keychain and autostart. */
async function loadSettings($, error) {
  let hasToken = false;
  try {
    const config = await invoke("get_config");
    $("s-fg").value = config.foreground_poll_secs ?? 10;
    $("s-bg").value = config.background_poll_secs ?? 300;
    $("s-warn").value = config.warn_threshold ?? 60;
    $("s-crit").value = config.crit_threshold ?? 85;
    $("s-terminal").value = config.terminal ?? "terminal";
    $("s-shortcut").value = config.global_shortcut ?? "";
    $("s-notify").checked = config.notifications_enabled ?? false;
    $("s-auto-update").checked = config.auto_check_updates !== false;
    const grafana = config.grafana ?? null;
    $("s-grafana").checked = Boolean(grafana?.enabled);
    $("s-url").value = grafana?.url ?? "";
    $("s-tls").checked = grafana ? grafana.verify_tls !== false : true;
    hasToken = await invoke("has_grafana_token", { name: GRAFANA_CONN_NAME });
  } catch (err) {
    error.textContent = `Could not load settings: ${err}`;
    error.hidden = false;
  }
  try {
    $("s-login").checked = await invoke("plugin:autostart|is_enabled");
  } catch (err) {
    console.warn("autostart status unavailable:", err);
  }
  return hasToken;
}

function settingsHtml() {
  const toggle = (id) =>
    `<label class="toggle"><input type="checkbox" id="${id}"><span></span></label>`;
  return `<form class="form" novalidate>
    <div class="sec"><span class="label">Refresh</span></div>
    <div class="card rows">
      <label class="srow" for="s-fg"><span>While open</span><span class="unit"><input id="s-fg" type="number" min="5" max="120"> s</span></label>
      <label class="srow" for="s-bg"><span>While hidden</span><span class="unit"><input id="s-bg" type="number" min="30" max="600"> s</span></label>
    </div>
    <div class="sec"><span class="label">Thresholds</span></div>
    <div class="card rows">
      <label class="srow" for="s-warn"><span>Warning</span><span class="unit"><input id="s-warn" type="number" min="1" max="98"> %</span></label>
      <label class="srow" for="s-crit"><span>Critical</span><span class="unit"><input id="s-crit" type="number" min="2" max="99"> %</span></label>
    </div>
    <div class="sec"><span class="label">General</span></div>
    <div class="card rows">
      <div class="srow"><label for="s-login">Open at login</label>${toggle("s-login")}</div>
      <div class="srow"><label for="s-notify">Notify at thresholds</label>${toggle("s-notify")}</div>
      <label class="srow" for="s-terminal"><span>Terminal app</span>
        <select id="s-terminal" class="select">
          <option value="terminal">Terminal.app</option>
          <option value="iterm2">iTerm2</option>
          <option value="warp">Warp</option>
          <option value="ghostty">Ghostty</option>
          <option value="wezterm">WezTerm</option>
        </select>
      </label>
      <div class="field"><label for="s-shortcut">Global shortcut</label>
        <input id="s-shortcut" type="text" placeholder="CmdOrCtrl+Shift+O (blank to disable)" spellcheck="false"></div>
    </div>
    <div class="sec"><span class="label">Grafana alerts</span></div>
    <div class="card rows">
      <div class="srow"><label for="s-grafana">Show firing alerts</label>${toggle("s-grafana")}</div>
      <div class="field"><label for="s-url">URL</label><input id="s-url" type="text" placeholder="https://grafana.internal" spellcheck="false"></div>
      <div class="field"><label for="s-token">API token</label><input id="s-token" type="password" autocomplete="off"></div>
      <div class="srow"><label for="s-tls">Verify TLS certificate</label>${toggle("s-tls")}</div>
      <div class="srow srow-actions">
        <button type="button" class="pill" id="s-test-grafana">Test connection</button>
        <button type="button" class="pill danger" id="s-clear-token" hidden>Clear token</button>
      </div>
      <p class="hint inline" id="s-grafana-status" hidden></p>
    </div>
    <div class="sec"><span class="label">Updates</span><span class="count" id="s-version"></span></div>
    <div class="card rows">
      <div class="srow"><label for="s-auto-update">Check automatically</label>${toggle("s-auto-update")}</div>
      <div class="srow srow-actions">
        <button type="button" class="pill" id="s-check-update">Check for updates</button>
        <button type="button" class="pill primary" id="s-install-update" hidden>Update &amp; restart</button>
        <button type="button" class="pill" id="s-release-notes" hidden>Release notes</button>
      </div>
      <div class="u-feedback" id="s-update-feedback" hidden>
        <div class="u-settings-progress" id="s-update-progress" hidden>
          <span class="micro u-bar"><i class="iris" id="s-update-fill" style="width:0%"></i></span>
        </div>
        <p class="hint inline" id="s-update-status" hidden></p>
      </div>
    </div>
    <p class="form-error" id="s-error" role="alert" hidden></p>
    <button type="submit" class="pill primary wide">Save</button>
  </form>`;
}
