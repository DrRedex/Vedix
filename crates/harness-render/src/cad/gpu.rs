//! `wgpu 23` 3D CAD pipelines, split vertex/scalar buffers, shared offscreen render pass,
//! and `ViewportInstanceId`-keyed `CallbackResources` lifecycle management.

use std::collections::HashMap;
use std::num::NonZeroU64;

use wgpu::util::DeviceExt as _;

use crate::cad::{
    Aabb3, CadCollisionVertex, CadLineVertex, CadRenderOptions, CadScalarVertex, CadScene,
    CadVertex, CameraUniform, CollisionOverlay, MaterialUniform, ScalarFieldOverlay, ShadingMode,
};
use crate::camera::OrbitCamera;
use crate::{ViewportInstanceId, BLIT_WGSL, CAD_WGSL};

pub const CAD_COLOR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
pub const CAD_DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// Reusable `wgpu` pipelines for 3D CAD off-screen rendering (interactive & headless).
pub struct CadPipelines {
    pub camera_bgl: wgpu::BindGroupLayout,
    pub material_bgl: wgpu::BindGroupLayout,
    pub shaded_pipeline: wgpu::RenderPipeline,
    pub line_pipeline: wgpu::RenderPipeline,
    pub collision_pipeline: wgpu::RenderPipeline,
}

impl CadPipelines {
    pub fn new(device: &wgpu::Device, sample_count: u32) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("harness_cad_wgsl"),
            source: wgpu::ShaderSource::Wgsl(CAD_WGSL.into()),
        });

        let camera_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cad_camera_bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: NonZeroU64::new(std::mem::size_of::<CameraUniform>() as u64),
                },
                count: None,
            }],
        });

        let material_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cad_material_bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: NonZeroU64::new(std::mem::size_of::<MaterialUniform>() as u64),
                },
                count: None,
            }],
        });

        let shaded_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cad_shaded_layout"),
            bind_group_layouts: &[&camera_bgl, &material_bgl],
            push_constant_ranges: &[],
        });

        let camera_only_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cad_overlay_layout"),
            bind_group_layouts: &[&camera_bgl],
            push_constant_ranges: &[],
        });

        let shaded_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("cad_shaded_pipeline"),
            layout: Some(&shaded_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_shaded"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[
                    // Slot 0: immutable mesh geometry (pos, normal, color)
                    wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<CadVertex>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &[
                            wgpu::VertexAttribute {
                                offset: 0,
                                shader_location: 0,
                                format: wgpu::VertexFormat::Float32x3,
                            },
                            wgpu::VertexAttribute {
                                offset: 12,
                                shader_location: 1,
                                format: wgpu::VertexFormat::Float32x3,
                            },
                            wgpu::VertexAttribute {
                                offset: 24,
                                shader_location: 2,
                                format: wgpu::VertexFormat::Float32x3,
                            },
                        ],
                    },
                    // Slot 1: independent FEA scalar field stream
                    wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<CadScalarVertex>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &[wgpu::VertexAttribute {
                            offset: 0,
                            shader_location: 3,
                            format: wgpu::VertexFormat::Float32,
                        }],
                    },
                ],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None, // keep cut interiors visible during section clipping
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: CAD_DEPTH_FORMAT,
                depth_write_enabled: true,
                depth_compare: wgpu::CompareFunction::LessEqual,
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: sample_count,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_shaded"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: CAD_COLOR_FORMAT,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });

        let line_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("cad_line_pipeline"),
            layout: Some(&camera_only_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_line"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<CadLineVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[
                        wgpu::VertexAttribute {
                            offset: 0,
                            shader_location: 0,
                            format: wgpu::VertexFormat::Float32x3,
                        },
                        wgpu::VertexAttribute {
                            offset: 12,
                            shader_location: 1,
                            format: wgpu::VertexFormat::Float32x4,
                        },
                    ],
                }],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::LineList,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: CAD_DEPTH_FORMAT,
                depth_write_enabled: false,
                depth_compare: wgpu::CompareFunction::LessEqual,
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState {
                count: sample_count,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_line"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: CAD_COLOR_FORMAT,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });

        let collision_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("cad_collision_pipeline"),
            layout: Some(&camera_only_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_collision"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<CadCollisionVertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &[wgpu::VertexAttribute {
                        offset: 0,
                        shader_location: 0,
                        format: wgpu::VertexFormat::Float32x3,
                    }],
                }],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: CAD_DEPTH_FORMAT,
                depth_write_enabled: false,
                depth_compare: wgpu::CompareFunction::LessEqual,
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState {
                    constant: -2,
                    slope_scale: -2.0,
                    clamp: 0.0,
                },
            }),
            multisample: wgpu::MultisampleState {
                count: sample_count,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_collision"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: CAD_COLOR_FORMAT,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });

        Self {
            camera_bgl,
            material_bgl,
            shaded_pipeline,
            line_pipeline,
            collision_pipeline,
        }
    }
}

