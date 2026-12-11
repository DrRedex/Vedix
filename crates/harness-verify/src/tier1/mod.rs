//! Tier 1 deterministic checks: mesh watertightness, mass/CoG, inter-part collisions,
//! analytical structural/thermal calculators, ERC/DRC grading, and unified verification.

pub mod analytical;
pub mod collision;
pub mod erc_drc;
pub mod mesh;

pub use analytical::{AnalyticalCheckKind, AnalyticalCheckSpec};

use std::fmt::Write as _;

use harness_core::{
    ArtifactId, Blake3Hash, CriticalityTier, StageVerificationWrite, VerificationStatus,
};
use nalgebra::Point3;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::error::VerifyError;

/// Millimetres per metre conversion factor.
pub const MM_TO_M: f64 = 1.0e-3;

/// Coincident-vertex weld tolerance in metres (`1 micrometre`).
pub const VERTEX_WELD_TOLERANCE_M: f64 = 1.0e-6;

/// Clearance epsilon in metres (`10 micrometres`).
pub const CLEARANCE_EPSILON_M: f64 = 1.0e-5;

/// Explicit source length unit for a mesh; units are never guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LengthUnit {
    Millimeters,
    Meters,
}

impl LengthUnit {
    /// Converts a scalar value in this unit to SI metres.
    #[must_use]
    pub const fn to_meters(self, value: f64) -> f64 {
        match self {
            Self::Millimeters => value * MM_TO_M,
            Self::Meters => value,
        }
    }
}

/// Triangle mesh supplied to Tier 1 geometry checks.
#[derive(Debug, Clone)]
pub struct MeshInput {
    pub part_id: String,
    pub unit: LengthUnit,
    pub positions: Vec<[f32; 3]>,
    pub indices: Vec<u32>,
    pub density_kg_m3: Option<f64>,
}

/// Deterministic manifold/watertightness and mass-property result in SI units.
#[derive(Debug, Clone, PartialEq)]
pub struct MeshMassPropertiesSi {
    pub part_id: String,
    pub is_watertight: bool,
    pub is_manifold: bool,
    pub has_inconsistent_winding: bool,
    pub is_inverted_winding: bool,
    pub open_boundary_edges: usize,
    pub non_manifold_edges: usize,
    pub inconsistent_winding_edges: usize,
    pub degenerate_triangles: usize,
    pub volume_m3: Option<f64>,
    pub mass_kg: Option<f64>,
    pub center_of_gravity_m: Option<[f64; 3]>,
}

/// Reference to one colliding triangle in a source mesh (vertices remain in source units).
#[derive(Debug, Clone, PartialEq)]
pub struct CollidingTriangleRef {
    pub mesh_index: usize,
    pub part_id: String,
    pub triangle_index: usize,
    pub vertices: [[f32; 3]; 3],
}

/// Pairwise minimum surface clearance between two parts.
#[derive(Debug, Clone, PartialEq)]
pub struct InterPartClearance {
    pub part_a: String,
    pub part_b: String,
    pub distance_m: f64,
    pub collides: bool,
}

/// Aggregate collision result for an assembly of meshes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CollisionCheckResult {
    pub colliding_triangles: Vec<CollidingTriangleRef>,
    pub pair_clearances: Vec<InterPartClearance>,
    pub min_inter_part_clearance_m: Option<f64>,
}

/// Converts colliding triangles into the renderer's collision overlay (source-unit coordinates).
#[must_use]
pub fn to_collision_overlay(colliding: &[CollidingTriangleRef]) -> harness_render::CollisionOverlay {
    let triangles = colliding
        .iter()
        .map(|tri| {
            [
                Point3::new(
                    tri.vertices[0][0],
                    tri.vertices[0][1],
                    tri.vertices[0][2],
                ),
                Point3::new(
                    tri.vertices[1][0],
                    tri.vertices[1][1],
                    tri.vertices[1][2],
                ),
                Point3::new(
                    tri.vertices[2][0],
                    tri.vertices[2][1],
                    tri.vertices[2][2],
                ),
            ]
        })
        .collect();
    harness_render::CollisionOverlay { triangles }
}

