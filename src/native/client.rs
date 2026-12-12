use super::{
    launch::{Launch, ToolPolicy},
    relay::{cleanup_session, noninteractive_reply, Ending, TurnTracker},
    transport::{
        finish, shutdown_signal, JsonTransport, OwnedProcess, MAX_CLI_LINE_BYTES, WRITE_TIMEOUT,
    },
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{collections::BTreeSet, io::Write, path::Path, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use uuid::Uuid;

const MAX_NATIVE_CATALOG_PAGES: usize = 100;
const MAX_NATIVE_CATALOG_ITEMS: usize = 2048;
const MAX_NATIVE_CATALOG_CURSOR_BYTES: usize = 64 * 1024;
const CLIENT_PROTOCOL_VERSION: &str = "2025-06-18";
// Known initialize-based versions in the native MCP SDK. The newer discovery
// lifecycle is owned by the external host in relay mode, not this CLI client.
const CLI_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

pub(super) struct Worker<R, W> {
    native: JsonTransport<R, W>,
    process: Option<OwnedProcess>,
    protocol: Option<String>,
    protocol_untested: bool,
    turns: TurnTracker,
    next_id: u64,
    pending_ending: Option<Ending>,
    active_request: Option<Value>,
    write_failed: bool,
    tool_policy: ToolPolicy,
    startup_timeout: Duration,
    tool_timeout: Duration,
}

impl Worker<tokio::process::ChildStdout, tokio::process::ChildStdin> {
    async fn start(launch: &Launch, client_name: &str) -> Result<Self> {
        let startup_timeout = launch.startup_timeout()?;
        let tool_timeout = launch.tool_timeout()?;
        let tool_policy = launch.tool_policy();
        let (process, output, input) = OwnedProcess::spawn(launch)?;
        let mut worker = Self::from_transport(
            JsonTransport::new(output, input),
            Some(process),
            tool_policy,
            startup_timeout,
            tool_timeout,
        );
        let initialized = tokio::select! {
            result = tokio::time::timeout(startup_timeout, worker.initialize(client_name)) =>
                result.context("native startup timed out").and_then(|r| r),
            _ = shutdown_signal() => Err(anyhow::anyhow!("native startup interrupted")),
        };
        if let Err(error) = initialized {
            let Worker {
                native,
                mut process,
                ..
            } = worker;
            drop(native);
            if let Some(mut process) = process.take() {
                if let Err(cleanup) = process.close().await {
                    return Err(
                        error.context(format!("native startup cleanup failed: {cleanup:#}"))
                    );
                }
            }
            return Err(error);
        }
        Ok(worker)
    }
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Worker<R, W> {
    pub(super) fn from_transport(
        native: JsonTransport<R, W>,
        process: Option<OwnedProcess>,
        tool_policy: ToolPolicy,
        startup_timeout: Duration,
        tool_timeout: Duration,
    ) -> Self {
        Self {
            native,
            process,
            protocol: None,
            protocol_untested: false,
            turns: TurnTracker::new(),
            next_id: 0,
            pending_ending: None,
            active_request: None,
            write_failed: false,
            tool_policy,
            startup_timeout,
            tool_timeout,
        }
    }

    pub(super) async fn initialize(&mut self, client_name: &str) -> Result<()> {
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": CLIENT_PROTOCOL_VERSION,
                    "capabilities": {"elicitation": {"form": {}}},
                    "clientInfo": {
                        "name": client_name,
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            )
            .await?;
        let protocol = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .context("native initialize response missing protocolVersion")?;
        if protocol.trim().is_empty() {
            bail!("native initialize response has an empty protocolVersion");
        }
        // An unknown version is upstream drift, not a reason to refuse the
        // handshake: JSON-RPC framing is unchanged and doctor reports it.
        self.protocol_untested = !CLI_PROTOCOL_VERSIONS.contains(&protocol);
        self.protocol = Some(protocol.to_string());
        self.write_failed = true;
        self.native
            .send(json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }))
            .await?;
        self.write_failed = false;
        Ok(())
    }

    async fn reply_to_native(&mut self, row: &Value) -> Result<()> {
        if let Some(reply) = noninteractive_reply(
            row,
            "native request requires an interactive MCP host; CLI did not approve this application",
        ) {
            self.write_failed = true;
            self.native.send(reply).await?;
            self.write_failed = false;
        }
        Ok(())
    }

    pub(super) async fn read_batch_line(
        &mut self,
        reader: &mut BufReader<impl AsyncRead + Unpin>,
        line: &mut Vec<u8>,
    ) -> Result<usize> {
        // Keep the same bounded read across worker messages: restarting it
        // would reset the byte budget for a partially received line.
        let mut input = tokio::io::AsyncReadExt::take(reader, (MAX_CLI_LINE_BYTES + 1) as u64);
        let read = input.read_until(b'\n', line);
        tokio::pin!(read);
        loop {
            tokio::select! {
                bytes = &mut read => return Ok(bytes?),
                row = self.native.receive() => {
                    let row = row?.context("native service closed connection while waiting for batch input")?;
                    tokio::time::timeout(self.tool_timeout, self.reply_to_native(&row))
                        .await
                        .context("native batch reply timed out")??;
                }
            }
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = json!(self.next_id);
        self.active_request = Some(id.clone());
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        self.write_failed = true;
        self.native.send(frame).await?;
        self.write_failed = false;

        loop {
            let mut row = self
                .native
                .receive()
                .await?
                .context("native service closed connection")?;
            if row.get("method").is_some() {
                self.reply_to_native(&row).await?;
                continue;
            }
            if row.get("id") == Some(&id) {
                let result = match (
                    row.get("error").is_some(),
                    row.get_mut("result").map(Value::take),
                ) {
                    (false, Some(result)) => Ok(result),
                    (true, None) => Err(NativeRpcError(row).into()),
                    _ => bail!(
                        "native JSON-RPC response must contain exactly one of result or error"
                    ),
                };
                self.active_request = None;
                return result;
            }
        }
    }

    pub(super) async fn tool(
        &mut self,
        name: &str,
        arguments: Value,
        meta: Option<Value>,
    ) -> Result<Value> {
        if !self.tool_policy.allows(name) {
            bail!("native tool '{name}' is disabled by launch configuration");
        }
        let mut params = json!({"name": name, "arguments": arguments});
        if let Some(meta) = meta {
            params["_meta"] = meta;
        }
        self.pending_ending = self.turns.prepare_call_meta(&mut params, name)?;
        let result = tokio::time::timeout(self.tool_timeout, self.request("tools/call", params))
            .await
            .context("native tool timed out; outcome unknown and not replayed")?;
        if let Some(ended) = self.pending_ending.as_ref() {
            match &result {
                Ok(value) => {
                    self.turns.confirm(ended, value);
                    self.pending_ending = None;
                }
                Err(error) if error.downcast_ref::<NativeRpcError>().is_some() => {
                    self.pending_ending = None;
                }
                Err(_) => {}
            }
        }
        result
    }

    async fn catalog(&mut self) -> Result<Vec<Value>> {
        let timeout = self.startup_timeout;
        let collect = async {
            let mut tools = Vec::new();
            let mut listed_count = 0usize;
            let mut cursor = None::<String>;
            let mut seen_cursors = BTreeSet::new();
            for _ in 0..MAX_NATIVE_CATALOG_PAGES {
                let params = cursor
                    .as_ref()
                    .map(|cursor| json!({"cursor": cursor}))
                    .unwrap_or_else(|| json!({}));
                let mut result = self.request("tools/list", params).await?;
                let page_len = result
                    .get("tools")
                    .and_then(Value::as_array)
                    .context("native tools catalog missing")?
                    .len();
                if page_len > MAX_NATIVE_CATALOG_ITEMS.saturating_sub(listed_count) {
                    bail!("native tools/list exceeded the catalog limit of {MAX_NATIVE_CATALOG_ITEMS} items");
                }
                listed_count += page_len;
                self.tool_policy.filter_catalog(&mut result);
                let page = result
                    .get("tools")
                    .and_then(Value::as_array)
                    .context("native tools catalog missing")?;
                tools.extend(page.iter().cloned());

                let next_cursor = match result.get("nextCursor") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(cursor)) => Some(cursor.clone()),
                    Some(_) => bail!("native tools/list returned a non-string cursor"),
                };
                let Some(next_cursor) = next_cursor else {
                    return Ok(tools);
                };
                if next_cursor.len() > MAX_NATIVE_CATALOG_CURSOR_BYTES {
                    bail!("native tools/list returned a pagination cursor exceeding {MAX_NATIVE_CATALOG_CURSOR_BYTES} bytes");
                }
                if !seen_cursors.insert(next_cursor.clone()) {
                    bail!("native tools/list returned a repeated pagination cursor");
                }
                cursor = Some(next_cursor);
            }
            bail!("native tools/list exceeded the pagination limit of {MAX_NATIVE_CATALOG_PAGES} pages")
        };
        tokio::time::timeout(timeout, collect)
            .await
            .context("native catalog pagination timed out")?
    }

    async fn close(mut self, event: &str) -> Result<()> {
        let unconfirmed_end = self.pending_ending.is_some();
        if let Some(ending) = &self.pending_ending {
            self.turns.skip_unanswered(ending);
        }
        let cleanup = cleanup_session(
            &mut self.native,
            self.write_failed,
            [],
            self.active_request.take(),
            self.turns.cleanup_contexts(),
            &self.tool_policy,
            event,
        )
        .await;
        drop(self.native);
        let terminated = match self.process.as_mut() {
            Some(process) => process.close().await,
            None => Ok(()),
        };
        let result = finish(cleanup, terminated).context("native cleanup was not confirmed");
        if unconfirmed_end {
            finish(
                Err(anyhow::anyhow!(
                    "native turn_ended outcome unknown and not replayed"
                )),
                result,
            )
        } else {
            result
        }
    }
}

