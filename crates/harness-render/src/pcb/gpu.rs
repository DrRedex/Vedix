//! Instanced 2D SDF + filled polygon `wgpu 23` pipelines and `ViewportInstanceId`-keyed
//! `CallbackResources` lifecycle management for `Pcb2dViewport` & `HeadlessRenderer`.

use std::collections::HashMap;
use std::num::NonZeroU64;

use wgpu::util::DeviceExt as _;

use crate::camera::OrthoCamera2D;
use crate::pcb::{
    MarkerSeverity, PcbBoard, PcbCameraUniform, PcbGraphic, PcbInstance, PcbLayer,
    PcbLayerVisibility, PcbMarker, PcbPad, PcbPadShape, PcbPadType, PcbPolyVertex,
};
use crate::{ViewportInstanceId, PCB_WGSL};

const COLOR_EDGE_CUTS: [f32; 4] = [0.95, 0.80, 0.28, 1.0];
const COLOR_F_CU: [f32; 4] = [0.82, 0.24, 0.22, 0.88];
const COLOR_B_CU: [f32; 4] = [0.22, 0.48, 0.88, 0.84];
const COLOR_F_SILKS: [f32; 4] = [0.92, 0.94, 0.96, 0.90];
const COLOR_B_SILKS: [f32; 4] = [0.58, 0.72, 0.86, 0.75];
const COLOR_THT_PAD: [f32; 4] = [0.88, 0.72, 0.26, 0.95];
const COLOR_NPTH_PAD: [f32; 4] = [0.22, 0.25, 0.30, 0.95];
const COLOR_VIA: [f32; 4] = [0.76, 0.78, 0.82, 0.95];
const COLOR_ERR_MARKER: [f32; 4] = [0.98, 0.20, 0.24, 0.96];
const COLOR_WARN_MARKER: [f32; 4] = [0.98, 0.72, 0.16, 0.96];

/// Reusable `wgpu` pipelines for instanced 2D PCB rendering (interactive & headless).
pub struct PcbPipelines {
    pub camera_bgl: wgpu::BindGroupLayout,
    pub poly_pipeline: wgpu::RenderPipeline,
    pub sdf_pipeline: wgpu::RenderPipeline,
}

impl PcbPipelines {
    pub fn new(
        device: &wgpu::Device,
        target_format: wgpu::TextureFormat,
        sample_count: u32,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("harness_pcb_wgsl"),
            source: wgpu::ShaderSource::Wgsl(PCB_WGSL.into()),
        });

        let camera_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("pcb_camera_bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: NonZeroU64::new(std::mem::size_of::<PcbCameraUniform>() as u64),
                },
                count: None,
            }],
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pcb_pipeline_layout"),
            bind_group_layouts: &[&camera_bgl],
            push_constant_ranges: &[],
        });

        let poly_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pcb_poly_pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_poly"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<PcbPolyVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[
                        wgpu::VertexAttribute {
                            offset: 0,
                            shader_location: 0,
                            format: wgpu::VertexFormat::Float32x2,
                        },
                        wgpu::VertexAttribute {
                            offset: 8,
                            shader_location: 1,
                            format: wgpu::VertexFormat::Float32x4,
                        },
                    ],
                }],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: sample_count,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_poly"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });

        let sdf_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pcb_sdf_pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_sdf"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<PcbInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &[
                        wgpu::VertexAttribute {
                            offset: 0,
                            shader_location: 0,
                            format: wgpu::VertexFormat::Float32x4,
                        },
                        wgpu::VertexAttribute {
                            offset: 16,
                            shader_location: 1,
                            format: wgpu::VertexFormat::Float32x4,
                        },
                        wgpu::VertexAttribute {
                            offset: 32,
                            shader_location: 2,
                            format: wgpu::VertexFormat::Float32x4,
                        },
                        wgpu::VertexAttribute {
                            offset: 48,
                            shader_location: 3,
                            format: wgpu::VertexFormat::Uint32x4,
                        },
                    ],
                }],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: sample_count,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_sdf"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });

        Self {
            camera_bgl,
            poly_pipeline,
            sdf_pipeline,
        }
    }
}

pub struct GpuPcbScene {
    pub poly_buf: Option<wgpu::Buffer>,
    pub poly_vertex_count: u32,
    pub instance_buf: Option<wgpu::Buffer>,
    pub instance_count: u32,
}

