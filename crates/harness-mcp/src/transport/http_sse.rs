//! `HTTP/SSE` MCP transport supporting both classic MCP SSE (`GET /sse` -> `event: endpoint` +
//! `POST` + SSE response correlation) and Streamable HTTP (`POST` returning JSON or SSE).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::{McpError, McpResult};
use crate::events::{McpEventSink, McpTransparencyEvent, ServerLifecycleState};
use crate::jsonrpc::{extract_response_id, JsonRpcId};
use crate::secrets::{CredentialSource, SecretResolver};
use crate::transport::{McpTransport, MAX_SSE_LINE_BYTES};

/// MCP transport speaking JSON-RPC 2.0 over HTTP + Server-Sent Events (SSE).
pub struct HttpSseTransport {
    server_name: String,
    post_url: String,
    headers_cfg: BTreeMap<String, String>,
    bearer_secret: CredentialSource,
    header_secrets: BTreeMap<String, CredentialSource>,
    secrets: Arc<dyn SecretResolver>,
    http: reqwest::Client,
    alive: Arc<AtomicBool>,
    shutdown_token: CancellationToken,
    pending: Arc<StdMutex<HashMap<JsonRpcId, oneshot::Sender<McpResult<String>>>>>,
    sse_task: Mutex<Option<JoinHandle<()>>>,
}

