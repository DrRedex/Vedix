//! Master Engineering Packet compilation and CAS persistence.
//!
//! `compile_master_packet` aggregates Stage 0–5 data, assembles the offline
//! Typst world, compiles the packet, and optionally persists the exact
//! `TypstSource` and `PacketPdf` artifacts at Stage 6. Virtual asset hashes are
//! recorded so a cold start can rebuild the identical world from CAS.

use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use harness_core::{Artifact, ArtifactKind, Domain, IterationId, Stage};
use harness_store::{HarnessStore, NewArtifactBytes, StoreError};
use serde_json::{json, Value};
use typst::foundations::Datetime;

use crate::aggregator::{aggregate_packet_data, AggregatorError, PacketAggregationOptions};
use crate::error::{DocsError, TypstDiagnostic};
use crate::model::PACKET_SCHEMA_VERSION;
use crate::snapshots::SnapshotPolicy;
use crate::template::{render_template, TemplateError, TemplateOutput};
use crate::world::{deterministic_datetime, HarnessTypstWorld, RenderablePacket};

/// Options for compiling and persisting the Master Engineering Packet.
#[derive(Debug, Clone)]
pub struct MasterPacketCompileOptions {
    /// Persist `TypstSource` and `PacketPdf` artifacts at `Stage::MasterPacket`.
    pub persist_to_store: bool,
    /// Fixed packet timestamp. `None` uses the deterministic default timestamp.
    pub fixed_date: Option<DateTime<Utc>>,
    /// Headless snapshot policy used by the aggregator.
    pub snapshot_policy: SnapshotPolicy,
    /// Render an additional CAD section view.
    pub include_cad_section_view: bool,
    /// CAD snapshot dimensions.
    pub cad_snapshot_size: (u32, u32),
    /// PCB snapshot dimensions.
    pub pcb_snapshot_size: (u32, u32),
}

impl Default for MasterPacketCompileOptions {
    fn default() -> Self {
        Self {
            persist_to_store: false,
            fixed_date: None,
            snapshot_policy: SnapshotPolicy::BestEffort,
            include_cad_section_view: true,
            cad_snapshot_size: (1200, 900),
            pcb_snapshot_size: (1200, 900),
        }
    }
}

/// Result of a Master Packet compilation.
pub struct CompiledPacket {
    /// Main Typst source (`main.typ`).
    pub typst_source: String,
    /// BLAKE3 digest for every virtual asset used by the compilation.
    pub virtual_asset_hashes: BTreeMap<String, String>,
    /// Raw PDF bytes.
    pub pdf_bytes: Vec<u8>,
    /// BLAKE3 digest of `pdf_bytes`.
    pub pdf_blake3: String,
    /// Number of layouted pages.
    pub page_count: usize,
    /// Non-fatal Typst warnings.
    pub warnings: Vec<TypstDiagnostic>,
    /// Layout-preserving renderable packet for in-app preview.
    pub renderable: RenderablePacket,
    /// Persisted `TypstSource` artifact, when `persist_to_store` was enabled.
    pub typst_source_artifact: Option<Artifact>,
    /// Persisted `PacketPdf` artifact, when `persist_to_store` was enabled.
    pub packet_pdf_artifact: Option<Artifact>,
}

