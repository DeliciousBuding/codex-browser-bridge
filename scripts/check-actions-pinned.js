#!/usr/bin/env node
"use strict";

const fs = require("fs");
const path = require("path");

const workflowsDir = path.join(process.cwd(), ".github", "workflows");
const shaRef = /^[0-9a-f]{40}$/;
const failures = [];

function workflowFiles(dir) {
  if (!fs.existsSync(dir)) return [];
  return fs
    .readdirSync(dir, { withFileTypes: true })
    .filter((entry) => entry.isFile() && /\.ya?ml$/i.test(entry.name))
    .map((entry) => path.join(dir, entry.name));
}

const workflows = workflowFiles(workflowsDir);
if (workflows.length === 0) failures.push("no workflow files found in .github/workflows");
for (const file of workflows) {
  const rel = path.relative(process.cwd(), file).replace(/\\/g, "/");
  const lines = fs.readFileSync(file, "utf8").split(/\r?\n/);
  const parents = [];
  lines.forEach((line, index) => {
    // Track the indentation of mapping keys, including the first key after
    // a sequence dash. Lines in run blocks remain children of `run`.
    const field = /^( *)(- +)?(["']?)([\w.-]+)\3:(?:\s+(.*)|$)/.exec(line);
    if (!field) return;
    const [, spaces, dash = "", , key, value = ""] = field;
    const indent = spaces.length + dash.length;
    const parentIndentLimit = dash ? spaces.length : indent - 1;
    while (parents.length && parents.at(-1).indent > parentIndentLimit) parents.pop();
    const job = parents[0]?.key === "jobs" && parents.length === 2 && !dash;
    const step = parents[0]?.key === "jobs" && parents.length === 3 && parents[2].key === "steps";
    parents.push({ key, indent });
    if (key !== "uses" || !(job || step)) return;

    const spec = value.split(/[#\s]/, 1)[0].replace(/^["']|["']$/g, "");
    if (spec.startsWith("./") || spec.startsWith("../")) {
      return;
    }

    if (spec.startsWith("docker://")) {
      if (!/@sha256:[0-9a-f]{64}$/i.test(spec)) {
        failures.push(`${rel}:${index + 1}: docker action refs must use @sha256 digest: ${spec}`);
      }
      return;
    }

    const at = spec.lastIndexOf("@");
    if (at < 0) {
      failures.push(`${rel}:${index + 1}: missing @<sha> in ${spec}`);
      return;
    }

    const ref = spec.slice(at + 1);
    if (!shaRef.test(ref)) {
      failures.push(`${rel}:${index + 1}: action ref must be a full commit SHA: ${spec}`);
    }
    if (!/\s+#\s*\S/.test(line)) {
      failures.push(`${rel}:${index + 1}: include the version or branch next to the pinned SHA`);
    }
  });
}

if (failures.length) {
  console.error("GitHub Actions must pin external actions to full commit SHAs:");
  for (const failure of failures) console.error(`  ${failure}`);
  process.exit(1);
}

console.log("github action pins ok");
