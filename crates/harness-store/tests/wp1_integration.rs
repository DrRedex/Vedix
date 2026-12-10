//! WP1 integration tests for `harness-core` + `harness-store`:
//! - SQLite WAL mode & BLAKE3 CAS deduplication, permissions, and integrity verification
//! - 7-stage FSM sequential gate progression & Stage 5 structured waivers
//! - Database-level immutability triggers on frozen iterations, CAS blobs, and append-only tables
//! - Atomic `branch_iteration` prefix reuse (decisions, artifacts, verifications) & `IterationDiff`

use std::path::Path;

use harness_core::{
    ArtifactKind, CriticalityTier, Domain, FsmError, IntegrationWaiver, IterationDiff,
    IterationStatus, MessageRole, Stage, ThreadStatus, TokenUsage, TransitionOutcome,
    VerificationStatus,
};
use harness_store::{
    HarnessStore, NewArtifactBytes, NewDecision, NewMessage, NewVerification, StoreError,
};
use serde_json::json;
use tempfile::TempDir;

async fn count_cas_blob_files(cas_root: &Path) -> usize {
    let mut stack = vec![cas_root.to_path_buf()];
    let mut count = 0usize;

    while let Some(dir) = stack.pop() {
        let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.file_name().and_then(|n| n.to_str()) == Some(".tmp") {
                continue;
            }
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                count += 1;
            }
        }
    }
    count
}

#[tokio::test]
async fn wal_mode_and_cas_deduplication_permissions_and_integrity() {
    let temp = TempDir::new().unwrap();
    let db_path = temp.path().join("harness.db");
    let cas_root = temp.path().join("cas");

    let store = HarnessStore::open(&db_path, &cas_root).await.unwrap();

    // 1. Confirm SQLite journal_mode is WAL
    let (mode,): (String,) = sqlx::query_as("PRAGMA journal_mode;")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");

    // 2. Store identical STEP payload twice; verify single physical CAS file & identical hash
    let step_payload = b"ISO-10303-21; HEADER; /* bracket.step */ ENDSEC; DATA; ENDSEC;";
    let (_, iter) = store
        .create_project_with_root_iteration("Bracket Test", "CAS test", "v1.0")
        .await
        .unwrap();

    let art1 = store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: iter.id,
            stage: Stage::Intake,
            domain: Domain::Mechanical,
            kind: ArtifactKind::Step,
            logical_name: "bracket_a.step".to_owned(),
            file_path: "mech/bracket_a.step".to_owned(),
            bytes: step_payload.to_vec(),
            mime_type: Some("model/step".to_owned()),
            metadata_json: json!({"rev": 1}),
        })
        .await
        .unwrap();

    let art2 = store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: iter.id,
            stage: Stage::Intake,
            domain: Domain::Mechanical,
            kind: ArtifactKind::Step,
            logical_name: "bracket_b.step".to_owned(),
            file_path: "mech/bracket_b.step".to_owned(),
            bytes: step_payload.to_vec(),
            mime_type: Some("model/step".to_owned()),
            metadata_json: json!({"rev": 2}),
        })
        .await
        .unwrap();

    assert_eq!(art1.blake3_hash, art2.blake3_hash);
    assert_eq!(count_cas_blob_files(&cas_root).await, 1);
    assert_eq!(
        store.read_cas_bytes(&art1.blake3_hash).await.unwrap(),
        step_payload
    );

    // 3. Verify read-only permissions on stored CAS file
    let blob_path = store.cas().blob_abs_path(&art1.blake3_hash);
    let perms = tokio::fs::metadata(&blob_path).await.unwrap().permissions();
    assert!(perms.readonly());

    // 4. Verify `cas_blobs` table rejects UPDATE and DELETE via SQLite triggers
    let update_err = sqlx::query("UPDATE cas_blobs SET size_bytes = 999 WHERE blake3_hash = ?1")
        .bind(art1.blake3_hash.as_str())
        .execute(store.pool())
        .await
        .unwrap_err();
    assert!(matches!(
        StoreError::from(update_err),
        StoreError::ImmutableViolation(_)
    ));

    let delete_err = sqlx::query("DELETE FROM cas_blobs WHERE blake3_hash = ?1")
        .bind(art1.blake3_hash.as_str())
        .execute(store.pool())
        .await
        .unwrap_err();
    assert!(matches!(
        StoreError::from(delete_err),
        StoreError::ImmutableViolation(_)
    ));

    // 5. Simulate on-disk bit-rot and verify `read_cas_bytes` catches integrity mismatch
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut writable = tokio::fs::metadata(&blob_path).await.unwrap().permissions();
        writable.set_mode(0o644);
        tokio::fs::set_permissions(&blob_path, writable)
            .await
            .unwrap();
        tokio::fs::write(&blob_path, b"corrupted payload")
            .await
            .unwrap();

        let err = store.read_cas_bytes(&art1.blake3_hash).await.unwrap_err();
        assert!(matches!(err, StoreError::CasIntegrityMismatch { .. }));
    }
}

