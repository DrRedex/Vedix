//! WP8 Master Packet preview viewport slot.
//!
//! Typst page rasterization runs on a dedicated background thread. The `egui`
//! UI thread only drains completed page rasters, uploads bounded textures, and
//! paints them. The texture cache is strictly bounded by page count and bytes,
//! and is fully invalidated on artifact switches/clear/teardown.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;

use harness_core::{ArtifactId, Blake3Hash};
use harness_docs::{RasterizedPage, RenderablePacket};

use crate::viewport::{
    ViewportArtifact, ViewportError, ViewportEvent, ViewportFrameContext, ViewportKind,
    ViewportPayload, ViewportRegistry, ViewportSlot,
};

/// Maximum number of cached page textures.
pub const MAX_CACHED_PAGES: usize = 8;
/// Maximum texture-cache byte budget (64 MiB).
pub const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum raster width or height in pixels.
pub const MAX_RASTER_DIM: u32 = 2560;
/// Quantized zoom tiers.
pub const ZOOM_TIERS: [f32; 6] = [0.5, 0.75, 1.0, 1.5, 2.0, 3.0];

const DEFAULT_ZOOM_INDEX: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    page: usize,
    zoom_index: u8,
}

struct TextureEntry {
    texture: egui::TextureHandle,
    bytes: usize,
}

/// Bounded LRU cache of rasterized page textures.
struct TextureCache {
    entries: HashMap<CacheKey, TextureEntry>,
    order: VecDeque<CacheKey>,
    bytes: usize,
}

impl TextureCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
        }
    }

    fn contains(&self, key: CacheKey) -> bool {
        self.entries.contains_key(&key)
    }

    fn get(&mut self, key: CacheKey) -> Option<&egui::TextureHandle> {
        if !self.entries.contains_key(&key) {
            return None;
        }
        self.order.retain(|candidate| *candidate != key);
        self.order.push_back(key);
        self.entries.get(&key).map(|entry| &entry.texture)
    }

    fn insert(&mut self, key: CacheKey, texture: egui::TextureHandle, bytes: usize) {
        if bytes > MAX_CACHE_BYTES {
            return;
        }
        if let Some(previous) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(previous.bytes);
            self.order.retain(|candidate| *candidate != key);
        }
        while self.entries.len() >= MAX_CACHED_PAGES || self.bytes + bytes > MAX_CACHE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
            }
        }
        self.bytes += bytes;
        self.order.push_back(key);
        self.entries.insert(key, TextureEntry { texture, bytes });
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn bytes(&self) -> usize {
        self.bytes
    }
}

struct RasterRequest {
    generation: u64,
    request_id: u64,
    document: Arc<RenderablePacket>,
    page_index: usize,
    zoom_index: u8,
    pixel_per_pt: f32,
}

struct RasterResult {
    generation: u64,
    request_id: u64,
    page_index: usize,
    zoom_index: u8,
    result: Result<RasterizedPage, String>,
}

/// Viewport slot that previews the compiled Master Engineering Packet PDF pages.
pub struct PacketPreviewSlot {
    current_key: Option<(ArtifactId, Blake3Hash)>,
    document: Option<Arc<RenderablePacket>>,
    page_sizes_pt: Arc<[[f32; 2]]>,
    page_index: usize,
    zoom_index: u8,
    textures: TextureCache,
    pending: Option<(u64, CacheKey)>,
    generation: u64,
    next_request_id: u64,
    request_tx: Option<SyncSender<RasterRequest>>,
    result_rx: Receiver<RasterResult>,
    worker: Option<JoinHandle<()>>,
    worker_stop: Arc<AtomicBool>,
    error: Option<String>,
}

