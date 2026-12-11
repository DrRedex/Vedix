//! Serializable Master Engineering Packet data model.
//!
//! This is the deterministic, template-ready representation that the Typst
//! template in later slices renders. It intentionally carries *all* Stage 0–5
//! data, including failed verifications and explicit Stage 5 waivers, so the
//! packet can never silently hide engineering risk.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use harness_core::{
    ArtifactId, CriticalityMatrixEntry, CriticalityTier, Decision, Domain, IterationStatus, Stage,
    Stage0IntakeOutput, Stage1PriorArtOutput, Stage2TradeoffsOutput, Stage3FeasibilityOutput,
    VerificationStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Current schema version of [`PacketDataModel`].
pub const PACKET_SCHEMA_VERSION: &str = "1.0";

/// Complete, deterministic Master Engineering Packet data model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PacketDataModel {
    /// Schema version (`"1.0"`).
    pub schema_version: String,
    /// Revision, lineage, timestamps, and prompt/model provenance.
    pub header: PacketHeader,
    /// Approved Stage 0 intake output, when available.
    pub stage0_intake: Option<Stage0IntakeOutput>,
    /// Approved Stage 1 prior-art output, when available.
    pub stage1_prior_art: Option<Stage1PriorArtOutput>,
    /// Sanitized BibTeX bundle injected into the Typst virtual filesystem.
    pub sanitized_bibtex: String,
    /// Mapping from original cite keys to canonical sanitized keys.
    pub cite_key_map: BTreeMap<String, String>,
    /// Approved Stage 2 trade-off output, when available.
    pub stage2_tradeoffs: Option<Stage2TradeoffsOutput>,
    /// Approved Stage 3 feasibility output, when available.
    pub stage3_feasibility: Option<Stage3FeasibilityOutput>,
    /// Effective Stage 3 criticality matrix (including human overrides).
    pub effective_criticality: Vec<CriticalityMatrixEntry>,
    /// Full Decision Ledger audit trail: active, historical, and supersession chains.
    pub decision_audit: DecisionAuditSection,
    /// Frozen Stage 4 `CrossDomainIcdV2` JSON, when available.
    pub icd_json: Option<Value>,
    /// Mechanical, PCB, and software artifact summaries for Stage 4.
    pub subsystem_specs: SubsystemSpecsSection,
    /// Consolidated BOM (EDA CSV + Stage 3 mechanical/software items).
    pub bom: ConsolidatedBom,
    /// Tier 1, Tier 2, and Tier 3 verification telemetry (failures included).
    pub verifications: VerificationSummarySection,
    /// Stage 5 cross-domain integration audit and explicit human waivers.
    pub stage5_audit: Stage5IntegrationExport,
    /// Figures (CAD/PCB PNG snapshots and Stage 4 SVGs) to embed in the packet.
    pub embedded_figures: Vec<EmbeddedFigureRef>,
    /// In-memory figure bytes keyed by virtual path. Never serialized into
    /// `/data/packet.json`; the packet compiler consumes it directly.
    #[serde(skip)]
    pub figure_assets: BTreeMap<String, Vec<u8>>,
    /// Explicit "Not Provided / Missing" and corruption notices.
    pub data_notices: Vec<DataNotice>,
}

/// Revision, lineage, and provenance header of the packet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PacketHeader {
    /// Project identifier.
    pub project_id: harness_core::ProjectId,
    /// Project name.
    pub project_name: String,
    /// Project description.
    pub project_description: String,
    /// Iteration identifier.
    pub iteration_id: harness_core::IterationId,
    /// Iteration version tag (e.g. `v1.1`).
    pub version_tag: String,
    /// Iteration lifecycle status.
    pub status: IterationStatus,
    /// Stage reached by the iteration.
    pub current_stage: Stage,
    /// Parent iteration identifier, when branched.
    pub parent_iteration_id: Option<harness_core::IterationId>,
    /// Parent iteration version tag, when branched.
    pub parent_version_tag: Option<String>,
    /// Stage at which the iteration branched from its parent.
    pub branch_stage: Option<Stage>,
    /// Root-to-current lineage of version tags.
    pub lineage_tags: Vec<String>,
    /// Iteration creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Deterministic packet generation timestamp.
    pub generated_at: DateTime<Utc>,
    /// Prompt/model provenance recovered from artifact metadata.
    pub provenance: Vec<StageProvenanceEntry>,
}

/// Prompt/model provenance for one stage artifact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageProvenanceEntry {
    /// Stage that produced the artifact.
    pub stage: Stage,
    /// Artifact logical name.
    pub artifact_logical_name: String,
    /// Artifact kind string.
    pub kind: String,
    /// Model identifier recorded in artifact metadata.
    pub model_id: Option<String>,
    /// Prompt template version recorded in artifact metadata.
    pub prompt_version: Option<String>,
    /// Prompt digest recorded in artifact metadata.
    pub prompt_digest: Option<String>,
}

