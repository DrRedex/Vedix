//! WP8 end-to-end fixture 1: electronics-heavy consumer device (Tier 1).
//!
//! Builds a complete multi-stage project in a temporary `HarnessStore`, compiles
//! the Master Packet with real embedded `.glb`/`.kicad_pcb` inputs, verifies
//! deterministic PDF/raster output, cold-start recompilation, persisted Stage 6
//! artifacts, and a fully BLAKE3-verified reproducible ZIP bundle.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::Path;

use chrono::{DateTime, TimeZone, Utc};
use harness_core::{
    Artifact, ArtifactKind, CriticalityTier, Domain, IterationId, MessageRole, Stage,
    VerificationStatus,
};
use harness_docs::{
    aggregate_packet_data, compile_master_packet, export_iteration_bundle, export_packet_pdf,
    recompile_packet_from_cas, verify_reproducible_bundle, BundleExportOptions,
    MasterPacketCompileOptions, PacketAggregationOptions, SnapshotPolicy, PACKET_MARKDOWN_PATH,
    PACKET_PDF_PATH, PACKET_TYP_PATH,
};
use harness_render::HeadlessRenderer;
use harness_store::{HarnessStore, NewArtifactBytes, NewDecision, NewMessage, NewVerification};
use serde_json::{json, Value};
use tempfile::TempDir;

const ADVERSARIAL_BIBTEX: &str = r#"@article{smith2024,
  title = {Enclosure #1 with $VAR$ and @home_path under_score <tag> *star* \\ backslash},
  author = {Smith, Jane and Doe, John},
  year = {2024},
  journal = {Journal of Adversarial Typst}
}"#;

const SAMPLE_KICAD_PCB: &str = r#"(kicad_pcb
  (version 20240108)
  (generator "pcbnew")
  (general (thickness 1.6))
  (paper "A4")
  (layers
    (0 "F.Cu" signal)
    (31 "B.Cu" signal)
    (36 "B.SilkS" user "B.Silkscreen")
    (37 "F.SilkS" user "F.Silkscreen")
    (44 "Edge.Cuts" user)
  )
  (setup (pad_to_mask_clearance 0.05))
  (net 0 "")
  (net 1 "VCC")
  (net 2 "GND")
  (gr_rect (start 0 0) (end 80 50) (stroke (width 0.15) (type default)) (fill none) (layer "Edge.Cuts"))
  (gr_line (start 5 5) (end 20 5) (width 0.12) (layer "F.SilkS"))
  (segment (start 10 25) (end 30 25) (width 0.35) (layer "F.Cu") (net 1))
  (via (at 40 25) (size 0.8) (drill 0.4) (layers "F.Cu" "B.Cu") (net 1))
  (footprint "Resistor_SMD:R_0603"
    (layer "F.Cu")
    (at 50 40 90)
    (fp_text reference "R1" (at 0 -2) (layer "F.SilkS"))
    (pad "1" smd roundrect (at 5 0) (size 1.0 0.8) (roundrect_rratio 0.25) (layers "F.Cu") (net 1 "VCC"))
    (pad "2" thru_hole oval (at -5 0) (size 1.6 1.6) (drill 0.8) (layers "*.Cu") (net 2 "GND"))
  )
)"#;

fn fixed_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2025, 6, 1, 12, 0, 0)
        .single()
        .expect("fixed timestamp")
}