impl HttpSseTransport {
    /// Connects to an HTTP/SSE MCP server, resolving credentials via `secrets`.
    ///
    /// - Performs `GET <url>` with `Accept: text/event-stream`.
    /// - If `200 OK` with `text/event-stream`, waits up to `startup_timeout` for the MCP
    ///   `event: endpoint` frame specifying the POST target URL and keeps reading SSE messages.
    /// - If `405 Method Not Allowed`, falls back cleanly to Streamable HTTP (`POST <url>`).
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        server_name: String,
        url: String,
        headers_cfg: BTreeMap<String, String>,
        bearer_secret: CredentialSource,
        header_secrets: BTreeMap<String, CredentialSource>,
        secrets: Arc<dyn SecretResolver>,
        startup_timeout: Duration,
        cancel: CancellationToken,
        sink: Arc<dyn McpEventSink>,
    ) -> McpResult<Self> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled {
                server: server_name,
                method: "sse_connect".to_owned(),
            });
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .build()
            .map_err(|err| McpError::Config(format!("failed to build HTTP client: {err}")))?;

        let auth_headers = build_http_headers(
            &server_name,
            &headers_cfg,
            &bearer_secret,
            &header_secrets,
            &*secrets,
        )?;

        let mut sse_headers = auth_headers.clone();
        sse_headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));

        let timeout_ms = u64::try_from(startup_timeout.as_millis()).unwrap_or(u64::MAX);
        let get_resp = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(McpError::Cancelled {
                    server: server_name,
                    method: "sse_connect".to_owned(),
                });
            }
            () = tokio::time::sleep(startup_timeout) => {
                return Err(McpError::Timeout {
                    server: server_name,
                    method: "sse_connect".to_owned(),
                    timeout_ms,
                });
            }
            res = http.get(&url).headers(sse_headers).send() => res.map_err(|err| McpError::Transport {
                server: server_name.clone(),
                message: format!("failed to connect to HTTP/SSE endpoint `{url}`: {err}"),
            })?,
        };

        let status = get_resp.status();
        let alive = Arc::new(AtomicBool::new(true));
        let shutdown_token = CancellationToken::new();
        let pending: Arc<StdMutex<HashMap<JsonRpcId, oneshot::Sender<McpResult<String>>>>> =
            Arc::new(StdMutex::new(HashMap::new()));

        // Streamable HTTP fallback when GET /sse is not supported.
        if status == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Ok(Self {
                server_name,
                post_url: url,
                headers_cfg,
                bearer_secret,
                header_secrets,
                secrets,
                http,
                alive,
                shutdown_token,
                pending,
                sse_task: Mutex::new(None),
            });
        }

        if !status.is_success() {
            let body = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(McpError::Cancelled {
                        server: server_name,
                        method: "sse_connect".to_owned(),
                    });
                }
                res = tokio::time::timeout(startup_timeout, get_resp.text()) => {
                    res.ok().and_then(Result::ok).unwrap_or_default()
                }
            };
            return Err(McpError::Transport {
                server: server_name,
                message: format!("HTTP/SSE connect returned HTTP {}: {body}", status.as_u16()),
            });
        }

        let (endpoint_tx, endpoint_rx) = oneshot::channel::<String>();
        let mut endpoint_tx_opt = Some(endpoint_tx);

        let task_server = server_name.clone();
        let base_url = url.clone();
        let task_alive = Arc::clone(&alive);
        let task_pending = Arc::clone(&pending);
        let task_shutdown = shutdown_token.clone();
        let task_sink = Arc::clone(&sink);

        let sse_handle = tokio::spawn(async move {
            let mut stream = get_resp.bytes_stream();
            let mut parser = SseLineParser::default();

            loop {
                let next_item = tokio::select! {
                    biased;
                    () = task_shutdown.cancelled() => break,
                    item = stream.next() => item,
                };
                let Some(chunk_res) = next_item else {
                    task_alive.store(false, Ordering::SeqCst);
                    fail_all_pending(
                        &task_pending,
                        &task_server,
                        "MCP HTTP/SSE stream closed by server".to_owned(),
                    );
                    if !task_shutdown.is_cancelled() {
                        task_sink.on_event(McpTransparencyEvent::ServerLifecycle {
                            timestamp: chrono::Utc::now(),
                            server_name: task_server.clone(),
                            state: ServerLifecycleState::Degraded,
                            detail: Some("SSE stream closed by remote server".to_owned()),
                        });
                    }
                    break;
                };

                match chunk_res {
                    Ok(bytes) => {
                        let frames = match parser.push_bytes(&bytes) {
                            Ok(f) => f,
                            Err(msg) => {
                                task_alive.store(false, Ordering::SeqCst);
                                fail_all_pending(&task_pending, &task_server, msg);
                                break;
                            }
                        };
                        for frame in frames {
                            let ev = frame.event.as_deref().unwrap_or("message");
                            let data = frame.data.trim();
                            if data.is_empty() {
                                continue;
                            }
                            if ev == "endpoint" {
                                let resolved = resolve_endpoint_url(&base_url, data);
                                if let Some(tx) = endpoint_tx_opt.take() {
                                    let _ = tx.send(resolved);
                                }
                            } else if let Some(id) = extract_response_id(data) {
                                let waiter = task_pending
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .remove(&id);
                                if let Some(tx) = waiter {
                                    let _ = tx.send(Ok(data.to_owned()));
                                }
                            }
                        }
                    }
                    Err(err) => {
                        task_alive.store(false, Ordering::SeqCst);
                        fail_all_pending(
                            &task_pending,
                            &task_server,
                            format!("SSE stream read error: {err}"),
                        );
                        break;
                    }
                }
            }
        });

        let post_url = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                shutdown_token.cancel();
                sse_handle.abort();
                let _ = sse_handle.await;
                return Err(McpError::Cancelled {
                    server: server_name,
                    method: "sse_endpoint_handshake".to_owned(),
                });
            }
            () = tokio::time::sleep(startup_timeout) => {
                shutdown_token.cancel();
                sse_handle.abort();
                let _ = sse_handle.await;
                return Err(McpError::Timeout {
                    server: server_name,
                    method: "sse_endpoint_handshake".to_owned(),
                    timeout_ms,
                });
            }
            res = endpoint_rx => match res {
                Ok(resolved) => resolved,
                Err(_) => {
                    shutdown_token.cancel();
                    sse_handle.abort();
                    let _ = sse_handle.await;
                    return Err(McpError::Transport {
                        server: server_name,
                        message: "SSE stream ended before sending `endpoint` event".to_owned(),
                    });
                }
            }
        };

        Ok(Self {
            server_name,
            post_url,
            headers_cfg,
            bearer_secret,
            header_secrets,
            secrets,
            http,
            alive,
            shutdown_token,
            pending,
            sse_task: Mutex::new(Some(sse_handle)),
        })
    }

    fn current_post_headers(&self) -> McpResult<HeaderMap> {
        let mut headers = build_http_headers(
            &self.server_name,
            &self.headers_cfg,
            &self.bearer_secret,
            &self.header_secrets,
            &*self.secrets,
        )?;
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        Ok(headers)
    }
}

