//! Stage 5 semantic audit, deterministic routing, and human engineering-waiver application.
//!
//! Deterministic findings are authoritative. The cloud LLM can add semantic findings, but Rust
//! computes `overall_status` and routing, so no LLM response can upgrade a failed geometry or
//! electrical check.

use harness_core::{
    filter_active_decisions, ArtifactId, ArtifactKind, Blake3Hash, CriticalityTier, Decision,
    DecisionId, Domain, IntegrationWaiver, IterationId, PromptKey, PromptRegistry, Stage,
    StageDecisionWrite, StageLlmPort, StageLlmRequest, StageLlmResponse, StageLlmTaskHint,
    StageStorePort, StageVerificationWrite, ThreadId, VerificationId, VerificationStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::deterministic::{
    max_status, run_deterministic_stage5_checks, DeterministicCheckFinding,
    Stage5DeterministicInput,
};
use super::CrossDomainIcdV2;
use crate::error::VerifyError;
use crate::tier1::MeshInput;

/// Inputs required to run the Stage 5 cross-domain integration audit.
#[derive(Debug, Clone)]
pub struct Stage5AuditInput {
    pub iteration_id: IterationId,
    pub thread_id: ThreadId,
    /// Typed ICD; `icd_json` can be supplied instead when callers already hold raw JSON.
    pub icd: CrossDomainIcdV2,
    pub icd_json: Option<Value>,
    /// `.kicad_pcb` source text. `kicad_pcb_bytes` is used when this is empty.
    pub kicad_pcb_source: String,
    pub kicad_pcb_bytes: Vec<u8>,
    pub repo_scaffold_zip_bytes: Option<Vec<u8>>,
    pub enclosure_mesh: Option<MeshInput>,
    pub enclosure_cad_mesh: Option<MeshInput>,
    pub decisions: Vec<Decision>,
    pub target_artifact_id: ArtifactId,
    pub target_artifact_blake3_hash: Blake3Hash,
    pub report_logical_name: Option<String>,
}

impl Default for Stage5AuditInput {
    fn default() -> Self {
        Self {
            iteration_id: IterationId::new(),
            thread_id: ThreadId::new(),
            icd: CrossDomainIcdV2::default(),
            icd_json: None,
            kicad_pcb_source: String::new(),
            kicad_pcb_bytes: Vec::new(),
            repo_scaffold_zip_bytes: None,
            enclosure_mesh: None,
            enclosure_cad_mesh: None,
            decisions: Vec::new(),
            target_artifact_id: ArtifactId::new(),
            target_artifact_blake3_hash: Blake3Hash::from_bytes([0_u8; 32]),
            report_logical_name: None,
        }
    }
}

/// Semantic finding emitted by the cloud integration grader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticAuditFinding {
    pub finding_id: String,
    pub owning_domain: Domain,
    pub severity: VerificationStatus,
    pub summary: String,
    pub recommended_action: String,
    #[serde(default)]
    pub decision_id: Option<String>,
}

/// Human-approved engineering waiver attached to one or more blocking Stage 5 findings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaiverRecord {
    pub engineer_rationale: String,
    pub approved_by: String,
    pub finding_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_verification_id: Option<VerificationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_artifact_id: Option<ArtifactId>,
}

impl WaiverRecord {
    /// Validates that a human waiver has an approver, rationale, findings, and at least one target.
    pub fn validate(&self) -> Result<(), VerifyError> {
        if self.engineer_rationale.trim().is_empty() {
            return Err(VerifyError::InvalidWaiver(
                "`engineer_rationale` must be non-empty".to_owned(),
            ));
        }
        if self.approved_by.trim().is_empty() {
            return Err(VerifyError::InvalidWaiver(
                "`approved_by` must be non-empty".to_owned(),
            ));
        }
        if self.finding_ids.is_empty()
            || self.finding_ids.iter().any(|finding| finding.trim().is_empty())
        {
            return Err(VerifyError::InvalidWaiver(
                "`finding_ids` must contain at least one non-empty finding id".to_owned(),
            ));
        }
        if self.target_verification_id.is_none() && self.target_artifact_id.is_none() {
            return Err(VerifyError::InvalidWaiver(
                "a waiver must target a verification_id or artifact_id".to_owned(),
            ));
        }
        Ok(())
    }

