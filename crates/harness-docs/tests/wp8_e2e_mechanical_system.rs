//! WP8 end-to-end fixture 2: physics-critical mechanical system (Tier 2).
//!
//! Exercises a failed Stage 5 integration check with an explicit human waiver,
//! Stage 6 FSM completion, `v1.0 → v1.1` branching with regressed Tier 2 metrics,
//! exact CadScript diff hunks, reproducible ZIP verification, tamper detection,
//! and adversarial CAS corruption cleanup.

use std::io::{Read, Write};
use std::path::Path;

use chrono::{DateTime, TimeZone, Utc};
use harness_core::{
    Artifact, ArtifactKind, Blake3Hash, CriticalityTier, Domain, FsmError, IterationId,
    IterationStatus, MessageRole, Stage, TransitionOutcome, VerificationStatus,
};
use harness_docs::{
    aggregate_packet_data, compare_iterations, compile_master_packet, export_iteration_bundle,
    render_markdown_bundle, verify_reproducible_bundle, BundleExportOptions, DeltaTrend,
    DiffLineTag, ExportError, MasterPacketCompileOptions, PacketAggregationOptions,
    PacketDataModel, SnapshotPolicy, PACKET_TYP_PATH,
};
use harness_render::HeadlessRenderer;
use harness_store::{
    HarnessStore, NewArtifactBytes, NewDecision, NewMessage, NewVerification, StoreError,
};
use serde_json::{json, Value};
use tempfile::TempDir;

const BASE_CAD: &str = "WALL_MM = 2.4\nRIB_COUNT = 4\nFILLET_MM = 1.5\ndef build_bracket():\n    return make_bracket(WALL_MM, RIB_COUNT, FILLET_MM)\n";
const TARGET_CAD: &str = "WALL_MM = 3.2\nRIB_COUNT = 6\nFILLET_MM = 1.5\ndef build_bracket():\n    return make_bracket(WALL_MM, RIB_COUNT, FILLET_MM, safety_factor=1.5)\n";

fn fixed_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2025, 6, 2, 9, 30, 0)
        .single()
        .expect("fixed timestamp")
}

fn build_box_glb(sx: f32, sy: f32, sz: f32) -> Vec<u8> {
    let positions: [[f32; 3]; 8] = [
        [0.0, 0.0, 0.0],
        [sx, 0.0, 0.0],
        [sx, sy, 0.0],
        [0.0, sy, 0.0],
        [0.0, 0.0, sz],
        [sx, 0.0, sz],
        [sx, sy, sz],
        [0.0, sy, sz],
    ];
    let indices: [u32; 36] = [
        0, 2, 1, 0, 3, 2, 4, 5, 6, 4, 6, 7, 0, 1, 5, 0, 5, 4, 2, 3, 7, 2, 7, 6, 0, 4, 7, 0, 7, 3,
        1, 2, 6, 1, 6, 5,
    ];

    let mut bin = Vec::new();
    for p in &positions {
        for f in p {
            bin.extend_from_slice(&f.to_le_bytes());
        }
    }
    let idx_offset = bin.len();
    for idx in &indices {
        bin.extend_from_slice(&idx.to_le_bytes());
    }
    while bin.len() % 4 != 0 {
        bin.push(0);
    }

    let json = format!(
        r#"{{
            "asset": {{ "version": "2.0" }},
            "scene": 0,
            "scenes": [{{ "nodes": [0] }}],
            "nodes": [{{ "name": "BracketAssembly", "mesh": 0 }}],
            "meshes": [{{
                "name": "BracketMesh",
                "primitives": [{{ "attributes": {{ "POSITION": 0 }}, "indices": 1 }}]
            }}],
            "buffers": [{{ "byteLength": {} }}],
            "bufferViews": [
                {{ "buffer": 0, "byteOffset": 0, "byteLength": 96, "target": 34962 }},
                {{ "buffer": 0, "byteOffset": {}, "byteLength": 144, "target": 34963 }}
            ],
            "accessors": [
                {{ "bufferView": 0, "componentType": 5126, "count": 8, "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [{}, {}, {}] }},
                {{ "bufferView": 1, "componentType": 5125, "count": 36, "type": "SCALAR" }}
            ]
        }}"#,
        bin.len(),
        idx_offset,
        sx,
        sy,
        sz
    );
    let mut json_bytes = json.into_bytes();
    while json_bytes.len() % 4 != 0 {
        json_bytes.push(b' ');
    }

    let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::with_capacity(total_len);
    glb.extend_from_slice(b"glTF");
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&(total_len as u32).to_le_bytes());
    glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
    glb.extend_from_slice(&json_bytes);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x004E_4942u32.to_le_bytes());
    glb.extend_from_slice(&bin);
    glb
}

fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        for (name, bytes) in entries {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file(*name, options).expect("zip entry");
            writer.write_all(bytes).expect("zip write");
        }
        writer.finish().expect("finish zip");
    }
    cursor.into_inner()
}

fn read_zip_entry(path: &Path, name: &str) -> Vec<u8> {
    let file = std::fs::File::open(path).expect("open zip");
    let mut archive = zip::ZipArchive::new(file).expect("zip archive");
    let mut entry = archive.by_name(name).expect("zip entry exists");
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes).expect("read zip entry");
    bytes
}

fn tamper_zip_entry(path: &Path, target: &str) -> Vec<u8> {
    let file = std::fs::File::open(path).expect("open zip");
    let mut archive = zip::ZipArchive::new(file).expect("zip archive");
    let mut output = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut output);
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).expect("zip entry");
            let name = entry.name().to_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).expect("read entry");
            if name == target {
                bytes[0] ^= 0xff;
            }
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file(name, options).expect("start entry");
            writer.write_all(&bytes).expect("write entry");
        }
        writer.finish().expect("finish tampered zip");
    }
    output.into_inner()
}

#[allow(clippy::too_many_arguments)]
async fn seed(
    store: &HarnessStore,
    iteration_id: IterationId,
    stage: Stage,
    domain: Domain,
    kind: ArtifactKind,
    logical_name: &str,
    file_path: &str,
    bytes: Vec<u8>,
    metadata_json: Value,
) -> Artifact {
    store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id,
            stage,
            domain,
            kind,
            logical_name: logical_name.to_owned(),
            file_path: file_path.to_owned(),
            bytes,
            mime_type: None,
            metadata_json,
        })
        .await
        .expect("seed artifact")
}

async fn commit_gate(
    store: &HarnessStore,
    iteration_id: IterationId,
    stage: Stage,
    domain: Domain,
) -> harness_core::Decision {
    store
        .commit_decision(NewDecision {
            iteration_id,
            stage,
            domain,
            title: format!("Gate {stage:?} — {domain:?}"),
            rationale: "Mechanical fixture gate approval".to_owned(),
            constraint_json: json!({}),
            supersedes_decision_id: None,
        })
        .await
        .expect("gate decision")
}

async fn advance(store: &HarnessStore, iteration_id: IterationId, domains: &[Domain]) -> Stage {
    let (iteration, _) = store
        .advance_iteration_stage(iteration_id, domains)
        .await
        .expect("advance stage");
    iteration.current_stage
}

fn stage0_json() -> Value {
    json!({
        "schema_version": "1.0",
        "project_title": "High-Stiffness Satellite Bracket",
        "problem_statement": "Design a lightweight bracket that survives launch vibration and thermal cycling.",
        "target_users_and_context": "Small-satellite structural engineers.",
        "functional_requirements": [{
            "id": "FR-1",
            "title": "Carry the reaction-wheel assembly",
            "description": "Support 120 N limit load with a positive structural margin.",
            "priority": "must",
            "verification_method": "FEA",
            "target_metric": "safety_factor >= 1.5"
        }],
        "non_functional_constraints": [{
            "id": "NFR-1",
            "category": "mass",
            "description": "Bracket mass must stay under 1.5 kg.",
            "hard_limit": true,
            "numeric_limit": 1.5,
            "unit": "kg"
        }],
        "target_envelope": {
            "max_length_mm": 180.0,
            "max_width_mm": 90.0,
            "max_height_mm": 60.0,
            "max_mass_g": 1500.0,
            "max_power_w": 0.0,
            "notes": "Launch-loaded bracket"
        },
        "target_budget": {
            "bom_unit_cost_usd": 220.0,
            "prototype_budget_usd": 8000.0,
            "target_volume_units": 50,
            "currency": "USD",
            "notes": "Flight-like prototype run"
        },
        "assumptions": ["Launch quasi-static load is 30 g in each axis."],
        "open_questions": [],
        "recommended_search_seeds": ["satellite reaction wheel bracket", "additive titanium bracket"]
    })
}

