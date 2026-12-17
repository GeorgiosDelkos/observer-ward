import assert from "node:assert/strict";
import { test } from "node:test";

import { checkNumbers, clusterServer, hostServer, slashError, wholeNumber } from "../../ui/js/validate.js";

test("wholeNumber takes digits only", () => {
  assert.equal(wholeNumber(" 12 "), 12);
  for (const text of ["", "12.5", "-3", "1e3", "12abc"]) {
    assert.ok(Number.isNaN(wholeNumber(text)), text);
  }
});

const CLUSTER = { name: "prod", kubeconfig: "", context: "ctx", autoDiscover: false, namespaces: ["a", "b"] };

test("a cluster entry carries its namespaces, or none when it discovers them", () => {
  assert.deepEqual(clusterServer(CLUSTER).server, {
    type: "k8s",
    name: "prod",
    kubeconfig: null,
    context: "ctx",
    namespaces: [{ name: "a" }, { name: "b" }],
    auto_discover: false,
  });

  const discovering = clusterServer({ ...CLUSTER, autoDiscover: true }).server;
  assert.deepEqual(discovering.namespaces, []);
  assert.equal(discovering.auto_discover, true);

  // Watching another namespace leaves the cluster's own setting alone.
  assert.equal("auto_discover" in clusterServer({ ...CLUSTER, autoDiscover: undefined }).server, false);
});

test("a cluster entry needs a name, a context and something to watch", () => {
  const errorOf = (changes) => clusterServer({ ...CLUSTER, ...changes }).error;
  assert.match(errorOf({ name: "" }), /name/);
  assert.match(errorOf({ context: "" }), /context/);
  assert.match(errorOf({ namespaces: [] }), /namespace/);
  assert.equal(errorOf({ namespaces: [], autoDiscover: true }), undefined);
});

const HOST = { name: "bastion", host: "10.0.0.1", port: "22", user: "deploy", keyPath: "" };

test("a host entry needs its fields and a real port", () => {
  assert.deepEqual(hostServer(HOST).server, {
    type: "ssh",
    name: "bastion",
    host: "10.0.0.1",
    port: 22,
    user: "deploy",
    key_path: null,
  });
  for (const key of ["name", "host", "user"]) {
    assert.match(hostServer({ ...HOST, [key]: "" }).error, new RegExp(key));
  }
  for (const port of ["", "0", "65536", "22.5"]) {
    assert.match(hostServer({ ...HOST, port }).error, /port/, port);
  }
});

test("the settings' numbers are checked for range and order", () => {
  const good = { fg: "10", bg: "300", warn: "60", crit: "85" };
  assert.deepEqual(checkNumbers(good), {
    values: { fg: 10, bg: 300, warn: 60, crit: 85 },
    invalid: [],
    error: "",
  });

  const slow = checkNumbers({ ...good, fg: "4" });
  assert.deepEqual(slow.invalid, ["fg"]);
  assert.match(slow.error, /5–120/);

  const swapped = checkNumbers({ ...good, warn: "85" });
  assert.deepEqual(swapped.invalid, ["warn", "crit"]);
  assert.match(swapped.error, /lower than critical/);

  assert.deepEqual(checkNumbers({ ...good, warn: "x" }).invalid, ["warn"]);
});

test("a slash is refused in a new name, but a source that has one can be edited", () => {
  assert.equal(slashError("name", "prod"), "");
  assert.match(slashError("name", "prod/web"), /name cannot contain/);
  assert.equal(clusterServer({ ...CLUSTER, name: "prod/web" }).server.name, "prod/web");
  assert.equal(hostServer({ ...HOST, name: "prod/web" }).server.name, "prod/web");
});