    /// Converts this human record into the exact [`harness_core::IntegrationWaiver`] payload.
    #[must_use]
    pub fn to_integration_waiver(&self) -> IntegrationWaiver {
        IntegrationWaiver {
            target_verification_id: self.target_verification_id,
            target_artifact_id: self.target_artifact_id,
            reason: self.engineer_rationale.clone(),
        }
    }
}

/// Deterministic Stage 5 routing decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Stage5RoutingAction {
    AdvanceToMasterPacket,
    RouteBackToStage4 {
        target_domain: Domain,
        blocking_finding_ids: Vec<String>,
        repair_brief_md: String,
    },
    CommitEngineeringWaiver {
        waiver: WaiverRecord,
    },
}

/// Structured outcome of applying a Stage 5 routing action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage5ActionOutcome {
    AdvancedToMasterPacket,
    RoutedBackToStage4 {
        target_domain: Domain,
        blocking_finding_ids: Vec<String>,
    },
    WaiverCommitted {
        decision_id: DecisionId,
    },
}

/// Complete Stage 5 audit report.
#[derive(Debug, Clone)]
pub struct Stage5AuditReport {
    pub iteration_id: IterationId,
    pub overall_status: VerificationStatus,
    pub deterministic_findings: Vec<DeterministicCheckFinding>,
    pub semantic_findings: Vec<SemanticAuditFinding>,
    pub suggested_actions: Vec<Stage5RoutingAction>,
    pub audit_summary_md: String,
    pub verification_ids: Vec<VerificationId>,
    pub report_artifact_id: Option<ArtifactId>,
}

#[derive(Debug, Deserialize)]
struct SemanticAuditOutput {
    semantic_findings: Vec<SemanticAuditFinding>,
    #[serde(default)]
    #[allow(dead_code)]
    suggested_routing: Value,
    audit_summary_md: String,
}

