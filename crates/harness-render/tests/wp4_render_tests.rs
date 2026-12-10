use std::io::Cursor;

use harness_render::cad::loader::{build_wireframe_indices, compute_scene_bounds_and_cog};
use harness_render::pcb::gpu::build_pcb_gpu_primitives;
use harness_render::snapshot::{encode_rgba8_png, padded_bytes_per_row_rgba8, unpad_rgba_rows};
use harness_render::{
    CadMaterial, CadMesh, CadRenderOptions, CadScene, CadSnapshotConfig, ClipAxis,
    CollisionOverlay, ColorMapKind, HeadlessRenderer, MarkerSeverity, PcbBoard,
    PcbLayerVisibility, PcbMarker, PcbPadType, PcbSnapshotConfig, RenderError, ScalarFieldOverlay,
    SectionPlane, SvgViewport,
};
use nalgebra::Point3;

/// Builds a valid in-memory binary GLB 2.0 container for a closed axis-aligned box
/// `[0..sx, 0..sy, 0..sz]` without normals (exercising auto-normal + CoG + wireframe paths).
fn build_box_glb(sx: f32, sy: f32, sz: f32) -> Vec<u8> {
    let positions: [[f32; 3]; 8] = [
        [0.0, 0.0, 0.0], // 0
        [sx, 0.0, 0.0],  // 1
        [sx, sy, 0.0],   // 2
        [0.0, sy, 0.0],  // 3
        [0.0, 0.0, sz],  // 4
        [sx, 0.0, sz],   // 5
        [sx, sy, sz],    // 6
        [0.0, sy, sz],   // 7
    ];
    // Outward CCW triangles
    let indices: [u32; 36] = [
        0, 2, 1, 0, 3, 2, // -Z
        4, 5, 6, 4, 6, 7, // +Z
        0, 1, 5, 0, 5, 4, // -Y
        2, 3, 7, 2, 7, 6, // +Y
        0, 4, 7, 0, 7, 3, // -X
        1, 2, 6, 1, 6, 5, // +X
    ];

    let mut bin = Vec::new();
    for p in &positions {
        for f in p {
            bin.extend_from_slice(&f.to_le_bytes());
        }
    }
    let idx_offset = bin.len();
    for idx in &indices {
        bin.extend_from_slice(&idx.to_le_bytes());
    }
    while bin.len() % 4 != 0 {
        bin.push(0);
    }

    let json = format!(
        r#"{{
            "asset": {{ "version": "2.0" }},
            "scene": 0,
            "scenes": [{{ "nodes": [0] }}],
            "nodes": [{{ "name": "EnclosureBox", "mesh": 0 }}],
            "meshes": [{{
                "name": "BoxMesh",
                "primitives": [{{
                    "attributes": {{ "POSITION": 0 }},
                    "indices": 1
                }}]
            }}],
            "buffers": [{{ "byteLength": {} }}],
            "bufferViews": [
                {{ "buffer": 0, "byteOffset": 0, "byteLength": 96, "target": 34962 }},
                {{ "buffer": 0, "byteOffset": {}, "byteLength": 144, "target": 34963 }}
            ],
            "accessors": [
                {{ "bufferView": 0, "componentType": 5126, "count": 8, "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [{}, {}, {}] }},
                {{ "bufferView": 1, "componentType": 5125, "count": 36, "type": "SCALAR" }}
            ]
        }}"#,
        bin.len(),
        idx_offset,
        sx,
        sy,
        sz
    );
    let mut json_bytes = json.into_bytes();
    while json_bytes.len() % 4 != 0 {
        json_bytes.push(b' ');
    }

    let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::with_capacity(total_len);
    glb.extend_from_slice(b"glTF");
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&(total_len as u32).to_le_bytes());

    glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x4E4F_534Au32.to_le_bytes()); // JSON
    glb.extend_from_slice(&json_bytes);

    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x004E_4942u32.to_le_bytes()); // BIN
    glb.extend_from_slice(&bin);
    glb
}

fn make_closed_box_mesh(name: &str, min: [f32; 3], max: [f32; 3]) -> CadMesh {
    let [x0, y0, z0] = min;
    let [x1, y1, z1] = max;
    let positions = vec![
        [x0, y0, z0],
        [x1, y0, z0],
        [x1, y1, z0],
        [x0, y1, z0],
        [x0, y0, z1],
        [x1, y0, z1],
        [x1, y1, z1],
        [x0, y1, z1],
    ];
    let indices = vec![
        0, 2, 1, 0, 3, 2, 4, 5, 6, 4, 6, 7, 0, 1, 5, 0, 5, 4, 2, 3, 7, 2, 7, 6, 0, 4, 7, 0, 7, 3,
        1, 2, 6, 1, 6, 5,
    ];
    let wire_indices = build_wireframe_indices(&indices);
    CadMesh {
        name: name.to_owned(),
        normals: vec![[0.0, 1.0, 0.0]; positions.len()],
        colors: vec![[1.0, 1.0, 1.0]; positions.len()],
        positions,
        indices,
        wire_indices,
        material: CadMaterial::default(),
    }
}

