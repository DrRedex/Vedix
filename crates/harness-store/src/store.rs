//! SQLite (WAL mode) connection pool management and core entity CRUD operations.

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use chrono::Utc;
use harness_core::{
    Artifact, ArtifactId, Blake3Hash, Domain, Iteration, IterationId, IterationStatus, Message,
    MessageId, Project, ProjectId, Stage, StageFsm, StageGateContext, Thread, ThreadId,
    ThreadStatus, TransitionOutcome, Verification, VerificationId,
};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};

use crate::cas::{CasBlobRecord, CasStore};
use crate::error::{StoreError, StoreResult};
use crate::params::{NewArtifactBytes, NewCasArtifact, NewMessage, NewVerification};
use crate::rows::{
    encode_ts, ArtifactRow, CasBlobRow, DecisionRow, IterationRow, MessageRow, ProjectRow,
    ThreadRow, VerificationRow,
};

/// Async-safe persistence engine combining SQLite (WAL mode) and a BLAKE3 Content-Addressed Store.
#[derive(Debug, Clone)]
pub struct HarnessStore {
    pub(crate) pool: SqlitePool,
    pub(crate) cas: CasStore,
}

impl HarnessStore {
    /// Opens (or creates) a persistent SQLite WAL database at `db_path`, runs migrations,
    /// and initializes the BLAKE3 CAS directory at `cas_root`.
    pub async fn open(
        db_path: impl AsRef<Path>,
        cas_root: impl AsRef<Path>,
    ) -> StoreResult<Self> {
        if let Some(parent) = db_path.as_ref().parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await?;
            }
        }

        let opts = SqliteConnectOptions::new()
            .filename(db_path.as_ref())
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5));

        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(opts)
            .await?;

        sqlx::migrate!("./migrations").run(&pool).await?;
        let cas = CasStore::init(cas_root.as_ref()).await?;

        Ok(Self { pool, cas })
    }

    /// Opens an isolated single-connection in-memory SQLite database (with foreign keys and
    /// all migrations applied) paired with a filesystem CAS at `cas_root`.
    pub async fn open_in_memory(cas_root: impl AsRef<Path>) -> StoreResult<Self> {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")?
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));

        // Pin to 1 persistent connection so the in-memory database lives for the pool's lifetime.
        let pool = SqlitePoolOptions::new()
            .min_connections(1)
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(opts)
            .await?;

        sqlx::migrate!("./migrations").run(&pool).await?;
        let cas = CasStore::init(cas_root.as_ref()).await?;

        Ok(Self { pool, cas })
    }

    /// Underlying `sqlx` SQLite connection pool.
    #[must_use]
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Underlying BLAKE3 Content-Addressed Store.
    #[must_use]
    pub fn cas(&self) -> &CasStore {
        &self.cas
    }

    /// Gracefully closes the SQLite connection pool.
    pub async fn close(&self) {
        self.pool.close().await;
    }

    // =========================================================================
    // Projects
    // =========================================================================

    /// Creates a new [`Project`] with `active_iteration_id = None`.
    pub async fn create_project(
        &self,
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> StoreResult<Project> {
        let now = Utc::now();
        let now_str = encode_ts(now);
        let project = Project {
            id: ProjectId::new(),
            name: name.into(),
            description: description.into(),
            active_iteration_id: None,
            created_at: now,
            updated_at: now,
        };

        sqlx::query(
            "INSERT INTO projects (id, name, description, active_iteration_id, created_at, updated_at)
             VALUES (?1, ?2, ?3, NULL, ?4, ?5)",
        )
        .bind(project.id.to_string())
        .bind(&project.name)
        .bind(&project.description)
        .bind(&now_str)
        .bind(&now_str)
        .execute(&self.pool)
        .await?;

        Ok(project)
    }

    /// Atomically creates a [`Project`] alongside its initial root [`Iteration`] (at `Stage::Intake`)
    /// and sets `projects.active_iteration_id`.
    pub async fn create_project_with_root_iteration(
        &self,
        name: impl Into<String>,
        description: impl Into<String>,
        initial_version_tag: impl Into<String>,
    ) -> StoreResult<(Project, Iteration)> {
        let mut tx = self.pool.begin().await?;
        let now = Utc::now();
        let now_str = encode_ts(now);

        let project_id = ProjectId::new();
        let iteration_id = IterationId::new();
        let name = name.into();
        let description = description.into();
        let version_tag = initial_version_tag.into();

        sqlx::query(
            "INSERT INTO projects (id, name, description, active_iteration_id, created_at, updated_at)
             VALUES (?1, ?2, ?3, NULL, ?4, ?5)",
        )
        .bind(project_id.to_string())
        .bind(&name)
        .bind(&description)
        .bind(&now_str)
        .bind(&now_str)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO iterations (
                id, project_id, parent_iteration_id, branch_stage, version_tag,
                current_stage, status, created_at, frozen_at
             ) VALUES (?1, ?2, NULL, NULL, ?3, ?4, ?5, ?6, NULL)",
        )
        .bind(iteration_id.to_string())
        .bind(project_id.to_string())
        .bind(&version_tag)
        .bind(Stage::Intake.as_i64())
        .bind(IterationStatus::InProgress.as_str())
        .bind(&now_str)
        .execute(&mut *tx)
        .await?;

        sqlx::query("UPDATE projects SET active_iteration_id = ?1, updated_at = ?2 WHERE id = ?3")
            .bind(iteration_id.to_string())
            .bind(&now_str)
            .bind(project_id.to_string())
            .execute(&mut *tx)
            .await?;

        tx.commit().await?;

        let project = Project {
            id: project_id,
            name,
            description,
            active_iteration_id: Some(iteration_id),
            created_at: now,
            updated_at: now,
        };
        let iteration = Iteration {
            id: iteration_id,
            project_id,
            parent_iteration_id: None,
            branch_stage: None,
            version_tag,
            current_stage: Stage::Intake,
            status: IterationStatus::InProgress,
            created_at: now,
            frozen_at: None,
        };

        Ok((project, iteration))
    }

    /// Loads a [`Project`] by ID.
    pub async fn get_project(&self, id: ProjectId) -> StoreResult<Project> {
        let row: Option<ProjectRow> = sqlx::query_as(
            "SELECT id, name, description, active_iteration_id, created_at, updated_at
             FROM projects WHERE id = ?1",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(r) => r.try_into(),
            None => Err(StoreError::NotFound {
                entity: "project",
                id: id.to_string(),
            }),
        }
    }

    /// Lists all [`Project`]s ordered by creation time ascending.
    pub async fn list_projects(&self) -> StoreResult<Vec<Project>> {
        let rows: Vec<ProjectRow> = sqlx::query_as(
            "SELECT id, name, description, active_iteration_id, created_at, updated_at
             FROM projects ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// Updates `projects.active_iteration_id`.
    pub async fn set_active_iteration(
        &self,
        project_id: ProjectId,
        iteration_id: Option<IterationId>,
    ) -> StoreResult<Project> {
        let now_str = encode_ts(Utc::now());
        let res = sqlx::query(
            "UPDATE projects SET active_iteration_id = ?1, updated_at = ?2 WHERE id = ?3",
        )
        .bind(iteration_id.map(|i| i.to_string()))
        .bind(&now_str)
        .bind(project_id.to_string())
        .execute(&self.pool)
        .await?;

        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound {
                entity: "project",
                id: project_id.to_string(),
            });
        }

        self.get_project(project_id).await
    }

    // =========================================================================
    // Iterations & FSM Advancement
    // =========================================================================

    /// Creates a root [`Iteration`] (`parent_iteration_id = None`, `branch_stage = None`) at Stage 0.
    pub async fn create_root_iteration(
        &self,
        project_id: ProjectId,
        version_tag: impl Into<String>,
    ) -> StoreResult<Iteration> {
        let now = Utc::now();
        let now_str = encode_ts(now);
        let iteration = Iteration {
            id: IterationId::new(),
            project_id,
            parent_iteration_id: None,
            branch_stage: None,
            version_tag: version_tag.into(),
            current_stage: Stage::Intake,
            status: IterationStatus::InProgress,
            created_at: now,
            frozen_at: None,
        };

        sqlx::query(
            "INSERT INTO iterations (
                id, project_id, parent_iteration_id, branch_stage, version_tag,
                current_stage, status, created_at, frozen_at
             ) VALUES (?1, ?2, NULL, NULL, ?3, ?4, ?5, ?6, NULL)",
        )
        .bind(iteration.id.to_string())
        .bind(iteration.project_id.to_string())
        .bind(&iteration.version_tag)
        .bind(iteration.current_stage.as_i64())
        .bind(iteration.status.as_str())
        .bind(&now_str)
        .execute(&self.pool)
        .await?;

        Ok(iteration)
    }

    /// Loads an [`Iteration`] by ID.
    pub async fn get_iteration(&self, id: IterationId) -> StoreResult<Iteration> {
        let row: Option<IterationRow> = sqlx::query_as(
            "SELECT id, project_id, parent_iteration_id, branch_stage, version_tag,
                    current_stage, status, created_at, frozen_at
             FROM iterations WHERE id = ?1",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(r) => r.try_into(),
            None => Err(StoreError::NotFound {
                entity: "iteration",
                id: id.to_string(),
            }),
        }
    }

    /// Lists all [`Iteration`]s belonging to `project_id` ordered by creation timestamp.
    pub async fn list_iterations_for_project(
        &self,
        project_id: ProjectId,
    ) -> StoreResult<Vec<Iteration>> {
        let rows: Vec<IterationRow> = sqlx::query_as(
            "SELECT id, project_id, parent_iteration_id, branch_stage, version_tag,
                    current_stage, status, created_at, frozen_at
             FROM iterations
             WHERE project_id = ?1
             ORDER BY created_at ASC, id ASC",
        )
        .bind(project_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// Explicitly freezes an [`Iteration`], permanently sealing it against further modifications.
    pub async fn freeze_iteration(&self, id: IterationId) -> StoreResult<Iteration> {
        let now_str = encode_ts(Utc::now());
        let res = sqlx::query("UPDATE iterations SET status = 'frozen', frozen_at = ?1 WHERE id = ?2")
            .bind(&now_str)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;

        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound {
                entity: "iteration",
                id: id.to_string(),
            });
        }

        self.get_iteration(id).await
    }

    /// Validates the current stage gate via [`StageFsm::validate_advance`] and atomically advances
    /// `current_stage` (or marks the iteration `Verified` after Stage 6).
    pub async fn advance_iteration_stage(
        &self,
        iteration_id: IterationId,
        required_domains: &[Domain],
    ) -> StoreResult<(Iteration, TransitionOutcome)> {
        let mut tx = self.pool.begin().await?;
        let iter_id_str = iteration_id.to_string();

        let iter_row: Option<IterationRow> = sqlx::query_as(
            "SELECT id, project_id, parent_iteration_id, branch_stage, version_tag,
                    current_stage, status, created_at, frozen_at
             FROM iterations WHERE id = ?1",
        )
        .bind(&iter_id_str)
        .fetch_optional(&mut *tx)
        .await?;

        let mut iter: Iteration = match iter_row {
            Some(r) => r.try_into()?,
            None => {
                return Err(StoreError::NotFound {
                    entity: "iteration",
                    id: iter_id_str,
                });
            }
        };

        let decision_rows: Vec<DecisionRow> = sqlx::query_as(
            "SELECT id, iteration_id, stage, domain, title, rationale, constraint_json,
                    supersedes_decision_id, origin_decision_id, committed_at
             FROM decisions
             WHERE iteration_id = ?1
             ORDER BY stage ASC, committed_at ASC, id ASC",
        )
        .bind(&iter_id_str)
        .fetch_all(&mut *tx)
        .await?;
        let stage_decisions = decision_rows
            .into_iter()
            .map(TryInto::try_into)
            .collect::<StoreResult<Vec<_>>>()?;

        let artifact_rows: Vec<ArtifactRow> = sqlx::query_as(
            "SELECT a.id, a.iteration_id, a.stage, a.domain, a.kind, a.logical_name,
                    a.blake3_hash, cb.size_bytes AS size_bytes, a.file_path, a.metadata_json,
                    a.origin_artifact_id, a.created_at
             FROM artifacts a
             JOIN cas_blobs cb ON cb.blake3_hash = a.blake3_hash
             WHERE a.iteration_id = ?1 AND a.stage = ?2
             ORDER BY a.created_at ASC, a.id ASC",
        )
        .bind(&iter_id_str)
        .bind(iter.current_stage.as_i64())
        .fetch_all(&mut *tx)
        .await?;
        let stage_artifacts = artifact_rows
            .into_iter()
            .map(TryInto::try_into)
            .collect::<StoreResult<Vec<_>>>()?;

        let verification_rows: Vec<VerificationRow> = sqlx::query_as(
            "SELECT v.id, v.artifact_id, v.artifact_blake3_hash, v.tier, v.status,
                    v.passed, v.metrics_json, v.report_md, v.executed_at
             FROM verifications v
             JOIN artifacts a ON a.id = v.artifact_id
             WHERE a.iteration_id = ?1 AND a.stage <= ?2
             ORDER BY v.executed_at ASC, v.id ASC",
        )
        .bind(&iter_id_str)
        .bind(iter.current_stage.as_i64())
        .fetch_all(&mut *tx)
        .await?;
        let stage_verifications = verification_rows
            .into_iter()
            .map(TryInto::try_into)
            .collect::<StoreResult<Vec<_>>>()?;

        let ctx = StageGateContext {
            stage_decisions,
            required_domains: required_domains.to_vec(),
            stage_artifacts,
            stage_verifications,
        };

        let outcome = StageFsm::validate_advance(&iter, None, &ctx)?;

        match outcome {
            TransitionOutcome::AdvanceTo(next_stage) => {
                sqlx::query("UPDATE iterations SET current_stage = ?1 WHERE id = ?2")
                    .bind(next_stage.as_i64())
                    .bind(&iter_id_str)
                    .execute(&mut *tx)
                    .await?;
                iter.current_stage = next_stage;
            }
            TransitionOutcome::CompleteIteration => {
                sqlx::query("UPDATE iterations SET status = ?1 WHERE id = ?2")
                    .bind(IterationStatus::Verified.as_str())
                    .bind(&iter_id_str)
                    .execute(&mut *tx)
                    .await?;
                iter.status = IterationStatus::Verified;
            }
            TransitionOutcome::AllowInPlace(_) | TransitionOutcome::RequiresBranch { .. } => {}
        }

        tx.commit().await?;
        Ok((iter, outcome))
    }

    // =========================================================================
    // Threads & Messages
    // =========================================================================

    /// Creates a new conversational [`Thread`] scoped to `(iteration_id, stage, domain)`.
    pub async fn create_thread(
        &self,
        iteration_id: IterationId,
        stage: Stage,
        domain: Domain,
        title: impl Into<String>,
    ) -> StoreResult<Thread> {
        let now = Utc::now();
        let now_str = encode_ts(now);
        let thread = Thread {
            id: ThreadId::new(),
            iteration_id,
            stage,
            domain,
            title: title.into(),
            status: ThreadStatus::Open,
            created_at: now,
            updated_at: now,
        };

        sqlx::query(
            "INSERT INTO threads (id, iteration_id, stage, domain, title, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .bind(thread.id.to_string())
        .bind(thread.iteration_id.to_string())
        .bind(thread.stage.as_i64())
        .bind(thread.domain.as_str())
        .bind(&thread.title)
        .bind(thread.status.as_str())
        .bind(&now_str)
        .bind(&now_str)
        .execute(&self.pool)
        .await?;

        Ok(thread)
    }

    /// Loads a [`Thread`] by ID.
    pub async fn get_thread(&self, id: ThreadId) -> StoreResult<Thread> {
        let row: Option<ThreadRow> = sqlx::query_as(
            "SELECT id, iteration_id, stage, domain, title, status, created_at, updated_at
             FROM threads WHERE id = ?1",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(r) => r.try_into(),
            None => Err(StoreError::NotFound {
                entity: "thread",
                id: id.to_string(),
            }),
        }
    }

    /// Lists [`Thread`]s for an iteration, optionally filtered by `stage`.
    pub async fn list_threads_for_iteration(
        &self,
        iteration_id: IterationId,
        stage: Option<Stage>,
    ) -> StoreResult<Vec<Thread>> {
        let rows: Vec<ThreadRow> = match stage {
            Some(st) => {
                sqlx::query_as(
                    "SELECT id, iteration_id, stage, domain, title, status, created_at, updated_at
                     FROM threads
                     WHERE iteration_id = ?1 AND stage = ?2
                     ORDER BY created_at ASC, id ASC",
                )
                .bind(iteration_id.to_string())
                .bind(st.as_i64())
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as(
                    "SELECT id, iteration_id, stage, domain, title, status, created_at, updated_at
                     FROM threads
                     WHERE iteration_id = ?1
                     ORDER BY stage ASC, created_at ASC, id ASC",
                )
                .bind(iteration_id.to_string())
                .fetch_all(&self.pool)
                .await?
            }
        };

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// Updates the status of a [`Thread`] (rejected by SQLite trigger if parent iteration is frozen).
    pub async fn update_thread_status(
        &self,
        id: ThreadId,
        status: ThreadStatus,
    ) -> StoreResult<Thread> {
        let now_str = encode_ts(Utc::now());
        let res = sqlx::query("UPDATE threads SET status = ?1, updated_at = ?2 WHERE id = ?3")
            .bind(status.as_str())
            .bind(&now_str)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;

        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound {
                entity: "thread",
                id: id.to_string(),
            });
        }

        self.get_thread(id).await
    }

    /// Appends an immutable [`Message`] to a [`Thread`].
    pub async fn append_message(&self, input: NewMessage) -> StoreResult<Message> {
        let now = Utc::now();
        let now_str = encode_ts(now);
        let token_usage_json = input
            .token_usage
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let tool_calls_json = input
            .tool_calls_json
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;

        let msg = Message {
            id: MessageId::new(),
            thread_id: input.thread_id,
            role: input.role,
            content: input.content,
            model_id: input.model_id,
            token_usage: input.token_usage,
            tool_calls_json: input.tool_calls_json,
            created_at: now,
        };

        sqlx::query(
            "INSERT INTO messages (
                id, thread_id, role, content, model_id, token_usage_json, tool_calls_json, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .bind(msg.id.to_string())
        .bind(msg.thread_id.to_string())
        .bind(msg.role.as_str())
        .bind(&msg.content)
        .bind(&msg.model_id)
        .bind(token_usage_json)
        .bind(tool_calls_json)
        .bind(&now_str)
        .execute(&self.pool)
        .await?;

        Ok(msg)
    }

    /// Lists all [`Message`]s in `thread_id` in chronological order.
    pub async fn list_messages_for_thread(&self, thread_id: ThreadId) -> StoreResult<Vec<Message>> {
        let rows: Vec<MessageRow> = sqlx::query_as(
            "SELECT id, thread_id, role, content, model_id, token_usage_json, tool_calls_json, created_at
             FROM messages
             WHERE thread_id = ?1
             ORDER BY created_at ASC, id ASC",
        )
        .bind(thread_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    // =========================================================================
    // CAS Blobs, Artifacts & Verifications
    // =========================================================================

    /// Writes `bytes` into the local BLAKE3 CAS and indexes the immutable blob in `cas_blobs`.
    pub async fn store_cas_bytes(
        &self,
        bytes: &[u8],
        mime_type: Option<&str>,
    ) -> StoreResult<CasBlobRecord> {
        let stored = self.cas.put_bytes(bytes).await?;
        self.upsert_cas_blob_index(
            &stored.blake3_hash,
            stored.size_bytes,
            &stored.rel_path,
            mime_type,
        )
        .await
    }

    /// Streams `source_path` into the BLAKE3 CAS and indexes the immutable blob in `cas_blobs`.
    pub async fn store_cas_file(
        &self,
        source_path: impl AsRef<Path>,
        mime_type: Option<&str>,
    ) -> StoreResult<CasBlobRecord> {
        let stored = self.cas.put_file(source_path).await?;
        self.upsert_cas_blob_index(
            &stored.blake3_hash,
            stored.size_bytes,
            &stored.rel_path,
            mime_type,
        )
        .await
    }

    /// Reads and integrity-checks raw blob bytes from the BLAKE3 CAS.
    pub async fn read_cas_bytes(&self, hash: &Blake3Hash) -> StoreResult<Vec<u8>> {
        self.cas.get_bytes(hash).await
    }

    /// Fetches a [`CasBlobRecord`] from `cas_blobs` by digest.
    pub async fn get_cas_blob_record(&self, hash: &Blake3Hash) -> StoreResult<CasBlobRecord> {
        let row: Option<CasBlobRow> = sqlx::query_as(
            "SELECT blake3_hash, size_bytes, rel_path, mime_type, created_at
             FROM cas_blobs WHERE blake3_hash = ?1",
        )
        .bind(hash.as_str())
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(r) => r.try_into(),
            None => Err(StoreError::NotFound {
                entity: "cas_blob",
                id: hash.to_string(),
            }),
        }
    }

    async fn upsert_cas_blob_index(
        &self,
        hash: &Blake3Hash,
        size_bytes: u64,
        rel_path: &str,
        mime_type: Option<&str>,
    ) -> StoreResult<CasBlobRecord> {
        let now_str = encode_ts(Utc::now());
        let size_i64 = i64::try_from(size_bytes).map_err(|_| {
            StoreError::DataCorruption(format!("CAS blob exceeds i64::MAX bytes: {size_bytes}"))
        })?;

        // `INSERT OR IGNORE` never triggers `BEFORE UPDATE` on existing immutable `cas_blobs` rows.
        sqlx::query(
            "INSERT OR IGNORE INTO cas_blobs (blake3_hash, size_bytes, rel_path, mime_type, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(hash.as_str())
        .bind(size_i64)
        .bind(rel_path)
        .bind(mime_type)
        .bind(&now_str)
        .execute(&self.pool)
        .await?;

        self.get_cas_blob_record(hash).await
    }

    /// Stores `input.bytes` in the BLAKE3 CAS and registers an immutable [`Artifact`] row.
    pub async fn store_artifact_bytes(&self, input: NewArtifactBytes) -> StoreResult<Artifact> {
        let blob = self
            .store_cas_bytes(&input.bytes, input.mime_type.as_deref())
            .await?;

        self.register_cas_artifact(NewCasArtifact {
            iteration_id: input.iteration_id,
            stage: input.stage,
            domain: input.domain,
            kind: input.kind,
            logical_name: input.logical_name,
            blake3_hash: blob.blake3_hash,
            file_path: input.file_path,
            metadata_json: input.metadata_json,
        })
        .await
    }

    /// Registers an [`Artifact`] row referencing an existing `blake3_hash` in `cas_blobs`
    /// without duplicating any files on disk.
    pub async fn register_cas_artifact(&self, input: NewCasArtifact) -> StoreResult<Artifact> {
        let blob = self.get_cas_blob_record(&input.blake3_hash).await?;
        let now = Utc::now();
        let now_str = encode_ts(now);
        let metadata_str = serde_json::to_string(&input.metadata_json)?;

        let artifact = Artifact {
            id: ArtifactId::new(),
            iteration_id: input.iteration_id,
            stage: input.stage,
            domain: input.domain,
            kind: input.kind,
            logical_name: input.logical_name,
            blake3_hash: input.blake3_hash,
            size_bytes: blob.size_bytes,
            file_path: input.file_path,
            metadata_json: input.metadata_json,
            origin_artifact_id: None,
            created_at: now,
        };

        sqlx::query(
            "INSERT INTO artifacts (
                id, iteration_id, stage, domain, kind, logical_name,
                blake3_hash, file_path, metadata_json, origin_artifact_id, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10)",
        )
        .bind(artifact.id.to_string())
        .bind(artifact.iteration_id.to_string())
        .bind(artifact.stage.as_i64())
        .bind(artifact.domain.as_str())
        .bind(artifact.kind.as_str())
        .bind(&artifact.logical_name)
        .bind(artifact.blake3_hash.as_str())
        .bind(&artifact.file_path)
        .bind(metadata_str)
        .bind(&now_str)
        .execute(&self.pool)
        .await?;

        Ok(artifact)
    }

    /// Loads an [`Artifact`] by ID.
    pub async fn get_artifact(&self, id: ArtifactId) -> StoreResult<Artifact> {
        let row: Option<ArtifactRow> = sqlx::query_as(
            "SELECT a.id, a.iteration_id, a.stage, a.domain, a.kind, a.logical_name,
                    a.blake3_hash, cb.size_bytes AS size_bytes, a.file_path, a.metadata_json,
                    a.origin_artifact_id, a.created_at
             FROM artifacts a
             JOIN cas_blobs cb ON cb.blake3_hash = a.blake3_hash
             WHERE a.id = ?1",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(r) => r.try_into(),
            None => Err(StoreError::NotFound {
                entity: "artifact",
                id: id.to_string(),
            }),
        }
    }

    /// Lists [`Artifact`]s for an iteration, optionally filtered by `stage`.
    pub async fn list_artifacts_for_iteration(
        &self,
        iteration_id: IterationId,
        stage: Option<Stage>,
    ) -> StoreResult<Vec<Artifact>> {
        let rows: Vec<ArtifactRow> = match stage {
            Some(st) => {
                sqlx::query_as(
                    "SELECT a.id, a.iteration_id, a.stage, a.domain, a.kind, a.logical_name,
                            a.blake3_hash, cb.size_bytes AS size_bytes, a.file_path, a.metadata_json,
                            a.origin_artifact_id, a.created_at
                     FROM artifacts a
                     JOIN cas_blobs cb ON cb.blake3_hash = a.blake3_hash
                     WHERE a.iteration_id = ?1 AND a.stage = ?2
                     ORDER BY a.created_at ASC, a.id ASC",
                )
                .bind(iteration_id.to_string())
                .bind(st.as_i64())
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as(
                    "SELECT a.id, a.iteration_id, a.stage, a.domain, a.kind, a.logical_name,
                            a.blake3_hash, cb.size_bytes AS size_bytes, a.file_path, a.metadata_json,
                            a.origin_artifact_id, a.created_at
                     FROM artifacts a
                     JOIN cas_blobs cb ON cb.blake3_hash = a.blake3_hash
                     WHERE a.iteration_id = ?1
                     ORDER BY a.stage ASC, a.created_at ASC, a.id ASC",
                )
                .bind(iteration_id.to_string())
                .fetch_all(&self.pool)
                .await?
            }
        };

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// Records an immutable [`Verification`] tied to `input.artifact_id` and its exact `blake3_hash`.
    pub async fn record_verification(&self, input: NewVerification) -> StoreResult<Verification> {
        let artifact = self.get_artifact(input.artifact_id).await?;
        let now = Utc::now();
        let now_str = encode_ts(now);
        let passed = input.status.is_passing();
        let metrics_str = serde_json::to_string(&input.metrics_json)?;

        let verification = Verification {
            id: VerificationId::new(),
            artifact_id: artifact.id,
            artifact_blake3_hash: artifact.blake3_hash,
            tier: input.tier,
            status: input.status,
            passed,
            metrics_json: input.metrics_json,
            report_md: input.report_md,
            executed_at: now,
        };

        sqlx::query(
            "INSERT INTO verifications (
                id, artifact_id, artifact_blake3_hash, tier, status,
                passed, metrics_json, report_md, executed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .bind(verification.id.to_string())
        .bind(verification.artifact_id.to_string())
        .bind(verification.artifact_blake3_hash.as_str())
        .bind(verification.tier.as_str())
        .bind(verification.status.as_str())
        .bind(i64::from(verification.passed))
        .bind(metrics_str)
        .bind(&verification.report_md)
        .bind(&now_str)
        .execute(&self.pool)
        .await?;

        Ok(verification)
    }

    /// Loads a [`Verification`] by ID.
    pub async fn get_verification(&self, id: VerificationId) -> StoreResult<Verification> {
        let row: Option<VerificationRow> = sqlx::query_as(
            "SELECT id, artifact_id, artifact_blake3_hash, tier, status,
                    passed, metrics_json, report_md, executed_at
             FROM verifications WHERE id = ?1",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        match row {
            Some(r) => r.try_into(),
            None => Err(StoreError::NotFound {
                entity: "verification",
                id: id.to_string(),
            }),
        }
    }

    /// Lists all [`Verification`]s attached to `artifact_id`.
    pub async fn list_verifications_for_artifact(
        &self,
        artifact_id: ArtifactId,
    ) -> StoreResult<Vec<Verification>> {
        let rows: Vec<VerificationRow> = sqlx::query_as(
            "SELECT id, artifact_id, artifact_blake3_hash, tier, status,
                    passed, metrics_json, report_md, executed_at
             FROM verifications
             WHERE artifact_id = ?1
             ORDER BY executed_at ASC, id ASC",
        )
        .bind(artifact_id.to_string())
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(TryInto::try_into).collect()
    }

    /// Lists all [`Verification`]s across an iteration, optionally filtered by artifact `stage`.
    pub async fn list_verifications_for_iteration(
        &self,
        iteration_id: IterationId,
        stage: Option<Stage>,
    ) -> StoreResult<Vec<Verification>> {
        let rows: Vec<VerificationRow> = match stage {
            Some(st) => {
                sqlx::query_as(
                    "SELECT v.id, v.artifact_id, v.artifact_blake3_hash, v.tier, v.status,
                            v.passed, v.metrics_json, v.report_md, v.executed_at
                     FROM verifications v
                     JOIN artifacts a ON a.id = v.artifact_id
                     WHERE a.iteration_id = ?1 AND a.stage = ?2
                     ORDER BY v.executed_at ASC, v.id ASC",
                )
                .bind(iteration_id.to_string())
                .bind(st.as_i64())
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as(
                    "SELECT v.id, v.artifact_id, v.artifact_blake3_hash, v.tier, v.status,
                            v.passed, v.metrics_json, v.report_md, v.executed_at
                     FROM verifications v
                     JOIN artifacts a ON a.id = v.artifact_id
                     WHERE a.iteration_id = ?1
                     ORDER BY a.stage ASC, v.executed_at ASC, v.id ASC",
                )
                .bind(iteration_id.to_string())
                .fetch_all(&self.pool)
                .await?
            }
        };

        rows.into_iter().map(TryInto::try_into).collect()
    }
}
