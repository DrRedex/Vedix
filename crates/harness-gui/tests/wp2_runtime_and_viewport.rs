//! Focused unit and integration tests for `harness-gui` (WP2):
//! - `LogRingBuffer` monotonic `seq`, overflow eviction, `clear()` monotonicity, and bounded draining
//! - `UiLocalState` scope resets on iteration/thread switching and dirty source preservation
//! - `ViewportRegistry` change detection (`(artifact_id, revision)`) and outgoing slot teardown
//! - `RuntimeBridge` non-blocking `UiCommand` dispatch, `AppSnapshot` `watch` updates, and FSM advancement

use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_core::{ArtifactId, ArtifactKind, Blake3Hash, MessageId, ProjectId, Stage, ThreadId};
use harness_gui::{
    AppSnapshot, EntityId, LogLevel, LogRingBuffer, ParametricSourceSnapshot, RuntimeBridge,
    SourceEditorBuffer, StoreConfig, StreamBuffers, TokenDelta, TransparencyBlockId, UiCommand,
    UiLocalState, ViewportArtifact, ViewportEvent, ViewportFrameContext, ViewportKind,
    ViewportPayload, ViewportRegistry, ViewportSlot,
};
use parking_lot::Mutex;

type SyncLog = Arc<Mutex<Vec<Option<(ArtifactId, u64)>>>>;

struct MockViewportSlot {
    id: &'static str,
    supported: ViewportKind,
    sync_log: SyncLog,
}

impl MockViewportSlot {
    fn new(id: &'static str, supported: ViewportKind, sync_log: SyncLog) -> Self {
        Self {
            id,
            supported,
            sync_log,
        }
    }
}

impl ViewportSlot for MockViewportSlot {
    fn id(&self) -> &'static str {
        self.id
    }

    fn title(&self) -> &str {
        self.id
    }

    fn supports(&self, kind: ViewportKind) -> bool {
        self.supported == kind
    }

    fn sync_artifact(
        &mut self,
        artifact: Option<&ViewportArtifact>,
        _wgpu: Option<&eframe::egui_wgpu::RenderState>,
    ) {
        self.sync_log
            .lock()
            .push(artifact.map(|a| (a.artifact_id, a.revision)));
    }

    fn ui(&mut self, _ui: &mut egui::Ui, _ctx: &ViewportFrameContext<'_>) -> Vec<ViewportEvent> {
        Vec::new()
    }
}

fn make_viewport_artifact(
    artifact_id: ArtifactId,
    revision: u64,
    kind: ViewportKind,
) -> ViewportArtifact {
    let artifact_kind = match kind {
        ViewportKind::Cad3D => ArtifactKind::Gltf,
        ViewportKind::Drawing2D => ArtifactKind::KicadPcb,
        ViewportKind::PdfDocument => ArtifactKind::PacketPdf,
        ViewportKind::Custom(name) => ArtifactKind::Other(name.to_owned()),
    };
    ViewportArtifact {
        artifact_id,
        blake3_hash: Blake3Hash::from_bytes([0xAB; 32]),
        revision,
        kind,
        artifact_kind,
        label: "test_artifact".to_owned(),
        file_path: "mechanical/test_artifact".to_owned(),
        payload: ViewportPayload::Bytes(Arc::from(b"payload".as_slice())),
    }
}

fn wait_for_snapshot<F>(bridge: &mut RuntimeBridge, timeout: Duration, predicate: F) -> Arc<AppSnapshot>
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
        "timed out waiting for expected AppSnapshot (last revision = {})",
        latest.revision
    );
}

#[test]
fn log_ring_buffer_monotonic_seq_overflow_and_clear() {
    let ring = LogRingBuffer::new(4);
    for i in 1..=6 {
        ring.push(LogLevel::Info, "solver", format!("line {i}"));
    }

    // Capacity is 4, so sequences 1 and 2 were evicted; 3..=6 remain in strict order.
    let batch1 = ring.try_copy_since(0, 2).expect("uncontended lock");
    assert_eq!(batch1.len(), 2);
    assert_eq!(batch1[0].seq, 3);
    assert_eq!(batch1[1].seq, 4);

    let batch2 = ring.try_copy_since(4, 10).expect("uncontended lock");
    assert_eq!(batch2.len(), 2);
    assert_eq!(batch2[0].seq, 5);
    assert_eq!(batch2[1].seq, 6);

    // Caught up -> empty vec, no cloning.
    let empty = ring.try_copy_since(6, 10).expect("uncontended lock");
    assert!(empty.is_empty());

    // Clearing the ring preserves monotonic sequence numbering so future pushes are never skipped.
    ring.clear();
    ring.push(LogLevel::Warn, "solver", "after clear");
    let after = ring.try_copy_since(6, 10).expect("uncontended lock");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].seq, 7);
    assert_eq!(after[0].message, "after clear");
}

