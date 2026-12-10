//! Decision Ledger queries, superseding chain resolution, atomic iteration branching,
//! and database-backed [`IterationDiff`] computation.

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use harness_core::{
    filter_active_decisions, Artifact, ArtifactId, Decision, DecisionId, Iteration, IterationDiff,
    IterationId, IterationSnapshot, IterationStatus, Stage, StageFsm, Verification, VerificationId,
};

use crate::error::{StoreError, StoreResult};
use crate::params::NewDecision;
use crate::rows::{encode_ts, ArtifactRow, DecisionRow, IterationRow, VerificationRow};
use crate::store::HarnessStore;

impl HarnessStore {
    // =========================================================================
    // Decision Ledger
    // =========================================================================

    /// Commits a new immutable [`Decision`] entry to the Decision Ledger.
    ///
    /// Rejected by database triggers if `input.iteration_id` is frozen.
    pub async fn commit_decision(&self, input: NewDecision) -> StoreResult<Decision> {
        let now = Utc::now();
        let now_str = encode_ts(now);
        let constraint_str = serde_json::to_string(&input.constraint_json)?;

        let decision = Decision {
            id: DecisionId::new(),
            iteration_id: input.iteration_id,
            stage: input.stage,
            domain: input.domain,
            title: input.title,
            rationale: input.rationale,
            constraint_json: input.constraint_json,
            supersedes_decision_id: input.supersedes_decision_id,
            origin_decision_id: None,
            committed_at: now,
        };

        sqlx::query(
            "INSERT INTO decisions (
                id, iteration_id, stage, domain, title, rationale,
                constraint_json, supersedes_decision_id, origin_decision_id, committed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9)",
        )
        .bind(decision.id.to_string())
        .bind(decision.iteration_id.to_string())
        .bind(decision.stage.as_i64())
        .bind(decision.domain.as_str())
        .bind(&decision.title)
        .bind(&decision.rationale)
        .bind(constraint_str)
        .bind(decision.supersedes_decision_id.map(|id| id.to_string()))
        .bind(&now_str)
        .execute(&self.pool)
        .await?;

