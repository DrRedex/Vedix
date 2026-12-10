use std::sync::Arc;

use harness_core::{ArtifactId, ArtifactKind, Blake3Hash};
use harness_gui::{
    Cad3dViewportSlot, Drawing2dViewportSlot, ViewportArtifact, ViewportKind, ViewportPayload,
    ViewportRegistry,
};

fn make_artifact(
    artifact_id: ArtifactId,
    revision: u64,
    kind: ViewportKind,
    artifact_kind: ArtifactKind,
    payload: ViewportPayload,
) -> ViewportArtifact {
    ViewportArtifact {
        artifact_id,
        blake3_hash: Blake3Hash::from_bytes([0x42; 32]),
        revision,
        kind,
        artifact_kind,
        label: "wp4_test".to_owned(),
        file_path: "domain/wp4_test".to_owned(),
        payload,
    }
}

#[test]
fn wp4_slots_route_cad_pcb_svg_and_clear_cleanly() {
    let mut registry = ViewportRegistry::new();
    registry
        .register_slot(Box::new(Cad3dViewportSlot::new()), None)
        .expect("register Cad3dViewportSlot");
    registry
        .register_slot(Box::new(Drawing2dViewportSlot::new()), None)
        .expect("register Drawing2dViewportSlot");

    // 1. Sync a .kicad_pcb artifact -> Drawing2dViewportSlot
    let pcb_src = r#"(kicad_pcb (version 20240108)
        (gr_line (start 0 0) (end 40 0) (layer "Edge.Cuts") (width 0.15))
        (segment (start 5 5) (end 20 5) (layer "F.Cu") (width 0.3))
    )"#;
    let pcb_art = make_artifact(
        ArtifactId::new(),
        1,
        ViewportKind::Drawing2D,
        ArtifactKind::KicadPcb,
        ViewportPayload::Text(Arc::from(pcb_src)),
    );
    registry.sync_if_changed(Some(&pcb_art), None);
    assert_eq!(registry.active_slot_id(), "wp4.drawing2d.wgpu");

    // 2. Switch to DiagramSvg on the same Drawing2dViewportSlot (internally clears PCB)
    let svg_src = br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50"><rect width="100" height="50" fill="blue"/></svg>"#;
    let svg_art = make_artifact(
        ArtifactId::new(),
        1,
        ViewportKind::Drawing2D,
        ArtifactKind::DiagramSvg,
        ViewportPayload::Bytes(Arc::from(svg_src.as_slice())),
    );
    registry.sync_if_changed(Some(&svg_art), None);
    assert_eq!(registry.active_slot_id(), "wp4.drawing2d.wgpu");

    // 3. Switch to Cad3D slot with invalid bytes -> does not panic, stays on Cad3dViewportSlot
    let bad_glb = make_artifact(
        ArtifactId::new(),
        1,
        ViewportKind::Cad3D,
        ArtifactKind::Gltf,
        ViewportPayload::Bytes(Arc::from(b"not a glb".as_slice())),
    );
    registry.sync_if_changed(Some(&bad_glb), None);
    assert_eq!(registry.active_slot_id(), "wp4.cad3d.wgpu");

    // 4. Clear to None -> falls back to placeholder and clears outgoing slot
    registry.sync_if_changed(None, None);
    assert_eq!(registry.active_slot_id(), "harness.viewport.placeholder");
}
