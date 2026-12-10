//! WP3 HTTP/SSE MCP integration tests using an ephemeral `axum` mock MCP server.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::StreamExt;
use harness_mcp::{
    MapSecretResolver, McpConfig, McpError, McpHost, McpSupervisor, McpTransparencyEvent,
    RecordingEventSink, RpcCallStatus, ToolCallRequest,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

struct MockHttpMcpState {
    sse_tx: broadcast::Sender<(String, String)>,
    cancelled_ids: Mutex<Vec<Value>>,
}

impl MockHttpMcpState {
    fn new() -> Self {
        let (sse_tx, _) = broadcast::channel(128);
        Self {
            sse_tx,
            cancelled_ids: Mutex::new(Vec::new()),
        }
    }
}

fn check_auth(headers: &HeaderMap) -> bool {
    let bearer_ok = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        == Some("Bearer sse-secret-token");
    let custom_ok = headers
        .get("x-workspace-key")
        .and_then(|v| v.to_str().ok())
        == Some("ws-key-42");
    bearer_ok && custom_ok
}

async fn handle_sse(
    State(state): State<Arc<MockHttpMcpState>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if !check_auth(&headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized SSE connection").into_response();
    }

    let rx = state.sse_tx.subscribe();
    let initial = futures_util::stream::once(async {
        Ok::<Event, Infallible>(Event::default().event("endpoint").data("/messages?session=test1"))
    });
    let updates = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok((ev_name, data)) => {
                    return Some((Ok::<Event, Infallible>(Event::default().event(ev_name).data(data)), rx));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });

    Sse::new(initial.chain(updates))
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn handle_messages(
    State(state): State<Arc<MockHttpMcpState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> axum::response::Response {
    if !check_auth(&headers) {
        return (StatusCode::UNAUTHORIZED, "unauthorized POST").into_response();
    }

    let method = body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let id = body.get("id").cloned();
    let params = body.get("params").cloned().unwrap_or(Value::Null);

    if method == "notifications/cancelled" {
        if let Some(req_id) = params.get("requestId") {
            state.cancelled_ids.lock().unwrap().push(req_id.clone());
        }
        return StatusCode::ACCEPTED.into_response();
    }
    if method == "notifications/initialized" {
        return StatusCode::ACCEPTED.into_response();
    }

    let sse_tx = state.sse_tx.clone();
    tokio::spawn(async move {
        match method.as_str() {
            "initialize" => {
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "mock-http-sse-mcp", "version": "1.0.0" }
                    }
                });
                let _ = sse_tx.send(("message".to_owned(), reply.to_string()));
            }
            "ping" => {
                let reply = json!({ "jsonrpc": "2.0", "id": id, "result": {} });
                let _ = sse_tx.send(("message".to_owned(), reply.to_string()));
            }
            "tools/list" => {
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "tools": [
                            {
                                "name": "search_patents",
                                "description": "Search prior art patents",
                                "inputSchema": { "type": "object" }
                            },
                            {
                                "name": "slow_search",
                                "description": "Slow search for timeout/cancel tests",
                                "inputSchema": { "type": "object" }
                            }
                        ]
                    }
                });
                let _ = sse_tx.send(("message".to_owned(), reply.to_string()));
            }
            "tools/call" => {
                let tool_name = params.get("name").and_then(Value::as_str).unwrap_or_default();
                match tool_name {
                    "search_patents" => {
                        let query = params
                            .pointer("/arguments/query")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": format!("Patent hit for {query}") }],
                                "isError": false
                            }
                        });
                        let _ = sse_tx.send(("message".to_owned(), reply.to_string()));
                    }
                    "slow_search" => {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "content": [], "isError": false }
                        });
                        let _ = sse_tx.send(("message".to_owned(), reply.to_string()));
                    }
                    _ => {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "unknown tool" }
                        });
                        let _ = sse_tx.send(("message".to_owned(), reply.to_string()));
                    }
                }
            }
            _ => {}
        }
    });

    StatusCode::ACCEPTED.into_response()
}

async fn spawn_mock_http_mcp(state: Arc<MockHttpMcpState>) -> String {
    let app = Router::new()
        .route("/sse", get(handle_sse))
        .route("/messages", post(handle_messages))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/sse")
}

fn http_sse_toml(sse_url: &str, call_timeout_ms: u64) -> String {
    format!(
        r#"
[mcp]
default_startup_timeout_ms = 5000
default_call_timeout_ms = {call_timeout_ms}
health_check_timeout_ms = 2000

[mcp.servers.prior_art_search]
transport = "http_sse"
url = "{sse_url}"
auto_start = true
call_timeout_ms = {call_timeout_ms}
headers = {{ "X-Client" = "eng-harness" }}
bearer_secret = {{ kind = "env", var = "SEARCH_MCP_TOKEN" }}
header_secrets = {{ "X-Workspace-Key" = {{ kind = "keychain", service = "eng-harness", account = "search_ws" }} }}
"#
    )
}

