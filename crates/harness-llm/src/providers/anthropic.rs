//! Anthropic Messages API (`/v1/messages`) adapter with SSE streaming and BYOK key resolution.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use harness_core::{MessageRole, TokenUsage};
use reqwest::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::client::LlmClient;
use crate::config::{ProviderConfig, ProviderLocality};
use crate::error::{LlmError, LlmResult};
use crate::providers::{
    build_http_client, check_http_status, parse_extra_headers, run_with_deadline_and_cancel,
    send_stream_event, SseParser,
};
use crate::secrets::SecretResolver;
use crate::types::{CompletionResponse, FinishReason, ProviderRequest, StreamEvent, ToolCall};

const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 4096;

/// BYOK Anthropic Messages API client.
pub struct AnthropicClient {
    provider_id: String,
    config: ProviderConfig,
    http: reqwest::Client,
    secrets: Arc<dyn SecretResolver>,
}

impl AnthropicClient {
    pub fn new(
        provider_id: String,
        config: ProviderConfig,
        secrets: Arc<dyn SecretResolver>,
    ) -> LlmResult<Self> {
        let http = build_http_client()?;
        let _ = parse_extra_headers(&provider_id, &config.extra_headers)?;
        Ok(Self {
            provider_id,
            config,
            http,
            secrets,
        })
    }

    fn endpoint_url(&self) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        }
    }

    fn build_request_body(&self, request: &ProviderRequest, stream: bool) -> Value {
        let mut system_parts = Vec::new();
        if let Some(sys) = &request.system_prompt {
            if !sys.trim().is_empty() {
                system_parts.push(sys.clone());
            }
        }

        let mut messages = Vec::new();
        for msg in &request.messages {
            match msg.role {
                MessageRole::System => {
                    if !msg.content.trim().is_empty() {
                        system_parts.push(msg.content.clone());
                    }
                }
                MessageRole::User => {
                    messages.push(json!({
                        "role": "user",
                        "content": msg.content,
                    }));
                }
                MessageRole::Assistant => {
                    if msg.tool_calls.is_empty() {
                        messages.push(json!({
                            "role": "assistant",
                            "content": msg.content,
                        }));
                    } else {
                        let mut blocks = Vec::new();
                        if !msg.content.is_empty() {
                            blocks.push(json!({ "type": "text", "text": msg.content }));
                        }
                        for tc in &msg.tool_calls {
                            blocks.push(json!({
                                "type": "tool_use",
                                "id": tc.id,
                                "name": tc.name,
                                "input": tc.arguments,
                            }));
                        }
                        messages.push(json!({
                            "role": "assistant",
                            "content": blocks,
                        }));
                    }
                }
                MessageRole::Tool => {
                    let tool_use_id = msg.tool_call_id.clone().unwrap_or_else(|| "tool_0".to_owned());
                    messages.push(json!({
                        "role": "user",
                        "content": [
                            {
                                "type": "tool_result",
                                "tool_use_id": tool_use_id,
                                "content": msg.content,
                            }
                        ],
                    }));
                }
            }
        }

        let mut body = json!({
            "model": request.model,
            "max_tokens": request.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            "messages": messages,
            "stream": stream,
        });

        if !system_parts.is_empty() {
            body["system"] = Value::String(system_parts.join("\n\n"));
        }
        if let Some(temp) = request.temperature {
            body["temperature"] = json!(temp);
        }
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.parameters_schema,
                    })
                })
                .collect();
            body["tools"] = Value::Array(tools);
        }
        body
    }

    fn build_headers(&self) -> LlmResult<reqwest::header::HeaderMap> {
        let mut headers = parse_extra_headers(&self.provider_id, &self.config.extra_headers)?;
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        let version = self
            .config
            .api_version
            .as_deref()
            .unwrap_or(DEFAULT_ANTHROPIC_VERSION);
        let ver_val = HeaderValue::from_str(version).map_err(|err| {
            LlmError::Config(format!(
                "provider `{}` has invalid api_version `{version}`: {err}",
                self.provider_id
            ))
        })?;
        headers.insert(HeaderName::from_static("anthropic-version"), ver_val);

        if let Some(secret) = self.secrets.resolve(&self.config.credential)? {
            let key_val = HeaderValue::from_str(secret.expose_secret()).map_err(|err| {
                LlmError::Secret(format!(
                    "resolved credential for `{}` contains invalid HTTP header bytes: {err}",
                    self.provider_id
                ))
            })?;
            headers.insert(HeaderName::from_static("x-api-key"), key_val);
        }
        Ok(headers)
    }

    async fn send_request(
        &self,
        raw_body: &str,
        deadline: Instant,
        timeout_ms: u64,
        cancel: &CancellationToken,
    ) -> LlmResult<reqwest::Response> {
        let headers = self.build_headers()?;
        let url = self.endpoint_url();
        let fut = self
            .http
            .post(&url)
            .headers(headers)
            .body(raw_body.to_owned())
            .send();

        let response = run_with_deadline_and_cancel(deadline, timeout_ms, cancel, fut)
            .await?
            .map_err(|err| LlmError::Network {
                provider: self.provider_id.clone(),
                message: err.to_string(),
            })?;

        check_http_status(&self.provider_id, response, deadline, timeout_ms, cancel).await
    }
}