pub async fn run_doctor(launch: Launch) -> Result<()> {
    let mut worker = Worker::start(&launch, "codex-browser-bridge/doctor").await?;
    let tools = tokio::select! {
        result = worker.catalog() => result,
        _ = shutdown_signal() => Err(anyhow::anyhow!("native doctor interrupted")),
    };
    let protocol = worker.protocol.clone();
    let untested = worker.protocol_untested;
    let cleanup = worker.close("Stop").await;
    let tools = finish(tools, cleanup)?;
    let mut warnings = launch.warnings.clone();
    if untested {
        if let Some(protocol) = &protocol {
            warnings.push(format!(
                "native protocol version '{protocol}' is outside the tested set ({})",
                CLI_PROTOCOL_VERSIONS.join(", ")
            ));
        }
    }
    let update_available = super::update::available_update();
    if let Some(latest) = &update_available {
        warnings.push(super::update::upgrade_hint(latest));
    }
    let result = json!({
        "bridge_version": env!("CARGO_PKG_VERSION"),
        "codex_app_version": launch.env.get("BROWSER_USE_CODEX_APP_VERSION"),
        "update_available": update_available,
        "launch": launch.summary(),
        "protocol": protocol,
        "protocol_untested": untested,
        "tools": tools.iter().map(|tool| tool["name"].clone()).collect::<Vec<_>>(),
        "warnings": warnings,
        "status": "native_mcp_connected",
        "cleanup_confirmed": true
    });
    write_cli_line(serde_json::to_vec_pretty(&result)?).await
}

