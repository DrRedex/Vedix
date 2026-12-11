//! Integration tests for the native close-confirmation gate and bounded background teardown.
//!
//! These tests intentionally exercise the real `harness-tokio-rt` OS thread and the WP8 raster
//! worker thread, asserting that both stop promptly without deadlocks or unbounded joins.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_core::{ArtifactId, ArtifactKind, Blake3Hash};
use harness_docs::{deterministic_datetime, HarnessTypstWorld};
use harness_gui::state::{CloseConfirmState, CloseRequestOutcome};
use harness_gui::viewport::{
    ViewportArtifact, ViewportFrameContext, ViewportKind, ViewportPayload, ViewportSlot,
};
use harness_gui::wp8_packet_slot::PacketPreviewSlot;
use harness_gui::{RuntimeBridge, StoreConfig, UiCommand};

#[test]
fn close_confirmation_state_is_exported_and_idempotent() {
    let mut state = CloseConfirmState::default();
    assert_eq!(
        state.on_close_requested(),
        CloseRequestOutcome::CancelAndConfirm
    );
    assert!(state.is_open());
    state.cancel();
    assert!(!state.is_open());

    let _ = state.on_close_requested();
    state.confirm_quit();
    assert_eq!(state.on_close_requested(), CloseRequestOutcome::Proceed);
}

#[test]
fn runtime_bridge_shutdown_is_bounded_and_idempotent_with_active_background_work() {
    let cas = tempfile::tempdir().expect("cas tempdir");
    let bridge = RuntimeBridge::spawn(
        StoreConfig::InMemory {
            cas_root: cas.path().to_path_buf(),
        },
        egui::Context::default(),
    );

    // Queue work so the backend loop is actively consuming commands when shutdown lands.
    for index in 0..64 {
        let _ = bridge.send(UiCommand::CreateProject {
            name: format!("Shutdown Probe {index}"),
            description: "exercises an actively running backend loop".to_owned(),
        });
    }

    let started = Instant::now();
    bridge.shutdown();
    let first = started.elapsed();
    assert!(
        first < Duration::from_secs(3),
        "RuntimeBridge::shutdown took {first:?}, expected < 3s"
    );

    // Idempotent: a second explicit shutdown (and later Drop) must not block or deadlock.
    let again = Instant::now();
    bridge.shutdown();
    assert!(
        again.elapsed() < Duration::from_secs(1),
        "second RuntimeBridge::shutdown took {:?}, expected < 1s",
        again.elapsed()
    );

    let drop_started = Instant::now();
    drop(bridge);
    assert!(
        drop_started.elapsed() < Duration::from_secs(1),
        "RuntimeBridge::drop took {:?}, expected < 1s",
        drop_started.elapsed()
    );
}

#[test]
fn packet_preview_slot_drops_promptly_after_enqueuing_raster_work() {
    let ctx = egui::Context::default();
    let mut slot = PacketPreviewSlot::new(ctx.clone());

    let world = HarnessTypstWorld::new(
        "#set page(width: 8cm, height: 6cm)\n= Shutdown Probe",
        BTreeMap::new(),
        Some(deterministic_datetime()),
    )
    .expect("typst world");
    let document = Arc::new(world.compile_renderable().expect("layout").0);

    let artifact = ViewportArtifact {
        artifact_id: ArtifactId::new(),
        blake3_hash: Blake3Hash::from_bytes([0x5A; 32]),
        revision: 1,
        kind: ViewportKind::PdfDocument,
        artifact_kind: ArtifactKind::PacketPdf,
        label: "master_engineering_packet.pdf".to_owned(),
        file_path: "stage6/master_engineering_packet.pdf".to_owned(),
        payload: ViewportPayload::PacketDocument(document),
    };
    slot.sync_artifact(Some(&artifact), None);

    // Drive one real frame so `ensure_request` pushes raster work onto the bounded channel.
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let frame = ViewportFrameContext {
                wgpu: None,
                dark_mode: true,
                highlighted_entities: &[],
            };
            let _ = slot.ui(ui, &frame);
        });
    });

    let started = Instant::now();
    drop(slot);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "PacketPreviewSlot drop took {elapsed:?}, expected < 1s"
    );
}