fn decode_png_rgba8(bytes: &[u8]) -> (u32, u32, Vec<u8>) {
    let decoder = png::Decoder::new(Cursor::new(bytes));
    let mut reader = decoder.read_info().expect("valid PNG header");
    let mut buf = vec![0u8; reader.output_buffer_size().expect("PNG buffer size")];
    let info = reader.next_frame(&mut buf).expect("decode PNG frame");
    assert_eq!(info.color_type, png::ColorType::Rgba);
    assert_eq!(info.bit_depth, png::BitDepth::Eight);
    buf.truncate(info.buffer_size());
    (info.width, info.height, buf)
}

#[test]
fn glb_loading_bounds_wireframe_and_cog_math() {
    let glb = build_box_glb(10.0, 4.0, 2.0);
    let scene = CadScene::from_glb_bytes(&glb).expect("GLB loads cleanly");

    assert_eq!(scene.meshes.len(), 1);
    let mesh = &scene.meshes[0];
    assert_eq!(mesh.name, "EnclosureBox");
    assert_eq!(mesh.positions.len(), 8);
    assert_eq!(mesh.indices.len(), 36);
    // 12 box edges + 6 face diagonals = 18 unique edges => 36 LineList indices
    assert_eq!(mesh.wire_indices.len(), 36);

    for n in &mesh.normals {
        let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        assert!((len - 1.0).abs() < 1e-4, "unit normal expected, got {len}");
    }

    assert!((scene.bounds.min - Point3::new(0.0, 0.0, 0.0)).norm() < 1e-5);
    assert!((scene.bounds.max - Point3::new(10.0, 4.0, 2.0)).norm() < 1e-5);
    assert!((scene.total_volume - 80.0).abs() < 1e-3);
    assert!((scene.center_of_gravity - Point3::new(5.0, 2.0, 1.0)).norm() < 1e-3);
}

#[test]
fn asymmetric_l_shape_cog_and_open_sheet_fallback() {
    // Box A: [0..4, 0..2, 0..2] => vol 16, CoG (2, 1, 1)
    // Box B: [0..2, 2..6, 0..2] => vol 16, CoG (1, 4, 1)
    // Combined CoG = (1.5, 2.5, 1.0); bounds center = (2.0, 3.0, 1.0)
    let meshes = vec![
        make_closed_box_mesh("LegX", [0.0, 0.0, 0.0], [4.0, 2.0, 2.0]),
        make_closed_box_mesh("LegY", [0.0, 2.0, 0.0], [2.0, 6.0, 2.0]),
    ];
    let (bounds, cog, vol) = compute_scene_bounds_and_cog(&meshes).expect("valid L-shape");
    assert!((vol - 32.0).abs() < 1e-3);
    assert!((cog - Point3::new(1.5, 2.5, 1.0)).norm() < 1e-3);
    assert!((cog - bounds.center()).norm() > 0.5);

    // Single open triangle -> zero volume -> falls back cleanly to bounds.center()
    let open_tri = vec![CadMesh {
        name: "Sheet".to_owned(),
        positions: vec![[0.0, 0.0, 0.0], [3.0, 0.0, 0.0], [0.0, 3.0, 0.0]],
        normals: vec![[0.0, 0.0, 1.0]; 3],
        colors: vec![[1.0, 1.0, 1.0]; 3],
        indices: vec![0, 1, 2],
        wire_indices: vec![0, 1, 1, 2, 2, 0],
        material: CadMaterial::default(),
    }];
    let (sheet_bounds, sheet_cog, sheet_vol) =
        compute_scene_bounds_and_cog(&open_tri).expect("open triangle succeeds");
    assert!(sheet_vol < 1e-5);
    assert!((sheet_cog - sheet_bounds.center()).norm() < 1e-5);
}

