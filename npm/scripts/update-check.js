"use strict";

// Update visibility for the npm install path: refresh a small cache file with
// the published version at most once a day, with a short bounded request. The
// bridge reads the cache and reports it; nothing here downloads or installs a
// new version.

const fs = require("fs");
const path = require("path");
const { requestBuffer } = require("./install");

const PACKAGE = "@delicious233/codex-browser-bridge";
const REGISTRY_LATEST = `https://registry.npmjs.org/${PACKAGE.replace("/", "%2f")}/latest`;
const TTL_MS = 24 * 60 * 60 * 1000;
const TIMEOUT_MS = 1500;
const MAX_BYTES = 64 * 1024;

function cachePath(env = process.env, platform = process.platform) {
  if (env.CODEX_BRIDGE_UPDATE_CACHE) return env.CODEX_BRIDGE_UPDATE_CACHE;
  const base =
    platform === "win32"
      ? env.LOCALAPPDATA
      : env.XDG_CACHE_HOME || (env.HOME ? path.join(env.HOME, ".cache") : null);
  return base ? path.join(base, "codex-browser-bridge", "update.json") : null;
}

function readCache(file) {
  try {
    const cached = JSON.parse(fs.readFileSync(file, "utf8"));
    return cached && typeof cached === "object" ? cached : null;
  } catch {
    return null;
  }
}

async function fetchLatest(timeoutMs = TIMEOUT_MS) {
  try {
    const body = await requestBuffer(REGISTRY_LATEST, {
      timeoutMs,
      // A socket timeout is idle-only. The optional startup check gets one
      // total budget, shared by the proxy tunnel and all redirects.
      signal: AbortSignal.timeout(timeoutMs),
      maxBytes: MAX_BYTES,
      maxRedirects: 2,
    });
    const version = JSON.parse(body.toString("utf8")).version;
    return typeof version === "string" && version ? version : null;
  } catch {
    return null;
  }
}

/// Refresh the cache when it is older than `TTL_MS`.
///
/// Returns the cached payload, or `null` when there is no cache location. A
/// failed request keeps the previous payload so an offline start never loses
/// the last known version.
async function refreshUpdateCache(options = {}) {
  const {
    env = process.env,
    platform = process.platform,
    now = Date.now(),
    fetchImpl = fetchLatest,
  } = options;
  const file = cachePath(env, platform);
  if (!file) return null;
  const cached = readCache(file);
  if (cached && Number.isFinite(cached.checked_at) && now - cached.checked_at < TTL_MS) {
    return cached;
  }
  const latest = await fetchImpl();
  if (!latest) return cached;
  const payload = { checked_at: now, latest };
  try {
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, JSON.stringify(payload));
  } catch {
    // A read-only or full cache must never block a start.
  }
  return payload;
}

module.exports = {
  PACKAGE,
  REGISTRY_LATEST,
  TTL_MS,
  TIMEOUT_MS,
  cachePath,
  fetchLatest,
  readCache,
  refreshUpdateCache,
};
