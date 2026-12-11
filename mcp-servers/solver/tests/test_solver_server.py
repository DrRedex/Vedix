"""Adversarial tests for `vedix-mcp-solver` and the shared sandbox guardrails."""

from __future__ import annotations

import json
import math
import os
import shutil
import struct
import subprocess
import sys
import time
from pathlib import Path

import pytest

import vedix_mcp_common.sandbox as sandbox_module
from vedix_mcp_common import ErrorCode, StagedFileSpec, ToolError, run_in_sandbox
from vedix_mcp_solver import server
from vedix_mcp_solver.adapters.base import AdapterOutcome, stage_outputs
from vedix_mcp_solver.adapters.calculix import CalculiXAdapter, build_bc_node_sets
from vedix_mcp_solver.adapters.ngspice import NgspiceAdapter
from vedix_mcp_solver.adapters.openfoam import OpenFoamAdapter
from vedix_mcp_solver.frd import parse_frd_text
from vedix_mcp_solver.scalar_mapper import map_nodal_scalars_to_glb, parse_glb_positions
from vedix_mcp_solver.spec import SolverSpecV1


def _limits(**overrides) -> dict:
    limits = {
        "max_threads": 2,
        "niceness": 0,
        "max_memory_mib": 256,
        "timeout_ms": 5000,
    }
    limits.update(overrides)
    return limits


def _structural_spec() -> dict:
    return {
        "schema_version": "1.0",
        "backend": "calculix_structural",
        "geometry_unit": "mm",
        "geometry": {"step_file": "part.step", "glb_file": "part.glb"},
        "material": {
            "name": "steel",
            "youngs_modulus_pa": 200.0e9,
            "poisson_ratio": 0.3,
            "density_kg_m3": 7850.0,
            "yield_strength_pa": 250.0e6,
        },
        "structural": {
            "fixed_box_min_m": [-1.0, -1.0, -1.0],
            "fixed_box_max_m": [0.0, 10.0, 10.0],
            "load_box_min_m": [9.0, -1.0, -1.0],
            "load_box_max_m": [10.0, 10.0, 10.0],
            "force_n": [0.0, 0.0, -100.0],
        },
        "output": {
            "field_name": "von_mises_stress",
            "unit_label": "Pa",
            "colormap": "viridis",
            "scalar_kind": "von_mises_stress_pa",
        },
        "limits": _limits(),
    }


def _ngspice_spec() -> dict:
    return {
        "schema_version": "1.0",
        "backend": "ngspice_transient",
        "geometry_unit": "m",
        "electrical": {
            "netlist_file": "rc.cir",
            "step_s": 1.0e-6,
            "stop_s": 1.0e-3,
            "probe_nodes": ["v(out)"],
        },
        "limits": _limits(),
    }


def _openfoam_spec() -> dict:
    return {
        "schema_version": "1.0",
        "backend": "openfoam_cfd",
        "geometry_unit": "m",
        "limits": _limits(),
    }


def _expect_invalid_spec(spec: dict) -> None:
    with pytest.raises(ToolError) as exc:
        SolverSpecV1.from_dict(spec)
    assert exc.value.error_code == ErrorCode.INVALID_SPEC, exc.value.message


def test_spec_rejects_unknown_fields_and_invalid_si_values() -> None:
    base = _structural_spec()
    SolverSpecV1.from_dict(base)  # sanity: baseline is valid

    unknown = _structural_spec()
    unknown["unexpected_field"] = 1
    _expect_invalid_spec(unknown)

    negative_modulus = _structural_spec()
    negative_modulus["material"]["youngs_modulus_pa"] = -1.0
    _expect_invalid_spec(negative_modulus)

    nan_density = _structural_spec()
    nan_density["material"]["density_kg_m3"] = float("nan")
    _expect_invalid_spec(nan_density)

    inf_force = _structural_spec()
    inf_force["structural"]["force_n"] = [0.0, 0.0, float("inf")]
    _expect_invalid_spec(inf_force)

    bad_unit = _structural_spec()
    bad_unit["geometry_unit"] = "cm"
    _expect_invalid_spec(bad_unit)

    bad_niceness = _structural_spec()
    bad_niceness["limits"]["niceness"] = 25
    _expect_invalid_spec(bad_niceness)

    zero_threads = _structural_spec()
    zero_threads["limits"]["max_threads"] = 0
    _expect_invalid_spec(zero_threads)

    zero_memory = _structural_spec()
    zero_memory["limits"]["max_memory_mib"] = 0
    _expect_invalid_spec(zero_memory)

    bad_backend = _structural_spec()
    bad_backend["backend"] = "ansys"
    _expect_invalid_spec(bad_backend)

    unknown_nested = _structural_spec()
    unknown_nested["material"]["mystery_constant"] = 1.0
    _expect_invalid_spec(unknown_nested)


