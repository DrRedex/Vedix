//! 3D CAD mesh/material model, overlays, WGSL uniform layouts, and `Cad3dViewport`.

use nalgebra::{Point3, Vector3};
use serde::{Deserialize, Serialize};

use crate::RenderError;

pub mod gpu;
pub mod loader;
pub mod viewport;

pub use viewport::Cad3dViewport;

/// Axis-aligned 3D bounding box in world coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Aabb3 {
    pub min: Point3<f32>,
    pub max: Point3<f32>,
}

impl Default for Aabb3 {
    fn default() -> Self {
        Self {
            min: Point3::new(-0.5, -0.5, -0.5),
            max: Point3::new(0.5, 0.5, 0.5),
        }
    }
}

impl Aabb3 {
    #[must_use]
    pub fn extents(&self) -> Vector3<f32> {
        self.max - self.min
    }

    #[must_use]
    pub fn center(&self) -> Point3<f32> {
        Point3::from((self.min.coords + self.max.coords) * 0.5)
    }

    #[must_use]
    pub fn diagonal(&self) -> f32 {
        self.extents().norm()
    }
}

/// 3D surface shading model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShadingMode {
    Pbr,
    BlinnPhong,
}

/// Cross-section clipping axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipAxis {
    X,
    Y,
    Z,
}

/// Interactive X/Y/Z cross-section plane configuration.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SectionPlane {
    pub enabled: bool,
    pub axis: ClipAxis,
    /// Normalized offset along the scene AABB on `axis` in `[0.0, 1.0]`.
    pub normalized_offset: f32,
    pub flip: bool,
}

impl Default for SectionPlane {
    fn default() -> Self {
        Self {
            enabled: false,
            axis: ClipAxis::Z,
            normalized_offset: 0.5,
            flip: false,
        }
    }
}

impl SectionPlane {
    /// Converts the section plane to `(nx, ny, nz, d)` for WGSL `dot(p, n) + d < 0` clipping.
    #[must_use]
    pub fn to_wgsl_plane(&self, bounds: &Aabb3) -> [f32; 4] {
        if !self.enabled {
            return [0.0, 0.0, 0.0, 0.0];
        }
        let t = self.normalized_offset.clamp(0.0, 1.0);
        let sign = if self.flip { -1.0 } else { 1.0 };
        match self.axis {
            ClipAxis::X => {
                let x0 = bounds.min.x + (bounds.max.x - bounds.min.x) * t;
                let n = -sign;
                [n, 0.0, 0.0, -n * x0]
            }
            ClipAxis::Y => {
                let y0 = bounds.min.y + (bounds.max.y - bounds.min.y) * t;
                let n = -sign;
                [0.0, n, 0.0, -n * y0]
            }
            ClipAxis::Z => {
                let z0 = bounds.min.z + (bounds.max.z - bounds.min.z) * t;
                let n = -sign;
                [0.0, 0.0, n, -n * z0]
            }
        }
    }
}

/// Scalar field colormap curves implemented analytically in `cad.wgsl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorMapKind {
    Viridis,
    Inferno,
    Turbo,
    Coolwarm,
}

impl ColorMapKind {
    #[must_use]
    pub const fn as_wgsl_id(self) -> f32 {
        match self {
            Self::Viridis => 0.0,
            Self::Inferno => 1.0,
            Self::Turbo => 2.0,
            Self::Coolwarm => 3.0,
        }
    }
}

/// Red collision/interference triangles (e.g., from Tier 1 `parry3d` checks).
#[derive(Debug, Clone, Default)]
pub struct CollisionOverlay {
    pub triangles: Vec<[Point3<f32>; 3]>,
}

/// Per-vertex scalar field (e.g., Von Mises stress, temperature) for FEA/thermal mapping.
#[derive(Debug, Clone)]
pub struct ScalarFieldOverlay {
    /// Indexed by `(mesh_index, vertex_index)` matching `CadScene::meshes`.
    pub per_mesh_scalars: Vec<Vec<f32>>,
    pub min_value: f32,
    pub max_value: f32,
    pub unit_label: String,
    pub colormap: ColorMapKind,
}

