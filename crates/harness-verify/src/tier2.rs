//! Rust orchestration bridge for Tier 2 dedicated solver MCP calls.
//!
//! The bridge acquires a laptop-safe [`crate::scheduler::SolverExecutionGuard`] before touching
//! MCP or staging resources, clamps caller limits to the scheduler's effective limits, streams the
//! solver call through [`harness_mcp::McpHost`], re-validates every staged artifact, and persists
//! artifacts plus a Tier 2 verification record through an optional [`harness_core::StageStorePort`].

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::Utc;
use harness_core::orchestrator::DEFAULT_SOLVER_MCP_SERVER;
use harness_core::{
    ArtifactId, ArtifactKind, Blake3Hash, CriticalityTier, IterationId, Stage, StageArtifactWrite,
    StageStorePort, StageVerificationWrite, VerificationId, VerificationStatus,
};
use harness_mcp::{CallCorrelation, McpHost, ToolCallRequest};
use harness_render::{ColorMapKind, ScalarFieldOverlay};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::error::VerifyError;
use crate::scheduler::{ResourceLimits, ResourceScheduler, Tier2JobPermitRequest};

/// Stage that owns Tier 2 solver artifacts and verification records.
pub const TIER2_STAGE: Stage = Stage::IntegrationAudit;

/// Hard ceiling for any single staged artifact read by the trusted outer process.
pub const MAX_STAGED_ARTIFACT_BYTES: u64 = 128 * 1024 * 1024;

fn default_schema_version() -> String {
    "1.0".to_owned()
}

fn default_server_name() -> String {
    DEFAULT_SOLVER_MCP_SERVER.to_owned()
}

/// Solver backends supported by the Tier 2 solver MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SolverBackend {
    CalculixStructural,
    CalculixThermal,
    NgspiceTransient,
    #[serde(rename = "openfoam_cfd")]
    OpenFoamCfd,
}

impl SolverBackend {
    /// Canonical wire identifier used by `mcp-servers/solver`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CalculixStructural => "calculix_structural",
            Self::CalculixThermal => "calculix_thermal",
            Self::NgspiceTransient => "ngspice_transient",
            Self::OpenFoamCfd => "openfoam_cfd",
        }
    }
}

impl std::fmt::Display for SolverBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Explicit source geometry unit. Units are never guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GeometryUnit {
    #[serde(rename = "mm")]
    Millimeters,
    #[serde(rename = "m")]
    Meters,
}

/// Scalar field kinds understood by the solver MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SolverScalarKind {
    #[serde(rename = "von_mises_stress_pa")]
    VonMisesStressPa,
    #[serde(rename = "displacement_m")]
    DisplacementM,
    #[serde(rename = "temperature_k")]
    TemperatureK,
    #[serde(rename = "voltage_v")]
    VoltageV,
    #[serde(rename = "pressure_pa")]
    PressurePa,
}

/// Colormap names accepted by the Python solver spec validator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SolverColorMap {
    Viridis,
    Inferno,
    Turbo,
    Coolwarm,
}

/// Geometry inputs staged into the solver work directory.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolverGeometrySpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glb_file: Option<String>,
}

/// SI material properties accepted by the solver. Every supplied numeric value must be positive
/// (poisson ratio is validated over its physical range by the Python server).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolverMaterialSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub density_kg_m3: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub youngs_modulus_pa: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poisson_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yield_strength_pa: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal_conductivity_w_mk: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specific_heat_j_kgk: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal_expansion_per_k: Option<f64>,
}

/// Structural boundary conditions expressed in SI metres and newtons.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolverBoundaryCondition {
    pub fixed_box_min_m: [f64; 3],
    pub fixed_box_max_m: [f64; 3],
    pub load_box_min_m: [f64; 3],
    pub load_box_max_m: [f64; 3],
    pub force_n: [f64; 3],
}

