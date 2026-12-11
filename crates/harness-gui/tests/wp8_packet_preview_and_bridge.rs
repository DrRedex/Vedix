//! WP8 integration tests: packet preview routing, bridge compile/export, and
//! cold-start reconstruction from persisted TypstSource + CAS assets.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_core::{ArtifactId, ArtifactKind, Blake3Hash, Stage};
use harness_docs::{
    deterministic_datetime, verify_reproducible_bundle, HarnessTypstWorld, RenderablePacket,
};
use harness_gui::{
    register_wp8_slots, AppSnapshot, RuntimeBridge, StoreConfig, UiCommand, ViewportArtifact,
    ViewportKind, ViewportPayload, ViewportRegistry,
};

fn wait_for_snapshot<F>(
    bridge: &mut RuntimeBridge,
    timeout: Duration,
    predicate: F,
) -> Arc<AppSnapshot>
where
    F: Fn(&AppSnapshot) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut latest = bridge.current_snapshot();
    if predicate(&latest) {
        return latest;
    }
    while Instant::now() < deadline {
        if let Some(next) = bridge.poll_snapshot() {
            latest = next;
            if predicate(&latest) {
                return latest;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for AppSnapshot (rev={}, banner={:?}, packet_compiling={}, preview={})",
        latest.revision,
        latest.status_banner,
        latest.is_packet_compiling,
        latest.packet_preview.is_some()
    );
}

fn renderable_packet() -> Arc<RenderablePacket> {
    let world = HarnessTypstWorld::new(
        "#set page(width: 10cm, height: 7cm)\n= Packet Preview",
        BTreeMap::new(),
        Some(deterministic_datetime()),
    )
    .expect("world");
    Arc::new(world.compile_renderable().expect("layout").0)
}

#[test]
fn viewport_registry_routes_packet_pdf_to_wp8_slot() {
    let ctx = egui::Context::default();
    let mut registry = ViewportRegistry::new();
    register_wp8_slots(&mut registry, ctx).expect("register packet preview slot");

    let artifact = ViewportArtifact {
        artifact_id: ArtifactId::new(),
        blake3_hash: Blake3Hash::from_bytes([0x8A; 32]),
        revision: 1,
        kind: ViewportKind::PdfDocument,
        artifact_kind: ArtifactKind::PacketPdf,
        label: "master_engineering_packet.pdf".to_owned(),
        file_path: "stage6/master_engineering_packet.pdf".to_owned(),
        payload: ViewportPayload::PacketDocument(renderable_packet()),
    };
    registry.sync_if_changed(Some(&artifact), None);
    assert_eq!(registry.active_slot_id(), "wp8.packet.typst");

    registry.sync_if_changed(None, None);
    assert_eq!(registry.active_slot_id(), "harness.viewport.placeholder");
}

#[test]
fn runtime_bridge_compiles_packet_exports_verified_zip_and_recompiles_cold_start() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = StoreConfig::Persistent {
        db_path: temp.path().join("harness.sqlite"),
        cas_root: temp.path().join("cas"),
    };
    let ctx = egui::Context::default();
    let mut bridge = RuntimeBridge::spawn(config.clone(), ctx.clone());

    let initial = wait_for_snapshot(&mut bridge, Duration::from_secs(30), |snapshot| {
        snapshot.active_iteration_id.is_some()
    });
    let iteration_id = initial.active_iteration_id.expect("iteration");

    assert!(bridge.send(UiCommand::CompileMasterPacket { iteration_id }));
    let compiled_snapshot = wait_for_snapshot(&mut bridge, Duration::from_secs(60), |snapshot| {
        snapshot.packet_preview.is_some() && !snapshot.is_packet_compiling
    });
    let preview = compiled_snapshot
        .packet_preview
        .as_ref()
        .expect("packet preview");
    assert!(preview.page_count > 0);
    assert!(compiled_snapshot
        .artifacts
        .iter()
        .any(|artifact| artifact.kind == ArtifactKind::PacketPdf
            && artifact.stage == Stage::MasterPacket));
    assert!(compiled_snapshot
        .artifacts
        .iter()
        .any(|artifact| artifact.kind == ArtifactKind::TypstSource
            && artifact.stage == Stage::MasterPacket));

    let pdf_artifact_id = preview.artifact_id;
    let pdf_path = temp.path().join("packet.pdf");
    assert!(bridge.send(UiCommand::ExportPacketPdf {
        iteration_id,
        dest_path: pdf_path.clone(),
    }));
    let pdf_snapshot = wait_for_snapshot(&mut bridge, Duration::from_secs(30), |snapshot| {
        snapshot
            .last_export_notice
            .as_ref()
            .is_some_and(|notice| notice.contains("packet.pdf"))
    });
    assert!(pdf_snapshot.last_export_notice.is_some());
    let pdf_bytes = std::fs::read(&pdf_path).expect("PDF file");
    assert!(pdf_bytes.starts_with(b"%PDF-"));

    let zip_path = temp.path().join("packet_bundle.zip");
    assert!(bridge.send(UiCommand::ExportReproducibleBundle {
        iteration_id,
        dest_path: zip_path.clone(),
    }));
    let _zip_snapshot = wait_for_snapshot(&mut bridge, Duration::from_secs(60), |snapshot| {
        snapshot
            .last_export_notice
            .as_ref()
            .is_some_and(|notice| notice.contains("packet_bundle.zip"))
    });
    let manifest = verify_reproducible_bundle(&zip_path).expect("verified bundle");
    assert!(manifest.files.iter().any(|file| {
        file.archive_path == "packet/master_engineering_packet.pdf"
            || file.archive_path == "packet/master_engineering_packet.typ"
    }));

    drop(bridge);

    // Fresh bridge over the same persistent SQLite/CAS: selecting the persisted
    // PacketPdf must reconstruct the RenderablePacket off-thread from TypstSource.
    let mut cold_bridge = RuntimeBridge::spawn(config, ctx);
    let cold_initial = wait_for_snapshot(&mut cold_bridge, Duration::from_secs(30), |snapshot| {
        snapshot.active_iteration_id.is_some()
    });
    assert!(cold_initial
        .artifacts
        .iter()
        .any(|artifact| artifact.kind == ArtifactKind::PacketPdf));
    assert!(cold_bridge.send(UiCommand::SelectIteration(iteration_id)));
    assert!(cold_bridge.send(UiCommand::SelectViewportArtifact(pdf_artifact_id)));

    let reconstructed = wait_for_snapshot(&mut cold_bridge, Duration::from_secs(60), |snapshot| {
        snapshot
            .active_viewport_artifact
            .as_ref()
            .is_some_and(|artifact| {
                artifact.artifact_id == pdf_artifact_id
                    && matches!(&artifact.payload, ViewportPayload::PacketDocument(_))
            })
    });
    assert!(reconstructed.packet_preview.is_some());
}
