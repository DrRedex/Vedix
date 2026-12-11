//! Zero-LLM deterministic Stage 5 cross-domain checks.
//!
//! Every parser and `parry3d` query runs inside [`tokio::task::spawn_blocking`] behind a
//! [`CancellationToken`]. Findings are authoritative: no semantic grader can upgrade them.

use std::collections::BTreeSet;
use std::io::{Cursor, Read};

use harness_core::{Domain, VerificationStatus};
use harness_render::pcb::parser::parse_kicad_pcb;
use harness_render::pcb::{PcbBoard, PcbGraphic, PcbLayer};
use nalgebra::Point3;
use parry3d::math::Isometry;
use parry3d::shape::TriMesh;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use zip::ZipArchive;

use super::CrossDomainIcdV2;
use crate::error::VerifyError;
use crate::tier1::{LengthUnit, MeshInput};

const EPSILON_MM: f64 = 1.0e-4;
const MAX_ZIP_ENTRY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_ZIP_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

/// Inputs required by the four mandatory deterministic Stage 5 checks.
#[derive(Debug, Clone, Default)]
pub struct Stage5DeterministicInput {
    pub icd: CrossDomainIcdV2,
    pub kicad_pcb_source: String,
    pub repo_scaffold_zip_bytes: Option<Vec<u8>>,
    pub enclosure_mesh: Option<MeshInput>,
}

/// One mandatory deterministic Stage 5 finding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeterministicCheckFinding {
    pub check_id: String,
    pub status: VerificationStatus,
    pub owning_domain: Domain,
    pub measured_si_or_mm: f64,
    pub limit_si_or_mm: f64,
    pub unit: String,
    pub message: String,
    pub evidence_json: Value,
}

impl DeterministicCheckFinding {
    fn passed(
        check_id: &str,
        owning_domain: Domain,
        measured: f64,
        limit: f64,
        unit: &str,
        message: String,
        evidence: Value,
    ) -> Self {
        Self {
            check_id: check_id.to_owned(),
            status: VerificationStatus::Passed,
            owning_domain,
            measured_si_or_mm: measured,
            limit_si_or_mm: limit,
            unit: unit.to_owned(),
            message,
            evidence_json: evidence,
        }
    }

    fn failed(
        check_id: &str,
        owning_domain: Domain,
        measured: f64,
        limit: f64,
        unit: &str,
        message: String,
        evidence: Value,
    ) -> Self {
        Self {
            check_id: check_id.to_owned(),
            status: VerificationStatus::Failed,
            owning_domain,
            measured_si_or_mm: measured,
            limit_si_or_mm: limit,
            unit: unit.to_owned(),
            message,
            evidence_json: evidence,
        }
    }
}

/// Runs all four deterministic checks on the blocking pool.
pub async fn run_deterministic_stage5_checks(
    input: Stage5DeterministicInput,
    cancel: CancellationToken,
) -> Result<Vec<DeterministicCheckFinding>, VerifyError> {
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }
    let blocking_cancel = cancel.clone();
    tokio::task::spawn_blocking(move || run_blocking(input, &blocking_cancel))
        .await
        .map_err(|err| VerifyError::BlockingTaskJoin(err.to_string()))?
}

fn run_blocking(
    input: Stage5DeterministicInput,
    cancel: &CancellationToken,
) -> Result<Vec<DeterministicCheckFinding>, VerifyError> {
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }
    if input.kicad_pcb_source.trim().is_empty() {
        return Err(VerifyError::IcdParse(
            "Stage 5 requires a non-empty .kicad_pcb source".to_owned(),
        ));
    }
    let board = parse_kicad_pcb(&input.kicad_pcb_source)
        .map_err(|err| VerifyError::IcdParse(format!("cannot parse .kicad_pcb: {err}")))?;
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }

    let mut findings = Vec::with_capacity(4);
    findings.push(pcb_cavity_clearance(
        &input.icd,
        &board,
        input.enclosure_mesh.as_ref(),
        cancel,
    )?);
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }
    findings.push(mounting_hole_alignment(&input.icd, cancel)?);
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }
    findings.push(power_rail_budget(&input.icd, cancel)?);
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }
    findings.push(hal_pinout_netlist_match(
        &input.icd,
        &board,
        input.repo_scaffold_zip_bytes.as_deref(),
        cancel,
    )?);
    Ok(findings)
}

