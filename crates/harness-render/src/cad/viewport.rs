//! Interactive `Cad3dViewport` (`egui` controls, orbit/pan/zoom/pick, `egui_wgpu` paint callback).

use std::sync::Arc;

use nalgebra::{Point3, Vector3};

use crate::cad::gpu::{
    build_camera_uniform, encode_cad_offscreen_pass, evict_instance_scene,
    has_instance_gpu_resources, remove_instance, CadCallbackStore, CadOffscreenTarget, GpuCadScene,
};
use crate::cad::{
    Aabb3, CadRenderOptions, CadScene, CameraUniform, ClipAxis, CollisionOverlay, ColorMapKind,
    ScalarFieldOverlay, ShadingMode,
};
use crate::camera::{CameraPreset, OrbitCamera};
use crate::{RenderError, ViewportAction, ViewportInstanceId};

/// Interactive 3D CAD viewport controller backed by `egui-wgpu`.
pub struct Cad3dViewport {
    instance_id: ViewportInstanceId,
    pub camera: OrbitCamera,
    pub options: CadRenderOptions,
    scene: Option<Arc<CadScene>>,
    collision_overlay: Option<Arc<CollisionOverlay>>,
    scalar_overlay: Option<Arc<ScalarFieldOverlay>>,
    selected_entity: Option<String>,
    scene_gen: u64,
    scalar_gen: u64,
    collision_gen: u64,
    initialized: bool,
}

impl Default for Cad3dViewport {
    fn default() -> Self {
        Self::new()
    }
}