const SAMPLE_KICAD_PCB: &str = r#"(kicad_pcb
  (version 20240108)
  (generator "pcbnew")
  (general (thickness 1.6))
  (paper "A4")
  (layers
    (0 "F.Cu" signal)
    (31 "B.Cu" signal)
    (36 "B.SilkS" user "B.Silkscreen")
    (37 "F.SilkS" user "F.Silkscreen")
    (44 "Edge.Cuts" user)
  )
  (setup (pad_to_mask_clearance 0.05))
  (net 0 "")
  (net 1 "VCC")
  (net 2 "GND")
  (gr_rect (start 0 0) (end 80 50) (stroke (width 0.15) (type default)) (fill none) (layer "Edge.Cuts"))
  (gr_line (start 5 5) (end 20 5) (width 0.12) (layer "F.SilkS"))
  (gr_rect (start 10 10) (end 20 18) (stroke (width 0.12)) (fill solid) (layer "B.SilkS"))
  (segment (start 10 25) (end 30 25) (width 0.35) (layer "F.Cu") (net 1))
  (arc (start 30 25) (mid 35 20) (end 40 25) (width 0.35) (layer "B.Cu") (net 2))
  (via (at 40 25) (size 0.8) (drill 0.4) (layers "F.Cu" "B.Cu") (net 1))
  (zone (net 2) (net_name "GND") (layer "B.Cu") (polygon (pts (xy 0 0) (xy 80 0))))
  (teardrops (enabled yes))
  (footprint "Resistor_SMD:R_0603"
    (layer "F.Cu")
    (at 50 40 90)
    (fp_text reference "R1" (at 0 -2) (layer "F.SilkS"))
    (pad "1" smd roundrect (at 5 0) (size 1.0 0.8) (roundrect_rratio 0.25) (layers "F.Cu") (net 1 "VCC"))
    (pad "2" thru_hole oval (at -5 0) (size 1.6 1.6) (drill 0.8) (layers "*.Cu") (net 2 "GND"))
    (fp_line (start -1 -1) (end 1 -1) (layer "B.SilkS") (width 0.12))
  )
)"#;

#[test]
fn kicad_pcb_ast_lowering_transforms_and_ignores_unknown_nodes() {
    let board = PcbBoard::parse_kicad_pcb(SAMPLE_KICAD_PCB).expect("KiCad PCB parses cleanly");
    assert_eq!(board.version.as_deref(), Some("20240108"));
    assert_eq!(board.nets.get(&1).map(String::as_str), Some("VCC"));
    assert_eq!(board.nets.get(&2).map(String::as_str), Some("GND"));
    assert_eq!(board.vias.len(), 1);
    assert!((board.vias[0].drill_diameter_mm - 0.4).abs() < 1e-5);
    // 1 F.Cu segment + 16 tessellated B.Cu arc segments
    assert_eq!(board.tracks.len(), 17);
    assert_eq!(board.pads.len(), 2);

    // Pad 1 at local (5, 0) rotated +90 deg around (50, 40) in KiCad Y-down -> (50, 35)
    let p1 = &board.pads[0];
    assert_eq!(p1.number, "1");
    assert_eq!(p1.pad_type, PcbPadType::Smd);
    assert!((p1.position_mm.x - 50.0).abs() < 1e-4);
    assert!((p1.position_mm.y - 35.0).abs() < 1e-4);
    assert!(p1.on_front_cu && !p1.on_back_cu);

    // Pad 2 at local (-5, 0) rotated +90 deg around (50, 40) -> (50, 45)
    let p2 = &board.pads[1];
    assert_eq!(p2.pad_type, PcbPadType::ThruHole);
    assert!((p2.position_mm.x - 50.0).abs() < 1e-4);
    assert!((p2.position_mm.y - 45.0).abs() < 1e-4);
    assert!(p2.on_front_cu && p2.on_back_cu);

    // Toggle B.SilkS visibility and verify primitive emission responds cleanly
    let vis_all = PcbLayerVisibility::default();
    let vis_no_bsilks = PcbLayerVisibility {
        b_silks: false,
        ..vis_all
    };
    let (poly_all, inst_all) = build_pcb_gpu_primitives(&board, &vis_all, &[], None);
    let (poly_no_bsilks, inst_no_bsilks) =
        build_pcb_gpu_primitives(&board, &vis_no_bsilks, &[], None);
    assert!(poly_all.len() > poly_no_bsilks.len());
    assert!(inst_all.len() > inst_no_bsilks.len());
}

#[test]
fn svg_viewport_load_and_error_handling() {
    let mut svg = SvgViewport::new();
    let valid_svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="80"><rect x="4" y="4" width="112" height="72" fill="#336699"/></svg>"##;
    svg.load_svg(valid_svg).expect("valid SVG loads");
    svg.clear();

    let err = svg.load_svg(b"<svg><broken>").expect_err("invalid SVG fails");
    assert!(matches!(err, RenderError::SvgRender(_)));
}

