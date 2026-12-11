//! WP6-B deterministic unit & contract tests for `ArtifactKind` extensions, `compile_and_ingest`
//! BLAKE3 integrity verification, Phase 4A -> 4B ICD locking, and bounded Stage 4 repair loop.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Utc;
use harness_core::{
    compile_and_ingest, Artifact, ArtifactId, ArtifactKind, Blake3Hash, CompileAndIngestRequest,
    ContextAssembler, CriticalityTier, Decision, Domain, Iteration, IterationId, IterationStatus,
    Message, OrchestratorError, Project, ProjectId, PromptRegistry, Stage, StageArtifactWrite,
    StageDecisionWrite, StageLlmPort, StageLlmRequest, StageLlmResponse, StageMcpCall, StageMcpPort,
    StageMcpResult, StageMessageWrite, StageOrchestrator, StageOrchestratorConfig, StageStorePort, StageVerificationWrite, Thread,
    ThreadId, ThreadStatus, TokenUsage, TransitionOutcome, Verification, VerificationId,
    VerificationStatus,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct InMemoryStoreState {
    projects: HashMap<ProjectId, Project>,
    iterations: HashMap<IterationId, Iteration>,
    decisions: Vec<Decision>,
    artifacts: Vec<Artifact>,
    cas: HashMap<String, Vec<u8>>,
    threads: Vec<Thread>,
    messages: Vec<Message>,
    verifications: Vec<Verification>,
}

#[derive(Clone, Default)]
struct MockStore {
    inner: Arc<Mutex<InMemoryStoreState>>,
}

impl MockStore {
    fn seed_stage4_ready(&self) -> (Project, Iteration, Thread) {
        let now = Utc::now();
        let project = Project {
            id: ProjectId::new(),
            name: "WP6 Telemetry Enclosure".to_owned(),
            description: "Compact enclosure + carrier PCB + firmware".to_owned(),
            active_iteration_id: None,
            created_at: now,
            updated_at: now,
        };
        let iteration = Iteration {
            id: IterationId::new(),
            project_id: project.id,
            parent_iteration_id: None,
            branch_stage: None,
            version_tag: "v1.0".to_owned(),
            current_stage: Stage::DomainEngineering,
            status: IterationStatus::InProgress,
            created_at: now,
            frozen_at: None,
        };
        let thread = Thread {
            id: ThreadId::new(),
            iteration_id: iteration.id,
            stage: Stage::DomainEngineering,
            domain: Domain::System,
            title: "v1.0 — Stage 4".to_owned(),
            status: ThreadStatus::Open,
            created_at: now,
            updated_at: now,
        };

        let stage3_json = serde_json::to_vec_pretty(&json!({
            "schema_version": "1.0",
            "feasibility_verdict": "feasible",
            "verdict_rationale": "All mass, power, and BOM budgets hold margin.",
            "selected_concept_id": "CONCEPT-A",
            "system_budgets": {
                "mass_budget_g": { "allocated": 180.0, "limit": 250.0, "margin_pct": 28.0 },
                "power_budget_w": { "allocated": 2.5, "limit": 5.0, "margin_pct": 50.0 },
                "cost_budget_usd": { "allocated": 42.0, "limit": 60.0, "margin_pct": 30.0 }
            },
            "subsystems": [
                {
                    "subsystem_id": "SUB-MECH-01",
                    "name": "Enclosure",
                    "domain": "mechanical",
                    "description": "ABS shell",
                    "key_components_or_modules": ["Base", "Lid"],
                    "mass_g": 95.0,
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
        .unwrap();
        let hash_bytes = blake3::hash(&stage3_json);
        let stage3_hash = Blake3Hash::from_bytes(*hash_bytes.as_bytes());
        let stage3_art = Artifact {
            id: ArtifactId::new(),
            iteration_id: iteration.id,
            stage: Stage::Feasibility,
            domain: Domain::System,
            kind: ArtifactKind::FeasibilityReport,
            logical_name: "feasibility_report.json".to_owned(),
            blake3_hash: stage3_hash.clone(),
            size_bytes: stage3_json.len() as u64,
            file_path: "stage3/feasibility_report.json".to_owned(),
            metadata_json: json!({}),
            origin_artifact_id: None,
            created_at: now,
        };

        let mut g = self.inner.lock().unwrap();
        let mut proj = project.clone();
        proj.active_iteration_id = Some(iteration.id);
        g.projects.insert(proj.id, proj.clone());
        g.iterations.insert(iteration.id, iteration.clone());
        g.threads.push(thread.clone());
        g.cas.insert(stage3_hash.as_str().to_owned(), stage3_json);
        g.artifacts.push(stage3_art);
        (proj, iteration, thread)
    }

    fn artifacts(&self) -> Vec<Artifact> {
        self.inner.lock().unwrap().artifacts.clone()
    }

    fn verifications(&self) -> Vec<Verification> {
        self.inner.lock().unwrap().verifications.clone()
    }

    fn thread_status(&self, thread_id: ThreadId) -> ThreadStatus {
        self.inner
            .lock()
            .unwrap()
            .threads
            .iter()
            .find(|t| t.id == thread_id)
            .expect("thread must exist")
            .status
    }
}

#[async_trait]
impl StageStorePort for MockStore {
    async fn get_project(&self, id: ProjectId) -> Result<Project, OrchestratorError> {
        self.inner
            .lock()
            .unwrap()
            .projects
            .get(&id)
            .cloned()
            .ok_or_else(|| OrchestratorError::Store(format!("missing project {id}")))
    }

    async fn get_iteration(&self, id: IterationId) -> Result<Iteration, OrchestratorError> {
        self.inner
            .lock()
            .unwrap()
            .iterations
            .get(&id)
            .cloned()
            .ok_or_else(|| OrchestratorError::Store(format!("missing iteration {id}")))
    }

    async fn list_iterations_for_project(
        &self,
        project_id: ProjectId,
    ) -> Result<Vec<Iteration>, OrchestratorError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .iterations
            .values()
            .filter(|i| i.project_id == project_id)
            .cloned()
            .collect())
    }

    async fn active_decisions_at_stage(
        &self,
        iteration_id: IterationId,
        up_to_stage: Stage,
    ) -> Result<Vec<Decision>, OrchestratorError> {
        let g = self.inner.lock().unwrap();
        let all: Vec<Decision> = g
            .decisions
            .iter()
            .filter(|d| d.iteration_id == iteration_id)
            .cloned()
            .collect();
        Ok(harness_core::filter_active_decisions_at_stage(
            &all,
            up_to_stage,
        ))
    }

    async fn list_artifacts_for_iteration(
        &self,
        iteration_id: IterationId,
        stage: Option<Stage>,
    ) -> Result<Vec<Artifact>, OrchestratorError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .artifacts
            .iter()
            .filter(|a| a.iteration_id == iteration_id && stage.map_or(true, |s| a.stage == s))
            .cloned()
            .collect())
    }

    async fn read_cas_bytes(&self, hash: &Blake3Hash) -> Result<Vec<u8>, OrchestratorError> {
        self.inner
            .lock()
            .unwrap()
            .cas
            .get(hash.as_str())
            .cloned()
            .ok_or_else(|| OrchestratorError::Store(format!("missing cas {hash}")))
    }

    async fn store_artifact_bytes(
        &self,
        input: StageArtifactWrite,
    ) -> Result<Artifact, OrchestratorError> {
        let digest = blake3::hash(&input.bytes);
        let hash = Blake3Hash::from_bytes(*digest.as_bytes());
        let art = Artifact {
            id: ArtifactId::new(),
            iteration_id: input.iteration_id,
            stage: input.stage,
            domain: input.domain,
            kind: input.kind,
            logical_name: input.logical_name,
            blake3_hash: hash.clone(),
            size_bytes: input.bytes.len() as u64,
            file_path: input.file_path,
            metadata_json: input.metadata_json,
            origin_artifact_id: None,
            created_at: Utc::now(),
        };
        let mut g = self.inner.lock().unwrap();
        g.cas.insert(hash.as_str().to_owned(), input.bytes);
        g.artifacts.push(art.clone());
        Ok(art)
    }

    async fn list_threads_for_iteration(
        &self,
        iteration_id: IterationId,
        stage: Option<Stage>,
    ) -> Result<Vec<Thread>, OrchestratorError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .threads
            .iter()
            .filter(|t| t.iteration_id == iteration_id && stage.map_or(true, |s| t.stage == s))
            .cloned()
            .collect())
    }

    async fn create_thread(
        &self,
        iteration_id: IterationId,
        stage: Stage,
        domain: Domain,
        title: String,
    ) -> Result<Thread, OrchestratorError> {
        let t = Thread {
            id: ThreadId::new(),
            iteration_id,
            stage,
            domain,
            title,
            status: ThreadStatus::Open,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        self.inner.lock().unwrap().threads.push(t.clone());
        Ok(t)
    }

    async fn update_thread_status(
        &self,
        thread_id: ThreadId,
        status: ThreadStatus,
    ) -> Result<Thread, OrchestratorError> {
        let mut g = self.inner.lock().unwrap();
        let t = g
            .threads
            .iter_mut()
            .find(|t| t.id == thread_id)
            .ok_or_else(|| OrchestratorError::Store(format!("missing thread {thread_id}")))?;
        t.status = status;
        t.updated_at = Utc::now();
        Ok(t.clone())
    }

    async fn append_message(&self, input: StageMessageWrite) -> Result<Message, OrchestratorError> {
        let msg = Message {
            id: harness_core::MessageId::new(),
            thread_id: input.thread_id,
            role: input.role,
            content: input.content,
            model_id: input.model_id,
            token_usage: input.token_usage,
            tool_calls_json: input.tool_calls_json,
            created_at: Utc::now(),
        };
        self.inner.lock().unwrap().messages.push(msg.clone());
        Ok(msg)
    }

    async fn commit_decision(
        &self,
        input: StageDecisionWrite,
    ) -> Result<Decision, OrchestratorError> {
        let dec = Decision {
            id: harness_core::DecisionId::new(),
            iteration_id: input.iteration_id,
            stage: input.stage,
            domain: input.domain,
            title: input.title,
            rationale: input.rationale,
            constraint_json: input.constraint_json,
            supersedes_decision_id: input.supersedes_decision_id,
            origin_decision_id: None,
            committed_at: Utc::now(),
        };
        self.inner.lock().unwrap().decisions.push(dec.clone());
        Ok(dec)
    }

    async fn advance_iteration_stage(
        &self,
        iteration_id: IterationId,
        _required_domains: &[Domain],
    ) -> Result<(Iteration, TransitionOutcome), OrchestratorError> {
        let mut g = self.inner.lock().unwrap();
        let iter = g.iterations.get_mut(&iteration_id).unwrap();
        let outcome = match iter.current_stage.next() {
            Some(next) => {
                iter.current_stage = next;
                TransitionOutcome::AdvanceTo(next)
            }
            None => TransitionOutcome::CompleteIteration,
        };
        Ok((iter.clone(), outcome))
    }

    async fn branch_iteration(
        &self,
        parent_id: IterationId,
        branch_stage: Stage,
        new_version_tag: String,
    ) -> Result<Iteration, OrchestratorError> {
        let mut g = self.inner.lock().unwrap();
        let parent = g.iterations.get(&parent_id).unwrap().clone();
        let child = Iteration {
            id: IterationId::new(),
            project_id: parent.project_id,
            parent_iteration_id: Some(parent_id),
            branch_stage: Some(branch_stage),
            version_tag: new_version_tag,
            current_stage: branch_stage,
            status: IterationStatus::InProgress,
            created_at: Utc::now(),
            frozen_at: None,
        };
        g.iterations.insert(child.id, child.clone());
        Ok(child)
    }

    async fn record_verification(
        &self,
        input: StageVerificationWrite,
    ) -> Result<Verification, OrchestratorError> {
        let mut g = self.inner.lock().unwrap();
        let art_hash = g
            .artifacts
            .iter()
            .find(|a| a.id == input.artifact_id)
            .map(|a| a.blake3_hash.clone())
            .ok_or_else(|| {
                OrchestratorError::Store(format!("missing artifact {}", input.artifact_id))
            })?;
        let v = Verification {
            id: VerificationId::new(),
            artifact_id: input.artifact_id,
            artifact_blake3_hash: art_hash,
            tier: input.tier,
            status: input.status,
            passed: input.status.is_passing(),
            metrics_json: input.metrics_json,
            report_md: input.report_md,
            executed_at: Utc::now(),
        };
        g.verifications.push(v.clone());
        Ok(v)
    }

    async fn list_verifications_for_iteration(
        &self,
        iteration_id: IterationId,
    ) -> Result<Vec<Verification>, OrchestratorError> {
        let g = self.inner.lock().unwrap();
        Ok(g
            .verifications
            .iter()
            .filter(|v| {
                g.artifacts
                    .iter()
                    .any(|a| a.id == v.artifact_id && a.iteration_id == iteration_id)
            })
            .cloned()
            .collect())
    }
}

fn valid_icd_v2_json() -> Value {
    json!({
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
            "layer_count": 2,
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
    })
}

#[derive(Default)]
struct RecordingMockLlm {
    requests: Mutex<Vec<StageLlmRequest>>,
    fail_repair_with_budget: bool,
}

#[async_trait]
impl StageLlmPort for RecordingMockLlm {
    async fn complete_structured_json(
        &self,
        request: StageLlmRequest,
        _cancel: CancellationToken,
    ) -> Result<StageLlmResponse, OrchestratorError> {
        self.requests.lock().unwrap().push(request.clone());
        if self.fail_repair_with_budget && request.schema_name == "stage4_repair_output_v1" {
            return Err(OrchestratorError::BudgetExceeded(
                "max session cost $0.10 exceeded".to_owned(),
            ));
        }

        let value = match request.schema_name.as_str() {
            "cross_domain_icd_v2" => valid_icd_v2_json(),
            "stage4_mechanical_output_v1" => json!({
                "logical_name": "enclosure_shell",
                "source_code": "from dataclasses import dataclass\nPARAMS = {}\n",
                "design_summary": "Box shell coupled to ICD MH1"
            }),
            "stage4_pcb_output_v1" => json!({
                "logical_name": "ctrl_board",
                "source_code": "from dataclasses import dataclass\nPARAMS = {}\n",
                "design_summary": "2-layer board coupled to ICD MAIN_CTRL_PCB"
            }),
            "stage4_software_output_v1" => json!({
                "logical_name": "fw_arch",
                "target_stack": "rust_embedded",
                "openapi_yaml": null,
                "diagram_dot": "digraph G { MCU -> UART; }",
                "sw_spec_json": {
                    "summary": "Telemetry loop",
                    "modules": [{ "name": "telemetry", "responsibility": "Stream UART frames" }],
                    "state_machine": ["Init", "Run"]
                },
                "design_summary": "Embedded firmware scaffold"
            }),
            "stage4_repair_output_v1" => json!({
                "updated_content": "from dataclasses import dataclass\nPARAMS = {'repaired': True}\n",
                "repair_summary": "Applied repair patch"
            }),
            other => panic!("unexpected schema_name in mock LLM: {other}"),
        };

        Ok(StageLlmResponse {
            value,
            model_id: "mock-model-wp6".to_owned(),
            usage: TokenUsage {
                prompt_tokens: 100,
                completion_tokens: 50,
                total_tokens: 150,
                cost_usd: Some(0.001),
            },
            raw_request_json: "{}".to_owned(),
            attempts: 1,
        })
    }
}

type McpHandler = Box<dyn Fn(&StageMcpCall) -> Result<StageMcpResult, OrchestratorError> + Send + Sync>;

struct MockMcp {
    calls: AtomicUsize,
    recorded_calls: Mutex<Vec<StageMcpCall>>,
    handler: McpHandler,
}

impl MockMcp {
    fn new(
        handler: impl Fn(&StageMcpCall) -> Result<StageMcpResult, OrchestratorError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            recorded_calls: Mutex::new(Vec::new()),
            handler: Box::new(handler),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl StageMcpPort for MockMcp {
    async fn call_tool(
        &self,
        call: StageMcpCall,
        _cancel: CancellationToken,
    ) -> Result<StageMcpResult, OrchestratorError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.recorded_calls.lock().unwrap().push(call.clone());
        (self.handler)(&call)
    }
}

fn error_mcp_result(error_code: &str, message: &str) -> StageMcpResult {
    StageMcpResult {
        structured_content: Some(json!({
            "error_code": error_code,
            "message": message,
            "line": 12,
            "column": 4,
            "traceback": format!("Traceback (most recent call last):\n  line 12: {message}"),
            "diagnostics": [],
            "repair_hints": ["Fix the offending geometry expression"],
            "sandbox_mode": "bwrap",
            "duration_ms": 15,
        })),
        text_content: message.to_owned(),
        is_error: true,
        duration_ms: 15,
        raw_request_json: "{}".to_owned(),
        raw_response_json: "{}".to_owned(),
    }
}

fn staging_dir_from(call: &StageMcpCall) -> PathBuf {
    PathBuf::from(
        call.arguments["staging_dir"]
            .as_str()
            .expect("compile_and_ingest must inject staging_dir"),
    )
}

#[test]
fn artifact_kind_new_variants_round_trip_and_mappings() {
    let cases = [
        (ArtifactKind::ThreeMf, "three_mf", false, Domain::Mechanical),
        (ArtifactKind::PcbScript, "pcb_script", true, Domain::Pcb),
        (ArtifactKind::PnpCsv, "pnp_csv", false, Domain::Pcb),
        (ArtifactKind::ErcDrcJson, "erc_drc_json", false, Domain::Pcb),
        (ArtifactKind::OpenApiYaml, "openapi_yaml", true, Domain::Software),
        (ArtifactKind::RepoScaffoldZip, "repo_scaffold_zip", false, Domain::Software),
        (ArtifactKind::CadScript, "cad_script", true, Domain::Mechanical),
        (ArtifactKind::IcdJson, "icd_json", true, Domain::System),
        (ArtifactKind::SwSpec, "sw_spec", true, Domain::Software),
    ];

    for (kind, expected_str, expected_editable, expected_domain) in cases {
        assert_eq!(kind.as_str(), expected_str);
        assert_eq!(ArtifactKind::from_name(expected_str), kind);
        let json_str = serde_json::to_string(&kind).unwrap();
        let parsed: ArtifactKind = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed, kind);
        assert_eq!(kind.is_editable_parametric_source(), expected_editable);
        assert_eq!(kind.default_domain(), expected_domain);
    }

    let custom = ArtifactKind::from_name("dot");
    assert_eq!(custom, ArtifactKind::Other("dot".to_owned()));
    assert_eq!(custom.as_str(), "dot");
    assert_eq!(custom.default_domain(), Domain::System);
}

#[tokio::test]
async fn compile_and_ingest_verifies_blake3_rejects_mismatch_and_cleans_staging_dir() {
    let store = MockStore::default();
    let (_proj, iter, thread) = store.seed_stage4_ready();

    let captured_staging = Arc::new(Mutex::new(None::<PathBuf>));
    let captured_ref = Arc::clone(&captured_staging);

    let mcp_mismatch = MockMcp::new(move |call| {
        let staging = staging_dir_from(call);
        *captured_ref.lock().unwrap() = Some(staging.clone());
        let file_path = staging.join("model.glb");
        let payload = b"glTF_fake_payload_bytes";
        std::fs::write(&file_path, payload).unwrap();

        Ok(StageMcpResult {
            structured_content: Some(json!({
                "artifacts": [{
                    "kind": "gltf",
                    "logical_name": "model.glb",
                    "filename": "model.glb",
                    "mime_type": "model/gltf-binary",
                    "size_bytes": payload.len(),
                    "blake3_hex": "0000000000000000000000000000000000000000000000000000000000000000",
                    "staging_path": file_path.to_string_lossy(),
                    "inline_utf8": null
                }],
                "geometry_metadata": {
                    "is_watertight": true,
                    "solid_count": 1,
                    "face_count": 6,
                    "volume_mm3": 1000.0
                }
            })),
            text_content: "ok".to_owned(),
            is_error: false,
            duration_ms: 10,
            raw_request_json: "{}".to_owned(),
            raw_response_json: "{}".to_owned(),
        })
    });

    let err = compile_and_ingest(
        &store,
        &mcp_mismatch,
        CompileAndIngestRequest {
            iteration_id: iter.id,
            stage: Stage::DomainEngineering,
            domain: Domain::Mechanical,
            thread_id: thread.id,
            server_name: "cad".to_owned(),
            tool_name: "cad_compile_parametric".to_owned(),
            arguments: json!({ "source_code": "PARAMS = {}" }),
            timeout_ms: Some(10_000),
            fallback_verification_artifact_id: None,
            verification_tier: CriticalityTier::Tier1Heuristic,
        },
        CancellationToken::new(),
    )
    .await
    .expect_err("BLAKE3 mismatch must fail closed");

    assert!(matches!(err, OrchestratorError::IntegrityMismatch { .. }));
    // TempDir must be dropped & cleaned up even on error.
    let staged_path = captured_staging.lock().unwrap().take().unwrap();
    assert!(
        !staged_path.exists(),
        "staging_dir `{}` must be removed on drop",
        staged_path.display()
    );
    // Only the Stage 3 artifact seeded initially may exist; 0 new artifacts ingested.
    assert_eq!(store.artifacts().len(), 1);
    assert!(store.verifications().is_empty());

    // Matching BLAKE3 succeeds and ingests artifact + Verification.
    let mcp_match = MockMcp::new(|call| {
        let staging = staging_dir_from(call);
        let file_path = staging.join("model.glb");
        let payload = b"glTF_valid_binary_payload";
        std::fs::write(&file_path, payload).unwrap();
        let digest = blake3::hash(payload).to_hex().to_string();

        Ok(StageMcpResult {
            structured_content: Some(json!({
                "artifacts": [{
                    "kind": "gltf",
                    "logical_name": "model.glb",
                    "filename": "model.glb",
                    "mime_type": "model/gltf-binary",
                    "size_bytes": payload.len(),
                    "blake3_hex": digest,
                    "staging_path": file_path.to_string_lossy(),
                    "inline_utf8": null
                }],
                "geometry_metadata": {
                    "is_watertight": true,
                    "solid_count": 1,
                    "face_count": 6,
                    "volume_mm3": 1200.0
                }
            })),
            text_content: "ok".to_owned(),
            is_error: false,
            duration_ms: 12,
            raw_request_json: "{}".to_owned(),
            raw_response_json: "{}".to_owned(),
        })
    });

    let outcome = compile_and_ingest(
        &store,
        &mcp_match,
        CompileAndIngestRequest {
            iteration_id: iter.id,
            stage: Stage::DomainEngineering,
            domain: Domain::Mechanical,
            thread_id: thread.id,
            server_name: "cad".to_owned(),
            tool_name: "cad_compile_parametric".to_owned(),
            arguments: json!({ "source_code": "PARAMS = {}" }),
            timeout_ms: Some(10_000),
            fallback_verification_artifact_id: None,
            verification_tier: CriticalityTier::Tier1Heuristic,
        },
        CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(outcome.ingested_artifacts.len(), 1);
    assert_eq!(outcome.ingested_artifacts[0].kind, ArtifactKind::Gltf);
    assert!(outcome.primary_viewport_artifact.is_some());
    assert_eq!(
        outcome.verification.unwrap().status,
        VerificationStatus::Passed
    );
}

#[tokio::test]
async fn phase4a_locks_icd_before_phase4b_and_injects_exact_icd_into_all_domains() {
    let store = Arc::new(MockStore::default());
    let (_proj, iter, thread) = store.seed_stage4_ready();
    let llm = Arc::new(RecordingMockLlm::default());
    let mcp = Arc::new(MockMcp::new(|call| {
        let staging = staging_dir_from(call);
        match call.tool_name.as_str() {
            "sw_validate_icd_and_openapi" => Ok(StageMcpResult {
                structured_content: Some(json!({
                    "valid": true,
                    "warnings": [],
                    "artifacts": []
                })),
                text_content: "valid".to_owned(),
                is_error: false,
                duration_ms: 5,
                raw_request_json: "{}".to_owned(),
                raw_response_json: "{}".to_owned(),
            }),
            "cad_compile_parametric" => {
                let glb = staging.join("enclosure_shell.glb");
                let bytes = b"glTF\x02\x00\x00\x00";
                std::fs::write(&glb, bytes).unwrap();
                Ok(StageMcpResult {
                    structured_content: Some(json!({
                        "artifacts": [{
                            "kind": "gltf",
                            "logical_name": "enclosure_shell.glb",
                            "filename": "enclosure_shell.glb",
                            "mime_type": "model/gltf-binary",
                            "size_bytes": bytes.len(),
                            "blake3_hex": blake3::hash(bytes).to_hex().to_string(),
                            "staging_path": glb.to_string_lossy(),
                        }],
                        "geometry_metadata": { "is_watertight": true, "solid_count": 1, "face_count": 6, "volume_mm3": 100.0 }
                    })),
                    text_content: "ok".to_owned(),
                    is_error: false,
                    duration_ms: 8,
                    raw_request_json: "{}".to_owned(),
                    raw_response_json: "{}".to_owned(),
                })
            }
            "eda_compile_board" => {
                let pcb = staging.join("ctrl_board.kicad_pcb");
                let bytes = b"(kicad_pcb (version 20240108))";
                std::fs::write(&pcb, bytes).unwrap();
                Ok(StageMcpResult {
                    structured_content: Some(json!({
                        "artifacts": [{
                            "kind": "kicad_pcb",
                            "logical_name": "ctrl_board.kicad_pcb",
                            "filename": "ctrl_board.kicad_pcb",
                            "mime_type": "text/plain",
                            "size_bytes": bytes.len(),
                            "blake3_hex": blake3::hash(bytes).to_hex().to_string(),
                            "staging_path": pcb.to_string_lossy(),
                        }],
                        "erc_drc": {
                            "executed_with_kicad_cli": true,
                            "passed": true,
                            "erc_errors": 0,
                            "drc_errors": 0,
                            "unconnected_items": 0,
                            "erc_warnings": 0,
                            "drc_warnings": 0
                        }
                    })),
                    text_content: "ok".to_owned(),
                    is_error: false,
                    duration_ms: 9,
                    raw_request_json: "{}".to_owned(),
                    raw_response_json: "{}".to_owned(),
                })
            }
            "sw_render_diagram_svg" => {
                let svg = staging.join("fw_arch_arch.svg");
                let bytes = br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="40"></svg>"#;
                std::fs::write(&svg, bytes).unwrap();
                Ok(StageMcpResult {
                    structured_content: Some(json!({
                        "artifacts": [{
                            "kind": "diagram_svg",
                            "logical_name": "fw_arch_arch.svg",
                            "filename": "fw_arch_arch.svg",
                            "mime_type": "image/svg+xml",
                            "size_bytes": bytes.len(),
                            "blake3_hex": blake3::hash(bytes).to_hex().to_string(),
                            "staging_path": svg.to_string_lossy(),
                        }],
                        "warnings": []
                    })),
                    text_content: "ok".to_owned(),
                    is_error: false,
                    duration_ms: 4,
                    raw_request_json: "{}".to_owned(),
                    raw_response_json: "{}".to_owned(),
                })
            }
            "sw_generate_scaffold" => {
                let zip = staging.join("fw_arch_scaffold.zip");
                let bytes = b"PK\x05\x06\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
                std::fs::write(&zip, bytes).unwrap();
                Ok(StageMcpResult {
                    structured_content: Some(json!({
                        "artifacts": [{
                            "kind": "repo_scaffold_zip",
                            "logical_name": "fw_arch_scaffold.zip",
                            "filename": "fw_arch_scaffold.zip",
                            "mime_type": "application/zip",
                            "size_bytes": bytes.len(),
                            "blake3_hex": blake3::hash(bytes).to_hex().to_string(),
                            "staging_path": zip.to_string_lossy(),
                        }],
                        "warnings": []
                    })),
                    text_content: "ok".to_owned(),
                    is_error: false,
                    duration_ms: 4,
                    raw_request_json: "{}".to_owned(),
                    raw_response_json: "{}".to_owned(),
                })
            }
            other => panic!("unexpected MCP tool call: {other}"),
        }
    }));

    let orch = StageOrchestrator::new(
        Arc::clone(&store),
        Arc::clone(&llm),
        Arc::clone(&mcp),
        ContextAssembler::new(PromptRegistry::bundled_v1()),
    );

    // Phase 4B before Phase 4A must fail with MissingStageArtifact(IcdJson).
    let pre_err = orch
        .run_stage4_domain(
            iter.id,
            thread.id,
            Domain::Mechanical,
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("Phase 4B cannot run before Phase 4A locks CrossDomainIcdV2");
    assert!(matches!(
        pre_err,
        OrchestratorError::MissingStageArtifact {
            stage: Stage::DomainEngineering,
            kind: ArtifactKind::IcdJson
        }
    ));

    // Phase 4A validates & locks CrossDomainIcdV2.
    let icd_res = orch
        .run_stage4_phase4a_icd(iter.id, thread.id, None, CancellationToken::new())
        .await
        .expect("Phase 4A must validate and lock ICD");
    assert_eq!(icd_res.icd_artifact.kind, ArtifactKind::IcdJson);
    assert_eq!(icd_res.attempts, 1);

    // Now run all 3 specialist domains in Phase 4B.
    for domain in Domain::SPECIALIST_DOMAINS {
        let res = orch
            .run_stage4_domain(iter.id, thread.id, domain, None, CancellationToken::new())
            .await
            .expect("Phase 4B domain should succeed once Phase 4A is locked");
        assert!(res.compile_passed);
        assert_eq!(res.attempts, 1);
    }

    // Verify all 3 Phase 4B LLM prompts received the exact locked CrossDomainIcdV2 markers.
    let reqs = llm.requests.lock().unwrap();
    for schema in [
        "stage4_mechanical_output_v1",
        "stage4_pcb_output_v1",
        "stage4_software_output_v1",
    ] {
        let req = reqs
            .iter()
            .find(|r| r.schema_name == schema)
            .unwrap_or_else(|| panic!("missing request for {schema}"));
        assert!(
            req.user_prompt.contains("MAIN_CTRL_PCB"),
            "{schema} prompt must contain locked Phase 4A ICD"
        );
        assert!(
            req.user_prompt.contains("CONN-USB"),
            "{schema} prompt must contain locked Phase 4A connector ID"
        );
    }
}

#[tokio::test]
async fn bounded_repair_loop_clamps_to_4_retries_and_aborts_on_non_retryable_and_budget() {
    // 1) stage4_max_retries=99 clamps to 4 -> max 5 attempts on retryable KERNEL_ERROR.
    {
        let store = Arc::new(MockStore::default());
        let (_proj, iter, thread) = store.seed_stage4_ready();
        let llm = Arc::new(RecordingMockLlm::default());
        let mcp = Arc::new(MockMcp::new(|call| match call.tool_name.as_str() {
            "sw_validate_icd_and_openapi" => Ok(StageMcpResult {
                structured_content: Some(json!({ "valid": true, "warnings": [], "artifacts": [] })),
                text_content: "valid".to_owned(),
                is_error: false,
                duration_ms: 2,
                raw_request_json: "{}".to_owned(),
                raw_response_json: "{}".to_owned(),
            }),
            "cad_compile_parametric" => Ok(error_mcp_result("KERNEL_ERROR", "BRep null shape")),
            other => panic!("unexpected tool {other}"),
        }));
        let cfg = StageOrchestratorConfig {
            stage4_max_retries: 99,
            ..StageOrchestratorConfig::default()
        };
        assert_eq!(cfg.effective_stage4_max_retries(), 4);

        let orch = StageOrchestrator::with_config(
            Arc::clone(&store),
            Arc::clone(&llm),
            Arc::clone(&mcp),
            ContextAssembler::new(PromptRegistry::bundled_v1()),
            cfg,
        );
        orch.run_stage4_phase4a_icd(iter.id, thread.id, None, CancellationToken::new())
            .await
            .unwrap();

        let res = orch
            .run_stage4_domain(
                iter.id,
                thread.id,
                Domain::Mechanical,
                None,
                CancellationToken::new(),
            )
            .await
            .expect("exhaustion returns Ok(Stage4DomainResult { compile_passed: false })");

        assert!(!res.compile_passed);
        assert_eq!(res.attempts, 5, "1 initial + 4 clamped retries = 5 attempts");
        assert_eq!(
            res.last_error.as_ref().unwrap().error_code,
            "KERNEL_ERROR"
        );
        assert_eq!(
            res.verification.as_ref().unwrap().status,
            VerificationStatus::Failed
        );
        assert_eq!(store.thread_status(thread.id), ThreadStatus::Open);
    }

    // 2) SANDBOX_VIOLATION and TOOLCHAIN_MISSING abort immediately with 0 retries (1 attempt).
    for non_retryable in ["SANDBOX_VIOLATION", "TOOLCHAIN_MISSING"] {
        let store = Arc::new(MockStore::default());
        let (_proj, iter, thread) = store.seed_stage4_ready();
        let llm = Arc::new(RecordingMockLlm::default());
        let code_owned = non_retryable.to_owned();
        let mcp = Arc::new(MockMcp::new(move |call| match call.tool_name.as_str() {
            "sw_validate_icd_and_openapi" => Ok(StageMcpResult {
                structured_content: Some(json!({ "valid": true, "warnings": [], "artifacts": [] })),
                text_content: "valid".to_owned(),
                is_error: false,
                duration_ms: 2,
                raw_request_json: "{}".to_owned(),
                raw_response_json: "{}".to_owned(),
            }),
            "eda_compile_board" => Ok(error_mcp_result(&code_owned, "hard failure")),
            other => panic!("unexpected tool {other}"),
        }));

        let orch = StageOrchestrator::new(
            Arc::clone(&store),
            Arc::clone(&llm),
            Arc::clone(&mcp),
            ContextAssembler::new(PromptRegistry::bundled_v1()),
        );
        orch.run_stage4_phase4a_icd(iter.id, thread.id, None, CancellationToken::new())
            .await
            .unwrap();

        let err = orch
            .run_stage4_domain(iter.id, thread.id, Domain::Pcb, None, CancellationToken::new())
            .await
            .expect_err("non-retryable error must abort with Err");
        match err {
            OrchestratorError::NonRetryableMcpError { error_code, .. } => {
                assert_eq!(error_code, non_retryable);
            }
            other => panic!("expected NonRetryableMcpError, got {other:?}"),
        }
        // 1 call for Phase 4A + 1 call for attempt 1 PCB compile = 2 total MCP calls (0 retries!).
        assert_eq!(
            mcp.call_count(),
            2,
            "{non_retryable} must perform 0 repair retries"
        );
    }

    // 3) BudgetExceeded from LLM on retry aborts immediately.
    {
        let store = Arc::new(MockStore::default());
        let (_proj, iter, thread) = store.seed_stage4_ready();
        let llm = Arc::new(RecordingMockLlm {
            requests: Mutex::new(Vec::new()),
            fail_repair_with_budget: true,
        });
        let mcp = Arc::new(MockMcp::new(|call| match call.tool_name.as_str() {
            "sw_validate_icd_and_openapi" => Ok(StageMcpResult {
                structured_content: Some(json!({ "valid": true, "warnings": [], "artifacts": [] })),
                text_content: "valid".to_owned(),
                is_error: false,
                duration_ms: 2,
                raw_request_json: "{}".to_owned(),
                raw_response_json: "{}".to_owned(),
            }),
            "cad_compile_parametric" => Ok(error_mcp_result("SYNTAX_ERROR", "bad syntax")),
            other => panic!("unexpected tool {other}"),
        }));
        let orch = StageOrchestrator::new(
            Arc::clone(&store),
            Arc::clone(&llm),
            Arc::clone(&mcp),
            ContextAssembler::new(PromptRegistry::bundled_v1()),
        );
        orch.run_stage4_phase4a_icd(iter.id, thread.id, None, CancellationToken::new())
            .await
            .unwrap();

        let err = orch
            .run_stage4_domain(
                iter.id,
                thread.id,
                Domain::Mechanical,
                None,
                CancellationToken::new(),
            )
            .await
            .expect_err("LLM BudgetExceeded on repair must abort");
        assert!(matches!(err, OrchestratorError::BudgetExceeded(_)));
        assert_eq!(mcp.call_count(), 2, "must not run a second compile after BudgetExceeded");
    }
}
