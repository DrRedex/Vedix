//! WP3 mock-server integration tests for `harness-llm`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use futures_util::{stream, StreamExt};
use harness_core::{Domain, IterationId, MessageId, Stage, ThreadId};
use harness_llm::{
    ChatMessage, CompletionRequest, HybridLlmRouter, LlmConfig, LlmError, LlmRouter, LlmRouterExt,
    LlmTransparencyEvent, LocalPausePolicy, MapSecretResolver, ProviderLocality, RoutingContext,
    RoutingTask, SecretString, StreamEvent, StructuredOutputSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct MockServerState {
    local_delay_ms: AtomicUsize,
    structured_attempts: AtomicUsize,
    captured_headers: Mutex<Vec<(String, HashMap<String, String>)>>,
    force_openai_status: AtomicUsize,
}

async fn spawn_mock_llm_server(state: Arc<MockServerState>) -> String {
    let app = Router::new()
        .route("/ollama/api/chat", post(handle_ollama))
        .route("/openai/v1/chat/completions", post(handle_openai))
        .route("/anthropic/v1/messages", post(handle_anthropic))
        .route("/gemini/v1beta/models/:model_action", post(handle_gemini))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral loopback port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn record_headers(state: &MockServerState, endpoint: &str, headers: &HeaderMap) {
    let mut map = HashMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            map.insert(k.as_str().to_ascii_lowercase(), s.to_owned());
        }
    }
    state
        .captured_headers
        .lock()
        .unwrap()
        .push((endpoint.to_owned(), map));
}

async fn handle_ollama(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    record_headers(&state, "ollama", &headers);
    let delay = state.local_delay_ms.load(Ordering::SeqCst);
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay as u64)).await;
    }

    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("qwen2.5:14b")
        .to_owned();
    let stream_flag = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let first_prompt = body
        .pointer("/messages/0/content")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if first_prompt == "ollama_midstream_error" {
        let chunks = vec![
            Ok::<_, std::io::Error>(format!(
                "{{\"model\":\"{model}\",\"message\":{{\"role\":\"assistant\",\"content\":\"partial\"}},\"done\":false}}\n"
            )),
            Ok("{\"error\":\"model weights corrupted\"}\n".to_owned()),
        ];
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/x-ndjson")
            .body(Body::from_stream(stream::iter(chunks)))
            .unwrap();
    }

    if stream_flag {
        let chunks = vec![
            Ok::<_, std::io::Error>(format!(
                "{{\"model\":\"{model}\",\"message\":{{\"role\":\"assistant\",\"content\":\"Local \"}},\"done\":false}}\n"
            )),
            Ok(format!(
                "{{\"model\":\"{model}\",\"message\":{{\"role\":\"assistant\",\"content\":\"summary.\"}},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":120,\"eval_count\":30}}\n"
            )),
        ];
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/x-ndjson")
            .body(Body::from_stream(stream::iter(chunks)))
            .unwrap()
    } else {
        Json(json!({
            "model": model,
            "message": { "role": "assistant", "content": "Local summary." },
            "done": true,
            "done_reason": "stop",
            "prompt_eval_count": 120,
            "eval_count": 30
        }))
        .into_response()
    }
}

