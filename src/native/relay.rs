use super::{
    launch::{Launch, ToolPolicy},
    transport::{finish, shutdown_signal, FrameTag, JsonTransport, OwnedProcess, END_TIMEOUT},
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use tokio::io::{AsyncRead, AsyncWrite};
use uuid::Uuid;

pub(super) const MAX_ACTIVE_REQUESTS: usize = 1024;
const MAX_OPEN_TURNS: usize = 64;
const EOF_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone)]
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
    unconfirmed_end: bool,
}

pub(super) struct Ending {
    execution_id: Option<Uuid>,
}

pub(super) struct TurnTracker {
    default: TurnKey,
    // The back is the implicit context for subsequent calls.
    open: VecDeque<Execution>,
    // Later queued calls inherit the projected context, but only dispatched js needs cleanup.
    queued_js: VecDeque<Execution>,
}

impl TurnTracker {
    pub(super) fn new() -> Self {
        Self {
            default: TurnKey {
                session: Uuid::new_v4().to_string(),
                turn: Uuid::new_v4().to_string(),
            },
            open: VecDeque::new(),
            queued_js: VecDeque::new(),
        }
    }

    fn matching_turn(
        &self,
        session: Option<&str>,
        turn: Option<&str>,
    ) -> Result<Option<&Execution>> {
        let mut newest_first = self.queued_js.iter().rev().chain(self.open.iter().rev());
        if session.is_none() && turn.is_none() {
            return Ok(newest_first.next());
        }
        let mut matches = newest_first.filter(|execution| {
            session.is_none_or(|s| s == execution.key.session)
                && turn.is_none_or(|t| t == execution.key.turn)
        });
        let target = matches.next();
        if target.is_some_and(|first| matches.any(|other| other.key != first.key)) {
            bail!("turn_ended arguments match multiple open turns");
        }
        Ok(target)
    }

    pub(super) fn prepare_call_meta(
        &mut self,
        params: &mut Value,
        name: &str,
    ) -> Result<Option<Ending>> {
        let ending = self.prepare_queued_call_meta(params, name)?;
        if name == "js" {
            self.dispatch_js();
        }
        Ok(ending)
    }

    fn dispatch_js(&mut self) {
        let execution = self.queued_js.pop_front().expect("queued js execution");
        self.open.retain(|other| other.key != execution.key);
        self.open.push_back(execution);
    }