fn stage1_json() -> Value {
    json!({
        "schema_version": "1.0",
        "executive_summary": "Prior art favours topology-optimised titanium brackets.",
        "state_of_the_art_brief_md": "Launch brackets use #topology optimisation and $validated$ FEA with @handbook_allowables.",
        "citations": [{
            "cite_key": "bracket2023",
            "source_kind": "academic_paper",
            "title": "Additive titanium satellite brackets",
            "authors": ["A. Engineer"],
            "year": 2023,
            "venue_or_publisher": "Journal of Spacecraft Structures",
            "url": "https://example.invalid/bracket2023",
            "identifier": null,
            "abstract_snippet": "Topology optimisation of launch brackets.",
            "bibtex": "@article{bracket2023, title={Additive titanium satellite brackets}, author={Engineer, A.}, year={2023}}",
            "relevance_score": 0.88
        }],
        "comparison_table": [{
            "name": "Topology-optimised titanium bracket",
            "source_kind": "academic_paper",
            "cite_key": "bracket2023",
            "key_architecture": "Additive Ti-6Al-4V with three launch lugs",
            "strengths": ["High stiffness-to-mass ratio"],
            "limitations": ["Long lead time"],
            "estimated_cost_usd": 200.0,
            "estimated_mass_g": 1200.0,
            "estimated_power_w": 0.0,
            "recommendation": "build_upon",
            "recommendation_rationale": "Closest to the mass and stiffness targets."
        }],
        "key_gaps_and_opportunities": ["Demonstrate thermal margin with a waived first-article check."],
        "ip_and_freedom_to_operate_notes": "No blocking patents identified in the fixture."
    })
}

fn stage2_json() -> Value {
    json!({
        "schema_version": "1.0",
        "design_goals_summary": "Maximise stiffness and launch safety factor at minimum mass.",
        "concepts": [{
            "concept_id": "C1",
            "name": "Ribbed titanium bracket",
            "tagline": "Three-lug topology-optimised bracket",
            "architecture_summary": "Machined Ti-6Al-4V bracket with six stiffening ribs.",
            "inspired_by_cite_keys": ["bracket2023"],
            "key_modifications": ["Add sixth rib", "Increase wall thickness"],
            "pros": ["High stiffness"],
            "cons": ["Higher mass"],
            "key_risks": ["Thermal margin during first article"],
            "estimated_envelope": {
                "mass_g": 1200.0,
                "power_w": 0.0,
                "unit_bom_usd": 210.0,
                "complexity": "high"
            }
        }],
        "tradeoff_criteria": [{
            "criterion_id": "stiffness",
            "name": "Stiffness",
            "weight": 0.6,
            "description": "Higher first mode is better."
        }],
        "tradeoff_matrix": [{
            "concept_id": "C1",
            "scores": [{
                "criterion_id": "stiffness",
                "score_1_to_10": 9.0,
                "justification": "Six ribs raise the first mode."
            }],
            "weighted_total": 9.0
        }],
        "recommended_concept_id": "C1",
        "recommendation_rationale": "Best structural margin within the mass budget."
    })
}

fn stage3_json() -> Value {
    json!({
        "schema_version": "1.0",
        "feasibility_verdict": "feasible_with_risks",
        "verdict_rationale": "Structural margin is positive; thermal margin needs a Tier 2 solver check.",
        "selected_concept_id": "C1",
        "system_budgets": {
            "mass_budget_g": {"allocated": 1200.0, "limit": 1500.0, "margin_pct": 20.0},
            "power_budget_w": {"allocated": 0.0, "limit": 0.0, "margin_pct": null},
            "cost_budget_usd": {"allocated": 210.0, "limit": 220.0, "margin_pct": 4.5}
        },
        "subsystems": [{
            "subsystem_id": "bracket",
            "name": "Titanium bracket",
            "domain": "mechanical",
            "description": "Launch-loaded reaction-wheel bracket.",
            "key_components_or_modules": ["Three launch lugs", "Six ribs"],
            "mass_g": 1200.0,
            "power_w": 0.0,
            "cost_usd": 210.0,
            "design_constraints": ["Safety factor >= 1.5", "First mode >= 120 Hz"],
            "risks": ["Thermal margin at the bracket foot"]
        }],
        "initial_icd": {
            "icd_version": "1.0",
            "mechanical_interfaces": [{
                "id": "MI-1",
                "name": "Bracket-to-spacecraft deck",
                "from_subsystem": "bracket",
                "to_subsystem": "spacecraft_deck",
                "envelope_mm": [160.0, 80.0, 40.0],
                "mounting_spec": "Four M6 bolts",
                "tolerance_mm": 0.1,
                "notes": "Launch-loaded interface"
            }],
            "electrical_interfaces": [],
            "software_interfaces": []
        },
        "criticality_matrix": [{
            "task_id": "bracket_structural",
            "subsystem_id": "bracket",
            "domain": "mechanical",
            "task_name": "Structural FEA",
            "failure_mode": "Launch load exceedance",
            "failure_consequence": "catastrophic",
            "assigned_tier": "Tier2Solver",
            "recommended_checks": ["safety_factor", "max_stress_pa"],
            "rationale": "Physics-critical launch structure"
        }, {
            "task_id": "bracket_thermal",
            "subsystem_id": "bracket",
            "domain": "mechanical",
            "task_name": "Thermal FEA",
            "failure_mode": "Thermal margin exhaustion",
            "failure_consequence": "major",
            "assigned_tier": "Tier2Solver",
            "recommended_checks": ["max_temp_k", "temp_margin_k"],
            "rationale": "Thermal cycling is a mission-critical load case"
        }]
    })
}

