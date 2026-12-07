#!/usr/bin/env node
"use strict";

const fs = require("fs");
const path = require("path");

const root = path.resolve(__dirname, "..");
const failures = [];

function readJson(relativePath) {
  return JSON.parse(fs.readFileSync(path.join(root, relativePath), "utf8"));
}

function readText(relativePath) {
  return fs.readFileSync(path.join(root, relativePath), "utf8");
}

function requireFile(relativePath) {
  if (!fs.existsSync(path.join(root, relativePath))) {
    failures.push(`missing ${relativePath}`);
  }
}

function requireAbsent(relativePath, reason) {
  if (fs.existsSync(path.join(root, relativePath))) {
    failures.push(`${relativePath} must stay absent: ${reason}`);
  }
}

function requirePathInsidePlugin(relativePath, label) {
  const normalized = path.posix.normalize(relativePath);
  if (!relativePath.startsWith("./") || normalized.split("/").includes("..")) {
    failures.push(`${label} must be a ./-prefixed path inside the plugin`);
    return;
  }
  requireFile(normalized);
}

function requireVersion(manifest, label, expectedVersion) {
  if (manifest.version !== expectedVersion) {
    failures.push(
      `${label} version ${manifest.version || "<missing>"} does not match ${expectedVersion}`
    );
  }
}

const packageJson = readJson("npm/package.json");
const cargoVersion = readText("Cargo.toml").match(
  /^version\s*=\s*"([^"]+)"/m
);
if (!cargoVersion) {
  failures.push("Cargo.toml must declare a package version");
} else if (cargoVersion[1] !== packageJson.version) {
  failures.push(
    `Cargo.toml version ${cargoVersion[1]} does not match npm version ${packageJson.version}`
  );
}

const claude = readJson(".claude-plugin/plugin.json");
const cursorPlugin = readJson(".cursor-plugin/plugin.json");
const serverManifest = readJson("server.json");
const mcp = readJson("mcp.json");
const claudeMarketplace = readJson(".claude-plugin/marketplace.json");

if (claude.name !== "codex-browser") {
  failures.push(".claude-plugin/plugin.json name must remain codex-browser");
}
requireVersion(claude, ".claude-plugin/plugin.json", packageJson.version);
requirePathInsidePlugin(claude.skills, ".claude-plugin/plugin.json skills");
requirePathInsidePlugin(claude.mcpServers, ".claude-plugin/plugin.json mcpServers");

if (cursorPlugin.name !== "codex-browser") {
  failures.push(".cursor-plugin/plugin.json name must remain codex-browser");
}
requireVersion(cursorPlugin, ".cursor-plugin/plugin.json", packageJson.version);
requirePathInsidePlugin(cursorPlugin.skills, ".cursor-plugin/plugin.json skills");
requirePathInsidePlugin(cursorPlugin.mcpServers, ".cursor-plugin/plugin.json mcpServers");
if (cursorPlugin.mcpServers !== "./mcp.json") {
  failures.push(".cursor-plugin/plugin.json must reuse root ./mcp.json");
}

requireVersion(serverManifest, "server.json", packageJson.version);
if (packageJson.mcpName !== serverManifest.name) {
  failures.push(`npm/package.json mcpName must equal server.json name (${serverManifest.name})`);
}
// The official MCP registry rejects a description longer than 100 characters.
if (typeof serverManifest.description === "string" && serverManifest.description.length > 100) {
  failures.push(
    `server.json description must be at most 100 characters for the MCP registry (${serverManifest.description.length})`
  );
}
const npmPkg = (serverManifest.packages || []).find(
  (p) => p.registryType === "npm" && p.identifier === "@delicious233/codex-browser-bridge"
);
if (!npmPkg) {
  failures.push("server.json must list npm package @delicious233/codex-browser-bridge");
} else if (npmPkg.version !== packageJson.version) {
  failures.push(
    `server.json npm package version ${npmPkg.version || "<missing>"} does not match ${packageJson.version}`
  );
}
if (claude.author && claude.author.name !== "DeliciousBuding") {
  failures.push(".claude-plugin/plugin.json author.name must remain DeliciousBuding");
}

const mcpSchema = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";
if (mcp.$schema !== mcpSchema) {
  failures.push(`mcp.json must use ${mcpSchema}`);
}
if (claude.mcpServers !== "./mcp.json") {
  failures.push(
    "Claude manifest must reuse root mcp.json to avoid a duplicate .mcp.json server"
  );
}
requireAbsent(
  ".mcp.json",
  "a project-level copy makes Claude start the plugin MCP twice"
);
requireAbsent(
  "plugin.json",
  "Codex/ChatGPT desktop use native browser integration; the bridge is not a Codex plugin"
);
requireAbsent(
  ".codex-plugin",
  "Codex/ChatGPT desktop use native browser integration; the bridge is not a Codex plugin"
);
requireAbsent(
  ".agents/plugins/marketplace.json",
  "the repository no longer publishes a Codex marketplace"
);