#[tokio::test]
async fn end_to_end_seven_stage_pipeline_and_stage5_structured_waivers() {
    let temp = TempDir::new().unwrap();
    let store = HarnessStore::open_in_memory(temp.path().join("cas"))
        .await
        .unwrap();

    let (project, mut iter) = store
        .create_project_with_root_iteration("Autonomous Rover", "6-wheel rover", "v1.0")
        .await
        .unwrap();
    assert_eq!(store.get_project(project.id).await.unwrap(), project);
    assert_eq!(store.get_iteration(iter.id).await.unwrap(), iter);

    // Thread + message CRUD roundtrip at Stage 0 (verifies lossless nanosecond timestamp round-trip)
    let thread = store
        .create_thread(iter.id, Stage::Intake, Domain::System, "Scope intake")
        .await
        .unwrap();
    assert_eq!(store.get_thread(thread.id).await.unwrap(), thread);
    let msg = store
        .append_message(NewMessage {
            thread_id: thread.id,
            role: MessageRole::Assistant,
            content: "Captured rover mass & power envelope.".to_owned(),
            model_id: Some("claude-sonnet".to_owned()),
            token_usage: Some(TokenUsage {
                prompt_tokens: 180,
                completion_tokens: 95,
                total_tokens: 275,
                cost_usd: Some(0.0021),
            }),
            tool_calls_json: Some(json!([{"tool": "extract_constraints"}])),
        })
        .await
        .unwrap();
    let loaded_msgs = store.list_messages_for_thread(thread.id).await.unwrap();
    assert_eq!(loaded_msgs, vec![msg]);
    store
        .update_thread_status(thread.id, ThreadStatus::Approved)
        .await
        .unwrap();

    // Cannot advance Stage 0 before committing a decision
    let err = store
        .advance_iteration_stage(iter.id, &[])
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::Fsm(FsmError::MissingGateDecision {
            stage: Stage::Intake
        })
    ));

    // Advance Stages 0 -> 1 -> 2 -> 3 -> 4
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
                title: format!("Approve {stage}"),
                rationale: "Reviewed and approved".to_owned(),
                constraint_json: json!({"approved": true}),
                supersedes_decision_id: None,
            })
            .await
            .unwrap();
        let (updated, _) = store.advance_iteration_stage(iter.id, &[]).await.unwrap();
        iter = updated;
    }
    assert_eq!(iter.current_stage, Stage::DomainEngineering);

    // Stage 4: produce domain artifact and require Mechanical, Pcb, Software decisions
    let pcb_art = store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: iter.id,
            stage: Stage::DomainEngineering,
            domain: Domain::Pcb,
            kind: ArtifactKind::KicadPcb,
            logical_name: "power_board.kicad_pcb".to_owned(),
            file_path: "pcb/power_board.kicad_pcb".to_owned(),
            bytes: b"(kicad_pcb (version 20240108))".to_vec(),
            mime_type: None,
            metadata_json: json!({"layers": 4}),
        })
        .await
        .unwrap();

    for domain in [Domain::Mechanical, Domain::Pcb] {
        store
            .commit_decision(NewDecision {
                iteration_id: iter.id,
                stage: Stage::DomainEngineering,
                domain,
                title: format!("Approve {domain}"),
                rationale: "Parametric checks clean".to_owned(),
                constraint_json: json!({}),
                supersedes_decision_id: None,
            })
            .await
            .unwrap();
    }

    let missing_sw = store
        .advance_iteration_stage(iter.id, &Domain::SPECIALIST_DOMAINS)
        .await
        .unwrap_err();
    assert!(matches!(
        missing_sw,
        StoreError::Fsm(FsmError::MissingDomainApproval {
            domain: Domain::Software
        })
    ));

    store
        .commit_decision(NewDecision {
            iteration_id: iter.id,
            stage: Stage::DomainEngineering,
            domain: Domain::Software,
            title: "Approve Software ICD".to_owned(),
            rationale: "CAN bus framing locked".to_owned(),
            constraint_json: json!({}),
            supersedes_decision_id: None,
        })
        .await
        .unwrap();

    let (iter, _) = store
        .advance_iteration_stage(iter.id, &Domain::SPECIALIST_DOMAINS)
        .await
        .unwrap();
    assert_eq!(iter.current_stage, Stage::IntegrationAudit);

    // Stage 5: record a failing integration verification against the PCB artifact
    let failed_fit = store
        .record_verification(NewVerification {
            artifact_id: pcb_art.id,
            tier: CriticalityTier::Tier3Integration,
            status: VerificationStatus::Failed,
            metrics_json: json!({"clearance_mm": -0.2}),
            report_md: "USB-C connector overhangs enclosure cutout by 0.2mm".to_owned(),
        })
        .await
        .unwrap();

    // Invalid waiver (empty reason) does not unblock Stage 5
    let bad_waiver_dec = store
        .commit_decision(NewDecision {
            iteration_id: iter.id,
            stage: Stage::IntegrationAudit,
            domain: Domain::System,
            title: "Incomplete waiver".to_owned(),
            rationale: "Draft".to_owned(),
            constraint_json: json!({
                "waiver": {
                    "target_verification_id": failed_fit.id,
                    "reason": ""
                }
            }),
            supersedes_decision_id: None,
        })
        .await
        .unwrap();

    let blocked = store
        .advance_iteration_stage(iter.id, &[])
        .await
        .unwrap_err();
    assert!(matches!(
        blocked,
        StoreError::Fsm(FsmError::UnresolvedIntegrationFailures { failed_count: 1 })
    ));

    // Supersede with valid structured waiver targeting `pcb_art.id`
    let valid_waiver = IntegrationWaiver::for_artifact(
        pcb_art.id,
        "USB-C connector intentionally protrudes 0.2mm through gasket bezel",
    );
    store
        .commit_decision(NewDecision {
            iteration_id: iter.id,
            stage: Stage::IntegrationAudit,
            domain: Domain::System,
            title: "Approve gasket bezel protrusion waiver".to_owned(),
            rationale: "Intentional flush external port alignment".to_owned(),
            constraint_json: valid_waiver.to_constraint_json(),
            supersedes_decision_id: Some(bad_waiver_dec.id),
        })
        .await
        .unwrap();

    let (iter, _) = store.advance_iteration_stage(iter.id, &[]).await.unwrap();
    assert_eq!(iter.current_stage, Stage::MasterPacket);

    // Stage 6: compile Master Packet PDF + final sign-off -> CompleteIteration (`Verified`)
    store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: iter.id,
            stage: Stage::MasterPacket,
            domain: Domain::System,
            kind: ArtifactKind::PacketPdf,
            logical_name: "master_engineering_packet.pdf".to_owned(),
            file_path: "packet/master_engineering_packet.pdf".to_owned(),
            bytes: b"%PDF-1.7 Rover Master Engineering Packet".to_vec(),
            mime_type: Some("application/pdf".to_owned()),
            metadata_json: json!({"pages": 24}),
        })
        .await
        .unwrap();

    store
        .commit_decision(NewDecision {
            iteration_id: iter.id,
            stage: Stage::MasterPacket,
            domain: Domain::System,
            title: "Sign off Master Engineering Packet".to_owned(),
            rationale: "Ready for fabrication".to_owned(),
            constraint_json: json!({}),
            supersedes_decision_id: None,
        })
        .await
        .unwrap();

    let (verified_iter, outcome) = store.advance_iteration_stage(iter.id, &[]).await.unwrap();
    assert_eq!(outcome, TransitionOutcome::CompleteIteration);
    assert_eq!(verified_iter.status, IterationStatus::Verified);
}