fn pcb_cavity_clearance(
    icd: &CrossDomainIcdV2,
    board: &PcbBoard,
    enclosure_mesh: Option<&MeshInput>,
    cancel: &CancellationToken,
) -> Result<DeterministicCheckFinding, VerifyError> {
    let (outline_min, outline_max, outline_source) = pcb_outline_bounds_mm(icd, board);
    let cavity = &icd.mechanical.enclosure_cavity_mm;
    if cavity.min_mm.iter().any(|value| !value.is_finite())
        || cavity.max_mm.iter().any(|value| !value.is_finite())
        || (0..3).any(|axis| cavity.min_mm[axis] > cavity.max_mm[axis])
    {
        return Ok(DeterministicCheckFinding::failed(
            "pcb_cavity_clearance",
            Domain::Mechanical,
            0.0,
            icd.mechanical.min_clearance_mm,
            "mm",
            "Enclosure cavity bounds are malformed or inverted".to_owned(),
            json!({"cavity_min_mm": cavity.min_mm, "cavity_max_mm": cavity.max_mm}),
        ));
    }

    let z_bottom = -icd.pcb.max_component_height_bottom_mm;
    let z_top = icd.pcb.thickness_mm + icd.pcb.max_component_height_top_mm;
    if !z_bottom.is_finite() || !z_top.is_finite() || z_bottom > z_top {
        return Ok(DeterministicCheckFinding::failed(
            "pcb_cavity_clearance",
            Domain::Mechanical,
            0.0,
            icd.mechanical.min_clearance_mm,
            "mm",
            "PCB component-height envelope is malformed".to_owned(),
            json!({"z_bottom_mm": z_bottom, "z_top_mm": z_top}),
        ));
    }

    let mut env_min = [f64::INFINITY; 3];
    let mut env_max = [f64::NEG_INFINITY; 3];
    for x in [outline_min[0], outline_max[0]] {
        for y in [outline_min[1], outline_max[1]] {
            for z in [z_bottom, z_top] {
                if cancel.is_cancelled() {
                    return Err(VerifyError::Cancelled);
                }
                let point = icd
                    .coordinate_frame
                    .transform_pcb_to_enclosure(x, y, z);
                for axis in 0..3 {
                    env_min[axis] = env_min[axis].min(point[axis]);
                    env_max[axis] = env_max[axis].max(point[axis]);
                }
            }
        }
    }

    let mut clearance_mm = f64::INFINITY;
    for axis in 0..3 {
        let low = env_min[axis] - cavity.min_mm[axis];
        let high = cavity.max_mm[axis] - env_max[axis];
        clearance_mm = clearance_mm.min(low.min(high));
    }

    let mut mesh_clearance_value_mm = None;
    let mut mesh_collision = false;
    if let Some(mesh) = enclosure_mesh {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        let mesh_clearance = mesh_clearance_mm(mesh, env_min, env_max, cancel)?;
        mesh_clearance_value_mm = Some(mesh_clearance);
        mesh_collision = mesh_clearance <= 0.0;
        clearance_mm = clearance_mm.min(mesh_clearance);
    }

    let limit_mm = icd.mechanical.min_clearance_mm;
    let passed = !mesh_collision && clearance_mm + EPSILON_MM >= limit_mm;
    let message = if passed {
        format!("PCB envelope clears enclosure cavity by {clearance_mm:.6} mm")
    } else {
        format!(
            "PCB envelope clearance {clearance_mm:.6} mm is below required {limit_mm:.6} mm{}",
            if mesh_collision {
                " (enclosure mesh collision)"
            } else {
                ""
            }
        )
    };
    let evidence = json!({
        "outline_source": outline_source,
        "outline_min_mm": outline_min,
        "outline_max_mm": outline_max,
        "pcb_envelope_min_mm": env_min,
        "pcb_envelope_max_mm": env_max,
        "cavity_min_mm": cavity.min_mm,
        "cavity_max_mm": cavity.max_mm,
        "mesh_clearance_mm": mesh_clearance_value_mm,
        "mesh_collision": mesh_collision,
        "pcb_origin_in_enclosure_mm": icd.coordinate_frame.pcb_origin_in_enclosure_mm,
        "pcb_rotation_deg": icd.coordinate_frame.pcb_rotation_deg,
    });
    Ok(if passed {
        DeterministicCheckFinding::passed(
            "pcb_cavity_clearance",
            Domain::Mechanical,
            clearance_mm,
            limit_mm,
            "mm",
            message,
            evidence,
        )
    } else {
        DeterministicCheckFinding::failed(
            "pcb_cavity_clearance",
            Domain::Mechanical,
            clearance_mm,
            limit_mm,
            "mm",
            message,
            evidence,
        )
    })
}