impl GpuPcbScene {
    pub fn upload(
        device: &wgpu::Device,
        board: &PcbBoard,
        visibility: &PcbLayerVisibility,
        markers: &[PcbMarker],
        selected_id: Option<&str>,
    ) -> Self {
        let (polys, instances) =
            build_pcb_gpu_primitives(board, visibility, markers, selected_id);

        let (poly_buf, poly_vertex_count) = if polys.is_empty() {
            (None, 0)
        } else {
            let count = polys.len() as u32;
            let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("pcb_poly_vertices"),
                contents: bytemuck::cast_slice(&polys),
                usage: wgpu::BufferUsages::VERTEX,
            });
            (Some(buf), count)
        };

        let (instance_buf, instance_count) = if instances.is_empty() {
            (None, 0)
        } else {
            let count = instances.len() as u32;
            let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("pcb_sdf_instances"),
                contents: bytemuck::cast_slice(&instances),
                usage: wgpu::BufferUsages::VERTEX,
            });
            (Some(buf), count)
        };

        Self {
            poly_buf,
            poly_vertex_count,
            instance_buf,
            instance_count,
        }
    }
}

/// Builds painter-ordered polygon triangles and SDF instances for all visible PCB layers.
#[must_use]
pub fn build_pcb_gpu_primitives(
    board: &PcbBoard,
    visibility: &PcbLayerVisibility,
    markers: &[PcbMarker],
    selected_id: Option<&str>,
) -> (Vec<PcbPolyVertex>, Vec<PcbInstance>) {
    let mut polys = Vec::new();
    let mut instances = Vec::new();

    // 1. Back Silkscreen
    if visibility.b_silks {
        emit_layer_graphics(
            board,
            PcbLayer::BackSilkscreen,
            COLOR_B_SILKS,
            &mut polys,
            &mut instances,
        );
    }

    // 2. Back Copper graphics & tracks
    if visibility.b_cu {
        emit_layer_graphics(
            board,
            PcbLayer::BackCopper,
            COLOR_B_CU,
            &mut polys,
            &mut instances,
        );
        emit_layer_tracks(board, PcbLayer::BackCopper, COLOR_B_CU, &mut instances);
    }

    // 3. Back-only SMD pads
    if visibility.pads && visibility.b_cu {
        for (idx, pad) in board.pads.iter().enumerate() {
            if pad.on_back_cu && !pad.on_front_cu {
                let sel = selected_id == Some(format!("pad:{idx}:{}", pad.number).as_str());
                instances.push(pad_to_instance(pad, COLOR_B_CU, 2, sel));
            }
        }
    }

    // 4. Front Copper graphics & tracks
    if visibility.f_cu {
        emit_layer_graphics(
            board,
            PcbLayer::FrontCopper,
            COLOR_F_CU,
            &mut polys,
            &mut instances,
        );
        emit_layer_tracks(board, PcbLayer::FrontCopper, COLOR_F_CU, &mut instances);
    }

    // 5. Front SMD, ThruHole, and NPTH pads
    if visibility.pads {
        for (idx, pad) in board.pads.iter().enumerate() {
            let show = match pad.pad_type {
                PcbPadType::Smd => pad.on_front_cu && visibility.f_cu,
                PcbPadType::ThruHole => {
                    (pad.on_front_cu && visibility.f_cu) || (pad.on_back_cu && visibility.b_cu)
                }
                PcbPadType::NpThruHole => true,
            };
            if !show {
                continue;
            }
            if pad.on_back_cu && !pad.on_front_cu && matches!(pad.pad_type, PcbPadType::Smd) {
                continue;
            }
            let color = match pad.pad_type {
                PcbPadType::Smd => COLOR_F_CU,
                PcbPadType::ThruHole => COLOR_THT_PAD,
                PcbPadType::NpThruHole => COLOR_NPTH_PAD,
            };
            let sel = selected_id == Some(format!("pad:{idx}:{}", pad.number).as_str());
            instances.push(pad_to_instance(pad, color, 1, sel));
        }
    }

    // 6. Vias & Drills
    if visibility.vias_and_drills {
        for (idx, via) in board.vias.iter().enumerate() {
            let sel = selected_id == Some(format!("via:{idx}").as_str());
            instances.push(PcbInstance {
                p0_p1: [
                    via.position_mm.x,
                    via.position_mm.y,
                    via.outer_diameter_mm * 0.5,
                    via.drill_diameter_mm * 0.5,
                ],
                params: [3.0, 0.0, 0.0, 0.0],
                color: COLOR_VIA,
                flags: [5, via.net_id, u32::from(sel), 0],
            });
        }
    }

    // 7. Front Silkscreen
    if visibility.f_silks {
        emit_layer_graphics(
            board,
            PcbLayer::FrontSilkscreen,
            COLOR_F_SILKS,
            &mut polys,
            &mut instances,
        );
    }

    // 8. Edge.Cuts
    if visibility.edge_cuts {
        emit_layer_graphics(
            board,
            PcbLayer::EdgeCuts,
            COLOR_EDGE_CUTS,
            &mut polys,
            &mut instances,
        );
    }

    // 9. ERC / DRC Markers
    if visibility.markers {
        for marker in markers {
            let color = match marker.severity {
                MarkerSeverity::Error => COLOR_ERR_MARKER,
                MarkerSeverity::Warning => COLOR_WARN_MARKER,
            };
            let sel = selected_id == Some(marker.id.as_str());
            instances.push(PcbInstance {
                p0_p1: [marker.position_mm[0], marker.position_mm[1], 11.0, 0.0],
                params: [4.0, 0.0, 0.0, 0.0],
                color,
                flags: [6, 0, u32::from(sel), 0],
            });
        }
    }

    (polys, instances)
}

