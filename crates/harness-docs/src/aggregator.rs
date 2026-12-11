//! Deterministic Master Packet data aggregator.
//!
//! Reads Stage 0–5 artifacts, the Decision Ledger, verification telemetry, and
//! Stage 5 waivers from [`HarnessStore`], then produces a serializable
//! [`PacketDataModel`]. Missing optional data is represented as explicit
//! notices; corrupt CAS/JSON is surfaced rather than panicking. Headless
//! snapshots are requested through the serialized snapshot worker.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{DateTime, Utc};
use harness_core::{
    extract_stage3_criticality_from_decisions, Artifact, ArtifactKind, CriticalityTier, Decision,
    DecisionId, Domain, IntegrationWaiver, Iteration, IterationId, Stage, Stage0IntakeOutput,
    Stage1PriorArtOutput, Stage2TradeoffsOutput, Stage3FeasibilityOutput, Verification,
    VerificationStatus,
};
use harness_store::{HarnessStore, StoreError};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::bibtex::{sanitize_bibtex_bundle, BibtexDiagnostic};
use crate::bom::{merge_subsystem_items, parse_bom_csv};
use crate::model::{
    ConsolidatedBom, DataNotice, DecisionAuditSection, EmbeddedFigureRef, NoticeSeverity,
    PacketDataModel, PacketHeader, Stage5CheckExport, Stage5IntegrationExport, Stage5WaiverExport,
    StageProvenanceEntry, SubsystemArtifactSummary, SubsystemSpecsSection, VerificationSummary,
    VerificationSummarySection, PACKET_SCHEMA_VERSION,
};
use crate::snapshots::{
    capture_snapshots, SnapshotCaptureInput, SnapshotError, SnapshotFigureKind, SnapshotOptions,
    SnapshotPolicy,
};

/// Options controlling packet aggregation.
#[derive(Debug, Clone)]
pub struct PacketAggregationOptions {
    /// Headless snapshot policy.
    pub snapshot_policy: SnapshotPolicy,
    /// Render an additional Z-midplane CAD section view.
    pub include_cad_section_view: bool,
    /// CAD snapshot dimensions.
    pub cad_snapshot_size: (u32, u32),
    /// PCB snapshot dimensions.
    pub pcb_snapshot_size: (u32, u32),
    /// Deterministic packet generation timestamp. `None` uses the wall clock.
    pub generated_at: Option<DateTime<Utc>>,
}

impl Default for PacketAggregationOptions {
    fn default() -> Self {
        Self {
            snapshot_policy: SnapshotPolicy::BestEffort,
            include_cad_section_view: true,
            cad_snapshot_size: (1200, 900),
            pcb_snapshot_size: (1200, 900),
            generated_at: None,
        }
    }
}

