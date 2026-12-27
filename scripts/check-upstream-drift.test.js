const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const script = path.join(__dirname, "check-upstream-drift.js");
const fixtureDir = path.join(__dirname, "..", "tests", "fixtures", "codex", "26.1201.41126");
const {
  compareVersions,
  describeDifference,
  isNativeRow,
  jsonRow,
  signature,
  tomlRows,
} = require("./check-upstream-drift");

function home(t, config, plugins = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "codex-bridge-drift-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  if (config !== null) fs.writeFileSync(path.join(root, "config.toml"), config);
  for (const [plugin, versions] of Object.entries(plugins)) {
    for (const [version, document] of Object.entries(versions)) {
      const dir = path.join(root, "plugins", "cache", "openai-bundled", plugin, version);
      fs.mkdirSync(dir, { recursive: true });
      fs.writeFileSync(path.join(dir, ".mcp.json"), JSON.stringify(document));
    }
  }
  return root;
}

function run(root) {
  const result = spawnSync(process.execPath, [script, "--offline"], {
    encoding: "utf8",
    timeout: 10000,
    env: { ...process.env, CODEX_HOME: root },
  });
  if (result.error) throw result.error;
  return result;
}

test("array tables end the MCP section without hiding later launch rows", () => {
  const rows = tomlRows([
    "[mcp_servers.node_repl.env]",
    'REAL_ENV = "value"',
    "[[skills.config]] # unrelated settings",
    'path = "sample"',
    "enabled = true",
    "[[skills.config]]",
    "enabled = false",
    "[mcp_servers.cua_repl.env]",
    'ADDED_ENV = "value"',
  ].join("\n"));
  assert.deepEqual(rows.get("node_repl").env, ["REAL_ENV"]);
  assert.deepEqual(rows.get("cua_repl").env, ["ADDED_ENV"]);
});

test("the TOML scan and the JSON shape agree on the same row", () => {
  const toml = [
    "[mcp_servers.node_repl]",
    "args = [",
    '  "--require-browser-access",',
    "]",
    "command = 'C:\\x\\node_repl.exe'",
    "env_vars = [",
    '  "BROWSER_USE_ACCESS_PIPE_PATH",',
    '  { name = "CODEX_WINDOWS_REGISTERED_CORE", source = "local" },',
    "]",
    'disabled_tools = ["js_reset"]',
    "startup_timeout_sec = 120",
    "enabled = true # trailing comment with [ and #",
    "",
    "[mcp_servers.node_repl.env]",
    "NODE_REPL_NODE_PATH = 'C:\\x\\node.exe'",
    'BROWSER_USE_AVAILABLE_BACKENDS = "chrome"',
    "",
  ].join("\n");
  const json = {
    command: "C:\\x\\node_repl.exe",
    args: ["--require-browser-access"],
    env_vars: [
      "BROWSER_USE_ACCESS_PIPE_PATH",
      { name: "CODEX_WINDOWS_REGISTERED_CORE", source: "local" },
    ],
    disabled_tools: ["js_reset"],
    startup_timeout_sec: 120,
    enabled: true,
    env: {
      NODE_REPL_NODE_PATH: "C:\\x\\node.exe",
      BROWSER_USE_AVAILABLE_BACKENDS: "chrome",
    },
  };
  const scanned = tomlRows(toml).get("node_repl");
  assert.equal(signature({ key: "node_repl", row: scanned }), signature({ key: "node_repl", row: jsonRow(json) }));
  assert.ok(isNativeRow(scanned));

  // An inline env table is the same shape as an env sub-table.
  const inline = tomlRows(
    "[mcp_servers.node_repl]\ncommand = 'node_repl.exe'\nenv = { NODE_REPL_NODE_PATH = 'x', BROWSER_USE_AVAILABLE_BACKENDS = 'chrome' }\n"
  ).get("node_repl");
  const table = tomlRows(
    "[mcp_servers.node_repl]\ncommand = 'node_repl.exe'\n\n[mcp_servers.node_repl.env]\nNODE_REPL_NODE_PATH = 'x'\nBROWSER_USE_AVAILABLE_BACKENDS = 'chrome'\n"
  ).get("node_repl");
  assert.equal(signature({ key: "node_repl", row: inline }), signature({ key: "node_repl", row: table }));
});

