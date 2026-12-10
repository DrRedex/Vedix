//! Strongly typed structured output models for Stages 0–3, normalized search citations,
//! and human gate approval payloads (including Stage 3 Criticality Matrix overrides).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::models::{CriticalityTier, Domain, Stage};

// =============================================================================
// Shared Citation & BibTeX Model (used by mcp-servers/search & Stage 1)
// =============================================================================

/// Provenance channel for a retrieved prior-art citation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CitationSourceKind {
    Web,
    Arxiv,
    SemanticScholar,
    Patent,
    Standard,
    OpenSource,
}

impl CitationSourceKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Arxiv => "arxiv",
            Self::SemanticScholar => "semantic_scholar",
            Self::Patent => "patent",
            Self::Standard => "standard",
            Self::OpenSource => "open_source",
        }
    }
}

/// Normalized citation record returned by `mcp-servers/search` and preserved in Stage 1 outputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedCitation {
    pub cite_key: String,
    pub source_kind: CitationSourceKind,
    pub title: String,
    pub authors: Vec<String>,
    #[serde(default)]
    pub year: Option<u16>,
    #[serde(default)]
    pub venue_or_publisher: Option<String>,
    pub url: String,
    #[serde(default)]
    pub identifier: Option<String>,
    pub abstract_snippet: String,
    pub bibtex: String,
    pub relevance_score: f64,
}

