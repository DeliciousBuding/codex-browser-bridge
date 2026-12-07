#!/usr/bin/env node
"use strict";

// Bump every version pin in one step, refresh Cargo.lock and verify the plugin
// surface. The release workflow still validates everything independently.
//
//   node scripts/bump-version.js 3.0.6

const fs = require("fs");
const path = require("path");
const { execFileSync } = require("child_process");

const SEMVER = /^(\d+)\.(\d+)\.(\d+)(?:-[0-9A-Za-z.-]+)?$/;
const PACKAGE = "@delicious233/codex-browser-bridge";
const VERSION_JSON_FILES = [
  "npm/package.json",
  ".claude-plugin/plugin.json",
  ".cursor-plugin/plugin.json",
  "server.json",
];
const PIN_FILES = ["mcp.json", "examples"];

function readText(root, relative) {
  return fs.readFileSync(path.join(root, relative), "utf8");
}

function currentVersion(root) {
  const match = readText(root, "Cargo.toml").match(/^version\s*=\s*"([^"]+)"/m);
  return match ? match[1] : null;
}

function core(version) {
  const match = SEMVER.exec(version);
  if (!match) return null;
  return [Number(match[1]), Number(match[2]), Number(match[3]), version.includes("-") ? 0 : 1];
}

function compareVersions(left, right) {
  const a = core(left);
  const b = core(right);
  if (!a || !b) throw new Error(`not a SemVer version: ${!a ? left : right}`);
  for (let index = 0; index < a.length; index += 1) {
    if (a[index] !== b[index]) return a[index] < b[index] ? -1 : 1;
  }
  return 0;
}

function pinFiles(root) {
  const files = [];
  for (const entry of PIN_FILES) {
    const full = path.join(root, entry);
    if (fs.statSync(full).isDirectory()) {
      for (const name of fs.readdirSync(full).sort()) {
        if (name.endsWith(".json")) files.push(path.posix.join(entry, name));
      }
    } else {
      files.push(entry);
    }
  }
  return files;
}

/// Rewrite every pin from the current version to `version`.
/// Returns the list of files that changed.
function bump(root, version) {
  if (!SEMVER.test(version)) throw new Error(`not a SemVer version: ${version}`);
  const current = currentVersion(root);
  if (!current) throw new Error("cannot read the current version from Cargo.toml");
  if (compareVersions(version, current) <= 0) {
    throw new Error(`version ${version} must be newer than the current ${current}`);
  }
  const replaced = [];
  const cargo = readText(root, "Cargo.toml");
  const nextCargo = cargo.replace(/^version\s*=\s*"[^"]+"/m, `version = "${version}"`);
  if (nextCargo !== cargo) {
    fs.writeFileSync(path.join(root, "Cargo.toml"), nextCargo);
    replaced.push("Cargo.toml");
  }
  const escaped = current.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const versionField = new RegExp(`("version"\\s*:\\s*")${escaped}(")`, "g");
  for (const relative of VERSION_JSON_FILES) {
    const before = readText(root, relative);
    const after = before.replace(versionField, `$1${version}$2`);
    if (after !== before) {
      fs.writeFileSync(path.join(root, relative), after);
      replaced.push(relative);
    }
  }
  for (const relative of pinFiles(root)) {
    const before = readText(root, relative);
    const after = before.split(`${PACKAGE}@${current}`).join(`${PACKAGE}@${version}`);
    if (after !== before) {
      fs.writeFileSync(path.join(root, relative), after);
      replaced.push(relative);
    }
  }
  return { current, version, replaced };
}

function main() {
  const version = process.argv[2];
  if (!version) {
    console.error("usage: node scripts/bump-version.js <version>");
    process.exit(2);
  }
  const root = process.env.BRIDGE_REPO_ROOT || path.resolve(__dirname, "..");
  const result = bump(root, version);
  console.log(`bumped ${result.current} -> ${result.version} in: ${result.replaced.join(", ")}`);
  try {
    execFileSync("cargo", ["check", "--quiet"], { cwd: root, stdio: "inherit" });
  } catch {
    console.error("cargo check failed; refresh Cargo.lock before committing");
    process.exitCode = 1;
  }
  try {
    execFileSync(process.execPath, [path.join(root, "scripts", "check-plugin-surface.js")], {
      cwd: root,
      stdio: "inherit",
    });
  } catch {
    process.exitCode = 1;
  }
  console.log(`next: move the changelog entries under [${version}], commit, then tag v${version}`);
}

module.exports = { bump, compareVersions, currentVersion };

if (require.main === module) main();