/// Runs deterministic checks, the semantic cloud audit, and deterministic routing/persistence.
pub async fn run_stage5_integration_audit(
    input: Stage5AuditInput,
    llm: &dyn StageLlmPort,
    store: Option<&dyn StageStorePort>,
    prompt_registry: &PromptRegistry,
    cancel: CancellationToken,
) -> Result<Stage5AuditReport, VerifyError> {
    let icd = match &input.icd_json {
        Some(value) => serde_json::from_value::<CrossDomainIcdV2>(value.clone())
            .map_err(|err| VerifyError::IcdParse(format!("invalid CrossDomainIcdV2: {err}")))?,
        None => input.icd.clone(),
    };
    let kicad_pcb_source = if input.kicad_pcb_source.trim().is_empty() {
        String::from_utf8_lossy(&input.kicad_pcb_bytes).into_owned()
    } else {
        input.kicad_pcb_source.clone()
    };
    let enclosure_mesh = input
        .enclosure_cad_mesh
        .clone()
        .or_else(|| input.enclosure_mesh.clone());

    let deterministic_input = Stage5DeterministicInput {
        icd: icd.clone(),
        kicad_pcb_source,
        repo_scaffold_zip_bytes: input.repo_scaffold_zip_bytes.clone(),
        enclosure_mesh,
    };
    let deterministic_findings =
        run_deterministic_stage5_checks(deterministic_input, cancel.clone()).await?;
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }

    let active_decisions = filter_active_decisions(&input.decisions);
    let template = prompt_registry
        .get(PromptKey::Stage5IntegrationGrader)
        .map_err(|err| VerifyError::LlmAuditFailed(err.to_string()))?;

    // Only active decisions are sent. Their `supersedes_decision_id` back-reference is stripped
    // so superseded decision ids/titles can never enter the semantic audit prompt.
    let mut active_json_value = serde_json::to_value(&active_decisions)
        .map_err(|err| VerifyError::LlmAuditFailed(err.to_string()))?;
    if let Some(entries) = active_json_value.as_array_mut() {
        for entry in entries {
            if let Some(object) = entry.as_object_mut() {
                let _ = object.remove("supersedes_decision_id");
            }
        }
    }
    let active_json = serde_json::to_string_pretty(&active_json_value)
        .map_err(|err| VerifyError::LlmAuditFailed(err.to_string()))?;
    let icd_json = serde_json::to_string_pretty(&icd)
        .map_err(|err| VerifyError::LlmAuditFailed(err.to_string()))?;
    let deterministic_json = serde_json::to_string_pretty(&deterministic_findings)
        .map_err(|err| VerifyError::LlmAuditFailed(err.to_string()))?;
    let user_prompt = format!(
        "<ACTIVE_DECISION_LEDGER>\n{active_json}\n</ACTIVE_DECISION_LEDGER>\n\
         <CROSS_DOMAIN_ICD_V2>\n{icd_json}\n</CROSS_DOMAIN_ICD_V2>\n\
         <DETERMINISTIC_CHECK_SUMMARY>\n{deterministic_json}\n</DETERMINISTIC_CHECK_SUMMARY>\n\
         Audit the Stage 4 deliverables for semantic consistency with the active decisions. \
         Deterministic findings are authoritative and may never be overridden."
    );
    let request = StageLlmRequest {
        iteration_id: input.iteration_id,
        thread_id: input.thread_id,
        stage: Stage::IntegrationAudit,
        domain: Domain::System,
        task_hint: StageLlmTaskHint::IntegrationGrading,
        system_prompt: template.system_prompt.clone(),
        user_prompt,
        schema_name: template.schema_name.clone(),
        output_schema: template.output_schema.clone(),
    };

    let response: StageLlmResponse = match llm
        .complete_structured_json(request, cancel.clone())
        .await
    {
        Ok(response) => response,
        Err(err) if cancel.is_cancelled() => {
            let _ = err;
            return Err(VerifyError::Cancelled);
        }
        Err(err) => return Err(VerifyError::LlmAuditFailed(err.to_string())),
    };
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }
    prompt_registry
        .validate_value(PromptKey::Stage5IntegrationGrader, &response.value)
        .map_err(|err| VerifyError::LlmAuditFailed(err.to_string()))?;
    let semantic_output: SemanticAuditOutput =
        serde_json::from_value(response.value).map_err(|err| {
            VerifyError::LlmAuditFailed(format!("invalid Stage 5 grader JSON: {err}"))
        })?;
    if semantic_output.audit_summary_md.trim().is_empty() {
        return Err(VerifyError::LlmAuditFailed(
            "audit_summary_md must be non-empty".to_owned(),
        ));
    }

    let mut overall_status = VerificationStatus::Passed;
    for finding in &deterministic_findings {
        overall_status = max_status(overall_status, finding.status);
    }
    for finding in &semantic_output.semantic_findings {
        overall_status = max_status(overall_status, finding.severity);
    }

    let suggested_actions = build_suggested_actions(
        overall_status,
        &deterministic_findings,
        &semantic_output.semantic_findings,
    );
    let audit_summary_md = format!(
        "{}\n\nDeterministic checks are authoritative and were not altered by the semantic grader. \
         Overall Stage 5 status: {}.",
        semantic_output.audit_summary_md.trim(),
        status_label(overall_status)
    );

    let report_markdown = render_integration_report(
        input.iteration_id,
        overall_status,
        &deterministic_findings,
        &semantic_output.semantic_findings,
        &suggested_actions,
        &audit_summary_md,
    );

    let mut verification_ids = Vec::new();
    let mut report_artifact_id = None;
    if let Some(store) = store {
        let logical_name = input
            .report_logical_name
            .clone()
            .unwrap_or_else(|| "stage5_integration_report.md".to_owned());
        let report = store
            .store_artifact_bytes(harness_core::StageArtifactWrite {
                iteration_id: input.iteration_id,
                stage: Stage::IntegrationAudit,
                domain: Domain::System,
                kind: ArtifactKind::IntegrationReport,
                logical_name: logical_name.clone(),
                file_path: format!("stage5/{logical_name}"),
                bytes: report_markdown.into_bytes(),
                mime_type: Some("text/markdown".to_owned()),
                metadata_json: json!({
                    "overall_status": overall_status,
                    "iteration_id": input.iteration_id.to_string(),
                    "target_artifact_id": input.target_artifact_id.to_string(),
                    "target_artifact_blake3_hash": input.target_artifact_blake3_hash,
                    "deterministic_check_count": deterministic_findings.len(),
                    "semantic_finding_count": semantic_output.semantic_findings.len(),
                }),
            })
            .await
            .map_err(|err| VerifyError::Store(err.to_string()))?;
        report_artifact_id = Some(report.id);

        for finding in &deterministic_findings {
            let write = StageVerificationWrite {
                artifact_id: input.target_artifact_id,
                tier: CriticalityTier::Tier3Integration,
                status: finding.status,
                metrics_json: json!({
                    "check_id": finding.check_id,
                    "measured_si_or_mm": finding.measured_si_or_mm,
                    "limit_si_or_mm": finding.limit_si_or_mm,
                    "unit": finding.unit,
                    "evidence": finding.evidence_json,
                }),
                report_md: format!("### {}\n\n{}\n", finding.check_id, finding.message),
            };
            let verification = store
                .record_verification(write)
                .await
                .map_err(|err| VerifyError::Store(err.to_string()))?;
            verification_ids.push(verification.id);
        }
    }

    Ok(Stage5AuditReport {
        iteration_id: input.iteration_id,
        overall_status,
        deterministic_findings,
        semantic_findings: semantic_output.semantic_findings,
        suggested_actions,
        audit_summary_md,
        verification_ids,
        report_artifact_id,
    })
}

