"""Stdio MCP server for parametric KiCad S-expression + kicad-cli verification (`mcp-servers/eda`)."""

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
    make_success_result,
    run_in_sandbox,
    stage_artifacts,
)
from vedix_mcp_common.staging import validate_staging_dir

from .kicad_cli import (
    detect_kicad_cli,
    get_kicad_cli_version,
    run_kicad_cli_checks_and_exports,
)

PACKAGE_ROOT = Path(__file__).resolve().parent
RUNNER_DIR = PACKAGE_ROOT / "runner"
SERVER_ROOT = PACKAGE_ROOT.parent.parent
VENV_DIR = SERVER_ROOT / ".venv"

_SAFE_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$")


def _validate_logical_name(name: str) -> str:
    if not isinstance(name, str) or not _SAFE_NAME_RE.match(name) or ".." in name:
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message=f"Invalid logical_name `{name}`",
        )
    return name


def _handle_check_health(_args: dict[str, Any]) -> dict[str, Any]:
    import os

    cli = detect_kicad_cli()
    ver = get_kicad_cli_version(cli)
    bwrap_path = detect_bwrap()
    return make_success_result(
        {
            "ok": True,
            "kicad_cli_available": cli is not None,
            "kicad_cli_path": cli,
            "kicad_cli_version": ver,
            "bwrap_available": bwrap_path is not None,
            "bwrap_path": bwrap_path,
            "allow_unsandboxed_dev": os.environ.get("VEDIX_ALLOW_UNSANDBOXED_DEV") == "1",
        }
    )


def _raise_if_erc_drc_failed(erc_drc: dict[str, Any], sandbox_mode: str) -> None:
    diags = [
        {
            "severity": v["severity"],
            "code": v["rule"],
            "message": f"[{v['domain'].upper()}] {v['message']}",
            "location": f"{v['position_mm']} mm" if v.get("position_mm") else None,
        }
        for v in erc_drc.get("violations", [])
        if v.get("severity") == "error"
    ]
    raise ToolError(
        error_code=ErrorCode.ERC_DRC_FAILED,
        message=(
            f"ERC/DRC failed: {erc_drc['erc_errors']} ERC error(s), "
            f"{erc_drc['drc_errors']} DRC error(s), "
            f"{erc_drc['unconnected_items']} unconnected item(s)"
        ),
        diagnostics=diags,
        repair_hints=[
            "Connect all pad nets via routed copper tracks/vias and eliminate track clearance/unconnected-item DRC errors."
        ],
        sandbox_mode=sandbox_mode,
    )


