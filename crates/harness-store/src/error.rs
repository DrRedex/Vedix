//! Unified error type for `harness-store` SQLite persistence, FSM validation, and BLAKE3 CAS.

use harness_core::{Blake3Hash, FsmError, IdError, ModelParseError};

/// Result alias for `harness-store` operations.
pub type StoreResult<T> = Result<T, StoreError>;

/// Errors returned by [`crate::HarnessStore`] and [`crate::CasStore`].
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("immutability invariant violated: {0}")]
    ImmutableViolation(String),

    #[error("record not found ({entity} `{id}`)")]
    NotFound {
        entity: &'static str,
        id: String,
    },

    #[error("CAS integrity mismatch for blob `{expected}` (computed `{actual}`)")]
    CasIntegrityMismatch {
        expected: Blake3Hash,
        actual: Blake3Hash,
    },

    #[error("FSM transition rejected: {0}")]
    Fsm(#[from] FsmError),

    #[error("database error: {0}")]
    Database(sqlx::Error),

    #[error("database migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("invalid identifier: {0}")]
    Id(#[from] IdError),

    #[error("invalid domain enum value in database: {0}")]
    ModelParse(#[from] ModelParseError),

    #[error("invalid RFC3339 timestamp in database: {0}")]
    TimestampParse(#[from] chrono::ParseError),

    #[error("stored data corruption: {0}")]
    DataCorruption(String),
}

impl From<sqlx::Error> for StoreError {
    fn from(err: sqlx::Error) -> Self {
        if let sqlx::Error::Database(ref db_err) = err {
            let msg = db_err.message();
            if msg.contains("IMMUTABLE_VIOLATION") {
                return Self::ImmutableViolation(msg.to_owned());
            }
        }
        Self::Database(err)
    }
}