/// Fullscreen blit pipeline sampling the off-screen CAD texture into `egui`'s render pass.
pub struct BlitPipeline {
    pub bgl: wgpu::BindGroupLayout,
    pub pipeline: wgpu::RenderPipeline,
    pub sampler: wgpu::Sampler,
}

impl BlitPipeline {
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("harness_blit_wgsl"),
            source: wgpu::ShaderSource::Wgsl(BLIT_WGSL.into()),
        });

        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("cad_blit_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cad_blit_layout"),
            bind_group_layouts: &[&bgl],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("cad_blit_pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_blit"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_blit"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("cad_blit_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        Self {
            bgl,
            pipeline,
            sampler,
        }
    }
}

pub struct GpuCadMesh {
    pub vertex_buf: wgpu::Buffer,
    pub scalar_buf: wgpu::Buffer,
    pub vertex_count: usize,
    pub index_buf: wgpu::Buffer,
    pub index_count: u32,
    pub wire_buf: Option<wgpu::Buffer>,
    pub wire_vertex_count: u32,
    pub material_buf: wgpu::Buffer,
    pub material_bind_group: wgpu::BindGroup,
}

pub struct GpuCadScene {
    pub meshes: Vec<GpuCadMesh>,
    pub bbox_line_buf: wgpu::Buffer,
    pub bbox_vertex_count: u32,
    pub cog_line_buf: wgpu::Buffer,
    pub cog_vertex_count: u32,
    pub collision_buf: Option<wgpu::Buffer>,
    pub collision_vertex_count: u32,
}

impl GpuCadScene {
    pub fn upload(
        device: &wgpu::Device,
        material_bgl: &wgpu::BindGroupLayout,
        scene: &CadScene,
        scalar_overlay: Option<&ScalarFieldOverlay>,
        collision_overlay: Option<&CollisionOverlay>,
    ) -> Self {
        let mut gpu_meshes = Vec::with_capacity(scene.meshes.len());
        for (mesh_idx, mesh) in scene.meshes.iter().enumerate() {
            let vertices: Vec<CadVertex> = mesh
                .positions
                .iter()
                .zip(mesh.normals.iter())
                .zip(mesh.colors.iter())
                .map(|((&position, &normal), &color)| CadVertex {
                    position,
                    normal,
                    color,
                })
                .collect();

            let vertex_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("cad_mesh_vertices"),
                contents: bytemuck::cast_slice(&vertices),
                usage: wgpu::BufferUsages::VERTEX,
            });

