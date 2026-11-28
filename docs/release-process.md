# Release Process

This project uses explicit SemVer tags, a curated changelog, GitHub Release assets, and npm provenance publishing.

## Versioning

- Use SemVer: `MAJOR.MINOR.PATCH`.
- Release tags must be annotated tags named `vX.Y.Z`.
- Pre-release tags may use SemVer pre-release syntax, for example `v2.0.0-beta.1`.
- `Cargo.toml`, `Cargo.lock`, `npm/package.json`, `.claude-plugin/plugin.json`,
  `.cursor-plugin/plugin.json`, `server.json`, and npm pins in `mcp.json` and `examples/*.json`
  must match the tag without the leading `v`.
- npm publishes stable versions to the `latest` dist-tag and SemVer pre-release versions to the `next` dist-tag.
- Rust MSRV is part of the compatibility contract. Do not raise `rust-version` unless the release notes call it out.

## Changelog

`CHANGELOG.md` (English) and `CHANGELOG.zh-CN.md` (Chinese) follow the Keep a Changelog shape and carry the same `## [Unreleased]` and `## [X.Y.Z] - YYYY-MM-DD` headings:

```markdown
## [Unreleased]

## [X.Y.Z] - YYYY-MM-DD

### Added
### Changed
### Fixed
### Security
```

Use only sections that have entries. Keep pending changes under `Unreleased`, then move them into the release section in the release PR. Release automation requires a non-empty dated `## [X.Y.Z] - YYYY-MM-DD` section in each changelog for the tag being released.

Write one change per bullet and keep every bullet on a single line; do not hard-wrap at a fixed column. Streamline an entry instead of appending clauses, because GitHub Release notes render the same paragraphs in a narrower column.

`node scripts/render-release-notes.js --version X.Y.Z [--prev-tag vA.B.C] [--strict-zh] [--out file]` renders the GitHub Release body. It reads both changelogs in order, rewrites relative Markdown links to the tagged repository tree, appends one shared `### Install` block, and adds a compare link to the previous SemVer tag (auto-detected from git tags unless `--prev-tag` is passed). Release validation and rendering use `--strict-zh` to require a non-empty Chinese section. Historical previews can omit that flag.

## Commit and PR Style

- Use Conventional Commits prefixes: `feat:`, `fix:`, `docs:`, `test:`, `ci:`, `chore:`, `refactor:`.
- Prefer one logical change per commit.
- Tag the reviewed release commit after it lands on `main`. It includes:
  - version bumps in all version files and MCP package pins listed above
  - changelog section for `X.Y.Z`
  - README, skill, plugin, and example changes needed for user-facing behavior

## Release Automation Contract

The release workflow must:

1. Validate the annotated SemVer tag, version files, dated changelog section, and exact tag commit SHA.
   Manual release dispatch must run from the same branch as `main`; dispatching the workflow from another branch or fork ref is rejected before any publish job receives OIDC credentials.
2. Validate the plugin surface and run the `supply-chain` job (`cargo deny check`) against that commit. All platform checks and the supply-chain gate must pass before the release job starts.
3. Build the Windows x64 and arm64 executables once in the Windows test job, run `--version` on x64 and upload both executables as a workflow artifact. The Linux jobs build on native Ubuntu 24.04 x64 and arm64 runners. The macOS job builds both targets on `macos-15`.
4. Download the tested binaries in the release job and generate `checksums.txt` for all six assets.
5. Generate GitHub artifact attestations for all six binaries and the checksum file.
6. Stage the checksum file as a workflow artifact for npm package embedding.
7. If the npm version already exists, compare its embedded checksums with the current binaries. A registry error other than a missing version aborts the release.
8. For an existing public GitHub Release, download its checksums and binaries, compare the checksum list with this run, then verify each downloaded binary. Any difference stops publication. Matching assets are reused even if npm has never published this version.
9. For a new or draft release, stage the bilingual notes and assets, replace partial draft uploads, then publish the GitHub Release so the npm installer can download public binaries.
10. Embed release checksums into the npm package and bundle the complete
    `skills/codex-browser/` tree, including its reference files, plus
    `examples/` before `npm pack` or `npm publish`.
11. Publish npm via Trusted Publishing/OIDC, with no long-lived npm write token in GitHub secrets.

## npm Trusted Publishing

The `publish-npm` job uses npm Trusted Publishing. Before the first release, configure the npm package trusted publisher with:

- owner/repository: `DeliciousBuding/codex-browser-bridge`
- workflow filename: `release.yml`
- allowed action: `npm publish`

The workflow uses GitHub-hosted runners, `id-token: write`, Node 24, npm >= 11.5.1, and npm's OIDC authentication path. `actions/setup-node` steps in the release workflow set `package-manager-cache: false` so release and publish jobs do not restore dependency caches. Do not add `NODE_AUTH_TOKEN` back to the publish step unless the project intentionally reverts to token-based publishing and updates this document at the same time.

If the first npm publish fails after GitHub publication, fix the npm blocker and rerun the failed job while the checksum artifact is available. A full workflow rerun verifies the public assets before continuing. If rebuilt binaries differ, investigate the mismatch and use a new version for changed binaries.