impl Cad3dViewport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            instance_id: ViewportInstanceId::next(),
            camera: OrbitCamera::default(),
            options: CadRenderOptions::default(),
            scene: None,
            collision_overlay: None,
            scalar_overlay: None,
            selected_entity: None,
            scene_gen: 0,
            scalar_gen: 0,
            collision_gen: 0,
            initialized: false,
        }
    }

    #[must_use]
    pub const fn instance_id(&self) -> ViewportInstanceId {
        self.instance_id
    }

    #[must_use]
    pub fn scene(&self) -> Option<&CadScene> {
        self.scene.as_deref()
    }

    pub fn init(&mut self, render_state: &egui_wgpu::RenderState) -> Result<(), RenderError> {
        let mut renderer = render_state.renderer.write();
        let store = CadCallbackStore::ensure_in_resources(
            &mut renderer.callback_resources,
            &render_state.device,
            render_state.target_format,
        );
        store.ensure_instance(&render_state.device, self.instance_id);
        self.initialized = true;
        Ok(())
    }

    /// Loads a new `CadScene`, releasing any prior GPU scene buffers immediately on `render_state`.
    pub fn load_scene(
        &mut self,
        scene: CadScene,
        render_state: Option<&egui_wgpu::RenderState>,
    ) {
        if let Some(rs) = render_state {
            evict_instance_scene(rs, self.instance_id);
        }
        self.camera.fit_to_bounds(&scene.bounds);
        self.scene = Some(Arc::new(scene));
        self.selected_entity = None;
        self.scene_gen = self.scene_gen.wrapping_add(1).max(1);
    }

    pub fn set_collision_overlay(
        &mut self,
        overlay: Option<CollisionOverlay>,
        _render_state: Option<&egui_wgpu::RenderState>,
    ) {
        self.collision_overlay = overlay.map(Arc::new);
        self.collision_gen = self.collision_gen.wrapping_add(1).max(1);
    }

    pub fn set_scalar_overlay(
        &mut self,
        overlay: Option<ScalarFieldOverlay>,
        _render_state: Option<&egui_wgpu::RenderState>,
    ) {
        self.scalar_overlay = overlay.map(Arc::new);
        self.scalar_gen = self.scalar_gen.wrapping_add(1).max(1);
    }

    /// Releases scene CPU & GPU buffers deterministically.
    pub fn clear(&mut self, render_state: Option<&egui_wgpu::RenderState>) {
        self.scene = None;
        self.collision_overlay = None;
        self.scalar_overlay = None;
        self.selected_entity = None;
        if let Some(rs) = render_state {
            evict_instance_scene(rs, self.instance_id);
        }
    }

    #[must_use]
    pub fn has_gpu_resources(&self, render_state: &egui_wgpu::RenderState) -> bool {
        has_instance_gpu_resources(render_state, self.instance_id)
    }

    pub fn toolbar_ui(&mut self, ui: &mut egui::Ui) {
        if ui.button("Fit").clicked() {
            if let Some(scene) = &self.scene {
                self.camera.fit_to_bounds(&scene.bounds);
            }
        }
        for (label, preset) in [
            ("Iso", CameraPreset::Isometric),
            ("Top", CameraPreset::Top),
            ("Front", CameraPreset::Front),
            ("Right", CameraPreset::Right),
        ] {
            if ui.button(label).clicked() {
                if let Some(scene) = &self.scene {
                    self.camera.set_preset(preset, &scene.bounds);
                }
            }
        }

        ui.separator();
        ui.checkbox(&mut self.camera.orthographic, "Ortho");
        ui.checkbox(&mut self.camera.z_up, "Z-Up");

        let shading_label = match self.options.shading {
            ShadingMode::Pbr => "PBR",
            ShadingMode::BlinnPhong => "Blinn",
        };
        if ui.button(shading_label).clicked() {
            self.options.shading = match self.options.shading {
                ShadingMode::Pbr => ShadingMode::BlinnPhong,
                ShadingMode::BlinnPhong => ShadingMode::Pbr,
            };
        }

        ui.checkbox(&mut self.options.wireframe_overlay, "Wire");
        ui.checkbox(&mut self.options.show_bounding_box, "BBox");
        ui.checkbox(&mut self.options.show_cog_marker, "CoG");

        ui.separator();
        ui.checkbox(&mut self.options.section_plane.enabled, "Section");
        if self.options.section_plane.enabled {
            for (lbl, axis) in [("X", ClipAxis::X), ("Y", ClipAxis::Y), ("Z", ClipAxis::Z)] {
                ui.selectable_value(&mut self.options.section_plane.axis, axis, lbl);
            }
            ui.add(
                egui::Slider::new(&mut self.options.section_plane.normalized_offset, 0.0..=1.0)
                    .show_value(false),
            );
            ui.checkbox(&mut self.options.section_plane.flip, "Flip");
        }

        if let Some(scalar) = &mut self.scalar_overlay {
            ui.separator();
            ui.checkbox(&mut self.options.scalar_overlay_enabled, "FEA");
            let mut cmap = scalar.colormap;
            egui::ComboBox::from_id_salt(("cad_cmap", self.instance_id.0))
                .selected_text(format!("{cmap:?}"))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut cmap, ColorMapKind::Viridis, "Viridis");
                    ui.selectable_value(&mut cmap, ColorMapKind::Inferno, "Inferno");
                    ui.selectable_value(&mut cmap, ColorMapKind::Turbo, "Turbo");
                    ui.selectable_value(&mut cmap, ColorMapKind::Coolwarm, "Coolwarm");
                });
            if cmap != scalar.colormap {
                let mut updated = (**scalar).clone();
                updated.colormap = cmap;
                *scalar = Arc::new(updated);
                self.scalar_gen = self.scalar_gen.wrapping_add(1).max(1);
            }
        }

        if self.collision_overlay.is_some() {
            ui.checkbox(&mut self.options.collision_overlay_enabled, "Collisions");
        }
    }

    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        render_state: Option<&egui_wgpu::RenderState>,
        dark_mode: bool,
    ) -> Vec<ViewportAction> {
        let mut actions = Vec::new();
        self.options.background_rgba = if dark_mode {
            [0.08, 0.09, 0.12, 1.0]
        } else {
            [0.92, 0.94, 0.96, 1.0]
        };

        let available = ui.available_size();
        let (rect, response) = ui.allocate_exact_size(
            available.max(egui::vec2(64.0, 64.0)),
            egui::Sense::click_and_drag(),
        );

        let Some(scene) = self.scene.as_ref().map(Arc::clone) else {
            ui.painter()
                .rect_filled(rect, 0.0, egui::Color32::from_rgb(20, 22, 28));
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "No 3D CAD assembly loaded.",
                egui::FontId::proportional(14.0),
                egui::Color32::GRAY,
            );
            return actions;
        };

        // Camera interactions
        if response.double_clicked() {
            self.camera.fit_to_bounds(&scene.bounds);
        }
        if response.dragged_by(egui::PointerButton::Primary)
            && !ui.input(|i| i.modifiers.shift)
        {
            let delta = response.drag_delta();
            self.camera.orbit(-delta.x * 0.008, delta.y * 0.008);
        } else if response.dragged_by(egui::PointerButton::Secondary)
            || response.dragged_by(egui::PointerButton::Middle)
            || (response.dragged_by(egui::PointerButton::Primary)
                && ui.input(|i| i.modifiers.shift))
        {
            let delta = response.drag_delta();
            self.camera.pan(
                delta.x / rect.width().max(1.0),
                delta.y / rect.height().max(1.0),
            );
        }
        if response.hovered() {
            let scroll = ui.input(|i| i.raw_scroll_delta.y);
            if scroll.abs() > 0.0 {
                let factor = (1.0 - scroll * 0.0015).clamp(0.6, 1.4);
                self.camera.zoom(factor);
            }
        }

        // Click entity picking via ray-AABB intersection
        if response.clicked() {
            if let Some(pointer_pos) = response.interact_pointer_pos() {
                if let Some(hit_name) = pick_mesh_at_point(&self.camera, &scene, rect, pointer_pos) {
                    self.selected_entity = Some(hit_name.clone());
                    actions.push(ViewportAction::EntitySelected(hit_name));
                }
            }
        }

        // Submit wgpu PaintCallback if RenderState is present
        if let Some(rs) = render_state {
            if !self.initialized {
                let _ = self.init(rs);
            }
            let ppp = ui.ctx().pixels_per_point();
            let viewport_px = [
                ((rect.width() * ppp).round() as u32).clamp(1, 4096),
                ((rect.height() * ppp).round() as u32).clamp(1, 4096),
            ];
            let callback = CadPaintCallback {
                instance_id: self.instance_id,
                target_format: rs.target_format,
                viewport_px,
                camera: self.camera,
                options: self.options.clone(),
                scene: Arc::clone(&scene),
                scalar_overlay: self.scalar_overlay.as_ref().map(Arc::clone),
                collision_overlay: self.collision_overlay.as_ref().map(Arc::clone),
                selected_entity: self.selected_entity.clone(),
                scene_gen: self.scene_gen,
                scalar_gen: self.scalar_gen,
                collision_gen: self.collision_gen,
            };
            ui.painter()
                .add(egui_wgpu::Callback::new_paint_callback(rect, callback));
        } else {
            ui.painter()
                .rect_filled(rect, 0.0, egui::Color32::from_rgb(24, 27, 34));
        }

        self.paint_hud_overlays(ui.painter(), rect, &scene, dark_mode);

        actions
    }

    fn paint_hud_overlays(
        &self,
        painter: &egui::Painter,
        rect: egui::Rect,
        scene: &CadScene,
        dark_mode: bool,
    ) {
        let text_color = if dark_mode {
            egui::Color32::from_rgb(225, 232, 242)
        } else {
            egui::Color32::from_rgb(25, 30, 38)
        };
        let badge_bg = if dark_mode {
            egui::Color32::from_rgba_unmultiplied(16, 18, 24, 195)
        } else {
            egui::Color32::from_rgba_unmultiplied(248, 250, 252, 210)
        };

        let ext = scene.bounds.extents();
        let cog = scene.center_of_gravity;
        let info = format!(
            "BBox: {:.2} × {:.2} × {:.2} | CoG: ({:.2}, {:.2}, {:.2}) | Vol: {:.3}",
            ext.x, ext.y, ext.z, cog.x, cog.y, cog.z, scene.total_volume
        );
        let text_pos = rect.left_top() + egui::vec2(10.0, 10.0);
        let galley = painter.layout_no_wrap(info, egui::FontId::monospace(11.5), text_color);
        let bg_rect = egui::Rect::from_min_size(
            text_pos - egui::vec2(4.0, 2.0),
            galley.size() + egui::vec2(8.0, 4.0),
        );
        painter.rect_filled(bg_rect, 4.0, badge_bg);
        painter.galley(text_pos, galley, text_color);

        if self.options.show_cog_marker {
            if let Some(screen) = project_world_to_screen(&self.camera, rect, cog) {
                if rect.contains(screen) {
                    painter.circle_stroke(
                        screen,
                        5.0,
                        egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(255, 210, 55)),
                    );
                    painter.text(
                        screen + egui::vec2(8.0, -8.0),
                        egui::Align2::LEFT_BOTTOM,
                        "CoG",
                        egui::FontId::monospace(10.5),
                        egui::Color32::from_rgb(255, 210, 55),
                    );
                }
            }
        }

        if self.options.scalar_overlay_enabled {
            if let Some(scalar) = &self.scalar_overlay {
                let bar_w = 18.0;
                let bar_h = 110.0;
                let bar_min = egui::pos2(rect.right() - 78.0, rect.bottom() - bar_h - 18.0);
                let steps = 12;
                let step_h = bar_h / (steps as f32);
                for i in 0..steps {
                    let t = 1.0 - (i as f32 + 0.5) / (steps as f32);
                    let rgb = sample_colormap_preview(scalar.colormap, t);
                    let seg = egui::Rect::from_min_size(
                        egui::pos2(bar_min.x, bar_min.y + (i as f32) * step_h),
                        egui::vec2(bar_w, step_h + 0.5),
                    );
                    painter.rect_filled(seg, 0.0, rgb);
                }
                painter.text(
                    egui::pos2(bar_min.x + bar_w + 4.0, bar_min.y),
                    egui::Align2::LEFT_TOP,
                    format!("{:.2} {}", scalar.max_value, scalar.unit_label),
                    egui::FontId::monospace(10.0),
                    text_color,
                );
                painter.text(
                    egui::pos2(bar_min.x + bar_w + 4.0, bar_min.y + bar_h),
                    egui::Align2::LEFT_BOTTOM,
                    format!("{:.2} {}", scalar.min_value, scalar.unit_label),
                    egui::FontId::monospace(10.0),
                    text_color,
                );
            }
        }
    }

    pub fn teardown(&mut self, render_state: &egui_wgpu::RenderState) {
        self.clear(Some(render_state));
        remove_instance(render_state, self.instance_id);
        self.initialized = false;
    }
}

