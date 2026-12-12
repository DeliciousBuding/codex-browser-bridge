const assert = require("assert");
const { EventEmitter, once } = require("events");
const { execFile, spawn, spawnSync } = require("child_process");
const fs = require("fs");
const net = require("net");
const os = require("os");
const path = require("path");
const { PassThrough } = require("stream");
const test = require("node:test");
const execNode = require("util").promisify(execFile);
const {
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
} = require("./install");
const { requiredFilesForEnv } = require("./check-package");
const { packageJsonForPublish, stagePackageJson } = require("./prepare-package");

const hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const binary = Buffer.from("fake binary");
const binaryHash = sha256(binary);

assert.deepStrictEqual(parseChecksumLine(`${hash} *codex-browser-bridge.exe`), {
  hash,
  file: "codex-browser-bridge.exe",
});

assert.deepStrictEqual(parseChecksumLine(`${hash}  codex-browser-bridge-arm64.exe`), {
  hash,
  file: "codex-browser-bridge-arm64.exe",
});

assert.strictEqual(parseChecksumLine("not a checksum"), null);
assert.strictEqual(parseChecksumLine(`abc *codex-browser-bridge.exe`), null);

const entries = [
  `${hash} *codex-browser-bridge.exe`,
  `${"f".repeat(64)} *other.exe`,
].map(parseChecksumLine);
assert.strictEqual(entries.find((entry) => entry && entry.file === "missing.exe"), undefined);

assert.deepStrictEqual(findChecksum(entries.map((entry) => `${entry.hash} *${entry.file}`).join("\n"), "codex-browser-bridge.exe"), {
  hash,
  file: "codex-browser-bridge.exe",
});
assert.strictEqual(findChecksum(`${hash} *codex-browser-bridge.exe`, "missing.exe"), undefined);

function fakeGet(routes) {
  return (url, _options, callback) => {
    const req = new EventEmitter();
    req.destroy = (err) => {
      if (err) process.nextTick(() => req.emit("error", err));
    };
    process.nextTick(() => {
      const route = typeof routes === "function" ? routes(url) : routes[url];
      if (!route) {
        req.emit("error", new Error(`unexpected URL: ${url}`));
        return;
      }
      const res = new PassThrough();
      res.statusCode = route.statusCode || 200;
      res.headers = route.headers || {};
      callback(res);
      if (route.body !== undefined) {
        res.end(route.body);
      }
    });
    return req;
  };
}