/// Fatal aggregator error. Optional-data problems are returned as notices.
#[derive(Debug, thiserror::Error)]
pub enum AggregatorError {
    /// SQLite/CAS store failure.
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    /// Required headless snapshot failure.
    #[error("snapshot capture failed: {0}")]
    Snapshot(#[from] SnapshotError),
    /// Iteration lineage is cyclic or unexpectedly deep.
    #[error("iteration lineage exceeds {0} hops")]
    LineageTooDeep(usize),
}

/// Aggregates all approved Stage 0–5 data for `iteration_id`.
///
/// # Errors
///
/// Returns [`AggregatorError`] only for a missing/unreadable iteration/project,
/// an over-deep lineage, or a required snapshot failure. Every optional artifact
/// or corrupt payload becomes a [`DataNotice`].
pub async fn aggregate_packet_data(
    store: &HarnessStore,
    iteration_id: IterationId,
    options: &PacketAggregationOptions,
) -> Result<PacketDataModel, AggregatorError> {
    let iteration = store.get_iteration(iteration_id).await?;
    let project = store.get_project(iteration.project_id).await?;
    let artifacts = store
        .list_artifacts_for_iteration(iteration_id, None)
        .await?;
    let all_decisions = store.list_all_decisions_for_iteration(iteration_id).await?;
    let active_decisions = store
        .active_decisions_at_stage(iteration_id, Stage::MasterPacket)
        .await?;
    let verifications = store
        .list_verifications_for_iteration(iteration_id, None)
        .await?;

    let mut notices = Vec::new();
    let lineage_tags = load_lineage(store, &iteration).await?;
    let parent_version_tag = iteration.parent_iteration_id.and_then(|_| {
        lineage_tags
            .get(lineage_tags.len().saturating_sub(2))
            .cloned()
    });
    let generated_at = options.generated_at.unwrap_or_else(Utc::now);

    let stage0: Option<Stage0IntakeOutput> = load_latest_json(
        store,
        &artifacts,
        Stage::Intake,
        &ArtifactKind::IntakeSpec,
        "Stage 0 intake",
        &mut notices,
    )
    .await;
    let stage1: Option<Stage1PriorArtOutput> = load_latest_json(
        store,
        &artifacts,
        Stage::PriorArt,
        &ArtifactKind::PriorArtBrief,
        "Stage 1 prior art",
        &mut notices,
    )
    .await;
    let stage2: Option<Stage2TradeoffsOutput> = load_latest_json(
        store,
        &artifacts,
        Stage::Modifications,
        &ArtifactKind::TradeoffMatrix,
        "Stage 2 trade-off matrix",
        &mut notices,
    )
    .await;
    let stage3: Option<Stage3FeasibilityOutput> = load_latest_json(
        store,
        &artifacts,
        Stage::Feasibility,
        &ArtifactKind::FeasibilityReport,
        "Stage 3 feasibility report",
        &mut notices,
    )
    .await;
    let icd_json: Option<Value> = load_latest_json(
        store,
        &artifacts,
        Stage::DomainEngineering,
        &ArtifactKind::IcdJson,
        "Stage 4 CrossDomainIcdV2",
        &mut notices,
    )
    .await;

    let mut sanitized_bibtex = String::new();
    let mut cite_key_map = BTreeMap::new();
    let bib_kind = ArtifactKind::Other("bibtex".to_owned());
    if let Some(artifact) = latest_artifact(&artifacts, Stage::PriorArt, &bib_kind) {
        if let Some(text) = load_text_artifact(store, artifact, &mut notices).await {
            let sanitized = sanitize_bibtex_bundle(&text);
            sanitized_bibtex = sanitized.bibtex;
            cite_key_map = sanitized.cite_key_map;
            notices.extend(sanitized.diagnostics.into_iter().map(bibtex_notice));
        }
    } else {
        notices.push(
            DataNotice::warning("artifact_missing", "Stage 1 BibTeX bundle is Not Provided")
                .with_stage(Stage::PriorArt)
                .with_artifact("stage1_references.bib"),
        );
    }

    let active_ids: HashSet<DecisionId> = active_decisions
        .iter()
        .map(|decision| decision.id)
        .collect();
    let historical_decisions: Vec<Decision> = all_decisions
        .iter()
        .filter(|decision| !active_ids.contains(&decision.id))
        .cloned()
        .collect();
    let supersession_chains = load_supersession_chains(store, &all_decisions, &mut notices).await;

    let effective_criticality = extract_stage3_criticality_from_decisions(&all_decisions)
        .map(|approval| approval.effective_criticality)
        .or_else(|| {
            stage3
                .as_ref()
                .map(|feasibility| feasibility.criticality_matrix.clone())
        })
        .unwrap_or_default();

    let subsystem_specs = build_subsystem_specs(&artifacts);

    let mut bom = ConsolidatedBom::default();
    if let Some(artifact) =
        latest_artifact(&artifacts, Stage::DomainEngineering, &ArtifactKind::BomCsv)
    {
        match store.read_cas_bytes(&artifact.blake3_hash).await {
            Ok(bytes) => match parse_bom_csv(&bytes) {
                Ok(parsed) => {
                    bom.items = parsed.items;
                    bom.source_bom_artifact_id = Some(artifact.id);
                    notices.extend(parsed.diagnostics);
                }
                Err(error) => notices.push(
                    DataNotice::error(
                        "bom_parse",
                        format!(
                            "BOM artifact `{}` could not be parsed: {error}",
                            artifact.logical_name
                        ),
                    )
                    .with_stage(Stage::DomainEngineering)
                    .with_artifact(artifact.logical_name.clone()),
                ),
            },
            Err(error) => notices.push(
                DataNotice::error(
                    "cas_read",
                    format!(
                        "Could not read BOM artifact `{}`: {error}",
                        artifact.logical_name
                    ),
                )
                .with_stage(Stage::DomainEngineering)
                .with_artifact(artifact.logical_name.clone()),
            ),
        }
    } else {
        notices.push(
            DataNotice::warning("artifact_missing", "Stage 4 BOM CSV is Not Provided")
                .with_stage(Stage::DomainEngineering)
                .with_artifact("bom_csv"),
        );
    }
    let subsystems: &[harness_core::stage_schemas::SubsystemSpec] = stage3
        .as_ref()
        .map(|feasibility| feasibility.subsystems.as_slice())
        .unwrap_or(&[]);
    merge_subsystem_items(&mut bom, subsystems);

    let mut embedded_figures = Vec::new();
    let mut figure_assets: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    for artifact in artifacts.iter().filter(|artifact| {
        artifact.stage == Stage::DomainEngineering && artifact.kind == ArtifactKind::DiagramSvg
    }) {
        if let Some(bytes) =
            read_optional_bytes(store, Some(artifact), "Stage 4 SVG", &mut notices).await
        {
            let virtual_path = format!(
                "assets/svg/{}-{}",
                artifact.id,
                sanitize_virtual_name(&artifact.logical_name)
            );
            figure_assets.insert(virtual_path.clone(), bytes);
            embedded_figures.push(EmbeddedFigureRef {
                virtual_path,
                caption: format!("Software — {}", artifact.logical_name),
                media_type: "image/svg+xml".to_owned(),
                kind: "stage4_svg".to_owned(),
                source_artifact_id: Some(artifact.id),
                source_blake3_hex: Some(artifact.blake3_hash.as_str().to_owned()),
                blake3_hex: artifact.blake3_hash.as_str().to_owned(),
                size_bytes: artifact.size_bytes,
                width_px: None,
                height_px: None,
            });
        }
    }

    let glb_artifact = latest_artifact(&artifacts, Stage::DomainEngineering, &ArtifactKind::Gltf);
    let pcb_artifact = latest_artifact(
        &artifacts,
        Stage::DomainEngineering,
        &ArtifactKind::KicadPcb,
    );
    if glb_artifact.is_none() {
        notices.push(
            DataNotice::warning("artifact_missing", "Stage 4 CAD GLB is Not Provided")
                .with_stage(Stage::DomainEngineering)
                .with_artifact("gltf"),
        );
    }
    if pcb_artifact.is_none() {
        notices.push(
            DataNotice::warning("artifact_missing", "Stage 4 KiCad PCB is Not Provided")
                .with_stage(Stage::DomainEngineering)
                .with_artifact("kicad_pcb"),
        );
    }

    let glb_bytes = if options.snapshot_policy == SnapshotPolicy::Skip {
        None
    } else {
        read_optional_bytes(store, glb_artifact, "CAD GLB", &mut notices).await
    };
    let pcb_bytes = if options.snapshot_policy == SnapshotPolicy::Skip {
        None
    } else {
        read_optional_bytes(store, pcb_artifact, "KiCad PCB", &mut notices).await
    };
    let snapshot_options = SnapshotOptions {
        include_section_view: options.include_cad_section_view,
        cad_width: options.cad_snapshot_size.0,
        cad_height: options.cad_snapshot_size.1,
        pcb_width: options.pcb_snapshot_size.0,
        pcb_height: options.pcb_snapshot_size.1,
        msaa_samples: 4,
    };
    let snapshot_bundle = capture_snapshots(
        SnapshotCaptureInput {
            glb_bytes,
            kicad_pcb_bytes: pcb_bytes,
        },
        options.snapshot_policy,
        snapshot_options,
    )
    .await?;
    if snapshot_bundle.skipped {
        notices.push(
            DataNotice::info("snapshots_skipped", "Headless snapshots skipped by policy")
                .with_stage(Stage::DomainEngineering),
        );
    }
    for notice in snapshot_bundle.notices {
        notices.push(
            DataNotice::new(notice.severity, "snapshot", notice.message)
                .with_stage(Stage::DomainEngineering),
        );
    }
    for figure in snapshot_bundle.figures {
        let (source_artifact_id, source_blake3_hex) = match figure.kind {
            SnapshotFigureKind::CadIsometric | SnapshotFigureKind::CadSection => (
                glb_artifact.map(|artifact| artifact.id),
                glb_artifact.map(|artifact| artifact.blake3_hash.as_str().to_owned()),
            ),
            SnapshotFigureKind::PcbTop => (
                pcb_artifact.map(|artifact| artifact.id),
                pcb_artifact.map(|artifact| artifact.blake3_hash.as_str().to_owned()),
            ),
        };
        let virtual_path = figure.virtual_path.clone();
        figure_assets.insert(virtual_path.clone(), figure.png_bytes);
        embedded_figures.push(EmbeddedFigureRef {
            virtual_path,
            caption: figure.caption,
            media_type: "image/png".to_owned(),
            kind: figure.kind.as_str().to_owned(),
            source_artifact_id,
            source_blake3_hex,
            blake3_hex: figure.blake3_hex,
            size_bytes: figure.size_bytes,
            width_px: Some(figure.width),
            height_px: Some(figure.height),
        });
    }

    let report_artifact = latest_artifact(
        &artifacts,
        Stage::IntegrationAudit,
        &ArtifactKind::IntegrationReport,
    );
    let report_markdown = match report_artifact {
        Some(artifact) => load_text_artifact(store, artifact, &mut notices).await,
        None => {
            notices.push(
                DataNotice::warning(
                    "artifact_missing",
                    "Stage 5 integration report is Not Provided",
                )
                .with_stage(Stage::IntegrationAudit)
                .with_artifact("stage5_integration_report.md"),
            );
            None
        }
    };
    let stage5_audit = build_stage5_export(
        report_markdown,
        report_artifact.map(|artifact| artifact.id),
        &verifications,
        &active_decisions,
        &mut notices,
    );
    let verifications_summary = build_verification_summary(&verifications, &artifacts);
    let provenance = build_provenance(&artifacts);

    sort_notices(&mut notices);

    Ok(PacketDataModel {
        schema_version: PACKET_SCHEMA_VERSION.to_owned(),
        header: PacketHeader {
            project_id: project.id,
            project_name: project.name,
            project_description: project.description,
            iteration_id: iteration.id,
            version_tag: iteration.version_tag,
            status: iteration.status,
            current_stage: iteration.current_stage,
            parent_iteration_id: iteration.parent_iteration_id,
            parent_version_tag,
            branch_stage: iteration.branch_stage,
            lineage_tags,
            created_at: iteration.created_at,
            generated_at,
            provenance,
        },
        stage0_intake: stage0,
        stage1_prior_art: stage1,
        sanitized_bibtex,
        cite_key_map,
        stage2_tradeoffs: stage2,
        stage3_feasibility: stage3,
        effective_criticality,
        decision_audit: DecisionAuditSection {
            active_decisions,
            historical_decisions,
            supersession_chains,
        },
        icd_json,
        subsystem_specs,
        bom,
        verifications: verifications_summary,
        stage5_audit,
        embedded_figures,
        figure_assets,
        data_notices: notices,
    })
}

async fn load_lineage(
    store: &HarnessStore,
    iteration: &Iteration,
) -> Result<Vec<String>, AggregatorError> {
    let mut tags = vec![iteration.version_tag.clone()];
    let mut cursor = iteration.parent_iteration_id;
    let mut hops = 0usize;
    while let Some(parent_id) = cursor {
        hops += 1;
        if hops > 64 {
            return Err(AggregatorError::LineageTooDeep(64));
        }
        let parent = store.get_iteration(parent_id).await?;
        tags.push(parent.version_tag.clone());
        cursor = parent.parent_iteration_id;
    }
    tags.reverse();
    Ok(tags)
}

async fn load_latest_json<T: DeserializeOwned>(
    store: &HarnessStore,
    artifacts: &[Artifact],
    stage: Stage,
    kind: &ArtifactKind,
    label: &str,
    notices: &mut Vec<DataNotice>,
) -> Option<T> {
    let Some(artifact) = latest_artifact(artifacts, stage, kind) else {
        notices.push(
            DataNotice::warning("artifact_missing", format!("{label} is Not Provided"))
                .with_stage(stage)
                .with_artifact(kind.as_str()),
        );
        return None;
    };

    match store.read_cas_bytes(&artifact.blake3_hash).await {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(value) => Some(value),
            Err(error) => {
                notices.push(
                    DataNotice::error(
                        "cas_json_parse",
                        format!(
                            "{label} artifact `{}` is corrupt: {error}",
                            artifact.logical_name
                        ),
                    )
                    .with_stage(stage)
                    .with_artifact(artifact.logical_name.clone()),
                );
                None
            }
        },
        Err(error) => {
            notices.push(
                DataNotice::error(
                    "cas_read",
                    format!(
                        "Could not read {label} artifact `{}`: {error}",
                        artifact.logical_name
                    ),
                )
                .with_stage(stage)
                .with_artifact(artifact.logical_name.clone()),
            );
            None
        }
    }
}