struct CadPaintCallback {
    instance_id: ViewportInstanceId,
    target_format: wgpu::TextureFormat,
    viewport_px: [u32; 2],
    camera: OrbitCamera,
    options: CadRenderOptions,
    scene: Arc<CadScene>,
    scalar_overlay: Option<Arc<ScalarFieldOverlay>>,
    collision_overlay: Option<Arc<CollisionOverlay>>,
    selected_entity: Option<String>,
    scene_gen: u64,
    scalar_gen: u64,
    collision_gen: u64,
}

impl egui_wgpu::CallbackTrait for CadPaintCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &egui_wgpu::ScreenDescriptor,
        egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let store = CadCallbackStore::ensure_in_resources(
            callback_resources,
            device,
            self.target_format,
        );
        let CadCallbackStore {
            pipelines,
            blit,
            instances,
        } = store;

        let inst = instances.entry(self.instance_id).or_insert_with(|| {
            use wgpu::util::DeviceExt as _;
            let zero_cam = CameraUniform {
                view_proj: [[0.0; 4]; 4],
                camera_pos: [0.0; 4],
                clip_plane: [0.0; 4],
                scalar_params: [0.0; 4],
                light_dir: [0.55, 0.80, 0.45, 0.34],
                section_color: [0.88, 0.42, 0.18, 1.0],
            };
            let camera_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("cad_instance_camera_uniform"),
                contents: bytemuck::bytes_of(&zero_cam),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
            let camera_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("cad_instance_camera_bg"),
                layout: &pipelines.camera_bgl,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: camera_buf.as_entire_binding(),
                }],
            });
            crate::cad::gpu::CadInstanceGpu {
                camera_buf,
                camera_bg,
                scene: None,
                offscreen: None,
                scene_gen: 0,
                scalar_gen: 0,
                collision_gen: 0,
                selected_name: None,
            }
        });

        // 1. Upload scene or apply incremental scalar/collision updates
        if inst.scene.is_none() || inst.scene_gen != self.scene_gen {
            inst.scene = Some(GpuCadScene::upload(
                device,
                &pipelines.material_bgl,
                &self.scene,
                self.scalar_overlay.as_deref(),
                self.collision_overlay.as_deref(),
            ));
            inst.scene_gen = self.scene_gen;
            inst.scalar_gen = self.scalar_gen;
            inst.collision_gen = self.collision_gen;
            inst.selected_name = None;
        } else if let Some(gpu_scene) = &mut inst.scene {
            if inst.scalar_gen != self.scalar_gen {
                gpu_scene.update_scalars(queue, self.scalar_overlay.as_deref());
                inst.scalar_gen = self.scalar_gen;
            }
            if inst.collision_gen != self.collision_gen {
                gpu_scene.update_collision(device, self.collision_overlay.as_deref());
                inst.collision_gen = self.collision_gen;
            }
        }

        if let Some(gpu_scene) = &inst.scene {
            if inst.selected_name != self.selected_entity {
                gpu_scene.update_selection(queue, &self.scene, self.selected_entity.as_deref());
                inst.selected_name = self.selected_entity.clone();
            }
        }

        // 2. Ensure off-screen color+depth+MSAA target matches viewport pixel dimensions
        let [w, h] = self.viewport_px;
        let recreate_target = inst
            .offscreen
            .as_ref()
            .map_or(true, |t| t.width != w || t.height != h);
        if recreate_target {
            inst.offscreen = Some(CadOffscreenTarget::new(
                device,
                w,
                h,
                4,
                Some(blit),
                false,
            ));
        }

        // 3. Update camera uniform and encode the offscreen 3D render pass
        let aspect = (w as f32) / (h.max(1) as f32);
        let cam_uniform = build_camera_uniform(
            &self.camera,
            aspect,
            &self.scene.bounds,
            &self.options,
            self.scalar_overlay.as_deref(),
        );
        queue.write_buffer(&inst.camera_buf, 0, bytemuck::bytes_of(&cam_uniform));

        if let Some(target) = &inst.offscreen {
            encode_cad_offscreen_pass(
                egui_encoder,
                pipelines,
                target,
                &inst.camera_bg,
                inst.scene.as_ref(),
                &self.options,
            );
        }

        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        let Some(store) = callback_resources.get::<CadCallbackStore>() else {
            return;
        };
        let Some(inst) = store.instances.get(&self.instance_id) else {
            return;
        };
        let Some(target) = &inst.offscreen else {
            return;
        };
        let Some(blit_bg) = &target.blit_bind_group else {
            return;
        };

        render_pass.set_pipeline(&store.blit.pipeline);
        render_pass.set_bind_group(0, blit_bg, &[]);
        render_pass.draw(0..3, 0..1);
    }
}

