//! Headless off-screen `wgpu` snapshotter producing deterministic PNG bytes for Typst packets.
//!
//! Completely isolated from any live `egui-wgpu` surface or `CallbackResources`.

use wgpu::util::DeviceExt as _;

use crate::cad::gpu::{
    build_camera_uniform, encode_cad_offscreen_pass, CadOffscreenTarget, CadPipelines,
    GpuCadScene, CAD_COLOR_FORMAT,
};
use crate::cad::{CadRenderOptions, CadScene, CollisionOverlay, ScalarFieldOverlay};
use crate::camera::{OrbitCamera, OrthoCamera2D};
use crate::pcb::gpu::{
    build_pcb_camera_uniform, encode_pcb_draw_calls, GpuPcbScene, PcbPipelines,
};
use crate::pcb::{PcbBoard, PcbCameraUniform, PcbLayerVisibility, PcbMarker};
use crate::RenderError;

/// Configuration for deterministic off-screen 3D CAD PNG snapshots.
#[derive(Debug, Clone)]
pub struct CadSnapshotConfig {
    pub width: u32,
    pub height: u32,
    pub msaa_samples: u32,
    pub camera: Option<OrbitCamera>,
    pub options: CadRenderOptions,
    pub collision_overlay: Option<CollisionOverlay>,
    pub scalar_overlay: Option<ScalarFieldOverlay>,
}

impl Default for CadSnapshotConfig {
    fn default() -> Self {
        Self {
            width: 1600,
            height: 1200,
            msaa_samples: 4,
            camera: None,
            options: CadRenderOptions::default(),
            collision_overlay: None,
            scalar_overlay: None,
        }
    }
}

/// Configuration for deterministic off-screen 2D PCB PNG snapshots.
#[derive(Debug, Clone)]
pub struct PcbSnapshotConfig {
    pub width: u32,
    pub height: u32,
    pub msaa_samples: u32,
    pub visibility: PcbLayerVisibility,
    pub markers: Vec<PcbMarker>,
    pub background_rgba: [f32; 4],
}

impl Default for PcbSnapshotConfig {
    fn default() -> Self {
        Self {
            width: 1600,
            height: 1200,
            msaa_samples: 4,
            visibility: PcbLayerVisibility::default(),
            markers: Vec::new(),
            background_rgba: [0.06, 0.07, 0.09, 1.0],
        }
    }
}

/// Reusable headless `wgpu` device/queue + isolated off-screen CAD & PCB render pipelines.
pub struct HeadlessRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    cad_pipelines_1x: CadPipelines,
    cad_pipelines_4x: CadPipelines,
    pcb_pipelines_1x: PcbPipelines,
    pcb_pipelines_4x: PcbPipelines,
}

