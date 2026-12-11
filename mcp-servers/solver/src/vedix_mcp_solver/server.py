"""Stdio MCP JSON-RPC server for Tier 2 dedicated solvers (`mcp-servers/solver`)."""

from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

from vedix_mcp_common import (
    ErrorCode,
    StagedFileSpec,
    StdioMcpServer,
    ToolDefinition,
    ToolError,
    detect_bwrap,
    make_success_result,
    stage_artifacts,
)
from vedix_mcp_common.staging import validate_staging_dir

from .adapters import (
    CalculiXAdapter,
    NgspiceAdapter,
    OpenFoamAdapter,
    SolverAdapter,
)
from .spec import SolverSpecV1

BACKEND_ADAPTERS = {
    "calculix_structural": CalculiXAdapter,
    "calculix_thermal": CalculiXAdapter,
    "ngspice_transient": NgspiceAdapter,
    "openfoam_cfd": OpenFoamAdapter,
}


def get_adapter(backend: str) -> SolverAdapter:
    adapter_cls = BACKEND_ADAPTERS.get(backend)
    if adapter_cls is None:
        raise ToolError(
            error_code=ErrorCode.INVALID_SPEC,
            message=f"Unsupported solver backend `{backend}`",
        )
    return adapter_cls()


def _emit_stderr(line: str) -> None:
    print(line, file=sys.stderr, flush=True)


def _safe_input_path(staging_dir: Path, relative_name: str) -> Path:
    candidate = Path(relative_name)
    if candidate.is_absolute() or ".." in candidate.parts or "\\" in relative_name:
        raise ToolError(
            error_code=ErrorCode.SANDBOX_VIOLATION,
            message=f"Unsafe staged input path `{relative_name}`",
        )
    src = staging_dir / candidate
    if src.is_symlink():
        raise ToolError(
            error_code=ErrorCode.SANDBOX_VIOLATION,
            message=f"Symlink rejected for staged input `{relative_name}`",
            sandbox_mode="none",
        )
    resolved_parent = src.resolve(strict=False).parent
    if resolved_parent != staging_dir and staging_dir not in resolved_parent.parents:
        raise ToolError(
            error_code=ErrorCode.SANDBOX_VIOLATION,
            message=f"Staged input `{relative_name}` escapes the staging directory",
            sandbox_mode="none",
        )
    return src


def _copy_inputs(spec: dict[str, Any], staging_dir: Path, in_dir: Path) -> None:
    """Copies referenced staging inputs into the isolated temp work dir.

    Missing inputs are tolerated here so adapters can return their precise
    `TOOLCHAIN_MISSING` / `INVALID_SPEC` diagnosis before touching the filesystem.
    """
    in_dir.mkdir(parents=True, exist_ok=True)
    geometry = spec.get("geometry") or {}
    for key in ("step_file", "glb_file"):
        name = geometry.get(key)
        if not name:
            continue
        src = _safe_input_path(staging_dir, name)
        if src.exists():
            if not src.is_file():
                raise ToolError(
                    error_code=ErrorCode.INVALID_SPEC,
                    message=f"Staged geometry `{name}` is not a regular file",
                )
            shutil.copyfile(src, in_dir / name)

    electrical = spec.get("electrical") or {}
    netlist_name = electrical.get("netlist_file")
    if netlist_name:
        src = _safe_input_path(staging_dir, netlist_name)
        if src.exists():
            if not src.is_file():
                raise ToolError(
                    error_code=ErrorCode.INVALID_SPEC,
                    message=f"Staged netlist `{netlist_name}` is not a regular file",
                )
            shutil.copyfile(src, in_dir / netlist_name)

    cfd = spec.get("cfd") or {}
    case_name = cfd.get("case_dir")
    if case_name:
        src = _safe_input_path(staging_dir, case_name)
        if src.exists():
            if src.is_symlink() or not src.is_dir():
                raise ToolError(
                    error_code=ErrorCode.INVALID_SPEC,
                    message=f"Staged OpenFOAM case `{case_name}` is not a directory",
                )
            # Preserve in-case symlinks instead of dereferencing them into $HOME/staging.
            shutil.copytree(src, in_dir / case_name, symlinks=True)