CI and release jobs use explicit `timeout-minutes`, with tighter step timeouts around Rust tests and coverage. Keep those limits in place when editing workflows so a harness regression fails instead of consuming the default GitHub runner timeout.

## Binary Platform Contract

| Platform | Rust target | Release asset |
| --- | --- | --- |
| Windows x64 | `x86_64-pc-windows-msvc` | `codex-browser-bridge.exe` |
| Windows arm64 | `aarch64-pc-windows-msvc` | `codex-browser-bridge-arm64.exe` |
| Linux x64 (GNU) | `x86_64-unknown-linux-gnu` | `codex-browser-bridge-linux-x64-gnu` |
| Linux arm64 (GNU) | `aarch64-unknown-linux-gnu` | `codex-browser-bridge-linux-arm64-gnu` |
| macOS arm64 | `aarch64-apple-darwin` | `codex-browser-bridge-darwin-arm64` |
| macOS x64 | `x86_64-apple-darwin` | `codex-browser-bridge-darwin-x64` |

Linux release binaries require glibc >= 2.39, matching the Ubuntu 24.04 build
environment. The npm installer checks the runtime glibc version before any
download and rejects musl/Alpine, older glibc, and unsupported CPU
architectures. The `gnu` asset suffix is intentional; no musl binary is
published. Source builds on other environments are separate from this
prebuilt-binary compatibility promise.

macOS release binaries are built on `macos-15`; the arm64 target builds
natively and the x64 target is cross-compiled from that Apple Silicon runner.
CI and release automation do not exercise macOS TCC/Accessibility prompts.
Users must grant the installed runtime the Accessibility and Screen Recording
permissions macOS asks for before desktop control or screenshots work.

After SHA-256 verification, the installer writes Linux and macOS binaries as
`bin/codex-browser-bridge` with executable mode `0755`; Windows continues to
use `bin/codex-browser-bridge.exe`. The npm command wrapper uses the same
platform resolver as the installer. Installing a binary does not itself
provide a running browser bridge endpoint; runtime prerequisites still apply.

## Provenance and Verification

- npm provenance is generated by npm Trusted Publishing for this public package.
- GitHub artifact attestations are generated for all six assets in the platform table and `checksums.txt`. All six hashes are embedded in the npm package and checked by the same-version rerun guard.
- Users can verify downloaded release assets with `gh attestation verify <file> -R DeliciousBuding/codex-browser-bridge` and compare `sha256sum` output with `checksums.txt`.
- External GitHub Actions are pinned to full commit SHAs. Keep the adjacent version comments current when updating those pins, and run `node scripts/check-actions-pinned.js` before pushing workflow changes.

## Local Preflight

Run before tagging:

```bash
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
node scripts/check-actions-pinned.js
node scripts/check-release-contract.js
node scripts/check-plugin-surface.js
claude plugin validate --strict .
cd npm && npm test
```

Then verify package contents from the repository root:

```bash
cd npm
npm run check:package
```

Render and read the release notes before tagging:

```bash
node scripts/render-release-notes.js --version X.Y.Z --strict-zh
```

`npm prepack` stages the root `README.md`, `LICENSE`, `skills/`, and `examples/`
directories into the npm package before `npm pack`, `npm publish`, or
`npm run check:package`. The package-content check verifies every skill
reference, not only `SKILL.md`.

For changes to a native entry, verify the candidate binary against the
installed runtime. Record MCP connectivity separately from actual operations:
`doctor` and `mcp list` establish startup and catalog availability; a disposable
fixture establishes input and cleanup. Keep blocked approvals and untested
client/platform combinations separate from passes. Store raw traces privately.

## Claude Plugin Distribution

The repository default branch is the Claude plugin source; each release tag
pins the same committed plugin version. Before tagging, verify that:

- `.claude-plugin/plugin.json` and `.claude-plugin/marketplace.json` resolve the
  repository root and reuse `mcp.json`.
- `mcp.json` launches the pinned npm package through `npx` for both native
  services. Both package pins must equal `plugin.json`, `npm/package.json`,
  and the release tag.
- The plugin does not bundle platform executables. The first MCP start
  downloads the package and binary; a global npm install remains an optional
  warm path and is required for the manual MCP examples.
- Each server's catalog comes from its installed runtime and launch policy.
- No Codex plugin manifest or Codex marketplace is present. Codex / ChatGPT
  desktop use native browser integration and do not install this bridge as a
  plugin.

Run a fresh-profile marketplace smoke test on Windows before announcing the
release:

```powershell
$env:CLAUDE_CONFIG_DIR = Join-Path $env:TEMP "codex-browser-plugin-smoke"
claude plugin install codex-browser --marketplace DeliciousBuding/codex-browser-bridge
claude plugin details codex-browser
claude mcp list
```

The install must report `codex-browser@codex-browser-bridge`, the details view
must list one skill and two MCP servers. With both native runtimes configured,
`claude mcp list` must show `plugin:codex-browser:codex-browser` and
`plugin:codex-browser:codex-computer` connected.

The GitHub Release is published before npm. Do not announce the plugin upgrade
until the `publish-npm` job finishes; `npx` cannot install the new package
version before npm has it.
