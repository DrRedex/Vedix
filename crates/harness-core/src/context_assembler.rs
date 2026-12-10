//! Strict downstream Context Assembler for Stages 0–3.
//!
//! Enforces the harness isolation invariant: downstream stage prompts are assembled **strictly**
//! from the versioned [`PromptRegistry`], active (non-superseded) [`Decision`] Ledger entries,
//! and approved structured stage outputs (`stage < target_stage`). Raw historical chat threads
//! from upstream stages are excluded by type signature and can never be concatenated across stages.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::ids::DecisionId;
use crate::models::{filter_active_decisions_at_stage, Decision, Stage};
use crate::prompt_registry::{PromptKey, PromptRegistry, PromptRegistryError};
use crate::stage_schemas::{
    Stage0IntakeOutput, Stage1PriorArtOutput, Stage2TradeoffsOutput,
};

/// Tuning parameters for [`ContextAssembler`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextAssemblerConfig {
    /// Soft byte budget for serialized upstream JSON payloads before verbose fields are compacted.
    pub max_upstream_artifact_bytes: usize,
    /// Whether to include raw BibTeX strings inside Stage 2/3 downstream prompts.
    /// Defaults to `false` (cite keys, titles, identifiers, and comparison tables are always kept).
    pub include_full_bibtex_downstream: bool,
}

impl Default for ContextAssemblerConfig {
    fn default() -> Self {
        Self {
            max_upstream_artifact_bytes: 48 * 1024,
            include_full_bibtex_downstream: false,
        }
    }
}

/// Errors raised when assembling stage context from incomplete or mismatched inputs.
#[derive(Debug, thiserror::Error)]
pub enum ContextAssemblyError {
    #[error("prompt registry error: {0}")]
    PromptRegistry(#[from] PromptRegistryError),
    #[error("stage {stage:?} requires approved upstream output from stage {required_upstream:?}")]
    MissingApprovedUpstreamOutput {
        stage: Stage,
        required_upstream: Stage,
    },
    #[error("stage input variant does not match target stage {target_stage:?}")]
    StageInputMismatch { target_stage: Stage },
    #[error("stage {0:?} is outside the WP5 Stages 0–3 context assembler scope")]
    UnsupportedStage(Stage),
    #[error("failed serializing context payload: {0}")]
    Serialization(#[from] serde_json::Error),
}

/// Approved structured outputs from upstream stages (`stage < target_stage`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApprovedUpstreamOutputs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage0_intake: Option<Stage0IntakeOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage1_prior_art: Option<Stage1PriorArtOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage2_tradeoffs: Option<Stage2TradeoffsOutput>,
}

/// Current-stage direct input (never raw historical chat messages from previous stages).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CurrentStageInput {
    /// Stage 0: initial raw product idea prompt plus optional current-stage revision guidance.
    Stage0Idea {
        raw_idea_prompt: String,
        revision_feedback: Option<String>,
    },
    /// Stage 1 step A: plan targeted web, academic, and patent queries from Stage 0 + Ledger.
    Stage1PlanQueries {
        additional_focus: Option<String>,
    },
    /// Stage 1 step B: synthesize prior-art brief and comparison table from live MCP search dossier.
    Stage1Synthesize {
        search_dossier_json: Value,
        revision_feedback: Option<String>,
    },
    /// Stage 2: propose 2–3 architectural concepts and weighted trade-off matrix.
    Stage2Tradeoffs {
        revision_feedback: Option<String>,
    },
    /// Stage 3: perform feasibility rollup, subsystem decomposition, ICD JSON, and Criticality Matrix.
    Stage3Feasibility {
        revision_feedback: Option<String>,
    },
}

/// Complete, type-safe input envelope for [`ContextAssembler::assemble`].
///
/// Deliberately omits any `Vec<Message>` field so upstream raw chat threads can never leak
/// into downstream prompts.
#[derive(Debug, Clone)]
pub struct StageContextInput {
    pub project_name: String,
    pub project_description: String,
    pub iteration_version_tag: String,
    pub target_stage: Stage,
    /// Decisions from the Decision Ledger. Defensively filtered via
    /// [`filter_active_decisions_at_stage`] to exclude superseded and future-stage records.
    pub ledger_decisions: Vec<Decision>,
    /// Approved structured outputs from upstream stages (`stage < target_stage`).
    pub approved_outputs: ApprovedUpstreamOutputs,
    /// Direct structured input for `target_stage`.
    pub stage_input: CurrentStageInput,
}