            let scalars = build_mesh_scalars(mesh.positions.len(), mesh_idx, scalar_overlay);
            let scalar_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("cad_mesh_scalars"),
                contents: bytemuck::cast_slice(&scalars),
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            });

            let index_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("cad_mesh_indices"),
                contents: bytemuck::cast_slice(&mesh.indices),
                usage: wgpu::BufferUsages::INDEX,
            });

            let (wire_buf, wire_vertex_count) = if mesh.wire_indices.is_empty() {
                (None, 0)
            } else {
                let line_verts: Vec<CadLineVertex> = mesh
                    .wire_indices
                    .iter()
                    .map(|&idx| CadLineVertex {
                        position: mesh.positions[idx as usize],
                        color: [0.06, 0.08, 0.11, 0.72],
                    })
                    .collect();
                let count = line_verts.len() as u32;
                let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("cad_mesh_wireframe"),
                    contents: bytemuck::cast_slice(&line_verts),
                    usage: wgpu::BufferUsages::VERTEX,
                });
                (Some(buf), count)
            };

            let mat_uniform = MaterialUniform {
                base_color: mesh.material.base_color,
                pbr_params: [mesh.material.metallic, mesh.material.roughness, 0.0, 0.0],
            };
            let material_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("cad_mesh_material"),
                contents: bytemuck::bytes_of(&mat_uniform),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });

            let material_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("cad_mesh_material_bg"),
                layout: material_bgl,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: material_buf.as_entire_binding(),
                }],
            });

            gpu_meshes.push(GpuCadMesh {
                vertex_buf,
                scalar_buf,
                vertex_count: mesh.positions.len(),
                index_buf,
                index_count: mesh.indices.len() as u32,
                wire_buf,
                wire_vertex_count,
                material_buf,
                material_bind_group,
            });
        }

        let bbox_verts = build_bbox_lines(&scene.bounds);
        let bbox_vertex_count = bbox_verts.len() as u32;
        let bbox_line_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cad_bbox_lines"),
            contents: bytemuck::cast_slice(&bbox_verts),
            usage: wgpu::BufferUsages::VERTEX,
        });

        let cog_verts = build_cog_lines(&scene.bounds, scene.center_of_gravity);
        let cog_vertex_count = cog_verts.len() as u32;
        let cog_line_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cad_cog_lines"),
            contents: bytemuck::cast_slice(&cog_verts),
            usage: wgpu::BufferUsages::VERTEX,
        });

        let (collision_buf, collision_vertex_count) =
            create_collision_buffer(device, collision_overlay);

        Self {
            meshes: gpu_meshes,
            bbox_line_buf,
            bbox_vertex_count,
            cog_line_buf,
            cog_vertex_count,
            collision_buf,
            collision_vertex_count,
        }
    }

    /// Updates ONLY the per-vertex scalar buffer stream (`CadScalarVertex`) without
    /// reallocating or re-uploading mesh `CadVertex` / index buffers.
    pub fn update_scalars(
        &mut self,
        queue: &wgpu::Queue,
        scalar_overlay: Option<&ScalarFieldOverlay>,
    ) {
        for (mesh_idx, gpu_mesh) in self.meshes.iter_mut().enumerate() {
            let scalars = build_mesh_scalars(gpu_mesh.vertex_count, mesh_idx, scalar_overlay);
            queue.write_buffer(&gpu_mesh.scalar_buf, 0, bytemuck::cast_slice(&scalars));
        }
    }

    /// Updates ONLY the collision highlight triangle buffer.
    pub fn update_collision(
        &mut self,
        device: &wgpu::Device,
        collision_overlay: Option<&CollisionOverlay>,
    ) {
        let (buf, count) = create_collision_buffer(device, collision_overlay);
        self.collision_buf = buf;
        self.collision_vertex_count = count;
    }

    /// Updates selection highlight tint in each mesh's `MaterialUniform`.
    pub fn update_selection(
        &self,
        queue: &wgpu::Queue,
        scene: &CadScene,
        selected_name: Option<&str>,
    ) {
        for (mesh, gpu_mesh) in scene.meshes.iter().zip(self.meshes.iter()) {
            let highlight = if selected_name == Some(mesh.name.as_str()) {
                0.38
            } else {
                0.0
            };
            let mat_uniform = MaterialUniform {
                base_color: mesh.material.base_color,
                pbr_params: [mesh.material.metallic, mesh.material.roughness, highlight, 0.0],
            };
            queue.write_buffer(&gpu_mesh.material_buf, 0, bytemuck::bytes_of(&mat_uniform));
        }
    }
}

