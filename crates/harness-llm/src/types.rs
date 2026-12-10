//! Provider-agnostic LLM request, response, streaming, and routing types.

use harness_core::{Domain, IterationId, MessageId, MessageRole, Stage, ThreadId, TokenUsage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::config::ProviderLocality;

/// Semantic workload class used alongside [`Stage`] to pick local vs. cloud models.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingTask {
    #[default]
    GeneralChat,
    ThreadTitle,
    LogSummarization,
    LedgerExtraction,
    LiteratureSynthesis,
    ParametricCodegen,
    IntegrationGrading,
}

/// Correlation and routing metadata passed to [`crate::LlmRouter`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingContext {
    pub iteration_id: Option<IterationId>,
    pub thread_id: Option<ThreadId>,
    pub message_id: Option<MessageId>,
    pub stage: Stage,
    pub domain: Domain,
    pub task: RoutingTask,
}

impl RoutingContext {
    #[must_use]
    pub fn for_stage(stage: Stage, domain: Domain, task: RoutingTask) -> Self {
        Self {
            iteration_id: None,
            thread_id: None,
            message_id: None,
            stage,
            domain,
            task,
        }
    }
}

/// Concrete routing resolution computed by [`crate::LlmRouter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedRoute {
    pub profile_name: String,
    pub provider_id: String,
    pub model_id: String,
    pub locality: ProviderLocality,
    pub fell_back_from_paused_local: bool,
}

/// Function/tool declaration exposed to an LLM provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters_schema: Value,
}

/// Tool call emitted by an assistant turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// Single conversational message sent to an LLM provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: MessageRole,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
}

impl ChatMessage {
    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::System,
            content: content.into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
        }
    }

    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::User,
            content: content.into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
        }
    }

    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Assistant,
            content: content.into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
        }
    }

    #[must_use]
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: MessageRole::Tool,
            content: content.into(),
            tool_call_id: Some(tool_call_id.into()),
            tool_calls: Vec::new(),
        }
    }
}

/// Output format constraint supplied to provider adapters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseFormat {
    #[default]
    Text,
    JsonObject,
    JsonSchema {
        name: String,
        schema: Value,
        #[serde(default = "default_strict")]
        strict: bool,
    },
}

const fn default_strict() -> bool {
    true
}

/// Caller-supplied completion request routed by [`crate::LlmRouter`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompletionRequest {
    #[serde(default)]
    pub system_prompt: Option<String>,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub response_format: ResponseFormat,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// Resolved request forwarded to a concrete [`crate::LlmClient`] adapter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderRequest {
    pub model: String,
    pub system_prompt: Option<String>,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDefinition>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub response_format: ResponseFormat,
    pub timeout_ms: u64,
    pub thread_id: Option<ThreadId>,
    pub message_id: Option<MessageId>,
}

/// Reason the provider stopped generating tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
    Other(String),
}

impl FinishReason {
    #[must_use]
    pub fn from_provider_str(s: &str) -> Self {
        match s {
            "stop" | "end_turn" | "STOP" | "stop_sequence" => Self::Stop,
            "length" | "max_tokens" | "MAX_TOKENS" => Self::Length,
            "tool_calls" | "tool_use" | "function_call" => Self::ToolCalls,
            "content_filter" | "SAFETY" | "RECITATION" => Self::ContentFilter,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// Assembled completion returned by a concrete [`crate::LlmClient`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionResponse {
    pub model_id: String,
    pub content: String,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: FinishReason,
    pub usage: TokenUsage,
    /// Exact JSON body transmitted to the provider (never includes secret headers).
    pub raw_request_json: String,
    /// Raw response body (or stream summary) returned by the provider.
    pub raw_response_json: Option<String>,
}

/// High-level completion result returned by [`crate::LlmRouter`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutedCompletion {
    pub request_id: Uuid,
    pub route: ResolvedRoute,
    pub response: CompletionResponse,
    pub duration_ms: u64,
}

/// Incremental streaming event delivered via `tokio::sync::mpsc::Sender<StreamEvent>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StreamEvent {
    /// Text token chunk compatible with `harness_gui::TokenDelta`.
    TextDelta {
        thread_id: Option<ThreadId>,
        message_id: Option<MessageId>,
        chunk: String,
    },
    /// Optional reasoning/thinking token chunk.
    ReasoningDelta { chunk: String },
    /// Incremental tool-call argument fragment.
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: String,
    },
    /// Stream finished with authoritative usage and finish reason.
    Completed {
        model_id: String,
        finish_reason: FinishReason,
        usage: TokenUsage,
    },
}
