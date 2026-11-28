use super::{
    launch::{Launch, ToolPolicy},
    transport::{finish, shutdown_signal, JsonTransport, OwnedProcess, END_TIMEOUT},
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use tokio::io::{AsyncRead, AsyncWrite};
use uuid::Uuid;

pub(super) const MAX_ACTIVE_REQUESTS: usize = 1024;
const MAX_OPEN_TURNS: usize = 64;
const EOF_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(PartialEq, Eq, Clone)]
struct TurnKey {
    session: String,
    turn: String,
}

impl TurnKey {
    fn from_context(context: &Value) -> Option<Self> {
        Some(Self {
            session: context["session_id"].as_str()?.into(),
            turn: context["turn_id"].as_str()?.into(),
        })
    }
}

struct Execution {
    id: Uuid,
    key: TurnKey,
    meta: Value,
}

pub(super) struct Ending {
    key: Option<TurnKey>,
    execution_id: Option<Uuid>,
}

pub(super) struct TurnTracker {
    default: TurnKey,
    // The back is the implicit context for subsequent calls.
    open: VecDeque<Execution>,
}

impl TurnTracker {
    pub(super) fn new() -> Self {
        Self {
            default: TurnKey {
                session: Uuid::new_v4().to_string(),
                turn: Uuid::new_v4().to_string(),
            },
            open: VecDeque::new(),
        }
    }

    fn matching_turn(
        &self,
        session: Option<&str>,
        turn: Option<&str>,
    ) -> Result<Option<&Execution>> {
        if session.is_none() && turn.is_none() {
            return Ok(self.open.back());
        }
        let mut matches = self.open.iter().filter(|execution| {
            session.is_none_or(|s| s == execution.key.session)
                && turn.is_none_or(|t| t == execution.key.turn)
        });
        let target = matches.next();
        if matches.next().is_some() {
            bail!("turn_ended arguments match multiple open turns");
        }
        Ok(target)
    }

    pub(super) fn prepare_call_meta(
        &mut self,
        params: &mut Value,
        name: &str,
    ) -> Result<Option<Ending>> {
        let params = params
            .as_object_mut()
            .context("native call parameters missing")?;
        let end_args = params.get("arguments").filter(|_| name == "turn_ended");
        let argument_id = |key: &str| {
            end_args
                .and_then(|args| args.get(key))
                .map(|value| nonempty_string(value, key).map(str::to_owned))
                .transpose()
        };
        let session = argument_id("session_id")?;
        let turn = argument_id("turn_id")?;
        let target = self.matching_turn(session.as_deref(), turn.as_deref())?;
        let meta = params
            .entry("_meta")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("native metadata must be an object")?;
        for key in ["callId", "sessionId", "threadId"] {
            if let Some(value) = meta.get(key) {
                nonempty_string(value, key)?;
            }
        }
        let raw_context = meta.entry("x-codex-turn-metadata").or_insert_with(|| {
            target
                .map(|e| e.meta["x-codex-turn-metadata"].clone())
                .unwrap_or_else(|| {
                    json!({
                        "session_id":session.as_ref().unwrap_or(&self.default.session),
                        "turn_id":turn.as_ref().unwrap_or(&self.default.turn)
                    })
                })
        });
        let context = parse_context(raw_context)?;
        if session.is_some() || turn.is_some() {
            let expected_session = target.map(|e| &e.key.session).or(session.as_ref());
            let expected_turn = target.map(|e| &e.key.turn).or(turn.as_ref());
            if expected_session.is_some_and(|s| context["session_id"] != s.as_str())
                || expected_turn.is_some_and(|t| context["turn_id"] != t.as_str())
            {
                bail!("turn_ended arguments conflict with native turn metadata");
            }
        }
        meta.entry("callId")
            .or_insert_with(|| json!(Uuid::new_v4().to_string()));
        meta.entry("sessionId")
            .or_insert_with(|| context["session_id"].clone());
        meta.entry("threadId").or_insert_with(|| {
            context
                .get("thread_id")
                .unwrap_or(&context["session_id"])
                .clone()
        });
        if name == "js" {
            let key = TurnKey::from_context(&context).expect("validated turn key");
            if let Some(index) = self.open.iter().position(|e| e.key == key) {
                self.open.remove(index);
            } else if self.open.len() >= MAX_OPEN_TURNS {
                bail!("native open turn limit of {MAX_OPEN_TURNS} exceeded");
            }
            self.open.push_back(Execution {
                id: Uuid::new_v4(),
                key,
                meta: Value::Object(meta.clone()),
            });
        }
        if name != "turn_ended" {
            return Ok(None);
        }
        let args = params
            .entry("arguments")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("turn_ended arguments must be an object")?;
        args.entry("hook_event_name")
            .or_insert_with(|| json!("Stop"));
        for key in ["session_id", "turn_id"] {
            args.entry(key).or_insert_with(|| context[key].clone());
        }
        let key = TurnKey::from_context(&params["arguments"]);
        let execution_id = self
            .open
            .iter()
            .find(|e| Some(&e.key) == key.as_ref())
            .map(|execution| execution.id);
        Ok(Some(Ending { key, execution_id }))
    }