fn build_mesh_scalars(
    vertex_count: usize,
    mesh_idx: usize,
    scalar_overlay: Option<&ScalarFieldOverlay>,
) -> Vec<CadScalarVertex> {
    if let Some(overlay) = scalar_overlay {
        if let Some(values) = overlay.per_mesh_scalars.get(mesh_idx) {
            if values.len() == vertex_count {
                return values
                    .iter()
                    .map(|&scalar| CadScalarVertex { scalar })
                    .collect();
            }
        }
    }
    vec![CadScalarVertex { scalar: 0.0 }; vertex_count]
}

fn create_collision_buffer(
    device: &wgpu::Device,
    collision_overlay: Option<&CollisionOverlay>,
) -> (Option<wgpu::Buffer>, u32) {
    let Some(overlay) = collision_overlay else {
        return (None, 0);
    };
    if overlay.triangles.is_empty() {
        return (None, 0);
    }
    let mut verts = Vec::with_capacity(overlay.triangles.len() * 3);
    for tri in &overlay.triangles {
        for p in tri {
            verts.push(CadCollisionVertex {
                position: [p.x, p.y, p.z],
            });
        }
    }
    let count = verts.len() as u32;
    let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("cad_collision_triangles"),
        contents: bytemuck::cast_slice(&verts),
        usage: wgpu::BufferUsages::VERTEX,
    });
    (Some(buf), count)
}

fn build_bbox_lines(bounds: &Aabb3) -> Vec<CadLineVertex> {
    let min = bounds.min;
    let max = bounds.max;
    let c = [
        [min.x, min.y, min.z],
        [max.x, min.y, min.z],
        [max.x, max.y, min.z],
        [min.x, max.y, min.z],
        [min.x, min.y, max.z],
        [max.x, min.y, max.z],
        [max.x, max.y, max.z],
        [min.x, max.y, max.z],
    ];
    let edges = [
        (0, 1),
        (1, 2),
        (2, 3),
        (3, 0),
        (4, 5),
        (5, 6),
        (6, 7),
        (7, 4),
        (0, 4),
        (1, 5),
        (2, 6),
        (3, 7),
    ];
    let color = [0.35, 0.72, 0.96, 0.65];
    let mut out = Vec::with_capacity(edges.len() * 2);
    for (a, b) in edges {
        out.push(CadLineVertex {
            position: c[a],
            color,
        });
        out.push(CadLineVertex {
            position: c[b],
            color,
        });
    }
    out
}

fn build_cog_lines(bounds: &Aabb3, cog: nalgebra::Point3<f32>) -> Vec<CadLineVertex> {
    let r = (bounds.diagonal() * 0.045).max(1e-3);
    let yellow = [1.0, 0.82, 0.22, 0.95];
    let red = [0.95, 0.30, 0.25, 0.95];
    let green = [0.30, 0.90, 0.40, 0.95];
    let blue = [0.30, 0.60, 1.0, 0.95];

    let x0 = [cog.x - r, cog.y, cog.z];
    let x1 = [cog.x + r, cog.y, cog.z];
    let y0 = [cog.x, cog.y - r, cog.z];
    let y1 = [cog.x, cog.y + r, cog.z];
    let z0 = [cog.x, cog.y, cog.z - r];
    let z1 = [cog.x, cog.y, cog.z + r];

    let mut out = vec![
        CadLineVertex { position: x0, color: red },
        CadLineVertex { position: x1, color: red },
        CadLineVertex { position: y0, color: green },
        CadLineVertex { position: y1, color: green },
        CadLineVertex { position: z0, color: blue },
        CadLineVertex { position: z1, color: blue },
    ];

    let d = r * 0.65;
    let pts = [
        [cog.x + d, cog.y, cog.z],
        [cog.x - d, cog.y, cog.z],
        [cog.x, cog.y + d, cog.z],
        [cog.x, cog.y - d, cog.z],
        [cog.x, cog.y, cog.z + d],
        [cog.x, cog.y, cog.z - d],
    ];
    let oct_edges = [
        (0, 2), (2, 1), (1, 3), (3, 0),
        (4, 0), (4, 1), (4, 2), (4, 3),
        (5, 0), (5, 1), (5, 2), (5, 3),
    ];
    for (a, b) in oct_edges {
        out.push(CadLineVertex { position: pts[a], color: yellow });
        out.push(CadLineVertex { position: pts[b], color: yellow });
    }
    out
}