#[tokio::test]
async fn http_sse_auth_handshake_tool_calls_transparency_and_shutdown() {
    // Reject hardcoded auth headers or query secrets in `[mcp]` config validation.
    let bad_hdr = r#"
[mcp.servers.bad]
transport = "http_sse"
url = "http://127.0.0.1:8787/sse"
headers = { "Authorization" = "Bearer hardcoded" }
"#;
    assert!(McpConfig::from_toml_str(bad_hdr).is_err());

    let bad_url = r#"
[mcp.servers.bad]
transport = "http_sse"
url = "http://127.0.0.1:8787/sse?api_key=hardcoded"
"#;
    assert!(McpConfig::from_toml_str(bad_url).is_err());

    let state = Arc::new(MockHttpMcpState::new());
    let sse_url = spawn_mock_http_mcp(Arc::clone(&state)).await;

    // 1. Missing secret fails loudly without hanging.
    let cfg_missing = McpConfig::from_toml_str(&http_sse_toml(&sse_url, 5_000)).unwrap();
    let sup_missing =
        McpSupervisor::with_secret_resolver(cfg_missing, Arc::new(MapSecretResolver::new()))
            .unwrap();
    assert!(matches!(
        sup_missing.start_all().await,
        Err(McpError::Secret(_))
    ));

    // 2. Valid env + keychain secrets connect, handshake, discover tools, call tool, and ping.
    let cfg = McpConfig::from_toml_str(&http_sse_toml(&sse_url, 5_000)).unwrap();
    let secrets = Arc::new(
        MapSecretResolver::new()
            .with_env("SEARCH_MCP_TOKEN", "sse-secret-token")
            .with_keychain("eng-harness", "search_ws", "ws-key-42"),
    );
    let supervisor = McpSupervisor::with_secret_resolver(cfg, secrets).unwrap();
    let recorder = Arc::new(RecordingEventSink::new());
    supervisor.add_event_sink(Arc::clone(&recorder) as Arc<dyn harness_mcp::McpEventSink>);

    let started = supervisor.start_all().await.expect("connect HTTP/SSE");
    assert_eq!(started.len(), 1);
    assert!(started[0].healthy);
    assert_eq!(started[0].tool_count, 2);

    let health = supervisor.health_check("prior_art_search").await;
    assert!(health.healthy);
    assert!(health.latency_ms.is_some());

    let outcome = supervisor
        .call_tool(
            ToolCallRequest::new(
                "prior_art_search",
                "search_patents",
                json!({ "query": "regenerative cooling" }),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("search_patents call");
    assert_eq!(
        outcome.result.content[0]["text"],
        "Patent hit for regenerative cooling"
    );
    assert!(outcome.raw_request_json.contains("regenerative cooling"));
    assert!(outcome.raw_response_json.contains("Patent hit for regenerative cooling"));

    // Verify transparency blocks contain raw frames, valid GUI schema, and NO leaked secrets.
    let events = recorder.snapshot();
    let mut saw_tool_req = false;
    let mut saw_tool_resp = false;
    for ev in &events {
        let serialized = serde_json::to_string(ev).unwrap();
        assert!(!serialized.contains("sse-secret-token"));
        assert!(!serialized.contains("ws-key-42"));

        let block = ev.to_transparency_block_json();
        match ev {
            McpTransparencyEvent::JsonRpcRequestSent {
                tool_name: Some(t),
                raw_json,
                ..
            } if t == "search_patents" => {
                assert_eq!(block["kind"], "mcp_json_rpc");
                assert!(raw_json.contains("regenerative cooling"));
                saw_tool_req = true;
            }
            McpTransparencyEvent::JsonRpcResponseReceived {
                tool_name: Some(t),
                outcome: RpcCallStatus::Ok,
                raw_json: Some(raw),
                ..
            } if t == "search_patents" => {
                assert_eq!(block["kind"], "mcp_json_rpc");
                assert!(raw.contains("Patent hit for regenerative cooling"));
                saw_tool_resp = true;
            }
            _ => {}
        }
    }
    assert!(saw_tool_req && saw_tool_resp);

    // 3. CancellationToken aborts promptly and notifies server via `notifications/cancelled`.
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel_bg.cancel();
    });

    let t0 = Instant::now();
    let cancel_res = supervisor
        .call_tool(
            ToolCallRequest::new("prior_art_search", "slow_search", json!({})),
            cancel,
        )
        .await;
    assert!(matches!(cancel_res, Err(McpError::Cancelled { .. })));
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert!(!state.cancelled_ids.lock().unwrap().is_empty());

    // 4. Hard per-call timeout aborts promptly and emits TimedOut.
    let timeout_res = supervisor
        .call_tool(
            ToolCallRequest::new("prior_art_search", "slow_search", json!({}))
                .with_timeout_ms(150),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(timeout_res, Err(McpError::Timeout { .. })));
    assert!(recorder.snapshot().iter().any(|ev| matches!(
        ev,
        McpTransparencyEvent::JsonRpcResponseReceived {
            outcome: RpcCallStatus::TimedOut,
            ..
        }
    )));

    // 5. Clean transport shutdown during an active call does NOT send spurious `notifications/cancelled`,
    //    and subsequent `start_server` works cleanly after `shutdown_all()`.
    let cancelled_before_shutdown = state.cancelled_ids.lock().unwrap().len();
    let sup_arc = Arc::new(supervisor);
    let sup_inflight = Arc::clone(&sup_arc);
    let inflight_call = tokio::spawn(async move {
        sup_inflight
            .call_tool(
                ToolCallRequest::new("prior_art_search", "slow_search", json!({})),
                CancellationToken::new(),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    sup_arc.shutdown_all().await.expect("shutdown_all");
    let inflight_res = inflight_call.await.unwrap();
    assert!(inflight_res.is_err());
    assert_eq!(
        state.cancelled_ids.lock().unwrap().len(),
        cancelled_before_shutdown,
        "shutdown_all must not transmit notifications/cancelled after host shutdown"
    );

    let after_health = sup_arc.health_check("prior_art_search").await;
    assert!(!after_health.healthy);

    let restarted = sup_arc
        .start_server("prior_art_search")
        .await
        .expect("start_server after shutdown_all");
    assert!(restarted.healthy);
    sup_arc.shutdown_all().await.expect("final shutdown_all");
}