    pub(super) fn confirm(&mut self, ending: &Ending, result: &Value) {
        if !is_successful_turn_end_response(result) {
            return;
        }
        // Identical call metadata can be reused by a new js execution.
        if let Some(index) = self
            .open
            .iter()
            .position(|execution| Some(execution.id) == ending.execution_id)
        {
            let ended = self.open.remove(index).unwrap();
            if ended.key == self.default {
                self.default.turn = Uuid::new_v4().to_string();
            }
        }
    }

    pub(super) fn skip_unanswered(&mut self, ending: &Ending) {
        self.open.retain(|e| Some(&e.key) != ending.key.as_ref());
    }
    pub(super) fn cleanup_contexts(self) -> impl Iterator<Item = Value> {
        self.open.into_iter().map(|execution| execution.meta)
    }
}

fn is_successful_turn_end_response(result: &Value) -> bool {
    result.is_object() && result["isError"] != true
}

fn nonempty_string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .with_context(|| format!("native metadata requires nonempty {key}"))
}

fn cleanup_metadata(mut meta: Value) -> Value {
    if let Some(object) = meta.as_object_mut() {
        object.remove("progressToken");
        object.insert("callId".into(), json!(Uuid::new_v4().to_string()));
    }
    meta
}

pub(super) async fn cleanup_session<R, W>(
    native: &mut JsonTransport<R, W>,
    write_failed: bool,
    active: impl IntoIterator<Item = Value>,
    contexts: impl IntoIterator<Item = Value>,
    tools: &ToolPolicy,
    event: &str,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let stream_dirty = write_failed || native.writer.has_partial_write();
    let cleanup = async {
        if stream_dirty {
            bail!("native byte stream may be incomplete; cleanup requires process termination");
        }
        for id in active {
            native
                .send(json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": {"requestId": id, "reason": "client ended"}
                }))
                .await?;
        }
        let mut hook_error = Ok(());
        if tools.allows("turn_ended") {
            'hooks: for meta in contexts {
                let context = parse_context(
                    meta.get("x-codex-turn-metadata")
                        .context("execution context missing")?,
                )?;
                let id = format!("bridge-cleanup-{}", Uuid::new_v4());
                let meta = cleanup_metadata(meta);
                let request = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": {
                        "name": "turn_ended",
                        "arguments": {
                            "hook_event_name": event,
                            "session_id": context["session_id"],
                            "turn_id": context["turn_id"]
                        },
                        "_meta": meta
                    }
                });
                native.send(request).await?;
                loop {
                    let row = native
                        .receive()
                        .await?
                        .context("native disconnected before cleanup")?;
                    if row.get("method").is_none() && row["id"] == id && row.get("error").is_none()
                    {
                        if !is_successful_turn_end_response(&row["result"]) {
                            hook_error = Err(anyhow::anyhow!("native cleanup rejected"));
                        }
                        break;
                    } else if row.get("method").is_none()
                        && row["id"] == id
                        && row.get("error").is_some()
                    {
                        if is_missing_cleanup_tool(&row["error"]) {
                            tracing::debug!(
                                error = %row["error"],
                                "native runtime does not expose turn_ended; skipping synthetic hook"
                            );
                            break 'hooks;
                        }
                        hook_error =
                            Err(anyhow::anyhow!("native cleanup failed: {}", row["error"]));
                        break;
                    } else if row["method"] == "ping" && row.get("id").is_some() {
                        native
                            .send(json!({"jsonrpc":"2.0","id":row["id"],"result":{}}))
                            .await?;
                    } else if row["method"] == "elicitation/create" && row.get("id").is_some() {
                        native
                            .send(json!({
                                "jsonrpc": "2.0",
                                "id": row["id"],
                                "result": {"action": "cancel"}
                            }))
                            .await?;
                    } else if row.get("method").is_some() && row.get("id").is_some() {
                        native
                            .send(json!({
                                "jsonrpc": "2.0",
                                "id": row["id"],
                                "error": {
                                    "code": -32603,
                                    "message": "client ended before native request could be presented"
                                }
                            }))
                            .await?;
                    }
                }
            }
        }
        hook_error
    };
    let cleanup = tokio::time::timeout(END_TIMEOUT, cleanup)
        .await
        .context("native cleanup timed out")
        .and_then(|r| r);
    let closed = tokio::time::timeout(END_TIMEOUT, native.close())
        .await
        .context("native transport close timed out")
        .and_then(|r| r);
    finish(cleanup, closed).context("native cleanup was not confirmed")
}

