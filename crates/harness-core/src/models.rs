//! Core domain models, enums, structured Stage 5 waivers, and active-decision filtering.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::ids::{
    ArtifactId, Blake3Hash, DecisionId, IterationId, MessageId, ProjectId, ThreadId,
    VerificationId,
};

/// Errors returned when parsing domain enum representations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelParseError {
    #[error("invalid stage value: {0}")]
    InvalidStage(String),
    #[error("invalid domain: {0}")]
    InvalidDomain(String),
    #[error("invalid criticality tier: {0}")]
    InvalidCriticalityTier(String),
    #[error("invalid iteration status: {0}")]
    InvalidIterationStatus(String),
    #[error("invalid thread status: {0}")]
    InvalidThreadStatus(String),
    #[error("invalid message role: {0}")]
    InvalidMessageRole(String),
    #[error("invalid verification status: {0}")]
    InvalidVerificationStatus(String),
}

/// The 7 sequential, human-gated engineering workflow stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Stage {
    Intake = 0,
    PriorArt = 1,
    Modifications = 2,
    Feasibility = 3,
    DomainEngineering = 4,
    IntegrationAudit = 5,
    MasterPacket = 6,
}

impl Stage {
    /// Ordered array of all 7 workflow stages.
    pub const ALL: [Self; 7] = [
        Self::Intake,
        Self::PriorArt,
        Self::Modifications,
        Self::Feasibility,
        Self::DomainEngineering,
        Self::IntegrationAudit,
        Self::MasterPacket,
    ];

    /// Numeric index (`0..=6`).
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Signed 64-bit integer index for SQLite bindings (`0..=6`).
    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self as i64
    }

    /// Returns the immediate next stage, or `None` after [`Stage::MasterPacket`].
    #[must_use]
    pub const fn next(self) -> Option<Self> {
        match self {
            Self::Intake => Some(Self::PriorArt),
            Self::PriorArt => Some(Self::Modifications),
            Self::Modifications => Some(Self::Feasibility),
            Self::Feasibility => Some(Self::DomainEngineering),
            Self::DomainEngineering => Some(Self::IntegrationAudit),
            Self::IntegrationAudit => Some(Self::MasterPacket),
            Self::MasterPacket => None,
        }
    }

    /// Returns the immediate previous stage, or `None` before [`Stage::Intake`].
    #[must_use]
    pub const fn prev(self) -> Option<Self> {
        match self {
            Self::Intake => None,
            Self::PriorArt => Some(Self::Intake),
            Self::Modifications => Some(Self::PriorArt),
            Self::Feasibility => Some(Self::Modifications),
            Self::DomainEngineering => Some(Self::Feasibility),
            Self::IntegrationAudit => Some(Self::DomainEngineering),
            Self::MasterPacket => Some(Self::IntegrationAudit),
        }
    }

    /// Canonical snake_case identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Intake => "intake",
            Self::PriorArt => "prior_art",
            Self::Modifications => "modifications",
            Self::Feasibility => "feasibility",
            Self::DomainEngineering => "domain_engineering",
            Self::IntegrationAudit => "integration_audit",
            Self::MasterPacket => "master_packet",
        }
    }

    /// Human-readable display title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Intake => "0. Idea Intake",
            Self::PriorArt => "1. Prior Art & Literature",
            Self::Modifications => "2. Modifications & Trade-offs",
            Self::Feasibility => "3. Feasibility & Criticality",
            Self::DomainEngineering => "4. Domain Engineering",
            Self::IntegrationAudit => "5. System Integration Audit",
            Self::MasterPacket => "6. Master Engineering Packet",
        }
    }
}

impl TryFrom<u8> for Stage {
    type Error = ModelParseError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Intake),
            1 => Ok(Self::PriorArt),
            2 => Ok(Self::Modifications),
            3 => Ok(Self::Feasibility),
            4 => Ok(Self::DomainEngineering),
            5 => Ok(Self::IntegrationAudit),
            6 => Ok(Self::MasterPacket),
            other => Err(ModelParseError::InvalidStage(other.to_string())),
        }
    }
}

impl TryFrom<i64> for Stage {
    type Error = ModelParseError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        u8::try_from(value)
            .map_err(|_| ModelParseError::InvalidStage(value.to_string()))
            .and_then(Self::try_from)
    }
}