#[test]
fn ui_local_state_drains_bounded_batches_and_scopes_state_on_iteration_switch() {
    let streams = StreamBuffers::default();
    let thread_id = ThreadId::new();
    let msg_id = MessageId::new();

    // Push more than one frame's budget of token deltas and log lines.
    for _ in 0..200 {
        let _ = streams.token_deltas.push(TokenDelta {
            thread_id,
            message_id: msg_id,
            chunk: "x".to_owned(),
            is_final: false,
        });
    }
    for i in 0..300 {
        streams
            .verification_logs
            .push(LogLevel::Info, "verify", format!("entry {i}"));
    }

    let mut local = UiLocalState::default();
    let more = local.drain_streams(&streams);
    assert!(more, "first frame must cap work and request another repaint");
    assert_eq!(local.logs.len(), harness_gui::state::MAX_LOGS_PER_FRAME);

    // Second drain finishes the remaining items.
    let more_after = local.drain_streams(&streams);
    assert!(!more_after);
    assert_eq!(local.logs.len(), 300);
    assert_eq!(
        local
            .in_flight_streams
            .get(&(thread_id, msg_id))
            .map(String::len),
        Some(200)
    );

    // Populate iteration-scoped UI state, then switch iterations.
    let dirty_art_id = ArtifactId::new();
    let clean_art_id = ArtifactId::new();
    local.source_buffers.insert(
        dirty_art_id,
        SourceEditorBuffer {
            text: "unsaved edits".to_owned(),
            dirty: true,
            base_hash: "0".repeat(64),
        },
    );
    local.source_buffers.insert(
        clean_art_id,
        SourceEditorBuffer {
            text: "clean".to_owned(),
            dirty: false,
            base_hash: "1".repeat(64),
        },
    );
    local.highlighted_entities.push(EntityId("face_1".to_owned()));
    local.revision_rationale = "increase wall thickness".to_owned();
    local.expanded_transparency.insert(TransparencyBlockId {
        message_id: msg_id,
        index: 0,
    });

    let next_snapshot = AppSnapshot {
        revision: 2,
        active_project_id: Some(ProjectId::new()),
        active_iteration_id: Some(harness_core::IterationId::new()),
        active_source: Some(Arc::new(ParametricSourceSnapshot {
            artifact_id: dirty_art_id,
            blake3_hash: Blake3Hash::from_bytes([0x22; 32]),
            logical_name: "box.py".to_owned(),
            file_path: "mechanical/box.py".to_owned(),
            domain: harness_core::Domain::Mechanical,
            kind: ArtifactKind::CadScript,
            content: Arc::from("updated on disk"),
            is_compiling: false,
        })),
        ..AppSnapshot::default()
    };

    local.on_snapshot_updated(&next_snapshot);

    assert!(local.highlighted_entities.is_empty());
    assert!(local.revision_rationale.is_empty());
    assert!(local.expanded_transparency.is_empty());
    assert!(!local.source_buffers.contains_key(&clean_art_id));
    // Unsaved dirty buffer must not be overwritten or pruned.
    let retained_dirty = local
        .source_buffers
        .get(&dirty_art_id)
        .expect("dirty buffer preserved");
    assert_eq!(retained_dirty.text, "unsaved edits");
    assert!(retained_dirty.dirty);
}