/// Relay native MCP frames without normalizing schemas or native extensions.
/// The external MCP host owns handshake negotiation, pagination traversal,
/// interactive elicitation prompts, and client request deadlines.
pub async fn run_mcp(launch: Launch) -> Result<()> {
    let tools = launch.tool_policy();
    let (mut process, output, input) = OwnedProcess::spawn(&launch)?;
    let mut native = JsonTransport::new(output, input);
    let mut host = JsonTransport::for_side(tokio::io::stdin(), tokio::io::stdout(), "client");
    let result = relay(&mut host, &mut native, shutdown_signal(), &tools).await;
    // ChildStdin::shutdown is a no-op on supported platforms. Dropping the
    // handle delivers EOF before the process receives its graceful deadline.
    drop(native);
    let terminated = process.close().await;
    finish(result, terminated)
}

pub(super) fn is_missing_cleanup_tool(error: &Value) -> bool {
    let Some(message) = error["message"].as_str() else {
        return false;
    };
    let message = message.trim().to_ascii_lowercase();
    if error["code"].as_i64() == Some(-32601) && message == "method not found" {
        return true;
    }
    let Some((before, after)) = message.split_once("turn_ended") else {
        return false;
    };
    let separator = |c: char| c.is_ascii_whitespace() || matches!(c, ':' | '\'' | '"' | '`' | '.');
    if after.starts_with(|c: char| !separator(c)) || before.ends_with(|c: char| !separator(c)) {
        return false;
    }
    let before = before.trim_end_matches(separator);
    let after = after.trim_start_matches(separator);
    [
        "unknown tool",
        "no such tool",
        "tool not found",
        "method not found",
    ]
    .iter()
    .any(|phrase| before.ends_with(phrase))
        || after == "not found"
        || after == "was not found"
}

enum RequestKind {
    Initialize,
    Catalog,
    ToolCall { ending: Option<Ending> },
    Other,
}
struct PendingRequest {
    id: Value,
    kind: RequestKind,
    cancelled: bool,
}

type Pending = BTreeMap<String, PendingRequest>;

enum Destination {
    Native(Value),
    Local(Value),
    Ignore,
}
fn local_error(id: Value, code: i32, message: impl Into<String>) -> Destination {
    Destination::Local(
        json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message.into()}}),
    )
}