impl FromStr for Stage {
    type Err = ModelParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "0" | "intake" => Ok(Self::Intake),
            "1" | "prior_art" => Ok(Self::PriorArt),
            "2" | "modifications" => Ok(Self::Modifications),
            "3" | "feasibility" => Ok(Self::Feasibility),
            "4" | "domain_engineering" => Ok(Self::DomainEngineering),
            "5" | "integration_audit" => Ok(Self::IntegrationAudit),
            "6" | "master_packet" => Ok(Self::MasterPacket),
            other => Err(ModelParseError::InvalidStage(other.to_owned())),
        }
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Engineering discipline scope for decisions, threads, and artifacts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Domain {
    System,
    Mechanical,
    Pcb,
    Software,
}

impl Domain {
    /// All domain variants.
    pub const ALL: [Self; 4] = [Self::System, Self::Mechanical, Self::Pcb, Self::Software];

    /// Specialist Stage 4 engineering domains.
    pub const SPECIALIST_DOMAINS: [Self; 3] = [Self::Mechanical, Self::Pcb, Self::Software];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Mechanical => "mechanical",
            Self::Pcb => "pcb",
            Self::Software => "software",
        }
    }
}

impl FromStr for Domain {
    type Err = ModelParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "system" => Ok(Self::System),
            "mechanical" => Ok(Self::Mechanical),
            "pcb" => Ok(Self::Pcb),
            "software" => Ok(Self::Software),
            other => Err(ModelParseError::InvalidDomain(other.to_owned())),
        }
    }
}

impl fmt::Display for Domain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Criticality-routed verification tier assigned in Stage 3 and executed in Stages 4–5.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CriticalityTier {
    #[serde(rename = "heuristic")]
    Tier1Heuristic,
    #[serde(rename = "solver")]
    Tier2Solver,
    #[serde(rename = "llm_grade")]
    Tier3Integration,
}

impl CriticalityTier {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tier1Heuristic => "heuristic",
            Self::Tier2Solver => "solver",
            Self::Tier3Integration => "llm_grade",
        }
    }
}

impl FromStr for CriticalityTier {
    type Err = ModelParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "heuristic" => Ok(Self::Tier1Heuristic),
            "solver" => Ok(Self::Tier2Solver),
            "llm_grade" => Ok(Self::Tier3Integration),
            other => Err(ModelParseError::InvalidCriticalityTier(other.to_owned())),
        }
    }
}

impl fmt::Display for CriticalityTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lifecycle state of an [`Iteration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IterationStatus {
    InProgress,
    Verified,
    Frozen,
}

impl IterationStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Verified => "verified",
            Self::Frozen => "frozen",
        }
    }

    /// Returns `true` only when the iteration accepts new records or stage advances.
    #[must_use]
    pub const fn is_mutable(self) -> bool {
        matches!(self, Self::InProgress)
    }
}

impl FromStr for IterationStatus {
    type Err = ModelParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "in_progress" => Ok(Self::InProgress),
            "verified" => Ok(Self::Verified),
            "frozen" => Ok(Self::Frozen),
            other => Err(ModelParseError::InvalidIterationStatus(other.to_owned())),
        }
    }
}

impl fmt::Display for IterationStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lifecycle state of a stage/domain conversational [`Thread`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Open,
    AwaitingApproval,
    Approved,
    Archived,
}

impl ThreadStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Approved => "approved",
            Self::Archived => "archived",
        }
    }
}

impl FromStr for ThreadStatus {
    type Err = ModelParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "open" => Ok(Self::Open),
            "awaiting_approval" => Ok(Self::AwaitingApproval),
            "approved" => Ok(Self::Approved),
            "archived" => Ok(Self::Archived),
            other => Err(ModelParseError::InvalidThreadStatus(other.to_owned())),
        }
    }
}

impl fmt::Display for ThreadStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Sender role for an auditable [`Message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

impl MessageRole {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

impl FromStr for MessageRole {
    type Err = ModelParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "system" => Ok(Self::System),
            "user" => Ok(Self::User),
            "assistant" => Ok(Self::Assistant),
            "tool" => Ok(Self::Tool),
            other => Err(ModelParseError::InvalidMessageRole(other.to_owned())),
        }
    }
}