fn pcb_outline_bounds_mm(
    icd: &CrossDomainIcdV2,
    board: &PcbBoard,
) -> ([f64; 2], [f64; 2], &'static str) {
    let mut points: Vec<[f64; 2]> = Vec::new();
    for graphic in &board.graphics {
        match graphic {
            PcbGraphic::Line {
                start_mm,
                end_mm,
                layer,
                ..
            } if *layer == PcbLayer::EdgeCuts => {
                points.push([f64::from(start_mm.x), f64::from(start_mm.y)]);
                points.push([f64::from(end_mm.x), f64::from(end_mm.y)]);
            }
            PcbGraphic::Rect {
                start_mm,
                end_mm,
                layer,
                ..
            } if *layer == PcbLayer::EdgeCuts => {
                let (x0, x1) = (f64::from(start_mm.x), f64::from(end_mm.x));
                let (y0, y1) = (f64::from(start_mm.y), f64::from(end_mm.y));
                points.extend([[x0, y0], [x1, y0], [x1, y1], [x0, y1]]);
            }
            PcbGraphic::Circle {
                center_mm,
                radius_mm,
                layer,
                ..
            } if *layer == PcbLayer::EdgeCuts => {
                let (cx, cy, r) = (
                    f64::from(center_mm.x),
                    f64::from(center_mm.y),
                    f64::from(*radius_mm),
                );
                points.extend([
                    [cx - r, cy - r],
                    [cx + r, cy - r],
                    [cx + r, cy + r],
                    [cx - r, cy + r],
                ]);
            }
            PcbGraphic::Poly {
                points_mm, layer, ..
            } if *layer == PcbLayer::EdgeCuts => {
                points.extend(
                    points_mm
                        .iter()
                        .map(|point| [f64::from(point.x), f64::from(point.y)]),
                );
            }
            _ => {}
        }
    }

    let source = if points.len() >= 2 {
        "kicad_pcb.EdgeCuts"
    } else {
        points = icd
            .pcb
            .outline_polygon_mm
            .iter()
            .map(|point| [point[0], point[1]])
            .collect();
        if points.len() >= 2 {
            "icd.pcb.outline_polygon_mm"
        } else {
            points = vec![
                [f64::from(board.bounds_mm.min.x), f64::from(board.bounds_mm.min.y)],
                [f64::from(board.bounds_mm.max.x), f64::from(board.bounds_mm.max.y)],
            ];
            "pcb.bounds_mm"
        }
    };

    let mut min = [f64::INFINITY; 2];
    let mut max = [f64::NEG_INFINITY; 2];
    for point in points {
        for axis in 0..2 {
            min[axis] = min[axis].min(point[axis]);
            max[axis] = max[axis].max(point[axis]);
        }
    }
    (min, max, source)
}

fn mesh_clearance_mm(
    mesh: &MeshInput,
    envelope_min_mm: [f64; 3],
    envelope_max_mm: [f64; 3],
    cancel: &CancellationToken,
) -> Result<f64, VerifyError> {
    if mesh.positions.len() < 3 || mesh.indices.len() < 3 || mesh.indices.len() % 3 != 0 {
        return Err(VerifyError::IcdParse(
            "enclosure mesh requires at least one triangle".to_owned(),
        ));
    }
    if mesh
        .indices
        .iter()
        .any(|index| *index as usize >= mesh.positions.len())
    {
        return Err(VerifyError::IcdParse(
            "enclosure mesh contains an out-of-bounds index".to_owned(),
        ));
    }

    let vertices: Vec<Point3<f32>> = mesh
        .positions
        .iter()
        .map(|position| {
            let [x, y, z] = vertex_to_si(mesh.unit, *position);
            Point3::new(x as f32, y as f32, z as f32)
        })
        .collect();
    let mut triangles = Vec::with_capacity(mesh.indices.len() / 3);
    for triangle in mesh.indices.chunks_exact(3) {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        triangles.push([triangle[0], triangle[1], triangle[2]]);
    }
    let enclosure = TriMesh::new(vertices, triangles);

    let min_m = [
        envelope_min_mm[0] / 1000.0,
        envelope_min_mm[1] / 1000.0,
        envelope_min_mm[2] / 1000.0,
    ];
    let max_m = [
        envelope_max_mm[0] / 1000.0,
        envelope_max_mm[1] / 1000.0,
        envelope_max_mm[2] / 1000.0,
    ];
    let pcb_box = box_trimesh(min_m, max_m);

    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }
    let identity = Isometry::<f32>::identity();
    let distance_m = parry3d::query::distance(&identity, &pcb_box, &identity, &enclosure)
        .map_err(|err| VerifyError::IcdParse(format!("mesh-mesh distance query failed: {err}")))?;
    Ok(f64::from(distance_m) * 1000.0)
}