impl PacketPreviewSlot {
    /// Creates the preview slot and starts its dedicated raster worker thread.
    #[must_use]
    pub fn new(egui_ctx: egui::Context) -> Self {
        let (request_tx, request_rx) = mpsc::sync_channel::<RasterRequest>(2);
        let (result_tx, result_rx) = mpsc::channel::<RasterResult>();
        let worker_stop = Arc::new(AtomicBool::new(false));
        let worker_stop_bg = Arc::clone(&worker_stop);
        let worker = std::thread::Builder::new()
            .name("wp8-packet-raster".to_owned())
            .spawn(move || {
                while let Ok(request) = request_rx.recv() {
                    // Drain any stop signal before starting expensive Typst layout/raster work.
                    if worker_stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let result = request
                        .document
                        .render_page_rgba(request.page_index, request.pixel_per_pt)
                        .map_err(|error| error.to_string());
                    if worker_stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    if result_tx
                        .send(RasterResult {
                            generation: request.generation,
                            request_id: request.request_id,
                            page_index: request.page_index,
                            zoom_index: request.zoom_index,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                    egui_ctx.request_repaint();
                }
            })
            .ok();

        Self {
            current_key: None,
            document: None,
            page_sizes_pt: Arc::from([]),
            page_index: 0,
            zoom_index: DEFAULT_ZOOM_INDEX,
            textures: TextureCache::new(),
            pending: None,
            generation: 0,
            next_request_id: 1,
            request_tx: Some(request_tx),
            result_rx,
            worker,
            worker_stop,
            error: None,
        }
    }

    /// Number of cached page textures.
    #[must_use]
    pub fn cached_page_count(&self) -> usize {
        self.textures.len()
    }

    /// Current texture-cache byte usage.
    #[must_use]
    pub fn cached_bytes(&self) -> usize {
        self.textures.bytes()
    }

    /// Monotonic artifact/clear generation token.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn clear_cache(&mut self) {
        self.textures.clear();
        self.pending = None;
    }

    fn page_count(&self) -> usize {
        self.document
            .as_ref()
            .map_or(0, |document| document.page_count())
    }

    fn poll_results(&mut self, ctx: &egui::Context) {
        while let Ok(result) = self.result_rx.try_recv() {
            self.apply_result(result, ctx);
        }
    }

    fn apply_result(&mut self, result: RasterResult, ctx: &egui::Context) {
        if result.generation != self.generation {
            return;
        }
        if let Some((request_id, _)) = self.pending {
            if request_id != result.request_id {
                return;
            }
        }
        self.pending = None;
        match result.result {
            Ok(page) => {
                let image = egui::ColorImage::from_rgba_premultiplied(
                    [page.width as usize, page.height as usize],
                    &page.rgba_premultiplied,
                );
                let texture = ctx.load_texture(
                    format!(
                        "wp8_packet_{}_{}_{}_{}",
                        self.generation, result.page_index, result.zoom_index, result.request_id
                    ),
                    image,
                    egui::TextureOptions::LINEAR,
                );
                self.textures.insert(
                    CacheKey {
                        page: result.page_index,
                        zoom_index: result.zoom_index,
                    },
                    texture,
                    page.rgba_premultiplied.len(),
                );
                ctx.request_repaint();
            }
            Err(error) => {
                self.error = Some(format!("Page rasterization failed: {error}"));
                ctx.request_repaint();
            }
        }
    }

    fn ensure_request(&mut self, ctx: &egui::Context) {
        if self.pending.is_some() {
            return;
        }
        let Some(document) = self.document.as_ref() else {
            return;
        };
        let key = CacheKey {
            page: self.page_index,
            zoom_index: self.zoom_index,
        };
        if self.textures.contains(key) {
            return;
        }
        let page_size = self
            .page_sizes_pt
            .get(self.page_index)
            .map_or(600.0_f32, |size| size[0].max(size[1]).max(1.0));
        let tier = ZOOM_TIERS[self.zoom_index as usize];
        let pixel_per_pt = (tier * ctx.pixels_per_point())
            .min(MAX_RASTER_DIM as f32 / page_size)
            .clamp(0.05, 8.0);
        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        let request = RasterRequest {
            generation: self.generation,
            request_id,
            document: Arc::clone(document),
            page_index: self.page_index,
            zoom_index: self.zoom_index,
            pixel_per_pt,
        };
        if self
            .request_tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(request).is_ok())
        {
            self.pending = Some((request_id, key));
        }
    }

    fn render_controls(&mut self, ui: &mut egui::Ui) {
        let page_count = self.page_count();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(self.page_index > 0, egui::Button::new("◀"))
                .clicked()
            {
                self.page_index = self.page_index.saturating_sub(1);
            }
            if page_count == 0 {
                ui.label("Page 0 / 0");
            } else {
                ui.label(format!("Page {} / {}", self.page_index + 1, page_count));
            }
            if ui
                .add_enabled(
                    page_count > 0 && self.page_index + 1 < page_count,
                    egui::Button::new("▶"),
                )
                .clicked()
            {
                self.page_index += 1;
            }
            ui.separator();
            let current = ZOOM_TIERS[self.zoom_index as usize];
            egui::ComboBox::from_id_salt("wp8_packet_zoom")
                .selected_text(format!("{current:.2}x"))
                .show_ui(ui, |ui| {
                    for (index, tier) in ZOOM_TIERS.iter().enumerate() {
                        if ui
                            .selectable_label(
                                self.zoom_index as usize == index,
                                format!("{tier:.2}x"),
                            )
                            .clicked()
                        {
                            self.zoom_index = index as u8;
                        }
                    }
                });
            ui.separator();
            if let Some(error) = &self.error {
                ui.colored_label(egui::Color32::from_rgb(245, 165, 110), error.as_str());
            }
        });
    }

    #[cfg(test)]
    fn ingest_result_for_test(&mut self, result: RasterResult, ctx: &egui::Context) {
        self.apply_result(result, ctx);
    }
}