/// Deterministic, auditable prompt bundle produced by [`ContextAssembler`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssembledStageContext {
    pub prompt_key: PromptKey,
    pub prompt_version: String,
    pub prompt_digest: String,
    pub target_stage: Stage,
    pub system_prompt: String,
    pub user_prompt: String,
    pub output_schema_name: String,
    pub output_schema: Value,
    /// Exact active Decision IDs injected into `<DECISION_LEDGER>`.
    pub injected_decision_ids: Vec<DecisionId>,
    /// Upstream stages whose approved structured outputs were injected into `<APPROVED_STAGE_OUTPUTS>`.
    pub injected_upstream_stages: Vec<Stage>,
}

impl AssembledStageContext {
    /// Produces a transparency block object compatible with `harness-gui`'s inline
    /// collapsible Transparency Blocks (`Message::tool_calls_json`).
    #[must_use]
    pub fn to_transparency_block(&self) -> Value {
        json!({
            "kind": "raw_prompt",
            "title": format!(
                "Assembled Prompt: {} ({}, {} ledger decisions)",
                self.prompt_key.as_str(),
                self.prompt_version,
                self.injected_decision_ids.len()
            ),
            "body": format!(
                "=== PROMPT METADATA ===\nkey: {}\nversion: {}\ndigest: {}\nschema: {}\ninjected_decisions: {:?}\ninjected_upstream_stages: {:?}\n\n=== SYSTEM PROMPT ===\n{}\n\n=== USER PROMPT ===\n{}",
                self.prompt_key.as_str(),
                self.prompt_version,
                self.prompt_digest,
                self.output_schema_name,
                self.injected_decision_ids,
                self.injected_upstream_stages,
                self.system_prompt,
                self.user_prompt
            )
        })
    }
}

/// Assembles stage prompts strictly from the versioned [`PromptRegistry`], active
/// Decision Ledger records, and approved structured upstream stage outputs.
#[derive(Debug, Clone)]
pub struct ContextAssembler {
    registry: PromptRegistry,
    config: ContextAssemblerConfig,
}

impl ContextAssembler {
    /// Creates a [`ContextAssembler`] with default configuration.
    #[must_use]
    pub fn new(registry: PromptRegistry) -> Self {
        Self {
            registry,
            config: ContextAssemblerConfig::default(),
        }
    }

    /// Creates a [`ContextAssembler`] with custom configuration.
    #[must_use]
    pub fn with_config(registry: PromptRegistry, config: ContextAssemblerConfig) -> Self {
        Self { registry, config }
    }

    /// Access to the underlying versioned [`PromptRegistry`].
    #[must_use]
    pub fn registry(&self) -> &PromptRegistry {
        &self.registry
    }

    /// Access to the assembler configuration.
    #[must_use]
    pub fn config(&self) -> &ContextAssemblerConfig {
        &self.config
    }