fn vertex_to_si(unit: LengthUnit, position: [f32; 3]) -> [f64; 3] {
    [
        unit.to_meters(f64::from(position[0])),
        unit.to_meters(f64::from(position[1])),
        unit.to_meters(f64::from(position[2])),
    ]
}

fn box_trimesh(min_m: [f64; 3], max_m: [f64; 3]) -> TriMesh {
    let (x0, y0, z0) = (min_m[0] as f32, min_m[1] as f32, min_m[2] as f32);
    let (x1, y1, z1) = (max_m[0] as f32, max_m[1] as f32, max_m[2] as f32);
    let vertices = vec![
        Point3::new(x0, y0, z0),
        Point3::new(x1, y0, z0),
        Point3::new(x1, y1, z0),
        Point3::new(x0, y1, z0),
        Point3::new(x0, y0, z1),
        Point3::new(x1, y0, z1),
        Point3::new(x1, y1, z1),
        Point3::new(x0, y1, z1),
    ];
    let indices = vec![
        [0, 2, 1],
        [0, 3, 2],
        [4, 5, 6],
        [4, 6, 7],
        [0, 1, 5],
        [0, 5, 4],
        [1, 2, 6],
        [1, 6, 5],
        [2, 3, 7],
        [2, 7, 6],
        [3, 0, 4],
        [3, 4, 7],
    ];
    TriMesh::new(vertices, indices)
}