async function run() {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "codex-bridge-install-"));
  try {
    fs.writeFileSync(
      path.join(tmp, "checksums.json"),
      JSON.stringify({ files: { "codex-browser-bridge.exe": hash } })
    );
    assert.deepStrictEqual(embeddedChecksum("codex-browser-bridge.exe", tmp), {
      hash,
      file: "codex-browser-bridge.exe",
    });
    assert.throws(() => embeddedChecksum("missing.exe", tmp), /checksum not found for missing\.exe in checksums\.json/);

    assert.strictEqual(sha256(Buffer.from("hello")), "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
    assert.deepStrictEqual(resolveTarget("win32", "x64"), { asset: "codex-browser-bridge.exe", executable: "codex-browser-bridge.exe" });
    assert.deepStrictEqual(resolveTarget("win32", "arm64"), { asset: "codex-browser-bridge-arm64.exe", executable: "codex-browser-bridge.exe" });
    for (const cpu of ["x64", "arm64"]) {
      assert.deepStrictEqual(resolveTarget("linux", cpu, "2.39"), {
        asset: `codex-browser-bridge-linux-${cpu}-gnu`, executable: "codex-browser-bridge",
      });
      assert.doesNotThrow(() => resolveTarget("linux", cpu, "2.40"));
    }
    for (const libc of [undefined, "musl", "2.38", "1.99", "invalid"]) {
      assert.throws(() => resolveTarget("linux", "x64", libc), /require glibc >= 2.39/);
    }
    for (const cpu of ["x64", "arm64"]) {
      assert.deepStrictEqual(resolveTarget("darwin", cpu), {
        asset: `codex-browser-bridge-darwin-${cpu}`, executable: "codex-browser-bridge",
      });
    }
    assert.throws(() => resolveTarget("freebsd", "x64"), /does not ship binaries for freebsd/);
    assert.throws(() => resolveTarget("win32", "ia32"), /does not ship/);
    assert.throws(() => resolveTarget("linux", "riscv64", "2.39"), /does not ship/);

    await assert.rejects(
      requestBuffer("https://example.test/loop", {
        env: {},
        get: fakeGet(() => ({ statusCode: 302, headers: { location: "/loop" } })),
        maxRedirects: 2,
      }),
      /too many redirects/
    );
    await assert.rejects(
      requestBuffer("https://example.test/large-header", {
        env: {},
        get: fakeGet({ "https://example.test/large-header": { headers: { "content-length": "5" }, body: Buffer.alloc(1) } }),
        maxBytes: 4,
      }),
      /download too large: 5 bytes/
    );
    await assert.rejects(
      requestBuffer("https://example.test/large-body", {
        env: {},
        get: fakeGet({ "https://example.test/large-body": { body: Buffer.alloc(5) } }),
        maxBytes: 4,
      }),
      /download too large: exceeded 4 bytes/
    );

    assert(!requiredFilesForEnv({}).includes("checksums.json"));
    assert(requiredFilesForEnv({ CODEX_BRIDGE_REQUIRE_CHECKSUMS: "1" }).includes("checksums.json"));
    assert.deepStrictEqual(
      packageJsonForPublish({
        name: "pkg",
        scripts: {
          test: "node test.js",
          prepack: "node prepack.js",
          postpack: "node postpack.js",
          postinstall: "node install.js",
        },
      }).scripts,
      { postinstall: "node install.js" }
    );
    const stagingPackageJsonPath = path.join(tmp, "stage-package.json");
    const stagingPackageJsonBackupPath = path.join(tmp, "stage-package.json.backup");
    fs.writeFileSync(
      stagingPackageJsonPath,
      `${JSON.stringify({
        name: "pkg",
        scripts: {
          test: "node test.js",
          prepack: "node prepack.js",
          postinstall: "node install.js",
        },
      })}\n`
    );
    stagePackageJson({
      packageJsonPath: stagingPackageJsonPath,
      packageJsonBackupPath: stagingPackageJsonBackupPath,
    });
    assert.deepStrictEqual(JSON.parse(fs.readFileSync(stagingPackageJsonPath, "utf8")).scripts, {
      postinstall: "node install.js",
    });
    assert.match(fs.readFileSync(stagingPackageJsonBackupPath, "utf8"), /"prepack"/);
    assert.throws(
      () =>
        stagePackageJson({
          packageJsonPath: stagingPackageJsonPath,
          packageJsonBackupPath: stagingPackageJsonBackupPath,
        }),
      /stale package backup exists/
    );

    const installRoot = path.join(tmp, "install-root");
    const outDir = path.join(tmp, "bin");
    fs.mkdirSync(installRoot);
    fs.mkdirSync(path.join(installRoot, "skills", "codex-browser"), { recursive: true });
    fs.mkdirSync(path.join(installRoot, "examples"), { recursive: true });
    fs.writeFileSync(
      path.join(installRoot, "checksums.json"),
      JSON.stringify({ files: {
        "codex-browser-bridge.exe": binaryHash,
        "codex-browser-bridge-linux-arm64-gnu": binaryHash,
      } })
    );
    const embeddedCalls = [];
    const installLogs = [];
    const embeddedResult = await install({
      platform: "win32",
      arch: "x64",
      env: {},
      packageRoot: installRoot,
      binDir: outDir,
      version: "1.10.0",
      log: (line) => installLogs.push(line),
      requestBuffer: async (url) => {
        embeddedCalls.push(url);
        return binary;
      },
    });
    assert.strictEqual(embeddedResult.asset, "codex-browser-bridge.exe");
    assert.strictEqual(embeddedCalls.length, 1);
    assert.ok(embeddedCalls[0].endsWith("/v1.10.0/codex-browser-bridge.exe"));
    assert.deepStrictEqual(fs.readFileSync(path.join(outDir, "codex-browser-bridge.exe")), binary);
    assert.ok(installLogs.some((line) => line.includes(`Installed: ${path.join(outDir, "codex-browser-bridge.exe")}`)));
    assert.ok(installLogs.some((line) => line.includes("claude plugin install codex-browser --marketplace DeliciousBuding/codex-browser-bridge")));
    assert.ok(installLogs.some((line) => line.includes("Codex / ChatGPT desktop already have native browser integration")));
    assert.ok(!installLogs.some((line) => line.includes("codex plugin marketplace add")));
    assert.ok(installLogs.some((line) => line.includes("Skill bundle fallback:") && line.includes(path.join(installRoot, "skills", "codex-browser"))));
    assert.ok(installLogs.some((line) => line.includes("MCP config examples:") && line.includes(path.join(installRoot, "examples"))));
    const installedConfigLog = installLogs.find((line) => line.includes("Ready-to-paste MCP config"));
    assert.ok(installedConfigLog);
    const installedConfig = JSON.parse(installedConfigLog.slice(installedConfigLog.indexOf("{")));
    assert.strictEqual(
      installedConfig.mcpServers["codex-browser"].command,
      path.join(outDir, "codex-browser-bridge.exe")
    );
    assert.deepStrictEqual(installedConfig.mcpServers["codex-browser"].args, ["--surface", "native-browser", "--mode", "mcp"]);
    assert.deepStrictEqual(installedConfig.mcpServers["codex-computer"].args, ["--surface", "computer", "--mode", "mcp"]);
    assert.strictEqual(installedConfig.mcpServers["codex-browser"].transport, "stdio");
    assert.strictEqual(installedConfig.mcpServers["codex-browser"].env, undefined);

    assert.strictEqual(
      JSON.parse(mcpConfigForTarget("C:\\Tools\\codex-browser-bridge.exe")).mcpServers["codex-browser"].command,
      "C:\\Tools\\codex-browser-bridge.exe"
    );

    const hintsRoot = path.join(tmp, "hints-root");
    fs.mkdirSync(path.join(hintsRoot, "skills", "codex-browser"), { recursive: true });
    fs.mkdirSync(path.join(hintsRoot, "examples"), { recursive: true });
    const hintLogs = [];
    logInstallHints(hintsRoot, (line) => hintLogs.push(line), undefined, "win32");
    const hintText = hintLogs.join("\n");
    assert.match(hintText, /Claude Code/);
    assert.match(hintText, /claude plugin install codex-browser/);
    assert.match(hintText, /npx/);
    assert.match(hintText, /native browser integration/);
    assert.match(hintText, /--mode doctor/);
    assert.match(hintText, /--surface computer --mode doctor/);
    assert.match(hintText, /Antigravity/);
    assert.doesNotMatch(hintText, /codex plugin marketplace add/);
    assert.match(hintText, /Skill bundle fallback/);
    assert.match(hintText, /Other skill-aware agents/);
    assert.match(hintText, /OpenClaw/);
    assert.match(hintText, /Hermes Agent/);
    assert.match(hintText, /examples/);
    assert.match(hintText, /where\.exe codex-browser-bridge/);
    const linuxHints = [];
    logInstallHints(hintsRoot, (line) => linuxHints.push(line), undefined, "linux");
    assert.match(linuxHints.join("\n"), /command -v codex-browser-bridge/);
    assert.doesNotMatch(linuxHints.join("\n"), /PowerShell|where\.exe/);

    const fetchedRoot = path.join(tmp, "fetched-root");
    const fetchedOut = path.join(tmp, "fetched-bin");
    fs.mkdirSync(fetchedRoot);
    const fetchedCalls = [];
    await install({
      platform: "win32",
      arch: "arm64",
      env: {
        CODEX_BRIDGE_ALLOW_DEV_DOWNLOADS: "1",
        CODEX_BRIDGE_REPO: "owner/repo",
        CODEX_BRIDGE_TAG: "v9.9.9-test.1",
      },
      packageRoot: fetchedRoot,
      binDir: fetchedOut,
      version: "1.10.0",
      log: () => {},
      requestBuffer: async (url) => {
        fetchedCalls.push(url);
        if (url.endsWith("checksums.txt")) {
          return Buffer.from(`${binaryHash} *codex-browser-bridge-arm64.exe\n`);
        }
        return binary;
      },
    });
    assert.deepStrictEqual(fetchedCalls, [
      "https://github.com/owner/repo/releases/download/v9.9.9-test.1/checksums.txt",
      "https://github.com/owner/repo/releases/download/v9.9.9-test.1/codex-browser-bridge-arm64.exe",
    ]);

    for (const cpu of ["x64", "arm64"]) {
      const linuxOut = path.join(tmp, `linux-${cpu}`);
      const calls = [];
      const result = await install({
        platform: "linux", arch: cpu, glibcVersion: "2.39", env: {},
        packageRoot: cpu === "arm64" ? installRoot : fetchedRoot,
        binDir: linuxOut, version: "1.10.0", log: () => {},
        requestBuffer: async (url) => {
          calls.push(url);
          return url.endsWith("checksums.txt") ? Buffer.from(`${binaryHash} *codex-browser-bridge-linux-${cpu}-gnu\n`) : binary;
        },
      });
      assert.strictEqual(result.asset, `codex-browser-bridge-linux-${cpu}-gnu`);
      assert.deepStrictEqual(calls, [
        ...(cpu === "arm64" ? [] : ["https://github.com/DeliciousBuding/codex-browser-bridge/releases/download/v1.10.0/checksums.txt"]),
        `https://github.com/DeliciousBuding/codex-browser-bridge/releases/download/v1.10.0/codex-browser-bridge-linux-${cpu}-gnu`,
      ]);
      assert.deepStrictEqual(fs.readFileSync(path.join(linuxOut, "codex-browser-bridge")), binary);
      if (process.platform !== "win32") assert.strictEqual(fs.statSync(result.target).mode & 0o777, 0o755);
    }
    await assert.rejects(install({
      platform: "linux", arch: "x64", glibcVersion: "2.38", env: {},
      requestBuffer: async () => { throw new Error("must not download on an unsupported libc"); },
    }), /require glibc >= 2.39/);

    for (const cpu of ["x64", "arm64"]) {
      const darwinOut = path.join(tmp, `darwin-${cpu}`);
      const calls = [];
      const result = await install({
        platform: "darwin", arch: cpu, env: {},
        packageRoot: fetchedRoot,
        binDir: darwinOut, version: "1.10.0", log: () => {},
        requestBuffer: async (url) => {
          calls.push(url);
          return url.endsWith("checksums.txt")
            ? Buffer.from(`${binaryHash} *codex-browser-bridge-darwin-${cpu}\n`)
            : binary;
        },
      });
      assert.strictEqual(result.asset, `codex-browser-bridge-darwin-${cpu}`);
      assert.deepStrictEqual(calls, [
        `https://github.com/DeliciousBuding/codex-browser-bridge/releases/download/v1.10.0/checksums.txt`,
        `https://github.com/DeliciousBuding/codex-browser-bridge/releases/download/v1.10.0/codex-browser-bridge-darwin-${cpu}`,
      ]);
      assert.deepStrictEqual(fs.readFileSync(path.join(darwinOut, "codex-browser-bridge")), binary);
      if (process.platform !== "win32") assert.strictEqual(fs.statSync(result.target).mode & 0o777, 0o755);
    }

    const nativeName = process.platform === "win32" ? "codex-browser-bridge.exe" : "codex-browser-bridge";
    let nativeSupported = true;
    try { resolveTarget(process.platform, process.arch, runtimeGlibc()); } catch { nativeSupported = false; }
    const wrapperExe = path.join(__dirname, "..", "bin", nativeName);
    if (!fs.existsSync(wrapperExe)) {
      const wrapper = spawnSync(process.execPath, [path.join(__dirname, "..", "bin", "codex-browser-bridge.js")], {
        encoding: "utf8",
      });
      assert.strictEqual(wrapper.status, 1);
      if (process.platform === "linux" && !nativeSupported) {
        assert.match(wrapper.stderr, /require glibc >= 2.39/);
      } else {
        assert.ok(wrapper.stderr.includes(`${nativeName} is missing`), wrapper.stderr);
      }
    }

    await assert.rejects(
      install({
        platform: "win32",
        arch: "x64",
        env: {},
        packageRoot: fetchedRoot,
        binDir: path.join(tmp, "bad-bin"),
        version: "1.10.0",
        log: () => {},
        requestBuffer: async (url) => (url.endsWith("checksums.txt") ? Buffer.from(`${hash} *codex-browser-bridge.exe\n`) : binary),
      }),
      /checksum mismatch/
    );

    // ── Proxy support ──
    assert.strictEqual(proxyForUrl("https://github.com/x", {}), null);
    assert.strictEqual(proxyForUrl("http://github.com/x", { HTTPS_PROXY: "http://127.0.0.1:7897" }), null);
    assert.deepStrictEqual(proxyForUrl("https://github.com/x", { HTTPS_PROXY: "http://127.0.0.1:7897" }), {
      host: "127.0.0.1",
      port: 7897,
    });
    assert.deepStrictEqual(proxyForUrl("https://github.com/x", { https_proxy: "127.0.0.1:7897" }), {
      host: "127.0.0.1",
      port: 7897,
    });
    assert.deepStrictEqual(proxyForUrl("https://github.com/x", { ALL_PROXY: "http://proxy.local:8080" }), {
      host: "proxy.local",
      port: 8080,
    });
    assert.strictEqual(proxyForUrl("https://github.com/x", { HTTPS_PROXY: "http://127.0.0.1:7897", NO_PROXY: "*" }), null);
    assert.strictEqual(proxyForUrl("https://api.github.com/x", { HTTPS_PROXY: "http://127.0.0.1:7897", NO_PROXY: ".github.com" }), null);
    assert.strictEqual(proxyForUrl("https://github.com/x", { HTTPS_PROXY: "http://127.0.0.1:7897", NO_PROXY: "github.com:443" }), null);
    assert.deepStrictEqual(
      proxyForUrl("https://objects.githubusercontent.com/x", { HTTPS_PROXY: "http://127.0.0.1:7897", NO_PROXY: ".github.com" }),
      { host: "127.0.0.1", port: 7897 }
    );
    assert.deepStrictEqual(
      proxyForUrl("https://notgithub.com/x", { HTTPS_PROXY: "http://127.0.0.1:7897", NO_PROXY: ".github.com" }),
      { host: "127.0.0.1", port: 7897 }
    );
    // TLS-terminating proxies are out of scope for the installer.
    assert.strictEqual(proxyForUrl("https://github.com/x", { HTTPS_PROXY: "https://127.0.0.1:7897" }), null);

    assert.strictEqual(
      buildConnectRequest("github.com", 443),
      "CONNECT github.com:443 HTTP/1.1\r\nHost: github.com:443\r\nProxy-Connection: keep-alive\r\n\r\n"
    );

    // A proxy that rejects CONNECT must surface as a download error, not a hang.
    const rejectingProxy = net.createServer((socket) => {
      socket.once("data", () => socket.write("HTTP/1.1 403 Forbidden\r\n\r\n"));
    });
    await new Promise((resolve) => rejectingProxy.listen(0, "127.0.0.1", resolve));
    try {
      await assert.rejects(
        requestBuffer("https://github.com/example/asset", {
          env: { HTTPS_PROXY: `http://127.0.0.1:${rejectingProxy.address().port}` },
          timeoutMs: 5000,
        }),
        /CONNECT rejected/
      );
    } finally {
      rejectingProxy.close();
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

test("installer and package helpers", run);

function tempDirectory(t) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "codex-bridge-test-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  return root;
}

async function listenProxy(t, onConnection) {
  const server = net.createServer(onConnection);
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  t.after(() => server.close());
  return { host: "127.0.0.1", port: server.address().port };
}

test("CONNECT rejects immediate EOF and EOF between header chunks", { timeout: 5000 }, async (t) => {
  const empty = await listenProxy(t, socket => socket.end());
  const partial = await listenProxy(t, socket => socket.once("data", () => {
    socket.write("HTTP/1.1 200 OK\r");
    setTimeout(() => socket.end("\nHeader: partial\r\n\r"), 10);
  }));
  for (const proxy of [empty, partial]) {
    await assert.rejects(connectTunnel(proxy, "example.com", 443, 1000), /proxy closed connection before CONNECT response completed/);
  }
});

test("CONNECT accepts a complete header split across writes", { timeout: 5000 }, async (t) => {
  const proxy = await listenProxy(t, socket => socket.once("data", () => {
    socket.write("HTTP/1.1 200 OK\r\n\r");
    setTimeout(() => socket.end("\n"), 10);
  }));
  const { socket } = await connectTunnel(proxy, "example.com", 443, 1000);
  socket.destroy();
});

test("a proxy that goes silent after CONNECT 200 times out instead of hanging", { timeout: 10000 }, async (t) => {
  const proxy = await listenProxy(t, socket => socket.once("data", () => {
    socket.write("HTTP/1.1 200 Connection Established\r\n\r\n");
  }));
  const started = Date.now();
  await assert.rejects(
    requestBuffer("https://example.com/asset", {
      env: { HTTPS_PROXY: `http://${proxy.host}:${proxy.port}` },
      timeoutMs: 1000,
    }),
    /timeout/
  );
  assert.ok(Date.now() - started < 5000, "the idle deadline must bound the tunnel");
});

test("aborting a download closes its pending loopback CONNECT socket", {
  timeout: 5000,
}, async t => {
  let header, closed;
  const received = new Promise(resolve => { header = resolve; });
  const peerClosed = new Promise(resolve => { closed = resolve; });
  const proxy = await listenProxy(t, socket => {
    t.after(() => socket.destroy());
    socket.once("close", closed);
    socket.on("error", err => assert.equal(err.code, "ECONNRESET"));
    socket.once("data", header);
  });
  const controller = new AbortController();
  const pending = assert.rejects(requestBuffer("https://example.invalid/update", {
    env: { HTTPS_PROXY: "http://" + proxy.host + ":" + proxy.port },
    timeoutMs: 1800,
    signal: controller.signal,
  }), /aborted/i);
  await received;
  controller.abort();
  await pending;
  await peerClosed;
});

const unsupportedLibc = process.platform === "linux" && (() => {
  try { resolveTarget(process.platform, process.arch, runtimeGlibc()); return false; }
  catch { return "requires a supported native target"; }
})();

test("postinstall exits 1 when its proxy closes the CONNECT connection", { skip: unsupportedLibc, timeout: 10000 }, async (t) => {
  let request;
  const proxy = await listenProxy(t, socket => socket.once("data", data => {
    request = data.toString();
    socket.end();
  }));
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !/^(https_proxy|no_proxy)$/i.test(key)));
  env.HTTPS_PROXY = `http://${proxy.host}:${proxy.port}`;
  await assert.rejects(execNode(process.execPath, [require.resolve("./install")], { env, timeout: 5000 }), err => {
    assert.strictEqual(err.code, 1);
    assert.match(err.stderr, /proxy closed connection before CONNECT response completed/);
    return true;
  });
  assert.match(request, /^CONNECT github\.com:443 HTTP\/1\.1/);
});

