"""Deterministic architecture Markdown spec and repo scaffold ZIP generator."""

from __future__ import annotations

import json
import zipfile
from pathlib import Path
from typing import Any

from vedix_mcp_common import ErrorCode, ToolError

FIXED_ZIP_TIME = (2026, 1, 1, 0, 0, 0)
SUPPORTED_STACKS = frozenset({
    "rust_embedded",
    "cpp_freertos",
    "python_service",
    "rust_service",
})


def _render_spec_md(
    *,
    logical_name: str,
    target_stack: str,
    icd: dict[str, Any],
    sw_spec: dict[str, Any],
    has_openapi: bool,
) -> str:
    lines = [
        f"# Software Architecture Specification: {logical_name}",
        "",
        f"- **Target Stack:** `{target_stack}`",
        f"- **ICD Version:** `{icd.get('icd_version', 'unknown')}` (schema `{icd.get('schema_version', '2.0')}`)",
        f"- **OpenAPI Included:** `{has_openapi}`",
        "",
    ]
    if sw_spec.get("summary"):
        lines.extend(["## Overview", "", str(sw_spec["summary"]), ""])

    rails = icd.get("electrical", {}).get("power_rails", [])
    lines.extend(["## Power Rails", ""])
    for r in rails:
        lines.append(
            f"- `{r['rail_id']}` (`{r['net_name']}`): {r['nominal_v']} V ±{r['tolerance_pct']}%, max {r['max_current_a']} A"
        )
    lines.append("")

    protos = icd.get("software", {}).get("comms_protocols", [])
    lines.extend(["## Communications Protocols", ""])
    for p in protos:
        lines.append(
            f"- `{p['protocol_id']}` (`{p['bus_type']}`, scope `{p['scope']}`, connector `{p['connector_id']}`): nets={p['signal_nets']}"
        )
    lines.append("")

    modules = sw_spec.get("modules", [])
    if modules:
        lines.extend(["## Software Modules", ""])
        for m in modules:
            if isinstance(m, dict):
                lines.append(f"- **{m.get('name', 'module')}**: {m.get('responsibility', '')}")
            else:
                lines.append(f"- {m}")
        lines.append("")

    return "\n".join(lines) + "\n"


