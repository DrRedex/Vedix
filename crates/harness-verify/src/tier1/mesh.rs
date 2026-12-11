//! Deterministic mesh watertightness/manifold analysis and SI mass properties.

use std::collections::HashMap;

use tokio_util::sync::CancellationToken;

use super::{
    validate_mesh_input, vertex_to_si_f64, MeshInput, MeshMassPropertiesSi,
    VERTEX_WELD_TOLERANCE_M,
};
use crate::error::VerifyError;

type CellKey = (i64, i64, i64);

fn cell_of(point: [f64; 3]) -> CellKey {
    let to_cell = |v: f64| (v / VERTEX_WELD_TOLERANCE_M).floor() as i64;
    (to_cell(point[0]), to_cell(point[1]), to_cell(point[2]))
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn distance_squared(a: [f64; 3], b: [f64; 3]) -> f64 {
    let d = sub(a, b);
    dot(d, d)
}

/// Welds coincident vertices with a deterministic 27-neighbour spatial hash.
///
/// Returns `(welded_vertices, original_to_welded)`.
fn weld_vertices(vertices: &[[f64; 3]]) -> (Vec<[f64; 3]>, Vec<usize>) {
    let tolerance_squared = VERTEX_WELD_TOLERANCE_M * VERTEX_WELD_TOLERANCE_M;
    let mut cells: HashMap<CellKey, Vec<usize>> = HashMap::new();
    let mut welded: Vec<[f64; 3]> = Vec::with_capacity(vertices.len());
    let mut remap = Vec::with_capacity(vertices.len());

    for &vertex in vertices {
        let (cx, cy, cz) = cell_of(vertex);
        let mut matched = None;

        'search: for dx in -1_i64..=1 {
            for dy in -1_i64..=1 {
                for dz in -1_i64..=1 {
                    let key = (cx + dx, cy + dy, cz + dz);
                    if let Some(candidates) = cells.get(&key) {
                        for &candidate in candidates {
                            if distance_squared(welded[candidate], vertex) <= tolerance_squared {
                                matched = Some(candidate);
                                break 'search;
                            }
                        }
                    }
                }
            }
        }

        match matched {
            Some(index) => remap.push(index),
            None => {
                let index = welded.len();
                welded.push(vertex);
                cells.entry((cx, cy, cz)).or_default().push(index);
                remap.push(index);
            }
        }
    }

    (welded, remap)
}

fn aabb_origin(vertices: &[[f64; 3]]) -> [f64; 3] {
    let mut min = [f64::INFINITY; 3];
    let mut max = [f64::NEG_INFINITY; 3];
    for vertex in vertices {
        min[0] = min[0].min(vertex[0]);
        min[1] = min[1].min(vertex[1]);
        min[2] = min[2].min(vertex[2]);
        max[0] = max[0].max(vertex[0]);
        max[1] = max[1].max(vertex[1]);
        max[2] = max[2].max(vertex[2]);
    }
    [
        (min[0] + max[0]) * 0.5,
        (min[1] + max[1]) * 0.5,
        (min[2] + max[2]) * 0.5,
    ]
}

