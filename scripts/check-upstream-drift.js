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
      response.on("data", (chunk) => {
        body += chunk;
      });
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

// One launch row reduced to its shape: key names, the array contents that
// define the exposed surface, and the launcher file name. The shape is only
// compared, never printed; diagnostics name the fields that differ.
function emptyRow() {
  return {
    fields: [],
    command: null,
    args: [],
    env: [],
    env_vars: [],
    enabled_tools: null,
    disabled_tools: null,
  };
}

const SCALAR_FIELDS = [
  "cwd",
  "enabled",
  "startup_timeout_sec",
  "startup_timeout_ms",
  "tool_timeout_sec",
];

function strings(value) {
  const out = [];
  for (const match of value.matchAll(/"((?:[^"\\]|\\.)*)"|'([^']*)'/g)) {
    out.push(match[1] ?? match[2]);
  }
  return out;
}

function envVars(value) {
  const out = [];
  for (const match of value.matchAll(/"((?:[^"\\]|\\.)*)"|'([^']*)'|\{([^}]*)\}/g)) {
    if (match[3] === undefined) {
      out.push({ name: match[1] ?? match[2], source: null });
      continue;
    }
    const name = /(?:^|,)\s*name\s*=\s*["']([^"']*)["']/.exec(match[3]);
    if (!name) continue;
    const source = /(?:^|,)\s*source\s*=\s*["']([^"']*)["']/.exec(match[3]);
    out.push({ name: name[1], source: source ? source[1] : null });
  }
  return out;
}

function commandBase(command) {
  if (typeof command !== "string" || command === "") return null;
  return command.split(/[\\/]/).pop();
}

function jsonRow(row) {
  const shape = emptyRow();
  if (!row || typeof row !== "object") return shape;
  if (typeof row.command === "string") {
    shape.fields.push("command");
    shape.command = commandBase(row.command);
  }
  for (const field of SCALAR_FIELDS) {
    if (row[field] !== undefined) shape.fields.push(field);
  }
  shape.args = Array.isArray(row.args)
    ? row.args.filter((arg) => typeof arg === "string")
    : [];
  shape.env = Object.keys(row.env && typeof row.env === "object" ? row.env : {});
  shape.env_vars = (Array.isArray(row.env_vars) ? row.env_vars : [])
    .map((entry) =>
      typeof entry === "string"
        ? { name: entry, source: null }
        : { name: entry && entry.name, source: (entry && entry.source) ?? null }
    )
    .filter((entry) => typeof entry.name === "string");
  for (const field of ["enabled_tools", "disabled_tools"]) {
    if (Array.isArray(row[field])) shape[field] = row[field].filter((tool) => typeof tool === "string");
  }
  return shape;
}

// Drop a trailing comment and count the net bracket depth, ignoring `#` and
// brackets inside quoted strings.
function scanLine(line) {
  let quote = null;
  let depth = 0;
  let cut = line.length;
  for (let index = 0; index < line.length; index += 1) {
    const char = line[index];
    if (quote) {
      if (char === "\\" && quote === '"') index += 1;
      else if (char === quote) quote = null;
    } else if (char === '"' || char === "'") {
      quote = char;
    } else if (char === "#") {
      cut = index;
      break;
    } else if (char === "[" || char === "{") {
      depth += 1;
    } else if (char === "]" || char === "}") {
      depth -= 1;
    }
  }
  return { text: line.slice(0, cut), depth };
}

// Arrays and inline tables may span several lines; join them into one
// logical line so a value is never split across the scan.
function logicalLines(text) {
  const lines = text.split(/\r?\n/);
  const out = [];
  for (let index = 0; index < lines.length; index += 1) {
    let { text: line, depth } = scanLine(lines[index]);
    while (depth > 0 && index + 1 < lines.length) {
      index += 1;
      const next = scanLine(lines[index]);
      line += ` ${next.text}`;
      depth += next.depth;
    }
    out.push(line.trim());
  }
  return out;
}