/// Thermal boundary conditions expressed in SI metres, kelvin, and watts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolverThermalSpec {
    pub fixed_box_min_m: [f64; 3],
    pub fixed_box_max_m: [f64; 3],
    pub heat_box_min_m: [f64; 3],
    pub heat_box_max_m: [f64; 3],
    pub fixed_temperature_k: f64,
    pub heat_power_w: f64,
}

/// Headless ngspice transient configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolverSpiceSpec {
    pub netlist_file: String,
    pub step_s: f64,
    pub stop_s: f64,
    pub probe_nodes: Vec<String>,
}

/// Optional OpenFOAM case configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolverCfdSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solver: Option<String>,
}

/// Requested output scalar field and rendering metadata.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolverOutputSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colormap: Option<SolverColorMap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scalar_kind: Option<SolverScalarKind>,
}

/// Solver resource limits in the exact wire shape accepted by `spec.py`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolverLimitsSpec {
    pub max_threads: u64,
    pub niceness: u8,
    pub max_memory_mib: u64,
    pub timeout_ms: u64,
}

impl Default for SolverLimitsSpec {
    fn default() -> Self {
        Self {
            max_threads: 1,
            niceness: 0,
            max_memory_mib: 1_024,
            timeout_ms: 60_000,
        }
    }
}

/// Strongly typed strict-SI `SolverSpecV1` matching `mcp-servers/solver/src/vedix_mcp_solver/spec.py`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolverSpecV1 {
    #[serde(default = "default_schema_version")]
    pub schema_version: String,
    pub backend: SolverBackend,
    pub geometry_unit: GeometryUnit,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry: Option<SolverGeometrySpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub material: Option<SolverMaterialSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structural: Option<SolverBoundaryCondition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal: Option<SolverThermalSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub electrical: Option<SolverSpiceSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cfd: Option<SolverCfdSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<SolverOutputSpec>,
    pub limits: SolverLimitsSpec,
}

impl Default for SolverSpecV1 {
    fn default() -> Self {
        Self {
            schema_version: default_schema_version(),
            backend: SolverBackend::OpenFoamCfd,
            geometry_unit: GeometryUnit::Meters,
            geometry: None,
            material: None,
            structural: None,
            thermal: None,
            electrical: None,
            cfd: None,
            output: None,
            limits: SolverLimitsSpec::default(),
        }
    }
}

/// One validated Tier 2 solver request.
#[derive(Debug, Clone)]
pub struct Tier2SimulationRequest {
    pub job_id: Uuid,
    pub label: String,
    pub iteration_id: IterationId,
    pub target_artifact_id: ArtifactId,
    pub target_artifact_blake3_hash: Blake3Hash,
    pub server_name: String,
    pub spec: SolverSpecV1,
    pub colormap: ColorMapKind,
    pub human_confirmed: bool,
    pub estimated_duration_sec: Option<u64>,
    pub override_limits: Option<ResourceLimits>,
    pub expected_mesh_vertex_counts: Option<Vec<usize>>,
    pub correlation: CallCorrelation,
}

impl Default for Tier2SimulationRequest {
    fn default() -> Self {
        Self {
            job_id: Uuid::now_v7(),
            label: String::new(),
            iteration_id: IterationId::new(),
            target_artifact_id: ArtifactId::new(),
            target_artifact_blake3_hash: Blake3Hash::from_bytes([0_u8; 32]),
            server_name: default_server_name(),
            spec: SolverSpecV1::default(),
            colormap: ColorMapKind::Viridis,
            human_confirmed: false,
            estimated_duration_sec: None,
            override_limits: None,
            expected_mesh_vertex_counts: None,
            correlation: CallCorrelation::new(),
        }
    }
}

/// Artifact ingested from the solver staging directory and optionally persisted to the CAS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tier2IngestedArtifact {
    pub kind: ArtifactKind,
    pub logical_name: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub blake3_hash: Blake3Hash,
    pub persisted_artifact_id: Option<ArtifactId>,
}