/// Shared input validation for mesh analysis and collision checks.
pub(crate) fn validate_mesh_input(mesh: &MeshInput) -> Result<(), VerifyError> {
    if mesh.indices.is_empty() {
        return Err(VerifyError::InvalidInput(format!(
            "part `{}` has no triangles",
            mesh.part_id
        )));
    }
    if mesh.indices.len() % 3 != 0 {
        return Err(VerifyError::InvalidInput(format!(
            "part `{}` has {} indices, which is not a multiple of 3",
            mesh.part_id,
            mesh.indices.len()
        )));
    }
    let vertex_count = mesh.positions.len();
    for (offset, &index) in mesh.indices.iter().enumerate() {
        if index as usize >= vertex_count {
            return Err(VerifyError::InvalidInput(format!(
                "part `{}` index[{offset}] = {index} is out of bounds for {vertex_count} vertices",
                mesh.part_id
            )));
        }
    }
    for (offset, position) in mesh.positions.iter().enumerate() {
        if !position.iter().all(|v| v.is_finite()) {
            return Err(VerifyError::InvalidInput(format!(
                "part `{}` vertex[{offset}] contains a non-finite coordinate: {position:?}",
                mesh.part_id
            )));
        }
    }
    if let Some(density) = mesh.density_kg_m3 {
        if !density.is_finite() || density <= 0.0 {
            return Err(VerifyError::InvalidInput(format!(
                "part `{}` density_kg_m3 must be finite and > 0 (got {density})",
                mesh.part_id
            )));
        }
    }
    Ok(())
}

/// Converts an input vertex to SI metres in `f64`.
pub(crate) fn vertex_to_si_f64(unit: LengthUnit, vertex: [f32; 3]) -> [f64; 3] {
    [
        unit.to_meters(f64::from(vertex[0])),
        unit.to_meters(f64::from(vertex[1])),
        unit.to_meters(f64::from(vertex[2])),
    ]
}

/// Converts an input vertex to SI metres in `f32` for `parry3d` queries.
pub(crate) fn vertex_to_si_f32(unit: LengthUnit, vertex: [f32; 3]) -> [f32; 3] {
    let factor = match unit {
        LengthUnit::Millimeters => 1.0e-3_f32,
        LengthUnit::Meters => 1.0,
    };
    [vertex[0] * factor, vertex[1] * factor, vertex[2] * factor]
}

/// Analyzes every mesh for watertightness, manifoldness, volume, mass, and CoG off the async runtime.
pub async fn analyze_meshes_async(
    meshes: Vec<MeshInput>,
    cancel: CancellationToken,
) -> Result<Vec<MeshMassPropertiesSi>, VerifyError> {
    tokio::task::spawn_blocking(move || mesh::analyze_meshes_blocking(meshes, &cancel))
        .await
        .map_err(|err| VerifyError::BlockingTaskJoin(err.to_string()))?
}

/// Checks every distinct part pair for collisions and exact minimum surface clearance off the runtime.
pub async fn check_collisions_async(
    meshes: Vec<MeshInput>,
    cancel: CancellationToken,
) -> Result<CollisionCheckResult, VerifyError> {
    tokio::task::spawn_blocking(move || collision::check_collisions_blocking(meshes, &cancel))
        .await
        .map_err(|err| VerifyError::BlockingTaskJoin(err.to_string()))?
}

/// One graded Tier 1 check with a human-readable summary and rich SI details.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerificationCheckItem {
    pub check_id: String,
    pub status: VerificationStatus,
    pub summary: String,
    pub details_json: Value,
}

/// Complete input bundle for [`run_tier1_verification`].
#[derive(Debug, Clone)]
pub struct Tier1CheckInput {
    pub artifact_id: ArtifactId,
    pub artifact_blake3_hash: Blake3Hash,
    pub meshes: Vec<MeshInput>,
    pub min_clearance_m: f64,
    pub analytical_checks: Vec<analytical::AnalyticalCheckSpec>,
    pub erc_drc_json: Option<Value>,
}