fn route_host(
    mut row: Value,
    pending: &mut Pending,
    turns: &mut TurnTracker,
    tools: &ToolPolicy,
) -> Destination {
    if !row.is_object() {
        return local_error(Value::Null, -32600, "expected JSON-RPC object");
    }
    let Some(method) = row.get("method") else {
        return Destination::Native(row);
    };
    let Some(id) = row.get("id").cloned() else {
        return if method == "tools/call" {
            Destination::Ignore
        } else {
            Destination::Native(row)
        };
    };
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return local_error(
            Value::Null,
            -32600,
            "request id must be a string or integer",
        );
    }
    let key = id.to_string();
    if pending.contains_key(&key) {
        return local_error(id, -32600, "native relay request id is already pending");
    }
    if pending.len() >= MAX_ACTIVE_REQUESTS {
        return local_error(
            id,
            -32603,
            format!("native relay active request limit of {MAX_ACTIVE_REQUESTS} exceeded"),
        );
    }
    let kind = match method.as_str() {
        Some("initialize") => RequestKind::Initialize,
        Some("tools/list") => RequestKind::Catalog,
        Some("tools/call") => {
            let Some(name) = row["params"]["name"]
                .as_str()
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
            else {
                return local_error(id, -32602, "native tools/call requires a nonempty name");
            };
            if !tools.allows(&name) {
                return local_error(
                    id,
                    -32602,
                    format!("native tool '{name}' is disabled by launch configuration"),
                );
            }
            match turns.prepare_call_meta(&mut row["params"], &name) {
                Ok(ending) => RequestKind::ToolCall { ending },
                Err(error) => return local_error(id, -32602, error.to_string()),
            }
        }
        _ => RequestKind::Other,
    };
    pending.insert(
        key,
        PendingRequest {
            id,
            kind,
            cancelled: false,
        },
    );
    Destination::Native(row)
}

impl PendingRequest {
    fn accept_response(self, row: &mut Value, turns: &mut TurnTracker, tools: &ToolPolicy) {
        match self.kind {
            RequestKind::Catalog => {
                if let Some(result) = row.get_mut("result") {
                    tools.filter_catalog(result);
                }
            }
            RequestKind::ToolCall {
                ending: Some(ending),
            } if row.get("error").is_none() => turns.confirm(&ending, &row["result"]),
            _ => {}
        }
    }

    fn retain_after_cancel(&self) -> bool {
        matches!(
            self.kind,
            RequestKind::Catalog | RequestKind::ToolCall { ending: Some(_) }
        )
    }
}

