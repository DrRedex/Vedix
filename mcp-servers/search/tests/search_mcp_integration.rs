//! End-to-end integration test for `mcp-servers/search` (`harness-mcp-search`) spawned over
//! `stdio` via `harness_mcp::McpSupervisor` against local mock Web, arXiv, Semantic Scholar,
//! and PatentsView HTTP endpoints.

use std::collections::BTreeMap;

use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use harness_core::{CitationSourceKind, NormalizedCitation};
use harness_mcp::{McpConfig, McpHost, McpServerConfig, McpSupervisor, ToolCallRequest, TransportConfig};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const SAMPLE_ARXIV_ATOM: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">
  <entry>
    <id>http://arxiv.org/abs/2402.09999v1</id>
    <published>2024-02-15T12:00:00Z</published>
    <title>Regenerative Thermal Management for Compact UAV Power Stages</title>
    <summary>Analyzes compact aluminum heat spreaders &amp; transient MOSFET junction rise.</summary>
    <author><name>Alice Mercer</name></author>
    <author><name>Kenji Sato</name></author>
    <arxiv:primary_category term="cs.RO"/>
  </entry>
</feed>"#;

async fn spawn_mock_search_apis() -> String {
    let app = Router::new()
        .route(
            "/web",
            get(|| async {
                Json(json!({
                    "web": {
                        "results": [
                            {
                                "title": "OpenDrone Compact ESC Reference Design",
                                "url": "https://github.com/opendrone/compact-esc",
                                "description": "4-layer 6S ESC reference PCB with thermal telemetry.",
                                "age": "2025-04-10"
                            },
                            {
                                "title": "TI DRV8353 Gate Driver Datasheet",
                                "url": "https://www.ti.com/product/DRV8353",
                                "description": "100V three-phase smart gate driver.",
                                "age": "2023-08-01"
                            }
                        ]
                    }
                }))
            }),
        )
        .route("/arxiv", get(|| async { SAMPLE_ARXIV_ATOM }))
        .route(
            "/s2",
            get(|| async {
                Json(json!({
                    "data": [
                        {
                            "paperId": "s2-dup-001",
                            "title": "Regenerative Thermal Management for Compact UAV Power Stages",
                            "authors": [{"name": "Alice Mercer"}],
                            "year": 2024,
                            "venue": "IEEE Transactions on Power Electronics",
                            "abstract": "Duplicate entry sharing title with arXiv preprint.",
                            "url": "https://www.semanticscholar.org/paper/s2-dup-001",
                            "externalIds": {"ArXiv": "2402.09999v1"}
                        },
                        {
                            "paperId": "s2-uniq-002",
                            "title": "High-Efficiency GaN Half-Bridge Converters for Micro-Robots",
                            "authors": [{"name": "Elena Rostova"}, {"name": "David Kim"}],
                            "year": 2025,
                            "venue": "IEEE Robotics and Automation Letters",
                            "abstract": "Demonstrates 96.4% efficiency at 25W load in 18x18mm footprint.",
                            "url": "https://www.semanticscholar.org/paper/s2-uniq-002",
                            "externalIds": {"DOI": "10.1109/LRA.2025.123456"}
                        }
                    ]
                }))
            }),
        )
        .route(
            "/patents",
            get(|| async {
                Json(json!({
                    "patents": [
                        {
                            "patent_id": "11890432",
                            "patent_title": "Integrated Tracked Chassis with Sealed Sensor Bay",
                            "patent_date": "2024-02-06",
                            "patent_abstract": "A sealed aluminum chassis isolating lidar optics from airborne dust.",
                            "assignees": [{"assignee_organization": "Apex Robotics Inc."}],
                            "inventors": [
                                {"inventor_name_first": "Marcus", "inventor_name_last": "Vance"}
                            ]
                        }
                    ]
                }))
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn search_mcp_stdio_exposes_all_tools_and_returns_normalized_citations_and_bibtex() {
    let base = spawn_mock_search_apis().await;
    let bin_path = env!("CARGO_BIN_EXE_harness-mcp-search");

    let mut env = BTreeMap::new();
    env.insert("SEARCH_WEB_BASE_URL".to_owned(), format!("{base}/web"));
    env.insert("SEARCH_ARXIV_BASE_URL".to_owned(), format!("{base}/arxiv"));
    env.insert(
        "SEARCH_SEMANTIC_SCHOLAR_BASE_URL".to_owned(),
        format!("{base}/s2"),
    );
    env.insert(
        "SEARCH_PATENT_BASE_URL".to_owned(),
        format!("{base}/patents"),
    );

    let mut servers = BTreeMap::new();
    servers.insert(
        "search".to_owned(),
        McpServerConfig {
            auto_start: true,
            startup_timeout_ms: Some(10_000),
            call_timeout_ms: Some(10_000),
            kill_on_timeout: true,
            kill_on_cancel: false,
            transport: TransportConfig::Stdio {
                command: bin_path.to_owned(),
                args: Vec::new(),
                cwd: None,
                env,
                env_secrets: BTreeMap::new(),
            },
        },
    );

    let supervisor = McpSupervisor::new(McpConfig {
        servers,
        ..McpConfig::default()
    })
    .expect("valid MCP config");

    let health = supervisor
        .start_server("search")
        .await
        .expect("harness-mcp-search should start and handshake");
    assert!(health.healthy);

    // 1. Verify tools/list
    let tools = supervisor
        .list_tools(Some("search"))
        .await
        .expect("tools/list");
    let tool_names: Vec<&str> = tools.iter().map(|t| t.spec.name.as_str()).collect();
    assert!(tool_names.contains(&"search_web"));
    assert!(tool_names.contains(&"search_academic_papers"));
    assert!(tool_names.contains(&"search_patents"));

    let cancel = CancellationToken::new();

    // 2. Call search_web
    let web_res = supervisor
        .call_tool(
            ToolCallRequest::new("search", "search_web", json!({ "query": "compact esc", "max_results": 5 })),
            cancel.clone(),
        )
        .await
        .expect("search_web call");
    assert!(!web_res.result.is_error);
    let web_sc = web_res.result.structured_content.expect("structuredContent");
    assert_eq!(web_sc["status"], "ok");
    assert_eq!(web_sc["provider_statuses"][0]["status"], "ok");
    let web_citations: Vec<NormalizedCitation> =
        serde_json::from_value(web_sc["citations"].clone()).unwrap();
    assert_eq!(web_citations.len(), 2);
    assert_eq!(web_citations[0].source_kind, CitationSourceKind::OpenSource);
    assert!(web_sc["bibtex_bundle"]
        .as_str()
        .unwrap()
        .contains("@misc{"));

    // 3. Call search_academic_papers (verifying arXiv + Semantic Scholar deduplication!)
    let acad_res = supervisor
        .call_tool(
            ToolCallRequest::new(
                "search",
                "search_academic_papers",
                json!({
                    "query": "UAV thermal management",
                    "sources": ["arxiv", "semantic_scholar"],
                    "max_results": 5
                }),
            ),
            cancel.clone(),
        )
        .await
        .expect("search_academic_papers call");
    assert!(!acad_res.result.is_error);
    let acad_sc = acad_res.result.structured_content.expect("structuredContent");
    assert_eq!(acad_sc["status"], "ok");
    assert_eq!(acad_sc["provider_statuses"].as_array().unwrap().len(), 2);
    let acad_citations: Vec<NormalizedCitation> =
        serde_json::from_value(acad_sc["citations"].clone()).unwrap();
    // 1 arXiv + 2 S2 with 1 overlapping ArXiv ID -> deduplicated cleanly to 2!
    assert_eq!(acad_citations.len(), 2);
    assert!(acad_citations
        .iter()
        .any(|c| c.source_kind == CitationSourceKind::Arxiv && c.bibtex.contains("archivePrefix = {arXiv}")));
    assert!(acad_citations
        .iter()
        .any(|c| c.source_kind == CitationSourceKind::SemanticScholar && c.bibtex.contains("10.1109/LRA.2025.123456")));

    // 4. Call search_patents
    let pat_res = supervisor
        .call_tool(
            ToolCallRequest::new(
                "search",
                "search_patents",
                json!({ "query": "sealed aluminum chassis lidar", "max_results": 5 }),
            ),
            cancel,
        )
        .await
        .expect("search_patents call");
    assert!(!pat_res.result.is_error);
    let pat_sc: Value = pat_res.result.structured_content.expect("structuredContent");
    assert_eq!(pat_sc["status"], "ok");
    assert_eq!(pat_sc["provider_statuses"][0]["provider"], "patentsview");
    assert_eq!(pat_sc["provider_statuses"][0]["status"], "ok");
    let pat_citations: Vec<NormalizedCitation> =
        serde_json::from_value(pat_sc["citations"].clone()).unwrap();
    assert_eq!(pat_citations.len(), 1);
    assert_eq!(pat_citations[0].source_kind, CitationSourceKind::Patent);
    assert_eq!(pat_citations[0].identifier.as_deref(), Some("US11890432"));
    assert!(pat_citations[0].bibtex.contains("@patent{patent_us11890432"));
    assert!(pat_citations[0].bibtex.contains("Apex Robotics Inc."));

    supervisor.shutdown_all().await.expect("clean shutdown");
}

async fn spawn_outage_mock_apis() -> String {
    let app = Router::new()
        .route("/arxiv", get(|| async { SAMPLE_ARXIV_ATOM }))
        .route(
            "/arxiv_down",
            get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "arXiv overloaded") }),
        )
        .route(
            "/s2_down",
            get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "S2 rate limited") }),
        )
        .route(
            "/patents_down",
            get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "PatentsView down") }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn search_mcp_reports_degraded_on_partial_outage_and_error_on_total_outage() {
    let base = spawn_outage_mock_apis().await;
    let bin_path = env!("CARGO_BIN_EXE_harness-mcp-search");

    // 1. Partial outage: arXiv works, Semantic Scholar returns HTTP 503.
    let mut partial_env = BTreeMap::new();
    partial_env.insert("SEARCH_ARXIV_BASE_URL".to_owned(), format!("{base}/arxiv"));
    partial_env.insert(
        "SEARCH_SEMANTIC_SCHOLAR_BASE_URL".to_owned(),
        format!("{base}/s2_down"),
    );

    let mut servers_partial = BTreeMap::new();
    servers_partial.insert(
        "search".to_owned(),
        McpServerConfig {
            auto_start: true,
            startup_timeout_ms: Some(10_000),
            call_timeout_ms: Some(10_000),
            kill_on_timeout: true,
            kill_on_cancel: false,
            transport: TransportConfig::Stdio {
                command: bin_path.to_owned(),
                args: Vec::new(),
                cwd: None,
                env: partial_env,
                env_secrets: BTreeMap::new(),
            },
        },
    );

    let partial_sup = McpSupervisor::new(McpConfig {
        servers: servers_partial,
        ..McpConfig::default()
    })
    .unwrap();
    partial_sup.start_server("search").await.unwrap();

    let cancel = CancellationToken::new();
    let degraded_res = partial_sup
        .call_tool(
            ToolCallRequest::new(
                "search",
                "search_academic_papers",
                json!({
                    "query": "UAV thermal management",
                    "sources": ["arxiv", "semantic_scholar"],
                    "max_results": 5
                }),
            ),
            cancel.clone(),
        )
        .await
        .expect("partial outage still returns degraded result");

    assert!(!degraded_res.result.is_error);
    let sc = degraded_res.result.structured_content.expect("structuredContent");
    assert_eq!(sc["status"], "degraded");
    let statuses = sc["provider_statuses"].as_array().unwrap();
    assert_eq!(statuses.len(), 2);
    assert_eq!(statuses[0]["provider"], "arxiv");
    assert_eq!(statuses[0]["status"], "ok");
    assert_eq!(statuses[0]["result_count"], 1);
    assert_eq!(statuses[1]["provider"], "semantic_scholar");
    assert_eq!(statuses[1]["status"], "error");
    assert!(statuses[1]["error"].as_str().unwrap().contains("503"));
    assert_eq!(sc["citations"].as_array().unwrap().len(), 1);
    assert!(sc["bibtex_bundle"]
        .as_str()
        .unwrap()
        .contains("mercer2024regenerative"));

    partial_sup.shutdown_all().await.unwrap();

    // 2. Total outage: both arXiv & S2 fail, and PatentsView returns HTTP 500.
    let mut down_env = BTreeMap::new();
    down_env.insert("SEARCH_ARXIV_BASE_URL".to_owned(), format!("{base}/arxiv_down"));
    down_env.insert(
        "SEARCH_SEMANTIC_SCHOLAR_BASE_URL".to_owned(),
        format!("{base}/s2_down"),
    );
    down_env.insert(
        "SEARCH_PATENT_BASE_URL".to_owned(),
        format!("{base}/patents_down"),
    );

    let mut servers_down = BTreeMap::new();
    servers_down.insert(
        "search".to_owned(),
        McpServerConfig {
            auto_start: true,
            startup_timeout_ms: Some(10_000),
            call_timeout_ms: Some(10_000),
            kill_on_timeout: true,
            kill_on_cancel: false,
            transport: TransportConfig::Stdio {
                command: bin_path.to_owned(),
                args: Vec::new(),
                cwd: None,
                env: down_env,
                env_secrets: BTreeMap::new(),
            },
        },
    );

    let down_sup = McpSupervisor::new(McpConfig {
        servers: servers_down,
        ..McpConfig::default()
    })
    .unwrap();
    down_sup.start_server("search").await.unwrap();

    let acad_err = down_sup
        .call_tool(
            ToolCallRequest::new(
                "search",
                "search_academic_papers",
                json!({
                    "query": "UAV thermal management",
                    "sources": ["arxiv", "semantic_scholar"]
                }),
            ),
            cancel.clone(),
        )
        .await
        .expect("MCP call completes with error payload");
    assert!(acad_err.result.is_error);
    let acad_err_sc = acad_err.result.structured_content.expect("structured error");
    assert_eq!(acad_err_sc["status"], "error");
    assert_eq!(acad_err_sc["provider_statuses"].as_array().unwrap().len(), 2);
    assert_eq!(acad_err_sc["provider_statuses"][0]["status"], "error");
    assert_eq!(acad_err_sc["provider_statuses"][1]["status"], "error");

    let pat_err = down_sup
        .call_tool(
            ToolCallRequest::new(
                "search",
                "search_patents",
                json!({ "query": "aluminum heatsink" }),
            ),
            cancel,
        )
        .await
        .expect("MCP call completes with error payload");
    assert!(pat_err.result.is_error);
    let pat_err_sc = pat_err.result.structured_content.expect("structured error");
    assert_eq!(pat_err_sc["status"], "error");
    assert!(pat_err_sc["error"].as_str().unwrap().contains("500"));

    down_sup.shutdown_all().await.unwrap();
}
