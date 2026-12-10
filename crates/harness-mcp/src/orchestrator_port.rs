//! [`StageMcpPort`] adapter bridging [`McpHost`] / [`McpSupervisor`] to `harness-core`'s
//! Stage 0–3 orchestrator.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::{OrchestratorError, StageMcpCall, StageMcpPort, StageMcpResult};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::McpError;
use crate::events::CallCorrelation;
use crate::protocol::ToolCallRequest;
use crate::supervisor::{McpHost, McpSupervisor};

async fn execute_stage_mcp_call<H: McpHost + ?Sized>(
    host: &H,
    call: StageMcpCall,
    cancel: CancellationToken,
) -> Result<StageMcpResult, OrchestratorError> {
    let mut correlation = CallCorrelation::new();
    correlation.iteration_id = Some(call.iteration_id);
    correlation.thread_id = Some(call.thread_id);

    let mut req =
        ToolCallRequest::new(call.server_name.clone(), call.tool_name.clone(), call.arguments)
            .with_correlation(correlation);
    if let Some(timeout_ms) = call.timeout_ms {
        req = req.with_timeout_ms(timeout_ms);
    }

    let outcome = host.call_tool(req, cancel).await.map_err(|err| match err {
        McpError::Cancelled { .. } => OrchestratorError::Cancelled,
        other => OrchestratorError::Mcp {
            server: call.server_name,
            tool: call.tool_name,
            message: other.to_string(),
        },
    })?;

    let text_content = outcome
        .result
        .content
        .iter()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");

    Ok(StageMcpResult {
        structured_content: outcome.result.structured_content,
        text_content,
        is_error: outcome.result.is_error,
        duration_ms: outcome.duration_ms,
        raw_request_json: outcome.raw_request_json,
        raw_response_json: outcome.raw_response_json,
    })
}

#[async_trait]
impl StageMcpPort for McpSupervisor {
    async fn call_tool(
        &self,
        call: StageMcpCall,
        cancel: CancellationToken,
    ) -> Result<StageMcpResult, OrchestratorError> {
        execute_stage_mcp_call(self, call, cancel).await
    }
}

/// Dyn-compatible adapter wrapping any `Arc<dyn McpHost>` as a [`StageMcpPort`].
#[derive(Clone)]
pub struct McpHostStageAdapter {
    host: Arc<dyn McpHost>,
}

impl McpHostStageAdapter {
    #[must_use]
    pub fn new(host: Arc<dyn McpHost>) -> Self {
        Self { host }
    }

    #[must_use]
    pub fn inner(&self) -> &Arc<dyn McpHost> {
        &self.host
    }
}

#[async_trait]
impl StageMcpPort for McpHostStageAdapter {
    async fn call_tool(
        &self,
        call: StageMcpCall,
        cancel: CancellationToken,
    ) -> Result<StageMcpResult, OrchestratorError> {
        execute_stage_mcp_call(self.host.as_ref(), call, cancel).await
    }
}