impl ViewportSlot for PacketPreviewSlot {
    fn id(&self) -> &'static str {
        "wp8.packet.typst"
    }

    fn title(&self) -> &str {
        "Master Packet Preview"
    }

    fn supports(&self, kind: ViewportKind) -> bool {
        kind == ViewportKind::PdfDocument
    }

    fn init(&mut self, _wgpu: &eframe::egui_wgpu::RenderState) -> Result<(), ViewportError> {
        Ok(())
    }

    fn sync_artifact(
        &mut self,
        artifact: Option<&ViewportArtifact>,
        _wgpu: Option<&eframe::egui_wgpu::RenderState>,
    ) {
        let next_key =
            artifact.map(|artifact| (artifact.artifact_id, artifact.blake3_hash.clone()));
        if self.current_key.as_ref() == next_key.as_ref() {
            return;
        }

        self.generation = self.generation.wrapping_add(1);
        self.clear_cache();
        self.error = None;
        self.page_index = 0;
        self.zoom_index = DEFAULT_ZOOM_INDEX;
        self.page_sizes_pt = Arc::from([]);
        self.document = None;
        self.current_key = next_key;

        let Some(artifact) = artifact else {
            return;
        };
        match &artifact.payload {
            ViewportPayload::PacketDocument(document) => {
                self.document = Some(Arc::clone(document));
                self.page_sizes_pt = Arc::from(document.page_sizes_pt().to_vec());
            }
            _ => {
                self.error = Some(
                    "Packet preview requires a reconstructed Typst document; raw PDF bytes are not rendered."
                        .to_owned(),
                );
            }
        }
    }

    fn toolbar_ui(&mut self, ui: &mut egui::Ui) {
        self.render_controls(ui);
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &ViewportFrameContext<'_>) -> Vec<ViewportEvent> {
        self.poll_results(ui.ctx());
        let mut events = Vec::new();
        let available = ui.available_size().max(egui::vec2(64.0, 64.0));
        let (rect, _) = ui.allocate_exact_size(available, egui::Sense::hover());
        ui.painter().rect_filled(
            rect,
            0.0,
            if ctx.dark_mode {
                egui::Color32::from_rgb(20, 22, 28)
            } else {
                egui::Color32::from_rgb(246, 247, 250)
            },
        );

        let Some(document) = self.document.as_ref() else {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                self.error
                    .as_deref()
                    .unwrap_or("No compiled Master Packet is available for preview."),
                egui::FontId::proportional(13.0),
                egui::Color32::GRAY,
            );
            if let Some(error) = &self.error {
                events.push(ViewportEvent::StatusMessage(error.clone()));
            }
            return events;
        };
        let page_count = document.page_count();
        if page_count == 0 {
            return events;
        }
        if self.page_index >= page_count {
            self.page_index = page_count - 1;
        }
        self.ensure_request(ui.ctx());

        let key = CacheKey {
            page: self.page_index,
            zoom_index: self.zoom_index,
        };
        if let Some(texture) = self.textures.get(key) {
            let source_size = texture.size_vec2();
            let scale =
                (rect.width() / source_size.x.max(1.0)).min(rect.height() / source_size.y.max(1.0));
            let display_size = source_size * scale;
            let image_rect = egui::Rect::from_center_size(rect.center(), display_size);
            ui.painter().image(
                texture.id(),
                image_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        } else {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                format!("Rasterizing page {} / {page_count}...", self.page_index + 1),
                egui::FontId::proportional(13.0),
                egui::Color32::GRAY,
            );
        }
        events
    }

    fn teardown(&mut self, _wgpu: &eframe::egui_wgpu::RenderState) {
        self.generation = self.generation.wrapping_add(1);
        self.current_key = None;
        self.document = None;
        self.page_sizes_pt = Arc::from([]);
        self.clear_cache();
        self.error = None;
    }
}

impl Drop for PacketPreviewSlot {
    fn drop(&mut self) {
        self.clear_cache();
        self.document = None;
        // Signal the worker to stop, then drop the request sender FIRST so a worker blocked in
        // `recv()` wakes up immediately instead of waiting for the `JoinHandle` to be dropped.
        self.worker_stop.store(true, Ordering::Release);
        self.request_tx.take();
        if let Some(worker) = self.worker.take() {
            // Joining is safe here: the sender is already dropped, and the stop flag prevents
            // any queued raster request from starting new work.
            let _ = worker.join();
        }
    }
}