async fn load_text_artifact(
    store: &HarnessStore,
    artifact: &Artifact,
    notices: &mut Vec<DataNotice>,
) -> Option<String> {
    match store.read_cas_bytes(&artifact.blake3_hash).await {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => Some(text),
            Err(error) => {
                notices.push(
                    DataNotice::warning(
                        "artifact_utf8",
                        format!(
                            "Artifact `{}` is not valid UTF-8; replacement characters were used",
                            artifact.logical_name
                        ),
                    )
                    .with_stage(artifact.stage)
                    .with_artifact(artifact.logical_name.clone()),
                );
                Some(String::from_utf8_lossy(error.as_bytes()).into_owned())
            }
        },
        Err(error) => {
            notices.push(
                DataNotice::error(
                    "cas_read",
                    format!(
                        "Could not read artifact `{}`: {error}",
                        artifact.logical_name
                    ),
                )
                .with_stage(artifact.stage)
                .with_artifact(artifact.logical_name.clone()),
            );
            None
        }
    }
}

async fn read_optional_bytes(
    store: &HarnessStore,
    artifact: Option<&Artifact>,
    label: &str,
    notices: &mut Vec<DataNotice>,
) -> Option<Vec<u8>> {
    let artifact = artifact?;
    match store.read_cas_bytes(&artifact.blake3_hash).await {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            notices.push(
                DataNotice::error(
                    "cas_read",
                    format!(
                        "Could not read {label} artifact `{}`: {error}",
                        artifact.logical_name
                    ),
                )
                .with_stage(artifact.stage)
                .with_artifact(artifact.logical_name.clone()),
            );
            None
        }
    }
}

