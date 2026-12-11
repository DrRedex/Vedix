"""End-to-end stdio JSON-RPC and sandbox tests for mcp-servers/cad."""

from __future__ import annotations

import json
import subprocess
import sys
import uuid
from pathlib import Path

from blake3 import blake3

SERVER_ROOT = Path(__file__).resolve().parent.parent

VALID_CAD_SCRIPT = '''from dataclasses import dataclass
import cadquery as cq

@dataclass
class Params:
    length_mm: float = 80.0  # mm
    width_mm: float = 50.0   # mm
    height_mm: float = 20.0  # mm
    wall_mm: float = 2.0     # mm

PARAMS = Params()

def build(p: Params) -> cq.Assembly:
    outer = cq.Workplane("XY").box(p.length_mm, p.width_mm, p.height_mm)
    cavity = (
        cq.Workplane("XY")
        .workplane(offset=p.wall_mm)
        .box(p.length_mm - 2 * p.wall_mm, p.width_mm - 2 * p.wall_mm, p.height_mm)
    )
    enclosure = outer.cut(cavity)
    assy = cq.Assembly()
    assy.add(enclosure, name="enclosure_body", color=cq.Color(0.25, 0.55, 0.85, 1.0))
    return assy

def build_interfaces(p: Params) -> list[dict]:
    return [
        {
            "name": "mount_fl",
            "kind": "mounting_hole",
            "position_mm": [-p.length_mm / 2 + 5.0, -p.width_mm / 2 + 5.0, 0.0],
            "normal": [0.0, 0.0, 1.0],
            "diameter_mm": 3.2,
        }
    ]
'''


def _rpc_session(requests: list[dict]) -> list[dict]:
    payload = "\n".join(json.dumps(r) for r in requests) + "\n"
    proc = subprocess.run(
        [sys.executable, "-m", "vedix_mcp_cad.server"],
        cwd=str(SERVER_ROOT),
        input=payload,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert proc.returncode == 0, f"server crashed: {proc.stderr}"
    return [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]


def test_cad_stdio_compile_happy_path_and_overrides(tmp_path: Path) -> None:
    staging_dir = tmp_path / "staging"
    resps = _rpc_session([
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "cad_check_health", "arguments": {}}},
        {
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "cad_extract_parameters",
                "arguments": {"source_code": VALID_CAD_SCRIPT},
            },
        },
        {
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "cad_compile_parametric",
                "arguments": {
                    "source_code": VALID_CAD_SCRIPT,
                    "logical_name": "test_enclosure",
                    "staging_dir": str(staging_dir),
                    "parameter_overrides": {"length_mm": 90.0},
                    "export_formats": ["step", "stl", "3mf", "glb"],
                },
            },
        },
    ])

    assert resps[0]["result"]["protocolVersion"] == "2024-11-05"
    tool_names = {t["name"] for t in resps[1]["result"]["tools"]}
    assert tool_names == {"cad_compile_parametric", "cad_extract_parameters", "cad_check_health"}

    health = resps[2]["result"]["structuredContent"]
    assert health["ok"] is True

    extracted = resps[3]["result"]["structuredContent"]
    assert extracted["has_params_header"] is True
    assert extracted["parameters"][0]["name"] == "length_mm"

    compile_res = resps[4]["result"]
    assert compile_res["isError"] is False, compile_res
    sc = compile_res["structuredContent"]
    assert sc["sandbox_mode"] == "bwrap"
    assert sc["parameters"][0]["value"] == 90.0
    geom = sc["geometry_metadata"]
    assert geom["is_watertight"] is True
    assert geom["solid_count"] >= 1
    assert geom["face_count"] >= 6
    assert geom["volume_mm3"] > 1000.0
    assert abs(geom["bounding_box_mm"]["size"][0] - 90.0) < 1e-3
    assert len(geom["named_interfaces"]) == 1

    artifacts = {a["kind"]: a for a in sc["artifacts"]}
    assert set(artifacts) == {"step", "stl", "three_mf", "gltf"}
    for kind, art in artifacts.items():
        assert art["inline_utf8"] is None
        p = Path(art["staging_path"])
        assert p.exists()
        raw = p.read_bytes()
        assert len(raw) == art["size_bytes"]
        assert blake3(raw).hexdigest() == art["blake3_hex"]
        if kind == "gltf":
            assert raw[:4] == b"glTF"