/// Packet compilation error.
#[derive(Debug, thiserror::Error)]
pub enum CompilerError {
    /// Stage aggregation failed.
    #[error("packet aggregation failed: {0}")]
    Aggregation(#[from] AggregatorError),
    /// Template assembly failed.
    #[error("packet template failed: {0}")]
    Template(#[from] TemplateError),
    /// Embedded Typst compilation failed.
    #[error("embedded Typst compilation failed: {0}")]
    Typst(#[from] DocsError),
    /// Store/CAS persistence failed.
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    /// JSON serialization failed.
    #[error("JSON serialization failed: {0}")]
    Json(#[from] serde_json::Error),
    /// The supplied artifact is not a `TypstSource`.
    #[error("artifact `{0}` is not a TypstSource artifact")]
    NotTypstSource(String),
    /// Persisted `TypstSource` metadata is missing or malformed.
    #[error("invalid TypstSource metadata: {0}")]
    Metadata(String),
}

struct CompiledTemplate {
    pdf_bytes: Vec<u8>,
    renderable: RenderablePacket,
    warnings: Vec<TypstDiagnostic>,
}

/// Aggregates, compiles, and optionally persists one Master Engineering Packet.
///
/// # Errors
///
/// Returns [`CompilerError`] for aggregation, template, Typst, or persistence
/// failures.
pub async fn compile_master_packet(
    store: &HarnessStore,
    iteration_id: IterationId,
    options: &MasterPacketCompileOptions,
) -> Result<CompiledPacket, CompilerError> {
    let fixed_date = options.fixed_date.unwrap_or_else(default_fixed_date);
    let aggregation_options = PacketAggregationOptions {
        snapshot_policy: options.snapshot_policy,
        include_cad_section_view: options.include_cad_section_view,
        cad_snapshot_size: options.cad_snapshot_size,
        pcb_snapshot_size: options.pcb_snapshot_size,
        generated_at: Some(fixed_date),
    };
    let model = aggregate_packet_data(store, iteration_id, &aggregation_options).await?;
    let template = render_template(&model)?;
    let compiled = compile_template(&template, to_typst_datetime(fixed_date))?;
    let pdf_blake3 = blake3::hash(&compiled.pdf_bytes).to_hex().to_string();
    let page_count = compiled.renderable.page_count();

    let mut typst_source_artifact = None;
    let mut packet_pdf_artifact = None;
    if options.persist_to_store {
        for (path, bytes) in &template.virtual_files {
            store
                .store_cas_bytes(bytes, mime_for_virtual_path(path))
                .await?;
        }
        let hashes = serde_json::to_value(&template.virtual_asset_hashes)?;
        let typst_metadata = json!({
            "virtual_asset_hashes": hashes,
            "fixed_date": fixed_date.to_rfc3339(),
            "packet_schema_version": PACKET_SCHEMA_VERSION,
            "page_count": page_count,
            "pdf_blake3": pdf_blake3.clone(),
        });
        let typst_artifact = store
            .store_artifact_bytes(NewArtifactBytes {
                iteration_id,
                stage: Stage::MasterPacket,
                domain: Domain::System,
                kind: ArtifactKind::TypstSource,
                logical_name: "master_engineering_packet.typ".to_owned(),
                file_path: "stage6/master_engineering_packet.typ".to_owned(),
                bytes: template.source.clone().into_bytes(),
                mime_type: Some("text/plain".to_owned()),
                metadata_json: typst_metadata,
            })
            .await?;

        let pdf_metadata = json!({
            "source_typst_artifact_id": typst_artifact.id,
            "source_blake3_hash": typst_artifact.blake3_hash.as_str(),
            "virtual_asset_hashes": template.virtual_asset_hashes.clone(),
            "fixed_date": fixed_date.to_rfc3339(),
            "packet_schema_version": PACKET_SCHEMA_VERSION,
            "page_count": page_count,
            "pdf_blake3": pdf_blake3.clone(),
        });
        let pdf_artifact = store
            .store_artifact_bytes(NewArtifactBytes {
                iteration_id,
                stage: Stage::MasterPacket,
                domain: Domain::System,
                kind: ArtifactKind::PacketPdf,
                logical_name: "master_engineering_packet.pdf".to_owned(),
                file_path: "stage6/master_engineering_packet.pdf".to_owned(),
                bytes: compiled.pdf_bytes.clone(),
                mime_type: Some("application/pdf".to_owned()),
                metadata_json: pdf_metadata,
            })
            .await?;
        typst_source_artifact = Some(typst_artifact);
        packet_pdf_artifact = Some(pdf_artifact);
    }

    Ok(CompiledPacket {
        typst_source: template.source,
        virtual_asset_hashes: template.virtual_asset_hashes,
        pdf_bytes: compiled.pdf_bytes,
        pdf_blake3,
        page_count,
        warnings: compiled.warnings,
        renderable: compiled.renderable,
        typst_source_artifact,
        packet_pdf_artifact,
    })
}

/// Recompiles a packet from a persisted [`ArtifactKind::TypstSource`] artifact.
///
/// Reads the main source and every virtual asset by its recorded BLAKE3 digest,
/// restoring the same fixed timestamp. The resulting PDF bytes are expected to
/// match the original compilation exactly.
///
/// # Errors
///
/// Returns [`CompilerError`] when the artifact is not a `TypstSource`, required
/// metadata/digests are missing, CAS reads fail, or Typst compilation fails.
pub async fn recompile_packet_from_cas(
    store: &HarnessStore,
    typst_artifact: &Artifact,
) -> Result<CompiledPacket, CompilerError> {
    if typst_artifact.kind != ArtifactKind::TypstSource {
        return Err(CompilerError::NotTypstSource(
            typst_artifact.logical_name.clone(),
        ));
    }

    let source_bytes = store.read_cas_bytes(&typst_artifact.blake3_hash).await?;
    let source = String::from_utf8(source_bytes).map_err(|error| {
        CompilerError::Metadata(format!("TypstSource is not valid UTF-8: {error}"))
    })?;

    let Some(Value::Object(hashes)) = typst_artifact.metadata_json.get("virtual_asset_hashes")
    else {
        return Err(CompilerError::Metadata(
            "missing `virtual_asset_hashes` object".to_owned(),
        ));
    };
    let mut virtual_files = BTreeMap::new();
    let mut virtual_asset_hashes = BTreeMap::new();
    for (path, value) in hashes {
        let hash_text = value.as_str().ok_or_else(|| {
            CompilerError::Metadata(format!("virtual asset `{path}` hash is not a string"))
        })?;
        let hash = harness_core::Blake3Hash::parse(hash_text).map_err(|error| {
            CompilerError::Metadata(format!("virtual asset `{path}` hash is invalid: {error}"))
        })?;
        let bytes = store.read_cas_bytes(&hash).await?;
        virtual_files.insert(path.clone(), bytes);
        virtual_asset_hashes.insert(path.clone(), hash_text.to_owned());
    }

    let fixed_date = typst_artifact
        .metadata_json
        .get("fixed_date")
        .and_then(Value::as_str)
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc))
        .unwrap_or_else(default_fixed_date);
    let template = TemplateOutput {
        source,
        virtual_files,
        virtual_asset_hashes,
    };
    let compiled = compile_template(&template, to_typst_datetime(fixed_date))?;
    let pdf_blake3 = blake3::hash(&compiled.pdf_bytes).to_hex().to_string();
    let page_count = compiled.renderable.page_count();

    Ok(CompiledPacket {
        typst_source: template.source,
        virtual_asset_hashes: template.virtual_asset_hashes,
        pdf_bytes: compiled.pdf_bytes,
        pdf_blake3,
        page_count,
        warnings: compiled.warnings,
        renderable: compiled.renderable,
        typst_source_artifact: Some(typst_artifact.clone()),
        packet_pdf_artifact: None,
    })
}

fn compile_template(
    template: &TemplateOutput,
    fixed_date: Datetime,
) -> Result<CompiledTemplate, CompilerError> {
    let world = HarnessTypstWorld::new(
        template.source.clone(),
        template.virtual_files.clone(),
        Some(fixed_date),
    )?;
    let (document, warnings) = world.compile()?;
    let pdf_bytes = world.export_pdf(&document)?;
    let renderable = RenderablePacket::from_document(document);
    Ok(CompiledTemplate {
        pdf_bytes,
        renderable,
        warnings,
    })
}

fn mime_for_virtual_path(path: &str) -> Option<&'static str> {
    if path.ends_with(".json") {
        Some("application/json")
    } else if path.ends_with(".bib") {
        Some("application/x-bibtex")
    } else if path.ends_with(".png") {
        Some("image/png")
    } else if path.ends_with(".svg") {
        Some("image/svg+xml")
    } else {
        Some("application/octet-stream")
    }
}

fn default_fixed_date() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0)
        .single()
        .expect("2025-01-01T00:00:00Z is a valid datetime")
}

