//! Model Context Protocol (MCP) JSON-RPC 2.0 host, `stdio` & `HTTP/SSE` transports,
//! child-process lifecycle supervisor, and full transparency event hooks.

pub mod config;
pub mod error;
pub mod events;
pub mod jsonrpc;
pub mod orchestrator_port;
pub mod protocol;
pub mod secrets;
pub mod session;
pub mod supervisor;
pub mod transport;

pub use config::{McpConfig, McpServerConfig, TransportConfig};
pub use error::{McpError, McpResult};
pub use events::{
    BroadcastEventSink, CallCorrelation, FanoutEventSink, McpEventSink, McpServerHealthSnapshot,
    McpTransparencyEvent, RecordingEventSink, RpcCallStatus, ServerLifecycleState,
};
pub use jsonrpc::{
    JsonRpcErrorObject, JsonRpcId, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
};
pub use orchestrator_port::McpHostStageAdapter;
pub use protocol::{
    CallToolParams, CallToolResult, ImplementationInfo, InitializeParams, InitializeResult,
    ListResourcesResult, ListToolsResult, RegisteredTool, ResourceSpec, ToolCallOutcome,
    ToolCallRequest, ToolContent, ToolSpec, MCP_PROTOCOL_VERSION,
};
pub use secrets::{
    CredentialSource, DefaultSecretResolver, InMemoryKeychainBackend, KeychainBackend,
    MapSecretResolver, SecretResolver, SecretString, SystemKeychainBackend,
};
pub use session::McpSession;
pub use supervisor::{McpHost, McpSupervisor};
pub use transport::McpTransport;