#[tokio::test]
async fn db_triggers_strictly_enforce_frozen_iteration_and_append_only_invariants() {
    let temp = TempDir::new().unwrap();
    let store = HarnessStore::open_in_memory(temp.path().join("cas"))
        .await
        .unwrap();

    let (_, iter) = store
        .create_project_with_root_iteration("Trigger Audit", "Immutability tests", "v1.0")
        .await
        .unwrap();

    let dec = store
        .commit_decision(NewDecision {
            iteration_id: iter.id,
            stage: Stage::Intake,
            domain: Domain::System,
            title: "Initial constraint".to_owned(),
            rationale: "Locked".to_owned(),
            constraint_json: json!({"mass_kg": 1.2}),
            supersedes_decision_id: None,
        })
        .await
        .unwrap();
    assert_eq!(store.get_decision(dec.id).await.unwrap(), dec);

    let thread = store
        .create_thread(iter.id, Stage::Intake, Domain::System, "Intake Chat")
        .await
        .unwrap();
    let msg = store
        .append_message(NewMessage {
            thread_id: thread.id,
            role: MessageRole::User,
            content: "Build a 1.2kg sensor pod".to_owned(),
            model_id: None,
            token_usage: None,
            tool_calls_json: None,
        })
        .await
        .unwrap();

    let art = store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: iter.id,
            stage: Stage::Intake,
            domain: Domain::System,
            kind: ArtifactKind::IntakeSpec,
            logical_name: "intake.md".to_owned(),
            file_path: "system/intake.md".to_owned(),
            bytes: b"# Sensor Pod Spec".to_vec(),
            mime_type: Some("text/markdown".to_owned()),
            metadata_json: json!({}),
        })
        .await
        .unwrap();
    assert_eq!(store.get_artifact(art.id).await.unwrap(), art);

    let ver = store
        .record_verification(NewVerification {
            artifact_id: art.id,
            tier: CriticalityTier::Tier1Heuristic,
            status: VerificationStatus::Passed,
            metrics_json: json!({}),
            report_md: "OK".to_owned(),
        })
        .await
        .unwrap();
    assert_eq!(store.get_verification(ver.id).await.unwrap(), ver);

    // Even BEFORE freezing, decisions/messages/artifacts/verifications cannot be updated in-place
    for raw_sql in [
        format!("UPDATE decisions SET title = 'tamper' WHERE id = '{}'", dec.id),
        format!("DELETE FROM decisions WHERE id = '{}'", dec.id),
        format!("UPDATE messages SET content = 'tamper' WHERE id = '{}'", msg.id),
        format!("DELETE FROM messages WHERE id = '{}'", msg.id),
        format!("UPDATE artifacts SET logical_name = 'tamper' WHERE id = '{}'", art.id),
        format!("UPDATE verifications SET passed = 0 WHERE id = '{}'", ver.id),
        format!("DELETE FROM verifications WHERE id = '{}'", ver.id),
    ] {
        let err = sqlx::query(&raw_sql)
            .execute(store.pool())
            .await
            .unwrap_err();
        assert!(
            matches!(StoreError::from(err), StoreError::ImmutableViolation(_)),
            "expected ImmutableViolation for SQL: {raw_sql}"
        );
    }

    // Freeze the iteration and verify every write path into it is blocked
    let frozen = store.freeze_iteration(iter.id).await.unwrap();
    assert_eq!(frozen.status, IterationStatus::Frozen);
    assert!(frozen.frozen_at.is_some());

    assert!(matches!(
        store
            .commit_decision(NewDecision {
                iteration_id: iter.id,
                stage: Stage::Intake,
                domain: Domain::System,
                title: "Late decision".to_owned(),
                rationale: "Blocked".to_owned(),
                constraint_json: json!({}),
                supersedes_decision_id: None,
            })
            .await,
        Err(StoreError::ImmutableViolation(_))
    ));

    assert!(matches!(
        store
            .create_thread(iter.id, Stage::Intake, Domain::System, "Blocked thread")
            .await,
        Err(StoreError::ImmutableViolation(_))
    ));

    assert!(matches!(
        store.update_thread_status(thread.id, ThreadStatus::Archived).await,
        Err(StoreError::ImmutableViolation(_))
    ));

    assert!(matches!(
        store
            .append_message(NewMessage {
                thread_id: thread.id,
                role: MessageRole::User,
                content: "Blocked message".to_owned(),
                model_id: None,
                token_usage: None,
                tool_calls_json: None,
            })
            .await,
        Err(StoreError::ImmutableViolation(_))
    ));

    assert!(matches!(
        store
            .store_artifact_bytes(NewArtifactBytes {
                iteration_id: iter.id,
                stage: Stage::Intake,
                domain: Domain::System,
                kind: ArtifactKind::IntakeSpec,
                logical_name: "blocked.md".to_owned(),
                file_path: "system/blocked.md".to_owned(),
                bytes: b"blocked".to_vec(),
                mime_type: None,
                metadata_json: json!({}),
            })
            .await,
        Err(StoreError::ImmutableViolation(_))
    ));

    assert!(matches!(
        store
            .record_verification(NewVerification {
                artifact_id: art.id,
                tier: CriticalityTier::Tier1Heuristic,
                status: VerificationStatus::Passed,
                metrics_json: json!({}),
                report_md: "Blocked".to_owned(),
            })
            .await,
        Err(StoreError::ImmutableViolation(_))
    ));

    let iter_update_err = sqlx::query("UPDATE iterations SET version_tag = 'v9.9' WHERE id = ?1")
        .bind(iter.id.to_string())
        .execute(store.pool())
        .await
        .unwrap_err();
    assert!(matches!(
        StoreError::from(iter_update_err),
        StoreError::ImmutableViolation(_)
    ));
}

