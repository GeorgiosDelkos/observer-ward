// The settings page. Like the other forms it owns its DOM while open.

import { formFooter, formKit, toggle } from "./form-kit.js";
import { plural } from "./format.js";
import { updateMessage, updateProgress } from "./model.js";
import { checkNumbers } from "./validate.js";

const { invoke } = window.__TAURI__.core;

const GRAFANA_CONN_NAME = "default";

const INSTALL_LABELS = { downloading: "Downloading…", installing: "Installing…", restarting: "Restarting…" };

/** Show `text` in a status line, in the error style when it is one; hide it when empty. */
function setLine(el, text, isError = false) {
  el.textContent = text;
  el.className = isError ? "form-error inline" : "hint inline";
  el.hidden = !text;
}

/**
 * Render the settings page into `root`; `onSaved(config)` runs after a save.
 * Returns `syncUpdate(snapshot)`, for update progress while the page is open.
 */
export function mountSettings(root, { onSaved, onResize, initialUpdate = null }) {
  const kit = formKit(root, settingsHtml(), onResize);
  const { $, el } = kit;
  const token = $("s-token");
  const checkBtn = $("s-check-update");
  const installBtn = $("s-install-update");
  const releaseBtn = $("s-release-notes");
  let tokenStored = false;
  let clearPending = false;
  let updateSyncSeq = 0;
  let liveUpdateSeen = false;

  function setStatus(text, isError = false) {
    setLine($("s-grafana-status"), text, isError);
    kit.resized();
  }

  function showUpdateFeedback(phase) {
    const progress = updateProgress(phase);
    const fill = $("s-update-fill");
    $("s-update-progress").hidden = !progress;
    fill.classList.toggle("indeterminate", Boolean(progress?.indeterminate));
    fill.style.width = `${progress?.percent ?? 0}%`;
    const message = updateMessage(phase);
    setLine($("s-update-status"), message, phase.status === "error");
    $("s-update-feedback").hidden = !message;
  }

  function showUpdateError(err) {
    showUpdateFeedback({ status: "error", message: String(err) });
    kit.resized();
  }

  function syncUpdate(snapshot) {
    if (!el.isConnected || !snapshot) {
      return;
    }
    updateSyncSeq += 1;
    if (snapshot.current_version) {
      $("s-version").textContent = `v${snapshot.current_version}`;
    }
    const phase = snapshot.state ?? { status: "idle" };
    const { status } = phase;
    const installing = updateProgress(phase) !== null;
    const checking = status === "checking";

    checkBtn.disabled = checking || installing;
    checkBtn.hidden = installing;
    checkBtn.textContent = checking ? "Checking…" : "Check for updates";

    installBtn.hidden = status !== "available" && !installing;
    installBtn.disabled = installing;
    installBtn.textContent = INSTALL_LABELS[status] ?? "Update & restart";

    const hasUrl = Boolean(phase.release_url) && (status === "available" || status === "error");
    releaseBtn.hidden = !hasUrl;
    if (hasUrl) {
      releaseBtn.dataset.url = phase.release_url;
      releaseBtn.textContent = status === "error" ? "Open GitHub Releases" : "Release notes";
    }
    showUpdateFeedback(phase);
  }

  function syncTokenControls() {
    const active = tokenStored && !clearPending;
    token.placeholder = active ? "Stored · leave blank to keep" : "Service account token";
    $("s-clear-token").hidden = !active;
    kit.resized();
  }

  /** The Grafana connection as typed, or null without a URL. */
  function grafana(enabled) {
    const url = $("s-url").value.trim();
    return url ? { name: GRAFANA_CONN_NAME, url, verify_tls: $("s-tls").checked, enabled } : null;
  }

  $("s-test-grafana").addEventListener("click", async (e) => {
    const connection = grafana(true);
    const typed = token.value.trim();
    if (!connection) {
      setStatus("Enter a Grafana URL first.", true);
      return;
    }
    if (clearPending && !typed) {
      setStatus("Token is marked for removal; enter a new token to test.", true);
      return;
    }
    const button = e.currentTarget;
    button.disabled = true;
    setStatus("Testing connection…");
    try {
      const count = await invoke("test_grafana_connection", { grafana: connection, token: typed || null });
      setStatus(`Connected · ${plural(count, "active alert")}`);
    } catch (err) {
      setStatus(String(err), true);
    } finally {
      button.disabled = false;
    }
  });

  $("s-clear-token").addEventListener("click", () => {
    // Defer Keychain deletion until Save so cancelling out of Settings never
    // breaks live Grafana alert polling.
    clearPending = true;
    syncTokenControls();
    setStatus("Stored token will be removed when you Save.");
  });

  checkBtn.addEventListener("click", async () => {
    liveUpdateSeen = true;
    checkBtn.disabled = true;
    checkBtn.textContent = "Checking…";
    try {
      syncUpdate(await invoke("check_for_updates"));
      kit.resized();
    } catch (err) {
      checkBtn.disabled = false;
      checkBtn.textContent = "Check for updates";
      showUpdateError(err);
    }
  });

  installBtn.addEventListener("click", async () => {
    liveUpdateSeen = true;
    const before = updateSyncSeq;
    installBtn.disabled = true;
    try {
      await invoke("install_update");
    } catch (err) {
      // Only apply a local fallback if the backend rejected before emitting
      // a new `update-status` event (e.g. `Busy` while another check ran).
      if (updateSyncSeq === before) {
        installBtn.disabled = false;
        showUpdateError(err);
      }
    }
  });

  releaseBtn.addEventListener("click", () => {
    invoke("open_url", { url: releaseBtn.dataset.url }).catch(showUpdateError);
  });

  // Bound before the slow loads below, so Enter never submits natively.
  kit.onSubmit(async () => {
    const typed = (id) => $(id).value;
    const { values, invalid, error } = checkNumbers({
      fg: typed("s-fg"),
      bg: typed("s-bg"),
      warn: typed("s-warn"),
      crit: typed("s-crit"),
    });
    for (const key of Object.keys(values)) {
      $(`s-${key}`).classList.toggle("invalid", invalid.includes(key));
    }
    if (error) {
      kit.showError(error);
      return;
    }
    const connection = grafana($("s-grafana").checked);
    const newToken = token.value.trim();
    const settings = {
      foreground_poll_secs: values.fg,
      background_poll_secs: values.bg,
      warn_threshold: values.warn,
      crit_threshold: values.crit,
      terminal: $("s-terminal").value || "terminal",
      global_shortcut: $("s-shortcut").value.trim() || null,
      notifications_enabled: $("s-notify").checked,
      auto_check_updates: $("s-auto-update").checked,
      grafana: connection,
    };
    try {
      // The token first: if the Keychain refuses it, nothing is saved,
      // rather than a URL that then polls without a token.
      if (connection && newToken) {
        await invoke("set_grafana_token", { name: GRAFANA_CONN_NAME, token: newToken });
        tokenStored = true;
        clearPending = false;
      }
      const config = await invoke("save_settings", { settings });
      // Clearing Grafana or confirming Clear token removes the Keychain entry.
      if (tokenStored && (!connection || clearPending)) {
        await invoke("delete_grafana_token", { name: GRAFANA_CONN_NAME }).catch((err) => {
          console.warn("delete_grafana_token failed:", err);
        });
        tokenStored = false;
        clearPending = false;
      }
      await invoke($("s-login").checked ? "plugin:autostart|enable" : "plugin:autostart|disable");
      onSaved(config);
    } catch (err) {
      syncTokenControls();
      throw err;
    }
  });

  loadSettings(kit).then((hasToken) => {
    tokenStored = hasToken;
    syncTokenControls();
  });

  syncUpdate(initialUpdate);
  invoke("get_update_status")
    .then((snapshot) => {
      if (!liveUpdateSeen) {
        syncUpdate(snapshot);
        kit.resized();
      }
    })
    .catch((err) => console.warn("get_update_status failed:", err));

  return {
    syncUpdate: (snapshot) => {
      liveUpdateSeen = true;
      syncUpdate(snapshot);
    },
  };
}

