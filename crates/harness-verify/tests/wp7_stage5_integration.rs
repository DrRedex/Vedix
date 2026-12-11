//! WP7 Stage 5 cross-domain integration grader and engineering-waiver adversarial tests.

use std::io::{Cursor, Write};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::Utc;
use harness_core::{
    Artifact, ArtifactId, Blake3Hash, CriticalityTier, Decision, DecisionId, Domain, FsmError,
    Iteration, IterationId, IterationStatus, Message, OrchestratorError, Project, ProjectId,
    PromptRegistry, Stage, StageArtifactWrite, StageDecisionWrite, StageFsm, StageGateContext,
    StageLlmPort, StageLlmRequest, StageLlmResponse, StageMessageWrite, StageStorePort,
    StageVerificationWrite, Thread, ThreadId, ThreadStatus, TokenUsage, TransitionOutcome,
    Verification, VerificationId, VerificationStatus,
};
use harness_verify::{
    apply_stage5_action, run_deterministic_stage5_checks, run_stage5_integration_audit,
    CrossDomainIcdV2, Stage5AuditInput, Stage5AuditReport, Stage5DeterministicInput,
    Stage5RoutingAction, VerifyError, WaiverRecord,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

fn base_icd() -> CrossDomainIcdV2 {
    serde_json::from_value(json!({
        "schema_version": "2.0",
        "icd_version": "1.0.0",
        "coordinate_frame": {
            "units": "mm",
            "enclosure_frame_description": "Enclosure bottom-left-front",
            "pcb_local_frame_description": "PCB bottom-left",
            "up_axis": "+Z",
            "pcb_origin_in_enclosure_mm": [5.0, 5.0, 6.0],
            "pcb_rotation_deg": [0.0, 0.0, 0.0]
        },
        "thermal": {
            "estimated_power_w": 2.5,
            "max_ambient_temp_c": 45.0,
            "max_component_temp_c": 85.0,
            "cooling_strategy": "passive",
            "notes": "natural convection"
        },
        "mechanical": {
            "enclosure_outer_bbox_mm": { "min_mm": [0.0, 0.0, 0.0], "max_mm": [90.0, 60.0, 30.0] },
            "enclosure_cavity_mm": { "min_mm": [2.0, 2.0, 2.0], "max_mm": [88.0, 58.0, 24.0] },
            "wall_thickness_mm": 2.0,
            "min_clearance_mm": 1.0,
            "mounting_holes": [
                {
                    "id": "MH1",
                    "source_interface_id": "MIF-1",
                    "position_mm": [9.0, 9.0, 6.0],
                    "axis_normal": [0.0, 0.0, 1.0],
                    "diameter_mm": 3.2,
                    "thread_or_fastener": "M3",
                    "boss_height_mm": 4.0,
                    "keepout_radius_mm": 3.5,
                    "tolerance_mm": 0.25
                }
            ],
            "connector_cutouts": []
        },
        "pcb": {
            "board_id": "MAIN",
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
            "connectors": []
        },
        "software": {
            "openapi_spec_ref": null,
            "comms_protocols": [
                {
                    "protocol_id": "spi1",
                    "source_interface_id": "SIF-1",
                    "bus_type": "spi",
                    "scope": "board_internal",
                    "connector_id": null,
                    "signal_nets": ["SPI1_MOSI", "SPI1_SCK"],
                    "data_rate_bps": 1000000,
                    "framing": "8N1",
                    "endpoints_or_messages": []
                }
            ]
        }
    }))
    .expect("valid base CrossDomainIcdV2")
}

fn base_board(nets: &[&str]) -> String {
    let mut board = String::from("(kicad_pcb (version 20231120)\n  (net 0 \"\")\n");
    for (index, net) in nets.iter().enumerate() {
        board.push_str(&format!("  (net {} \"{}\")\n", index + 1, net));
    }
    board.push_str(
        "  (gr_rect (start 0 0) (end 70 45) (stroke (width 0.15)) (fill none) (layer \"Edge.Cuts\"))\n)\n",
    );
    board
}

fn scaffold_zip(contents: &str) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        writer
            .start_file("src/icd_bindings.rs", SimpleFileOptions::default())
            .expect("start zip entry");
        writer
            .write_all(contents.as_bytes())
            .expect("write zip entry");
        writer.finish().expect("finish zip");
    }
    cursor.into_inner()
}

