#!/usr/bin/env node
"use strict";

// Compares the installed Codex launch rows with the fixture corpus and the
// repository version with the published npm version. Read-only: it never
// writes to Codex caches or configs. Exit code 1 means drift was found.
//
//   node scripts/check-upstream-drift.js            # corpus + npm latest
//   node scripts/check-upstream-drift.js --offline  # corpus only

const fs = require("fs");
const https = require("https");
const os = require("os");
const path = require("path");

const root = path.resolve(__dirname, "..");
const packageName = "@delicious233/codex-browser-bridge";
const offline = process.argv.includes("--offline");
const findings = [];
const notes = [];

function readText(file) {
  try {
    return fs.readFileSync(file, "utf8").replace(/^﻿/, "");
  } catch {
    return null;
  }
}

function readJson(file) {
  const text = readText(file);
  if (text === null) return null;
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

function listDir(dir) {
  try {
    return fs.readdirSync(dir, { withFileTypes: true });
  } catch {
    return [];
  }
}

function repoVersion() {
  const text = readText(path.join(root, "Cargo.toml")) || "";
  const match = text.match(/^version\s*=\s*"([^"]+)"/m);
  return match ? match[1] : null;
}

function npmLatest() {
  return new Promise((resolve) => {
    const url = `https://registry.npmjs.org/${packageName.replace("/", "%2f")}/latest`;
    const request = https.get(url, { timeout: 5000 }, (response) => {
      if (response.statusCode !== 200) {
        response.resume();
        resolve(null);
        return;
      }
      let body = "";
      response.setEncoding("utf8");
      response.on("data", (chunk) => (body += chunk));
      response.on("end", () => {
        try {
          resolve(JSON.parse(body).version || null);
        } catch {
          resolve(null);
        }
      });
    });
    request.on("timeout", () => request.destroy());
    request.on("error", () => resolve(null));
  });
}

// Minimal TOML scan: section headers plus key names, which is all a launch-row
// shape signature needs. Values are never printed.
function tomlRows(text) {
  const rows = new Map();
  let section = null;
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim();
    const header = line.match(/^\[([^\]]+)\]$/);
    if (header) {
      section = header[1];
      continue;
    }
    if (!section || !section.startsWith("mcp_servers.")) continue;
    const key = line.match(/^([A-Za-z0-9_.-]+)\s*=/);
    if (!key) continue;
    const [, server, sub] = section.split(".");
    if (!rows.has(server)) rows.set(server, { env: {}, env_vars: [] });
    const row = rows.get(server);
    if (sub === "env") {
      row.env[key[1]] = "";
    } else if (sub === undefined && key[1] === "env_vars") {
      row.env_vars = (line.match(/"([^"]+)"/g) || []).map((item) => item.slice(1, -1));
    } else if (sub === undefined && key[1] === "args") {
      row.args = (line.match(/"([^"]+)"/g) || []).map((item) => item.slice(1, -1));
    }
  }
  return rows;
}

function signature(row) {
  const env = Object.keys((row && row.env) || {}).sort();
  const envVars = (Array.isArray(row && row.env_vars) ? row.env_vars : [])
    .map((entry) => (typeof entry === "string" ? entry : entry && entry.name))
    .filter(Boolean)
    .sort();
  const args = (Array.isArray(row && row.args) ? row.args : []).slice().sort();
  return JSON.stringify({ env, envVars, args });
}

function isNativeRow(row) {
  return Object.keys((row && row.env) || {}).some((key) =>
    /^(CUA_REPL_|NODE_REPL_|BROWSER_USE_|SKY_CUA_)/.test(key)
  );
}

function collectRows(base, describe) {
  const rows = [];
  const walk = (dir, depth) => {
    for (const entry of listDir(dir)) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        if (depth < 2) walk(full, depth + 1);
        continue;
      }
      const source = `${describe(path.relative(base, dir).split(path.sep).join("/"))}/${entry.name}`;
      if (entry.name === ".mcp.json" || entry.name.endsWith(".mcp.json")) {
        const document = readJson(full);
        for (const [key, row] of Object.entries((document && document.mcpServers) || {})) {
          rows.push({ source, key, row });
        }
      } else if (entry.name.endsWith(".toml")) {
        const text = readText(full);
        if (text === null) continue;
        for (const [key, row] of tomlRows(text)) {
          rows.push({ source, key, row });
        }
      }
    }
  };
  walk(base, 0);
  return rows;
}