impl HeadlessRenderer {
    /// Creates an isolated headless `wgpu` device and queue (supports hardware or software adapters).
    pub fn new() -> Result<Self, RenderError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::default());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        }))
        .or_else(|| {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface: None,
                force_fallback_adapter: true,
            }))
        })
        .ok_or_else(|| RenderError::Gpu("no suitable headless wgpu adapter found".to_owned()))?;

        let info = adapter.get_info();
        tracing::debug!(
            adapter_name = %info.name,
            backend = ?info.backend,
            device_type = ?info.device_type,
            "initialized headless wgpu adapter"
        );

        let mut limits = wgpu::Limits::downlevel_defaults();
        limits.max_texture_dimension_2d = adapter.limits().max_texture_dimension_2d.min(8192);

        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("harness-render-headless"),
                required_features: wgpu::Features::empty(),
                required_limits: limits,
                memory_hints: wgpu::MemoryHints::Performance,
            },
            None,
        ))
        .map_err(|err| RenderError::Gpu(err.to_string()))?;

        let cad_pipelines_1x = CadPipelines::new(&device, 1);
        let cad_pipelines_4x = CadPipelines::new(&device, 4);
        let pcb_pipelines_1x = PcbPipelines::new(&device, CAD_COLOR_FORMAT, 1);
        let pcb_pipelines_4x = PcbPipelines::new(&device, CAD_COLOR_FORMAT, 4);

        Ok(Self {
            device,
            queue,
            cad_pipelines_1x,
            cad_pipelines_4x,
            pcb_pipelines_1x,
            pcb_pipelines_4x,
        })
    }

    /// Renders a 3D CAD assembly off-screen and returns deterministic RGBA8 PNG bytes.
    pub fn render_cad_snapshot(
        &self,
        scene: &CadScene,
        cfg: &CadSnapshotConfig,
    ) -> Result<Vec<u8>, RenderError> {
        if cfg.width == 0 || cfg.height == 0 {
            return Err(RenderError::Gpu(
                "snapshot dimensions must be non-zero".to_owned(),
            ));
        }

        let camera = match cfg.camera {
            Some(cam) => cam,
            None => {
                let mut cam = OrbitCamera::default();
                cam.fit_to_bounds(&scene.bounds);
                cam
            }
        };

        let sample_count = if cfg.msaa_samples >= 4 { 4 } else { 1 };
        let pipelines = if sample_count == 4 {
            &self.cad_pipelines_4x
        } else {
            &self.cad_pipelines_1x
        };

        let gpu_scene = GpuCadScene::upload(
            &self.device,
            &pipelines.material_bgl,
            scene,
            cfg.scalar_overlay.as_ref(),
            cfg.collision_overlay.as_ref(),
        );

        let target = CadOffscreenTarget::new(
            &self.device,
            cfg.width,
            cfg.height,
            sample_count,
            None,
            true,
        );

        let aspect = (cfg.width as f32) / (cfg.height as f32);
        let cam_uniform = build_camera_uniform(
            &camera,
            aspect,
            &scene.bounds,
            &cfg.options,
            cfg.scalar_overlay.as_ref(),
        );
        let camera_buf = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("headless_cad_camera"),
                contents: bytemuck::bytes_of(&cam_uniform),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let camera_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("headless_cad_camera_bg"),
            layout: &pipelines.camera_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: camera_buf.as_entire_binding(),
            }],
        });

        let padded_bpr = padded_bytes_per_row_rgba8(cfg.width);
        let readback_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("headless_cad_readback"),
            size: u64::from(padded_bpr) * u64::from(cfg.height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("headless_cad_encoder"),
            });

        encode_cad_offscreen_pass(
            &mut encoder,
            pipelines,
            &target,
            &camera_bg,
            Some(&gpu_scene),
            &cfg.options,
        );

        encoder.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: &target.color_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyBuffer {
                buffer: &readback_buf,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bpr),
                    rows_per_image: Some(cfg.height),
                },
            },
            wgpu::Extent3d {
                width: cfg.width,
                height: cfg.height,
                depth_or_array_layers: 1,
            },
        );

        self.queue.submit(Some(encoder.finish()));

        let rgba = self.readback_rgba8(&readback_buf, cfg.width, cfg.height, padded_bpr)?;
        drop(gpu_scene);
        drop(target);
        drop(readback_buf);
        self.device.poll(wgpu::Maintain::Poll);

        encode_rgba8_png(cfg.width, cfg.height, &rgba)
    }

    /// Renders a 2D PCB board off-screen and returns deterministic RGBA8 PNG bytes.
    pub fn render_pcb_snapshot(
        &self,
        board: &PcbBoard,
        cfg: &PcbSnapshotConfig,
    ) -> Result<Vec<u8>, RenderError> {
        if cfg.width == 0 || cfg.height == 0 {
            return Err(RenderError::Gpu(
                "snapshot dimensions must be non-zero".to_owned(),
            ));
        }

        let sample_count = if cfg.msaa_samples >= 4 { 4 } else { 1 };
        let pipelines = if sample_count == 4 {
            &self.pcb_pipelines_4x
        } else {
            &self.pcb_pipelines_1x
        };

        let mut camera = OrthoCamera2D::default();
        let viewport_px = [cfg.width as f32, cfg.height as f32];
        camera.fit_to_bounds(&board.bounds_mm, viewport_px);

        let gpu_scene = GpuPcbScene::upload(
            &self.device,
            board,
            &cfg.visibility,
            &cfg.markers,
            None,
        );

        let cam_uniform: PcbCameraUniform = build_pcb_camera_uniform(&camera, viewport_px);
        let camera_buf = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("headless_pcb_camera"),
                contents: bytemuck::bytes_of(&cam_uniform),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let camera_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("headless_pcb_camera_bg"),
            layout: &pipelines.camera_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: camera_buf.as_entire_binding(),
            }],
        });

        let size = wgpu::Extent3d {
            width: cfg.width,
            height: cfg.height,
            depth_or_array_layers: 1,
        };
        let color_tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("headless_pcb_color"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: CAD_COLOR_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let msaa_view = if sample_count > 1 {
            let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("headless_pcb_msaa"),
                size,
                mip_level_count: 1,
                sample_count,
                dimension: wgpu::TextureDimension::D2,
                format: CAD_COLOR_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            Some(tex.create_view(&wgpu::TextureViewDescriptor::default()))
        } else {
            None
        };

        let padded_bpr = padded_bytes_per_row_rgba8(cfg.width);
        let readback_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("headless_pcb_readback"),
            size: u64::from(padded_bpr) * u64::from(cfg.height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("headless_pcb_encoder"),
            });

        {
            let (view, resolve_target) = match &msaa_view {
                Some(msaa) => (msaa, Some(&color_view)),
                None => (&color_view, None),
            };
            let bg = cfg.background_rgba;
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("headless_pcb_pass"),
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
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            encode_pcb_draw_calls(&mut rpass, pipelines, &camera_bg, &gpu_scene);
        }

        encoder.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: &color_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyBuffer {
                buffer: &readback_buf,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bpr),
                    rows_per_image: Some(cfg.height),
                },
            },
            size,
        );

        self.queue.submit(Some(encoder.finish()));

        let rgba = self.readback_rgba8(&readback_buf, cfg.width, cfg.height, padded_bpr)?;
        drop(gpu_scene);
        drop(readback_buf);
        self.device.poll(wgpu::Maintain::Poll);

        encode_rgba8_png(cfg.width, cfg.height, &rgba)
    }

    fn readback_rgba8(
        &self,
        buffer: &wgpu::Buffer,
        width: u32,
        height: u32,
        padded_bpr: u32,
    ) -> Result<Vec<u8>, RenderError> {
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        self.device.poll(wgpu::Maintain::Wait);
        rx.recv()
            .map_err(|err| RenderError::Gpu(format!("map_async channel error: {err}")))?
            .map_err(|err| RenderError::Gpu(format!("buffer map_async failed: {err}")))?;

        let rgba = {
            let mapped = slice.get_mapped_range();
            unpad_rgba_rows(&mapped, width, height, padded_bpr)
        };
        buffer.unmap();
        Ok(rgba)
    }
}

