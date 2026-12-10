//! Low-level provider-agnostic [`LlmClient`] trait.

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::ProviderLocality;
use crate::error::LlmResult;
use crate::types::{CompletionResponse, ProviderRequest, StreamEvent};

/// Unified async client trait implemented by local (Ollama / OpenAI-compatible) and cloud
/// BYOK (OpenAI / Anthropic / Gemini) provider adapters.
#[async_trait]
pub trait LlmClient: Send + Sync {
    /// Configured provider identifier from `LlmConfig::providers`.
    fn provider_id(&self) -> &str;

    /// Whether this client executes locally or calls a remote cloud API.
    fn locality(&self) -> ProviderLocality;

    /// Builds the exact serialized JSON request body (excluding secrets/headers) for transparency logging.
    fn serialize_request_payload(&self, request: &ProviderRequest, stream: bool) -> LlmResult<String>;

    /// Executes a non-streaming completion request.
    async fn complete(
        &self,
        request: &ProviderRequest,
        cancel: CancellationToken,
    ) -> LlmResult<CompletionResponse>;

    /// Executes a streaming completion request, delivering incremental chunks on `tx`
    /// and returning the assembled final [`CompletionResponse`].
    async fn stream_complete(
        &self,
        request: &ProviderRequest,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> LlmResult<CompletionResponse>;
}