def _handle_compile_board(args: dict[str, Any]) -> dict[str, Any]:
    t0 = time.monotonic()
    source_code = args.get("source_code")
    if not isinstance(source_code, str) or not source_code.strip():
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message="`source_code` is required and must be non-empty",
        )
    source_format = args.get("source_format", "py_kicad")
    if source_format != "py_kicad":
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message=f"Unsupported source_format `{source_format}`; locked format is `py_kicad`",
        )

    logical_name = _validate_logical_name(args.get("logical_name", "pcb_board"))
    staging_dir = validate_staging_dir(args.get("staging_dir", ""))
    overrides = args.get("parameter_overrides")
    if overrides is not None and not isinstance(overrides, dict):
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message="`parameter_overrides` must be an object or null",
        )

    run_erc_drc = bool(args.get("run_erc_drc", True))
    export_fab = bool(args.get("export_fab", True))
    fail_on_drc_errors = bool(args.get("fail_on_drc_errors", False))
    timeout_ms = int(args.get("timeout_ms", 60_000))

    patched_source, resolved_params = apply_overrides_to_source(source_code, overrides)

    job_tmp = Path(tempfile.mkdtemp(prefix="vedix_eda_job_"))
    try:
        in_dir = job_tmp / "in"
        out_dir = job_tmp / "out"
        in_dir.mkdir(parents=True, exist_ok=True)
        out_dir.mkdir(parents=True, exist_ok=True)

        (in_dir / "script.py").write_text(patched_source, encoding="utf-8")
        (in_dir / "job.json").write_text(
            json.dumps({"logical_name": logical_name, "icd_json": args.get("icd_json")}),
            encoding="utf-8",
        )

        res = run_in_sandbox(
            cmd_inside=["/opt/venv/bin/python", "/opt/runner/exec_eda_job.py"],
            job_tmp=job_tmp,
            venv_dir=VENV_DIR,
            runner_dir=RUNNER_DIR,
            timeout_ms=timeout_ms,
            rlimit_as_bytes=2 * 1024**3,
            rlimit_cpu_sec=max(10, timeout_ms // 1000 + 5),
        )

        err_file = out_dir / "_eda_error.json"
        if err_file.exists() and not err_file.is_symlink():
            err_data = json.loads(err_file.read_text(encoding="utf-8"))
            raise ToolError(
                error_code=err_data.get("error_code", ErrorCode.KERNEL_ERROR),
                message=err_data.get("message", "PCB script execution failed"),
                line=err_data.get("line"),
                traceback=err_data.get("traceback", res.stderr),
                repair_hints=err_data.get("repair_hints", []),
                sandbox_mode=res.sandbox_mode,
            )

        if res.returncode != 0:
            raise ToolError(
                error_code=ErrorCode.KERNEL_ERROR,
                message=f"EDA runner exited with code {res.returncode}",
                traceback=res.stderr or res.stdout,
                sandbox_mode=res.sandbox_mode,
            )

        meta_file = out_dir / "_board_meta.json"
        if not meta_file.exists() or meta_file.is_symlink():
            raise ToolError(
                error_code=ErrorCode.KERNEL_ERROR,
                message="EDA runner produced no board metadata",
                traceback=res.stderr or res.stdout,
                sandbox_mode=res.sandbox_mode,
            )
        board_meta = json.loads(meta_file.read_text(encoding="utf-8"))["board_metadata"]

        erc_drc, cli_ver, cli_sb_mode = run_kicad_cli_checks_and_exports(
            job_tmp=job_tmp,
            venv_dir=VENV_DIR,
            runner_dir=RUNNER_DIR,
            logical_name=logical_name,
            run_erc_drc=run_erc_drc,
            export_fab=export_fab,
            timeout_ms=timeout_ms,
            sandbox_mode_fallback=res.sandbox_mode,
        )

        if fail_on_drc_errors and run_erc_drc and not erc_drc["passed"]:
            _raise_if_erc_drc_failed(erc_drc, cli_sb_mode)

        specs = [
            StagedFileSpec(
                filename=f"{logical_name}.kicad_sch",
                kind="kicad_sch",
                logical_name=f"{logical_name}.kicad_sch",
                mime_type="text/plain",
                is_binary=False,
                allow_inline=False,
                required=True,
            ),
            StagedFileSpec(
                filename=f"{logical_name}.kicad_pcb",
                kind="kicad_pcb",
                logical_name=f"{logical_name}.kicad_pcb",
                mime_type="text/plain",
                is_binary=False,
                allow_inline=False,
                required=True,
            ),
        ]
        if export_fab:
            specs.extend([
                StagedFileSpec(
                    filename=f"{logical_name}_gerbers.zip",
                    kind="gerber_zip",
                    logical_name=f"{logical_name}_gerbers.zip",
                    mime_type="application/zip",
                    is_binary=True,
                    allow_inline=False,
                    required=True,
                ),
                StagedFileSpec(
                    filename=f"{logical_name}_bom.csv",
                    kind="bom_csv",
                    logical_name=f"{logical_name}_bom.csv",
                    mime_type="text/csv",
                    is_binary=False,
                    allow_inline=True,
                    required=True,
                ),
                StagedFileSpec(
                    filename=f"{logical_name}_pnp.csv",
                    kind="pnp_csv",
                    logical_name=f"{logical_name}_pnp.csv",
                    mime_type="text/csv",
                    is_binary=False,
                    allow_inline=True,
                    required=True,
                ),
            ])
        if (out_dir / f"{logical_name}_erc_drc.json").exists():
            specs.append(
                StagedFileSpec(
                    filename=f"{logical_name}_erc_drc.json",
                    kind="erc_drc_json",
                    logical_name=f"{logical_name}_erc_drc.json",
                    mime_type="application/json",
                    is_binary=False,
                    allow_inline=True,
                    required=False,
                )
            )

        staged = stage_artifacts(
            job_out_dir=out_dir,
            staging_dir=staging_dir,
            specs=specs,
            sandbox_mode=cli_sb_mode,
        )

        elapsed = int((time.monotonic() - t0) * 1000)
        return make_success_result(
            {
                "ok": True,
                "source_format": source_format,
                "kicad_cli_version": cli_ver,
                "sandbox_mode": cli_sb_mode,
                "duration_ms": elapsed,
                "parameters": resolved_params,
                "board_metadata": board_meta,
                "erc_drc": erc_drc,
                "artifacts": staged,
                "stdout": res.stdout,
                "stderr": res.stderr,
            }
        )
    finally:
        shutil.rmtree(job_tmp, ignore_errors=True)


def _handle_run_erc_drc(args: dict[str, Any]) -> dict[str, Any]:
    t0 = time.monotonic()
    sch_path = Path(args.get("kicad_sch_path", ""))
    pcb_path = Path(args.get("kicad_pcb_path", ""))
    if not sch_path.is_file() or not pcb_path.is_file():
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message="Both `kicad_sch_path` and `kicad_pcb_path` must point to existing files",
        )
    staging_dir = validate_staging_dir(args.get("staging_dir", ""))
    timeout_ms = int(args.get("timeout_ms", 30_000))
    logical_name = "board"

    job_tmp = Path(tempfile.mkdtemp(prefix="vedix_eda_chk_"))
    try:
        out_dir = job_tmp / "out"
        (job_tmp / "in").mkdir(parents=True, exist_ok=True)
        out_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(sch_path, out_dir / f"{logical_name}.kicad_sch")
        shutil.copy2(pcb_path, out_dir / f"{logical_name}.kicad_pcb")

        erc_drc, cli_ver, sb_mode = run_kicad_cli_checks_and_exports(
            job_tmp=job_tmp,
            venv_dir=VENV_DIR,
            runner_dir=RUNNER_DIR,
            logical_name=logical_name,
            run_erc_drc=True,
            export_fab=False,
            timeout_ms=timeout_ms,
            sandbox_mode_fallback="none",
        )

        staged = stage_artifacts(
            job_out_dir=out_dir,
            staging_dir=staging_dir,
            specs=[
                StagedFileSpec(
                    filename=f"{logical_name}_erc_drc.json",
                    kind="erc_drc_json",
                    logical_name=f"{logical_name}_erc_drc.json",
                    mime_type="application/json",
                    is_binary=False,
                    allow_inline=True,
                    required=True,
                )
            ],
            sandbox_mode=sb_mode,
        )
        elapsed = int((time.monotonic() - t0) * 1000)
        return make_success_result(
            {
                "ok": True,
                "sandbox_mode": sb_mode,
                "kicad_cli_version": cli_ver,
                "duration_ms": elapsed,
                "erc_drc": erc_drc,
                "artifacts": staged,
            }
        )
    finally:
        shutil.rmtree(job_tmp, ignore_errors=True)


