"""Unit tests for vedix-mcp-common."""

from __future__ import annotations

import os
import sys
from pathlib import Path

import pytest
from blake3 import blake3

from vedix_mcp_common import (
    INLINE_UTF8_MAX_BYTES,
    ErrorCode,
    StagedFileSpec,
    StdioMcpServer,
    ToolDefinition,
    ToolError,
    apply_overrides_to_source,
    extract_and_validate_params,
    make_success_result,
    run_in_sandbox,
    stage_artifacts,
)


def test_params_ast_dataclass_and_overrides() -> None:
    src = """from dataclasses import dataclass

@dataclass
class Params:
    length_mm: float = 80.0  # mm
    holes: int = 4
    chamfer: bool = True
    label: str = "main"

PARAMS = Params()
"""
    extracted = extract_and_validate_params(src)
    assert [p["name"] for p in extracted] == ["length_mm", "holes", "chamfer", "label"]
    assert extracted[0]["unit"] == "mm"
    assert extracted[1]["type"] == "int"
    assert extracted[2]["type"] == "bool"

    patched, updated = apply_overrides_to_source(src, {"length_mm": 95, "chamfer": False})
    assert "95.0" in patched
    assert updated[0]["value"] == 95.0
    assert updated[2]["value"] is False


def test_params_ast_rejects_missing_header_and_syntax_error() -> None:
    with pytest.raises(ToolError) as exc_missing:
        extract_and_validate_params("x = 1 + 2\n")
    assert exc_missing.value.error_code == ErrorCode.MISSING_PARAMS_HEADER

    with pytest.raises(ToolError) as exc_syntax:
        extract_and_validate_params("def broken(:\n    pass\n")
    assert exc_syntax.value.error_code == ErrorCode.SYNTAX_ERROR
    assert exc_syntax.value.line == 1


def test_staging_rejects_symlink_and_enforces_64kib_inline_cap(tmp_path: Path) -> None:
    out_dir = tmp_path / "out"
    staging_dir = tmp_path / "staging"
    out_dir.mkdir()
    staging_dir.mkdir()

    small_svg = "<svg xmlns='http://www.w3.org/2000/svg'></svg>"
    big_txt = "A" * (INLINE_UTF8_MAX_BYTES + 1)
    bin_blob = b"glTF\x02\x00\x00\x00" + b"\x00" * 16

    (out_dir / "small.svg").write_text(small_svg, encoding="utf-8")
    (out_dir / "big.txt").write_text(big_txt, encoding="utf-8")
    (out_dir / "model.glb").write_bytes(bin_blob)

    staged = stage_artifacts(
        job_out_dir=out_dir,
        staging_dir=staging_dir,
        specs=[
            StagedFileSpec("small.svg", "diagram_svg", "small.svg", "image/svg+xml", is_binary=False, allow_inline=True),
            StagedFileSpec("big.txt", "sw_spec", "big.txt", "text/plain", is_binary=False, allow_inline=True),
            StagedFileSpec("model.glb", "gltf", "model.glb", "model/gltf-binary", is_binary=True, allow_inline=True),
        ],
    )
    assert staged[0]["inline_utf8"] == small_svg
    assert staged[0]["blake3_hex"] == blake3(small_svg.encode("utf-8")).hexdigest()
    assert staged[1]["inline_utf8"] is None
    assert staged[2]["inline_utf8"] is None
    assert staged[2]["blake3_hex"] == blake3(bin_blob).hexdigest()

    # Symlink escape in /work/out must fail closed with SANDBOX_VIOLATION
    secret = tmp_path / "secret.txt"
    secret.write_text("top-secret", encoding="utf-8")
    (out_dir / "escape.svg").symlink_to(secret)
    with pytest.raises(ToolError) as exc_sym:
        stage_artifacts(
            job_out_dir=out_dir,
            staging_dir=staging_dir,
            specs=[StagedFileSpec("small.svg", "diagram_svg", "small.svg", "image/svg+xml", is_binary=False)],
        )
    assert exc_sym.value.error_code == ErrorCode.SANDBOX_VIOLATION


def test_stdio_jsonrpc_dispatch() -> None:
    srv = StdioMcpServer(
        server_name="test-srv",
        tools=[
            ToolDefinition(
                name="ping_tool",
                description="Echo",
                input_schema={"type": "object"},
                handler=lambda args: make_success_result({"ok": True, "echo": args.get("v")}),
            )
        ],
    )
    init_resp = srv.handle_message('{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}')
    assert init_resp is not None and init_resp["result"]["protocolVersion"] == "2024-11-05"
    call_resp = srv.handle_message(
        '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ping_tool","arguments":{"v":42}}}'
    )
    assert call_resp is not None and call_resp["result"]["structuredContent"]["echo"] == 42


def test_bwrap_sandbox_blocks_host_reads_outside_writes_and_network(tmp_path: Path) -> None:
    if sys.platform != "linux":
        pytest.skip("Linux bwrap test")
    job_tmp = tmp_path / "job"
    runner_dir = tmp_path / "runner"
    runner_dir.mkdir()
    venv_dir = Path(sys.prefix)
    host_tmp_probe = Path("/tmp/vedix_common_escape_probe.txt")
    if host_tmp_probe.exists():
        host_tmp_probe.unlink()
    (runner_dir / "probe.py").write_text(
        f"""import os, socket, sys
from pathlib import Path

# 1. Writing to read-only /usr outside /work must fail
try:
    Path("/usr/vedix_escape_test").write_text("nope")
    print("FAIL_WRITE_USR", file=sys.stderr)
    sys.exit(10)
except OSError:
    pass

# 1b. Writing to /tmp only hits sandbox tmpfs, never host /tmp
Path({str(host_tmp_probe)!r}).write_text("sandbox_only")

# 2. Real host home must not exist
if Path("/home/faiz/Projects/Vedix/CONTRACTS.md").exists():
    print("FAIL_HOST_VISIBLE", file=sys.stderr)
    sys.exit(11)

# 3. Network must be unshared
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.settimeout(0.5)
try:
    s.connect(("1.1.1.1", 80))
    print("FAIL_NETWORK", file=sys.stderr)
    sys.exit(12)
except OSError:
    pass

Path("/work/out/ok.txt").write_text("sandbox_ok")
""",
        encoding="utf-8",
    )

    res = run_in_sandbox(
        cmd_inside=["/opt/venv/bin/python", "/opt/runner/probe.py"],
        job_tmp=job_tmp,
        venv_dir=venv_dir,
        runner_dir=runner_dir,
        timeout_ms=10_000,
    )
    assert res.sandbox_mode == "bwrap"
    assert res.returncode == 0, res.stderr
    assert not host_tmp_probe.exists()
    assert (job_tmp / "out" / "ok.txt").read_text() == "sandbox_ok"