    /// Assembles a strictly isolated prompt bundle for Stages 0–3.
    pub fn assemble(
        &self,
        input: &StageContextInput,
    ) -> Result<AssembledStageContext, ContextAssemblyError> {
        let prompt_key = match (input.target_stage, &input.stage_input) {
            (Stage::Intake, CurrentStageInput::Stage0Idea { .. }) => PromptKey::Stage0Intake,
            (Stage::PriorArt, CurrentStageInput::Stage1PlanQueries { .. }) => {
                PromptKey::Stage1SearchPlan
            }
            (Stage::PriorArt, CurrentStageInput::Stage1Synthesize { .. }) => {
                PromptKey::Stage1PriorArt
            }
            (Stage::Modifications, CurrentStageInput::Stage2Tradeoffs { .. }) => {
                PromptKey::Stage2Modifications
            }
            (Stage::Feasibility, CurrentStageInput::Stage3Feasibility { .. }) => {
                PromptKey::Stage3Feasibility
            }
            (
                Stage::DomainEngineering | Stage::IntegrationAudit | Stage::MasterPacket,
                _,
            ) => return Err(ContextAssemblyError::UnsupportedStage(input.target_stage)),
            _ => {
                return Err(ContextAssemblyError::StageInputMismatch {
                    target_stage: input.target_stage,
                })
            }
        };

        let template = self.registry.get(prompt_key)?;

        // Defensively filter Ledger to active (non-superseded) decisions up to `target_stage`.
        let active_decisions =
            filter_active_decisions_at_stage(&input.ledger_decisions, input.target_stage);
        let injected_decision_ids: Vec<DecisionId> = active_decisions.iter().map(|d| d.id).collect();

        let ledger_entries: Vec<Value> = active_decisions
            .iter()
            .map(|d| {
                json!({
                    "decision_id": d.id,
                    "stage": d.stage.as_str(),
                    "domain": d.domain.as_str(),
                    "title": d.title,
                    "rationale": d.rationale,
                    "constraint_json": d.constraint_json,
                })
            })
            .collect();

        let mut upstream_map = serde_json::Map::new();
        let mut injected_upstream_stages = Vec::new();

        // Enforce required approved upstream outputs for Stages 1–3.
        if input.target_stage >= Stage::PriorArt {
            let stage0 = input.approved_outputs.stage0_intake.as_ref().ok_or(
                ContextAssemblyError::MissingApprovedUpstreamOutput {
                    stage: input.target_stage,
                    required_upstream: Stage::Intake,
                },
            )?;
            upstream_map.insert("stage0_intake".to_owned(), serde_json::to_value(stage0)?);
            injected_upstream_stages.push(Stage::Intake);
        }

        if input.target_stage >= Stage::Modifications {
            let stage1 = input.approved_outputs.stage1_prior_art.as_ref().ok_or(
                ContextAssemblyError::MissingApprovedUpstreamOutput {
                    stage: input.target_stage,
                    required_upstream: Stage::PriorArt,
                },
            )?;
            let projected_stage1 = if self.config.include_full_bibtex_downstream {
                serde_json::to_value(stage1)?
            } else {
                compact_stage1_for_downstream(stage1)
            };
            upstream_map.insert("stage1_prior_art".to_owned(), projected_stage1);
            injected_upstream_stages.push(Stage::PriorArt);
        }

        if input.target_stage >= Stage::Feasibility {
            let stage2 = input.approved_outputs.stage2_tradeoffs.as_ref().ok_or(
                ContextAssemblyError::MissingApprovedUpstreamOutput {
                    stage: input.target_stage,
                    required_upstream: Stage::Modifications,
                },
            )?;
            upstream_map.insert("stage2_tradeoffs".to_owned(), serde_json::to_value(stage2)?);
            injected_upstream_stages.push(Stage::Modifications);
        }

        let mut upstream_json = serde_json::to_string_pretty(&Value::Object(upstream_map))?;
        if upstream_json.len() > self.config.max_upstream_artifact_bytes {
            // Compact without whitespace if pretty JSON exceeds budget.
            let val: Value = serde_json::from_str(&upstream_json)?;
            upstream_json = serde_json::to_string(&val)?;
        }

        let ledger_json = serde_json::to_string_pretty(&ledger_entries)?;

        let mut user_prompt = String::with_capacity(2048);
        user_prompt.push_str("<PROJECT_CONTEXT>\n");
        user_prompt.push_str(&format!(
            "Project: {}\nDescription: {}\nIteration: {}\nTarget Stage: {}\n",
            input.project_name,
            input.project_description,
            input.iteration_version_tag,
            input.target_stage.title()
        ));
        user_prompt.push_str("</PROJECT_CONTEXT>\n\n");

        user_prompt.push_str("<DECISION_LEDGER>\n");
        user_prompt.push_str(&ledger_json);
        user_prompt.push_str("\n</DECISION_LEDGER>\n\n");

        if !injected_upstream_stages.is_empty() {
            user_prompt.push_str("<APPROVED_STAGE_OUTPUTS>\n");
            user_prompt.push_str(&upstream_json);
            user_prompt.push_str("\n</APPROVED_STAGE_OUTPUTS>\n\n");
        }

        match &input.stage_input {
            CurrentStageInput::Stage0Idea {
                raw_idea_prompt,
                revision_feedback,
            } => {
                user_prompt.push_str("<RAW_IDEA_INTAKE>\n");
                user_prompt.push_str(raw_idea_prompt.trim());
                user_prompt.push_str("\n</RAW_IDEA_INTAKE>\n");
                append_revision_block(&mut user_prompt, revision_feedback.as_deref());
            }
            CurrentStageInput::Stage1PlanQueries { additional_focus } => {
                user_prompt.push_str("<SEARCH_PLANNING_TASK>\nGenerate targeted web, academic (arXiv/Semantic Scholar), and patent queries grounded in the approved Stage 0 Intake and Decision Ledger.\n");
                if let Some(focus) = additional_focus.as_deref().map(str::trim) {
                    if !focus.is_empty() {
                        user_prompt.push_str(&format!("Additional Engineer Focus: {focus}\n"));
                    }
                }
                user_prompt.push_str("</SEARCH_PLANNING_TASK>\n");
            }
            CurrentStageInput::Stage1Synthesize {
                search_dossier_json,
                revision_feedback,
            } => {
                let dossier_str = serde_json::to_string_pretty(search_dossier_json)?;
                user_prompt.push_str("<MCP_SEARCH_DOSSIER>\n");
                user_prompt.push_str(&dossier_str);
                user_prompt.push_str("\n</MCP_SEARCH_DOSSIER>\n");
                append_revision_block(&mut user_prompt, revision_feedback.as_deref());
            }
            CurrentStageInput::Stage2Tradeoffs { revision_feedback } => {
                user_prompt.push_str("<STAGE2_TASK>\nPropose 2 to 3 distinct architectural design concepts with pros/cons and a weighted trade-off matrix honoring all active Decision Ledger commitments and Stage 1 prior-art selections.\n</STAGE2_TASK>\n");
                append_revision_block(&mut user_prompt, revision_feedback.as_deref());
            }
            CurrentStageInput::Stage3Feasibility { revision_feedback } => {
                user_prompt.push_str("<STAGE3_TASK>\nPerform a quantitative feasibility analysis of the selected Stage 2 concept, decompose into Mechanical, PCB, and Software subsystems with mass/power/cost budgets, produce the initial ICD JSON, and assign Tier1Fast vs Tier2Solver verification tiers in the Criticality Matrix based on failure criticality.\n</STAGE3_TASK>\n");
                append_revision_block(&mut user_prompt, revision_feedback.as_deref());
            }
        }

        Ok(AssembledStageContext {
            prompt_key,
            prompt_version: template.version.clone(),
            prompt_digest: template.prompt_digest.clone(),
            target_stage: input.target_stage,
            system_prompt: template.system_prompt.clone(),
            user_prompt,
            output_schema_name: template.schema_name.clone(),
            output_schema: template.output_schema.clone(),
            injected_decision_ids,
            injected_upstream_stages,
        })
    }
}

