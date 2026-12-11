//! Stage 4 domain models, MCP descriptor/error contracts, and shared `compile_and_ingest` helper
//! with independent Rust BLAKE3 verification and `tempfile::TempDir` staging cleanup.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::ids::{ArtifactId, IterationId, ThreadId};
use crate::models::{
    Artifact, ArtifactKind, CriticalityTier, Domain, Stage, TokenUsage, Verification,
    VerificationStatus,
};
use crate::orchestrator::{
    OrchestratorError, StageArtifactWrite, StageMcpCall, StageMcpPort, StageMcpResult,
    StageStorePort, StageVerificationWrite,
};

/// Non-retryable MCP error codes that immediately short-circuit the Stage 4 repair loop (0 retries).
pub const NON_RETRYABLE_MCP_ERROR_CODES: [&str; 3] =
    ["TOOLCHAIN_MISSING", "SANDBOX_VIOLATION", "INTERNAL_ERROR"];

/// Hard upper bound on Stage 4 repair retries (`CONTRACTS.md` Section 8).
pub const MAX_STAGE4_REPAIR_RETRIES: usize = 4;

/// Artifact descriptor returned by `cad`, `eda`, and `sw` MCP tools in `structuredContent.artifacts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpArtifactDescriptor {
    pub kind: String,
    pub logical_name: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub blake3_hex: String,
    pub staging_path: String,
    #[serde(default)]
    pub inline_utf8: Option<String>,
}

/// Diagnostic item inside [`McpToolErrorPayload`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolDiagnostic {
    pub severity: String,
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub location: Option<String>,
}

/// Uniform structured error payload returned by WP6 MCP servers (`CONTRACTS.md` Section 7.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolErrorPayload {
    pub error_code: String,
    pub message: String,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub column: Option<u32>,
    #[serde(default)]
    pub traceback: String,
    #[serde(default)]
    pub diagnostics: Vec<McpToolDiagnostic>,
    #[serde(default)]
    pub repair_hints: Vec<String>,
    #[serde(default)]
    pub sandbox_mode: String,
    #[serde(default)]
    pub duration_ms: u64,
}

impl McpToolErrorPayload {
    /// Returns `false` for non-retryable infrastructure/sandbox/internal errors (0 retries).
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        !NON_RETRYABLE_MCP_ERROR_CODES
            .iter()
            .any(|code| self.error_code.eq_ignore_ascii_case(code))
    }

    /// Extracts an [`McpToolErrorPayload`] from an MCP `CallToolResult`.
    #[must_use]
    pub fn from_mcp_result(res: &StageMcpResult) -> Self {
        if let Some(sc) = &res.structured_content {
            if let Ok(parsed) = serde_json::from_value::<Self>(sc.clone()) {
                return parsed;
            }
            if let Some(code) = sc.get("error_code").and_then(Value::as_str) {
                return Self {
                    error_code: code.to_owned(),
                    message: sc
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or(&res.text_content)
                        .to_owned(),
                    line: sc
                        .get("line")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok()),
                    column: sc
                        .get("column")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok()),
                    traceback: sc
                        .get("traceback")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    diagnostics: sc
                        .get("diagnostics")
                        .and_then(|d| serde_json::from_value(d.clone()).ok())
                        .unwrap_or_default(),
                    repair_hints: sc
                        .get("repair_hints")
                        .and_then(|h| serde_json::from_value(h.clone()).ok())
                        .unwrap_or_default(),
                    sandbox_mode: sc
                        .get("sandbox_mode")
                        .and_then(Value::as_str)
                        .unwrap_or("none")
                        .to_owned(),
                    duration_ms: sc
                        .get("duration_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(res.duration_ms),
                };
            }
        }

        Self {
            error_code: "INTERNAL_ERROR".to_owned(),
            message: if res.text_content.trim().is_empty() {
                "MCP tool returned an unstructured error".to_owned()
            } else {
                res.text_content.clone()
            },
            line: None,
            column: None,
            traceback: String::new(),
            diagnostics: Vec::new(),
            repair_hints: Vec::new(),
            sandbox_mode: "none".to_owned(),
            duration_ms: res.duration_ms,
        }
    }
}

/// Structured LLM output for Stage 4B Mechanical (CadQuery).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage4MechanicalOutput {
    pub logical_name: String,
    pub source_code: String,
    pub design_summary: String,
}

/// Structured LLM output for Stage 4B PCB (Typed Python -> KiCad S-expr).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage4PcbOutput {
    pub logical_name: String,
    pub source_code: String,
    pub design_summary: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage4SoftwareModule {
    pub name: String,
    pub responsibility: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage4SoftwareSpec {
    pub summary: String,
    pub modules: Vec<Stage4SoftwareModule>,
    pub state_machine: Vec<String>,
}

/// Structured LLM output for Stage 4B Software Architecture.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stage4SoftwareOutput {
    pub logical_name: String,
    pub target_stack: String,
    #[serde(default)]
    pub openapi_yaml: Option<String>,
    pub diagram_dot: String,
    pub sw_spec_json: Stage4SoftwareSpec,
    pub design_summary: String,
}

