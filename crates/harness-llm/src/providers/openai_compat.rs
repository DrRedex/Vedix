//! OpenAI, OpenAI-compatible local (llama.cpp/vLLM/LM Studio), and Ollama adapter.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use harness_core::{MessageRole, TokenUsage};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::client::LlmClient;
use crate::config::{ProviderConfig, ProviderKind, ProviderLocality};
use crate::error::{LlmError, LlmResult};
use crate::providers::{
    build_http_client, check_http_status, parse_extra_headers, run_with_deadline_and_cancel,
    send_stream_event, NdjsonParser, SseParser,
};
use crate::secrets::SecretResolver;
use crate::types::{
    CompletionResponse, FinishReason, ProviderRequest, ResponseFormat, StreamEvent, ToolCall,
};

/// Unified adapter for OpenAI Cloud, OpenAI-compatible local servers, and Ollama native `/api/chat`.
pub struct OpenAiCompatClient {
    provider_id: String,
    config: ProviderConfig,
    http: reqwest::Client,
    secrets: Arc<dyn SecretResolver>,
}

impl OpenAiCompatClient {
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

    fn uses_ollama_native_api(&self) -> bool {
        self.config.kind == ProviderKind::Ollama
            && !self.config.base_url.trim_end_matches('/').ends_with("/v1")
    }

