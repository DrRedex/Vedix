//! Single-server MCP JSON-RPC 2.0 session handling handshake, timeouts, cancellation, and transparency.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::error::{McpError, McpResult};
use crate::events::{CallCorrelation, McpEventSink, McpTransparencyEvent, RpcCallStatus};
use crate::jsonrpc::{JsonRpcId, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse};
use crate::protocol::{
    CallToolParams, CallToolResult, ImplementationInfo, InitializeParams, InitializeResult,
    ListResourcesResult, ListToolsResult, ResourceSpec, ToolCallOutcome, ToolCallRequest, ToolSpec,
    MCP_PROTOCOL_VERSION,
};
use crate::transport::McpTransport;

/// Active MCP JSON-RPC 2.0 session bound to a single [`McpTransport`].
pub struct McpSession {
    server_name: String,
    transport_kind: String,
    transport: Arc<dyn McpTransport>,
    sink: Arc<dyn McpEventSink>,
    next_id: AtomicI64,
}

impl McpSession {
    #[must_use]
    pub fn new(
        server_name: String,
        transport_kind: impl Into<String>,
        transport: Arc<dyn McpTransport>,
        sink: Arc<dyn McpEventSink>,
    ) -> Self {
        Self {
            server_name,
            transport_kind: transport_kind.into(),
            transport,
            sink,
            next_id: AtomicI64::new(1),
        }
    }