impl fmt::Display for MessageRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Classification of an immutable [`Artifact`] stored in the BLAKE3 CAS.
///
/// Serializes and persists as a flat snake_case string so JSON and SQLite representations match.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ArtifactKind {
    IntakeSpec,
    PriorArtBrief,
    TradeoffMatrix,
    FeasibilityReport,
    CadScript,
    Gltf,
    Step,
    Stl,
    ThreeMf,
    PcbScript,
    KicadSch,
    KicadPcb,
    GerberZip,
    BomCsv,
    PnpCsv,
    ErcDrcJson,
    SwSpec,
    IcdJson,
    OpenApiYaml,
    DiagramSvg,
    RepoScaffoldZip,
    SolverSpec,
    SolverLog,
    IntegrationReport,
    TypstSource,
    PacketPdf,
    Other(String),
}

impl ArtifactKind {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::IntakeSpec => "intake_spec",
            Self::PriorArtBrief => "prior_art_brief",
            Self::TradeoffMatrix => "tradeoff_matrix",
            Self::FeasibilityReport => "feasibility_report",
            Self::CadScript => "cad_script",
            Self::Gltf => "gltf",
            Self::Step => "step",
            Self::Stl => "stl",
            Self::ThreeMf => "three_mf",
            Self::PcbScript => "pcb_script",
            Self::KicadSch => "kicad_sch",
            Self::KicadPcb => "kicad_pcb",
            Self::GerberZip => "gerber_zip",
            Self::BomCsv => "bom_csv",
            Self::PnpCsv => "pnp_csv",
            Self::ErcDrcJson => "erc_drc_json",
            Self::SwSpec => "sw_spec",
            Self::IcdJson => "icd_json",
            Self::OpenApiYaml => "openapi_yaml",
            Self::DiagramSvg => "diagram_svg",
            Self::RepoScaffoldZip => "repo_scaffold_zip",
            Self::SolverSpec => "solver_spec",
            Self::SolverLog => "solver_log",
            Self::IntegrationReport => "integration_report",
            Self::TypstSource => "typst_source",
            Self::PacketPdf => "packet_pdf",
            Self::Other(custom) => custom.as_str(),
        }
    }

    #[must_use]
    pub fn from_name(s: &str) -> Self {
        match s {
            "intake_spec" => Self::IntakeSpec,
            "prior_art_brief" => Self::PriorArtBrief,
            "tradeoff_matrix" => Self::TradeoffMatrix,
            "feasibility_report" => Self::FeasibilityReport,
            "cad_script" => Self::CadScript,
            "gltf" => Self::Gltf,
            "step" => Self::Step,
            "stl" => Self::Stl,
            "three_mf" => Self::ThreeMf,
            "pcb_script" => Self::PcbScript,
            "kicad_sch" => Self::KicadSch,
            "kicad_pcb" => Self::KicadPcb,
            "gerber_zip" => Self::GerberZip,
            "bom_csv" => Self::BomCsv,
            "pnp_csv" => Self::PnpCsv,
            "erc_drc_json" => Self::ErcDrcJson,
            "sw_spec" => Self::SwSpec,
            "icd_json" => Self::IcdJson,
            "openapi_yaml" => Self::OpenApiYaml,
            "diagram_svg" => Self::DiagramSvg,
            "repo_scaffold_zip" => Self::RepoScaffoldZip,
            "solver_spec" => Self::SolverSpec,
            "solver_log" => Self::SolverLog,
            "integration_report" => Self::IntegrationReport,
            "typst_source" => Self::TypstSource,
            "packet_pdf" => Self::PacketPdf,
            other => Self::Other(other.to_owned()),
        }
    }

    /// Returns `true` when this artifact kind is an editable parametric source file in WP2.
    #[must_use]
    pub fn is_editable_parametric_source(&self) -> bool {
        matches!(
            self,
            Self::CadScript | Self::PcbScript | Self::IcdJson | Self::OpenApiYaml | Self::SwSpec
        )
    }

    /// Canonical engineering domain associated with this artifact kind.
    #[must_use]
    pub fn default_domain(&self) -> Domain {
        match self {
            Self::CadScript | Self::Gltf | Self::Step | Self::Stl | Self::ThreeMf => {
                Domain::Mechanical
            }
            Self::PcbScript
            | Self::KicadSch
            | Self::KicadPcb
            | Self::GerberZip
            | Self::BomCsv
            | Self::PnpCsv
            | Self::ErcDrcJson => Domain::Pcb,
            Self::SwSpec | Self::OpenApiYaml | Self::DiagramSvg | Self::RepoScaffoldZip => {
                Domain::Software
            }
            _ => Domain::System,
        }
    }
}

