//! Full transparency event stream, stderr log events, health snapshots, and `harness-gui` adapter.

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use harness_core::{IterationId, MessageId, ThreadId};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::jsonrpc::JsonRpcId;

/// Correlation metadata linking an MCP call back to an iteration, thread, and message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallCorrelation {
    pub call_id: Uuid,
    pub iteration_id: Option<IterationId>,
    pub thread_id: Option<ThreadId>,
    pub message_id: Option<MessageId>,
}

impl CallCorrelation {
    #[must_use]
    pub fn new() -> Self {
        Self {
            call_id: Uuid::now_v7(),
            iteration_id: None,
            thread_id: None,
            message_id: None,
        }
    }
}

impl Default for CallCorrelation {
    fn default() -> Self {
        Self::new()
    }
}

/// Terminal outcome of a single JSON-RPC call recorded in [`McpTransparencyEvent::JsonRpcResponseReceived`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RpcCallStatus {
    Ok,
    RpcError { code: i64, message: String },
    TimedOut,
    Cancelled,
    TransportError { message: String },
}

/// Lifecycle state of a supervised MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ServerLifecycleState {
    Stopped,
    Starting,
    Ready,
    Restarting,
    Degraded,
    Exited { code: Option<i32> },
}

/// Health snapshot of a configured MCP server (maps 1-to-1 to `harness_gui::McpServerHealth`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerHealthSnapshot {
    pub server_name: String,
    pub transport: String,
    pub healthy: bool,
    pub state: ServerLifecycleState,
    pub latency_ms: Option<u32>,
    pub tool_count: usize,
    pub detail: String,
    pub checked_at: DateTime<Utc>,
}

/// Every observable JSON-RPC frame, stderr line, and lifecycle transition emitted by `harness-mcp`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum McpTransparencyEvent {
    /// Emitted immediately before transmitting any JSON-RPC request frame.
    JsonRpcRequestSent {
        correlation: CallCorrelation,
        timestamp: DateTime<Utc>,
        server_name: String,
        method: String,
        tool_name: Option<String>,
        jsonrpc_id: JsonRpcId,
        raw_json: String,
    },
    /// Emitted when a JSON-RPC request finishes (response, JSON-RPC error, timeout, cancel, or transport failure).
    JsonRpcResponseReceived {
        correlation: CallCorrelation,
        timestamp: DateTime<Utc>,
        server_name: String,
        method: String,
        tool_name: Option<String>,
        jsonrpc_id: JsonRpcId,
        duration_ms: u64,
        outcome: RpcCallStatus,
        raw_json: Option<String>,
    },
    /// Emitted immediately for every line read from a stdio MCP child process's `stderr`.
    ServerStderrLine {
        timestamp: DateTime<Utc>,
        server_name: String,
        line: String,
    },
    /// Emitted when a supervised server starts, becomes ready, restarts, stops, exits, or fails health checks.
    ServerLifecycle {
        timestamp: DateTime<Utc>,
        server_name: String,
        state: ServerLifecycleState,
        detail: Option<String>,
    },
}

impl McpTransparencyEvent {
    /// Converts this event into a JSON object directly compatible with `harness-gui`'s
    /// `extract_transparency_headers` / `extract_transparency_payload` parser
    /// (`{ "kind": "mcp_json_rpc" | "tool_stdout", "title": ..., "body": ... }`).
    #[must_use]
    pub fn to_transparency_block_json(&self) -> Value {
        match self {
            Self::JsonRpcRequestSent {
                server_name,
                method,
                tool_name,
                jsonrpc_id,
                raw_json,
                ..
            } => {
                let target = tool_name
                    .as_deref()
                    .map(|t| format!("{method} ({t})"))
                    .unwrap_or_else(|| method.clone());
                json!({
                    "kind": "mcp_json_rpc",
                    "title": format!("MCP -> {server_name}: {target} [id={jsonrpc_id}]"),
                    "body": raw_json,
                })
            }
            Self::JsonRpcResponseReceived {
                server_name,
                method,
                tool_name,
                jsonrpc_id,
                duration_ms,
                outcome,
                raw_json,
                ..
            } => {
                let target = tool_name
                    .as_deref()
                    .map(|t| format!("{method} ({t})"))
                    .unwrap_or_else(|| method.clone());
                let status_label = match outcome {
                    RpcCallStatus::Ok => "ok",
                    RpcCallStatus::RpcError { .. } => "rpc_error",
                    RpcCallStatus::TimedOut => "timeout",
                    RpcCallStatus::Cancelled => "cancelled",
                    RpcCallStatus::TransportError { .. } => "transport_error",
                };
                let body = raw_json.clone().unwrap_or_else(|| {
                    serde_json::to_string_pretty(outcome).unwrap_or_else(|_| status_label.to_owned())
                });
                json!({
                    "kind": "mcp_json_rpc",
                    "title": format!(
                        "MCP <- {server_name}: {target} [id={jsonrpc_id}, {status_label}, {duration_ms}ms]"
                    ),
                    "body": body,
                })
            }
            Self::ServerStderrLine {
                server_name, line, ..
            } => json!({
                "kind": "tool_stdout",
                "title": format!("MCP stderr ({server_name})"),
                "body": line,
            }),
            Self::ServerLifecycle {
                server_name,
                state,
                detail,
                ..
            } => json!({
                "kind": "tool_stdout",
                "title": format!("MCP lifecycle ({server_name})"),
                "body": format!("{state:?}{}", detail.as_deref().map(|d| format!(": {d}")).unwrap_or_default()),
            }),
        }
    }
}

/// Pluggable sink receiving every [`McpTransparencyEvent`] synchronously upon emission.
pub trait McpEventSink: Send + Sync {
    fn on_event(&self, event: McpTransparencyEvent);
}

/// Sink forwarding events into a `tokio::sync::broadcast::Sender`.
pub struct BroadcastEventSink {
    tx: broadcast::Sender<McpTransparencyEvent>,
}

impl BroadcastEventSink {
    #[must_use]
    pub fn new(tx: broadcast::Sender<McpTransparencyEvent>) -> Self {
        Self { tx }
    }
}

impl McpEventSink for BroadcastEventSink {
    fn on_event(&self, event: McpTransparencyEvent) {
        let _ = self.tx.send(event);
    }
}

/// Thread-safe in-memory collector sink useful for persisting turn transcripts or running tests.
#[derive(Debug, Default)]
pub struct RecordingEventSink {
    events: Mutex<Vec<McpTransparencyEvent>>,
}

impl RecordingEventSink {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn snapshot(&self) -> Vec<McpTransparencyEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn clear(&self) {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

impl McpEventSink for RecordingEventSink {
    fn on_event(&self, event: McpTransparencyEvent) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event);
    }
}

/// Fan-out sink dispatching every event to multiple registered [`McpEventSink`]s.
#[derive(Default)]
pub struct FanoutEventSink {
    sinks: Mutex<Vec<Arc<dyn McpEventSink>>>,
}

impl FanoutEventSink {
    #[must_use]
    pub fn new(initial: Vec<Arc<dyn McpEventSink>>) -> Self {
        Self {
            sinks: Mutex::new(initial),
        }
    }

    pub fn add_sink(&self, sink: Arc<dyn McpEventSink>) {
        self.sinks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(sink);
    }
}

impl McpEventSink for FanoutEventSink {
    fn on_event(&self, event: McpTransparencyEvent) {
        let sinks = self
            .sinks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for sink in sinks {
            sink.on_event(event.clone());
        }
    }
}
