//! Hardware-accelerated wgpu 3D CAD & 2D PCB renderer stub (scheduled for WP3).

/// Placeholder viewport display mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewportMode {
    Cad3d,
    Pcb2d,
    DocumentPreview,
}