/// Builds a valid in-memory binary GLB 2.0 box without external assets.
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
            "nodes": [{{ "name": "EnclosureBox", "mesh": 0 }}],
            "meshes": [{{
                "name": "BoxMesh",
                "primitives": [{{
                    "attributes": {{ "POSITION": 0 }},
                    "indices": 1
                }}]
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
            rationale: "Fixture gate approval".to_owned(),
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
        "project_title": "Pocket Environmental Sensor Hub",
        "problem_statement": "Portable multi-sensor hub with long battery life and a sealed enclosure.",
        "target_users_and_context": "Field researchers monitoring greenhouses and cold-chain logistics.",
        "functional_requirements": [{
            "id": "FR-1",
            "title": "Sense temperature, humidity and air quality",
            "description": "Continuous sampling of all three sensors at 1 Hz.",
            "priority": "must",
            "verification_method": "integration test",
            "target_metric": "1 Hz"
        }],
        "non_functional_constraints": [{
            "id": "NFR-1",
            "category": "mass",
            "description": "Fully assembled unit must stay under 180 g.",
            "hard_limit": true,
            "numeric_limit": 180.0,
            "unit": "g"
        }],
        "target_envelope": {
            "max_length_mm": 90.0,
            "max_width_mm": 55.0,
            "max_height_mm": 22.0,
            "max_mass_g": 180.0,
            "max_power_w": 1.5,
            "notes": "Pocketable IP54 enclosure"
        },
        "target_budget": {
            "bom_unit_cost_usd": 42.0,
            "prototype_budget_usd": 1500.0,
            "target_volume_units": 5000,
            "currency": "USD",
            "notes": "Prototype run priced at Digi-Key single-unit rates"
        },
        "assumptions": ["USB-C charging is available in the field."],
        "open_questions": [],
        "recommended_search_seeds": ["low power environmental sensor hub", "IP54 vented enclosure"]
    })
}

fn stage1_json() -> Value {
    json!({
        "schema_version": "1.0",
        "executive_summary": "Prior art converges on vented two-board stacks with a shared MCU.",
        "state_of_the_art_brief_md": "Commercial units use #vented shells, $low-cost$ BME sensors, and @battery_path routing with under_score naming and <tag> notes.",
        "citations": [{
            "cite_key": "smith2024",
            "source_kind": "academic_paper",
            "title": "Low-power environmental sensing nodes",
            "authors": ["Jane Smith", "John Doe"],
            "year": 2024,
            "venue_or_publisher": "Journal of Adversarial Typst",
            "url": "https://example.invalid/smith2024",
            "identifier": null,
            "abstract_snippet": "A survey of low-power sensor hubs.",
            "bibtex": ADVERSARIAL_BIBTEX,
            "relevance_score": 0.93
        }],
        "comparison_table": [{
            "name": "Smith environmental node",
            "source_kind": "academic_paper",
            "cite_key": "smith2024",
            "key_architecture": "Two-board stack with shared MCU",
            "strengths": ["Low sleep current", "Vented enclosure"],
            "limitations": ["No air-quality sensor"],
            "estimated_cost_usd": 38.0,
            "estimated_mass_g": 160.0,
            "estimated_power_w": 0.9,
            "recommendation": "build_upon",
            "recommendation_rationale": "Closest architecture to the intake targets."
        }],
        "key_gaps_and_opportunities": ["Add an air-quality sensor without exceeding the mass budget."],
        "ip_and_freedom_to_operate_notes": "No blocking patents identified in the fixture."
    })
}

fn stage2_json() -> Value {
    json!({
        "schema_version": "1.0",
        "design_goals_summary": "Minimise mass while keeping the sensor stack serviceable.",
        "concepts": [{
            "concept_id": "C1",
            "name": "Vented two-board stack",
            "tagline": "Shared MCU with a mezzanine sensor board",
            "architecture_summary": "Main board carries USB-C and MCU; mezzanine carries sensors.",
            "inspired_by_cite_keys": ["smith2024"],
            "key_modifications": ["Add air-quality sensor", "Reduce wall thickness"],
            "pros": ["Simple assembly", "Low mass"],
            "cons": ["Mezzanine connector adds cost"],
            "key_risks": ["Vent path may compromise IP54"],
            "estimated_envelope": {
                "mass_g": 150.0,
                "power_w": 1.0,
                "unit_bom_usd": 40.0,
                "complexity": "medium"
            }
        }],
        "tradeoff_criteria": [{
            "criterion_id": "mass",
            "name": "Mass",
            "weight": 0.4,
            "description": "Lower assembled mass is better."
        }],
        "tradeoff_matrix": [{
            "concept_id": "C1",
            "scores": [{
                "criterion_id": "mass",
                "score_1_to_10": 8.0,
                "justification": "Meets the 180 g target with margin."
            }],
            "weighted_total": 8.0
        }],
        "recommended_concept_id": "C1",
        "recommendation_rationale": "Best mass and serviceability compromise."
    })
}