fn emit_layer_tracks(
    board: &PcbBoard,
    layer: PcbLayer,
    color: [f32; 4],
    instances: &mut Vec<PcbInstance>,
) {
    let layer_id = layer_bit(layer);
    for track in &board.tracks {
        if track.layer != layer {
            continue;
        }
        instances.push(PcbInstance {
            p0_p1: [
                track.start_mm.x,
                track.start_mm.y,
                track.end_mm.x,
                track.end_mm.y,
            ],
            params: [0.0, (track.width_mm * 0.5).max(0.01), 0.0, 0.0],
            color,
            flags: [layer_id, track.net_id, 0, 0],
        });
    }
}

fn emit_layer_graphics(
    board: &PcbBoard,
    layer: PcbLayer,
    color: [f32; 4],
    polys: &mut Vec<PcbPolyVertex>,
    instances: &mut Vec<PcbInstance>,
) {
    let layer_id = layer_bit(layer);
    for graphic in &board.graphics {
        match graphic {
            PcbGraphic::Line {
                start_mm,
                end_mm,
                width_mm,
                layer: g_layer,
            } if *g_layer == layer => {
                instances.push(PcbInstance {
                    p0_p1: [start_mm.x, start_mm.y, end_mm.x, end_mm.y],
                    params: [0.0, (width_mm * 0.5).max(0.015), 0.0, 0.0],
                    color,
                    flags: [layer_id, 0, 0, 0],
                });
            }
            PcbGraphic::Rect {
                start_mm,
                end_mm,
                width_mm,
                filled,
                layer: g_layer,
            } if *g_layer == layer => {
                if *filled {
                    let x0 = start_mm.x.min(end_mm.x);
                    let x1 = start_mm.x.max(end_mm.x);
                    let y0 = start_mm.y.min(end_mm.y);
                    let y1 = start_mm.y.max(end_mm.y);
                    let fill_col = [color[0], color[1], color[2], color[3] * 0.35];
                    for pos in [
                        [x0, y0],
                        [x1, y0],
                        [x1, y1],
                        [x0, y0],
                        [x1, y1],
                        [x0, y1],
                    ] {
                        polys.push(PcbPolyVertex {
                            position: pos,
                            color: fill_col,
                        });
                    }
                }
                let half_w = (width_mm * 0.5).max(0.015);
                let corners = [
                    [start_mm.x, start_mm.y],
                    [end_mm.x, start_mm.y],
                    [end_mm.x, end_mm.y],
                    [start_mm.x, end_mm.y],
                ];
                for i in 0..4 {
                    let a = corners[i];
                    let b = corners[(i + 1) % 4];
                    instances.push(PcbInstance {
                        p0_p1: [a[0], a[1], b[0], b[1]],
                        params: [0.0, half_w, 0.0, 0.0],
                        color,
                        flags: [layer_id, 0, 0, 0],
                    });
                }
            }
            PcbGraphic::Circle {
                center_mm,
                radius_mm,
                width_mm,
                layer: g_layer,
            } if *g_layer == layer => {
                let half_w = (width_mm * 0.5).max(0.015);
                let segs = 24;
                for i in 0..segs {
                    let a0 = (i as f32 / segs as f32) * std::f32::consts::TAU;
                    let a1 = ((i + 1) as f32 / segs as f32) * std::f32::consts::TAU;
                    instances.push(PcbInstance {
                        p0_p1: [
                            center_mm.x + radius_mm * a0.cos(),
                            center_mm.y + radius_mm * a0.sin(),
                            center_mm.x + radius_mm * a1.cos(),
                            center_mm.y + radius_mm * a1.sin(),
                        ],
                        params: [0.0, half_w, 0.0, 0.0],
                        color,
                        flags: [layer_id, 0, 0, 0],
                    });
                }
            }
            PcbGraphic::Poly {
                points_mm,
                width_mm,
                filled,
                layer: g_layer,
            } if *g_layer == layer => {
                if *filled && points_mm.len() >= 3 {
                    let fill_col = [color[0], color[1], color[2], color[3] * 0.35];
                    let p0 = points_mm[0];
                    for i in 1..(points_mm.len() - 1) {
                        let p1 = points_mm[i];
                        let p2 = points_mm[i + 1];
                        for p in [p0, p1, p2] {
                            polys.push(PcbPolyVertex {
                                position: [p.x, p.y],
                                color: fill_col,
                            });
                        }
                    }
                }
                let half_w = (width_mm * 0.5).max(0.015);
                for i in 0..points_mm.len() {
                    let a = points_mm[i];
                    let b = points_mm[(i + 1) % points_mm.len()];
                    instances.push(PcbInstance {
                        p0_p1: [a.x, a.y, b.x, b.y],
                        params: [0.0, half_w, 0.0, 0.0],
                        color,
                        flags: [layer_id, 0, 0, 0],
                    });
                }
            }
            _ => {}
        }
    }
}