/// Structured LLM output for bounded Stage 4 repair attempts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage4RepairOutput {
    pub updated_content: String,
    pub repair_summary: String,
}

/// Live progress/transparency telemetry emitted on every Stage 4 compile/repair attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stage4AttemptEvent {
    pub attempt: usize,
    pub max_attempts: usize,
    pub domain: Domain,
    pub server_name: String,
    pub tool_name: String,
    pub succeeded: bool,
    pub error_code: Option<String>,
    pub message: String,
    pub duration_ms: u64,
}

/// Result returned by Stage 4 Phase 4A (`run_stage4_phase4a_icd`).
#[derive(Debug, Clone)]
pub struct Stage4IcdResult {
    pub icd_json: Value,
    pub icd_artifact: Artifact,
    pub verification: Option<Verification>,
    pub attempts: usize,
    pub total_usage: TokenUsage,
}

/// Result returned by Stage 4 Phase 4B (`run_stage4_domain`).
#[derive(Debug, Clone)]
pub struct Stage4DomainResult {
    pub domain: Domain,
    pub compile_passed: bool,
    pub source_artifact: Artifact,
    pub compiled_artifacts: Vec<Artifact>,
    pub primary_viewport_artifact: Option<Artifact>,
    pub verification: Option<Verification>,
    pub last_error: Option<McpToolErrorPayload>,
    pub attempts: usize,
    pub total_usage: TokenUsage,
}

/// Input parameters for [`compile_and_ingest`].
#[derive(Debug, Clone)]
pub struct CompileAndIngestRequest {
    pub iteration_id: IterationId,
    pub stage: Stage,
    pub domain: Domain,
    pub thread_id: ThreadId,
    pub server_name: String,
    pub tool_name: String,
    /// JSON object of tool arguments; `"staging_dir"` is injected automatically.
    pub arguments: Value,
    pub timeout_ms: Option<u64>,
    /// Optional fallback artifact ID (e.g., edited source script) if tool emits 0 artifacts.
    pub fallback_verification_artifact_id: Option<ArtifactId>,
    pub verification_tier: CriticalityTier,
}

/// Successful MCP compile + Rust BLAKE3 verification + CAS ingestion outcome.
#[derive(Debug, Clone)]
pub struct CompileAndIngestOutcome {
    pub structured_content: Value,
    pub ingested_artifacts: Vec<Artifact>,
    pub primary_viewport_artifact: Option<Artifact>,
    pub verification: Option<Verification>,
    pub raw_request_json: String,
    pub raw_response_json: String,
    pub duration_ms: u64,
}

