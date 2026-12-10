//! Hybrid local/cloud LLM router stub (scheduled for WP2).

pub use harness_core::TokenUsage;

/// Placeholder configuration for the hybrid local/cloud LLM router.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RouterConfig {
    pub local_endpoint: Option<String>,
    pub cloud_provider: Option<String>,
}
