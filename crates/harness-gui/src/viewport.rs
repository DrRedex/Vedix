//! Modular viewport host boundary (`ViewportSlot` trait) for WP4 `wgpu` 3D/2D/PDF renderers.
//!
//! `harness-gui` owns viewport pane layout, toolbar chrome, and artifact dispatch without
//! depending on `harness-render` or `harness-docs`. WP4 implements [`ViewportSlot`] and
//! registers its renderers via [`crate::HarnessApp::register_viewport_slot`].

use std::sync::Arc;

use harness_core::{Artifact, ArtifactId, ArtifactKind, Blake3Hash};

/// Unique identifier for a dockable viewport pane instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ViewportPaneId(pub u32);

impl ViewportPaneId {
    /// Default primary viewport pane created in the 4-zone layout.
    pub const PRIMARY: Self = Self(0);
}

/// Engineering artifact visual modality routed to a registered [`ViewportSlot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ViewportKind {
    Cad3D,
    Drawing2D,
    PdfDocument,
    Custom(&'static str),
}

impl ViewportKind {
    /// Maps a WP1 [`ArtifactKind`] to its corresponding viewport modality, if renderable.
    #[must_use]
    pub fn from_artifact_kind(kind: &ArtifactKind) -> Option<Self> {
        match kind {
            ArtifactKind::Gltf | ArtifactKind::Step | ArtifactKind::Stl => Some(Self::Cad3D),
            ArtifactKind::KicadSch | ArtifactKind::KicadPcb | ArtifactKind::DiagramSvg => {
                Some(Self::Drawing2D)
            }
            ArtifactKind::PacketPdf => Some(Self::PdfDocument),
            _ => None,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cad3D => "3D CAD",
            Self::Drawing2D => "2D Drawing / PCB",
            Self::PdfDocument => "PDF Document",
            Self::Custom(name) => name,
        }
    }
}

/// Pre-loaded immutable payload delivered to a [`ViewportSlot`] from the background runtime.
///
/// Payloads are always read from the BLAKE3 CAS off the UI thread so [`ViewportSlot::sync_artifact`]
/// and [`ViewportSlot::ui`] never perform blocking filesystem I/O.
#[derive(Clone)]
pub enum ViewportPayload {
    /// Raw binary artifact bytes (e.g., GLB/STEP/STL/PDF).
    Bytes(Arc<[u8]>),
    /// UTF-8 text artifact content (e.g., SVG, KiCad S-expression).
    Text(Arc<str>),
    /// Metadata-only reference when bytes are not yet loaded or exceed inline budget.
    CasReference { hash: Blake3Hash, size_bytes: u64 },
    /// Layouted Typst packet document for non-blocking page rasterization.
    PacketDocument(Arc<harness_docs::RenderablePacket>),
}

impl std::fmt::Debug for ViewportPayload {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bytes(bytes) => formatter
                .debug_tuple("Bytes")
                .field(&format_args!("{} bytes", bytes.len()))
                .finish(),
            Self::Text(text) => formatter
                .debug_tuple("Text")
                .field(&format_args!("{} chars", text.len()))
                .finish(),
            Self::CasReference { hash, size_bytes } => formatter
                .debug_struct("CasReference")
                .field("hash", hash)
                .field("size_bytes", size_bytes)
                .finish(),
            Self::PacketDocument(document) => formatter
                .debug_struct("PacketDocument")
                .field("page_count", &document.page_count())
                .finish(),
        }
    }
}

impl ViewportPayload {
    #[must_use]
    pub fn byte_len(&self) -> u64 {
        match self {
            Self::Bytes(b) => b.len() as u64,
            Self::Text(s) => s.len() as u64,
            Self::CasReference { size_bytes, .. } => *size_bytes,
            Self::PacketDocument(document) => document.page_count() as u64,
        }
    }
}

/// Immutable artifact descriptor + payload passed into WP4 viewport slots.
#[derive(Debug, Clone)]
pub struct ViewportArtifact {
    pub artifact_id: ArtifactId,
    pub blake3_hash: Blake3Hash,
    pub revision: u64,
    pub kind: ViewportKind,
    pub artifact_kind: ArtifactKind,
    pub label: String,
    pub file_path: String,
    pub payload: ViewportPayload,
}

impl ViewportArtifact {
    /// Constructs a [`ViewportArtifact`] from a WP1 [`Artifact`] metadata record and pre-loaded payload.
    #[must_use]
    pub fn from_artifact(
        artifact: &Artifact,
        revision: u64,
        payload: ViewportPayload,
    ) -> Option<Self> {
        let kind = ViewportKind::from_artifact_kind(&artifact.kind)?;
        Some(Self {
            artifact_id: artifact.id,
            blake3_hash: artifact.blake3_hash.clone(),
            revision,
            kind,
            artifact_kind: artifact.kind.clone(),
            label: artifact.logical_name.clone(),
            file_path: artifact.file_path.clone(),
            payload,
        })
    }
}

/// Identifier for a selectable geometry, net, pad, or document anchor inside a viewport.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EntityId(pub String);

