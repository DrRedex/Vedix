//! Dockable 4-zone workbench layout (`egui_dock`) and pure synchronous pane renderers.
//!
//! All panes read exclusively from `&AppSnapshot` and `&mut UiLocalState`, and emit
//! non-blocking [`UiCommand`]s through [`RuntimeBridge::send`].

use egui::{Color32, RichText, ScrollArea, TextEdit, Ui, WidgetText};
use egui_commonmark::CommonMarkViewer;
use egui_dock::{DockState, NodeIndex, TabViewer};
use harness_core::{Iteration, IterationStatus, MessageRole, Stage, ThreadStatus};

use crate::bridge::{AppSnapshot, LogLevel, RuntimeBridge, TransparencyBlockId, UiCommand};
use crate::state::UiLocalState;
use crate::viewport::{ViewportEvent, ViewportFrameContext, ViewportPaneId, ViewportRegistry};

/// Dockable pane identifier for the 4-zone engineering harness workbench.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WorkbenchTab {
    /// Left Rail: project switcher, iteration branch tree, Stage 0–6 & domain threads,
    /// and collapsible Quick Decision Ledger.
    Navigator,
    /// Center-Left: active thread Markdown chat stream, collapsible inline Transparency Blocks,
    /// and pinned bottom Stage Gate Bar.
    ActiveThread,
    /// Center-Right: modular WP4 viewport host (`wgpu` 3D/2D/PDF).
    Viewport(ViewportPaneId),
    /// Center-Right: structured `v1.0` vs. `v1.1` iteration comparison view.
    IterationComparison,
    /// Bottom Dock (a): editable parametric source code editor + `Recompile & Re-verify`.
    ParametricSource,
    /// Bottom Dock (b): live streaming verification/solver logs with filter/search.
    VerificationLogs,
    /// Bottom Dock (c): active model, iteration cost/tokens, CPU/RAM usage, MCP health.
    Telemetry,
}

impl WorkbenchTab {
    #[must_use]
    pub fn label(&self, viewport_title: &str) -> String {
        match self {
            Self::Navigator => "Navigator".to_owned(),
            Self::ActiveThread => "Active Thread".to_owned(),
            Self::Viewport(ViewportPaneId::PRIMARY) => viewport_title.to_owned(),
            Self::Viewport(id) => format!("{viewport_title} #{}", id.0),
            Self::IterationComparison => "Iteration Comparison".to_owned(),
            Self::ParametricSource => "Parametric Source".to_owned(),
            Self::VerificationLogs => "Verification Logs".to_owned(),
            Self::Telemetry => "Telemetry".to_owned(),
        }
    }
}

/// Constructs the default 4-zone workbench `DockState`:
/// - Vertical split: Top `0.74` / Bottom Dock `0.26` (`ParametricSource`, `VerificationLogs`, `Telemetry`)
/// - Top horizontal split: Left Rail `0.20` (`Navigator`) / Center `0.80`
/// - Center horizontal split: Center-Left `0.46` (`ActiveThread`) / Center-Right `0.54` (`Viewport(PRIMARY)`)
#[must_use]
pub fn default_dock_state() -> DockState<WorkbenchTab> {
    let mut dock = DockState::new(vec![WorkbenchTab::Navigator]);
    let surface = dock.main_surface_mut();

    let [top_node, _bottom_node] = surface.split_below(
        NodeIndex::root(),
        0.74,
        vec![
            WorkbenchTab::ParametricSource,
            WorkbenchTab::VerificationLogs,
            WorkbenchTab::Telemetry,
        ],
    );

    let [_left_rail, center_node] =
        surface.split_right(top_node, 0.20, vec![WorkbenchTab::ActiveThread]);

    let [_center_left, _center_right] = surface.split_right(
        center_node,
        0.46,
        vec![
            WorkbenchTab::Viewport(ViewportPaneId::PRIMARY),
            WorkbenchTab::IterationComparison,
        ],
    );

    dock
}

/// `egui_dock::TabViewer` implementation borrowing immutable snapshot + mutable local UI state.
pub struct HarnessTabViewer<'a> {
    pub snapshot: &'a AppSnapshot,
    pub local: &'a mut UiLocalState,
    pub bridge: &'a RuntimeBridge,
    pub viewports: &'a mut ViewportRegistry,
    pub wgpu: Option<&'a eframe::egui_wgpu::RenderState>,
}