fn stage3_json() -> Value {
    json!({
        "schema_version": "1.0",
        "feasibility_verdict": "feasible",
        "verdict_rationale": "All intake targets are met with Tier 1 checks.",
        "selected_concept_id": "C1",
        "system_budgets": {
            "mass_budget_g": {"allocated": 165.0, "limit": 180.0, "margin_pct": 8.3},
            "power_budget_w": {"allocated": 1.1, "limit": 1.5, "margin_pct": 26.6},
            "cost_budget_usd": {"allocated": 41.0, "limit": 42.0, "margin_pct": 2.4}
        },
        "subsystems": [{
            "subsystem_id": "enclosure",
            "name": "Vented enclosure",
            "domain": "mechanical",
            "description": "Two-piece IP54 shell with a vent membrane.",
            "key_components_or_modules": ["Top shell", "Bottom shell", "Vent membrane"],
            "mass_g": 62.0,
            "power_w": 0.0,
            "cost_usd": 8.5,
            "design_constraints": ["Wall thickness at least 1.6 mm"],
            "risks": ["Vent path may leak"]
        }, {
            "subsystem_id": "sensor_pcb",
            "name": "Sensor PCB",
            "domain": "pcb",
            "description": "Four-layer mezzanine board.",
            "key_components_or_modules": ["BME688", "SGP41"],
            "mass_g": 18.0,
            "power_w": 0.4,
            "cost_usd": 12.0,
            "design_constraints": ["ERC/DRC clean"],
            "risks": ["Sensor cavity contamination"]
        }],
        "initial_icd": {
            "icd_version": "1.0",
            "mechanical_interfaces": [{
                "id": "MI-1",
                "name": "Main-to-mezzanine standoff",
                "from_subsystem": "enclosure",
                "to_subsystem": "sensor_pcb",
                "envelope_mm": [70.0, 40.0, 8.0],
                "mounting_spec": "M2 standoffs",
                "tolerance_mm": 0.2,
                "notes": "Four corner standoffs"
            }],
            "electrical_interfaces": [{
                "id": "EI-1",
                "name": "Main board to mezzanine",
                "from_subsystem": "sensor_pcb",
                "to_subsystem": "main_pcb",
                "voltage_v": 3.3,
                "max_current_a": 0.5,
                "connector_type": "Board-to-board header",
                "signal_protocol": "I2C/SPI",
                "notes": "Shared 3.3 V rail"
            }],
            "software_interfaces": [{
                "id": "SI-1",
                "name": "Sensor telemetry",
                "producer_subsystem": "sensor_pcb",
                "consumer_subsystem": "main_pcb",
                "transport": "I2C",
                "rate_hz": 1.0,
                "schema_summary": "temperature_c, humidity_pct, iaq_index",
                "notes": "Packed 12-byte frame"
            }]
        },
        "criticality_matrix": [{
            "task_id": "enclosure_mass",
            "subsystem_id": "enclosure",
            "domain": "mechanical",
            "task_name": "Enclosure mass check",
            "failure_mode": "Exceeds intake mass budget",
            "failure_consequence": "moderate",
            "assigned_tier": "Tier1Fast",
            "recommended_checks": ["mass properties"],
            "rationale": "Simple deterministic mass check"
        }, {
            "task_id": "pcb_erc_drc",
            "subsystem_id": "sensor_pcb",
            "domain": "pcb",
            "task_name": "ERC/DRC clean board",
            "failure_mode": "Electrical rule violation",
            "failure_consequence": "major",
            "assigned_tier": "Tier1Fast",
            "recommended_checks": ["erc", "drc"],
            "rationale": "KiCad ERC/DRC is deterministic"
        }]
    })
}

