//! Interactive `Pcb2dViewport` (`egui` layer toggles, pan/zoom, DRC tooltips, `egui_wgpu` callback).

use std::sync::Arc;

use nalgebra::Point2;

use crate::camera::OrthoCamera2D;
use crate::pcb::gpu::{
    build_pcb_camera_uniform, encode_pcb_draw_calls, evict_instance_board,
    has_instance_gpu_resources, remove_instance, GpuPcbScene, PcbCacheKey, PcbCallbackStore,
};
use crate::pcb::{MarkerSeverity, PcbBoard, PcbLayerVisibility, PcbMarker};
use crate::{RenderError, ViewportAction, ViewportInstanceId};

/// Interactive 2D PCB viewport controller backed by `egui-wgpu` instanced SDF pipelines.
pub struct Pcb2dViewport {
    instance_id: ViewportInstanceId,
    pub camera: OrthoCamera2D,
    pub visibility: PcbLayerVisibility,
    board: Option<Arc<PcbBoard>>,
    markers: Arc<Vec<PcbMarker>>,
    selected_entity: Option<String>,
    needs_fit: bool,
    board_gen: u64,
    markers_gen: u64,
    initialized: bool,
}

impl Default for Pcb2dViewport {
    fn default() -> Self {
        Self::new()
    }
}