def test_frd_fixed_width_parser_handles_touching_negative_floats_and_von_mises() -> None:
    def node_record(node_id: int, x: float, y: float, z: float) -> str:
        return " -1" + f"{node_id:10d}" + f"{x:12.5E}{y:12.5E}{z:12.5E}"

    def result_record(node_id: int, values: list[float]) -> str:
        return " -1" + f"{node_id:10d}" + "".join(f"{value:12.5E}" for value in values)

    text = "\n".join(
        [
            "    1C",
            "    2C                             N O D E S",
            node_record(1, 0.0, 0.0, 0.0),
            node_record(2, 1.0, 0.0, 0.0),
            " -3",
            "    3C",
            " -4  STRESS      6    1",
            " -5  SXX         1    4    1    0",
            # Touching negative floats: -1.00000E+07-2.00000E+07
            result_record(1, [-1.0e7, -2.0e7, 3.0e7, 0.0, 0.0, 0.0]),
            " -3",
            " -4  DISP        4    1",
            " -5  D1          1    2    1    0",
            result_record(2, [1.0, -2.0, 2.0]),
            " -3",
            " -4  NDTEMP      1    1",
            " -5  T           1    1    1    0",
            result_record(1, [350.0]),
            " -3",
            "",
        ]
    )
    results = parse_frd_text(text)
    assert results.node_coordinates_m[1] == (0.0, 0.0, 0.0)
    assert results.node_coordinates_m[2] == (1.0, 0.0, 0.0)

    sxx, syy, szz = -1.0e7, -2.0e7, 3.0e7
    expected_von_mises = math.sqrt(
        0.5 * ((sxx - syy) ** 2 + (syy - szz) ** 2 + (szz - sxx) ** 2)
    )
    assert abs(results.von_mises_pa[1] - expected_von_mises) <= 1.0e-3
    assert abs(results.displacement_m[2] - 3.0) <= 1.0e-12
    assert results.temperature_k[1] == 350.0


