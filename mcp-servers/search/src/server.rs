//! Pure-Rust stdio JSON-RPC 2.0 Model Context Protocol (MCP) server for `mcp-servers/search`.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::providers::{
    AcademicSearchArgs, PatentSearchArgs, SearchEngine, SearchError, WebSearchArgs,
};

pub const PROTOCOL_VERSION: &str = "2024-11-05";

/// Returns the canonical MCP `tools/list` schema definitions exposed by `mcp-servers/search`.
#[must_use]
pub fn tool_definitions() -> Value {
    json!({
        "tools": [
            {
                "name": "search_web",
                "description": "Live web search for commercial products, datasheets, engineering guides, and open-source repositories. Returns normalized citation JSON and a BibTeX bundle.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "minLength": 2,
                            "description": "Search query string"
                        },
                        "max_results": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 20,
                            "default": 5
                        },
                        "domain_filter": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional list of domains to restrict search results"
                        }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }
            },
            {
                "name": "search_academic_papers",
                "description": "Searches arXiv and Semantic Scholar for academic literature and preprints, deduplicating entries and returning normalized citation JSON + BibTeX.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "minLength": 2,
                            "description": "Technical literature query"
                        },
                        "sources": {
                            "type": "array",
                            "items": {
                                "type": "string",
                                "enum": ["arxiv", "semantic_scholar"]
                            },
                            "default": ["arxiv", "semantic_scholar"]
                        },
                        "max_results": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 20,
                            "default": 5
                        },
                        "year_from": {
                            "type": "integer",
                            "minimum": 1900,
                            "maximum": 2100
                        }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }
            },
            {
                "name": "search_patents",
                "description": "Searches patent and prior-art records (USPTO PatentsView / configured patent API) returning normalized citation JSON + @patent BibTeX.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "minLength": 2,
                            "description": "Patent abstract/technical search query"
                        },
                        "max_results": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 20,
                            "default": 5
                        },
                        "year_from": {
                            "type": "integer",
                            "minimum": 1900,
                            "maximum": 2100
                        },
                        "cpc_prefix": {
                            "type": "string",
                            "description": "Optional CPC classification prefix filter (e.g. H02M, B64C)"
                        }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }
            }
        ]
    })
}

/// Runs the newline-delimited JSON-RPC 2.0 MCP server loop over stdin/stdout.
pub async fn run_stdio_server(engine: Arc<SearchEngine>) -> Result<(), std::io::Error> {
    eprintln!("harness-mcp-search: ready on stdio (protocol {PROTOCOL_VERSION})");

    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = Arc::new(Mutex::new(tokio::io::stdout()));
    let inflight: Arc<Mutex<HashMap<String, CancellationToken>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let mut lines = stdin.lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                write_json_line(
                    &stdout,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("parse error: {err}") }
                    }),
                )
                .await?;
                continue;
            }
        };

        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        match method {
            "initialize" => {
                if let Some(req_id) = id {
                    write_json_line(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {
                                "protocolVersion": PROTOCOL_VERSION,
                                "capabilities": { "tools": {} },
                                "serverInfo": {
                                    "name": "harness-mcp-search",
                                    "version": env!("CARGO_PKG_VERSION")
                                }
                            }
                        }),
                    )
                    .await?;
                }
            }
            "notifications/initialized" => {}
            "notifications/cancelled" => {
                if let Some(target_id) = params.get("requestId") {
                    let key = target_id.to_string();
                    if let Some(tok) = inflight.lock().await.remove(&key) {
                        tok.cancel();
                        eprintln!("harness-mcp-search: cancelled request {key}");
                    }
                }
            }
            "ping" => {
                if let Some(req_id) = id {
                    write_json_line(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {}
                        }),
                    )
                    .await?;
                }
            }
            "tools/list" => {
                if let Some(req_id) = id {
                    write_json_line(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": tool_definitions()
                        }),
                    )
                    .await?;
                }
            }
            "tools/call" => {
                let Some(req_id) = id else {
                    continue;
                };
                let req_key = req_id.to_string();
                let cancel = CancellationToken::new();
                inflight.lock().await.insert(req_key.clone(), cancel.clone());

                let engine_cloned = Arc::clone(&engine);
                let stdout_cloned = Arc::clone(&stdout);
                let inflight_cloned = Arc::clone(&inflight);

                tokio::spawn(async move {
                    let response = tokio::select! {
                        () = cancel.cancelled() => None,
                        resp = dispatch_tool_call(&engine_cloned, &req_id, &params) => Some(resp),
                    };
                    inflight_cloned.lock().await.remove(&req_key);
                    if let Some(frame) = response {
                        let _ = write_json_line(&stdout_cloned, &frame).await;
                    }
                });
            }
            other => {
                if let Some(req_id) = id {
                    write_json_line(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": {
                                "code": -32601,
                                "message": format!("method not found: {other}")
                            }
                        }),
                    )
                    .await?;
                }
            }
        }
    }

    Ok(())
}

async fn dispatch_tool_call(engine: &SearchEngine, req_id: &Value, params: &Value) -> Value {
    let tool_name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let result = match tool_name {
        "search_web" => match serde_json::from_value::<WebSearchArgs>(arguments) {
            Ok(args) => engine.search_web(args).await,
            Err(err) => Err(SearchError::InvalidArgs(err.to_string())),
        },
        "search_academic_papers" => match serde_json::from_value::<AcademicSearchArgs>(arguments) {
            Ok(args) => engine.search_academic_papers(args).await,
            Err(err) => Err(SearchError::InvalidArgs(err.to_string())),
        },
        "search_patents" => match serde_json::from_value::<PatentSearchArgs>(arguments) {
            Ok(args) => engine.search_patents(args).await,
            Err(err) => Err(SearchError::InvalidArgs(err.to_string())),
        },
        unknown => {
            return json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32601,
                    "message": format!("unknown tool: {unknown}")
                }
            });
        }
    };

    match result {
        Ok(output) => {
            let structured = serde_json::to_value(&output).unwrap_or(Value::Null);
            let text = serde_json::to_string_pretty(&structured).unwrap_or_default();
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{ "type": "text", "text": text }],
                    "isError": false,
                    "structuredContent": structured
                }
            })
        }
        Err(SearchError::InvalidArgs(msg)) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": -32602,
                "message": msg
            }
        }),
        Err(SearchError::AllProvidersFailed {
            provider_statuses,
            message,
        }) => {
            let structured = json!({
                "tool": tool_name,
                "status": "error",
                "provider_statuses": provider_statuses,
                "error": message,
            });
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{ "type": "text", "text": message }],
                    "isError": true,
                    "structuredContent": structured
                }
            })
        }
        Err(err) => {
            let err_msg = err.to_string();
            let structured = json!({
                "tool": tool_name,
                "status": "error",
                "error": err_msg,
            });
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{ "type": "text", "text": err_msg }],
                    "isError": true,
                    "structuredContent": structured
                }
            })
        }
    }
}

async fn write_json_line(
    stdout: &Arc<Mutex<tokio::io::Stdout>>,
    value: &Value,
) -> Result<(), std::io::Error> {
    let mut line = serde_json::to_string(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    let mut guard = stdout.lock().await;
    guard.write_all(line.as_bytes()).await?;
    guard.flush().await
}