/// Full result of one Tier 2 solver job and its verification record.
#[derive(Debug, Clone)]
pub struct Tier2SimulationResult {
    pub job_id: Uuid,
    pub backend: SolverBackend,
    pub sandbox_mode: String,
    pub duration_ms: u64,
    pub converged: bool,
    pub summary_metrics_si: Value,
    pub scalar_overlay: Option<ScalarFieldOverlay>,
    pub artifacts: Vec<Tier2IngestedArtifact>,
    pub verification_write: StageVerificationWrite,
    pub persisted_verification_id: Option<VerificationId>,
}

/// Parsed `solver_check_health` response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SolverHealthReport {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub gmsh_available: bool,
    #[serde(default)]
    pub ccx_available: bool,
    #[serde(default)]
    pub ngspice_available: bool,
    #[serde(default)]
    pub openfoam_available: bool,
    #[serde(default)]
    pub bwrap_available: bool,
    #[serde(default)]
    pub bwrap_path: Option<String>,
    #[serde(default)]
    pub allow_unsandboxed_dev: bool,
    #[serde(default)]
    pub versions: BTreeMap<String, String>,
}

/// Calls `solver_check_health` and parses its structured report fail-closed.
pub async fn check_solver_health(
    mcp_host: &dyn McpHost,
    server_name: &str,
    cancel: CancellationToken,
) -> Result<SolverHealthReport, VerifyError> {
    let outcome = mcp_host
        .call_tool(
            ToolCallRequest {
                server_name: server_name.to_owned(),
                tool_name: "solver_check_health".to_owned(),
                arguments: json!({}),
                timeout_ms: None,
                correlation: CallCorrelation::new(),
            },
            cancel,
        )
        .await
        .map_err(|err| VerifyError::Mcp(err.to_string()))?;

    let payload = outcome.result.structured_content.ok_or_else(|| VerifyError::SolverFailed {
        code: "INVALID_RESPONSE".to_owned(),
        message: "solver_check_health returned no structuredContent".to_owned(),
    })?;
    let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if outcome.result.is_error || !ok {
        let (code, message) = structured_error(&payload);
        return Err(VerifyError::SolverFailed { code, message });
    }
    serde_json::from_value(payload).map_err(|err| VerifyError::SolverFailed {
        code: "INVALID_RESPONSE".to_owned(),
        message: format!("invalid solver_check_health payload: {err}"),
    })
}