/// Applies a waiver or routing action without mutating frozen iteration state.
pub async fn apply_stage5_action(
    iteration_id: IterationId,
    action: Stage5RoutingAction,
    store: &dyn StageStorePort,
) -> Result<Stage5ActionOutcome, VerifyError> {
    match action {
        Stage5RoutingAction::CommitEngineeringWaiver { waiver } => {
            waiver.validate()?;
            let integration_waiver = waiver.to_integration_waiver();
            let decision = store
                .commit_decision(StageDecisionWrite {
                    iteration_id,
                    stage: Stage::IntegrationAudit,
                    domain: Domain::System,
                    title: format!(
                        "Stage 5 engineering waiver approved by {}",
                        waiver.approved_by.trim()
                    ),
                    rationale: format!(
                        "{}\n\nWaived finding ids: {}",
                        waiver.engineer_rationale.trim(),
                        waiver.finding_ids.join(", ")
                    ),
                    constraint_json: integration_waiver.to_constraint_json(),
                    supersedes_decision_id: None,
                })
                .await
                .map_err(|err| VerifyError::Store(err.to_string()))?;
            Ok(Stage5ActionOutcome::WaiverCommitted {
                decision_id: decision.id,
            })
        }
        Stage5RoutingAction::RouteBackToStage4 {
            target_domain,
            blocking_finding_ids,
            ..
        } => Ok(Stage5ActionOutcome::RoutedBackToStage4 {
            target_domain,
            blocking_finding_ids,
        }),
        Stage5RoutingAction::AdvanceToMasterPacket => {
            Ok(Stage5ActionOutcome::AdvancedToMasterPacket)
        }
    }
}

