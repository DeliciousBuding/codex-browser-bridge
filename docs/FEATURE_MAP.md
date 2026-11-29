# Feature Map & Verification Matrix

Concise map of the four active surfaces in `codex-browser-bridge`, their user entry points, deterministic verification commands, real-host verification paths, and known platform edges.

Detailed protocol contracts and historical verification logs live in [docs/native-computer-use.md](native-computer-use.md) and [ARCHITECTURE.md](../ARCHITECTURE.md).

## 1. Launch Discovery (`discover`)

- **Purpose**: Resolve a native Codex launch row (`node_repl` or `cua_repl`), validate executable/timeouts/environment policy, and report sanitized provenance (`config_source`) without leaking runtime secret values.
- **Entry points**:
  - `codex-browser-bridge --mode discover` (default `--surface native-browser` → `node_repl`)
  - `codex-browser-bridge --surface computer --mode discover` (`cua_repl`)
  - Optional `--native-config <MCP JSON>` for explicit launch rows
- **Deterministic verification**:
  - `cargo test --locked discovery_prefers_numeric_cache_versions_and_reports_provenance`
  - `cargo test --locked native_browser_discovers_its_own_toml_launch_row`
  - `cargo test --locked native::proptests::launch_environment`
  - `cargo test --locked native::proptests::numeric_versions`
  - `cargo test --locked native::proptests::config_errors_and_timeouts`
- **Live check**:
  - Run `--mode discover` with zero flags on a machine with Codex installed; verify `status: "launch_configuration_found"`, `config_source`, and `browser_client_url` (for `native-browser`).
- **Known platform edges**:
  - Empty `CODEX_HOME=""` or unset platform home (`USERPROFILE` on Windows, `HOME` on Unix) fails closed instead of reading relative `./config.toml`; pass `--native-config` when running without a home directory.
  - Bundled Codex `26.1120+` `unified-computer-use` launches `node_repl.exe` directly without `CUA_REPL_NODE_REPL_PATH`; the bridge validates that env var only when present.
  - Windows bare commands with dots in the stem (e.g. `node.v20`, `python3.12`) fall back to `PATHEXT` when exact match fails; empty `PATH` segments are skipped to prevent CWD hijacking.

## 2. MCP & CLI Relay (`bridge`: `--mode mcp` / `doctor` / `tools` / `call` / `batch`)

- **Purpose**: Thin, stateless, cancel-safe full-duplex JSON-RPC stdio relay owning one worker process tree per connection/invocation.
- **Entry points**:
  - MCP hosts: `codex-browser-bridge --surface native-browser|computer --mode mcp` (or via Claude plugin / `npx @delicious233/codex-browser-bridge`)
  - Health & CLI: `--mode doctor`, `tools [NAME]`, `call <NAME> [JSON]`, `batch`, optional `--image-dir <DIR>` + `--omit-inline-images`
- **Deterministic verification**:
  - `cargo test --locked` (72 unit + property tests and 37 process-tree integration tests on Windows; 71 + 37 on Linux)
  - `cargo clippy --locked --all-targets -- -D warnings`
  - `cargo deny check`
  - `npm --prefix npm test` & `npm --prefix npm run check:package`
  - `node scripts/check-actions-pinned.js && node scripts/check-release-contract.js && node scripts/check-plugin-surface.js`
- **Live check**:
  - `codex-browser-bridge --surface <surface> --mode doctor` (verify `status: "native_mcp_connected"` and `cleanup_confirmed: true`)
  - Isolated MCP client handshake (`CLAUDE_CONFIG_DIR=<temp> claude mcp list` → `Connected`)
  - Process check before/after run confirming zero leaked `node_repl` / `cua_repl` workers.
