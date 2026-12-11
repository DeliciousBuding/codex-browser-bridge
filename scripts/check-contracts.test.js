const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const repo = path.join(__dirname, "..");

function fixture(t, files = []) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "codex-bridge-contract-"));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  for (const file of files) fs.cpSync(path.join(repo, file), path.join(root, file), { recursive: true });
  return root;
}

function run(script, cwd, args = []) {
  const result = spawnSync(process.execPath, [script, ...args], { cwd, encoding: "utf8", timeout: 5000 });
  if (result.error) throw result.error;
  return result;
}

test("external step actions and reusable workflows require pinned SHAs", t => {
  const root = fixture(t);
  const workflows = path.join(root, ".github", "workflows");
  fs.mkdirSync(workflows, { recursive: true });
  const file = path.join(workflows, "ci.yml");
  const script = path.join(__dirname, "check-actions-pinned.js");
  const yaml = `env:
  SAMPLE: |
    steps:
      - uses: example/sample@v1
jobs:
  reusable:
    uses: example/tools/.github/workflows/ci.yml@${"b".repeat(40)} # v1
  local:
    uses: ./.github/workflows/x.yml
  flow:
    steps:
      - { uses: example/flow@${"c".repeat(40)} } # v1
      - run: |1
       cat > out.yml <<'YAML'
       uses: example/literal-indented@v1
       YAML
  flowjob: { uses: example/tools/.github/workflows/ci.yml@${"d".repeat(40)} } # v1
  check:
    steps:
      # uses: example/comment@v1
      - run: |-
          cat <<'EOF'
          uses: example/literal@v1
          - uses: example/shell-list@v1
          EOF
      - name: Folded command
        run: >
          uses: example/folded@v1
      - uses: example/action@${"a".repeat(40)} # v1
        with:
          uses: example/input@v1
`;
  fs.writeFileSync(file, yaml);
  const valid = run(script, root);
  assert.equal(valid.status, 0, valid.stderr);
  fs.appendFileSync(file, "      -   uses: example/unpinned@v1\n      - name: Other step\n        uses: example/named@main\n");
  fs.appendFileSync(file, `      - { uses: example/flow-unpinned@v1 } # v1\n      - { uses: example/flow-nocomment@${"e".repeat(40)} }\n`);
  fs.appendFileSync(file, "  floating:\n    uses: example/tools/.github/workflows/ci.yml@v1\n  flowbad: { uses: example/tools/.github/workflows/ci.yml@v1 } # v1\n");
  const invalid = run(script, root);
  assert.equal(invalid.status, 1);
  assert.match(invalid.stderr, /full commit SHA: example\/unpinned@v1/);
  assert.match(invalid.stderr, /full commit SHA: example\/named@main/);
  assert.match(invalid.stderr, /full commit SHA: example\/tools\/\.github\/workflows\/ci\.yml@v1/);
  assert.match(invalid.stderr, /full commit SHA: example\/flow-unpinned@v1/);
  assert.match(invalid.stderr, /include the version or branch next to the pinned SHA/);
  assert.equal(invalid.stderr.match(/full commit SHA: example\/tools\/\.github\/workflows\/ci\.yml@v1/g).length, 2);
  // Literal text inside block scalars and inputs is never reported.
  for (const literal of ["example/literal@v1", "example/shell-list@v1", "example/folded@v1", "example/sample@v1", "example/input@v1", "example/literal-indented@v1"]) {
    assert.doesNotMatch(invalid.stderr, new RegExp(literal.replace("/", "\\/")));
  }
});

test("a job timeout cannot satisfy the CI test and coverage step timeouts", t => {
  const root = fixture(t, [".github/workflows", "npm/package.json", "CHANGELOG.md", "CHANGELOG.zh-CN.md"]);
  const file = path.join(root, ".github", "workflows", "ci.yml");
  const yaml = fs.readFileSync(file, "utf8").replace(/\r\n/g, "\n");
  fs.writeFileSync(file, yaml.replace(/^        timeout-minutes: \d+\n/gm, "").replace(/run: \|\n/g, "run: |-\n"));
  const invalid = run(path.join(__dirname, "check-release-contract.js"), root);
  assert.equal(invalid.status, 1);
  for (const job of ["rust", "test-lib", "macos"]) {
    assert.ok(invalid.stderr.includes(`${job}: cargo test --locked needs a positive step timeout-minutes`), invalid.stderr);
  }
  assert.match(invalid.stderr, /coverage: cargo llvm-cov needs a positive step timeout-minutes/);
});

test("plugin example transports follow each client's local command schema", t => {
  const root = fixture(t, ["scripts/check-plugin-surface.js", "npm/package.json", "Cargo.toml", ".claude-plugin",
    ".cursor-plugin", "server.json", "mcp.json", "README.md", "README.zh-CN.md", "examples", "skills"]);
  const cases = [
    ["vscode", "servers", "type", "http"], ["opencode", "mcp", "type", "remote"],
    ["cursor", "mcpServers", "transport", "sse"], ["claude-code", "mcpServers", "transport", undefined],
    ["antigravity", "mcpServers", "type", "http"],
  ];
  for (const [client, group, key, value] of cases) {
    const file = path.join(root, "examples", `${client}.json`);
    const config = JSON.parse(fs.readFileSync(file, "utf8"));
    config[group]["codex-browser"][key] = value;
    fs.writeFileSync(file, JSON.stringify(config));
  }
  const invalid = run(path.join(root, "scripts", "check-plugin-surface.js"), root);
  assert.equal(invalid.status, 1);
  for (const [client, , key] of cases) {
    assert.ok(invalid.stderr.includes(`examples/${client}.json codex-browser: ${key} must be `), invalid.stderr);
  }
});

test("release notes reject an invalid previous tag during argument parsing", () => {
  const script = path.join(__dirname, "render-release-notes.js");
  const invalid = run(script, repo, ["--version", "3.0.3", "--prev-tag", "bogus"]);
  assert.equal(invalid.status, 1);
  assert.match(invalid.stderr.trim(), /^render-release-notes: invalid --prev-tag bogus[^\n]*$/);
  assert.equal(invalid.stdout, "");
  const valid = run(script, repo, ["--version", "3.0.3", "--prev-tag", "v3.0.2-rc.1"]);
  assert.equal(valid.status, 0, valid.stderr);
  assert.match(valid.stdout, /\/compare\/v3\.0\.2-rc\.1\.\.\.v3\.0\.3/);
});
