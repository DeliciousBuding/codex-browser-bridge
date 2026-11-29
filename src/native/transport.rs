use super::launch::Launch;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::{collections::VecDeque, process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

pub(super) const END_TIMEOUT: Duration = Duration::from_secs(8);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RELAY_OUTBOUND_FRAMES: usize = 256;
pub(super) const MAX_RELAY_OUTBOUND_BYTES: usize = 8 * 1024 * 1024;
const MAX_NATIVE_FRAME_BYTES: usize = 64 * 1024 * 1024;
pub(super) const MAX_CLI_LINE_BYTES: usize = 1024 * 1024;

/// Keep process ownership outside the stdio transport so cancelling a transport
/// shutdown cannot drop the only handle before the process tree has exited.
pub(super) struct OwnedProcess {
    child: Box<dyn process_wrap::tokio::ChildWrapper>,
    closed: bool,
}

impl OwnedProcess {
    pub(super) fn spawn(
        launch: &Launch,
    ) -> Result<(
        Self,
        tokio::process::ChildStdout,
        tokio::process::ChildStdin,
    )> {
        let mut command = launch.command()?;
        command
            .command_mut()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child = command
            .spawn()
            .with_context(|| format!("start native {}", launch.server.name()))?;
        let input = child.stdin().take().context("native stdin missing")?;
        let output = child.stdout().take().context("native stdout missing")?;
        Ok((
            Self {
                child,
                closed: false,
            },
            output,
            input,
        ))
    }

    pub(super) async fn close(&mut self) -> Result<()> {
        let graceful = tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await;
        tracing::debug!(
            graceful = matches!(graceful, Ok(Ok(_))),
            "native launcher exit before owned tree termination"
        );
        // Also terminate descendants if the launcher already exited on EOF.
        if let Err(error) = self.child.start_kill() {
            #[cfg(unix)]
            {
                const POSIX_ESRCH: i32 = 3;
                if error.raw_os_error() != Some(POSIX_ESRCH) {
                    return Err(error.into());
                }
            }
            #[cfg(not(unix))]
            return Err(error.into());
        }
        tokio::time::timeout(END_TIMEOUT, self.child.wait())
            .await
            .context("native process termination timed out")??;
        self.closed = true;
        Ok(())
    }
}

impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if !self.closed {
            let _ = self.child.start_kill();
        }
    }
}

pub(super) enum FrameTag {
    Request(String),
    Cancellation(String),
    ReverseReply(String),
}

struct OutboundFrame {
    bytes: Vec<u8>,
    written: usize,
    deadline: Option<tokio::time::Instant>,
    tag: Option<FrameTag>,
}

pub(super) struct JsonReader<R> {
    pub(super) reader: BufReader<R>,
    buffer: Vec<u8>,
    side: &'static str,
}

impl<R: AsyncRead + Unpin> JsonReader<R> {
    pub(super) async fn receive(&mut self) -> Result<Option<Value>> {
        loop {
            let remaining = MAX_NATIVE_FRAME_BYTES + 1 - self.buffer.len();
            let bytes = tokio::io::AsyncReadExt::take(&mut self.reader, remaining as u64)
                .read_until(b'\n', &mut self.buffer)
                .await?;
            if self.buffer.len() > MAX_NATIVE_FRAME_BYTES {
                self.buffer.clear();
                self.buffer.shrink_to(0);
                bail!("{} MCP frame exceeds 64 MiB", self.side);
            }
            let row = if self.buffer.iter().all(u8::is_ascii_whitespace) {
                None
            } else {
                Some(serde_json::from_slice(&self.buffer).context("invalid MCP JSON frame"))
            };
            self.buffer.clear();
            if self.buffer.capacity() > MAX_CLI_LINE_BYTES {
                self.buffer.shrink_to(64 * 1024);
            }
            if let Some(row) = row {
                return row.map(Some);
            }
            if bytes == 0 {
                return Ok(None);
            }
        }
    }
}

pub(super) struct JsonWriter<W> {
    pub(super) writer: W,
    outbound: VecDeque<OutboundFrame>,
    outbound_bytes: usize,
}

impl<W: AsyncWrite + Unpin> JsonWriter<W> {
    pub(super) fn enqueue(&mut self, row: Value, tag: Option<FrameTag>) -> Result<()> {
        let mut bytes = serde_json::to_vec(&row)?;
        bytes.push(b'\n');
        self.outbound_bytes = self.outbound_bytes.saturating_add(bytes.len());
        self.outbound.push_back(OutboundFrame {
            bytes,
            written: 0,
            deadline: None,
            tag,
        });
        Ok(())
    }