    fn endpoint_url(&self) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if self.uses_ollama_native_api() {
            format!("{base}/api/chat")
        } else {
            format!("{base}/chat/completions")
        }
    }

    fn build_request_body(&self, request: &ProviderRequest, stream: bool) -> Value {
        if self.uses_ollama_native_api() {
            return self.build_ollama_body(request, stream);
        }

        let mut messages = Vec::new();
        if let Some(sys) = &request.system_prompt {
            if !sys.is_empty() {
                messages.push(json!({ "role": "system", "content": sys }));
            }
        }
        for msg in &request.messages {
            let mut obj = json!({
                "role": msg.role.as_str(),
                "content": msg.content,
            });
            if let Some(call_id) = &msg.tool_call_id {
                obj["tool_call_id"] = Value::String(call_id.clone());
            }
            if !msg.tool_calls.is_empty() {
                let calls: Vec<Value> = msg
                    .tool_calls
                    .iter()
                    .map(|tc| {
                        json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": tc.arguments.to_string(),
                            }
                        })
                    })
                    .collect();
                obj["tool_calls"] = Value::Array(calls);
            }
            messages.push(obj);
        }

        let mut body = json!({
            "model": request.model,
            "messages": messages,
            "stream": stream,
        });
        if stream {
            body["stream_options"] = json!({ "include_usage": true });
        }
        if let Some(temp) = request.temperature {
            body["temperature"] = json!(temp);
        }
        if let Some(max_tokens) = request.max_tokens {
            body["max_tokens"] = json!(max_tokens);
        }
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters_schema,
                        }
                    })
                })
                .collect();
            body["tools"] = Value::Array(tools);
        }
        match &request.response_format {
            ResponseFormat::Text => {}
            ResponseFormat::JsonObject => {
                body["response_format"] = json!({ "type": "json_object" });
            }
            ResponseFormat::JsonSchema {
                name,
                schema,
                strict,
            } => {
                body["response_format"] = json!({
                    "type": "json_schema",
                    "json_schema": {
                        "name": name,
                        "schema": schema,
                        "strict": strict,
                    }
                });
            }
        }
        body
    }

    fn build_ollama_body(&self, request: &ProviderRequest, stream: bool) -> Value {
        let mut messages = Vec::new();
        if let Some(sys) = &request.system_prompt {
            if !sys.is_empty() {
                messages.push(json!({ "role": "system", "content": sys }));
            }
        }
        for msg in &request.messages {
            let role = match msg.role {
                MessageRole::System => "system",
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::Tool => "tool",
            };
            messages.push(json!({
                "role": role,
                "content": msg.content,
            }));
        }

        let mut body = json!({
            "model": request.model,
            "messages": messages,
            "stream": stream,
        });

        let mut options = serde_json::Map::new();
        if let Some(temp) = request.temperature {
            options.insert("temperature".to_owned(), json!(temp));
        }
        if let Some(max_tokens) = request.max_tokens {
            options.insert("num_predict".to_owned(), json!(max_tokens));
        }
        if !options.is_empty() {
            body["options"] = Value::Object(options);
        }

        match &request.response_format {
            ResponseFormat::Text => {}
            ResponseFormat::JsonObject => {
                body["format"] = Value::String("json".to_owned());
            }
            ResponseFormat::JsonSchema { schema, .. } => {
                body["format"] = schema.clone();
            }
        }
        body
    }

    fn build_headers(&self) -> LlmResult<reqwest::header::HeaderMap> {
        let mut headers = parse_extra_headers(&self.provider_id, &self.config.extra_headers)?;
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(secret) = self.secrets.resolve(&self.config.credential)? {
            let auth_val = HeaderValue::from_str(&format!("Bearer {}", secret.expose_secret()))
                .map_err(|err| {
                    LlmError::Secret(format!(
                        "resolved credential for `{}` contains invalid HTTP header bytes: {err}",
                        self.provider_id
                    ))
                })?;
            headers.insert(AUTHORIZATION, auth_val);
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

    fn parse_openai_response(
        &self,
        raw_request_json: String,
        raw_response_json: String,
        fallback_model: &str,
    ) -> LlmResult<CompletionResponse> {
        let val: Value =
            serde_json::from_str(&raw_response_json).map_err(|err| LlmError::ProviderProtocol {
                provider: self.provider_id.clone(),
                message: format!("invalid JSON response from OpenAI-compatible endpoint: {err}"),
            })?;

        let model_id = val
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(fallback_model)
            .to_owned();

        let choice = val
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .ok_or_else(|| LlmError::ProviderProtocol {
                provider: self.provider_id.clone(),
                message: "OpenAI-compatible response missing `choices[0]`".to_owned(),
            })?;

        let msg = choice.get("message").unwrap_or(&Value::Null);
        let content = msg
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let reasoning = msg
            .get("reasoning_content")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        let mut tool_calls = Vec::new();
        if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
            for (idx, tc) in calls.iter().enumerate() {
                let id = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("call_{idx}"));
                let func = tc.get("function").unwrap_or(&Value::Null);
                let name = func
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let args_val = match func.get("arguments") {
                    Some(Value::String(s)) => {
                        serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::String(s.clone()))
                    }
                    Some(other) => other.clone(),
                    None => Value::Object(serde_json::Map::new()),
                };
                tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments: args_val,
                });
            }
        }

        let finish_reason = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(FinishReason::from_provider_str)
            .unwrap_or(FinishReason::Stop);

        let usage = parse_openai_usage(val.get("usage"));

        Ok(CompletionResponse {
            model_id,
            content,
            reasoning,
            tool_calls,
            finish_reason,
            usage,
            raw_request_json,
            raw_response_json: Some(raw_response_json),
        })
    }

    fn parse_ollama_response(
        &self,
        raw_request_json: String,
        raw_response_json: String,
        fallback_model: &str,
    ) -> LlmResult<CompletionResponse> {
        let val: Value =
            serde_json::from_str(&raw_response_json).map_err(|err| LlmError::ProviderProtocol {
                provider: self.provider_id.clone(),
                message: format!("invalid JSON response from Ollama `/api/chat`: {err}"),
            })?;

        if let Some(err_msg) = val.get("error").and_then(Value::as_str) {
            return Err(LlmError::ProviderProtocol {
                provider: self.provider_id.clone(),
                message: format!("Ollama returned error: {err_msg}"),
            });
        }

        let model_id = val
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(fallback_model)
            .to_owned();
        let content = val
            .pointer("/message/content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let finish_reason = val
            .get("done_reason")
            .and_then(Value::as_str)
            .map(FinishReason::from_provider_str)
            .unwrap_or(FinishReason::Stop);

        let prompt_tokens = val
            .get("prompt_eval_count")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let completion_tokens = val
            .get("eval_count")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let usage = TokenUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens.saturating_add(completion_tokens),
            cost_usd: None,
        };

        Ok(CompletionResponse {
            model_id,
            content,
            reasoning: None,
            tool_calls: Vec::new(),
            finish_reason,
            usage,
            raw_request_json,
            raw_response_json: Some(raw_response_json),
        })
    }

    async fn stream_ollama(
        &self,
        request: &ProviderRequest,
        raw_request_json: String,
        response: reqwest::Response,
        tx: mpsc::Sender<StreamEvent>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> LlmResult<CompletionResponse> {
        let mut bytes_stream = response.bytes_stream();
        let mut parser = NdjsonParser::default();
        let mut content = String::new();
        let mut model_id = request.model.clone();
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
                cancel,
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
            let lines = parser.push_bytes(&self.provider_id, &bytes)?;
            for line in lines {
                self.handle_ollama_stream_line(
                    &line,
                    request,
                    &tx,
                    deadline,
                    cancel,
                    &mut model_id,
                    &mut content,
                    &mut finish_reason,
                    &mut usage,
                )
                .await?;
            }
        }

        if let Some(last) = parser.finish() {
            self.handle_ollama_stream_line(
                &last,
                request,
                &tx,
                deadline,
                cancel,
                &mut model_id,
                &mut content,
                &mut finish_reason,
                &mut usage,
            )
            .await?;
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
            cancel,
        )
        .await?;

        Ok(CompletionResponse {
            model_id,
            content,
            reasoning: None,
            tool_calls: Vec::new(),
            finish_reason,
            usage,
            raw_request_json,
            raw_response_json: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_ollama_stream_line(
        &self,
        line: &str,
        request: &ProviderRequest,
        tx: &mpsc::Sender<StreamEvent>,
        deadline: Instant,
        cancel: &CancellationToken,
        model_id: &mut String,
        content: &mut String,
        finish_reason: &mut FinishReason,
        usage: &mut TokenUsage,
    ) -> LlmResult<()> {
        let val: Value = serde_json::from_str(line).map_err(|err| LlmError::StreamDecode {
            provider: self.provider_id.clone(),
            message: format!("invalid Ollama NDJSON chunk: {err}"),
        })?;
        if let Some(err_msg) = val.get("error").and_then(Value::as_str) {
            return Err(LlmError::ProviderProtocol {
                provider: self.provider_id.clone(),
                message: format!("Ollama stream error: {err_msg}"),
            });
        }
        if let Some(m) = val.get("model").and_then(Value::as_str) {
            *model_id = m.to_owned();
        }
        if let Some(delta) = val.pointer("/message/content").and_then(Value::as_str) {
            if !delta.is_empty() {
                content.push_str(delta);
                send_stream_event(
                    tx,
                    StreamEvent::TextDelta {
                        thread_id: request.thread_id,
                        message_id: request.message_id,
                        chunk: delta.to_owned(),
                    },
                    deadline,
                    request.timeout_ms,
                    cancel,
                )
                .await?;
            }
        }
        if val.get("done").and_then(Value::as_bool).unwrap_or(false) {
            if let Some(r) = val.get("done_reason").and_then(Value::as_str) {
                *finish_reason = FinishReason::from_provider_str(r);
            }
            let prompt_tokens = val
                .get("prompt_eval_count")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(usage.prompt_tokens);
            let completion_tokens = val
                .get("eval_count")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(usage.completion_tokens);
            usage.prompt_tokens = prompt_tokens;
            usage.completion_tokens = completion_tokens;
            usage.total_tokens = prompt_tokens.saturating_add(completion_tokens);
        }
        Ok(())
    }
}

#[async_trait]
impl LlmClient for OpenAiCompatClient {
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
                message: format!("failed to serialize request body: {err}"),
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

        if self.uses_ollama_native_api() {
            self.parse_ollama_response(raw_request_json, raw_response_json, &request.model)
        } else {
            self.parse_openai_response(raw_request_json, raw_response_json, &request.model)
        }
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

        if self.uses_ollama_native_api() {
            return self
                .stream_ollama(request, raw_request_json, response, tx, deadline, &cancel)
                .await;
        }

        let mut bytes_stream = response.bytes_stream();
        let mut parser = SseParser::default();
        let mut model_id = request.model.clone();
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut finish_reason = FinishReason::Stop;
        let mut usage = TokenUsage {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            cost_usd: None,
        };
        let mut pending_tools: BTreeMap<usize, (String, String, String)> = BTreeMap::new();

        'outer: loop {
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
                let data = frame.data.trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    break 'outer;
                }
                process_openai_sse_chunk(
                    &self.provider_id,
                    data,
                    request,
                    &tx,
                    deadline,
                    &cancel,
                    &mut model_id,
                    &mut content,
                    &mut reasoning,
                    &mut finish_reason,
                    &mut usage,
                    &mut pending_tools,
                )
                .await?;
            }
        }

        for frame in parser.finish() {
            let data = frame.data.trim();
            if !data.is_empty() && data != "[DONE]" {
                process_openai_sse_chunk(
                    &self.provider_id,
                    data,
                    request,
                    &tx,
                    deadline,
                    &cancel,
                    &mut model_id,
                    &mut content,
                    &mut reasoning,
                    &mut finish_reason,
                    &mut usage,
                    &mut pending_tools,
                )
                .await?;
            }
        }

        let tool_calls: Vec<ToolCall> = pending_tools
            .into_iter()
            .map(|(idx, (id, name, args))| {
                let id = if id.is_empty() {
                    format!("call_{idx}")
                } else {
                    id
                };
                let arguments =
                    serde_json::from_str::<Value>(&args).unwrap_or(Value::String(args));
                ToolCall {
                    id,
                    name,
                    arguments,
                }
            })
            .collect();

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
async fn process_openai_sse_chunk(
    provider_id: &str,
    data: &str,
    request: &ProviderRequest,
    tx: &mpsc::Sender<StreamEvent>,
    deadline: Instant,
    cancel: &CancellationToken,
    model_id: &mut String,
    content: &mut String,
    reasoning: &mut String,
    finish_reason: &mut FinishReason,
    usage: &mut TokenUsage,
    pending_tools: &mut BTreeMap<usize, (String, String, String)>,
) -> LlmResult<()> {
    let val: Value = serde_json::from_str(data).map_err(|err| LlmError::StreamDecode {
        provider: provider_id.to_owned(),
        message: format!("invalid OpenAI SSE JSON chunk: {err}"),
    })?;
    if let Some(err_obj) = val.get("error") {
        if !err_obj.is_null() {
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| err_obj.to_string());
            return Err(LlmError::ProviderProtocol {
                provider: provider_id.to_owned(),
                message: format!("OpenAI stream error: {msg}"),
            });
        }
    }
    if let Some(m) = val.get("model").and_then(Value::as_str) {
        *model_id = m.to_owned();
    }
    if val.get("usage").is_some() && !val["usage"].is_null() {
        *usage = parse_openai_usage(val.get("usage"));
    }
    if let Some(choice) = val
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    {
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            *finish_reason = FinishReason::from_provider_str(reason);
        }
        if let Some(delta) = choice.get("delta") {
            if let Some(chunk) = delta.get("content").and_then(Value::as_str) {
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
            if let Some(r_chunk) = delta.get("reasoning_content").and_then(Value::as_str) {
                if !r_chunk.is_empty() {
                    reasoning.push_str(r_chunk);
                    send_stream_event(
                        tx,
                        StreamEvent::ReasoningDelta {
                            chunk: r_chunk.to_owned(),
                        },
                        deadline,
                        request.timeout_ms,
                        cancel,
                    )
                    .await?;
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for tc in calls {
                    let index = tc
                        .get("index")
                        .and_then(Value::as_u64)
                        .and_then(|v| usize::try_from(v).ok())
                        .unwrap_or(0);
                    let entry = pending_tools.entry(index).or_default();
                    let id_delta = tc.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
                    if let Some(id) = &id_delta {
                        entry.0.clone_from(id);
                    }
                    let name_delta = tc
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    if let Some(name) = &name_delta {
                        entry.1.push_str(name);
                    }
                    let args_delta = tc
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    entry.2.push_str(&args_delta);
                    send_stream_event(
                        tx,
                        StreamEvent::ToolCallDelta {
                            index,
                            id: id_delta,
                            name: name_delta,
                            arguments_delta: args_delta,
                        },
                        deadline,
                        request.timeout_ms,
                        cancel,
                    )
                    .await?;
                }
            }
        }
    }
    Ok(())
}

fn parse_openai_usage(usage_val: Option<&Value>) -> TokenUsage {
    let Some(u) = usage_val else {
        return TokenUsage {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            cost_usd: None,
        };
    };
    let prompt_tokens = u
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let completion_tokens = u
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let total_tokens = u
        .get("total_tokens")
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