function corpusRows() {
  return collectRows(path.join(root, "tests", "fixtures", "codex"), (name) => `fixture ${name}`);
}

function installedRows() {
  const home = process.env.CODEX_HOME || path.join(os.homedir(), ".codex");
  const rows = collectRows(
    path.join(home, "plugins", "cache", "openai-bundled"),
    (name) => `plugin ${name}`
  );
  const config = readText(path.join(home, "config.toml"));
  if (config !== null) {
    for (const [key, row] of tomlRows(config)) {
      rows.push({ source: "config.toml", key, row });
    }
  }
  return rows;
}

function diffKeys(row, reference) {
  const mine = new Set(Object.keys((row && row.env) || {}));
  const known = new Set(Object.keys((reference && reference.env) || {}));
  const added = [...mine].filter((key) => !known.has(key)).sort();
  const removed = [...known].filter((key) => !mine.has(key)).sort();
  return { added, removed };
}

/// SemVer core comparison; a pre-release sorts below its release.
function compareVersions(left, right) {
  const core = (version) => {
    const [numbers, pre] = version.split("-", 2);
    const parts = numbers.split(".").map((part) => Number.parseInt(part, 10) || 0);
    return { parts: [parts[0] || 0, parts[1] || 0, parts[2] || 0], pre: pre === undefined ? null : pre };
  };
  const a = core(left);
  const b = core(right);
  for (let index = 0; index < 3; index += 1) {
    if (a.parts[index] !== b.parts[index]) return a.parts[index] < b.parts[index] ? -1 : 1;
  }
  if (a.pre === b.pre) return 0;
  if (a.pre === null) return 1;
  if (b.pre === null) return -1;
  return a.pre < b.pre ? -1 : 1;
}

async function main() {
  const corpus = corpusRows();
  if (corpus.length === 0) {
    findings.push("fixture corpus is empty under tests/fixtures/codex");
  }
  const corpusBySignature = new Map(corpus.map((entry) => [signature(entry.row), entry]));

  const installed = installedRows().filter((entry) => isNativeRow(entry.row));
  if (installed.length === 0) {
    notes.push("no installed native Codex launch row found; skipped the corpus comparison");
  }
  for (const entry of installed) {
    const match = corpusBySignature.get(signature(entry.row));
    if (match) {
      notes.push(`${entry.source}: ${entry.key} matches ${match.source}`);
      continue;
    }
    const reference = corpus.find((candidate) => candidate.key === entry.key) || corpus[0];
    const { added, removed } = reference ? diffKeys(entry.row, reference.row) : { added: [], removed: [] };
    findings.push(
      `unknown launch-row shape: ${entry.source} ${entry.key}` +
        (added.length ? `; env keys not in ${reference.key}: ${added.join(", ")}` : "") +
        (removed.length ? `; env keys missing vs ${reference.key}: ${removed.join(", ")}` : "")
    );
  }

  const version = repoVersion();
  if (!version) {
    findings.push("cannot read the repository version from Cargo.toml");
  } else if (offline) {
    notes.push(`repository version ${version}; npm check skipped (--offline)`);
  } else {
    const latest = await npmLatest();
    if (latest === null) {
      notes.push(`repository version ${version}; npm latest unavailable`);
    } else if (latest === version) {
      notes.push(`repository version ${version} is the published npm version`);
    } else if (compareVersions(latest, version) > 0) {
      findings.push(`published npm version ${latest} is newer than repository version ${version}`);
    } else {
      // A release in flight is ahead of the registry for a few minutes.
      notes.push(`repository version ${version} is ahead of the published npm version ${latest}; a release is in flight or unpublished`);
    }
  }

  for (const note of notes) console.log(`ok    ${note}`);
  for (const finding of findings) console.error(`drift ${finding}`);
  console.log(`${findings.length === 0 ? "no drift" : `${findings.length} drift finding(s)`}`);
  process.exitCode = findings.length === 0 ? 0 : 1;
}

module.exports = { compareVersions };

if (require.main === module) main();