def _build_glb(two_translated_triangles: bool = True) -> bytes:
    # Two triangle meshes; the second node carries a +1000 mm translation.
    positions0 = [(0.0, 0.0, 0.0), (10.0, 0.0, 0.0), (0.0, 10.0, 0.0)]
    positions1 = [(0.0, 0.0, 0.0), (20.0, 0.0, 0.0), (0.0, 20.0, 0.0)]
    indices = [0, 1, 2]

    pos0 = b"".join(struct.pack("<3f", *point) for point in positions0)
    idx0 = b"".join(struct.pack("<H", index) for index in indices)
    pos1 = b"".join(struct.pack("<3f", *point) for point in positions1)
    idx1 = b"".join(struct.pack("<H", index) for index in indices)

    def pad4(data: bytes) -> bytes:
        return data + b"\x00" * ((4 - len(data) % 4) % 4)

    chunks = []
    offsets = {}
    cursor = 0
    for name, data in (
        ("pos0", pos0),
        ("idx0", idx0),
        ("pos1", pos1),
        ("idx1", idx1),
    ):
        offsets[name] = cursor
        padded = pad4(data)
        chunks.append(padded)
        cursor += len(padded)
    binary = b"".join(chunks)

    document = {
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0, 1]}],
        "nodes": [
            {"mesh": 0, "name": "base"},
            {"mesh": 1, "name": "translated", "translation": [1000.0, 0.0, 0.0]},
        ],
        "meshes": [
            {"primitives": [{"attributes": {"POSITION": 0}, "indices": 1, "mode": 4}]},
            {"primitives": [{"attributes": {"POSITION": 2}, "indices": 3, "mode": 4}]},
        ],
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"},
            {"bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR"},
            {"bufferView": 2, "componentType": 5126, "count": 3, "type": "VEC3"},
            {"bufferView": 3, "componentType": 5123, "count": 3, "type": "SCALAR"},
        ],
        "bufferViews": [
            {"buffer": 0, "byteOffset": offsets["pos0"], "byteLength": len(pos0)},
            {"buffer": 0, "byteOffset": offsets["idx0"], "byteLength": len(idx0)},
            {"buffer": 0, "byteOffset": offsets["pos1"], "byteLength": len(pos1)},
            {"buffer": 0, "byteOffset": offsets["idx1"], "byteLength": len(idx1)},
        ],
        "buffers": [{"byteLength": len(binary)}],
    }
    json_bytes = json.dumps(document, separators=(",", ":")).encode("utf-8")
    json_chunk = pad4(json_bytes)
    bin_chunk = pad4(binary)
    total = 12 + 8 + len(json_chunk) + 8 + len(bin_chunk)
    header = struct.pack("<4sII", b"glTF", 2, total)
    json_header = struct.pack("<II", len(json_chunk), 0x4E4F534A)
    bin_header = struct.pack("<II", len(bin_chunk), 0x004E4942)
    glb = header + json_header + json_chunk + bin_header + bin_chunk
    assert len(glb) == total
    if not two_translated_triangles:
        raise AssertionError("helper is intentionally fixed to the two-mesh scene")
    return glb


def test_scalar_mapper_glb_mm_to_si_m_exact_vertex_counts_and_rejects_nan() -> None:
    glb = _build_glb()
    positions = parse_glb_positions(glb, "mm")
    assert len(positions) == 2
    assert [len(mesh) for mesh in positions] == [3, 3]
    # The second node's +1000 mm translation becomes +1.0 m.
    assert positions[1][0] == pytest.approx((1.0, 0.0, 0.0), abs=1e-6)
    assert positions[1][1] == pytest.approx((1.02, 0.0, 0.0), abs=1e-6)

    nodal_scalars = [
        {"coordinates_m": [0.0, 0.0, 0.0], "value": 10.0},
        {"coordinates_m": [0.01, 0.0, 0.0], "value": 20.0},
        {"coordinates_m": [0.0, 0.01, 0.0], "value": 30.0},
        {"coordinates_m": [1.0, 0.0, 0.0], "value": 40.0},
        {"coordinates_m": [1.02, 0.0, 0.0], "value": 50.0},
        {"coordinates_m": [1.0, 0.02, 0.0], "value": 60.0},
    ]
    field = map_nodal_scalars_to_glb(
        glb,
        geometry_unit="mm",
        nodal_scalars=nodal_scalars,
        unit_label="Pa",
        colormap="inferno",
        field_name="von_mises_stress",
    )
    assert len(field["per_mesh_scalars"]) == 2
    assert [len(mesh) for mesh in field["per_mesh_scalars"]] == [3, 3]
    assert field["per_mesh_scalars"][0] == [10.0, 20.0, 30.0]
    assert field["per_mesh_scalars"][1] == [40.0, 50.0, 60.0]
    assert field["min_value"] == 10.0
    assert field["max_value"] == 60.0
    assert field["unit_label"] == "Pa"
    assert field["colormap"] == "Inferno"
    assert field["field_name"] == "von_mises_stress"

    bad_nodes = list(nodal_scalars)
    bad_nodes[2] = {"coordinates_m": [0.0, 0.01, 0.0], "value": float("nan")}
    with pytest.raises(ToolError) as exc:
        map_nodal_scalars_to_glb(glb, geometry_unit="mm", nodal_scalars=bad_nodes)
    assert exc.value.error_code == ErrorCode.INVALID_SPEC

    with pytest.raises(ToolError) as exc:
        parse_glb_positions(b"not a glb", "mm")
    assert exc.value.error_code == ErrorCode.INVALID_SPEC