test("proxy selection and CONNECT respect the HTTPS destination port", { timeout: 5000 }, async (t) => {
  let request;
  const proxy = await listenProxy(t, socket => socket.once("data", data => {
    request = data.toString();
    socket.end("HTTP/1.1 403 Forbidden\r\n\r\n");
  }));
  const env = { HTTPS_PROXY: `http://${proxy.host}:${proxy.port}`, NO_PROXY: "example.com:443" };
  assert.strictEqual(proxyForUrl("https://example.com", env), null);
  const url = "https://example.com:8443/asset";
  assert.strictEqual(proxyForUrl(url, { ...env, NO_PROXY: "example.com" }), null);
  assert.deepStrictEqual(proxyForUrl(url, env), proxy);
  await assert.rejects(requestBuffer(url, { env, timeoutMs: 1000 }), /CONNECT rejected/);
  assert.strictEqual(request, buildConnectRequest("example.com", 8443));
});

test("redirects reject malformed and non-HTTPS locations before following them", async () => {
  for (const [location, error] of [["https://[", /Invalid URL/i], ["http://example.com/asset", /redirect requires HTTPS/]]) {
    const calls = [];
    const url = "https://example.com/start";
    const get = fakeGet(requestUrl => {
      calls.push(requestUrl);
      return { statusCode: 302, headers: { location } };
    });
    await assert.rejects(requestBuffer(url, { env: {}, get }), error);
    assert.deepStrictEqual(calls, [url]);
  }
});