// =============================================================================
// Stage 0 — Idea Intake
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequirementPriority {
    Must,
    Should,
    Could,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunctionalRequirement {
    pub id: String,
    pub title: String,
    pub description: String,
    pub priority: RequirementPriority,
    pub verification_method: String,
    #[serde(default)]
    pub target_metric: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintCategory {
    Envelope,
    Mass,
    Power,
    Thermal,
    Cost,
    Safety,
    Regulatory,
    Environmental,
    Manufacturability,
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NonFunctionalConstraint {
    pub id: String,
    pub category: ConstraintCategory,
    pub description: String,
    pub hard_limit: bool,
    #[serde(default)]
    pub numeric_limit: Option<f64>,
    #[serde(default)]
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetEnvelope {
    #[serde(default)]
    pub max_length_mm: Option<f64>,
    #[serde(default)]
    pub max_width_mm: Option<f64>,
    #[serde(default)]
    pub max_height_mm: Option<f64>,
    #[serde(default)]
    pub max_mass_g: Option<f64>,
    #[serde(default)]
    pub max_power_w: Option<f64>,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TargetBudget {
    #[serde(default)]
    pub bom_unit_cost_usd: Option<f64>,
    #[serde(default)]
    pub prototype_budget_usd: Option<f64>,
    #[serde(default)]
    pub target_volume_units: Option<u64>,
    pub currency: String,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenQuestion {
    pub id: String,
    pub question: String,
    pub impact: String,
    pub default_assumption: String,
}

/// Structured output of Stage 0 (`Idea Intake`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage0IntakeOutput {
    pub schema_version: String,
    pub project_title: String,
    pub problem_statement: String,
    pub target_users_and_context: String,
    pub functional_requirements: Vec<FunctionalRequirement>,
    pub non_functional_constraints: Vec<NonFunctionalConstraint>,
    pub target_envelope: TargetEnvelope,
    pub target_budget: TargetBudget,
    pub assumptions: Vec<String>,
    pub open_questions: Vec<OpenQuestion>,
    pub recommended_search_seeds: Vec<String>,
}

impl Stage0IntakeOutput {
    /// Formats a human-readable engineering summary for the Active Thread chat stream.
    #[must_use]
    pub fn to_summary_markdown(&self) -> String {
        let mut md = format!(
            "### Stage 0 Intake Specification: {}\n\n**Problem Statement:** {}\n\n**Functional Requirements ({}):**\n",
            self.project_title,
            self.problem_statement,
            self.functional_requirements.len()
        );
        for req in &self.functional_requirements {
            md.push_str(&format!(
                "- **{}** (`{:?}`): {} — {}\n",
                req.id, req.priority, req.title, req.description
            ));
        }
        md.push_str(&format!(
            "\n**Constraints ({}):**\n",
            self.non_functional_constraints.len()
        ));
        for c in &self.non_functional_constraints {
            let hard = if c.hard_limit { "HARD" } else { "SOFT" };
            md.push_str(&format!("- **{}** [{hard}]: {}\n", c.id, c.description));
        }
        md.push_str(&format!(
            "\n**Target Envelope:** max mass {:?} g, max power {:?} W ({})\n**Target Budget:** unit BOM {:?} {}, proto {:?} {} ({})\n",
            self.target_envelope.max_mass_g,
            self.target_envelope.max_power_w,
            self.target_envelope.notes,
            self.target_budget.bom_unit_cost_usd,
            self.target_budget.currency,
            self.target_budget.prototype_budget_usd,
            self.target_budget.currency,
            self.target_budget.notes,
        ));
        md
    }
}

// =============================================================================
// Stage 1 — Prior Art & Literature
// =============================================================================

/// Intermediate search plan generated at the start of Stage 1 to drive `mcp-servers/search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage1SearchPlan {
    pub web_queries: Vec<String>,
    pub academic_queries: Vec<String>,
    pub patent_queries: Vec<String>,
    pub rationale: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorArtKind {
    CommercialProduct,
    AcademicPaper,
    Patent,
    OpenSourceDesign,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorArtDisposition {
    BuildUpon,
    ReferenceOnly,
    Discard,
}

impl PriorArtDisposition {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BuildUpon => "build_upon",
            Self::ReferenceOnly => "reference_only",
            Self::Discard => "discard",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::BuildUpon => "Build Upon",
            Self::ReferenceOnly => "Reference Only",
            Self::Discard => "Discard",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PriorArtComparisonRow {
    pub name: String,
    pub source_kind: PriorArtKind,
    pub cite_key: String,
    pub key_architecture: String,
    pub strengths: Vec<String>,
    pub limitations: Vec<String>,
    #[serde(default)]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default)]
    pub estimated_mass_g: Option<f64>,
    #[serde(default)]
    pub estimated_power_w: Option<f64>,
    pub recommendation: PriorArtDisposition,
    pub recommendation_rationale: String,
}

/// Structured output of Stage 1 (`Prior Art & Literature`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage1PriorArtOutput {
    pub schema_version: String,
    pub executive_summary: String,
    pub state_of_the_art_brief_md: String,
    pub citations: Vec<NormalizedCitation>,
    pub comparison_table: Vec<PriorArtComparisonRow>,
    pub key_gaps_and_opportunities: Vec<String>,
    pub ip_and_freedom_to_operate_notes: String,
}

impl Stage1PriorArtOutput {
    /// Exports all citations as a consolidated BibTeX document.
    #[must_use]
    pub fn bibtex_bundle(&self) -> String {
        self.citations
            .iter()
            .map(|c| c.bibtex.trim())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    #[must_use]
    pub fn to_summary_markdown(&self) -> String {
        let mut md = format!(
            "### Stage 1 Prior Art & Literature Brief\n\n{}\n\n{}\n\n**Comparison Table ({} entries, {} citations):**\n",
            self.executive_summary,
            self.state_of_the_art_brief_md,
            self.comparison_table.len(),
            self.citations.len()
        );
        for row in &self.comparison_table {
            md.push_str(&format!(
                "- **{}** (`@{}`) — *{}*: {} ({})\n",
                row.name,
                row.cite_key,
                row.recommendation.label(),
                row.key_architecture,
                row.recommendation_rationale
            ));
        }
        md
    }
}

// =============================================================================
// Stage 2 — Modifications & Trade-offs
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComplexityLevel {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConceptEnvelopeEstimate {
    #[serde(default)]
    pub mass_g: Option<f64>,
    #[serde(default)]
    pub power_w: Option<f64>,
    #[serde(default)]
    pub unit_bom_usd: Option<f64>,
    pub complexity: ComplexityLevel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesignConcept {
    pub concept_id: String,
    pub name: String,
    pub tagline: String,
    pub architecture_summary: String,
    pub inspired_by_cite_keys: Vec<String>,
    pub key_modifications: Vec<String>,
    pub pros: Vec<String>,
    pub cons: Vec<String>,
    pub key_risks: Vec<String>,
    pub estimated_envelope: ConceptEnvelopeEstimate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TradeoffCriterion {
    pub criterion_id: String,
    pub name: String,
    pub weight: f64,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CriterionScore {
    pub criterion_id: String,
    pub score_1_to_10: f64,
    pub justification: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TradeoffMatrixRow {
    pub concept_id: String,
    pub scores: Vec<CriterionScore>,
    pub weighted_total: f64,
}

/// Structured output of Stage 2 (`Modifications & Trade-offs`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage2TradeoffsOutput {
    pub schema_version: String,
    pub design_goals_summary: String,
    pub concepts: Vec<DesignConcept>,
    pub tradeoff_criteria: Vec<TradeoffCriterion>,
    pub tradeoff_matrix: Vec<TradeoffMatrixRow>,
    pub recommended_concept_id: String,
    pub recommendation_rationale: String,
}

impl Stage2TradeoffsOutput {
    #[must_use]
    pub fn to_summary_markdown(&self) -> String {
        let mut md = format!(
            "### Stage 2 Modifications & Trade-offs\n\n{}\n\n**Proposed Concepts ({}):**\n",
            self.design_goals_summary,
            self.concepts.len()
        );
        for concept in &self.concepts {
            let rec = if concept.concept_id == self.recommended_concept_id {
                " *(Recommended)*"
            } else {
                ""
            };
            md.push_str(&format!(
                "- **{} — {}**{rec}: {}\n",
                concept.concept_id, concept.name, concept.tagline
            ));
        }
        md.push_str(&format!(
            "\n**Recommendation (`{}`):** {}\n",
            self.recommended_concept_id, self.recommendation_rationale
        ));
        md
    }
}

// =============================================================================
// Stage 3 — Feasibility & Criticality Matrix
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeasibilityVerdict {
    Feasible,
    FeasibleWithRisks,
    Infeasible,
}

impl FeasibilityVerdict {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Feasible => "Feasible",
            Self::FeasibleWithRisks => "Feasible with Risks",
            Self::Infeasible => "Infeasible",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetAllocation {
    pub allocated: f64,
    #[serde(default)]
    pub limit: Option<f64>,
    #[serde(default)]
    pub margin_pct: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemBudgets {
    pub mass_budget_g: BudgetAllocation,
    pub power_budget_w: BudgetAllocation,
    pub cost_budget_usd: BudgetAllocation,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubsystemSpec {
    pub subsystem_id: String,
    pub name: String,
    pub domain: Domain,
    pub description: String,
    pub key_components_or_modules: Vec<String>,
    pub mass_g: f64,
    pub power_w: f64,
    pub cost_usd: f64,
    pub design_constraints: Vec<String>,
    pub risks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MechanicalInterfaceSpec {
    pub id: String,
    pub name: String,
    pub from_subsystem: String,
    pub to_subsystem: String,
    pub envelope_mm: [f64; 3],
    pub mounting_spec: String,
    pub tolerance_mm: f64,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElectricalInterfaceSpec {
    pub id: String,
    pub name: String,
    pub from_subsystem: String,
    pub to_subsystem: String,
    pub voltage_v: f64,
    pub max_current_a: f64,
    pub connector_type: String,
    #[serde(default)]
    pub signal_protocol: Option<String>,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SoftwareInterfaceSpec {
    pub id: String,
    pub name: String,
    pub producer_subsystem: String,
    pub consumer_subsystem: String,
    pub transport: String,
    #[serde(default)]
    pub rate_hz: Option<f64>,
    pub schema_summary: String,
    pub notes: String,
}

/// Initial Interface Control Document (ICD) JSON emitted at Stage 3 to lock cross-domain interfaces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitialIcd {
    pub icd_version: String,
    pub mechanical_interfaces: Vec<MechanicalInterfaceSpec>,
    pub electrical_interfaces: Vec<ElectricalInterfaceSpec>,
    pub software_interfaces: Vec<SoftwareInterfaceSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureConsequence {
    Minor,
    Moderate,
    Major,
    Catastrophic,
}

/// Stage 3 Criticality Matrix verification routing tier (`Tier1Fast` vs. `Tier2Solver`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TaskCriticalityTier {
    Tier1Fast,
    Tier2Solver,
}

impl TaskCriticalityTier {
    /// Converts to the core persistence [`CriticalityTier`] enum.
    #[must_use]
    pub const fn to_core_tier(self) -> CriticalityTier {
        match self {
            Self::Tier1Fast => CriticalityTier::Tier1Heuristic,
            Self::Tier2Solver => CriticalityTier::Tier2Solver,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Tier1Fast => "Tier1Fast (Local Heuristics)",
            Self::Tier2Solver => "Tier2Solver (Dedicated Solver)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CriticalityMatrixEntry {
    pub task_id: String,
    pub subsystem_id: String,
    pub domain: Domain,
    pub task_name: String,
    pub failure_mode: String,
    pub failure_consequence: FailureConsequence,
    pub assigned_tier: TaskCriticalityTier,
    pub recommended_checks: Vec<String>,
    pub rationale: String,
}

/// Structured output of Stage 3 (`Feasibility & Criticality`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage3FeasibilityOutput {
    pub schema_version: String,
    pub feasibility_verdict: FeasibilityVerdict,
    pub verdict_rationale: String,
    pub selected_concept_id: String,
    pub system_budgets: SystemBudgets,
    pub subsystems: Vec<SubsystemSpec>,
    pub initial_icd: InitialIcd,
    pub criticality_matrix: Vec<CriticalityMatrixEntry>,
}

impl Stage3FeasibilityOutput {
    /// Applies user criticality overrides and returns the effective criticality matrix.
    #[must_use]
    pub fn effective_criticality_matrix(
        &self,
        overrides: &[CriticalityOverride],
    ) -> Vec<CriticalityMatrixEntry> {
        self.criticality_matrix
            .iter()
            .map(|entry| {
                let mut effective = entry.clone();
                if let Some(ov) = overrides.iter().find(|o| o.task_id == entry.task_id) {
                    effective.assigned_tier = ov.override_tier;
                    if !ov.reason.trim().is_empty() {
                        effective.rationale =
                            format!("{} [User override: {}]", entry.rationale, ov.reason.trim());
                    }
                }
                effective
            })
            .collect()
    }

    #[must_use]
    pub fn to_summary_markdown(&self) -> String {
        let mut md = format!(
            "### Stage 3 Feasibility & Criticality Matrix\n\n**Verdict:** `{}` (Concept `{}`)\n\n{}\n\n**Budgets:** Mass {:.1}g (limit {:?}g) | Power {:.1}W (limit {:?}W) | Cost ${:.2} (limit {:?})\n\n**Subsystems ({}):**\n",
            self.feasibility_verdict.label(),
            self.selected_concept_id,
            self.verdict_rationale,
            self.system_budgets.mass_budget_g.allocated,
            self.system_budgets.mass_budget_g.limit,
            self.system_budgets.power_budget_w.allocated,
            self.system_budgets.power_budget_w.limit,
            self.system_budgets.cost_budget_usd.allocated,
            self.system_budgets.cost_budget_usd.limit,
            self.subsystems.len()
        );
        for sub in &self.subsystems {
            md.push_str(&format!(
                "- **{}** [{}]: {:.1}g, {:.1}W, ${:.2}\n",
                sub.name,
                sub.domain.as_str(),
                sub.mass_g,
                sub.power_w,
                sub.cost_usd
            ));
        }
        md.push_str(&format!(
            "\n**Criticality Matrix ({} tasks):**\n",
            self.criticality_matrix.len()
        ));
        for entry in &self.criticality_matrix {
            md.push_str(&format!(
                "- `{}` [{}] **{}** → `{:?}` ({:?})\n",
                entry.task_id,
                entry.domain.as_str(),
                entry.task_name,
                entry.assigned_tier,
                entry.failure_consequence
            ));
        }
        md
    }
}

// =============================================================================
// Human Gate Decision Payloads (Stages 0–3)
// =============================================================================

/// User override on a single row of the Stage 3 Criticality Matrix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CriticalityOverride {
    pub task_id: String,
    pub original_tier: TaskCriticalityTier,
    pub override_tier: TaskCriticalityTier,
    pub reason: String,
}

/// User disposition selection for a single prior-art entry at Stage 1 gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorArtSelection {
    pub cite_key: String,
    pub name: String,
    pub disposition: PriorArtDisposition,
}

/// Structured Stage 0 Human Gate approval payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage0GateApproval {
    pub confirmed_scope_summary: String,
    pub locked_requirement_ids: Vec<String>,
    pub locked_constraint_ids: Vec<String>,
    pub user_notes: String,
}

/// Structured Stage 1 Human Gate approval payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage1GateApproval {
    pub selections: Vec<PriorArtSelection>,
    pub rationale: String,
}

/// Structured Stage 2 Human Gate approval payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage2GateApproval {
    pub selected_concept_id: String,
    pub selected_concept_name: String,
    pub approved_modifications: Vec<String>,
    pub rationale: String,
}

/// Structured Stage 3 Human Gate approval payload (including Criticality Matrix user overrides).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage3GateApproval {
    pub approved_feasibility_verdict: FeasibilityVerdict,
    pub approved_budgets: SystemBudgets,
    pub criticality_overrides: Vec<CriticalityOverride>,
    pub effective_criticality: Vec<CriticalityMatrixEntry>,
    pub rationale: String,
}

/// Unified typed gate approval submitted from the GUI or CLI for Stages 0–3.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "gate_stage", rename_all = "snake_case")]
pub enum StageGateApproval {
    Stage0(Stage0GateApproval),
    Stage1(Stage1GateApproval),
    Stage2(Stage2GateApproval),
    Stage3(Stage3GateApproval),
}

impl StageGateApproval {
    #[must_use]
    pub const fn stage(&self) -> Stage {
        match self {
            Self::Stage0(_) => Stage::Intake,
            Self::Stage1(_) => Stage::PriorArt,
            Self::Stage2(_) => Stage::Modifications,
            Self::Stage3(_) => Stage::Feasibility,
        }
    }

    #[must_use]
    pub fn decision_title(&self) -> String {
        match self {
            Self::Stage0(a) => format!("Stage 0 Scope Confirmed: {}", a.confirmed_scope_summary),
            Self::Stage1(a) => {
                let build_count = a
                    .selections
                    .iter()
                    .filter(|s| s.disposition == PriorArtDisposition::BuildUpon)
                    .count();
                let discard_count = a
                    .selections
                    .iter()
                    .filter(|s| s.disposition == PriorArtDisposition::Discard)
                    .count();
                format!(
                    "Stage 1 Prior Art Locked ({build_count} build-upon, {discard_count} discarded)"
                )
            }
            Self::Stage2(a) => format!(
                "Stage 2 Architecture Selected: {} ({})",
                a.selected_concept_name, a.selected_concept_id
            ),
            Self::Stage3(a) => format!(
                "Stage 3 Feasibility & Criticality Locked ({} override(s))",
                a.criticality_overrides.len()
            ),
        }
    }

    #[must_use]
    pub fn rationale(&self) -> String {
        match self {
            Self::Stage0(a) => {
                if a.user_notes.trim().is_empty() {
                    "Confirmed Stage 0 requirements, hard constraints, envelope, and budget."
                        .to_owned()
                } else {
                    a.user_notes.trim().to_owned()
                }
            }
            Self::Stage1(a) => a.rationale.trim().to_owned(),
            Self::Stage2(a) => a.rationale.trim().to_owned(),
            Self::Stage3(a) => a.rationale.trim().to_owned(),
        }
    }

    /// Serializes this human gate commitment into `Decision::constraint_json`.
    #[must_use]
    pub fn to_constraint_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| serde_json::json!({ "gate_approved": true }))
    }
}

/// Extracts the active Stage 3 Feasibility & Criticality gate approval (effective
/// `Tier1Fast`/`Tier2Solver` matrix + user override rationales) from a Decision Ledger slice
/// for clean consumption by downstream Stage 4 domain agents and verification routers.
#[must_use]
pub fn extract_stage3_criticality_from_decisions(
    decisions: &[crate::models::Decision],
) -> Option<Stage3GateApproval> {
    let active = crate::models::filter_active_decisions(decisions);
    active
        .into_iter()
        .rev()
        .filter(|d| d.stage == Stage::Feasibility)
        .find_map(|d| {
            serde_json::from_value::<StageGateApproval>(d.constraint_json)
                .ok()
                .and_then(|gate| match gate {
                    StageGateApproval::Stage3(s3) => Some(s3),
                    _ => None,
                })
        })
}
