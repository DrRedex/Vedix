//! Pure-Rust native desktop workbench for the Engineering Harness (WP2).
//!
//! Zero webviews, zero blocking I/O on the `egui` render thread, and a clean [`ViewportSlot`]
//! plugin boundary for WP4 `wgpu` 3D/2D/PDF renderers.

pub mod app;
pub mod bridge;
pub mod comparison_view;
pub mod dock;
pub mod stage_cards;
pub mod state;
pub mod viewport;
pub mod wp4_slots;
pub mod wp8_packet_slot;

pub use app::HarnessApp;
pub use bridge::{
    load_default_wp6_mcp_config, resolve_workspace_root, AppSnapshot, LogEntry, LogLevel,
    LogRingBuffer, McpServerHealth, OrchestrationPorts, PacketPreviewSnapshot,
    ParametricSourceSnapshot, RuntimeBridge, StageCardsSnapshot, StageGateState, StoreConfig,
    StreamBuffers, TelemetrySnapshot, ThreadMessageView, ThreadSnapshot, TokenDelta,
    TransparencyBlockHeader, TransparencyBlockId, TransparencyKind, TransparencyPayload, UiCommand,
};
pub use comparison_view::{
    flatten_diff_rows, render_iteration_comparison, ComparisonDiffMode, DiffRow,
};
pub use dock::{default_dock_state, HarnessTabViewer, WorkbenchTab};
pub use state::{LogFilterState, SourceEditorBuffer, StageCardDraftState, UiLocalState};
pub use viewport::{
    EntityId, PlaceholderViewportSlot, ViewportArtifact, ViewportError, ViewportEvent,
    ViewportFrameContext, ViewportKind, ViewportPaneId, ViewportPayload, ViewportRegistry,
    ViewportSlot,
};
pub use wp4_slots::{Cad3dViewportSlot, Drawing2dViewportSlot};
pub use wp8_packet_slot::{register_wp8_slots, PacketPreviewSlot};
