//! 2D PCB AST, `.kicad_pcb` parser entry point, instanced SDF GPU types, and `Pcb2dViewport`.

use std::collections::HashMap;

use nalgebra::{Point2, Vector2};
use serde::{Deserialize, Serialize};

use crate::RenderError;

pub mod gpu;
pub mod parser;
pub mod sexpr;
pub mod viewport;

pub use viewport::Pcb2dViewport;

/// 2D axis-aligned bounding box in millimeters (KiCad board space).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Aabb2 {
    pub min: Point2<f32>,
    pub max: Point2<f32>,
}

impl Default for Aabb2 {
    fn default() -> Self {
        Self {
            min: Point2::new(-50.0, -50.0),
            max: Point2::new(50.0, 50.0),
        }
    }
}

impl Aabb2 {
    #[must_use]
    pub fn extents(&self) -> Vector2<f32> {
        self.max - self.min
    }

    #[must_use]
    pub fn center(&self) -> Point2<f32> {
        Point2::from((self.min.coords + self.max.coords) * 0.5)
    }
}

/// Supported KiCad PCB layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PcbLayer {
    EdgeCuts,
    FrontCopper,
    BackCopper,
    FrontSilkscreen,
    BackSilkscreen,
}

/// ERC/DRC diagnostic marker severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarkerSeverity {
    Error,
    Warning,
}

/// ERC/DRC error or warning pin rendered in board coordinates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PcbMarker {
    pub id: String,
    pub position_mm: [f32; 2],
    pub severity: MarkerSeverity,
    pub code: String,
    pub message: String,
}

/// Layer and primitive visibility toggles for `Pcb2dViewport` and `render_pcb_snapshot`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PcbLayerVisibility {
    pub edge_cuts: bool,
    pub f_cu: bool,
    pub b_cu: bool,
    pub f_silks: bool,
    pub b_silks: bool,
    pub pads: bool,
    pub vias_and_drills: bool,
    pub markers: bool,
}

impl Default for PcbLayerVisibility {
    fn default() -> Self {
        Self {
            edge_cuts: true,
            f_cu: true,
            b_cu: true,
            f_silks: true,
            b_silks: true,
            pads: true,
            vias_and_drills: true,
            markers: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcbPadShape {
    Rect,
    RoundRect,
    Circle,
    Oval,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcbPadType {
    Smd,
    ThruHole,
    NpThruHole,
}

#[derive(Debug, Clone)]
pub struct PcbPad {
    pub number: String,
    pub pad_type: PcbPadType,
    pub shape: PcbPadShape,
    pub position_mm: Point2<f32>,
    pub rotation_rad: f32,
    pub size_mm: [f32; 2],
    pub roundrect_ratio: f32,
    pub drill_diameter_mm: f32,
    pub on_front_cu: bool,
    pub on_back_cu: bool,
    pub net_id: u32,
}

#[derive(Debug, Clone)]
pub struct PcbTrack {
    pub start_mm: Point2<f32>,
    pub end_mm: Point2<f32>,
    pub width_mm: f32,
    pub layer: PcbLayer,
    pub net_id: u32,
}

#[derive(Debug, Clone)]
pub struct PcbVia {
    pub position_mm: Point2<f32>,
    pub outer_diameter_mm: f32,
    pub drill_diameter_mm: f32,
    pub net_id: u32,
}

#[derive(Debug, Clone)]
pub enum PcbGraphic {
    Line {
        start_mm: Point2<f32>,
        end_mm: Point2<f32>,
        width_mm: f32,
        layer: PcbLayer,
    },
    Rect {
        start_mm: Point2<f32>,
        end_mm: Point2<f32>,
        width_mm: f32,
        filled: bool,
        layer: PcbLayer,
    },
    Circle {
        center_mm: Point2<f32>,
        radius_mm: f32,
        width_mm: f32,
        layer: PcbLayer,
    },
    Poly {
        points_mm: Vec<Point2<f32>>,
        width_mm: f32,
        filled: bool,
        layer: PcbLayer,
    },
}

/// Parsed KiCad `.kicad_pcb` board representation.
#[derive(Debug, Clone, Default)]
pub struct PcbBoard {
    pub version: Option<String>,
    pub nets: HashMap<u32, String>,
    pub tracks: Vec<PcbTrack>,
    pub vias: Vec<PcbVia>,
    pub pads: Vec<PcbPad>,
    pub graphics: Vec<PcbGraphic>,
    pub bounds_mm: Aabb2,
}

impl PcbBoard {
    /// Parses a `.kicad_pcb` S-expression string, safely ignoring unsupported KiCad 6/7/8 nodes.
    pub fn parse_kicad_pcb(src: &str) -> Result<Self, RenderError> {
        parser::parse_kicad_pcb(src)
    }
}

// ============================================================================
// GPU Uniform & Instanced Buffer Structs
// ============================================================================

/// Camera uniform for `pcb.wgsl` (`@group(0) @binding(0)`).
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PcbCameraUniform {
    pub ortho_proj: [[f32; 4]; 4],
    pub viewport_params: [f32; 4],
}

/// Instanced 2D SDF primitive for `pcb.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PcbInstance {
    pub p0_p1: [f32; 4],
    pub params: [f32; 4],
    pub color: [f32; 4],
    pub flags: [u32; 4],
}

/// Polygon vertex for `pcb.wgsl` filled polygon pass.
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PcbPolyVertex {
    pub position: [f32; 2],
    pub color: [f32; 4],
}

const _: () = {
    assert!(std::mem::size_of::<PcbCameraUniform>() == 80);
    assert!(std::mem::size_of::<PcbInstance>() == 64);
    assert!(std::mem::size_of::<PcbPolyVertex>() == 24);
};
