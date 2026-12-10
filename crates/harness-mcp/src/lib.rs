//! Model Context Protocol (MCP) client hub stub (scheduled for WP2).

/// Placeholder configuration for an MCP server registration.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct McpServerSpec {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
}