/// Rendering toggles and styling for 3D CAD viewports and headless snapshots.
#[derive(Debug, Clone)]
pub struct CadRenderOptions {
    pub shading: ShadingMode,
    pub wireframe_overlay: bool,
    pub show_bounding_box: bool,
    pub show_cog_marker: bool,
    pub section_plane: SectionPlane,
    pub scalar_overlay_enabled: bool,
    pub collision_overlay_enabled: bool,
    pub background_rgba: [f32; 4],
}

impl Default for CadRenderOptions {
    fn default() -> Self {
        Self {
            shading: ShadingMode::Pbr,
            wireframe_overlay: false,
            show_bounding_box: true,
            show_cog_marker: true,
            section_plane: SectionPlane::default(),
            scalar_overlay_enabled: true,
            collision_overlay_enabled: true,
            background_rgba: [0.09, 0.10, 0.13, 1.0],
        }
    }
}

/// PBR material parameters for a CAD mesh.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CadMaterial {
    pub base_color: [f32; 4],
    pub metallic: f32,
    pub roughness: f32,
}

impl Default for CadMaterial {
    fn default() -> Self {
        Self {
            base_color: [0.76, 0.79, 0.84, 1.0],
            metallic: 0.25,
            roughness: 0.42,
        }
    }
}

/// CPU-side geometry for a single CAD mesh node in world space.
#[derive(Debug, Clone)]
pub struct CadMesh {
    pub name: String,
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub colors: Vec<[f32; 3]>,
    pub indices: Vec<u32>,
    pub wire_indices: Vec<u32>,
    pub material: CadMaterial,
}

/// Parsed 3D CAD assembly ready for GPU upload or headless rendering.
#[derive(Debug, Clone)]
pub struct CadScene {
    pub meshes: Vec<CadMesh>,
    pub bounds: Aabb3,
    pub center_of_gravity: Point3<f32>,
    pub total_volume: f32,
}

impl CadScene {
    /// Loads a binary `.glb` payload from memory.
    pub fn from_glb_bytes(bytes: &[u8]) -> Result<Self, RenderError> {
        loader::load_gltf_slice(bytes)
    }

    /// Loads a `.gltf` JSON/embedded payload from memory.
    pub fn from_gltf_bytes(bytes: &[u8]) -> Result<Self, RenderError> {
        loader::load_gltf_slice(bytes)
    }
}

// ============================================================================
// GPU Vertex & Uniform Structs (16-byte aligned, Pod + Zeroable)
// ============================================================================

/// Primary vertex stream (Buffer Slot 0) containing position, normal, and base vertex color.
/// Kept separate from `CadScalarVertex` so FEA scalar updates never re-upload mesh geometry.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CadVertex {
    pub position: [f32; 3],
    pub normal: [f32; 3],
    pub color: [f32; 3],
}

/// Secondary vertex stream (Buffer Slot 1) containing per-vertex FEA scalar values.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CadScalarVertex {
    pub scalar: f32,
}

/// Wireframe / AABB / CoG line vertex.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CadLineVertex {
    pub position: [f32; 3],
    pub color: [f32; 4],
}

/// Collision highlight triangle vertex.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CadCollisionVertex {
    pub position: [f32; 3],
}

/// Frame/scene camera & shader controls uniform (`@group(0) @binding(0)` in `cad.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CameraUniform {
    pub view_proj: [[f32; 4]; 4],
    pub camera_pos: [f32; 4],
    pub clip_plane: [f32; 4],
    pub scalar_params: [f32; 4],
    pub light_dir: [f32; 4],
    pub section_color: [f32; 4],
}

/// Per-mesh material uniform (`@group(1) @binding(0)` in `cad.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct MaterialUniform {
    pub base_color: [f32; 4],
    pub pbr_params: [f32; 4],
}

const _: () = {
    assert!(std::mem::size_of::<CadVertex>() == 36);
    assert!(std::mem::size_of::<CadScalarVertex>() == 4);
    assert!(std::mem::size_of::<CadLineVertex>() == 28);
    assert!(std::mem::size_of::<CadCollisionVertex>() == 12);
    assert!(std::mem::size_of::<CameraUniform>() == 144);
    assert!(std::mem::size_of::<MaterialUniform>() == 32);
};