pub(super) async fn relay<HR, HW, NR, NW, F>(
    host: &mut JsonTransport<HR, HW>,
    native: &mut JsonTransport<NR, NW>,
    stop: F,
    tools: &ToolPolicy,
) -> Result<()>
where
    HR: AsyncRead + Unpin,
    HW: AsyncWrite + Unpin,
    NR: AsyncRead + Unpin,
    NW: AsyncWrite + Unpin,
    F: std::future::Future<Output = ()>,
{
    let mut turns = TurnTracker::new();
    let mut pending = Pending::new();
    let mut deferred_reply = None;
    let mut write_failed = false;
    let mut host_eof = false;
    let mut native_eof = false;
    let mut drain_deadline = None;
    tokio::pin!(stop);

    let outcome = async {
        let host_reader = &mut host.reader;
        let host_writer = &mut host.writer;
        let native_reader = &mut native.reader;
        let native_writer = &mut native.writer;
        loop {
            if host_writer.can_accept_outbound() {
                if let Some(reply) = deferred_reply.take() {
                    host_writer.enqueue(reply, None)?;
                }
            }
            if native_eof && !host_writer.has_outbound() {
                bail!("native service closed connection");
            }
            if host_eof && !native_eof && !native_writer.has_outbound() && !host_writer.has_outbound() {
                let interrupted = pending.values().any(|r| !r.cancelled && matches!(r.kind, RequestKind::ToolCall { .. }));
                return Ok::<_, anyhow::Error>(if interrupted {
                    "Interrupt"
                } else {
                    "Stop"
                });
            }
            tokio::select! {
                _ = async { tokio::time::sleep_until(drain_deadline.unwrap()).await }, if drain_deadline.is_some() => {
                    if native_eof {
                        bail!("native service closed connection; client output drain timed out");
                    }
                    bail!("host EOF drain timed out");
                }
                row = host_reader.receive(), if !native_eof && !host_eof && native_writer.can_accept_outbound() && deferred_reply.is_none() => {
                    let Some(row) = row? else {
                        host_eof = true;
                        drain_deadline = Some(tokio::time::Instant::now() + EOF_DRAIN_TIMEOUT);
                        continue;
                    };
                    match route_host(row, &mut pending, &mut turns, tools) {
                        Destination::Native(row) => {
                            let cancelled_id = (row["method"] == "notifications/cancelled")
                                .then(|| row["params"]["requestId"].to_string())
                                .filter(|id| pending.contains_key(id));
                            native_writer.enqueue(row, cancelled_id)?;
                        }
                        // One frame of lookahead lets reverse traffic flow until a local
                        // error actually needs space in the already-full host queue.
                        Destination::Local(reply) => deferred_reply = Some(reply),
                        Destination::Ignore => {}
                    }
                }
                row = native_reader.receive(), if !host_eof && !native_eof && host_writer.can_accept_outbound() => {
                    let row = match row {
                        Ok(Some(row)) => row,
                        Ok(None) => {
                            native_eof = true;
                            drain_deadline = Some(tokio::time::Instant::now() + EOF_DRAIN_TIMEOUT);
                            continue;
                        }
                        Err(err) => {
                            write_failed = true;
                            return Err(err);
                        }
                    };
                    let mut row = row;
                    if !row.is_object() {
                        write_failed = true;
                        bail!("expected a native JSON-RPC object");
                    }
                    if row.get("method").is_none() {
                        if let Some(request) = row.get("id").and_then(|id| pending.remove(&id.to_string())) {
                            native_writer.forget_cancellation(&request.id.to_string());
                            request.accept_response(&mut row, &mut turns, tools);
                        }
                    }
                    host_writer.enqueue(row, None)?;
                }
                flushed = native_writer.flush_next("native transport write timed out"), if !native_eof && native_writer.has_outbound() => {
                    match flushed {
                        Ok(Some(id)) => {
                            if let Some(request) = pending.get_mut(&id) {
                                if request.retain_after_cancel() {
                                    request.cancelled = true;
                                } else {
                                    pending.remove(&id);
                                    native_writer.forget_cancellation(&id);
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            write_failed = true;
                            bail!("native transport write failed; outcome unknown and not replayed: {error:#}");
                        }
                    }
                }
                flushed = host_writer.flush_next("client transport write timed out"), if host_writer.has_outbound() => {
                    flushed?;
                }
                _ = &mut stop => {
                    if native_writer.has_active_write() {
                        write_failed = true;
                        bail!("native action interrupted during write; outcome unknown and not replayed");
                    }
                    if host_writer.has_active_write() {
                        bail!("native action interrupted during client write; client stream may be truncated");
                    }
                    return Ok("Interrupt");
                }
            }
        }
    }
    .await;

    let event = outcome.as_ref().copied().unwrap_or("Interrupt");
    let mut unconfirmed_end = false;
    let mut cancellations = Vec::new();
    for request in pending.into_values() {
        if !request.cancelled && !matches!(request.kind, RequestKind::Initialize) {
            cancellations.push(request.id);
        }
        if let RequestKind::ToolCall {
            ending: Some(ending),
        } = request.kind
        {
            unconfirmed_end = true;
            turns.skip_unanswered(&ending);
        }
    }
    // The worker has closed its output. No more hooks or cancellations can be
    // acknowledged. The owner drops its stdin and reaps the tree in run_mcp.
    let cleanup = if native_eof {
        Ok(())
    } else {
        cleanup_session(
            native,
            write_failed,
            cancellations,
            turns.cleanup_contexts(),
            tools,
            event,
        )
        .await
    };
    let result = match outcome {
        Err(error) if unconfirmed_end => {
            Err(error.context("native turn_ended outcome unknown and not replayed"))
        }
        _ if unconfirmed_end => Err(anyhow::anyhow!(
            "native turn_ended outcome unknown and not replayed"
        )),
        Ok("Interrupt") => Err(anyhow::anyhow!(
            "native action interrupted; outcome unknown and not replayed"
        )),
        other => other.map(|_| ()),
    };
    finish(result, cleanup)
}

pub(super) fn parse_context(value: &Value) -> Result<Value> {
    let context = if let Value::String(text) = value {
        serde_json::from_str::<Value>(text)?
    } else {
        value.clone()
    };
    for key in ["session_id", "turn_id"] {
        nonempty_string(&context[key], key)?;
    }
    if let Some(thread) = context.get("thread_id") {
        nonempty_string(thread, "thread_id")?;
    }
    Ok(context)
}