#[async_trait]
impl McpTransport for HttpSseTransport {
    async fn send_request(
        &self,
        id: JsonRpcId,
        raw_frame: String,
        cancel: CancellationToken,
    ) -> McpResult<String> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled {
                server: self.server_name.clone(),
                method: "request".to_owned(),
            });
        }
        if !self.is_alive() {
            return Err(McpError::ServerNotRunning(self.server_name.clone()));
        }

        let headers = self.current_post_headers()?;
        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(id.clone(), resp_tx);
        }

        let post_fut = self
            .http
            .post(&self.post_url)
            .headers(headers)
            .body(raw_frame)
            .send();

        let post_resp = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                return Err(McpError::Cancelled {
                    server: self.server_name.clone(),
                    method: "request".to_owned(),
                });
            }
            () = self.shutdown_token.cancelled() => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                return Err(McpError::Transport {
                    server: self.server_name.clone(),
                    message: "HTTP/SSE transport shut down during request".to_owned(),
                });
            }
            res = post_fut => res.map_err(|err| {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                McpError::Transport {
                    server: self.server_name.clone(),
                    message: format!("HTTP POST failed: {err}"),
                }
            })?,
        };

        let status = post_resp.status();
        if !status.is_success() {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            let body = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(McpError::Cancelled {
                        server: self.server_name.clone(),
                        method: "request".to_owned(),
                    });
                }
                () = self.shutdown_token.cancelled() => {
                    return Err(McpError::Transport {
                        server: self.server_name.clone(),
                        message: "HTTP/SSE transport shut down while reading error body".to_owned(),
                    });
                }
                res = tokio::time::timeout(Duration::from_secs(2), post_resp.text()) => {
                    res.ok().and_then(Result::ok).unwrap_or_default()
                }
            };
            return Err(McpError::Transport {
                server: self.server_name.clone(),
                message: format!("HTTP POST returned status {}: {body}", status.as_u16()),
            });
        }

        // Handle inline JSON or inline SSE response (Streamable HTTP) if the server returned the
        // JSON-RPC reply directly in the POST body instead of `202 Accepted` + async SSE.
        let content_type = post_resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();

        if status != reqwest::StatusCode::ACCEPTED && content_type.contains("application/json") {
            let body = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                    return Err(McpError::Cancelled {
                        server: self.server_name.clone(),
                        method: "request".to_owned(),
                    });
                }
                () = self.shutdown_token.cancelled() => {
                    self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                    return Err(McpError::Transport {
                        server: self.server_name.clone(),
                        message: "HTTP/SSE transport shut down while reading JSON response".to_owned(),
                    });
                }
                res = post_resp.text() => res.map_err(|err| {
                    self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                    McpError::Transport {
                        server: self.server_name.clone(),
                        message: format!("failed to read HTTP JSON response: {err}"),
                    }
                })?,
            };
            let trimmed = body.trim();
            if extract_response_id(trimmed).as_ref() == Some(&id) {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                return Ok(trimmed.to_owned());
            }
        } else if status != reqwest::StatusCode::ACCEPTED
            && content_type.contains("text/event-stream")
        {
            let mut stream = post_resp.bytes_stream();
            let mut parser = SseLineParser::default();
            loop {
                let next_chunk = tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                        return Err(McpError::Cancelled {
                            server: self.server_name.clone(),
                            method: "request".to_owned(),
                        });
                    }
                    () = self.shutdown_token.cancelled() => {
                        self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                        return Err(McpError::Transport {
                            server: self.server_name.clone(),
                            message: "HTTP/SSE transport shut down while reading inline SSE".to_owned(),
                        });
                    }
                    item = stream.next() => item,
                };
                let Some(chunk_res) = next_chunk else {
                    break;
                };
                let bytes = chunk_res.map_err(|err| {
                    self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                    McpError::Transport {
                        server: self.server_name.clone(),
                        message: format!("inline SSE read error: {err}"),
                    }
                })?;
                let frames = parser.push_bytes(&bytes).map_err(|msg| {
                    self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                    McpError::Transport {
                        server: self.server_name.clone(),
                        message: msg,
                    }
                })?;
                for frame in frames {
                    let data = frame.data.trim();
                    if extract_response_id(data).as_ref() == Some(&id) {
                        self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                        return Ok(data.to_owned());
                    }
                }
            }
        }

        // Standard MCP SSE: await the correlated JSON-RPC response delivered on the SSE stream.
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                Err(McpError::Cancelled {
                    server: self.server_name.clone(),
                    method: "request".to_owned(),
                })
            }
            () = self.shutdown_token.cancelled() => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                Err(McpError::Transport {
                    server: self.server_name.clone(),
                    message: "HTTP/SSE transport shut down while awaiting response".to_owned(),
                })
            }
            resp = resp_rx => {
                match resp {
                    Ok(inner) => inner,
                    Err(_) => Err(McpError::Transport {
                        server: self.server_name.clone(),
                        message: "SSE response waiter dropped".to_owned(),
                    }),
                }
            }
        }
    }

    async fn send_notification(&self, raw_frame: String) -> McpResult<()> {
        if !self.is_alive() {
            return Err(McpError::ServerNotRunning(self.server_name.clone()));
        }
        let headers = self.current_post_headers()?;
        let resp = tokio::time::timeout(
            Duration::from_millis(500),
            self.http
                .post(&self.post_url)
                .headers(headers)
                .body(raw_frame)
                .send(),
        )
        .await
        .map_err(|_| McpError::Transport {
            server: self.server_name.clone(),
            message: "timed out sending HTTP notification".to_owned(),
        })?
        .map_err(|err| McpError::Transport {
            server: self.server_name.clone(),
            message: format!("HTTP notification POST failed: {err}"),
        })?;

        if !resp.status().is_success() {
            return Err(McpError::Transport {
                server: self.server_name.clone(),
                message: format!(
                    "HTTP notification POST returned status {}",
                    resp.status().as_u16()
                ),
            });
        }
        Ok(())
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && !self.shutdown_token.is_cancelled()
    }

    async fn shutdown(&self) -> McpResult<()> {
        self.alive.store(false, Ordering::SeqCst);
        self.shutdown_token.cancel();
        fail_all_pending(
            &self.pending,
            &self.server_name,
            "MCP HTTP/SSE transport shut down".to_owned(),
        );
        if let Some(handle) = self.sse_task.lock().await.take() {
            handle.abort();
            let _ = handle.await;
        }
        Ok(())
    }
}