async fn load_supersession_chains(
    store: &HarnessStore,
    decisions: &[Decision],
    notices: &mut Vec<DataNotice>,
) -> Vec<Vec<Decision>> {
    let mut roots = BTreeSet::new();
    for decision in decisions {
        roots.insert(decision.canonical_id());
    }

    let mut chains = Vec::new();
    let mut seen = BTreeSet::new();
    for root in roots {
        match store.decision_superseding_chain(root).await {
            Ok(chain) if chain.len() > 1 => {
                let key = chain
                    .iter()
                    .map(|decision| decision.canonical_id().to_string())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join("|");
                if seen.insert(key) {
                    chains.push(chain);
                }
            }
            Ok(_) => {}
            Err(error) => notices.push(
                DataNotice::warning(
                    "decision_chain",
                    format!("Could not resolve supersession chain for {root}: {error}"),
                )
                .with_stage(Stage::MasterPacket),
            ),
        }
    }
    chains
}

fn latest_artifact<'a>(
    artifacts: &'a [Artifact],
    stage: Stage,
    kind: &ArtifactKind,
) -> Option<&'a Artifact> {
    artifacts
        .iter()
        .filter(|artifact| artifact.stage == stage && &artifact.kind == kind)
        .max_by_key(|artifact| (artifact.created_at, artifact.id))
}

fn build_subsystem_specs(artifacts: &[Artifact]) -> SubsystemSpecsSection {
    let mut section = SubsystemSpecsSection::default();
    for artifact in artifacts
        .iter()
        .filter(|artifact| artifact.stage == Stage::DomainEngineering)
    {
        let summary = SubsystemArtifactSummary {
            artifact_id: artifact.id,
            logical_name: artifact.logical_name.clone(),
            kind: artifact.kind.as_str().to_owned(),
            domain: artifact.domain,
            file_path: artifact.file_path.clone(),
            size_bytes: artifact.size_bytes,
            blake3_hex: artifact.blake3_hash.as_str().to_owned(),
            metadata_json: artifact.metadata_json.clone(),
        };
        match artifact.domain {
            Domain::Mechanical => section.mechanical.push(summary),
            Domain::Pcb => section.pcb.push(summary),
            Domain::Software => section.software.push(summary),
            Domain::System => section.system.push(summary),
        }
    }
    section
}

fn build_verification_summary(
    verifications: &[Verification],
    artifacts: &[Artifact],
) -> VerificationSummarySection {
    let artifact_names: BTreeMap<_, _> = artifacts
        .iter()
        .map(|artifact| (artifact.id, artifact.logical_name.clone()))
        .collect();
    let mut section = VerificationSummarySection {
        total_count: verifications.len(),
        failed_count: verifications
            .iter()
            .filter(|verification| !verification.passed)
            .count(),
        ..VerificationSummarySection::default()
    };
    for verification in verifications {
        let summary = VerificationSummary {
            verification_id: verification.id,
            artifact_id: verification.artifact_id,
            artifact_logical_name: artifact_names.get(&verification.artifact_id).cloned(),
            tier: verification.tier,
            status: verification.status,
            passed: verification.passed,
            metrics_json: verification.metrics_json.clone(),
            report_md: verification.report_md.clone(),
            executed_at: verification.executed_at,
        };
        match verification.tier {
            CriticalityTier::Tier1Heuristic => section.tier1.push(summary),
            CriticalityTier::Tier2Solver => section.tier2.push(summary),
            CriticalityTier::Tier3Integration => section.tier3.push(summary),
        }
    }
    section
        .tier1
        .sort_by_key(|summary| (summary.executed_at, summary.verification_id));
    section
        .tier2
        .sort_by_key(|summary| (summary.executed_at, summary.verification_id));
    section
        .tier3
        .sort_by_key(|summary| (summary.executed_at, summary.verification_id));
    section
}