fn project_world_to_screen(
    camera: &OrbitCamera,
    rect: egui::Rect,
    world: Point3<f32>,
) -> Option<egui::Pos2> {
    let aspect = rect.width().max(1.0) / rect.height().max(1.0);
    let vp = camera.view_projection(aspect);
    let clip = vp * world.to_homogeneous();
    if clip.w <= 1e-5 {
        return None;
    }
    let ndc = clip.xyz() / clip.w;
    if ndc.z < 0.0 || ndc.z > 1.0 {
        return None;
    }
    let sx = rect.left() + (ndc.x * 0.5 + 0.5) * rect.width();
    let sy = rect.top() + (0.5 - ndc.y * 0.5) * rect.height();
    Some(egui::pos2(sx, sy))
}

fn pick_mesh_at_point(
    camera: &OrbitCamera,
    scene: &CadScene,
    rect: egui::Rect,
    pointer: egui::Pos2,
) -> Option<String> {
    let aspect = rect.width().max(1.0) / rect.height().max(1.0);
    let inv_vp = camera.view_projection(aspect).try_inverse()?;

    let ndc_x = ((pointer.x - rect.left()) / rect.width().max(1.0)) * 2.0 - 1.0;
    let ndc_y = 1.0 - ((pointer.y - rect.top()) / rect.height().max(1.0)) * 2.0;

    let near_h = inv_vp * nalgebra::Vector4::new(ndc_x, ndc_y, 0.0, 1.0);
    let far_h = inv_vp * nalgebra::Vector4::new(ndc_x, ndc_y, 1.0, 1.0);
    if near_h.w.abs() < 1e-6 || far_h.w.abs() < 1e-6 {
        return None;
    }
    let origin = Point3::from(near_h.xyz() / near_h.w);
    let far = Point3::from(far_h.xyz() / far_h.w);
    let dir = (far - origin).normalize();

    let mut best_t = f32::INFINITY;
    let mut best_name: Option<String> = None;

    for mesh in &scene.meshes {
        let Some(aabb) = mesh_aabb(&mesh.positions) else {
            continue;
        };
        if let Some(t) = ray_aabb_intersect(origin, dir, &aabb) {
            if t < best_t {
                best_t = t;
                best_name = Some(mesh.name.clone());
            }
        }
    }
    best_name
}

