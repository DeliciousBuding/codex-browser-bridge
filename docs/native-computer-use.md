# Native Codex runtimes

External agents can run the installed Codex runtimes through the same stdio
relay. The selected runtime supplies its own tools, schemas, JavaScript
objects, permissions, images, and errors.

| Entry | Runtime | When to use it |
| --- | --- | --- |
| `--surface native-browser` (default) | Codex `node_repl` | Use the installed Codex Browser/Chrome plugin's JavaScript API and instructions, including its browser backend selection and permissions. |
| `--surface computer` | Codex `cua_repl` | Use the installed Computer Use `cua` API and its configured surfaces. |

Codex itself uses the native services directly. The bridge's plugin and
client templates register both services. If only one is installed or needed,
register just that one. Each registration owns a worker; handles cannot move
between them.
Separate workers on one desktop still share physical input and focus.

## Runtime and setup

Start the native Codex runtime and any required browser extension on the
machine that owns the browser or desktop session. Discovery reads the selected
`[mcp_servers.node_repl]` or `[mcp_servers.cua_repl]` row from
`~/.codex/config.toml` (or `$CODEX_HOME/config.toml`). When no home directory
is configured, pass the launch file with `--native-config`. Computer Use can also
discover the generated `.mcp.json` under
`plugins/cache/openai-bundled/unified-computer-use`. The Browser entry requires
an actual `node_repl` row and does not infer a launch command from the plugin
bundle. `--native-config <file>` selects an explicit JSON configuration with
the corresponding `mcpServers.node_repl` or `mcpServers.cua_repl` entry.
Discovery never modifies user config or plugin caches.

In `discover` output, `config_source.path` identifies the selected file.
`config_source.kind` is `explicit_config` for `--native-config`,
`codex_config_toml` for a Codex configuration row, or `bundled_plugin_cache`
for a cached Computer Use plugin. The cache source also includes its `version`.

Codex 26.1120+ Computer Use rows can launch `node_repl.exe` directly with
`NODE_REPL_JS_BANNER` and omit `CUA_REPL_NODE_REPL_PATH`. Older rows run
`node cua-repl.mjs` and supply `CUA_REPL_NODE_REPL_PATH`. Both forms use the
same `--surface computer` entry.

The bridge preserves the launch row's command, arguments, working directory,
literal `env`, `env_vars`, `enabled` flag, timeout settings, and
`enabled_tools`/`disabled_tools` lists, including `CUA_REPL_ENABLED_SURFACES` and
`NODE_REPL_TRUSTED_SERVICES`. Native `js` can therefore access every surface
enabled by the host configuration, exactly as it does inside Codex; the bridge
adds no tab, network, or output-size wrapper of its own.

Local stdio launch follows Codex CLI's environment policy:

- Inherits the platform core environment variables, explicitly listed `env_vars`
  (`local` or default), literal `env` overrides, and custom CA certificate variables
  (resolved to absolute paths). Relative CA paths in `env` use the worker's
  working directory. Inherited CA paths use the bridge's working directory.
- Strips ambient variables outside that set as well as Codex's non-inheritable
  internal auth tokens.
- On Windows, resolves bare commands (such as `python` or `npx`) against the
  constructed child `PATH` and uses that child environment's `PATHEXT` for
  extension matching. Launch-row overrides apply to both values.
- Desktop session variables (such as `DISPLAY` and `XAUTHORITY` on X11, or
  Wayland session variables) must be present in the launch row's `env` or
  `env_vars`.
- For `--surface native-browser` (`node_repl`), when `[mcp_servers.node_repl]`
  declares `BROWSER_USE_ACCESS_*` in `env_vars`, those host-provided variables
  must be present in the launching process environment for the browser backend
  to authorize access (`js` can still execute without them, while
  `agent.browsers.list()` reports the browser access host unavailable).
  `discover` and `doctor` report boolean presence flags under
  `browser_access_env` without printing values.

