#!/usr/bin/env node

const fs = require("fs");
const path = require("path");
const crypto = require("crypto");
const https = require("https");
const net = require("net");
const tls = require("tls");

const defaultRepo = "DeliciousBuding/codex-browser-bridge";
const packageRoot = path.join(__dirname, "..");
const binDir = path.join(packageRoot, "bin");
const packageJson = require("../package.json");
const DEFAULT_DOWNLOAD_TIMEOUT_MS = 60000;
const DEFAULT_MAX_REDIRECTS = 5;
const DEFAULT_MAX_BYTES = 64 * 1024 * 1024;

/// Resolve the HTTP proxy to tunnel an https:// download through.
/// Honors HTTPS_PROXY/https_proxy (plus ALL_PROXY as a fallback) and the
/// NO_PROXY exclusion list. Only plain `http://` proxies are supported —
/// CONNECT through a TLS-terminating proxy is out of scope for an installer.
function proxyForUrl(urlStr, env = process.env) {
  let parsed;
  try {
    parsed = new URL(urlStr);
  } catch {
    return null;
  }
  if (parsed.protocol !== "https:") return null;

  const noProxy = env.NO_PROXY || env.no_proxy;
  if (noProxy) {
    const host = parsed.hostname.toLowerCase();
    const port = Number(parsed.port) || 443;
    const entries = noProxy
      .split(",")
      .map((entry) => entry.trim().toLowerCase())
      .filter(Boolean);
    for (const entry of entries) {
      const portSuffix = /:(\d+)$/.exec(entry);
      if (portSuffix && Number(portSuffix[1]) !== port) continue;
      const candidate = (portSuffix ? entry.slice(0, portSuffix.index) : entry).replace(/^\./, "");
      if (entry === "*" || host === candidate || host.endsWith(`.${candidate}`)) {
        return null;
      }
    }
  }

  const raw = env.HTTPS_PROXY || env.https_proxy || env.ALL_PROXY || env.all_proxy;
  if (!raw) return null;
  let proxy;
  try {
    proxy = new URL(/^[a-z][a-z0-9+.-]*:\/\//i.test(raw) ? raw : `http://${raw}`);
  } catch {
    return null;
  }
  if (proxy.protocol !== "http:") return null;
  const port = Number(proxy.port || 80);
  if (!Number.isInteger(port) || port <= 0 || port > 65535) return null;
  return { host: proxy.hostname, port };
}

function buildConnectRequest(host, port) {
  return `CONNECT ${host}:${port} HTTP/1.1\r\nHost: ${host}:${port}\r\nProxy-Connection: keep-alive\r\n\r\n`;
}

/// Open an HTTP CONNECT tunnel to `host:port` through `proxy`. Resolves with
/// the raw socket once the proxy answers 200, plus any bytes the proxy already
/// forwarded after the response header (must be unshifted before TLS starts).
function connectTunnel(proxy, host, port, timeoutMs, signal) {
  return new Promise((resolve, reject) => {
    const socket = net.connect({ host: proxy.host, port: proxy.port, signal });
    let settled = false;
    const fail = (err) => {
      if (settled) return;
      settled = true;
      socket.destroy();
      reject(err);
    };
    socket.setTimeout(timeoutMs, () => fail(new Error(`timeout connecting to proxy ${proxy.host}:${proxy.port}`)));
    socket.once("error", fail);
    const onClose = () => fail(new Error("proxy closed connection before CONNECT response completed"));
    socket.once("end", onClose);
    socket.once("close", onClose);
    socket.once("connect", () => {
      socket.write(buildConnectRequest(host, port));
    });
    let buffer = "";
    const onData = (chunk) => {
      buffer += chunk.toString("latin1");
      const headerEnd = buffer.indexOf("\r\n\r\n");
      if (headerEnd === -1) {
        if (buffer.length > 16 * 1024) fail(new Error("proxy CONNECT response headers too large"));
        return;
      }
      socket.removeListener("data", onData);
      socket.setTimeout(0);
      const statusLine = buffer.slice(0, buffer.indexOf("\r\n"));
      const status = statusLine.match(/^HTTP\/1\.[01] (\d{3})/);
      if (!status || status[1] !== "200") {
        fail(new Error(`proxy CONNECT rejected: ${statusLine.trim()}`));
        return;
      }
      if (settled) return;
      settled = true;
      socket.removeListener("end", onClose);
      socket.removeListener("close", onClose);
      resolve({ socket, leftover: Buffer.from(buffer.slice(headerEnd + 4), "latin1") });
    };
    socket.on("data", onData);
  });
}

function requestBuffer(url, options = {}) {
  const maxBytes = options.maxBytes || DEFAULT_MAX_BYTES;
  const maxRedirects = options.maxRedirects ?? DEFAULT_MAX_REDIRECTS;
  const timeoutMs = options.timeoutMs || DEFAULT_DOWNLOAD_TIMEOUT_MS;
  const env = options.env || process.env;
  const get = options.get || https.get;
  const { signal } = options;
  if (signal?.aborted) return Promise.reject(signal.reason);
  return new Promise((resolve, reject) => {
    let settled = false;
    let tunnel = null;
    const fail = (err) => {
      if (settled) return;
      settled = true;
      if (tunnel) tunnel.setTimeout(0);
      reject(err);
    };
    const headers = { "User-Agent": "codex-browser-bridge-npm" };
    const onResponse = (res) => {
      if (res.statusCode >= 300 && res.statusCode < 400 && res.headers.location) {
        res.resume();
        if (tunnel) tunnel.setTimeout(0);
        if (maxRedirects <= 0) {
          fail(new Error(`too many redirects: ${url}`));
          return;
        }
        let redirect;
        try {
          redirect = new URL(res.headers.location, url);
        } catch (err) {
          fail(err);
          return;
        }
        if (redirect.protocol !== "https:") {
          fail(new Error(`redirect requires HTTPS, got ${redirect.protocol}`));
          return;
        }
        requestBuffer(redirect.href, {
          env,
          get,
          maxBytes,
          maxRedirects: maxRedirects - 1,
          timeoutMs,
          signal,
        }).then(resolve, reject);
        return;
      }
      if (res.statusCode !== 200) {
        res.resume();
        fail(new Error(`HTTP ${res.statusCode}: ${url}`));
        return;
      }
      const contentLength = Number(res.headers["content-length"]);
      if (Number.isFinite(contentLength) && contentLength > maxBytes) {
        res.resume();
        fail(new Error(`download too large: ${contentLength} bytes (max ${maxBytes})`));
        return;
      }
      const chunks = [];
      let total = 0;
      res.on("data", (c) => {
        total += c.length;
        if (total > maxBytes) {
          res.destroy(new Error(`download too large: exceeded ${maxBytes} bytes`));
          return;
        }
        chunks.push(c);
      });
      res.on("end", () => {
        if (!settled) {
          settled = true;
          if (tunnel) tunnel.setTimeout(0);
          resolve(Buffer.concat(chunks));
        }
      });
      res.on("error", fail);
    };
    const startDirect = () => {
      const req = get(url, { headers, timeout: timeoutMs, signal }, onResponse).on("error", fail);
      req.on("timeout", () => {
        req.destroy();
        fail(new Error(`timeout: ${url}`));
      });
    };

    // proxyForUrl only returns a proxy for parseable https URLs, so a
    // non-null result guarantees `new URL(url)` succeeds below.
    const proxy = proxyForUrl(url, env);
    if (!proxy) {
      startDirect();
      return;
    }
    const parsed = new URL(url);
    const port = Number(parsed.port) || 443;
    connectTunnel(proxy, parsed.hostname, port, timeoutMs, signal)
      .then(({ socket, leftover }) => {
        if (leftover.length > 0) socket.unshift(leftover);
        // The request `timeout` option does not reach a socket handed over
        // through createConnection, so the tunnel keeps its own idle deadline
        // across the TLS handshake and the response.
        tunnel = socket;
        socket.setTimeout(timeoutMs, () => {
          fail(new Error(`timeout: ${url}`));
          socket.destroy();
        });
        const tlsSocket = tls.connect({ socket, servername: parsed.hostname });
        const req = https.request(
          {
            host: parsed.hostname,
            port,
            path: `${parsed.pathname}${parsed.search}`,
            headers,
            timeout: timeoutMs,
            signal,
            createConnection: () => tlsSocket,
          },
          onResponse
        );
        req.on("error", fail);
        req.on("timeout", () => {
          req.destroy();
          fail(new Error(`timeout: ${url}`));
        });
        req.end();
      })
      .catch((err) => fail(new Error(`proxy tunnel failed via ${proxy.host}:${proxy.port}: ${err.message}`)));
  });
}

function sha256(buf) {
  return crypto.createHash("sha256").update(buf).digest("hex");
}

function parseChecksumLine(line) {
  const match = line.trim().match(/^([a-fA-F0-9]{64})\s+[*]?(.+)$/);
  if (!match) return null;
  return {
    hash: match[1].toLowerCase(),
    file: match[2].trim(),
  };
}

function findChecksum(text, asset) {
  let checksum;
  for (const line of text.split(/\r?\n/)) {
    const entry = parseChecksumLine(line);
    if (!entry || entry.file !== asset) continue;
    if (checksum && checksum.hash !== entry.hash) throw new Error(`conflicting checksums for ${asset}`);
    checksum = entry;
  }
  return checksum;
}

function embeddedChecksum(asset, root = packageRoot) {
  const file = path.join(root, "checksums.json");
  let checksums;
  try {
    checksums = JSON.parse(fs.readFileSync(file, "utf8"));
  } catch (err) {
    if (err.code === "ENOENT") return null;
    throw err;
  }
  if (!checksums || !checksums.files || typeof checksums.files[asset] !== "string") {
    throw new Error(`checksum not found for ${asset} in checksums.json`);
  }
  return {
    hash: checksums.files[asset].toLowerCase(),
    file: asset,
  };
}

function runtimeGlibc() {
  return process.report?.getReport().header.glibcVersionRuntime;
}

function resolveTarget(platform, cpu, glibcVersion) {
  if (!["win32", "linux", "darwin"].includes(platform)) {
    throw new Error(`codex-browser-bridge does not ship binaries for ${platform}; supported platforms are Windows, Linux (glibc >= 2.39), and macOS.`);
  }
  if (!["x64", "arm64"].includes(cpu)) {
    throw new Error(`codex-browser-bridge does not ship a ${platform} binary for ${cpu}.`);
  }
  if (platform === "win32") {
    return {
      asset: cpu === "arm64" ? "codex-browser-bridge-arm64.exe" : "codex-browser-bridge.exe",
      executable: "codex-browser-bridge.exe",
    };
  }
  if (platform === "darwin") {
    return { asset: `codex-browser-bridge-darwin-${cpu}`, executable: "codex-browser-bridge" };
  }
  const version = typeof glibcVersion === "string" && glibcVersion.match(/^(\d+)\.(\d+)(?:\.\d+)?$/);
  if (!version || Number(version[1]) < 2 || (Number(version[1]) === 2 && Number(version[2]) < 39)) {
    throw new Error("codex-browser-bridge Linux binaries require glibc >= 2.39; musl/Alpine and older glibc are not supported. Build from source for another libc.");
  }
  return { asset: `codex-browser-bridge-linux-${cpu}-gnu`, executable: "codex-browser-bridge" };
}

function mcpConfigForTarget(target) {
  return JSON.stringify(
    {
      mcpServers: {
        "codex-browser": {
          command: target,
          args: ["--surface", "native-browser", "--mode", "mcp"],
          transport: "stdio",
        },
        "codex-computer": {
          command: target,
          args: ["--surface", "computer", "--mode", "mcp"],
          transport: "stdio",
        },
      },
    },
    null,
    2
  );
}

function logInstallHints(root, log, target, platform = process.platform) {
  const skillDir = path.join(root, "skills", "codex-browser");
  const examplesDir = path.join(root, "examples");
  const escapedSkillDir = skillDir.replace(/"/g, '\\"');
  log(
    [
      "Claude Code plugin (recommended):",
      "  claude plugin install codex-browser --marketplace DeliciousBuding/codex-browser-bridge",
      "  -> the plugin starts this bridge via npx and connects to both installed native services",
      "  -> this global install is optional and keeps startup warm",
      "Verify the installed Codex runtimes before use:",
      "  codex-browser-bridge --mode doctor                            (native-browser, the default surface)",
      "  codex-browser-bridge --surface computer --mode doctor",
      "Codex / ChatGPT desktop already have native browser integration; do not install this bridge as a Codex plugin.",
    ].join("\n")
  );
  if (fs.existsSync(skillDir)) {
    log(
      [
        `Skill bundle fallback: ${skillDir}`,
        ...(platform === "win32" ? [`  -> Claude Code (PowerShell): Copy-Item -Recurse -Force "${escapedSkillDir}" "$env:USERPROFILE\\.claude\\skills\\"`] : []),
        "  -> Claude Code (Unix/Git Bash): copy or symlink to ~/.claude/skills/",
        "  -> Other skill-aware agents: copy or symlink into that agent's skills directory",
      ].join("\n")
    );
  }
  if (fs.existsSync(examplesDir)) {
    const lines = [`MCP config examples: ${examplesDir} (Claude Code, Antigravity, Cursor, OpenClaw, Hermes Agent)`];
    if (target) {
      lines.push("Ready-to-paste MCP config with the absolute installed binary path:");
      lines.push(mcpConfigForTarget(target));
    } else {
      lines.push(`  -> If a GUI client cannot spawn the server, run: ${platform === "win32" ? "where.exe" : "command -v"} codex-browser-bridge`);
    }
    log(lines.join("\n"));
  }
}

async function install(options = {}) {
  const platform = options.platform || process.platform;
  const cpu = options.arch || process.arch;
  const env = options.env || process.env;
  const root = options.packageRoot || packageRoot;
  const outDir = options.binDir || binDir;
  const version = options.version || packageJson.version;
  const fetchBuffer = options.requestBuffer || requestBuffer;
  const log = options.log || console.log;

  const glibcVersion = options.glibcVersion ?? (platform === "linux" ? runtimeGlibc() : undefined);
  const { asset, executable } = resolveTarget(platform, cpu, glibcVersion);
  const devDownloads = env.CODEX_BRIDGE_ALLOW_DEV_DOWNLOADS === "1";
  const repo = devDownloads && env.CODEX_BRIDGE_REPO ? env.CODEX_BRIDGE_REPO : defaultRepo;
  const tag = devDownloads && env.CODEX_BRIDGE_TAG ? env.CODEX_BRIDGE_TAG : `v${version}`;

  const base = `https://github.com/${repo}/releases/download/${tag}`;

  let checksum = embeddedChecksum(asset, root);
  if (!checksum) {
    const checksumsURL = `${base}/checksums.txt`;
    const checksums = await fetchBuffer(checksumsURL, { maxBytes: 1024 * 1024 }).catch((err) => {
      throw new Error(`could not download checksums for ${tag}: ${err.message}`);
    });
    checksum = findChecksum(checksums.toString("utf8"), asset);
    if (!checksum) throw new Error(`checksum not found for ${asset} in ${checksumsURL}`);
  }

  // Download binary
  log(`Downloading codex-browser-bridge ${tag} (${platform}/${cpu})...`);
  const binary = await fetchBuffer(`${base}/${asset}`);

  // Verify checksum
  const actual = sha256(binary);
  if (actual !== checksum.hash) throw new Error(`checksum mismatch: expected ${checksum.hash}, got ${actual}`);

  // Install
  fs.mkdirSync(outDir, { recursive: true });
  const target = path.join(outDir, executable);
  const tmp = path.join(outDir, `.${executable}.${process.pid}.${crypto.randomBytes(6).toString("hex")}.tmp`);
  const fd = fs.openSync(tmp, "wx", 0o600);
  try {
    try {
      fs.writeFileSync(fd, binary);
    } finally {
      fs.closeSync(fd);
    }
    if (platform === "linux" || platform === "darwin") fs.chmodSync(tmp, 0o755);
    fs.renameSync(tmp, target);
  } catch (err) {
    fs.rmSync(tmp, { force: true });
    throw err;
  }
  log(`Installed: ${target}`);
  logInstallHints(root, log, target, platform);
  return { target, asset, tag, repo };
}

if (require.main === module) {
  install().catch((err) => {
    console.error(`install failed: ${err.message}`);
    process.exit(1);
  });
}

module.exports = {
  buildConnectRequest,
  connectTunnel,
  embeddedChecksum,
  findChecksum,
  install,
  logInstallHints,
  mcpConfigForTarget,
  parseChecksumLine,
  proxyForUrl,
  requestBuffer,
  resolveTarget,
  runtimeGlibc,
  sha256,
};