impl TabViewer for HarnessTabViewer<'_> {
    type Tab = WorkbenchTab;

    fn title(&mut self, tab: &mut Self::Tab) -> WidgetText {
        tab.label(self.viewports.active_title()).into()
    }

    fn closeable(&mut self, tab: &mut Self::Tab) -> bool {
        // Core workbench panes remain pinned; additional torn-off viewports may be closed.
        matches!(tab, WorkbenchTab::Viewport(id) if *id != ViewportPaneId::PRIMARY)
    }

    fn ui(&mut self, ui: &mut Ui, tab: &mut Self::Tab) {
        match tab {
            WorkbenchTab::Navigator => self.render_left_rail(ui),
            WorkbenchTab::ActiveThread => self.render_active_thread(ui),
            WorkbenchTab::Viewport(_pane_id) => self.render_viewport_host(ui),
            WorkbenchTab::IterationComparison => self.render_iteration_comparison(ui),
            WorkbenchTab::ParametricSource => self.render_parametric_source(ui),
            WorkbenchTab::VerificationLogs => self.render_verification_logs(ui),
            WorkbenchTab::Telemetry => self.render_telemetry(ui),
        }
    }
}

impl HarnessTabViewer<'_> {
    // =========================================================================
    // Zone 1: Left Rail (Project Switcher, Iteration Tree, Stages 0–6, Ledger)
    // =========================================================================

    fn render_left_rail(&mut self, ui: &mut Ui) {
        ScrollArea::vertical()
            .id_salt("left_rail_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.render_project_switcher(ui);
                ui.separator();
                self.render_iteration_tree(ui);
                ui.separator();
                self.render_stage_and_thread_tree(ui);
                ui.separator();
                self.render_decision_ledger(ui);
            });
    }

    fn render_project_switcher(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("PROJECT").small().strong().weak());
        let active_name = self
            .snapshot
            .active_project_id
            .and_then(|id| self.snapshot.projects.iter().find(|p| p.id == id))
            .map_or("Select Project", |p| p.name.as_str());

        egui::ComboBox::from_id_salt("project_switcher")
            .selected_text(active_name)
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for project in self.snapshot.projects.iter() {
                    let selected = self.snapshot.active_project_id == Some(project.id);
                    if ui.selectable_label(selected, &project.name).clicked() {
                        self.bridge.send(UiCommand::SelectProject(project.id));
                    }
                }
            });
    }

    fn render_iteration_tree(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("ITERATIONS").small().strong().weak());
        if self.snapshot.iterations.is_empty() {
            ui.label(RichText::new("No iterations yet").italics().weak());
            return;
        }

        // Render root iterations first, then recursively indent child branches (`v1.0 -> v1.1`).
        let roots: Vec<&Iteration> = self
            .snapshot
            .iterations
            .iter()
            .filter(|it| it.parent_iteration_id.is_none())
            .collect();

        for root in roots {
            self.render_iteration_node(ui, root, 0);
        }
    }

    fn render_iteration_node(&mut self, ui: &mut Ui, iter: &Iteration, depth: usize) {
        let is_active = self.snapshot.active_iteration_id == Some(iter.id);
        let (badge_text, badge_color) = iteration_status_badge(iter.status);
        // Preselect the parent when present, otherwise the first sibling/other iteration.
        let comparison_base = iter.parent_iteration_id.or_else(|| {
            self.snapshot
                .iterations
                .iter()
                .find(|other| other.id != iter.id)
                .map(|other| other.id)
        });

        ui.horizontal(|ui| {
            if depth > 0 {
                ui.add_space((depth as f32) * 12.0);
                ui.label(RichText::new("↳").weak());
            }
            let label = RichText::new(&iter.version_tag).strong();
            if ui.selectable_label(is_active, label).clicked() {
                self.bridge.send(UiCommand::SelectIteration(iter.id));
            }
            ui.label(RichText::new(badge_text).small().color(badge_color));
            ui.label(
                RichText::new(format!("S{}", iter.current_stage.as_u8()))
                    .small()
                    .weak(),
            );
            if ui
                .add_enabled(
                    comparison_base.is_some(),
                    egui::Button::new("Compare…").small(),
                )
                .on_hover_text("Compare this iteration against its parent or first other iteration")
                .clicked()
            {
                if let Some(base) = comparison_base {
                    self.local.comparison_base_iteration_id = Some(base);
                    self.local.comparison_target_iteration_id = Some(iter.id);
                    self.local.comparison_selected_source = 0;
                    self.local.focus_iteration_comparison = true;
                    self.bridge.send(UiCommand::CompareIterations {
                        base_iteration_id: base,
                        target_iteration_id: iter.id,
                    });
                }
            }
        });

        for child in self
            .snapshot
            .iterations
            .iter()
            .filter(|c| c.parent_iteration_id == Some(iter.id))
        {
            self.render_iteration_node(ui, child, depth + 1);
        }
    }

    fn render_iteration_comparison(&mut self, ui: &mut Ui) {
        let snapshot = self.snapshot;
        let bridge = self.bridge;
        crate::comparison_view::render_iteration_comparison(ui, snapshot, self.local, bridge);
    }

    fn render_stage_and_thread_tree(&mut self, ui: &mut Ui) {
        ui.label(
            RichText::new("STAGES 0–6 & THREADS")
                .small()
                .strong()
                .weak(),
        );

        let current_iter_stage = self
            .snapshot
            .active_iteration_id
            .and_then(|id| self.snapshot.iterations.iter().find(|it| it.id == id))
            .map_or(Stage::Intake, |it| it.current_stage);

        for stage in Stage::ALL {
            let is_selected = self.snapshot.selected_stage == stage;
            let is_reached = stage <= current_iter_stage;
            let stage_threads: Vec<_> = self
                .snapshot
                .threads
                .iter()
                .filter(|t| t.stage == stage)
                .collect();

            let header_text = if is_reached {
                RichText::new(stage.title()).strong()
            } else {
                RichText::new(stage.title()).weak()
            };

            ui.horizontal(|ui| {
                if ui.selectable_label(is_selected, header_text).clicked() && is_reached {
                    self.bridge.send(UiCommand::SelectStage(stage));
                }
            });

            if !stage_threads.is_empty() {
                ui.indent(format!("stage_threads_{}", stage.as_u8()), |ui| {
                    for thread in stage_threads {
                        let active = self.snapshot.active_thread_id == Some(thread.id);
                        let status_dot = match thread.status {
                            ThreadStatus::Open => "●",
                            ThreadStatus::AwaitingApproval => "◐",
                            ThreadStatus::Approved => "✓",
                            ThreadStatus::Archived => "○",
                        };
                        let label =
                            format!("{status_dot} [{}] {}", thread.domain.as_str(), thread.title);
                        if ui.selectable_label(active, label).clicked() {
                            self.bridge.send(UiCommand::SelectThread(thread.id));
                        }
                    }
                });
            }
        }
    }

    fn render_decision_ledger(&mut self, ui: &mut Ui) {
        let count = self.snapshot.active_decisions.len();
        egui::CollapsingHeader::new(
            RichText::new(format!("QUICK DECISION LEDGER ({count})"))
                .small()
                .strong(),
        )
        .default_open(self.local.decision_ledger_open)
        .show(ui, |ui| {
            if self.snapshot.active_decisions.is_empty() {
                ui.label(
                    RichText::new("No active decisions committed yet.")
                        .italics()
                        .weak(),
                );
                return;
            }
            for dec in self.snapshot.active_decisions.iter() {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("S{}", dec.stage.as_u8()))
                                .small()
                                .monospace()
                                .weak(),
                        );
                        ui.label(
                            RichText::new(dec.domain.as_str())
                                .small()
                                .color(Color32::from_rgb(120, 175, 255)),
                        );
                        ui.strong(&dec.title);
                    });
                    if !dec.rationale.is_empty() {
                        ui.label(RichText::new(&dec.rationale).small().weak());
                    }
                });
            }
        });
    }

    // =========================================================================
    // Zone 2: Center-Left (Active Thread Chat + Transparency + Stage Gate Bar)
    // =========================================================================

    fn render_active_thread(&mut self, ui: &mut Ui) {
        if let Some(banner) = &self.snapshot.status_banner {
            egui::Frame::group(ui.style())
                .fill(Color32::from_rgba_unmultiplied(180, 60, 40, 40))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(banner.as_ref()).color(Color32::from_rgb(255, 160, 140)),
                    );
                });
        }

        // Reserve bottom space for Composer + Pinned Stage Gate Bar.
        let gate_bar_height = 132.0;
        let stream_height = (ui.available_height() - gate_bar_height).max(80.0);

        ScrollArea::vertical()
            .id_salt("active_thread_scroll")
            .max_height(stream_height)
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                let Some(thread_snap) = &self.snapshot.active_thread else {
                    ui.label(
                        RichText::new("Select a stage thread from the Navigator to begin.")
                            .italics()
                            .weak(),
                    );
                    return;
                };

                ui.horizontal(|ui| {
                    ui.strong(&thread_snap.thread.title);
                    ui.label(
                        RichText::new(format!("({})", thread_snap.thread.stage.title()))
                            .small()
                            .weak(),
                    );
                });
                ui.separator();

                for msg_view in thread_snap.messages.iter() {
                    let msg = &msg_view.message;
                    let (role_label, role_color) = match msg.role {
                        MessageRole::System => ("SYSTEM", Color32::from_rgb(160, 160, 180)),
                        MessageRole::User => ("ENGINEER", Color32::from_rgb(110, 190, 255)),
                        MessageRole::Assistant => ("HARNESS", Color32::from_rgb(130, 225, 150)),
                        MessageRole::Tool => ("TOOL", Color32::from_rgb(245, 195, 100)),
                    };

                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(role_label).small().strong().color(role_color));
                            if let Some(model) = &msg.model_id {
                                ui.label(RichText::new(model).small().monospace().weak());
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(
                                            msg.created_at.format("%H:%M:%S").to_string(),
                                        )
                                        .small()
                                        .weak(),
                                    );
                                },
                            );
                        });

                        CommonMarkViewer::new().show(
                            ui,
                            &mut self.local.markdown_cache,
                            &msg.content,
                        );

                        // Collapsible inline Transparency Blocks (power-user transparent by default).
                        for header in msg_view.transparency_blocks.iter() {
                            self.render_transparency_block(
                                ui,
                                header.id,
                                &header.title,
                                header.kind.label(),
                                header.byte_len,
                            );
                        }
                    });
                    ui.add_space(4.0);
                }

                // Render any live streaming in-flight tokens for this thread in deterministic UUIDv7 order.
                let tid = thread_snap.thread.id;
                let mut active_streams: Vec<_> = self
                    .local
                    .in_flight_streams
                    .iter()
                    .filter(|((stream_tid, _), text)| *stream_tid == tid && !text.is_empty())
                    .collect();
                active_streams.sort_by_key(|((_, msg_id), _)| *msg_id);
                for (_, text) in active_streams {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.label(
                            RichText::new("STREAMING...")
                                .small()
                                .strong()
                                .color(Color32::from_rgb(240, 200, 90)),
                        );
                        CommonMarkViewer::new().show(ui, &mut self.local.markdown_cache, text);
                    });
                }

                // Render interactive Stage 0–3 Structured Approval Card (including Criticality Matrix overrides).
                ui.add_space(6.0);
                crate::stage_cards::render_stage_approval_card(
                    ui,
                    self.snapshot,
                    &mut self.local.stage_cards,
                    self.bridge,
                );
            });

        ui.separator();
        self.render_thread_composer(ui);
        ui.separator();
        self.render_stage_gate_bar(ui);
    }

    fn render_transparency_block(
        &mut self,
        ui: &mut Ui,
        block_id: TransparencyBlockId,
        title: &str,
        kind_label: &str,
        byte_len: usize,
    ) {
        let is_open = self.local.expanded_transparency.contains(&block_id);
        let toggle_label = format!(
            "{} [{kind_label}] {title} ({byte_len} B)",
            if is_open { "▾" } else { "▸" }
        );

        if ui
            .small_button(RichText::new(toggle_label).monospace())
            .clicked()
        {
            if is_open {
                self.local.expanded_transparency.remove(&block_id);
            } else {
                self.local.expanded_transparency.insert(block_id);
                if !self.snapshot.transparency_cache.contains_key(&block_id)
                    && self.local.requested_transparency.insert(block_id)
                {
                    self.bridge
                        .send(UiCommand::FetchTransparencyPayload(block_id));
                }
            }
        }

        if self.local.expanded_transparency.contains(&block_id) {
            egui::Frame::canvas(ui.style()).show(ui, |ui| {
                if let Some(payload) = self.snapshot.transparency_cache.get(&block_id) {
                    let mut readonly = payload.body.as_ref();
                    ui.add(
                        TextEdit::multiline(&mut readonly)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(f32::INFINITY)
                            .desired_rows(4),
                    );
                } else {
                    ui.label(
                        RichText::new("Loading raw payload off-thread...")
                            .italics()
                            .weak(),
                    );
                }
            });
        }
    }

    fn render_thread_composer(&mut self, ui: &mut Ui) {
        let Some(thread_id) = self.snapshot.active_thread_id else {
            return;
        };
        let draft = self.local.chat_drafts.entry(thread_id).or_default();
        ui.horizontal(|ui| {
            let response = ui.add(
                TextEdit::singleline(draft)
                    .hint_text("Send instruction or specification note to active thread...")
                    .desired_width((ui.available_width() - 72.0).max(120.0)),
            );
            let submit = ui.button("Send").clicked()
                || (response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
            if submit && !draft.trim().is_empty() {
                let content = std::mem::take(draft);
                self.bridge
                    .send(UiCommand::SendUserMessage { thread_id, content });
            }
        });
    }

    fn render_stage_gate_bar(&mut self, ui: &mut Ui) {
        let gate = &self.snapshot.stage_gate;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong(format!("Stage Gate: {}", gate.stage.title()));
                if let Some(reason) = &gate.blocking_reason {
                    ui.label(
                        RichText::new(reason)
                            .small()
                            .color(Color32::from_rgb(245, 185, 95)),
                    );
                } else {
                    ui.label(
                        RichText::new("Ready to advance")
                            .small()
                            .color(Color32::from_rgb(120, 220, 140)),
                    );
                }
            });

            if let Some(iter_id) = self.snapshot.active_iteration_id {
                let is_mutable = gate.iteration_status.is_mutable();
                ui.horizontal_wrapped(|ui| {
                    let approve_label = match gate.next_stage {
                        Some(next) => format!("Approve & Advance → S{}", next.as_u8()),
                        None => "Approve & Complete Iteration".to_owned(),
                    };
                    if ui
                        .add_enabled(is_mutable, egui::Button::new(approve_label))
                        .clicked()
                    {
                        self.bridge.send(UiCommand::ApproveAndAdvance {
                            iteration_id: iter_id,
                            stage: gate.stage,
                        });
                    }

                    if ui
                        .add_enabled(is_mutable, egui::Button::new("Request Revision"))
                        .clicked()
                    {
                        let rationale = std::mem::take(&mut self.local.revision_rationale);
                        self.bridge.send(UiCommand::RequestRevision {
                            iteration_id: iter_id,
                            stage: gate.stage,
                            rationale,
                        });
                    }

                    ui.add(
                        TextEdit::singleline(&mut self.local.branch_version_tag)
                            .desired_width(56.0)
                            .hint_text("v1.1"),
                    );
                    if ui.button("Branch New Iteration from Here").clicked() {
                        let tag = if self.local.branch_version_tag.trim().is_empty() {
                            "v1.1".to_owned()
                        } else {
                            self.local.branch_version_tag.trim().to_owned()
                        };
                        self.bridge.send(UiCommand::BranchIteration {
                            from_iteration: iter_id,
                            from_stage: self.snapshot.selected_stage,
                            version_tag: tag,
                        });
                    }
                });
            }
        });
    }

    // =========================================================================
    // Zone 3: Center-Right (Modular Viewport Host for WP4)
    // =========================================================================

    fn render_viewport_host(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.strong(self.viewports.active_title());
            ui.separator();

            // Artifact selector for renderable 3D/2D/PDF artifacts in this iteration.
            let renderable: Vec<_> = self
                .snapshot
                .artifacts
                .iter()
                .filter(|a| crate::viewport::ViewportKind::from_artifact_kind(&a.kind).is_some())
                .collect();

            if !renderable.is_empty() {
                let current_label = self
                    .snapshot
                    .active_viewport_artifact
                    .as_ref()
                    .map_or("Select Artifact", |a| a.label.as_str());
                egui::ComboBox::from_id_salt("viewport_artifact_selector")
                    .selected_text(current_label)
                    .show_ui(ui, |ui| {
                        for art in renderable {
                            let selected = self
                                .snapshot
                                .active_viewport_artifact
                                .as_ref()
                                .is_some_and(|cur| cur.artifact_id == art.id);
                            if ui.selectable_label(selected, &art.logical_name).clicked() {
                                self.bridge.send(UiCommand::SelectViewportArtifact(art.id));
                            }
                        }
                    });
                ui.separator();
            }

            self.viewports.active_slot_mut().toolbar_ui(ui);
        });
        ui.separator();

        let frame_ctx = ViewportFrameContext {
            wgpu: self.wgpu,
            dark_mode: ui.visuals().dark_mode,
            highlighted_entities: &self.local.highlighted_entities,
        };
        let events = self.viewports.active_slot_mut().ui(ui, &frame_ctx);
        for event in events {
            match event {
                ViewportEvent::EntitySelected(entity) => {
                    self.local.highlighted_entities = vec![entity.clone()];
                    self.bridge.send(UiCommand::ViewportEntitySelected(entity));
                }
                ViewportEvent::EntityHovered(_)
                | ViewportEvent::RequestCrossHighlightInSource { .. }
                | ViewportEvent::StatusMessage(_) => {}
            }
        }
    }

    // =========================================================================
    // Zone 4 (a): Bottom Dock — Editable Parametric Source Editor
    // =========================================================================

    fn render_parametric_source(&mut self, ui: &mut Ui) {
        let Some(src) = &self.snapshot.active_source else {
            ui.label(
                RichText::new("No editable parametric source artifact in this iteration.")
                    .italics()
                    .weak(),
            );
            return;
        };

        let buf = self
            .local
            .source_buffers
            .entry(src.artifact_id)
            .or_insert_with(|| crate::state::SourceEditorBuffer {
                text: src.content.to_string(),
                dirty: false,
                base_hash: src.blake3_hash.as_str().to_owned(),
            });

        ui.horizontal(|ui| {
            ui.strong(&src.logical_name);
            ui.label(RichText::new(&src.file_path).small().monospace().weak());
            if buf.dirty {
                ui.label(
                    RichText::new("● modified")
                        .small()
                        .color(Color32::from_rgb(245, 195, 95)),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(iter_id) = self.snapshot.active_iteration_id {
                    if ui.button("Recompile & Re-verify").clicked() {
                        buf.dirty = false;
                        self.bridge.send(UiCommand::RecompileAndVerify {
                            iteration_id: iter_id,
                            artifact_id: Some(src.artifact_id),
                            logical_name: src.logical_name.clone(),
                            file_path: src.file_path.clone(),
                            domain: src.domain,
                            kind: src.kind.clone(),
                            updated_source: buf.text.clone(),
                        });
                    }
                }
            });
        });
        ui.separator();

        ScrollArea::both()
            .id_salt("parametric_source_editor_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let response = ui.add(
                    TextEdit::multiline(&mut buf.text)
                        .font(egui::TextStyle::Monospace)
                        .code_editor()
                        .desired_width(f32::INFINITY)
                        .desired_rows(10),
                );
                if response.changed() {
                    buf.dirty = true;
                }
            });
    }

    // =========================================================================
    // Zone 4 (b): Bottom Dock — Live Streaming Verification/Solver Logs
    // =========================================================================

    fn render_verification_logs(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.label("Search:");
            ui.add(
                TextEdit::singleline(&mut self.local.log_filter.search_query)
                    .desired_width(180.0)
                    .hint_text("filter logs..."),
            );
            ui.checkbox(&mut self.local.log_filter.show_debug, "DBG");
            ui.checkbox(&mut self.local.log_filter.show_info, "INFO");
            ui.checkbox(&mut self.local.log_filter.show_warn, "WARN");
            ui.checkbox(&mut self.local.log_filter.show_error, "ERR");
            ui.checkbox(&mut self.local.log_filter.auto_scroll, "Auto-scroll");
            if ui.button("Clear").clicked() {
                self.local.clear_logs(self.bridge.streams());
            }
        });
        ui.separator();

        // Pre-normalize the search query once per frame and virtualize rows via `show_rows`
        // so 10,000 buffered log entries stay O(visible_rows) per frame.
        let query_lower = self.local.log_filter.normalized_query();
        let filtered_indices: Vec<usize> = self
            .local
            .logs
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                self.local
                    .log_filter
                    .matches_with_query(entry, query_lower.as_deref())
                    .then_some(idx)
            })
            .collect();

        let row_height = ui.text_style_height(&egui::TextStyle::Small) + 4.0;
        ScrollArea::vertical()
            .id_salt("verification_logs_scroll")
            .auto_shrink([false, false])
            .stick_to_bottom(self.local.log_filter.auto_scroll)
            .show_rows(ui, row_height, filtered_indices.len(), |ui, row_range| {
                for &idx in &filtered_indices[row_range] {
                    let Some(entry) = self.local.logs.get(idx) else {
                        continue;
                    };
                    let color = match entry.level {
                        LogLevel::Debug => Color32::GRAY,
                        LogLevel::Info => Color32::from_rgb(175, 210, 255),
                        LogLevel::Warn => Color32::from_rgb(245, 200, 95),
                        LogLevel::Error => Color32::from_rgb(255, 115, 115),
                    };
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(entry.timestamp.format("%H:%M:%S").to_string())
                                .small()
                                .monospace()
                                .weak(),
                        );
                        ui.label(
                            RichText::new(entry.level.as_str())
                                .small()
                                .monospace()
                                .color(color),
                        );
                        ui.label(
                            RichText::new(format!("[{}]", entry.source))
                                .small()
                                .monospace()
                                .weak(),
                        );
                        ui.label(RichText::new(&entry.message).small().monospace());
                    });
                }
            });
    }

    // =========================================================================
    // Zone 4 (c): Bottom Dock — System Telemetry
    // =========================================================================

    fn render_telemetry(&mut self, ui: &mut Ui) {
        let tel = &self.snapshot.telemetry;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Model:").strong());
            ui.monospace(tel.active_model.as_ref());
            ui.separator();

            ui.label(RichText::new("Iteration Tokens:").strong());
            ui.monospace(format!(
                "{} in / {} out ({} total)",
                tel.iteration_tokens.prompt_tokens,
                tel.iteration_tokens.completion_tokens,
                tel.iteration_tokens.total_tokens
            ));
            ui.separator();

            ui.label(RichText::new("Cost:").strong());
            ui.monospace(format!(
                "${:.4}",
                tel.iteration_tokens.cost_usd.unwrap_or(0.0)
            ));
            ui.separator();

            ui.label(RichText::new("CPU / RAM:").strong());
            ui.monospace(format!(
                "{:.1}% | {:.0} MB",
                tel.cpu_usage_pct, tel.ram_used_mb
            ));
        });

        ui.separator();
        ui.label(RichText::new("MCP SERVER HEALTH").small().strong().weak());
        if tel.mcp_servers.is_empty() {
            ui.label(
                RichText::new(
                    "No MCP servers connected yet (WP3 harness-mcp integration pending).",
                )
                .italics()
                .weak(),
            );
        } else {
            for srv in tel.mcp_servers.iter() {
                ui.horizontal(|ui| {
                    let dot_color = if srv.healthy {
                        Color32::from_rgb(110, 220, 130)
                    } else {
                        Color32::from_rgb(240, 100, 100)
                    };
                    ui.label(RichText::new("●").color(dot_color));
                    ui.strong(srv.name.as_ref());
                    if let Some(ms) = srv.latency_ms {
                        ui.monospace(format!("{ms} ms"));
                    }
                    ui.label(RichText::new(srv.detail.as_ref()).small().weak());
                });
            }
        }
    }
}

fn iteration_status_badge(status: IterationStatus) -> (&'static str, Color32) {
    match status {
        IterationStatus::InProgress => ("IN PROGRESS", Color32::from_rgb(110, 185, 255)),
        IterationStatus::Verified => ("VERIFIED", Color32::from_rgb(110, 220, 140)),
        IterationStatus::Frozen => ("FROZEN", Color32::from_rgb(175, 175, 195)),
    }
}