Startup and tool timeouts default to 30 seconds and 300 seconds unless overridden
by `startup_timeout_sec`/`startup_timeout_ms` or `tool_timeout_sec` in the launch
row. CLI and doctor apply these budgets directly (`arguments.timeout_ms` controls
the inner JavaScript evaluation timeout). In `--mode mcp`, the external MCP host
manages handshake negotiation, catalog pagination, interactive elicitation waits,
and client request deadlines.

```bash
codex-browser-bridge --surface native-browser --mode doctor
codex-browser-bridge --surface computer --mode discover
codex-browser-bridge --surface computer --mode doctor
```

`discover` checks the launch row and explicit executable paths (and reports
`browser_access_env` presence booleans for `native-browser`). `doctor`
performs the MCP handshake, lists the filtered tool catalog, and shuts down the
worker. Browser backend access is checked separately through the Browser JS API.
Note that the Claude plugin registers both `codex-browser` and `codex-computer`;
if only one runtime is installed on the host, the uninstalled server failing to
start is expected—use a single-entry manual config if you only want one.

For an MCP client, merge either or both entries into its local stdio configuration:

```json
{
  "mcpServers": {
    "codex-browser": {
      "command": "codex-browser-bridge",
      "args": ["--surface", "native-browser", "--mode", "mcp"]
    },
    "codex-computer": {
      "command": "codex-browser-bridge",
      "args": ["--surface", "computer", "--mode", "mcp"]
    }
  }
}
```

The Claude plugin registers both native services under separate names.
For a manual setup, use the entries above. Use the installed plugin's instructions to
initialize Browser JS in the `node_repl` worker; forwarding its MCP catalog
alone does not install those instructions in the receiving agent. Host-specific
backends and approval prompts still depend on the installed runtime and
receiving MCP client.

For example, run `codex-browser-bridge --mode discover` to read
`browser_client_url` (`file:///...`), then call the native `js` tool with that
URL (never paste raw Windows backslashes into a JS string literal):

```js
const { setupBrowserRuntime } = await import("<browser_client_url>");
const agent = await setupBrowserRuntime();
```

Select the browser in official Codex order:

- Explicit browser requested by user: `await agent.browsers.get("iab" | "chrome" | "edge" | "dot" | "extension")` (do not fall back if unavailable).
- Known target URL: `await agent.browsers.getForUrl(url)`.
- Otherwise: `await agent.browsers.getDefault()`.
- Troubleshooting only: `await agent.browsers.list()` and `await agent.documentation.get("bootstrap-troubleshooting")` or `get("chrome-troubleshooting")`.

Read `browser.documentation()` once without truncation:

```js
const browser = await agent.browsers.getDefault();
nodeRepl.write(await browser.documentation());
```

Reuse `agent`, `browser`, and tab handles in `const`/`let` bindings (never
`globalThis`) for later calls, and batch multi-step work or `Promise.all(...)`
inside a single `js` cell to minimize round-trips. If the native documentation
refers to a specific capability guide, fetch that guide when needed rather than
requesting the full documentation again.

## Tool discovery and instructions

Each service exposes its native `js` under the registration's own namespace:
`codex-browser` uses `node_repl`, and `codex-computer` uses `cua_repl`. The
client determines the displayed tool identifier; Codex's `mcp__…__js` name
is a Codex convention. The bridge forwards initialization instructions,
tool descriptions and tool results. The short skill chooses the service;
it does not copy either runtime's full API or confirmation policy.