def create_server() -> StdioMcpServer:
    return StdioMcpServer(
        server_name="vedix-mcp-eda",
        server_version="0.1.0",
        tools=[
            ToolDefinition(
                name="eda_compile_board",
                description="Compile a typed parametric Python PCB script inside bwrap into KiCad 8 .kicad_sch and .kicad_pcb files, verify via real kicad-cli ERC/DRC, and export Gerber/Excellon ZIP, BOM CSV, and PnP CSV.",
                input_schema={
                    "type": "object",
                    "properties": {
                        "source_code": {"type": "string"},
                        "source_format": {"type": "string", "enum": ["py_kicad"], "default": "py_kicad"},
                        "logical_name": {"type": "string"},
                        "staging_dir": {"type": "string"},
                        "parameter_overrides": {"type": ["object", "null"]},
                        "run_erc_drc": {"type": "boolean", "default": True},
                        "export_fab": {"type": "boolean", "default": True},
                        "fail_on_drc_errors": {"type": "boolean", "default": False},
                        "icd_json": {"type": ["object", "null"]},
                        "timeout_ms": {"type": "integer", "default": 60000},
                    },
                    "required": ["source_code", "logical_name", "staging_dir"],
                },
                handler=_handle_compile_board,
            ),
            ToolDefinition(
                name="eda_run_erc_drc",
                description="Run real headless kicad-cli ERC and DRC on existing .kicad_sch and .kicad_pcb files.",
                input_schema={
                    "type": "object",
                    "properties": {
                        "kicad_sch_path": {"type": "string"},
                        "kicad_pcb_path": {"type": "string"},
                        "staging_dir": {"type": "string"},
                        "timeout_ms": {"type": "integer", "default": 30000},
                    },
                    "required": ["kicad_sch_path", "kicad_pcb_path", "staging_dir"],
                },
                handler=_handle_run_erc_drc,
            ),
            ToolDefinition(
                name="eda_check_health",
                description="Report kicad-cli and bubblewrap sandbox readiness.",
                input_schema={"type": "object", "properties": {}},
                handler=_handle_check_health,
            ),
        ],
    )


def main() -> None:
    create_server().run_stdio()


if __name__ == "__main__":
    main()
