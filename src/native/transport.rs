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
        let child = command
            .spawn()
            .with_context(|| format!("start native {}", launch.server.name()))?;
        let mut process = Self {
            child,
            closed: false,
        };
        let input = process
            .child
            .stdin()
            .take()
            .context("native stdin missing")?;
        let output = process
            .child
            .stdout()
            .take()
            .context("native stdout missing")?;
        Ok((process, output, input))
    }

    pub(super) async fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        #[cfg(unix)]
        let graceful =
            match tokio::time::timeout(Duration::from_secs(3), self.wait_before_reaping()).await {
                Ok(Err(error)) if error.downcast_ref() == Some(&rustix::io::Errno::CHILD) => {
                    self.closed = true;
                    return Err(error
                        .context("native launcher already reaped; process group ownership lost"));
                }
                outcome => outcome,
            };
        #[cfg(windows)]
        let graceful = tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await;
        tracing::debug!(
            graceful = matches!(graceful, Ok(Ok(_))),
            "native launcher exit before owned tree termination"
        );
        // Also terminate descendants if the launcher already exited on EOF.
        if let Err(error) = self.child.start_kill() {
            #[cfg(unix)]
            {
                // Linux returns ESRCH when the process group is empty; macOS/XNU can
                // return EPERM when the only remaining member is an already-exited
                // zombie leader (pinned by waitid(WNOWAIT) above).
                const POSIX_EPERM: i32 = 1;
                const POSIX_ESRCH: i32 = 3;
                let zombie_only_eperm = cfg!(target_os = "macos")
                    && matches!(graceful, Ok(Ok(())))
                    && error.raw_os_error() == Some(POSIX_EPERM);
                if error.raw_os_error() != Some(POSIX_ESRCH) && !zombie_only_eperm {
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

    #[cfg(unix)]
    async fn wait_before_reaping(&mut self) -> Result<()> {
        use rustix::process::{waitid, Pid, WaitId, WaitIdOptions};
        use tokio::signal::unix::{signal, SignalKind};
        let pid = self
            .child
            .id()
            .and_then(|n| Pid::from_raw(n as i32))
            .ok_or(rustix::io::Errno::CHILD)?;
        let mut exits = signal(SignalKind::child())?;
        // wait() can reap the leader while grandchildren still own the group.
        // WNOWAIT pins its PID until start_kill has finished with the group.
        while waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG,
        )?
        .is_none()
        {
            exits.recv().await.context("child signal stream closed")?;
        }
        Ok(())
    }
}

impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if !self.closed && (cfg!(windows) || self.child.id().is_some()) {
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
    /// Set once a non-blank frame has been read; a leading UTF-8 BOM is only
    /// stripped from the first one.
    started: bool,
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
            let frame = if self.started {
                &self.buffer[..]
            } else {
                self.buffer
                    .strip_prefix(b"\xef\xbb\xbf")
                    .unwrap_or(&self.buffer)
            };
            let row = if frame.iter().all(u8::is_ascii_whitespace) {
                None
            } else {
                self.started = true;
                Some(serde_json::from_slice(frame).context("invalid MCP JSON frame"))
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

    // Once an ID is released, queued frames must still be forwarded but must
    // no longer change the state of a later request that reuses the ID.
    pub(super) fn forget_cancellation(&mut self, id: &str) {
        self.forget_tags(|tag| matches!(tag, FrameTag::Cancellation(key) if key == id));
    }

    pub(super) fn forget_reverse_reply(&mut self, id: &str) {
        self.forget_tags(|tag| matches!(tag, FrameTag::ReverseReply(key) if key == id));
    }

    fn forget_tags(&mut self, matches: impl Fn(&FrameTag) -> bool) {
        for frame in &mut self.outbound {
            if frame.tag.as_ref().is_some_and(&matches) {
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
                reader: BufReader::with_capacity(64 * 1024, reader),
                buffer: Vec::new(),
                side,
                started: false,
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
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};
        let (mut interrupt, mut brk, mut close) =
            (ctrl_c().ok(), ctrl_break().ok(), ctrl_close().ok());
        tokio::select! {
            Some(()) = async { interrupt.as_mut()?.recv().await } => {},
            Some(()) = async { brk.as_mut()?.recv().await } => {},
            Some(()) = async { close.as_mut()?.recv().await } => {},
            else => std::future::pending::<()>().await,
        }
    }
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
            return;
        }
        let _ = tokio::signal::ctrl_c().await;
    }
}