fn icd_json() -> Value {
    json!({
        "icd_version": "2.0",
        "mechanical_interfaces": [{
            "id": "MI-1",
            "name": "Main-to-mezzanine standoff",
            "from_subsystem": "enclosure",
            "to_subsystem": "sensor_pcb",
            "envelope_mm": [70.0, 40.0, 8.0],
            "mounting_spec": "M2 standoffs",
            "tolerance_mm": 0.2,
            "notes": "Four corner standoffs"
        }],
        "electrical_interfaces": [{
            "id": "EI-1",
            "name": "Main board to mezzanine",
            "from_subsystem": "sensor_pcb",
            "to_subsystem": "main_pcb",
            "voltage_v": 3.3,
            "max_current_a": 0.5,
            "connector_type": "Board-to-board header",
            "signal_protocol": "I2C/SPI",
            "notes": "Shared 3.3 V rail"
        }],
        "software_interfaces": [{
            "id": "SI-1",
            "name": "Sensor telemetry",
            "producer_subsystem": "sensor_pcb",
            "consumer_subsystem": "main_pcb",
            "transport": "I2C",
            "rate_hz": 1.0,
            "schema_summary": "temperature_c, humidity_pct, iaq_index",
            "notes": "Packed 12-byte frame"
        }]
    })
}