function installFixture(t) {
  const root = tempDirectory(t);
  const asset = "codex-browser-bridge.exe";
  const binDir = path.join(root, "bin");
  fs.mkdirSync(binDir);
  const manifest = path.join(root, "checksums.json");
  fs.writeFileSync(manifest, JSON.stringify({ files: { [asset]: binaryHash } }));
  const options = { platform: "win32", arch: "x64", env: {}, packageRoot: root, binDir, log() {}, requestBuffer: async () => binary };
  return { options, manifest, target: path.join(binDir, asset) };
}

test("an embedded manifest is authoritative and conflicting remote hashes fail before the binary download", async (t) => {
  const { options, manifest } = installFixture(t);
  const asset = "codex-browser-bridge.exe";
  const hashes = `${binaryHash} *${asset}\n${hash} *${asset}`;
  const calls = [];
  options.requestBuffer = async url => { calls.push(url); return Buffer.from(hashes); };
  fs.writeFileSync(manifest, JSON.stringify({ files: {} }));
  await assert.rejects(install(options), /checksum not found for codex-browser-bridge\.exe in checksums\.json/);
  assert.deepStrictEqual(calls, []);
  fs.unlinkSync(manifest);
  await assert.rejects(install(options), /conflicting checksums for codex-browser-bridge\.exe/);
  assert.strictEqual(calls.length, 1);
  assert.ok(calls[0].endsWith("/checksums.txt"));
  assert.strictEqual(findChecksum(`${binaryHash} *${asset}\n${binaryHash.toUpperCase()}  ${asset}`, asset).hash, binaryHash);
});