async fn handle_openai(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    record_headers(&state, "openai", &headers);
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if auth != "Bearer test-openai-key" {
        return (StatusCode::UNAUTHORIZED, "missing/invalid OpenAI bearer key").into_response();
    }

    let forced = state.force_openai_status.load(Ordering::SeqCst);
    if forced != 0 {
        let status = StatusCode::from_u16(forced as u16).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return (status, "forced upstream error").into_response();
    }

    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("gpt-4.1")
        .to_owned();
    let stream_flag = body.get("stream").and_then(Value::as_bool).unwrap_or(false);

    // Structured repair test mode triggered by response_format.type == "json_schema"
    if body.pointer("/response_format/type").and_then(Value::as_str) == Some("json_schema") {
        let schema_name = body
            .pointer("/response_format/json_schema/name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if schema_name == "always_invalid" {
            return Json(json!({
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": "{\"wrong_field\": 123}" },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60 }
            }))
            .into_response();
        }

        let attempt = state.structured_attempts.fetch_add(1, Ordering::SeqCst) + 1;
        let content = match attempt {
            1 => "not valid json at all".to_owned(),
            2 => json!({ "subsystem": "enclosure", "mass_kg": -5.0 }).to_string(),
            _ => "```json\n{\"subsystem\":\"enclosure\",\"mass_kg\":1.25,\"tier\":\"heuristic\"}\n```"
                .to_owned(),
        };
        return Json(json!({
            "model": model,
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": content },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 100 * attempt,
                "completion_tokens": 25 * attempt,
                "total_tokens": 125 * attempt
            }
        }))
        .into_response();
    }

    if stream_flag {
        let first_prompt = body
            .pointer("/messages/0/content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if first_prompt == "backpressure_flood" {
            // Emit 220 SSE frames inside a single chunk to saturate both router `inner_tx` (128)
            // and the caller's undrained `mpsc::channel(1)`.
            let mut single_chunk = String::new();
            for i in 0..220 {
                single_chunk.push_str(&format!(
                    "data: {{\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"chunk-{i} \"}},\"finish_reason\":null}}]}}\n\n"
                ));
            }
            let burst = stream::once(async move { Ok::<_, std::io::Error>(single_chunk) })
                .chain(stream::once(async {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Ok::<_, std::io::Error>("data: [DONE]\n\n".to_owned())
                }));
            return Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(burst))
                .unwrap();
        }
        let events = vec![
            Ok::<_, std::io::Error>(format!(
                "data: {{\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"CadQuery \"}},\"finish_reason\":null}}]}}\n\n"
            )),
            Ok(format!(
                "data: {{\"model\":\"{model}\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"script.\"}},\"finish_reason\":\"stop\"}}]}}\n\n"
            )),
            Ok(format!(
                "data: {{\"model\":\"{model}\",\"choices\":[],\"usage\":{{\"prompt_tokens\":1000,\"completion_tokens\":500,\"total_tokens\":1500}}}}\n\n"
            )),
            Ok("data: [DONE]\n\n".to_owned()),
        ];
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream::iter(events)))
            .unwrap()
    } else {
        Json(json!({
            "model": model,
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "OpenAI response" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500 }
        }))
        .into_response()
    }
}

async fn handle_anthropic(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    record_headers(&state, "anthropic", &headers);
    let key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let ver = headers
        .get("anthropic-version")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if key != "test-anthropic-key" || ver != "2023-06-01" {
        return (StatusCode::UNAUTHORIZED, "missing/invalid Anthropic headers").into_response();
    }

    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("claude-sonnet-4-20250514")
        .to_owned();
    let stream_flag = body.get("stream").and_then(Value::as_bool).unwrap_or(false);

    if stream_flag {
        let events = vec![
            Ok::<_, std::io::Error>(format!(
                "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"model\":\"{model}\",\"usage\":{{\"input_tokens\":400}}}}}}\n\n"
            )),
            Ok(
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Prior art \"}}\n\n"
                    .to_owned(),
            ),
            Ok(
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"synthesis.\"}}\n\n"
                    .to_owned(),
            ),
            Ok(
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":200}}\n\n"
                    .to_owned(),
            ),
            Ok("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_owned()),
        ];
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(stream::iter(events)))
            .unwrap()
    } else {
        Json(json!({
            "model": model,
            "content": [{ "type": "text", "text": "Prior art synthesis." }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 400, "output_tokens": 200 }
        }))
        .into_response()
    }
}

async fn handle_gemini(
    State(state): State<Arc<MockServerState>>,
    Path(model_action): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if model_action.ends_with(":streamGenerateContent") {
        handle_gemini_stream(State(state), headers, Json(body)).await
    } else {
        handle_gemini_unary(State(state), headers, Json(body)).await
    }
}

async fn handle_gemini_unary(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
    Json(_body): Json<Value>,
) -> Response {
    record_headers(&state, "gemini", &headers);
    let key = headers
        .get("x-goog-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if key != "test-gemini-key" {
        return (StatusCode::UNAUTHORIZED, "missing/invalid x-goog-api-key").into_response();
    }
    Json(json!({
        "candidates": [{
            "content": { "role": "model", "parts": [{ "text": "Gemini packet draft." }] },
            "finishReason": "STOP"
        }],
        "usageMetadata": {
            "promptTokenCount": 300,
            "candidatesTokenCount": 100,
            "totalTokenCount": 400
        }
    }))
    .into_response()
}