fn mesh_aabb(positions: &[[f32; 3]]) -> Option<Aabb3> {
    if positions.is_empty() {
        return None;
    }
    let mut min = Vector3::new(f32::INFINITY, f32::INFINITY, f32::INFINITY);
    let mut max = Vector3::new(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for &p in positions {
        min.x = min.x.min(p[0]);
        min.y = min.y.min(p[1]);
        min.z = min.z.min(p[2]);
        max.x = max.x.max(p[0]);
        max.y = max.y.max(p[1]);
        max.z = max.z.max(p[2]);
    }
    Some(Aabb3 {
        min: Point3::from(min),
        max: Point3::from(max),
    })
}

fn ray_aabb_intersect(origin: Point3<f32>, dir: Vector3<f32>, aabb: &Aabb3) -> Option<f32> {
    let mut tmin = 0.0_f32;
    let mut tmax = f32::INFINITY;

    for axis in 0..3 {
        let d = dir[axis];
        let o = origin[axis];
        let bmin = aabb.min[axis];
        let bmax = aabb.max[axis];
        if d.abs() < 1e-8 {
            if o < bmin || o > bmax {
                return None;
            }
        } else {
            let inv_d = 1.0 / d;
            let mut t1 = (bmin - o) * inv_d;
            let mut t2 = (bmax - o) * inv_d;
            if t1 > t2 {
                std::mem::swap(&mut t1, &mut t2);
            }
            tmin = tmin.max(t1);
            tmax = tmax.min(t2);
            if tmin > tmax {
                return None;
            }
        }
    }
    Some(tmin)
}

fn sample_colormap_preview(kind: ColorMapKind, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let (r, g, b) = match kind {
        ColorMapKind::Coolwarm => {
            if t < 0.5 {
                let u = t * 2.0;
                (0.23 + u * 0.635, 0.299 + u * 0.566, 0.754 + u * 0.111)
            } else {
                let u = (t - 0.5) * 2.0;
                (0.865 - u * 0.159, 0.865 - u * 0.849, 0.865 - u * 0.715)
            }
        }
        ColorMapKind::Inferno => (
            (0.08 + 0.90 * t.powf(0.8)).min(1.0),
            (0.95 * t.powf(1.8)).min(1.0),
            (0.45 * (1.0 - (t - 0.35).abs() * 2.0).max(0.0) + 0.6 * t.powf(3.0)).min(1.0),
        ),
        ColorMapKind::Turbo => (
            (1.0 - (t - 0.75).abs() * 2.1).clamp(0.1, 1.0),
            (1.0 - (t - 0.5).abs() * 2.2).clamp(0.1, 1.0),
            (1.0 - (t - 0.2).abs() * 2.2).clamp(0.1, 1.0),
        ),
        ColorMapKind::Viridis => (
            (0.27 + 0.72 * t.powf(1.6)).min(1.0),
            (0.05 + 0.85 * t).min(1.0),
            (0.33 + 0.35 * (1.0 - (t - 0.35).abs() * 2.2).max(0.0)).min(1.0),
        ),
    };
    egui::Color32::from_rgb(
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8,
    )
}