    #[must_use]
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    #[must_use]
    pub fn transport_kind(&self) -> &str {
        &self.transport_kind
    }

    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.transport.is_alive()
    }

    #[must_use]
    pub fn process_id(&self) -> Option<u32> {
        self.transport.process_id()
    }

    /// Executes the MCP `initialize` handshake followed by `notifications/initialized`.
    pub async fn initialize(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> McpResult<InitializeResult> {
        let params = InitializeParams {
            protocol_version: MCP_PROTOCOL_VERSION.to_owned(),
            capabilities: json!({}),
            client_info: ImplementationInfo {
                name: "eng-harness".to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
            },
        };
        let params_val = serde_json::to_value(params).map_err(|err| McpError::Protocol {
            server: self.server_name.clone(),
            message: format!("failed to serialize initialize params: {err}"),
        })?;

        let (result_val, _, _, _) = self
            .call_rpc(
                "initialize",
                Some(params_val),
                None,
                timeout,
                CallCorrelation::new(),
                cancel,
            )
            .await?;

        let init_result: InitializeResult =
            serde_json::from_value(result_val).map_err(|err| McpError::Protocol {
                server: self.server_name.clone(),
                message: format!("invalid `initialize` result payload: {err}"),
            })?;

        let notif = JsonRpcNotification::new("notifications/initialized", Some(json!({})));
        let raw_notif = serde_json::to_string(&notif).map_err(|err| McpError::Protocol {
            server: self.server_name.clone(),
            message: format!("failed to serialize notifications/initialized: {err}"),
        })?;
        self.transport.send_notification(raw_notif).await?;

        Ok(init_result)
    }

    /// Sends an MCP `ping` request and returns the round-trip latency in milliseconds.
    pub async fn ping(&self, timeout: Duration, cancel: CancellationToken) -> McpResult<u32> {
        let (_, _, _, duration_ms) = self
            .call_rpc(
                "ping",
                Some(json!({})),
                None,
                timeout,
                CallCorrelation::new(),
                cancel,
            )
            .await?;
        Ok(u32::try_from(duration_ms).unwrap_or(u32::MAX))
    }

    /// Discovers all tools exposed by this server via `tools/list` (following pagination cursors).
    pub async fn list_tools(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> McpResult<Vec<ToolSpec>> {
        let mut all_tools = Vec::new();
        let mut cursor: Option<String> = None;

        for _ in 0..64 {
            let params = cursor
                .as_ref()
                .map(|c| json!({ "cursor": c }))
                .unwrap_or_else(|| json!({}));
            let (result_val, _, _, _) = self
                .call_rpc(
                    "tools/list",
                    Some(params),
                    None,
                    timeout,
                    CallCorrelation::new(),
                    cancel.clone(),
                )
                .await?;
            let page: ListToolsResult =
                serde_json::from_value(result_val).map_err(|err| McpError::Protocol {
                    server: self.server_name.clone(),
                    message: format!("invalid `tools/list` response: {err}"),
                })?;
            all_tools.extend(page.tools);
            match page.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(all_tools)
    }

    /// Lists resources exposed by this server via `resources/list`.
    pub async fn list_resources(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> McpResult<Vec<ResourceSpec>> {
        let (result_val, _, _, _) = self
            .call_rpc(
                "resources/list",
                Some(json!({})),
                None,
                timeout,
                CallCorrelation::new(),
                cancel,
            )
            .await?;
        let page: ListResourcesResult =
            serde_json::from_value(result_val).map_err(|err| McpError::Protocol {
                server: self.server_name.clone(),
                message: format!("invalid `resources/list` response: {err}"),
            })?;
        Ok(page.resources)
    }

    /// Invokes a tool via `tools/call` with hard timeout, cancellation abort, and full transparency.
    pub async fn call_tool(
        &self,
        request: ToolCallRequest,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> McpResult<ToolCallOutcome> {
        self.call_tool_supervised(request, timeout, cancel, None, true)
            .await
    }

    /// Invokes a tool while distinguishing caller `cancel` from supervisor `host_cancel` shutdown
    /// (suppressing `notifications/cancelled` when the host/transport is shutting down or when
    /// `notify_on_timeout` is disabled for `kill_on_timeout` servers).
    pub(crate) async fn call_tool_supervised(
        &self,
        request: ToolCallRequest,
        timeout: Duration,
        cancel: CancellationToken,
        host_cancel: Option<CancellationToken>,
        notify_on_timeout: bool,
    ) -> McpResult<ToolCallOutcome> {
        let params = CallToolParams {
            name: request.tool_name.clone(),
            arguments: request.arguments,
        };
        let params_val = serde_json::to_value(params).map_err(|err| McpError::Protocol {
            server: self.server_name.clone(),
            message: format!("failed to serialize `tools/call` params: {err}"),
        })?;

        let (result_val, raw_request_json, raw_response_json, duration_ms) = self
            .call_rpc_inner(
                "tools/call",
                Some(params_val),
                Some(request.tool_name.clone()),
                timeout,
                request.correlation.clone(),
                cancel,
                host_cancel,
                notify_on_timeout,
            )
            .await?;

        let call_result: CallToolResult =
            serde_json::from_value(result_val).map_err(|err| McpError::Protocol {
                server: self.server_name.clone(),
                message: format!("invalid `tools/call` result payload: {err}"),
            })?;

        Ok(ToolCallOutcome {
            correlation: request.correlation,
            server_name: self.server_name.clone(),
            tool_name: request.tool_name,
            result: call_result,
            duration_ms,
            raw_request_json,
            raw_response_json,
        })
    }

    /// Sends a raw JSON-RPC 2.0 request, emitting full transparency events before and after.
    pub async fn call_rpc(
        &self,
        method: &str,
        params: Option<Value>,
        tool_name: Option<String>,
        timeout: Duration,
        correlation: CallCorrelation,
        cancel: CancellationToken,
    ) -> McpResult<(Value, String, String, u64)> {
        self.call_rpc_inner(
            method,
            params,
            tool_name,
            timeout,
            correlation,
            cancel,
            None,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_rpc_inner(
        &self,
        method: &str,
        params: Option<Value>,
        tool_name: Option<String>,
        timeout: Duration,
        correlation: CallCorrelation,
        cancel: CancellationToken,
        host_cancel: Option<CancellationToken>,
        notify_on_timeout: bool,
    ) -> McpResult<(Value, String, String, u64)> {
        let host_tok = host_cancel.unwrap_or_default();
        if host_tok.is_cancelled() {
            return Err(McpError::ServerNotRunning(self.server_name.clone()));
        }
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled {
                server: self.server_name.clone(),
                method: method.to_owned(),
            });
        }

        let id = JsonRpcId::Number(self.next_id.fetch_add(1, Ordering::SeqCst));
        let rpc_req = JsonRpcRequest::new(id.clone(), method, params);
        let raw_req = serde_json::to_string(&rpc_req).map_err(|err| McpError::Protocol {
            server: self.server_name.clone(),
            message: format!("failed to serialize JSON-RPC request `{method}`: {err}"),
        })?;

        self.sink.on_event(McpTransparencyEvent::JsonRpcRequestSent {
            correlation: correlation.clone(),
            timestamp: Utc::now(),
            server_name: self.server_name.clone(),
            method: method.to_owned(),
            tool_name: tool_name.clone(),
            jsonrpc_id: id.clone(),
            raw_json: raw_req.clone(),
        });

        let started = Instant::now();
        let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        let transport_cancel = CancellationToken::new();
        let _cancel_guard = CancelOnDrop(transport_cancel.clone());

        let mut aborted_by_host_shutdown = false;
        let transport_outcome = tokio::select! {
            biased;
            () = host_tok.cancelled() => {
                aborted_by_host_shutdown = true;
                transport_cancel.cancel();
                Err(McpError::Transport {
                    server: self.server_name.clone(),
                    message: "MCP host shutting down".to_owned(),
                })
            }
            () = cancel.cancelled() => {
                transport_cancel.cancel();
                Err(McpError::Cancelled {
                    server: self.server_name.clone(),
                    method: method.to_owned(),
                })
            }
            () = tokio::time::sleep(timeout) => {
                transport_cancel.cancel();
                Err(McpError::Timeout {
                    server: self.server_name.clone(),
                    method: method.to_owned(),
                    timeout_ms,
                })
            }
            res = self.transport.send_request(id.clone(), raw_req.clone(), transport_cancel.clone()) => res,
        };

        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        match transport_outcome {
            Err(err @ McpError::Cancelled { .. }) => {
                if !aborted_by_host_shutdown && !host_tok.is_cancelled() {
                    self.send_cancelled_notification(&id, "cancelled by client")
                        .await;
                }
                self.sink
                    .on_event(McpTransparencyEvent::JsonRpcResponseReceived {
                        correlation,
                        timestamp: Utc::now(),
                        server_name: self.server_name.clone(),
                        method: method.to_owned(),
                        tool_name,
                        jsonrpc_id: id,
                        duration_ms,
                        outcome: RpcCallStatus::Cancelled,
                        raw_json: None,
                    });
                Err(err)
            }
            Err(err @ McpError::Timeout { .. }) => {
                if notify_on_timeout && !aborted_by_host_shutdown && !host_tok.is_cancelled() {
                    self.send_cancelled_notification(&id, &format!("timed out after {timeout_ms}ms"))
                        .await;
                }
                self.sink
                    .on_event(McpTransparencyEvent::JsonRpcResponseReceived {
                        correlation,
                        timestamp: Utc::now(),
                        server_name: self.server_name.clone(),
                        method: method.to_owned(),
                        tool_name,
                        jsonrpc_id: id,
                        duration_ms,
                        outcome: RpcCallStatus::TimedOut,
                        raw_json: None,
                    });
                Err(err)
            }
            Err(err) => {
                self.sink
                    .on_event(McpTransparencyEvent::JsonRpcResponseReceived {
                        correlation,
                        timestamp: Utc::now(),
                        server_name: self.server_name.clone(),
                        method: method.to_owned(),
                        tool_name,
                        jsonrpc_id: id,
                        duration_ms,
                        outcome: RpcCallStatus::TransportError {
                            message: err.to_string(),
                        },
                        raw_json: None,
                    });
                Err(err)
            }
            Ok(raw_resp) => {
                let parsed: JsonRpcResponse = serde_json::from_str(&raw_resp).map_err(|err| {
                    let msg = format!("malformed JSON-RPC 2.0 response: {err}");
                    self.sink
                        .on_event(McpTransparencyEvent::JsonRpcResponseReceived {
                            correlation: correlation.clone(),
                            timestamp: Utc::now(),
                            server_name: self.server_name.clone(),
                            method: method.to_owned(),
                            tool_name: tool_name.clone(),
                            jsonrpc_id: id.clone(),
                            duration_ms,
                            outcome: RpcCallStatus::TransportError {
                                message: msg.clone(),
                            },
                            raw_json: Some(raw_resp.clone()),
                        });
                    McpError::Protocol {
                        server: self.server_name.clone(),
                        message: msg,
                    }
                })?;

                if let Some(rpc_err) = parsed.error {
                    self.sink
                        .on_event(McpTransparencyEvent::JsonRpcResponseReceived {
                            correlation,
                            timestamp: Utc::now(),
                            server_name: self.server_name.clone(),
                            method: method.to_owned(),
                            tool_name,
                            jsonrpc_id: id,
                            duration_ms,
                            outcome: RpcCallStatus::RpcError {
                                code: rpc_err.code,
                                message: rpc_err.message.clone(),
                            },
                            raw_json: Some(raw_resp),
                        });
                    return Err(McpError::JsonRpc {
                        server: self.server_name.clone(),
                        code: rpc_err.code,
                        message: rpc_err.message,
                        data: rpc_err.data,
                    });
                }

                let result_val = parsed.result.unwrap_or(Value::Null);
                self.sink
                    .on_event(McpTransparencyEvent::JsonRpcResponseReceived {
                        correlation,
                        timestamp: Utc::now(),
                        server_name: self.server_name.clone(),
                        method: method.to_owned(),
                        tool_name,
                        jsonrpc_id: id,
                        duration_ms,
                        outcome: RpcCallStatus::Ok,
                        raw_json: Some(raw_resp.clone()),
                    });

                Ok((result_val, raw_req, raw_resp, duration_ms))
            }
        }
    }

    async fn send_cancelled_notification(&self, request_id: &JsonRpcId, reason: &str) {
        if !self.transport.is_alive() {
            return;
        }
        let notif = JsonRpcNotification::new(
            "notifications/cancelled",
            Some(json!({
                "requestId": request_id,
                "reason": reason,
            })),
        );
        if let Ok(raw) = serde_json::to_string(&notif) {
            let _ = tokio::time::timeout(
                Duration::from_millis(250),
                self.transport.send_notification(raw),
            )
            .await;
        }
    }

    /// Shuts down the underlying transport cleanly (killing and reaping child processes).
    pub async fn shutdown(&self) -> McpResult<()> {
        self.transport.shutdown().await
    }

    /// Immediately terminates the underlying transport without waiting for graceful exit.
    pub async fn shutdown_immediate(&self) -> McpResult<()> {
        self.transport.shutdown_immediate().await
    }
}

/// Ensures the transport-level request token is cancelled even if `call_rpc` is dropped mid-flight.
struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