pub async fn run_cli(
    launch: Launch,
    command: crate::cli::Command,
    image_dir: Option<&Path>,
    omit_inline_images: bool,
) -> Result<()> {
    // Invalid local arguments must not launch or initialize the native worker.
    let parsed_arguments = match &command {
        crate::cli::Command::Call { name, arguments } => {
            if name.trim().is_empty() {
                bail!("native call requires a nonempty tool name");
            }
            let parsed: Value =
                serde_json::from_str(arguments).context("invalid arguments JSON")?;
            if !parsed.is_object() {
                bail!("arguments must be a JSON object");
            }
            Some(parsed)
        }
        _ => None,
    };
    let mut worker = Worker::start(&launch, "codex-browser-bridge/cli").await?;
    let run = async {
        match command {
            crate::cli::Command::Tools { name } => {
                let tools = worker.catalog().await?;
                let output = if let Some(name) = name {
                    tools
                        .iter()
                        .find(|t| t["name"] == name)
                        .cloned()
                        .context("native tool unavailable")?
                } else {
                    Value::Array(tools)
                };
                write_cli_json(&output).await?;
            }
            crate::cli::Command::Call { name, .. } => {
                let arguments = parsed_arguments.expect("call arguments validated before startup");
                print_tool_result(
                    worker.tool(&name, arguments, None).await?,
                    image_dir,
                    omit_inline_images,
                )
                .await?;
            }
            crate::cli::Command::Batch => {
                let mut reader = BufReader::new(tokio::io::stdin());
                let mut line_number = 0usize;
                loop {
                    let mut line = Vec::new();
                    let bytes = worker.read_batch_line(&mut reader, &mut line).await?;
                    if bytes == 0 {
                        break;
                    }
                    line_number += 1;
                    if line.len() > MAX_CLI_LINE_BYTES {
                        bail!("native batch line {line_number} exceeds 1 MiB");
                    }
                    let line = if line_number == 1 {
                        line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line)
                    } else {
                        &line
                    };
                    if line.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    let call: Value = serde_json::from_slice(line)
                        .with_context(|| format!("invalid batch JSON at line {line_number}"))?;
                    let name = call
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.trim().is_empty())
                        .with_context(|| format!("batch name missing at line {line_number}"))?;
                    let arguments = call.get("arguments").cloned().unwrap_or_else(|| json!({}));
                    if !arguments.is_object() {
                        bail!("batch arguments must be a JSON object at line {line_number}");
                    }
                    print_tool_result(
                        worker
                            .tool(name, arguments, call.get("_meta").cloned())
                            .await
                            .with_context(|| format!("batch stopped at line {line_number}"))?,
                        image_dir,
                        omit_inline_images,
                    )
                    .await?;
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let (result, event) = tokio::select! {
        result = run => {
            let interrupted = worker.active_request.is_some() || result.as_ref().is_err_and(|error| {
                error.is::<tokio::time::error::Elapsed>() || error.is::<IncompleteOutput>()
            });
            let event = if interrupted { "Interrupt" } else { "Stop" };
            (result, event)
        },
        _ = shutdown_signal() => (
            Err(anyhow::anyhow!("native action interrupted; outcome unknown and not replayed")),
            "Interrupt"
        ),
    };
    let cleanup = worker.close(event).await;
    finish(result, cleanup)
}

pub(super) fn save_images(value: &Value, directory: &Path) -> Result<Vec<Value>> {
    use base64::Engine;
    std::fs::create_dir_all(directory)?;
    let mut created = Vec::new();
    let result = value
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, content)| content["type"] == "image")
        .map(|(index, content)| {
            let mime = content["mimeType"]
                .as_str()
                .context("native image MIME missing")?;
            let extension = match mime {
                "image/png" => "png",
                "image/jpeg" => "jpg",
                "image/webp" => "webp",
                _ => bail!("native image format cannot be saved: {mime}"),
            };
            let bytes = base64::engine::general_purpose::STANDARD.decode(
                content["data"]
                    .as_str()
                    .context("native image data missing")?,
            )?;
            let path = directory.join(format!("native-{}-{index}.{extension}", Uuid::new_v4()));
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            created.push(path.clone());
            file.write_all(&bytes)?;
            Ok(json!({
                "content_index": index,
                "path": path,
                "mimeType": mime,
                "bytes": bytes.len(),
                "_meta": content.get("_meta")
            }))
        })
        .collect::<Result<Vec<_>>>();
    if result.is_err() {
        for path in created {
            if let Err(error) = std::fs::remove_file(path) {
                tracing::warn!(%error, "could not remove incomplete native image artifact");
            }
        }
    }
    result
}