impl Pcb2dViewport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            instance_id: ViewportInstanceId::next(),
            camera: OrthoCamera2D::default(),
            visibility: PcbLayerVisibility::default(),
            board: None,
            markers: Arc::new(Vec::new()),
            selected_entity: None,
            needs_fit: false,
            board_gen: 0,
            markers_gen: 0,
            initialized: false,
        }
    }

    #[must_use]
    pub const fn instance_id(&self) -> ViewportInstanceId {
        self.instance_id
    }

    #[must_use]
    pub fn board(&self) -> Option<&PcbBoard> {
        self.board.as_deref()
    }

    pub fn init(&mut self, render_state: &egui_wgpu::RenderState) -> Result<(), RenderError> {
        let mut renderer = render_state.renderer.write();
        let store = PcbCallbackStore::ensure_in_resources(
            &mut renderer.callback_resources,
            &render_state.device,
            render_state.target_format,
        );
        store.ensure_instance(&render_state.device, self.instance_id);
        self.initialized = true;
        Ok(())
    }

    pub fn load_board(
        &mut self,
        board: PcbBoard,
        render_state: Option<&egui_wgpu::RenderState>,
    ) {
        if let Some(rs) = render_state {
            evict_instance_board(rs, self.instance_id);
        }
        self.board = Some(Arc::new(board));
        self.selected_entity = None;
        self.needs_fit = true;
        self.board_gen = self.board_gen.wrapping_add(1).max(1);
    }

    pub fn set_markers(
        &mut self,
        markers: Vec<PcbMarker>,
        _render_state: Option<&egui_wgpu::RenderState>,
    ) {
        self.markers = Arc::new(markers);
        self.markers_gen = self.markers_gen.wrapping_add(1).max(1);
    }

    /// Releases board CPU & GPU buffers deterministically.
    pub fn clear(&mut self, render_state: Option<&egui_wgpu::RenderState>) {
        self.board = None;
        self.markers = Arc::new(Vec::new());
        self.selected_entity = None;
        self.needs_fit = false;
        if let Some(rs) = render_state {
            evict_instance_board(rs, self.instance_id);
        }
    }

    #[must_use]
    pub fn has_gpu_resources(&self, render_state: &egui_wgpu::RenderState) -> bool {
        has_instance_gpu_resources(render_state, self.instance_id)
    }

    pub fn toolbar_ui(&mut self, ui: &mut egui::Ui) {
        if ui.button("Fit").clicked() {
            self.needs_fit = true;
        }
        ui.separator();
        ui.checkbox(&mut self.visibility.edge_cuts, "Edge.Cuts");
        ui.checkbox(&mut self.visibility.f_cu, "F.Cu");
        ui.checkbox(&mut self.visibility.b_cu, "B.Cu");
        ui.checkbox(&mut self.visibility.f_silks, "F.SilkS");
        ui.checkbox(&mut self.visibility.b_silks, "B.SilkS");
        ui.checkbox(&mut self.visibility.pads, "Pads");
        ui.checkbox(&mut self.visibility.vias_and_drills, "Vias");
        ui.checkbox(&mut self.visibility.markers, "DRC");
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        render_state: Option<&egui_wgpu::RenderState>,
        dark_mode: bool,
    ) -> Vec<ViewportAction> {
        let mut actions = Vec::new();
        let bg = if dark_mode {
            egui::Color32::from_rgb(15, 17, 22)
        } else {
            egui::Color32::from_rgb(240, 243, 247)
        };

        let available = ui.available_size();
        let (rect, response) = ui.allocate_exact_size(
            available.max(egui::vec2(64.0, 64.0)),
            egui::Sense::click_and_drag(),
        );
        ui.painter().rect_filled(rect, 0.0, bg);

        let Some(board) = self.board.as_ref().map(Arc::clone) else {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "No .kicad_pcb board loaded.",
                egui::FontId::proportional(14.0),
                egui::Color32::GRAY,
            );
            return actions;
        };

        if self.needs_fit || response.double_clicked() {
            self.camera
                .fit_to_bounds(&board.bounds_mm, [rect.width(), rect.height()]);
            self.needs_fit = false;
        }

        // Pan on drag
        if response.dragged() {
            let delta = response.drag_delta();
            let inv = 1.0 / self.camera.zoom_px_per_mm.max(1e-4);
            self.camera.center_mm.x -= delta.x * inv;
            self.camera.center_mm.y -= delta.y * inv;
        }

        // Zoom toward cursor on scroll
        if response.hovered() {
            let scroll = ui.input(|i| i.raw_scroll_delta.y);
            if scroll.abs() > 0.0 {
                let factor = (1.0 + scroll * 0.002).clamp(0.5, 2.0);
                if let Some(pointer) = response.hover_pos() {
                    let rel = [pointer.x - rect.center().x, pointer.y - rect.center().y];
                    let before = self.camera.screen_to_world(rel);
                    self.camera.zoom_px_per_mm =
                        (self.camera.zoom_px_per_mm * factor).clamp(0.05, 500.0);
                    let after = self.camera.screen_to_world(rel);
                    self.camera.center_mm += before - after;
                } else {
                    self.camera.zoom_px_per_mm =
                        (self.camera.zoom_px_per_mm * factor).clamp(0.05, 500.0);
                }
            }
        }

        // Hit-test hover & click
        let hover_world = response.hover_pos().map(|p| {
            self.camera
                .screen_to_world([p.x - rect.center().x, p.y - rect.center().y])
        });

        if response.clicked() {
            if let Some(pointer) = response.interact_pointer_pos() {
                let world = self
                    .camera
                    .screen_to_world([pointer.x - rect.center().x, pointer.y - rect.center().y]);
                if let Some(hit) = pick_pcb_entity(&board, &self.markers, &self.visibility, self.camera.zoom_px_per_mm, world) {
                    self.selected_entity = Some(hit.clone());
                    actions.push(ViewportAction::EntitySelected(hit));
                }
            }
        }

        // Render via egui-wgpu callback
        if let Some(rs) = render_state {
            if !self.initialized {
                let _ = self.init(rs);
            }
            let callback = PcbPaintCallback {
                instance_id: self.instance_id,
                target_format: rs.target_format,
                viewport_pts: [rect.width(), rect.height()],
                camera: self.camera,
                visibility: self.visibility,
                board: Arc::clone(&board),
                markers: Arc::clone(&self.markers),
                selected_entity: self.selected_entity.clone(),
                board_gen: self.board_gen,
                markers_gen: self.markers_gen,
            };
            ui.painter()
                .add(egui_wgpu::Callback::new_paint_callback(rect, callback));
        }

        // HUD: cursor mm readout & DRC marker tooltip
        let text_color = if dark_mode {
            egui::Color32::from_rgb(220, 226, 236)
        } else {
            egui::Color32::from_rgb(25, 30, 38)
        };
        if let Some(w) = hover_world {
            ui.painter().text(
                rect.left_bottom() + egui::vec2(10.0, -8.0),
                egui::Align2::LEFT_BOTTOM,
                format!(
                    "({:.2}, {:.2}) mm | {:.1} px/mm | {} markers",
                    w.x,
                    w.y,
                    self.camera.zoom_px_per_mm,
                    self.markers.len()
                ),
                egui::FontId::monospace(11.0),
                text_color,
            );

            if self.visibility.markers {
                let pick_r_mm = 14.0 / self.camera.zoom_px_per_mm.max(0.1);
                if let Some(marker) = self.markers.iter().find(|m| {
                    let dx = m.position_mm[0] - w.x;
                    let dy = m.position_mm[1] - w.y;
                    (dx * dx + dy * dy).sqrt() <= pick_r_mm
                }) {
                    let sev = match marker.severity {
                        MarkerSeverity::Error => "ERROR",
                        MarkerSeverity::Warning => "WARN",
                    };
                    response.on_hover_text(format!("[{sev}] {}: {}", marker.code, marker.message));
                }
            }
        }

        actions
    }

    pub fn teardown(&mut self, render_state: &egui_wgpu::RenderState) {
        self.clear(Some(render_state));
        remove_instance(render_state, self.instance_id);
        self.initialized = false;
    }
}