/// Computes the `wgpu::COPY_BYTES_PER_ROW_ALIGNMENT` (256-byte) aligned stride for RGBA8 images.
#[must_use]
pub const fn padded_bytes_per_row_rgba8(width: u32) -> u32 {
    let unpadded = width.saturating_mul(4);
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    unpadded.div_ceil(align) * align
}

/// Strips `wgpu` row alignment padding into a tightly-packed `width * height * 4` RGBA8 buffer.
#[must_use]
pub fn unpad_rgba_rows(
    padded: &[u8],
    width: u32,
    height: u32,
    padded_bytes_per_row: u32,
) -> Vec<u8> {
    let row_bytes = (width as usize) * 4;
    let stride = padded_bytes_per_row as usize;
    let mut out = Vec::with_capacity(row_bytes * (height as usize));
    for y in 0..(height as usize) {
        let start = y * stride;
        let end = start + row_bytes;
        out.extend_from_slice(&padded[start..end]);
    }
    out
}

/// Encodes tightly-packed RGBA8 pixels into PNG bytes deterministically.
pub fn encode_rgba8_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RenderError> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|err| RenderError::PngEncode(err.to_string()))?;
        writer
            .write_image_data(rgba)
            .map_err(|err| RenderError::PngEncode(err.to_string()))?;
    }
    Ok(out)
}

/// Convenience one-shot off-screen 3D CAD snapshotter.
pub fn render_cad_snapshot(
    scene: &CadScene,
    cfg: &CadSnapshotConfig,
) -> Result<Vec<u8>, RenderError> {
    let renderer = HeadlessRenderer::new()?;
    renderer.render_cad_snapshot(scene, cfg)
}

/// Convenience one-shot off-screen 2D PCB snapshotter.
pub fn render_pcb_snapshot(
    board: &PcbBoard,
    cfg: &PcbSnapshotConfig,
) -> Result<Vec<u8>, RenderError> {
    let renderer = HeadlessRenderer::new()?;
    renderer.render_pcb_snapshot(board, cfg)
}
