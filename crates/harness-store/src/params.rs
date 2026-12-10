//! Serializable input parameter structs for [`crate::HarnessStore`] operations.

use harness_core::{
    ArtifactId, ArtifactKind, Blake3Hash, CriticalityTier, DecisionId, Domain, IterationId,
    MessageRole, Stage, ThreadId, TokenUsage, VerificationStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Parameters for committing a new immutable entry to the Decision Ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewDecision {
    pub iteration_id: IterationId,
    pub stage: Stage,
    pub domain: Domain,
    pub title: String,
    pub rationale: String,
    pub constraint_json: Value,
    pub supersedes_decision_id: Option<DecisionId>,
}

/// Parameters for appending an auditable message to a [`harness_core::Thread`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewMessage {
    pub thread_id: ThreadId,
    pub role: MessageRole,
    pub content: String,
    pub model_id: Option<String>,
    pub token_usage: Option<TokenUsage>,
    pub tool_calls_json: Option<Value>,
}

/// Parameters for writing raw bytes into the BLAKE3 CAS and registering an [`harness_core::Artifact`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewArtifactBytes {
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

/// Parameters for registering an [`harness_core::Artifact`] against an already-stored CAS digest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewCasArtifact {
    pub iteration_id: IterationId,
    pub stage: Stage,
    pub domain: Domain,
    pub kind: ArtifactKind,
    pub logical_name: String,
    pub blake3_hash: Blake3Hash,
    pub file_path: String,
    pub metadata_json: Value,
}

/// Parameters for recording immutable verification telemetry against an [`harness_core::Artifact`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewVerification {
    pub artifact_id: ArtifactId,
    pub tier: CriticalityTier,
    pub status: VerificationStatus,
    pub metrics_json: Value,
    pub report_md: String,
}
