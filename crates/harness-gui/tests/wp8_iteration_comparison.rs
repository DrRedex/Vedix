//! WP8 integration test: off-thread iteration comparison (`v1.0` vs. `v1.1`)
//! through [`RuntimeBridge`] — decision supersession, verification regression,
//! metric deltas, and CAD source hunks.

use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_core::{
    ArtifactKind, CriticalityTier, Domain, IterationStatus, Stage, VerificationStatus,
};
use harness_docs::DeltaTrend;
use harness_gui::{AppSnapshot, RuntimeBridge, StoreConfig, UiCommand};
use harness_store::{HarnessStore, NewArtifactBytes, NewDecision, NewVerification};
use serde_json::json;
use tempfile::TempDir;

fn wait_for_snapshot<F>(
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
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for AppSnapshot (rev={}, banner={:?}, comparison={})",
        latest.revision,
        latest.status_banner,
        latest.iteration_comparison.is_some()
    );
}

#[tokio::test]
async fn iteration_comparison_round_trips_through_runtime_bridge() {
    let temp = TempDir::new().expect("tempdir");
    let db_path = temp.path().join("harness.sqlite");
    let cas_root = temp.path().join("cas");
    let store = HarnessStore::open(&db_path, &cas_root)
        .await
        .expect("open store");

    let (_project, v1_0) = store
        .create_project_with_root_iteration("Comparison Fixture", "v1.0 vs v1.1", "v1.0")
        .await
        .expect("project");

    // Stage 0 → Stage 4 on v1.0 so the branch prefix copies decisions, the CAD
    // artifact, and its passing verification into v1.1.
    store
        .commit_decision(NewDecision {
            iteration_id: v1_0.id,
            stage: Stage::Intake,
            domain: Domain::System,
            title: "Mission baseline".to_owned(),
            rationale: "Initial requirements".to_owned(),
            constraint_json: json!({"mass_target_kg": 2.0}),
            supersedes_decision_id: None,
        })
        .await
        .expect("stage 0 decision");
    store
        .advance_iteration_stage(v1_0.id, &[])
        .await
        .expect("advance to stage 1");

    store
        .commit_decision(NewDecision {
            iteration_id: v1_0.id,
            stage: Stage::PriorArt,
            domain: Domain::System,
            title: "Prior-art baseline".to_owned(),
            rationale: "Reference enclosure".to_owned(),
            constraint_json: json!({}),
            supersedes_decision_id: None,
        })
        .await
        .expect("stage 1 decision");
    store
        .advance_iteration_stage(v1_0.id, &[])
        .await
        .expect("advance to stage 2");

    let d2 = store
        .commit_decision(NewDecision {
            iteration_id: v1_0.id,
            stage: Stage::Modifications,
            domain: Domain::Mechanical,
            title: "Chamber wall thickness 2.4 mm".to_owned(),
            rationale: "Balances mass and hoop stress".to_owned(),
            constraint_json: json!({"wall_mm": 2.4}),
            supersedes_decision_id: None,
        })
        .await
        .expect("stage 2 decision");

    let cad_base = store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: v1_0.id,
            stage: Stage::Modifications,
            domain: Domain::Mechanical,
            kind: ArtifactKind::CadScript,
            logical_name: "chamber.py".to_owned(),
            file_path: "mechanical/chamber.py".to_owned(),
            bytes: b"WALL_MM = 2.4\nWIDTH_MM = 120.0\nHEIGHT_MM = 45.0\n".to_vec(),
            mime_type: Some("text/x-python".to_owned()),
            metadata_json: json!({"language": "python"}),
        })
        .await
        .expect("base CAD artifact");

    let _base_verification = store
        .record_verification(NewVerification {
            artifact_id: cad_base.id,
            tier: CriticalityTier::Tier1Heuristic,
            status: VerificationStatus::Passed,
            metrics_json: json!({
                "mass_properties": [{
                    "mass_kg": 2.0,
                    "center_of_gravity_m": [0.10, 0.0, 0.02]
                }],
                "safety_factor": 2.5
            }),
            report_md: "Base CAD check passed".to_owned(),
        })
        .await
        .expect("base verification");
    store
        .advance_iteration_stage(v1_0.id, &[])
        .await
        .expect("advance to stage 3");

    store
        .commit_decision(NewDecision {
            iteration_id: v1_0.id,
            stage: Stage::Feasibility,
            domain: Domain::System,
            title: "Feasibility baseline".to_owned(),
            rationale: "Tier 1 checks accepted".to_owned(),
            constraint_json: json!({}),
            supersedes_decision_id: None,
        })
        .await
        .expect("stage 3 decision");
    store
        .advance_iteration_stage(v1_0.id, &[])
        .await
        .expect("advance to stage 4");

    let v1_1 = store
        .branch_iteration(v1_0.id, Stage::DomainEngineering, "v1.1")
        .await
        .expect("branch v1.1");
    assert_eq!(v1_1.parent_iteration_id, Some(v1_0.id));
    assert_eq!(v1_1.status, IterationStatus::InProgress);

    let _d2_replacement = store
        .commit_decision(NewDecision {
            iteration_id: v1_1.id,
            stage: Stage::Modifications,
            domain: Domain::Mechanical,
            title: "Chamber wall thickness 3.0 mm".to_owned(),
            rationale: "Thicker wall traded mass for buckling margin".to_owned(),
            constraint_json: json!({"wall_mm": 3.0}),
            supersedes_decision_id: Some(d2.id),
        })
        .await
        .expect("superseding decision");

    let cad_target = store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: v1_1.id,
            stage: Stage::Modifications,
            domain: Domain::Mechanical,
            kind: ArtifactKind::CadScript,
            logical_name: "chamber.py".to_owned(),
            file_path: "mechanical/chamber.py".to_owned(),
            bytes: b"WALL_MM = 3.0\nWIDTH_MM = 120.0\nHEIGHT_MM = 48.0\nRIB_COUNT = 6\n".to_vec(),
            mime_type: Some("text/x-python".to_owned()),
            metadata_json: json!({"language": "python"}),
        })
        .await
        .expect("target CAD artifact");

    let _target_verification = store
        .record_verification(NewVerification {
            artifact_id: cad_target.id,
            tier: CriticalityTier::Tier1Heuristic,
            status: VerificationStatus::Failed,
            metrics_json: json!({
                "mass_properties": [{
                    "mass_kg": 2.6,
                    "center_of_gravity_m": [0.12, 0.0, 0.03]
                }],
                "safety_factor": 1.3
            }),
            report_md: "Target CAD check failed: regressed safety factor".to_owned(),
        })
        .await
        .expect("target verification");

    store.close().await;
    drop(store);

    let config = StoreConfig::Persistent { db_path, cas_root };
    let ctx = egui::Context::default();
    let mut bridge = RuntimeBridge::spawn(config, ctx);

    assert!(bridge.send(UiCommand::CompareIterations {
        base_iteration_id: v1_0.id,
        target_iteration_id: v1_1.id,
    }));

    let compared = wait_for_snapshot(&mut bridge, Duration::from_secs(60), |snapshot| {
        snapshot
            .iteration_comparison
            .as_ref()
            .is_some_and(|report| {
                report.diff.base_iteration_id == v1_0.id
                    && report.diff.target_iteration_id == v1_1.id
            })
    });
    let report = compared
        .iteration_comparison
        .as_ref()
        .expect("comparison report");

    assert_eq!(report.diff.base_version_tag, "v1.0");
    assert_eq!(report.diff.target_version_tag, "v1.1");
    assert_eq!(report.diff.branch_stage, Some(Stage::DomainEngineering));

    assert!(!report.diff.decisions.superseded.is_empty());
    let supersession = report
        .diff
        .decisions
        .superseded
        .iter()
        .find(|pair| pair.replacement.title.contains("3.0 mm"))
        .expect("superseded wall thickness decision");
    assert_eq!(supersession.previous.title, d2.title);
    assert_eq!(supersession.replacement.domain, Domain::Mechanical);
    assert!(supersession.replacement.rationale.contains("traded mass"));

    assert!(!report.diff.verifications.regressions.is_empty());
    assert!(report
        .diff
        .verifications
        .regressions
        .iter()
        .any(|change| change.base.passed && !change.target.passed));

    assert!(report
        .metric_deltas
        .iter()
        .any(|metric| { metric.metric_key == "mass_kg" && metric.trend == DeltaTrend::Regressed }));
    assert!(report.metric_deltas.iter().any(|metric| {
        metric.metric_key == "safety_factor" && metric.trend == DeltaTrend::Regressed
    }));

    let source = report
        .modified_sources
        .iter()
        .find(|source| source.logical_name == "chamber.py")
        .expect("modified CAD source");
    assert_eq!(source.domain, Domain::Mechanical);
    assert_eq!(source.kind, ArtifactKind::CadScript);
    assert_eq!(source.added_lines, 3);
    assert_eq!(source.removed_lines, 2);
    assert!(source.hunks.iter().any(|hunk| {
        hunk.lines.iter().any(|line| {
            line.tag == harness_docs::DiffLineTag::Delete && line.content == "WALL_MM = 2.4"
        })
    }));
    assert!(source.hunks.iter().any(|hunk| {
        hunk.lines.iter().any(|line| {
            line.tag == harness_docs::DiffLineTag::Insert && line.content == "WALL_MM = 3.0"
        })
    }));

    assert!(bridge.send(UiCommand::ClearIterationComparison));
    let cleared = wait_for_snapshot(&mut bridge, Duration::from_secs(30), |snapshot| {
        snapshot.iteration_comparison.is_none()
    });
    assert!(cleared.iteration_comparison.is_none());
}
