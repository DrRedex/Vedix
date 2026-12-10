//! In-memory `.glb`/`.gltf` loader, deduplicated `LineList` wireframe builder,
//! and numerically-stable signed-tetrahedron Center-of-Gravity integrator.

use nalgebra::{Matrix3, Matrix4, Point3, Vector3};

use crate::cad::{Aabb3, CadMaterial, CadMesh, CadScene};
use crate::RenderError;

/// Loads a `.glb` or embedded `.gltf` asset from an in-memory byte slice.
pub fn load_gltf_slice(bytes: &[u8]) -> Result<CadScene, RenderError> {
    let gltf = gltf::Gltf::from_slice(bytes)
        .map_err(|err| RenderError::GltfLoad(format!("invalid glTF/GLB container: {err}")))?;
    let buffers = gltf::import_buffers(&gltf.document, None, gltf.blob)
        .map_err(|err| RenderError::GltfLoad(format!("failed to import glTF buffers: {err}")))?;

    let mut meshes = Vec::new();
    if let Some(scene) = gltf.document.default_scene() {
        for node in scene.nodes() {
            collect_node_meshes(&node, &Matrix4::identity(), &buffers, &mut meshes)?;
        }
    } else {
        for scene in gltf.document.scenes() {
            for node in scene.nodes() {
                collect_node_meshes(&node, &Matrix4::identity(), &buffers, &mut meshes)?;
            }
        }
    }

    if meshes.is_empty() {
        return Err(RenderError::GltfLoad(
            "glTF scene contains no triangle meshes".to_owned(),
        ));
    }

    let (bounds, center_of_gravity, total_volume) = compute_scene_bounds_and_cog(&meshes)?;
    Ok(CadScene {
        meshes,
        bounds,
        center_of_gravity,
        total_volume,
    })
}

fn collect_node_meshes(
    node: &gltf::Node<'_>,
    parent_transform: &Matrix4<f32>,
    buffers: &[gltf::buffer::Data],
    out_meshes: &mut Vec<CadMesh>,
) -> Result<(), RenderError> {
    let local = Matrix4::from(node.transform().matrix());
    let world = parent_transform * local;

    if let Some(mesh) = node.mesh() {
        let linear: Matrix3<f32> = world.fixed_view::<3, 3>(0, 0).into_owned();
        let det = linear.determinant();
        let flip_winding = det < 0.0;
        let normal_mat = linear
            .try_inverse()
            .map(|inv| inv.transpose())
            .unwrap_or_else(Matrix3::identity);

        for (prim_idx, primitive) in mesh.primitives().enumerate() {
            if primitive.mode() != gltf::mesh::Mode::Triangles {
                continue;
            }
            let reader = primitive.reader(|buf| buffers.get(buf.index()).map(|d| d.0.as_slice()));
            let Some(pos_iter) = reader.read_positions() else {
                continue;
            };

            let positions: Vec<[f32; 3]> = pos_iter
                .map(|p| {
                    let wp = world.transform_point(&Point3::new(p[0], p[1], p[2]));
                    [wp.x, wp.y, wp.z]
                })
                .collect();

            if positions.is_empty() {
                continue;
            }

            let mut indices: Vec<u32> = match reader.read_indices() {
                Some(idx_reader) => idx_reader.into_u32().collect(),
                None => (0..positions.len() as u32).collect(),
            };

            // Trim trailing incomplete indices if malformed.
            let valid_len = (indices.len() / 3) * 3;
            indices.truncate(valid_len);
            if indices.is_empty() {
                continue;
            }

            // Validate index bounds up front.
            let vert_count = positions.len() as u32;
            if indices.iter().any(|&i| i >= vert_count) {
                return Err(RenderError::GltfLoad(format!(
                    "primitive {prim_idx} contains out-of-bounds vertex index"
                )));
            }

            if flip_winding {
                for tri in indices.chunks_exact_mut(3) {
                    tri.swap(1, 2);
                }
            }

            let normals: Vec<[f32; 3]> = match reader.read_normals() {
                Some(norm_iter) => {
                    let mut out = Vec::with_capacity(positions.len());
                    for n in norm_iter {
                        let wn = normal_mat * Vector3::new(n[0], n[1], n[2]);
                        let len = wn.norm();
                        if len > 1e-8 {
                            let u = wn / len;
                            out.push([u.x, u.y, u.z]);
                        } else {
                            out.push([0.0, 1.0, 0.0]);
                        }
                    }
                    if out.len() < positions.len() {
                        out.resize(positions.len(), [0.0, 1.0, 0.0]);
                    }
                    out
                }
                None => compute_vertex_normals(&positions, &indices),
            };

            let colors: Vec<[f32; 3]> = match reader.read_colors(0) {
                Some(col_iter) => {
                    let mut out: Vec<[f32; 3]> = col_iter.into_rgb_f32().collect();
                    if out.len() < positions.len() {
                        out.resize(positions.len(), [1.0, 1.0, 1.0]);
                    }
                    out
                }
                None => vec![[1.0, 1.0, 1.0]; positions.len()],
            };

            let pbr = primitive.material().pbr_metallic_roughness();
            let material = CadMaterial {
                base_color: pbr.base_color_factor(),
                metallic: pbr.metallic_factor(),
                roughness: pbr.roughness_factor(),
            };

            let name = node
                .name()
                .or_else(|| mesh.name())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("mesh_{}_{}", mesh.index(), prim_idx));

            let wire_indices = build_wireframe_indices(&indices);

            out_meshes.push(CadMesh {
                name,
                positions,
                normals,
                colors,
                indices,
                wire_indices,
                material,
            });
        }
    }

    for child in node.children() {
        collect_node_meshes(&child, &world, buffers, out_meshes)?;
    }

    Ok(())
}

