//! Native desktop engineering harness binary entrypoint (`eng-harness`).

use std::path::PathBuf;

use harness_gui::{HarnessApp, StoreConfig};

fn main() -> eframe::Result<()> {
    let data_dir = std::env::var_os("HARNESS_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".harness_data"));

    let store_config = StoreConfig::Persistent {
        db_path: data_dir.join("harness.sqlite"),
        cas_root: data_dir.join("cas"),
    };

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
            let mut app = HarnessApp::new(cc, store_config);
            if let Err(err) = app.register_wp4_slots() {
                tracing::error!(error = %err, "failed to register WP4 viewport slots");
            }
            Ok(Box::new(app))
        }),
    )
}
