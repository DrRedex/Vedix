-- Migration 0001_initial_schema.sql
-- Core relational schema, indexes, and DB-level immutability triggers for harness-store.

-- 1. Content-Addressed Store blob index (strictly append-only / immutable)
CREATE TABLE cas_blobs (
    blake3_hash TEXT PRIMARY KEY NOT NULL CHECK (length(blake3_hash) = 64),
    size_bytes  INTEGER NOT NULL CHECK (size_bytes >= 0),
    rel_path    TEXT NOT NULL UNIQUE,
    mime_type   TEXT,
    created_at  TEXT NOT NULL
);

-- 2. Top-level workspace containers
CREATE TABLE projects (
    id                  TEXT PRIMARY KEY NOT NULL,
    name                TEXT NOT NULL,
    description         TEXT NOT NULL DEFAULT '',
    active_iteration_id TEXT REFERENCES iterations(id) ON DELETE SET NULL,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);

-- 3. Immutable snapshot lineage tree
CREATE TABLE iterations (
    id                  TEXT PRIMARY KEY NOT NULL,
    project_id          TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
    parent_iteration_id TEXT REFERENCES iterations(id) ON DELETE RESTRICT,
    branch_stage        INTEGER CHECK (branch_stage IS NULL OR (branch_stage >= 0 AND branch_stage <= 6)),
    version_tag         TEXT NOT NULL,
    current_stage       INTEGER NOT NULL DEFAULT 0 CHECK (current_stage >= 0 AND current_stage <= 6),
    status              TEXT NOT NULL CHECK (status IN ('in_progress', 'verified', 'frozen')),
    created_at          TEXT NOT NULL,
    frozen_at           TEXT,
    UNIQUE (project_id, version_tag),
    CHECK (
        (parent_iteration_id IS NULL AND branch_stage IS NULL)
        OR (parent_iteration_id IS NOT NULL AND branch_stage IS NOT NULL)
    ),
    CHECK (
        (status = 'frozen' AND frozen_at IS NOT NULL)
        OR (status != 'frozen' AND frozen_at IS NULL)
    )
);

-- 4. Explicit Decision Ledger (append-only)
CREATE TABLE decisions (
    id                     TEXT PRIMARY KEY NOT NULL,
    iteration_id           TEXT NOT NULL REFERENCES iterations(id) ON DELETE RESTRICT,
    stage                  INTEGER NOT NULL CHECK (stage >= 0 AND stage <= 6),
    domain                 TEXT NOT NULL CHECK (domain IN ('system', 'mechanical', 'pcb', 'software')),
    title                  TEXT NOT NULL,
    rationale              TEXT NOT NULL,
    constraint_json        TEXT NOT NULL DEFAULT '{}',
    supersedes_decision_id TEXT REFERENCES decisions(id) ON DELETE RESTRICT,
    origin_decision_id     TEXT REFERENCES decisions(id) ON DELETE RESTRICT,
    committed_at           TEXT NOT NULL
);

-- 5. Stage/domain conversational threads
CREATE TABLE threads (
    id           TEXT PRIMARY KEY NOT NULL,
    iteration_id TEXT NOT NULL REFERENCES iterations(id) ON DELETE RESTRICT,
    stage        INTEGER NOT NULL CHECK (stage >= 0 AND stage <= 6),
    domain       TEXT NOT NULL CHECK (domain IN ('system', 'mechanical', 'pcb', 'software')),
    title        TEXT NOT NULL,
    status       TEXT NOT NULL CHECK (status IN ('open', 'awaiting_approval', 'approved', 'archived')),
    created_at   TEXT NOT NULL,
    updated_at   TEXT NOT NULL
);

-- 6. Auditable chat and tool-call messages (append-only)
CREATE TABLE messages (
    id               TEXT PRIMARY KEY NOT NULL,
    thread_id        TEXT NOT NULL REFERENCES threads(id) ON DELETE RESTRICT,
    role             TEXT NOT NULL CHECK (role IN ('system', 'user', 'assistant', 'tool')),
    content          TEXT NOT NULL,
    model_id         TEXT,
    token_usage_json TEXT,
    tool_calls_json  TEXT,
    created_at       TEXT NOT NULL
);

