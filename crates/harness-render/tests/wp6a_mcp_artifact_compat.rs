//! WP6-A cross-domain compatibility test: invokes `mcp-servers/{cad,eda,sw}` over stdio JSON-RPC
//! and verifies real generated `.glb`, `.kicad_pcb`, and `.svg` artifacts against WP4 `harness-render`
//! loaders (`load_gltf_slice`, `parse_kicad_pcb`, `SvgViewport` + `resvg`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use harness_render::cad::loader::load_gltf_slice;
use harness_render::pcb::parser::parse_kicad_pcb;
use harness_render::{CadScene, PcbBoard, SvgViewport};
use resvg::{tiny_skia, usvg};

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is <repo>/crates/harness-render
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn call_mcp_server(server_dir: &Path, module: &str, request_json_line: &str) -> String {
    let python = server_dir.join(".venv/bin/python");
    assert!(
        python.exists(),
        "expected synced venv python at {}",
        python.display()
    );

    let mut child = Command::new(&python)
        .args(["-m", module])
        .current_dir(server_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn python MCP server");

    {
        let stdin = child.stdin.as_mut().expect("child stdin");
        stdin
            .write_all(request_json_line.as_bytes())
            .expect("write JSON-RPC line");
        stdin.write_all(b"\n").expect("write newline");
    }

    let output = child.wait_with_output().expect("wait for MCP server");
    assert!(
        output.status.success(),
        "MCP server `{module}` failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8 stdout")
}

#[test]
fn wp6a_mcp_outputs_load_cleanly_in_wp4_render_pipeline() {
    let root = repo_root();
    let base_tmp = std::env::temp_dir().join(format!("vedix_wp6a_rust_compat_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base_tmp);
    let cad_staging = base_tmp.join("cad");
    let eda_staging = base_tmp.join("eda");
    let sw_staging = base_tmp.join("sw");
    fs::create_dir_all(&cad_staging).unwrap();
    fs::create_dir_all(&eda_staging).unwrap();
    fs::create_dir_all(&sw_staging).unwrap();

    // 1. CAD: cad_compile_parametric -> .glb -> harness_render::cad::loader::load_gltf_slice
    let cad_src = r#"from dataclasses import dataclass
import cadquery as cq

@dataclass
class Params:
    length_mm: float = 84.0
    width_mm: float = 52.0
    height_mm: float = 22.0
    wall_mm: float = 2.0

PARAMS = Params()

def build(p: Params) -> cq.Assembly:
    outer = cq.Workplane("XY").box(p.length_mm, p.width_mm, p.height_mm)
    inner = cq.Workplane("XY").workplane(offset=p.wall_mm).box(
        p.length_mm - 2.0 * p.wall_mm,
        p.width_mm - 2.0 * p.wall_mm,
        p.height_mm,
    )
    assy = cq.Assembly()
    assy.add(outer.cut(inner), name="enclosure", color=cq.Color(0.3, 0.6, 0.85, 1.0))
    return assy
"#;
    let cad_req = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"cad_compile_parametric","arguments":{{"source_code":"{}","logical_name":"wp6a_enclosure","staging_dir":"{}","export_formats":["glb"]}}}}}}"#,
        json_escape(cad_src),
        json_escape(&cad_staging.to_string_lossy()),
    );
    let cad_resp = call_mcp_server(&root.join("mcp-servers/cad"), "vedix_mcp_cad.server", &cad_req);
    if cad_resp.contains(r#""error_code":"SANDBOX_VIOLATION""#)
        && cad_resp.contains("Creating new namespace failed")
    {
        panic!(
            "bwrap user namespaces unavailable in current environment; run cargo test outside nested sandbox: {cad_resp}"
        );
    }
    assert!(
        cad_resp.contains(r#""isError":false"#),
        "CAD compile failed: {cad_resp}"
    );
    assert!(
        cad_resp.contains(r#""sandbox_mode":"bwrap""#),
        "CAD must run inside bwrap: {cad_resp}"
    );

    let glb_bytes = fs::read(cad_staging.join("wp6a_enclosure.glb")).expect("read staged .glb");
    assert_eq!(&glb_bytes[..4], b"glTF");
    let scene_loaded = load_gltf_slice(&glb_bytes).expect("load_gltf_slice parses CAD GLB");
    let scene_from_api = CadScene::from_glb_bytes(&glb_bytes).expect("CadScene::from_glb_bytes");
    assert!(!scene_loaded.meshes.is_empty());
    assert!((scene_loaded.total_volume - scene_from_api.total_volume).abs() < 1e-3);
    assert!(scene_loaded.total_volume > 10_000.0);
    let bbox_size = scene_loaded.bounds.max - scene_loaded.bounds.min;
    assert!((bbox_size.x - 84.0).abs() < 0.25, "x size={}", bbox_size.x);
    assert!((bbox_size.y - 52.0).abs() < 0.25, "y size={}", bbox_size.y);
    assert!((bbox_size.z - 22.0).abs() < 0.25, "z size={}", bbox_size.z);

    // 2. EDA: eda_compile_board -> real kicad-cli ERC/DRC -> harness_render::pcb::parser::parse_kicad_pcb
    let eda_src = r#"from dataclasses import dataclass

@dataclass
class Params:
    board_width_mm: float = 70.0
    board_height_mm: float = 44.0

PARAMS = Params()

def build(p: Params) -> dict:
    return {
        "board_name": "wp6a_board",
        "thickness_mm": 1.6,
        "layer_count": 2,
        "outline_polygon_mm": [
            [0.0, 0.0],
            [p.board_width_mm, 0.0],
            [p.board_width_mm, p.board_height_mm],
            [0.0, p.board_height_mm],
        ],
        "mounting_holes": [
            {"hole_id": "MH1", "x_mm": 4.0, "y_mm": 4.0, "diameter_mm": 3.2},
            {"hole_id": "MH2", "x_mm": p.board_width_mm - 4.0, "y_mm": 4.0, "diameter_mm": 3.2},
        ],
        "components": [
            {
                "ref_des": "J1",
                "value": "PWR_CONN",
                "footprint": "Connector_PinHeader_2.54mm:PinHeader_1x02_P2.54mm_Vertical",
                "x_mm": 12.0,
                "y_mm": 22.0,
                "side": "top",
                "is_connector": True,
                "courtyard_size_mm": [4.0, 6.0],
                "pins": [
                    {"number": "1", "name": "VCC", "net": "VCC_3V3", "electrical_type": "power_out", "local_x_mm": 0.0, "local_y_mm": -1.27, "pad_type": "thru_hole", "pad_shape": "circle", "pad_size_mm": [1.7, 1.7], "drill_mm": 1.0},
                    {"number": "2", "name": "GND", "net": "GND", "electrical_type": "power_out", "local_x_mm": 0.0, "local_y_mm": 1.27, "pad_type": "thru_hole", "pad_shape": "circle", "pad_size_mm": [1.7, 1.7], "drill_mm": 1.0},
                ],
            },
            {
                "ref_des": "R1",
                "value": "10k",
                "footprint": "Resistor_SMD:R_0603_1608Metric",
                "x_mm": 32.0,
                "y_mm": 22.0,
                "side": "top",
                "courtyard_size_mm": [3.0, 1.5],
                "pins": [
                    {"number": "1", "name": "~", "net": "VCC_3V3", "local_x_mm": -0.8, "local_y_mm": 0.0},
                    {"number": "2", "name": "~", "net": "GND", "local_x_mm": 0.8, "local_y_mm": 0.0},
                ],
            },
        ],
        "tracks": [
            {"start_mm": [12.0, 20.73], "end_mm": [31.2, 20.73], "width_mm": 0.25, "layer": "F.Cu", "net": "VCC_3V3"},
            {"start_mm": [31.2, 20.73], "end_mm": [31.2, 22.0], "width_mm": 0.25, "layer": "F.Cu", "net": "VCC_3V3"},
            {"start_mm": [12.0, 23.27], "end_mm": [32.8, 23.27], "width_mm": 0.25, "layer": "F.Cu", "net": "GND"},
            {"start_mm": [32.8, 23.27], "end_mm": [32.8, 22.0], "width_mm": 0.25, "layer": "F.Cu", "net": "GND"},
            {"start_mm": [22.0, 23.27], "end_mm": [22.0, 28.0], "width_mm": 0.25, "layer": "F.Cu", "net": "GND"},
        ],
        "vias": [
            {"x_mm": 22.0, "y_mm": 28.0, "size_mm": 0.6, "drill_mm": 0.3, "net": "GND"},
        ],
        "silk_graphics": [
            {"kind": "text", "layer": "F.SilkS", "start_mm": [20.0, 8.0], "text": "WP6A PCB"},
        ],
    }
"#;
    let eda_req = format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"eda_compile_board","arguments":{{"source_code":"{}","logical_name":"wp6a_pcb","staging_dir":"{}","run_erc_drc":true,"export_fab":true,"fail_on_drc_errors":true}}}}}}"#,
        json_escape(eda_src),
        json_escape(&eda_staging.to_string_lossy()),
    );
    let eda_resp = call_mcp_server(&root.join("mcp-servers/eda"), "vedix_mcp_eda.server", &eda_req);
    assert!(
        eda_resp.contains(r#""isError":false"#),
        "EDA compile failed: {eda_resp}"
    );
    assert!(
        eda_resp.contains(r#""executed_with_kicad_cli":true"#),
        "Real kicad-cli must execute: {eda_resp}"
    );
    assert!(
        eda_resp.contains(r#""passed":true"#),
        "Real kicad-cli ERC/DRC must pass: {eda_resp}"
    );

    let pcb_src = fs::read_to_string(eda_staging.join("wp6a_pcb.kicad_pcb")).expect("read .kicad_pcb");
    let board = parse_kicad_pcb(&pcb_src).expect("WP4 parse_kicad_pcb");
    let board_api = PcbBoard::parse_kicad_pcb(&pcb_src).expect("PcbBoard::parse_kicad_pcb");
    assert_eq!(board.tracks.len(), 5);
    assert_eq!(board.vias.len(), 1);
    assert!(board.pads.len() >= 6);
    assert!(board_api.nets.values().any(|n| n == "VCC_3V3"));
    assert!(board_api.nets.values().any(|n| n == "GND"));

    // 3. SW: sw_render_diagram_svg -> pure SVG -> WP4 SvgViewport + resvg rasterization
    let dot_src = r#"digraph Arch { MCU -> IMU [label="SPI"]; MCU -> USB [label="UART"]; }"#;
    let sw_req = format!(
        r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"sw_render_diagram_svg","arguments":{{"source":"{}","format":"dot","logical_name":"wp6a_arch","staging_dir":"{}"}}}}}}"#,
        json_escape(dot_src),
        json_escape(&sw_staging.to_string_lossy()),
    );
    let sw_resp = call_mcp_server(&root.join("mcp-servers/sw"), "vedix_mcp_sw.server", &sw_req);
    assert!(
        sw_resp.contains(r#""isError":false"#),
        "SW SVG render failed: {sw_resp}"
    );
    assert!(sw_resp.contains(r#""has_foreign_object":false"#));

    let svg_bytes = fs::read(sw_staging.join("wp6a_arch.svg")).expect("read staged .svg");
    let mut svg_vp = SvgViewport::new();
    svg_vp
        .load_svg(&svg_bytes)
        .expect("WP4 SvgViewport::load_svg parses SVG");

    let mut opt = usvg::Options::default();
    opt.fontdb_mut().load_system_fonts();
    let tree = usvg::Tree::from_data(&svg_bytes, &opt).expect("usvg parse");
    let sz = tree.size();
    let w = (sz.width().ceil() as u32).max(16);
    let h = (sz.height().ceil() as u32).max(16);
    let mut pixmap = tiny_skia::Pixmap::new(w, h).expect("pixmap");
    resvg::render(&tree, tiny_skia::Transform::identity(), &mut pixmap.as_mut());
    assert!(
        pixmap.data().chunks_exact(4).any(|px| px[3] > 0),
        "resvg rendered non-empty SVG pixels"
    );

    let _ = fs::remove_dir_all(&base_tmp);
}
