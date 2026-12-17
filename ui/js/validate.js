// What the forms check before anything is sent to the backend. No DOM here.
// The builders return `{ server }` for the backend, or `{ error }` to show.

/** The whole number `text` spells, or NaN: "12" but not "12.5" or "12abc". */
export function wholeNumber(text) {
  const trimmed = String(text).trim();
  return /^\d+$/.test(trimmed) ? Number.parseInt(trimmed, 10) : Number.NaN;
}

const within = (value, min, max) => value >= min && value <= max;

/**
 * Why `name` cannot name a new source or a namespace, or "" when it can. The
 * builders below do not ask: a source named with a slash long ago stays editable.
 */
export function slashError(what, name) {
  return name.includes("/") ? `A ${what} cannot contain '/'.` : "";
}

/**
 * A cluster entry. `autoDiscover` is undefined when the form has no switch
 * for it: the entry then adds `namespaces` to a cluster already watched.
 */
export function clusterServer({ name, kubeconfig, context, autoDiscover, namespaces }) {
  const error = (!name && "Give the cluster a name.")
    || (!context && "Pick a context.")
    || (!autoDiscover && namespaces.length === 0 && "Pick at least one namespace to watch.");
  if (error) {
    return { error };
  }
  const server = {
    type: "k8s",
    name,
    kubeconfig: kubeconfig || null,
    context,
    namespaces: autoDiscover ? [] : namespaces.map((ns) => ({ name: ns })),
  };
  return { server: autoDiscover === undefined ? server : { ...server, auto_discover: autoDiscover } };
}

/** An SSH host entry; `port` is the text typed. */
export function hostServer({ name, host, port, user, keyPath }) {
  const number = wholeNumber(port);
  const error = (!name && "Fill in a name.")
    || (!host && "Fill in a host.")
    || (!user && "Fill in a user.")
    || (!within(number, 1, 65535) && "The port must be between 1 and 65535.");
  if (error) {
    return { error };
  }
  return { server: { type: "ssh", name, host, port: number, user, key_path: keyPath || null } };
}

/**
 * The four numbers of the settings page, as typed. `invalid` lists the keys
 * to mark and `error` says why, "" when all are fine.
 */
export function checkNumbers({ fg, bg, warn, crit }) {
  const values = { fg: wholeNumber(fg), bg: wholeNumber(bg), warn: wholeNumber(warn), crit: wholeNumber(crit) };
  const limits = { fg: [5, 120], bg: [30, 600], warn: [1, 98], crit: [2, 99] };
  const invalid = Object.keys(limits).filter((key) => !within(values[key], ...limits[key]));
  if (!invalid.includes("warn") && !invalid.includes("crit") && values.warn >= values.crit) {
    invalid.push("warn", "crit");
  }
  let error = "";
  if (invalid.includes("fg") || invalid.includes("bg")) {
    error = "Open refreshes every 5–120 s; hidden every 30–600 s.";
  } else if (invalid.length > 0) {
    error = "Warn threshold (1–98%) must be lower than critical (2–99%).";
  }
  return { values, invalid, error };
}
