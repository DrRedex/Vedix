//! HTTP/SSE helpers and concrete provider adapters (OpenAI/Ollama, Anthropic, Gemini).

pub mod anthropic;
pub mod gemini;
pub mod openai_compat;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::client::LlmClient;
use crate::config::{ProviderConfig, ProviderKind};
use crate::error::{LlmError, LlmResult};
use crate::secrets::SecretResolver;
use crate::types::StreamEvent;

/// Maximum buffered bytes for an SSE or NDJSON stream line before failing cleanly.
pub const MAX_STREAM_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Instantiates the appropriate [`LlmClient`] adapter for a configured [`ProviderConfig`].
pub fn build_provider_client(
    provider_id: String,
    config: ProviderConfig,
    secrets: Arc<dyn SecretResolver>,
) -> LlmResult<Arc<dyn LlmClient>> {
    match config.kind {
        ProviderKind::Ollama | ProviderKind::OpenaiCompatible | ProviderKind::Openai => Ok(
            Arc::new(openai_compat::OpenAiCompatClient::new(
                provider_id,
                config,
                secrets,
            )?),
        ),
        ProviderKind::Anthropic => Ok(Arc::new(anthropic::AnthropicClient::new(
            provider_id,
            config,
            secrets,
        )?)),
        ProviderKind::Gemini => Ok(Arc::new(gemini::GeminiClient::new(
            provider_id,
            config,
            secrets,
        )?)),
    }
}

/// Builds a shared `reqwest::Client` configured for rustls TLS.
pub(crate) fn build_http_client() -> LlmResult<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|err| LlmError::Config(format!("failed to build HTTP client: {err}")))
}

/// Builds non-secret custom headers from `ProviderConfig::extra_headers`.
pub(crate) fn parse_extra_headers(
    provider_id: &str,
    headers: &BTreeMap<String, String>,
) -> LlmResult<HeaderMap> {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes()).map_err(|err| {
            LlmError::Config(format!(
                "provider `{provider_id}` has invalid header name `{k}`: {err}"
            ))
        })?;
        let val = HeaderValue::from_str(v).map_err(|err| {
            LlmError::Config(format!(
                "provider `{provider_id}` has invalid header value for `{k}`: {err}"
            ))
        })?;
        map.insert(name, val);
    }
    Ok(map)
}

/// Awaits `fut` bounded by both `deadline` and `cancel`.
pub(crate) async fn run_with_deadline_and_cancel<T, F>(
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancellationToken,
    fut: F,
) -> LlmResult<T>
where
    F: Future<Output = T>,
{
    if cancel.is_cancelled() {
        return Err(LlmError::Cancelled);
    }
    let now = Instant::now();
    if now >= deadline {
        return Err(LlmError::Timeout { timeout_ms });
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(LlmError::Cancelled),
        () = tokio::time::sleep(deadline - now) => Err(LlmError::Timeout { timeout_ms }),
        res = fut => Ok(res),
    }
}

/// Sends a [`StreamEvent`] over `tx` while honoring `deadline` and `cancel` even when `tx` is full.
///
/// If the receiver has been dropped, ignores the closed channel so the caller can still inspect
/// the final `CompletionResponse` if desired (unless `cancel` was triggered).
pub(crate) async fn send_stream_event(
    tx: &mpsc::Sender<StreamEvent>,
    event: StreamEvent,
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancellationToken,
) -> LlmResult<()> {
    let _ = run_with_deadline_and_cancel(deadline, timeout_ms, cancel, tx.send(event)).await?;
    Ok(())
}

/// Maps a non-2xx `reqwest::Response` into [`LlmError::HttpStatus`].
pub(crate) async fn check_http_status(
    provider_id: &str,
    response: reqwest::Response,
    deadline: Instant,
    timeout_ms: u64,
    cancel: &CancellationToken,
) -> LlmResult<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = run_with_deadline_and_cancel(deadline, timeout_ms, cancel, response.text())
        .await?
        .unwrap_or_else(|e| format!("<failed to read error body: {e}>"));
    Err(LlmError::HttpStatus {
        provider: provider_id.to_owned(),
        status: status.as_u16(),
        body,
    })
}