#[test]
fn viewport_registry_change_detection_and_slot_transitions() {
    let mut registry = ViewportRegistry::new();
    let cad_log = Arc::new(Mutex::new(Vec::new()));
    let cad_log_v2 = Arc::new(Mutex::new(Vec::new()));

    registry
        .register_slot(
            Box::new(MockViewportSlot::new(
                "wp4.cad3d.v1",
                ViewportKind::Cad3D,
                Arc::clone(&cad_log),
            )),
            None,
        )
        .expect("slot registration succeeds");

    let cad_id = ArtifactId::new();
    let cad_r1 = make_viewport_artifact(cad_id, 1, ViewportKind::Cad3D);
    let cad_r2 = make_viewport_artifact(cad_id, 2, ViewportKind::Cad3D);
    let pdf_art = make_viewport_artifact(ArtifactId::new(), 3, ViewportKind::PdfDocument);

    // 1. Initial sync to Cad3D slot
    registry.sync_if_changed(Some(&cad_r1), None);
    assert_eq!(registry.active_slot_id(), "wp4.cad3d.v1");
    assert_eq!(*cad_log.lock(), vec![Some((cad_id, 1))]);

    // 2. Identical (artifact_id, revision) is a strict no-op
    registry.sync_if_changed(Some(&cad_r1), None);
    assert_eq!(cad_log.lock().len(), 1);

    // 3. Revision bump triggers sync on the active slot
    registry.sync_if_changed(Some(&cad_r2), None);
    assert_eq!(*cad_log.lock(), vec![Some((cad_id, 1)), Some((cad_id, 2))]);

    // 4. Switching to an unsupported modality falls back to Placeholder AND clears outgoing Cad3D slot
    registry.sync_if_changed(Some(&pdf_art), None);
    assert_eq!(registry.active_slot_id(), "harness.viewport.placeholder");
    assert_eq!(
        *cad_log.lock(),
        vec![Some((cad_id, 1)), Some((cad_id, 2)), None]
    );

    // 5. Clearing to None keeps Placeholder active cleanly
    registry.sync_if_changed(None, None);
    assert_eq!(registry.active_slot_id(), "harness.viewport.placeholder");

    // 6. Registering a newer Cad3D slot claims Cad3D artifacts on next sync
    registry.sync_if_changed(Some(&cad_r2), None);
    assert_eq!(registry.active_slot_id(), "wp4.cad3d.v1");

    registry
        .register_slot(
            Box::new(MockViewportSlot::new(
                "wp4.cad3d.v2",
                ViewportKind::Cad3D,
                Arc::clone(&cad_log_v2),
            )),
            None,
        )
        .expect("v2 registration succeeds");
    registry.sync_if_changed(Some(&cad_r2), None);
    assert_eq!(registry.active_slot_id(), "wp4.cad3d.v2");
    assert_eq!(*cad_log_v2.lock(), vec![Some((cad_id, 2))]);
    assert_eq!(cad_log.lock().last().copied(), Some(None));
}

#[test]
fn runtime_bridge_dispatches_commands_and_publishes_watch_snapshots() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let config = StoreConfig::InMemory {
        cas_root: tmp.path().join("cas"),
    };
    let mut bridge = RuntimeBridge::spawn(config, egui::Context::default());

    // 1. Wait for initial bootstrap snapshot
    let initial = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.revision >= 1 && s.active_iteration_id.is_some() && s.active_thread_id.is_some()
    });
    let iter_id = initial.active_iteration_id.expect("bootstrapped iteration");
    let thread_id = initial.active_thread_id.expect("bootstrapped thread");
    assert_eq!(initial.projects.len(), 1);
    assert_eq!(initial.stage_gate.stage, Stage::Intake);
    assert!(initial.active_source.is_some());

    // 2. Non-blocking SendUserMessage persists message and emits TokenDelta
    assert!(bridge.send(UiCommand::SendUserMessage {
        thread_id,
        content: "Target payload mass is 2.0 kg".to_owned(),
    }));
    let after_msg = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.active_thread
            .as_ref()
            .is_some_and(|t| t.messages.iter().any(|m| m.message.content.contains("2.0 kg")))
    });
    assert!(after_msg.revision > initial.revision);
    assert!(
        bridge.streams().token_deltas.pop().is_some(),
        "stub token delta should be queued lock-free"
    );

    // 3. ApproveAndAdvance moves Stage 0 -> Stage 1 via HarnessStore + StageFsm
    assert!(bridge.send(UiCommand::ApproveAndAdvance {
        iteration_id: iter_id,
        stage: Stage::Intake,
    }));
    let after_advance = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.stage_gate.stage == Stage::PriorArt
    });
    assert_eq!(after_advance.selected_stage, Stage::PriorArt);

    // 4. CreateProject adds a second project and switches active scope
    assert!(bridge.send(UiCommand::CreateProject {
        name: "Quadrotor Frame".to_owned(),
        description: "Carbon-fiber airframe".to_owned(),
    }));
    let after_project = wait_for_snapshot(&mut bridge, Duration::from_secs(5), |s| {
        s.projects.len() == 2
            && s.projects
                .iter()
                .any(|p| p.name == "Quadrotor Frame" && Some(p.id) == s.active_project_id)
    });
    assert_eq!(after_project.stage_gate.stage, Stage::Intake);

    // 5. Log-only command emits to LogRingBuffer without crashing or blocking
    assert!(bridge.send(UiCommand::ViewportEntitySelected(EntityId(
        "chassis:face_4".to_owned()
    ))));
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut found_log = false;
    while Instant::now() < deadline {
        if let Some(entries) = bridge.streams().verification_logs.try_copy_since(0, 128) {
            if entries
                .iter()
                .any(|e| e.message.contains("chassis:face_4"))
            {
                found_log = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(found_log, "log-only command should publish to LogRingBuffer");
}