def _build_scaffold_files(
    *,
    logical_name: str,
    target_stack: str,
    icd: dict[str, Any],
    sw_spec: dict[str, Any],
    openapi_yaml: str | None,
    spec_md: str,
) -> dict[str, str]:
    files: dict[str, str] = {
        "README.md": spec_md,
        "docs/cross_domain_icd_v2.json": json.dumps(icd, indent=2, sort_keys=True) + "\n",
        "docs/sw_spec.json": json.dumps(sw_spec, indent=2, sort_keys=True) + "\n",
    }
    if openapi_yaml:
        files["docs/openapi.yaml"] = openapi_yaml

    rails = icd.get("electrical", {}).get("power_rails", [])
    protos = icd.get("software", {}).get("comms_protocols", [])
    connectors = icd.get("electrical", {}).get("connectors", [])

    if target_stack in ("rust_embedded", "rust_service"):
        crate_name = logical_name.replace("-", "_").lower()
        no_std_header = "#![no_std]\n\n" if target_stack == "rust_embedded" else ""
        proto_consts = "\n".join(
            f'pub const PROTO_{p["protocol_id"].upper().replace("-", "_")}_BUS: &str = "{p["bus_type"]}";'
            for p in protos
        )
        rail_consts = "\n".join(
            f'pub const RAIL_{r["rail_id"].upper().replace("-", "_")}_NOMINAL_V: f32 = {float(r["nominal_v"]):.3f};'
            for r in rails
        )
        files["Cargo.toml"] = (
            f'[package]\nname = "{crate_name}"\nversion = "0.1.0"\nedition = "2021"\n'
        )
        files["src/icd_bindings.rs"] = (
            f"// Auto-generated from CrossDomainIcdV2 ({icd.get('icd_version', '1.0')})\n"
            f"{no_std_header}"
            f"pub const CONNECTOR_COUNT: usize = {len(connectors)};\n"
            f"pub const PROTOCOL_COUNT: usize = {len(protos)};\n"
            f"{rail_consts}\n{proto_consts}\n"
        )
        files["src/main.rs"] = (
            "mod icd_bindings;\n\nfn main() {\n"
            "    let _ = icd_bindings::PROTOCOL_COUNT;\n}\n"
        )
    elif target_stack == "cpp_freertos":
        files["CMakeLists.txt"] = (
            f"cmake_minimum_required(VERSION 3.20)\nproject({logical_name} CXX)\n"
            "set(CMAKE_CXX_STANDARD 17)\nadd_executable(firmware src/main.cpp)\n"
        )
        rail_defs = "\n".join(
            f"constexpr float kRail_{r['rail_id'].replace('-', '_')}_V = {float(r['nominal_v']):.3f}f;"
            for r in rails
        )
        files["include/icd_bindings.hpp"] = (
            "#pragma once\n#include <cstddef>\n\n"
            f"constexpr std::size_t kConnectorCount = {len(connectors)};\n"
            f"constexpr std::size_t kProtocolCount = {len(protos)};\n"
            f"{rail_defs}\n"
        )
        files["src/main.cpp"] = (
            '#include "icd_bindings.hpp"\n\nint main() {\n    return 0;\n}\n'
        )
    elif target_stack == "python_service":
        pkg = logical_name.replace("-", "_").lower()
        files["pyproject.toml"] = (
            f'[project]\nname = "{logical_name}"\nversion = "0.1.0"\nrequires-python = ">=3.11"\n'
        )
        files[f"src/{pkg}/__init__.py"] = '"""Generated service package."""\n'
        files[f"src/{pkg}/icd_bindings.py"] = (
            f"ICD_VERSION = {icd.get('icd_version', '1.0')!r}\n"
            f"POWER_RAILS = {json.dumps(rails, indent=2)}\n"
            f"COMMS_PROTOCOLS = {json.dumps(protos, indent=2)}\n"
        )
        files[f"src/{pkg}/main.py"] = (
            "from .icd_bindings import COMMS_PROTOCOLS, ICD_VERSION\n\n"
            "def main() -> None:\n"
            '    print(f"Service ready (ICD {ICD_VERSION}, {len(COMMS_PROTOCOLS)} protocols)")\n'
        )

    return files


def generate_scaffold_to_out(
    *,
    logical_name: str,
    target_stack: str,
    sw_spec_json: dict[str, Any],
    icd_json: dict[str, Any],
    openapi_yaml: str | None,
    out_dir: Path,
) -> list[str]:
    if target_stack not in SUPPORTED_STACKS:
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message=f"Unsupported target_stack `{target_stack}`; allowed: {sorted(SUPPORTED_STACKS)}",
        )
    out_dir.mkdir(parents=True, exist_ok=True)
    spec_md = _render_spec_md(
        logical_name=logical_name,
        target_stack=target_stack,
        icd=icd_json,
        sw_spec=sw_spec_json,
        has_openapi=bool(openapi_yaml),
    )
    (out_dir / f"{logical_name}_spec.md").write_text(spec_md, encoding="utf-8")

    files = _build_scaffold_files(
        logical_name=logical_name,
        target_stack=target_stack,
        icd=icd_json,
        sw_spec=sw_spec_json,
        openapi_yaml=openapi_yaml,
        spec_md=spec_md,
    )

    manifest = sorted(files.keys())
    zip_path = out_dir / f"{logical_name}_scaffold.zip"
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for rel_path in manifest:
            zi = zipfile.ZipInfo(rel_path, date_time=FIXED_ZIP_TIME)
            zi.external_attr = 0o644 << 16
            zf.writestr(zi, files[rel_path].encode("utf-8"))

    return manifest
