//! Top-level `eframe::App` shell (`HarnessApp`) owning the `RuntimeBridge`, `DockState`,
//! `UiLocalState`, and `ViewportRegistry`.

use std::sync::Arc;

use egui_dock::{DockArea, DockState, Style};

use crate::bridge::{AppSnapshot, OrchestrationPorts, RuntimeBridge, StoreConfig};
use crate::dock::{default_dock_state, HarnessTabViewer, WorkbenchTab};
use crate::state::UiLocalState;
use crate::viewport::{ViewportError, ViewportRegistry, ViewportSlot};

/// Pure-Rust native desktop workbench application (`eframe::App`).
pub struct HarnessApp {
    bridge: RuntimeBridge,
    snapshot: Arc<AppSnapshot>,
    dock_state: DockState<WorkbenchTab>,
    local: UiLocalState,
    viewports: ViewportRegistry,
    wgpu_render_state: Option<eframe::egui_wgpu::RenderState>,
    egui_ctx: egui::Context,
}

impl HarnessApp {
    /// Creates the workbench shell, spawning the decoupled background `tokio` runtime thread.
    #[must_use]
    pub fn new(cc: &eframe::CreationContext<'_>, store_config: StoreConfig) -> Self {
        let bridge = RuntimeBridge::spawn(store_config, cc.egui_ctx.clone());
        Self::from_bridge(cc, bridge)
    }

    /// Creates the workbench shell with configured LLM/MCP orchestration ports.
    #[must_use]
    pub fn new_with_orchestrator(
        cc: &eframe::CreationContext<'_>,
        store_config: StoreConfig,
        ports: OrchestrationPorts,
    ) -> Self {
        let bridge =
            RuntimeBridge::spawn_with_orchestrator(store_config, ports, cc.egui_ctx.clone());
        Self::from_bridge(cc, bridge)
    }

    fn from_bridge(cc: &eframe::CreationContext<'_>, bridge: RuntimeBridge) -> Self {
        let snapshot = bridge.current_snapshot();
        let wgpu_render_state = cc.wgpu_render_state.clone();
        let mut viewports = ViewportRegistry::new();
        if let Some(render_state) = &wgpu_render_state {
            viewports.init_all(render_state);
        }

        Self {
            bridge,
            snapshot,
            dock_state: default_dock_state(),
            local: UiLocalState::default(),
            viewports,
            wgpu_render_state,
            egui_ctx: cc.egui_ctx.clone(),
        }
    }

    /// Registers a WP4 [`ViewportSlot`] renderer (3D CAD, 2D PCB, PDF, etc.) into the workbench.
    pub fn register_viewport_slot(
        &mut self,
        slot: Box<dyn ViewportSlot>,
    ) -> Result<(), ViewportError> {
        self.viewports
            .register_slot(slot, self.wgpu_render_state.as_ref())
    }

    /// Registers the default WP4 `wgpu` viewports (`Cad3dViewportSlot` and `Drawing2dViewportSlot`).
    pub fn register_wp4_slots(&mut self) -> Result<(), ViewportError> {
        self.register_viewport_slot(Box::new(crate::wp4_slots::Cad3dViewportSlot::new()))?;
        self.register_viewport_slot(Box::new(crate::wp4_slots::Drawing2dViewportSlot::new()))?;
        Ok(())
    }

    /// Registers the WP8 Master Packet preview viewport.
    pub fn register_wp8_slots(&mut self) -> Result<(), ViewportError> {
        crate::wp8_packet_slot::register_wp8_slots(&mut self.viewports, self.egui_ctx.clone())
    }
}

impl eframe::App for HarnessApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 1. Poll latest immutable AppSnapshot (O(1) Arc clone via watch::Receiver).
        if let Some(next_snapshot) = self.bridge.poll_snapshot() {
            self.local.on_snapshot_updated(&next_snapshot);
            self.snapshot = next_snapshot;
        }

        // 2. Drain bounded batches of live streaming tokens & solver logs (never blocks).
        let more_pending = self.local.drain_streams(self.bridge.streams());
        if more_pending {
            ctx.request_repaint();
        }

        // 3. Synchronize WP4 viewport only if (artifact_id, revision) changed.
        self.viewports.sync_if_changed(
            self.snapshot.active_viewport_artifact.as_deref(),
            self.wgpu_render_state.as_ref(),
        );

        // 4. Render the 4-zone dockable workbench.
        let mut viewer = HarnessTabViewer {
            snapshot: &self.snapshot,
            local: &mut self.local,
            bridge: &self.bridge,
            viewports: &mut self.viewports,
            wgpu: self.wgpu_render_state.as_ref(),
        };

        DockArea::new(&mut self.dock_state)
            .style(Style::from_egui(ctx.style().as_ref()))
            .show(ctx, &mut viewer);
    }

    fn on_exit(&mut self) {
        if let Some(render_state) = &self.wgpu_render_state {
            self.viewports.teardown_all(render_state);
        }
    }
}
