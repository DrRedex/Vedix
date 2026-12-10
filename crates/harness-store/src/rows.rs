//! Internal `sqlx::FromRow` mappings between SQLite rows and `harness-core` domain structs.

use std::str::FromStr;

use chrono::{DateTime, SecondsFormat, Utc};
use harness_core::{
    Artifact, ArtifactId, ArtifactKind, Blake3Hash, CriticalityTier, Decision, DecisionId, Domain,
    Iteration, IterationId, IterationStatus, Message, MessageId, MessageRole, Project, ProjectId,
    Stage, Thread, ThreadId, ThreadStatus, TokenUsage, Verification, VerificationId,
    VerificationStatus,
};
use serde_json::Value;

use crate::cas::CasBlobRecord;
use crate::error::{StoreError, StoreResult};

pub(crate) fn encode_ts(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

pub(crate) fn decode_ts(raw: &str) -> StoreResult<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(raw)?.with_timezone(&Utc))
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct CasBlobRow {
    pub blake3_hash: String,
    pub size_bytes: i64,
    pub rel_path: String,
    pub mime_type: Option<String>,
    pub created_at: String,
}

impl TryFrom<CasBlobRow> for CasBlobRecord {
    type Error = StoreError;

    fn try_from(row: CasBlobRow) -> StoreResult<Self> {
        let size_bytes = u64::try_from(row.size_bytes).map_err(|_| {
            StoreError::DataCorruption(format!("negative CAS blob size: {}", row.size_bytes))
        })?;
        Ok(Self {
            blake3_hash: Blake3Hash::parse(row.blake3_hash)?,
            size_bytes,
            rel_path: row.rel_path,
            mime_type: row.mime_type,
            created_at: decode_ts(&row.created_at)?,
        })
    }
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct ProjectRow {
    pub id: String,
    pub name: String,
    pub description: String,
    pub active_iteration_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl TryFrom<ProjectRow> for Project {
    type Error = StoreError;

    fn try_from(row: ProjectRow) -> StoreResult<Self> {
        let active_iteration_id = row
            .active_iteration_id
            .as_deref()
            .map(IterationId::from_str)
            .transpose()?;
        Ok(Self {
            id: ProjectId::from_str(&row.id)?,
            name: row.name,
            description: row.description,
            active_iteration_id,
            created_at: decode_ts(&row.created_at)?,
            updated_at: decode_ts(&row.updated_at)?,
        })
    }
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct IterationRow {
    pub id: String,
    pub project_id: String,
    pub parent_iteration_id: Option<String>,
    pub branch_stage: Option<i64>,
    pub version_tag: String,
    pub current_stage: i64,
    pub status: String,
    pub created_at: String,
    pub frozen_at: Option<String>,
}

impl TryFrom<IterationRow> for Iteration {
    type Error = StoreError;

    fn try_from(row: IterationRow) -> StoreResult<Self> {
        let parent_iteration_id = row
            .parent_iteration_id
            .as_deref()
            .map(IterationId::from_str)
            .transpose()?;
        let branch_stage = row.branch_stage.map(Stage::try_from).transpose()?;
        let frozen_at = row.frozen_at.as_deref().map(decode_ts).transpose()?;

        Ok(Self {
            id: IterationId::from_str(&row.id)?,
            project_id: ProjectId::from_str(&row.project_id)?,
            parent_iteration_id,
            branch_stage,
            version_tag: row.version_tag,
            current_stage: Stage::try_from(row.current_stage)?,
            status: IterationStatus::from_str(&row.status)?,
            created_at: decode_ts(&row.created_at)?,
            frozen_at,
        })
    }
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct DecisionRow {
    pub id: String,
    pub iteration_id: String,
    pub stage: i64,
    pub domain: String,
    pub title: String,
    pub rationale: String,
    pub constraint_json: String,
    pub supersedes_decision_id: Option<String>,
    pub origin_decision_id: Option<String>,
    pub committed_at: String,
}

impl TryFrom<DecisionRow> for Decision {
    type Error = StoreError;

    fn try_from(row: DecisionRow) -> StoreResult<Self> {
        let supersedes_decision_id = row
            .supersedes_decision_id
            .as_deref()
            .map(DecisionId::from_str)
            .transpose()?;
        let origin_decision_id = row
            .origin_decision_id
            .as_deref()
            .map(DecisionId::from_str)
            .transpose()?;
        let constraint_json: Value = serde_json::from_str(&row.constraint_json)?;

        Ok(Self {
            id: DecisionId::from_str(&row.id)?,
            iteration_id: IterationId::from_str(&row.iteration_id)?,
            stage: Stage::try_from(row.stage)?,
            domain: Domain::from_str(&row.domain)?,
            title: row.title,
            rationale: row.rationale,
            constraint_json,
            supersedes_decision_id,
            origin_decision_id,
            committed_at: decode_ts(&row.committed_at)?,
        })
    }
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct ThreadRow {
    pub id: String,
    pub iteration_id: String,
    pub stage: i64,
    pub domain: String,
    pub title: String,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
}

impl TryFrom<ThreadRow> for Thread {
    type Error = StoreError;

    fn try_from(row: ThreadRow) -> StoreResult<Self> {
        Ok(Self {
            id: ThreadId::from_str(&row.id)?,
            iteration_id: IterationId::from_str(&row.iteration_id)?,
            stage: Stage::try_from(row.stage)?,
            domain: Domain::from_str(&row.domain)?,
            title: row.title,
            status: ThreadStatus::from_str(&row.status)?,
            created_at: decode_ts(&row.created_at)?,
            updated_at: decode_ts(&row.updated_at)?,
        })
    }
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct MessageRow {
    pub id: String,
    pub thread_id: String,
    pub role: String,
    pub content: String,
    pub model_id: Option<String>,
    pub token_usage_json: Option<String>,
    pub tool_calls_json: Option<String>,
    pub created_at: String,
}

impl TryFrom<MessageRow> for Message {
    type Error = StoreError;

    fn try_from(row: MessageRow) -> StoreResult<Self> {
        let token_usage: Option<TokenUsage> = row
            .token_usage_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        let tool_calls_json: Option<Value> = row
            .tool_calls_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;

        Ok(Self {
            id: MessageId::from_str(&row.id)?,
            thread_id: ThreadId::from_str(&row.thread_id)?,
            role: MessageRole::from_str(&row.role)?,
            content: row.content,
            model_id: row.model_id,
            token_usage,
            tool_calls_json,
            created_at: decode_ts(&row.created_at)?,
        })
    }
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct ArtifactRow {
    pub id: String,
    pub iteration_id: String,
    pub stage: i64,
    pub domain: String,
    pub kind: String,
    pub logical_name: String,
    pub blake3_hash: String,
    pub size_bytes: i64,
    pub file_path: String,
    pub metadata_json: String,
    pub origin_artifact_id: Option<String>,
    pub created_at: String,
}

impl TryFrom<ArtifactRow> for Artifact {
    type Error = StoreError;

    fn try_from(row: ArtifactRow) -> StoreResult<Self> {
        let size_bytes = u64::try_from(row.size_bytes).map_err(|_| {
            StoreError::DataCorruption(format!("negative artifact size: {}", row.size_bytes))
        })?;
        let origin_artifact_id = row
            .origin_artifact_id
            .as_deref()
            .map(ArtifactId::from_str)
            .transpose()?;
        let metadata_json: Value = serde_json::from_str(&row.metadata_json)?;

        Ok(Self {
            id: ArtifactId::from_str(&row.id)?,
            iteration_id: IterationId::from_str(&row.iteration_id)?,
            stage: Stage::try_from(row.stage)?,
            domain: Domain::from_str(&row.domain)?,
            kind: ArtifactKind::from_name(&row.kind),
            logical_name: row.logical_name,
            blake3_hash: Blake3Hash::parse(row.blake3_hash)?,
            size_bytes,
            file_path: row.file_path,
            metadata_json,
            origin_artifact_id,
            created_at: decode_ts(&row.created_at)?,
        })
    }
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct VerificationRow {
    pub id: String,
    pub artifact_id: String,
    pub artifact_blake3_hash: String,
    pub tier: String,
    pub status: String,
    pub passed: i64,
    pub metrics_json: String,
    pub report_md: String,
    pub executed_at: String,
}

impl TryFrom<VerificationRow> for Verification {
    type Error = StoreError;

    fn try_from(row: VerificationRow) -> StoreResult<Self> {
        let metrics_json: Value = serde_json::from_str(&row.metrics_json)?;
        Ok(Self {
            id: VerificationId::from_str(&row.id)?,
            artifact_id: ArtifactId::from_str(&row.artifact_id)?,
            artifact_blake3_hash: Blake3Hash::parse(row.artifact_blake3_hash)?,
            tier: CriticalityTier::from_str(&row.tier)?,
            status: VerificationStatus::from_str(&row.status)?,
            passed: row.passed != 0,
            metrics_json,
            report_md: row.report_md,
            executed_at: decode_ts(&row.executed_at)?,
        })
    }
}
