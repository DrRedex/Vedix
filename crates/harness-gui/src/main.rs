//! Native desktop engineering harness binary entrypoint (`eng-harness`).

use std::path::PathBuf;

use harness_gui::{resolve_workspace_root, HarnessApp, OrchestrationPorts, StoreConfig};

fn main() -> eframe::Result<()> {
    let data_dir = std::env::var_os("HARNESS_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".harness_data"));

    let store_config = StoreConfig::Persistent {
        db_path: data_dir.join("harness.sqlite"),
        cas_root: data_dir.join("cas"),
    };

    let workspace_root = resolve_workspace_root();
    let custom_mcp_cfg = std::env::var_os("HARNESS_MCP_CONFIG").map(PathBuf::from);
    let desktop_ports =
        OrchestrationPorts::default_wp6_desktop(&workspace_root, custom_mcp_cfg.as_deref());

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Engineering Harness")
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([960.0, 600.0]),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };

    eframe::run_native(
        "Engineering Harness",
        native_options,
        Box::new(move |cc| {
            let mut app = match desktop_ports {
                Ok(ports) => HarnessApp::new_with_orchestrator(cc, store_config, ports),
                Err(err) => {
                    tracing::warn!(error = %err, "WP6 MCP bootstrap disabled; starting without MCP");
                    HarnessApp::new(cc, store_config)
                }
            };
            if let Err(err) = app.register_wp4_slots() {
                tracing::error!(error = %err, "failed to register WP4 viewport slots");
            }
            if let Err(err) = app.register_wp8_slots() {
                tracing::error!(error = %err, "failed to register WP8 packet preview slot");
            }
            Ok(Box::new(app))
        }),
    )
}