/// The caller lost its result transport or received a malformed outcome.
#[derive(Debug)]
struct IncompleteOutput;

impl std::fmt::Display for IncompleteOutput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("native result delivery failed")
    }
}

/// Retain the full native JSON-RPC response for machine-readable CLI errors.
#[derive(Debug)]
struct NativeRpcError(Value);

impl std::fmt::Display for NativeRpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "native MCP error: {}", self.0["error"])
    }
}

impl std::error::Error for NativeRpcError {}

async fn write_cli_line(mut bytes: Vec<u8>) -> Result<()> {
    bytes.push(b'\n');
    let mut stdout = tokio::io::stdout();
    tokio::time::timeout(WRITE_TIMEOUT, async {
        stdout.write_all(&bytes).await?;
        stdout.flush().await
    })
    .await
    .context("CLI output write timed out")
    .and_then(|result| result.map_err(Into::into))
    .context(IncompleteOutput)
}

async fn write_cli_json(value: &Value) -> Result<()> {
    write_cli_line(serde_json::to_vec(value)?).await
}

pub async fn print_rpc_error(error: &anyhow::Error) -> Result<()> {
    if let Some(error) = error.downcast_ref::<NativeRpcError>() {
        write_cli_json(&error.0).await?;
    }
    Ok(())
}

fn strip_inline_images(value: &mut Value) {
    let images = value
        .get_mut("content")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter(|content| content["type"] == "image");
    for content in images {
        if let Some(object) = content.as_object_mut() {
            object.remove("data");
        }
    }
}

pub(super) fn prepare_tool_result(
    value: &mut Value,
    image_dir: Option<&Path>,
    omit_inline_images: bool,
) -> Result<()> {
    // Preserve native image data and metadata instead of the compact browser
    // CLI's summaries. The receiving shell may write image blocks to files.
    if let Some(directory) = image_dir {
        let artifacts = save_images(value, directory)?;
        value
            .as_object_mut()
            .context("native result is not an object")?
            .insert("bridge_artifacts".into(), Value::Array(artifacts));
    }
    if omit_inline_images {
        strip_inline_images(value);
    }
    Ok(())
}

async fn print_tool_result(
    mut value: Value,
    image_dir: Option<&Path>,
    omit_inline_images: bool,
) -> Result<()> {
    prepare_tool_result(&mut value, image_dir, omit_inline_images)?;
    write_cli_json(&value).await?;
    match value.get("isError") {
        None | Some(Value::Bool(false)) => Ok(()),
        Some(Value::Bool(true)) => bail!("native tool failed"),
        _ => Err(
            anyhow::anyhow!("native tool result isError must be a boolean")
                .context(IncompleteOutput),
        ),
    }
}
