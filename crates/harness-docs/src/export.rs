//! Reproducible Master Engineering Packet export: standalone PDFs and
//! self-contained `.zip` bundles with a BLAKE3-verified manifest.
//!
//! All archive paths are normalized and validated before they reach `zip`.
//! Entries are sorted lexicographically, duplicate targets are disambiguated
//! deterministically, and every entry uses a fixed ZIP timestamp. Writes go
//! through a temporary file in the destination directory followed by an atomic
//! rename, and verification rejects zip-slip, unlisted entries, and any digest
//! or size mismatch.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use harness_core::{Artifact, ArtifactId, ArtifactKind, Domain, IterationId, ProjectId, Stage};
use harness_store::HarnessStore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::bibtex::sanitize_bibtex_bundle;
use crate::compiler::CompiledPacket;
use crate::markdown::render_markdown_bundle;
use crate::model::{PacketDataModel, StageProvenanceEntry};

/// Current reproducible bundle schema version.
pub const BUNDLE_SCHEMA_VERSION: &str = "1.0";

/// Canonical archive path for the compiled packet PDF.
pub const PACKET_PDF_PATH: &str = "packet/master_engineering_packet.pdf";
/// Canonical archive path for the packet Typst source.
pub const PACKET_TYP_PATH: &str = "packet/master_engineering_packet.typ";
/// Canonical archive path for the Markdown companion bundle.
pub const PACKET_MARKDOWN_PATH: &str = "packet/master_engineering_packet.md";
/// Canonical archive path for the manifest.
pub const MANIFEST_PATH: &str = "manifest.json";

const FIXED_ZIP_YEAR: u16 = 2025;
const FIXED_ZIP_MONTH: u8 = 1;
const FIXED_ZIP_DAY: u8 = 1;

/// One file staged for a reproducible bundle.
#[derive(Debug, Clone)]
pub struct BundleEntry {
    /// Archive-relative path (validated before writing).
    pub archive_path: String,
    /// File bytes.
    pub bytes: Vec<u8>,
    /// Source artifact identifier, when applicable.
    pub artifact_id: Option<ArtifactId>,
    /// Source stage, when applicable.
    pub stage: Option<Stage>,
    /// Source domain, when applicable.
    pub domain: Option<Domain>,
    /// Artifact/record kind label.
    pub kind: String,
}

/// Input required to build or write a reproducible bundle.
#[derive(Debug, Clone)]
pub struct BundleExportInput {
    /// Aggregated packet data model.
    pub model: PacketDataModel,
    /// Compiled PDF bytes.
    pub packet_pdf: Vec<u8>,
    /// Compiled Typst source.
    pub packet_typ: String,
    /// Additional source/interchange/record entries read from CAS.
    pub extra_entries: Vec<BundleEntry>,
}

/// Export timing options.
#[derive(Debug, Clone, Default)]
pub struct BundleExportOptions {
    /// Deterministic manifest timestamp. `None` uses the wall clock.
    pub exported_at: Option<DateTime<Utc>>,
}

/// Manifest file entry with exact size and BLAKE3 checksum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFileEntry {
    /// Archive-relative path.
    pub archive_path: String,
    /// Byte size.
    pub size_bytes: u64,
    /// Lowercase BLAKE3 digest.
    pub blake3_hex: String,
    /// Source artifact identifier, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<ArtifactId>,
    /// Source stage, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<Stage>,
    /// Source domain, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<Domain>,
    /// Artifact/record kind label.
    pub kind: String,
}

/// Reproducible bundle manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleManifest {
    /// Schema version (`"1.0"`).
    pub schema_version: String,
    /// Export timestamp.
    pub exported_at: DateTime<Utc>,
    /// Project identifier.
    pub project_id: ProjectId,
    /// Project name.
    pub project_name: String,
    /// Iteration identifier.
    pub iteration_id: IterationId,
    /// Iteration version tag.
    pub version_tag: String,
    /// Parent iteration identifier, when branched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_iteration_id: Option<IterationId>,
    /// Parent iteration version tag, when branched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_version_tag: Option<String>,
    /// Branch stage, when branched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_stage: Option<Stage>,
    /// Root-to-current lineage tags.
    pub lineage_tags: Vec<String>,
    /// Prompt/model provenance.
    pub provenance: Vec<StageProvenanceEntry>,
    /// Files in the archive, excluding `manifest.json`, sorted by `archive_path`.
    pub files: Vec<ManifestFileEntry>,
}