/// Registers the WP8 packet preview slot with a viewport registry.
///
/// # Errors
///
/// Returns [`ViewportError`] if slot registration fails.
pub fn register_wp8_slots(
    registry: &mut ViewportRegistry,
    egui_ctx: egui::Context,
) -> Result<(), ViewportError> {
    registry.register_slot(Box::new(PacketPreviewSlot::new(egui_ctx)), None)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use harness_core::{ArtifactId, ArtifactKind, Blake3Hash};
    use harness_docs::{
        deterministic_datetime, HarnessTypstWorld, RasterizedPage, RenderablePacket,
    };

    use super::{
        CacheKey, PacketPreviewSlot, RasterResult, TextureCache, MAX_CACHED_PAGES, MAX_CACHE_BYTES,
    };
    use crate::viewport::{ViewportArtifact, ViewportKind, ViewportPayload, ViewportSlot};

    fn packet() -> Arc<RenderablePacket> {
        let world = HarnessTypstWorld::new(
            "#set page(width: 8cm, height: 6cm)\n= Preview Page",
            BTreeMap::new(),
            Some(deterministic_datetime()),
        )
        .expect("world");
        Arc::new(world.compile_renderable().expect("layout").0)
    }

    fn artifact(document: Arc<RenderablePacket>) -> ViewportArtifact {
        ViewportArtifact {
            artifact_id: ArtifactId::new(),
            blake3_hash: Blake3Hash::from_bytes([0x8A; 32]),
            revision: 1,
            kind: ViewportKind::PdfDocument,
            artifact_kind: ArtifactKind::PacketPdf,
            label: "master_engineering_packet.pdf".to_owned(),
            file_path: "stage6/master_engineering_packet.pdf".to_owned(),
            payload: ViewportPayload::PacketDocument(document),
        }
    }

    fn texture(ctx: &egui::Context, index: usize) -> egui::TextureHandle {
        let image = egui::ColorImage::from_rgba_unmultiplied([1, 1], &[255, 255, 255, 255]);
        ctx.load_texture(
            format!("wp8_test_texture_{index}"),
            image,
            egui::TextureOptions::NEAREST,
        )
    }

    #[test]
    fn lru_cache_enforces_page_count_and_byte_budget() {
        let ctx = egui::Context::default();
        let mut cache = TextureCache::new();
        for index in 0..24 {
            cache.insert(
                CacheKey {
                    page: index,
                    zoom_index: 0,
                },
                texture(&ctx, index),
                1024 * 1024,
            );
        }
        assert!(cache.len() <= MAX_CACHED_PAGES);
        assert!(cache.bytes() <= MAX_CACHE_BYTES);

        let mut byte_cache = TextureCache::new();
        for index in 0..16 {
            byte_cache.insert(
                CacheKey {
                    page: index,
                    zoom_index: 0,
                },
                texture(&ctx, 100 + index),
                16 * 1024 * 1024,
            );
        }
        assert!(byte_cache.len() <= 4);
        assert!(byte_cache.bytes() <= MAX_CACHE_BYTES);
    }

    #[test]
    fn sync_clear_and_stale_generation_evict_cache() {
        let ctx = egui::Context::default();
        let mut slot = PacketPreviewSlot::new(ctx.clone());
        let document = packet();
        let first = artifact(Arc::clone(&document));
        slot.sync_artifact(Some(&first), None);
        let first_generation = slot.generation();

        for index in 0..4 {
            slot.textures.insert(
                CacheKey {
                    page: index,
                    zoom_index: 0,
                },
                texture(&ctx, 200 + index),
                1024,
            );
        }
        assert_eq!(slot.cached_page_count(), 4);

        let second = ViewportArtifact {
            artifact_id: ArtifactId::new(),
            blake3_hash: Blake3Hash::from_bytes([0x9B; 32]),
            ..first
        };
        slot.sync_artifact(Some(&second), None);
        assert!(slot.generation() > first_generation);
        assert_eq!(slot.cached_page_count(), 0);
        assert_eq!(slot.cached_bytes(), 0);

        let stale = RasterResult {
            generation: first_generation,
            request_id: 1,
            page_index: 0,
            zoom_index: 0,
            result: Ok(RasterizedPage {
                page_index: 0,
                width: 1,
                height: 1,
                rgba_premultiplied: vec![0, 0, 0, 255],
            }),
        };
        slot.ingest_result_for_test(stale, &ctx);
        assert_eq!(slot.cached_page_count(), 0);

        slot.sync_artifact(None, None);
        assert_eq!(slot.cached_page_count(), 0);
        assert_eq!(slot.cached_bytes(), 0);
        assert!(slot.document.is_none());
    }
}