fn pad_to_instance(
    pad: &PcbPad,
    color: [f32; 4],
    layer_id: u32,
    selected: bool,
) -> PcbInstance {
    let hw = (pad.size_mm[0] * 0.5).max(0.02);
    let hh = (pad.size_mm[1] * 0.5).max(0.02);
    let (kind, corner_r) = match pad.shape {
        PcbPadShape::Rect => (1.0, 0.0),
        PcbPadShape::RoundRect => (1.0, hw.min(hh) * pad.roundrect_ratio.clamp(0.0, 0.5) * 2.0),
        PcbPadShape::Circle | PcbPadShape::Oval => (2.0, hw.min(hh)),
    };
    PcbInstance {
        p0_p1: [pad.position_mm.x, pad.position_mm.y, hw, hh],
        params: [kind, corner_r, pad.drill_diameter_mm * 0.5, -pad.rotation_rad],
        color,
        flags: [layer_id, pad.net_id, u32::from(selected), 0],
    }
}

const fn layer_bit(layer: PcbLayer) -> u32 {
    match layer {
        PcbLayer::EdgeCuts => 0,
        PcbLayer::FrontCopper => 1,
        PcbLayer::BackCopper => 2,
        PcbLayer::FrontSilkscreen => 3,
        PcbLayer::BackSilkscreen => 4,
    }
}

#[must_use]
pub fn build_pcb_camera_uniform(
    camera: &OrthoCamera2D,
    viewport_px: [f32; 2],
) -> PcbCameraUniform {
    let proj = camera.ortho_matrix(viewport_px);
    PcbCameraUniform {
        ortho_proj: proj.into(),
        viewport_params: [
            camera.zoom_px_per_mm,
            1.0 / viewport_px[0].max(1.0),
            1.0 / viewport_px[1].max(1.0),
            0.0,
        ],
    }
}

