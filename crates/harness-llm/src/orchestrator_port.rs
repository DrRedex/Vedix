//! [`StageLlmPort`] adapter bridging [`LlmRouter`] / [`HybridLlmRouter`] to `harness-core`'s
//! Stage 0–3 orchestrator with full schema validation, repair retries, and usage accounting.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::{
    OrchestratorError, StageLlmPort, StageLlmRequest, StageLlmResponse, StageLlmTaskHint,
};
use tokio_util::sync::CancellationToken;

use crate::error::LlmError;
use crate::router::{HybridLlmRouter, LlmRouter};
use crate::structured::StructuredOutputSpec;
use crate::types::{ChatMessage, CompletionRequest, ResponseFormat, RoutingContext, RoutingTask};

fn map_task_hint(hint: StageLlmTaskHint) -> RoutingTask {
    match hint {
        StageLlmTaskHint::IntakeAnalysis => RoutingTask::LedgerExtraction,
        StageLlmTaskHint::SearchPlanning | StageLlmTaskHint::LiteratureSynthesis => {
            RoutingTask::LiteratureSynthesis
        }
        StageLlmTaskHint::TradeoffDesign | StageLlmTaskHint::FeasibilityAnalysis => {
            RoutingTask::GeneralChat
        }
        StageLlmTaskHint::IcdSynthesis
        | StageLlmTaskHint::ParametricCadCodegen
        | StageLlmTaskHint::ParametricPcbCodegen
        | StageLlmTaskHint::SoftwareArchitecture
        | StageLlmTaskHint::ParametricRepair => RoutingTask::ParametricCodegen,
        StageLlmTaskHint::IntegrationGrading => RoutingTask::IntegrationGrading,
    }
}

async fn execute_stage_request<R: LlmRouter + ?Sized>(
    router: &R,
    request: StageLlmRequest,
    cancel: CancellationToken,
) -> Result<StageLlmResponse, OrchestratorError> {
    let routing_ctx = RoutingContext {
        iteration_id: Some(request.iteration_id),
        thread_id: Some(request.thread_id),
        message_id: None,
        stage: request.stage,
        domain: request.domain,
        task: map_task_hint(request.task_hint),
    };

    let spec = StructuredOutputSpec::new(request.schema_name.clone(), request.output_schema.clone());
    let completion_req = CompletionRequest {
        system_prompt: Some(request.system_prompt),
        messages: vec![ChatMessage::user(request.user_prompt)],
        tools: Vec::new(),
        temperature: Some(0.2),
        max_tokens: None,
        response_format: ResponseFormat::JsonSchema {
            name: request.schema_name,
            schema: request.output_schema,
            strict: true,
        },
        timeout_ms: None,
    };

    let validated = router
        .complete_json_validated(routing_ctx, completion_req, spec, cancel)
        .await
        .map_err(|err| match err {
            LlmError::Cancelled => OrchestratorError::Cancelled,
            LlmError::BudgetExceeded { .. } => OrchestratorError::BudgetExceeded(err.to_string()),
            other => OrchestratorError::Llm(other.to_string()),
        })?;

    let (model_id, raw_request_json) = validated
        .attempts
        .last()
        .map(|a| (a.response.model_id.clone(), a.response.raw_request_json.clone()))
        .unwrap_or_else(|| ("unknown".to_owned(), String::new()));

    Ok(StageLlmResponse {
        value: validated.value,
        model_id,
        usage: validated.total_usage,
        raw_request_json,
        attempts: validated.attempts.len(),
    })
}

#[async_trait]
impl StageLlmPort for HybridLlmRouter {
    async fn complete_structured_json(
        &self,
        request: StageLlmRequest,
        cancel: CancellationToken,
    ) -> Result<StageLlmResponse, OrchestratorError> {
        execute_stage_request(self, request, cancel).await
    }
}

/// Dyn-compatible adapter wrapping any `Arc<dyn LlmRouter>` as a [`StageLlmPort`].
#[derive(Clone)]
pub struct LlmRouterStageAdapter {
    router: Arc<dyn LlmRouter>,
}

impl LlmRouterStageAdapter {
    #[must_use]
    pub fn new(router: Arc<dyn LlmRouter>) -> Self {
        Self { router }
    }

    #[must_use]
    pub fn inner(&self) -> &Arc<dyn LlmRouter> {
        &self.router
    }
}

#[async_trait]
impl StageLlmPort for LlmRouterStageAdapter {
    async fn complete_structured_json(
        &self,
        request: StageLlmRequest,
        cancel: CancellationToken,
    ) -> Result<StageLlmResponse, OrchestratorError> {
        execute_stage_request(self.router.as_ref(), request, cancel).await
    }
}
