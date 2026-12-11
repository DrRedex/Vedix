"""Stdio MCP server for ICD/OpenAPI validation, SVG diagrams, and repo scaffolds (`mcp-servers/sw`)."""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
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

from .diagram_svg import detect_dot, detect_mmdc, render_diagram_to_out
from .icd_validator import validate_icd_and_openapi_payload
from .scaffold import generate_scaffold_to_out

PACKAGE_ROOT = Path(__file__).resolve().parent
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
    dot_path = detect_dot()
    dot_ver = None
    if dot_path:
        try:
            r = subprocess.run([dot_path, "-V"], capture_output=True, text=True, timeout=5)
            dot_ver = (r.stderr or r.stdout).strip() or None
        except Exception:
            dot_ver = None
    mmdc_path = detect_mmdc()
    bwrap_path = detect_bwrap()
    return make_success_result(
        {
            "ok": True,
            "dot_available": dot_path is not None,
            "dot_path": dot_path,
            "dot_version": dot_ver,
            "mmdc_available": mmdc_path is not None,
            "mmdc_path": mmdc_path,
            "bwrap_available": bwrap_path is not None,
            "bwrap_path": bwrap_path,
            "allow_unsandboxed_dev": os.environ.get("VEDIX_ALLOW_UNSANDBOXED_DEV") == "1",
        }
    )


def _handle_validate_icd_and_openapi(args: dict[str, Any]) -> dict[str, Any]:
    t0 = time.monotonic()
    icd_json = args.get("icd_json")
    openapi_yaml = args.get("openapi_yaml")
    extra_schemas = args.get("extra_json_schemas")
    staging_dir = validate_staging_dir(args.get("staging_dir", ""))

    checks, warnings = validate_icd_and_openapi_payload(
        icd_json=icd_json,
        openapi_yaml=openapi_yaml,
        extra_json_schemas=extra_schemas,
    )

    job_tmp = Path(tempfile.mkdtemp(prefix="vedix_sw_icd_"))
    try:
        out_dir = job_tmp / "out"
        out_dir.mkdir(parents=True, exist_ok=True)
        (out_dir / "cross_domain_icd_v2.json").write_text(
            json.dumps(icd_json, indent=2, sort_keys=True) + "\n", encoding="utf-8"
        )
        specs = [
            StagedFileSpec(
                filename="cross_domain_icd_v2.json",
                kind="icd_json",
                logical_name="cross_domain_icd_v2.json",
                mime_type="application/json",
                is_binary=False,
                allow_inline=False,
                required=True,
            )
        ]
        if openapi_yaml is not None:
            (out_dir / "api_spec.yaml").write_text(openapi_yaml, encoding="utf-8")
            specs.append(
                StagedFileSpec(
                    filename="api_spec.yaml",
                    kind="openapi_yaml",
                    logical_name="api_spec.yaml",
                    mime_type="application/yaml",
                    is_binary=False,
                    allow_inline=False,
                    required=True,
                )
            )
        staged = stage_artifacts(
            job_out_dir=out_dir,
            staging_dir=staging_dir,
            specs=specs,
            sandbox_mode="none",
        )
        elapsed = int((time.monotonic() - t0) * 1000)
        return make_success_result(
            {
                "ok": True,
                "icd_valid": True,
                "openapi_valid": openapi_yaml is not None,
                "duration_ms": elapsed,
                "cross_ref_checks": checks,
                "warnings": warnings,
                "artifacts": staged,
            }
        )
    finally:
        shutil.rmtree(job_tmp, ignore_errors=True)