const expectedServers = { "codex-browser": "native-browser", "codex-computer": "computer" };
if (Object.keys(mcp.mcpServers || {}).length !== Object.keys(expectedServers).length) {
  failures.push("plugin must register Browser Use and Computer Use separately");
}
for (const [name, surface] of Object.entries(expectedServers)) {
  const server = mcp.mcpServers?.[name];
  if (!server) {
    failures.push(`mcp.json must define mcpServers.${name}`);
    continue;
  }
  if (server.type !== "stdio") failures.push(`${name} must use stdio`);
  if (server.command !== "npx") failures.push(`${name} must use npx`);
  const expectedArgs = [
    "-y", `@delicious233/codex-browser-bridge@${packageJson.version}`,
    "--surface", surface, "--mode", "mcp",
  ];
  if (JSON.stringify(server.args) !== JSON.stringify(expectedArgs)) {
    failures.push(`${name} args must be ${expectedArgs.join(" ")}`);
  }
  if (server.env?.CODEX_BRIDGE_PROFILE) {
    failures.push(`${name} must use the installed native catalog without a bridge profile`);
  }
}

const claudeEntry = claudeMarketplace.plugins && claudeMarketplace.plugins[0];
if (!claudeEntry || claudeEntry.name !== "codex-browser") {
  failures.push("Claude marketplace must list codex-browser");
} else if (claudeEntry.source !== "./") {
  failures.push("Claude marketplace source must point at the plugin repository root");
}
if (
  !claudeMarketplace.owner ||
  claudeMarketplace.owner.name !== "DeliciousBuding"
) {
  failures.push("Claude marketplace owner must remain DeliciousBuding");
}

const installCommand =
  "claude plugin install codex-browser --marketplace DeliciousBuding/codex-browser-bridge";
for (const readme of ["README.md", "README.zh-CN.md"]) {
  if (!readText(readme).includes(installCommand)) {
    failures.push(`${readme} must include the one-command Claude plugin install`);
  }
  if (!readText(readme).includes(packageJson.name)) {
    failures.push(`${readme} must reference the canonical npm package ${packageJson.name}`);
  }
}

const examplesRoot = path.join(root, "examples");
for (const filename of fs.readdirSync(examplesRoot).filter((name) => name.endsWith(".json"))) {
  const config = readJson(path.join("examples", filename));
  const openCode = filename === "opencode.json";
  const vsCode = filename === "vscode.json";
  const servers = openCode ? config.mcp : vsCode ? config.servers : config.mcpServers;
  const implicitStdio = ["antigravity.json", "native-browser.json", "native-computer-use.json"].includes(filename);
  const names = filename === "native-browser.json" ? ["codex-browser"]
    : filename === "native-computer-use.json" ? ["codex-computer"] : Object.keys(expectedServers);
  if (Object.keys(servers || {}).length !== names.length) failures.push(`examples/${filename}: unexpected server count`);
  for (const name of names) {
    const server = servers?.[name];
    const label = `examples/${filename} ${name}`;
    if (!server || (openCode ? !Array.isArray(server.command) || server.args !== undefined
      : typeof server.command !== "string" || !Array.isArray(server.args))) {
      failures.push(`${label}: invalid command configuration`);
      continue;
    }
    const type = openCode ? "local" : "stdio";
    if ((server.type !== undefined || openCode || vsCode) && server.type !== type) {
      failures.push(`${label}: type must be ${type}`);
    }
    if ((server.transport !== undefined || (!openCode && !vsCode && !implicitStdio)) && server.transport !== "stdio") {
      failures.push(`${label}: transport must be stdio`);
    }
    const [command, ...args] = openCode ? server.command : [server.command, ...server.args];
    if (command === "npx") {
      if (args.shift() !== "-y" || args.shift() !== `${packageJson.name}@${packageJson.version}`) {
        failures.push(`${label}: npx must launch the pinned bridge package`);
      }
    } else if (command !== "codex-browser-bridge") {
      failures.push(`${label}: unknown executable ${command}`);
    }
    const pairs = [args.slice(0, 2), args.slice(2)];
    if (args.length !== 4 || !pairs.some(([key, value]) => key === "--surface" && value === expectedServers[name]) ||
        !pairs.some(([key, value]) => key === "--mode" && value === "mcp")) {
      failures.push(`${label}: expected --surface ${expectedServers[name]} and --mode mcp`);
    }
  }
}

const skillRoot = path.join(root, "skills", "codex-browser");
requireFile("skills/codex-browser/SKILL.md");
const skillText = readText("skills/codex-browser/SKILL.md");
for (const reference of fs.readdirSync(path.join(skillRoot, "references"))) {
  if (reference.endsWith(".md")) {
    requireFile(path.join("skills", "codex-browser", "references", reference));
    if (!skillText.includes(`references/${reference}`)) {
      failures.push(`skills/codex-browser/SKILL.md must link or remove orphaned references/${reference}`);
    }
  }
}

if (failures.length) {
  console.error("Plugin surface check failed:");
  for (const failure of failures) console.error(`  ${failure}`);
  process.exit(1);
}

console.log(`plugin surface ok (${packageJson.version}, Claude plugin)`);
