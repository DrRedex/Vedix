//! Top-level `eframe::App` shell (`HarnessApp`) owning the `RuntimeBridge`, `DockState`,
//! `UiLocalState`, and `ViewportRegistry`.

use std::sync::Arc;

use egui_dock::{DockArea, DockState, Style};

use crate::bridge::{AppSnapshot, OrchestrationPorts, RuntimeBridge, StoreConfig};
use crate::dock::{default_dock_state, HarnessTabViewer, WorkbenchTab};
use crate::state::{CloseRequestOutcome, UiLocalState};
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

    /// Intercepts native window close requests and opens the confirmation modal instead.
    ///
    /// Runs on the UI thread and never blocks: it only cancels the pending close and flips local
    /// modal state. The actual teardown happens in [`eframe::App::on_exit`] / [`RuntimeBridge`].
    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        if self.local.close_confirm.on_close_requested() == CloseRequestOutcome::CancelAndConfirm {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.request_repaint();
        }
    }

    /// Renders the centered, non-collapsible native close confirmation modal with a dim backdrop.
    fn render_close_confirmation(&mut self, ctx: &egui::Context) {
        if !self.local.close_confirm.is_open() {
            return;
        }

        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("vedi_close_confirm_backdrop"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::Pos2::ZERO)
            .show(ctx, |ui| {
                let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, screen.size());
                // Full-screen interaction guard: clicks never reach the workbench underneath.
                ui.allocate_rect(rect, egui::Sense::click());
                ui.painter()
                    .rect_filled(rect, 0.0, egui::Color32::from_black_alpha(160));
            });

        let warnings = self.local.close_warnings(&self.snapshot);
        let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        let mut quit = false;

        egui::Window::new("Confirm Exit")
            .order(egui::Order::Foreground)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_max_width(440.0);
                ui.heading("Close Vedi Engineering Harness?");
                ui.add_space(6.0);

                if warnings.is_empty() {
                    ui.label("No unsaved source edits or active background work were detected.");
                } else {
                    ui.colored_label(
                        egui::Color32::from_rgb(245, 180, 90),
                        "The following work will be interrupted:",
                    );
                    for warning in &warnings {
                        ui.label(format!("• {warning}"));
                    }
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                    if ui
                        .add(
                            egui::Button::new("Quit")
                                .fill(egui::Color32::from_rgb(170, 48, 48)),
                        )
                        .clicked()
                    {
                        quit = true;
                    }
                });
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new("Press Esc to cancel.")
                        .small()
                        .weak(),
                );
            });

        if quit {
            self.local.close_confirm.confirm_quit();
            // Non-blocking: signals the backend now; `on_exit` performs the bounded join.
            self.bridge.request_shutdown();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if cancel {
            self.local.close_confirm.cancel();
            ctx.request_repaint();
        }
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

        // 2b. Intercept native window close requests before any teardown can begin.
        self.handle_close_request(ctx);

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

        // 5. Foreground close confirmation modal (must render after the workbench chrome).
        self.render_close_confirmation(ctx);
    }

    fn on_exit(&mut self) {
        if let Some(render_state) = &self.wgpu_render_state {
            self.viewports.teardown_all(render_state);
        }
        // Bounded shutdown: cancels backend tasks, stops MCP process trees, and joins the
        // runtime thread so no `harness-tokio-rt` / worker thread keeps the process alive.
        self.bridge.shutdown();
    }
}
