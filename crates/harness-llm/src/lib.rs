//! Hybrid local/cloud LLM router, provider adapters (Ollama/OpenAI-compat, Anthropic, Gemini),
//! structured JSON schema validation, token/cost accounting, and `LocalInferenceGate`.

pub mod accounting;
pub mod client;
pub mod config;
pub mod error;
pub mod events;
pub mod gate;
pub mod orchestrator_port;
pub mod providers;
pub mod router;
pub mod secrets;
pub mod structured;
pub mod types;

pub use accounting::{CostCalculator, IterationUsageSummary, MessageUsageRecord, UsageTracker};
pub use client::LlmClient;
pub use config::{
    BudgetConfig, LlmConfig, LocalGateConfig, LocalPausePolicy, ModelProfile, ProviderConfig,
    ProviderKind, ProviderLocality, RoutingConfig, StageTaskOverride,
};
pub use error::{LlmError, LlmResult};
pub use events::LlmTransparencyEvent;
pub use gate::{DrainTimeout, LocalGateState, LocalInferenceGate, LocalInferencePauseGuard};
pub use harness_core::TokenUsage;
pub use orchestrator_port::LlmRouterStageAdapter;
pub use router::{HybridLlmRouter, LlmRouter, LlmRouterExt};
pub use secrets::{
    CredentialSource, DefaultSecretResolver, InMemoryKeychainBackend, KeychainBackend,
    MapSecretResolver, SecretResolver, SecretString, SystemKeychainBackend,
};
pub use structured::{
    extract_and_parse_json, StructuredOutputSpec, StructuredResponse, ValidatedJsonResponse,
};
pub use types::{
    ChatMessage, CompletionRequest, CompletionResponse, FinishReason, ProviderRequest,
    ResolvedRoute, ResponseFormat, RoutedCompletion, RoutingContext, RoutingTask, StreamEvent,
    ToolCall, ToolDefinition,
};
