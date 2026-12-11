//! WP6-B integration tests for WP2 live-edit `UiCommand::RecompileAndVerify`:
//! 1. Frozen iteration rejection (sandbox-safe, zero new CAS artifacts).
//! 2. End-to-end live-edit recompile against real `bwrap` `cad`, `eda`, and `sw` MCP servers,
//!    verifying BLAKE3 CAS persistence, `Verification` records, and WP4 viewport hot-reload.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_core::{
    ArtifactKind, Domain, IterationStatus, OrchestratorError, PromptRegistry, Stage,
    StageLlmPort, StageLlmRequest, StageLlmResponse, StageOrchestratorConfig, VerificationStatus,
};
use harness_gui::{
    AppSnapshot, LogLevel, OrchestrationPorts, RuntimeBridge, StoreConfig, UiCommand,
    ViewportKind, ViewportPayload,
};
use harness_mcp::{McpConfig, McpHost, McpHostStageAdapter, McpSupervisor};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct UnusedLlmPort;

#[async_trait::async_trait]
impl StageLlmPort for UnusedLlmPort {
    async fn complete_structured_json(
        &self,
        _request: StageLlmRequest,
        _cancel: CancellationToken,
    ) -> Result<StageLlmResponse, OrchestratorError> {
        Err(OrchestratorError::Llm(
            "UnusedLlmPort: live-edit recompile must not call LLM".to_owned(),
        ))
    }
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
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "timed out waiting for AppSnapshot (rev={}, banner={:?}, artifacts={}, verifications={})",
        latest.revision,
        latest.status_banner,
        latest.artifacts.len(),
        latest.verifications.len()
    );
}

