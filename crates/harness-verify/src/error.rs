//! Error types for the verification engine and the laptop-safe `ResourceScheduler`.

use uuid::Uuid;

/// Top-level error surfaced by verification engine components.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    /// A Tier 2 resource-scheduling failure.
    #[error(transparent)]
    Scheduler(#[from] SchedulerError),
    /// Caller-supplied mesh or geometry input is malformed.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The caller cancelled a Tier 1 geometry check.
    #[error("geometry check was cancelled")]
    Cancelled,
    /// A blocking geometry task could not be joined (panic or runtime shutdown).
    #[error("blocking geometry task failed: {0}")]
    BlockingTaskJoin(String),
    /// An MCP transport, protocol, or supervision failure occurred.
    #[error("MCP tier 2 bridge failure: {0}")]
    Mcp(String),
    /// The solver returned a structured failure payload or a malformed success payload.
    #[error("solver failed [{code}]: {message}")]
    SolverFailed { code: String, message: String },
    /// Staged output violated the trusted staging-directory contract.
    #[error("staging directory violation: {0}")]
    StagingViolation(String),
    /// A solver-produced scalar overlay was malformed or inconsistent with the expected mesh.
    #[error("invalid scalar field: {0}")]
    ScalarFieldInvalid(String),
    /// Persistence through `StageStorePort` failed.
    #[error("tier 2 store failure: {0}")]
    Store(String),
    /// A human engineering waiver was malformed or incomplete.
    #[error("invalid engineering waiver: {0}")]
    InvalidWaiver(String),
    /// The Stage 5 semantic LLM audit failed or returned schema-invalid JSON.
    #[error("Stage 5 semantic audit failed: {0}")]
    LlmAuditFailed(String),
    /// The CrossDomainIcdV2 or a supporting Stage 4 artifact was malformed.
    #[error("invalid Stage 5 ICD/artifact input: {0}")]
    IcdParse(String),
}

/// Errors raised while validating limits or acquiring a Tier 2 solver slot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SchedulerError {
    /// A long-running Tier 2 job was requested without explicit human confirmation.
    #[error("Tier 2 job `{label}` ({job_id}) requires explicit human confirmation")]
    HumanConfirmationRequired { job_id: Uuid, label: String },
    /// Supplied resource limits are outside their valid range.
    #[error("invalid resource limits: {0}")]
    InvalidLimits(String),
    /// The caller cancelled the job while it was queued or draining local inference.
    #[error("Tier 2 job {job_id} was cancelled")]
    Cancelled { job_id: Uuid },
    /// Local LLM inference did not drain within the configured timeout.
    #[error(
        "timed out after {timeout_ms}ms draining local LLM inference for Tier 2 job {job_id}"
    )]
    LlmDrainTimeout { job_id: Uuid, timeout_ms: u64 },
    /// The scheduler's semaphore was closed and can no longer hand out permits.
    #[error("resource scheduler is closed")]
    SchedulerClosed,
}
