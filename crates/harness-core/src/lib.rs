//! Core domain types, 7-stage human-gated FSM validator, structured Stage 5 waivers,
//! and deterministic iteration diffing for the local engineering harness.

pub mod context_assembler;
pub mod diff;
pub mod fsm;
pub mod ids;
pub mod models;
pub mod orchestrator;
pub mod prompt_registry;
pub mod stage4;
pub mod stage_schemas;

pub use context_assembler::{
    ApprovedUpstreamOutputs, AssembledStageContext, ContextAssembler, ContextAssemblerConfig,
    ContextAssemblyError, CurrentStageInput, StageContextInput,
};
pub use diff::{
    ArtifactChange, ArtifactDiff, DecisionLedgerDiff, DecisionSupersession, IterationDiff,
    IterationSnapshot, VerificationChange, VerificationDiff,
};
pub use fsm::{FsmError, StageFsm, StageGateContext, TransitionOutcome};
pub use ids::{
    ArtifactId, Blake3Hash, DecisionId, IdError, IterationId, MessageId, ProjectId, ThreadId,
    VerificationId,
};
pub use models::{
    filter_active_decisions, filter_active_decisions_at_stage, Artifact, ArtifactKind,
    CriticalityTier, Decision, Domain, IntegrationWaiver, Iteration, IterationStatus, Message,
    MessageRole, ModelParseError, Project, Stage, Thread, ThreadStatus, TokenUsage, Verification,
    VerificationStatus,
};
pub use orchestrator::{
    deduplicate_citations, stage_primary_prompt_key, OrchestratorError, StageArtifactWrite,
    StageDecisionWrite, StageGateOutcome, StageLlmPort, StageLlmRequest, StageLlmResponse,
    StageLlmTaskHint, StageMcpCall, StageMcpPort, StageMcpResult, StageMessageWrite,
    StageOrchestrator, StageOrchestratorConfig, StageRunResult, StageStorePort,
    StageVerificationWrite, DEFAULT_CAD_MCP_SERVER, DEFAULT_EDA_MCP_SERVER,
    DEFAULT_SEARCH_MCP_SERVER, DEFAULT_SW_MCP_SERVER,
};
pub use prompt_registry::{PromptKey, PromptRegistry, PromptRegistryError, PromptTemplate};
pub use stage4::{
    compile_and_ingest, CompileAndIngestOutcome, CompileAndIngestRequest, McpArtifactDescriptor,
    McpToolDiagnostic, McpToolErrorPayload, Stage4AttemptEvent, Stage4DomainResult,
    Stage4IcdResult, Stage4MechanicalOutput, Stage4PcbOutput, Stage4RepairOutput,
    Stage4SoftwareModule, Stage4SoftwareOutput, Stage4SoftwareSpec, MAX_STAGE4_REPAIR_RETRIES,
    NON_RETRYABLE_MCP_ERROR_CODES,
};
pub use stage_schemas::{
    extract_stage3_criticality_from_decisions, BudgetAllocation, CitationSourceKind,
    ComplexityLevel, ConceptEnvelopeEstimate, ConstraintCategory, CriterionScore,
    CriticalityMatrixEntry, CriticalityOverride, DesignConcept, ElectricalInterfaceSpec,
    FailureConsequence, FeasibilityVerdict, FunctionalRequirement, InitialIcd,
    MechanicalInterfaceSpec, NonFunctionalConstraint, NormalizedCitation, OpenQuestion,
    PriorArtComparisonRow, PriorArtDisposition, PriorArtKind, PriorArtSelection,
    RequirementPriority, SoftwareInterfaceSpec, Stage0GateApproval, Stage0IntakeOutput,
    Stage1GateApproval, Stage1PriorArtOutput, Stage1SearchPlan, Stage2GateApproval,
    Stage2TradeoffsOutput, Stage3FeasibilityOutput, Stage3GateApproval, StageGateApproval,
    SubsystemSpec, SystemBudgets, TargetBudget, TargetEnvelope, TaskCriticalityTier,
    TradeoffCriterion, TradeoffMatrixRow,
};

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone, Utc};
    use serde_json::json;

    use super::*;

    fn sample_hash(byte: u8) -> Blake3Hash {
        Blake3Hash::from_bytes([byte; 32])
    }

    fn make_iteration(stage: Stage, status: IterationStatus) -> Iteration {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
        Iteration {
            id: IterationId::new(),
            project_id: ProjectId::new(),
            parent_iteration_id: None,
            branch_stage: None,
            version_tag: "v1.0".to_owned(),
            current_stage: stage,
            status,
            created_at: now,
            frozen_at: (status == IterationStatus::Frozen).then_some(now),
        }
    }

    fn make_decision(
        iteration_id: IterationId,
        stage: Stage,
        domain: Domain,
        title: &str,
        constraint_json: serde_json::Value,
        supersedes_decision_id: Option<DecisionId>,
        offset_secs: i64,
    ) -> Decision {
        let base = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();
        Decision {
            id: DecisionId::new(),
            iteration_id,
            stage,
            domain,
            title: title.to_owned(),
            rationale: format!("Rationale for {title}"),
            constraint_json,
            supersedes_decision_id,
            origin_decision_id: None,
            committed_at: base + Duration::seconds(offset_secs),
        }
    }

    fn make_artifact(
        iteration_id: IterationId,
        stage: Stage,
        domain: Domain,
        kind: ArtifactKind,
        logical_name: &str,
        hash_byte: u8,
    ) -> Artifact {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 12, 5, 0).unwrap();
        Artifact {
            id: ArtifactId::new(),
            iteration_id,
            stage,
            domain,
            kind,
            logical_name: logical_name.to_owned(),
            blake3_hash: sample_hash(hash_byte),
            size_bytes: 1024,
            file_path: format!("{domain}/{logical_name}"),
            metadata_json: json!({}),
            origin_artifact_id: None,
            created_at: now,
        }
    }

    fn make_verification(
        artifact: &Artifact,
        tier: CriticalityTier,
        status: VerificationStatus,
    ) -> Verification {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 12, 10, 0).unwrap();
        Verification {
            id: VerificationId::new(),
            artifact_id: artifact.id,
            artifact_blake3_hash: artifact.blake3_hash.clone(),
            tier,
            status,
            passed: status.is_passing(),
            metrics_json: json!({"margin": 1.25}),
            report_md: "# Verification Report".to_owned(),
            executed_at: now,
        }
    }

    #[test]
    fn blake3_hash_and_artifact_kind_serde_roundtrip() {
        let upper = "A".repeat(64);
        let parsed = Blake3Hash::parse(&upper).expect("valid 64-char hex");
        assert_eq!(parsed.as_str(), "a".repeat(64));
        assert!(Blake3Hash::parse("short").is_err());
        assert!(Blake3Hash::parse("z".repeat(64)).is_err());

        let std_kind = ArtifactKind::PacketPdf;
        let std_json = serde_json::to_string(&std_kind).unwrap();
        assert_eq!(std_json, "\"packet_pdf\"");
        assert_eq!(
            serde_json::from_str::<ArtifactKind>(&std_json).unwrap(),
            ArtifactKind::PacketPdf
        );

        let custom_kind = ArtifactKind::Other("openfoam_mesh".to_owned());
        let custom_json = serde_json::to_string(&custom_kind).unwrap();
        assert_eq!(custom_json, "\"openfoam_mesh\"");
        assert_eq!(
            serde_json::from_str::<ArtifactKind>(&custom_json).unwrap(),
            custom_kind
        );
    }

    #[test]
    fn fsm_enforces_sequential_progression_across_all_seven_stages() {
        let mut iter = make_iteration(Stage::Intake, IterationStatus::InProgress);

        // Cannot skip Stage 0 -> Stage 2
        let d0 = make_decision(
            iter.id,
            Stage::Intake,
            Domain::System,
            "Confirm scope",
            json!({"budget_usd": 500}),
            None,
            1,
        );
        let ctx0 = StageGateContext {
            stage_decisions: vec![d0],
            ..Default::default()
        };
        assert_eq!(
            StageFsm::validate_advance(&iter, Some(Stage::Modifications), &ctx0),
            Err(FsmError::NonSequentialAdvance {
                from: Stage::Intake,
                to: Stage::Modifications,
            })
        );

        // Step cleanly 0 -> 1 -> 2 -> 3 -> 4
        for expected_next in [
            Stage::PriorArt,
            Stage::Modifications,
            Stage::Feasibility,
            Stage::DomainEngineering,
        ] {
            let decision = make_decision(
                iter.id,
                iter.current_stage,
                Domain::System,
                "Gate approval",
                json!({}),
                None,
                1,
            );
            let ctx = StageGateContext {
                stage_decisions: vec![decision],
                ..Default::default()
            };
            let outcome = StageFsm::validate_advance(&iter, None, &ctx).unwrap();
            assert_eq!(outcome, TransitionOutcome::AdvanceTo(expected_next));
            iter.current_stage = expected_next;
        }

        // Stage 4: require Mechanical, Pcb, Software approvals
        let mech_dec = make_decision(
            iter.id,
            Stage::DomainEngineering,
            Domain::Mechanical,
            "Approve CAD",
            json!({}),
            None,
            1,
        );
        let pcb_dec = make_decision(
            iter.id,
            Stage::DomainEngineering,
            Domain::Pcb,
            "Approve PCB",
            json!({}),
            None,
            2,
        );
        let mut ctx4 = StageGateContext::with_all_specialist_domains();
        ctx4.stage_decisions = vec![mech_dec, pcb_dec];
        assert_eq!(
            StageFsm::validate_advance(&iter, None, &ctx4),
            Err(FsmError::MissingDomainApproval {
                domain: Domain::Software
            })
        );
        ctx4.stage_decisions.push(make_decision(
            iter.id,
            Stage::DomainEngineering,
            Domain::Software,
            "Approve Firmware ICD",
            json!({}),
            None,
            3,
        ));
        assert_eq!(
            StageFsm::validate_advance(&iter, None, &ctx4).unwrap(),
            TransitionOutcome::AdvanceTo(Stage::IntegrationAudit)
        );
        iter.current_stage = Stage::IntegrationAudit;

        // Stage 5 -> Stage 6 (with passing verification)
        let art5 = make_artifact(
            iter.id,
            Stage::IntegrationAudit,
            Domain::System,
            ArtifactKind::IntegrationReport,
            "fit_audit.md",
            0x55,
        );
        let ver5 = make_verification(
            &art5,
            CriticalityTier::Tier3Integration,
            VerificationStatus::Passed,
        );
        let ctx5 = StageGateContext {
            stage_decisions: vec![make_decision(
                iter.id,
                Stage::IntegrationAudit,
                Domain::System,
                "Approve integration audit",
                json!({}),
                None,
                1,
            )],
            stage_verifications: vec![ver5],
            ..Default::default()
        };
        assert_eq!(
            StageFsm::validate_advance(&iter, None, &ctx5).unwrap(),
            TransitionOutcome::AdvanceTo(Stage::MasterPacket)
        );
        iter.current_stage = Stage::MasterPacket;

        // Stage 6 requires PacketPdf artifact
        let mut ctx6 = StageGateContext {
            stage_decisions: vec![make_decision(
                iter.id,
                Stage::MasterPacket,
                Domain::System,
                "Final packet sign-off",
                json!({}),
                None,
                1,
            )],
            ..Default::default()
        };
        assert_eq!(
            StageFsm::validate_advance(&iter, None, &ctx6),
            Err(FsmError::MissingMasterPacketArtifact)
        );
        ctx6.stage_artifacts.push(make_artifact(
            iter.id,
            Stage::MasterPacket,
            Domain::System,
            ArtifactKind::PacketPdf,
            "master_packet.pdf",
            0x66,
        ));
        assert_eq!(
            StageFsm::validate_advance(&iter, None, &ctx6).unwrap(),
            TransitionOutcome::CompleteIteration
        );
    }

    #[test]
    fn stage5_requires_structured_waiver_and_ignores_superseded_waivers() {
        let iter = make_iteration(Stage::IntegrationAudit, IterationStatus::InProgress);
        let pcb_art = make_artifact(
            iter.id,
            Stage::DomainEngineering,
            Domain::Pcb,
            ArtifactKind::KicadPcb,
            "controller.kicad_pcb",
            0x11,
        );
        let failed_ver = make_verification(
            &pcb_art,
            CriticalityTier::Tier3Integration,
            VerificationStatus::Failed,
        );

        // 1. Boolean `"waiver": true` or empty reason is rejected
        let malformed_dec = make_decision(
            iter.id,
            Stage::IntegrationAudit,
            Domain::System,
            "Malformed waiver",
            json!({
                "waiver": {
                    "target_verification_id": failed_ver.id,
                    "reason": "   "
                }
            }),
            None,
            1,
        );
        let ctx_malformed = StageGateContext {
            stage_decisions: vec![malformed_dec],
            stage_verifications: vec![failed_ver.clone()],
            ..Default::default()
        };
        assert_eq!(
            StageFsm::validate_advance(&iter, None, &ctx_malformed),
            Err(FsmError::UnresolvedIntegrationFailures { failed_count: 1 })
        );

        // 2. Valid structured waiver targeting `failed_ver.id` passes
        let valid_waiver = IntegrationWaiver::for_verification(
            failed_ver.id,
            "Connector clearance manually verified with 0.4mm shim tolerance",
        );
        let waiver_dec = make_decision(
            iter.id,
            Stage::IntegrationAudit,
            Domain::System,
            "Waive connector clearance check",
            valid_waiver.to_constraint_json(),
            None,
            2,
        );
        let ctx_valid = StageGateContext {
            stage_decisions: vec![waiver_dec.clone()],
            stage_verifications: vec![failed_ver.clone()],
            ..Default::default()
        };
        assert_eq!(
            StageFsm::validate_advance(&iter, None, &ctx_valid).unwrap(),
            TransitionOutcome::AdvanceTo(Stage::MasterPacket)
        );

        // 3. Superseding `waiver_dec` with a decision without the waiver revokes it!
        let revoking_dec = make_decision(
            iter.id,
            Stage::IntegrationAudit,
            Domain::System,
            "Revoke waiver pending enclosure resize",
            json!({"action": "revoke_waiver"}),
            Some(waiver_dec.id),
            3,
        );
        let ctx_revoked = StageGateContext {
            stage_decisions: vec![waiver_dec, revoking_dec],
            stage_verifications: vec![failed_ver],
            ..Default::default()
        };
        assert_eq!(
            StageFsm::validate_advance(&iter, None, &ctx_revoked),
            Err(FsmError::UnresolvedIntegrationFailures { failed_count: 1 })
        );
    }

    #[test]
    fn fsm_evaluate_edit_requires_branch_for_upstream_or_frozen_stages() {
        let mut iter = make_iteration(Stage::DomainEngineering, IterationStatus::InProgress);
        assert_eq!(
            StageFsm::evaluate_edit(&iter, Stage::DomainEngineering).unwrap(),
            TransitionOutcome::AllowInPlace(Stage::DomainEngineering)
        );
        assert_eq!(
            StageFsm::evaluate_edit(&iter, Stage::Modifications).unwrap(),
            TransitionOutcome::RequiresBranch {
                branch_stage: Stage::Modifications
            }
        );
        assert_eq!(
            StageFsm::evaluate_edit(&iter, Stage::MasterPacket),
            Err(FsmError::BranchStageNotReached {
                requested: Stage::MasterPacket,
                reached: Stage::DomainEngineering,
            })
        );

        iter.status = IterationStatus::Frozen;
        iter.frozen_at = Some(iter.created_at);
        assert_eq!(
            StageFsm::evaluate_edit(&iter, Stage::DomainEngineering).unwrap(),
            TransitionOutcome::RequiresBranch {
                branch_stage: Stage::DomainEngineering
            }
        );
    }

    #[test]
    fn iteration_diff_filters_superseded_decisions_and_tracks_lineage() {
        let base_iter = make_iteration(Stage::Feasibility, IterationStatus::Frozen);
        let mut target_iter = make_iteration(Stage::Feasibility, IterationStatus::InProgress);
        target_iter.project_id = base_iter.project_id;
        target_iter.parent_iteration_id = Some(base_iter.id);
        target_iter.branch_stage = Some(Stage::Modifications);
        target_iter.version_tag = "v1.1".to_owned();

        // Base decisions: Stage 0 (d0), Stage 1 (d1), Stage 2 (d2), Stage 3 (d3)
        let d0 = make_decision(
            base_iter.id,
            Stage::Intake,
            Domain::System,
            "Drone payload 2kg",
            json!({"payload_kg": 2.0}),
            None,
            1,
        );
        let d1 = make_decision(
            base_iter.id,
            Stage::PriorArt,
            Domain::System,
            "Quadrotor baseline",
            json!({}),
            None,
            2,
        );
        let d2 = make_decision(
            base_iter.id,
            Stage::Modifications,
            Domain::System,
            "LiPo 4S battery",
            json!({"chemistry": "LiPo", "cells": 4}),
            None,
            3,
        );
        let d3 = make_decision(
            base_iter.id,
            Stage::Feasibility,
            Domain::System,
            "15 min hover endurance",
            json!({"endurance_min": 15}),
            None,
            4,
        );

        // Target prefix copies for Stage 0 & Stage 1
        let mut d0_copy = d0.clone();
        d0_copy.id = DecisionId::new();
        d0_copy.iteration_id = target_iter.id;
        d0_copy.origin_decision_id = Some(d0.id);

        let mut d1_copy = d1.clone();
        d1_copy.id = DecisionId::new();
        d1_copy.iteration_id = target_iter.id;
        d1_copy.origin_decision_id = Some(d1.id);

        // Multi-hop supersession at Stage 2 in target: d2 -> d2_draft -> d2_final
        let d2_draft = make_decision(
            target_iter.id,
            Stage::Modifications,
            Domain::System,
            "Li-Ion 6S draft",
            json!({"chemistry": "Li-Ion", "cells": 6}),
            Some(d2.id),
            10,
        );
        let d2_final = make_decision(
            target_iter.id,
            Stage::Modifications,
            Domain::System,
            "LiFePO4 6S high-cycle pack",
            json!({"chemistry": "LiFePO4", "cells": 6}),
            Some(d2_draft.id),
            11,
        );
        let d2_added = make_decision(
            target_iter.id,
            Stage::Modifications,
            Domain::Mechanical,
            "Carbon-fiber battery tray",
            json!({"material": "CF"}),
            None,
            12,
        );

        // Artifacts & verifications
        let a1_base = make_artifact(
            base_iter.id,
            Stage::PriorArt,
            Domain::System,
            ArtifactKind::PriorArtBrief,
            "sota.md",
            0xAA,
        );
        let mut a1_target = a1_base.clone();
        a1_target.id = ArtifactId::new();
        a1_target.iteration_id = target_iter.id;
        a1_target.origin_artifact_id = Some(a1_base.id);

        let a2_base = make_artifact(
            base_iter.id,
            Stage::Modifications,
            Domain::System,
            ArtifactKind::TradeoffMatrix,
            "tradeoffs.json",
            0xBB,
        );
        let a2_target = make_artifact(
            target_iter.id,
            Stage::Modifications,
            Domain::System,
            ArtifactKind::TradeoffMatrix,
            "tradeoffs.json",
            0xCC,
        );

        let v_base = make_verification(
            &a2_base,
            CriticalityTier::Tier1Heuristic,
            VerificationStatus::Failed,
        );
        let v_target = make_verification(
            &a2_target,
            CriticalityTier::Tier1Heuristic,
            VerificationStatus::Passed,
        );

        let base_snap = IterationSnapshot {
            iteration: base_iter,
            decisions: vec![d0, d1, d2.clone(), d3.clone()],
            artifacts: vec![a1_base, a2_base],
            verifications: vec![v_base],
        };
        let target_snap = IterationSnapshot {
            iteration: target_iter,
            decisions: vec![d0_copy, d1_copy, d2_draft, d2_final.clone(), d2_added.clone()],
            artifacts: vec![a1_target, a2_target],
            verifications: vec![v_target],
        };

        let diff = IterationDiff::compute(&base_snap, &target_snap);
        assert_eq!(diff.branch_stage, Some(Stage::Modifications));
        assert_eq!(diff.decisions.unchanged_count, 2);
        assert_eq!(diff.decisions.superseded.len(), 1);
        assert_eq!(diff.decisions.superseded[0].previous.id, d2.id);
        assert_eq!(diff.decisions.superseded[0].replacement.id, d2_final.id);
        assert_eq!(diff.decisions.added, vec![d2_added]);
        assert_eq!(diff.decisions.removed, vec![d3]);

        assert_eq!(diff.artifacts.reused_count, 1);
        assert_eq!(diff.artifacts.modified.len(), 1);
        assert_eq!(diff.verifications.fixes.len(), 1);
        assert!(diff.verifications.regressions.is_empty());
    }
}
