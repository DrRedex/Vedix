//! Model Context Protocol (MCP) message payloads (`initialize`, `ping`, `tools/*`, `resources/*`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::events::CallCorrelation;

/// Default MCP protocol revision advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Client/server identity object exchanged in `initialize`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImplementationInfo {
    pub name: String,
    pub version: String,
}

/// Parameters sent in `initialize`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub protocol_version: String,
    pub capabilities: Value,
    pub client_info: ImplementationInfo,
}

/// Result returned by `initialize`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: String,
    #[serde(default)]
    pub capabilities: Value,
    #[serde(default)]
    pub server_info: Option<ImplementationInfo>,
}

/// MCP tool schema returned by `tools/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSpec {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub input_schema: Value,
}

/// Result of `tools/list`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListToolsResult {
    #[serde(default)]
    pub tools: Vec<ToolSpec>,
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// Parameters sent in `tools/call`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallToolParams {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

/// Content item returned inside `tools/call` results.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolContent {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    Resource {
        resource: Value,
    },
}

/// Result returned by `tools/call`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    #[serde(default)]
    pub content: Vec<Value>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub structured_content: Option<Value>,
}

/// MCP resource descriptor returned by `resources/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceSpec {
    pub uri: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
}

/// Result of `resources/list`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResourcesResult {
    #[serde(default)]
    pub resources: Vec<ResourceSpec>,
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// Discovered tool tagged with the owning MCP server name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegisteredTool {
    pub server_name: String,
    pub spec: ToolSpec,
}

/// High-level tool execution request submitted to [`crate::McpHost::call_tool`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub server_name: String,
    pub tool_name: String,
    pub arguments: Value,
    /// Optional per-call hard timeout override (falls back to server / host config default).
    pub timeout_ms: Option<u64>,
    pub correlation: CallCorrelation,
}

impl ToolCallRequest {
    #[must_use]
    pub fn new(
        server_name: impl Into<String>,
        tool_name: impl Into<String>,
        arguments: Value,
    ) -> Self {
        Self {
            server_name: server_name.into(),
            tool_name: tool_name.into(),
            arguments,
            timeout_ms: None,
            correlation: CallCorrelation::new(),
        }
    }

    #[must_use]
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    #[must_use]
    pub fn with_correlation(mut self, correlation: CallCorrelation) -> Self {
        self.correlation = correlation;
        self
    }
}

/// Completed MCP tool call outcome including raw JSON-RPC frames and elapsed duration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallOutcome {
    pub correlation: CallCorrelation,
    pub server_name: String,
    pub tool_name: String,
    pub result: CallToolResult,
    pub duration_ms: u64,
    pub raw_request_json: String,
    pub raw_response_json: String,
}