#[async_trait]
impl LlmClient for AnthropicClient {
    fn provider_id(&self) -> &str {
        &self.provider_id
    }

    fn locality(&self) -> ProviderLocality {
        self.config.locality
    }

    fn serialize_request_payload(&self, request: &ProviderRequest, stream: bool) -> LlmResult<String> {
        serde_json::to_string(&self.build_request_body(request, stream)).map_err(|err| {
            LlmError::ProviderProtocol {
                provider: self.provider_id.clone(),
                message: format!("failed to serialize Anthropic request body: {err}"),
            }
        })
    }

    async fn complete(
        &self,
        request: &ProviderRequest,
        cancel: CancellationToken,
    ) -> LlmResult<CompletionResponse> {
        let deadline = Instant::now() + Duration::from_millis(request.timeout_ms);
        let raw_request_json = self.serialize_request_payload(request, false)?;
        let response = self
            .send_request(&raw_request_json, deadline, request.timeout_ms, &cancel)
            .await?;

        let raw_response_json = run_with_deadline_and_cancel(
            deadline,
            request.timeout_ms,
            &cancel,
            response.text(),
        )
        .await?
        .map_err(|err| LlmError::Network {
            provider: self.provider_id.clone(),
            message: err.to_string(),
        })?;

        let val: Value =
            serde_json::from_str(&raw_response_json).map_err(|err| LlmError::ProviderProtocol {
                provider: self.provider_id.clone(),
                message: format!("invalid JSON response from Anthropic: {err}"),
            })?;

        let model_id = val
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&request.model)
            .to_owned();

        let mut content = String::new();
        let mut reasoning = String::new();
        let mut tool_calls = Vec::new();