fn build_suggested_actions(
    overall_status: VerificationStatus,
    deterministic_findings: &[DeterministicCheckFinding],
    semantic_findings: &[SemanticAuditFinding],
) -> Vec<Stage5RoutingAction> {
    let mut blocking: Vec<(Domain, Vec<String>)> = Vec::new();
    for finding in deterministic_findings {
        if finding.status == VerificationStatus::Failed {
            push_blocking(&mut blocking, finding.owning_domain, &finding.check_id);
        }
    }
    for finding in semantic_findings {
        if finding.severity == VerificationStatus::Failed {
            push_blocking(&mut blocking, finding.owning_domain, &finding.finding_id);
        }
    }

    if blocking.is_empty() {
        if overall_status == VerificationStatus::Failed {
            // Defensive: a Failed status without an enumerated failed finding must not advance.
            return Vec::new();
        }
        return vec![Stage5RoutingAction::AdvanceToMasterPacket];
    }

    blocking
        .into_iter()
        .map(|(target_domain, blocking_finding_ids)| {
            let repair_brief_md = format!(
                "Stage 4 rework required for `{}`: resolve blocking Stage 5 findings {}.",
                target_domain.as_str(),
                blocking_finding_ids.join(", ")
            );
            Stage5RoutingAction::RouteBackToStage4 {
                target_domain,
                blocking_finding_ids,
                repair_brief_md,
            }
        })
        .collect()
}

fn push_blocking(blocking: &mut Vec<(Domain, Vec<String>)>, domain: Domain, finding_id: &str) {
    if let Some((_, ids)) = blocking.iter_mut().find(|(current, _)| *current == domain) {
        ids.push(finding_id.to_owned());
    } else {
        blocking.push((domain, vec![finding_id.to_owned()]));
    }
}

fn render_integration_report(
    iteration_id: IterationId,
    overall_status: VerificationStatus,
    deterministic_findings: &[DeterministicCheckFinding],
    semantic_findings: &[SemanticAuditFinding],
    actions: &[Stage5RoutingAction],
    audit_summary_md: &str,
) -> String {
    let mut report = String::new();
    report.push_str("# Stage 5 Cross-Domain Integration Audit\n\n");
    report.push_str(&format!("- Iteration: `{iteration_id}`\n"));
    report.push_str(&format!("- Overall status: **{}**\n\n", status_label(overall_status)));
    report.push_str(audit_summary_md);
    report.push_str("\n\n## Deterministic checks\n\n");
    for finding in deterministic_findings {
        report.push_str(&format!(
            "- `{}` — **{}** ({} {} vs limit {} {}): {}\n",
            finding.check_id,
            status_label(finding.status),
            finding.measured_si_or_mm,
            finding.unit,
            finding.limit_si_or_mm,
            finding.unit,
            finding.message
        ));
    }
    report.push_str("\n## Semantic findings\n\n");
    if semantic_findings.is_empty() {
        report.push_str("- None\n");
    } else {
        for finding in semantic_findings {
            report.push_str(&format!(
                "- `{}` — **{}** ({}): {}\n",
                finding.finding_id,
                status_label(finding.severity),
                finding.owning_domain.as_str(),
                finding.summary
            ));
        }
    }
    report.push_str("\n## Suggested routing\n\n");
    if actions.is_empty() {
        report.push_str("- No automatic route emitted; human review required.\n");
    } else {
        for action in actions {
            match action {
                Stage5RoutingAction::AdvanceToMasterPacket => {
                    report.push_str("- Advance to Master Packet.\n");
                }
                Stage5RoutingAction::RouteBackToStage4 {
                    target_domain,
                    blocking_finding_ids,
                    repair_brief_md,
                } => {
                    report.push_str(&format!(
                        "- Route back to Stage 4 domain `{}` for findings {}: {}\n",
                        target_domain.as_str(),
                        blocking_finding_ids.join(", "),
                        repair_brief_md
                    ));
                }
                Stage5RoutingAction::CommitEngineeringWaiver { waiver } => {
                    report.push_str(&format!(
                        "- Commit waiver approved by {} for findings {}.\n",
                        waiver.approved_by,
                        waiver.finding_ids.join(", ")
                    ));
                }
            }
        }
    }
    report
}

fn status_label(status: VerificationStatus) -> &'static str {
    match status {
        VerificationStatus::Passed => "passed",
        VerificationStatus::Warning => "warning",
        VerificationStatus::Failed => "failed",
    }
}