#[test]
fn copy_bytes_per_row_unpadding_and_png_roundtrip() {
    let width = 300u32;
    let height = 200u32;
    let padded_bpr = padded_bytes_per_row_rgba8(width);
    assert_eq!(padded_bpr, 1280); // 300 * 4 = 1200 -> aligned to 256 = 1280

    let mut padded = vec![0xEEu8; (padded_bpr as usize) * (height as usize)];
    for y in 0..height {
        let row_start = (y * padded_bpr) as usize;
        for x in 0..width {
            let px = row_start + (x as usize) * 4;
            padded[px] = (x & 0xFF) as u8;
            padded[px + 1] = (y & 0xFF) as u8;
            padded[px + 2] = 0x7A;
            padded[px + 3] = 0xFF;
        }
    }

    let unpadded = unpad_rgba_rows(&padded, width, height, padded_bpr);
    assert_eq!(unpadded.len(), (width * height * 4) as usize);

    let png_bytes = encode_rgba8_png(width, height, &unpadded).expect("encode PNG");
    let (dec_w, dec_h, dec_rgba) = decode_png_rgba8(&png_bytes);
    assert_eq!((dec_w, dec_h), (width, height));
    assert_eq!(dec_rgba, unpadded);
}

#[test]
fn headless_cad_and_pcb_snapshots_are_deterministic_and_non_empty() {
    let renderer = HeadlessRenderer::new().expect("headless wgpu adapter available");

    // 1. 3D CAD Snapshot with section plane, FEA scalar overlay, and red collision overlay
    let glb = build_box_glb(10.0, 4.0, 2.0);
    let scene = CadScene::from_glb_bytes(&glb).expect("GLB parses");
    let scalar_vals = (0..scene.meshes[0].positions.len())
        .map(|i| i as f32 * 12.5)
        .collect();
    let cad_cfg = CadSnapshotConfig {
        width: 300,
        height: 200,
        msaa_samples: 4,
        camera: None,
        options: CadRenderOptions {
            wireframe_overlay: true,
            show_bounding_box: true,
            show_cog_marker: true,
            section_plane: SectionPlane {
                enabled: true,
                axis: ClipAxis::X,
                normalized_offset: 0.65,
                flip: false,
            },
            background_rgba: [0.05, 0.06, 0.08, 1.0],
            ..CadRenderOptions::default()
        },
        collision_overlay: Some(CollisionOverlay {
            triangles: vec![[
                Point3::new(1.0, 1.0, 2.01),
                Point3::new(4.0, 1.0, 2.01),
                Point3::new(2.5, 3.0, 2.01),
            ]],
        }),
        scalar_overlay: Some(ScalarFieldOverlay {
            per_mesh_scalars: vec![scalar_vals],
            min_value: 0.0,
            max_value: 87.5,
            unit_label: "MPa".to_owned(),
            colormap: ColorMapKind::Turbo,
        }),
    };

    let png_cad_a = renderer
        .render_cad_snapshot(&scene, &cad_cfg)
        .expect("CAD snapshot A");
    let png_cad_b = renderer
        .render_cad_snapshot(&scene, &cad_cfg)
        .expect("CAD snapshot B");
    assert_eq!(png_cad_a, png_cad_b, "CAD snapshots must be deterministic");

    let (w, h, rgba) = decode_png_rgba8(&png_cad_a);
    assert_eq!((w, h), (300, 200));
    let non_bg = rgba
        .chunks_exact(4)
        .filter(|px| px[0] > 30 || px[1] > 30 || px[2] > 35)
        .count();
    assert!(non_bg > 500, "CAD render should draw shaded pixels (got {non_bg})");

    // 2. 2D PCB Snapshot with DRC error marker
    let board = PcbBoard::parse_kicad_pcb(SAMPLE_KICAD_PCB).expect("PCB parses");
    let pcb_cfg = PcbSnapshotConfig {
        width: 300,
        height: 200,
        msaa_samples: 4,
        visibility: PcbLayerVisibility::default(),
        markers: vec![PcbMarker {
            id: "drc-1".to_owned(),
            position_mm: [40.0, 25.0],
            severity: MarkerSeverity::Error,
            code: "clearance".to_owned(),
            message: "Trace clearance violation".to_owned(),
        }],
        background_rgba: [0.04, 0.05, 0.07, 1.0],
    };

    let png_pcb_a = renderer
        .render_pcb_snapshot(&board, &pcb_cfg)
        .expect("PCB snapshot A");
    let png_pcb_b = renderer
        .render_pcb_snapshot(&board, &pcb_cfg)
        .expect("PCB snapshot B");
    assert_eq!(png_pcb_a, png_pcb_b, "PCB snapshots must be deterministic");

    let (pw, ph, prgba) = decode_png_rgba8(&png_pcb_a);
    assert_eq!((pw, ph), (300, 200));
    let pcb_non_bg = prgba
        .chunks_exact(4)
        .filter(|px| px[0] > 30 || px[1] > 30 || px[2] > 35)
        .count();
    assert!(
        pcb_non_bg > 200,
        "PCB render should draw visible geometry (got {pcb_non_bg})"
    );
}