    // A reply may arrive before a queued cancellation finishes flushing. Its
    // receipt must not retire a later request which reuses the same id.
    pub(super) fn forget_cancellation(&mut self, id: &str) {
        for frame in &mut self.outbound {
            if matches!(&frame.tag, Some(FrameTag::Cancellation(key)) if key == id) {
                frame.tag = None;
            }
        }
    }

    pub(super) fn has_outbound(&self) -> bool {
        !self.outbound.is_empty()
    }

    pub(super) fn can_accept_outbound(&self) -> bool {
        self.outbound.len() < MAX_RELAY_OUTBOUND_FRAMES
            && self.outbound_bytes < MAX_RELAY_OUTBOUND_BYTES
    }

    pub(super) fn has_partial_write(&self) -> bool {
        self.outbound.front().is_some_and(|frame| frame.written > 0)
    }

    pub(super) fn has_active_write(&self) -> bool {
        self.outbound
            .front()
            .is_some_and(|frame| frame.written > 0 || frame.deadline.is_some())
    }

    pub(super) async fn flush_next(
        &mut self,
        timeout_context: &'static str,
        mut on_dispatch: impl FnMut(&str),
    ) -> Result<Option<FrameTag>> {
        let Some(front) = self.outbound.front_mut() else {
            return Ok(None);
        };
        let deadline = *front
            .deadline
            .get_or_insert_with(|| tokio::time::Instant::now() + WRITE_TIMEOUT);
        while front.written < front.bytes.len() {
            let count =
                tokio::time::timeout_at(deadline, self.writer.write(&front.bytes[front.written..]))
                    .await
                    .map_err(|_| anyhow::anyhow!("{timeout_context}"))??;
            if count == 0 {
                bail!("transport closed during write");
            }
            if front.written == 0 {
                if let Some(FrameTag::Request(id)) = &front.tag {
                    on_dispatch(id);
                }
            }
            front.written += count;
        }
        tokio::time::timeout_at(deadline, self.writer.flush())
            .await
            .map_err(|_| anyhow::anyhow!("{timeout_context}"))??;
        let completed = self.outbound.pop_front().expect("front frame existed");
        self.outbound_bytes = self.outbound_bytes.saturating_sub(completed.bytes.len());
        Ok(completed.tag)
    }
}

/// Standard MCP stdio framing with untyped JSON preserves native extensions
/// across both MCP relay and CLI/doctor modes. Keep the read buffer and queued
/// outbound frames on disjoint halves so select cancellation never discards a
/// partial line or partial write.
pub(super) struct JsonTransport<R, W> {
    pub(super) reader: JsonReader<R>,
    pub(super) writer: JsonWriter<W>,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> JsonTransport<R, W> {
    pub(super) fn new(reader: R, writer: W) -> Self {
        Self::for_side(reader, writer, "native")
    }

    pub(super) fn for_side(reader: R, writer: W, side: &'static str) -> Self {
        Self {
            reader: JsonReader {
                reader: BufReader::new(reader),
                buffer: Vec::new(),
                side,
            },
            writer: JsonWriter {
                writer,
                outbound: VecDeque::new(),
                outbound_bytes: 0,
            },
        }
    }

    pub(super) async fn receive(&mut self) -> Result<Option<Value>> {
        let row = self.reader.receive().await?;
        if row.as_ref().is_some_and(|value| !value.is_object()) {
            bail!("expected a native JSON-RPC object");
        }
        Ok(row)
    }

    pub(super) async fn send(&mut self, row: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&row)?;
        bytes.push(b'\n');
        self.writer.writer.write_all(&bytes).await?;
        self.writer.writer.flush().await?;
        Ok(())
    }

    pub(super) async fn close(&mut self) -> Result<()> {
        self.writer.writer.shutdown().await?;
        Ok(())
    }
}

pub(super) fn finish<T>(result: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (result, cleanup) {
        (Err(error), Err(cleanup)) => {
            let message = format!("{error}; cleanup failed: {cleanup:#}");
            Err(error.context(message))
        }
        (Err(error), Ok(())) => Err(error),
        (Ok(value), cleanup) => {
            cleanup?;
            Ok(value)
        }
    }
}

pub(super) async fn shutdown_signal() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