        if let Some(blocks) = val.get("content").and_then(Value::as_array) {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            content.push_str(t);
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                            reasoning.push_str(t);
                        }
                    }
                    Some("tool_use") => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let arguments = block
                            .get("input")
                            .cloned()
                            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
                        tool_calls.push(ToolCall {
                            id,
                            name,
                            arguments,
                        });
                    }
                    _ => {}
                }
            }
        }

        let finish_reason = val
            .get("stop_reason")
            .and_then(Value::as_str)
            .map(FinishReason::from_provider_str)
            .unwrap_or(FinishReason::Stop);

        let prompt_tokens = val
            .pointer("/usage/input_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let completion_tokens = val
            .pointer("/usage/output_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);

        Ok(CompletionResponse {
            model_id,
            content,
            reasoning: (!reasoning.is_empty()).then_some(reasoning),
            tool_calls,
            finish_reason,
            usage: TokenUsage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens.saturating_add(completion_tokens),
                cost_usd: None,
            },
            raw_request_json,
            raw_response_json: Some(raw_response_json),
        })
    }

    async fn stream_complete(
        &self,
        request: &ProviderRequest,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> LlmResult<CompletionResponse> {
        let deadline = Instant::now() + Duration::from_millis(request.timeout_ms);
        let raw_request_json = self.serialize_request_payload(request, true)?;
        let response = self
            .send_request(&raw_request_json, deadline, request.timeout_ms, &cancel)
            .await?;

        let mut bytes_stream = response.bytes_stream();
        let mut parser = SseParser::default();
        let mut model_id = request.model.clone();
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut finish_reason = FinishReason::Stop;
        let mut prompt_tokens = 0u32;
        let mut completion_tokens = 0u32;
        let mut pending_tools: BTreeMap<usize, (String, String, String)> = BTreeMap::new();

        loop {
            let next_chunk = run_with_deadline_and_cancel(
                deadline,
                request.timeout_ms,
                &cancel,
                bytes_stream.next(),
            )
            .await?;
            let Some(chunk_res) = next_chunk else {
                break;
            };
            let bytes = chunk_res.map_err(|err| LlmError::Network {
                provider: self.provider_id.clone(),
                message: err.to_string(),
            })?;
            let frames = parser.push_bytes(&self.provider_id, &bytes)?;
            for frame in frames {
                process_anthropic_frame(
                    &self.provider_id,
                    frame.event.as_deref(),
                    &frame.data,
                    request,
                    &tx,
                    deadline,
                    &cancel,
                    &mut model_id,
                    &mut content,
                    &mut reasoning,
                    &mut finish_reason,
                    &mut prompt_tokens,
                    &mut completion_tokens,
                    &mut pending_tools,
                )
                .await?;
            }
        }

        for frame in parser.finish() {
            if !frame.data.trim().is_empty() {
                process_anthropic_frame(
                    &self.provider_id,
                    frame.event.as_deref(),
                    &frame.data,
                    request,
                    &tx,
                    deadline,
                    &cancel,
                    &mut model_id,
                    &mut content,
                    &mut reasoning,
                    &mut finish_reason,
                    &mut prompt_tokens,
                    &mut completion_tokens,
                    &mut pending_tools,
                )
                .await?;
            }
        }

        let usage = TokenUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens.saturating_add(completion_tokens),
            cost_usd: None,
        };
        let mut tool_calls = Vec::with_capacity(pending_tools.len());
        for (idx, (id, name, args)) in pending_tools {
            let id = if id.is_empty() {
                format!("tool_{idx}")
            } else {
                id
            };
            let arguments = if args.trim().is_empty() {
                Value::Object(serde_json::Map::new())
            } else {
                serde_json::from_str::<Value>(&args).map_err(|err| LlmError::StreamDecode {
                    provider: self.provider_id.clone(),
                    message: format!("malformed JSON in streamed Anthropic tool `{name}` input: {err}"),
                })?
            };
            tool_calls.push(ToolCall {
                id,
                name,
                arguments,
            });
        }

        send_stream_event(
            &tx,
            StreamEvent::Completed {
                model_id: model_id.clone(),
                finish_reason: finish_reason.clone(),
                usage: usage.clone(),
            },
            deadline,
            request.timeout_ms,
            &cancel,
        )
        .await?;

        Ok(CompletionResponse {
            model_id,
            content,
            reasoning: (!reasoning.is_empty()).then_some(reasoning),
            tool_calls,
            finish_reason,
            usage,
            raw_request_json,
            raw_response_json: None,
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_anthropic_frame(
    provider_id: &str,
    event_name: Option<&str>,
    data: &str,
    request: &ProviderRequest,
    tx: &mpsc::Sender<StreamEvent>,
    deadline: Instant,
    cancel: &CancellationToken,
    model_id: &mut String,
    content: &mut String,
    reasoning: &mut String,
    finish_reason: &mut FinishReason,
    prompt_tokens: &mut u32,
    completion_tokens: &mut u32,
    pending_tools: &mut BTreeMap<usize, (String, String, String)>,
) -> LlmResult<()> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let val: Value = serde_json::from_str(trimmed).map_err(|err| LlmError::StreamDecode {
        provider: provider_id.to_owned(),
        message: format!("invalid Anthropic SSE JSON: {err}"),
    })?;

    let kind = event_name
        .or_else(|| val.get("type").and_then(Value::as_str))
        .unwrap_or_default();

    match kind {
        "error" => {
            let msg = val
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or(trimmed);
            return Err(LlmError::ProviderProtocol {
                provider: provider_id.to_owned(),
                message: format!("Anthropic stream error: {msg}"),
            });
        }
        "message_start" => {
            if let Some(m) = val.pointer("/message/model").and_then(Value::as_str) {
                *model_id = m.to_owned();
            }
            if let Some(inp) = val
                .pointer("/message/usage/input_tokens")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
            {
                *prompt_tokens = inp;
            }
        }
        "content_block_start" => {
            let index = val
                .get("index")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(0);
            if val.pointer("/content_block/type").and_then(Value::as_str) == Some("tool_use") {
                let id = val
                    .pointer("/content_block/id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let name = val
                    .pointer("/content_block/name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                pending_tools.insert(index, (id.clone(), name.clone(), String::new()));
                send_stream_event(
                    tx,
                    StreamEvent::ToolCallDelta {
                        index,
                        id: Some(id),
                        name: Some(name),
                        arguments_delta: String::new(),
                    },
                    deadline,
                    request.timeout_ms,
                    cancel,
                )
                .await?;
            }
        }
        "content_block_delta" => {
            let index = val
                .get("index")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .unwrap_or(0);
            match val.pointer("/delta/type").and_then(Value::as_str) {
                Some("text_delta") => {
                    if let Some(chunk) = val.pointer("/delta/text").and_then(Value::as_str) {
                        if !chunk.is_empty() {
                            content.push_str(chunk);
                            send_stream_event(
                                tx,
                                StreamEvent::TextDelta {
                                    thread_id: request.thread_id,
                                    message_id: request.message_id,
                                    chunk: chunk.to_owned(),
                                },
                                deadline,
                                request.timeout_ms,
                                cancel,
                            )
                            .await?;
                        }
                    }
                }
                Some("thinking_delta") => {
                    if let Some(chunk) = val.pointer("/delta/thinking").and_then(Value::as_str) {
                        if !chunk.is_empty() {
                            reasoning.push_str(chunk);
                            send_stream_event(
                                tx,
                                StreamEvent::ReasoningDelta {
                                    chunk: chunk.to_owned(),
                                },
                                deadline,
                                request.timeout_ms,
                                cancel,
                            )
                            .await?;
                        }
                    }
                }
                Some("input_json_delta") => {
                    if let Some(part) = val.pointer("/delta/partial_json").and_then(Value::as_str) {
                        let entry = pending_tools.entry(index).or_default();
                        entry.2.push_str(part);
                        send_stream_event(
                            tx,
                            StreamEvent::ToolCallDelta {
                                index,
                                id: None,
                                name: None,
                                arguments_delta: part.to_owned(),
                            },
                            deadline,
                            request.timeout_ms,
                            cancel,
                        )
                        .await?;
                    }
                }
                _ => {}
            }
        }
        "message_delta" => {
            if let Some(reason) = val.pointer("/delta/stop_reason").and_then(Value::as_str) {
                *finish_reason = FinishReason::from_provider_str(reason);
            }
            if let Some(out) = val
                .pointer("/usage/output_tokens")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
            {
                *completion_tokens = out;
            }
        }
        _ => {}
    }
    Ok(())
}