def test_zero_node_bc_fails_closed_as_invalid_spec() -> None:
    spec = SolverSpecV1.from_dict(_structural_spec()).to_dict()
    nodes = {1: (0.0, 0.0, 0.0), 2: (0.01, 0.0, 0.0)}
    spec["structural"]["fixed_box_min_m"] = [10.0, 10.0, 10.0]
    spec["structural"]["fixed_box_max_m"] = [11.0, 11.0, 11.0]

    with pytest.raises(ToolError) as exc:
        build_bc_node_sets(nodes, spec)
    assert exc.value.error_code == ErrorCode.INVALID_SPEC
    assert "0 mesh nodes" in exc.value.message

    # The guard fires before any solver subprocess could be started.
    import vedix_mcp_solver.adapters.calculix as calculix_module

    called = {"value": False}

    def _must_not_run(*args, **kwargs):
        called["value"] = True
        raise AssertionError("ccx must not be invoked when a BC node set is empty")

    original = calculix_module.run_sandboxed
    calculix_module.run_sandboxed = _must_not_run  # type: ignore[assignment]
    try:
        with pytest.raises(ToolError):
            build_bc_node_sets(nodes, spec)
    finally:
        calculix_module.run_sandboxed = original  # type: ignore[assignment]
    assert called["value"] is False


def test_missing_binary_returns_toolchain_missing_never_fake_green(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    real_which = shutil.which

    def fake_which(name: str, *args, **kwargs):
        if name in {"gmsh", "ccx", "ngspice", "simpleFoam", "icoFoam"}:
            return None
        return real_which(name, *args, **kwargs)

    monkeypatch.setattr(shutil, "which", fake_which)

    staging_dir = tmp_path / "staging"
    cases = [
        ("calculix_structural", _structural_spec()),
        ("ngspice_transient", _ngspice_spec()),
        ("openfoam_cfd", _openfoam_spec()),
    ]
    for backend, spec in cases:
        response = server.create_server().handle_message(
            json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "solver_run_simulation",
                        "arguments": {"spec": spec, "staging_dir": str(staging_dir)},
                    },
                }
            )
        )
        assert response is not None
        result = response["result"]
        payload = result["structuredContent"]
        assert result["isError"] is True
        assert payload["ok"] is False, backend
        assert payload["error_code"] == ErrorCode.TOOLCHAIN_MISSING, backend
        assert payload["code"] == ErrorCode.TOOLCHAIN_MISSING, backend


def _run_sandbox_dev(
    monkeypatch: pytest.MonkeyPatch,
    *,
    script: Path,
    runner_dir: Path,
    job_tmp: Path,
    timeout_ms: int,
    max_memory_mib: int | None,
    on_stderr_line,
):
    monkeypatch.setenv("VEDIX_ALLOW_UNSANDBOXED_DEV", "1")
    monkeypatch.setattr(sandbox_module, "detect_bwrap", lambda: None)
    return run_in_sandbox(
        cmd_inside=[sys.executable, str(script)],
        job_tmp=job_tmp,
        venv_dir=Path(sys.prefix),
        runner_dir=runner_dir,
        timeout_ms=timeout_ms,
        max_memory_mib=max_memory_mib,
        on_stderr_line=on_stderr_line,
    )