/// Per-frame read-only context passed by `harness-gui` into a [`ViewportSlot`].
pub struct ViewportFrameContext<'a> {
    pub wgpu: Option<&'a eframe::egui_wgpu::RenderState>,
    pub dark_mode: bool,
    pub highlighted_entities: &'a [EntityId],
}

/// Semantic interaction events emitted by a [`ViewportSlot`] back to `harness-gui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewportEvent {
    EntitySelected(EntityId),
    EntityHovered(Option<EntityId>),
    RequestCrossHighlightInSource { span_id: String },
    StatusMessage(String),
}

/// Errors returned during [`ViewportSlot`] initialization.
#[derive(Debug, thiserror::Error)]
pub enum ViewportError {
    #[error("wgpu render state unavailable")]
    MissingWgpuState,
    #[error("viewport initialization failed: {0}")]
    InitFailed(String),
}

/// Plugin trait implemented by WP4 (`harness-render` / PDF viewer) to render inside the
/// `harness-gui` Viewport Host pane without coupling to `tokio`, `harness-store`, or `egui_dock`.
pub trait ViewportSlot: Send {
    /// Stable slot identifier (e.g., `"wp4.cad3d.wgpu"`).
    fn id(&self) -> &'static str;

    /// Human-readable title displayed in the viewport header.
    fn title(&self) -> &str;

    /// Returns `true` if this slot can render `kind`.
    fn supports(&self, kind: ViewportKind) -> bool;

    /// One-time GPU resource initialization when `eframe`'s `wgpu` [`eframe::egui_wgpu::RenderState`]
    /// is available.
    fn init(&mut self, _wgpu: &eframe::egui_wgpu::RenderState) -> Result<(), ViewportError> {
        Ok(())
    }

    /// Synchronizes a new artifact into GPU buffers/textures.
    ///
    /// Called by [`ViewportRegistry`] **only** when `(artifact_id, revision)` changes—never per frame.
    fn sync_artifact(
        &mut self,
        artifact: Option<&ViewportArtifact>,
        wgpu: Option<&eframe::egui_wgpu::RenderState>,
    );

    /// Optional view-specific controls rendered in the Viewport Host's unified top toolbar.
    fn toolbar_ui(&mut self, _ui: &mut egui::Ui) {}

    /// Renders the viewport body into `ui` and returns any interaction events from this frame.
    fn ui(&mut self, ui: &mut egui::Ui, ctx: &ViewportFrameContext<'_>) -> Vec<ViewportEvent>;

    /// Releases GPU resources on application teardown.
    fn teardown(&mut self, _wgpu: &eframe::egui_wgpu::RenderState) {}
}

/// Built-in fallback [`ViewportSlot`] allowing WP2 to run and display artifact metadata
/// before WP4 `wgpu` viewports are registered.
pub struct PlaceholderViewportSlot {
    current: Option<ViewportArtifact>,
    show_grid_hint: bool,
}

impl Default for PlaceholderViewportSlot {
    fn default() -> Self {
        Self {
            current: None,
            show_grid_hint: true,
        }
    }
}

impl ViewportSlot for PlaceholderViewportSlot {
    fn id(&self) -> &'static str {
        "harness.viewport.placeholder"
    }

    fn title(&self) -> &str {
        "Viewport Host (Placeholder)"
    }

    fn supports(&self, _kind: ViewportKind) -> bool {
        true
    }

    fn sync_artifact(
        &mut self,
        artifact: Option<&ViewportArtifact>,
        _wgpu: Option<&eframe::egui_wgpu::RenderState>,
    ) {
        self.current = artifact.cloned();
    }

    fn toolbar_ui(&mut self, ui: &mut egui::Ui) {
        ui.checkbox(&mut self.show_grid_hint, "Grid");
    }

    fn ui(&mut self, ui: &mut egui::Ui, ctx: &ViewportFrameContext<'_>) -> Vec<ViewportEvent> {
        let mut events = Vec::new();
        let available = ui.available_size();
        egui::Frame::canvas(ui.style())
            .fill(if ctx.dark_mode {
                egui::Color32::from_rgb(18, 20, 26)
            } else {
                egui::Color32::from_rgb(242, 244, 248)
            })
            .show(ui, |ui| {
                ui.set_min_size(available);
                ui.vertical_centered(|ui| {
                    ui.add_space(24.0);
                    ui.heading("Modular Viewport Host");
                    ui.label(
                        egui::RichText::new(if ctx.wgpu.is_some() {
                            "wgpu RenderState active — ready for WP4 slot registration"
                        } else {
                            "Running without wgpu RenderState (headless/fallback)"
                        })
                        .weak(),
                    );
                    ui.add_space(12.0);

                    if let Some(art) = &self.current {
                        egui::Frame::group(ui.style()).show(ui, |ui| {
                            ui.set_max_width(420.0);
                            ui.strong(&art.label);
                            ui.label(format!("Modality: {}", art.kind.label()));
                            ui.label(format!("Artifact kind: {}", art.artifact_kind));
                            ui.label(format!("Path: {}", art.file_path));
                            ui.monospace(format!("BLAKE3: {}...", &art.blake3_hash.as_str()[..16]));
                            ui.label(format!("Payload size: {} bytes", art.payload.byte_len()));
                            if ui.button("Simulate Entity Pick").clicked() {
                                events.push(ViewportEvent::EntitySelected(EntityId(format!(
                                    "{}:root",
                                    art.label
                                ))));
                            }
                        });
                    } else {
                        ui.label(
                            egui::RichText::new(
                                "No renderable 3D/2D/PDF artifact selected for this iteration.",
                            )
                            .italics(),
                        );
                    }
                });
            });
        events
    }
}

