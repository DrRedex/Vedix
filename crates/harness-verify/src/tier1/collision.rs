//! Inter-part collision detection and exact minimum surface clearance using `parry3d`.

use std::collections::BTreeSet;

use nalgebra::Point3;
use parry3d::math::Isometry;
use parry3d::query::visitors::BoundingVolumeIntersectionsSimultaneousVisitor;
use parry3d::shape::{Triangle, TriMesh};
use tokio_util::sync::CancellationToken;

use super::{
    validate_mesh_input, vertex_to_si_f32, CollidingTriangleRef, CollisionCheckResult,
    InterPartClearance, MeshInput,
};
use crate::error::VerifyError;

/// Per-part geometry prepared in SI metres for `parry3d` queries.
struct PreparedMesh<'a> {
    input: &'a MeshInput,
    trimesh: TriMesh,
}

impl<'a> PreparedMesh<'a> {
    fn new(input: &'a MeshInput) -> Result<Self, VerifyError> {
        let vertices: Vec<Point3<f32>> = input
            .positions
            .iter()
            .map(|&position| {
                let si = vertex_to_si_f32(input.unit, position);
                Point3::new(si[0], si[1], si[2])
            })
            .collect();

        let mut indices: Vec<[u32; 3]> = Vec::with_capacity(input.indices.len() / 3);
        let mut has_valid_triangle = false;
        for triangle in input.indices.chunks_exact(3) {
            let [a, b, c] = [triangle[0], triangle[1], triangle[2]];
            let pa = vertices[a as usize];
            let pb = vertices[b as usize];
            let pc = vertices[c as usize];
            if pa != pb && pb != pc && pc != pa {
                has_valid_triangle = true;
            }
            indices.push([a, b, c]);
        }

        if !has_valid_triangle {
            return Err(VerifyError::InvalidInput(format!(
                "part `{}` has no non-degenerate triangles",
                input.part_id
            )));
        }

        Ok(Self {
            input,
            trimesh: TriMesh::new(vertices, indices),
        })
    }

    /// Returns the three triangle vertices in the source mesh's original units.
    fn source_vertices(&self, triangle_index: usize) -> [[f32; 3]; 3] {
        let base = triangle_index * 3;
        let indices = &self.input.indices[base..base + 3];
        [
            self.input.positions[indices[0] as usize],
            self.input.positions[indices[1] as usize],
            self.input.positions[indices[2] as usize],
        ]
    }

    fn colliding_ref(&self, mesh_index: usize, triangle_index: usize) -> CollidingTriangleRef {
        CollidingTriangleRef {
            mesh_index,
            part_id: self.input.part_id.clone(),
            triangle_index,
            vertices: self.source_vertices(triangle_index),
        }
    }
}

/// Enumerates candidate triangle pairs via a dual-QBVH traversal.
fn candidate_pairs(
    mesh_a: &TriMesh,
    mesh_b: &TriMesh,
    cancel: &CancellationToken,
) -> Vec<(u32, u32)> {
    let mut candidates: Vec<(u32, u32)> = Vec::new();
    let mut visitor = BoundingVolumeIntersectionsSimultaneousVisitor::new(
        |triangle_a: &u32, triangle_b: &u32| {
            candidates.push((*triangle_a, *triangle_b));
            !cancel.is_cancelled()
        },
    );
    mesh_a.qbvh().traverse_bvtt(mesh_b.qbvh(), &mut visitor);
    candidates.sort_unstable();
    candidates.dedup();
    candidates
}

fn triangle_intersects(
    mesh_a: &TriMesh,
    triangle_a: u32,
    mesh_b: &TriMesh,
    triangle_b: u32,
) -> Result<bool, VerifyError> {
    let tri_a: Triangle = mesh_a.triangle(triangle_a);
    let tri_b: Triangle = mesh_b.triangle(triangle_b);
    let identity = Isometry::<f32>::identity();
    parry3d::query::intersection_test(&identity, &tri_a, &identity, &tri_b).map_err(|err| {
        VerifyError::InvalidInput(format!("unsupported triangle-triangle query: {err}"))
    })
}

/// Blocking implementation used by [`super::check_collisions_async`].
pub(crate) fn check_collisions_blocking(
    meshes: Vec<MeshInput>,
    cancel: &CancellationToken,
) -> Result<CollisionCheckResult, VerifyError> {
    if cancel.is_cancelled() {
        return Err(VerifyError::Cancelled);
    }

    for mesh in &meshes {
        validate_mesh_input(mesh)?;
    }

    let mut prepared = Vec::with_capacity(meshes.len());
    for mesh in &meshes {
        if cancel.is_cancelled() {
            return Err(VerifyError::Cancelled);
        }
        prepared.push(PreparedMesh::new(mesh)?);
    }

    let mut colliding: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut pair_clearances = Vec::new();
    let mut min_clearance: Option<f64> = None;

    for i in 0..prepared.len() {
        for j in (i + 1)..prepared.len() {
            if cancel.is_cancelled() {
                return Err(VerifyError::Cancelled);
            }

            let mesh_a = &prepared[i].trimesh;
            let mesh_b = &prepared[j].trimesh;
            let identity = Isometry::<f32>::identity();
            let distance_m = parry3d::query::distance(&identity, mesh_a, &identity, mesh_b)
                .map_err(|err| {
                    VerifyError::InvalidInput(format!("unsupported mesh-mesh distance query: {err}"))
                })? as f64;

            let candidates = candidate_pairs(mesh_a, mesh_b, cancel);
            if cancel.is_cancelled() {
                return Err(VerifyError::Cancelled);
            }

            for (triangle_a, triangle_b) in candidates {
                if cancel.is_cancelled() {
                    return Err(VerifyError::Cancelled);
                }
                if triangle_intersects(mesh_a, triangle_a, mesh_b, triangle_b)? {
                    let _ = colliding.insert((i, triangle_a as usize));
                    let _ = colliding.insert((j, triangle_b as usize));
                }
            }

            min_clearance = Some(match min_clearance {
                Some(current) => current.min(distance_m),
                None => distance_m,
            });
            pair_clearances.push(InterPartClearance {
                part_a: prepared[i].input.part_id.clone(),
                part_b: prepared[j].input.part_id.clone(),
                distance_m,
                collides: distance_m <= 0.0,
            });
        }
    }

    let colliding_triangles = colliding
        .into_iter()
        .map(|(mesh_index, triangle_index)| {
            prepared[mesh_index].colliding_ref(mesh_index, triangle_index)
        })
        .collect();

    Ok(CollisionCheckResult {
        colliding_triangles,
        pair_clearances,
        min_inter_part_clearance_m: min_clearance,
    })
}