fn compute_vertex_normals(positions: &[[f32; 3]], indices: &[u32]) -> Vec<[f32; 3]> {
    let mut accum = vec![Vector3::<f32>::zeros(); positions.len()];
    for tri in indices.chunks_exact(3) {
        let i0 = tri[0] as usize;
        let i1 = tri[1] as usize;
        let i2 = tri[2] as usize;
        let p0 = Vector3::from(positions[i0]);
        let p1 = Vector3::from(positions[i1]);
        let p2 = Vector3::from(positions[i2]);
        let face_n = (p1 - p0).cross(&(p2 - p0));
        accum[i0] += face_n;
        accum[i1] += face_n;
        accum[i2] += face_n;
    }

    accum
        .into_iter()
        .map(|v| {
            let len = v.norm();
            if len > 1e-8 {
                let u = v / len;
                [u.x, u.y, u.z]
            } else {
                [0.0, 1.0, 0.0]
            }
        })
        .collect()
}

/// Builds deduplicated `LineList` wireframe edge indices from triangle indices.
#[must_use]
pub fn build_wireframe_indices(triangle_indices: &[u32]) -> Vec<u32> {
    let tri_count = triangle_indices.len() / 3;
    let mut edges = Vec::with_capacity(tri_count * 3);
    for tri in triangle_indices.chunks_exact(3) {
        let pairs = [(tri[0], tri[1]), (tri[1], tri[2]), (tri[2], tri[0])];
        for (a, b) in pairs {
            if a != b {
                edges.push((a.min(b), a.max(b)));
            }
        }
    }
    edges.sort_unstable();
    edges.dedup();

    let mut out = Vec::with_capacity(edges.len() * 2);
    for (a, b) in edges {
        out.push(a);
        out.push(b);
    }
    out
}

/// Computes world-space `Aabb3`, signed-tetrahedron Center of Gravity (with AABB center fallback
/// for zero-volume or open non-manifold sheets), and total volume across `meshes`.
pub fn compute_scene_bounds_and_cog(
    meshes: &[CadMesh],
) -> Result<(Aabb3, Point3<f32>, f32), RenderError> {
    let mut min = Vector3::new(f32::INFINITY, f32::INFINITY, f32::INFINITY);
    let mut max = Vector3::new(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    let mut has_vertices = false;

    for mesh in meshes {
        for &p in &mesh.positions {
            has_vertices = true;
            min.x = min.x.min(p[0]);
            min.y = min.y.min(p[1]);
            min.z = min.z.min(p[2]);
            max.x = max.x.max(p[0]);
            max.y = max.y.max(p[1]);
            max.z = max.z.max(p[2]);
        }
    }

    if !has_vertices {
        return Err(RenderError::GltfLoad(
            "scene contains no triangle vertices".to_owned(),
        ));
    }

    let bounds = Aabb3 {
        min: Point3::from(min),
        max: Point3::from(max),
    };
    let origin = bounds.center();
    let ox = f64::from(origin.x);
    let oy = f64::from(origin.y);
    let oz = f64::from(origin.z);

    let mut sum_vol6 = 0.0_f64;
    let mut sum_weighted = Vector3::<f64>::zeros();

    for mesh in meshes {
        for tri in mesh.indices.chunks_exact(3) {
            let v0 = mesh.positions[tri[0] as usize];
            let v1 = mesh.positions[tri[1] as usize];
            let v2 = mesh.positions[tri[2] as usize];

            let p0 = Vector3::new(f64::from(v0[0]) - ox, f64::from(v0[1]) - oy, f64::from(v0[2]) - oz);
            let p1 = Vector3::new(f64::from(v1[0]) - ox, f64::from(v1[1]) - oy, f64::from(v1[2]) - oz);
            let p2 = Vector3::new(f64::from(v2[0]) - ox, f64::from(v2[1]) - oy, f64::from(v2[2]) - oz);

            let vol6 = p0.dot(&p1.cross(&p2));
            sum_vol6 += vol6;
            sum_weighted += (p0 + p1 + p2) * (vol6 * 0.25);
        }
    }

    let total_volume = (sum_vol6.abs() / 6.0) as f32;
    let extents = bounds.extents();
    let pad = extents * 0.25 + Vector3::new(1e-3, 1e-3, 1e-3);

    let cog = if sum_vol6.abs() > 1e-9 {
        let candidate = Point3::new(
            (ox + sum_weighted.x / sum_vol6) as f32,
            (oy + sum_weighted.y / sum_vol6) as f32,
            (oz + sum_weighted.z / sum_vol6) as f32,
        );
        let finite = candidate.coords.iter().all(|v| v.is_finite());
        let inside_expanded = candidate.x >= bounds.min.x - pad.x
            && candidate.x <= bounds.max.x + pad.x
            && candidate.y >= bounds.min.y - pad.y
            && candidate.y <= bounds.max.y + pad.y
            && candidate.z >= bounds.min.z - pad.z
            && candidate.z <= bounds.max.z + pad.z;
        if finite && inside_expanded {
            candidate
        } else {
            origin
        }
    } else {
        origin
    };

    Ok((bounds, cog, total_volume))
}