struct PcbPaintCallback {
    instance_id: ViewportInstanceId,
    target_format: wgpu::TextureFormat,
    viewport_pts: [f32; 2],
    camera: OrthoCamera2D,
    visibility: PcbLayerVisibility,
    board: Arc<PcbBoard>,
    markers: Arc<Vec<PcbMarker>>,
    selected_entity: Option<String>,
    board_gen: u64,
    markers_gen: u64,
}

impl egui_wgpu::CallbackTrait for PcbPaintCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &egui_wgpu::ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let store = PcbCallbackStore::ensure_in_resources(
            callback_resources,
            device,
            self.target_format,
        );
        let inst = store.ensure_instance(device, self.instance_id);

        let next_key = PcbCacheKey {
            board_gen: self.board_gen,
            markers_gen: self.markers_gen,
            visibility: self.visibility,
            selected_id: self.selected_entity.clone(),
        };

        if inst.scene.is_none() || inst.cache_key.as_ref() != Some(&next_key) {
            inst.scene = Some(GpuPcbScene::upload(
                device,
                &self.board,
                &self.visibility,
                &self.markers,
                self.selected_entity.as_deref(),
            ));
            inst.cache_key = Some(next_key);
        }

        let uniform = build_pcb_camera_uniform(&self.camera, self.viewport_pts);
        queue.write_buffer(&inst.camera_buf, 0, bytemuck::bytes_of(&uniform));
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(store) = callback_resources.get::<PcbCallbackStore>() else {
            return;
        };
        let Some(inst) = store.instances.get(&self.instance_id) else {
            return;
        };
        let Some(scene) = &inst.scene else {
            return;
        };
        encode_pcb_draw_calls(render_pass, &store.pipelines, &inst.camera_bg, scene);
    }
}

fn pick_pcb_entity(
    board: &PcbBoard,
    markers: &[PcbMarker],
    visibility: &PcbLayerVisibility,
    zoom_px_per_mm: f32,
    world: Point2<f32>,
) -> Option<String> {
    if visibility.markers {
        let pick_r = 12.0 / zoom_px_per_mm.max(0.1);
        for m in markers {
            let d = (Point2::new(m.position_mm[0], m.position_mm[1]) - world).norm();
            if d <= pick_r {
                return Some(m.id.clone());
            }
        }
    }
    if visibility.pads {
        for (idx, pad) in board.pads.iter().enumerate() {
            let r = pad.size_mm[0].max(pad.size_mm[1]) * 0.55;
            if (pad.position_mm - world).norm() <= r {
                return Some(format!("pad:{idx}:{}", pad.number));
            }
        }
    }
    if visibility.vias_and_drills {
        for (idx, via) in board.vias.iter().enumerate() {
            if (via.position_mm - world).norm() <= via.outer_diameter_mm * 0.6 {
                return Some(format!("via:{idx}"));
            }
        }
    }
    None
}