def _handle_render_diagram_svg(args: dict[str, Any]) -> dict[str, Any]:
    t0 = time.monotonic()
    source = args.get("source")
    if not isinstance(source, str) or not source.strip():
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message="`source` must be a non-empty diagram source string",
        )
    fmt = args.get("format", "dot")
    logical_name = _validate_logical_name(args.get("logical_name", "diagram"))
    theme = args.get("theme", "dark")
    staging_dir = validate_staging_dir(args.get("staging_dir", ""))
    timeout_ms = int(args.get("timeout_ms", 15_000))

    job_tmp = Path(tempfile.mkdtemp(prefix="vedix_sw_svg_"))
    try:
        renderer_used, w_px, h_px, sb_mode = render_diagram_to_out(
            source=source,
            fmt=fmt,
            logical_name=logical_name,
            theme=theme,
            job_tmp=job_tmp,
            venv_dir=VENV_DIR,
            runner_dir=PACKAGE_ROOT,
            timeout_ms=timeout_ms,
        )
        staged = stage_artifacts(
            job_out_dir=job_tmp / "out",
            staging_dir=staging_dir,
            specs=[
                StagedFileSpec(
                    filename=f"{logical_name}.svg",
                    kind="diagram_svg",
                    logical_name=f"{logical_name}.svg",
                    mime_type="image/svg+xml",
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
                "renderer_used": renderer_used,
                "sandbox_mode": sb_mode,
                "duration_ms": elapsed,
                "width_px": w_px,
                "height_px": h_px,
                "has_foreign_object": False,
                "artifacts": staged,
            }
        )
    finally:
        shutil.rmtree(job_tmp, ignore_errors=True)


def _handle_generate_scaffold(args: dict[str, Any]) -> dict[str, Any]:
    t0 = time.monotonic()
    logical_name = _validate_logical_name(args.get("logical_name", "firmware_app"))
    target_stack = args.get("target_stack", "rust_embedded")
    sw_spec_json = args.get("sw_spec_json") or {}
    icd_json = args.get("icd_json")
    openapi_yaml = args.get("openapi_yaml")
    staging_dir = validate_staging_dir(args.get("staging_dir", ""))

    # Ensure ICD + OpenAPI are valid before generating scaffold
    validate_icd_and_openapi_payload(
        icd_json=icd_json,
        openapi_yaml=openapi_yaml,
        extra_json_schemas=None,
    )

    job_tmp = Path(tempfile.mkdtemp(prefix="vedix_sw_scf_"))
    try:
        out_dir = job_tmp / "out"
        manifest = generate_scaffold_to_out(
            logical_name=logical_name,
            target_stack=target_stack,
            sw_spec_json=sw_spec_json,
            icd_json=icd_json,
            openapi_yaml=openapi_yaml,
            out_dir=out_dir,
        )
        staged = stage_artifacts(
            job_out_dir=out_dir,
            staging_dir=staging_dir,
            specs=[
                StagedFileSpec(
                    filename=f"{logical_name}_spec.md",
                    kind="sw_spec",
                    logical_name=f"{logical_name}_spec.md",
                    mime_type="text/markdown",
                    is_binary=False,
                    allow_inline=False,
                    required=True,
                ),
                StagedFileSpec(
                    filename=f"{logical_name}_scaffold.zip",
                    kind="repo_scaffold_zip",
                    logical_name=f"{logical_name}_scaffold.zip",
                    mime_type="application/zip",
                    is_binary=True,
                    allow_inline=False,
                    required=True,
                ),
            ],
            sandbox_mode="none",
        )
        elapsed = int((time.monotonic() - t0) * 1000)
        return make_success_result(
            {
                "ok": True,
                "target_stack": target_stack,
                "duration_ms": elapsed,
                "file_count": len(manifest),
                "files_manifest": manifest,
                "artifacts": staged,
            }
        )
    finally:
        shutil.rmtree(job_tmp, ignore_errors=True)


def create_server() -> StdioMcpServer:
    return StdioMcpServer(
        server_name="vedix-mcp-sw",
        server_version="0.1.0",
        tools=[
            ToolDefinition(
                name="sw_validate_icd_and_openapi",
                description="Validate CrossDomainIcdV2 against Draft-07 schema + cross-domain geometric/electrical/software invariants and validate OpenAPI 3.0/3.1 YAML.",
                input_schema={
                    "type": "object",
                    "properties": {
                        "icd_json": {"type": "object"},
                        "openapi_yaml": {"type": ["string", "null"]},
                        "extra_json_schemas": {"type": ["object", "null"]},
                        "staging_dir": {"type": "string"},
                    },
                    "required": ["icd_json", "staging_dir"],
                },
                handler=_handle_validate_icd_and_openapi,
            ),
            ToolDefinition(
                name="sw_render_diagram_svg",
                description="Compile Graphviz DOT or Mermaid diagrams into resvg-compatible pure SVG (zero foreignObject).",
                input_schema={
                    "type": "object",
                    "properties": {
                        "source": {"type": "string"},
                        "format": {"type": "string", "enum": ["dot", "mermaid"], "default": "dot"},
                        "logical_name": {"type": "string"},
                        "theme": {"type": "string", "enum": ["dark", "light"], "default": "dark"},
                        "staging_dir": {"type": "string"},
                        "timeout_ms": {"type": "integer", "default": 15000},
                    },
                    "required": ["source", "logical_name", "staging_dir"],
                },
                handler=_handle_render_diagram_svg,
            ),
            ToolDefinition(
                name="sw_generate_scaffold",
                description="Deterministically generate software architecture Markdown spec and repo scaffold ZIP from validated CrossDomainIcdV2 + sw_spec + OpenAPI.",
                input_schema={
                    "type": "object",
                    "properties": {
                        "logical_name": {"type": "string"},
                        "target_stack": {
                            "type": "string",
                            "enum": ["rust_embedded", "cpp_freertos", "python_service", "rust_service"],
                        },
                        "sw_spec_json": {"type": "object"},
                        "icd_json": {"type": "object"},
                        "openapi_yaml": {"type": ["string", "null"]},
                        "staging_dir": {"type": "string"},
                    },
                    "required": ["logical_name", "target_stack", "sw_spec_json", "icd_json", "staging_dir"],
                },
                handler=_handle_generate_scaffold,
            ),
            ToolDefinition(
                name="sw_check_health",
                description="Report Graphviz dot, Mermaid mmdc, and bubblewrap sandbox readiness.",
                input_schema={"type": "object", "properties": {}},
                handler=_handle_check_health,
            ),
        ],
    )


def main() -> None:
    create_server().run_stdio()


if __name__ == "__main__":
    main()
