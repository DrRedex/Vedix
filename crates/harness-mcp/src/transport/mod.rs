//! Bidirectional MCP JSON-RPC 2.0 transports (`stdio` subprocess & `HTTP/SSE`).

pub mod http_sse;
pub mod process_guard;
pub mod stdio;

use async_trait::async_trait;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio_util::sync::CancellationToken;

use crate::error::McpResult;
use crate::jsonrpc::JsonRpcId;

/// Maximum byte size of a single JSON-RPC line read from a stdio MCP server (16 MiB).
pub const MAX_STDIO_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Maximum byte size retained for a single stderr log line before truncating cleanly (64 KiB).
pub const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
/// Maximum byte size buffered for an HTTP SSE stream line (16 MiB).
pub const MAX_SSE_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Low-level bidirectional transport for a single MCP server connection.
#[async_trait]
pub trait McpTransport: Send + Sync {
    /// Sends a serialized JSON-RPC 2.0 request frame and awaits its correlated raw response frame.
    async fn send_request(
        &self,
        id: JsonRpcId,
        raw_frame: String,
        cancel: CancellationToken,
    ) -> McpResult<String>;

    /// Sends a serialized JSON-RPC 2.0 notification frame (no response expected).
    async fn send_notification(&self, raw_frame: String) -> McpResult<()>;

    /// Returns `true` if the underlying child process or SSE session is alive.
    fn is_alive(&self) -> bool;

    /// Returns the OS process ID for `stdio` child processes, or `None` for remote transports.
    fn process_id(&self) -> Option<u32> {
        None
    }

    /// Cleanly terminates the transport and kills/reaps any owned child process tree.
    async fn shutdown(&self) -> McpResult<()>;

    /// Immediately terminates the transport without a graceful wait period (used for `kill_on_timeout`).
    async fn shutdown_immediate(&self) -> McpResult<()> {
        self.shutdown().await
    }
}

/// Result of reading a bounded line from an async buffered reader.
pub(crate) struct BoundedLine {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

/// Reads a single `\n`-delimited line while capping memory to `max_bytes`.
///
/// If a line exceeds `max_bytes`, the remainder up to the next `\n` (or EOF) is discarded so
/// subsequent lines remain cleanly framed and the process can never OOM on runaway output.
pub(crate) async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<BoundedLine>> {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut read_any = false;

    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            if !read_any {
                return Ok(None);
            }
            break;
        }
        read_any = true;

        if let Some(nl_pos) = buf.iter().position(|&b| b == b'\n') {
            let slice = &buf[..nl_pos];
            if !truncated {
                let remaining = max_bytes.saturating_sub(out.len());
                if slice.len() <= remaining {
                    out.extend_from_slice(slice);
                } else {
                    out.extend_from_slice(&slice[..remaining]);
                    truncated = true;
                }
            }
            reader.consume(nl_pos + 1);
            break;
        } else {
            let len = buf.len();
            if !truncated {
                let remaining = max_bytes.saturating_sub(out.len());
                if len <= remaining {
                    out.extend_from_slice(buf);
                } else {
                    out.extend_from_slice(&buf[..remaining]);
                    truncated = true;
                }
            }
            reader.consume(len);
        }
    }

    if out.last() == Some(&b'\r') {
        out.pop();
    }

    Ok(Some(BoundedLine {
        bytes: out,
        truncated,
    }))
}