/// Manages registered WP4 [`ViewportSlot`] backends and dispatches artifact updates
/// strictly when `(artifact_id, revision)` changes.
pub struct ViewportRegistry {
    slots: Vec<Box<dyn ViewportSlot>>,
    fallback: PlaceholderViewportSlot,
    last_synced_key: Option<(ArtifactId, u64)>,
    force_resync: bool,
    active_slot_idx: Option<usize>,
    initialized_wgpu: bool,
}

impl Default for ViewportRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ViewportRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            fallback: PlaceholderViewportSlot::default(),
            last_synced_key: None,
            force_resync: false,
            active_slot_idx: None,
            initialized_wgpu: false,
        }
    }

    /// Registers a WP4 [`ViewportSlot`]. Later registrations take priority if multiple slots
    /// support the same [`ViewportKind`].
    pub fn register_slot(
        &mut self,
        mut slot: Box<dyn ViewportSlot>,
        wgpu: Option<&eframe::egui_wgpu::RenderState>,
    ) -> Result<(), ViewportError> {
        if let Some(render_state) = wgpu {
            slot.init(render_state)?;
        }
        self.slots.push(slot);
        // Force re-dispatch on the next frame so the newly registered slot can claim the artifact.
        self.force_resync = true;
        Ok(())
    }

    /// Initializes all registered slots once `wgpu` [`eframe::egui_wgpu::RenderState`] is available.
    pub fn init_all(&mut self, wgpu: &eframe::egui_wgpu::RenderState) {
        if self.initialized_wgpu {
            return;
        }
        for slot in &mut self.slots {
            if let Err(err) = slot.init(wgpu) {
                tracing::error!(slot_id = slot.id(), error = %err, "viewport slot init failed");
            }
        }
        self.initialized_wgpu = true;
    }

    /// Dispatches `sync_artifact` to the matching slot **only** when `(artifact_id, revision)`
    /// differs from the previously synchronized artifact (or a new slot was registered).
    ///
    /// When switching between slots (or clearing to `None`), the outgoing slot is explicitly
    /// notified with `sync_artifact(None, wgpu)` so it can release stale GPU/scene state.
    pub fn sync_if_changed(
        &mut self,
        artifact: Option<&ViewportArtifact>,
        wgpu: Option<&eframe::egui_wgpu::RenderState>,
    ) {
        let next_key = artifact.map(|a| (a.artifact_id, a.revision));
        if !self.force_resync && next_key == self.last_synced_key {
            return;
        }
        self.force_resync = false;
        self.last_synced_key = next_key;

        let matched_idx =
            artifact.and_then(|art| self.slots.iter().rposition(|slot| slot.supports(art.kind)));
        let prev_slot_idx = self.active_slot_idx;
        self.active_slot_idx = matched_idx;

        if prev_slot_idx != matched_idx {
            // Clear outgoing slot so it never retains stale scene/GPU buffers.
            match prev_slot_idx {
                Some(idx) if idx < self.slots.len() => {
                    self.slots[idx].sync_artifact(None, wgpu);
                }
                _ => {
                    self.fallback.sync_artifact(None, wgpu);
                }
            }
        }

        match matched_idx {
            Some(idx) => {
                self.slots[idx].sync_artifact(artifact, wgpu);
            }
            None => {
                self.fallback.sync_artifact(artifact, wgpu);
            }
        }
    }

    /// Returns the active slot's stable identifier.
    #[must_use]
    pub fn active_slot_id(&self) -> &'static str {
        match self.active_slot_idx {
            Some(idx) if idx < self.slots.len() => self.slots[idx].id(),
            _ => self.fallback.id(),
        }
    }

    /// Returns a mutable reference to the currently active [`ViewportSlot`] (or the fallback).
    pub fn active_slot_mut(&mut self) -> &mut dyn ViewportSlot {
        match self.active_slot_idx {
            Some(idx) if idx < self.slots.len() => self.slots[idx].as_mut(),
            _ => &mut self.fallback,
        }
    }

    /// Returns the active slot's display title.
    #[must_use]
    pub fn active_title(&self) -> &str {
        match self.active_slot_idx {
            Some(idx) if idx < self.slots.len() => self.slots[idx].title(),
            _ => self.fallback.title(),
        }
    }

    /// Tears down GPU resources across all registered slots.
    pub fn teardown_all(&mut self, wgpu: &eframe::egui_wgpu::RenderState) {
        for slot in &mut self.slots {
            slot.teardown(wgpu);
        }
        self.fallback.teardown(wgpu);
    }
}