/// Result of building a bundle in memory.
#[derive(Debug, Clone)]
pub struct BuiltBundle {
    /// ZIP bytes.
    pub bytes: Vec<u8>,
    /// Parsed manifest that was embedded in the ZIP.
    pub manifest: BundleManifest,
}

/// Result of writing a bundle atomically.
#[derive(Debug, Clone)]
pub struct BundleExportReport {
    /// Manifest embedded in the written archive.
    pub manifest: BundleManifest,
    /// BLAKE3 digest of the exact ZIP bytes.
    pub zip_blake3: String,
    /// ZIP byte size.
    pub size_bytes: u64,
    /// Written archive path.
    pub archive_path: PathBuf,
}

/// Export/verification error.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    /// Filesystem I/O failure.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// ZIP reader/writer failure.
    #[error("zip error: {0}")]
    Zip(#[from] zip::result::ZipError),
    /// JSON serialization/parse failure.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// SQLite/CAS failure while collecting artifacts.
    #[error("store error: {0}")]
    Store(#[from] harness_store::StoreError),
    /// Blocking export task failed.
    #[error("blocking export task failed: {0}")]
    Join(String),
    /// Archive path is unsafe.
    #[error("unsafe archive path `{path}`: {reason}")]
    UnsafePath {
        /// Rejected path.
        path: String,
        /// Reason.
        reason: String,
    },
    /// Manifest is absent.
    #[error("bundle is missing `manifest.json`")]
    MissingManifest,
    /// Manifest does not list an archive entry.
    #[error("archive entry `{0}` is not listed in the manifest")]
    UnlistedEntry(String),
    /// Manifest lists an entry absent from the archive.
    #[error("manifest entry `{0}` is missing from the archive")]
    MissingEntry(String),
    /// Manifest includes the manifest itself.
    #[error("manifest must not list `manifest.json` as a payload entry")]
    ManifestListsManifest,
    /// Manifest files are not strictly sorted.
    #[error("manifest files are not strictly sorted by archive path")]
    ManifestNotSorted,
    /// Duplicate archive entry.
    #[error("archive contains duplicate entry `{0}`")]
    DuplicateEntry(String),
    /// Unsupported manifest schema.
    #[error("unsupported bundle manifest schema `{0}`")]
    UnsupportedManifest(String),
    /// BLAKE3 mismatch.
    #[error("BLAKE3 mismatch for `{path}`: expected {expected}, actual {actual}")]
    HashMismatch {
        /// Entry path.
        path: String,
        /// Manifest digest.
        expected: String,
        /// Computed digest.
        actual: String,
    },
    /// Size mismatch.
    #[error("size mismatch for `{path}`: expected {expected} bytes, actual {actual} bytes")]
    SizeMismatch {
        /// Entry path.
        path: String,
        /// Manifest size.
        expected: u64,
        /// Actual size.
        actual: u64,
    },
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Builds deterministic ZIP bytes and the matching manifest.
///
/// # Errors
///
/// Returns [`ExportError`] for unsafe/duplicate paths, JSON failures, or ZIP
/// writer failures.
pub fn build_reproducible_bundle(
    input: &BundleExportInput,
    exported_at: DateTime<Utc>,
) -> Result<BuiltBundle, ExportError> {
    let mut entries = generated_entries(input)?;
    entries.extend(input.extra_entries.iter().cloned());
    normalize_and_disambiguate(&mut entries)?;

    let manifest = BundleManifest {
        schema_version: BUNDLE_SCHEMA_VERSION.to_owned(),
        exported_at,
        project_id: input.model.header.project_id,
        project_name: input.model.header.project_name.clone(),
        iteration_id: input.model.header.iteration_id,
        version_tag: input.model.header.version_tag.clone(),
        parent_iteration_id: input.model.header.parent_iteration_id,
        parent_version_tag: input.model.header.parent_version_tag.clone(),
        branch_stage: input.model.header.branch_stage,
        lineage_tags: input.model.header.lineage_tags.clone(),
        provenance: input.model.header.provenance.clone(),
        files: entries
            .iter()
            .map(|entry| ManifestFileEntry {
                archive_path: entry.archive_path.clone(),
                size_bytes: entry.bytes.len() as u64,
                blake3_hex: blake3::hash(&entry.bytes).to_hex().to_string(),
                artifact_id: entry.artifact_id,
                stage: entry.stage,
                domain: entry.domain,
                kind: entry.kind.clone(),
            })
            .collect(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    entries.push(BundleEntry {
        archive_path: MANIFEST_PATH.to_owned(),
        bytes: manifest_bytes,
        artifact_id: None,
        stage: None,
        domain: None,
        kind: "manifest".to_owned(),
    });
    entries.sort_by(|left, right| left.archive_path.cmp(&right.archive_path));

    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for entry in &entries {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(fixed_zip_timestamp())
            .unix_permissions(0o644);
        writer.start_file(&entry.archive_path, options)?;
        writer.write_all(&entry.bytes)?;
    }
    let cursor = writer.finish()?;

    Ok(BuiltBundle {
        bytes: cursor.into_inner(),
        manifest,
    })
}

/// Writes a bundle atomically to `dest`.
///
/// # Errors
///
/// Returns [`ExportError`] if building, syncing, or renaming fails.
pub fn write_reproducible_bundle(
    input: &BundleExportInput,
    dest: impl AsRef<Path>,
    exported_at: DateTime<Utc>,
) -> Result<BundleExportReport, ExportError> {
    let built = build_reproducible_bundle(input, exported_at)?;
    let zip_blake3 = blake3::hash(&built.bytes).to_hex().to_string();
    let size_bytes = built.bytes.len() as u64;
    let archive_path = dest.as_ref().to_path_buf();
    write_atomic(&archive_path, &built.bytes)?;
    Ok(BundleExportReport {
        manifest: built.manifest,
        zip_blake3,
        size_bytes,
        archive_path,
    })
}

/// Writes the compiled packet PDF atomically.
///
/// # Errors
///
/// Returns [`ExportError`] if the atomic write fails.
pub fn export_packet_pdf(
    compiled: &CompiledPacket,
    dest: impl AsRef<Path>,
) -> Result<(), ExportError> {
    write_atomic(dest.as_ref(), &compiled.pdf_bytes)
}

/// Collects CAS-backed source/interchange/record artifacts for a bundle.
///
/// # Errors
///
/// Returns [`ExportError`] for store/CAS failures.
pub async fn collect_bundle_entries(
    store: &HarnessStore,
    iteration_id: IterationId,
) -> Result<Vec<BundleEntry>, ExportError> {
    let artifacts = store
        .list_artifacts_for_iteration(iteration_id, None)
        .await?;
    let mut entries = Vec::new();
    for artifact in artifacts {
        let Some(archive_path) = archive_path_for_artifact(&artifact) else {
            continue;
        };
        let bytes = store.read_cas_bytes(&artifact.blake3_hash).await?;
        entries.push(BundleEntry {
            archive_path,
            bytes,
            artifact_id: Some(artifact.id),
            stage: Some(artifact.stage),
            domain: Some(artifact.domain),
            kind: artifact.kind.as_str().to_owned(),
        });
    }
    Ok(entries)
}

/// Collects artifacts, builds the bundle, and writes it atomically off the
/// async runtime.
///
/// # Errors
///
/// Returns [`ExportError`] for collection, build, or write failures.
pub async fn export_iteration_bundle(
    store: &HarnessStore,
    iteration_id: IterationId,
    model: &PacketDataModel,
    compiled: &CompiledPacket,
    dest: impl AsRef<Path>,
    options: &BundleExportOptions,
) -> Result<BundleExportReport, ExportError> {
    let extra_entries = collect_bundle_entries(store, iteration_id).await?;
    let input = BundleExportInput {
        model: model.clone(),
        packet_pdf: compiled.pdf_bytes.clone(),
        packet_typ: compiled.typst_source.clone(),
        extra_entries,
    };
    let dest = dest.as_ref().to_path_buf();
    let exported_at = options.exported_at.unwrap_or_else(Utc::now);
    tokio::task::spawn_blocking(move || write_reproducible_bundle(&input, &dest, exported_at))
        .await
        .map_err(|error| ExportError::Join(error.to_string()))?
}

/// Atomically writes `bytes` to `dest` via a temporary sibling file.
///
/// The temporary file is created in the destination parent, flushed and synced,
/// then renamed into place. Any failure removes the temporary file and leaves no
/// partial output.
///
/// # Errors
///
/// Returns [`ExportError::Io`] on parent creation, write, sync, or rename errors.
pub fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<(), ExportError> {
    let parent = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let file_name = dest
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("bundle");
    let temp_name = format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let temp_path = parent.join(temp_name);

    let result = (|| -> Result<(), ExportError> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp_path, dest)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

/// Verifies archive path safety, manifest coverage, sizes, and BLAKE3 digests.
///
/// # Errors
///
/// Returns [`ExportError`] for zip-slip paths, missing/unlisted entries,
/// duplicate entries, unsorted manifests, or size/hash mismatches.
pub fn verify_reproducible_bundle(path: impl AsRef<Path>) -> Result<BundleManifest, ExportError> {
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file)?;

    let manifest_bytes = {
        let mut manifest_file = archive
            .by_name(MANIFEST_PATH)
            .map_err(|_| ExportError::MissingManifest)?;
        let mut bytes = Vec::new();
        manifest_file.read_to_end(&mut bytes)?;
        bytes
    };
    let manifest: BundleManifest = serde_json::from_slice(&manifest_bytes)?;
    if manifest.schema_version != BUNDLE_SCHEMA_VERSION {
        return Err(ExportError::UnsupportedManifest(manifest.schema_version));
    }
    if manifest
        .files
        .windows(2)
        .any(|window| window[0].archive_path >= window[1].archive_path)
    {
        return Err(ExportError::ManifestNotSorted);
    }
    if manifest
        .files
        .iter()
        .any(|entry| entry.archive_path == MANIFEST_PATH)
    {
        return Err(ExportError::ManifestListsManifest);
    }

    let mut seen = BTreeSet::new();
    let mut contents = BTreeMap::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name().to_owned();
        validate_archive_name(&name)?;
        let enclosed = entry
            .enclosed_name()
            .ok_or_else(|| ExportError::UnsafePath {
                path: name.clone(),
                reason: "zip-slip or absolute path".to_owned(),
            })?;
        let enclosed = enclosed.to_string_lossy().replace('\\', "/");
        if enclosed != name {
            return Err(ExportError::UnsafePath {
                path: name,
                reason: "zip entry path is not canonically enclosed".to_owned(),
            });
        }
        if !seen.insert(name.clone()) {
            return Err(ExportError::DuplicateEntry(name));
        }
        if name == MANIFEST_PATH {
            continue;
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        contents.insert(name, bytes);
    }

    let manifest_paths: BTreeSet<String> = manifest
        .files
        .iter()
        .map(|entry| entry.archive_path.clone())
        .collect();
    for entry in &manifest.files {
        validate_archive_name(&entry.archive_path)?;
        let Some(bytes) = contents.get(&entry.archive_path) else {
            return Err(ExportError::MissingEntry(entry.archive_path.clone()));
        };
        let actual_size = bytes.len() as u64;
        if actual_size != entry.size_bytes {
            return Err(ExportError::SizeMismatch {
                path: entry.archive_path.clone(),
                expected: entry.size_bytes,
                actual: actual_size,
            });
        }
        let actual_hash = blake3::hash(bytes).to_hex().to_string();
        if actual_hash != entry.blake3_hex {
            return Err(ExportError::HashMismatch {
                path: entry.archive_path.clone(),
                expected: entry.blake3_hex.clone(),
                actual: actual_hash,
            });
        }
    }
    for path in contents.keys() {
        if !manifest_paths.contains(path) {
            return Err(ExportError::UnlistedEntry(path.clone()));
        }
    }

    Ok(manifest)
}

fn generated_entries(input: &BundleExportInput) -> Result<Vec<BundleEntry>, ExportError> {
    let markdown = render_markdown_bundle(&input.model);
    let bibtex = safe_bibtex(&input.model);
    let mut packet_json = serde_json::to_value(&input.model)?;
    packet_json["sanitized_bibtex"] = Value::String(bibtex.clone());
    let mut entries = vec![
        generated(
            PACKET_PDF_PATH,
            input.packet_pdf.clone(),
            "packet_pdf",
            Some(Stage::MasterPacket),
            Some(Domain::System),
        ),
        generated(
            PACKET_TYP_PATH,
            input.packet_typ.as_bytes().to_vec(),
            "typst_source",
            Some(Stage::MasterPacket),
            Some(Domain::System),
        ),
        generated(
            PACKET_MARKDOWN_PATH,
            markdown.into_bytes(),
            "markdown",
            Some(Stage::MasterPacket),
            Some(Domain::System),
        ),
        generated_json("data/packet.json", packet_json, "packet_data"),
        generated_json(
            "records/icd.json",
            input
                .model
                .icd_json
                .clone()
                .unwrap_or_else(|| json!({ "not_provided": true })),
            "icd_json",
        ),
        generated_json(
            "records/decision_ledger.json",
            serde_json::to_value(&input.model.decision_audit)?,
            "decision_ledger",
        ),
        generated_json(
            "records/verifications.json",
            serde_json::to_value(&input.model.verifications)?,
            "verifications",
        ),
        generated_json(
            "records/stage5_integration_report.json",
            serde_json::to_value(&input.model.stage5_audit)?,
            "stage5_integration_report",
        ),
    ];

    if !bibtex.is_empty() {
        entries.push(generated(
            "refs/stage1_references.bib",
            bibtex.into_bytes(),
            "bibtex",
            Some(Stage::PriorArt),
            Some(Domain::System),
        ));
    }
    for (path, bytes) in &input.model.figure_assets {
        entries.push(generated(
            path,
            bytes.clone(),
            "figure",
            Some(Stage::DomainEngineering),
            Some(Domain::System),
        ));
    }
    Ok(entries)
}

fn generated(
    path: &str,
    bytes: Vec<u8>,
    kind: &str,
    stage: Option<Stage>,
    domain: Option<Domain>,
) -> BundleEntry {
    BundleEntry {
        archive_path: path.to_owned(),
        bytes,
        artifact_id: None,
        stage,
        domain,
        kind: kind.to_owned(),
    }
}

fn generated_json(path: &str, value: Value, kind: &str) -> BundleEntry {
    generated(
        path,
        serde_json::to_vec_pretty(&value).unwrap_or_else(|_| b"{}".to_vec()),
        kind,
        None,
        None,
    )
}

fn safe_bibtex(model: &PacketDataModel) -> String {
    let source = if model.sanitized_bibtex.trim().is_empty() {
        model
            .stage1_prior_art
            .as_ref()
            .map(|prior_art| prior_art.bibtex_bundle())
            .unwrap_or_default()
    } else {
        model.sanitized_bibtex.clone()
    };
    sanitize_bibtex_bundle(&source).bibtex.replace('$', "\\$")
}

fn archive_path_for_artifact(artifact: &Artifact) -> Option<String> {
    let file = sanitize_component(if artifact.logical_name.trim().is_empty() {
        artifact.kind.as_str()
    } else {
        &artifact.logical_name
    });
    match &artifact.kind {
        ArtifactKind::CadScript => Some(format!("sources/cad/{file}")),
        ArtifactKind::PcbScript => Some(format!("sources/pcb/{file}")),
        ArtifactKind::SwSpec | ArtifactKind::OpenApiYaml => {
            Some(format!("sources/software/{file}"))
        }
        ArtifactKind::Step | ArtifactKind::Stl | ArtifactKind::ThreeMf | ArtifactKind::Gltf => {
            Some(format!("interchange/mechanical/{file}"))
        }
        ArtifactKind::KicadSch
        | ArtifactKind::KicadPcb
        | ArtifactKind::GerberZip
        | ArtifactKind::BomCsv
        | ArtifactKind::PnpCsv
        | ArtifactKind::ErcDrcJson => Some(format!("interchange/pcb/{file}")),
        ArtifactKind::DiagramSvg | ArtifactKind::RepoScaffoldZip => {
            Some(format!("interchange/software/{file}"))
        }
        ArtifactKind::SolverSpec | ArtifactKind::SolverLog => {
            Some(format!("records/solver/{file}"))
        }
        ArtifactKind::IntakeSpec
        | ArtifactKind::PriorArtBrief
        | ArtifactKind::TradeoffMatrix
        | ArtifactKind::FeasibilityReport => Some(format!("records/stage/{file}")),
        ArtifactKind::IcdJson
        | ArtifactKind::IntegrationReport
        | ArtifactKind::TypstSource
        | ArtifactKind::PacketPdf
        | ArtifactKind::Other(_) => None,
    }
}

fn sanitize_component(value: &str) -> String {
    let mut sanitized: String = value
        .trim()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    sanitized = sanitized.trim_start_matches('.').to_owned();
    while sanitized.contains("..") {
        sanitized = sanitized.replace("..", "_");
    }
    if sanitized.is_empty() || sanitized == MANIFEST_PATH {
        "artifact".to_owned()
    } else {
        sanitized
    }
}

fn normalize_and_disambiguate(entries: &mut [BundleEntry]) -> Result<(), ExportError> {
    for entry in entries.iter_mut() {
        entry.archive_path = normalize_archive_path(&entry.archive_path)?;
    }
    entries.sort_by(|left, right| {
        left.archive_path
            .cmp(&right.archive_path)
            .then_with(|| left.kind.cmp(&right.kind))
            .then_with(|| {
                left.artifact_id
                    .map(|id| id.to_string())
                    .cmp(&right.artifact_id.map(|id| id.to_string()))
            })
    });

    let mut used = BTreeSet::new();
    for entry in entries.iter_mut() {
        let base = entry.archive_path.clone();
        let mut candidate = base.clone();
        let mut attempt = 2u32;
        while used.contains(&candidate) {
            candidate = disambiguate_path(&base, attempt);
            attempt += 1;
        }
        used.insert(candidate.clone());
        entry.archive_path = candidate;
    }
    entries.sort_by(|left, right| left.archive_path.cmp(&right.archive_path));
    Ok(())
}

fn disambiguate_path(path: &str, attempt: u32) -> String {
    match path.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.contains('/') => {
            format!("{stem}-{attempt}.{extension}")
        }
        _ => format!("{path}-{attempt}"),
    }
}

fn normalize_archive_path(path: &str) -> Result<String, ExportError> {
    validate_archive_name(path)?;
    if path == MANIFEST_PATH {
        return Err(ExportError::UnsafePath {
            path: path.to_owned(),
            reason: "manifest.json is generated by the exporter".to_owned(),
        });
    }
    Ok(path.to_owned())
}

fn validate_archive_name(path: &str) -> Result<(), ExportError> {
    let reject = |reason: &str| ExportError::UnsafePath {
        path: path.to_owned(),
        reason: reason.to_owned(),
    };
    if path.is_empty() {
        return Err(reject("empty path"));
    }
    if path.contains('\0') {
        return Err(reject("NUL byte"));
    }
    if path.contains('\\') {
        return Err(reject("backslash path separator"));
    }
    if path.starts_with('/') {
        return Err(reject("absolute path"));
    }
    if path.len() >= 2 && path.as_bytes()[1] == b':' {
        return Err(reject("Windows drive prefix"));
    }
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(reject("empty, `.` or `..` path component"));
        }
    }
    Ok(())
}

fn fixed_zip_timestamp() -> zip::DateTime {
    zip::DateTime::from_date_and_time(FIXED_ZIP_YEAR, FIXED_ZIP_MONTH, FIXED_ZIP_DAY, 0, 0, 0)
        .expect("2025-01-01T00:00:00Z is a valid ZIP timestamp")
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use harness_store::HarnessStore;
    use std::io::{Cursor, Read, Write};

    use super::{
        build_reproducible_bundle, verify_reproducible_bundle, write_atomic,
        write_reproducible_bundle, BundleEntry, BundleExportInput, ExportError,
    };
    use crate::aggregator::{aggregate_packet_data, PacketAggregationOptions};
    use crate::snapshots::SnapshotPolicy;

    fn fixed_time() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap()
    }

    async fn sample_input() -> (BundleExportInput, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = HarnessStore::open_in_memory(temp.path().join("cas"))
            .await
            .expect("store");
        let (_project, iteration) = store
            .create_project_with_root_iteration("Bundle Test", "Export test", "v1.0")
            .await
            .expect("project");
        let model = aggregate_packet_data(
            &store,
            iteration.id,
            &PacketAggregationOptions {
                snapshot_policy: SnapshotPolicy::Skip,
                generated_at: Some(fixed_time()),
                ..PacketAggregationOptions::default()
            },
        )
        .await
        .expect("aggregate");
        let input = BundleExportInput {
            model,
            packet_pdf: b"%PDF-1.4 test".to_vec(),
            packet_typ: "= Packet".to_owned(),
            extra_entries: Vec::new(),
        };
        (input, temp)
    }

    fn entry(path: &str, bytes: &[u8]) -> BundleEntry {
        BundleEntry {
            archive_path: path.to_owned(),
            bytes: bytes.to_vec(),
            artifact_id: None,
            stage: None,
            domain: None,
            kind: "test".to_owned(),
        }
    }

    #[tokio::test]
    async fn rejects_unsafe_archive_paths() {
        let (mut input, _temp) = sample_input().await;
        for path in [
            "../evil.txt",
            "/absolute.txt",
            "C:\\evil.txt",
            "a\\b.txt",
            "a//b.txt",
        ] {
            input.extra_entries = vec![entry(path, b"evil")];
            let error = build_reproducible_bundle(&input, fixed_time()).expect_err("unsafe path");
            assert!(matches!(error, ExportError::UnsafePath { .. }));
        }
        input.extra_entries = vec![entry("manifest.json", b"evil")];
        assert!(matches!(
            build_reproducible_bundle(&input, fixed_time()),
            Err(ExportError::UnsafePath { .. })
        ));
    }

    #[tokio::test]
    async fn duplicate_paths_are_deterministically_disambiguated() {
        let (mut input, _temp) = sample_input().await;
        input.extra_entries = vec![
            entry("sources/cad/script.py", b"one"),
            entry("sources/cad/script.py", b"two"),
        ];
        let built = build_reproducible_bundle(&input, fixed_time()).expect("bundle");

        let paths: Vec<_> = built
            .manifest
            .files
            .iter()
            .map(|file| file.archive_path.as_str())
            .collect();
        assert!(paths.contains(&"sources/cad/script.py"));
        assert!(paths.contains(&"sources/cad/script-2.py"));
        assert!(paths.windows(2).all(|window| window[0] < window[1]));
    }

    #[tokio::test]
    async fn one_byte_tamper_is_detected() {
        let (input, temp) = sample_input().await;
        let original_path = temp.path().join("original.zip");
        write_reproducible_bundle(&input, &original_path, fixed_time()).expect("write");
        let tampered = tamper_zip_entry(&original_path, "records/icd.json");
        let tampered_path = temp.path().join("tampered.zip");
        std::fs::write(&tampered_path, tampered).expect("tampered bytes");

        let error = verify_reproducible_bundle(&tampered_path).expect_err("tamper detected");
        assert!(matches!(error, ExportError::HashMismatch { .. }));
    }

    #[tokio::test]
    async fn identical_inputs_produce_identical_zip_bytes() {
        let (input, _temp) = sample_input().await;
        let first = build_reproducible_bundle(&input, fixed_time()).expect("first");
        let second = build_reproducible_bundle(&input, fixed_time()).expect("second");

        assert_eq!(first.bytes, second.bytes);
        assert_eq!(
            blake3::hash(&first.bytes).to_hex().to_string(),
            blake3::hash(&second.bytes).to_hex().to_string()
        );
    }

    #[test]
    fn atomic_write_cleans_up_temporary_file_on_failure() {
        let temp = tempfile::tempdir().expect("tempdir");
        let target_dir = temp.path().join("target_dir");
        std::fs::create_dir(&target_dir).expect("target dir");

        let error = write_atomic(&target_dir, b"payload").expect_err("rename onto dir fails");
        assert!(matches!(error, ExportError::Io(_)));
        let leftovers: Vec<_> = std::fs::read_dir(temp.path())
            .expect("read temp")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".target_dir.tmp-")
            })
            .collect();
        assert!(leftovers.is_empty(), "temporary file was not cleaned up");
    }

    fn tamper_zip_entry(path: &std::path::Path, target: &str) -> Vec<u8> {
        let file = std::fs::File::open(path).expect("zip");
        let mut archive = zip::ZipArchive::new(file).expect("archive");
        let mut output = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut output);
            for index in 0..archive.len() {
                let mut entry = archive.by_index(index).expect("entry");
                let name = entry.name().to_owned();
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).expect("read");
                if name == target {
                    bytes[0] ^= 0xff;
                }
                let options = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated)
                    .last_modified_time(
                        zip::DateTime::from_date_and_time(2025, 1, 1, 0, 0, 0).expect("date"),
                    );
                writer.start_file(name, options).expect("start");
                writer.write_all(&bytes).expect("write");
            }
            writer.finish().expect("finish");
        }
        output.into_inner()
    }
}