impl fmt::Display for ArtifactKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ArtifactKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ArtifactKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(Self::from_name(&s))
    }
}

/// Tri-state outcome of a [`Verification`] run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    Passed,
    Warning,
    Failed,
}

impl VerificationStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Warning => "warning",
            Self::Failed => "failed",
        }
    }

    /// Both `Passed` and `Warning` satisfy `passed == true`; only `Failed` blocks gates.
    #[must_use]
    pub const fn is_passing(self) -> bool {
        !matches!(self, Self::Failed)
    }
}

impl FromStr for VerificationStatus {
    type Err = ModelParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "passed" => Ok(Self::Passed),
            "warning" => Ok(Self::Warning),
            "failed" => Ok(Self::Failed),
            other => Err(ModelParseError::InvalidVerificationStatus(other.to_owned())),
        }
    }
}

impl fmt::Display for VerificationStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// LLM token and cost telemetry attached to an assistant [`Message`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
    pub cost_usd: Option<f64>,
}

/// Explicit structured waiver embedded inside `Decision::constraint_json` at Stage 5
/// (`{"waiver": { ... }}` or `{"waivers": [{ ... }]}`).
///
/// A waiver is valid only if `reason` is non-empty after trimming AND at least one of
/// `target_verification_id` or `target_artifact_id` is specified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrationWaiver {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_verification_id: Option<VerificationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_artifact_id: Option<ArtifactId>,
    pub reason: String,
}

impl IntegrationWaiver {
    /// Creates a waiver targeting a specific failed [`Verification`].
    #[must_use]
    pub fn for_verification(verification_id: VerificationId, reason: impl Into<String>) -> Self {
        Self {
            target_verification_id: Some(verification_id),
            target_artifact_id: None,
            reason: reason.into(),
        }
    }

    /// Creates a waiver targeting all failed verifications on a specific [`Artifact`].
    #[must_use]
    pub fn for_artifact(artifact_id: ArtifactId, reason: impl Into<String>) -> Self {
        Self {
            target_verification_id: None,
            target_artifact_id: Some(artifact_id),
            reason: reason.into(),
        }
    }

    /// Validates that at least one target ID is present and `reason` is non-empty.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        !self.reason.trim().is_empty()
            && (self.target_verification_id.is_some() || self.target_artifact_id.is_some())
    }

    /// Checks whether this waiver covers a specific [`Verification`].
    #[must_use]
    pub fn covers_verification(&self, verification: &Verification) -> bool {
        self.is_valid()
            && (self.target_verification_id == Some(verification.id)
                || self.target_artifact_id == Some(verification.artifact_id))
    }

    /// Serializes this waiver into the canonical `{"waiver": ...}` `constraint_json` object.
    #[must_use]
    pub fn to_constraint_json(&self) -> Value {
        serde_json::json!({ "waiver": self })
    }
}

/// Top-level engineering project container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: ProjectId,
    pub name: String,
    pub description: String,
    pub active_iteration_id: Option<IterationId>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Immutable snapshot lineage node within a [`Project`] version tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Iteration {
    pub id: IterationId,
    pub project_id: ProjectId,
    pub parent_iteration_id: Option<IterationId>,
    pub branch_stage: Option<Stage>,
    pub version_tag: String,
    pub current_stage: Stage,
    pub status: IterationStatus,
    pub created_at: DateTime<Utc>,
    pub frozen_at: Option<DateTime<Utc>>,
}

/// Structured human commitment recorded in the Decision Ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub id: DecisionId,
    pub iteration_id: IterationId,
    pub stage: Stage,
    pub domain: Domain,
    pub title: String,
    pub rationale: String,
    pub constraint_json: Value,
    pub supersedes_decision_id: Option<DecisionId>,
    /// Canonical root `DecisionId` preserved when unchanged prefix decisions are copied on branch.
    pub origin_decision_id: Option<DecisionId>,
    pub committed_at: DateTime<Utc>,
}