fn audit_input(
    icd: CrossDomainIcdV2,
    board: &str,
    decisions: Vec<Decision>,
    scaffold: Option<Vec<u8>>,
) -> Stage5AuditInput {
    Stage5AuditInput {
        iteration_id: IterationId::new(),
        thread_id: ThreadId::new(),
        icd,
        kicad_pcb_source: board.to_owned(),
        repo_scaffold_zip_bytes: scaffold,
        decisions,
        target_artifact_id: ArtifactId::new(),
        target_artifact_blake3_hash: Blake3Hash::from_bytes([3_u8; 32]),
        ..Stage5AuditInput::default()
    }
}

struct MockLlm {
    response: Value,
    requests: Mutex<Vec<StageLlmRequest>>,
}

impl MockLlm {
    fn new(response: Value) -> Self {
        Self {
            response,
            requests: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl StageLlmPort for MockLlm {
    async fn complete_structured_json(
        &self,
        request: StageLlmRequest,
        _cancel: CancellationToken,
    ) -> Result<StageLlmResponse, OrchestratorError> {
        self.requests
            .lock()
            .expect("mock LLM requests")
            .push(request);
        Ok(StageLlmResponse {
            value: self.response.clone(),
            model_id: "mock-stage5-grader".to_owned(),
            usage: TokenUsage {
                prompt_tokens: 10,
                completion_tokens: 5,
                total_tokens: 15,
                cost_usd: None,
            },
            raw_request_json: "{}".to_owned(),
            attempts: 1,
        })
    }
}

fn semantic_response(
    semantic_findings: Vec<Value>,
    routing_action: &str,
    summary: &str,
) -> Value {
    json!({
        "semantic_findings": semantic_findings,
        "suggested_routing": [{
            "action": routing_action,
            "target_domain": if routing_action == "route_back_to_stage4" { json!("system") } else { Value::Null },
            "blocking_finding_ids": [],
            "repair_brief_md": ""
        }],
        "audit_summary_md": summary
    })
}

async fn run_audit(input: Stage5AuditInput, llm: &dyn StageLlmPort) -> Stage5AuditReport {
    run_stage5_integration_audit(
        input,
        llm,
        None,
        &PromptRegistry::bundled_v1(),
        CancellationToken::new(),
    )
    .await
    .expect("stage5 audit")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pcb_shifted_outside_cavity_fails_deterministically_even_when_llm_says_pass() {
    let mut icd = base_icd();
    // Envelope max X was 5+70=75; shifting origin to 20 makes it 90, 2 mm past cavity max 88.
    icd.coordinate_frame.pcb_origin_in_enclosure_mm[0] = 20.0;
    let llm = MockLlm::new(semantic_response(
        Vec::new(),
        "advance_to_master_packet",
        "No semantic conflicts.",
    ));
    let report = run_audit(
        audit_input(icd, &base_board(&["SPI1_MOSI", "SPI1_SCK"]), Vec::new(), None),
        &llm,
    )
    .await;

    assert_eq!(report.overall_status, VerificationStatus::Failed);
    let cavity = report
        .deterministic_findings
        .iter()
        .find(|finding| finding.check_id == "pcb_cavity_clearance")
        .expect("cavity finding");
    assert_eq!(cavity.status, VerificationStatus::Failed);
    assert!(
        (cavity.measured_si_or_mm - (-2.0)).abs() <= 1e-4,
        "expected -2.0 mm clearance, got {}",
        cavity.measured_si_or_mm
    );
    assert!(report
        .suggested_actions
        .iter()
        .any(|action| matches!(action, Stage5RoutingAction::RouteBackToStage4 { .. })));
    assert!(!report
        .suggested_actions
        .iter()
        .any(|action| matches!(action, Stage5RoutingAction::AdvanceToMasterPacket)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn misaligned_mounting_hole_fails_with_exact_delta_mm() {
    let mut icd = base_icd();
    icd.pcb.mounting_holes[0].position_mm[0] = 4.6;
    let findings = run_deterministic_stage5_checks(
        Stage5DeterministicInput {
            icd,
            kicad_pcb_source: base_board(&["SPI1_MOSI", "SPI1_SCK"]),
            ..Stage5DeterministicInput::default()
        },
        CancellationToken::new(),
    )
    .await
    .expect("deterministic findings");
    let mounting = findings
        .iter()
        .find(|finding| finding.check_id == "mounting_hole_alignment")
        .expect("mounting finding");
    assert_eq!(mounting.status, VerificationStatus::Failed);
    assert!(
        (mounting.measured_si_or_mm - 0.6).abs() <= 1e-4,
        "expected 0.6 mm delta, got {}",
        mounting.measured_si_or_mm
    );
    assert_eq!(mounting.limit_si_or_mm, 0.25);
}

async fn power_finding(icd: CrossDomainIcdV2) -> harness_verify::DeterministicCheckFinding {
    run_deterministic_stage5_checks(
        Stage5DeterministicInput {
            icd,
            kicad_pcb_source: base_board(&["SPI1_MOSI", "SPI1_SCK"]),
            ..Stage5DeterministicInput::default()
        },
        CancellationToken::new(),
    )
    .await
    .expect("deterministic findings")
    .into_iter()
    .find(|finding| finding.check_id == "power_rail_budget")
    .expect("power finding")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn power_rail_budget_warns_at_90pct_and_fails_at_105pct() {
    let mut pass = base_icd();
    pass.electrical.power_rails[0].max_current_a = 10.0;
    pass.electrical.power_rails[0].consumers[0].peak_current_a = 8.5;
    assert_eq!(power_finding(pass).await.status, VerificationStatus::Passed);

    let mut warn = base_icd();
    warn.electrical.power_rails[0].max_current_a = 10.0;
    warn.electrical.power_rails[0].consumers[0].peak_current_a = 9.0;
    assert_eq!(power_finding(warn).await.status, VerificationStatus::Warning);

    let mut fail = base_icd();
    fail.electrical.power_rails[0].max_current_a = 10.0;
    fail.electrical.power_rails[0].consumers[0].peak_current_a = 10.5;
    assert_eq!(power_finding(fail).await.status, VerificationStatus::Failed);

    let mut undefined = base_icd();
    undefined.electrical.power_rails[0].consumers[0].rail_id = Some("RAIL_MISSING".to_owned());
    assert_eq!(
        power_finding(undefined).await.status,
        VerificationStatus::Failed
    );
}

async fn hal_finding(
    icd: CrossDomainIcdV2,
    board: &str,
    scaffold: Option<Vec<u8>>,
) -> harness_verify::DeterministicCheckFinding {
    run_deterministic_stage5_checks(
        Stage5DeterministicInput {
            icd,
            kicad_pcb_source: board.to_owned(),
            repo_scaffold_zip_bytes: scaffold,
            ..Stage5DeterministicInput::default()
        },
        CancellationToken::new(),
    )
    .await
    .expect("deterministic findings")
    .into_iter()
    .find(|finding| finding.check_id == "hal_pinout_netlist_match")
    .expect("HAL finding")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_spi_net_in_kicad_pcb_or_scaffold_zip_fails_hal_netlist_check() {
    let missing_pcb = hal_finding(
        base_icd(),
        &base_board(&["SPI1_SCK"]),
        None,
    )
    .await;
    assert_eq!(missing_pcb.status, VerificationStatus::Failed);
    assert!(missing_pcb.message.contains("SPI1_MOSI"));
    assert_eq!(
        missing_pcb.evidence_json["scaffold_zip_checked"],
        json!(false)
    );

    let board = base_board(&["SPI1_MOSI", "SPI1_SCK"]);
    let missing_scaffold = hal_finding(
        base_icd(),
        &board,
        Some(scaffold_zip("pub const SPI1_SCK: &str = \"SPI1_SCK\";\n")),
    )
    .await;
    assert_eq!(missing_scaffold.status, VerificationStatus::Failed);
    assert!(missing_scaffold
        .evidence_json["missing_scaffold_symbols"]
        .as_array()
        .expect("missing symbols")
        .iter()
        .any(|value| value.as_str() == Some("SPI1_MOSI")));

    let complete_scaffold = hal_finding(
        base_icd(),
        &board,
        Some(scaffold_zip(
            "pub const SPI1_MOSI: &str = \"SPI1_MOSI\";\npub const SPI1_SCK: &str = \"SPI1_SCK\";\n// protocol spi1\n",
        )),
    )
    .await;
    assert_eq!(complete_scaffold.status, VerificationStatus::Passed);
    assert_eq!(
        complete_scaffold.evidence_json["scaffold_zip_checked"],
        json!(true)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn semantic_grader_filters_superseded_decisions_and_flags_ledger_conflict() {
    let iteration_id = IterationId::new();
    let superseded_id = DecisionId::new();
    let active_id = DecisionId::new();
    let superseded = Decision {
        id: superseded_id,
        iteration_id,
        stage: Stage::IntegrationAudit,
        domain: Domain::System,
        title: "superseded intent".to_owned(),
        rationale: "old intent".to_owned(),
        constraint_json: json!({}),
        supersedes_decision_id: None,
        origin_decision_id: None,
        committed_at: Utc::now(),
    };
    let active = Decision {
        id: active_id,
        iteration_id,
        stage: Stage::IntegrationAudit,
        domain: Domain::System,
        title: "active intent".to_owned(),
        rationale: "active constraint".to_owned(),
        constraint_json: json!({"min_clearance_mm": 1.0}),
        supersedes_decision_id: Some(superseded_id),
        origin_decision_id: None,
        committed_at: Utc::now(),
    };
    let llm = MockLlm::new(semantic_response(
        vec![json!({
            "finding_id": "sem-1",
            "owning_domain": "system",
            "severity": "failed",
            "summary": "Stage 4 deliverable conflicts with the active integration decision",
            "recommended_action": "rework the affected cross-domain interface",
            "decision_id": active_id.to_string()
        })],
        "route_back_to_stage4",
        "Semantic conflict against the active decision.",
    ));
    let report = run_audit(
        audit_input(
            base_icd(),
            &base_board(&["SPI1_MOSI", "SPI1_SCK"]),
            vec![superseded, active],
            None,
        ),
        &llm,
    )
    .await;

    assert_eq!(report.overall_status, VerificationStatus::Failed);
    assert_eq!(report.semantic_findings.len(), 1);
    assert!(report
        .suggested_actions
        .iter()
        .any(|action| matches!(action, Stage5RoutingAction::RouteBackToStage4 { .. })));
    let requests = llm.requests.lock().expect("requests");
    assert_eq!(requests.len(), 1);
    assert!(requests[0].user_prompt.contains(&active_id.to_string()));
    assert!(!requests[0].user_prompt.contains(&superseded_id.to_string()));
    assert_eq!(requests[0].task_hint, harness_core::StageLlmTaskHint::IntegrationGrading);
}

struct WaiverStore {
    decisions: Mutex<Vec<Decision>>,
}

impl WaiverStore {
    fn new() -> Self {
        Self {
            decisions: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl StageStorePort for WaiverStore {
    async fn get_project(&self, _id: ProjectId) -> Result<Project, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn get_iteration(&self, _id: IterationId) -> Result<Iteration, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn list_iterations_for_project(
        &self,
        _project_id: ProjectId,
    ) -> Result<Vec<Iteration>, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn active_decisions_at_stage(
        &self,
        _iteration_id: IterationId,
        _up_to_stage: Stage,
    ) -> Result<Vec<Decision>, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn list_artifacts_for_iteration(
        &self,
        _iteration_id: IterationId,
        _stage: Option<Stage>,
    ) -> Result<Vec<Artifact>, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn read_cas_bytes(&self, _hash: &Blake3Hash) -> Result<Vec<u8>, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn store_artifact_bytes(
        &self,
        _input: StageArtifactWrite,
    ) -> Result<Artifact, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn list_threads_for_iteration(
        &self,
        _iteration_id: IterationId,
        _stage: Option<Stage>,
    ) -> Result<Vec<Thread>, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn create_thread(
        &self,
        _iteration_id: IterationId,
        _stage: Stage,
        _domain: Domain,
        _title: String,
    ) -> Result<Thread, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn update_thread_status(
        &self,
        _thread_id: ThreadId,
        _status: ThreadStatus,
    ) -> Result<Thread, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn append_message(
        &self,
        _input: StageMessageWrite,
    ) -> Result<Message, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn commit_decision(
        &self,
        input: StageDecisionWrite,
    ) -> Result<Decision, OrchestratorError> {
        let decision = Decision {
            id: DecisionId::new(),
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
        self.decisions
            .lock()
            .expect("mock decisions")
            .push(decision.clone());
        Ok(decision)
    }
    async fn advance_iteration_stage(
        &self,
        _iteration_id: IterationId,
        _required_domains: &[Domain],
    ) -> Result<(Iteration, TransitionOutcome), OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn branch_iteration(
        &self,
        _parent_id: IterationId,
        _branch_stage: Stage,
        _new_version_tag: String,
    ) -> Result<Iteration, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn record_verification(
        &self,
        _input: StageVerificationWrite,
    ) -> Result<Verification, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
    async fn list_verifications_for_iteration(
        &self,
        _iteration_id: IterationId,
    ) -> Result<Vec<Verification>, OrchestratorError> {
        unimplemented!("stage5 mock store")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committing_engineering_waiver_unlocks_stage_fsm_and_rejects_empty_rationale() {
    let iteration = Iteration {
        id: IterationId::new(),
        project_id: ProjectId::new(),
        parent_iteration_id: None,
        branch_stage: None,
        version_tag: "v1".to_owned(),
        current_stage: Stage::IntegrationAudit,
        status: IterationStatus::InProgress,
        created_at: Utc::now(),
        frozen_at: None,
    };
    let artifact_id = ArtifactId::new();
    let failed_verification = Verification {
        id: VerificationId::new(),
        artifact_id,
        artifact_blake3_hash: Blake3Hash::from_bytes([9_u8; 32]),
        tier: CriticalityTier::Tier3Integration,
        status: VerificationStatus::Failed,
        passed: false,
        metrics_json: json!({"check_id": "pcb_cavity_clearance"}),
        report_md: "deterministic cavity failure".to_owned(),
        executed_at: Utc::now(),
    };
    let baseline = Decision {
        id: DecisionId::new(),
        iteration_id: iteration.id,
        stage: Stage::IntegrationAudit,
        domain: Domain::System,
        title: "Stage 5 baseline".to_owned(),
        rationale: "audit completed".to_owned(),
        constraint_json: json!({}),
        supersedes_decision_id: None,
        origin_decision_id: None,
        committed_at: Utc::now(),
    };
    let mut context = StageGateContext {
        stage_decisions: vec![baseline],
        required_domains: Vec::new(),
        stage_artifacts: Vec::new(),
        stage_verifications: vec![failed_verification.clone()],
    };
    let blocked = StageFsm::validate_advance(&iteration, Some(Stage::MasterPacket), &context)
        .expect_err("failed verification without waiver must block advance");
    assert!(matches!(
        blocked,
        FsmError::UnresolvedIntegrationFailures { failed_count: 1 }
    ));

    let store = WaiverStore::new();
    let empty = WaiverRecord {
        engineer_rationale: "   ".to_owned(),
        approved_by: "Alice".to_owned(),
        finding_ids: vec!["pcb_cavity_clearance".to_owned()],
        target_verification_id: Some(failed_verification.id),
        target_artifact_id: None,
    };
    let error = apply_stage5_action(
        iteration.id,
        Stage5RoutingAction::CommitEngineeringWaiver { waiver: empty },
        &store,
    )
    .await
    .expect_err("empty rationale must fail");
    assert!(matches!(error, VerifyError::InvalidWaiver(_)));

    let waiver = WaiverRecord {
        engineer_rationale: "Accepted 0.8 mm intrusion after mechanical review.".to_owned(),
        approved_by: "Alice Engineer".to_owned(),
        finding_ids: vec!["pcb_cavity_clearance".to_owned()],
        target_verification_id: Some(failed_verification.id),
        target_artifact_id: None,
    };
    let outcome = apply_stage5_action(
        iteration.id,
        Stage5RoutingAction::CommitEngineeringWaiver {
            waiver: waiver.clone(),
        },
        &store,
    )
    .await
    .expect("valid waiver commit");
    let decision_id = match outcome {
        harness_verify::Stage5ActionOutcome::WaiverCommitted { decision_id } => decision_id,
        other => panic!("unexpected action outcome: {other:?}"),
    };
    let committed = store
        .decisions
        .lock()
        .expect("decisions")
        .iter()
        .find(|decision| decision.id == decision_id)
        .cloned()
        .expect("committed decision");
    assert_eq!(committed.stage, Stage::IntegrationAudit);
    let waivers = committed.valid_waivers();
    assert_eq!(waivers.len(), 1);
    assert!(waivers[0].covers_verification(&failed_verification));

    context.stage_decisions.push(committed);
    let advanced = StageFsm::validate_advance(&iteration, Some(Stage::MasterPacket), &context)
        .expect("waiver must unlock Stage 5");
    assert_eq!(advanced, TransitionOutcome::AdvanceTo(Stage::MasterPacket));
}
