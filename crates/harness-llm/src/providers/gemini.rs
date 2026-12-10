//! Google Gemini Generative Language API adapter (`generateContent` / `streamGenerateContent?alt=sse`).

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
use crate::types::{
    CompletionResponse, FinishReason, ProviderRequest, ResponseFormat, StreamEvent, ToolCall,
};

/// BYOK Gemini API client authenticating exclusively via the `x-goog-api-key` header (never URL query strings).
pub struct GeminiClient {
    provider_id: String,
    config: ProviderConfig,
    http: reqwest::Client,
    secrets: Arc<dyn SecretResolver>,
}

impl GeminiClient {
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

    fn endpoint_url(&self, model: &str, stream: bool) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if stream {
            format!("{base}/models/{model}:streamGenerateContent?alt=sse")
        } else {
            format!("{base}/models/{model}:generateContent")
        }
    }

    fn build_request_body(&self, request: &ProviderRequest) -> Value {
        let mut system_parts = Vec::new();
        if let Some(sys) = &request.system_prompt {
            if !sys.trim().is_empty() {
                system_parts.push(sys.clone());
            }
        }

        let mut contents = Vec::new();
        for msg in &request.messages {
            match msg.role {
                MessageRole::System => {
                    if !msg.content.trim().is_empty() {
                        system_parts.push(msg.content.clone());
                    }
                }
                MessageRole::User => {
                    contents.push(json!({
                        "role": "user",
                        "parts": [{ "text": msg.content }],
                    }));
                }
                MessageRole::Assistant => {
                    let mut parts = Vec::new();
                    if !msg.content.is_empty() {
                        parts.push(json!({ "text": msg.content }));
                    }
                    for tc in &msg.tool_calls {
                        parts.push(json!({
                            "functionCall": {
                                "name": tc.name,
                                "args": tc.arguments,
                            }
                        }));
                    }
                    contents.push(json!({
                        "role": "model",
                        "parts": parts,
                    }));
                }
                MessageRole::Tool => {
                    let name = msg.tool_call_id.clone().unwrap_or_else(|| "tool".to_owned());
                    let response_payload = serde_json::from_str::<Value>(&msg.content)
                        .unwrap_or_else(|_| json!({ "output": msg.content }));
                    contents.push(json!({
                        "role": "user",
                        "parts": [
                            {
                                "functionResponse": {
                                    "name": name,
                                    "response": response_payload,
                                }
                            }
                        ],
                    }));
                }
            }
        }

        let mut body = json!({
            "contents": contents,
        });

        if !system_parts.is_empty() {
            body["systemInstruction"] = json!({
                "parts": [{ "text": system_parts.join("\n\n") }]
            });
        }

        let mut gen_cfg = serde_json::Map::new();
        if let Some(temp) = request.temperature {
            gen_cfg.insert("temperature".to_owned(), json!(temp));
        }
        if let Some(max_tokens) = request.max_tokens {
            gen_cfg.insert("maxOutputTokens".to_owned(), json!(max_tokens));
        }
        match &request.response_format {
            ResponseFormat::Text => {}
            ResponseFormat::JsonObject => {
                gen_cfg.insert("responseMimeType".to_owned(), json!("application/json"));
            }
            ResponseFormat::JsonSchema { schema, .. } => {
                gen_cfg.insert("responseMimeType".to_owned(), json!("application/json"));
                gen_cfg.insert("responseSchema".to_owned(), schema.clone());
            }
        }
        if !gen_cfg.is_empty() {
            body["generationConfig"] = Value::Object(gen_cfg);
        }

        if !request.tools.is_empty() {
            let decls: Vec<Value> = request
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters_schema,
                    })
                })
                .collect();
            body["tools"] = json!([{ "functionDeclarations": decls }]);
        }

        body
    }

    fn build_headers(&self) -> LlmResult<reqwest::header::HeaderMap> {
        let mut headers = parse_extra_headers(&self.provider_id, &self.config.extra_headers)?;
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(secret) = self.secrets.resolve(&self.config.credential)? {
            let key_val = HeaderValue::from_str(secret.expose_secret()).map_err(|err| {
                LlmError::Secret(format!(
                    "resolved credential for `{}` contains invalid HTTP header bytes: {err}",
                    self.provider_id
                ))
            })?;
            headers.insert(HeaderName::from_static("x-goog-api-key"), key_val);
        }
        Ok(headers)
    }

    async fn send_request(
        &self,
        model: &str,
        stream: bool,
        raw_body: &str,
        deadline: Instant,
        timeout_ms: u64,
        cancel: &CancellationToken,
    ) -> LlmResult<reqwest::Response> {
        let headers = self.build_headers()?;
        let url = self.endpoint_url(model, stream);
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
impl LlmClient for GeminiClient {
    fn provider_id(&self) -> &str {
        &self.provider_id
    }

    fn locality(&self) -> ProviderLocality {
        self.config.locality
    }

    fn serialize_request_payload(&self, request: &ProviderRequest, _stream: bool) -> LlmResult<String> {
        serde_json::to_string(&self.build_request_body(request)).map_err(|err| {
            LlmError::ProviderProtocol {
                provider: self.provider_id.clone(),
                message: format!("failed to serialize Gemini request body: {err}"),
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
            .send_request(
                &request.model,
                false,
                &raw_request_json,
                deadline,
                request.timeout_ms,
                &cancel,
            )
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
                message: format!("invalid JSON response from Gemini: {err}"),
            })?;

        let mut content = String::new();
        let mut tool_calls = Vec::new();
        let mut finish_reason = FinishReason::Stop;
        extract_gemini_candidate(
            &self.provider_id,
            &val,
            &mut content,
            &mut tool_calls,
            &mut finish_reason,
        )?;
        let usage = parse_gemini_usage(val.get("usageMetadata"));

        Ok(CompletionResponse {
            model_id: request.model.clone(),
            content,
            reasoning: None,
            tool_calls,
            finish_reason,
            usage,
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
            .send_request(
                &request.model,
                true,
                &raw_request_json,
                deadline,
                request.timeout_ms,
                &cancel,
            )
            .await?;

        let mut bytes_stream = response.bytes_stream();
        let mut parser = SseParser::default();
        let mut content = String::new();
        let mut tool_calls = Vec::new();
        let mut finish_reason = FinishReason::Stop;
        let mut usage = TokenUsage {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            cost_usd: None,
        };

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
                process_gemini_frame(
                    &self.provider_id,
                    &frame.data,
                    request,
                    &tx,
                    deadline,
                    &cancel,
                    &mut content,
                    &mut tool_calls,
                    &mut finish_reason,
                    &mut usage,
                )
                .await?;
            }
        }

        for frame in parser.finish() {
            if !frame.data.trim().is_empty() {
                process_gemini_frame(
                    &self.provider_id,
                    &frame.data,
                    request,
                    &tx,
                    deadline,
                    &cancel,
                    &mut content,
                    &mut tool_calls,
                    &mut finish_reason,
                    &mut usage,
                )
                .await?;
            }
        }

        send_stream_event(
            &tx,
            StreamEvent::Completed {
                model_id: request.model.clone(),
                finish_reason: finish_reason.clone(),
                usage: usage.clone(),
            },
            deadline,
            request.timeout_ms,
            &cancel,
        )
        .await?;

        Ok(CompletionResponse {
            model_id: request.model.clone(),
            content,
            reasoning: None,
            tool_calls,
            finish_reason,
            usage,
            raw_request_json,
            raw_response_json: None,
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_gemini_frame(
    provider_id: &str,
    data: &str,
    request: &ProviderRequest,
    tx: &mpsc::Sender<StreamEvent>,
    deadline: Instant,
    cancel: &CancellationToken,
    content: &mut String,
    tool_calls: &mut Vec<ToolCall>,
    finish_reason: &mut FinishReason,
    usage: &mut TokenUsage,
) -> LlmResult<()> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let val: Value = serde_json::from_str(trimmed).map_err(|err| LlmError::StreamDecode {
        provider: provider_id.to_owned(),
        message: format!("invalid Gemini SSE JSON chunk: {err}"),
    })?;
    if let Some(u) = val.get("usageMetadata") {
        *usage = parse_gemini_usage(Some(u));
    }

    let prev_len = content.len();
    let prev_tools = tool_calls.len();
    extract_gemini_candidate(provider_id, &val, content, tool_calls, finish_reason)?;

    if content.len() > prev_len {
        let delta = content[prev_len..].to_owned();
        send_stream_event(
            tx,
            StreamEvent::TextDelta {
                thread_id: request.thread_id,
                message_id: request.message_id,
                chunk: delta,
            },
            deadline,
            request.timeout_ms,
            cancel,
        )
        .await?;
    }
    for (idx, tc) in tool_calls.iter().enumerate().skip(prev_tools) {
        send_stream_event(
            tx,
            StreamEvent::ToolCallDelta {
                index: idx,
                id: Some(tc.id.clone()),
                name: Some(tc.name.clone()),
                arguments_delta: tc.arguments.to_string(),
            },
            deadline,
            request.timeout_ms,
            cancel,
        )
        .await?;
    }
    Ok(())
}

fn extract_gemini_candidate(
    provider_id: &str,
    val: &Value,
    content: &mut String,
    tool_calls: &mut Vec<ToolCall>,
    finish_reason: &mut FinishReason,
) -> LlmResult<()> {
    if let Some(err_obj) = val.get("error") {
        if !err_obj.is_null() {
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| err_obj.to_string());
            return Err(LlmError::ProviderProtocol {
                provider: provider_id.to_owned(),
                message: format!("Gemini API error: {msg}"),
            });
        }
    }
    if let Some(block_reason) = val
        .pointer("/promptFeedback/blockReason")
        .and_then(Value::as_str)
    {
        return Err(LlmError::ProviderProtocol {
            provider: provider_id.to_owned(),
            message: format!("Gemini prompt blocked by safety filter (`{block_reason}`)"),
        });
    }
    let Some(candidate) = val
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    else {
        return Ok(());
    };
    if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
        *finish_reason = FinishReason::from_provider_str(reason);
    }
    if let Some(parts) = candidate.pointer("/content/parts").and_then(Value::as_array) {
        for part in parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                content.push_str(text);
            }
            if let Some(fc) = part.get("functionCall") {
                let name = fc
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let args = fc
                    .get("args")
                    .cloned()
                    .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
                let id = format!("gemini_call_{}", tool_calls.len());
                tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments: args,
                });
            }
        }
    }
    Ok(())
}

fn parse_gemini_usage(usage_val: Option<&Value>) -> TokenUsage {
    let Some(u) = usage_val else {
        return TokenUsage {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            cost_usd: None,
        };
    };
    let prompt_tokens = u
        .get("promptTokenCount")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let completion_tokens = u
        .get("candidatesTokenCount")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let total_tokens = u
        .get("totalTokenCount")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or_else(|| prompt_tokens.saturating_add(completion_tokens));
    TokenUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        cost_usd: None,
    }
}