impl Drop for HttpSseTransport {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        self.shutdown_token.cancel();
        if let Ok(mut guard) = self.sse_task.try_lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
    }
}

fn build_http_headers(
    server_name: &str,
    headers_cfg: &BTreeMap<String, String>,
    bearer_secret: &CredentialSource,
    header_secrets: &BTreeMap<String, CredentialSource>,
    secrets: &dyn SecretResolver,
) -> McpResult<HeaderMap> {
    let mut map = HeaderMap::new();
    for (k, v) in headers_cfg {
        let name = HeaderName::from_bytes(k.as_bytes()).map_err(|err| {
            McpError::Config(format!(
                "MCP server `{server_name}` invalid header name `{k}`: {err}"
            ))
        })?;
        let val = HeaderValue::from_str(v).map_err(|err| {
            McpError::Config(format!(
                "MCP server `{server_name}` invalid header value for `{k}`: {err}"
            ))
        })?;
        map.insert(name, val);
    }

    if let Some(secret) = secrets.resolve(bearer_secret)? {
        let auth_val = HeaderValue::from_str(&format!("Bearer {}", secret.expose_secret()))
            .map_err(|err| {
                McpError::Secret(format!(
                    "resolved bearer secret for `{server_name}` contains invalid HTTP header bytes: {err}"
                ))
            })?;
        map.insert(AUTHORIZATION, auth_val);
    }

    for (header_name, source) in header_secrets {
        if let Some(secret) = secrets.resolve(source)? {
            let name = HeaderName::from_bytes(header_name.as_bytes()).map_err(|err| {
                McpError::Config(format!(
                    "MCP server `{server_name}` invalid secret header name `{header_name}`: {err}"
                ))
            })?;
            let val = HeaderValue::from_str(secret.expose_secret()).map_err(|err| {
                McpError::Secret(format!(
                    "resolved secret header `{header_name}` for `{server_name}` contains invalid bytes: {err}"
                ))
            })?;
            map.insert(name, val);
        }
    }

    Ok(map)
}

