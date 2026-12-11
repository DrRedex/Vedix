"""End-to-end stdio JSON-RPC, real kicad-cli, and sandbox tests for mcp-servers/eda."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import zipfile
from pathlib import Path

from blake3 import blake3

SERVER_ROOT = Path(__file__).resolve().parent.parent

VALID_PCB_SCRIPT = '''from dataclasses import dataclass

@dataclass
class Params:
    board_width_mm: float = 60.0  # mm
    board_height_mm: float = 40.0  # mm
    trace_width_mm: float = 0.25   # mm

PARAMS = Params()

def build(p: Params) -> dict:
    return {
        "board_name": "controller_rev1",
        "thickness_mm": 1.6,
        "layer_count": 2,
        "outline_polygon_mm": [
            [0.0, 0.0],
            [p.board_width_mm, 0.0],
            [p.board_width_mm, p.board_height_mm],
            [0.0, p.board_height_mm],
        ],
        "mounting_holes": [
            {"hole_id": "H1", "x_mm": 4.0, "y_mm": 4.0, "diameter_mm": 3.2},
            {"hole_id": "H2", "x_mm": p.board_width_mm - 4.0, "y_mm": 4.0, "diameter_mm": 3.2},
        ],
        "components": [
            {
                "ref_des": "J1",
                "value": "CONN_2P",
                "footprint": "Connector_PinHeader_2.54mm:PinHeader_1x02_P2.54mm_Vertical",
                "x_mm": 12.0,
                "y_mm": 20.0,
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
                "x_mm": 30.0,
                "y_mm": 20.0,
                "side": "top",
                "courtyard_size_mm": [3.0, 1.5],
                "pins": [
                    {"number": "1", "name": "~", "net": "VCC_3V3", "local_x_mm": -0.8, "local_y_mm": 0.0},
                    {"number": "2", "name": "~", "net": "GND", "local_x_mm": 0.8, "local_y_mm": 0.0},
                ],
            },
        ],
        "tracks": [
            {"start_mm": [12.0, 18.73], "end_mm": [29.2, 18.73], "width_mm": p.trace_width_mm, "layer": "F.Cu", "net": "VCC_3V3"},
            {"start_mm": [29.2, 18.73], "end_mm": [29.2, 20.0], "width_mm": p.trace_width_mm, "layer": "F.Cu", "net": "VCC_3V3"},
            {"start_mm": [12.0, 21.27], "end_mm": [30.8, 21.27], "width_mm": p.trace_width_mm, "layer": "F.Cu", "net": "GND"},
            {"start_mm": [30.8, 21.27], "end_mm": [30.8, 20.0], "width_mm": p.trace_width_mm, "layer": "F.Cu", "net": "GND"},
            {"start_mm": [20.0, 21.27], "end_mm": [20.0, 25.0], "width_mm": p.trace_width_mm, "layer": "F.Cu", "net": "GND"},
        ],
        "vias": [
            {"x_mm": 20.0, "y_mm": 25.0, "size_mm": 0.6, "drill_mm": 0.3, "net": "GND"},
        ],
        "silk_graphics": [
            {"kind": "text", "layer": "F.SilkS", "start_mm": [20.0, 8.0], "text": "VEDIX REV1"},
        ],
    }
'''


def _rpc_session(requests: list[dict], extra_env: dict[str, str] | None = None) -> list[dict]:
    env = dict(os.environ)
    if extra_env:
        env.update(extra_env)
    payload = "\n".join(json.dumps(r) for r in requests) + "\n"
    proc = subprocess.run(
        [sys.executable, "-m", "vedix_mcp_eda.server"],
        cwd=str(SERVER_ROOT),
        env=env,
        input=payload,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert proc.returncode == 0, f"server crashed: {proc.stderr}"
    return [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]


def test_eda_real_kicad_cli_compile_and_run_erc_drc(tmp_path: Path) -> None:
    staging_dir = tmp_path / "staging"
    resps = _rpc_session([
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "eda_check_health", "arguments": {}}},
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "eda_compile_board",
                "arguments": {
                    "source_code": VALID_PCB_SCRIPT,
                    "logical_name": "ctrl_pcb",
                    "staging_dir": str(staging_dir),
                    "parameter_overrides": {"board_width_mm": 70.0},
                    "run_erc_drc": True,
                    "export_fab": True,
                    "fail_on_drc_errors": True,
                },
            },
        },
    ])

    health = resps[1]["result"]["structuredContent"]
    assert health["kicad_cli_available"] is True

    comp = resps[2]["result"]
    assert comp["isError"] is False, comp
    sc = comp["structuredContent"]
    assert sc["sandbox_mode"] == "bwrap"
    assert sc["board_metadata"]["outline_bbox_mm"]["size"] == [70.0, 40.0]

    erc_drc = sc["erc_drc"]
    assert erc_drc["executed_with_kicad_cli"] is True
    assert erc_drc["passed"] is True
    assert erc_drc["erc_errors"] == 0
    assert erc_drc["drc_errors"] == 0
    assert erc_drc["unconnected_items"] == 0

    artifacts = {a["kind"]: a for a in sc["artifacts"]}
    assert set(artifacts) == {"kicad_sch", "kicad_pcb", "gerber_zip", "bom_csv", "pnp_csv", "erc_drc_json"}
    for kind, art in artifacts.items():
        p = Path(art["staging_path"])
        assert p.exists()
        raw = p.read_bytes()
        assert blake3(raw).hexdigest() == art["blake3_hex"]
        if kind == "gerber_zip":
            with zipfile.ZipFile(p) as zf:
                names = zf.namelist()
                assert any(n.endswith(".gbr") for n in names)
                assert any(n.endswith(".drl") for n in names)
        if kind == "bom_csv":
            txt = p.read_text()
            assert "R1" in txt and "10k" in txt
        if kind == "pnp_csv":
            txt = p.read_text()
            assert "R1" in txt and "J1" in txt

    # Verify standalone eda_run_erc_drc works on staged files
    check_staging = tmp_path / "chk_staging"
    chk = _rpc_session([{
        "jsonrpc": "2.0",
        "id": 10,
        "method": "tools/call",
        "params": {
            "name": "eda_run_erc_drc",
            "arguments": {
                "kicad_sch_path": artifacts["kicad_sch"]["staging_path"],
                "kicad_pcb_path": artifacts["kicad_pcb"]["staging_path"],
                "staging_dir": str(check_staging),
            },
        },
    }])[0]["result"]
    assert chk["isError"] is False, chk
    assert chk["structuredContent"]["erc_drc"]["executed_with_kicad_cli"] is True
    assert chk["structuredContent"]["erc_drc"]["passed"] is True


def test_eda_fail_on_drc_unconnected_and_missing_kicad_cli_no_fake_green(tmp_path: Path) -> None:
    staging_dir = tmp_path / "staging"
    # Remove tracks so pads remain unconnected -> kicad-cli DRC must catch unconnected items!
    unrouted_script = VALID_PCB_SCRIPT.replace('"tracks": [', '"tracks_unused": [')
    r_drc = _rpc_session([{
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "eda_compile_board",
            "arguments": {
                "source_code": unrouted_script,
                "logical_name": "unrouted",
                "staging_dir": str(staging_dir),
                "run_erc_drc": True,
                "export_fab": False,
                "fail_on_drc_errors": True,
            },
        },
    }])[0]["result"]
    assert r_drc["isError"] is True
    assert r_drc["structuredContent"]["error_code"] == "ERC_DRC_FAILED"

    # Missing kicad-cli must NEVER fake passing ERC/DRC
    r_missing = _rpc_session(
        [{
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": "eda_compile_board",
                "arguments": {
                    "source_code": VALID_PCB_SCRIPT,
                    "logical_name": "no_cli",
                    "staging_dir": str(staging_dir),
                    "run_erc_drc": True,
                    "export_fab": False,
                },
            },
        }],
        extra_env={"VEDIX_KICAD_CLI_PATH": ""},
    )[0]["result"]
    assert r_missing["isError"] is True
    assert r_missing["structuredContent"]["error_code"] == "TOOLCHAIN_MISSING"

    # Even with run_erc_drc=False and export_fab=False, missing kicad-cli cannot claim passed=True
    r_warn = _rpc_session(
        [{
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "eda_compile_board",
                "arguments": {
                    "source_code": VALID_PCB_SCRIPT,
                    "logical_name": "no_cli_warn",
                    "staging_dir": str(staging_dir),
                    "run_erc_drc": False,
                    "export_fab": False,
                },
            },
        }],
        extra_env={"VEDIX_KICAD_CLI_PATH": ""},
    )[0]["result"]
    assert r_warn["isError"] is False
    erc_drc = r_warn["structuredContent"]["erc_drc"]
    assert erc_drc["executed_with_kicad_cli"] is False
    assert erc_drc["passed"] is False
    assert erc_drc["violations"][0]["rule"] == "TOOLCHAIN_MISSING"


def test_eda_missing_params_and_sandbox_violations(tmp_path: Path) -> None:
    staging_dir = tmp_path / "staging"

    # Missing PARAMS
    r1 = _rpc_session([{
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "eda_compile_board",
            "arguments": {"source_code": "DESIGN = {}\n", "logical_name": "bad", "staging_dir": str(staging_dir)},
        },
    }])[0]["result"]
    assert r1["isError"] is True
    assert r1["structuredContent"]["error_code"] == "MISSING_PARAMS_HEADER"

    # Network attempt inside PcbScript blocked
    net_pcb = '''from dataclasses import dataclass
import socket

@dataclass
class Params:
    w: float = 40.0

PARAMS = Params()
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.settimeout(0.5)
s.connect(("1.1.1.1", 80))
DESIGN = {"outline_polygon_mm": [[0,0],[40,0],[40,30],[0,30]]}
'''
    r2 = _rpc_session([{
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {
            "name": "eda_compile_board",
            "arguments": {
                "source_code": net_pcb,
                "logical_name": "net",
                "staging_dir": str(staging_dir),
                "run_erc_drc": False,
                "export_fab": False,
            },
        },
    }])[0]["result"]
    assert r2["isError"] is True
    assert r2["structuredContent"]["error_code"] == "SANDBOX_VIOLATION"