// Minimal TOML scan of `[mcp_servers.*]` tables. Multi-line strings are not
// supported; launch rows do not use them.
function tomlRows(text) {
  const rows = new Map();
  let section = null;
  for (const line of logicalLines(text)) {
    if (line.startsWith("[")) {
      // An array of tables also ends the previous section.
      section = line.startsWith("[[") ? null : line.slice(1, -1).trim();
      continue;
    }
    if (!section || !section.startsWith("mcp_servers.")) continue;
    const key = /^([A-Za-z0-9_.-]+)\s*=\s*(.*)$/.exec(line);
    if (!key) continue;
    const [, server, sub] = section.split(".");
    if (!rows.has(server)) rows.set(server, emptyRow());
    const row = rows.get(server);
    const [, name, value] = key;
    if (sub === "env") {
      row.env.push(name);
    } else if (sub !== undefined) {
      continue;
    } else if (name === "env" && value.startsWith("{")) {
      for (const match of value.matchAll(/([A-Za-z0-9_.-]+)\s*=/g)) row.env.push(match[1]);
    } else if (name === "env_vars") {
      row.env_vars = envVars(value);
    } else if (name === "args") {
      row.args = strings(value);
    } else if (name === "enabled_tools" || name === "disabled_tools") {
      row[name] = strings(value);
    } else if (name === "command") {
      row.fields.push(name);
      row.command = commandBase(strings(value)[0]);
    } else if (SCALAR_FIELDS.includes(name)) {
      row.fields.push(name);
    }
  }
  return rows;
}

function signature(entry) {
  const row = entry.row;
  const tools = (list) => (list ? list.slice().sort() : null);
  return JSON.stringify({
    key: entry.key,
    fields: row.fields.slice().sort(),
    command: row.command,
    args: row.args,
    env: row.env.slice().sort(),
    envVars: row.env_vars.map((entry) => `${entry.name}=${entry.source ?? ""}`).sort(),
    enabledTools: tools(row.enabled_tools),
    disabledTools: tools(row.disabled_tools),
  });
}

function isNativeRow(row) {
  return (
    row.env.some((key) => /^(CUA_REPL_|NODE_REPL_|BROWSER_USE_|SKY_CUA_)/.test(key)) ||
    row.env_vars.some((entry) => entry.name.startsWith("BROWSER_USE_ACCESS_")) ||
    row.args.includes("--require-browser-access")
  );
}

function rowsFromFile(full, source) {
  const rows = [];
  const name = path.basename(full);
  if (name === ".mcp.json" || name.endsWith(".mcp.json")) {
    const document = readJson(full);
    for (const [key, row] of Object.entries((document && document.mcpServers) || {})) {
      rows.push({ source, key, row: jsonRow(row) });
    }
  } else if (name.endsWith(".toml")) {
    const text = readText(full);
    if (text === null) return rows;
    for (const [key, row] of tomlRows(text)) {
      rows.push({ source, key, row });
    }
  }
  return rows;
}

function corpusRows() {
  const base = path.join(root, "tests", "fixtures", "codex");
  const rows = [];
  for (const version of listDir(base).filter((entry) => entry.isDirectory())) {
    const dir = path.join(base, version.name);
    for (const entry of listDir(dir).filter((entry) => entry.isFile())) {
      rows.push(...rowsFromFile(path.join(dir, entry.name), `fixture ${version.name}/${entry.name}`));
    }
  }
  return rows;
}

function installedRows() {
  const home = process.env.CODEX_HOME || path.join(os.homedir(), ".codex");
  const rows = [];
  // The bridge launches the newest cached version of each bundled plugin, so
  // only that version is compared.
  const cache = path.join(home, "plugins", "cache", "openai-bundled");
  for (const plugin of listDir(cache).filter((entry) => entry.isDirectory())) {
    const versions = listDir(path.join(cache, plugin.name))
      .filter((entry) => entry.isDirectory())
      .map((entry) => entry.name)
      .sort(compareVersions);
    const newest = versions.at(-1);
    if (!newest) continue;
    const dir = path.join(cache, plugin.name, newest);
    for (const entry of listDir(dir).filter((entry) => entry.isFile())) {
      rows.push(...rowsFromFile(path.join(dir, entry.name), `plugin ${plugin.name}/${newest}/${entry.name}`));
    }
  }
  const config = readText(path.join(home, "config.toml"));
  if (config !== null) {
    for (const [key, row] of tomlRows(config)) {
      rows.push({ source: "config.toml", key, row });
    }
  }
  return rows;
}

function symmetricDifference(left, right) {
  const other = new Set(right);
  const mine = new Set(left);
  return [
    ...left.filter((item) => !other.has(item)),
    ...right.filter((item) => !mine.has(item)),
  ];
}

