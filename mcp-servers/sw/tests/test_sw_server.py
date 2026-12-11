"""End-to-end stdio JSON-RPC, ICD cross-ref, SVG, and scaffold tests for mcp-servers/sw."""

from __future__ import annotations

import copy
import json
import os
import subprocess
import sys
import zipfile
from pathlib import Path

from blake3 import blake3

SERVER_ROOT = Path(__file__).resolve().parent.parent


def _valid_icd() -> dict:
    return {
        "schema_version": "2.0",
        "icd_version": "1.0.0",
        "coordinate_frame": {
            "units": "mm",
            "enclosure_frame_description": "Origin at front-bottom-left outer corner",
            "pcb_local_frame_description": "Origin at PCB bottom-left corner",
            "up_axis": "+Z",
            "pcb_origin_in_enclosure_mm": [5.0, 5.0, 4.0],
            "pcb_rotation_deg": [0.0, 0.0, 0.0],
        },
        "thermal": {
            "estimated_power_w": 2.5,
            "max_ambient_temp_c": 45.0,
            "max_component_temp_c": 85.0,
            "cooling_strategy": "passive_convection",
            "notes": "Natural convection inside vented enclosure",
        },
        "mechanical": {
            "enclosure_outer_bbox_mm": {"min_mm": [0.0, 0.0, 0.0], "max_mm": [90.0, 60.0, 26.0]},
            "enclosure_cavity_mm": {"min_mm": [2.0, 2.0, 2.0], "max_mm": [88.0, 58.0, 24.0]},
            "wall_thickness_mm": 2.0,
            "min_clearance_mm": 1.0,
            "mounting_holes": [
                {
                    "id": "MH1",
                    "source_interface_id": "MIF-1",
                    "position_mm": [9.0, 9.0, 4.0],
                    "axis_normal": [0.0, 0.0, 1.0],
                    "diameter_mm": 3.2,
                    "thread_or_fastener": "M3",
                    "boss_height_mm": 4.0,
                    "keepout_radius_mm": 3.5,
                    "tolerance_mm": 0.25,
                }
            ],
            "connector_cutouts": [
                {
                    "id": "CUT-USB1",
                    "source_interface_id": "EIF-1",
                    "connector_id": "CONN-USB",
                    "face": "-X",
                    "center_mm": [0.0, 25.0, 7.0],
                    "size_mm": [10.0, 4.5],
                    "clearance_mm": 0.5,
                }
            ],
        },
        "pcb": {
            "board_id": "MAIN_CTRL_PCB",
            "thickness_mm": 1.6,
            "layer_count": 4,
            "outline_polygon_mm": [[0.0, 0.0], [70.0, 0.0], [70.0, 45.0], [0.0, 45.0]],
            "max_component_height_top_mm": 8.0,
            "max_component_height_bottom_mm": 1.5,
            "estimated_power_w": 2.5,
            "mounting_holes": [
                {
                    "id": "MH1",
                    "source_interface_id": "MIF-1",
                    "position_mm": [4.0, 4.0],
                    "diameter_mm": 3.2,
                    "keepout_radius_mm": 3.5,
                    "plated": False,
                    "tolerance_mm": 0.15,
                }
            ],
            "keepout_zones": [],
        },
        "electrical": {
            "power_rails": [
                {
                    "rail_id": "RAIL_3V3",
                    "source_interface_id": "EIF-1",
                    "net_name": "VCC_3V3",
                    "nominal_v": 3.3,
                    "tolerance_pct": 3.0,
                    "max_current_a": 1.5,
                    "max_ripple_mv": 30.0,
                    "source_subsystem": "power_reg",
                    "consumers": [
                        {"subsystem_id": "mcu", "typical_current_a": 0.25, "peak_current_a": 0.6}
                    ],
                }
            ],
            "connectors": [
                {
                    "connector_id": "CONN-USB",
                    "source_interface_id": "EIF-1",
                    "ref_des": "J1",
                    "part_type": "USB-C",
                    "footprint": "Connector_USB:USB_C_Receptacle",
                    "side": "top",
                    "position_mm": [2.0, 20.0],
                    "rotation_deg": 90.0,
                    "has_enclosure_cutout": True,
                    "pins": [
                        {"pin_number": "1", "signal_name": "VBUS", "net_name": "VBUS_5V", "direction": "power_in", "voltage_domain_v": 5.0},
                        {"pin_number": "2", "signal_name": "UART_TX", "net_name": "HOST_UART_TX", "direction": "output", "voltage_domain_v": 3.3},
                        {"pin_number": "3", "signal_name": "GND", "net_name": "GND", "direction": "gnd", "voltage_domain_v": 0.0},
                    ],
                }
            ],
        },
        "software": {
            "openapi_spec_ref": "api_spec.yaml",
            "comms_protocols": [
                {
                    "protocol_id": "host_uart",
                    "source_interface_id": "SIF-1",
                    "bus_type": "uart",
                    "scope": "external_connector",
                    "connector_id": "CONN-USB",
                    "signal_nets": ["HOST_UART_TX"],
                    "data_rate_bps": 115200,
                    "framing": "8N1",
                    "endpoints_or_messages": [
                        {"name": "telemetry", "direction": "tx", "rate_hz": 10.0, "payload_schema_ref": "#/components/schemas/Telemetry"}
                    ],
                },
                {
                    "protocol_id": "imu_spi",
                    "source_interface_id": None,
                    "bus_type": "spi",
                    "scope": "board_internal",
                    "connector_id": None,
                    "signal_nets": ["IMU_SCK", "IMU_MOSI"],
                    "data_rate_bps": 1000000,
                    "framing": "SPI_MODE0",
                    "endpoints_or_messages": [],
                },
            ],
        },
    }


