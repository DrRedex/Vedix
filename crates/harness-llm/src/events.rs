//! Transparency and telemetry events emitted by [`crate::LlmRouter`].

use chrono::{DateTime, Utc};
use harness_core::TokenUsage;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::config::ProviderLocality;
use crate::types::{FinishReason, RoutingContext};

/// Structured transparency events for GUI collapsible blocks, audit logs, and telemetry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LlmTransparencyEvent {
    /// Emitted immediately before transmitting a request to an LLM provider.
    RequestDispatched {
        request_id: Uuid,
        timestamp: DateTime<Utc>,
        context: RoutingContext,
        profile_name: String,
        provider_id: String,
        model_id: String,
        locality: ProviderLocality,
        fell_back_from_paused_local: bool,
        /// Exact JSON request body transmitted (credentials and auth headers excluded).
        raw_request_json: String,
    },
    /// Emitted when an LLM call finishes or fails.
    ResponseFinished {
        request_id: Uuid,
        timestamp: DateTime<Utc>,
        context: RoutingContext,
        profile_name: String,
        provider_id: String,
        model_id: String,
        locality: ProviderLocality,
        fell_back_from_paused_local: bool,
        duration_ms: u64,
        usage: TokenUsage,
        finish_reason: Option<FinishReason>,
        error: Option<String>,
    },
    /// Emitted when `LocalInferenceGate` pauses, drains, or resumes.
    LocalGateChanged {
        timestamp: DateTime<Utc>,
        paused: bool,
        active_local_requests: usize,
        reason: Option<String>,
    },
}

impl LlmTransparencyEvent {
    /// Formats a transparency event as a JSON object compatible with `harness-gui`'s
    /// `TransparencyBlock` parser (`kind = "raw_prompt"`).
    #[must_use]
    pub fn to_transparency_block_json(&self) -> Option<serde_json::Value> {
        match self {
            Self::RequestDispatched {
                model_id,
                profile_name,
                fell_back_from_paused_local,
                raw_request_json,
                ..
            } => {
                let fallback_tag = if *fell_back_from_paused_local {
                    " [cloud fallback]"
                } else {
                    ""
                };
                Some(json!({
                    "kind": "raw_prompt",
                    "title": format!("LLM Prompt ({profile_name} / {model_id}){fallback_tag}"),
                    "body": raw_request_json,
                }))
            }
            Self::ResponseFinished { .. } | Self::LocalGateChanged { .. } => None,
        }
    }
}
