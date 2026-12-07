//! Thin access to the installed native Codex MCP services (`node_repl` and `cua_repl`).
//! No app objects, input engine, permissions, or screenshots are reimplemented.

mod client;
mod drift;
mod launch;
mod relay;
mod transport;
mod update;

pub use client::{print_rpc_error, run_cli, run_doctor};
pub use launch::{Launch, NativeEnvVar, NativeServer};
pub use relay::run_mcp;

#[cfg(test)]
mod proptests;
#[cfg(test)]
mod tests;