/// Encodes the 2D PCB polygon + instanced SDF passes into an active render pass.
pub fn encode_pcb_draw_calls(
    render_pass: &mut wgpu::RenderPass<'_>,
    pipelines: &PcbPipelines,
    camera_bg: &wgpu::BindGroup,
    scene: &GpuPcbScene,
) {
    if let Some(poly_buf) = &scene.poly_buf {
        if scene.poly_vertex_count > 0 {
            render_pass.set_pipeline(&pipelines.poly_pipeline);
            render_pass.set_bind_group(0, camera_bg, &[]);
            render_pass.set_vertex_buffer(0, poly_buf.slice(..));
            render_pass.draw(0..scene.poly_vertex_count, 0..1);
        }
    }

    if let Some(inst_buf) = &scene.instance_buf {
        if scene.instance_count > 0 {
            render_pass.set_pipeline(&pipelines.sdf_pipeline);
            render_pass.set_bind_group(0, camera_bg, &[]);
            render_pass.set_vertex_buffer(0, inst_buf.slice(..));
            render_pass.draw(0..6, 0..scene.instance_count);
        }
    }
}

// ============================================================================
// Interactive `egui-wgpu` CallbackResources Store (keyed by ViewportInstanceId)
// ============================================================================

#[derive(Clone, PartialEq, Eq)]
pub struct PcbCacheKey {
    pub board_gen: u64,
    pub markers_gen: u64,
    pub visibility: PcbLayerVisibility,
    pub selected_id: Option<String>,
}

pub struct PcbInstanceGpu {
    pub camera_buf: wgpu::Buffer,
    pub camera_bg: wgpu::BindGroup,
    pub scene: Option<GpuPcbScene>,
    pub cache_key: Option<PcbCacheKey>,
}

pub struct PcbCallbackStore {
    pub pipelines: PcbPipelines,
    pub instances: HashMap<ViewportInstanceId, PcbInstanceGpu>,
}

impl PcbCallbackStore {
    pub fn ensure_in_resources<'a>(
        resources: &'a mut egui_wgpu::CallbackResources,
        device: &wgpu::Device,
        target_format: wgpu::TextureFormat,
    ) -> &'a mut Self {
        if !resources.contains::<Self>() {
            let pipelines = PcbPipelines::new(device, target_format, 1);
            resources.insert(Self {
                pipelines,
                instances: HashMap::new(),
            });
        }
        resources
            .get_mut::<Self>()
            .expect("PcbCallbackStore inserted just above")
    }

    pub fn ensure_instance(
        &mut self,
        device: &wgpu::Device,
        instance_id: ViewportInstanceId,
    ) -> &mut PcbInstanceGpu {
        let camera_bgl = &self.pipelines.camera_bgl;
        self.instances.entry(instance_id).or_insert_with(|| {
            let zero_cam = PcbCameraUniform {
                ortho_proj: [[0.0; 4]; 4],
                viewport_params: [1.0; 4],
            };
            let camera_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("pcb_instance_camera_uniform"),
                contents: bytemuck::bytes_of(&zero_cam),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
            let camera_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("pcb_instance_camera_bg"),
                layout: camera_bgl,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: camera_buf.as_entire_binding(),
                }],
            });
            PcbInstanceGpu {
                camera_buf,
                camera_bg,
                scene: None,
                cache_key: None,
            }
        })
    }
}

pub fn evict_instance_board(
    render_state: &egui_wgpu::RenderState,
    instance_id: ViewportInstanceId,
) {
    let mut renderer = render_state.renderer.write();
    if let Some(store) = renderer.callback_resources.get_mut::<PcbCallbackStore>() {
        if let Some(inst) = store.instances.get_mut(&instance_id) {
            inst.scene = None;
            inst.cache_key = None;
        }
    }
    render_state.device.poll(wgpu::Maintain::Poll);
}

pub fn remove_instance(render_state: &egui_wgpu::RenderState, instance_id: ViewportInstanceId) {
    let mut renderer = render_state.renderer.write();
    if let Some(store) = renderer.callback_resources.get_mut::<PcbCallbackStore>() {
        store.instances.remove(&instance_id);
        if store.instances.is_empty() {
            renderer.callback_resources.remove::<PcbCallbackStore>();
        }
    }
    render_state.device.poll(wgpu::Maintain::Poll);
}

#[must_use]
pub fn has_instance_gpu_resources(
    render_state: &egui_wgpu::RenderState,
    instance_id: ViewportInstanceId,
) -> bool {
    let renderer = render_state.renderer.read();
    renderer
        .callback_resources
        .get::<PcbCallbackStore>()
        .and_then(|store| store.instances.get(&instance_id))
        .is_some_and(|inst| inst.scene.is_some())
}
