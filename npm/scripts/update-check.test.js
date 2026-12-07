"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("fs");
const os = require("os");
const path = require("path");

const { TTL_MS, cachePath, refreshUpdateCache } = require("./update-check");

function tempCache() {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "bridge-update-"));
  return path.join(directory, "codex-browser-bridge", "update.json");
}

test("cache path honors the override, then the platform cache directory", () => {
  assert.equal(cachePath({ CODEX_BRIDGE_UPDATE_CACHE: "/tmp/x.json" }, "linux"), "/tmp/x.json");
  assert.equal(
    cachePath({ LOCALAPPDATA: "C:\\Cache" }, "win32"),
    path.join("C:\\Cache", "codex-browser-bridge", "update.json")
  );
  assert.equal(
    cachePath({ XDG_CACHE_HOME: "/xdg" }, "linux"),
    path.join("/xdg", "codex-browser-bridge", "update.json")
  );
  assert.equal(
    cachePath({ HOME: "/home/user" }, "darwin"),
    path.join("/home/user", ".cache", "codex-browser-bridge", "update.json")
  );
  assert.equal(cachePath({}, "linux"), null);
});

test("a fresh cache is returned without a request", async () => {
  const file = tempCache();
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, JSON.stringify({ checked_at: 1000, latest: "3.0.5" }));
  let calls = 0;
  const payload = await refreshUpdateCache({
    env: { CODEX_BRIDGE_UPDATE_CACHE: file },
    now: 1000 + TTL_MS - 1,
    fetchImpl: async () => {
      calls += 1;
      return "9.9.9";
    },
  });
  assert.deepEqual(payload, { checked_at: 1000, latest: "3.0.5" });
  assert.equal(calls, 0);
});

test("a stale cache is refreshed and written", async () => {
  const file = tempCache();
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, JSON.stringify({ checked_at: 1000, latest: "3.0.5" }));
  const payload = await refreshUpdateCache({
    env: { CODEX_BRIDGE_UPDATE_CACHE: file },
    now: 1000 + TTL_MS,
    fetchImpl: async () => "3.0.6",
  });
  assert.deepEqual(payload, { checked_at: 1000 + TTL_MS, latest: "3.0.6" });
  assert.deepEqual(JSON.parse(fs.readFileSync(file, "utf8")), payload);
});

test("a failed request keeps the previous payload and creates no cache", async () => {
  const file = tempCache();
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, JSON.stringify({ checked_at: 1000, latest: "3.0.5" }));
  const kept = await refreshUpdateCache({
    env: { CODEX_BRIDGE_UPDATE_CACHE: file },
    now: 1000 + TTL_MS,
    fetchImpl: async () => null,
  });
  assert.deepEqual(kept, { checked_at: 1000, latest: "3.0.5" });

  const missing = path.join(path.dirname(file), "other", "update.json");
  const created = await refreshUpdateCache({
    env: { CODEX_BRIDGE_UPDATE_CACHE: missing },
    now: 5000,
    fetchImpl: async () => null,
  });
  assert.equal(created, null);
  assert.equal(fs.existsSync(missing), false);
});

test("a missing cache location is not an error", async () => {
  const payload = await refreshUpdateCache({
    env: {},
    platform: "linux",
    fetchImpl: async () => "3.0.6",
  });
  assert.equal(payload, null);
});
