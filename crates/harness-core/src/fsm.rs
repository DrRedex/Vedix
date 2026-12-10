//! 7-stage Finite-State Machine (FSM) transition validator and branching rules.

use serde::{Deserialize, Serialize};

use crate::ids::IterationId;
use crate::models::{
    filter_active_decisions, Artifact, ArtifactKind, Decision, Domain, IntegrationWaiver,
    Iteration, IterationStatus, Stage, Verification, VerificationStatus,
};

/// Input snapshot passed to [`StageFsm::validate_advance`] to evaluate human gate invariants.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StageGateContext {
    /// Decisions committed in the iteration (or current stage). Superseded decisions are
    /// automatically filtered out before gate validation.
    pub stage_decisions: Vec<Decision>,
    /// Domains that must each have an active approval decision before leaving Stage 4.
    pub required_domains: Vec<Domain>,
    /// Artifacts registered in the current stage.
    pub stage_artifacts: Vec<Artifact>,
    /// Verifications relevant to the current stage gate (e.g., Stage 5 integration checks).
    pub stage_verifications: Vec<Verification>,
}

impl StageGateContext {
    /// Convenience constructor requiring all three Stage 4 specialist domains
    /// (`Mechanical`, `Pcb`, `Software`).
    #[must_use]
    pub fn with_all_specialist_domains() -> Self {
        Self {
            required_domains: Domain::SPECIALIST_DOMAINS.to_vec(),
            ..Self::default()
        }
    }
}

/// Validated outcome of a stage transition or edit request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionOutcome {
    /// Advance `Iteration::current_stage` to the next sequential stage.
    AdvanceTo(Stage),
    /// Stage 6 (`MasterPacket`) approved; transition iteration to `IterationStatus::Verified`.
    CompleteIteration,
    /// Mutation is permitted in-place within the currently active, unapproved stage.
    AllowInPlace(Stage),
    /// Upstream edit (or edit on a verified/frozen iteration) requires freezing and branching.
    RequiresBranch { branch_stage: Stage },
}

/// Gate validation and state transition errors returned by [`StageFsm`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum FsmError {
    #[error("iteration {0} is frozen and strictly immutable")]
    IterationFrozen(IterationId),
    #[error("iteration {0} is already verified; branch a new iteration to modify")]
    IterationAlreadyVerified(IterationId),
    #[error("invalid stage jump from {from:?} to {to:?}; stages must advance sequentially")]
    NonSequentialAdvance { from: Stage, to: Stage },
    #[error("cannot branch or edit at stage {requested:?} beyond reached stage {reached:?}")]
    BranchStageNotReached { requested: Stage, reached: Stage },
    #[error("stage {stage:?} gate requires at least one active (non-superseded) decision")]
    MissingGateDecision { stage: Stage },
    #[error("stage 4 gate missing active approval decision for required domain {domain:?}")]
    MissingDomainApproval { domain: Domain },
    #[error("stage 5 gate has {failed_count} unwaived failed verification(s)")]
    UnresolvedIntegrationFailures { failed_count: usize },
    #[error("stage 6 gate requires a master packet PDF artifact")]
    MissingMasterPacketArtifact,
}

/// Pure, deterministic validator for the 7-stage human-gated engineering pipeline.
pub struct StageFsm;