- For unified CUA work, make the first `js` call a single native entry call and
  read its returned documentation before continuing. Use `cua.getState()` when
  you need inventory; select a known tab, browser, URL, or Windows window
  directly through the installed tool's matching entry. The
  [skill reference](../skills/codex-browser/references/native-computer-use.md#computer-use-cua_repl)
  lists these entries. CUA can operate browser tabs as well as desktop windows.
- For webpage work with the Browser API, bootstrap the installed Browser
  client as above and read its own instructions. A successful plain-JS
  call only proves that the REPL runs; `agent.browsers.list()` checks the
  browser backend. A generic Playwright import is not this bootstrap.
- Keep the same MCP connection across steps. Use `js_reset` when exposed
  and start again from the runtime's instructions after reset. If a host
  provides tool search, it can defer schemas; the bridge does not control
  when that host puts instructions into the model's context.
- Use `doctor` for setup or troubleshooting. During normal work, bootstrap
  once per worker, ask for the state needed for the next decision, and request
  an image when the task needs it. The bridge does not truncate native
  instructions or suppress results to save context.

The bridge does not import Codex's system prompt, app-private context,
secrets, or approval decisions into another MCP host. Backend availability
and policy depend on that installation; a successful handshake is not proof
that a particular backend can execute an action.

MCP preserves JavaScript and text string contents, including newlines and
indentation, and forwards text/image content blocks, `structuredContent`,
`_meta`, and JSON-RPC errors. The enclosing JSON frame is parsed and serialized
as one stdio line; escaped `\n` and `\t` still represent the original string.
Model namespaces, deferred tool search, per-tool output token limits, history
compression, image previews, activity cards, tab references, and CUA completion
cards belong to the receiving host. A generic MCP registration does not supply
Codex's UI or model context handling. Native documentation, state output, and
batching continue to come from the installed runtime without bridge summaries,
caches, or automatic token trimming.

## Native methods and authorization

Native catalogs can contain `js`, `js_reset`, `js_add_node_module_dir`, and
`turn_ended`. The installed service and tool filters determine availability.
With the unified configuration, `cua_repl` can also operate browser tabs
through its `cua` API. That API remains separate from the Browser plugin's API.

`enabled_tools` is applied before `disabled_tools` across advertised catalogs,
direct `tools/call` requests, and the end-of-session `turn_ended` cleanup hook.
If `turn_ended` is disabled, cleanup skips the hook and terminates the owned
worker tree. CLI and doctor traverse paginated `tools/list` responses within
bounded page, item, and cursor limits under the startup timeout; the MCP relay
passes pagination cursors and unknown tool fields through untouched.

Application approval uses bidirectional MCP form elicitation
(`elicitation/create`). The relay preserves `accept`, `decline`, and `cancel`
responses, persistence metadata, progress notifications, and image blocks. The
connected MCP host must support MCP elicitation to approve new applications.

The installed runtime scopes an application approval to the session: its
elicitation metadata carries `persist: ["session"]`, or
`["session", "always"]` when the native helper allows a persistent grant, and
the runtime refuses an `always` answer when the helper did not allow one. The
approved application travels per request in the turn metadata
(`x-oai-cua-approved-app`) whose `session_id` and `turn_id` the bridge
generates per connection. A new connection is therefore a new session with no
grants, and a longer-lived worker would not change that. The relay never
answers an approval on the host's behalf.

When a `tools/call` request omits Codex correlation metadata, the bridge fills in
`_meta.callId`, `_meta["x-codex-turn-metadata"]` (`session_id` and `turn_id`),
`_meta.sessionId`, and `_meta.threadId` (preferring `thread_id` when supplied).

## CLI

```bash
codex-browser-bridge --surface computer tools
codex-browser-bridge --surface computer tools js
codex-browser-bridge --surface computer call js '{"code":"await cua.getState();"}'
codex-browser-bridge --surface computer --image-dir ./captures batch
```

- `call` runs one tool invocation in a fresh worker.
- `batch` reads newline-delimited `{"name":"js","arguments":{...}}` JSON objects
  (up to 1 MiB per line) on a single worker so JavaScript bindings persist across
  steps. The first line may start with a UTF-8 BOM. A local input error after
  a completed call ends its turn with `Stop` and exits nonzero.
- `--image-dir` (valid with `call` or `batch`) writes returned image blocks to
  files and attaches `bridge_artifacts` metadata while keeping the original
  base64 image blocks in stdout JSON.
- `--omit-inline-images` (valid only with `--image-dir`) keeps the saved files
  and `bridge_artifacts` metadata but removes the base64 `data` field from each
  image block, so CLI agents can read screenshots from disk without the stdout
  token cost.
- The only top-level options are `--mode`, `--surface`, `--native-config`,
  `--image-dir`, and `--omit-inline-images`; the removed 2.x browser flags are
  rejected by the argument parser before startup.
- The CLI is non-interactive and cancels `elicitation/create` requests with MCP
  result `{"action": "cancel"}`; approve applications through an interactive MCP
  host.
- CLI and doctor request the legacy `2025-06-18` initialize protocol and
  advertise form elicitation so cancellation can be returned explicitly.
  They accept the known initialize-based versions `2024-11-05`, `2025-03-26`,
  `2025-06-18`, and `2025-11-25`; unsupported or missing versions fail before
  `notifications/initialized`. The `2026-07-28` discovery lifecycle requires a
  compatible external MCP host. MCP relay mode leaves negotiation untouched.
- A native JSON-RPC error is printed as its full response frame on stdout,
  preserving `code`, `message`, `data`, and extension fields, and exits nonzero.
  Native tool results remain result objects, including `isError`. CLI responds
  to server pings, cancels elicitations, and rejects other reverse requests.
  Notifications are consumed without a CLI event stream; use MCP for
  bidirectional events, progress, or interactive UI.
- The npm wrapper's optional version check shares a 1.5-second budget across
  the initial request, proxy setup, and redirects. If it runs out, startup
  uses the previously cached result (if any).
- CLI result and error frames have a 10-second stdout write budget. If the
  consumer stops reading, the bridge exits nonzero without replaying the call;
  the final JSON frame may be incomplete.

## Lifecycle

Each MCP connection or CLI invocation owns one native worker process tree
(Windows Job Object with `CREATE_NO_WINDOW`, or Unix process group). `js_reset`
clears JavaScript bindings in the worker without closing user applications.

Host stdin EOF drains queued frames before cleanup, and worker EOF drains queued
output to the host before the bridge reports the disconnect; either drain has
one 10-second total deadline. During normal
cleanup or interrupt (`SIGINT`/`SIGTERM`), the bridge cancels outstanding
requests, invokes `turn_ended` (`Stop` or `Interrupt`) for each remaining open
turn with a fresh `callId` and no `progressToken`, closes child `stdin`, and
terminates the owned process tree (8-second `turn_ended` and transport-close
budgets, followed by a 3-second launcher grace window and up to 8 seconds for
owned process-tree termination). The bridge retains OS ownership through
teardown: a Windows Job handle or a waitable Unix group leader. On Unix, if
the launcher was reaped out of band, the bridge reports loss of ownership
rather than signalling the numeric group. Forced host termination is not a
portable graceful-shutdown mechanism. The Windows npm wrapper stays alive
through Ctrl+C and Ctrl+Break and preserves the native bridge's exit status;
it does not issue a second termination. Timed-out or interrupted calls exit
nonzero and are never replayed. Closing the connection with an unanswered tool call is an
interrupt; closing after the calls have settled is a normal stop. Hosts that
keep a connection across turns can send the native lifecycle hook with their
turn metadata. The bridge cannot infer host turn boundaries from MCP alone.
Native JSON-RPC frames are limited to 64 MiB. Host request IDs may be strings
or integers from `-(2^53 - 1)` through `2^53 - 1`, inclusive.

An explicit `turn_ended` clears the matching execution context and rotates the
default turn only after a successful response. JSON-RPC errors and
`isError: true` keep that context for exit cleanup. A late acknowledgement
cannot clear a later execution. If an explicit hook is still unanswered when
the connection ends, cleanup cancels the request and terminates the worker
without replaying that hook, and reports its outcome as unconfirmed.

`completion_summary` (when exposed by CUA) records an observed outcome;
`js_reset` resets bindings; `turn_ended` performs native turn cleanup. Tab
cleanup follows the runtime and backend: unmarked agent-created tabs close,
claimed user tabs are released and left open, and existing persistent IAB/Dot
tabs stay open unless closed. Deliverable/handoff marks apply to the current
turn. Process-tree termination alone does not prove external tabs or physical
held input have been cleaned up.

## Launch-row drift tolerance

Codex renames launch-row keys, adds environment keys and relocates its packaged
runtime between releases, so discovery treats upstream details as inputs rather
than invariants:

- The expected `cua_repl` / `node_repl` key always wins. When it is absent, rows
  are classified by runtime markers (`CUA_REPL_*`, `NODE_REPL_JS_BANNER`,
  `NODE_REPL_TOOL_OVERRIDES`, `--require-browser-access` for Computer Use;
  `NODE_REPL_INSTRUCTIONS_USE_CASE_BROWSER` / `_CHROME` and
  `BROWSER_USE_ACCESS_*` for Browser Use). Row keys are never used for
  classification, because unrelated MCP servers can be named `*-cua`. A single
  match is used and reported; zero or several matches fall through to the next
  source instead of guessing.
- Packaged roots such as `C:\Program Files\WindowsApps\OpenAI.Codex_<version>`
  that no longer exist are rewritten in memory to the installed package root
  read from the current user's AppModel repository, preserving each value's
  separator style. Upstream caches and configs are never written.
- A non-`local` `env_vars` source, an unknown native protocol version and a
  `CUA_REPL_NODE_REPL_PATH` that is not an installed executable are warnings,
  not failures. An empty or missing `protocolVersion` is still refused.

Every adaptation appears in the `warnings` array of `--mode discover` and
`--mode doctor`, which also report `bridge_version`, `codex_app_version`,
`selected_key` and `protocol_untested`. An MCP connection logs one `tracing`
warning per adaptation at startup. `scripts/check-upstream-drift.js` compares
the installed launch rows with `tests/fixtures/codex/<version>/` and the
repository version with the published npm version.

## Update visibility

The npm wrapper refreshes a published-version cache
(`%LOCALAPPDATA%\codex-browser-bridge\update.json` on Windows, `$XDG_CACHE_HOME`
or `~/.cache` elsewhere, or `CODEX_BRIDGE_UPDATE_CACHE`) at most once a day
with a 1.5 second bounded request. `doctor` reports `update_available` and an
upgrade hint, and an MCP connection logs one `tracing` warning when the cached
version is newer than the build. The bridge never downloads or installs a new
version, and `--version` / `--help` skip the check so they stay instant.

## Verification status

Native reference: `cua-repl` 0.1.5 / Sky 0.7.21 and Codex host source
`30c75292aa4c8ab614c99f8d7a38e0d60b9347da`. The readable source is a reference,
not the exact source of every installed Codex binary. Historical native-relay
rollout notes are archived in closed
[issue #57](https://github.com/DeliciousBuding/codex-browser-bridge/issues/57);
file a focused issue for any new platform- or client-specific bug.

On 2026-11-29, a Windows x64 source build discovered the Codex `26.1120.50957` direct-launch `unified-computer-use` runtime. `discover` resolved the launch row, `doctor` connected, and `claude mcp list` connected from an isolated `CLAUDE_CONFIG_DIR`. All three checks used automatic discovery without `--native-config`.

On the same date, Linux ARM64 X11 passed a native build, `cargo clippy --all-targets`, and all 76 tests (46 unit, 30 process integration). On the installed `cua_repl` and `node_repl` runtimes, live checks covered `doctor`, persistent `batch` bindings, `js_reset`, `cua.getState()`, and `turn_ended`. An isolated `claude mcp list` connected to both services. Process inspection after the checks found no orphaned workers.

The published 3.0.2 Linux ARM64 binary passed both runtimes' startup/catalogs, batch bindings,
reset, explicit turn hooks, and Browser client bootstrap on Linux ARM64 X11.
Direct native and bridge transports both passed a synthetic GTK button
`0 -> 1`, AX, screenshot, turn hook, and fixture/worker cleanup. Browser
inventory was empty, so webpage input was not verified.

The Windows x64 3.0.2 package passed registry signature/provenance verification,
checksum installation, and both doctor checks; actual JS execution remained
blocked by native Windows sandbox initialization. Normal postinstall downloads
also hit GitHub CDN timeouts and are recorded as a transport failure, not a
pass. Native sandbox state and entitlement were not modified.

A second Windows x64 host (2026-11-20) installed the same published 3.0.2
package from the npm registry and executed JavaScript on both surfaces. The
sandbox-initialization block recorded above did not reproduce there, so it is
treated as a property of the original verification environment rather than a
3.0.2 defect. These were CLI calls; model-driven host UI acceptance was not
part of this check.

The table below retains earlier 2026-11-18 evidence. Windows GUI/input passes
belong to the 2.1.1 iteration and do not establish 3.0.2 Windows GUI acceptance.

| Platform / runtime | Protocol & observation | Input & lifecycle | Notes |
| --- | --- | --- | --- |
| Windows x64 3.0.2 (2026-11-20) | Both doctor checks returned `native_mcp_connected` with protocol `2025-06-18` and confirmed worker cleanup | `js` executed on both surfaces: `console.log(6*7)` returned `42`; Computer Use returned its first-use documentation without an error | Published npm package, global install; CLI only, no GUI or model-driven UI acceptance |
| Windows x64 (`node_repl`) | Native handshake and catalog, official Browser client bootstrap and extension discovery passed | Localhost fixture click (`0 -> 1`), tab close, cross-call bindings, `js_reset`, and clean MCP exit passed | Claude Code verified both native connections; its model-driven operation and prompt UI were not part of the test |
| Linux ARM64 X11 (`node_repl`) | Native handshake and catalog, Browser client bootstrap and extension discovery passed | Browser navigation acceptance stopped at the installed runtime's permission check | Claude Code verified both native connections |
| Windows x64 (`cua-repl` 0.1.5 / Sky 0.7.21) | `initialize`, catalog filtering, fresh `accept`/`decline`/`cancel` elicitation, `js_reset`, synthetic AX state, screenshot, and CLI non-interactive rejection passed | Unlocked desktop synthetic Win32 click (`0 -> 1`), `typeText`, active-call cancel without replay, owned worker process-tree cleanup, and fresh-worker retry passed | Verified against a running Codex desktop host pipe; standalone helper spawn without the host returned `spawn EPERM` |
| Linux ARM64 X11 (`cua-repl` 0.1.5 / Sky 0.7.21) | Direct native service and bridge relay both passed `initialize`, catalog, synthetic GTK AX state, screenshot, CLI batch persistence/`js_reset`, `--image-dir`, and `SIGTERM` cleanup | Synthetic GTK button click (`0 -> 1`) and process-group cleanup passed | Requires X11 session variables (`DISPLAY`, `XAUTHORITY`) in the launch row |
| Windows ARM64 / Linux x64 | Release binaries built and CI tested | Not live-tested on desktop GUI | — |
| macOS | CI source build, unit/process tests, clippy, CLI smoke, and both darwin builds on `macos-15`; prebuilt arm64/x64 release binaries are published | Not live-tested with macOS TCC/Accessibility | Grant the installed runtime Accessibility and Screen Recording permissions before desktop control or screenshots |
| Linux Wayland | Untested | Untested | — |