async fn handle_gemini_stream(
    State(state): State<Arc<MockServerState>>,
    headers: HeaderMap,
    Json(_body): Json<Value>,
) -> Response {
    record_headers(&state, "gemini_stream", &headers);
    let key = headers
        .get("x-goog-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if key != "test-gemini-key" {
        return (StatusCode::UNAUTHORIZED, "missing/invalid x-goog-api-key").into_response();
    }
    let events = vec![
        Ok::<_, std::io::Error>(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Gemini \"}]}}]}\n\n"
                .to_owned(),
        ),
        Ok(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"stream.\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":300,\"candidatesTokenCount\":100,\"totalTokenCount\":400}}\n\n"
                .to_owned(),
        ),
    ];
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream::iter(events)))
        .unwrap()
}

fn build_test_toml(base_url: &str, gate_section: &str, budget_section: &str) -> String {
    format!(
        r#"
[llm]
default_profile = "cloud_reasoning"
default_timeout_ms = 10000
max_structured_repair_retries = 2

{gate_section}
{budget_section}

[llm.providers.ollama_local]
kind = "ollama"
locality = "local"
base_url = "{base_url}/ollama"
credential = {{ kind = "none" }}

[llm.providers.anthropic_cloud]
kind = "anthropic"
locality = "cloud"
base_url = "{base_url}/anthropic"
api_version = "2023-06-01"
credential = {{ kind = "env", var = "ANTHROPIC_API_KEY" }}

[llm.providers.openai_cloud]
kind = "openai"
locality = "cloud"
base_url = "{base_url}/openai/v1"
credential = {{ kind = "keychain", service = "eng-harness", account = "openai" }}

[llm.providers.gemini_cloud]
kind = "gemini"
locality = "cloud"
base_url = "{base_url}/gemini/v1beta"
credential = {{ kind = "env", var = "GEMINI_API_KEY" }}

[llm.profiles.local_fast]
provider = "ollama_local"
model = "qwen2.5:14b"
input_usd_per_1m = 0.0
output_usd_per_1m = 0.0

[llm.profiles.cloud_reasoning]
provider = "anthropic_cloud"
model = "claude-sonnet-4-20250514"
input_usd_per_1m = 3.0
output_usd_per_1m = 15.0

[llm.profiles.cloud_codegen]
provider = "openai_cloud"
model = "gpt-4.1"
input_usd_per_1m = 2.0
output_usd_per_1m = 8.0

[llm.profiles.cloud_fast]
provider = "gemini_cloud"
model = "gemini-2.5-flash"
input_usd_per_1m = 0.15
output_usd_per_1m = 0.60

[llm.routing.stages]
prior_art = "cloud_reasoning"
domain_engineering = "cloud_codegen"
master_packet = "cloud_fast"

[llm.routing.tasks]
log_summarization = "local_fast"
ledger_extraction = "local_fast"
parametric_codegen = "cloud_codegen"
"#
    )
}

fn test_secrets() -> Arc<MapSecretResolver> {
    Arc::new(
        MapSecretResolver::new()
            .with_env("ANTHROPIC_API_KEY", "test-anthropic-key")
            .with_env("GEMINI_API_KEY", "test-gemini-key")
            .with_keychain("eng-harness", "openai", "test-openai-key"),
    )
}