/// Aggregated Tier 1 verification output for one artifact.
#[derive(Debug, Clone)]
pub struct VerificationReport {
    pub artifact_id: ArtifactId,
    pub artifact_blake3_hash: Blake3Hash,
    pub tier: CriticalityTier,
    pub status: VerificationStatus,
    pub checks: Vec<VerificationCheckItem>,
    pub mass_properties: Vec<MeshMassPropertiesSi>,
    pub colliding_triangles: Vec<CollidingTriangleRef>,
    pub min_inter_part_clearance_m: Option<f64>,
    pub pcb_markers: Vec<harness_render::PcbMarker>,
    pub report_md: String,
}

impl VerificationReport {
    /// Renderer collision overlay preserving the exact source-unit colliding triangles.
    #[must_use]
    pub fn to_collision_overlay(&self) -> harness_render::CollisionOverlay {
        to_collision_overlay(&self.colliding_triangles)
    }

    /// Converts the report into the orchestrator's persistence envelope.
    #[must_use]
    pub fn to_stage_verification_write(&self) -> StageVerificationWrite {
        let mass_properties: Vec<Value> = self
            .mass_properties
            .iter()
            .map(|props| {
                json!({
                    "part_id": props.part_id,
                    "is_watertight": props.is_watertight,
                    "is_manifold": props.is_manifold,
                    "has_inconsistent_winding": props.has_inconsistent_winding,
                    "is_inverted_winding": props.is_inverted_winding,
                    "open_boundary_edges": props.open_boundary_edges,
                    "non_manifold_edges": props.non_manifold_edges,
                    "inconsistent_winding_edges": props.inconsistent_winding_edges,
                    "degenerate_triangles": props.degenerate_triangles,
                    "volume_m3": props.volume_m3,
                    "mass_kg": props.mass_kg,
                    "center_of_gravity_m": props.center_of_gravity_m,
                })
            })
            .collect();
        StageVerificationWrite {
            artifact_id: self.artifact_id,
            tier: self.tier,
            status: self.status,
            metrics_json: json!({
                "tier": self.tier.as_str(),
                "status": self.status.as_str(),
                "passed": self.status.is_passing(),
                "checks": self.checks,
                "mass_properties": mass_properties,
                "colliding_triangle_count": self.colliding_triangles.len(),
                "min_inter_part_clearance_m": self.min_inter_part_clearance_m,
                "pcb_markers": self.pcb_markers,
            }),
            report_md: self.report_md.clone(),
        }
    }
}

fn aggregate_status(checks: &[VerificationCheckItem]) -> VerificationStatus {
    let mut status = VerificationStatus::Passed;
    for check in checks {
        match check.status {
            VerificationStatus::Failed => return VerificationStatus::Failed,
            VerificationStatus::Warning => status = VerificationStatus::Warning,
            VerificationStatus::Passed => {}
        }
    }
    status
}

fn mesh_check(props: &MeshMassPropertiesSi) -> VerificationCheckItem {
    let status = if !props.is_watertight || !props.is_manifold {
        VerificationStatus::Failed
    } else if props.is_inverted_winding {
        VerificationStatus::Warning
    } else {
        VerificationStatus::Passed
    };
    let summary = if !props.is_watertight {
        format!(
            "Mesh `{}` is not watertight ({} open boundary edge(s), {} non-manifold edge(s)).",
            props.part_id, props.open_boundary_edges, props.non_manifold_edges
        )
    } else if !props.is_manifold {
        format!(
            "Mesh `{}` is not manifold ({} non-manifold edge(s), {} inconsistent winding edge(s)).",
            props.part_id, props.non_manifold_edges, props.inconsistent_winding_edges
        )
    } else if props.is_inverted_winding {
        format!(
            "Mesh `{}` is closed but its winding is inverted; volume/mass sign must be reviewed.",
            props.part_id
        )
    } else {
        format!("Mesh `{}` is watertight and manifold.", props.part_id)
    };
    VerificationCheckItem {
        check_id: format!("mesh:{}", props.part_id),
        status,
        summary,
        details_json: json!({
            "kind": "mesh_integrity",
            "part_id": props.part_id,
            "is_watertight": props.is_watertight,
            "is_manifold": props.is_manifold,
            "has_inconsistent_winding": props.has_inconsistent_winding,
            "is_inverted_winding": props.is_inverted_winding,
            "open_boundary_edges": props.open_boundary_edges,
            "non_manifold_edges": props.non_manifold_edges,
            "inconsistent_winding_edges": props.inconsistent_winding_edges,
            "degenerate_triangles": props.degenerate_triangles,
            "volume_m3": props.volume_m3,
            "mass_kg": props.mass_kg,
            "center_of_gravity_m": props.center_of_gravity_m,
        }),
    }
}