/// Shared compile-and-ingest bridge used by both Stage 4 agents and WP2 `UiCommand::RecompileAndVerify`.
///
/// 1. Creates a fresh per-job `tempfile::TempDir` (`staging_dir`) cleaned up unconditionally on drop.
/// 2. Injects `"staging_dir"` into `arguments` and invokes the target MCP tool.
/// 3. On tool error, returns `Ok(Err(McpToolErrorPayload))` so callers can drive bounded repairs or UI logs.
/// 4. On success, reads every staged file from `staging_path`, enforces symlink/path-containment checks,
///    **independently recomputes BLAKE3 in Rust and asserts equality with `blake3_hex`**, ingests bytes
///    into WP1's BLAKE3 CAS, and records a [`Verification`] telemetry entry in SQLite.
pub async fn compile_and_ingest<S, M>(
    store: &S,
    mcp: &M,
    mut req: CompileAndIngestRequest,
    cancel: CancellationToken,
) -> Result<Result<CompileAndIngestOutcome, McpToolErrorPayload>, OrchestratorError>
where
    S: StageStorePort + ?Sized,
    M: StageMcpPort + ?Sized,
{
    let staging_temp = tempfile::Builder::new()
        .prefix("vedix_stage_")
        .tempdir()
        .map_err(|err| OrchestratorError::Store(format!("failed creating staging_dir: {err}")))?;
    let staging_root = std::fs::canonicalize(staging_temp.path()).map_err(|err| {
        OrchestratorError::Store(format!("failed canonicalizing staging_dir: {err}"))
    })?;

    let args_obj = req.arguments.as_object_mut().ok_or_else(|| {
        OrchestratorError::Mcp {
            server: req.server_name.clone(),
            tool: req.tool_name.clone(),
            message: "MCP tool arguments must be a JSON object".to_owned(),
        }
    })?;
    args_obj.insert(
        "staging_dir".to_owned(),
        Value::String(staging_root.to_string_lossy().into_owned()),
    );

    let mcp_res = mcp
        .call_tool(
            StageMcpCall {
                server_name: req.server_name.clone(),
                tool_name: req.tool_name.clone(),
                arguments: req.arguments,
                iteration_id: req.iteration_id,
                stage: req.stage,
                thread_id: req.thread_id,
                timeout_ms: req.timeout_ms,
            },
            cancel,
        )
        .await?;

    if mcp_res.is_error {
        return Ok(Err(McpToolErrorPayload::from_mcp_result(&mcp_res)));
    }

    let structured = mcp_res
        .structured_content
        .clone()
        .or_else(|| serde_json::from_str::<Value>(&mcp_res.text_content).ok())
        .unwrap_or_else(|| json!({}));

    let descriptors: Vec<McpArtifactDescriptor> = match structured.get("artifacts") {
        Some(Value::Array(arr)) => serde_json::from_value(Value::Array(arr.clone())).map_err(
            |err| OrchestratorError::Mcp {
                server: req.server_name.clone(),
                tool: req.tool_name.clone(),
                message: format!("invalid `artifacts` descriptor payload: {err}"),
            },
        )?,
        _ => Vec::new(),
    };

    let mut verified_blobs: Vec<(McpArtifactDescriptor, Vec<u8>)> =
        Vec::with_capacity(descriptors.len());

    for desc in descriptors {
        let candidate = PathBuf::from(&desc.staging_path);
        let meta = std::fs::symlink_metadata(&candidate).map_err(|err| {
            OrchestratorError::Mcp {
                server: req.server_name.clone(),
                tool: req.tool_name.clone(),
                message: format!("staged artifact `{}` unreadable: {err}", desc.filename),
            }
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(OrchestratorError::NonRetryableMcpError {
                server: req.server_name.clone(),
                tool: req.tool_name.clone(),
                error_code: "SANDBOX_VIOLATION".to_owned(),
                message: format!(
                    "staged artifact `{}` is a symlink or non-regular file",
                    desc.filename
                ),
            });
        }

        let canonical_file = std::fs::canonicalize(&candidate).map_err(|err| {
            OrchestratorError::Mcp {
                server: req.server_name.clone(),
                tool: req.tool_name.clone(),
                message: format!("failed canonicalizing `{}`: {err}", desc.filename),
            }
        })?;
        if !canonical_file.starts_with(&staging_root) {
            return Err(OrchestratorError::NonRetryableMcpError {
                server: req.server_name.clone(),
                tool: req.tool_name.clone(),
                error_code: "SANDBOX_VIOLATION".to_owned(),
                message: format!(
                    "staged path `{}` escaped staging_dir `{}`",
                    canonical_file.display(),
                    staging_root.display()
                ),
            });
        }

        let bytes = std::fs::read(&canonical_file).map_err(|err| OrchestratorError::Mcp {
            server: req.server_name.clone(),
            tool: req.tool_name.clone(),
            message: format!("failed reading staged artifact `{}`: {err}", desc.filename),
        })?;

        if (bytes.len() as u64) != desc.size_bytes {
            return Err(OrchestratorError::IntegrityMismatch {
                filename: desc.filename,
                expected: format!("{} bytes ({})", desc.size_bytes, desc.blake3_hex),
                actual: format!("{} bytes", bytes.len()),
            });
        }

        let actual_hex = blake3::hash(&bytes).to_hex().to_string();
        if !actual_hex.eq_ignore_ascii_case(desc.blake3_hex.trim()) {
            return Err(OrchestratorError::IntegrityMismatch {
                filename: desc.filename,
                expected: desc.blake3_hex,
                actual: actual_hex,
            });
        }

        verified_blobs.push((desc, bytes));
    }

    let mut ingested = Vec::with_capacity(verified_blobs.len());
    for (desc, bytes) in verified_blobs {
        let kind = ArtifactKind::from_name(&desc.kind);
        let art_domain = if req.domain == Domain::System {
            kind.default_domain()
        } else {
            req.domain
        };
        let file_path = format!("stage{}/{}/{}", req.stage.as_u8(), art_domain.as_str(), desc.filename);
        let metadata_json = build_artifact_metadata(&structured, &desc);
        let stored = store
            .store_artifact_bytes(StageArtifactWrite {
                iteration_id: req.iteration_id,
                stage: req.stage,
                domain: art_domain,
                kind,
                logical_name: desc.logical_name,
                file_path,
                bytes,
                mime_type: Some(desc.mime_type),
                metadata_json,
            })
            .await?;
        ingested.push(stored);
    }

    let primary_viewport_artifact = select_primary_viewport_artifact(req.domain, &ingested);
    let target_artifact_id = primary_viewport_artifact
        .as_ref()
        .or_else(|| ingested.first())
        .map(|a| a.id)
        .or(req.fallback_verification_artifact_id);

    let verification = if let Some(artifact_id) = target_artifact_id {
        let (status, metrics_json, report_md) =
            evaluate_verification(&req.server_name, &req.tool_name, &structured);
        Some(
            store
                .record_verification(StageVerificationWrite {
                    artifact_id,
                    tier: req.verification_tier,
                    status,
                    metrics_json,
                    report_md,
                })
                .await?,
        )
    } else {
        None
    };

    Ok(Ok(CompileAndIngestOutcome {
        structured_content: structured,
        ingested_artifacts: ingested,
        primary_viewport_artifact,
        verification,
        raw_request_json: mcp_res.raw_request_json,
        raw_response_json: mcp_res.raw_response_json,
        duration_ms: mcp_res.duration_ms,
    }))
}

fn build_artifact_metadata(structured: &Value, desc: &McpArtifactDescriptor) -> Value {
    let mut meta = serde_json::Map::new();
    meta.insert("filename".to_owned(), Value::String(desc.filename.clone()));
    if let Some(sb) = structured.get("sandbox_mode").cloned() {
        meta.insert("sandbox_mode".to_owned(), sb);
    }
    if let Some(geom) = structured.get("geometry_metadata").cloned() {
        meta.insert("geometry_metadata".to_owned(), geom);
    }
    if let Some(board) = structured.get("board_metadata").cloned() {
        meta.insert("board_metadata".to_owned(), board);
    }
    if let Some(erc) = structured.get("erc_drc").cloned() {
        meta.insert("erc_drc".to_owned(), erc);
    }
    Value::Object(meta)
}

fn select_primary_viewport_artifact(domain: Domain, artifacts: &[Artifact]) -> Option<Artifact> {
    let preferred: &[ArtifactKind] = match domain {
        Domain::Mechanical => &[ArtifactKind::Gltf, ArtifactKind::Step, ArtifactKind::Stl],
        Domain::Pcb => &[ArtifactKind::KicadPcb, ArtifactKind::KicadSch],
        Domain::Software | Domain::System => &[ArtifactKind::DiagramSvg, ArtifactKind::IcdJson],
    };
    for kind in preferred {
        if let Some(found) = artifacts.iter().find(|a| &a.kind == kind) {
            return Some(found.clone());
        }
    }
    None
}

fn evaluate_verification(
    server_name: &str,
    tool_name: &str,
    structured: &Value,
) -> (VerificationStatus, Value, String) {
    if let Some(erc_drc) = structured.get("erc_drc") {
        let executed = erc_drc
            .get("executed_with_kicad_cli")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let passed = erc_drc
            .get("passed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let erc_errors = erc_drc.get("erc_errors").and_then(Value::as_u64).unwrap_or(0);
        let drc_errors = erc_drc.get("drc_errors").and_then(Value::as_u64).unwrap_or(0);
        let unconnected = erc_drc
            .get("unconnected_items")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let warnings = erc_drc
            .get("erc_warnings")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + erc_drc
                .get("drc_warnings")
                .and_then(Value::as_u64)
                .unwrap_or(0);

        let status = if !executed || !passed || erc_errors > 0 || drc_errors > 0 || unconnected > 0
        {
            VerificationStatus::Failed
        } else if warnings > 0 {
            VerificationStatus::Warning
        } else {
            VerificationStatus::Passed
        };

        let report = format!(
            "EDA `{server_name}/{tool_name}`: executed_with_kicad_cli={executed}, passed={passed}, erc_errors={erc_errors}, drc_errors={drc_errors}, unconnected={unconnected}, warnings={warnings}"
        );
        return (status, structured.clone(), report);
    }

    if let Some(geom) = structured.get("geometry_metadata") {
        let watertight = geom
            .get("is_watertight")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let solids = geom.get("solid_count").and_then(Value::as_u64).unwrap_or(0);
        let faces = geom.get("face_count").and_then(Value::as_u64).unwrap_or(0);
        let vol = geom.get("volume_mm3").and_then(Value::as_f64).unwrap_or(0.0);
        let status = if watertight {
            VerificationStatus::Passed
        } else {
            VerificationStatus::Warning
        };
        let report = format!(
            "CAD `{server_name}/{tool_name}`: watertight={watertight}, solids={solids}, faces={faces}, volume_mm3={vol:.2}"
        );
        return (status, structured.clone(), report);
    }

    let warn_count = structured
        .get("warnings")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let status = if warn_count > 0 {
        VerificationStatus::Warning
    } else {
        VerificationStatus::Passed
    };
    let report = format!("SW `{server_name}/{tool_name}`: ok (warnings={warn_count})");
    (status, structured.clone(), report)
}