#[tokio::test]
async fn atomic_branch_iteration_reuses_cas_copies_prefix_verifications_and_diffs_ledger() {
    let temp = TempDir::new().unwrap();
    let cas_root = temp.path().join("cas");
    let store = HarnessStore::open(temp.path().join("branch.db"), &cas_root)
        .await
        .unwrap();

    let (project, v1_0) = store
        .create_project_with_root_iteration("Thermal Thruster", "Regen cooling", "v1.0")
        .await
        .unwrap();

    // Stage 0: commit draft decision, then supersede it with final d0, plus artifact a0 + verification v0
    let d0_draft = store
        .commit_decision(NewDecision {
            iteration_id: v1_0.id,
            stage: Stage::Intake,
            domain: Domain::System,
            title: "Thrust 500N draft".to_owned(),
            rationale: "Initial rough target".to_owned(),
            constraint_json: json!({"thrust_n": 500}),
            supersedes_decision_id: None,
        })
        .await
        .unwrap();
    let d0 = store
        .commit_decision(NewDecision {
            iteration_id: v1_0.id,
            stage: Stage::Intake,
            domain: Domain::System,
            title: "Thrust 750N locked".to_owned(),
            rationale: "Updated mission delta-v requirement".to_owned(),
            constraint_json: json!({"thrust_n": 750}),
            supersedes_decision_id: Some(d0_draft.id),
        })
        .await
        .unwrap();
    let a0 = store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: v1_0.id,
            stage: Stage::Intake,
            domain: Domain::System,
            kind: ArtifactKind::IntakeSpec,
            logical_name: "mission_intake.md".to_owned(),
            file_path: "system/mission_intake.md".to_owned(),
            bytes: b"# Mission Intake 750N".to_vec(),
            mime_type: None,
            metadata_json: json!({}),
        })
        .await
        .unwrap();
    let v0 = store
        .record_verification(NewVerification {
            artifact_id: a0.id,
            tier: CriticalityTier::Tier1Heuristic,
            status: VerificationStatus::Passed,
            metrics_json: json!({"completeness": 1.0}),
            report_md: "Stage 0 intake verified".to_owned(),
        })
        .await
        .unwrap();
    store.advance_iteration_stage(v1_0.id, &[]).await.unwrap();

    // Stage 1: d1 + a1 + v1
    let d1 = store
        .commit_decision(NewDecision {
            iteration_id: v1_0.id,
            stage: Stage::PriorArt,
            domain: Domain::System,
            title: "Coaxial pintle injector prior art".to_owned(),
            rationale: "Proven throttling stability".to_owned(),
            constraint_json: json!({"injector": "pintle"}),
            supersedes_decision_id: None,
        })
        .await
        .unwrap();
    let a1 = store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: v1_0.id,
            stage: Stage::PriorArt,
            domain: Domain::System,
            kind: ArtifactKind::PriorArtBrief,
            logical_name: "pintle_literature.md".to_owned(),
            file_path: "system/pintle_literature.md".to_owned(),
            bytes: b"# Pintle Injector Literature Review".to_vec(),
            mime_type: None,
            metadata_json: json!({}),
        })
        .await
        .unwrap();
    let v1 = store
        .record_verification(NewVerification {
            artifact_id: a1.id,
            tier: CriticalityTier::Tier1Heuristic,
            status: VerificationStatus::Warning,
            metrics_json: json!({"citation_count": 12}),
            report_md: "12 peer-reviewed citations verified".to_owned(),
        })
        .await
        .unwrap();
    store.advance_iteration_stage(v1_0.id, &[]).await.unwrap();

    // Stage 2: d2 + a2
    let d2 = store
        .commit_decision(NewDecision {
            iteration_id: v1_0.id,
            stage: Stage::Modifications,
            domain: Domain::Mechanical,
            title: "AlSi10Mg chamber material".to_owned(),
            rationale: "Low mass DMLS alloy".to_owned(),
            constraint_json: json!({"alloy": "AlSi10Mg"}),
            supersedes_decision_id: None,
        })
        .await
        .unwrap();
    let _a2 = store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: v1_0.id,
            stage: Stage::Modifications,
            domain: Domain::System,
            kind: ArtifactKind::TradeoffMatrix,
            logical_name: "chamber_tradeoffs.json".to_owned(),
            file_path: "system/chamber_tradeoffs.json".to_owned(),
            bytes: b"{\"selected\":\"AlSi10Mg\"}".to_vec(),
            mime_type: None,
            metadata_json: json!({}),
        })
        .await
        .unwrap();
    store.advance_iteration_stage(v1_0.id, &[]).await.unwrap();

    // Stage 3: d3 + a3
    let d3 = store
        .commit_decision(NewDecision {
            iteration_id: v1_0.id,
            stage: Stage::Feasibility,
            domain: Domain::System,
            title: "Assign Tier 2 CFD/FEA to regen channels".to_owned(),
            rationale: "High heat flux throat".to_owned(),
            constraint_json: json!({"chamber_cooling": "solver"}),
            supersedes_decision_id: None,
        })
        .await
        .unwrap();
    let _a3 = store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: v1_0.id,
            stage: Stage::Feasibility,
            domain: Domain::System,
            kind: ArtifactKind::FeasibilityReport,
            logical_name: "feasibility_v1.md".to_owned(),
            file_path: "system/feasibility_v1.md".to_owned(),
            bytes: b"# Feasibility Report v1.0".to_vec(),
            mime_type: None,
            metadata_json: json!({}),
        })
        .await
        .unwrap();

    let cas_files_before_branch = count_cas_blob_files(&cas_root).await;
    assert_eq!(cas_files_before_branch, 4);

    // Branch v1.1 from v1.0 at Stage 2 (Modifications) to switch chamber alloy to GRCop-42
    let v1_1 = store
        .branch_iteration(v1_0.id, Stage::Modifications, "v1.1")
        .await
        .unwrap();

    // Verify v1.0 is now Frozen and project points to v1.1
    let v1_0_after = store.get_iteration(v1_0.id).await.unwrap();
    assert_eq!(v1_0_after.status, IterationStatus::Frozen);
    assert!(v1_0_after.frozen_at.is_some());

    let updated_project = store.get_project(project.id).await.unwrap();
    assert_eq!(updated_project.active_iteration_id, Some(v1_1.id));
    assert_eq!(v1_1.current_stage, Stage::Modifications);
    assert_eq!(v1_1.branch_stage, Some(Stage::Modifications));
    assert_eq!(v1_1.parent_iteration_id, Some(v1_0.id));

    // Zero CAS file duplication on disk!
    assert_eq!(
        count_cas_blob_files(&cas_root).await,
        cas_files_before_branch
    );

    // Verify only active prefix decisions (d0, d1 — NOT d0_draft, NOT d2, NOT d3) were copied
    let v1_1_prefix_decisions = store.active_decisions_for_iteration(v1_1.id).await.unwrap();
    assert_eq!(v1_1_prefix_decisions.len(), 2);
    assert_eq!(v1_1_prefix_decisions[0].canonical_id(), d0.id);
    assert_eq!(v1_1_prefix_decisions[1].canonical_id(), d1.id);

    // Verify prefix artifacts (Stages 0 & 1) and their verifications were copied preserving BLAKE3 hashes
    let v1_1_artifacts = store
        .list_artifacts_for_iteration(v1_1.id, None)
        .await
        .unwrap();
    assert_eq!(v1_1_artifacts.len(), 2);
    assert_eq!(v1_1_artifacts[0].blake3_hash, a0.blake3_hash);
    assert_eq!(v1_1_artifacts[1].blake3_hash, a1.blake3_hash);

    let v1_1_verifications = store
        .list_verifications_for_iteration(v1_1.id, None)
        .await
        .unwrap();
    assert_eq!(v1_1_verifications.len(), 2);
    assert_eq!(
        v1_1_verifications[0].artifact_blake3_hash,
        v0.artifact_blake3_hash
    );
    assert_eq!(
        v1_1_verifications[1].artifact_blake3_hash,
        v1.artifact_blake3_hash
    );

    // Commit superseding Stage 2 decision + modified tradeoff artifact in v1.1
    let d2_new = store
        .commit_decision(NewDecision {
            iteration_id: v1_1.id,
            stage: Stage::Modifications,
            domain: Domain::Mechanical,
            title: "GRCop-42 copper-chrome-niobium chamber".to_owned(),
            rationale: "Higher thermal conductivity for throat heat flux".to_owned(),
            constraint_json: json!({"alloy": "GRCop-42"}),
            supersedes_decision_id: Some(d2.id),
        })
        .await
        .unwrap();

    let d2_coating = store
        .commit_decision(NewDecision {
            iteration_id: v1_1.id,
            stage: Stage::Modifications,
            domain: Domain::Mechanical,
            title: "NiCrAlY thermal barrier coating".to_owned(),
            rationale: "Reduces wall temperature by 110K".to_owned(),
            constraint_json: json!({"tbc": "NiCrAlY"}),
            supersedes_decision_id: None,
        })
        .await
        .unwrap();

    store
        .store_artifact_bytes(NewArtifactBytes {
            iteration_id: v1_1.id,
            stage: Stage::Modifications,
            domain: Domain::System,
            kind: ArtifactKind::TradeoffMatrix,
            logical_name: "chamber_tradeoffs.json".to_owned(),
            file_path: "system/chamber_tradeoffs.json".to_owned(),
            bytes: b"{\"selected\":\"GRCop-42\",\"tbc\":\"NiCrAlY\"}".to_vec(),
            mime_type: None,
            metadata_json: json!({}),
        })
        .await
        .unwrap();

    // Check active_decisions_at_stage(Stage::PriorArt) vs Stage::Modifications
    let active_at_s1 = store
        .active_decisions_at_stage(v1_1.id, Stage::PriorArt)
        .await
        .unwrap();
    assert_eq!(active_at_s1.len(), 2);
    let active_at_s2 = store
        .active_decisions_at_stage(v1_1.id, Stage::Modifications)
        .await
        .unwrap();
    assert_eq!(active_at_s2.len(), 4);

    // Check superseding chain resolution from both ends
    let chain_from_new = store.decision_superseding_chain(d2_new.id).await.unwrap();
    let chain_from_old = store.decision_superseding_chain(d2.id).await.unwrap();
    assert_eq!(chain_from_new.len(), 2);
    assert_eq!(chain_from_new[0].id, d2.id);
    assert_eq!(chain_from_new[1].id, d2_new.id);
    assert_eq!(chain_from_old, chain_from_new);

    // Also verify sibling branching (v1.2) from already-frozen parent v1.0 works cleanly
    let v1_2 = store
        .branch_iteration(v1_0.id, Stage::PriorArt, "v1.2")
        .await
        .unwrap();
    assert_eq!(v1_2.parent_iteration_id, Some(v1_0.id));
    assert_eq!(v1_2.current_stage, Stage::PriorArt);

    // Compute and serialize IterationDiff between v1.0 and v1.1
    let diff = store.diff_iterations(v1_0.id, v1_1.id).await.unwrap();
    assert_eq!(diff.branch_stage, Some(Stage::Modifications));
    assert_eq!(diff.decisions.unchanged_count, 2);
    assert_eq!(diff.decisions.superseded.len(), 1);
    assert_eq!(diff.decisions.superseded[0].previous.id, d2.id);
    assert_eq!(diff.decisions.superseded[0].replacement.id, d2_new.id);
    assert_eq!(diff.decisions.added.len(), 1);
    assert_eq!(diff.decisions.added[0].id, d2_coating.id);
    assert_eq!(diff.decisions.removed.len(), 1);
    assert_eq!(diff.decisions.removed[0].id, d3.id);

    assert_eq!(diff.artifacts.reused_count, 2);
    assert_eq!(diff.artifacts.modified.len(), 1);
    assert_eq!(diff.artifacts.removed.len(), 1); // Stage 3 feasibility_v1.md not yet regenerated in v1.1
    assert_eq!(diff.verifications.unchanged_count, 2);

    let serialized = serde_json::to_string_pretty(&diff).unwrap();
    let deserialized: IterationDiff = serde_json::from_str(&serialized).unwrap();
    assert_eq!(deserialized, diff);
}