fn icd_json() -> Value {
    json!({
        "icd_version": "2.0",
        "mechanical_interfaces": [{
            "id": "MI-1",
            "name": "Bracket-to-spacecraft deck",
            "from_subsystem": "bracket",
            "to_subsystem": "spacecraft_deck",
            "envelope_mm": [160.0, 80.0, 40.0],
            "mounting_spec": "Four M6 bolts",
            "tolerance_mm": 0.1,
            "notes": "Launch-loaded interface"
        }],
        "electrical_interfaces": [],
        "software_interfaces": []
    })
}

fn base_metrics() -> Value {
    json!({
        "mass_kg": 1.2,
        "safety_factor": 2.2,
        "max_stress_pa": 120_000_000.0,
        "max_temp_k": 340.0,
        "temp_margin_k": 60.0,
        "converged": true
    })
}

fn target_metrics() -> Value {
    json!({
        "mass_kg": 1.5,
        "safety_factor": 1.4,
        "max_stress_pa": 180_000_000.0,
        "max_temp_k": 360.0,
        "temp_margin_k": 40.0,
        "converged": true
    })
}

#[tokio::test]
async fn mechanical_packet_preserves_failure_waiver_and_branch_regressions() {
    let temp = TempDir::new().expect("tempdir");
    let db_path = temp.path().join("harness.sqlite");
    let cas_root = temp.path().join("cas");
    let store = HarnessStore::open(&db_path, &cas_root)
        .await
        .expect("open store");
    let (_project, v1_0) = store
        .create_project_with_root_iteration(
            "High-Stiffness Satellite Bracket",
            "Physics-critical mechanical fixture",
            "v1.0",
        )
        .await
        .expect("project");

    // Stage 0 — intake, thread provenance, decision.
    seed(
        &store,
        v1_0.id,
        Stage::Intake,
        Domain::System,
        ArtifactKind::IntakeSpec,
        "intake.json",
        "system/intake.json",
        serde_json::to_vec(&stage0_json()).expect("intake json"),
        json!({
            "model_id": "fixture-model-v2",
            "prompt_version": "wp8-mechanical",
            "prompt_digest": "b".repeat(64)
        }),
    )
    .await;
    let thread = store
        .create_thread(v1_0.id, Stage::Intake, Domain::System, "Stage 0 Intake")
        .await
        .expect("thread");
    store
        .append_message(NewMessage {
            thread_id: thread.id,
            role: MessageRole::User,
            content: "Define the launch bracket requirements.".to_owned(),
            model_id: Some("fixture-model-v2".to_owned()),
            token_usage: None,
            tool_calls_json: Some(json!([{
                "kind": "raw_prompt",
                "title": "Stage 0 mechanical intake prompt",
                "body": "Produce structured mechanical intake JSON."
            }])),
        })
        .await
        .expect("message");
    commit_gate(&store, v1_0.id, Stage::Intake, Domain::System).await;
    assert_eq!(advance(&store, v1_0.id, &[]).await, Stage::PriorArt);

    // Stage 1 — prior art.
    seed(
        &store,
        v1_0.id,
        Stage::PriorArt,
        Domain::System,
        ArtifactKind::PriorArtBrief,
        "prior_art.json",
        "system/prior_art.json",
        serde_json::to_vec(&stage1_json()).expect("prior art json"),
        json!({}),
    )
    .await;
    commit_gate(&store, v1_0.id, Stage::PriorArt, Domain::System).await;
    assert_eq!(advance(&store, v1_0.id, &[]).await, Stage::Modifications);

    // Stage 2 — trade-off matrix, base CadScript and base Tier 2 FEA verification.
    seed(
        &store,
        v1_0.id,
        Stage::Modifications,
        Domain::System,
        ArtifactKind::TradeoffMatrix,
        "tradeoffs.json",
        "system/tradeoffs.json",
        serde_json::to_vec(&stage2_json()).expect("tradeoff json"),
        json!({}),
    )
    .await;
    let base_cad = seed(
        &store,
        v1_0.id,
        Stage::Modifications,
        Domain::Mechanical,
        ArtifactKind::CadScript,
        "bracket_param.py",
        "mechanical/bracket_param.py",
        BASE_CAD.as_bytes().to_vec(),
        json!({"language": "python"}),
    )
    .await;
    let d2_mech = commit_gate(&store, v1_0.id, Stage::Modifications, Domain::Mechanical).await;
    let base_tier2 = store
        .record_verification(NewVerification {
            artifact_id: base_cad.id,
            tier: CriticalityTier::Tier2Solver,
            status: VerificationStatus::Passed,
            metrics_json: base_metrics(),
            report_md: "Base FEA solve converged with positive margins".to_owned(),
        })
        .await
        .expect("base tier2 verification");
    assert!(base_tier2.passed);
    assert_eq!(advance(&store, v1_0.id, &[]).await, Stage::Feasibility);

    // Stage 3 — feasibility with Tier 2 criticality routing.
    seed(
        &store,
        v1_0.id,
        Stage::Feasibility,
        Domain::System,
        ArtifactKind::FeasibilityReport,
        "feasibility.json",
        "system/feasibility.json",
        serde_json::to_vec(&stage3_json()).expect("feasibility json"),
        json!({}),
    )
    .await;
    commit_gate(&store, v1_0.id, Stage::Feasibility, Domain::System).await;
    assert_eq!(
        advance(&store, v1_0.id, &[]).await,
        Stage::DomainEngineering
    );

    // Stage 4 — real bracket geometry plus solver and software artifacts.
    seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Mechanical,
        ArtifactKind::Gltf,
        "bracket_assembly.glb",
        "mechanical/bracket_assembly.glb",
        build_box_glb(80.0, 40.0, 12.0),
        json!({"format": "glb"}),
    )
    .await;
    seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::System,
        ArtifactKind::IcdJson,
        "icd.json",
        "system/icd.json",
        serde_json::to_vec(&icd_json()).expect("icd json"),
        json!({}),
    )
    .await;
    seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Mechanical,
        ArtifactKind::SolverSpec,
        "solver_spec.json",
        "mechanical/solver_spec.json",
        serde_json::to_vec(&json!({
            "solver": "calculix",
            "analysis": ["static_structural", "steady_thermal"],
            "mesh": {"element": "tet4", "size_mm": 2.0},
            "loads_n": [120.0, 120.0, 120.0]
        }))
        .expect("solver spec"),
        json!({}),
    )
    .await;
    seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Mechanical,
        ArtifactKind::SolverLog,
        "solver_log.txt",
        "mechanical/solver_log.txt",
        b"CalculiX solve converged: yes\nmax_stress_pa=1.2e8\nmax_temp_k=340.0\n".to_vec(),
        json!({}),
    )
    .await;
    let repo_artifact = seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Software,
        ArtifactKind::RepoScaffoldZip,
        "solver_repo.zip",
        "software/solver_repo.zip",
        build_zip(&[
            ("README.md", b"# Bracket solver repository\n"),
            ("run.sh", b"#!/bin/sh\nccx bracket\n"),
        ]),
        json!({}),
    )
    .await;
    commit_gate(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Mechanical,
    )
    .await;
    assert_eq!(advance(&store, v1_0.id, &[]).await, Stage::IntegrationAudit);

    // Stage 5 — intentional failed check, explicit waiver, failed report.
    let report_artifact = seed(
        &store,
        v1_0.id,
        Stage::IntegrationAudit,
        Domain::System,
        ArtifactKind::IntegrationReport,
        "stage5_integration_report.md",
        "system/stage5_integration_report.md",
        b"# Stage 5 Integration Audit\nOverall Stage 5 status: failed\n\n- thermal_margin: FAILED (-5.0 K measured vs 20.0 K limit)\n".to_vec(),
        json!({}),
    )
    .await;
    let failed_check = store
        .record_verification(NewVerification {
            artifact_id: report_artifact.id,
            tier: CriticalityTier::Tier3Integration,
            status: VerificationStatus::Failed,
            metrics_json: json!({
                "check_id": "thermal_margin",
                "measured_si_or_mm": -5.0,
                "limit_si_or_mm": 20.0,
                "unit": "K",
                "evidence": {"owning_domain": "mechanical"}
            }),
            report_md: "Thermal margin check failed by 25 K".to_owned(),
        })
        .await
        .expect("failed tier3 verification");
    assert_eq!(failed_check.status, VerificationStatus::Failed);
    assert!(!failed_check.passed);

    let waiver = store
        .commit_decision(NewDecision {
            iteration_id: v1_0.id,
            stage: Stage::IntegrationAudit,
            domain: Domain::Mechanical,
            title: "Waive thermal margin for first-article prototype".to_owned(),
            rationale: "Prototype-only thermal risk accepted by the responsible engineer; re-verified in v1.1. Waived finding ids: thermal_margin".to_owned(),
            constraint_json: json!({
                "waiver": {
                    "target_verification_id": failed_check.id,
                    "reason": "Prototype-only thermal risk accepted by responsible engineer"
                }
            }),
            supersedes_decision_id: None,
        })
        .await
        .expect("waiver decision");
    assert_eq!(waiver.valid_waivers().len(), 1);
    commit_gate(&store, v1_0.id, Stage::IntegrationAudit, Domain::System).await;
    assert_eq!(advance(&store, v1_0.id, &[]).await, Stage::MasterPacket);

    // Stage 6 FSM: missing approval, then missing packet, then completion.
    let missing_decision = store
        .advance_iteration_stage(v1_0.id, &[])
        .await
        .expect_err("stage 6 without any approval must fail");
    assert!(matches!(
        missing_decision,
        StoreError::Fsm(FsmError::MissingGateDecision {
            stage: Stage::MasterPacket
        })
    ));

    commit_gate(&store, v1_0.id, Stage::MasterPacket, Domain::System).await;
    let missing_packet = store
        .advance_iteration_stage(v1_0.id, &[])
        .await
        .expect_err("stage 6 without PacketPdf must fail");
    assert!(matches!(
        missing_packet,
        StoreError::Fsm(FsmError::MissingMasterPacketArtifact)
    ));

    let renderer_available = HeadlessRenderer::new().is_ok();
    let snapshot_policy = if renderer_available {
        SnapshotPolicy::RequireSnapshots
    } else {
        SnapshotPolicy::BestEffort
    };
    let fixed = fixed_time();
    let compile_options = MasterPacketCompileOptions {
        persist_to_store: true,
        fixed_date: Some(fixed),
        snapshot_policy,
        include_cad_section_view: true,
        cad_snapshot_size: (256, 192),
        pcb_snapshot_size: (256, 192),
    };
    let compiled = compile_master_packet(&store, v1_0.id, &compile_options)
        .await
        .expect("compile mechanical packet");
    assert!(compiled.pdf_bytes.starts_with(b"%PDF-"));
    assert!(compiled.pdf_bytes.len() > 1_000);
    assert!(compiled.page_count > 0);
    let raster = compiled
        .renderable
        .render_page_rgba(0, 1.5)
        .expect("render mechanical page 0");
    assert!(raster.width > 0 && raster.height > 0);
    let distinct: std::collections::BTreeSet<u8> =
        raster.rgba_premultiplied.iter().copied().collect();
    assert!(distinct.len() > 1, "rendered page must not be uniform");

    if renderer_available {
        assert!(
            compiled
                .virtual_asset_hashes
                .keys()
                .any(|path| path.ends_with(".png")),
            "headless renderer is available but no PNG virtual assets were embedded"
        );
    }

    // The compiled packet's embedded data model preserves both the failed check
    // and the human waiver.
    let data_hash = compiled
        .virtual_asset_hashes
        .get("data/packet.json")
        .expect("embedded packet data JSON");
    let data_bytes = store
        .read_cas_bytes(&Blake3Hash::parse(data_hash).expect("valid packet data hash"))
        .await
        .expect("read embedded packet data");
    let embedded_model: PacketDataModel =
        serde_json::from_slice(&data_bytes).expect("deserialize embedded model");
    assert_stage5_failure_and_waiver(&embedded_model, &failed_check);

    let aggregation_options = PacketAggregationOptions {
        snapshot_policy,
        include_cad_section_view: true,
        cad_snapshot_size: (256, 192),
        pcb_snapshot_size: (256, 192),
        generated_at: Some(fixed),
    };
    let model = aggregate_packet_data(&store, v1_0.id, &aggregation_options)
        .await
        .expect("aggregate mechanical model");
    assert_stage5_failure_and_waiver(&model, &failed_check);
    let markdown = render_markdown_bundle(&model);
    assert!(markdown.contains("thermal_margin"));
    assert!(markdown.contains("failed"));
    assert!(markdown.contains("Waive thermal margin for first-article prototype"));
    assert!(markdown.contains("Prototype-only thermal risk accepted"));

    // Successful reproducible ZIP export, then tamper detection.
    let zip_path = temp.path().join("exports/mechanical_bundle.zip");
    export_iteration_bundle(
        &store,
        v1_0.id,
        &model,
        &compiled,
        &zip_path,
        &BundleExportOptions {
            exported_at: Some(fixed),
        },
    )
    .await
    .expect("export mechanical bundle");
    let manifest = verify_reproducible_bundle(&zip_path).expect("verified mechanical bundle");
    assert!(manifest
        .files
        .iter()
        .any(|entry| entry.archive_path == "records/stage5_integration_report.json"));
    let audit_json: Value = serde_json::from_slice(&read_zip_entry(
        &zip_path,
        "records/stage5_integration_report.json",
    ))
    .expect("stage 5 audit JSON");
    assert_eq!(audit_json["overall_status"], "failed");
    assert_eq!(audit_json["unwaived_failure_count"].as_u64(), Some(0));
    assert!(audit_json["deterministic_checks"]
        .as_array()
        .is_some_and(|checks| checks.iter().any(|check| {
            check["check_id"] == "thermal_margin" && check["status"] == "failed"
        })));
    assert!(audit_json["waivers"]
        .as_array()
        .is_some_and(|waivers| waivers.iter().any(|waiver| waiver["reason"]
            == "Prototype-only thermal risk accepted by responsible engineer")));

    let tampered_bytes = tamper_zip_entry(&zip_path, PACKET_TYP_PATH);
    let tampered_path = temp.path().join("exports/mechanical_bundle_tampered.zip");
    std::fs::write(&tampered_path, tampered_bytes).expect("write tampered zip");
    let tamper_error = verify_reproducible_bundle(&tampered_path)
        .expect_err("one-byte tamper must fail verification");
    assert!(matches!(tamper_error, ExportError::HashMismatch { .. }));

    // Adversarial CAS corruption: deleting a referenced blob must fail cleanly
    // and leave no partial destination archive.
    let cas_path = store.cas().blob_abs_path(&repo_artifact.blake3_hash);
    make_writable_and_remove(&cas_path);
    let corrupt_path = temp.path().join("exports/corrupt_bundle.zip");
    let corrupt_result = export_iteration_bundle(
        &store,
        v1_0.id,
        &model,
        &compiled,
        &corrupt_path,
        &BundleExportOptions {
            exported_at: Some(fixed),
        },
    )
    .await;
    assert!(corrupt_result.is_err(), "missing CAS blob must fail export");
    assert!(
        !corrupt_path.exists(),
        "failed export must not leave a partial zip"
    );

    // Stage 6 completion now succeeds.
    let (verified_iteration, outcome) = store
        .advance_iteration_stage(v1_0.id, &[])
        .await
        .expect("stage 6 completion");
    assert_eq!(outcome, TransitionOutcome::CompleteIteration);
    assert_eq!(verified_iteration.status, IterationStatus::Verified);

    // Branch v1.0 -> v1.1 and regress the mechanical design.
    let v1_1 = store
        .branch_iteration(v1_0.id, Stage::DomainEngineering, "v1.1")
        .await
        .expect("branch v1.1");
    assert_eq!(v1_1.parent_iteration_id, Some(v1_0.id));

    let replacement = store
        .commit_decision(NewDecision {
            iteration_id: v1_1.id,
            stage: Stage::Modifications,
            domain: Domain::Mechanical,
            title: "Chamber wall 3.2 mm with six ribs".to_owned(),
            rationale: "Stiffer bracket traded mass for launch margin".to_owned(),
            constraint_json: json!({"wall_mm": 3.2, "ribs": 6}),
            supersedes_decision_id: Some(d2_mech.id),
        })
        .await
        .expect("replacement decision");

    let target_cad = seed(
        &store,
        v1_1.id,
        Stage::Modifications,
        Domain::Mechanical,
        ArtifactKind::CadScript,
        "bracket_param.py",
        "mechanical/bracket_param.py",
        TARGET_CAD.as_bytes().to_vec(),
        json!({"language": "python"}),
    )
    .await;
    store
        .record_verification(NewVerification {
            artifact_id: target_cad.id,
            tier: CriticalityTier::Tier2Solver,
            status: VerificationStatus::Failed,
            metrics_json: target_metrics(),
            report_md: "v1.1 FEA regressed mass, safety factor, stress and thermal margin"
                .to_owned(),
        })
        .await
        .expect("target tier2 verification");

    let comparison = compare_iterations(&store, v1_0.id, v1_1.id)
        .await
        .expect("compare iterations");
    assert_eq!(comparison.diff.branch_stage, Some(Stage::DomainEngineering));
    assert_eq!(comparison.diff.base_version_tag, "v1.0");
    assert_eq!(comparison.diff.target_version_tag, "v1.1");

    assert_eq!(comparison.diff.decisions.superseded.len(), 1);
    let supersession = &comparison.diff.decisions.superseded[0];
    assert_eq!(
        supersession.previous.title,
        "Gate Modifications — Mechanical"
    );
    assert_eq!(
        supersession.replacement.title,
        "Chamber wall 3.2 mm with six ribs"
    );
    assert_eq!(supersession.replacement.id, replacement.id);
    assert!(supersession
        .replacement
        .rationale
        .contains("traded mass for launch margin"));

    assert_eq!(comparison.diff.verifications.regressions.len(), 1);
    let regression = &comparison.diff.verifications.regressions[0];
    assert_eq!(regression.base.tier, CriticalityTier::Tier2Solver);
    assert_eq!(regression.target.tier, CriticalityTier::Tier2Solver);
    assert!(regression.base.passed);
    assert!(!regression.target.passed);

    assert_eq!(comparison.modified_sources.len(), 1);
    let source = &comparison.modified_sources[0];
    assert_eq!(source.logical_name, "bracket_param.py");
    assert_eq!(source.domain, Domain::Mechanical);
    assert_eq!(source.kind, ArtifactKind::CadScript);
    assert_eq!(source.added_lines, 3);
    assert_eq!(source.removed_lines, 3);
    let lines: Vec<_> = source
        .hunks
        .iter()
        .flat_map(|hunk| hunk.lines.iter())
        .collect();
    assert!(lines.iter().any(|line| {
        line.tag == DiffLineTag::Delete
            && line.base_line_no == Some(1)
            && line.content == "WALL_MM = 2.4"
    }));
    assert!(lines.iter().any(|line| {
        line.tag == DiffLineTag::Insert
            && line.target_line_no == Some(1)
            && line.content == "WALL_MM = 3.2"
    }));
    assert!(lines.iter().any(|line| {
        line.tag == DiffLineTag::Delete
            && line.base_line_no == Some(2)
            && line.content == "RIB_COUNT = 4"
    }));
    assert!(lines.iter().any(|line| {
        line.tag == DiffLineTag::Insert
            && line.target_line_no == Some(2)
            && line.content == "RIB_COUNT = 6"
    }));
    assert!(lines.iter().any(|line| {
        line.tag == DiffLineTag::Delete
            && line.base_line_no == Some(5)
            && line.content == "    return make_bracket(WALL_MM, RIB_COUNT, FILLET_MM)"
    }));
    assert!(lines.iter().any(|line| {
        line.tag == DiffLineTag::Insert
            && line.target_line_no == Some(5)
            && line.content
                == "    return make_bracket(WALL_MM, RIB_COUNT, FILLET_MM, safety_factor=1.5)"
    }));

    for key in [
        "mass_kg",
        "safety_factor",
        "max_stress_pa",
        "max_temp_k",
        "temp_margin_k",
    ] {
        let metric = comparison
            .metric_deltas
            .iter()
            .find(|metric| metric.metric_key == key)
            .unwrap_or_else(|| panic!("missing metric {key}"));
        assert_eq!(
            metric.trend,
            DeltaTrend::Regressed,
            "metric {key} should regress"
        );
    }
}

fn assert_stage5_failure_and_waiver(
    model: &PacketDataModel,
    failed_check: &harness_core::Verification,
) {
    let audit = &model.stage5_audit;
    assert_eq!(audit.overall_status, VerificationStatus::Failed);
    assert_eq!(audit.unwaived_failure_count, 0);
    assert!(audit.deterministic_checks.iter().any(|check| {
        check.verification_id == failed_check.id
            && check.check_id == "thermal_margin"
            && check.status == VerificationStatus::Failed
    }));
    assert_eq!(audit.waivers.len(), 1);
    assert_eq!(
        audit.waivers[0].target_verification_id,
        Some(failed_check.id)
    );
    assert_eq!(
        audit.waivers[0].reason,
        "Prototype-only thermal risk accepted by responsible engineer"
    );
}

fn make_writable_and_remove(path: &Path) {
    let mut permissions = std::fs::metadata(path)
        .expect("CAS blob metadata")
        .permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(0o644);
    }
    std::fs::set_permissions(path, permissions).expect("make CAS blob writable");
    std::fs::remove_file(path).expect("delete CAS blob");
}
