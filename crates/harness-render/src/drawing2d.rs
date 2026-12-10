//! Composite 2D Drawing viewport routing `ArtifactKind::KicadPcb` vs `ArtifactKind::DiagramSvg`.

use harness_core::ArtifactKind;

use crate::pcb::Pcb2dViewport;
use crate::svg::SvgViewport;
use crate::{RenderError, ViewportAction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveDrawingMode {
    None,
    Pcb,
    Svg,
}

/// Composite 2D drawing viewport handling both PCB layouts and architecture SVGs
/// while deterministically clearing the inactive backend on switch.
pub struct Drawing2dViewport {
    pub pcb: Pcb2dViewport,
    pub svg: SvgViewport,
    mode: ActiveDrawingMode,
}

impl Default for Drawing2dViewport {
    fn default() -> Self {
        Self::new()
    }
}

impl Drawing2dViewport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            pcb: Pcb2dViewport::new(),
            svg: SvgViewport::new(),
            mode: ActiveDrawingMode::None,
        }
    }

    pub fn init(&mut self, render_state: &egui_wgpu::RenderState) -> Result<(), RenderError> {
        self.pcb.init(render_state)
    }

    /// Loads either a `.kicad_pcb` UTF-8 text payload or an SVG payload based on `kind`.
    pub fn sync_bytes(
        &mut self,
        kind: &ArtifactKind,
        bytes: &[u8],
        render_state: Option<&egui_wgpu::RenderState>,
    ) -> Result<(), RenderError> {
        match kind {
            ArtifactKind::KicadPcb => {
                self.svg.clear();
                let src = std::str::from_utf8(bytes).map_err(|err| {
                    RenderError::PcbParse(format!("PCB artifact is not valid UTF-8: {err}"))
                })?;
                let board = crate::pcb::PcbBoard::parse_kicad_pcb(src)?;
                self.pcb.load_board(board, render_state);
                self.mode = ActiveDrawingMode::Pcb;
                Ok(())
            }
            ArtifactKind::DiagramSvg => {
                self.pcb.clear(render_state);
                self.svg.load_svg(bytes)?;
                self.mode = ActiveDrawingMode::Svg;
                Ok(())
            }
            other => Err(RenderError::SvgRender(format!(
                "unsupported 2D artifact kind: {other}"
            ))),
        }
    }

    pub fn clear(&mut self, render_state: Option<&egui_wgpu::RenderState>) {
        self.pcb.clear(render_state);
        self.svg.clear();
        self.mode = ActiveDrawingMode::None;
    }

    pub fn toolbar_ui(&mut self, ui: &mut egui::Ui) {
        match self.mode {
            ActiveDrawingMode::Pcb => self.pcb.toolbar_ui(ui),
            ActiveDrawingMode::Svg => self.svg.toolbar_ui(ui),
            ActiveDrawingMode::None => {}
        }
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        render_state: Option<&egui_wgpu::RenderState>,
        dark_mode: bool,
    ) -> Vec<ViewportAction> {
        match self.mode {
            ActiveDrawingMode::Pcb => self.pcb.ui(ui, render_state, dark_mode),
            ActiveDrawingMode::Svg => self.svg.ui(ui, dark_mode),
            ActiveDrawingMode::None => {
                ui.centered_and_justified(|ui| {
                    ui.label("No 2D PCB or SVG diagram loaded.");
                });
                Vec::new()
            }
        }
    }

    pub fn teardown(&mut self, render_state: &egui_wgpu::RenderState) {
        self.pcb.teardown(render_state);
        self.svg.clear();
        self.mode = ActiveDrawingMode::None;
    }
}
