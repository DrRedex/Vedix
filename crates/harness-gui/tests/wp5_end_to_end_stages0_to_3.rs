//! End-to-end WP5 integration test wiring WP1 (`HarnessStore`), WP2 (`RuntimeBridge` + Stage 0–3 GUI cards),
//! WP3 (`HybridLlmRouter` + `McpSupervisor`), and WP5 (`StageOrchestrator`, `ContextAssembler`,
//! `PromptRegistry`, and `mcp-servers/search`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use harness_core::{
    extract_stage3_criticality_from_decisions, ArtifactKind, CriticalityOverride, CriticalityTier,
    IterationStatus, PriorArtDisposition, PriorArtSelection, PromptRegistry, Stage,
    Stage0GateApproval, Stage1GateApproval, Stage2GateApproval, Stage3GateApproval,
    StageGateApproval, StageOrchestratorConfig, TaskCriticalityTier,
};
use harness_gui::{
    AppSnapshot, OrchestrationPorts, RuntimeBridge, StageCardDraftState, StoreConfig, UiCommand,
};
use harness_llm::{
    CredentialSource, HybridLlmRouter, LlmConfig, LlmRouterStageAdapter, MapSecretResolver,
    ModelProfile, ProviderConfig, ProviderKind, ProviderLocality, RoutingConfig,
};
use harness_mcp::{
    McpConfig, McpHost, McpHostStageAdapter, McpServerConfig, McpSupervisor, TransportConfig,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;

#[derive(Clone, Default)]
struct MockLlmRecorder {
    observed_user_prompts: Arc<Mutex<Vec<(String, String)>>>,
}

async fn spawn_mock_llm_server(recorder: MockLlmRecorder) -> String {
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|State(rec): State<MockLlmRecorder>, Json(body): Json<Value>| async move {
                let schema_name = body
                    .pointer("/response_format/json_schema/name")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                let user_prompt = body["messages"]
                    .as_array()
                    .and_then(|arr| arr.iter().rev().find(|m| m["role"] == "user"))
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("")
                    .to_owned();

                rec.observed_user_prompts
                    .lock()
                    .unwrap()
                    .push((schema_name.clone(), user_prompt));

                let content_json = match schema_name.as_str() {
                    "stage0_intake_output_v1" => json!({
                        "schema_version": "1.0",
                        "project_title": "Thermal-Critical Compact Drone ESC Carrier",
                        "problem_statement": "Design a 6S 40A compact drone ESC carrier and aluminum housing under 180g.",
                        "target_users_and_context": "Autonomous multirotor platform engineers.",
                        "functional_requirements": [
                            {
                                "id": "FR-001",
                                "title": "6S 40A Continuous Drive",
                                "description": "Deliver 40A continuous across 4 ESC channels at 22.2V nominal.",
                                "priority": "must",
                                "verification_method": "Thermal chamber load bench",
                                "target_metric": "40A @ 35C ambient"
                            }
                        ],
                        "non_functional_constraints": [
                            {
                                "id": "C-001",
                                "category": "mass",
                                "description": "Assembly mass <= 180g",
                                "hard_limit": true,
                                "numeric_limit": 180.0,
                                "unit": "g"
                            }
                        ],
                        "target_envelope": {
                            "max_length_mm": 65.0,
                            "max_width_mm": 65.0,
                            "max_height_mm": 22.0,
                            "max_mass_g": 180.0,
                            "max_power_w": 900.0,
                            "notes": "Standard 30.5x30.5mm flight-stack pattern"
                        },
                        "target_budget": {
                            "bom_unit_cost_usd": 85.0,
                            "prototype_budget_usd": 450.0,
                            "target_volume_units": 100,
                            "currency": "USD",
                            "notes": "4-layer 2oz copper PCB + CNC heatsink"
                        },
                        "assumptions": ["Forced downwash airflow >= 4 m/s"],
                        "open_questions": [],
                        "recommended_search_seeds": ["compact 6S drone ESC heatsink"]
                    }),
                    "stage1_search_plan_v1" => json!({
                        "web_queries": ["compact 6S drone ESC reference design"],
                        "academic_queries": ["compact UAV ESC thermal management"],
                        "patent_queries": ["aluminum heatsink motor controller drone"],
                        "rationale": "Cover open-source ESC designs, academic thermal models, and heatsink patents."
                    }),
                    "stage1_prior_art_output_v1" => json!({
                        "schema_version": "1.0",
                        "executive_summary": "Synthesized open-source ESCs, arXiv thermal analyses, and USPTO heatsink patents.",
                        "state_of_the_art_brief_md": "Compact 6S ESCs rely on 2oz copper thermal vias [@mercer2024regenerative] and CNC finned housings [@patent_us11890432].",
                        "citations": [
                            {
                                "cite_key": "mercer2024regenerative",
                                "source_kind": "arxiv",
                                "title": "Regenerative Thermal Management for Compact UAV Power Stages",
                                "authors": ["Alice Mercer"],
                                "year": 2024,
                                "venue_or_publisher": "cs.RO",
                                "url": "https://arxiv.org/abs/2402.09999v1",
                                "identifier": "arXiv:2402.09999v1",
                                "abstract_snippet": "Analyzes compact aluminum heat spreaders.",
                                "bibtex": "@misc{mercer2024regenerative,\n  title = {Regenerative Thermal Management},\n  year = {2024}\n}",
                                "relevance_score": 0.95
                            },
                            {
                                "cite_key": "patent_us11890432",
                                "source_kind": "patent",
                                "title": "Integrated Aluminum Heatsink Motor Controller",
                                "authors": ["Marcus Vance"],
                                "year": 2024,
                                "venue_or_publisher": "Apex Robotics Inc.",
                                "url": "https://patents.google.com/patent/US11890432",
                                "identifier": "US11890432",
                                "abstract_snippet": "Finned aluminum housing clamped directly to MOSFET packages.",
                                "bibtex": "@patent{patent_us11890432,\n  title = {Integrated Aluminum Heatsink Motor Controller},\n  number = {US11890432}\n}",
                                "relevance_score": 0.90
                            }
                        ],
                        "comparison_table": [
                            {
                                "name": "Mercer Thermal Via Spreader",
                                "source_kind": "academic_paper",
                                "cite_key": "mercer2024regenerative",
                                "key_architecture": "2oz 4-layer PCB + bonded 6061 spreader",
                                "strengths": ["Low thermal resistance"],
                                "limitations": ["Needs TIM pad control"],
                                "estimated_cost_usd": 78.0,
                                "estimated_mass_g": 145.0,
                                "estimated_power_w": 900.0,
                                "recommendation": "build_upon",
                                "recommendation_rationale": "Meets 180g target with strong thermal margin."
                            },
                            {
                                "name": "Apex Clamped Fin Patent",
                                "source_kind": "patent",
                                "cite_key": "patent_us11890432",
                                "key_architecture": "Active patent on clamped top-side MOSFET bridge",
                                "strengths": ["Compact height"],
                                "limitations": ["IP conflict risk"],
                                "estimated_cost_usd": 95.0,
                                "estimated_mass_g": 160.0,
                                "estimated_power_w": 900.0,
                                "recommendation": "discard",
                                "recommendation_rationale": "Avoid patent claim overlap."
                            }
                        ],
                        "key_gaps_and_opportunities": ["Direct bottom-side thermal via array with bolt-on finned plate"],
                        "ip_and_freedom_to_operate_notes": "Bottom-side TIM cooling avoids US11890432 top-clamp claims."
                    }),
                    "stage2_modifications_output_v1" => json!({
                        "schema_version": "1.0",
                        "design_goals_summary": "Evaluate two distinct thermal+mechanical architectures under 180g and $85 BOM.",
                        "concepts": [
                            {
                                "concept_id": "CONCEPT-A",
                                "name": "Bottom-TIM CNC 6061 Spreader + 4L 2oz PCB",
                                "tagline": "Passive downwash finned baseplate with STM32 telemetry",
                                "architecture_summary": "MOSFETs cooled via stitched thermal vias into 3mm TIM pad on CNC 6061 base.",
                                "inspired_by_cite_keys": ["mercer2024regenerative"],
                                "key_modifications": ["Bottom-side stitched via thermal pad", "CAN-FD telemetry bus"],
                                "pros": ["Clear of US11890432", "Low BOM ($76)"],
                                "cons": ["Slightly higher thermal resistance than IMS"],
                                "key_risks": ["TIM compression tolerance"],
                                "estimated_envelope": {
                                    "mass_g": 148.0,
                                    "power_w": 900.0,
                                    "unit_bom_usd": 76.0,
                                    "complexity": "medium"
                                }
                            },
                            {
                                "concept_id": "CONCEPT-B",
                                "name": "Dual-Board IMS Power Stage + Control Mezzanine",
                                "tagline": "Aluminum-core IMS power PCB stacked under 4L control board",
                                "architecture_summary": "1.6mm aluminum IMS power board linked via board-to-board headers.",
                                "inspired_by_cite_keys": ["mercer2024regenerative"],
                                "key_modifications": ["Dedicated IMS power substrate"],
                                "pros": ["Lowest junction-to-case thermal resistance"],
                                "cons": ["Exceeds 22mm height stackup risk", "Higher BOM ($89)"],
                                "key_risks": ["Inter-board connector vibration"],
                                "estimated_envelope": {
                                    "mass_g": 166.0,
                                    "power_w": 900.0,
                                    "unit_bom_usd": 89.0,
                                    "complexity": "high"
                                }
                            }
                        ],
                        "tradeoff_criteria": [
                            { "criterion_id": "T1", "name": "Thermal Margin", "weight": 0.5, "description": "MOSFET Tj < 105C at 40A" },
                            { "criterion_id": "T2", "name": "Mass & Cost", "weight": 0.5, "description": "<= 180g and <= $85 BOM" }
                        ],
                        "tradeoff_matrix": [
                            {
                                "concept_id": "CONCEPT-A",
                                "scores": [
                                    { "criterion_id": "T1", "score_1_to_10": 8.0, "justification": "Adequate with 4 m/s downwash" },
                                    { "criterion_id": "T2", "score_1_to_10": 9.0, "justification": "148g and $76 BOM" }
                                ],
                                "weighted_total": 8.5
                            },
                            {
                                "concept_id": "CONCEPT-B",
                                "scores": [
                                    { "criterion_id": "T1", "score_1_to_10": 9.5, "justification": "IMS excels thermally" },
                                    { "criterion_id": "T2", "score_1_to_10": 6.5, "justification": "Over $85 BOM target" }
                                ],
                                "weighted_total": 8.0
                            }
                        ],
                        "recommended_concept_id": "CONCEPT-A",
                        "recommendation_rationale": "Meets both mass and cost limits with strong thermal margin."
                    }),
                    "stage3_feasibility_output_v1" => json!({
                        "schema_version": "1.0",
                        "feasibility_verdict": "feasible_with_risks",
                        "verdict_rationale": "Mass (148g) and cost ($76) meet targets; MOSFET thermal transient requires Tier 2 solver verification.",
                        "selected_concept_id": "CONCEPT-A",
                        "system_budgets": {
                            "mass_budget_g": { "allocated": 148.0, "limit": 180.0, "margin_pct": 17.8 },
                            "power_budget_w": { "allocated": 18.5, "limit": 25.0, "margin_pct": 26.0 },
                            "cost_budget_usd": { "allocated": 76.0, "limit": 85.0, "margin_pct": 10.6 }
                        },
                        "subsystems": [
                            {
                                "subsystem_id": "SUB-MECH-01",
                                "name": "Finned 6061 Baseplate & Shroud",
                                "domain": "mechanical",
                                "description": "CNC 6061-T6 heat spreader and polycarbonate top cover.",
                                "key_components_or_modules": ["6061-T6 baseplate", "Silicone TIM 3W/mK"],
                                "mass_g": 82.0,
                                "power_w": 0.0,
                                "cost_usd": 24.0,
                                "design_constraints": ["65x65x22mm max envelope"],
                                "risks": ["Bolt torque uniformity across TIM"]
                            },
                            {
                                "subsystem_id": "SUB-PCB-01",
                                "name": "4-Layer 2oz 6S ESC Carrier PCB",
                                "domain": "pcb",
                                "description": "4-channel brushless MOSFET stage, gate drivers, current shunts, CAN-FD transceiver.",
                                "key_components_or_modules": ["DRV8353", "80V 2mOhm MOSFETs", "STM32G474"],
                                "mass_g": 66.0,
                                "power_w": 18.5,
                                "cost_usd": 47.0,
                                "design_constraints": ["60x60mm board, 30.5x30.5mm M3 stack pattern"],
                                "risks": ["Switching ringing & MOSFET junction heating"]
                            },
                            {
                                "subsystem_id": "SUB-SW-01",
                                "name": "FOC Motor Control & Telemetry Firmware",
                                "domain": "software",
                                "description": "20kHz FOC current loop and CAN-FD thermal throttling telemetry on STM32G474.",
                                "key_components_or_modules": ["FOC control loop", "CAN-FD telemetry agent"],
                                "mass_g": 0.0,
                                "power_w": 0.0,
                                "cost_usd": 5.0,
                                "design_constraints": ["20kHz ISR jitter < 2us"],
                                "risks": ["Over-temperature derating hysteresis"]
                            }
                        ],
                        "initial_icd": {
                            "icd_version": "0.1",
                            "mechanical_interfaces": [
                                {
                                    "id": "ICD-M-01",
                                    "name": "Stack Mounting Pattern",
                                    "from_subsystem": "SUB-PCB-01",
                                    "to_subsystem": "SUB-MECH-01",
                                    "envelope_mm": [60.0, 60.0, 14.0],
                                    "mounting_spec": "4x M3 on 30.5x30.5mm square",
                                    "tolerance_mm": 0.15,
                                    "notes": "Thermal pad compressed to 1.0mm +/- 0.1mm"
                                }
                            ],
                            "electrical_interfaces": [
                                {
                                    "id": "ICD-E-01",
                                    "name": "6S Battery Input",
                                    "from_subsystem": "SUB-PCB-01",
                                    "to_subsystem": "SUB-MECH-01",
                                    "voltage_v": 25.2,
                                    "max_current_a": 40.0,
                                    "connector_type": "XT60",
                                    "signal_protocol": "DC Power",
                                    "notes": "Rear cable strain relief slot"
                                }
                            ],
                            "software_interfaces": [
                                {
                                    "id": "ICD-S-01",
                                    "name": "ESC Telemetry & Throttle Bus",
                                    "producer_subsystem": "SUB-SW-01",
                                    "consumer_subsystem": "SUB-PCB-01",
                                    "transport": "CAN-FD 2Mbps",
                                    "rate_hz": 500.0,
                                    "schema_summary": "EscStatus{rpm, temp_c, current_a, fault_flags}",
                                    "notes": "DroneCAN compatible frame layout"
                                }
                            ]
                        },
                        "criticality_matrix": [
                            {
                                "task_id": "CRIT-MECH-01",
                                "subsystem_id": "SUB-MECH-01",
                                "domain": "mechanical",
                                "task_name": "Top shroud clearance & mass rollup",
                                "failure_mode": "Cover interference with XT60 boot",
                                "failure_consequence": "minor",
                                "assigned_tier": "Tier1Fast",
                                "recommended_checks": ["parry3d_clearance", "mass_cog"],
                                "rationale": "Secondary protective cover checked in milliseconds locally."
                            },
                            {
                                "task_id": "CRIT-PCB-01",
                                "subsystem_id": "SUB-PCB-01",
                                "domain": "pcb",
                                "task_name": "40A MOSFET switching & thermal transient",
                                "failure_mode": "MOSFET avalanche or thermal runaway",
                                "failure_consequence": "catastrophic",
                                "assigned_tier": "Tier2Solver",
                                "recommended_checks": ["ngspice_transient", "calculix_thermal"],
                                "rationale": "Loss of propulsion in flight is catastrophic; requires Tier 2 solver."
                            }
                        ]
                    }),
                    other => panic!("unexpected schema name requested: {other}"),
                };

                Json(json!({
                    "id": "chatcmpl-wp5-mock",
                    "object": "chat.completion",
                    "model": "mock-architect-v1",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": content_json.to_string()
                        },
                        "finish_reason": "stop"
                    }],
                    "usage": {
                        "prompt_tokens": 300,
                        "completion_tokens": 220,
                        "total_tokens": 520
                    }
                }))
            }),
        )
        .with_state(recorder);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