fn mounting_hole_alignment(
    icd: &CrossDomainIcdV2,
    cancel: &CancellationToken,
) -> Result<DeterministicCheckFinding, VerifyError> {
    let mut used = vec![false; icd.mechanical.mounting_holes.len()];
    let mut pairs = Vec::new();
    let mut unmatched_pcb = Vec::new();
    let mut diameter_mismatches = Vec::new();
    let mut worst_delta_mm = 0.0_f64;
    let mut worst_limit_mm = 0.0_f64;
    let mut failed = false;

    for pcb_hole in &icd.pcb.mounting_holes {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        let transformed = icd.coordinate_frame.transform_pcb_to_enclosure(
            pcb_hole.position_mm[0],
            pcb_hole.position_mm[1],
            0.0,
        );
        let exact_match = if pcb_hole.id.trim().is_empty() {
            None
        } else {
            icd.mechanical
                .mounting_holes
                .iter()
                .enumerate()
                .find(|(index, hole)| !used[*index] && hole.id == pcb_hole.id)
        };
        let matched = exact_match.or_else(|| {
            icd.mechanical
                .mounting_holes
                .iter()
                .enumerate()
                .filter(|(index, _)| !used[*index])
                .map(|(index, hole)| {
                    let dx = transformed[0] - hole.position_mm[0];
                    let dy = transformed[1] - hole.position_mm[1];
                    (index, hole, dx * dx + dy * dy)
                })
                .min_by(|left, right| {
                    left.2
                        .partial_cmp(&right.2)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(index, hole, _)| (index, hole))
        });

        let Some((mechanic_index, mechanic_hole)) = matched else {
            unused_or_duplicate(&mut unmatched_pcb, &pcb_hole.id, "unmatched_pcb_hole");
            failed = true;
            continue;
        };
        used[mechanic_index] = true;

        let dx = transformed[0] - mechanic_hole.position_mm[0];
        let dy = transformed[1] - mechanic_hole.position_mm[1];
        let delta_mm = (dx * dx + dy * dy).sqrt();
        let tolerance_mm = pcb_hole.tolerance_mm.max(mechanic_hole.tolerance_mm);
        worst_delta_mm = worst_delta_mm.max(delta_mm);
        worst_limit_mm = worst_limit_mm.max(tolerance_mm);

        let diameter_delta_mm = (pcb_hole.diameter_mm - mechanic_hole.diameter_mm).abs();
        let diameter_ok = pcb_hole.diameter_mm <= 0.0
            || mechanic_hole.diameter_mm <= 0.0
            || diameter_delta_mm <= tolerance_mm + EPSILON_MM;
        if !diameter_ok {
            diameter_mismatches.push(json!({
                "pcb_hole_id": pcb_hole.id,
                "mechanical_hole_id": mechanic_hole.id,
                "pcb_diameter_mm": pcb_hole.diameter_mm,
                "mechanical_diameter_mm": mechanic_hole.diameter_mm,
            }));
        }
        let pair_ok = delta_mm <= tolerance_mm + EPSILON_MM && diameter_ok;
        failed |= !pair_ok;
        pairs.push(json!({
            "pcb_hole_id": pcb_hole.id,
            "mechanical_hole_id": mechanic_hole.id,
            "transformed_position_mm": transformed,
            "mechanical_position_mm": mechanic_hole.position_mm,
            "delta_mm": delta_mm,
            "tolerance_mm": tolerance_mm,
            "diameter_delta_mm": diameter_delta_mm,
            "passed": pair_ok,
        }));
    }

    let extra_mechanical_holes: Vec<String> = icd
        .mechanical
        .mounting_holes
        .iter()
        .enumerate()
        .filter(|(index, _)| !used[*index])
        .map(|(_, hole)| hole.id.clone())
        .collect();
    failed |= !extra_mechanical_holes.is_empty() || !unmatched_pcb.is_empty();

    let message = if failed {
        format!(
            "Mounting-hole alignment failed: worst delta {worst_delta_mm:.6} mm, \
             unmatched PCB holes {:?}, extra mechanical holes {:?}",
            unmatched_pcb, extra_mechanical_holes
        )
    } else {
        format!("All mounting holes aligned; worst delta {worst_delta_mm:.6} mm")
    };
    let evidence = json!({
        "pairs": pairs,
        "unmatched_pcb_holes": unmatched_pcb,
        "extra_mechanical_holes": extra_mechanical_holes,
        "diameter_mismatches": diameter_mismatches,
    });
    Ok(if failed {
        DeterministicCheckFinding::failed(
            "mounting_hole_alignment",
            Domain::Mechanical,
            worst_delta_mm,
            worst_limit_mm,
            "mm",
            message,
            evidence,
        )
    } else {
        DeterministicCheckFinding::passed(
            "mounting_hole_alignment",
            Domain::Mechanical,
            worst_delta_mm,
            worst_limit_mm,
            "mm",
            message,
            evidence,
        )
    })
}

fn unused_or_duplicate(target: &mut Vec<String>, id: &str, fallback: &str) {
    if id.trim().is_empty() {
        target.push(fallback.to_owned());
    } else {
        target.push(id.to_owned());
    }
}

fn power_rail_budget(
    icd: &CrossDomainIcdV2,
    cancel: &CancellationToken,
) -> Result<DeterministicCheckFinding, VerifyError> {
    let mut rails = Vec::new();
    let mut worst_status = VerificationStatus::Passed;
    let mut worst_utilization = 0.0_f64;
    let defined_rails: BTreeSet<&str> = icd
        .electrical
        .power_rails
        .iter()
        .map(|rail| rail.rail_id.as_str())
        .collect();

    for rail in &icd.electrical.power_rails {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        let mut problems = Vec::new();
        if !rail.max_current_a.is_finite() || rail.max_current_a <= 0.0 {
            problems.push(format!(
                "invalid max_current_a {}",
                rail.max_current_a
            ));
        }
        let mut sum_peak = 0.0_f64;
        for consumer in &rail.consumers {
            if let Some(rail_id) = &consumer.rail_id {
                if !defined_rails.contains(rail_id.as_str()) {
                    problems.push(format!(
                        "consumer `{}` references undefined rail `{rail_id}`",
                        consumer.subsystem_id
                    ));
                }
            }
            if !consumer.peak_current_a.is_finite() || consumer.peak_current_a < 0.0 {
                problems.push(format!(
                    "consumer `{}` has invalid peak_current_a {}",
                    consumer.subsystem_id, consumer.peak_current_a
                ));
            } else {
                sum_peak += consumer.peak_current_a;
            }
        }
        let utilization = if rail.max_current_a > 0.0 && rail.max_current_a.is_finite() {
            sum_peak / rail.max_current_a
        } else {
            0.0
        };
        let status = if !problems.is_empty() || utilization > 1.0 {
            VerificationStatus::Failed
        } else if utilization > 0.85 {
            VerificationStatus::Warning
        } else {
            VerificationStatus::Passed
        };
        worst_status = max_status(worst_status, status);
        if utilization.is_finite() {
            worst_utilization = worst_utilization.max(utilization);
        }
        rails.push(json!({
            "rail_id": rail.rail_id,
            "net_name": rail.net_name,
            "sum_peak_current_a": sum_peak,
            "max_current_a": rail.max_current_a,
            "utilization": utilization,
            "status": status,
            "problems": problems,
        }));
    }

    let failed_rails = rails
        .iter()
        .filter(|rail| rail.get("status").and_then(Value::as_str) == Some("failed"))
        .count();
    let warning_rails = rails
        .iter()
        .filter(|rail| rail.get("status").and_then(Value::as_str) == Some("warning"))
        .count();
    let message = match worst_status {
        VerificationStatus::Failed => format!(
            "Power-rail budget failed: {failed_rails} failed rail(s), peak utilization {:.3}",
            worst_utilization
        ),
        VerificationStatus::Warning => format!(
            "Power-rail budget warning: {warning_rails} rail(s) above 85% utilization (peak {:.3})",
            worst_utilization
        ),
        VerificationStatus::Passed => {
            format!("All power rails within budget (peak utilization {worst_utilization:.3})")
        }
    };
    let evidence = json!({
        "rails": rails,
        "failed_rails": failed_rails,
        "warning_rails": warning_rails,
    });
    Ok(DeterministicCheckFinding {
        check_id: "power_rail_budget".to_owned(),
        status: worst_status,
        owning_domain: Domain::Pcb,
        measured_si_or_mm: worst_utilization,
        limit_si_or_mm: 1.0,
        unit: "ratio".to_owned(),
        message,
        evidence_json: evidence,
    })
}

fn hal_pinout_netlist_match(
    icd: &CrossDomainIcdV2,
    board: &PcbBoard,
    repo_scaffold_zip_bytes: Option<&[u8]>,
    cancel: &CancellationToken,
) -> Result<DeterministicCheckFinding, VerifyError> {
    let board_nets: BTreeSet<String> = board.nets.values().cloned().collect();
    let mut declared = Vec::new();
    for protocol in &icd.software.comms_protocols {
        for net in &protocol.signal_nets {
            declared.push((protocol.protocol_id.clone(), net.clone()));
        }
    }

    let mut missing_nets = Vec::new();
    let mut normalized_nets = Vec::new();
    for (protocol_id, net) in &declared {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        if board_nets.contains(net) {
            continue;
        }
        if board_nets
            .iter()
            .any(|board_net| board_net.eq_ignore_ascii_case(net))
        {
            normalized_nets.push(json!({
                "protocol_id": protocol_id,
                "declared_net": net,
                "matched_case_insensitively": true,
            }));
            continue;
        }
        missing_nets.push(net.clone());
    }

    let mut scaffold_checked = false;
    let mut scaffold_files = Vec::new();
    let mut missing_scaffold_symbols = Vec::new();
    let mut scaffold_error = None;
    if let Some(zip_bytes) = repo_scaffold_zip_bytes {
        scaffold_checked = true;
        match inspect_scaffold_zip(zip_bytes, &declared, cancel) {
            Ok(result) => {
                scaffold_files = result.files;
                missing_scaffold_symbols = result.missing_symbols;
                scaffold_error = result.error;
            }
            Err(err) => {
                scaffold_error = Some(err.to_string());
            }
        }
    }

    let mut problems = Vec::new();
    if !missing_nets.is_empty() {
        problems.push(format!("missing .kicad_pcb nets: {missing_nets:?}"));
    }
    if scaffold_checked {
        if let Some(error) = &scaffold_error {
            problems.push(format!("scaffold ZIP inspection failed: {error}"));
        }
        if scaffold_files.is_empty() && scaffold_error.is_none() {
            problems.push("scaffold ZIP contains no binding/protocol source files".to_owned());
        }
        if !missing_scaffold_symbols.is_empty() {
            problems.push(format!(
                "missing scaffold binding symbols: {missing_scaffold_symbols:?}"
            ));
        }
    }
    let failed = !problems.is_empty();
    let measured = (missing_nets.len() + missing_scaffold_symbols.len()) as f64;
    let message = if failed {
        format!("HAL pinout/netlist mismatch: {}", problems.join("; "))
    } else {
        format!(
            "All {} declared signal nets match the PCB netlist{}",
            declared.len(),
            if scaffold_checked {
                " and generated scaffold bindings"
            } else {
                ""
            }
        )
    };
    let evidence = json!({
        "declared_signal_nets": declared.iter().map(|(_, net)| net).collect::<Vec<_>>(),
        "missing_kicad_nets": missing_nets,
        "normalized_kicad_nets": normalized_nets,
        "scaffold_zip_checked": scaffold_checked,
        "scaffold_files": scaffold_files,
        "missing_scaffold_symbols": missing_scaffold_symbols,
        "scaffold_error": scaffold_error,
    });
    Ok(if failed {
        DeterministicCheckFinding::failed(
            "hal_pinout_netlist_match",
            Domain::Software,
            measured,
            0.0,
            "count",
            message,
            evidence,
        )
    } else {
        DeterministicCheckFinding::passed(
            "hal_pinout_netlist_match",
            Domain::Software,
            measured,
            0.0,
            "count",
            message,
            evidence,
        )
    })
}

struct ScaffoldInspection {
    files: Vec<String>,
    missing_symbols: Vec<String>,
    error: Option<String>,
}

fn inspect_scaffold_zip(
    bytes: &[u8],
    declared: &[(String, String)],
    cancel: &CancellationToken,
) -> Result<ScaffoldInspection, VerifyError> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))
        .map_err(|err| VerifyError::IcdParse(format!("invalid RepoScaffoldZip: {err}")))?;
    let mut files = Vec::new();
    let mut contents = String::new();
    let mut total_bytes = 0_u64;
    let mut error = None;

    for index in 0..archive.len() {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        let entry = archive
            .by_index(index)
            .map_err(|err| VerifyError::IcdParse(format!("cannot read ZIP entry: {err}")))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().replace('\\', "/");
        let lower = name.to_ascii_lowercase();
        let base = lower.rsplit('/').next().unwrap_or(&lower);
        let is_binding = lower.contains("icd_bindings")
            || lower.contains("/protocol.")
            || base.starts_with("protocol.")
            || base.starts_with("protocol_");
        if !is_binding {
            continue;
        }

        if entry.size() > MAX_ZIP_ENTRY_BYTES {
            error = Some(format!(
                "ZIP entry `{name}` exceeds {MAX_ZIP_ENTRY_BYTES} decompressed bytes"
            ));
            break;
        }
        let mut entry_bytes = Vec::new();
        entry
            .take(MAX_ZIP_ENTRY_BYTES + 1)
            .read_to_end(&mut entry_bytes)
            .map_err(|err| VerifyError::IcdParse(format!("cannot decompress ZIP entry: {err}")))?;
        total_bytes = total_bytes.saturating_add(entry_bytes.len() as u64);
        if total_bytes > MAX_ZIP_TOTAL_BYTES {
            error = Some(format!(
                "RepoScaffoldZip exceeds {MAX_ZIP_TOTAL_BYTES} decompressed bytes"
            ));
            break;
        }
        contents.push_str(&String::from_utf8_lossy(&entry_bytes));
        contents.push('\n');
        files.push(name);
    }

    let mut missing_symbols = Vec::new();
    if error.is_none() {
        let mut symbols = BTreeSet::new();
        for (protocol_id, net) in declared {
            symbols.insert(net.clone());
            if !protocol_id.trim().is_empty() {
                symbols.insert(protocol_id.clone());
            }
        }
        for symbol in symbols {
            if !contents.contains(&symbol) {
                missing_symbols.push(symbol);
            }
        }
    }

    let mut files_sorted = files;
    files_sorted.sort();
    files_sorted.dedup();
    Ok(ScaffoldInspection {
        files: files_sorted,
        missing_symbols,
        error,
    })
}

pub(crate) fn max_status(
    left: VerificationStatus,
    right: VerificationStatus,
) -> VerificationStatus {
    if severity_rank(right) > severity_rank(left) {
        right
    } else {
        left
    }
}

pub(crate) fn severity_rank(status: VerificationStatus) -> u8 {
    match status {
        VerificationStatus::Passed => 0,
        VerificationStatus::Warning => 1,
        VerificationStatus::Failed => 2,
    }
}
