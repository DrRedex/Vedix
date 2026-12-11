"""Stdio MCP server for parametric CadQuery + OpenCASCADE compilation (`mcp-servers/cad`)."""

from __future__ import annotations

import json
import re
import shutil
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
    apply_overrides_to_source,
    detect_bwrap,
    extract_and_validate_params,
    make_success_result,
    run_in_sandbox,
    stage_artifacts,
)
from vedix_mcp_common.staging import validate_staging_dir

PACKAGE_ROOT = Path(__file__).resolve().parent
RUNNER_DIR = PACKAGE_ROOT / "runner"
SERVER_ROOT = PACKAGE_ROOT.parent.parent
VENV_DIR = SERVER_ROOT / ".venv"

FORMAT_SPECS = {
    "step": ("step", "step", "model/step", True),
    "stl": ("stl", "stl", "model/stl", True),
    "3mf": ("3mf", "three_mf", "model/3mf", True),
    "glb": ("glb", "gltf", "model/gltf-binary", True),
}

_SAFE_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$")


def _validate_logical_name(name: str) -> str:
    if not isinstance(name, str) or not _SAFE_NAME_RE.match(name) or ".." in name:
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message=f"Invalid logical_name `{name}`; must match [A-Za-z0-9][A-Za-z0-9_.-]{{0,63}}",
        )
    return name


def _handle_extract_parameters(args: dict[str, Any]) -> dict[str, Any]:
    source_code = args.get("source_code")
    if not isinstance(source_code, str) or not source_code.strip():
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message="`source_code` must be a non-empty Python script string",
        )
    params = extract_and_validate_params(source_code, check_safety=True)
    return make_success_result(
        {
            "ok": True,
            "has_params_header": True,
            "parameters": params,
        }
    )


def _handle_check_health(_args: dict[str, Any]) -> dict[str, Any]:
    import os
    import cadquery as cq

    try:
        from OCP import Standard_Version

        ocp_ver = str(Standard_Version.String_s())
    except Exception:
        ocp_ver = "unknown"

    bwrap_path = detect_bwrap()
    return make_success_result(
        {
            "ok": True,
            "cadquery_version": getattr(cq, "__version__", "unknown"),
            "ocp_version": ocp_ver,
            "bwrap_available": bwrap_path is not None,
            "bwrap_path": bwrap_path,
            "allow_unsandboxed_dev": os.environ.get("VEDIX_ALLOW_UNSANDBOXED_DEV") == "1",
            "supported_export_formats": ["step", "stl", "3mf", "glb"],
        }
    )