/// Single parsed Server-Sent Events (SSE) frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental UTF-8 SSE frame parser supporting arbitrary TCP chunk boundaries and `\r\n` / `\n`.
#[derive(Debug, Default)]
pub(crate) struct SseParser {
    buffer: String,
    current_event: Option<String>,
    current_data: Vec<String>,
}

impl SseParser {
    pub(crate) fn push_bytes(&mut self, provider: &str, bytes: &[u8]) -> LlmResult<Vec<SseFrame>> {
        let chunk = std::str::from_utf8(bytes).map_err(|err| LlmError::StreamDecode {
            provider: provider.to_owned(),
            message: format!("invalid UTF-8 in SSE stream: {err}"),
        })?;
        if self.buffer.len().saturating_add(chunk.len()) > MAX_STREAM_BUFFER_BYTES {
            return Err(LlmError::StreamDecode {
                provider: provider.to_owned(),
                message: format!(
                    "SSE line buffer exceeded {MAX_STREAM_BUFFER_BYTES} bytes"
                ),
            });
        }
        self.buffer.push_str(chunk);

        let mut frames = Vec::new();
        while let Some(newline_pos) = self.buffer.find('\n') {
            let mut line = self.buffer[..newline_pos].to_owned();
            self.buffer.drain(..=newline_pos);
            if line.ends_with('\r') {
                line.pop();
            }
            if let Some(frame) = self.process_line(&line) {
                frames.push(frame);
            }
        }
        Ok(frames)
    }

    pub(crate) fn finish(&mut self) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            let line = line.trim_end_matches('\r');
            if let Some(frame) = self.process_line(line) {
                frames.push(frame);
            }
        }
        if let Some(frame) = self.flush_frame() {
            frames.push(frame);
        }
        frames
    }

    fn process_line(&mut self, line: &str) -> Option<SseFrame> {
        if line.is_empty() {
            return self.flush_frame();
        }
        if line.starts_with(':') {
            return None;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            self.current_event = Some(rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("data:") {
            let payload = rest.strip_prefix(' ').unwrap_or(rest);
            self.current_data.push(payload.to_owned());
        }
        None
    }

    fn flush_frame(&mut self) -> Option<SseFrame> {
        if self.current_data.is_empty() && self.current_event.is_none() {
            return None;
        }
        let data = self.current_data.join("\n");
        self.current_data.clear();
        let event = self.current_event.take();
        Some(SseFrame { event, data })
    }
}

/// Incremental NDJSON line parser (used by Ollama `/api/chat` streaming).
#[derive(Debug, Default)]
pub(crate) struct NdjsonParser {
    buffer: String,
}

impl NdjsonParser {
    pub(crate) fn push_bytes(&mut self, provider: &str, bytes: &[u8]) -> LlmResult<Vec<String>> {
        let chunk = std::str::from_utf8(bytes).map_err(|err| LlmError::StreamDecode {
            provider: provider.to_owned(),
            message: format!("invalid UTF-8 in NDJSON stream: {err}"),
        })?;
        if self.buffer.len().saturating_add(chunk.len()) > MAX_STREAM_BUFFER_BYTES {
            return Err(LlmError::StreamDecode {
                provider: provider.to_owned(),
                message: format!(
                    "NDJSON line buffer exceeded {MAX_STREAM_BUFFER_BYTES} bytes"
                ),
            });
        }
        self.buffer.push_str(chunk);

        let mut lines = Vec::new();
        while let Some(pos) = self.buffer.find('\n') {
            let line = self.buffer[..pos].trim().to_owned();
            self.buffer.drain(..=pos);
            if !line.is_empty() {
                lines.push(line);
            }
        }
        Ok(lines)
    }

    pub(crate) fn finish(&mut self) -> Option<String> {
        let rem = std::mem::take(&mut self.buffer);
        let trimmed = rem.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }
}