fn resolve_endpoint_url(base_url: &str, endpoint: &str) -> String {
    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        return endpoint.to_owned();
    }
    // Extract scheme://host[:port] from base_url
    if let Some(scheme_end) = base_url.find("://") {
        let rest = &base_url[scheme_end + 3..];
        let origin_end = rest.find('/').map_or(base_url.len(), |idx| scheme_end + 3 + idx);
        let origin = &base_url[..origin_end];
        if endpoint.starts_with('/') {
            return format!("{origin}{endpoint}");
        }
        let dir = match base_url.rfind('/') {
            Some(pos) if pos >= origin_end => &base_url[..=pos],
            _ => return format!("{origin}/{endpoint}"),
        };
        return format!("{dir}{endpoint}");
    }
    endpoint.to_owned()
}

struct SseFrame {
    event: Option<String>,
    data: String,
}

#[derive(Default)]
struct SseLineParser {
    buffer: String,
    event: Option<String>,
    data: Vec<String>,
}

impl SseLineParser {
    fn push_bytes(&mut self, bytes: &[u8]) -> Result<Vec<SseFrame>, String> {
        let text = std::str::from_utf8(bytes)
            .map_err(|err| format!("invalid UTF-8 in MCP SSE stream: {err}"))?;
        if self.buffer.len().saturating_add(text.len()) > MAX_SSE_LINE_BYTES {
            return Err(format!(
                "MCP SSE buffer exceeded maximum size of {MAX_SSE_LINE_BYTES} bytes"
            ));
        }
        self.buffer.push_str(text);

        let mut frames = Vec::new();
        while let Some(pos) = self.buffer.find('\n') {
            let mut line = self.buffer[..pos].to_owned();
            self.buffer.drain(..=pos);
            if line.ends_with('\r') {
                line.pop();
            }
            if line.is_empty() {
                if !self.data.is_empty() || self.event.is_some() {
                    frames.push(SseFrame {
                        event: self.event.take(),
                        data: self.data.join("\n"),
                    });
                    self.data.clear();
                }
            } else if line.starts_with(':') {
                continue;
            } else if let Some(rest) = line.strip_prefix("event:") {
                self.event = Some(rest.trim().to_owned());
            } else if let Some(rest) = line.strip_prefix("data:") {
                let payload = rest.strip_prefix(' ').unwrap_or(rest);
                self.data.push(payload.to_owned());
            }
        }
        Ok(frames)
    }
}

fn fail_all_pending(
    pending: &StdMutex<HashMap<JsonRpcId, oneshot::Sender<McpResult<String>>>>,
    server_name: &str,
    message: String,
) {
    let drained: Vec<oneshot::Sender<McpResult<String>>> = {
        let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain().map(|(_, tx)| tx).collect()
    };
    for tx in drained {
        let _ = tx.send(Err(McpError::Transport {
            server: server_name.to_owned(),
            message: message.clone(),
        }));
    }
}
