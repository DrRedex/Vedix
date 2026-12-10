//! End-to-end Stage 0–3 Orchestration Engine (`StageOrchestrator`) with dependency-inverted
//! async port traits for persistence (`StageStorePort`), LLM routing (`StageLlmPort`),
//! and MCP search execution (`StageMcpPort`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::context_assembler::{
    ApprovedUpstreamOutputs, AssembledStageContext, ContextAssembler, ContextAssemblyError,
    CurrentStageInput, StageContextInput,
};
use crate::fsm::{FsmError, StageFsm, TransitionOutcome};
use crate::ids::{Blake3Hash, DecisionId, IterationId, ProjectId, ThreadId};
use crate::models::{
    filter_active_decisions, Artifact, ArtifactKind, Decision, Domain, Iteration, Message,
    MessageRole, Project, Stage, Thread, ThreadStatus, TokenUsage,
};
use crate::prompt_registry::{PromptKey, PromptRegistryError};
use crate::stage_schemas::{
    NormalizedCitation, Stage0IntakeOutput, Stage1PriorArtOutput, Stage1SearchPlan,
    Stage2TradeoffsOutput, Stage3FeasibilityOutput, StageGateApproval,
};

/// Default MCP server name for `mcp-servers/search`.
pub const DEFAULT_SEARCH_MCP_SERVER: &str = "search";