        Ok(decision)
    }

    /// Loads a single [`Decision`] by ID.
    pub async fn get_decision(&self, id: DecisionId) -> StoreResult<Decision> {
        let row: Option<DecisionRow> = sqlx::query_as(
            "SELECT id, iteration_id, stage, domain, title, rationale, constraint_json,
                    supersedes_decision_id, origin_decision_id, committed_at
             FROM decisions WHERE id = ?1",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(r) => r.try_into(),
            None => Err(StoreError::NotFound {
                entity: "decision",
                id: id.to_string(),
            }),
        }
    }

    /// Lists all [`Decision`] records recorded on `iteration_id` (including historical
    /// entries superseded within that iteration).
    pub async fn list_all_decisions_for_iteration(
        &self,
        iteration_id: IterationId,
    ) -> StoreResult<Vec<Decision>> {
        let rows: Vec<DecisionRow> = sqlx::query_as(
            "SELECT id, iteration_id, stage, domain, title, rationale, constraint_json,
                    supersedes_decision_id, origin_decision_id, committed_at
             FROM decisions
             WHERE iteration_id = ?1
             ORDER BY stage ASC, committed_at ASC, id ASC",
        )
        .bind(iteration_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// Returns all active (non-superseded) [`Decision`]s for `iteration_id` committed at or
    /// before `up_to_stage`.
    ///
    /// Excludes any decision superseded at or before `up_to_stage` (matching either `id` or
    /// `origin_decision_id`).
    pub async fn active_decisions_at_stage(
        &self,
        iteration_id: IterationId,
        up_to_stage: Stage,
    ) -> StoreResult<Vec<Decision>> {
        let rows: Vec<DecisionRow> = sqlx::query_as(
            "SELECT d.id, d.iteration_id, d.stage, d.domain, d.title, d.rationale,
                    d.constraint_json, d.supersedes_decision_id, d.origin_decision_id,
                    d.committed_at
             FROM decisions d
             WHERE d.iteration_id = ?1
               AND d.stage <= ?2
               AND NOT EXISTS (
                   SELECT 1
                   FROM decisions s
                   WHERE s.iteration_id = ?1
                     AND s.stage <= ?2
                     AND (
                         s.supersedes_decision_id = d.id
                         OR (
                             d.origin_decision_id IS NOT NULL
                             AND s.supersedes_decision_id = d.origin_decision_id
                         )
                     )
               )
             ORDER BY d.stage ASC, d.committed_at ASC, d.id ASC",
        )
        .bind(iteration_id.to_string())
        .bind(up_to_stage.as_i64())
        .fetch_all(&self.pool)
        .await?;

        let parsed = rows
            .into_iter()
            .map(TryInto::try_into)
            .collect::<StoreResult<Vec<Decision>>>()?;

        Ok(filter_active_decisions(&parsed))
    }

    /// Returns all currently active (non-superseded) [`Decision`]s across all stages of `iteration_id`.
    pub async fn active_decisions_for_iteration(
        &self,
        iteration_id: IterationId,
    ) -> StoreResult<Vec<Decision>> {
        self.active_decisions_at_stage(iteration_id, Stage::MasterPacket)
            .await
    }

    /// Resolves the chronological superseding chain connected to `decision_id` across iterations.
    ///
    /// Walks both upstream superseded ancestors (and prefix-copy origins) and downstream
    /// superseding replacements via recursive CTE, deduplicating pure branch-prefix copies
    /// by canonical decision ID (`origin_decision_id.unwrap_or(id)`).
    pub async fn decision_superseding_chain(
        &self,
        decision_id: DecisionId,
    ) -> StoreResult<Vec<Decision>> {
        let rows: Vec<DecisionRow> = sqlx::query_as(
            "WITH RECURSIVE
             seed AS (
                 SELECT id, iteration_id, stage, domain, title, rationale, constraint_json,
                        supersedes_decision_id, origin_decision_id, committed_at
                 FROM decisions
                 WHERE id = ?1
             ),
             ancestors AS (
                 SELECT p.id, p.iteration_id, p.stage, p.domain, p.title, p.rationale,
                        p.constraint_json, p.supersedes_decision_id, p.origin_decision_id,
                        p.committed_at
                 FROM decisions p
                 JOIN seed s ON p.id = s.supersedes_decision_id OR p.id = s.origin_decision_id
                 UNION
                 SELECT p.id, p.iteration_id, p.stage, p.domain, p.title, p.rationale,
                        p.constraint_json, p.supersedes_decision_id, p.origin_decision_id,
                        p.committed_at
                 FROM decisions p
                 JOIN ancestors a ON p.id = a.supersedes_decision_id OR p.id = a.origin_decision_id
             ),
             descendants AS (
                 SELECT c.id, c.iteration_id, c.stage, c.domain, c.title, c.rationale,
                        c.constraint_json, c.supersedes_decision_id, c.origin_decision_id,
                        c.committed_at
                 FROM decisions c
                 JOIN seed s ON c.supersedes_decision_id = s.id
                     OR c.origin_decision_id = s.id
                     OR (s.origin_decision_id IS NOT NULL AND c.supersedes_decision_id = s.origin_decision_id)
                 UNION
                 SELECT c.id, c.iteration_id, c.stage, c.domain, c.title, c.rationale,
                        c.constraint_json, c.supersedes_decision_id, c.origin_decision_id,
                        c.committed_at
                 FROM decisions c
                 JOIN descendants d ON c.supersedes_decision_id = d.id
                     OR c.origin_decision_id = d.id
                     OR (d.origin_decision_id IS NOT NULL AND c.supersedes_decision_id = d.origin_decision_id)
             ),
             combined AS (
                 SELECT * FROM ancestors
                 UNION
                 SELECT * FROM seed
                 UNION
                 SELECT * FROM descendants
             )
             SELECT id, iteration_id, stage, domain, title, rationale, constraint_json,
                    supersedes_decision_id, origin_decision_id, committed_at
             FROM combined
             ORDER BY committed_at ASC, CASE WHEN origin_decision_id IS NULL THEN 0 ELSE 1 END ASC, id ASC",
        )
        .bind(decision_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        if rows.is_empty() {
            return Err(StoreError::NotFound {
                entity: "decision",
                id: decision_id.to_string(),
            });
        }

        let mut seen_canonical: HashSet<DecisionId> = HashSet::with_capacity(rows.len());
        let mut chain = Vec::with_capacity(rows.len());
        for row in rows {
            let decision: Decision = row.try_into()?;
            if seen_canonical.insert(decision.canonical_id()) {
                chain.push(decision);
            }
        }

        Ok(chain)
    }

    // =========================================================================
    // Atomic Iteration Branching & Snapshot Diffing
    // =========================================================================

    /// Atomically freezes `parent_id` and branches a new child [`Iteration`] at `branch_stage`:
    ///
    /// 1. Validates `branch_stage <= parent.current_stage` via [`StageFsm::validate_branch`].
    /// 2. Freezes `parent_id` if not already frozen.
    /// 3. Inserts the child iteration (`status = InProgress`, `current_stage = branch_stage`).
    /// 4. Copies active (non-superseded) decisions from `parent_id` for stages `< branch_stage`
    ///    (preserving `origin_decision_id`).
    /// 5. Copies artifact metadata references for stages `< branch_stage` pointing to the exact
    ///    same `blake3_hash` values in `cas_blobs` (zero file duplication on disk).
    /// 6. Copies verification telemetry for those copied prefix artifacts, preserving
    ///    `artifact_blake3_hash`.
    /// 7. Sets `projects.active_iteration_id` to the newly created child iteration.
    pub async fn branch_iteration(
        &self,
        parent_id: IterationId,
        branch_stage: Stage,
        new_version_tag: impl Into<String>,
    ) -> StoreResult<Iteration> {
        let mut tx = self.pool.begin().await?;
        let parent_id_str = parent_id.to_string();

        let parent_row: Option<IterationRow> = sqlx::query_as(
            "SELECT id, project_id, parent_iteration_id, branch_stage, version_tag,
                    current_stage, status, created_at, frozen_at
             FROM iterations WHERE id = ?1",
        )
        .bind(&parent_id_str)
        .fetch_optional(&mut *tx)
        .await?;

        let parent: Iteration = match parent_row {
            Some(r) => r.try_into()?,
            None => {
                return Err(StoreError::NotFound {
                    entity: "iteration",
                    id: parent_id_str,
                });
            }
        };

        StageFsm::validate_branch(&parent, branch_stage)?;

        let now = Utc::now();
        let now_str = encode_ts(now);

        if parent.status != IterationStatus::Frozen {
            sqlx::query("UPDATE iterations SET status = 'frozen', frozen_at = ?1 WHERE id = ?2")
                .bind(&now_str)
                .bind(&parent_id_str)
                .execute(&mut *tx)
                .await?;
        }

        let child = Iteration {
            id: IterationId::new(),
            project_id: parent.project_id,
            parent_iteration_id: Some(parent.id),
            branch_stage: Some(branch_stage),
            version_tag: new_version_tag.into(),
            current_stage: branch_stage,
            status: IterationStatus::InProgress,
            created_at: now,
            frozen_at: None,
        };
        let child_id_str = child.id.to_string();

        sqlx::query(
            "INSERT INTO iterations (
                id, project_id, parent_iteration_id, branch_stage, version_tag,
                current_stage, status, created_at, frozen_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
        )
        .bind(&child_id_str)
        .bind(child.project_id.to_string())
        .bind(&parent_id_str)
        .bind(branch_stage.as_i64())
        .bind(&child.version_tag)
        .bind(child.current_stage.as_i64())
        .bind(child.status.as_str())
        .bind(&now_str)
        .execute(&mut *tx)
        .await?;

        // Copy active prefix decisions (`stage < branch_stage`).
        let prefix_decision_rows: Vec<DecisionRow> = sqlx::query_as(
            "SELECT id, iteration_id, stage, domain, title, rationale, constraint_json,
                    supersedes_decision_id, origin_decision_id, committed_at
             FROM decisions
             WHERE iteration_id = ?1 AND stage < ?2
             ORDER BY stage ASC, committed_at ASC, id ASC",
        )
        .bind(&parent_id_str)
        .bind(branch_stage.as_i64())
        .fetch_all(&mut *tx)
        .await?;

        let prefix_decisions = prefix_decision_rows
            .into_iter()
            .map(TryInto::try_into)
            .collect::<StoreResult<Vec<Decision>>>()?;
        let active_prefix_decisions = filter_active_decisions(&prefix_decisions);

        for d in active_prefix_decisions {
            let copied_id = DecisionId::new();
            let origin_id = d.canonical_id();
            let constraint_str = serde_json::to_string(&d.constraint_json)?;

            sqlx::query(
                "INSERT INTO decisions (
                    id, iteration_id, stage, domain, title, rationale,
                    constraint_json, supersedes_decision_id, origin_decision_id, committed_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )
            .bind(copied_id.to_string())
            .bind(&child_id_str)
            .bind(d.stage.as_i64())
            .bind(d.domain.as_str())
            .bind(&d.title)
            .bind(&d.rationale)
            .bind(constraint_str)
            .bind(d.supersedes_decision_id.map(|id| id.to_string()))
            .bind(origin_id.to_string())
            .bind(encode_ts(d.committed_at))
            .execute(&mut *tx)
            .await?;
        }

        // Copy prefix artifact metadata references (`stage < branch_stage`) without touching CAS disk files.
        let prefix_artifact_rows: Vec<ArtifactRow> = sqlx::query_as(
            "SELECT a.id, a.iteration_id, a.stage, a.domain, a.kind, a.logical_name,
                    a.blake3_hash, cb.size_bytes AS size_bytes, a.file_path, a.metadata_json,
                    a.origin_artifact_id, a.created_at
             FROM artifacts a
             JOIN cas_blobs cb ON cb.blake3_hash = a.blake3_hash
             WHERE a.iteration_id = ?1 AND a.stage < ?2
             ORDER BY a.stage ASC, a.created_at ASC, a.id ASC",
        )
        .bind(&parent_id_str)
        .bind(branch_stage.as_i64())
        .fetch_all(&mut *tx)
        .await?;

        let prefix_artifacts = prefix_artifact_rows
            .into_iter()
            .map(TryInto::try_into)
            .collect::<StoreResult<Vec<Artifact>>>()?;

        let mut artifact_id_map: HashMap<ArtifactId, ArtifactId> =
            HashMap::with_capacity(prefix_artifacts.len());

        for a in prefix_artifacts {
            let copied_art_id = ArtifactId::new();
            let origin_art_id = a.canonical_id();
            let metadata_str = serde_json::to_string(&a.metadata_json)?;

            sqlx::query(
                "INSERT INTO artifacts (
                    id, iteration_id, stage, domain, kind, logical_name,
                    blake3_hash, file_path, metadata_json, origin_artifact_id, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )
            .bind(copied_art_id.to_string())
            .bind(&child_id_str)
            .bind(a.stage.as_i64())
            .bind(a.domain.as_str())
            .bind(a.kind.as_str())
            .bind(&a.logical_name)
            .bind(a.blake3_hash.as_str())
            .bind(&a.file_path)
            .bind(metadata_str)
            .bind(origin_art_id.to_string())
            .bind(encode_ts(a.created_at))
            .execute(&mut *tx)
            .await?;

            artifact_id_map.insert(a.id, copied_art_id);
        }

        // Copy verifications attached to unchanged prefix artifacts (`stage < branch_stage`),
        // preserving `artifact_blake3_hash`.
        let prefix_verification_rows: Vec<VerificationRow> = sqlx::query_as(
            "SELECT v.id, v.artifact_id, v.artifact_blake3_hash, v.tier, v.status,
                    v.passed, v.metrics_json, v.report_md, v.executed_at
             FROM verifications v
             JOIN artifacts a ON a.id = v.artifact_id
             WHERE a.iteration_id = ?1 AND a.stage < ?2
             ORDER BY v.executed_at ASC, v.id ASC",
        )
        .bind(&parent_id_str)
        .bind(branch_stage.as_i64())
        .fetch_all(&mut *tx)
        .await?;

        let prefix_verifications = prefix_verification_rows
            .into_iter()
            .map(TryInto::try_into)
            .collect::<StoreResult<Vec<Verification>>>()?;

        for v in prefix_verifications {
            let Some(&copied_artifact_id) = artifact_id_map.get(&v.artifact_id) else {
                continue;
            };
            let copied_ver_id = VerificationId::new();
            let metrics_str = serde_json::to_string(&v.metrics_json)?;

            sqlx::query(
                "INSERT INTO verifications (
                    id, artifact_id, artifact_blake3_hash, tier, status,
                    passed, metrics_json, report_md, executed_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .bind(copied_ver_id.to_string())
            .bind(copied_artifact_id.to_string())
            .bind(v.artifact_blake3_hash.as_str())
            .bind(v.tier.as_str())
            .bind(v.status.as_str())
            .bind(i64::from(v.passed))
            .bind(metrics_str)
            .bind(&v.report_md)
            .bind(encode_ts(v.executed_at))
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query("UPDATE projects SET active_iteration_id = ?1, updated_at = ?2 WHERE id = ?3")
            .bind(&child_id_str)
            .bind(&now_str)
            .bind(child.project_id.to_string())
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;
        Ok(child)
    }

    /// Loads a full [`IterationSnapshot`] (iteration metadata, decisions, artifacts, verifications).
    pub async fn load_iteration_snapshot(
        &self,
        iteration_id: IterationId,
    ) -> StoreResult<IterationSnapshot> {
        let iteration = self.get_iteration(iteration_id).await?;
        let decisions = self.list_all_decisions_for_iteration(iteration_id).await?;
        let artifacts = self.list_artifacts_for_iteration(iteration_id, None).await?;
        let verifications = self
            .list_verifications_for_iteration(iteration_id, None)
            .await?;

        Ok(IterationSnapshot {
            iteration,
            decisions,
            artifacts,
            verifications,
        })
    }

    /// Loads snapshots for `base_id` and `target_id` and computes their [`IterationDiff`].
    pub async fn diff_iterations(
        &self,
        base_id: IterationId,
        target_id: IterationId,
    ) -> StoreResult<IterationDiff> {
        let base = self.load_iteration_snapshot(base_id).await?;
        let target = self.load_iteration_snapshot(target_id).await?;
        Ok(IterationDiff::compute(&base, &target))
    }
}