- **Known platform edges**:
  - **Windows Console Ctrl+C**: `npm/bin/codex-browser-bridge.js` does not call `child.kill("SIGINT")` on Windows (which calls `TerminateProcess`); it lets the Rust bridge handle `CTRL_C_EVENT`/`CTRL_BREAK_EVENT` and finish `turn_ended` before exiting.
  - **Windows GUI hosts**: `CreationFlags(CREATE_NO_WINDOW)` must wrap before `JobObject` on `CommandWrap` so no console window flashes.
  - **Unix process-group reaping**: `OwnedProcess::close()` uses `waitid(WNOWAIT)` to keep the process-group leader PID pinned until descendants are killed and reaped.
  - **JS safe integer IDs**: Host request IDs outside `±(2^53 - 1)` are rejected (`-32600`) so Node.js `JSON.parse` rounding cannot bypass `tools/list` filtering.
  - **Tokio blocking stdin**: `main()` uses bounded `runtime.shutdown_timeout(200ms)` after worker cleanup so the bridge exits even when a host keeps stdin open after worker exit.

## 3. Computer Use Runtime (`cua_repl` via `--surface computer`)

- **Purpose**: Expose Codex's installed `cua_repl` desktop/UI automation runtime (`js`, `js_reset`, `turn_ended`, optional `js_add_node_module_dir`) unchanged to non-Codex MCP clients.
- **Entry points**:
  - `codex-browser-bridge --surface computer --mode mcp` (registered as `codex-computer` in `mcp.json` and `examples/`)
  - `codex-browser-bridge --surface computer --mode doctor` / `batch`
- **Deterministic verification**:
  - `cargo test --locked direct_computer_config_accepts_bom_and_reports_source`
  - `cargo test --locked native::proptests::turn_history`
- **Live verification path**:
  - Linux X11: launch row requires active X11 `DISPLAY` and `XAUTHORITY`; verify `doctor`, multi-line `batch` (`js` persistent bindings + `cua.getState()` + `js_reset`), `--image-dir --omit-inline-images`, and zero orphan processes.
  - Windows x64: automatic discovery + `doctor` + MCP registration pass from standard shells; executing sandboxed `js` requires an interactive logged-on desktop session.
- **Known platform edges**:
  - **Windows SSH Session 0**: running Windows-sandboxed `cua_repl` `js` directly inside a non-interactive SSH Session 0 hits the native runner pipe timeout; desktop automation must run in an interactive user desktop session.
  - **Unverified desktop edges**: Windows ARM64, Linux x64, Linux Wayland, macOS GUI/TCC permissions, multi-display/DPI, and interactive approval UI remain outside automated CI.

## 4. Browser Session Reuse (`node_repl` via `--surface native-browser`)

- **Purpose**: Expose Codex's installed `node_repl` runtime and native Browser client bootstrap (`browser-client.mjs` → `setupBrowserRuntime()`) so external agents reuse existing browser sessions/tabs without a duplicate bridge-side CDP layer.
- **Entry points**:
  - `codex-browser-bridge --surface native-browser --mode mcp` (default surface; registered as `codex-browser`)
  - `codex-browser-bridge --mode discover` (returns `browser_client_url`, `browser_plugins`, and boolean `browser_access_env` presence flags)
- **Deterministic verification**:
  - `cargo test --locked native_browser_uses_node_repl_catalog_policy_and_cleanup`
  - `cargo test --locked file_url_preserves_platform_paths`
  - `cargo test --locked native::proptests::file_urls`
- **Live verification path**:
  - Run `--mode discover` to confirm `[mcp_servers.node_repl]` and `browser_client_url`, then `--mode doctor` to confirm `node_repl` handshake/catalog/cleanup, then load `browser_client_url` via ESM `import()` inside `js` when the desktop browser extension host is active.
- **Known platform edges**:
  - `[mcp_servers.node_repl]` is only present when configured in Codex `config.toml` or supplied via `--native-config`; hosts that only install `unified-computer-use` use `--surface computer` instead.
  - Tab retention (ephemeral agent tabs vs claimed user tabs vs persistent IAB/Dot tabs) and permission prompts are enforced by the installed runtime and receiving host, not the bridge.