/// Errors returned by [`StageOrchestrator`] and its port adapters.
#[derive(Debug, thiserror::Error)]
pub enum OrchestratorError {
    #[error("context assembly error: {0}")]
    Context(#[from] ContextAssemblyError),
    #[error("prompt registry error: {0}")]
    PromptRegistry(#[from] PromptRegistryError),
    #[error("FSM transition error: {0}")]
    Fsm(#[from] FsmError),
    #[error("store error: {0}")]
    Store(String),
    #[error("LLM error: {0}")]
    Llm(String),
    #[error("MCP tool error ({server}/{tool}): {message}")]
    Mcp {
        server: String,
        tool: String,
        message: String,
    },
    #[error("missing required stage artifact ({kind:?} at stage {stage:?})")]
    MissingStageArtifact { stage: Stage, kind: ArtifactKind },
    #[error("failed parsing structured output for {stage:?}: {message}")]
    ParseOutput { stage: Stage, message: String },
    #[error("stage {stage:?} cannot be run in-place on iteration in state {status:?} at stage {current_stage:?}")]
    InvalidStageState {
        stage: Stage,
        current_stage: Stage,
        status: crate::models::IterationStatus,
    },
    #[error("operation cancelled")]
    Cancelled,
}

/// Semantic workload hint passed to [`StageLlmPort`] so `harness-llm` routes cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageLlmTaskHint {
    IntakeAnalysis,
    SearchPlanning,
    LiteratureSynthesis,
    TradeoffDesign,
    FeasibilityAnalysis,
}

/// Structured LLM call request issued by [`StageOrchestrator`].
#[derive(Debug, Clone)]
pub struct StageLlmRequest {
    pub iteration_id: IterationId,
    pub thread_id: ThreadId,
    pub stage: Stage,
    pub domain: Domain,
    pub task_hint: StageLlmTaskHint,
    pub system_prompt: String,
    pub user_prompt: String,
    pub schema_name: String,
    pub output_schema: Value,
}

/// Validated JSON LLM completion returned by [`StageLlmPort`].
#[derive(Debug, Clone)]
pub struct StageLlmResponse {
    pub value: Value,
    pub model_id: String,
    pub usage: TokenUsage,
    pub raw_request_json: String,
    pub attempts: usize,
}

/// MCP tool invocation issued by [`StageOrchestrator`].
#[derive(Debug, Clone)]
pub struct StageMcpCall {
    pub server_name: String,
    pub tool_name: String,
    pub arguments: Value,
    pub iteration_id: IterationId,
    pub stage: Stage,
    pub thread_id: ThreadId,
    pub timeout_ms: Option<u64>,
}

/// Outcome returned by [`StageMcpPort::call_tool`].
#[derive(Debug, Clone)]
pub struct StageMcpResult {
    pub structured_content: Option<Value>,
    pub text_content: String,
    pub is_error: bool,
    pub duration_ms: u64,
    pub raw_request_json: String,
    pub raw_response_json: String,
}

/// Write envelope for storing a stage artifact in CAS + SQLite.
#[derive(Debug, Clone)]
pub struct StageArtifactWrite {
    pub iteration_id: IterationId,
    pub stage: Stage,
    pub domain: Domain,
    pub kind: ArtifactKind,
    pub logical_name: String,
    pub file_path: String,
    pub bytes: Vec<u8>,
    pub mime_type: Option<String>,
    pub metadata_json: Value,
}

/// Write envelope for appending an auditable message to a stage thread.
#[derive(Debug, Clone)]
pub struct StageMessageWrite {
    pub thread_id: ThreadId,
    pub role: MessageRole,
    pub content: String,
    pub model_id: Option<String>,
    pub token_usage: Option<TokenUsage>,
    pub tool_calls_json: Option<Value>,
}

/// Write envelope for committing a structured Decision Ledger record.
#[derive(Debug, Clone)]
pub struct StageDecisionWrite {
    pub iteration_id: IterationId,
    pub stage: Stage,
    pub domain: Domain,
    pub title: String,
    pub rationale: String,
    pub constraint_json: Value,
    pub supersedes_decision_id: Option<DecisionId>,
}

/// Persistence port implemented by `harness-store::HarnessStore`.
#[async_trait]
pub trait StageStorePort: Send + Sync {
    async fn get_project(&self, id: ProjectId) -> Result<Project, OrchestratorError>;
    async fn get_iteration(&self, id: IterationId) -> Result<Iteration, OrchestratorError>;
    async fn list_iterations_for_project(
        &self,
        project_id: ProjectId,
    ) -> Result<Vec<Iteration>, OrchestratorError>;
    async fn active_decisions_at_stage(
        &self,
        iteration_id: IterationId,
        up_to_stage: Stage,
    ) -> Result<Vec<Decision>, OrchestratorError>;
    async fn list_artifacts_for_iteration(
        &self,
        iteration_id: IterationId,
        stage: Option<Stage>,
    ) -> Result<Vec<Artifact>, OrchestratorError>;
    async fn read_cas_bytes(&self, hash: &Blake3Hash) -> Result<Vec<u8>, OrchestratorError>;
    async fn store_artifact_bytes(
        &self,
        input: StageArtifactWrite,
    ) -> Result<Artifact, OrchestratorError>;
    async fn list_threads_for_iteration(
        &self,
        iteration_id: IterationId,
        stage: Option<Stage>,
    ) -> Result<Vec<Thread>, OrchestratorError>;
    async fn create_thread(
        &self,
        iteration_id: IterationId,
        stage: Stage,
        domain: Domain,
        title: String,
    ) -> Result<Thread, OrchestratorError>;
    async fn update_thread_status(
        &self,
        thread_id: ThreadId,
        status: ThreadStatus,
    ) -> Result<Thread, OrchestratorError>;
    async fn append_message(&self, input: StageMessageWrite) -> Result<Message, OrchestratorError>;
    async fn commit_decision(
        &self,
        input: StageDecisionWrite,
    ) -> Result<Decision, OrchestratorError>;
    async fn advance_iteration_stage(
        &self,
        iteration_id: IterationId,
        required_domains: &[Domain],
    ) -> Result<(Iteration, TransitionOutcome), OrchestratorError>;
    async fn branch_iteration(
        &self,
        parent_id: IterationId,
        branch_stage: Stage,
        new_version_tag: String,
    ) -> Result<Iteration, OrchestratorError>;
}

/// Structured LLM port implemented by `harness-llm::LlmRouter`.
#[async_trait]
pub trait StageLlmPort: Send + Sync {
    async fn complete_structured_json(
        &self,
        request: StageLlmRequest,
        cancel: CancellationToken,
    ) -> Result<StageLlmResponse, OrchestratorError>;
}

/// MCP tool execution port implemented by `harness-mcp::McpHost`.
#[async_trait]
pub trait StageMcpPort: Send + Sync {
    async fn call_tool(
        &self,
        call: StageMcpCall,
        cancel: CancellationToken,
    ) -> Result<StageMcpResult, OrchestratorError>;
}

/// Configuration for [`StageOrchestrator`].
#[derive(Debug, Clone)]
pub struct StageOrchestratorConfig {
    /// Registered MCP server name exposing `search_web`, `search_academic_papers`, and `search_patents`.
    pub search_mcp_server: String,
    /// Maximum results requested per MCP search query in Stage 1.
    pub max_search_results_per_query: usize,
    /// Per-call timeout (ms) for Stage 1 search MCP tool calls.
    pub search_tool_timeout_ms: u64,
}

impl Default for StageOrchestratorConfig {
    fn default() -> Self {
        Self {
            search_mcp_server: DEFAULT_SEARCH_MCP_SERVER.to_owned(),
            max_search_results_per_query: 5,
            search_tool_timeout_ms: 20_000,
        }
    }
}

/// Result returned after executing a Stage 0–3 pipeline run.
#[derive(Debug, Clone)]
pub struct StageRunResult<T> {
    pub output: T,
    pub primary_artifact: Artifact,
    pub auxiliary_artifacts: Vec<Artifact>,
    pub assistant_message: Message,
    pub assembled_context: AssembledStageContext,
    pub total_usage: TokenUsage,
}

/// Outcome of submitting a Human Gate approval or upstream revision for Stages 0–3.
#[derive(Debug, Clone)]
pub enum StageGateOutcome {
    /// Gate approved in-place on the active mutable iteration and advanced sequentially.
    ApprovedAndAdvanced {
        iteration: Iteration,
        decision: Decision,
        next_stage: Option<Stage>,
        next_thread_id: Option<ThreadId>,
    },
    /// Upstream revision froze the parent iteration, branched a new iteration via
    /// `branch_iteration`, superseded the upstream decision, and queued downstream regeneration.
    BranchedAndAdvanced {
        parent_iteration_id: IterationId,
        new_iteration: Iteration,
        branch_stage: Stage,
        decision: Decision,
        superseded_decision_id: Option<DecisionId>,
        next_stage: Option<Stage>,
        next_thread_id: Option<ThreadId>,
    },
}

/// End-to-end Stage 0–3 Orchestration Engine.
pub struct StageOrchestrator<S, L, M> {
    store: Arc<S>,
    llm: Arc<L>,
    mcp: Arc<M>,
    assembler: ContextAssembler,
    config: StageOrchestratorConfig,
}

impl<S, L, M> StageOrchestrator<S, L, M>
where
    S: StageStorePort,
    L: StageLlmPort,
    M: StageMcpPort,
{
    #[must_use]
    pub fn new(store: Arc<S>, llm: Arc<L>, mcp: Arc<M>, assembler: ContextAssembler) -> Self {
        Self {
            store,
            llm,
            mcp,
            assembler,
            config: StageOrchestratorConfig::default(),
        }
    }

    #[must_use]
    pub fn with_config(
        store: Arc<S>,
        llm: Arc<L>,
        mcp: Arc<M>,
        assembler: ContextAssembler,
        config: StageOrchestratorConfig,
    ) -> Self {
        Self {
            store,
            llm,
            mcp,
            assembler,
            config,
        }
    }

    #[must_use]
    pub fn assembler(&self) -> &ContextAssembler {
        &self.assembler
    }

    // =========================================================================
    // Stage 0 — Idea Intake
    // =========================================================================

    pub async fn run_stage0_intake(
        &self,
        iteration_id: IterationId,
        thread_id: ThreadId,
        raw_idea_prompt: impl Into<String>,
        revision_feedback: Option<String>,
        cancel: CancellationToken,
    ) -> Result<StageRunResult<Stage0IntakeOutput>, OrchestratorError> {
        let (project, iteration) = self.load_mutable_iteration(iteration_id, Stage::Intake).await?;
        let decisions = self
            .store
            .active_decisions_at_stage(iteration_id, Stage::Intake)
            .await?;

        let assembled = self.assembler.assemble(&StageContextInput {
            project_name: project.name,
            project_description: project.description,
            iteration_version_tag: iteration.version_tag,
            target_stage: Stage::Intake,
            ledger_decisions: decisions,
            approved_outputs: ApprovedUpstreamOutputs::default(),
            stage_input: CurrentStageInput::Stage0Idea {
                raw_idea_prompt: raw_idea_prompt.into(),
                revision_feedback,
            },
        })?;

        let llm_resp = self
            .invoke_structured::<Stage0IntakeOutput>(
                iteration_id,
                thread_id,
                Stage::Intake,
                Domain::System,
                StageLlmTaskHint::IntakeAnalysis,
                &assembled,
                cancel,
            )
            .await?;

        let artifact = self
            .store_json_artifact(
                iteration_id,
                Stage::Intake,
                Domain::System,
                ArtifactKind::IntakeSpec,
                "stage0_intake.json",
                "stage0/stage0_intake.json",
                &llm_resp.output,
                json!({
                    "prompt_version": assembled.prompt_version,
                    "prompt_digest": assembled.prompt_digest,
                    "schema_name": assembled.output_schema_name,
                    "model_id": llm_resp.model_id,
                }),
            )
            .await?;

        let transparency = json!([assembled.to_transparency_block()]);
        let msg = self
            .store
            .append_message(StageMessageWrite {
                thread_id,
                role: MessageRole::Assistant,
                content: llm_resp.output.to_summary_markdown(),
                model_id: Some(llm_resp.model_id),
                token_usage: Some(llm_resp.usage.clone()),
                tool_calls_json: Some(transparency),
            })
            .await?;

        let _ = self
            .store
            .update_thread_status(thread_id, ThreadStatus::AwaitingApproval)
            .await?;

        Ok(StageRunResult {
            output: llm_resp.output,
            primary_artifact: artifact,
            auxiliary_artifacts: Vec::new(),
            assistant_message: msg,
            assembled_context: assembled,
            total_usage: llm_resp.usage,
        })
    }

    // =========================================================================
    // Stage 1 — Prior Art & Literature (Live MCP Search + Citation Synthesis)
    // =========================================================================

    pub async fn run_stage1_prior_art(
        &self,
        iteration_id: IterationId,
        thread_id: ThreadId,
        additional_focus: Option<String>,
        revision_feedback: Option<String>,
        cancel: CancellationToken,
    ) -> Result<StageRunResult<Stage1PriorArtOutput>, OrchestratorError> {
        let (project, iteration) = self
            .load_mutable_iteration(iteration_id, Stage::PriorArt)
            .await?;
        let decisions = self
            .store
            .active_decisions_at_stage(iteration_id, Stage::PriorArt)
            .await?;
        let stage0: Stage0IntakeOutput = self
            .load_latest_stage_json(iteration_id, Stage::Intake, &ArtifactKind::IntakeSpec)
            .await?;

        let approved_outputs = ApprovedUpstreamOutputs {
            stage0_intake: Some(stage0.clone()),
            ..Default::default()
        };

        // Step 1A: Plan search queries strictly from Ledger + Stage 0 Intake.
        let plan_ctx = self.assembler.assemble(&StageContextInput {
            project_name: project.name.clone(),
            project_description: project.description.clone(),
            iteration_version_tag: iteration.version_tag.clone(),
            target_stage: Stage::PriorArt,
            ledger_decisions: decisions.clone(),
            approved_outputs: approved_outputs.clone(),
            stage_input: CurrentStageInput::Stage1PlanQueries { additional_focus },
        })?;

        let plan_resp = self
            .invoke_structured::<Stage1SearchPlan>(
                iteration_id,
                thread_id,
                Stage::PriorArt,
                Domain::System,
                StageLlmTaskHint::SearchPlanning,
                &plan_ctx,
                cancel.clone(),
            )
            .await?;

        // Step 1B: Execute live MCP search calls against `mcp-servers/search`.
        let mut mcp_transparency_blocks = vec![plan_ctx.to_transparency_block()];
        let mut collected_citations: Vec<NormalizedCitation> = Vec::new();
        let mut search_warnings: Vec<String> = Vec::new();
        let max_results = self.config.max_search_results_per_query;

        for query in &plan_resp.output.web_queries {
            if cancel.is_cancelled() {
                return Err(OrchestratorError::Cancelled);
            }
            self.execute_search_call(
                iteration_id,
                thread_id,
                "search_web",
                json!({ "query": query, "max_results": max_results }),
                &mut collected_citations,
                &mut search_warnings,
                &mut mcp_transparency_blocks,
                cancel.clone(),
            )
            .await?;
        }

        for query in &plan_resp.output.academic_queries {
            if cancel.is_cancelled() {
                return Err(OrchestratorError::Cancelled);
            }
            self.execute_search_call(
                iteration_id,
                thread_id,
                "search_academic_papers",
                json!({
                    "query": query,
                    "sources": ["arxiv", "semantic_scholar"],
                    "max_results": max_results
                }),
                &mut collected_citations,
                &mut search_warnings,
                &mut mcp_transparency_blocks,
                cancel.clone(),
            )
            .await?;
        }

        for query in &plan_resp.output.patent_queries {
            if cancel.is_cancelled() {
                return Err(OrchestratorError::Cancelled);
            }
            self.execute_search_call(
                iteration_id,
                thread_id,
                "search_patents",
                json!({ "query": query, "max_results": max_results }),
                &mut collected_citations,
                &mut search_warnings,
                &mut mcp_transparency_blocks,
                cancel.clone(),
            )
            .await?;
        }

        let deduplicated = deduplicate_citations(collected_citations);
        let search_dossier_json = json!({
            "search_plan": plan_resp.output,
            "retrieved_citations": deduplicated,
            "warnings": search_warnings,
        });

        // Step 1C: Synthesize citation-backed SOTA brief + comparison table.
        let synth_ctx = self.assembler.assemble(&StageContextInput {
            project_name: project.name,
            project_description: project.description,
            iteration_version_tag: iteration.version_tag,
            target_stage: Stage::PriorArt,
            ledger_decisions: decisions,
            approved_outputs,
            stage_input: CurrentStageInput::Stage1Synthesize {
                search_dossier_json,
                revision_feedback,
            },
        })?;

        let synth_resp = self
            .invoke_structured::<Stage1PriorArtOutput>(
                iteration_id,
                thread_id,
                Stage::PriorArt,
                Domain::System,
                StageLlmTaskHint::LiteratureSynthesis,
                &synth_ctx,
                cancel,
            )
            .await?;

        mcp_transparency_blocks.push(synth_ctx.to_transparency_block());

        let total_usage = sum_usage(&plan_resp.usage, &synth_resp.usage);

        let brief_artifact = self
            .store_json_artifact(
                iteration_id,
                Stage::PriorArt,
                Domain::System,
                ArtifactKind::PriorArtBrief,
                "stage1_prior_art.json",
                "stage1/stage1_prior_art.json",
                &synth_resp.output,
                json!({
                    "prompt_version": synth_ctx.prompt_version,
                    "prompt_digest": synth_ctx.prompt_digest,
                    "citation_count": synth_resp.output.citations.len(),
                    "model_id": synth_resp.model_id,
                }),
            )
            .await?;

        let bibtex_artifact = self
            .store
            .store_artifact_bytes(StageArtifactWrite {
                iteration_id,
                stage: Stage::PriorArt,
                domain: Domain::System,
                kind: ArtifactKind::Other("bibtex".to_owned()),
                logical_name: "stage1_references.bib".to_owned(),
                file_path: "stage1/stage1_references.bib".to_owned(),
                bytes: synth_resp.output.bibtex_bundle().into_bytes(),
                mime_type: Some("application/x-bibtex".to_owned()),
                metadata_json: json!({
                    "citation_count": synth_resp.output.citations.len(),
                    "parent_artifact_id": brief_artifact.id,
                }),
            })
            .await?;

        let msg = self
            .store
            .append_message(StageMessageWrite {
                thread_id,
                role: MessageRole::Assistant,
                content: synth_resp.output.to_summary_markdown(),
                model_id: Some(synth_resp.model_id),
                token_usage: Some(total_usage.clone()),
                tool_calls_json: Some(Value::Array(mcp_transparency_blocks)),
            })
            .await?;

        let _ = self
            .store
            .update_thread_status(thread_id, ThreadStatus::AwaitingApproval)
            .await?;

        Ok(StageRunResult {
            output: synth_resp.output,
            primary_artifact: brief_artifact,
            auxiliary_artifacts: vec![bibtex_artifact],
            assistant_message: msg,
            assembled_context: synth_ctx,
            total_usage,
        })
    }

    // =========================================================================
    // Stage 2 — Modifications & Trade-offs
    // =========================================================================

    pub async fn run_stage2_modifications(
        &self,
        iteration_id: IterationId,
        thread_id: ThreadId,
        revision_feedback: Option<String>,
        cancel: CancellationToken,
    ) -> Result<StageRunResult<Stage2TradeoffsOutput>, OrchestratorError> {
        let (project, iteration) = self
            .load_mutable_iteration(iteration_id, Stage::Modifications)
            .await?;
        let decisions = self
            .store
            .active_decisions_at_stage(iteration_id, Stage::Modifications)
            .await?;
        let stage0: Stage0IntakeOutput = self
            .load_latest_stage_json(iteration_id, Stage::Intake, &ArtifactKind::IntakeSpec)
            .await?;
        let stage1: Stage1PriorArtOutput = self
            .load_latest_stage_json(iteration_id, Stage::PriorArt, &ArtifactKind::PriorArtBrief)
            .await?;

        let assembled = self.assembler.assemble(&StageContextInput {
            project_name: project.name,
            project_description: project.description,
            iteration_version_tag: iteration.version_tag,
            target_stage: Stage::Modifications,
            ledger_decisions: decisions,
            approved_outputs: ApprovedUpstreamOutputs {
                stage0_intake: Some(stage0),
                stage1_prior_art: Some(stage1),
                stage2_tradeoffs: None,
            },
            stage_input: CurrentStageInput::Stage2Tradeoffs { revision_feedback },
        })?;

        let llm_resp = self
            .invoke_structured::<Stage2TradeoffsOutput>(
                iteration_id,
                thread_id,
                Stage::Modifications,
                Domain::System,
                StageLlmTaskHint::TradeoffDesign,
                &assembled,
                cancel,
            )
            .await?;

        let artifact = self
            .store_json_artifact(
                iteration_id,
                Stage::Modifications,
                Domain::System,
                ArtifactKind::TradeoffMatrix,
                "stage2_tradeoffs.json",
                "stage2/stage2_tradeoffs.json",
                &llm_resp.output,
                json!({
                    "prompt_version": assembled.prompt_version,
                    "prompt_digest": assembled.prompt_digest,
                    "concept_count": llm_resp.output.concepts.len(),
                    "recommended_concept_id": llm_resp.output.recommended_concept_id,
                    "model_id": llm_resp.model_id,
                }),
            )
            .await?;

        let msg = self
            .store
            .append_message(StageMessageWrite {
                thread_id,
                role: MessageRole::Assistant,
                content: llm_resp.output.to_summary_markdown(),
                model_id: Some(llm_resp.model_id),
                token_usage: Some(llm_resp.usage.clone()),
                tool_calls_json: Some(json!([assembled.to_transparency_block()])),
            })
            .await?;

        let _ = self
            .store
            .update_thread_status(thread_id, ThreadStatus::AwaitingApproval)
            .await?;

        Ok(StageRunResult {
            output: llm_resp.output,
            primary_artifact: artifact,
            auxiliary_artifacts: Vec::new(),
            assistant_message: msg,
            assembled_context: assembled,
            total_usage: llm_resp.usage,
        })
    }

    // =========================================================================
    // Stage 3 — Feasibility, Subsystem Budgets, Initial ICD & Criticality Matrix
    // =========================================================================

    pub async fn run_stage3_feasibility(
        &self,
        iteration_id: IterationId,
        thread_id: ThreadId,
        revision_feedback: Option<String>,
        cancel: CancellationToken,
    ) -> Result<StageRunResult<Stage3FeasibilityOutput>, OrchestratorError> {
        let (project, iteration) = self
            .load_mutable_iteration(iteration_id, Stage::Feasibility)
            .await?;
        let decisions = self
            .store
            .active_decisions_at_stage(iteration_id, Stage::Feasibility)
            .await?;
        let stage0: Stage0IntakeOutput = self
            .load_latest_stage_json(iteration_id, Stage::Intake, &ArtifactKind::IntakeSpec)
            .await?;
        let stage1: Stage1PriorArtOutput = self
            .load_latest_stage_json(iteration_id, Stage::PriorArt, &ArtifactKind::PriorArtBrief)
            .await?;
        let stage2: Stage2TradeoffsOutput = self
            .load_latest_stage_json(
                iteration_id,
                Stage::Modifications,
                &ArtifactKind::TradeoffMatrix,
            )
            .await?;

        let assembled = self.assembler.assemble(&StageContextInput {
            project_name: project.name,
            project_description: project.description,
            iteration_version_tag: iteration.version_tag,
            target_stage: Stage::Feasibility,
            ledger_decisions: decisions,
            approved_outputs: ApprovedUpstreamOutputs {
                stage0_intake: Some(stage0),
                stage1_prior_art: Some(stage1),
                stage2_tradeoffs: Some(stage2),
            },
            stage_input: CurrentStageInput::Stage3Feasibility { revision_feedback },
        })?;

        let llm_resp = self
            .invoke_structured::<Stage3FeasibilityOutput>(
                iteration_id,
                thread_id,
                Stage::Feasibility,
                Domain::System,
                StageLlmTaskHint::FeasibilityAnalysis,
                &assembled,
                cancel,
            )
            .await?;

        // Validate that Mechanical, PCB, and Software subsystems are all represented.
        for required_domain in Domain::SPECIALIST_DOMAINS {
            if !llm_resp
                .output
                .subsystems
                .iter()
                .any(|s| s.domain == required_domain)
            {
                return Err(OrchestratorError::ParseOutput {
                    stage: Stage::Feasibility,
                    message: format!(
                        "Stage 3 subsystem decomposition missing required domain `{required_domain}`"
                    ),
                });
            }
        }

        let report_artifact = self
            .store_json_artifact(
                iteration_id,
                Stage::Feasibility,
                Domain::System,
                ArtifactKind::FeasibilityReport,
                "stage3_feasibility.json",
                "stage3/stage3_feasibility.json",
                &llm_resp.output,
                json!({
                    "prompt_version": assembled.prompt_version,
                    "prompt_digest": assembled.prompt_digest,
                    "verdict": llm_resp.output.feasibility_verdict,
                    "criticality_task_count": llm_resp.output.criticality_matrix.len(),
                    "model_id": llm_resp.model_id,
                }),
            )
            .await?;

        // Persist the Initial ICD JSON as a dedicated `ArtifactKind::IcdJson` for Stage 4/5.
        let icd_artifact = self
            .store_json_artifact(
                iteration_id,
                Stage::Feasibility,
                Domain::System,
                ArtifactKind::IcdJson,
                "initial_icd.json",
                "stage3/initial_icd.json",
                &llm_resp.output.initial_icd,
                json!({
                    "icd_version": llm_resp.output.initial_icd.icd_version,
                    "parent_artifact_id": report_artifact.id,
                }),
            )
            .await?;

        let msg = self
            .store
            .append_message(StageMessageWrite {
                thread_id,
                role: MessageRole::Assistant,
                content: llm_resp.output.to_summary_markdown(),
                model_id: Some(llm_resp.model_id),
                token_usage: Some(llm_resp.usage.clone()),
                tool_calls_json: Some(json!([assembled.to_transparency_block()])),
            })
            .await?;

        let _ = self
            .store
            .update_thread_status(thread_id, ThreadStatus::AwaitingApproval)
            .await?;

        Ok(StageRunResult {
            output: llm_resp.output,
            primary_artifact: report_artifact,
            auxiliary_artifacts: vec![icd_artifact],
            assistant_message: msg,
            assembled_context: assembled,
            total_usage: llm_resp.usage,
        })
    }

    // =========================================================================
    // Human Gate Approval & Upstream Branching Hook
    // =========================================================================

    /// Submits a structured Human Gate decision for Stages 0–3.
    ///
    /// - If `approval.stage()` is the active stage of a mutable iteration (`AllowInPlace`),
    ///   commits the structured [`Decision`] into the Decision Ledger and advances the iteration
    ///   to the next sequential stage.
    /// - If `approval.stage()` is an upstream stage (or the iteration is frozen/verified)
    ///   (`RequiresBranch`), freezes the parent iteration, calls `branch_iteration`, copies the
    ///   stage's structured artifact into the branch (zero CAS duplication), records the revised
    ///   decision with `supersedes_decision_id`, and advances the new branch so downstream stages
    ///   regenerate cleanly from the updated Decision Ledger.
    pub async fn submit_stage_gate(
        &self,
        iteration_id: IterationId,
        approval: StageGateApproval,
        branch_version_tag: Option<String>,
    ) -> Result<StageGateOutcome, OrchestratorError> {
        let iter = self.store.get_iteration(iteration_id).await?;
        let target_stage = approval.stage();
        let edit_outcome = StageFsm::evaluate_edit(&iter, target_stage)?;

        match edit_outcome {
            TransitionOutcome::AllowInPlace(stage) => {
                let existing_stage_decisions: Vec<Decision> = self
                    .store
                    .active_decisions_at_stage(iteration_id, stage)
                    .await?
                    .into_iter()
                    .filter(|d| d.stage == stage && d.domain == Domain::System)
                    .collect();
                let supersedes_id = existing_stage_decisions.last().map(|d| d.id);

                let decision = self
                    .store
                    .commit_decision(StageDecisionWrite {
                        iteration_id,
                        stage,
                        domain: Domain::System,
                        title: approval.decision_title(),
                        rationale: approval.rationale(),
                        constraint_json: approval.to_constraint_json(),
                        supersedes_decision_id: supersedes_id,
                    })
                    .await?;

                self.mark_stage_threads_approved(iteration_id, stage).await?;

                let (updated_iter, transition) = self
                    .store
                    .advance_iteration_stage(iteration_id, &[])
                    .await?;

                let (next_stage, next_thread_id) = match transition {
                    TransitionOutcome::AdvanceTo(next) => {
                        let tid = self
                            .ensure_stage_thread(iteration_id, next, &updated_iter.version_tag)
                            .await?;
                        (Some(next), Some(tid))
                    }
                    _ => (None, None),
                };

                Ok(StageGateOutcome::ApprovedAndAdvanced {
                    iteration: updated_iter,
                    decision,
                    next_stage,
                    next_thread_id,
                })
            }
            TransitionOutcome::RequiresBranch { branch_stage } => {
                // Identify the active upstream decision in parent to supersede.
                let parent_active = self
                    .store
                    .active_decisions_at_stage(iteration_id, branch_stage)
                    .await?;
                let prev_decision_id = filter_active_decisions(&parent_active)
                    .into_iter()
                    .rev()
                    .find(|d| d.stage == branch_stage && d.domain == Domain::System)
                    .map(|d| d.id);

                let parent_stage_artifacts = self
                    .store
                    .list_artifacts_for_iteration(iteration_id, Some(branch_stage))
                    .await?;

                let version_tag = match branch_version_tag
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(tag) => tag.to_owned(),
                    None => self.compute_next_branch_tag(&iter).await?,
                };

                // Freeze parent & spawn child iteration at `branch_stage` reusing prefix `< branch_stage`.
                let branched = self
                    .store
                    .branch_iteration(iteration_id, branch_stage, version_tag)
                    .await?;

                // Carry forward `branch_stage`'s existing structured artifacts (same CAS bytes -> zero disk dup)
                // so downstream regeneration in the branch can read the approved structured payload
                // alongside the newly superseded Decision Ledger entry.
                for art in parent_stage_artifacts {
                    let bytes = self.store.read_cas_bytes(&art.blake3_hash).await?;
                    let _ = self
                        .store
                        .store_artifact_bytes(StageArtifactWrite {
                            iteration_id: branched.id,
                            stage: art.stage,
                            domain: art.domain,
                            kind: art.kind,
                            logical_name: art.logical_name,
                            file_path: art.file_path,
                            bytes,
                            mime_type: Some("application/json".to_owned()),
                            metadata_json: art.metadata_json,
                        })
                        .await?;
                }

                // Commit the revised human gate decision superseding the parent decision.
                let decision = self
                    .store
                    .commit_decision(StageDecisionWrite {
                        iteration_id: branched.id,
                        stage: branch_stage,
                        domain: Domain::System,
                        title: approval.decision_title(),
                        rationale: approval.rationale(),
                        constraint_json: approval.to_constraint_json(),
                        supersedes_decision_id: prev_decision_id,
                    })
                    .await?;

                let (updated_branch, transition) = self
                    .store
                    .advance_iteration_stage(branched.id, &[])
                    .await?;

                let (next_stage, next_thread_id) = match transition {
                    TransitionOutcome::AdvanceTo(next) => {
                        let tid = self
                            .ensure_stage_thread(branched.id, next, &updated_branch.version_tag)
                            .await?;
                        (Some(next), Some(tid))
                    }
                    _ => (None, None),
                };

                Ok(StageGateOutcome::BranchedAndAdvanced {
                    parent_iteration_id: iteration_id,
                    new_iteration: updated_branch,
                    branch_stage,
                    decision,
                    superseded_decision_id: prev_decision_id,
                    next_stage,
                    next_thread_id,
                })
            }
            other => Err(OrchestratorError::Store(format!(
                "unexpected edit evaluation outcome: {other:?}"
            ))),
        }
    }

    // =========================================================================
    // Internal Helpers
    // =========================================================================

    async fn load_mutable_iteration(
        &self,
        iteration_id: IterationId,
        expected_stage: Stage,
    ) -> Result<(Project, Iteration), OrchestratorError> {
        let iteration = self.store.get_iteration(iteration_id).await?;
        if !iteration.status.is_mutable() || iteration.current_stage != expected_stage {
            return Err(OrchestratorError::InvalidStageState {
                stage: expected_stage,
                current_stage: iteration.current_stage,
                status: iteration.status,
            });
        }
        let project = self.store.get_project(iteration.project_id).await?;
        Ok((project, iteration))
    }

    async fn load_latest_stage_json<T: DeserializeOwned>(
        &self,
        iteration_id: IterationId,
        stage: Stage,
        kind: &ArtifactKind,
    ) -> Result<T, OrchestratorError> {
        let artifacts = self
            .store
            .list_artifacts_for_iteration(iteration_id, Some(stage))
            .await?;
        let artifact = artifacts
            .iter()
            .rev()
            .find(|a| &a.kind == kind)
            .ok_or_else(|| OrchestratorError::MissingStageArtifact {
                stage,
                kind: kind.clone(),
            })?;
        let bytes = self.store.read_cas_bytes(&artifact.blake3_hash).await?;
        serde_json::from_slice(&bytes).map_err(|err| OrchestratorError::ParseOutput {
            stage,
            message: format!("failed deserializing `{}`: {err}", artifact.logical_name),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn store_json_artifact<T: Serialize>(
        &self,
        iteration_id: IterationId,
        stage: Stage,
        domain: Domain,
        kind: ArtifactKind,
        logical_name: &str,
        file_path: &str,
        payload: &T,
        metadata_json: Value,
    ) -> Result<Artifact, OrchestratorError> {
        let bytes = serde_json::to_vec_pretty(payload).map_err(|err| {
            OrchestratorError::ParseOutput {
                stage,
                message: err.to_string(),
            }
        })?;
        self.store
            .store_artifact_bytes(StageArtifactWrite {
                iteration_id,
                stage,
                domain,
                kind,
                logical_name: logical_name.to_owned(),
                file_path: file_path.to_owned(),
                bytes,
                mime_type: Some("application/json".to_owned()),
                metadata_json,
            })
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn invoke_structured<T: DeserializeOwned>(
        &self,
        iteration_id: IterationId,
        thread_id: ThreadId,
        stage: Stage,
        domain: Domain,
        task_hint: StageLlmTaskHint,
        assembled: &AssembledStageContext,
        cancel: CancellationToken,
    ) -> Result<TypedLlmOutcome<T>, OrchestratorError> {
        let resp = self
            .llm
            .complete_structured_json(
                StageLlmRequest {
                    iteration_id,
                    thread_id,
                    stage,
                    domain,
                    task_hint,
                    system_prompt: assembled.system_prompt.clone(),
                    user_prompt: assembled.user_prompt.clone(),
                    schema_name: assembled.output_schema_name.clone(),
                    output_schema: assembled.output_schema.clone(),
                },
                cancel,
            )
            .await?;

        self.assembler
            .registry()
            .validate_value(assembled.prompt_key, &resp.value)?;

        let output: T = serde_json::from_value(resp.value).map_err(|err| {
            OrchestratorError::ParseOutput {
                stage,
                message: err.to_string(),
            }
        })?;

        Ok(TypedLlmOutcome {
            output,
            model_id: resp.model_id,
            usage: resp.usage,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_search_call(
        &self,
        iteration_id: IterationId,
        thread_id: ThreadId,
        tool_name: &str,
        arguments: Value,
        citations: &mut Vec<NormalizedCitation>,
        warnings: &mut Vec<String>,
        transparency_blocks: &mut Vec<Value>,
        cancel: CancellationToken,
    ) -> Result<(), OrchestratorError> {
        let server = self.config.search_mcp_server.clone();
        let outcome = self
            .mcp
            .call_tool(
                StageMcpCall {
                    server_name: server.clone(),
                    tool_name: tool_name.to_owned(),
                    arguments: arguments.clone(),
                    iteration_id,
                    stage: Stage::PriorArt,
                    thread_id,
                    timeout_ms: Some(self.config.search_tool_timeout_ms),
                },
                cancel,
            )
            .await?;

        transparency_blocks.push(json!({
            "kind": "mcp_jsonrpc",
            "title": format!("MCP {server}/{tool_name} ({} ms)", outcome.duration_ms),
            "body": format!(
                "REQUEST:\n{}\n\nRESPONSE:\n{}",
                outcome.raw_request_json,
                outcome.raw_response_json
            )
        }));

        if outcome.is_error {
            warnings.push(format!(
                "{server}/{tool_name} returned error: {}",
                outcome.text_content
            ));
            return Ok(());
        }

        let payload = match outcome.structured_content {
            Some(val) => val,
            None => serde_json::from_str::<Value>(&outcome.text_content).unwrap_or(Value::Null),
        };

        if let Some(arr) = payload.get("citations").and_then(Value::as_array) {
            for item in arr {
                if let Ok(cit) = serde_json::from_value::<NormalizedCitation>(item.clone()) {
                    citations.push(cit);
                }
            }
        }
        if let Some(warn_arr) = payload.get("warnings").and_then(Value::as_array) {
            for w in warn_arr.iter().filter_map(Value::as_str) {
                warnings.push(w.to_owned());
            }
        }

        Ok(())
    }

    async fn mark_stage_threads_approved(
        &self,
        iteration_id: IterationId,
        stage: Stage,
    ) -> Result<(), OrchestratorError> {
        let threads = self
            .store
            .list_threads_for_iteration(iteration_id, Some(stage))
            .await?;
        for thread in threads {
            if thread.status != ThreadStatus::Approved {
                let _ = self
                    .store
                    .update_thread_status(thread.id, ThreadStatus::Approved)
                    .await?;
            }
        }
        Ok(())
    }

    async fn ensure_stage_thread(
        &self,
        iteration_id: IterationId,
        stage: Stage,
        version_tag: &str,
    ) -> Result<ThreadId, OrchestratorError> {
        let existing = self
            .store
            .list_threads_for_iteration(iteration_id, Some(stage))
            .await?;
        if let Some(first) = existing.first() {
            return Ok(first.id);
        }
        let created = self
            .store
            .create_thread(
                iteration_id,
                stage,
                Domain::System,
                format!("{version_tag} — {}", stage.title()),
            )
            .await?;
        Ok(created.id)
    }

    async fn compute_next_branch_tag(&self, parent: &Iteration) -> Result<String, OrchestratorError> {
        let existing: HashSet<String> = self
            .store
            .list_iterations_for_project(parent.project_id)
            .await?
            .into_iter()
            .map(|it| it.version_tag)
            .collect();

        // Parse `v<major>.<minor>` if possible and bump minor until unique.
        if let Some(rest) = parent.version_tag.strip_prefix('v') {
            if let Some((maj_str, min_str)) = rest.split_once('.') {
                if let (Ok(maj), Ok(mut min)) = (maj_str.parse::<u32>(), min_str.parse::<u32>()) {
                    loop {
                        min += 1;
                        let candidate = format!("v{maj}.{min}");
                        if !existing.contains(&candidate) {
                            return Ok(candidate);
                        }
                    }
                }
            }
        }

        let mut idx = 1u32;
        loop {
            let candidate = format!("{}-b{idx}", parent.version_tag);
            if !existing.contains(&candidate) {
                return Ok(candidate);
            }
            idx += 1;
        }
    }
}

struct TypedLlmOutcome<T> {
    output: T,
    model_id: String,
    usage: TokenUsage,
}

fn sum_usage(a: &TokenUsage, b: &TokenUsage) -> TokenUsage {
    let cost_usd = match (a.cost_usd, b.cost_usd) {
        (Some(x), Some(y)) => Some(x + y),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    };
    TokenUsage {
        prompt_tokens: a.prompt_tokens.saturating_add(b.prompt_tokens),
        completion_tokens: a.completion_tokens.saturating_add(b.completion_tokens),
        total_tokens: a.total_tokens.saturating_add(b.total_tokens),
        cost_usd,
    }
}

/// Deduplicates citations by identifier, URL, or normalized title while ensuring unique BibTeX keys.
pub fn deduplicate_citations(citations: Vec<NormalizedCitation>) -> Vec<NormalizedCitation> {
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut seen_titles: HashSet<String> = HashSet::new();
    let mut key_counts: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(citations.len());

    for mut cit in citations {
        if let Some(id) = cit
            .identifier
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !seen_ids.insert(id.to_ascii_lowercase()) {
                continue;
            }
        }
        let norm_url = cit.url.trim().to_ascii_lowercase();
        if !norm_url.is_empty() && !seen_urls.insert(norm_url) {
            continue;
        }
        let norm_title: String = cit
            .title
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect();
        if !norm_title.is_empty() && !seen_titles.insert(norm_title) {
            continue;
        }

        // Disambiguate colliding BibTeX cite keys cleanly (`key`, `key_2`, `key_3`, ...).
        let base_key = cit.cite_key.clone();
        let count = key_counts.entry(base_key.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            let unique_key = format!("{base_key}_{}", *count);
            cit.bibtex = cit.bibtex.replacen(&format!("{{{base_key},"), &format!("{{{unique_key},"), 1);
            cit.cite_key = unique_key;
        }
        out.push(cit);
    }

    out
}

/// Returns the expected [`PromptKey`] for Stages 0–3 primary output synthesis.
#[must_use]
pub const fn stage_primary_prompt_key(stage: Stage) -> Option<PromptKey> {
    match stage {
        Stage::Intake => Some(PromptKey::Stage0Intake),
        Stage::PriorArt => Some(PromptKey::Stage1PriorArt),
        Stage::Modifications => Some(PromptKey::Stage2Modifications),
        Stage::Feasibility => Some(PromptKey::Stage3Feasibility),
        Stage::DomainEngineering | Stage::IntegrationAudit | Stage::MasterPacket => None,
    }
}