def _wait_pid_gone(pid: int, timeout_sec: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout_sec
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        time.sleep(0.05)
    return False


def test_process_group_members_walk_descendants_even_when_root_is_a_member() -> None:
    child = subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(30)"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        members = sandbox_module._process_group_members(os.getpgrp(), os.getpid())
        assert os.getpid() in members
        assert child.pid in members
    finally:
        child.terminate()
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait(timeout=5)


def test_sandbox_streams_stderr_live_and_kills_process_group_on_timeout(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    runner_dir = tmp_path / "runner"
    runner_dir.mkdir()
    script = runner_dir / "spawn_grandchild.py"
    script.write_text(
        "\n".join(
            [
                "import os",
                "import sys",
                "import time",
                'print(f"PARENT:{os.getpid()}", file=sys.stderr, flush=True)',
                'print("live-one", file=sys.stderr, flush=True)',
                "time.sleep(0.25)",
                'print("live-two", file=sys.stderr, flush=True)',
                "child = os.fork()",
                "if child == 0:",
                "    time.sleep(60)",
                "    os._exit(0)",
                'print(f"CHILD:{child}", file=sys.stderr, flush=True)',
                "time.sleep(60)",
                "",
            ]
        ),
        encoding="utf-8",
    )
    observed: list[tuple[float, str]] = []

    def callback(line: str) -> None:
        observed.append((time.monotonic(), line))

    with pytest.raises(ToolError) as exc:
        _run_sandbox_dev(
            monkeypatch,
            script=script,
            runner_dir=runner_dir,
            job_tmp=tmp_path / "job",
            timeout_ms=1500,
            max_memory_mib=None,
            on_stderr_line=callback,
        )
    error_time = time.monotonic()
    assert exc.value.error_code == ErrorCode.TIMEOUT

    lines = [line for _, line in observed]
    assert "live-one" in lines
    assert "live-two" in lines
    assert any(line.startswith("PARENT:") for line in lines)
    assert any(line.startswith("CHILD:") for line in lines)
    assert observed[0][0] < error_time
    # The live stderr line arrived before the blocking sleep was killed.
    assert observed[0][0] < observed[-1][0]

    parent_pid = int(next(line for line in lines if line.startswith("PARENT:")).split(":", 1)[1])
    child_pid = int(next(line for line in lines if line.startswith("CHILD:")).split(":", 1)[1])
    assert _wait_pid_gone(parent_pid)
    assert _wait_pid_gone(child_pid)


def test_sandbox_kills_process_group_on_rss_limit_exceeded(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    runner_dir = tmp_path / "runner"
    runner_dir.mkdir()
    script = runner_dir / "huge_rss.py"
    script.write_text(
        "\n".join(
            [
                "import os",
                "import sys",
                "import time",
                'buf = bytearray(64 * 1024 * 1024)',
                "for index in range(0, len(buf), 4096):",
                "    buf[index] = 1",
                'print(f"PARENT:{os.getpid()}", file=sys.stderr, flush=True)',
                "child = os.fork()",
                "if child == 0:",
                "    time.sleep(60)",
                "    os._exit(0)",
                'print(f"CHILD:{child}", file=sys.stderr, flush=True)',
                "time.sleep(60)",
                "",
            ]
        ),
        encoding="utf-8",
    )
    observed: list[str] = []

    with pytest.raises(ToolError) as exc:
        _run_sandbox_dev(
            monkeypatch,
            script=script,
            runner_dir=runner_dir,
            job_tmp=tmp_path / "job",
            timeout_ms=20_000,
            max_memory_mib=32,
            on_stderr_line=observed.append,
        )
    assert exc.value.error_code == ErrorCode.MEMORY_LIMIT_EXCEEDED

    parent_pid = int(next(line for line in observed if line.startswith("PARENT:")).split(":", 1)[1])
    child_pid = int(next(line for line in observed if line.startswith("CHILD:")).split(":", 1)[1])
    assert _wait_pid_gone(parent_pid)
    assert _wait_pid_gone(child_pid)


def test_temp_workdir_cleaned_on_failure_and_openfoam_adapter_contract(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    # Health tool works and never fakes availability.
    health = server._handle_check_health({})["structuredContent"]
    for key in (
        "ok",
        "gmsh_available",
        "ccx_available",
        "ngspice_available",
        "openfoam_available",
        "bwrap_available",
        "versions",
    ):
        assert key in health
    assert health["ok"] is True

    original_health = OpenFoamAdapter().check_health()
    assert "simpleFoam_available" in original_health
    assert "icoFoam_available" in original_health
    assert "openfoam_available" in original_health

    real_which = shutil.which

    def no_openfoam(name: str, *args, **kwargs):
        if name in {"simpleFoam", "icoFoam"}:
            return None
        return real_which(name, *args, **kwargs)

    monkeypatch.setattr(shutil, "which", no_openfoam)
    with pytest.raises(ToolError) as exc:
        OpenFoamAdapter().run(
            SolverSpecV1.from_dict(_openfoam_spec()).to_dict(),
            tmp_path / "work-missing",
            tmp_path / "staging-missing",
            lambda _line: None,
        )
    assert exc.value.error_code == ErrorCode.TOOLCHAIN_MISSING

    def openfoam_present(name: str, *args, **kwargs):
        if name == "simpleFoam":
            return "/usr/bin/simpleFoam"
        if name == "icoFoam":
            return None
        return real_which(name, *args, **kwargs)

    monkeypatch.setattr(shutil, "which", openfoam_present)
    with pytest.raises(ToolError) as exc:
        OpenFoamAdapter().run(
            SolverSpecV1.from_dict(_openfoam_spec()).to_dict(),
            tmp_path / "work-unconfigured",
            tmp_path / "staging-unconfigured",
            lambda _line: None,
        )
    assert exc.value.error_code == ErrorCode.NOT_IMPLEMENTED_BACKEND

    # Temp work dir must be removed even when the adapter raises mid-run.
    created: dict[str, Path] = {}
    real_mkdtemp = server.tempfile.mkdtemp

    def recording_mkdtemp(*args, **kwargs):
        path = real_mkdtemp(*args, **kwargs)
        created["path"] = Path(path)
        return path

    class FailingAdapter:
        name = "failing"

        def check_health(self):
            return {}

        def run(self, spec, work_dir, staging_dir, emit_stderr) -> AdapterOutcome:
            assert Path(work_dir).exists()
            raise ToolError(error_code=ErrorCode.KERNEL_ERROR, message="synthetic adapter failure")

    monkeypatch.setattr(server.tempfile, "mkdtemp", recording_mkdtemp)
    monkeypatch.setattr(server, "get_adapter", lambda backend: FailingAdapter())

    with pytest.raises(ToolError) as exc:
        server._handle_run_simulation(
            {
                "spec": _openfoam_spec(),
                "staging_dir": str(tmp_path / "staging-failing"),
            }
        )
    assert exc.value.error_code == ErrorCode.KERNEL_ERROR
    assert "path" in created
    assert not created["path"].exists()


def test_server_success_stages_spec_log_scalar_field_and_cleans_tempdir(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    staging_dir = tmp_path / "staging"
    staging_dir.mkdir()
    (staging_dir / "part.step").write_text("solid part\n", encoding="utf-8")
    (staging_dir / "part.glb").write_bytes(b"glb-placeholder")

    scalar_field = {
        "per_mesh_scalars": [[1.0, 2.0, 3.0]],
        "min_value": 1.0,
        "max_value": 3.0,
        "unit_label": "Pa",
        "colormap": "Viridis",
        "field_name": "von_mises_stress",
    }
    created: dict[str, Path] = {}
    real_mkdtemp = server.tempfile.mkdtemp

    def recording_mkdtemp(*args, **kwargs):
        path = real_mkdtemp(*args, **kwargs)
        created["path"] = Path(path)
        return path

    class SuccessAdapter:
        name = "calculix"

        def check_health(self):
            return {}

        def run(self, spec, work_dir, adapter_staging_dir, emit_stderr) -> AdapterOutcome:
            work_dir = Path(work_dir)
            adapter_staging_dir = Path(adapter_staging_dir)
            assert (work_dir / "in" / "part.step").is_file()
            assert (work_dir / "in" / "part.glb").is_file()
            emit_stderr("[fake] running")
            (work_dir / "out" / "scalar_field.json").write_text(
                json.dumps(scalar_field), encoding="utf-8"
            )
            artifacts = stage_outputs(
                work_dir,
                adapter_staging_dir,
                [
                    StagedFileSpec(
                        filename="scalar_field.json",
                        kind="scalar_field",
                        logical_name="scalar_field.json",
                        mime_type="application/json",
                        is_binary=False,
                        allow_inline=False,
                        required=True,
                    )
                ],
                sandbox_mode="bwrap",
            )
            return AdapterOutcome(
                converged=True,
                summary_metrics_si={"max_von_mises_stress_pa": 3.0, "node_count": 1},
                log_text="[fake] done\n",
                sandbox_mode="bwrap",
                scalar_field=scalar_field,
                artifacts=artifacts,
            )

    monkeypatch.setattr(server.tempfile, "mkdtemp", recording_mkdtemp)
    monkeypatch.setattr(server, "get_adapter", lambda backend: SuccessAdapter())

    result = server._handle_run_simulation(
        {"spec": _structural_spec(), "staging_dir": str(staging_dir)}
    )
    payload = result["structuredContent"]
    assert result["isError"] is False
    assert payload["ok"] is True
    assert payload["backend"] == "calculix_structural"
    assert payload["sandbox_mode"] == "bwrap"
    assert payload["converged"] is True
    assert isinstance(payload["duration_ms"], int)
    assert payload["summary_metrics_si"]["max_von_mises_stress_pa"] == 3.0
    assert payload["scalar_field"] == scalar_field

    artifact_names = {artifact["filename"] for artifact in payload["artifacts"]}
    assert artifact_names == {"solver_spec.json", "solver.log", "scalar_field.json"}
    for name in artifact_names:
        assert (staging_dir / name).is_file()
        assert (staging_dir / name).stat().st_size > 0

    staged_spec = json.loads(
        (staging_dir / "solver_spec.json").read_text(encoding="utf-8")
    )
    assert staged_spec["backend"] == "calculix_structural"
    assert staged_spec["limits"]["max_memory_mib"] == 256
    assert (staging_dir / "solver.log").read_text(encoding="utf-8") == "[fake] done\n"

    assert "path" in created
    assert not created["path"].exists()


@pytest.mark.skipif(
    shutil.which("gmsh") is None or shutil.which("ccx") is None,
    reason="gmsh and CalculiX ccx are not installed",
)
def test_live_gmsh_ccx_cantilever(tmp_path: Path) -> None:
    runner = tmp_path / "runner"
    runner.mkdir()
    geo = runner / "cantilever.geo"
    geo.write_text(
        "\n".join(
            [
                'SetFactory("OpenCASCADE");',
                "Box(1) = {0, 0, 0, 20, 5, 5};",
                "Mesh.CharacteristicLengthMax = 5;",
                "",
            ]
        ),
        encoding="utf-8",
    )
    staging = tmp_path / "staging"
    staging.mkdir()
    step_path = staging / "cantilever.step"
    export = subprocess.run(
        [shutil.which("gmsh"), str(geo), "-0", "-format", "step", "-o", str(step_path)],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    if export.returncode != 0 or not step_path.exists():
        pytest.skip(f"gmsh STEP export unavailable: {export.stderr}")

    spec = _structural_spec()
    spec["geometry"] = {"step_file": "cantilever.step", "glb_file": None}
    # `geometry_unit` is mm, so the 20x5x5 geometry becomes 0.020x0.005x0.005 m.
    spec["structural"]["fixed_box_min_m"] = [-0.001, -0.001, -0.001]
    spec["structural"]["fixed_box_max_m"] = [0.001, 0.006, 0.006]
    spec["structural"]["load_box_min_m"] = [0.019, -0.001, -0.001]
    spec["structural"]["load_box_max_m"] = [0.021, 0.006, 0.006]
    outcome = CalculiXAdapter().run(
        SolverSpecV1.from_dict(spec).to_dict(), tmp_path / "work", staging, lambda _line: None
    )
    assert outcome.converged
    assert outcome.summary_metrics_si["max_von_mises_stress_pa"] > 0.0


@pytest.mark.skipif(shutil.which("ngspice") is None, reason="ngspice is not installed")
def test_live_ngspice_rc_transient(tmp_path: Path) -> None:
    staging = tmp_path / "staging"
    staging.mkdir()
    (staging / "rc.cir").write_text(
        "\n".join(
            [
                "* RC transient",
                "V1 in 0 PULSE(0 5 0 1u 1u 10m 20m)",
                "R1 in out 1k",
                "C1 out 0 1u",
                ".end",
                "",
            ]
        ),
        encoding="utf-8",
    )
    outcome = NgspiceAdapter().run(
        SolverSpecV1.from_dict(_ngspice_spec()).to_dict(),
        tmp_path / "work",
        staging,
        lambda _line: None,
    )
    assert outcome.converged
    assert outcome.summary_metrics_si["v_max_v"] > 0.0