    fn prepare_queued_call_meta(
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
        let explicit = meta
            .get("x-codex-turn-metadata")
            .map(parse_context)
            .transpose()?;
        if let Some(context) = &explicit {
            if session
                .as_ref()
                .is_some_and(|s| context["session_id"] != s.as_str())
                || turn
                    .as_ref()
                    .is_some_and(|t| context["turn_id"] != t.as_str())
            {
                bail!("turn_ended arguments conflict with native turn metadata");
            }
        }
        let target = self.matching_turn(
            session
                .as_deref()
                .or_else(|| explicit.as_ref()?["session_id"].as_str()),
            turn.as_deref()
                .or_else(|| explicit.as_ref()?["turn_id"].as_str()),
        )?;
        let execution_id = target.map(|e| e.id);
        let context = match explicit {
            Some(context) => context,
            None => {
                let raw = target
                    .map(|e| e.meta["x-codex-turn-metadata"].clone())
                    .unwrap_or_else(|| {
                        json!({
                            "session_id": session.as_ref().unwrap_or(&self.default.session),
                            "turn_id": turn.as_ref().unwrap_or(&self.default.turn)
                        })
                    });
                let context = parse_context(&raw)?;
                meta.insert("x-codex-turn-metadata".into(), raw);
                context
            }
        };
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
            if execution_id.is_none()
                && self.open.len() + self.queued_js.len() >= MAX_OPEN_TURNS
                && self
                    .open
                    .iter()
                    .chain(&self.queued_js)
                    .map(|e| &e.key)
                    .collect::<BTreeSet<_>>()
                    .len()
                    >= MAX_OPEN_TURNS
            {
                bail!("native open turn limit of {MAX_OPEN_TURNS} exceeded");
            }
            self.queued_js.push_back(Execution {
                id: Uuid::new_v4(),
                key,
                meta: Value::Object(meta.clone()),
                unconfirmed_end: false,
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
        Ok(Some(Ending { execution_id }))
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
            if ended.key == self.default && !self.queued_js.iter().any(|e| e.key == ended.key) {
                self.default.turn = Uuid::new_v4().to_string();
            }
        }
    }

    pub(super) fn skip_unanswered(&mut self, ending: &Ending) {
        if let Some(id) = ending.execution_id {
            self.open.retain(|e| e.id != id);
        }
    }
    pub(super) fn cleanup_contexts(self) -> impl Iterator<Item = Value> {
        self.open
            .into_iter()
            .filter(|e| !e.unconfirmed_end)
            .map(|execution| execution.meta)
    }
}

fn is_successful_turn_end_response(result: &Value) -> bool {
    result.is_object() && matches!(result.get("isError"), None | Some(Value::Bool(false)))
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
    reverse_replies: impl IntoIterator<Item = Value>,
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
        for reply in reverse_replies {
            native.send(reply).await?;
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
                    } else if let Some(reply) = noninteractive_reply(&row, CLIENT_ENDED) {
                        native.send(reply).await?;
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

const CLIENT_ENDED: &str = "client ended before native request could be presented";

pub(super) fn noninteractive_reply(row: &Value, unavailable: &str) -> Option<Value> {
    let method = row.get("method")?;
    let id = row.get("id")?;
    Some(match method.as_str() {
        Some("ping") => json!({"jsonrpc":"2.0","id":id,"result":{}}),
        Some("elicitation/create") => json!({"jsonrpc":"2.0","id":id,"result":{"action":"cancel"}}),
        _ => json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":unavailable}}),
    })
}

/// Relay native MCP frames without normalizing schemas or native extensions.
/// The external MCP host owns handshake negotiation, pagination traversal,
/// interactive elicitation prompts, and client request deadlines.
pub async fn run_mcp(launch: Launch) -> Result<()> {
    for warning in &launch.warnings {
        tracing::warn!(target: "codex-browser-bridge", "{warning}");
    }
    if let Some(latest) = super::update::available_update() {
        tracing::warn!(target: "codex-browser-bridge", "{}", super::update::upgrade_hint(&latest));
    }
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
    let separator = |c: char| c.is_ascii_whitespace() || matches!(c, ':' | '\'' | '"' | '`');
    let prefix_separator = |c| c == '.' || separator(c);
    let after = match after.strip_prefix('.') {
        Some(rest) if rest.is_empty() || rest.starts_with(char::is_whitespace) => rest,
        _ => after,
    };
    if after.starts_with(|c: char| !separator(c))
        || before.ends_with(|c: char| !prefix_separator(c))
    {
        return false;
    }
    let before = before.trim_end_matches(prefix_separator);
    let after = after.trim_start_matches(separator);
    let ends_with_phrase = |phrase: &str| {
        before
            .strip_suffix(phrase)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(prefix_separator))
    };
    [
        "unknown tool",
        "no such tool",
        "tool not found",
        "method not found",
    ]
    .into_iter()
    .any(ends_with_phrase)
        || ((before.is_empty() || ends_with_phrase("tool"))
            && matches!(after, "not found" | "was not found"))
}

enum RequestKind {
    Initialize,
    Catalog,
    ToolCall { js: bool, ending: Option<Ending> },
    Other,
}
struct PendingRequest {
    id: Value,
    kind: RequestKind,
    dispatched: bool,
}

#[derive(Default)]
pub(super) struct Pending {
    active: BTreeMap<String, PendingRequest>,
    // Cancellation releases an active slot. A worker may never send a final response.
    retired: VecDeque<PendingRequest>,
    catalog_evicted: bool,
    tool_evicted: bool,
    ending_evicted: bool,
}

impl Pending {
    fn dispatch(&mut self, id: &str, turns: &mut TurnTracker) {
        let request = self.active.get_mut(id).expect("queued request");
        request.dispatched = true;
        if matches!(request.kind, RequestKind::ToolCall { js: true, .. }) {
            turns.dispatch_js();
        }
    }

    fn retire(&mut self, id: &str, turns: &mut TurnTracker) {
        if self
            .active
            .get(id)
            .is_some_and(|r| !r.dispatched || matches!(r.kind, RequestKind::Initialize))
        {
            return;
        }
        let Some(request) = self.active.remove(id) else {
            return;
        };
        if !matches!(
            request.kind,
            RequestKind::Catalog | RequestKind::ToolCall { .. }
        ) {
            return;
        }
        if self.retired.len() == MAX_ACTIVE_REQUESTS {
            match self.retired.pop_front().unwrap().kind {
                RequestKind::Catalog => self.catalog_evicted = true,
                RequestKind::ToolCall { ending, .. } => {
                    self.tool_evicted = true;
                    if let Some(ending) = ending {
                        self.ending_evicted = true;
                        if let Some(e) = turns
                            .open
                            .iter_mut()
                            .find(|e| Some(e.id) == ending.execution_id)
                        {
                            e.unconfirmed_end = true;
                        }
                    }
                }
                _ => unreachable!("only tool and catalog requests are retired"),
            }
        }
        self.retired.push_back(request);
    }

    fn take_response(&mut self, id: &Value) -> Option<PendingRequest> {
        let key = id.to_string();
        if self.active.get(&key).is_some_and(|r| r.dispatched) {
            return self.active.remove(&key);
        }
        let index = self.retired.iter().position(|r| r.id == *id)?;
        self.retired.remove(index)
    }

    fn has_unanswered_tool(&self) -> bool {
        self.tool_evicted
            || self
                .active
                .values()
                .chain(&self.retired)
                .any(|r| r.dispatched && matches!(r.kind, RequestKind::ToolCall { .. }))
    }
}

pub(super) enum Destination {
    Native(Value),
    Local(Value),
    Ignore,
}
fn local_error(id: Value, code: i32, message: impl Into<String>) -> Destination {
    Destination::Local(
        json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message.into()}}),
    )
}