def _handle_check_health(_args: dict[str, Any]) -> dict[str, Any]:
    calculix = CalculiXAdapter().check_health()
    ngspice = NgspiceAdapter().check_health()
    openfoam = OpenFoamAdapter().check_health()
    bwrap_path = detect_bwrap()
    versions: dict[str, str] = {}
    for source in (calculix, ngspice, openfoam):
        versions.update(source.get("versions", {}))
    return make_success_result(
        {
            "ok": True,
            "gmsh_available": calculix["gmsh_available"],
            "ccx_available": calculix["ccx_available"],
            "ngspice_available": ngspice["ngspice_available"],
            "openfoam_available": openfoam["openfoam_available"],
            "bwrap_available": bwrap_path is not None,
            "bwrap_path": bwrap_path,
            "allow_unsandboxed_dev": os.environ.get("VEDIX_ALLOW_UNSANDBOXED_DEV") == "1",
            "versions": versions,
        }
    )


def _handle_run_simulation(args: dict[str, Any]) -> dict[str, Any]:
    t0 = time.monotonic()
    raw_spec = args.get("spec")
    if raw_spec is None:
        raw_spec = {key: value for key, value in args.items() if key != "staging_dir"}
    spec = SolverSpecV1.from_dict(raw_spec).to_dict()
    staging_dir = validate_staging_dir(args.get("staging_dir", ""))
    adapter = get_adapter(spec["backend"])

    job_tmp = Path(tempfile.mkdtemp(prefix="vedix_solver_job_"))
    try:
        in_dir = job_tmp / "in"
        out_dir = job_tmp / "out"
        in_dir.mkdir(parents=True, exist_ok=True)
        out_dir.mkdir(parents=True, exist_ok=True)
        _copy_inputs(spec, staging_dir, in_dir)

        outcome = adapter.run(spec, job_tmp, staging_dir, _emit_stderr)

        (out_dir / "solver_spec.json").write_text(
            json.dumps(spec, indent=2, sort_keys=True), encoding="utf-8"
        )
        (out_dir / "solver.log").write_text(outcome.log_text, encoding="utf-8")
        core_artifacts = stage_artifacts(
            job_out_dir=out_dir,
            staging_dir=staging_dir,
            specs=[
                StagedFileSpec(
                    filename="solver_spec.json",
                    kind="solver_spec",
                    logical_name="solver_spec.json",
                    mime_type="application/json",
                    is_binary=False,
                    allow_inline=True,
                    required=True,
                ),
                StagedFileSpec(
                    filename="solver.log",
                    kind="solver_log",
                    logical_name="solver.log",
                    mime_type="text/plain",
                    is_binary=False,
                    allow_inline=True,
                    required=True,
                ),
            ],
            sandbox_mode=outcome.sandbox_mode,
        )
        duration_ms = int((time.monotonic() - t0) * 1000)
        return make_success_result(
            {
                "ok": True,
                "backend": spec["backend"],
                "sandbox_mode": outcome.sandbox_mode,
                "duration_ms": duration_ms,
                "converged": bool(outcome.converged),
                "summary_metrics_si": outcome.summary_metrics_si,
                "scalar_field": outcome.scalar_field,
                "artifacts": [*core_artifacts, *outcome.artifacts],
            }
        )
    finally:
        # Unconditional cleanup: zero temp dirs survive success, validation failure, or a
        # solver raising mid-run.
        shutil.rmtree(job_tmp, ignore_errors=True)


def create_server() -> StdioMcpServer:
    return StdioMcpServer(
        server_name="solver",
        tools=[
            ToolDefinition(
                name="solver_check_health",
                description="Probe Gmsh/CalculiX/ngspice/OpenFOAM and bubblewrap availability.",
                input_schema={"type": "object", "properties": {}, "additionalProperties": False},
                handler=_handle_check_health,
            ),
            ToolDefinition(
                name="solver_run_simulation",
                description=(
                    "Validate a strict-SI SolverSpecV1 and run a Tier 2 structural, thermal, "
                    "transient-circuit, or CFD simulation in a fail-closed sandbox."
                ),
                input_schema={
                    "type": "object",
                    "properties": {
                        "spec": {"type": "object"},
                        "staging_dir": {"type": "string"},
                    },
                    "required": ["staging_dir"],
                    "additionalProperties": True,
                },
                handler=_handle_run_simulation,
            ),
        ],
    )


def main() -> None:
    create_server().run_stdio()


if __name__ == "__main__":
    main()