OPENAPI_VALID = """openapi: 3.0.3
info:
  title: Device Telemetry API
  version: 1.0.0
paths:
  /health:
    get:
      responses:
        '200':
          description: OK
"""


def _rpc_session(requests: list[dict], extra_env: dict[str, str] | None = None) -> list[dict]:
    env = dict(os.environ)
    if extra_env:
        env.update(extra_env)
    payload = "\n".join(json.dumps(r) for r in requests) + "\n"
    proc = subprocess.run(
        [sys.executable, "-m", "vedix_mcp_sw.server"],
        cwd=str(SERVER_ROOT),
        env=env,
        input=payload,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc.returncode == 0, f"server crashed: {proc.stderr}"
    return [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]


def test_sw_validate_icd_render_dot_svg_and_generate_deterministic_scaffold(tmp_path: Path) -> None:
    staging_a = tmp_path / "staging_a"
    staging_b = tmp_path / "staging_b"
    icd = _valid_icd()

    resps = _rpc_session([
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "sw_check_health", "arguments": {}}},
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "sw_validate_icd_and_openapi",
                "arguments": {
                    "icd_json": icd,
                    "openapi_yaml": OPENAPI_VALID,
                    "staging_dir": str(staging_a),
                },
            },
        },
        {
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "sw_render_diagram_svg",
                "arguments": {
                    "source": 'digraph System { MCU -> IMU [label="SPI 1MHz"]; MCU -> USB [label="UART"]; }',
                    "format": "dot",
                    "logical_name": "sys_arch",
                    "staging_dir": str(staging_a),
                },
            },
        },
        {
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "sw_generate_scaffold",
                "arguments": {
                    "logical_name": "ctrl_fw",
                    "target_stack": "rust_embedded",
                    "sw_spec_json": {"summary": "Deterministic embedded controller", "modules": [{"name": "telemetry", "responsibility": "Stream UART frames"}]},
                    "icd_json": icd,
                    "openapi_yaml": OPENAPI_VALID,
                    "staging_dir": str(staging_a),
                },
            },
        },
        {
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "sw_generate_scaffold",
                "arguments": {
                    "logical_name": "ctrl_fw",
                    "target_stack": "rust_embedded",
                    "sw_spec_json": {"summary": "Deterministic embedded controller", "modules": [{"name": "telemetry", "responsibility": "Stream UART frames"}]},
                    "icd_json": icd,
                    "openapi_yaml": OPENAPI_VALID,
                    "staging_dir": str(staging_b),
                },
            },
        },
    ])

    health = resps[1]["result"]["structuredContent"]
    assert health["dot_available"] is True

    val_res = resps[2]["result"]
    assert val_res["isError"] is False, val_res
    assert val_res["structuredContent"]["icd_valid"] is True
    assert val_res["structuredContent"]["openapi_valid"] is True
    assert all(c["passed"] for c in val_res["structuredContent"]["cross_ref_checks"])

    svg_res = resps[3]["result"]
    assert svg_res["isError"] is False, svg_res
    svg_sc = svg_res["structuredContent"]
    assert svg_sc["sandbox_mode"] == "bwrap"
    assert svg_sc["has_foreign_object"] is False
    assert svg_sc["width_px"] > 10 and svg_sc["height_px"] > 10
    svg_art = svg_sc["artifacts"][0]
    assert svg_art["inline_utf8"] is not None
    assert "<foreignObject" not in svg_art["inline_utf8"]

    scf_a = resps[4]["result"]["structuredContent"]
    scf_b = resps[5]["result"]["structuredContent"]
    zip_a = [a for a in scf_a["artifacts"] if a["kind"] == "repo_scaffold_zip"][0]
    zip_b = [a for a in scf_b["artifacts"] if a["kind"] == "repo_scaffold_zip"][0]
    assert zip_a["inline_utf8"] is None
    assert zip_a["blake3_hex"] == zip_b["blake3_hex"]
    with zipfile.ZipFile(zip_a["staging_path"]) as zf:
        assert "Cargo.toml" in zf.namelist()
        assert "src/icd_bindings.rs" in zf.namelist()