/// Runs one Tier 2 solver job end-to-end.
///
/// # Errors
///
/// Returns [`VerifyError::Scheduler`] before any MCP/staging work when human confirmation is
/// missing, [`VerifyError::Mcp`] for transport/protocol failures, [`VerifyError::SolverFailed`] for
/// structured solver failures, and staging/scalar/store errors for fail-closed post-processing.
pub async fn run_tier2_simulation(
    scheduler: &ResourceScheduler,
    mcp_host: &dyn McpHost,
    store: Option<&dyn StageStorePort>,
    req: Tier2SimulationRequest,
    cancel: CancellationToken,
) -> Result<Tier2SimulationResult, VerifyError> {
    let Tier2SimulationRequest {
        job_id,
        label,
        iteration_id,
        target_artifact_id,
        target_artifact_blake3_hash,
        server_name,
        spec,
        colormap,
        human_confirmed,
        estimated_duration_sec,
        override_limits,
        expected_mesh_vertex_counts,
        correlation,
    } = req;

    // 1. Acquire the laptop-safety guard BEFORE touching MCP or allocating staging resources.
    let guard = scheduler
        .acquire_tier2(
            Tier2JobPermitRequest {
                job_id,
                label,
                estimated_duration_sec,
                human_confirmed,
                override_limits,
            },
            &cancel,
        )
        .await?;
    let effective_limits = guard.effective_limits().clone();

    // 2. Caller limits can never exceed the scheduler's clamped effective limits.
    let mut effective_spec = spec;
    effective_spec.limits = SolverLimitsSpec {
        max_threads: effective_limits.max_solver_threads as u64,
        niceness: effective_limits.process_niceness,
        max_memory_mib: effective_limits.max_memory_mib,
        timeout_ms: effective_limits.wall_clock_timeout_ms,
    };

    // 3. Isolated staging directory, automatically deleted on every exit path including panic.
    let staging = tempfile::TempDir::new()
        .map_err(|err| VerifyError::StagingViolation(format!("failed to allocate staging dir: {err}")))?;
    let staging_root = staging.path().to_path_buf();
    let arguments = json!({
        "spec": effective_spec,
        "staging_dir": staging_root.to_string_lossy(),
        "colormap": colormap,
    });

    // 4. Execute the solver while holding the guard.
    let call_result = mcp_host
        .call_tool(
            ToolCallRequest {
                server_name,
                tool_name: "solver_run_simulation".to_owned(),
                arguments,
                timeout_ms: Some(effective_limits.wall_clock_timeout_ms),
                correlation,
            },
            cancel.clone(),
        )
        .await;

    // 5. Resume local inference immediately after the solver subprocess call finishes.
    drop(guard);

    let outcome = call_result.map_err(|err| VerifyError::Mcp(err.to_string()))?;

    // 6. Never fake green: structured errors and malformed success payloads both fail closed.
    let payload = outcome.result.structured_content.ok_or_else(|| VerifyError::SolverFailed {
        code: "INVALID_RESPONSE".to_owned(),
        message: "solver_run_simulation returned no structuredContent".to_owned(),
    })?;
    let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if outcome.result.is_error || !ok {
        let (code, message) = structured_error(&payload);
        return Err(VerifyError::SolverFailed { code, message });
    }
    let response: SolverRunResponse =
        serde_json::from_value(payload).map_err(|err| VerifyError::SolverFailed {
            code: "INVALID_RESPONSE".to_owned(),
            message: format!("invalid solver_run_simulation payload: {err}"),
        })?;

    // 7. Ingest files on the blocking pool (canonicalize, symlink/escape checks, BLAKE3, scalar
    //    overlay validation) while the TempDir remains alive in this async frame.
    let descriptors = response.artifacts.clone();
    let has_scalar_field = response.scalar_field.is_some();
    let ingest_root = staging_root.clone();
    let ingested = tokio::task::spawn_blocking(move || {
        ingest_staged_artifacts(
            &ingest_root,
            &descriptors,
            has_scalar_field,
            expected_mesh_vertex_counts,
        )
    })
    .await
    .map_err(|err| VerifyError::BlockingTaskJoin(err.to_string()))??;

    let IngestOutcome {
        mut artifacts,
        scalar_overlay,
    } = ingested;
    let status = if response.converged {
        VerificationStatus::Passed
    } else {
        VerificationStatus::Failed
    };
    let metrics_json = json!({
        "job_id": job_id.to_string(),
        "backend": response.backend,
        "sandbox_mode": response.sandbox_mode,
        "duration_ms": response.duration_ms,
        "converged": response.converged,
        "target_artifact_id": target_artifact_id.to_string(),
        "target_artifact_blake3_hash": target_artifact_blake3_hash,
        "summary_metrics_si": response.summary_metrics_si,
        "requested_at": Utc::now().to_rfc3339(),
    });
    let report_md = format!(
        "Tier 2 `{}` solver job `{}` {} in {} ms (sandbox: {}).",
        response.backend.as_str(),
        job_id,
        match status {
            VerificationStatus::Passed => "passed",
            VerificationStatus::Failed => "failed",
            VerificationStatus::Warning => "warned",
        },
        response.duration_ms,
        response.sandbox_mode,
    );
    let verification_write = StageVerificationWrite {
        artifact_id: target_artifact_id,
        tier: CriticalityTier::Tier2Solver,
        status,
        metrics_json,
        report_md,
    };

    // 8. Persist artifacts and the verification record when a store was supplied.
    let mut persisted_verification_id = None;
    if let Some(store) = store {
        for item in &mut artifacts {
            let write = StageArtifactWrite {
                iteration_id,
                stage: TIER2_STAGE,
                domain: item.artifact.kind.default_domain(),
                kind: item.artifact.kind.clone(),
                logical_name: item.artifact.logical_name.clone(),
                file_path: item.staging_path.clone(),
                bytes: std::mem::take(&mut item.bytes),
                mime_type: Some(item.artifact.mime_type.clone()),
                metadata_json: json!({
                    "source": "tier2_solver",
                    "job_id": job_id.to_string(),
                    "sandbox_mode": response.sandbox_mode,
                    "blake3_hex": item.artifact.blake3_hash.as_str(),
                }),
            };
            let artifact = store
                .store_artifact_bytes(write)
                .await
                .map_err(|err| VerifyError::Store(err.to_string()))?;
            item.artifact.persisted_artifact_id = Some(artifact.id);
        }
        let verification = store
            .record_verification(verification_write.clone())
            .await
            .map_err(|err| VerifyError::Store(err.to_string()))?;
        persisted_verification_id = Some(verification.id);
    }

    Ok(Tier2SimulationResult {
        job_id,
        backend: response.backend,
        sandbox_mode: response.sandbox_mode,
        duration_ms: response.duration_ms,
        converged: response.converged,
        summary_metrics_si: response.summary_metrics_si,
        scalar_overlay,
        artifacts: artifacts.into_iter().map(|item| item.artifact).collect(),
        verification_write,
        persisted_verification_id,
    })
}