/** Fill the form from the config, the Keychain and autostart; resolves to whether a token is stored. */
async function loadSettings({ $, showError }) {
  let hasToken = false;
  try {
    const config = await invoke("get_config");
    const grafana = config.grafana ?? null;
    const values = {
      "s-fg": config.foreground_poll_secs ?? 10,
      "s-bg": config.background_poll_secs ?? 300,
      "s-warn": config.warn_threshold ?? 60,
      "s-crit": config.crit_threshold ?? 85,
      "s-terminal": config.terminal ?? "terminal",
      "s-shortcut": config.global_shortcut ?? "",
      "s-url": grafana?.url ?? "",
    };
    const switches = {
      "s-notify": config.notifications_enabled ?? false,
      "s-auto-update": config.auto_check_updates !== false,
      "s-grafana": Boolean(grafana?.enabled),
      "s-tls": grafana?.verify_tls !== false,
    };
    for (const [id, value] of Object.entries(values)) {
      $(id).value = value;
    }
    for (const [id, on] of Object.entries(switches)) {
      $(id).checked = on;
    }
    hasToken = await invoke("has_grafana_token", { name: GRAFANA_CONN_NAME });
  } catch (err) {
    showError(`Could not load settings: ${err}`);
  }
  try {
    $("s-login").checked = await invoke("plugin:autostart|is_enabled");
  } catch (err) {
    console.warn("autostart status unavailable:", err);
  }
  return hasToken;
}