pub(super) fn route_host(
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
    const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;
    if !(id.is_string()
        || id
            .as_i64()
            .is_some_and(|n| (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&n)))
    {
        return local_error(
            Value::Null,
            -32600,
            "request id must be a string or safe integer",
        );
    }
    let key = id.to_string();
    if pending.active.contains_key(&key) || pending.retired.iter().any(|r| r.id == id) {
        return local_error(id, -32600, "native relay request id is already pending");
    }
    if pending.active.len() >= MAX_ACTIVE_REQUESTS {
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
            match turns.prepare_queued_call_meta(&mut row["params"], &name) {
                Ok(ending) => RequestKind::ToolCall {
                    js: name == "js",
                    ending,
                },
                Err(error) => return local_error(id, -32602, error.to_string()),
            }
        }
        _ => RequestKind::Other,
    };
    pending.active.insert(
        key,
        PendingRequest {
            id,
            kind,
            dispatched: false,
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
                ..
            } if row.get("error").is_none() => turns.confirm(&ending, &row["result"]),
            _ => {}
        }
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
    let mut pending = Pending::default();
    let mut reverse_replies = BTreeMap::new();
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
                let interrupted = pending.has_unanswered_tool();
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
                            let tag = match (row.get("method"), row.get("id")) {
                                (Some(_), Some(id)) => Some(FrameTag::Request(id.to_string())),
                                (None, Some(id)) if reverse_replies.contains_key(&id.to_string()) => Some(FrameTag::ReverseReply(id.to_string())),
                                (Some(method), None) if method == "notifications/cancelled" => {
                                    row["params"].get("requestId").map(Value::to_string).filter(|key| pending.active.contains_key(key)).map(FrameTag::Cancellation)
                                }
                                _ => None,
                            };
                            native_writer.enqueue(row, tag)?;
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
                        if let Some(request) = row.get("id").and_then(|id| pending.take_response(id)) {
                            native_writer.forget_cancellation(&request.id.to_string());
                            request.accept_response(&mut row, &mut turns, tools);
                        } else if pending.catalog_evicted {
                            // After a tombstone expires an uncorrelated late catalog still obeys launch policy.
                            if let Some(result) = row.get_mut("result") { tools.filter_catalog(result); }
                        }
                    } else if row["method"] == "notifications/cancelled" && row.get("id").is_none() {
                        if let Some(id) = row["params"].get("requestId").map(Value::to_string) {
                            reverse_replies.remove(&id);
                            native_writer.forget_reverse_reply(&id);
                        }
                    } else if let Some(reply) = noninteractive_reply(&row, CLIENT_ENDED) {
                        let key = row["id"].to_string();
                        if reverse_replies.contains_key(&key) {
                            bail!("native reverse request id is already pending");
                        }
                        reverse_replies.insert(key, reply);
                        // The single over-limit frame is settled locally during shutdown.
                        if reverse_replies.len() > MAX_ACTIVE_REQUESTS {
                            bail!("native reverse request limit of {MAX_ACTIVE_REQUESTS} exceeded");
                        }
                    }
                    host_writer.enqueue(row, None)?;
                }
                flushed = native_writer.flush_next("native transport write timed out", |id| pending.dispatch(id, &mut turns)), if !native_eof && native_writer.has_outbound() => {
                    match flushed {
                        Ok(Some(FrameTag::Cancellation(id))) => {
                            pending.retire(&id, &mut turns);
                            native_writer.forget_cancellation(&id);
                        }
                        Ok(Some(FrameTag::ReverseReply(id))) => {
                            reverse_replies.remove(&id);
                            native_writer.forget_reverse_reply(&id);
                        }
                        Ok(None | Some(FrameTag::Request(_))) => {}
                        Err(error) => {
                            write_failed = true;
                            bail!("native transport write failed; outcome unknown and not replayed: {error:#}");
                        }
                    }
                }
                flushed = host_writer.flush_next("client transport write timed out", |_| {}), if host_writer.has_outbound() => {
                    flushed?;
                }
                _ = &mut stop => {
                    if native_writer.has_partial_write() {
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
    let mut unconfirmed_end = pending.ending_evicted;
    let mut cancellations = Vec::new();
    for (request, cancel_sent) in pending
        .active
        .into_values()
        .map(|r| (r, false))
        .chain(pending.retired.into_iter().map(|r| (r, true)))
    {
        if !request.dispatched {
            continue;
        }
        if !cancel_sent && !matches!(request.kind, RequestKind::Initialize) {
            cancellations.push(request.id);
        }
        if let RequestKind::ToolCall {
            ending: Some(ending),
            ..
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
            reverse_replies.into_values(),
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
