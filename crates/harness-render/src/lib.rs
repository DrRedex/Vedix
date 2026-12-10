//! Pure-Rust hardware-accelerated rendering subsystem (`wgpu` + `egui-wgpu` + `gltf` + `resvg`).
//!
//! Provides:
//! - 3D CAD viewport (`Cad3dViewport`) with PBR/Blinn-Phong shading, wireframe overlay,
//!   interactive X/Y/Z WGSL cross-section clip plane, AABB & CoG display, collision highlights,
//!   and scalar vertex colormaps.
//! - 2D PCB viewport (`Pcb2dViewport`) with lightweight KiCad `.kicad_pcb` S-expression parsing,
//!   instanced SDF `wgpu` rendering, layer toggles (including `F.SilkS`/`B.SilkS`), and ERC/DRC pins.
//! - SVG architecture diagram viewer (`SvgViewport`) powered by `resvg`.
//! - Composite `Drawing2dViewport` routing `KicadPcb` vs `DiagramSvg`.
//! - Headless off-screen PNG snapshotter (`HeadlessRenderer`, `render_cad_snapshot`,
//!   `render_pcb_snapshot`) isolated from live `egui-wgpu` surfaces.

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};

pub mod cad;
pub mod camera;
pub mod drawing2d;
pub mod pcb;
pub mod snapshot;
pub mod svg;

pub use cad::{
    Aabb3, CadMaterial, CadMesh, CadRenderOptions, CadScene, Cad3dViewport, ClipAxis,
    CollisionOverlay, ColorMapKind, ScalarFieldOverlay, SectionPlane, ShadingMode,
};
pub use camera::{CameraPreset, OrbitCamera, OrthoCamera2D};
pub use drawing2d::Drawing2dViewport;
pub use pcb::{
    Aabb2, MarkerSeverity, Pcb2dViewport, PcbBoard, PcbGraphic, PcbLayer, PcbLayerVisibility,
    PcbMarker, PcbPad, PcbPadShape, PcbPadType, PcbTrack, PcbVia,
};
pub use snapshot::{
    render_cad_snapshot, render_pcb_snapshot, CadSnapshotConfig, HeadlessRenderer,
    PcbSnapshotConfig,
};
pub use svg::SvgViewport;

/// Embedded WGSL shader source for 3D CAD rendering.
pub const CAD_WGSL: &str = include_str!("shaders/cad.wgsl");

/// Embedded WGSL shader source for fullscreen offscreen-to-egui texture blit.
pub const BLIT_WGSL: &str = include_str!("shaders/blit.wgsl");

/// Embedded WGSL shader source for instanced 2D PCB SDF and polygon rendering.
pub const PCB_WGSL: &str = include_str!("shaders/pcb.wgsl");

/// Legacy placeholder enum retained for backwards compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewportMode {
    Cad3d,
    Pcb2d,
    DocumentPreview,
}

/// Errors emitted by `harness-render` loaders, parsers, rasterizers, and GPU pipelines.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("failed to load glTF/GLB asset: {0}")]
    GltfLoad(String),
    #[error("failed to parse .kicad_pcb: {0}")]
    PcbParse(String),
    #[error("failed to parse or rasterize SVG: {0}")]
    SvgRender(String),
    #[error("wgpu initialization or rendering error: {0}")]
    Gpu(String),
    #[error("PNG encoding failed: {0}")]
    PngEncode(String),
}

/// Monotonic unique identifier for a viewport instance, used to key GPU resources
/// inside `egui_wgpu::CallbackResources` without collisions across torn-off panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ViewportInstanceId(pub u64);

static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

impl ViewportInstanceId {
    /// Allocates a globally unique [`ViewportInstanceId`].
    #[must_use]
    pub fn next() -> Self {
        Self(NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// High-level interaction events emitted by viewport widgets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewportAction {
    EntitySelected(String),
    EntityHovered(Option<String>),
    Status(String),
}