/// Builds the frame `CameraUniform` from camera, scene bounds, options, and optional scalar field.
#[must_use]
pub fn build_camera_uniform(
    camera: &OrbitCamera,
    aspect: f32,
    bounds: &Aabb3,
    options: &CadRenderOptions,
    scalar_overlay: Option<&ScalarFieldOverlay>,
) -> CameraUniform {
    let view_proj = camera.view_projection(aspect);
    let eye = camera.eye_position();
    let shading_id = match options.shading {
        ShadingMode::Pbr => 0.0,
        ShadingMode::BlinnPhong => 1.0,
    };
    let clip_plane = options.section_plane.to_wgsl_plane(bounds);

    let scalar_params = if options.scalar_overlay_enabled {
        if let Some(overlay) = scalar_overlay {
            let span = (overlay.max_value - overlay.min_value).abs();
            let inv_span = if span > 1e-8 { 1.0 / span } else { 0.0 };
            [
                overlay.min_value,
                inv_span,
                overlay.colormap.as_wgsl_id(),
                1.0,
            ]
        } else {
            [0.0, 0.0, 0.0, 0.0]
        }
    } else {
        [0.0, 0.0, 0.0, 0.0]
    };

    CameraUniform {
        view_proj: view_proj.into(),
        camera_pos: [eye.x, eye.y, eye.z, shading_id],
        clip_plane,
        scalar_params,
        light_dir: [0.55, 0.80, 0.45, 0.34],
        section_color: [0.88, 0.42, 0.18, 1.0],
    }
}

/// Off-screen color + optional MSAA + depth render target shared by interactive & headless passes.
pub struct CadOffscreenTarget {
    pub width: u32,
    pub height: u32,
    pub sample_count: u32,
    pub color_tex: wgpu::Texture,
    pub color_view: wgpu::TextureView,
    pub msaa_tex: Option<wgpu::Texture>,
    pub msaa_view: Option<wgpu::TextureView>,
    pub depth_tex: wgpu::Texture,
    pub depth_view: wgpu::TextureView,
    pub blit_bind_group: Option<wgpu::BindGroup>,
}

impl CadOffscreenTarget {
    pub fn new(
        device: &wgpu::Device,
        width: u32,
        height: u32,
        sample_count: u32,
        blit: Option<&BlitPipeline>,
        copy_src: bool,
    ) -> Self {
        let w = width.max(1);
        let h = height.max(1);
        let samples = if sample_count >= 4 { 4 } else { 1 };
        let mut color_usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
        if copy_src {
            color_usage |= wgpu::TextureUsages::COPY_SRC;
        }

        let size = wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        };

        let color_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("cad_offscreen_color"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: CAD_COLOR_FORMAT,
            usage: color_usage,
            view_formats: &[],
        });
        let color_view = color_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let (msaa_tex, msaa_view) = if samples > 1 {
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("cad_offscreen_msaa"),
                size,
                mip_level_count: 1,
                sample_count: samples,
                dimension: wgpu::TextureDimension::D2,
                format: CAD_COLOR_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
            (Some(tex), Some(view))
        } else {
            (None, None)
        };

        let depth_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("cad_offscreen_depth"),
            size,
            mip_level_count: 1,
            sample_count: samples,
            dimension: wgpu::TextureDimension::D2,
            format: CAD_DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let depth_view = depth_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let blit_bind_group = blit.map(|b| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("cad_blit_bg"),
                layout: &b.bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&color_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&b.sampler),
                    },
                ],
            })
        });

        Self {
            width: w,
            height: h,
            sample_count: samples,
            color_tex,
            color_view,
            msaa_tex,
            msaa_view,
            depth_tex,
            depth_view,
            blit_bind_group,
        }
    }
}