async fn spawn_mock_search_backend() -> String {
    let app = Router::new()
        .route(
            "/web",
            get(|| async {
                Json(json!({
                    "results": [
                        {
                            "title": "OpenESC 6S 40A Reference",
                            "url": "https://github.com/example/openesc-6s",
                            "description": "Compact 4-layer 2oz ESC reference."
                        }
                    ]
                }))
            }),
        )
        .route(
            "/arxiv",
            get(|| async {
                r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">
  <entry>
    <id>http://arxiv.org/abs/2402.09999v1</id>
    <published>2024-02-15T12:00:00Z</published>
    <title>Regenerative Thermal Management for Compact UAV Power Stages</title>
    <summary>Analyzes compact aluminum heat spreaders.</summary>
    <author><name>Alice Mercer</name></author>
    <arxiv:primary_category term="cs.RO"/>
  </entry>
</feed>"#
            }),
        )
        .route("/s2", get(|| async { Json(json!({ "data": [] })) }))
        .route(
            "/patents",
            get(|| async {
                Json(json!({
                    "patents": [
                        {
                            "patent_id": "11890432",
                            "patent_title": "Integrated Aluminum Heatsink Motor Controller",
                            "patent_date": "2024-02-06",
                            "patent_abstract": "Finned aluminum housing clamped directly to MOSFET packages.",
                            "assignees": [{"assignee_organization": "Apex Robotics Inc."}],
                            "inventors": [{"inventor_name_first": "Marcus", "inventor_name_last": "Vance"}]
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

fn find_search_mcp_binary() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let target_debug = manifest_dir
        .join("..")
        .join("..")
        .join("target")
        .join("debug")
        .join(if cfg!(windows) {
            "harness-mcp-search.exe"
        } else {
            "harness-mcp-search"
        });
    assert!(
        target_debug.exists(),
        "expected built harness-mcp-search binary at {}; run `cargo build -p harness-mcp-search` first",
        target_debug.display()
    );
    target_debug
}

async fn wait_for_snapshot<F>(
    bridge: &mut RuntimeBridge,
    timeout: Duration,
    predicate: F,
) -> Arc<AppSnapshot>
where
    F: Fn(&AppSnapshot) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut latest = bridge.current_snapshot();
    if predicate(&latest) {
        return latest;
    }
    while Instant::now() < deadline {
        if let Some(next) = bridge.poll_snapshot() {
            latest = next;
            if predicate(&latest) {
                return latest;
            }
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    panic!(
        "timed out waiting for expected AppSnapshot (rev={}, stage={:?}, banner={:?})",
        latest.revision, latest.selected_stage, latest.status_banner
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_to_end_stages0_to_3_gui_cards_criticality_override_and_upstream_branch() {
    let recorder = MockLlmRecorder::default();
    let llm_base_url = spawn_mock_llm_server(recorder.clone()).await;
    let search_base_url = spawn_mock_search_backend().await;

    // 1. Build real WP3 HybridLlmRouter pointing at mock OpenAI-compat HTTP server.
    let mut providers = BTreeMap::new();
    providers.insert(
        "mock_cloud".to_owned(),
        ProviderConfig {
            kind: ProviderKind::OpenaiCompatible,
            locality: ProviderLocality::Cloud,
            base_url: llm_base_url,
            api_version: None,
            credential: CredentialSource::Env {
                var: "MOCK_KEY".to_owned(),
            },
            timeout_ms: Some(15_000),
            extra_headers: BTreeMap::new(),
        },
    );
    let mut profiles = BTreeMap::new();
    profiles.insert(
        "architect".to_owned(),
        ModelProfile {
            provider: "mock_cloud".to_owned(),
            model: "mock-architect-v1".to_owned(),
            temperature: Some(0.1),
            max_tokens: Some(4096),
            input_usd_per_1m: 1.0,
            output_usd_per_1m: 2.0,
        },
    );
    let llm_cfg = LlmConfig {
        default_profile: "architect".to_owned(),
        default_timeout_ms: 15_000,
        max_structured_repair_retries: 1,
        local_gate: Default::default(),
        budget: Default::default(),
        providers,
        profiles,
        routing: RoutingConfig::default(),
    };
    let llm_router = Arc::new(
        HybridLlmRouter::with_secret_resolver(
            llm_cfg,
            Arc::new(MapSecretResolver::new().with_env("MOCK_KEY", "test-secret")),
        )
        .expect("valid HybridLlmRouter"),
    );

    // 2. Build real WP3 McpSupervisor spawning real `harness-mcp-search` stdio binary.
    let search_bin = find_search_mcp_binary();
    let mut env = BTreeMap::new();
    env.insert("SEARCH_WEB_BASE_URL".to_owned(), format!("{search_base_url}/web"));
    env.insert("SEARCH_ARXIV_BASE_URL".to_owned(), format!("{search_base_url}/arxiv"));
    env.insert(
        "SEARCH_SEMANTIC_SCHOLAR_BASE_URL".to_owned(),
        format!("{search_base_url}/s2"),
    );
    env.insert(
        "SEARCH_PATENT_BASE_URL".to_owned(),
        format!("{search_base_url}/patents"),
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
                command: search_bin.to_string_lossy().into_owned(),
                args: Vec::new(),
                cwd: None,
                env,
                env_secrets: BTreeMap::new(),
            },
        },
    );
    let mcp_supervisor = Arc::new(
        McpSupervisor::new(McpConfig {
            servers,
            ..McpConfig::default()
        })
        .expect("valid McpConfig"),
    );
    mcp_supervisor
        .start_server("search")
        .await
        .expect("start harness-mcp-search");

    // 3. Boot WP2 RuntimeBridge with WP5 OrchestrationPorts.
    let temp = TempDir::new().unwrap();
    let egui_ctx = egui::Context::default();
    let ports = OrchestrationPorts {
        llm: Arc::new(LlmRouterStageAdapter::new(llm_router)),
        mcp: Arc::new(McpHostStageAdapter::new(Arc::clone(&mcp_supervisor) as Arc<dyn McpHost>)),
        mcp_host: None,
        prompt_registry: PromptRegistry::bundled_v1(),
        orchestrator_config: StageOrchestratorConfig::default(),
    };
    let mut bridge = RuntimeBridge::spawn_with_orchestrator(
        StoreConfig::InMemory {
            cas_root: temp.path().join("cas"),
        },
        ports,
        egui_ctx.clone(),
    );

    let snap0 = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.active_iteration_id.is_some() && s.orchestrator_configured
    })
    .await;
    let iter_v1_0 = snap0.active_iteration_id.unwrap();
    let stage0_thread_id = snap0.active_thread_id.unwrap();

    // Inject a raw chat chatter message into Stage 0 thread to prove it NEVER leaks into Stage 1–3 prompts!
    let sentinel_chatter = "RAW_STAGE0_UNSTRUCTURED_CHATTER_SENTINEL_999";
    assert!(bridge.send(UiCommand::SendUserMessage {
        thread_id: stage0_thread_id,
        content: sentinel_chatter.to_owned(),
    }));

    // === STAGE 0: Run pipeline & approve structured card ===
    assert!(bridge.send(UiCommand::RunStagePipeline {
        iteration_id: iter_v1_0,
        stage: Stage::Intake,
        prompt_input: Some("Build a compact 6S 40A drone ESC carrier under 180g and $85 BOM.".to_owned()),
    }));
    let snap_s0_ready = wait_for_snapshot(&mut bridge, Duration::from_secs(10), |s| {
        !s.is_stage_running && s.stage_cards.stage0_intake.is_some()
    })
    .await;
    let s0 = snap_s0_ready.stage_cards.stage0_intake.as_ref().unwrap();
    assert_eq!(s0.functional_requirements[0].id, "FR-001");

    // Render Stage 0 card headless to verify egui UI path doesn't panic.
    let mut drafts = StageCardDraftState::default();
    drafts.sync_from_snapshot(&snap_s0_ready.stage_cards);
    let _ = egui_ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            harness_gui::stage_cards::render_stage_approval_card(
                ui,
                &snap_s0_ready,
                &mut drafts,
                &bridge,
            );
        });
    });

    assert!(bridge.send(UiCommand::SubmitStageGateApproval {
        iteration_id: iter_v1_0,
        approval: StageGateApproval::Stage0(Stage0GateApproval {
            confirmed_scope_summary: s0.project_title.clone(),
            locked_requirement_ids: vec!["FR-001".to_owned()],
            locked_constraint_ids: vec!["C-001".to_owned()],
            user_notes: "Hard 180g mass limit confirmed".to_owned(),
        }),
        branch_version_tag: None,
    }));
    let _snap_at_s1 = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.selected_stage == Stage::PriorArt && s.active_decisions.len() == 1
    })
    .await;

    // === STAGE 1: Run live MCP search + synthesis & approve ===
    assert!(bridge.send(UiCommand::RunStagePipeline {
        iteration_id: iter_v1_0,
        stage: Stage::PriorArt,
        prompt_input: None,
    }));
    let snap_s1_ready = wait_for_snapshot(&mut bridge, Duration::from_secs(10), |s| {
        !s.is_stage_running && s.stage_cards.stage1_prior_art.is_some()
    })
    .await;
    assert!(snap_s1_ready
        .artifacts
        .iter()
        .any(|a| a.kind == ArtifactKind::Other("bibtex".to_owned())));

    assert!(bridge.send(UiCommand::SubmitStageGateApproval {
        iteration_id: iter_v1_0,
        approval: StageGateApproval::Stage1(Stage1GateApproval {
            selections: vec![
                PriorArtSelection {
                    cite_key: "mercer2024regenerative".to_owned(),
                    name: "Mercer Thermal Via Spreader".to_owned(),
                    disposition: PriorArtDisposition::BuildUpon,
                },
                PriorArtSelection {
                    cite_key: "patent_us11890432".to_owned(),
                    name: "Apex Clamped Fin Patent".to_owned(),
                    disposition: PriorArtDisposition::Discard,
                },
            ],
            rationale: "Build upon Mercer thermal vias; discard patented clamp.".to_owned(),
        }),
        branch_version_tag: None,
    }));
    let _snap_at_s2 = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.selected_stage == Stage::Modifications && s.active_decisions.len() == 2
    })
    .await;

    // === STAGE 2: Run trade-offs & select CONCEPT-A ===
    assert!(bridge.send(UiCommand::RunStagePipeline {
        iteration_id: iter_v1_0,
        stage: Stage::Modifications,
        prompt_input: None,
    }));
    let snap_s2_ready = wait_for_snapshot(&mut bridge, Duration::from_secs(10), |s| {
        !s.is_stage_running && s.stage_cards.stage2_tradeoffs.is_some()
    })
    .await;
    let s2 = snap_s2_ready.stage_cards.stage2_tradeoffs.as_ref().unwrap();
    assert_eq!(s2.concepts.len(), 2);

    assert!(bridge.send(UiCommand::SubmitStageGateApproval {
        iteration_id: iter_v1_0,
        approval: StageGateApproval::Stage2(Stage2GateApproval {
            selected_concept_id: "CONCEPT-A".to_owned(),
            selected_concept_name: s2.concepts[0].name.clone(),
            approved_modifications: s2.concepts[0].key_modifications.clone(),
            rationale: "Select CONCEPT-A for BOM and mass margin.".to_owned(),
        }),
        branch_version_tag: None,
    }));
    let _snap_at_s3 = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.selected_stage == Stage::Feasibility && s.active_decisions.len() == 3
    })
    .await;

    // === STAGE 3: Run feasibility & submit WITH user Criticality Matrix override ===
    assert!(bridge.send(UiCommand::RunStagePipeline {
        iteration_id: iter_v1_0,
        stage: Stage::Feasibility,
        prompt_input: None,
    }));
    let snap_s3_ready = wait_for_snapshot(&mut bridge, Duration::from_secs(10), |s| {
        !s.is_stage_running && s.stage_cards.stage3_feasibility.is_some()
    })
    .await;
    let s3 = snap_s3_ready.stage_cards.stage3_feasibility.as_ref().unwrap();
    // Verify dedicated Initial ICD JSON artifact was persisted in CAS!
    assert!(snap_s3_ready
        .artifacts
        .iter()
        .any(|a| a.stage == Stage::Feasibility && a.kind == ArtifactKind::IcdJson));

    // Render Stage 3 Criticality Matrix card headless.
    drafts.sync_from_snapshot(&snap_s3_ready.stage_cards);
    let _ = egui_ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            harness_gui::stage_cards::render_stage_approval_card(
                ui,
                &snap_s3_ready,
                &mut drafts,
                &bridge,
            );
        });
    });

    // User overrides CRIT-MECH-01 from Tier1Fast -> Tier2Solver!
    let user_override = CriticalityOverride {
        task_id: "CRIT-MECH-01".to_owned(),
        original_tier: TaskCriticalityTier::Tier1Fast,
        override_tier: TaskCriticalityTier::Tier2Solver,
        reason: "Require CalculiX FEA on baseplate bolt clamping load".to_owned(),
    };
    let effective_crit = s3.effective_criticality_matrix(std::slice::from_ref(&user_override));
    assert_eq!(effective_crit[0].assigned_tier, TaskCriticalityTier::Tier2Solver);

    assert!(bridge.send(UiCommand::SubmitStageGateApproval {
        iteration_id: iter_v1_0,
        approval: StageGateApproval::Stage3(Stage3GateApproval {
            approved_feasibility_verdict: s3.feasibility_verdict,
            approved_budgets: s3.system_budgets.clone(),
            criticality_overrides: vec![user_override],
            effective_criticality: effective_crit,
            rationale: "Approved budgets & promoted CRIT-MECH-01 to Tier2Solver.".to_owned(),
        }),
        branch_version_tag: None,
    }));
    let snap_at_s4 = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.selected_stage == Stage::DomainEngineering && s.active_decisions.len() == 4
    })
    .await;

    // Verify Stage 3 Decision Ledger entry stores the Criticality Matrix override structurally
    // AND can be consumed cleanly downstream via `extract_stage3_criticality_from_decisions`!
    let s3_decision = snap_at_s4
        .active_decisions
        .iter()
        .find(|d| d.stage == Stage::Feasibility)
        .expect("Stage 3 decision in Ledger");
    assert_eq!(
        s3_decision.constraint_json["criticality_overrides"][0]["override_tier"],
        "Tier2Solver"
    );

    let downstream_s3 = extract_stage3_criticality_from_decisions(&snap_at_s4.active_decisions)
        .expect("downstream consumer extracts Stage 3 criticality from Ledger");
    assert_eq!(downstream_s3.criticality_overrides.len(), 1);
    assert_eq!(downstream_s3.criticality_overrides[0].task_id, "CRIT-MECH-01");
    assert_eq!(
        downstream_s3.criticality_overrides[0].original_tier,
        TaskCriticalityTier::Tier1Fast
    );
    assert_eq!(
        downstream_s3.criticality_overrides[0].override_tier,
        TaskCriticalityTier::Tier2Solver
    );
    assert_eq!(
        downstream_s3.criticality_overrides[0].reason,
        "Require CalculiX FEA on baseplate bolt clamping load"
    );
    assert_eq!(
        downstream_s3.effective_criticality[0].assigned_tier,
        TaskCriticalityTier::Tier2Solver
    );
    assert_eq!(
        downstream_s3.effective_criticality[0]
            .assigned_tier
            .to_core_tier(),
        CriticalityTier::Tier2Solver
    );
    assert!(downstream_s3.effective_criticality[0]
        .rationale
        .contains("Require CalculiX FEA on baseplate bolt clamping load"));
    assert_eq!(
        downstream_s3.effective_criticality[1].assigned_tier,
        TaskCriticalityTier::Tier2Solver
    );

    // === VERIFY STRICT CONTEXT ISOLATION: raw Stage 0 chatter NEVER appeared in Stage 1–3 prompts ===
    let observed = recorder.observed_user_prompts.lock().unwrap().clone();
    assert_eq!(observed.len(), 5, "Expected 5 structured LLM calls across Stages 0–3");
    for (schema, prompt) in &observed {
        assert!(
            !prompt.contains(sentinel_chatter),
            "Raw historical chat leaked into prompt for {schema}!"
        );
    }
    // Verify Stage 3 prompt injected the active Stage 2 Ledger decision (CONCEPT-A).
    let stage3_prompt = &observed
        .iter()
        .find(|(s, _)| s == "stage3_feasibility_output_v1")
        .unwrap()
        .1;
    assert!(stage3_prompt.contains("CONCEPT-A"));
    assert!(stage3_prompt.contains("Hard 180g mass limit confirmed"));

    // === UPSTREAM REVISION HOOK: Revising Stage 2 Decision on v1.0 triggers `branch_iteration` -> v1.1 ===
    let v1_0_s0_art_hash = snap_at_s4
        .artifacts
        .iter()
        .find(|a| a.stage == Stage::Intake && a.kind == ArtifactKind::IntakeSpec)
        .unwrap()
        .blake3_hash
        .clone();
    let v1_0_s1_dec_id = snap_at_s4
        .active_decisions
        .iter()
        .find(|d| d.stage == Stage::PriorArt)
        .unwrap()
        .id;
    let v1_0_s2_dec_id = snap_at_s4
        .active_decisions
        .iter()
        .find(|d| d.stage == Stage::Modifications)
        .unwrap()
        .id;

    assert!(bridge.send(UiCommand::SubmitStageGateApproval {
        iteration_id: iter_v1_0,
        approval: StageGateApproval::Stage2(Stage2GateApproval {
            selected_concept_id: "CONCEPT-B".to_owned(),
            selected_concept_name: s2.concepts[1].name.clone(),
            approved_modifications: s2.concepts[1].key_modifications.clone(),
            rationale: "Switch to IMS power substrate for lower junction temperatures".to_owned(),
        }),
        branch_version_tag: Some("v1.1".to_owned()),
    }));

    let snap_branched = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.iterations.len() == 2 && s.active_iteration_id != Some(iter_v1_0)
    })
    .await;

    let parent_iter = snap_branched
        .iterations
        .iter()
        .find(|it| it.id == iter_v1_0)
        .unwrap();
    let child_iter = snap_branched
        .iterations
        .iter()
        .find(|it| it.id == snap_branched.active_iteration_id.unwrap())
        .unwrap();

    // Parent v1.0 is frozen; child v1.1 branched from Stage 2 and queued at Stage 3!
    assert_eq!(parent_iter.status, IterationStatus::Frozen);
    assert_eq!(child_iter.version_tag, "v1.1");
    assert_eq!(child_iter.parent_iteration_id, Some(iter_v1_0));
    assert_eq!(child_iter.branch_stage, Some(Stage::Modifications));
    assert_eq!(child_iter.current_stage, Stage::Feasibility);

    // Child v1.1's active Stage 2 decision supersedes v1.0's Stage 2 decision!
    let v1_1_s2_dec = snap_branched
        .active_decisions
        .iter()
        .find(|d| d.stage == Stage::Modifications)
        .expect("v1.1 Stage 2 decision");
    assert_eq!(v1_1_s2_dec.supersedes_decision_id, Some(v1_0_s2_dec_id));
    assert_eq!(
        v1_1_s2_dec.constraint_json["selected_concept_id"],
        "CONCEPT-B"
    );
    // Downstream Stage 3 decision & Stage 3 artifacts from v1.0 were NOT copied into v1.1 (cleared/invalidated).
    assert!(!snap_branched
        .active_decisions
        .iter()
        .any(|d| d.stage == Stage::Feasibility));
    assert!(!snap_branched
        .artifacts
        .iter()
        .any(|a| a.stage == Stage::Feasibility));
    assert!(snap_branched
        .active_decisions
        .iter()
        .any(|d| d.stage == Stage::Intake));
    assert!(snap_branched
        .active_decisions
        .iter()
        .any(|d| d.stage == Stage::PriorArt));

    // Re-select v1.0 to verify it remains completely untouched (frozen, all 4 original decisions & artifacts intact).
    assert!(bridge.send(UiCommand::SelectIteration(iter_v1_0)));
    let snap_v1_0_check = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.active_iteration_id == Some(iter_v1_0)
    })
    .await;
    assert_eq!(snap_v1_0_check.active_decisions.len(), 4);
    assert_eq!(
        snap_v1_0_check
            .active_decisions
            .iter()
            .find(|d| d.stage == Stage::Modifications)
            .unwrap()
            .constraint_json["selected_concept_id"],
        "CONCEPT-A"
    );
    assert!(snap_v1_0_check
        .artifacts
        .iter()
        .any(|a| a.stage == Stage::Feasibility && a.kind == ArtifactKind::IcdJson));

    // === UPSTREAM REVISION HOOK FROM STAGE 1: Revising Stage 1 on frozen v1.0 branches -> v1.2 ===
    assert!(bridge.send(UiCommand::SubmitStageGateApproval {
        iteration_id: iter_v1_0,
        approval: StageGateApproval::Stage1(Stage1GateApproval {
            selections: vec![
                PriorArtSelection {
                    cite_key: "mercer2024regenerative".to_owned(),
                    name: "Mercer Thermal Via Spreader".to_owned(),
                    disposition: PriorArtDisposition::ReferenceOnly,
                },
                PriorArtSelection {
                    cite_key: "patent_us11890432".to_owned(),
                    name: "Apex Clamped Fin Patent".to_owned(),
                    disposition: PriorArtDisposition::Discard,
                },
            ],
            rationale: "Re-scope Stage 1 to explore non-patent vapor chamber cooling".to_owned(),
        }),
        branch_version_tag: Some("v1.2".to_owned()),
    }));

    let snap_v1_2 = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.iterations.len() == 3
            && s.iterations
                .iter()
                .any(|it| it.version_tag == "v1.2" && s.active_iteration_id == Some(it.id))
    })
    .await;

    let v1_2_iter = snap_v1_2
        .iterations
        .iter()
        .find(|it| it.id == snap_v1_2.active_iteration_id.unwrap())
        .unwrap();
    assert_eq!(v1_2_iter.version_tag, "v1.2");
    assert_eq!(v1_2_iter.parent_iteration_id, Some(iter_v1_0));
    assert_eq!(v1_2_iter.branch_stage, Some(Stage::PriorArt));
    assert_eq!(v1_2_iter.current_stage, Stage::Modifications);

    // v1.2 supersedes v1.0's Stage 1 decision, reuses Stage 0 IntakeSpec CAS hash, and clears ALL Stage 2 & 3 approvals/artifacts.
    let v1_2_s1_dec = snap_v1_2
        .active_decisions
        .iter()
        .find(|d| d.stage == Stage::PriorArt)
        .expect("v1.2 Stage 1 decision");
    assert_eq!(v1_2_s1_dec.supersedes_decision_id, Some(v1_0_s1_dec_id));
    assert!(!snap_v1_2
        .active_decisions
        .iter()
        .any(|d| d.stage >= Stage::Modifications));
    assert!(!snap_v1_2
        .artifacts
        .iter()
        .any(|a| a.stage >= Stage::Modifications));
    assert_eq!(
        snap_v1_2
            .artifacts
            .iter()
            .find(|a| a.stage == Stage::Intake && a.kind == ArtifactKind::IntakeSpec)
            .unwrap()
            .blake3_hash,
        v1_0_s0_art_hash
    );

    // Confirm v1.0 remains completely untouched after sibling branch v1.2.
    assert!(bridge.send(UiCommand::SelectIteration(iter_v1_0)));
    let snap_v1_0_final = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.active_iteration_id == Some(iter_v1_0)
    })
    .await;
    assert_eq!(snap_v1_0_final.active_decisions.len(), 4);
    assert!(snap_v1_0_final
        .iterations
        .iter()
        .find(|it| it.id == iter_v1_0)
        .unwrap()
        .status
        == IterationStatus::Frozen);

    mcp_supervisor.shutdown_all().await.expect("clean MCP shutdown");
}