/// Decision Ledger audit section.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionAuditSection {
    /// Currently active (non-superseded) decisions.
    pub active_decisions: Vec<Decision>,
    /// Historical (superseded or otherwise inactive) decisions.
    pub historical_decisions: Vec<Decision>,
    /// Chronological supersession chains (only chains with more than one entry).
    pub supersession_chains: Vec<Vec<Decision>>,
}

/// Stage 4 subsystem artifact summaries grouped by engineering domain.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubsystemSpecsSection {
    /// Mechanical subsystem artifacts.
    pub mechanical: Vec<SubsystemArtifactSummary>,
    /// PCB subsystem artifacts.
    pub pcb: Vec<SubsystemArtifactSummary>,
    /// Software subsystem artifacts.
    pub software: Vec<SubsystemArtifactSummary>,
    /// System-level artifacts (ICD, integration reports, ...).
    pub system: Vec<SubsystemArtifactSummary>,
}

/// Metadata-only summary of one Stage 4 artifact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubsystemArtifactSummary {
    /// Artifact identifier.
    pub artifact_id: ArtifactId,
    /// Artifact logical name.
    pub logical_name: String,
    /// Artifact kind string.
    pub kind: String,
    /// Engineering domain.
    pub domain: Domain,
    /// Virtual/archive file path recorded on the artifact.
    pub file_path: String,
    /// Byte size.
    pub size_bytes: u64,
    /// BLAKE3 content digest.
    pub blake3_hex: String,
    /// Metadata payload recorded at ingestion.
    pub metadata_json: Value,
}

/// Consolidated bill of materials.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConsolidatedBom {
    /// BOM line items, deterministically ordered by the parser/merge stage.
    pub items: Vec<BomLineItem>,
    /// Sum of available extended costs; `None` when no cost data exists.
    pub total_estimated_cost_usd: Option<f64>,
    /// Source EDA BOM artifact, when one was ingested.
    pub source_bom_artifact_id: Option<ArtifactId>,
}

/// One consolidated BOM line item.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BomLineItem {
    /// `"PCB/EDA"`, `"Mechanical"`, or `"Software"`.
    pub category: String,
    /// Reference designator, MPN, component, or subsystem name.
    pub designator_or_part: String,
    /// Human-readable description/value.
    pub description: String,
    /// Footprint, package, or subsystem identifier.
    pub footprint_or_spec: String,
    /// Quantity (at least 1).
    pub quantity: u32,
    /// Unit cost in USD, when provided.
    pub unit_cost_usd: Option<f64>,
    /// Quantity × unit cost, when both are available.
    pub extended_cost_usd: Option<f64>,
    /// Manufacturer, supplier, MPN, and parser notes.
    pub notes: String,
}

/// Verification telemetry grouped by criticality tier.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VerificationSummarySection {
    /// Tier 1 heuristic verification reports.
    pub tier1: Vec<VerificationSummary>,
    /// Tier 2 solver verification reports.
    pub tier2: Vec<VerificationSummary>,
    /// Tier 3 integration verification reports.
    pub tier3: Vec<VerificationSummary>,
    /// Total verification count.
    pub total_count: usize,
    /// Failed verification count (waived failures are still counted here).
    pub failed_count: usize,
}

/// One serialized verification record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationSummary {
    /// Verification identifier.
    pub verification_id: harness_core::VerificationId,
    /// Target artifact identifier.
    pub artifact_id: ArtifactId,
    /// Logical name of the target artifact, when it is in this iteration.
    pub artifact_logical_name: Option<String>,
    /// Criticality tier.
    pub tier: CriticalityTier,
    /// Pass/warning/fail status.
    pub status: VerificationStatus,
    /// Convenience pass flag.
    pub passed: bool,
    /// Full metrics payload.
    pub metrics_json: Value,
    /// Markdown report body.
    pub report_md: String,
    /// Execution timestamp.
    pub executed_at: DateTime<Utc>,
}

/// Stage 5 cross-domain integration audit and explicit engineering waivers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stage5IntegrationExport {
    /// Max severity across deterministic findings (failures are never suppressed).
    pub overall_status: VerificationStatus,
    /// Markdown integration report body, when persisted.
    pub report_markdown: Option<String>,
    /// Integration report artifact identifier.
    pub report_artifact_id: Option<ArtifactId>,
    /// Deterministic Stage 5 checks (including failed checks).
    pub deterministic_checks: Vec<Stage5CheckExport>,
    /// Explicit human engineering waivers committed at Stage 5.
    pub waivers: Vec<Stage5WaiverExport>,
    /// Number of failed Tier 3 verifications not covered by any valid waiver.
    pub unwaived_failure_count: usize,
    /// Number of Tier 3 verification records considered.
    pub tier3_verification_count: usize,
}