def test_sw_cross_ref_failures_and_missing_mmdc(tmp_path: Path) -> None:
    staging_dir = tmp_path / "staging"

    # 1. Cavity fit failure (oversized PCB)
    bad_fit = _valid_icd()
    bad_fit["pcb"]["outline_polygon_mm"] = [[0, 0], [200, 0], [200, 45], [0, 45]]
    r1 = _rpc_session([{"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "sw_validate_icd_and_openapi", "arguments": {"icd_json": bad_fit, "staging_dir": str(staging_dir)}}}])[0]["result"]
    assert r1["isError"] is True and r1["structuredContent"]["error_code"] == "SCHEMA_VALIDATION_ERROR"

    # 2. Mounting hole mismatch
    bad_mh = _valid_icd()
    bad_mh["pcb"]["mounting_holes"][0]["position_mm"] = [25.0, 25.0]
    r2 = _rpc_session([{"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "sw_validate_icd_and_openapi", "arguments": {"icd_json": bad_mh, "staging_dir": str(staging_dir)}}}])[0]["result"]
    assert r2["isError"] is True and r2["structuredContent"]["error_code"] == "SCHEMA_VALIDATION_ERROR"

    # 3. Missing connector cutout
    bad_cut = _valid_icd()
    bad_cut["mechanical"]["connector_cutouts"] = []
    r3 = _rpc_session([{"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "sw_validate_icd_and_openapi", "arguments": {"icd_json": bad_cut, "staging_dir": str(staging_dir)}}}])[0]["result"]
    assert r3["isError"] is True and r3["structuredContent"]["error_code"] == "SCHEMA_VALIDATION_ERROR"

    # 4. Power rail over-budget
    bad_pwr = _valid_icd()
    bad_pwr["electrical"]["power_rails"][0]["consumers"][0]["peak_current_a"] = 2.0
    r4 = _rpc_session([{"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "sw_validate_icd_and_openapi", "arguments": {"icd_json": bad_pwr, "staging_dir": str(staging_dir)}}}])[0]["result"]
    assert r4["isError"] is True and r4["structuredContent"]["error_code"] == "SCHEMA_VALIDATION_ERROR"

    # 5. External connector protocol referencing non-existent connector
    bad_proto = _valid_icd()
    bad_proto["software"]["comms_protocols"][0]["connector_id"] = "NO_SUCH_CONN"
    r5 = _rpc_session([{"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "sw_validate_icd_and_openapi", "arguments": {"icd_json": bad_proto, "staging_dir": str(staging_dir)}}}])[0]["result"]
    assert r5["isError"] is True and r5["structuredContent"]["error_code"] == "SCHEMA_VALIDATION_ERROR"

    # 6. Missing mmdc -> TOOLCHAIN_MISSING (no fake Python layout fallback)
    r6 = _rpc_session(
        [{"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "sw_render_diagram_svg", "arguments": {"source": "graph TD; A-->B;", "format": "mermaid", "logical_name": "m", "staging_dir": str(staging_dir)}}}],
        extra_env={"VEDIX_MMDC_PATH": ""},
    )[0]["result"]
    assert r6["isError"] is True and r6["structuredContent"]["error_code"] == "TOOLCHAIN_MISSING"


def test_sw_rejects_foreign_object_svg() -> None:
    import pytest
    from vedix_mcp_common import ToolError
    from vedix_mcp_sw.diagram_svg import _validate_and_measure_svg

    bad_svg = '<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50"><foreignObject width="50" height="20"><div>hi</div></foreignObject></svg>'
    with pytest.raises(ToolError) as exc:
        _validate_and_measure_svg(bad_svg)
    assert exc.value.error_code == "SCHEMA_VALIDATION_ERROR"