#[test]
fn toml_defaults_to_wait_and_rejects_plaintext_api_key() {
    let valid_toml = build_test_toml("http://127.0.0.1:9999", "", "");
    let cfg = LlmConfig::from_toml_str(&valid_toml).expect("valid config");
    assert_eq!(cfg.local_gate.on_paused, LocalPausePolicy::Wait);
    assert_eq!(cfg.local_gate.wait_timeout_ms, 30_000);

    // Plaintext api_key must be rejected by deny_unknown_fields.
    let bad_toml = r#"
[llm]
default_profile = "p"
[llm.providers.openai]
kind = "openai"
locality = "cloud"
base_url = "https://api.openai.com/v1"
api_key = "sk-plaintext-forbidden"
[llm.profiles.p]
provider = "openai"
model = "gpt-4.1"
"#;
    assert!(LlmConfig::from_toml_str(bad_toml).is_err());

    // SecretString redacts Debug output.
    let secret = SecretString::new("super-secret-value");
    let dbg = format!("{secret:?}");
    assert!(!dbg.contains("super-secret-value"));
    assert!(dbg.contains("REDACTED"));

    // Plaintext auth headers in extra_headers must be rejected.
    let bad_header_toml = r#"
[llm]
default_profile = "p"
[llm.providers.openai]
kind = "openai"
locality = "cloud"
base_url = "https://api.openai.com/v1"
extra_headers = { "Authorization" = "Bearer sk-hardcoded" }
[llm.profiles.p]
provider = "openai"
model = "gpt-4.1"
"#;
    assert!(LlmConfig::from_toml_str(bad_header_toml).is_err());

    // Embedded URL credentials (userinfo or ?key=...) must be rejected.
    let bad_url_toml = r#"
[llm]
default_profile = "p"
[llm.providers.gemini]
kind = "gemini"
locality = "cloud"
base_url = "https://generativelanguage.googleapis.com/v1beta?key=AIzaHardcoded"
[llm.profiles.p]
provider = "gemini"
model = "gemini-2.5-flash"
"#;
    assert!(LlmConfig::from_toml_str(bad_url_toml).is_err());
}

