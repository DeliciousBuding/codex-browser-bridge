#!/usr/bin/env node
"use strict";

const fs = require("fs");
const path = require("path");

const root = process.cwd();
const failures = [];
const read = file => fs.readFileSync(file, "utf8");
const fail = message => failures.push(message);
const changelogPath = path.join(root, "CHANGELOG.md");
const changelogZhPath = path.join(root, "CHANGELOG.zh-CN.md");
const pkg = JSON.parse(read(path.join(root, "npm", "package.json")));

// Workflows in this repository use two-space block mappings and inline needs
// lists. Scope each assertion to its job, step or input before inspecting it.
function readWorkflow(name, requiredJobs) {
  const text = read(path.join(root, ".github", "workflows", name)).replace(/\r\n/g, "\n");
  const jobs = {};
  const body = (text.split(/^jobs: *$/m)[1] || "").split(/^\S/m)[0];
  const sections = body.split(/^  ([\w-]+): *$/m);
  for (let index = 1; index < sections.length; index += 2) {
    const id = sections[index];
    jobs[id] = sections[index + 1];
    if (!/^    timeout-minutes: [1-9]\d* *$/m.test(jobs[id])) {
      fail(`${name}: ${id} needs a positive timeout-minutes`);
    }
  }
  for (const id of requiredJobs) {
    if (!jobs[id]) fail(`${name}: missing ${id} job`);
  }
  return { text, jobs };
}

function steps(job = "") {
  return job.split(/^      - /m).slice(1);
}

function actionStep(job, action) {
  return steps(job).find(step => step.split("\n").some(line =>
    line.startsWith(`uses: ${action}@`) || line.startsWith(`        uses: ${action}@`)
  )) || "";
}