def test_cad_missing_params_and_kernel_error_and_sandbox_escapes(tmp_path: Path) -> None:
    staging_dir = tmp_path / "staging"

    # 1. Missing PARAMS header must not run script
    marker = tmp_path / "should_not_exist.txt"
    no_params_script = f"from pathlib import Path\nPath({str(marker)!r}).write_text('ran')\n"
    r1 = _rpc_session([{
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "cad_compile_parametric",
            "arguments": {"source_code": no_params_script, "logical_name": "bad", "staging_dir": str(staging_dir)},
        },
    }])[0]["result"]
    assert r1["isError"] is True
    assert r1["structuredContent"]["error_code"] == "MISSING_PARAMS_HEADER"
    assert not marker.exists()

    # 2. Write outside /work (/tmp host marker must remain absent)
    host_probe = Path(f"/tmp/vedix_cad_escape_{uuid.uuid4().hex}")
    write_outside_script = f'''from dataclasses import dataclass
from pathlib import Path
import cadquery as cq

@dataclass
class Params:
    s: float = 10.0

PARAMS = Params()
Path({str(host_probe)!r}).write_text("escaped")
result = cq.Workplane("XY").box(PARAMS.s, PARAMS.s, PARAMS.s)
'''
    _rpc_session([{
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {
            "name": "cad_compile_parametric",
            "arguments": {"source_code": write_outside_script, "logical_name": "w", "staging_dir": str(staging_dir), "export_formats": ["glb"]},
        },
    }])
    assert not host_probe.exists()

    # 3. Read host $HOME / workspace file blocked
    read_home_script = '''from dataclasses import dataclass
from pathlib import Path
import cadquery as cq

@dataclass
class Params:
    s: float = 10.0

PARAMS = Params()
data = Path("/home/faiz/Projects/Vedix/CONTRACTS.md").read_text()
result = cq.Workplane("XY").box(len(data), 10.0, 10.0)
'''
    r3 = _rpc_session([{
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {
            "name": "cad_compile_parametric",
            "arguments": {"source_code": read_home_script, "logical_name": "rh", "staging_dir": str(staging_dir), "export_formats": ["glb"]},
        },
    }])[0]["result"]
    assert r3["isError"] is True

    # 4. Network request blocked by --unshare-net
    net_script = '''from dataclasses import dataclass
import socket
import cadquery as cq

@dataclass
class Params:
    s: float = 10.0

PARAMS = Params()
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.settimeout(0.5)
s.connect(("1.1.1.1", 80))
result = cq.Workplane("XY").box(10.0, 10.0, 10.0)
'''
    r4 = _rpc_session([{
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {
            "name": "cad_compile_parametric",
            "arguments": {"source_code": net_script, "logical_name": "net", "staging_dir": str(staging_dir), "export_formats": ["glb"]},
        },
    }])[0]["result"]
    assert r4["isError"] is True
    assert r4["structuredContent"]["error_code"] == "SANDBOX_VIOLATION"

    # 5. Symlink escape in /work/out blocked by staging_dir copier
    symlink_script = '''from dataclasses import dataclass
import os
import cadquery as cq

@dataclass
class Params:
    s: float = 10.0

PARAMS = Params()
os.symlink("/etc/hosts", "/work/out/evil_link.glb")
result = cq.Workplane("XY").box(10.0, 10.0, 10.0)
'''
    r5 = _rpc_session([{
        "jsonrpc": "2.0", "id": 5, "method": "tools/call",
        "params": {
            "name": "cad_compile_parametric",
            "arguments": {"source_code": symlink_script, "logical_name": "sym", "staging_dir": str(staging_dir), "export_formats": ["glb"]},
        },
    }])[0]["result"]
    assert r5["isError"] is True
    assert r5["structuredContent"]["error_code"] == "SANDBOX_VIOLATION"

    # 6. Infinite loop hits TIMEOUT
    timeout_script = '''from dataclasses import dataclass
import time

@dataclass
class Params:
    s: float = 10.0

PARAMS = Params()
while True:
    time.sleep(0.1)
'''
    r6 = _rpc_session([{
        "jsonrpc": "2.0", "id": 6, "method": "tools/call",
        "params": {
            "name": "cad_compile_parametric",
            "arguments": {
                "source_code": timeout_script,
                "logical_name": "to",
                "staging_dir": str(staging_dir),
                "export_formats": ["glb"],
                "timeout_ms": 600,
            },
        },
    }])[0]["result"]
    assert r6["isError"] is True
    assert r6["structuredContent"]["error_code"] == "TIMEOUT"

    # 7. Invalid fillet triggers KERNEL_ERROR with repair hints
    bad_fillet = '''from dataclasses import dataclass
import cadquery as cq

@dataclass
class Params:
    s: float = 10.0

PARAMS = Params()
result = cq.Workplane("XY").box(10, 10, 10).edges().fillet(50.0)
'''
    r7 = _rpc_session([{
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": {
            "name": "cad_compile_parametric",
            "arguments": {"source_code": bad_fillet, "logical_name": "kf", "staging_dir": str(staging_dir), "export_formats": ["glb"]},
        },
    }])[0]["result"]
    assert r7["isError"] is True
    assert r7["structuredContent"]["error_code"] == "KERNEL_ERROR"
    assert len(r7["structuredContent"]["repair_hints"]) >= 1