def _handle_compile_parametric(args: dict[str, Any]) -> dict[str, Any]:
    t0 = time.monotonic()
    source_code = args.get("source_code")
    if not isinstance(source_code, str) or not source_code.strip():
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message="`source_code` is required and must be non-empty",
        )
    engine = args.get("engine", "cadquery")
    if engine != "cadquery":
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message=f"Unsupported CAD engine `{engine}`; locked engine is `cadquery`",
        )

    logical_name = _validate_logical_name(args.get("logical_name", "cad_part"))
    staging_dir = validate_staging_dir(args.get("staging_dir", ""))
    overrides = args.get("parameter_overrides")
    if overrides is not None and not isinstance(overrides, dict):
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message="`parameter_overrides` must be an object or null",
        )

    export_formats = args.get("export_formats") or ["step", "stl", "3mf", "glb"]
    if not isinstance(export_formats, list) or not export_formats:
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message="`export_formats` must be a non-empty list of formats",
        )
    for fmt in export_formats:
        if fmt not in FORMAT_SPECS:
            raise ToolError(
                error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
                message=f"Unsupported export format `{fmt}`; allowed: {sorted(FORMAT_SPECS)}",
            )

    lin_defl = float(args.get("mesh_linear_deflection_mm", 0.1))
    ang_defl = float(args.get("mesh_angular_deflection_deg", 15.0))
    timeout_ms = int(args.get("timeout_ms", 45_000))

    patched_source, resolved_params = apply_overrides_to_source(source_code, overrides)

    job_tmp = Path(tempfile.mkdtemp(prefix="vedix_cad_job_"))
    try:
        in_dir = job_tmp / "in"
        out_dir = job_tmp / "out"
        in_dir.mkdir(parents=True, exist_ok=True)
        out_dir.mkdir(parents=True, exist_ok=True)

        (in_dir / "script.py").write_text(patched_source, encoding="utf-8")
        (in_dir / "job.json").write_text(
            json.dumps(
                {
                    "logical_name": logical_name,
                    "engine": engine,
                    "export_formats": export_formats,
                    "mesh_linear_deflection_mm": lin_defl,
                    "mesh_angular_deflection_deg": ang_defl,
                    "icd_json": args.get("icd_json"),
                }
            ),
            encoding="utf-8",
        )

        res = run_in_sandbox(
            cmd_inside=["/opt/venv/bin/python", "/opt/runner/exec_cad_job.py"],
            job_tmp=job_tmp,
            venv_dir=VENV_DIR,
            runner_dir=RUNNER_DIR,
            timeout_ms=timeout_ms,
            rlimit_as_bytes=8 * 1024**3,
            rlimit_cpu_sec=max(10, timeout_ms // 1000 + 5),
        )

        err_file = out_dir / "_cad_error.json"
        if err_file.exists() and not err_file.is_symlink():
            err_data = json.loads(err_file.read_text(encoding="utf-8"))
            raise ToolError(
                error_code=err_data.get("error_code", ErrorCode.KERNEL_ERROR),
                message=err_data.get("message", "CAD kernel execution failed"),
                line=err_data.get("line"),
                traceback=err_data.get("traceback", res.stderr),
                repair_hints=err_data.get("repair_hints", []),
                sandbox_mode=res.sandbox_mode,
            )

        if res.returncode != 0:
            raise ToolError(
                error_code=ErrorCode.KERNEL_ERROR,
                message=f"CAD runner exited with code {res.returncode}",
                traceback=res.stderr or res.stdout,
                repair_hints=["Inspect traceback for OpenCASCADE/CadQuery failure."],
                sandbox_mode=res.sandbox_mode,
            )

        meta_file = out_dir / "_cad_meta.json"
        if not meta_file.exists() or meta_file.is_symlink():
            raise ToolError(
                error_code=ErrorCode.KERNEL_ERROR,
                message="CAD runner did not produce geometry metadata",
                traceback=res.stderr or res.stdout,
                sandbox_mode=res.sandbox_mode,
            )
        cad_meta = json.loads(meta_file.read_text(encoding="utf-8"))

        specs: list[StagedFileSpec] = []
        for fmt in export_formats:
            ext, kind, mime, is_bin = FORMAT_SPECS[fmt]
            fname = f"{logical_name}.{ext}"
            specs.append(
                StagedFileSpec(
                    filename=fname,
                    kind=kind,
                    logical_name=fname,
                    mime_type=mime,
                    is_binary=is_bin,
                    allow_inline=False,
                    required=True,
                )
            )

        staged = stage_artifacts(
            job_out_dir=out_dir,
            staging_dir=staging_dir,
            specs=specs,
            sandbox_mode=res.sandbox_mode,
        )

        elapsed = int((time.monotonic() - t0) * 1000)
        return make_success_result(
            {
                "ok": True,
                "engine": engine,
                "sandbox_mode": res.sandbox_mode,
                "duration_ms": elapsed,
                "parameters": resolved_params,
                "geometry_metadata": cad_meta["geometry_metadata"],
                "artifacts": staged,
                "stdout": res.stdout,
                "stderr": res.stderr,
            }
        )
    finally:
        shutil.rmtree(job_tmp, ignore_errors=True)


def create_server() -> StdioMcpServer:
    return StdioMcpServer(
        server_name="vedix-mcp-cad",
        server_version="0.1.0",
        tools=[
            ToolDefinition(
                name="cad_compile_parametric",
                description="Compile a parametric CadQuery Python script inside a fail-closed bwrap sandbox into STEP, STL, 3MF, and single-binary GLB artifacts plus exact OpenCASCADE B-Rep metadata.",
                input_schema={
                    "type": "object",
                    "properties": {
                        "source_code": {"type": "string"},
                        "engine": {"type": "string", "enum": ["cadquery"], "default": "cadquery"},
                        "logical_name": {"type": "string"},
                        "staging_dir": {"type": "string"},
                        "parameter_overrides": {"type": ["object", "null"]},
                        "export_formats": {
                            "type": "array",
                            "items": {"type": "string", "enum": ["step", "stl", "3mf", "glb"]},
                        },
                        "mesh_linear_deflection_mm": {"type": "number", "default": 0.1},
                        "mesh_angular_deflection_deg": {"type": "number", "default": 15.0},
                        "icd_json": {"type": ["object", "null"]},
                        "timeout_ms": {"type": "integer", "default": 45000},
                    },
                    "required": ["source_code", "logical_name", "staging_dir"],
                },
                handler=_handle_compile_parametric,
            ),
            ToolDefinition(
                name="cad_extract_parameters",
                description="Static AST validation and extraction of typed top-of-file PARAMS header without executing code.",
                input_schema={
                    "type": "object",
                    "properties": {"source_code": {"type": "string"}},
                    "required": ["source_code"],
                },
                handler=_handle_extract_parameters,
            ),
            ToolDefinition(
                name="cad_check_health",
                description="Report CadQuery, OpenCASCADE, and bubblewrap sandbox readiness.",
                input_schema={"type": "object", "properties": {}},
                handler=_handle_check_health,
            ),
        ],
    )


def main() -> None:
    create_server().run_stdio()


if __name__ == "__main__":
    main()