for (const failure of ["writeFileSync", "renameSync"]) {
  test(`install preserves the old binary and removes the temp file on ${failure} failure`, async (t) => {
    const { options, target } = installFixture(t);
    fs.writeFileSync(target, "previous binary");
    const write = fs.writeFileSync;
    t.mock.method(fs, failure, file => {
      if (failure === "writeFileSync") write(file, "partial");
      throw new Error("simulated I/O failure");
    });
    await assert.rejects(install(options), /simulated I\/O failure/);
    assert.strictEqual(fs.readFileSync(target, "utf8"), "previous binary");
    assert.deepStrictEqual(fs.readdirSync(options.binDir), [path.basename(target)]);
  });
}

test("install replaces a target symlink and preserves its destination", async (t) => {
  const { options, target } = installFixture(t);
  const destination = path.join(options.packageRoot, "existing-file");
  fs.writeFileSync(destination, "untouched");
  try { fs.symlinkSync(destination, target, "file"); } catch (err) {
    if (process.platform === "win32" && err.code === "EPERM") return t.skip("Windows file symlink privilege unavailable");
    throw err;
  }
  await install(options);
  assert.ok(fs.lstatSync(target).isFile());
  assert.deepStrictEqual(fs.readFileSync(target), binary);
  assert.strictEqual(fs.readFileSync(destination, "utf8"), "untouched");
});