fn structured_error(payload: &Value) -> (String, String) {
    let code = payload
        .get("error_code")
        .or_else(|| payload.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN")
        .to_owned();
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("solver returned an error without a message")
        .to_owned();
    (code, message)
}

#[derive(Debug, Deserialize)]
struct SolverRunResponse {
    backend: SolverBackend,
    sandbox_mode: String,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    converged: bool,
    #[serde(default)]
    summary_metrics_si: Value,
    #[serde(default)]
    scalar_field: Option<Value>,
    #[serde(default)]
    artifacts: Vec<ArtifactDescriptor>,
}

#[derive(Debug, Clone, Deserialize)]
struct ArtifactDescriptor {
    kind: String,
    #[serde(default)]
    logical_name: String,
    #[serde(default)]
    filename: String,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    size_bytes: u64,
    #[serde(default)]
    blake3_hex: Option<String>,
    staging_path: String,
}

#[derive(Debug, Deserialize)]
struct ScalarFieldFile {
    per_mesh_scalars: Vec<Vec<f32>>,
    min_value: f32,
    max_value: f32,
    unit_label: String,
    colormap: ColorMapKind,
}

struct IngestedStagedArtifact {
    artifact: Tier2IngestedArtifact,
    bytes: Vec<u8>,
    staging_path: String,
}

struct IngestOutcome {
    artifacts: Vec<IngestedStagedArtifact>,
    scalar_overlay: Option<ScalarFieldOverlay>,
}

fn ingest_staged_artifacts(
    staging_root: &Path,
    descriptors: &[ArtifactDescriptor],
    has_scalar_field: bool,
    expected_mesh_vertex_counts: Option<Vec<usize>>,
) -> Result<IngestOutcome, VerifyError> {
    let root_metadata = fs::symlink_metadata(staging_root).map_err(|err| {
        VerifyError::StagingViolation(format!(
            "staging root `{}` is unreadable: {err}",
            staging_root.display()
        ))
    })?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err(VerifyError::StagingViolation(format!(
            "staging root `{}` must be a real directory",
            staging_root.display()
        )));
    }
    let canonical_root = fs::canonicalize(staging_root).map_err(|err| {
        VerifyError::StagingViolation(format!(
            "failed to canonicalize staging root `{}`: {err}",
            staging_root.display()
        ))
    })?;

    let mut artifacts = Vec::with_capacity(descriptors.len());
    for descriptor in descriptors {
        let filename = if descriptor.filename.trim().is_empty() {
            Path::new(&descriptor.staging_path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            descriptor.filename.clone()
        };
        validate_artifact_filename(&filename)?;
        let logical_name = if descriptor.logical_name.trim().is_empty() {
            filename.clone()
        } else {
            descriptor.logical_name.clone()
        };

        let (canonical_path, bytes) =
            read_staged_file(Path::new(&descriptor.staging_path), &canonical_root)?;
        let hash = blake3::hash(&bytes);
        if let Some(expected_hex) = &descriptor.blake3_hex {
            let computed_hex = hash.to_hex().to_string();
            if !computed_hex.eq_ignore_ascii_case(expected_hex) {
                return Err(VerifyError::StagingViolation(format!(
                    "BLAKE3 mismatch for `{filename}`: response {expected_hex}, computed {computed_hex}"
                )));
            }
        }
        let size_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size_bytes > MAX_STAGED_ARTIFACT_BYTES {
            return Err(VerifyError::StagingViolation(format!(
                "artifact `{filename}` exceeds the {MAX_STAGED_ARTIFACT_BYTES}-byte cap"
            )));
        }
        if descriptor.size_bytes != 0 && descriptor.size_bytes != size_bytes {
            return Err(VerifyError::StagingViolation(format!(
                "artifact `{filename}` size mismatch: response {} bytes, read {size_bytes} bytes",
                descriptor.size_bytes
            )));
        }
        artifacts.push(IngestedStagedArtifact {
            artifact: Tier2IngestedArtifact {
                kind: ArtifactKind::from_name(&descriptor.kind),
                logical_name,
                filename,
                mime_type: descriptor
                    .mime_type
                    .clone()
                    .unwrap_or_else(|| "application/octet-stream".to_owned()),
                size_bytes,
                blake3_hash: Blake3Hash::from_bytes(*hash.as_bytes()),
                persisted_artifact_id: None,
            },
            bytes,
            staging_path: canonical_path.to_string_lossy().into_owned(),
        });
    }

    let scalar_overlay = if has_scalar_field {
        Some(parse_scalar_overlay(
            &artifacts,
            expected_mesh_vertex_counts.as_deref(),
        )?)
    } else {
        None
    };

    Ok(IngestOutcome {
        artifacts,
        scalar_overlay,
    })
}

fn validate_artifact_filename(filename: &str) -> Result<(), VerifyError> {
    if filename.trim().is_empty()
        || filename == "."
        || filename == ".."
        || filename.contains('/')
        || filename.contains('\\')
    {
        return Err(VerifyError::StagingViolation(format!(
            "invalid staged artifact filename `{filename}`"
        )));
    }
    Ok(())
}

fn read_staged_file(path: &Path, canonical_root: &Path) -> Result<(PathBuf, Vec<u8>), VerifyError> {
    let metadata = fs::symlink_metadata(path).map_err(|err| {
        VerifyError::StagingViolation(format!(
            "staged artifact `{}` is unreadable: {err}",
            path.display()
        ))
    })?;
    if metadata.file_type().is_symlink() {
        return Err(VerifyError::StagingViolation(format!(
            "staged artifact `{}` is a symlink",
            path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(VerifyError::StagingViolation(format!(
            "staged artifact `{}` is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_STAGED_ARTIFACT_BYTES {
        return Err(VerifyError::StagingViolation(format!(
            "staged artifact `{}` exceeds the {MAX_STAGED_ARTIFACT_BYTES}-byte cap",
            path.display()
        )));
    }
    let canonical = fs::canonicalize(path).map_err(|err| {
        VerifyError::StagingViolation(format!(
            "failed to canonicalize staged artifact `{}`: {err}",
            path.display()
        ))
    })?;
    if !canonical.starts_with(canonical_root) {
        return Err(VerifyError::StagingViolation(format!(
            "staged artifact `{}` escapes staging dir `{}`",
            path.display(),
            canonical_root.display()
        )));
    }
    let file = fs::File::open(&canonical).map_err(|err| {
        VerifyError::StagingViolation(format!(
            "failed to open staged artifact `{}`: {err}",
            canonical.display()
        ))
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_STAGED_ARTIFACT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| {
            VerifyError::StagingViolation(format!(
                "failed to read staged artifact `{}`: {err}",
                canonical.display()
            ))
        })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_STAGED_ARTIFACT_BYTES {
        return Err(VerifyError::StagingViolation(format!(
            "staged artifact `{}` grew past the {MAX_STAGED_ARTIFACT_BYTES}-byte cap",
            canonical.display()
        )));
    }
    Ok((canonical, bytes))
}

fn parse_scalar_overlay(
    artifacts: &[IngestedStagedArtifact],
    expected_mesh_vertex_counts: Option<&[usize]>,
) -> Result<ScalarFieldOverlay, VerifyError> {
    let scalar_artifact = artifacts.iter().find(|item| {
        item.artifact.kind.as_str() == "scalar_field"
            || item.artifact.filename == "scalar_field.json"
    });
    let Some(scalar_artifact) = scalar_artifact else {
        return Err(VerifyError::ScalarFieldInvalid(
            "solver returned `scalar_field` but staged no `scalar_field.json`".to_owned(),
        ));
    };
    let parsed: ScalarFieldFile = serde_json::from_slice(&scalar_artifact.bytes).map_err(|err| {
        VerifyError::ScalarFieldInvalid(format!("cannot deserialize scalar_field.json: {err}"))
    })?;

    if parsed.per_mesh_scalars.is_empty() {
        return Err(VerifyError::ScalarFieldInvalid(
            "`per_mesh_scalars` must contain at least one mesh".to_owned(),
        ));
    }
    for (mesh_index, mesh) in parsed.per_mesh_scalars.iter().enumerate() {
        for (vertex_index, value) in mesh.iter().enumerate() {
            if !value.is_finite() {
                return Err(VerifyError::ScalarFieldInvalid(format!(
                    "per_mesh_scalars[{mesh_index}][{vertex_index}] is NaN/Inf"
                )));
            }
        }
    }
    if !parsed.min_value.is_finite() || !parsed.max_value.is_finite() {
        return Err(VerifyError::ScalarFieldInvalid(
            "min_value/max_value must be finite".to_owned(),
        ));
    }
    if parsed.min_value > parsed.max_value {
        return Err(VerifyError::ScalarFieldInvalid(format!(
            "min_value ({}) exceeds max_value ({})",
            parsed.min_value, parsed.max_value
        )));
    }
    if parsed.unit_label.trim().is_empty() {
        return Err(VerifyError::ScalarFieldInvalid(
            "unit_label must be a non-empty SI unit".to_owned(),
        ));
    }
    if let Some(expected) = expected_mesh_vertex_counts {
        if expected.len() != parsed.per_mesh_scalars.len() {
            return Err(VerifyError::ScalarFieldInvalid(format!(
                "expected {} meshes but got {}",
                expected.len(),
                parsed.per_mesh_scalars.len()
            )));
        }
        for (mesh_index, (expected_count, mesh)) in
            expected.iter().zip(&parsed.per_mesh_scalars).enumerate()
        {
            if *expected_count != mesh.len() {
                return Err(VerifyError::ScalarFieldInvalid(format!(
                    "mesh {mesh_index} expected {expected_count} vertices but got {}",
                    mesh.len()
                )));
            }
        }
    }

    Ok(ScalarFieldOverlay {
        per_mesh_scalars: parsed.per_mesh_scalars,
        min_value: parsed.min_value,
        max_value: parsed.max_value,
        unit_label: parsed.unit_label,
        colormap: parsed.colormap,
    })
}
