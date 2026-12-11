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
  // Block scalar content is literal text, so a `uses:` line inside `run: |`
  // or `env: SAMPLE: |` is never read as a workflow key.
  let blockPending = false;
  let blockIndent = null;

  const check = (index, line, spec) => {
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
  };
  const flowUses = (text) => {
    const uses = /(?:^|[{,]\s*)uses:\s*([^,}]+)/.exec(text.trim());
    return uses ? uses[1].split(/[#\s]/, 1)[0].replace(/^["']|["']$/g, "") : null;
  };

  lines.forEach((line, index) => {
    if (blockPending || blockIndent !== null) {
      if (line.trim() === "") return;
      const contentIndent = line.length - line.trimStart().length;
      if (blockPending) {
        blockIndent = contentIndent;
        blockPending = false;
        return;
      }
      if (contentIndent >= blockIndent) return;
      blockIndent = null;
    }

    // Track the indentation of mapping keys, including the first key after
    // a sequence dash.
    const field = /^( *)(- +)?(["']?)([\w.-]+)\3:(?:\s+(.*)|$)/.exec(line);
    if (!field) {
      // Flow-style step: `- { uses: example/action@<sha> } # v1`.
      const flow = /^( *)- +\{(.*)\}/.exec(line);
      const scalar = /^( *)- +[|>][0-9+-]*\s*(#.*)?$/.exec(line);
      if (scalar) blockPending = true;
      if (!flow) return;
      while (parents.length && parents.at(-1).indent > flow[1].length) parents.pop();
      if (!(parents[0]?.key === "jobs" && parents.length === 3 && parents[2].key === "steps")) return;
      const spec = flowUses(flow[2]);
      if (spec) check(index, line, spec);
      return;
    }
    const [, spaces, dash = "", , key, value = ""] = field;
    const indent = spaces.length + dash.length;
    const parentIndentLimit = dash ? spaces.length : indent - 1;
    while (parents.length && parents.at(-1).indent > parentIndentLimit) parents.pop();
    const job = parents[0]?.key === "jobs" && parents.length === 2 && !dash;
    const step = parents[0]?.key === "jobs" && parents.length === 3 && parents[2].key === "steps";
    const jobFlow = parents[0]?.key === "jobs" && parents.length === 1;
    parents.push({ key, indent });
    if (/^[|>][0-9+-]*\s*(#.*)?$/.test(value)) blockPending = true;
    if (key === "uses" && (job || step)) {
      check(index, line, value.split(/[#\s]/, 1)[0].replace(/^["']|["']$/g, ""));
    } else if (value.startsWith("{") && jobFlow) {
      // Flow-style job: `build: { uses: example/tools/.github/workflows/ci.yml@<sha> } # v1`.
      const spec = flowUses(value);
      if (spec) check(index, line, spec);
    }
  });
}

if (failures.length) {
  console.error("GitHub Actions must pin external actions to full commit SHAs:");
  for (const failure of failures) console.error(`  ${failure}`);
  process.exit(1);
}

console.log("github action pins ok");