function wrapperFixture(t) {
  const root = tempDirectory(t);
  const bin = path.join(root, "bin");
  const wrapper = path.join(bin, "codex-browser-bridge.js");
  fs.mkdirSync(bin);
  fs.mkdirSync(path.join(root, "scripts"));
  fs.copyFileSync(require.resolve("../package.json"), path.join(root, "package.json"));
  fs.copyFileSync(require.resolve("./install"), path.join(root, "scripts", "install.js"));
  fs.copyFileSync(require.resolve("./update-check"), path.join(root, "scripts", "update-check.js"));
  fs.copyFileSync(require.resolve("../bin/codex-browser-bridge.js"), wrapper);
  // Keep the wrapper's update check off the network: a fresh cache, no request.
  const cache = path.join(root, "update.json");
  fs.writeFileSync(cache, JSON.stringify({ checked_at: Date.now(), latest: "0.0.0" }));
  process.env.CODEX_BRIDGE_UPDATE_CACHE = cache;
  const native = path.join(bin, process.platform === "win32" ? "codex-browser-bridge.exe" : "codex-browser-bridge");
  if (process.platform === "win32") fs.copyFileSync(process.execPath, native);
  else fs.symlinkSync(process.execPath, native);
  return wrapper;
}

test("wrapper preserves argv and the child's exit code", { skip: unsupportedLibc }, t => {
  const args = [wrapperFixture(t), "-e", "console.log(process.argv[1]); process.exitCode = 7", "argument with spaces"];
  const result = spawnSync(process.execPath, args, { encoding: "utf8", timeout: 5000 });
  assert.strictEqual(result.status, 7, result.stderr);
  assert.strictEqual(result.stdout.trim(), "argument with spaces");
});