fn collision_check(
    result: &CollisionCheckResult,
    required_min_clearance_m: f64,
) -> VerificationCheckItem {
    let measured = result.min_inter_part_clearance_m;
    let clearance_violated = match measured {
        Some(clearance) => clearance + CLEARANCE_EPSILON_M < required_min_clearance_m,
        None => true,
    };
    let failed = !result.colliding_triangles.is_empty() || clearance_violated;
    let status = if failed {
        VerificationStatus::Failed
    } else {
        VerificationStatus::Passed
    };
    let measured_text = measured.map_or_else(
        || "no measurable clearance".to_owned(),
        |clearance| format!("{clearance:.6} m"),
    );
    let summary = if !result.colliding_triangles.is_empty() {
        format!(
            "Inter-part collision detected: {} colliding triangle(s); minimum surface clearance {} \
             (required >= {:.6} m).",
            result.colliding_triangles.len(),
            measured_text,
            required_min_clearance_m
        )
    } else if clearance_violated {
        format!(
            "Inter-part clearance {} is below the required {:.6} m.",
            measured_text, required_min_clearance_m
        )
    } else {
        format!(
            "No inter-part collisions; minimum surface clearance {} meets the required {:.6} m.",
            measured_text, required_min_clearance_m
        )
    };
    VerificationCheckItem {
        check_id: "inter_part_collision".to_owned(),
        status,
        summary,
        details_json: json!({
            "kind": "inter_part_collision",
            "colliding_triangle_count": result.colliding_triangles.len(),
            "min_inter_part_clearance_m": measured,
            "required_min_clearance_m": required_min_clearance_m,
            "pairs": result.pair_clearances.iter().map(|pair| json!({
                "part_a": pair.part_a,
                "part_b": pair.part_b,
                "distance_m": pair.distance_m,
                "collides": pair.collides,
            })).collect::<Vec<_>>(),
        }),
    }
}