#[tokio::test]
async fn consumer_device_packet_is_reproducible_and_fully_archived() {
    let temp = TempDir::new().expect("tempdir");
    let db_path = temp.path().join("harness.sqlite");
    let cas_root = temp.path().join("cas");
    let store = HarnessStore::open(&db_path, &cas_root)
        .await
        .expect("open store");
    let (_project, v1_0) = store
        .create_project_with_root_iteration(
            "Pocket Environmental Sensor Hub",
            "Electronics-heavy consumer device fixture",
            "v1.0",
        )
        .await
        .expect("project");

    // Stage 0 — intake + provenance + thread history.
    let intake_artifact = seed(
        &store,
        v1_0.id,
        Stage::Intake,
        Domain::System,
        ArtifactKind::IntakeSpec,
        "intake.json",
        "system/intake.json",
        serde_json::to_vec(&stage0_json()).expect("intake json"),
        json!({
            "model_id": "fixture-model-v1",
            "prompt_version": "wp8-fixture",
            "prompt_digest": "a".repeat(64)
        }),
    )
    .await;
    assert_eq!(intake_artifact.stage, Stage::Intake);
    let thread = store
        .create_thread(v1_0.id, Stage::Intake, Domain::System, "Stage 0 Intake")
        .await
        .expect("thread");
    store
        .append_message(NewMessage {
            thread_id: thread.id,
            role: MessageRole::User,
            content: "Define the sensor hub requirements.".to_owned(),
            model_id: Some("fixture-model-v1".to_owned()),
            token_usage: None,
            tool_calls_json: Some(json!([{
                "kind": "raw_prompt",
                "title": "Stage 0 intake prompt",
                "body": "Produce structured intake JSON."
            }])),
        })
        .await
        .expect("message");
    commit_gate(&store, v1_0.id, Stage::Intake, Domain::System).await;
    assert_eq!(advance(&store, v1_0.id, &[]).await, Stage::PriorArt);

    // Stage 1 — prior art + adversarial BibTeX.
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
    seed(
        &store,
        v1_0.id,
        Stage::PriorArt,
        Domain::System,
        ArtifactKind::Other("bibtex".to_owned()),
        "stage1_references.bib",
        "system/stage1_references.bib",
        ADVERSARIAL_BIBTEX.as_bytes().to_vec(),
        json!({}),
    )
    .await;
    commit_gate(&store, v1_0.id, Stage::PriorArt, Domain::System).await;
    assert_eq!(advance(&store, v1_0.id, &[]).await, Stage::Modifications);

    // Stage 2 — trade-off matrix.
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
    commit_gate(&store, v1_0.id, Stage::Modifications, Domain::System).await;
    assert_eq!(advance(&store, v1_0.id, &[]).await, Stage::Feasibility);

    // Stage 3 — feasibility + initial ICD.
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

    // Stage 4 — real geometry/board plus all interchange artifacts.
    let glb = build_box_glb(10.0, 4.0, 2.0);
    let glb_artifact = seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Mechanical,
        ArtifactKind::Gltf,
        "enclosure.glb",
        "mechanical/enclosure.glb",
        glb,
        json!({"format": "glb"}),
    )
    .await;
    let pcb_artifact = seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Pcb,
        ArtifactKind::KicadPcb,
        "main.kicad_pcb",
        "pcb/main.kicad_pcb",
        SAMPLE_KICAD_PCB.as_bytes().to_vec(),
        json!({"format": "kicad_pcb"}),
    )
    .await;
    seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Mechanical,
        ArtifactKind::CadScript,
        "enclosure_param.py",
        "mechanical/enclosure_param.py",
        b"WALL_MM = 1.8\nVENT_MM = 12.0\n".to_vec(),
        json!({"language": "python"}),
    )
    .await;
    seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Pcb,
        ArtifactKind::PcbScript,
        "board_param.py",
        "pcb/board_param.py",
        b"LAYERS = 4\nBOARD_MM = (80.0, 50.0)\n".to_vec(),
        json!({"language": "python"}),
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
        Domain::Pcb,
        ArtifactKind::BomCsv,
        "bom.csv",
        "pcb/bom.csv",
        b"Reference,Value,Footprint,Quantity,Unit Cost,Manufacturer,MPN\nC1,10uF,0603,2,0.12,Murata,GRM188\nR1,10k,0603,4,0.01,Yageo,RC0603\nU1,MCU,QFN-48,1,3.50,Espressif,ESP32-S3\n".to_vec(),
        json!({}),
    )
    .await;
    seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Pcb,
        ArtifactKind::PnpCsv,
        "pnp.csv",
        "pcb/pnp.csv",
        b"Ref,Val,Package,PosX,PosY,Rot,Side\nC1,10uF,0603,10.0,12.0,0,top\n".to_vec(),
        json!({}),
    )
    .await;
    seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Pcb,
        ArtifactKind::GerberZip,
        "gerbers.zip",
        "pcb/gerbers.zip",
        build_zip(&[
            ("top_copper.gbr", b"G04 top copper*\nM02*\n"),
            ("outline.gbr", b"G04 board outline*\nM02*\n"),
        ]),
        json!({}),
    )
    .await;
    seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Software,
        ArtifactKind::DiagramSvg,
        "system_diagram.svg",
        "software/system_diagram.svg",
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64" fill="#1e293b"/><circle cx="32" cy="32" r="16" fill="#38bdf8"/></svg>"##.to_vec(),
        json!({}),
    )
    .await;
    seed(
        &store,
        v1_0.id,
        Stage::DomainEngineering,
        Domain::Software,
        ArtifactKind::RepoScaffoldZip,
        "repo.zip",
        "software/repo.zip",
        build_zip(&[
            ("README.md", b"# Sensor Hub Firmware\n"),
            ("src/main.py", b"print('sensor hub')\n"),
        ]),
        json!({}),
    )
    .await;

    store
        .record_verification(NewVerification {
            artifact_id: glb_artifact.id,
            tier: CriticalityTier::Tier1Heuristic,
            status: VerificationStatus::Passed,
            metrics_json: json!({
                "mass_properties": [{
                    "mass_kg": 0.42,
                    "center_of_gravity_m": [0.05, 0.0, 0.02]
                }],
                "min_inter_part_clearance_m": 0.002,
                "safety_factor": 2.0
            }),
            report_md: "Tier 1 enclosure mass/clearance check passed".to_owned(),
        })
        .await
        .expect("glb verification");
    store
        .record_verification(NewVerification {
            artifact_id: pcb_artifact.id,
            tier: CriticalityTier::Tier1Heuristic,
            status: VerificationStatus::Passed,
            metrics_json: json!({"erc_errors": 0, "drc_errors": 0}),
            report_md: "ERC/DRC clean".to_owned(),
        })
        .await
        .expect("pcb verification");
    for domain in Domain::SPECIALIST_DOMAINS {
        commit_gate(&store, v1_0.id, Stage::DomainEngineering, domain).await;
    }
    assert_eq!(
        advance(&store, v1_0.id, &Domain::SPECIALIST_DOMAINS).await,
        Stage::IntegrationAudit
    );

    // Stage 5 — clean integration report plus passing Tier 3 checks.
    let report_artifact = seed(
        &store,
        v1_0.id,
        Stage::IntegrationAudit,
        Domain::System,
        ArtifactKind::IntegrationReport,
        "stage5_integration_report.md",
        "system/stage5_integration_report.md",
        b"# Stage 5 Integration Audit\nOverall Stage 5 status: passed\n\n- erc_drc_clean: passed\n- pcb_cavity_clearance: passed\n".to_vec(),
        json!({}),
    )
    .await;
    store
        .record_verification(NewVerification {
            artifact_id: report_artifact.id,
            tier: CriticalityTier::Tier3Integration,
            status: VerificationStatus::Passed,
            metrics_json: json!({
                "check_id": "erc_drc_clean",
                "measured_si_or_mm": 0.0,
                "limit_si_or_mm": 0.0,
                "unit": "count",
                "evidence": {"owning_domain": "pcb"}
            }),
            report_md: "ERC/DRC clean check passed".to_owned(),
        })
        .await
        .expect("tier3 erc check");
    store
        .record_verification(NewVerification {
            artifact_id: report_artifact.id,
            tier: CriticalityTier::Tier3Integration,
            status: VerificationStatus::Passed,
            metrics_json: json!({
                "check_id": "pcb_cavity_clearance",
                "measured_si_or_mm": 0.8,
                "limit_si_or_mm": 0.5,
                "unit": "mm",
                "evidence": {"owning_domain": "mechanical"}
            }),
            report_md: "PCB cavity clearance check passed".to_owned(),
        })
        .await
        .expect("tier3 clearance check");
    commit_gate(&store, v1_0.id, Stage::IntegrationAudit, Domain::System).await;
    assert_eq!(advance(&store, v1_0.id, &[]).await, Stage::MasterPacket);

    // Compile the Master Packet with real headless snapshots when available.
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
        .expect("compile packet");

    assert!(compiled.pdf_bytes.starts_with(b"%PDF-"));
    assert!(compiled.pdf_bytes.len() > 1_000);
    assert!(compiled.page_count > 0);
    let raster = compiled
        .renderable
        .render_page_rgba(0, 1.5)
        .expect("render page 0");
    assert!(raster.width > 0 && raster.height > 0);
    assert_eq!(
        raster.rgba_premultiplied.len(),
        (raster.width * raster.height * 4) as usize
    );
    let distinct: BTreeSet<u8> = raster.rgba_premultiplied.iter().copied().collect();
    assert!(distinct.len() > 1, "rendered page must not be uniform");

    if renderer_available {
        let png_assets: Vec<_> = compiled
            .virtual_asset_hashes
            .keys()
            .filter(|path| path.ends_with(".png"))
            .collect();
        assert!(
            !png_assets.is_empty(),
            "headless renderer is available but no PNG virtual assets were embedded"
        );
        for path in png_assets {
            let hash = compiled
                .virtual_asset_hashes
                .get(path)
                .expect("PNG asset hash");
            let bytes = store
                .read_cas_bytes(
                    &harness_core::Blake3Hash::parse(hash).expect("valid PNG BLAKE3 hash"),
                )
                .await
                .expect("read PNG CAS asset");
            assert!(
                bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                "{path} is not a PNG"
            );
        }
    }

    // Deterministic second compile with the same fixed timestamp.
    let second_options = MasterPacketCompileOptions {
        persist_to_store: false,
        ..compile_options.clone()
    };
    let second = compile_master_packet(&store, v1_0.id, &second_options)
        .await
        .expect("second compile");
    assert_eq!(compiled.pdf_blake3, second.pdf_blake3);

    // Cold-start recompilation from persisted TypstSource + CAS assets.
    let typst_artifact = compiled
        .typst_source_artifact
        .as_ref()
        .expect("persisted TypstSource");
    let recompiled = recompile_packet_from_cas(&store, typst_artifact)
        .await
        .expect("cold-start recompile");
    assert_eq!(recompiled.page_count, compiled.page_count);
    assert_eq!(
        recompiled.renderable.page_sizes_pt()[0],
        compiled.renderable.page_sizes_pt()[0]
    );
    assert_eq!(recompiled.pdf_blake3, compiled.pdf_blake3);

    // Persisted Stage 6 artifacts.
    let stage6 = store
        .list_artifacts_for_iteration(v1_0.id, Some(Stage::MasterPacket))
        .await
        .expect("stage 6 artifacts");
    assert!(stage6
        .iter()
        .any(|artifact| artifact.kind == ArtifactKind::PacketPdf));
    assert!(stage6
        .iter()
        .any(|artifact| artifact.kind == ArtifactKind::TypstSource));

    // Standalone atomic PDF export.
    let pdf_path = temp.path().join("exports/packet.pdf");
    export_packet_pdf(&compiled, &pdf_path).expect("atomic PDF export");
    assert!(std::fs::read(&pdf_path)
        .expect("exported PDF")
        .starts_with(b"%PDF-"));

    // Reproducible bundle covers packet, sources, interchange and records.
    let aggregation_options = PacketAggregationOptions {
        snapshot_policy,
        include_cad_section_view: true,
        cad_snapshot_size: (256, 192),
        pcb_snapshot_size: (256, 192),
        generated_at: Some(fixed),
    };
    let model = aggregate_packet_data(&store, v1_0.id, &aggregation_options)
        .await
        .expect("aggregate packet model");
    let zip_path = temp.path().join("exports/packet_bundle.zip");
    let export_report = export_iteration_bundle(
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
    .expect("export reproducible bundle");
    assert_eq!(export_report.manifest.exported_at, fixed);
    let manifest = verify_reproducible_bundle(&zip_path).expect("verified bundle");
    let paths: BTreeSet<&str> = manifest
        .files
        .iter()
        .map(|entry| entry.archive_path.as_str())
        .collect();
    for required in [
        PACKET_PDF_PATH,
        PACKET_TYP_PATH,
        PACKET_MARKDOWN_PATH,
        "refs/stage1_references.bib",
        "sources/cad/enclosure_param.py",
        "sources/pcb/board_param.py",
        "interchange/mechanical/enclosure.glb",
        "interchange/pcb/main.kicad_pcb",
        "interchange/pcb/gerbers.zip",
        "interchange/pcb/bom.csv",
        "interchange/pcb/pnp.csv",
        "interchange/software/repo.zip",
        "interchange/software/system_diagram.svg",
        "records/icd.json",
        "records/decision_ledger.json",
        "records/verifications.json",
        "records/stage5_integration_report.json",
    ] {
        assert!(paths.contains(required), "bundle is missing `{required}`");
    }

    let audit: Value = serde_json::from_slice(&read_zip_entry(
        &zip_path,
        "records/stage5_integration_report.json",
    ))
    .expect("stage 5 audit JSON");
    assert_eq!(audit["overall_status"], "passed");
    assert_eq!(
        audit["deterministic_checks"].as_array().map(Vec::len),
        Some(2)
    );
}
