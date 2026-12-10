//! Error types for the Model Context Protocol (MCP) host, transports, and lifecycle supervisor.

use serde_json::Value;

/// Result alias for `harness-mcp` operations.
pub type McpResult<T> = Result<T, McpError>;

/// Structured errors returned by MCP configuration, transports, JSON-RPC calls, and supervision.
#[derive(Debug, Clone, thiserror::Error)]
pub enum McpError {
    #[error("MCP configuration error: {0}")]
    Config(String),

    #[error("MCP secret resolution error: {0}")]
    Secret(String),

    #[error("unknown MCP server `{0}`")]
    UnknownServer(String),

    #[error("MCP server `{0}` is not running")]
    ServerNotRunning(String),

    #[error("failed to spawn MCP stdio server `{server}`: {message}")]
    ProcessSpawn { server: String, message: String },

    #[error("MCP stdio server `{server}` exited unexpectedly (code: {exit_code:?})")]
    ProcessExited {
        server: String,
        exit_code: Option<i32>,
    },

    #[error("MCP transport error on `{server}`: {message}")]
    Transport { server: String, message: String },

    #[error("MCP protocol error on `{server}`: {message}")]
    Protocol { server: String, message: String },

    #[error("MCP JSON-RPC error from `{server}` (code {code}): {message}")]
    JsonRpc {
        server: String,
        code: i64,
        message: String,
        data: Option<Value>,
    },

    #[error("MCP call `{method}` on `{server}` timed out after {timeout_ms}ms")]
    Timeout {
        server: String,
        method: String,
        timeout_ms: u64,
    },

    #[error("MCP call `{method}` on `{server}` was cancelled")]
    Cancelled { server: String, method: String },
}