function stepRun(step) {
  const run = step.split(/^(?:        )?run: /m)[1] || "";
  const block = /^[|>][+-]? *(?:#.*)?\n/.exec(run);
  if (block) return run.slice(block[0].length).split(/^ {0,8}\S/m)[0];
  return run.split("\n")[0];
}

function runSteps(job) {
  return steps(job).map(stepRun);
}

function commandStep(job, command) {
  return runSteps(job).find(run => run.includes(command)) || "";
}

function requireNeeds(job, required, label) {
  const list = (job?.match(/^    needs: (.+)$/m)?.[1] || "").replace(/[\[\]]/g, "").split(",").map(x => x.trim());
  for (const id of required) if (!list.includes(id)) fail(`${label} must depend on ${id}`);
}

const release = readWorkflow("release.yml", ["validate-release", "supply-chain", "test", "test-lib", "test-macos", "release", "publish-npm"]);
const ci = readWorkflow("ci.yml", ["lint", "rust", "build-windows", "test-lib", "macos", "npm"]);
readWorkflow("supply-chain.yml", ["cargo-deny"]);
for (const [name, job] of Object.entries(ci.jobs)) {
  for (const step of steps(job)) {
    const command = stepRun(step).match(/^\s*(cargo (?:test --locked|llvm-cov))\b/m);
    if (command && !/^(?:        )?timeout-minutes: [1-9]\d* *(?:#.*)?$/m.test(step)) {
      fail(`ci.yml: ${name}: ${command[1]} needs a positive step timeout-minutes`);
    }
  }
}
const validate = release.jobs["validate-release"];
const stage = release.jobs.release;
const publish = release.jobs["publish-npm"];
const supply = release.jobs["supply-chain"];
requireNeeds(stage, ["validate-release", "supply-chain", "test", "test-lib", "test-macos"], "release");
requireNeeds(supply, ["validate-release"], "supply-chain");
requireNeeds(publish, ["release", "validate-release"], "publish-npm");

if (!/tags:\s*\["v\*"\]/.test(release.text)) fail("release must trigger on v* tags");
const tagCheck = commandStep(validate, 'git -C "$WORKDIR" rev-parse "$TAG^{commit}"');
if (!tagCheck.includes('"$WORKFLOW_REF" != "refs/heads/main"') || !steps(validate)[0]?.includes(tagCheck)) {
  fail("validate-release must check the dispatch branch and resolve the annotated tag before checkout");
}
for (const [name, job] of Object.entries(release.jobs)) {
  const ref = name === "validate-release" ? "steps.validate" : "needs.validate-release";
  if (!actionStep(job, "actions/checkout").includes(`ref: \${{ ${ref}.outputs.commit_sha }}`)) fail(`${name} must check out the validated commit`);
  for (const step of steps(job)) {
    if (step.includes("uses: actions/setup-node@") && (!/^          package-manager-cache: false *$/m.test(step) || /^          cache:/m.test(step))) {
      fail(`${name}: disable dependency caching on each setup-node step`);
    }
    if (/uses: (?:Swatinem\/rust-cache|actions\/cache(?:\/[^@\s]+)?)@/i.test(step)) fail(`${name}: release builds must not use dependency caches`);
  }
  for (const run of runSteps(job)) {
    if (/\$\{\{\s*(github\.event\.inputs|inputs\.|github\.ref(?:_name)?\b)/.test(run)) fail(`${name}: pass unvalidated ref/input values through env`);
  }
}
if (!actionStep(supply, "EmbarkStudios/cargo-deny-action").includes("command: check")) fail("supply-chain must run cargo-deny check");
if (!commandStep(validate, "node scripts/check-plugin-surface.js")) fail("validate-release must check the plugin surface");
for (const command of ["cargo fmt --all -- --check", ...["actions-pinned", "release-contract", "plugin-surface"].map(name => `node scripts/check-${name}.js`)]) {
  if (!commandStep(ci.jobs.lint, command)) fail(`lint must run ${command}`);
}
for (const target of ["x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"]) {
  for (const job of [ci.jobs["build-windows"], release.jobs.test]) {
    if (!commandStep(job, `cargo build --locked --release --target ${target}`)) fail(`Windows build missing ${target}`);
  }
}
for (const job of [ci.jobs.rust, release.jobs.test]) {
  if (!commandStep(job, "cargo clippy --locked --all-targets -- -D warnings")) fail("Windows Clippy must lint all targets");
}
for (const job of [ci.jobs["test-lib"], release.jobs["test-lib"]]) {
  for (const [os, target] of [["ubuntu-24.04", "x86_64-unknown-linux-gnu"], ["ubuntu-24.04-arm", "aarch64-unknown-linux-gnu"]]) {
    if (!job?.includes(`- os: ${os}\n            target: ${target}`)) fail(`Linux matrix must build ${target} natively on ${os}`);
  }
}
for (const job of [ci.jobs.macos, release.jobs["test-macos"]]) {
  if (!job?.includes("runs-on: macos-15") || !job.includes("aarch64-apple-darwin") || !job.includes("x86_64-apple-darwin")) fail("macOS must cover both release targets on macos-15");
}
if (actionStep(stage, "dtolnay/rust-toolchain") || commandStep(stage, "cargo build")) fail("release must consume the tested artifacts without rebuilding");
const download = actionStep(stage, "actions/download-artifact");
if (!download.includes("pattern: codex-browser-bridge*\n") || !download.includes("merge-multiple: true")) fail("release must download all platform artifacts");

const assets = ["codex-browser-bridge.exe", "codex-browser-bridge-arm64.exe", "codex-browser-bridge-linux-x64-gnu", "codex-browser-bridge-linux-arm64-gnu", "codex-browser-bridge-darwin-arm64", "codex-browser-bridge-darwin-x64"];
const windowsUpload = actionStep(release.jobs.test, "actions/upload-artifact");
for (const file of assets.slice(0, 2)) if (!windowsUpload.includes(`            ${file}\n`)) fail(`test must upload ${file}`);
const checksums = commandStep(stage, "sha256sum ");
const guard = commandStep(stage, 'npm pack "$PACKAGE_NAME@$VERSION"');
const attest = actionStep(stage, "actions/attest").split("subject-path: |")[1]?.trim().split(/\s+/) || [];
const staging = commandStep(stage, "gh release upload");
const upload = staging.split('gh release upload "$TAG"')[1]?.split("--clobber")[0]?.trim().split(/[\s\\]+/) || [];
const embed = commandStep(publish, '"checksums.json"');
for (const file of [...assets, "checksums.txt"]) {
  if (!attest.includes(file) || !upload.includes(file)) fail(`release must attest and upload ${file}`);
  if (assets.includes(file) && (!checksums.split(/\s+/).includes(file) || !guard.includes(`"${file}"`) || !embed.includes(`"${file}"`))) fail(`missing checksum generation, drift guard or npm embedding for ${file}`);
}
if (!guard.includes('publishedFiles[file] !== current[file]') || !guard.includes("E404")) fail("verify existing npm package hashes and distinguish npm lookup failures");
if (!commandStep(publish, 'npm view "$PACKAGE_NAME@$VERSION"').includes("E404")) fail("publish-npm must distinguish a missing version from registry failures");
if (!staging.includes('gh release view "$TAG" --json isDraft') || !/false\)[\s\S]*?gh release download[\s\S]*?cmp checksums\.txt[\s\S]*?sha256sum --check checksums\.txt[\s\S]*?exit 0[\s\S]*?gh release upload/.test(staging)) fail("verify and reuse public release assets before draft uploads");
if (!/gh release create "\$TAG"[\s\\]+--draft/.test(staging)) fail("stage new releases as drafts");
if (!commandStep(stage, "scripts/render-release-notes.js").includes("--strict-zh")) fail("published notes require both changelog sections");
if (!/^    runs-on: ubuntu-latest$/m.test(publish) || !/^      id-token: write$/m.test(publish) || !/^      contents: read$/m.test(publish)) fail("publish-npm needs a hosted runner, OIDC and read-only contents");
if (/NODE_AUTH_TOKEN|NPM_TOKEN/.test(release.text)) fail("release must use npm Trusted Publishing without token credentials");
if (!actionStep(publish, "actions/setup-node").includes('node-version: "24"') || !commandStep(publish, "npm --version").includes("npm >= 11.5.1")) fail("publish-npm requires Node 24 and npm >= 11.5.1");
if (!commandStep(publish, "npm publish --access public --tag")) fail("publish-npm must set public access and dist-tag");

function changelogHeadings(file) {
  if (!fs.existsSync(file)) return null;
  return fs
    .readFileSync(file, "utf8")
    .split(/\r?\n/)
    .filter((line) => /^## \[[^\]]+\]/.test(line))
    .map((line) => line.trim());
}

const headingsEn = changelogHeadings(changelogPath);
const headingsZh = changelogHeadings(changelogZhPath);
if (!headingsEn) {
  fail("CHANGELOG.md must exist");
} else if (!headingsZh) {
  fail("CHANGELOG.zh-CN.md must exist");
} else {
  for (const heading of headingsEn) {
    if (!headingsZh.includes(heading)) fail(`CHANGELOG.zh-CN.md is missing section ${heading}`);
  }
  for (const heading of headingsZh) {
    if (!headingsEn.includes(heading)) fail(`CHANGELOG.md is missing section ${heading}`);
  }
}

for (const [name, file] of [["CHANGELOG.md", changelogPath], ["CHANGELOG.zh-CN.md", changelogZhPath]]) {
  if (!fs.existsSync(file)) continue;
  const lines = read(file).split(/\r?\n/);
  const indented = lines.findIndex((line) => /^ {2,}\S/.test(line));
  if (indented >= 0) {
    fail(`${name}:${indented + 1} is indented; keep changelog bullets on single lines without hard wraps`);
  }
}

if (pkg.name !== "@delicious233/codex-browser-bridge") {
  fail("npm package name drifted from @delicious233/codex-browser-bridge");
}
if (pkg.private !== false) {
  fail("npm package must remain public (private=false)");
}
if (JSON.stringify(pkg.os) !== JSON.stringify(["win32", "linux", "darwin"]) ||
    JSON.stringify(pkg.cpu) !== JSON.stringify(["x64", "arm64"])) {
  fail("npm package platform metadata must match the Windows/Linux/macOS x64/arm64 release matrix");
}
if (!pkg.repository || !String(pkg.repository.url).includes("DeliciousBuding/codex-browser-bridge")) {
  fail("npm package repository.url must point at DeliciousBuding/codex-browser-bridge");
}
if (pkg.repository && pkg.repository.directory !== "npm") {
  fail("npm package repository.directory must remain npm");
}

if (failures.length) {
  console.error("Release automation contract check failed:");
  for (const failure of failures) console.error(`  ${failure}`);
  process.exit(1);
}

console.log("release contract ok");