test("wrapper starts after one update deadline across a redirect", {
  skip: unsupportedLibc, timeout: 10000,
}, t => {
  const wrapper = wrapperFixture(t);
  const cache = process.env.CODEX_BRIDGE_UPDATE_CACHE;
  const base = path.dirname(cache);
  const preload = path.join(base, "slow-update.cjs");
  const receipt = path.join(base, "request-aborted");
  const completed = path.join(base, "body-complete");
  const stale = JSON.stringify({ checked_at: 1, latest: "0.0.0" });
  fs.writeFileSync(cache, stale);
  // A local, synthetic request stream: no DNS, socket, or registry access.
  fs.writeFileSync(preload, [
    "const { EventEmitter } = require('node:events');",
    "const { PassThrough } = require('node:stream');",
    "const fs = require('node:fs');",
    "let requests = 0;",
    "let firstSignal;",
    "require('node:https').get = (_, options, respond) => {",
    "  const request = new EventEmitter();",
    "  const response = new PassThrough();",
    "  const signal = options.signal;",
    "  requests += 1;",
    "  const first = requests === 1;",
    "  if (first) firstSignal = signal;",
    "  else if (signal !== firstSignal) throw new Error('redirect must use the same update budget');",
    "  let progress;",
    "  let finish;",
    "  const stop = () => { clearTimeout(headers); clearInterval(progress); clearTimeout(finish); };",
    "  const headers = setTimeout(() => {",
    "    if (first) {",
    "      response.statusCode = 302;",
    "      response.headers = { location: '/synthetic-redirect' };",
    "      respond(response);",
    "      signal?.removeEventListener('abort', abort);",
    "      response.end();",
    "    } else {",
    "      response.statusCode = 200;",
    "      response.headers = {};",
    "      respond(response);",
    "      progress = setInterval(() => response.write(' '), 80);",
    "      finish = setTimeout(() => {",
    "        stop();",
    "        signal?.removeEventListener('abort', abort);",
    "        fs.writeFileSync(process.env.BRIDGE_TEST_COMPLETE, 'yes');",
    '        response.end("{\\"version\\":\\"8.0.0\\"}");',
    "      }, 1200);",
    "    }",
    "  }, first ? 750 : 10);",
    "  const abort = () => {",
    "    stop();",
    "    fs.writeFileSync(process.env.BRIDGE_TEST_ABORT, 'requests=' + requests);",
    "    response.destroy();",
    "    request.emit('error', signal.reason);",
    "  };",
    "  signal?.addEventListener('abort', abort, { once: true });",
    "  return request;",
    "};",
  ].join("\n"));
  const result = spawnSync(process.execPath, [
    "--require", preload, wrapper, "-e", "console.log('bridge started'); process.exitCode = 7",
  ], {
    encoding: "utf8", timeout: 6500, env: { ...process.env, NO_PROXY: "*",
      BRIDGE_TEST_ABORT: receipt, BRIDGE_TEST_COMPLETE: completed },
  });
  assert.equal(result.status, 7, result.stderr);
  assert.equal(result.stdout.trim(), "bridge started");
  assert.ok(fs.existsSync(receipt), "the outstanding update request was not aborted");
  assert.equal(fs.readFileSync(receipt, "utf8"), "requests=2");
  assert.ok(!fs.existsSync(completed), "the update response outlasted the launch budget");
  assert.equal(fs.readFileSync(cache, "utf8"), stale);
});

