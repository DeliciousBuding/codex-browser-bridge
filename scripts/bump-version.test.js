"use strict";

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("fs");
const os = require("os");
const path = require("path");

const { bump, compareVersions } = require("./bump-version");

const CURRENT = "3.0.5";

function fixtureRoot() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "bridge-bump-"));
  const write = (relative, text) => {
    const full = path.join(root, relative);
    fs.mkdirSync(path.dirname(full), { recursive: true });
    fs.writeFileSync(full, text);
  };
  write("Cargo.toml", `[package]\nname = "codex-browser-bridge"\nversion = "${CURRENT}"\nedition = "2021"\n\n[dependencies]\nanyhow = "1.0"\n`);
  write("npm/package.json", `{\n  "name": "@delicious233/codex-browser-bridge",\n  "version": "${CURRENT}"\n}\n`);
  write(".claude-plugin/plugin.json", `{"name":"codex-browser","version":"${CURRENT}"}`);
  write(".cursor-plugin/plugin.json", `{"name":"codex-browser","version":"${CURRENT}"}`);
  write("server.json", `{"name":"io.github.DeliciousBuding/codex-browser-bridge","version":"${CURRENT}","packages":[{"version":"${CURRENT}"}]}`);
  write("mcp.json", `{"mcpServers":{"a":{"command":"npx","args":["-y","@delicious233/codex-browser-bridge@${CURRENT}"]}}}`);
  write("examples/opencode.json", `{"command":["npx","-y","@delicious233/codex-browser-bridge@${CURRENT}"]}`);
  write("examples/unpinned.json", `{"command":["npx","-y","@delicious233/codex-browser-bridge"]}`);
  return root;
}

test("versions compare by SemVer with pre-releases below their release", () => {
  assert.equal(compareVersions("3.0.6", "3.0.5"), 1);
  assert.equal(compareVersions("3.0.5", "3.0.5"), 0);
  assert.equal(compareVersions("3.0.5-beta.1", "3.0.5"), -1);
  assert.equal(compareVersions("2.9.9", "3.0.0"), -1);
  assert.throws(() => compareVersions("three", "3.0.5"));
});

test("every pin moves to the new version and unpinned examples stay untouched", () => {
  const root = fixtureRoot();
  const result = bump(root, "3.0.6");
  assert.equal(result.current, CURRENT);
  assert.deepEqual(result.replaced.sort(), [
    ".claude-plugin/plugin.json",
    ".cursor-plugin/plugin.json",
    "Cargo.toml",
    "examples/opencode.json",
    "mcp.json",
    "npm/package.json",
    "server.json",
  ]);
  assert.match(fs.readFileSync(path.join(root, "Cargo.toml"), "utf8"), /^version = "3\.0\.6"$/m);
  assert.match(fs.readFileSync(path.join(root, "Cargo.toml"), "utf8"), /^anyhow = "1\.0"$/m);
  for (const relative of ["npm/package.json", ".claude-plugin/plugin.json", ".cursor-plugin/plugin.json", "server.json"]) {
    const text = fs.readFileSync(path.join(root, relative), "utf8");
    assert.ok(!text.includes(CURRENT), `${relative} still pins ${CURRENT}`);
    assert.ok(text.includes("3.0.6"), `${relative} misses 3.0.6`);
  }
  assert.match(fs.readFileSync(path.join(root, "mcp.json"), "utf8"), /codex-browser-bridge@3\.0\.6/);
  assert.match(fs.readFileSync(path.join(root, "examples/opencode.json"), "utf8"), /codex-browser-bridge@3\.0\.6/);
  assert.equal(
    fs.readFileSync(path.join(root, "examples/unpinned.json"), "utf8"),
    `{"command":["npx","-y","@delicious233/codex-browser-bridge"]}`
  );
});

test("older, equal and malformed versions are refused without touching files", () => {
  for (const version of ["3.0.5", "3.0.4", "3.0", "v3.0.6", "three"]) {
    const root = fixtureRoot();
    assert.throws(() => bump(root, version), /must be newer|not a SemVer/);
    assert.match(fs.readFileSync(path.join(root, "Cargo.toml"), "utf8"), new RegExp(`^version = "${CURRENT}"$`, "m"));
  }
});