#[tokio::test]
async fn live_edit_recompile_rejects_frozen_iteration() {
    let temp = TempDir::new().unwrap();
    let egui_ctx = egui::Context::default();
    let mut bridge = RuntimeBridge::spawn(
        StoreConfig::InMemory {
            cas_root: temp.path().join("cas"),
        },
        egui_ctx,
    );

    let snap0 = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.active_iteration_id.is_some()
    })
    .await;
    let iter_v1_0 = snap0.active_iteration_id.unwrap();

    // Branch v1.1 from v1.0 so v1.0 becomes Frozen.
    assert!(bridge.send(UiCommand::BranchIteration {
        from_iteration: iter_v1_0,
        from_stage: Stage::Intake,
        version_tag: "v1.1".to_owned(),
    }));
    let snap_branched = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.iterations.len() == 2
            && s.iterations
                .iter()
                .any(|it| it.id == iter_v1_0 && it.status == IterationStatus::Frozen)
    })
    .await;
    let initial_artifact_count = snap_branched.artifacts.len();

    assert!(bridge.send(UiCommand::RecompileAndVerify {
        iteration_id: iter_v1_0,
        artifact_id: None,
        logical_name: "enclosure.py".to_owned(),
        file_path: "stage4/mechanical/enclosure.py".to_owned(),
        domain: Domain::Mechanical,
        kind: ArtifactKind::CadScript,
        updated_source: "PARAMS = {}\n".to_owned(),
    }));

    let snap_rejected = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.status_banner
            .as_deref()
            .is_some_and(|b| b.contains("Frozen") && b.contains("Recompile rejected"))
    })
    .await;

    assert_eq!(
        snap_rejected.artifacts.len(),
        initial_artifact_count,
        "frozen iteration recompile must create 0 new artifacts"
    );
    let logs = bridge
        .streams()
        .verification_logs
        .try_copy_since(0, 200)
        .unwrap_or_default();
    assert!(logs.iter().any(|entry| {
        entry.level == LogLevel::Error
            && entry.source.as_ref() == "verify"
            && entry.message.contains("Frozen")
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_edit_recompile_end_to_end_real_bwrap_updates_cas_verification_and_viewport() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..");
    let mcp_cfg = McpConfig::default_wp6_servers(&repo_root);
    mcp_cfg.validate().expect("WP6 MCP config must validate");

    let supervisor = Arc::new(McpSupervisor::new(mcp_cfg).expect("create McpSupervisor"));
    for srv in ["cad", "eda", "sw"] {
        supervisor
            .start_server(srv)
            .await
            .unwrap_or_else(|e| panic!("failed starting `{srv}` MCP server: {e}"));
    }

    let temp = TempDir::new().unwrap();
    let ports = OrchestrationPorts {
        llm: Arc::new(UnusedLlmPort),
        mcp: Arc::new(McpHostStageAdapter::new(
            Arc::clone(&supervisor) as Arc<dyn McpHost>,
        )),
        mcp_host: None,
        prompt_registry: PromptRegistry::bundled_v1(),
        orchestrator_config: StageOrchestratorConfig::default(),
    };
    let mut bridge = RuntimeBridge::spawn_with_orchestrator(
        StoreConfig::InMemory {
            cas_root: temp.path().join("cas"),
        },
        ports,
        egui::Context::default(),
    );

    let snap0 = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.active_iteration_id.is_some() && s.orchestrator_configured
    })
    .await;
    let iter_id = snap0.active_iteration_id.unwrap();

    // 1. Mechanical live edit -> real bwrap CadQuery -> CAS + Verification + active 3D viewport (.glb)
    let cad_src = r#"from dataclasses import dataclass
import cadquery as cq

@dataclass
class Params:
    length_mm: float = 55.0
    width_mm: float = 35.0
    height_mm: float = 15.0

PARAMS = Params()

def build(p: Params) -> cq.Assembly:
    box = cq.Workplane("XY").box(p.length_mm, p.width_mm, p.height_mm)
    assy = cq.Assembly()
    assy.add(box, name="live_box", color=cq.Color(0.3, 0.6, 0.9, 1.0))
    return assy
"#;

    assert!(bridge.send(UiCommand::RecompileAndVerify {
        iteration_id: iter_id,
        artifact_id: None,
        logical_name: "live_box.py".to_owned(),
        file_path: "stage4/mechanical/live_box.py".to_owned(),
        domain: Domain::Mechanical,
        kind: ArtifactKind::CadScript,
        updated_source: cad_src.to_owned(),
    }));

    let snap_cad = wait_for_snapshot(&mut bridge, Duration::from_secs(45), |s| {
        s.active_viewport_artifact.as_ref().is_some_and(|vp| {
            vp.artifact_kind == ArtifactKind::Gltf && vp.label.contains("live_box")
        })
    })
    .await;

    let cad_vp = snap_cad.active_viewport_artifact.as_ref().unwrap();
    assert_eq!(cad_vp.kind, ViewportKind::Cad3D);
    match &cad_vp.payload {
        ViewportPayload::Bytes(b) => assert!(b.starts_with(b"glTF"), "expected binary glTF header"),
        other => panic!("expected ViewportPayload::Bytes for .glb, got {other:?}"),
    }
    assert!(snap_cad.artifacts.iter().any(|a| a.kind == ArtifactKind::CadScript));
    assert!(snap_cad.artifacts.iter().any(|a| a.kind == ArtifactKind::Step));
    assert!(snap_cad.artifacts.iter().any(|a| a.kind == ArtifactKind::ThreeMf));
    let cad_verif = snap_cad
        .verifications
        .iter()
        .find(|v| v.artifact_id == cad_vp.artifact_id)
        .expect("Verification recorded for compiled .glb");
    assert_eq!(cad_verif.status, VerificationStatus::Passed);

    // 2. PCB live edit -> real bwrap Python->KiCad8 + real kicad-cli -> CAS + Verification + 2D viewport (.kicad_pcb)
    let pcb_src = r#"from dataclasses import dataclass

@dataclass
class Params:
    board_width_mm: float = 50.0
    board_height_mm: float = 35.0
    trace_width_mm: float = 0.25

PARAMS = Params()

def build(p: Params) -> dict:
    return {
        "board_name": "live_pcb",
        "thickness_mm": 1.6,
        "layer_count": 2,
        "outline_polygon_mm": [
            [0.0, 0.0],
            [p.board_width_mm, 0.0],
            [p.board_width_mm, p.board_height_mm],
            [0.0, p.board_height_mm],
        ],
        "mounting_holes": [
            {"hole_id": "H1", "x_mm": 4.0, "y_mm": 4.0, "diameter_mm": 3.2},
            {"hole_id": "H2", "x_mm": p.board_width_mm - 4.0, "y_mm": 4.0, "diameter_mm": 3.2},
        ],
        "components": [
            {
                "ref_des": "J1",
                "value": "CONN_2P",
                "footprint": "Connector_PinHeader_2.54mm:PinHeader_1x02_P2.54mm_Vertical",
                "x_mm": 12.0,
                "y_mm": 18.0,
                "side": "top",
                "is_connector": True,
                "courtyard_size_mm": [4.0, 6.0],
                "pins": [
                    {"number": "1", "name": "VCC", "net": "VCC_3V3", "electrical_type": "power_out", "local_x_mm": 0.0, "local_y_mm": -1.27, "pad_type": "thru_hole", "pad_shape": "circle", "pad_size_mm": [1.7, 1.7], "drill_mm": 1.0},
                    {"number": "2", "name": "GND", "net": "GND", "electrical_type": "power_out", "local_x_mm": 0.0, "local_y_mm": 1.27, "pad_type": "thru_hole", "pad_shape": "circle", "pad_size_mm": [1.7, 1.7], "drill_mm": 1.0},
                ],
            },
            {
                "ref_des": "R1",
                "value": "10k",
                "footprint": "Resistor_SMD:R_0603_1608Metric",
                "x_mm": 28.0,
                "y_mm": 18.0,
                "side": "top",
                "courtyard_size_mm": [3.0, 1.5],
                "pins": [
                    {"number": "1", "name": "~", "net": "VCC_3V3", "local_x_mm": -0.8, "local_y_mm": 0.0},
                    {"number": "2", "name": "~", "net": "GND", "local_x_mm": 0.8, "local_y_mm": 0.0},
                ],
            },
        ],
        "tracks": [
            {"start_mm": [12.0, 16.73], "end_mm": [27.2, 16.73], "width_mm": p.trace_width_mm, "layer": "F.Cu", "net": "VCC_3V3"},
            {"start_mm": [27.2, 16.73], "end_mm": [27.2, 18.0], "width_mm": p.trace_width_mm, "layer": "F.Cu", "net": "VCC_3V3"},
            {"start_mm": [12.0, 19.27], "end_mm": [28.8, 19.27], "width_mm": p.trace_width_mm, "layer": "F.Cu", "net": "GND"},
            {"start_mm": [28.8, 19.27], "end_mm": [28.8, 18.0], "width_mm": p.trace_width_mm, "layer": "F.Cu", "net": "GND"},
        ],
        "vias": [],
        "silk_graphics": [{"kind": "text", "layer": "F.SilkS", "start_mm": [20.0, 8.0], "text": "LIVE PCB"}],
    }
"#;

    assert!(bridge.send(UiCommand::RecompileAndVerify {
        iteration_id: iter_id,
        artifact_id: None,
        logical_name: "live_pcb.py".to_owned(),
        file_path: "stage4/pcb/live_pcb.py".to_owned(),
        domain: Domain::Pcb,
        kind: ArtifactKind::PcbScript,
        updated_source: pcb_src.to_owned(),
    }));

    let snap_pcb = wait_for_snapshot(&mut bridge, Duration::from_secs(45), |s| {
        s.active_viewport_artifact.as_ref().is_some_and(|vp| {
            vp.artifact_kind == ArtifactKind::KicadPcb && vp.label.contains("live_pcb")
        })
    })
    .await;

    let pcb_vp = snap_pcb.active_viewport_artifact.as_ref().unwrap();
    assert_eq!(pcb_vp.kind, ViewportKind::Drawing2D);
    assert!(snap_pcb.artifacts.iter().any(|a| a.kind == ArtifactKind::KicadSch));
    assert!(snap_pcb.artifacts.iter().any(|a| a.kind == ArtifactKind::ErcDrcJson));
    let pcb_verif = snap_pcb
        .verifications
        .iter()
        .find(|v| v.artifact_id == pcb_vp.artifact_id)
        .expect("Verification recorded for compiled .kicad_pcb");
    assert_eq!(
        pcb_verif.metrics_json["erc_drc"]["executed_with_kicad_cli"],
        true
    );
    assert!(
        pcb_verif.status != VerificationStatus::Failed,
        "real kicad-cli PCB verification failed: {}",
        pcb_verif.report_md
    );

    // 3. Software DOT live edit -> real bwrap Graphviz dot -> CAS + Verification + 2D viewport (.svg)
    let dot_src = r#"digraph LiveArch {
    rankdir=LR;
    node [shape=box];
    Sensor -> Mcu [label="SPI"];
    Mcu -> Host [label="UART"];
}"#;

    assert!(bridge.send(UiCommand::RecompileAndVerify {
        iteration_id: iter_id,
        artifact_id: None,
        logical_name: "live_diag.dot".to_owned(),
        file_path: "stage4/software/live_diag.dot".to_owned(),
        domain: Domain::Software,
        kind: ArtifactKind::Other("dot".to_owned()),
        updated_source: dot_src.to_owned(),
    }));

    let snap_sw = wait_for_snapshot(&mut bridge, Duration::from_secs(30), |s| {
        s.active_viewport_artifact.as_ref().is_some_and(|vp| {
            vp.artifact_kind == ArtifactKind::DiagramSvg && vp.label.contains("live_diag")
        })
    })
    .await;

    let sw_vp = snap_sw.active_viewport_artifact.as_ref().unwrap();
    assert_eq!(sw_vp.kind, ViewportKind::Drawing2D);
    match &sw_vp.payload {
        ViewportPayload::Text(svg) => {
            assert!(svg.contains("<svg"), "expected valid SVG output");
            assert!(!svg.contains("<foreignObject"), "pure SVG invariant violated");
        }
        ViewportPayload::Bytes(bytes) => {
            let svg = std::str::from_utf8(bytes).expect("SVG CAS bytes must be valid UTF-8");
            assert!(svg.contains("<svg"), "expected valid SVG output");
            assert!(!svg.contains("<foreignObject"), "pure SVG invariant violated");
        }
        other => panic!("expected Text or Bytes payload for .svg, got {other:?}"),
    }
    let sw_verif = snap_sw
        .verifications
        .iter()
        .find(|v| v.artifact_id == sw_vp.artifact_id)
        .expect("Verification recorded for compiled .svg");
    assert_eq!(sw_verif.status, VerificationStatus::Passed);

    supervisor
        .shutdown_all()
        .await
        .expect("clean MCP supervisor shutdown");
}
