# Codex launch-row fixtures

One directory per observed Codex plugin version. Each directory holds the real
launch rows that discovery has to keep understanding:

- `unified-computer-use.mcp.json` — the bundled plugin cache row `plugins/cache/openai-bundled/unified-computer-use/<version>/.mcp.json`
- `config.node_repl.toml` — the `[mcp_servers.node_repl]` section of the Codex `config.toml`

## Sanitization

Fixtures are captured from a real installation and then reduced:

- user paths become `C:\Users\user`, the per-install pipe GUID becomes all zeros
- long upstream instruction and policy prose becomes `<reduced upstream prose>`
- keys, ordering, value shapes and unknown fields are kept as observed

## Adding a version

When a Codex update changes a row, copy the new row in, sanitize it the same
way and keep the previous directory. `src/native/tests.rs` classifies and
selects every fixture row, so a rename or a new required key fails there
before it reaches a user.