fn build_stage5_export(
    report_markdown: Option<String>,
    report_artifact_id: Option<harness_core::ArtifactId>,
    verifications: &[Verification],
    active_decisions: &[Decision],
    notices: &mut Vec<DataNotice>,
) -> Stage5IntegrationExport {
    let tier3: Vec<&Verification> = verifications
        .iter()
        .filter(|verification| verification.tier == CriticalityTier::Tier3Integration)
        .collect();
    let checks: Vec<Stage5CheckExport> = tier3
        .iter()
        .map(|verification| {
            let metrics = &verification.metrics_json;
            let evidence_json = metrics.get("evidence").cloned().unwrap_or(Value::Null);
            let owning_domain = evidence_json
                .get("owning_domain")
                .and_then(Value::as_str)
                .and_then(|domain| domain.parse::<Domain>().ok())
                .or_else(|| {
                    metrics
                        .get("owning_domain")
                        .and_then(Value::as_str)
                        .and_then(|domain| domain.parse::<Domain>().ok())
                });
            Stage5CheckExport {
                verification_id: verification.id,
                check_id: metrics
                    .get("check_id")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown_check")
                    .to_owned(),
                status: verification.status,
                owning_domain,
                measured_si_or_mm: metrics.get("measured_si_or_mm").and_then(Value::as_f64),
                limit_si_or_mm: metrics.get("limit_si_or_mm").and_then(Value::as_f64),
                unit: metrics
                    .get("unit")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                evidence_json,
                report_md: verification.report_md.clone(),
            }
        })
        .collect();

    let waivers: Vec<IntegrationWaiver> = active_decisions
        .iter()
        .filter(|decision| decision.stage == Stage::IntegrationAudit)
        .flat_map(Decision::valid_waivers)
        .collect();
    let waiver_exports: Vec<Stage5WaiverExport> = active_decisions
        .iter()
        .filter(|decision| decision.stage == Stage::IntegrationAudit)
        .flat_map(|decision| {
            decision
                .valid_waivers()
                .into_iter()
                .map(|waiver| Stage5WaiverExport {
                    decision_id: decision.id,
                    stage: decision.stage,
                    domain: decision.domain,
                    title: decision.title.clone(),
                    rationale: decision.rationale.clone(),
                    reason: waiver.reason,
                    target_verification_id: waiver.target_verification_id,
                    target_artifact_id: waiver.target_artifact_id,
                    waived_finding_ids: parse_finding_ids(&decision.rationale),
                    committed_at: decision.committed_at,
                })
        })
        .collect();

    let unwaived_failure_count = tier3
        .iter()
        .filter(|verification| !verification.passed)
        .filter(|verification| {
            !waivers
                .iter()
                .any(|waiver| waiver.covers_verification(verification))
        })
        .count();

    let reported_status = report_markdown.as_deref().and_then(parse_report_status);
    let mut overall_status = if tier3.is_empty() {
        VerificationStatus::Warning
    } else {
        VerificationStatus::Passed
    };
    for verification in &tier3 {
        overall_status = max_status(overall_status, verification.status);
    }
    if let Some(reported_status) = reported_status {
        overall_status = max_status(overall_status, reported_status);
    }
    if reported_status == Some(VerificationStatus::Failed)
        && tier3.iter().all(|verification| verification.passed)
    {
        notices.push(
            DataNotice::error(
                "stage5_semantic_failure",
                "Stage 5 report records a semantic failure that has no failed Tier 3 verification row",
            )
            .with_stage(Stage::IntegrationAudit),
        );
    }
    if report_markdown.is_none() {
        overall_status = max_status(overall_status, VerificationStatus::Warning);
        notices.push(
            DataNotice::warning(
                "stage5_report_missing",
                "Stage 5 audit has no persisted Markdown report",
            )
            .with_stage(Stage::IntegrationAudit),
        );
    } else if tier3.is_empty() {
        notices.push(
            DataNotice::warning(
                "stage5_checks_missing",
                "Stage 5 report exists but no structured Tier 3 checks were persisted",
            )
            .with_stage(Stage::IntegrationAudit),
        );
    }

    Stage5IntegrationExport {
        overall_status,
        report_markdown,
        report_artifact_id,
        deterministic_checks: checks,
        waivers: waiver_exports,
        unwaived_failure_count,
        tier3_verification_count: tier3.len(),
    }
}

