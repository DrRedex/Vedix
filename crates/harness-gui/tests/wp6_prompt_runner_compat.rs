//! WP6 Closure Smoke Tests:
//! 1. Production desktop MCP bootstrap (`load_default_wp6_mcp_config`, `OrchestrationPorts::default_wp6_desktop`).
//! 2. Zero-drift verification that exact Python reference snippets embedded in
//!    `prompts/v1/stage4_mechanical.prompt.md` and `prompts/v1/stage4_pcb.prompt.md`
//!    compile cleanly inside real `bwrap` (`cad` and `eda` + `kicad-cli`) with 0 errors.
//! 3. Real `bwrap` bounded Stage 4 repair loop recovery (attempt 1 fails with `KERNEL_ERROR`,
//!    attempt 2 repairs with the exact prompt reference snippet and passes).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use harness_core::{
    compile_and_ingest, ArtifactKind, CompileAndIngestRequest, ContextAssembler, CriticalityTier,
    Domain, OrchestratorError, PromptRegistry, Stage, StageLlmPort, StageLlmRequest,
    StageLlmResponse, StageMcpCall, StageMcpPort, StageMcpResult, StageOrchestrator, TokenUsage,
    VerificationStatus,
};
use harness_gui::{
    load_default_wp6_mcp_config, resolve_workspace_root, AppSnapshot, OrchestrationPorts,
    RuntimeBridge, StoreConfig,
};
use harness_mcp::TransportConfig;
use harness_store::{HarnessStore, NewArtifactBytes, NewDecision};
use serde_json::json;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct DynMcpAdapter(Arc<dyn StageMcpPort>);

#[async_trait]
impl StageMcpPort for DynMcpAdapter {
    async fn call_tool(
        &self,
        call: StageMcpCall,
        cancel: CancellationToken,
    ) -> Result<StageMcpResult, OrchestratorError> {
        self.0.call_tool(call, cancel).await
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn extract_python_fence(markdown: &str) -> String {
    let start_marker = "```python\n";
    let start = markdown
        .find(start_marker)
        .expect("prompt markdown must contain ```python code block")
        + start_marker.len();
    let rest = &markdown[start..];
    let end = rest
        .find("\n```")
        .expect("python code block must have closing ```");
    rest[..end].to_owned()
}

async fn wait_for_snapshot<F>(
    bridge: &mut RuntimeBridge,
    timeout: Duration,
    predicate: F,
) -> std::sync::Arc<AppSnapshot>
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
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "timed out waiting for AppSnapshot (rev={}, banner={:?}, mcp={:?})",
        latest.revision, latest.status_banner, latest.telemetry.mcp_servers
    );
}