/// One deterministic Stage 5 check extracted from a Tier 3 verification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stage5CheckExport {
    /// Verification identifier.
    pub verification_id: harness_core::VerificationId,
    /// Stable check identifier (e.g. `pcb_cavity_clearance`).
    pub check_id: String,
    /// Pass/warning/fail status.
    pub status: VerificationStatus,
    /// Owning engineering domain, when recorded in evidence.
    pub owning_domain: Option<Domain>,
    /// Measured value in SI or millimetres.
    pub measured_si_or_mm: Option<f64>,
    /// Limit value in SI or millimetres.
    pub limit_si_or_mm: Option<f64>,
    /// Measurement unit.
    pub unit: Option<String>,
    /// Structured evidence payload.
    pub evidence_json: Value,
    /// Human-readable check report.
    pub report_md: String,
}

/// One explicit human engineering waiver committed at Stage 5.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stage5WaiverExport {
    /// Decision identifier that committed the waiver.
    pub decision_id: harness_core::DecisionId,
    /// Stage of the decision (always `IntegrationAudit`).
    pub stage: Stage,
    /// Domain of the decision.
    pub domain: Domain,
    /// Decision title.
    pub title: String,
    /// Full decision rationale.
    pub rationale: String,
    /// Structured waiver reason.
    pub reason: String,
    /// Waived verification identifier, when targeted by verification.
    pub target_verification_id: Option<harness_core::VerificationId>,
    /// Waived artifact identifier, when targeted by artifact.
    pub target_artifact_id: Option<ArtifactId>,
    /// Finding identifiers parsed from the decision rationale.
    pub waived_finding_ids: Vec<String>,
    /// Decision timestamp.
    pub committed_at: DateTime<Utc>,
}

/// Reference to a figure that must be embedded in the packet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddedFigureRef {
    /// Virtual filesystem path inside the Typst world/archive (`assets/...`).
    pub virtual_path: String,
    /// Figure caption.
    pub caption: String,
    /// MIME type (`image/png`, `image/svg+xml`).
    pub media_type: String,
    /// Figure kind (`cad_isometric`, `cad_section`, `pcb_top`, `stage4_svg`).
    pub kind: String,
    /// Source artifact identifier, when applicable.
    pub source_artifact_id: Option<ArtifactId>,
    /// Source artifact BLAKE3 digest, when applicable.
    pub source_blake3_hex: Option<String>,
    /// Figure byte BLAKE3 digest.
    pub blake3_hex: String,
    /// Figure byte size.
    pub size_bytes: u64,
    /// Raster width in pixels (PNG only).
    pub width_px: Option<u32>,
    /// Raster height in pixels (PNG only).
    pub height_px: Option<u32>,
}

/// Severity of a data-quality or missing-input notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeSeverity {
    /// Informational notice.
    Info,
    /// Missing or degraded data.
    Warning,
    /// Corrupt or unreadable data.
    Error,
}

impl NoticeSeverity {
    /// Canonical lowercase label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// Explicit notice about missing, degraded, or corrupt packet data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataNotice {
    /// Notice severity.
    pub severity: NoticeSeverity,
    /// Stable machine-readable code (e.g. `artifact_missing`, `cas_read`).
    pub code: String,
    /// Human-readable message.
    pub message: String,
    /// Related workflow stage, when known.
    pub stage: Option<Stage>,
    /// Related artifact logical name, when known.
    pub artifact: Option<String>,
}

impl DataNotice {
    /// Builds a notice without stage/artifact context.
    #[must_use]
    pub fn new(
        severity: NoticeSeverity,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity,
            code: code.into(),
            message: message.into(),
            stage: None,
            artifact: None,
        }
    }

    /// Attaches a workflow stage.
    #[must_use]
    pub fn with_stage(mut self, stage: Stage) -> Self {
        self.stage = Some(stage);
        self
    }

    /// Attaches an artifact logical name.
    #[must_use]
    pub fn with_artifact(mut self, artifact: impl Into<String>) -> Self {
        self.artifact = Some(artifact.into());
        self
    }

    /// Shortcut for an informational notice.
    #[must_use]
    pub fn info(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(NoticeSeverity::Info, code, message)
    }

    /// Shortcut for a warning notice.
    #[must_use]
    pub fn warning(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(NoticeSeverity::Warning, code, message)
    }

    /// Shortcut for an error notice.
    #[must_use]
    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(NoticeSeverity::Error, code, message)
    }
}