/// Encodes the full 3D CAD render pass (shaded + wireframe + BBox + CoG + collision)
/// into `target` using `pipelines`. Used by both interactive `Cad3dViewport` and `HeadlessRenderer`.
pub fn encode_cad_offscreen_pass(
    encoder: &mut wgpu::CommandEncoder,
    pipelines: &CadPipelines,
    target: &CadOffscreenTarget,
    camera_bg: &wgpu::BindGroup,
    scene: Option<&GpuCadScene>,
    options: &CadRenderOptions,
) {
    let (view, resolve_target) = match &target.msaa_view {
        Some(msaa) => (msaa, Some(&target.color_view)),
        None => (&target.color_view, None),
    };

    let bg = options.background_rgba;
    let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("cad_offscreen_pass"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            resolve_target,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color {
                    r: f64::from(bg[0]),
                    g: f64::from(bg[1]),
                    b: f64::from(bg[2]),
                    a: f64::from(bg[3]),
                }),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
            view: &target.depth_view,
            depth_ops: Some(wgpu::Operations {
                load: wgpu::LoadOp::Clear(1.0),
                store: wgpu::StoreOp::Discard,
            }),
            stencil_ops: None,
        }),
        timestamp_writes: None,
        occlusion_query_set: None,
    });

    let Some(scene) = scene else {
        return;
    };

    // 1. Shaded PBR / Blinn-Phong + Section Clipping + Scalar Colormap
    rpass.set_pipeline(&pipelines.shaded_pipeline);
    rpass.set_bind_group(0, camera_bg, &[]);
    for mesh in &scene.meshes {
        rpass.set_bind_group(1, &mesh.material_bind_group, &[]);
        rpass.set_vertex_buffer(0, mesh.vertex_buf.slice(..));
        rpass.set_vertex_buffer(1, mesh.scalar_buf.slice(..));
        rpass.set_index_buffer(mesh.index_buf.slice(..), wgpu::IndexFormat::Uint32);
        rpass.draw_indexed(0..mesh.index_count, 0, 0..1);
    }

    // 2. Collision / Interference Highlight Triangles
    if options.collision_overlay_enabled {
        if let Some(col_buf) = &scene.collision_buf {
            if scene.collision_vertex_count > 0 {
                rpass.set_pipeline(&pipelines.collision_pipeline);
                rpass.set_bind_group(0, camera_bg, &[]);
                rpass.set_vertex_buffer(0, col_buf.slice(..));
                rpass.draw(0..scene.collision_vertex_count, 0..1);
            }
        }
    }

    // 3. Wireframe, Bounding Box & Center-of-Gravity Lines
    let any_lines = options.wireframe_overlay || options.show_bounding_box || options.show_cog_marker;
    if any_lines {
        rpass.set_pipeline(&pipelines.line_pipeline);
        rpass.set_bind_group(0, camera_bg, &[]);

        if options.wireframe_overlay {
            for mesh in &scene.meshes {
                if let Some(wire_buf) = &mesh.wire_buf {
                    if mesh.wire_vertex_count > 0 {
                        rpass.set_vertex_buffer(0, wire_buf.slice(..));
                        rpass.draw(0..mesh.wire_vertex_count, 0..1);
                    }
                }
            }
        }
        if options.show_bounding_box && scene.bbox_vertex_count > 0 {
            rpass.set_vertex_buffer(0, scene.bbox_line_buf.slice(..));
            rpass.draw(0..scene.bbox_vertex_count, 0..1);
        }
        if options.show_cog_marker && scene.cog_vertex_count > 0 {
            rpass.set_vertex_buffer(0, scene.cog_line_buf.slice(..));
            rpass.draw(0..scene.cog_vertex_count, 0..1);
        }
    }
}