#[tokio::test]
async fn hybrid_routing_streams_across_ollama_anthropic_openai_gemini_with_accounting() {
    let state = Arc::new(MockServerState::default());
    let base_url = spawn_mock_llm_server(Arc::clone(&state)).await;
    let cfg = LlmConfig::from_toml_str(&build_test_toml(&base_url, "", "")).unwrap();
    let router: Arc<dyn LlmRouter> =
        Arc::new(HybridLlmRouter::with_secret_resolver(cfg, test_secrets()).unwrap());
    let mut events_rx = router.subscribe_events();

    let iter_id = IterationId::new();
    let thread_id = ThreadId::new();

    // 1. Local Ollama streaming for LogSummarization
    let (tx, mut rx) = mpsc::channel(16);
    let local_msg_id = MessageId::new();
    let local_res = router
        .stream_complete(
            RoutingContext {
                iteration_id: Some(iter_id),
                thread_id: Some(thread_id),
                message_id: Some(local_msg_id),
                stage: Stage::DomainEngineering,
                domain: Domain::Mechanical,
                task: RoutingTask::LogSummarization,
            },
            CompletionRequest {
                messages: vec![ChatMessage::user("Summarize solver output")],
                ..Default::default()
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("ollama stream");
    assert_eq!(local_res.route.locality, ProviderLocality::Local);
    assert_eq!(local_res.response.content, "Local summary.");
    assert_eq!(local_res.response.usage.total_tokens, 150);

    let mut local_deltas = String::new();
    while let Some(ev) = rx.recv().await {
        if let StreamEvent::TextDelta { chunk, .. } = ev {
            local_deltas.push_str(&chunk);
        }
    }
    assert_eq!(local_deltas, "Local summary.");

    // 2. Cloud Anthropic streaming for Stage 1 Prior Art
    let (tx, mut rx) = mpsc::channel(16);
    let anth_res = router
        .stream_complete(
            RoutingContext {
                iteration_id: Some(iter_id),
                thread_id: Some(thread_id),
                message_id: Some(MessageId::new()),
                stage: Stage::PriorArt,
                domain: Domain::System,
                task: RoutingTask::GeneralChat,
            },
            CompletionRequest {
                system_prompt: Some("You are a research engineer.".to_owned()),
                messages: vec![ChatMessage::user("Survey prior art")],
                ..Default::default()
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("anthropic stream");
    assert_eq!(anth_res.route.provider_id, "anthropic_cloud");
    assert_eq!(anth_res.response.content, "Prior art synthesis.");
    let mut saw_completed_cost = false;
    while let Some(ev) = rx.recv().await {
        if let StreamEvent::Completed { usage, .. } = ev {
            assert!(usage.cost_usd.unwrap_or(0.0) > 0.0);
            saw_completed_cost = true;
        }
    }
    assert!(saw_completed_cost);

    // 3. Cloud OpenAI streaming for Stage 4 ParametricCodegen (keychain credential)
    let (tx, mut rx) = mpsc::channel(16);
    let openai_res = router
        .stream_complete(
            RoutingContext {
                iteration_id: Some(iter_id),
                thread_id: Some(thread_id),
                message_id: Some(MessageId::new()),
                stage: Stage::DomainEngineering,
                domain: Domain::Mechanical,
                task: RoutingTask::ParametricCodegen,
            },
            CompletionRequest {
                messages: vec![ChatMessage::user("Generate CadQuery bracket")],
                ..Default::default()
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("openai stream");
    assert_eq!(openai_res.route.provider_id, "openai_cloud");
    assert_eq!(openai_res.response.content, "CadQuery script.");
    while rx.recv().await.is_some() {}

    // 4. Cloud Gemini streaming for Stage 6 MasterPacket
    let (tx, mut rx) = mpsc::channel(16);
    let gemini_res = router
        .stream_complete(
            RoutingContext {
                iteration_id: Some(iter_id),
                thread_id: Some(thread_id),
                message_id: Some(MessageId::new()),
                stage: Stage::MasterPacket,
                domain: Domain::System,
                task: RoutingTask::GeneralChat,
            },
            CompletionRequest {
                messages: vec![ChatMessage::user("Draft executive summary")],
                ..Default::default()
            },
            tx,
            CancellationToken::new(),
        )
        .await
        .expect("gemini stream");
    assert_eq!(gemini_res.route.provider_id, "gemini_cloud");
    assert_eq!(gemini_res.response.content, "Gemini stream.");
    while rx.recv().await.is_some() {}

    // Verify per-iteration and per-message accounting
    let summary = router.iteration_usage(iter_id);
    assert_eq!(summary.local_calls, 1);
    assert_eq!(summary.cloud_calls, 3);
    assert_eq!(summary.total_usage.total_tokens, 150 + 600 + 1500 + 400);
    assert!(summary.total_usage.cost_usd.unwrap_or(0.0) > 0.005);
    assert_eq!(
        router.message_usage(local_msg_id).unwrap().total_tokens,
        150
    );

    // Verify transparency events contain no leaked secrets and convert cleanly to GUI blocks
    let mut dispatched_count = 0usize;
    while let Ok(ev) = events_rx.try_recv() {
        let serialized = serde_json::to_string(&ev).unwrap();
        assert!(!serialized.contains("test-openai-key"));
        assert!(!serialized.contains("test-anthropic-key"));
        assert!(!serialized.contains("test-gemini-key"));
        if let Some(block) = ev.to_transparency_block_json() {
            assert_eq!(block["kind"], "raw_prompt");
            dispatched_count += 1;
        }
    }
    assert_eq!(dispatched_count, 4);
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
struct SubsystemCheck {
    subsystem: String,
    mass_kg: f64,
    tier: String,
}

#[tokio::test]
async fn structured_output_repair_accounts_every_attempt_and_propagates_exhaustion() {
    let state = Arc::new(MockServerState::default());
    let base_url = spawn_mock_llm_server(Arc::clone(&state)).await;
    let cfg = LlmConfig::from_toml_str(&build_test_toml(&base_url, "", "")).unwrap();
    let router: Arc<dyn LlmRouter> =
        Arc::new(HybridLlmRouter::with_secret_resolver(cfg, test_secrets()).unwrap());
    let mut events_rx = router.subscribe_events();

    let schema = json!({
        "type": "object",
        "required": ["subsystem", "mass_kg", "tier"],
        "properties": {
            "subsystem": { "type": "string" },
            "mass_kg": { "type": "number", "minimum": 0.01 },
            "tier": { "type": "string", "enum": ["heuristic", "solver"] }
        },
        "additionalProperties": false
    });

    let iter_id = IterationId::new();
    let msg_id = MessageId::new();

    // Uses LlmRouterExt::complete_structured directly over `Arc<dyn LlmRouter>`!
    let resp = router
        .complete_structured::<SubsystemCheck>(
            RoutingContext {
                iteration_id: Some(iter_id),
                thread_id: None,
                message_id: Some(msg_id),
                stage: Stage::DomainEngineering,
                domain: Domain::Mechanical,
                task: RoutingTask::ParametricCodegen,
            },
            CompletionRequest {
                messages: vec![ChatMessage::user("Output subsystem check JSON")],
                ..Default::default()
            },
            StructuredOutputSpec::new("subsystem_check", schema.clone()),
            CancellationToken::new(),
        )
        .await
        .expect("third attempt should pass schema");

    assert_eq!(resp.attempts.len(), 3);
    assert_eq!(
        resp.parsed,
        SubsystemCheck {
            subsystem: "enclosure".to_owned(),
            mass_kg: 1.25,
            tier: "heuristic".to_owned(),
        }
    );

    // Attempts had 125 + 250 + 375 = 750 total tokens; ALL 3 must be recorded in UsageTracker!
    assert_eq!(resp.total_usage.total_tokens, 750);
    let iter_summary = router.iteration_usage(iter_id);
    assert_eq!(iter_summary.cloud_calls, 3);
    assert_eq!(iter_summary.total_usage.total_tokens, 750);
    assert_eq!(router.message_usage(msg_id).unwrap().total_tokens, 750);

    // Every repair attempt emitted RequestDispatched + ResponseFinished.
    let mut dispatched = 0usize;
    let mut finished = 0usize;
    while let Ok(ev) = events_rx.try_recv() {
        match ev {
            LlmTransparencyEvent::RequestDispatched { .. } => dispatched += 1,
            LlmTransparencyEvent::ResponseFinished { .. } => finished += 1,
            _ => {}
        }
    }
    assert_eq!(dispatched, 3);
    assert_eq!(finished, 3);

    // Exhausted repair retries must return SchemaValidation (never swallow).
    let err = router
        .complete_structured::<SubsystemCheck>(
            RoutingContext::for_stage(
                Stage::DomainEngineering,
                Domain::Mechanical,
                RoutingTask::ParametricCodegen,
            ),
            CompletionRequest {
                messages: vec![ChatMessage::user("Force schema failure")],
                ..Default::default()
            },
            StructuredOutputSpec::new("always_invalid", schema).with_max_repair_retries(1),
            CancellationToken::new(),
        )
        .await
        .expect_err("schema exhaustion must error");
    assert!(matches!(err, LlmError::SchemaValidation { .. }));
}

#[tokio::test]
async fn local_inference_gate_wait_drain_fallback_and_failfast() {
    let state = Arc::new(MockServerState::default());
    let base_url = spawn_mock_llm_server(Arc::clone(&state)).await;

    // --- 1. Default Wait policy + LocalGateChanged + cancellation while waiting ---
    let cfg_wait = LlmConfig::from_toml_str(&build_test_toml(
        &base_url,
        "[llm.local_gate]\non_paused = \"wait\"\nwait_timeout_ms = 5000",
        "",
    ))
    .unwrap();
    let router_wait = Arc::new(HybridLlmRouter::with_secret_resolver(cfg_wait, test_secrets()).unwrap());
    let mut ev_rx = router_wait.subscribe_events();
    let gate = router_wait.local_inference_gate();

    let pause_guard = gate.pause_local_inference("CalculiX FEA running");
    assert!(gate.is_paused());

    // Cancelled waiter returns LlmError::Cancelled promptly.
    let cancel_tok = CancellationToken::new();
    let cancel_clone = cancel_tok.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        cancel_clone.cancel();
    });
    let cancelled = router_wait
        .complete(
            RoutingContext::for_stage(
                Stage::DomainEngineering,
                Domain::Mechanical,
                RoutingTask::LogSummarization,
            ),
            CompletionRequest {
                messages: vec![ChatMessage::user("wait then cancel")],
                ..Default::default()
            },
            cancel_tok,
        )
        .await;
    assert!(matches!(cancelled, Err(LlmError::Cancelled)));

    // Waiter resumes cleanly when pause guard drops.
    let router_clone = Arc::clone(&router_wait);
    let waiter_handle = tokio::spawn(async move {
        router_clone
            .complete(
                RoutingContext::for_stage(
                    Stage::DomainEngineering,
                    Domain::Mechanical,
                    RoutingTask::LogSummarization,
                ),
                CompletionRequest {
                    messages: vec![ChatMessage::user("wait then resume")],
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!waiter_handle.is_finished());
    drop(pause_guard);
    let resumed = waiter_handle.await.unwrap().expect("resumed local call");
    assert_eq!(resumed.route.locality, ProviderLocality::Local);
    assert!(!resumed.route.fell_back_from_paused_local);

    let mut saw_paused = false;
    let mut saw_resumed = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if let LlmTransparencyEvent::LocalGateChanged { paused, .. } = ev {
            if paused {
                saw_paused = true;
            } else {
                saw_resumed = true;
            }
        }
    }
    assert!(saw_paused && saw_resumed);

    // --- 2. pause_and_drain waits for active local request to complete ---
    state.local_delay_ms.store(180, Ordering::SeqCst);
    let router_drain = Arc::clone(&router_wait);
    let in_flight = tokio::spawn(async move {
        router_drain
            .complete(
                RoutingContext::for_stage(
                    Stage::DomainEngineering,
                    Domain::Mechanical,
                    RoutingTask::LogSummarization,
                ),
                CompletionRequest {
                    messages: vec![ChatMessage::user("slow local request")],
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    let drained_guard = gate
        .pause_and_drain("OpenFOAM CFD", Duration::from_secs(2))
        .await
        .expect("drain should complete");
    assert_eq!(gate.state().active_local_requests, 0);
    assert!(in_flight.await.unwrap().is_ok());
    drop(drained_guard);
    state.local_delay_ms.store(0, Ordering::SeqCst);

    // --- 3. FallbackToCloud policy emits fell_back_from_paused_local = true ---
    let cfg_fb = LlmConfig::from_toml_str(&build_test_toml(
        &base_url,
        "[llm.local_gate]\non_paused = \"fallback_to_cloud\"\nfallback_profile = \"cloud_fast\"",
        "",
    ))
    .unwrap();
    let router_fb = HybridLlmRouter::with_secret_resolver(cfg_fb, test_secrets()).unwrap();
    let mut fb_rx = router_fb.subscribe_events();
    let _guard_fb = router_fb.local_inference_gate().pause_local_inference("FEA");

    let fb_res = router_fb
        .complete(
            RoutingContext::for_stage(
                Stage::DomainEngineering,
                Domain::Mechanical,
                RoutingTask::LogSummarization,
            ),
            CompletionRequest {
                messages: vec![ChatMessage::user("fallback to gemini")],
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("cloud fallback");
    assert_eq!(fb_res.route.locality, ProviderLocality::Cloud);
    assert_eq!(fb_res.route.profile_name, "cloud_fast");
    assert!(fb_res.route.fell_back_from_paused_local);

    let mut saw_fb_event = false;
    while let Ok(ev) = fb_rx.try_recv() {
        if let LlmTransparencyEvent::RequestDispatched {
            fell_back_from_paused_local,
            ..
        } = ev
        {
            if fell_back_from_paused_local {
                saw_fb_event = true;
            }
        }
    }
    assert!(saw_fb_event);

    // --- 4. FailFast policy returns LocalInferencePaused ---
    let cfg_ff = LlmConfig::from_toml_str(&build_test_toml(
        &base_url,
        "[llm.local_gate]\non_paused = \"fail_fast\"",
        "",
    ))
    .unwrap();
    let router_ff = HybridLlmRouter::with_secret_resolver(cfg_ff, test_secrets()).unwrap();
    let _guard_ff = router_ff
        .local_inference_gate()
        .pause_local_inference("ngspice");
    let ff_err = router_ff
        .complete(
            RoutingContext::for_stage(
                Stage::DomainEngineering,
                Domain::Mechanical,
                RoutingTask::LedgerExtraction,
            ),
            CompletionRequest {
                messages: vec![ChatMessage::user("fail fast")],
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("must fail fast when paused");
    assert!(matches!(ff_err, LlmError::LocalInferencePaused { .. }));
}

#[tokio::test]
async fn auth_http_and_budget_errors_are_surfaced_without_swallowing() {
    let state = Arc::new(MockServerState::default());
    let base_url = spawn_mock_llm_server(Arc::clone(&state)).await;

    // Missing secret -> LlmError::Secret
    let cfg = LlmConfig::from_toml_str(&build_test_toml(&base_url, "", "")).unwrap();
    let empty_secrets = Arc::new(MapSecretResolver::new());
    let router_no_keys = HybridLlmRouter::with_secret_resolver(cfg, empty_secrets).unwrap();
    let secret_err = router_no_keys
        .complete(
            RoutingContext::for_stage(Stage::PriorArt, Domain::System, RoutingTask::GeneralChat),
            CompletionRequest {
                messages: vec![ChatMessage::user("needs key")],
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("missing credential must fail");
    assert!(matches!(secret_err, LlmError::Secret(_)));

    // Forced HTTP 503 -> LlmError::HttpStatus { status: 503 }
    state.force_openai_status.store(503, Ordering::SeqCst);
    let cfg_budget = LlmConfig::from_toml_str(&build_test_toml(
        &base_url,
        "",
        "[llm.budget]\nwarn_iteration_usd = 0.001\nhard_limit_iteration_usd = 0.005",
    ))
    .unwrap();
    let router = HybridLlmRouter::with_secret_resolver(cfg_budget, test_secrets()).unwrap();
    let http_err = router
        .complete(
            RoutingContext::for_stage(
                Stage::DomainEngineering,
                Domain::Mechanical,
                RoutingTask::ParametricCodegen,
            ),
            CompletionRequest {
                messages: vec![ChatMessage::user("trigger 503")],
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("HTTP 503 must error");
    assert!(matches!(
        http_err,
        LlmError::HttpStatus { status: 503, .. }
    ));

    // Hard budget enforcement after spending >= $0.005 (OpenAI call costs $0.006)
    state.force_openai_status.store(0, Ordering::SeqCst);
    let iter_id = IterationId::new();
    let first = router
        .complete(
            RoutingContext {
                iteration_id: Some(iter_id),
                thread_id: None,
                message_id: None,
                stage: Stage::DomainEngineering,
                domain: Domain::Mechanical,
                task: RoutingTask::ParametricCodegen,
            },
            CompletionRequest {
                messages: vec![ChatMessage::user("first call")],
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("first call under pre-flight limit");
    assert!(first.response.usage.cost_usd.unwrap() > 0.005);
    assert!(router.iteration_usage(iter_id).budget_warning_triggered);

    let budget_err = router
        .complete(
            RoutingContext {
                iteration_id: Some(iter_id),
                thread_id: None,
                message_id: None,
                stage: Stage::DomainEngineering,
                domain: Domain::Mechanical,
                task: RoutingTask::ParametricCodegen,
            },
            CompletionRequest {
                messages: vec![ChatMessage::user("second call blocked by budget")],
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("second call must exceed hard budget");
    assert!(matches!(budget_err, LlmError::BudgetExceeded { .. }));

    // Mid-stream Ollama NDJSON error must never be swallowed as an empty success.
    let (tx_err, _rx_err) = mpsc::channel(8);
    let ollama_stream_err = router
        .stream_complete(
            RoutingContext::for_stage(
                Stage::DomainEngineering,
                Domain::Mechanical,
                RoutingTask::LogSummarization,
            ),
            CompletionRequest {
                messages: vec![ChatMessage::user("ollama_midstream_error")],
                ..Default::default()
            },
            tx_err,
            CancellationToken::new(),
        )
        .await
        .expect_err("mid-stream Ollama error must fail");
    assert!(matches!(ollama_stream_err, LlmError::ProviderProtocol { .. }));

    // Backpressure cancellation race: capacity-1 channel that is NEVER drained by caller
    // must still abort promptly when `cancel` fires instead of deadlocking inside `tx.send`.
    let (tx_full, _rx_undrained) = mpsc::channel(1);
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel_bg.cancel();
    });
    let t0 = std::time::Instant::now();
    let bp_res = router
        .stream_complete(
            RoutingContext::for_stage(
                Stage::DomainEngineering,
                Domain::Mechanical,
                RoutingTask::ParametricCodegen,
            ),
            CompletionRequest {
                messages: vec![ChatMessage::user("backpressure_flood")],
                ..Default::default()
            },
            tx_full,
            cancel,
        )
        .await;
    assert!(matches!(bp_res, Err(LlmError::Cancelled)));
    assert!(t0.elapsed() < Duration::from_secs(2));
}
