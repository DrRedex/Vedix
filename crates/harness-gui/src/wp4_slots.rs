//! Thin `ViewportSlot` adapters bridging `harness-render` (`Cad3dViewport`, `Drawing2dViewport`)
//! into `harness-gui`'s modular `ViewportRegistry`.

use harness_core::ArtifactKind;
use harness_render::{Cad3dViewport, CadScene, Drawing2dViewport, ViewportAction};

use crate::viewport::{
    EntityId, ViewportArtifact, ViewportError, ViewportEvent, ViewportFrameContext, ViewportKind,
    ViewportPayload, ViewportSlot,
};

fn map_actions(actions: Vec<ViewportAction>) -> Vec<ViewportEvent> {
    actions
        .into_iter()
        .map(|a| match a {
            ViewportAction::EntitySelected(id) => ViewportEvent::EntitySelected(EntityId(id)),
            ViewportAction::EntityHovered(opt) => ViewportEvent::EntityHovered(opt.map(EntityId)),
            ViewportAction::Status(msg) => ViewportEvent::StatusMessage(msg),
        })
        .collect()
}

/// `ViewportSlot` adapter wrapping [`harness_render::Cad3dViewport`].
pub struct Cad3dViewportSlot {
    inner: Cad3dViewport,
    last_error: Option<String>,
}

impl Default for Cad3dViewportSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl Cad3dViewportSlot {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Cad3dViewport::new(),
            last_error: None,
        }
    }

    #[must_use]
    pub fn inner(&self) -> &Cad3dViewport {
        &self.inner
    }
}

impl ViewportSlot for Cad3dViewportSlot {
    fn id(&self) -> &'static str {
        "wp4.cad3d.wgpu"
    }

    fn title(&self) -> &str {
        "3D CAD Viewport"
    }

    fn supports(&self, kind: ViewportKind) -> bool {
        matches!(kind, ViewportKind::Cad3D)
    }

    fn init(&mut self, wgpu: &eframe::egui_wgpu::RenderState) -> Result<(), ViewportError> {
        self.inner
            .init(wgpu)
            .map_err(|err| ViewportError::InitFailed(err.to_string()))
    }

    fn sync_artifact(
        &mut self,
        artifact: Option<&ViewportArtifact>,
        wgpu: Option<&eframe::egui_wgpu::RenderState>,
    ) {
        self.last_error = None;
        let Some(art) = artifact else {
            self.inner.clear(wgpu);
            return;
        };

        let bytes: &[u8] = match &art.payload {
            ViewportPayload::Bytes(b) => b,
            ViewportPayload::Text(s) => s.as_bytes(),
            ViewportPayload::CasReference { size_bytes, .. } => {
                self.inner.clear(wgpu);
                self.last_error = Some(format!(
                    "3D artifact '{}' ({size_bytes} B) not yet materialized from CAS",
                    art.label
                ));
                return;
            }
            ViewportPayload::PacketDocument(_) => {
                self.inner.clear(wgpu);
                self.last_error = Some(format!(
                    "3D viewport received a Typst packet document for '{}'",
                    art.label
                ));
                return;
            }
        };

        let parsed = match art.artifact_kind {
            ArtifactKind::Gltf => {
                if bytes.starts_with(b"glTF") {
                    CadScene::from_glb_bytes(bytes)
                } else {
                    CadScene::from_gltf_bytes(bytes)
                }
            }
            ref other => {
                self.inner.clear(wgpu);
                self.last_error = Some(format!(
                    "3D viewport currently renders glTF/GLB (.glb/.gltf); received {other}"
                ));
                return;
            }
        };

        match parsed {
            Ok(scene) => self.inner.load_scene(scene, wgpu),
            Err(err) => {
                self.inner.clear(wgpu);
                self.last_error = Some(err.to_string());
            }
        }
    }

    fn toolbar_ui(&mut self, ui: &mut egui::Ui) {
        self.inner.toolbar_ui(ui);
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &ViewportFrameContext<'_>) -> Vec<ViewportEvent> {
        if let Some(err) = &self.last_error {
            ui.colored_label(egui::Color32::from_rgb(245, 165, 110), err);
        }
        map_actions(self.inner.ui(ui, ctx.wgpu, ctx.dark_mode))
    }

    fn teardown(&mut self, wgpu: &eframe::egui_wgpu::RenderState) {
        self.inner.teardown(wgpu);
    }
}

/// `ViewportSlot` adapter wrapping [`harness_render::Drawing2dViewport`]
/// (dispatches `KicadPcb` to `Pcb2dViewport` and `DiagramSvg` to `SvgViewport`).
pub struct Drawing2dViewportSlot {
    inner: Drawing2dViewport,
    last_error: Option<String>,
}

impl Default for Drawing2dViewportSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl Drawing2dViewportSlot {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Drawing2dViewport::new(),
            last_error: None,
        }
    }

    #[must_use]
    pub fn inner(&self) -> &Drawing2dViewport {
        &self.inner
    }
}

impl ViewportSlot for Drawing2dViewportSlot {
    fn id(&self) -> &'static str {
        "wp4.drawing2d.wgpu"
    }

    fn title(&self) -> &str {
        "2D PCB / Diagram Viewport"
    }

    fn supports(&self, kind: ViewportKind) -> bool {
        matches!(kind, ViewportKind::Drawing2D)
    }

    fn init(&mut self, wgpu: &eframe::egui_wgpu::RenderState) -> Result<(), ViewportError> {
        self.inner
            .init(wgpu)
            .map_err(|err| ViewportError::InitFailed(err.to_string()))
    }

    fn sync_artifact(
        &mut self,
        artifact: Option<&ViewportArtifact>,
        wgpu: Option<&eframe::egui_wgpu::RenderState>,
    ) {
        self.last_error = None;
        let Some(art) = artifact else {
            self.inner.clear(wgpu);
            return;
        };

        let bytes: &[u8] = match &art.payload {
            ViewportPayload::Bytes(b) => b,
            ViewportPayload::Text(s) => s.as_bytes(),
            ViewportPayload::CasReference { size_bytes, .. } => {
                self.inner.clear(wgpu);
                self.last_error = Some(format!(
                    "2D artifact '{}' ({size_bytes} B) not yet materialized from CAS",
                    art.label
                ));
                return;
            }
            ViewportPayload::PacketDocument(_) => {
                self.inner.clear(wgpu);
                self.last_error = Some(format!(
                    "2D viewport received a Typst packet document for '{}'",
                    art.label
                ));
                return;
            }
        };

        if let Err(err) = self.inner.sync_bytes(&art.artifact_kind, bytes, wgpu) {
            self.inner.clear(wgpu);
            self.last_error = Some(err.to_string());
        }
    }

    fn toolbar_ui(&mut self, ui: &mut egui::Ui) {
        self.inner.toolbar_ui(ui);
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &ViewportFrameContext<'_>) -> Vec<ViewportEvent> {
        if let Some(err) = &self.last_error {
            ui.colored_label(egui::Color32::from_rgb(245, 165, 110), err);
        }
        map_actions(self.inner.ui(ui, ctx.wgpu, ctx.dark_mode))
    }

    fn teardown(&mut self, wgpu: &eframe::egui_wgpu::RenderState) {
        self.inner.teardown(wgpu);
    }
}