fn build_provenance(artifacts: &[Artifact]) -> Vec<StageProvenanceEntry> {
    let mut provenance = Vec::new();
    for artifact in artifacts {
        let Some(metadata) = artifact.metadata_json.as_object() else {
            continue;
        };
        let model_id = metadata
            .get("model_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let prompt_version = metadata
            .get("prompt_version")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let prompt_digest = metadata
            .get("prompt_digest")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if model_id.is_some() || prompt_version.is_some() || prompt_digest.is_some() {
            provenance.push(StageProvenanceEntry {
                stage: artifact.stage,
                artifact_logical_name: artifact.logical_name.clone(),
                kind: artifact.kind.as_str().to_owned(),
                model_id,
                prompt_version,
                prompt_digest,
            });
        }
    }
    provenance
}

fn bibtex_notice(diagnostic: BibtexDiagnostic) -> DataNotice {
    let severity = match diagnostic.severity.as_str() {
        "error" => NoticeSeverity::Error,
        "warning" => NoticeSeverity::Warning,
        _ => NoticeSeverity::Info,
    };
    DataNotice::new(severity, "bibtex", diagnostic.message)
        .with_stage(Stage::PriorArt)
        .with_artifact(
            diagnostic
                .entry_key
                .unwrap_or_else(|| "stage1_references.bib".to_owned()),
        )
}

fn parse_finding_ids(rationale: &str) -> Vec<String> {
    rationale
        .split_once("Waived finding ids:")
        .map(|(_, rest)| {
            rest.lines()
                .next()
                .unwrap_or("")
                .split(',')
                .map(str::trim)
                .filter(|finding| !finding.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn sanitize_virtual_name(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let sanitized = sanitized.trim_matches('_');
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "figure".to_owned()
    } else {
        sanitized.to_owned()
    }
}

fn parse_report_status(markdown: &str) -> Option<VerificationStatus> {
    let (_, rest) = markdown.split_once("Overall Stage 5 status:")?;
    let word: String = rest
        .trim_start()
        .chars()
        .take_while(|character| character.is_ascii_alphabetic())
        .collect();
    match word.to_ascii_lowercase().as_str() {
        "failed" => Some(VerificationStatus::Failed),
        "warning" => Some(VerificationStatus::Warning),
        "passed" => Some(VerificationStatus::Passed),
        _ => None,
    }
}

fn max_status(left: VerificationStatus, right: VerificationStatus) -> VerificationStatus {
    match (left, right) {
        (VerificationStatus::Failed, _) | (_, VerificationStatus::Failed) => {
            VerificationStatus::Failed
        }
        (VerificationStatus::Warning, _) | (_, VerificationStatus::Warning) => {
            VerificationStatus::Warning
        }
        _ => VerificationStatus::Passed,
    }
}

fn sort_notices(notices: &mut Vec<DataNotice>) {
    notices.sort_by(|left, right| {
        left.severity
            .cmp(&right.severity)
            .then_with(|| left.code.cmp(&right.code))
            .then_with(|| left.message.cmp(&right.message))
    });
    notices.dedup_by(|left, right| {
        left.severity == right.severity && left.code == right.code && left.message == right.message
    });
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use harness_core::{
        Artifact, ArtifactKind, BudgetAllocation, CriticalityMatrixEntry, CriticalityTier, Domain,
        FailureConsequence, FeasibilityVerdict, InitialIcd, IntegrationWaiver, Iteration,
        IterationId, Stage, Stage3FeasibilityOutput, SubsystemSpec, SystemBudgets,
        TaskCriticalityTier, VerificationStatus,
    };
    use harness_store::{HarnessStore, NewArtifactBytes, NewDecision, NewVerification};
    use serde::Serialize;
    use serde_json::{json, Value};

    use super::{aggregate_packet_data, PacketAggregationOptions};
    use crate::snapshots::SnapshotPolicy;

    fn fixed_time() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap()
    }

    fn sample_stage3() -> Stage3FeasibilityOutput {
        Stage3FeasibilityOutput {
            schema_version: "1.0".to_owned(),
            feasibility_verdict: FeasibilityVerdict::Feasible,
            verdict_rationale: "Feasible with the selected architecture.".to_owned(),
            selected_concept_id: "concept-1".to_owned(),
            system_budgets: SystemBudgets {
                mass_budget_g: BudgetAllocation {
                    allocated: 100.0,
                    limit: Some(150.0),
                    margin_pct: Some(33.3),
                },
                power_budget_w: BudgetAllocation {
                    allocated: 5.0,
                    limit: Some(10.0),
                    margin_pct: Some(50.0),
                },
                cost_budget_usd: BudgetAllocation {
                    allocated: 20.0,
                    limit: Some(30.0),
                    margin_pct: Some(33.3),
                },
            },
            subsystems: vec![
                SubsystemSpec {
                    subsystem_id: "mech-1".to_owned(),
                    name: "Enclosure".to_owned(),
                    domain: Domain::Mechanical,
                    description: "Machined aluminium enclosure.".to_owned(),
                    key_components_or_modules: vec!["M3 screw".to_owned(), "Gasket".to_owned()],
                    mass_g: 40.0,
                    power_w: 0.0,
                    cost_usd: 8.0,
                    design_constraints: vec!["IP54".to_owned()],
                    risks: Vec::new(),
                },
                SubsystemSpec {
                    subsystem_id: "sw-1".to_owned(),
                    name: "Firmware".to_owned(),
                    domain: Domain::Software,
                    description: "Sensor acquisition firmware.".to_owned(),
                    key_components_or_modules: vec!["sensor_task".to_owned()],
                    mass_g: 0.0,
                    power_w: 0.0,
                    cost_usd: 0.0,
                    design_constraints: Vec::new(),
                    risks: Vec::new(),
                },
            ],
            initial_icd: InitialIcd {
                icd_version: "1.0".to_owned(),
                mechanical_interfaces: Vec::new(),
                electrical_interfaces: Vec::new(),
                software_interfaces: Vec::new(),
            },
            criticality_matrix: vec![CriticalityMatrixEntry {
                task_id: "drop-test".to_owned(),
                subsystem_id: "mech-1".to_owned(),
                domain: Domain::Mechanical,
                task_name: "Drop test".to_owned(),
                failure_mode: "Enclosure crack".to_owned(),
                failure_consequence: FailureConsequence::Major,
                assigned_tier: TaskCriticalityTier::Tier1Fast,
                recommended_checks: vec!["impact".to_owned()],
                rationale: "Tier 1 heuristic is sufficient.".to_owned(),
            }],
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_json<T: Serialize>(
        store: &HarnessStore,
        iteration_id: IterationId,
        stage: Stage,
        domain: Domain,
        kind: ArtifactKind,
        logical_name: &str,
        file_path: &str,
        value: &T,
    ) -> Artifact {
        store
            .store_artifact_bytes(NewArtifactBytes {
                iteration_id,
                stage,
                domain,
                kind,
                logical_name: logical_name.to_owned(),
                file_path: file_path.to_owned(),
                bytes: serde_json::to_vec(value).expect("json"),
                mime_type: Some("application/json".to_owned()),
                metadata_json: json!({
                    "model_id": "test-model",
                    "prompt_version": "prompt-v1",
                    "prompt_digest": "digest-abc",
                }),
            })
            .await
            .expect("json artifact")
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_bytes(
        store: &HarnessStore,
        iteration_id: IterationId,
        stage: Stage,
        domain: Domain,
        kind: ArtifactKind,
        logical_name: &str,
        file_path: &str,
        bytes: Vec<u8>,
        mime_type: &str,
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
                mime_type: Some(mime_type.to_owned()),
                metadata_json,
            })
            .await
            .expect("byte artifact")
    }

    async fn new_store() -> (HarnessStore, tempfile::TempDir, Iteration) {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = HarnessStore::open_in_memory(temp.path().join("cas"))
            .await
            .expect("store");
        let (_project, iteration) = store
            .create_project_with_root_iteration("Demo", "Demo project", "v1.0")
            .await
            .expect("project");
        (store, temp, iteration)
    }

    #[tokio::test]
    async fn aggregates_stage_data_decisions_bom_and_stage5_waivers() {
        let (store, _temp, iteration) = new_store().await;
        let stage3 = sample_stage3();
        seed_json(
            &store,
            iteration.id,
            Stage::Feasibility,
            Domain::System,
            ArtifactKind::FeasibilityReport,
            "stage3_feasibility.json",
            "stage3/stage3_feasibility.json",
            &stage3,
        )
        .await;
        seed_json(
            &store,
            iteration.id,
            Stage::DomainEngineering,
            Domain::System,
            ArtifactKind::IcdJson,
            "cross_domain_icd_v2.json",
            "stage4/cross_domain_icd_v2.json",
            &json!({
                "schema_version": "1.0",
                "icd_version": "1.0",
                "mechanical": {},
                "pcb": {},
                "electrical": {},
                "software": {},
            }),
        )
        .await;
        seed_bytes(
            &store,
            iteration.id,
            Stage::DomainEngineering,
            Domain::Pcb,
            ArtifactKind::BomCsv,
            "main_bom.csv",
            "stage4/main_bom.csv",
            b"Ref,Value,Footprint,Qty,Unit Cost\nR1,10k,0603,2,$0.10\n".to_vec(),
            "text/csv",
            json!({}),
        )
        .await;
        let glb = seed_bytes(
            &store,
            iteration.id,
            Stage::DomainEngineering,
            Domain::Mechanical,
            ArtifactKind::Gltf,
            "enclosure.glb",
            "stage4/enclosure.glb",
            b"not a glb".to_vec(),
            "model/gltf-binary",
            json!({}),
        )
        .await;
        let svg = seed_bytes(
            &store,
            iteration.id,
            Stage::DomainEngineering,
            Domain::Software,
            ArtifactKind::DiagramSvg,
            "system_arch.svg",
            "stage4/system_arch.svg",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec(),
            "image/svg+xml",
            json!({}),
        )
        .await;
        let report = seed_bytes(
            &store,
            iteration.id,
            Stage::IntegrationAudit,
            Domain::System,
            ArtifactKind::IntegrationReport,
            "stage5_integration_report.md",
            "stage5/stage5_integration_report.md",
            b"# Stage 5\nAll checks reviewed.".to_vec(),
            "text/markdown",
            json!({}),
        )
        .await;

        let superseded = store
            .commit_decision(NewDecision {
                iteration_id: iteration.id,
                stage: Stage::Intake,
                domain: Domain::System,
                title: "Old scope".to_owned(),
                rationale: "Old scope rationale".to_owned(),
                constraint_json: json!({}),
                supersedes_decision_id: None,
            })
            .await
            .expect("old decision");
        let replacement = store
            .commit_decision(NewDecision {
                iteration_id: iteration.id,
                stage: Stage::Intake,
                domain: Domain::System,
                title: "New scope".to_owned(),
                rationale: "New scope rationale".to_owned(),
                constraint_json: json!({}),
                supersedes_decision_id: Some(superseded.id),
            })
            .await
            .expect("replacement decision");
        let feasibility_decision = store
            .commit_decision(NewDecision {
                iteration_id: iteration.id,
                stage: Stage::Feasibility,
                domain: Domain::System,
                title: "Feasibility approved".to_owned(),
                rationale: "Approved".to_owned(),
                constraint_json: json!({}),
                supersedes_decision_id: None,
            })
            .await
            .expect("feasibility decision");

        store
            .record_verification(NewVerification {
                artifact_id: glb.id,
                tier: CriticalityTier::Tier1Heuristic,
                status: VerificationStatus::Passed,
                metrics_json: json!({"checks": []}),
                report_md: "Tier 1 passed".to_owned(),
            })
            .await
            .expect("tier1");
        store
            .record_verification(NewVerification {
                artifact_id: glb.id,
                tier: CriticalityTier::Tier2Solver,
                status: VerificationStatus::Warning,
                metrics_json: json!({"backend": "calculix_structural", "converged": true}),
                report_md: "Tier 2 warning".to_owned(),
            })
            .await
            .expect("tier2");
        let failed_check = store
            .record_verification(NewVerification {
                artifact_id: glb.id,
                tier: CriticalityTier::Tier3Integration,
                status: VerificationStatus::Failed,
                metrics_json: json!({
                    "check_id": "pcb_cavity_clearance",
                    "measured_si_or_mm": 0.2,
                    "limit_si_or_mm": 0.5,
                    "unit": "mm",
                    "evidence": {"owning_domain": "mechanical"},
                }),
                report_md: "Clearance below limit".to_owned(),
            })
            .await
            .expect("tier3");
        store
            .commit_decision(NewDecision {
                iteration_id: iteration.id,
                stage: Stage::IntegrationAudit,
                domain: Domain::System,
                title: "Waiver approved".to_owned(),
                rationale: "Accepted residual risk.\n\nWaived finding ids: pcb_cavity_clearance"
                    .to_owned(),
                constraint_json: IntegrationWaiver::for_verification(
                    failed_check.id,
                    "Accepted residual risk",
                )
                .to_constraint_json(),
                supersedes_decision_id: None,
            })
            .await
            .expect("waiver");

        let model = aggregate_packet_data(
            &store,
            iteration.id,
            &PacketAggregationOptions {
                snapshot_policy: SnapshotPolicy::Skip,
                include_cad_section_view: true,
                cad_snapshot_size: (64, 64),
                pcb_snapshot_size: (64, 64),
                generated_at: Some(fixed_time()),
            },
        )
        .await
        .expect("aggregate");

        assert_eq!(model.schema_version, "1.0");
        assert_eq!(model.header.version_tag, "v1.0");
        assert_eq!(model.header.lineage_tags, vec!["v1.0"]);
        assert_eq!(model.header.generated_at, fixed_time());
        assert!(model.stage0_intake.is_none());
        assert!(model.stage3_feasibility.is_some());
        assert!(model
            .data_notices
            .iter()
            .any(|notice| notice.code == "artifact_missing" && notice.message.contains("Stage 0")));
        assert!(!model.header.provenance.is_empty());

        assert!(model
            .bom
            .items
            .iter()
            .any(|item| item.designator_or_part == "R1" && item.quantity == 2));
        assert!(model
            .bom
            .items
            .iter()
            .any(|item| item.category == "Mechanical" && item.designator_or_part == "M3 screw"));
        assert!(model
            .bom
            .items
            .iter()
            .any(|item| item.category == "Software" && item.designator_or_part == "sensor_task"));
        assert_eq!(model.bom.total_estimated_cost_usd, Some(0.2));

        assert!(model
            .decision_audit
            .active_decisions
            .iter()
            .any(|decision| decision.id == replacement.id));
        assert!(model
            .decision_audit
            .active_decisions
            .iter()
            .any(|decision| decision.id == feasibility_decision.id));
        assert!(!model
            .decision_audit
            .active_decisions
            .iter()
            .any(|decision| decision.id == superseded.id));
        assert!(model
            .decision_audit
            .historical_decisions
            .iter()
            .any(|decision| decision.id == superseded.id));
        assert!(!model.decision_audit.supersession_chains.is_empty());

        assert_eq!(model.verifications.tier1.len(), 1);
        assert_eq!(model.verifications.tier2.len(), 1);
        assert_eq!(model.verifications.tier3.len(), 1);
        assert_eq!(model.verifications.failed_count, 1);

        assert_eq!(model.stage5_audit.deterministic_checks.len(), 1);
        assert_eq!(
            model.stage5_audit.deterministic_checks[0].check_id,
            "pcb_cavity_clearance"
        );
        assert_eq!(
            model.stage5_audit.overall_status,
            VerificationStatus::Failed
        );
        assert_eq!(model.stage5_audit.waivers.len(), 1);
        assert_eq!(model.stage5_audit.unwaived_failure_count, 0);
        assert!(model.stage5_audit.report_markdown.is_some());
        assert_eq!(model.stage5_audit.report_artifact_id, Some(report.id));

        assert!(model
            .embedded_figures
            .iter()
            .any(|figure| figure.source_artifact_id == Some(svg.id)));
        assert!(model
            .figure_assets
            .keys()
            .any(|path| path.contains("system_arch.svg")));
        assert!(model
            .data_notices
            .iter()
            .any(|notice| notice.code == "snapshots_skipped"));

        let serialized = serde_json::to_value(&model).expect("model serializes");
        assert_eq!(serialized["schema_version"], "1.0");
        assert!(!serialized
            .as_object()
            .expect("object")
            .contains_key("figure_assets"));
    }

    #[tokio::test]
    async fn unwaived_failed_check_remains_visible() {
        let (store, _temp, iteration) = new_store().await;
        let target = seed_bytes(
            &store,
            iteration.id,
            Stage::DomainEngineering,
            Domain::Pcb,
            ArtifactKind::KicadPcb,
            "board.kicad_pcb",
            "stage4/board.kicad_pcb",
            b"(kicad_pcb)".to_vec(),
            "text/plain",
            json!({}),
        )
        .await;
        store
            .record_verification(NewVerification {
                artifact_id: target.id,
                tier: CriticalityTier::Tier3Integration,
                status: VerificationStatus::Failed,
                metrics_json: json!({
                    "check_id": "hal_pinout_netlist_match",
                    "measured_si_or_mm": 1.0,
                    "limit_si_or_mm": 0.0,
                    "unit": "count",
                }),
                report_md: "Unwaived failure".to_owned(),
            })
            .await
            .expect("failed check");

        let model = aggregate_packet_data(
            &store,
            iteration.id,
            &PacketAggregationOptions {
                snapshot_policy: SnapshotPolicy::Skip,
                ..PacketAggregationOptions::default()
            },
        )
        .await
        .expect("aggregate");

        assert_eq!(
            model.stage5_audit.overall_status,
            VerificationStatus::Failed
        );
        assert_eq!(model.stage5_audit.unwaived_failure_count, 1);
        assert!(model.stage5_audit.waivers.is_empty());
        assert!(model.stage5_audit.report_markdown.is_none());
    }

    #[tokio::test]
    async fn semantic_failure_in_report_is_not_suppressed() {
        let (store, _temp, iteration) = new_store().await;
        seed_bytes(
            &store,
            iteration.id,
            Stage::IntegrationAudit,
            Domain::System,
            ArtifactKind::IntegrationReport,
            "stage5_integration_report.md",
            "stage5/stage5_integration_report.md",
            b"# Stage 5\n\nOverall Stage 5 status: Failed.".to_vec(),
            "text/markdown",
            json!({}),
        )
        .await;

        let model = aggregate_packet_data(
            &store,
            iteration.id,
            &PacketAggregationOptions {
                snapshot_policy: SnapshotPolicy::Skip,
                ..PacketAggregationOptions::default()
            },
        )
        .await
        .expect("aggregate");

        assert_eq!(
            model.stage5_audit.overall_status,
            VerificationStatus::Failed
        );
        assert_eq!(model.stage5_audit.tier3_verification_count, 0);
        assert!(model
            .data_notices
            .iter()
            .any(|notice| notice.code == "stage5_semantic_failure"));
    }

    #[tokio::test]
    async fn corrupt_json_is_a_notice_not_a_panic() {
        let (store, _temp, iteration) = new_store().await;
        seed_bytes(
            &store,
            iteration.id,
            Stage::Intake,
            Domain::System,
            ArtifactKind::IntakeSpec,
            "stage0_intake.json",
            "stage0/stage0_intake.json",
            b"this is not json".to_vec(),
            "application/json",
            json!({}),
        )
        .await;

        let model = aggregate_packet_data(
            &store,
            iteration.id,
            &PacketAggregationOptions {
                snapshot_policy: SnapshotPolicy::Skip,
                ..PacketAggregationOptions::default()
            },
        )
        .await
        .expect("aggregate");

        assert!(model.stage0_intake.is_none());
        assert!(model
            .data_notices
            .iter()
            .any(|notice| notice.code == "cas_json_parse"));
    }
}