#[test]
fn desktop_wp6_bootstrap_loads_defaults_and_preserves_overrides() {
    let virtual_ws = Path::new("/workspace/vedix_app");
    let default_cfg = load_default_wp6_mcp_config(virtual_ws, None)
        .expect("default WP6 desktop MCP config must load");

    for (name, rel_dir, module) in [
        ("cad", "mcp-servers/cad", "vedix_mcp_cad.server"),
        ("eda", "mcp-servers/eda", "vedix_mcp_eda.server"),
        ("sw", "mcp-servers/sw", "vedix_mcp_sw.server"),
    ] {
        let srv = default_cfg
            .servers
            .get(name)
            .unwrap_or_else(|| panic!("missing `{name}` in desktop WP6 defaults"));
        match &srv.transport {
            TransportConfig::Stdio { command, args, .. } => {
                let expected = virtual_ws
                    .join(rel_dir)
                    .join(".venv")
                    .join("bin")
                    .join("python");
                assert_eq!(Path::new(command), expected.as_path());
                assert!(!command.contains("/home/"));
                assert_eq!(args, &vec!["-m".to_owned(), module.to_owned()]);
            }
            TransportConfig::HttpSse { .. } => panic!("expected stdio transport for `{name}`"),
        }
    }

    // Verify custom override for `cad` is preserved while `eda` and `sw` still get populated.
    let temp = TempDir::new().unwrap();
    let custom_toml = temp.path().join("mcp.toml");
    std::fs::write(
        &custom_toml,
        r#"
[mcp.servers.cad]
transport = "stdio"
command = "/opt/custom/cad-python"
args = ["-m", "custom_cad.server"]
auto_start = false
kill_on_timeout = true
"#,
    )
    .unwrap();

    let merged = load_default_wp6_mcp_config(virtual_ws, Some(&custom_toml))
        .expect("merged custom + WP6 default config must validate");
    match &merged.servers["cad"].transport {
        TransportConfig::Stdio { command, .. } => assert_eq!(command, "/opt/custom/cad-python"),
        _ => panic!("expected stdio"),
    }
    assert!(!merged.servers["cad"].auto_start);
    assert!(merged.servers.contains_key("eda"));
    assert!(merged.servers.contains_key("sw"));

    // Verify resolve_workspace_root locates repo root automatically from workspace cwd.
    let resolved = resolve_workspace_root();
    assert!(
        resolved.join("mcp-servers").join("cad").is_dir(),
        "resolved workspace root `{}` must contain mcp-servers/cad",
        resolved.display()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_reference_snippets_compile_cleanly_in_real_bwrap() {
    let root = repo_root();
    let mech_prompt =
        std::fs::read_to_string(root.join("prompts/v1/stage4_mechanical.prompt.md")).unwrap();
    let pcb_prompt =
        std::fs::read_to_string(root.join("prompts/v1/stage4_pcb.prompt.md")).unwrap();

    let mech_code = extract_python_fence(&mech_prompt);
    let pcb_code = extract_python_fence(&pcb_prompt);

    let temp = TempDir::new().unwrap();
    let ports = OrchestrationPorts::default_wp6_desktop(&root, None)
        .expect("default_wp6_desktop must succeed");
    let mcp_host = ports
        .mcp_host
        .clone()
        .expect("default_wp6_desktop must populate mcp_host");

    // Verify RuntimeBridge production desktop bootstrap starts cad/eda/sw & populates telemetry.
    let mut bridge = RuntimeBridge::spawn_with_orchestrator(
        StoreConfig::InMemory {
            cas_root: temp.path().join("bridge_cas"),
        },
        ports.clone(),
        egui::Context::default(),
    );
    let snap_ready = wait_for_snapshot(&mut bridge, Duration::from_secs(20), |s| {
        s.telemetry.mcp_servers.len() == 3 && s.telemetry.mcp_servers.iter().all(|srv| srv.healthy)
    })
    .await;
    let names: Vec<&str> = snap_ready
        .telemetry
        .mcp_servers
        .iter()
        .map(|s| s.name.as_ref())
        .collect();
    assert_eq!(names, vec!["cad", "eda", "sw"]);
    drop(bridge);

    // Direct compile_and_ingest against freshly started supervisor on an isolated HarnessStore.
    mcp_host
        .start_all()
        .await
        .expect("start cad/eda/sw MCP servers");
    let store = HarnessStore::open_in_memory(temp.path().join("cas"))
        .await
        .unwrap();
    let (_proj, iter) = store
        .create_project_with_root_iteration("Prompt Compat", "Zero-drift check", "v1.0")
        .await
        .unwrap();
    let thread = store
        .create_thread(iter.id, Stage::DomainEngineering, Domain::System, "S4")
        .await
        .unwrap();

    // 1. Mechanical prompt reference snippet -> real bwrap CadQuery compile
    let cad_outcome = compile_and_ingest(
        &store,
        ports.mcp.as_ref(),
        CompileAndIngestRequest {
            iteration_id: iter.id,
            stage: Stage::DomainEngineering,
            domain: Domain::Mechanical,
            thread_id: thread.id,
            server_name: "cad".to_owned(),
            tool_name: "cad_compile_parametric".to_owned(),
            arguments: json!({
                "source_code": mech_code,
                "engine": "cadquery",
                "logical_name": "prompt_ref_mech",
                "export_formats": ["step", "stl", "3mf", "glb"],
                "timeout_ms": 45_000,
            }),
            timeout_ms: Some(45_000),
            fallback_verification_artifact_id: None,
            verification_tier: CriticalityTier::Tier1Heuristic,
        },
        CancellationToken::new(),
    )
    .await
    .expect("cad MCP call error")
    .expect("mechanical prompt reference snippet must compile cleanly inside bwrap");

    assert_eq!(cad_outcome.structured_content["ok"], json!(true));
    assert_eq!(
        cad_outcome.structured_content["geometry_metadata"]["is_watertight"],
        json!(true)
    );
    let glb_art = cad_outcome
        .ingested_artifacts
        .iter()
        .find(|a| a.kind == ArtifactKind::Gltf)
        .expect("must ingest .glb");
    let glb_bytes = store.read_cas_bytes(&glb_art.blake3_hash).await.unwrap();
    assert!(glb_bytes.starts_with(b"glTF"), "expected binary .glb magic");

    // 2. PCB prompt reference snippet -> real bwrap Python->KiCad8 + real kicad-cli ERC/DRC
    let pcb_outcome = compile_and_ingest(
        &store,
        ports.mcp.as_ref(),
        CompileAndIngestRequest {
            iteration_id: iter.id,
            stage: Stage::DomainEngineering,
            domain: Domain::Pcb,
            thread_id: thread.id,
            server_name: "eda".to_owned(),
            tool_name: "eda_compile_board".to_owned(),
            arguments: json!({
                "source_code": pcb_code,
                "source_format": "py_kicad",
                "logical_name": "prompt_ref_pcb",
                "run_erc_drc": true,
                "export_fab": true,
                "fail_on_drc_errors": true,
                "timeout_ms": 45_000,
            }),
            timeout_ms: Some(45_000),
            fallback_verification_artifact_id: None,
            verification_tier: CriticalityTier::Tier1Heuristic,
        },
        CancellationToken::new(),
    )
    .await
    .expect("eda MCP call error")
    .expect("PCB prompt reference snippet must compile with 0 ERC/DRC errors inside bwrap");

    assert_eq!(pcb_outcome.structured_content["ok"], json!(true));
    let erc_drc = &pcb_outcome.structured_content["erc_drc"];
    assert_eq!(erc_drc["executed_with_kicad_cli"], json!(true));
    assert_eq!(erc_drc["passed"], json!(true));
    assert_eq!(erc_drc["erc_errors"], json!(0));
    assert_eq!(erc_drc["drc_errors"], json!(0));
    assert_eq!(erc_drc["unconnected_items"], json!(0));
    let pcb_art = pcb_outcome
        .ingested_artifacts
        .iter()
        .find(|a| a.kind == ArtifactKind::KicadPcb)
        .expect("must ingest .kicad_pcb");
    let pcb_bytes = store.read_cas_bytes(&pcb_art.blake3_hash).await.unwrap();
    assert!(!pcb_bytes.is_empty());

    mcp_host.shutdown_all().await.expect("clean MCP shutdown");
}

struct RepairSmokeLlm {
    valid_mech_snippet: String,
    observed_repair_prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl StageLlmPort for RepairSmokeLlm {
    async fn complete_structured_json(
        &self,
        request: StageLlmRequest,
        _cancel: CancellationToken,
    ) -> Result<StageLlmResponse, OrchestratorError> {
        let value = match request.schema_name.as_str() {
            "cross_domain_icd_v2" => json!({
                "schema_version": "2.0",
                "icd_version": "1.0.0",
                "coordinate_frame": {
                    "units": "mm",
                    "enclosure_frame_description": "Origin at enclosure bottom-left-front corner",
                    "pcb_local_frame_description": "Origin at PCB bottom-left corner",
                    "up_axis": "+Z",
                    "pcb_origin_in_enclosure_mm": [5.0, 5.0, 4.0],
                    "pcb_rotation_deg": [0.0, 0.0, 0.0]
                },
                "thermal": {
                    "estimated_power_w": 2.5,
                    "max_ambient_temp_c": 45.0,
                    "max_component_temp_c": 85.0,
                    "cooling_strategy": "passive_convection",
                    "notes": "Natural convection"
                },
                "mechanical": {
                    "enclosure_outer_bbox_mm": { "min_mm": [0.0, 0.0, 0.0], "max_mm": [90.0, 60.0, 26.0] },
                    "enclosure_cavity_mm": { "min_mm": [2.0, 2.0, 2.0], "max_mm": [88.0, 58.0, 24.0] },
                    "wall_thickness_mm": 2.0,
                    "min_clearance_mm": 1.0,
                    "mounting_holes": [
                        {
                            "id": "MH1",
                            "source_interface_id": "MIF-1",
                            "position_mm": [9.0, 9.0, 4.0],
                            "axis_normal": [0.0, 0.0, 1.0],
                            "diameter_mm": 3.2,
                            "thread_or_fastener": "M3",
                            "boss_height_mm": 4.0,
                            "keepout_radius_mm": 3.5,
                            "tolerance_mm": 0.25
                        }
                    ],
                    "connector_cutouts": [
                        {
                            "id": "CUT-USB1",
                            "source_interface_id": "EIF-1",
                            "connector_id": "CONN-USB",
                            "face": "-X",
                            "center_mm": [0.0, 25.0, 7.0],
                            "size_mm": [10.0, 4.5],
                            "clearance_mm": 0.5
                        }
                    ]
                },
                "pcb": {
                    "board_id": "MAIN_CTRL_PCB",
                    "thickness_mm": 1.6,
                    "layer_count": 4,
                    "outline_polygon_mm": [[0.0, 0.0], [70.0, 0.0], [70.0, 45.0], [0.0, 45.0]],
                    "max_component_height_top_mm": 8.0,
                    "max_component_height_bottom_mm": 1.5,
                    "estimated_power_w": 2.5,
                    "mounting_holes": [
                        {
                            "id": "MH1",
                            "source_interface_id": "MIF-1",
                            "position_mm": [4.0, 4.0],
                            "diameter_mm": 3.2,
                            "keepout_radius_mm": 3.5,
                            "plated": false,
                            "tolerance_mm": 0.15
                        }
                    ],
                    "keepout_zones": []
                },
                "electrical": {
                    "power_rails": [
                        {
                            "rail_id": "RAIL_3V3",
                            "source_interface_id": "EIF-1",
                            "net_name": "VCC_3V3",
                            "nominal_v": 3.3,
                            "tolerance_pct": 3.0,
                            "max_current_a": 1.5,
                            "max_ripple_mv": 30.0,
                            "source_subsystem": "power_reg",
                            "consumers": [
                                { "subsystem_id": "mcu", "typical_current_a": 0.25, "peak_current_a": 0.6 }
                            ]
                        }
                    ],
                    "connectors": [
                        {
                            "connector_id": "CONN-USB",
                            "source_interface_id": "EIF-1",
                            "ref_des": "J1",
                            "part_type": "USB-C",
                            "footprint": "Connector_USB:USB_C_Receptacle",
                            "side": "top",
                            "position_mm": [2.0, 20.0],
                            "rotation_deg": 90.0,
                            "has_enclosure_cutout": true,
                            "pins": [
                                { "pin_number": "1", "signal_name": "VBUS", "net_name": "VBUS_5V", "direction": "power_in", "voltage_domain_v": 5.0 },
                                { "pin_number": "2", "signal_name": "UART_TX", "net_name": "HOST_UART_TX", "direction": "output", "voltage_domain_v": 3.3 },
                                { "pin_number": "3", "signal_name": "GND", "net_name": "GND", "direction": "gnd", "voltage_domain_v": 0.0 }
                            ]
                        }
                    ]
                },
                "software": {
                    "openapi_spec_ref": "api_spec.yaml",
                    "comms_protocols": [
                        {
                            "protocol_id": "host_uart",
                            "source_interface_id": "SIF-1",
                            "bus_type": "uart",
                            "scope": "external_connector",
                            "connector_id": "CONN-USB",
                            "signal_nets": ["HOST_UART_TX"],
                            "data_rate_bps": 115200,
                            "framing": "8N1",
                            "endpoints_or_messages": []
                        }
                    ]
                }
            }),
            "stage4_mechanical_output_v1" => json!({
                "logical_name": "repaired_enclosure",
                "source_code": r#"from dataclasses import dataclass
import cadquery as cq

@dataclass
class Params:
    outer_len_mm: float = 90.0

PARAMS = Params()

def build(p: Params) -> cq.Assembly:
    raise RuntimeError("intentional kernel fault")
"#,
                "design_summary": "Intentionally failing attempt 1"
            }),
            "stage4_repair_output_v1" => {
                self.observed_repair_prompts
                    .lock()
                    .unwrap()
                    .push(request.user_prompt.clone());
                assert!(
                    request.user_prompt.contains("KERNEL_ERROR"),
                    "repair prompt must contain KERNEL_ERROR"
                );
                assert!(
                    request.user_prompt.contains("intentional kernel fault"),
                    "repair prompt must contain traceback/error message"
                );
                json!({
                    "updated_content": self.valid_mech_snippet,
                    "repair_summary": "Replaced broken build() with working CadQuery enclosure assembly"
                })
            }
            other => panic!("unexpected schema_name in RepairSmokeLlm: {other}"),
        };

        Ok(StageLlmResponse {
            value,
            model_id: "smoke-mock".to_owned(),
            usage: TokenUsage {
                prompt_tokens: 120,
                completion_tokens: 60,
                total_tokens: 180,
                cost_usd: Some(0.001),
            },
            raw_request_json: "{}".to_owned(),
            attempts: 1,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stage4_real_bwrap_repair_loop_recovers_on_attempt_2() {
    let root = repo_root();
    let mech_prompt =
        std::fs::read_to_string(root.join("prompts/v1/stage4_mechanical.prompt.md")).unwrap();
    let valid_mech_snippet = extract_python_fence(&mech_prompt);

    let ports = OrchestrationPorts::default_wp6_desktop(&root, None)
        .expect("default_wp6_desktop must succeed");
    let mcp_host = ports
        .mcp_host
        .clone()
        .expect("default_wp6_desktop must provide mcp_host");
    mcp_host.start_all().await.expect("start WP6 MCP servers");

    let temp = TempDir::new().unwrap();
    let store = Arc::new(
        HarnessStore::open_in_memory(temp.path().join("cas"))
            .await
            .unwrap(),
    );
    let (_proj, mut iter) = store
        .create_project_with_root_iteration("Repair Smoke", "Stage 4 real bwrap repair", "v1.0")
        .await
        .unwrap();

    // Advance cleanly from Intake -> DomainEngineering so Stage 4 gates are open.
    for stage in [
        Stage::Intake,
        Stage::PriorArt,
        Stage::Modifications,
        Stage::Feasibility,
    ] {
        store
            .commit_decision(NewDecision {
                iteration_id: iter.id,
                stage,
                domain: Domain::System,
                title: format!("Approve {}", stage.as_str()),
                rationale: "Closure test setup".to_owned(),
                constraint_json: json!({ "approved": true }),
                supersedes_decision_id: None,
            })
            .await
            .unwrap();
        let (next_iter, _) = store.advance_iteration_stage(iter.id, &[]).await.unwrap();
        iter = next_iter;
    }
    assert_eq!(iter.current_stage, Stage::DomainEngineering);

    store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: iter.id,
            stage: Stage::Feasibility,
            domain: Domain::System,
            kind: ArtifactKind::FeasibilityReport,
            logical_name: "feasibility_report.json".to_owned(),
            file_path: "stage3/feasibility_report.json".to_owned(),
            bytes: serde_json::to_vec_pretty(&json!({
                "schema_version": "1.0",
                "feasibility_verdict": "feasible",
                "verdict_rationale": "Mass and power budgets hold margin.",
                "selected_concept_id": "CONCEPT-A",
                "system_budgets": {
                    "mass_budget_g": { "allocated": 120.0, "limit": 200.0, "margin_pct": 40.0 },
                    "power_budget_w": { "allocated": 2.5, "limit": 5.0, "margin_pct": 50.0 },
                    "cost_budget_usd": { "allocated": 35.0, "limit": 60.0, "margin_pct": 41.6 }
                },
                "subsystems": [
                    {
                        "subsystem_id": "SUB-MECH-01",
                        "name": "Enclosure",
                        "domain": "mechanical",
                        "description": "90x60x26mm enclosure",
                        "key_components_or_modules": ["Base shell"],
                        "mass_g": 80.0,
                        "power_w": 0.0,
                        "cost_usd": 12.0,
                        "design_constraints": ["90x60x26mm"],
                        "risks": []
                    }
                ],
                "initial_icd": {
                    "icd_version": "0.1",
                    "mechanical_interfaces": [],
                    "electrical_interfaces": [],
                    "software_interfaces": []
                },
                "criticality_matrix": []
            }))
            .unwrap(),
            mime_type: Some("application/json".to_owned()),
            metadata_json: json!({}),
        })
        .await
        .unwrap();

    let thread = store
        .create_thread(
            iter.id,
            Stage::DomainEngineering,
            Domain::System,
            "v1.0 — Stage 4",
        )
        .await
        .unwrap();

    let llm = Arc::new(RepairSmokeLlm {
        valid_mech_snippet,
        observed_repair_prompts: Mutex::new(Vec::new()),
    });

    let orch = StageOrchestrator::new(
        Arc::clone(&store),
        Arc::clone(&llm),
        Arc::new(DynMcpAdapter(ports.mcp)),
        ContextAssembler::new(PromptRegistry::bundled_v1()),
    );

    // Phase 4A: validate ICD through real bwrap sw server & lock it in CAS.
    let icd_res = orch
        .run_stage4_phase4a_icd(iter.id, thread.id, None, CancellationToken::new())
        .await
        .expect("Phase 4A ICD validation must pass against real sw server");
    assert_eq!(icd_res.attempts, 1);

    // Phase 4B: Mechanical attempt 1 fails inside real bwrap with KERNEL_ERROR,
    // attempt 2 repairs using the exact prompt reference snippet and succeeds!
    let mech_res = orch
        .run_stage4_domain(
            iter.id,
            thread.id,
            Domain::Mechanical,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("Stage 4B Mechanical must recover on attempt 2");

    assert!(mech_res.compile_passed);
    assert_eq!(mech_res.attempts, 2);
    assert_eq!(llm.observed_repair_prompts.lock().unwrap().len(), 1);
    assert_eq!(
        mech_res
            .primary_viewport_artifact
            .as_ref()
            .expect("must have primary viewport artifact")
            .kind,
        ArtifactKind::Gltf
    );
    assert_eq!(
        mech_res
            .verification
            .as_ref()
            .expect("must record verification")
            .status,
        VerificationStatus::Passed
    );

    mcp_host.shutdown_all().await.expect("clean MCP shutdown");
}