-- 7. Content-addressed artifact references (immutable records)
CREATE TABLE artifacts (
    id                 TEXT PRIMARY KEY NOT NULL,
    iteration_id       TEXT NOT NULL REFERENCES iterations(id) ON DELETE RESTRICT,
    stage              INTEGER NOT NULL CHECK (stage >= 0 AND stage <= 6),
    domain             TEXT NOT NULL CHECK (domain IN ('system', 'mechanical', 'pcb', 'software')),
    kind               TEXT NOT NULL,
    logical_name       TEXT NOT NULL,
    blake3_hash        TEXT NOT NULL REFERENCES cas_blobs(blake3_hash) ON DELETE RESTRICT,
    file_path          TEXT NOT NULL,
    metadata_json      TEXT NOT NULL DEFAULT '{}',
    origin_artifact_id TEXT REFERENCES artifacts(id) ON DELETE RESTRICT,
    created_at         TEXT NOT NULL
);

-- 8. Structured pass/warning/fail verification telemetry tied to exact artifact hashes
CREATE TABLE verifications (
    id                   TEXT PRIMARY KEY NOT NULL,
    artifact_id          TEXT NOT NULL REFERENCES artifacts(id) ON DELETE RESTRICT,
    artifact_blake3_hash TEXT NOT NULL REFERENCES cas_blobs(blake3_hash) ON DELETE RESTRICT,
    tier                 TEXT NOT NULL CHECK (tier IN ('heuristic', 'solver', 'llm_grade')),
    status               TEXT NOT NULL CHECK (status IN ('passed', 'warning', 'failed')),
    passed               INTEGER NOT NULL CHECK (passed IN (0, 1)),
    metrics_json         TEXT NOT NULL DEFAULT '{}',
    report_md            TEXT NOT NULL DEFAULT '',
    executed_at          TEXT NOT NULL,
    CHECK ((status = 'failed' AND passed = 0) OR (status != 'failed' AND passed = 1))
);

-- ============================================================================
-- Indexes
-- ============================================================================
CREATE INDEX idx_iterations_project_parent ON iterations(project_id, parent_iteration_id);
CREATE INDEX idx_decisions_iter_stage      ON decisions(iteration_id, stage, committed_at);
CREATE INDEX idx_decisions_supersedes      ON decisions(supersedes_decision_id);
CREATE INDEX idx_decisions_origin          ON decisions(origin_decision_id);
CREATE INDEX idx_threads_iter_stage        ON threads(iteration_id, stage, domain);
CREATE INDEX idx_messages_thread_created   ON messages(thread_id, created_at);
CREATE INDEX idx_artifacts_iter_stage_dom  ON artifacts(iteration_id, stage, domain);
CREATE INDEX idx_artifacts_blake3          ON artifacts(blake3_hash);
CREATE INDEX idx_verifications_artifact    ON verifications(artifact_id, executed_at);
CREATE INDEX idx_verifications_blake3      ON verifications(artifact_blake3_hash);

-- ============================================================================
-- Immutability Triggers (DB-level enforcement of Hard Invariants)
-- ============================================================================

-- 1. CAS blobs are strictly immutable once stored
CREATE TRIGGER trg_cas_blobs_no_update
BEFORE UPDATE ON cas_blobs
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: cas_blobs are strictly immutable');
END;

CREATE TRIGGER trg_cas_blobs_no_delete
BEFORE DELETE ON cas_blobs
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: cas_blobs are strictly immutable and cannot be deleted');
END;

-- 2. Frozen iterations cannot be modified or deleted
CREATE TRIGGER trg_iterations_no_update_frozen
BEFORE UPDATE ON iterations
WHEN OLD.status = 'frozen'
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: frozen iteration is immutable');
END;