fn analyze_one(mesh: &MeshInput) -> Result<MeshMassPropertiesSi, VerifyError> {
    validate_mesh_input(mesh)?;

    let si_vertices: Vec<[f64; 3]> = mesh
        .positions
        .iter()
        .map(|&position| vertex_to_si_f64(mesh.unit, position))
        .collect();
    let (welded, remap) = weld_vertices(&si_vertices);
    let origin = aabb_origin(&welded);

    let total_triangles = mesh.indices.len() / 3;
    let mut degenerate_triangles = 0_usize;
    let mut undirected_edges: HashMap<(u32, u32), u32> = HashMap::new();
    let mut directed_edges: HashMap<(u32, u32), u32> = HashMap::new();
    let mut signed_volume = 0.0_f64;
    let mut weighted_centroid_sum = [0.0_f64; 3];

    for triangle in mesh.indices.chunks_exact(3) {
        let a = remap[triangle[0] as usize];
        let b = remap[triangle[1] as usize];
        let c = remap[triangle[2] as usize];
        if a == b || b == c || c == a {
            degenerate_triangles += 1;
            continue;
        }
        let a32 = u32::try_from(a).unwrap_or(u32::MAX);
        let b32 = u32::try_from(b).unwrap_or(u32::MAX);
        let c32 = u32::try_from(c).unwrap_or(u32::MAX);
        for (from, to) in [(a32, b32), (b32, c32), (c32, a32)] {
            let undirected = (from.min(to), from.max(to));
            *undirected_edges.entry(undirected).or_insert(0) += 1;
            *directed_edges.entry((from, to)).or_insert(0) += 1;
        }

        let pa = sub(welded[a], origin);
        let pb = sub(welded[b], origin);
        let pc = sub(welded[c], origin);
        let contribution = dot(pa, cross(pb, pc)) / 6.0;
        signed_volume += contribution;
        weighted_centroid_sum[0] += contribution * (pa[0] + pb[0] + pc[0]) * 0.25;
        weighted_centroid_sum[1] += contribution * (pa[1] + pb[1] + pc[1]) * 0.25;
        weighted_centroid_sum[2] += contribution * (pa[2] + pb[2] + pc[2]) * 0.25;
    }

    let mut open_boundary_edges = 0_usize;
    let mut non_manifold_edges = 0_usize;
    let mut inconsistent_winding_edges = 0_usize;
    for (&(from, to), &incidence) in &undirected_edges {
        match incidence {
            1 => open_boundary_edges += 1,
            2 => {
                // A consistent winding pair has one `min->max` and one `max->min` half-edge, so
                // both directions appear exactly once. A count of 2 in either direction means the
                // two triangles wind the shared edge the same way.
                let forward = directed_edges.get(&(from, to)).copied().unwrap_or(0);
                let backward = directed_edges.get(&(to, from)).copied().unwrap_or(0);
                if forward == 2 || backward == 2 {
                    inconsistent_winding_edges += 1;
                }
            }
            _ => non_manifold_edges += 1,
        }
    }

    let is_manifold = non_manifold_edges == 0
        && inconsistent_winding_edges == 0
        && degenerate_triangles < total_triangles;
    let is_watertight = is_manifold && open_boundary_edges == 0;

    let mut is_inverted_winding = false;
    let mut volume_m3 = None;
    let mut mass_kg = None;
    let mut center_of_gravity_m = None;

    if is_watertight && signed_volume.abs() > 1.0e-18 {
        is_inverted_winding = signed_volume < 0.0;
        let volume = signed_volume.abs();
        volume_m3 = Some(volume);
        mass_kg = mesh.density_kg_m3.map(|density| density * volume);
        center_of_gravity_m = Some([
            origin[0] + weighted_centroid_sum[0] / signed_volume,
            origin[1] + weighted_centroid_sum[1] / signed_volume,
            origin[2] + weighted_centroid_sum[2] / signed_volume,
        ]);
    }

    Ok(MeshMassPropertiesSi {
        part_id: mesh.part_id.clone(),
        is_watertight,
        is_manifold,
        has_inconsistent_winding: inconsistent_winding_edges > 0,
        is_inverted_winding,
        open_boundary_edges,
        non_manifold_edges,
        inconsistent_winding_edges,
        degenerate_triangles,
        volume_m3,
        mass_kg,
        center_of_gravity_m,
    })
}

/// Blocking implementation used by [`super::analyze_meshes_async`].
pub(crate) fn analyze_meshes_blocking(
    meshes: Vec<MeshInput>,
    cancel: &CancellationToken,
) -> Result<Vec<MeshMassPropertiesSi>, VerifyError> {
    let mut results = Vec::with_capacity(meshes.len());
    for mesh in &meshes {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        results.push(analyze_one(mesh)?);
    }
    Ok(results)
}