// ============================================================================
// Interactive `egui-wgpu` CallbackResources Store (keyed by ViewportInstanceId)
// ============================================================================

pub struct CadInstanceGpu {
    pub camera_buf: wgpu::Buffer,
    pub camera_bg: wgpu::BindGroup,
    pub scene: Option<GpuCadScene>,
    pub offscreen: Option<CadOffscreenTarget>,
    pub scene_gen: u64,
    pub scalar_gen: u64,
    pub collision_gen: u64,
    pub selected_name: Option<String>,
}

pub struct CadCallbackStore {
    pub pipelines: CadPipelines,
    pub blit: BlitPipeline,
    pub instances: HashMap<ViewportInstanceId, CadInstanceGpu>,
}

impl CadCallbackStore {
    pub fn ensure_in_resources<'a>(
        resources: &'a mut egui_wgpu::CallbackResources,
        device: &wgpu::Device,
        egui_target_format: wgpu::TextureFormat,
    ) -> &'a mut Self {
        if !resources.contains::<Self>() {
            let pipelines = CadPipelines::new(device, 4);
            let blit = BlitPipeline::new(device, egui_target_format);
            resources.insert(Self {
                pipelines,
                blit,
                instances: HashMap::new(),
            });
        }
        resources
            .get_mut::<Self>()
            .expect("CadCallbackStore inserted just above")
    }

    pub fn ensure_instance(
        &mut self,
        device: &wgpu::Device,
        instance_id: ViewportInstanceId,
    ) -> &mut CadInstanceGpu {
        let camera_bgl = &self.pipelines.camera_bgl;
        self.instances.entry(instance_id).or_insert_with(|| {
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
                layout: camera_bgl,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: camera_buf.as_entire_binding(),
                }],
            });
            CadInstanceGpu {
                camera_buf,
                camera_bg,
                scene: None,
                offscreen: None,
                scene_gen: 0,
                scalar_gen: 0,
                collision_gen: 0,
                selected_name: None,
            }
        })
    }
}

/// Immediately drops scene and offscreen textures for `instance_id` inside `CallbackResources`.
pub fn evict_instance_scene(
    render_state: &egui_wgpu::RenderState,
    instance_id: ViewportInstanceId,
) {
    let mut renderer = render_state.renderer.write();
    if let Some(store) = renderer.callback_resources.get_mut::<CadCallbackStore>() {
        if let Some(inst) = store.instances.get_mut(&instance_id) {
            inst.scene = None;
            inst.offscreen = None;
            inst.scene_gen = 0;
            inst.scalar_gen = 0;
            inst.collision_gen = 0;
            inst.selected_name = None;
        }
    }
    render_state.device.poll(wgpu::Maintain::Poll);
}

/// Removes all GPU resources for `instance_id` on viewport teardown.
pub fn remove_instance(render_state: &egui_wgpu::RenderState, instance_id: ViewportInstanceId) {
    let mut renderer = render_state.renderer.write();
    if let Some(store) = renderer.callback_resources.get_mut::<CadCallbackStore>() {
        store.instances.remove(&instance_id);
        if store.instances.is_empty() {
            renderer.callback_resources.remove::<CadCallbackStore>();
        }
    }
    render_state.device.poll(wgpu::Maintain::Poll);
}

/// Returns `true` if `instance_id` currently holds uploaded GPU scene/offscreen buffers.
#[must_use]
pub fn has_instance_gpu_resources(
    render_state: &egui_wgpu::RenderState,
    instance_id: ViewportInstanceId,
) -> bool {
    let renderer = render_state.renderer.read();
    renderer
        .callback_resources
        .get::<CadCallbackStore>()
        .and_then(|store| store.instances.get(&instance_id))
        .is_some_and(|inst| inst.scene.is_some() || inst.offscreen.is_some())
}