test("each kind of drift is named without printing values", () => {
  const base = jsonRow({
    command: "C:\\x\\node_repl.exe",
    args: [],
    env_vars: ["BROWSER_USE_ACCESS_PIPE_PATH"],
    env: { NODE_REPL_NODE_PATH: "C:\\x\\node.exe" },
  });
  const reference = { key: "node_repl", row: base };
  const cases = [
    [{ key: "node_repl_v2", row: base }, /row key node_repl -> node_repl_v2/],
    [{ key: "node_repl", row: jsonRow({ command: "C:\\x\\node_repl.exe", env_vars: ["BROWSER_USE_ACCESS_PIPE_PATH"], env: { NODE_REPL_NODE_PATH: "C:\\x\\node.exe" }, disabled_tools: ["js"] }) }, /tool policy differs/],
    [{ key: "node_repl", row: jsonRow({ command: "C:\\x\\other.exe", env_vars: ["BROWSER_USE_ACCESS_PIPE_PATH"], env: { NODE_REPL_NODE_PATH: "C:\\x\\node.exe" } }) }, /launcher file name differs/],
    [{ key: "node_repl", row: jsonRow({ command: "C:\\x\\node_repl.exe", env_vars: [{ name: "BROWSER_USE_ACCESS_PIPE_PATH", source: "remote" }], env: { NODE_REPL_NODE_PATH: "C:\\x\\node.exe" } }) }, /env_vars differ: BROWSER_USE_ACCESS_PIPE_PATH/],
    [{ key: "node_repl", row: jsonRow({ command: "C:\\x\\node_repl.exe", env_vars: ["BROWSER_USE_ACCESS_PIPE_PATH"], env: { NODE_REPL_NODE_PATH: "C:\\x\\node.exe", NODE_REPL_NEW_KEY: "secret-value" } }) }, /env keys differ: NODE_REPL_NEW_KEY/],
    [{ key: "node_repl", row: jsonRow({ command: "C:\\x\\node_repl.exe", cwd: "C:\\x", env_vars: ["BROWSER_USE_ACCESS_PIPE_PATH"], env: { NODE_REPL_NODE_PATH: "C:\\x\\node.exe" } }) }, /fields differ: cwd/],
    [{ key: "node_repl", row: jsonRow({ command: "C:\\x\\node_repl.exe", args: ["--require-browser-access"], env_vars: ["BROWSER_USE_ACCESS_PIPE_PATH"], env: { NODE_REPL_NODE_PATH: "C:\\x\\node.exe" } }) }, /args differ/],
  ];
  for (const [entry, expected] of cases) {
    assert.notEqual(signature(entry), signature(reference));
    const described = describeDifference(entry, reference).join("; ");
    assert.match(described, expected);
    assert.doesNotMatch(described, /secret-value|C:\\x/);
  }
});

test("versions compare numerically including pre-releases", () => {
  assert.equal(compareVersions("1.0.0", "1.0.0"), 0);
  assert.ok(compareVersions("26.1201.41126", "26.1201.41125") > 0);
  assert.ok(compareVersions("1.2.0", "1.10.0") < 0);
  assert.ok(compareVersions("1.0.0-rc.1", "1.0.0") < 0);
  assert.ok(compareVersions("1.0.0-rc.10", "1.0.0-rc.2") > 0);
  assert.ok(compareVersions("1.0.0-alpha", "1.0.0-1") > 0);
  assert.ok(compareVersions("1.0.0-beta", "1.0.0-beta.1") < 0);
});

test("the installed config.toml is compared with the corpus", t => {
  const fixture = fs.readFileSync(path.join(fixtureDir, "config.node_repl.toml"), "utf8");
  const same = run(home(t, fixture));
  assert.equal(same.status, 0, same.stderr);
  assert.match(same.stdout, /config\.toml: node_repl matches fixture 26\.1201\.41126\/config\.node_repl\.toml/);

  const renamed = run(home(t, fixture.replaceAll("[mcp_servers.node_repl", "[mcp_servers.node_repl_v2")));
  assert.equal(renamed.status, 1);
  assert.match(renamed.stderr, /unknown launch-row shape: config\.toml node_repl_v2; row key node_repl -> node_repl_v2/);

  const policy = run(home(t, fixture.replace("args = []", 'args = []\ndisabled_tools = ["js"]')));
  assert.equal(policy.status, 1);
  assert.match(policy.stderr, /tool policy differs/);

  // A readable config without native rows is a note, not drift.
  const unrelated = run(home(t, 'model = "gpt-5"\n'));
  assert.equal(unrelated.status, 0, unrelated.stderr);
  assert.match(unrelated.stdout, /no installed native Codex launch row found/);
});

test("only the newest cached plugin version is compared", t => {
  const fixture = JSON.parse(fs.readFileSync(path.join(fixtureDir, "unified-computer-use.mcp.json"), "utf8"));
  const stale = { mcpServers: { cua_repl: { command: "retired.exe", env: { CUA_REPL_ENABLED_SURFACES: "computer" } } } };
  const same = run(
    home(t, null, { "unified-computer-use": { "26.1101.1.0": stale, "26.1201.41126": fixture } })
  );
  assert.equal(same.status, 0, same.stderr);
  assert.match(same.stdout, /plugin unified-computer-use\/26\.1201\.41126\/\.mcp\.json: cua_repl matches fixture/);

  const changed = structuredClone(fixture);
  changed.mcpServers.cua_repl.command = "C:\\x\\other_launcher.exe";
  const drifted = run(
    home(t, null, { "unified-computer-use": { "26.1101.1.0": stale, "26.1201.41126": changed } })
  );
  assert.equal(drifted.status, 1);
  assert.match(drifted.stderr, /launcher file name differs/);
});