fn render_report_md(report: &VerificationReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Tier 1 Verification Report");
    let _ = writeln!(out);
    let _ = writeln!(out, "- Artifact: `{}`", report.artifact_id);
    let _ = writeln!(out, "- BLAKE3: `{}`", report.artifact_blake3_hash);
    let _ = writeln!(out, "- Tier: `{}`", report.tier.as_str());
    let _ = writeln!(out, "- Overall status: **{}**", report.status.as_str());
    let _ = writeln!(out);

    let _ = writeln!(out, "## Checks");
    let _ = writeln!(out);
    let _ = writeln!(out, "| Check | Status | Summary |");
    let _ = writeln!(out, "| --- | --- | --- |");
    for check in &report.checks {
        let summary = check.summary.replace('|', "\\|");
        let _ = writeln!(
            out,
            "| `{}` | {} | {} |",
            check.check_id,
            check.status.as_str(),
            summary
        );
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "## Mass Properties");
    let _ = writeln!(out);
    if report.mass_properties.is_empty() {
        let _ = writeln!(out, "_No meshes analyzed._");
    } else {
        for props in &report.mass_properties {
            let volume = props.volume_m3.map_or_else(
                || "n/a".to_owned(),
                |value| format!("{value:.9} m^3"),
            );
            let mass = props
                .mass_kg
                .map_or_else(|| "n/a".to_owned(), |value| format!("{value:.9} kg"));
            let _ = writeln!(
                out,
                "- `{}`: watertight={}, manifold={}, volume={}, mass={}",
                props.part_id, props.is_watertight, props.is_manifold, volume, mass
            );
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "## Collisions");
    let _ = writeln!(out);
    match report.min_inter_part_clearance_m {
        Some(clearance) => {
            let _ = writeln!(
                out,
                "- Minimum inter-part clearance: {clearance:.6} m"
            );
        }
        None => {
            let _ = writeln!(out, "- Minimum inter-part clearance: n/a");
        }
    }
    let _ = writeln!(
        out,
        "- Colliding triangles: {}",
        report.colliding_triangles.len()
    );

    let _ = writeln!(out);
    let _ = writeln!(out, "## PCB Markers");
    let _ = writeln!(out);
    if report.pcb_markers.is_empty() {
        let _ = writeln!(out, "_No PCB markers._");
    } else {
        for marker in &report.pcb_markers {
            let _ = writeln!(
                out,
                "- `{}` at [{:.4}, {:.4}] mm: {}",
                marker.code, marker.position_mm[0], marker.position_mm[1], marker.message
            );
        }
    }

    out
}

fn run_tier1_blocking(
    input: Tier1CheckInput,
    cancel: &CancellationToken,
) -> Result<VerificationReport, VerifyError> {
    let Tier1CheckInput {
        artifact_id,
        artifact_blake3_hash,
        meshes,
        min_clearance_m,
        analytical_checks,
        erc_drc_json,
    } = input;

    if meshes.is_empty() && analytical_checks.is_empty() && erc_drc_json.is_none() {
        return Err(VerifyError::InvalidInput(
            "Tier 1 verification input is empty: provide meshes, analytical checks, or ERC/DRC JSON"
                .to_owned(),
        ));
    }
    if !min_clearance_m.is_finite() || min_clearance_m < 0.0 {
        return Err(VerifyError::InvalidInput(format!(
            "`min_clearance_m` must be finite and >= 0 (got {min_clearance_m})"
        )));
    }
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }

    let mut checks = Vec::new();

    let mass_properties = if meshes.is_empty() {
        Vec::new()
    } else {
        mesh::analyze_meshes_blocking(meshes.clone(), cancel)?
    };
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }
    for props in &mass_properties {
        checks.push(mesh_check(props));
    }

    let collision_result = if meshes.len() >= 2 {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        let result = collision::check_collisions_blocking(meshes.clone(), cancel)?;
        checks.push(collision_check(&result, min_clearance_m));
        result
    } else {
        CollisionCheckResult::default()
    };
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }

    for spec in &analytical_checks {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        checks.push(analytical::evaluate_check(spec)?);
    }

    let mut pcb_markers = Vec::new();
    if let Some(raw) = &erc_drc_json {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        let (item, mut markers) = erc_drc::evaluate_erc_drc(raw)?;
        checks.push(item);
        pcb_markers.append(&mut markers);
    }

    let status = aggregate_status(&checks);
    let mut report = VerificationReport {
        artifact_id,
        artifact_blake3_hash,
        tier: CriticalityTier::Tier1Heuristic,
        status,
        checks,
        mass_properties,
        colliding_triangles: collision_result.colliding_triangles,
        min_inter_part_clearance_m: collision_result.min_inter_part_clearance_m,
        pcb_markers,
        report_md: String::new(),
    };
    report.report_md = render_report_md(&report);
    Ok(report)
}

/// Runs the complete Tier 1 verification pipeline off the async runtime.
///
/// All CPU-bound mesh geometry, analytical calculations, and ERC/DRC parsing execute inside
/// `spawn_blocking`; cancellation is polled between stages.
pub async fn run_tier1_verification(
    input: Tier1CheckInput,
    cancel: CancellationToken,
) -> Result<VerificationReport, VerifyError> {
    tokio::task::spawn_blocking(move || run_tier1_blocking(input, &cancel))
        .await
        .map_err(|err| VerifyError::BlockingTaskJoin(err.to_string()))?
}