fn append_revision_block(buf: &mut String, feedback: Option<&str>) {
    if let Some(text) = feedback.map(str::trim).filter(|s| !s.is_empty()) {
        buf.push_str("\n<REVISION_FEEDBACK>\n");
        buf.push_str(text);
        buf.push_str("\n</REVISION_FEEDBACK>\n");
    }
}

fn compact_stage1_for_downstream(stage1: &Stage1PriorArtOutput) -> Value {
    let compact_citations: Vec<Value> = stage1
        .citations
        .iter()
        .map(|c| {
            json!({
                "cite_key": c.cite_key,
                "source_kind": c.source_kind,
                "title": c.title,
                "authors": c.authors,
                "year": c.year,
                "identifier": c.identifier,
                "url": c.url,
                "relevance_score": c.relevance_score,
            })
        })
        .collect();

    json!({
        "schema_version": stage1.schema_version,
        "executive_summary": stage1.executive_summary,
        "state_of_the_art_brief_md": stage1.state_of_the_art_brief_md,
        "citations": compact_citations,
        "comparison_table": stage1.comparison_table,
        "key_gaps_and_opportunities": stage1.key_gaps_and_opportunities,
        "ip_and_freedom_to_operate_notes": stage1.ip_and_freedom_to_operate_notes,
    })
}