impl Decision {
    /// Returns the canonical lineage root identifier (`origin_decision_id` if inherited, else `id`).
    #[must_use]
    pub fn canonical_id(&self) -> DecisionId {
        self.origin_decision_id.unwrap_or(self.id)
    }

    /// Extracts all valid structured [`IntegrationWaiver`] entries from `constraint_json`
    /// (supports both `"waiver": { ... }` and `"waivers": [ { ... }, ... ]`).
    #[must_use]
    pub fn valid_waivers(&self) -> Vec<IntegrationWaiver> {
        let mut waivers = Vec::new();
        let Some(obj) = self.constraint_json.as_object() else {
            return waivers;
        };

        if let Some(single) = obj.get("waiver") {
            if let Ok(parsed) = serde_json::from_value::<IntegrationWaiver>(single.clone()) {
                if parsed.is_valid() {
                    waivers.push(parsed);
                }
            }
        }

        if let Some(Value::Array(items)) = obj.get("waivers") {
            for item in items {
                if let Ok(parsed) = serde_json::from_value::<IntegrationWaiver>(item.clone()) {
                    if parsed.is_valid() {
                        waivers.push(parsed);
                    }
                }
            }
        }

        waivers
    }
}

/// Conversational workspace scoped to an [`Iteration`], [`Stage`], and [`Domain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thread {
    pub id: ThreadId,
    pub iteration_id: IterationId,
    pub stage: Stage,
    pub domain: Domain,
    pub title: String,
    pub status: ThreadStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Auditable chat message and tool-call record inside a [`Thread`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub thread_id: ThreadId,
    pub role: MessageRole,
    pub content: String,
    pub model_id: Option<String>,
    pub token_usage: Option<TokenUsage>,
    pub tool_calls_json: Option<Value>,
    pub created_at: DateTime<Utc>,
}

/// Metadata reference to an immutable file stored in the local BLAKE3 Content-Addressed Store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Artifact {
    pub id: ArtifactId,
    pub iteration_id: IterationId,
    pub stage: Stage,
    pub domain: Domain,
    pub kind: ArtifactKind,
    /// Stable logical name within `(stage, domain, kind)` for deterministic diff matching.
    pub logical_name: String,
    pub blake3_hash: Blake3Hash,
    pub size_bytes: u64,
    pub file_path: String,
    pub metadata_json: Value,
    /// Canonical root `ArtifactId` preserved when prefix artifacts are copied on branch.
    pub origin_artifact_id: Option<ArtifactId>,
    pub created_at: DateTime<Utc>,
}

impl Artifact {
    /// Returns the canonical lineage root identifier (`origin_artifact_id` if inherited, else `id`).
    #[must_use]
    pub fn canonical_id(&self) -> ArtifactId {
        self.origin_artifact_id.unwrap_or(self.id)
    }
}

/// Structured pass/warning/fail verification record tied to an exact [`Artifact`] and BLAKE3 digest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Verification {
    pub id: VerificationId,
    pub artifact_id: ArtifactId,
    pub artifact_blake3_hash: Blake3Hash,
    pub tier: CriticalityTier,
    pub status: VerificationStatus,
    pub passed: bool,
    pub metrics_json: Value,
    pub report_md: String,
    pub executed_at: DateTime<Utc>,
}

/// Filters a slice of decisions to only currently active (non-superseded) decisions.
///
/// A decision `d` is excluded if any decision in `decisions` sets `supersedes_decision_id`
/// to either `d.id` or `d.canonical_id()`.
#[must_use]
pub fn filter_active_decisions(decisions: &[Decision]) -> Vec<Decision> {
    let superseded_ids: HashSet<DecisionId> = decisions
        .iter()
        .filter_map(|d| d.supersedes_decision_id)
        .collect();

    decisions
        .iter()
        .filter(|d| {
            !superseded_ids.contains(&d.id) && !superseded_ids.contains(&d.canonical_id())
        })
        .cloned()
        .collect()
}

/// Filters decisions committed at or before `up_to_stage`, excluding decisions superseded
/// at or before `up_to_stage`.
#[must_use]
pub fn filter_active_decisions_at_stage(decisions: &[Decision], up_to_stage: Stage) -> Vec<Decision> {
    let stage_scoped: Vec<Decision> = decisions
        .iter()
        .filter(|d| d.stage <= up_to_stage)
        .cloned()
        .collect();
    filter_active_decisions(&stage_scoped)
}