function describeDifference(entry, reference) {
  if (!reference) return ["no reference row in the corpus"];
  const parts = [];
  const row = entry.row;
  const known = reference.row;
  if (entry.key !== reference.key) parts.push(`row key ${reference.key} -> ${entry.key}`);
  const env = symmetricDifference(row.env, known.env);
  if (env.length) parts.push(`env keys differ: ${env.join(", ")}`);
  const fields = symmetricDifference(row.fields, known.fields);
  if (fields.length) parts.push(`fields differ: ${fields.join(", ")}`);
  if (row.command !== known.command) parts.push("launcher file name differs");
  if (JSON.stringify(row.args) !== JSON.stringify(known.args)) parts.push("args differ");
  const envVars = symmetricDifference(
    row.env_vars.map((item) => `${item.name}=${item.source ?? ""}`),
    known.env_vars.map((item) => `${item.name}=${item.source ?? ""}`)
  );
  if (envVars.length) {
    parts.push(`env_vars differ: ${envVars.map((item) => item.split("=")[0]).join(", ")}`);
  }
  if (
    JSON.stringify(row.enabled_tools) !== JSON.stringify(known.enabled_tools) ||
    JSON.stringify(row.disabled_tools) !== JSON.stringify(known.disabled_tools)
  ) {
    parts.push("tool policy differs");
  }
  return parts;
}

/// SemVer comparison; a pre-release sorts below its release and numeric
/// pre-release identifiers compare numerically.
function compareVersions(left, right) {
  const parse = (version) => {
    const dash = version.indexOf("-");
    const core = dash === -1 ? version : version.slice(0, dash);
    const pre = dash === -1 ? null : version.slice(dash + 1);
    return { parts: core.split(".").map((part) => Number.parseInt(part, 10) || 0), pre };
  };
  const comparePre = (a, b) => {
    const leftParts = a.split(".");
    const rightParts = b.split(".");
    for (let index = 0; index < Math.max(leftParts.length, rightParts.length); index += 1) {
      const l = leftParts[index];
      const r = rightParts[index];
      if (l === undefined) return -1;
      if (r === undefined) return 1;
      const ln = /^\d+$/.test(l);
      const rn = /^\d+$/.test(r);
      if (ln && rn) {
        const diff = Number(l) - Number(r);
        if (diff !== 0) return diff < 0 ? -1 : 1;
      } else if (ln !== rn) {
        return ln ? -1 : 1;
      } else if (l !== r) {
        return l < r ? -1 : 1;
      }
    }
    return 0;
  };
  const a = parse(left);
  const b = parse(right);
  for (let index = 0; index < Math.max(a.parts.length, b.parts.length); index += 1) {
    const diff = (a.parts[index] || 0) - (b.parts[index] || 0);
    if (diff !== 0) return diff < 0 ? -1 : 1;
  }
  if (a.pre === b.pre) return 0;
  if (a.pre === null) return 1;
  if (b.pre === null) return -1;
  return comparePre(a.pre, b.pre);
}

// Prefer a corpus row under the same key; otherwise the one that differs in
// the fewest respects, so a renamed row is compared with its own shape.
function pickReference(entry, corpus) {
  const sameKey = corpus.find((candidate) => candidate.key === entry.key);
  if (sameKey) return sameKey;
  let best = null;
  let bestCount = Infinity;
  for (const candidate of corpus) {
    const count = describeDifference(entry, candidate).length;
    if (count < bestCount) {
      best = candidate;
      bestCount = count;
    }
  }
  return best;
}

async function main() {
  const corpus = corpusRows();
  if (corpus.length === 0) {
    findings.push("fixture corpus is empty under tests/fixtures/codex");
  }
  const corpusBySignature = new Map(corpus.map((entry) => [signature(entry), entry]));

  const installed = installedRows().filter((entry) => isNativeRow(entry.row));
  if (installed.length === 0) {
    notes.push("no installed native Codex launch row found; skipped the corpus comparison");
  }
  for (const entry of installed) {
    const match = corpusBySignature.get(signature(entry));
    if (match) {
      notes.push(`${entry.source}: ${entry.key} matches ${match.source}`);
      continue;
    }
    const reference = pickReference(entry, corpus);
    findings.push(
      `unknown launch-row shape: ${entry.source} ${entry.key}; ${describeDifference(entry, reference).join("; ")}`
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

module.exports = {
  compareVersions,
  corpusRows,
  describeDifference,
  isNativeRow,
  jsonRow,
  signature,
  tomlRows,
};

if (require.main === module) main();