impl StageFsm {
    /// Validates advancing `iter` past `iter.current_stage`.
    ///
    /// - If `iter.current_stage` is `0..=5`, `target` may be `None` (infer next) or
    ///   `Some(next_stage)`; any non-sequential jump is rejected.
    /// - If `iter.current_stage` is `Stage::MasterPacket` (`6`), `target` must be `None`,
    ///   and passing validation yields [`TransitionOutcome::CompleteIteration`].
    /// - Superseded decisions (`supersedes_decision_id`) are filtered out prior to checking
    ///   gate approvals and Stage 5 structured waivers.
    pub fn validate_advance(
        iter: &Iteration,
        target: Option<Stage>,
        ctx: &StageGateContext,
    ) -> Result<TransitionOutcome, FsmError> {
        match iter.status {
            IterationStatus::Frozen => return Err(FsmError::IterationFrozen(iter.id)),
            IterationStatus::Verified => return Err(FsmError::IterationAlreadyVerified(iter.id)),
            IterationStatus::InProgress => {}
        }

        let current = iter.current_stage;
        let expected_next = current.next();

        match (expected_next, target) {
            (Some(next_stage), Some(requested)) if requested != next_stage => {
                return Err(FsmError::NonSequentialAdvance {
                    from: current,
                    to: requested,
                });
            }
            (None, Some(requested)) => {
                return Err(FsmError::NonSequentialAdvance {
                    from: current,
                    to: requested,
                });
            }
            _ => {}
        }

        // Filter out superseded decisions first so revoked/replaced decisions never satisfy gates.
        let active_stage_decisions: Vec<Decision> = filter_active_decisions(&ctx.stage_decisions)
            .into_iter()
            .filter(|d| d.stage == current)
            .collect();

        if active_stage_decisions.is_empty() {
            return Err(FsmError::MissingGateDecision { stage: current });
        }

        match current {
            Stage::DomainEngineering => {
                for &required_domain in &ctx.required_domains {
                    let has_domain_approval = active_stage_decisions
                        .iter()
                        .any(|d| d.domain == required_domain);
                    if !has_domain_approval {
                        return Err(FsmError::MissingDomainApproval {
                            domain: required_domain,
                        });
                    }
                }
            }
            Stage::IntegrationAudit => {
                let active_waivers: Vec<IntegrationWaiver> = active_stage_decisions
                    .iter()
                    .flat_map(Decision::valid_waivers)
                    .collect();

                let unwaived_failures = ctx
                    .stage_verifications
                    .iter()
                    .filter(|v| !v.passed || v.status == VerificationStatus::Failed)
                    .filter(|v| !active_waivers.iter().any(|w| w.covers_verification(v)))
                    .count();

                if unwaived_failures > 0 {
                    return Err(FsmError::UnresolvedIntegrationFailures {
                        failed_count: unwaived_failures,
                    });
                }
            }
            Stage::MasterPacket => {
                let has_packet_pdf = ctx
                    .stage_artifacts
                    .iter()
                    .any(|a| a.stage == Stage::MasterPacket && a.kind == ArtifactKind::PacketPdf);
                if !has_packet_pdf {
                    return Err(FsmError::MissingMasterPacketArtifact);
                }
            }
            Stage::Intake | Stage::PriorArt | Stage::Modifications | Stage::Feasibility => {}
        }

        match expected_next {
            Some(next_stage) => Ok(TransitionOutcome::AdvanceTo(next_stage)),
            None => Ok(TransitionOutcome::CompleteIteration),
        }
    }

    /// Evaluates whether modifying `edit_stage` on `iter` can proceed in-place or must
    /// freeze `iter` and spawn a branched iteration at `edit_stage`.
    pub fn evaluate_edit(
        iter: &Iteration,
        edit_stage: Stage,
    ) -> Result<TransitionOutcome, FsmError> {
        if edit_stage > iter.current_stage {
            return Err(FsmError::BranchStageNotReached {
                requested: edit_stage,
                reached: iter.current_stage,
            });
        }

        if !iter.status.is_mutable() || edit_stage < iter.current_stage {
            return Ok(TransitionOutcome::RequiresBranch {
                branch_stage: edit_stage,
            });
        }

        Ok(TransitionOutcome::AllowInPlace(edit_stage))
    }

    /// Validates that `parent` can be branched at `branch_stage`.
    ///
    /// Branching is allowed from `InProgress`, `Verified`, or already-`Frozen` iterations
    /// (enabling multiple sibling branches from a single frozen parent), provided `parent`
    /// actually reached `branch_stage`.
    pub fn validate_branch(parent: &Iteration, branch_stage: Stage) -> Result<(), FsmError> {
        if branch_stage > parent.current_stage {
            return Err(FsmError::BranchStageNotReached {
                requested: branch_stage,
                reached: parent.current_stage,
            });
        }
        Ok(())
    }
}