fn to_typst_datetime(date: DateTime<Utc>) -> Datetime {
    let month = u8::try_from(date.month()).unwrap_or(1);
    let day = u8::try_from(date.day()).unwrap_or(1);
    let hour = u8::try_from(date.hour()).unwrap_or(0);
    let minute = u8::try_from(date.minute()).unwrap_or(0);
    let second = u8::try_from(date.second()).unwrap_or(0);
    Datetime::from_ymd_hms(date.year(), month, day, hour, minute, second)
        .unwrap_or_else(deterministic_datetime)
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use harness_core::{
        Artifact, ArtifactKind, Domain, Iteration, IterationId, IterationStatus, Stage,
        TransitionOutcome,
    };
    use harness_store::{HarnessStore, NewArtifactBytes, NewDecision};
    use serde_json::{json, Value};

    use super::{compile_master_packet, recompile_packet_from_cas, MasterPacketCompileOptions};
    use crate::aggregator::{aggregate_packet_data, PacketAggregationOptions};
    use crate::markdown::render_markdown_bundle;
    use crate::snapshots::SnapshotPolicy;

    struct SeedArtifact<'a> {
        stage: Stage,
        domain: Domain,
        kind: ArtifactKind,
        logical_name: &'a str,
        file_path: &'a str,
        bytes: Vec<u8>,
        mime_type: &'a str,
        metadata_json: Value,
    }

    fn fixed_time() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap()
    }

    fn compile_options(persist_to_store: bool) -> MasterPacketCompileOptions {
        MasterPacketCompileOptions {
            persist_to_store,
            fixed_date: Some(fixed_time()),
            snapshot_policy: SnapshotPolicy::Skip,
            include_cad_section_view: true,
            cad_snapshot_size: (128, 128),
            pcb_snapshot_size: (128, 128),
        }
    }

    async fn new_store(project_name: &str) -> (HarnessStore, tempfile::TempDir, Iteration) {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = HarnessStore::open_in_memory(temp.path().join("cas"))
            .await
            .expect("store");
        let (_project, iteration) = store
            .create_project_with_root_iteration(project_name, "Packet test project", "v1.0")
            .await
            .expect("project");
        (store, temp, iteration)
    }

    async fn seed(
        store: &HarnessStore,
        iteration_id: IterationId,
        seed: SeedArtifact<'_>,
    ) -> Artifact {
        store
            .store_artifact_bytes(NewArtifactBytes {
                iteration_id,
                stage: seed.stage,
                domain: seed.domain,
                kind: seed.kind,
                logical_name: seed.logical_name.to_owned(),
                file_path: seed.file_path.to_owned(),
                bytes: seed.bytes,
                mime_type: Some(seed.mime_type.to_owned()),
                metadata_json: seed.metadata_json,
            })
            .await
            .expect("seed artifact")
    }

    async fn commit_gate(
        store: &HarnessStore,
        iteration_id: IterationId,
        stage: Stage,
        domain: Domain,
    ) {
        store
            .commit_decision(NewDecision {
                iteration_id,
                stage,
                domain,
                title: format!("Gate {stage:?}"),
                rationale: "Gate approved".to_owned(),
                constraint_json: json!({}),
                supersedes_decision_id: None,
            })
            .await
            .expect("gate decision");
    }

    async fn advance_to_master_packet(
        store: &HarnessStore,
        iteration_id: IterationId,
    ) -> Iteration {
        for stage in [
            Stage::Intake,
            Stage::PriorArt,
            Stage::Modifications,
            Stage::Feasibility,
        ] {
            commit_gate(store, iteration_id, stage, Domain::System).await;
            store
                .advance_iteration_stage(iteration_id, &[])
                .await
                .expect("advance");
        }
        for domain in Domain::SPECIALIST_DOMAINS {
            commit_gate(store, iteration_id, Stage::DomainEngineering, domain).await;
        }
        store
            .advance_iteration_stage(iteration_id, &Domain::SPECIALIST_DOMAINS)
            .await
            .expect("advance stage 4");
        commit_gate(store, iteration_id, Stage::IntegrationAudit, Domain::System).await;
        let (iteration, _) = store
            .advance_iteration_stage(iteration_id, &[])
            .await
            .expect("advance stage 5");
        iteration
    }

    #[tokio::test]
    async fn deterministic_output_with_fixed_timestamp() {
        let (store, _temp, iteration) = new_store("Deterministic Packet").await;
        let options = compile_options(false);

        let first = compile_master_packet(&store, iteration.id, &options)
            .await
            .expect("first compile");
        let second = compile_master_packet(&store, iteration.id, &options)
            .await
            .expect("second compile");

        assert!(first.pdf_bytes.starts_with(b"%PDF-"));
        assert!(first.page_count > 0);
        assert_eq!(first.pdf_bytes, second.pdf_bytes);
        assert_eq!(first.page_count, second.page_count);
        assert_eq!(first.pdf_blake3, second.pdf_blake3);
    }

    #[tokio::test]
    async fn cold_start_recompilation_matches_original() {
        let (store, _temp, iteration) = new_store("Cold Start Packet").await;
        let original = compile_master_packet(&store, iteration.id, &compile_options(true))
            .await
            .expect("compile");
        let typst_artifact = original
            .typst_source_artifact
            .clone()
            .expect("persisted TypstSource");
        assert!(original.packet_pdf_artifact.is_some());

        let recompiled = recompile_packet_from_cas(&store, &typst_artifact)
            .await
            .expect("cold-start compile");

        assert_eq!(original.pdf_bytes, recompiled.pdf_bytes);
        assert_eq!(original.pdf_blake3, recompiled.pdf_blake3);
        assert_eq!(original.page_count, recompiled.page_count);
        assert_eq!(
            original.virtual_asset_hashes,
            recompiled.virtual_asset_hashes
        );
    }

    #[tokio::test]
    async fn special_characters_and_missing_sections_compile() {
        let (store, _temp, iteration) = new_store("Project # $ @ < > * _ ` \\ ]").await;
        let stage3 = json!({
            "schema_version": "1.0",
            "feasibility_verdict": "Feasible",
            "verdict_rationale": "# $ @ < > * _ ` \\ { } | injection attempt",
            "selected_concept_id": "concept-#1",
            "system_budgets": {
                "mass_budget_g": {"allocated": 100.0, "limit": 150.0, "margin_pct": 33.0},
                "power_budget_w": {"allocated": 5.0, "limit": 10.0, "margin_pct": 50.0},
                "cost_budget_usd": {"allocated": 20.0, "limit": 30.0, "margin_pct": 33.0}
            },
            "subsystems": [],
            "initial_icd": {
                "icd_version": "1.0",
                "mechanical_interfaces": [],
                "electrical_interfaces": [],
                "software_interfaces": []
            },
            "criticality_matrix": []
        });
        seed(
            &store,
            iteration.id,
            SeedArtifact {
                stage: Stage::Feasibility,
                domain: Domain::System,
                kind: ArtifactKind::FeasibilityReport,
                logical_name: "stage3_feasibility.json",
                file_path: "stage3/stage3_feasibility.json",
                bytes: serde_json::to_vec(&stage3).expect("json"),
                mime_type: "application/json",
                metadata_json: json!({"model_id": "model # $ @", "prompt_version": "v<1>"}),
            },
        )
        .await;
        seed(
            &store,
            iteration.id,
            SeedArtifact {
                stage: Stage::DomainEngineering,
                domain: Domain::Pcb,
                kind: ArtifactKind::BomCsv,
                logical_name: "bom.csv",
                file_path: "stage4/bom.csv",
                bytes: br##"Ref,Value,Footprint,Qty,Unit Cost,Description
R1,10k,0603,1,0.10,"# $ @ < > * _ ` \ { } | injection"
"##
                .to_vec(),
                mime_type: "text/csv",
                metadata_json: json!({}),
            },
        )
        .await;
        seed(
            &store,
            iteration.id,
            SeedArtifact {
                stage: Stage::PriorArt,
                domain: Domain::System,
                kind: ArtifactKind::Other("bibtex".to_owned()),
                logical_name: "stage1_references.bib",
                file_path: "stage1/stage1_references.bib",
                bytes: br##"@article{weird, title = {A # $ @ < > * _ ` {nested} | title}, year = {2024}}
@article{broken, title = {unclosed
"##
                .to_vec(),
                mime_type: "application/x-bibtex",
                metadata_json: json!({}),
            },
        )
        .await;
        seed(
            &store,
            iteration.id,
            SeedArtifact {
                stage: Stage::IntegrationAudit,
                domain: Domain::System,
                kind: ArtifactKind::IntegrationReport,
                logical_name: "stage5_integration_report.md",
                file_path: "stage5/stage5_integration_report.md",
                bytes: b"# Stage 5\n\nOverall Stage 5 status: Failed.\n# $ @ < > * _ ` \\ { } | injection".to_vec(),
                mime_type: "text/markdown",
                metadata_json: json!({}),
            },
        )
        .await;
        store
            .commit_decision(NewDecision {
                iteration_id: iteration.id,
                stage: Stage::Intake,
                domain: Domain::System,
                title: "Scope # $ @ < > * _ ` \\ { } | approved".to_owned(),
                rationale: "Rationale with # $ @ < > * _ ` \\ { } | and a newline\nsecond line."
                    .to_owned(),
                constraint_json: json!({}),
                supersedes_decision_id: None,
            })
            .await
            .expect("decision");

        let compiled = compile_master_packet(&store, iteration.id, &compile_options(false))
            .await
            .expect("special-character packet");
        assert!(compiled.pdf_bytes.starts_with(b"%PDF-"));
        assert!(compiled.page_count > 0);

        let model = aggregate_packet_data(
            &store,
            iteration.id,
            &PacketAggregationOptions {
                snapshot_policy: SnapshotPolicy::Skip,
                include_cad_section_view: true,
                cad_snapshot_size: (128, 128),
                pcb_snapshot_size: (128, 128),
                generated_at: Some(fixed_time()),
            },
        )
        .await
        .expect("aggregate");
        let markdown = render_markdown_bundle(&model);
        assert!(markdown.contains("# Master Engineering Packet"));
        assert!(markdown.contains("Not Provided / Missing"));
        assert!(markdown.contains("\\#"));
    }

    #[tokio::test]
    async fn stage_six_fsm_completes_after_packet_persistence() {
        let (store, _temp, iteration) = new_store("Stage Six Packet").await;
        let iteration = advance_to_master_packet(&store, iteration.id).await;
        assert_eq!(iteration.current_stage, Stage::MasterPacket);

        let compiled = compile_master_packet(&store, iteration.id, &compile_options(true))
            .await
            .expect("compile at stage 6");
        assert!(compiled.typst_source_artifact.is_some());
        assert!(compiled.packet_pdf_artifact.is_some());

        store
            .commit_decision(NewDecision {
                iteration_id: iteration.id,
                stage: Stage::MasterPacket,
                domain: Domain::System,
                title: "Master packet approved".to_owned(),
                rationale: "Packet contains all required sections and evidence.".to_owned(),
                constraint_json: json!({}),
                supersedes_decision_id: None,
            })
            .await
            .expect("stage 6 decision");
        let (completed, outcome) = store
            .advance_iteration_stage(iteration.id, &[])
            .await
            .expect("complete iteration");

        assert!(matches!(outcome, TransitionOutcome::CompleteIteration));
        assert_eq!(completed.status, IterationStatus::Verified);
    }
}