CREATE TRIGGER trg_iterations_no_delete_frozen
BEFORE DELETE ON iterations
WHEN OLD.status = 'frozen'
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: frozen iteration cannot be deleted');
END;

-- 3. Decisions are append-only ledger records and cannot be added to frozen iterations
CREATE TRIGGER trg_decisions_no_insert_frozen
BEFORE INSERT ON decisions
WHEN (SELECT status FROM iterations WHERE id = NEW.iteration_id) = 'frozen'
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: cannot insert decision into frozen iteration');
END;

CREATE TRIGGER trg_decisions_no_update
BEFORE UPDATE ON decisions
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: decisions are immutable; commit a superseding decision instead');
END;

CREATE TRIGGER trg_decisions_no_delete
BEFORE DELETE ON decisions
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: decisions are immutable ledger entries');
END;

-- 4. Threads cannot be created, updated, or deleted on frozen iterations
CREATE TRIGGER trg_threads_no_insert_frozen
BEFORE INSERT ON threads
WHEN (SELECT status FROM iterations WHERE id = NEW.iteration_id) = 'frozen'
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: cannot insert thread into frozen iteration');
END;

CREATE TRIGGER trg_threads_no_update_frozen
BEFORE UPDATE ON threads
WHEN (SELECT status FROM iterations WHERE id = OLD.iteration_id) = 'frozen'
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: cannot update thread on frozen iteration');
END;

CREATE TRIGGER trg_threads_no_delete_frozen
BEFORE DELETE ON threads
WHEN (SELECT status FROM iterations WHERE id = OLD.iteration_id) = 'frozen'
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: cannot delete thread on frozen iteration');
END;

-- 5. Messages are strictly append-only and blocked on frozen iterations
CREATE TRIGGER trg_messages_no_insert_frozen
BEFORE INSERT ON messages
WHEN (
    SELECT i.status
    FROM iterations i
    JOIN threads t ON t.iteration_id = i.id
    WHERE t.id = NEW.thread_id
) = 'frozen'
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: cannot insert message into frozen iteration');
END;

CREATE TRIGGER trg_messages_no_update
BEFORE UPDATE ON messages
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: messages are immutable audit logs');
END;

CREATE TRIGGER trg_messages_no_delete
BEFORE DELETE ON messages
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: messages are immutable audit logs');
END;

-- 6. Artifacts are immutable snapshots and blocked on frozen iterations
CREATE TRIGGER trg_artifacts_no_insert_frozen
BEFORE INSERT ON artifacts
WHEN (SELECT status FROM iterations WHERE id = NEW.iteration_id) = 'frozen'
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: cannot insert artifact into frozen iteration');
END;

CREATE TRIGGER trg_artifacts_no_update
BEFORE UPDATE ON artifacts
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: artifacts are immutable; create a new artifact record instead');
END;

CREATE TRIGGER trg_artifacts_no_delete_frozen
BEFORE DELETE ON artifacts
WHEN (SELECT status FROM iterations WHERE id = OLD.iteration_id) = 'frozen'
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: cannot delete artifact on frozen iteration');
END;

-- 7. Verifications are immutable telemetry records and blocked on frozen iterations
CREATE TRIGGER trg_verifications_no_insert_frozen
BEFORE INSERT ON verifications
WHEN (
    SELECT i.status
    FROM iterations i
    JOIN artifacts a ON a.iteration_id = i.id
    WHERE a.id = NEW.artifact_id
) = 'frozen'
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: cannot insert verification into frozen iteration');
END;

CREATE TRIGGER trg_verifications_no_update
BEFORE UPDATE ON verifications
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: verifications are immutable telemetry records');
END;

CREATE TRIGGER trg_verifications_no_delete
BEFORE DELETE ON verifications
BEGIN
    SELECT RAISE(ABORT, 'IMMUTABLE_VIOLATION: verifications are immutable telemetry records');
END;