function settingsHtml() {
  const section = (title, rows, extra = "") =>
    `<div class="sec"><span class="label">${title}</span>${extra}</div><div class="card rows">${rows}</div>`;
  const number = (id, label, min, max, unit) =>
    `<label class="srow" for="${id}"><span>${label}</span><span class="unit"><input id="${id}" type="number" min="${min}" max="${max}"> ${unit}</span></label>`;
  const onOff = (id, label) => `<div class="srow"><label for="${id}">${label}</label>${toggle(id)}</div>`;
  return `<form class="form" novalidate>
    ${section("Refresh", `${number("s-fg", "While open", 5, 120, "s")}${number("s-bg", "While hidden", 30, 600, "s")}`)}
    ${section("Thresholds", `${number("s-warn", "Warning", 1, 98, "%")}${number("s-crit", "Critical", 2, 99, "%")}`)}
    ${section("General", `
      ${onOff("s-login", "Open at login")}
      ${onOff("s-notify", "Notify at thresholds")}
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
        <input id="s-shortcut" type="text" placeholder="CmdOrCtrl+Shift+O (blank to disable)" spellcheck="false"></div>`)}
    ${section("Grafana alerts", `
      ${onOff("s-grafana", "Show firing alerts")}
      <div class="field"><label for="s-url">URL</label><input id="s-url" type="text" placeholder="https://grafana.internal" spellcheck="false"></div>
      <div class="field"><label for="s-token">API token</label><input id="s-token" type="password" autocomplete="off"></div>
      ${onOff("s-tls", "Verify TLS certificate")}
      <div class="srow srow-actions">
        <button type="button" class="pill" id="s-test-grafana">Test connection</button>
        <button type="button" class="pill danger" id="s-clear-token" hidden>Clear token</button>
      </div>
      <p class="hint inline" id="s-grafana-status" hidden></p>`)}
    ${section("Updates", `
      ${onOff("s-auto-update", "Check automatically")}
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
      </div>`, '<span class="count" id="s-version"></span>')}
    ${formFooter("Save")}
  </form>`;
}
