//! Error types for the hybrid local/cloud LLM router and provider adapters.

use harness_core::IterationId;

/// Result alias for `harness-llm` operations.
pub type LlmResult<T> = Result<T, LlmError>;

/// Structured errors returned by LLM configuration, routing, providers, and validation.
#[derive(Debug, Clone, thiserror::Error)]
pub enum LlmError {
    #[error("LLM configuration error: {0}")]
    Config(String),

    #[error("credential resolution error: {0}")]
    Secret(String),

    #[error("unknown LLM provider `{0}`")]
    UnknownProvider(String),

    #[error("unknown LLM model profile `{0}`")]
    UnknownProfile(String),

    #[error("local LLM inference is currently paused{}", reason_suffix(.reason))]
    LocalInferencePaused { reason: Option<String> },

    #[error("timed out after {waited_ms}ms waiting for local LLM inference to resume{}", reason_suffix(.reason))]
    LocalPauseWaitTimeout {
        waited_ms: u64,
        reason: Option<String>,
    },

    #[error(
        "iteration {iteration_id} exceeded hard USD budget (${spent_usd:.4} >= ${limit_usd:.4})"
    )]
    BudgetExceeded {
        iteration_id: IterationId,
        spent_usd: f64,
        limit_usd: f64,
    },

    #[error("provider `{provider}` returned HTTP {status}: {body}")]
    HttpStatus {
        provider: String,
        status: u16,
        body: String,
    },

    #[error("network error communicating with provider `{provider}`: {message}")]
    Network { provider: String, message: String },

    #[error("stream decoding error from provider `{provider}`: {message}")]
    StreamDecode { provider: String, message: String },

    #[error("protocol error from provider `{provider}`: {message}")]
    ProviderProtocol { provider: String, message: String },

    #[error("invalid JSON schema supplied for structured output: {0}")]
    InvalidSchema(String),

    #[error("failed to parse structured JSON output: {message}")]
    StructuredOutputParse { raw_output: String, message: String },

    #[error("structured output failed validation against schema `{schema_name}`: {}", errors.join("; "))]
    SchemaValidation {
        schema_name: String,
        errors: Vec<String>,
        raw_output: String,
    },

    #[error("LLM request timed out after {timeout_ms}ms")]
    Timeout { timeout_ms: u64 },

    #[error("LLM request cancelled")]
    Cancelled,
}

fn reason_suffix(reason: &Option<String>) -> String {
    match reason {
        Some(r) if !r.trim().is_empty() => format!(" ({r})"),
        _ => String::new(),
    }
}