for (const signal of ["SIGINT", "SIGBREAK"]) {
  test(`Windows wrapper waits for child cleanup after its ${signal} handler runs`, {
    skip: process.platform !== "win32" && "requires Windows wrapper",
  }, t => {
    const wrapper = wrapperFixture(t);
    const preload = path.join(path.dirname(wrapper), "console-event.js");
    const event = JSON.stringify(signal);
    fs.writeFileSync(preload, `
      const assert = require('node:assert/strict');
      setImmediate(() => assert.ok(process.emit(${event}, ${event})));
      process.once('exit', () => assert.equal(process.listenerCount(${event}), 0));
    `);
    const child = "setTimeout(() => { console.log('cleanup complete'); process.exitCode = 7; }, 100)";
    const result = spawnSync(process.execPath, ["--require", preload, wrapper, "-e", child], {
      encoding: "utf8", timeout: 5000,
    });
    assert.strictEqual(result.status, 7, result.stderr);
    assert.strictEqual(result.stdout.trim(), "cleanup complete");
  });
}

for (const signal of ["SIGINT", "SIGTERM"]) {
  test(`wrapper forwards ${signal} and exits with the child's signal`, {
    skip: process.platform === "win32" ? "requires POSIX signal delivery" : unsupportedLibc, timeout: 10000,
  }, async t => {
    const wrapper = wrapperFixture(t);
    const received = path.join(path.dirname(wrapper), "received");
    const program = `
      process.once('${signal}', () => {
        require('fs').writeFileSync(process.argv[1], '${signal}');
        process.kill(process.pid, '${signal}');
      });
      setTimeout(() => process.exit(99), 3000);
      console.log('ready');`;
    const child = spawn(process.execPath, [wrapper, "-e", program, received], { timeout: 5000, killSignal: "SIGKILL" });
    child.stdout.once("data", () => child.kill(signal));
    assert.deepStrictEqual(await once(child, "close"), [null, signal]);
    assert.strictEqual(fs.readFileSync(received, "utf8"), signal);
  });
}
