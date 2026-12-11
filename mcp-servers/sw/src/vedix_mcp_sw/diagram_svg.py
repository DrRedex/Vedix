"""Pure-SVG diagram compiler using Graphviz dot and/or Mermaid CLI (zero <foreignObject>)."""

from __future__ import annotations

import json
import os
import re
import shutil
import tempfile
import xml.etree.ElementTree as ET
from pathlib import Path

from vedix_mcp_common import ErrorCode, ToolError, run_in_sandbox

_DIM_RE = re.compile(r"^\s*([0-9]+(?:\.[0-9]+)?)\s*([a-z%]*)\s*$", re.IGNORECASE)
_UNIT_TO_PX = {
    "": 1.0,
    "px": 1.0,
    "pt": 96.0 / 72.0,
    "pc": 16.0,
    "in": 96.0,
    "mm": 96.0 / 25.4,
    "cm": 96.0 / 2.54,
}


def detect_dot() -> str | None:
    override = os.environ.get("VEDIX_DOT_PATH")
    if override is not None:
        return override if (override and Path(override).exists()) else None
    return shutil.which("dot")


def detect_mmdc() -> str | None:
    override = os.environ.get("VEDIX_MMDC_PATH")
    if override is not None:
        return override if (override and Path(override).exists()) else None
    return shutil.which("mmdc")


def _parse_dim_px(raw: str | None) -> float | None:
    if not raw:
        return None
    m = _DIM_RE.match(raw)
    if not m:
        return None
    val = float(m.group(1))
    unit = m.group(2).lower()
    factor = _UNIT_TO_PX.get(unit)
    return val * factor if factor is not None else None


def _validate_and_measure_svg(svg_text: str) -> tuple[float, float, bool]:
    try:
        root = ET.fromstring(svg_text)
    except ET.ParseError as exc:
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message=f"Generated SVG is not well-formed XML: {exc}",
        ) from exc

    has_foreign = False
    for elem in root.iter():
        tag = elem.tag.split("}")[-1]
        if tag.lower() == "foreignobject":
            has_foreign = True
            break

    if has_foreign or "<foreignObject" in svg_text or "<foreignobject" in svg_text.lower():
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message="SVG contains forbidden `<foreignObject>` HTML labels incompatible with resvg",
            repair_hints=["Use Graphviz dot or Mermaid with `htmlLabels: false`."],
        )

    w_px = _parse_dim_px(root.attrib.get("width"))
    h_px = _parse_dim_px(root.attrib.get("height"))
    if (w_px is None or h_px is None) and "viewBox" in root.attrib:
        parts = root.attrib["viewBox"].replace(",", " ").split()
        if len(parts) == 4:
            w_px = w_px or float(parts[2])
            h_px = h_px or float(parts[3])

    return round(w_px or 0.0, 2), round(h_px or 0.0, 2), False


def render_diagram_to_out(
    *,
    source: str,
    fmt: str,
    logical_name: str,
    theme: str,
    job_tmp: Path,
    venv_dir: Path,
    runner_dir: Path,
    timeout_ms: int,
) -> tuple[str, float, float, str]:
    in_dir = job_tmp / "in"
    out_dir = job_tmp / "out"
    in_dir.mkdir(parents=True, exist_ok=True)
    out_dir.mkdir(parents=True, exist_ok=True)

    out_svg_inside = f"/work/out/{logical_name}.svg"

    if fmt == "dot":
        dot_bin = detect_dot()
        if not dot_bin:
            raise ToolError(
                error_code=ErrorCode.TOOLCHAIN_MISSING,
                message="Graphviz `dot` binary not found on PATH; cannot render DOT diagram",
                repair_hints=["Install Graphviz (`dot`) on the host."],
            )
        src_file = in_dir / f"{logical_name}.dot"
        src_file.write_text(source, encoding="utf-8")
        res = run_in_sandbox(
            cmd_inside=[dot_bin, "-Tsvg", f"/work/in/{logical_name}.dot", "-o", out_svg_inside],
            job_tmp=job_tmp,
            venv_dir=venv_dir,
            runner_dir=runner_dir,
            timeout_ms=timeout_ms,
            rlimit_as_bytes=2 * 1024**3,
            rlimit_cpu_sec=max(5, timeout_ms // 1000 + 2),
        )
        if res.returncode != 0:
            raise ToolError(
                error_code=ErrorCode.SYNTAX_ERROR,
                message=f"Graphviz `dot` failed with exit code {res.returncode}",
                traceback=res.stderr or res.stdout,
                repair_hints=["Fix Graphviz DOT syntax errors reported in stderr."],
                sandbox_mode=res.sandbox_mode,
            )
        renderer_used = "graphviz_dot"
    elif fmt == "mermaid":
        mmdc_bin = detect_mmdc()
        if not mmdc_bin:
            raise ToolError(
                error_code=ErrorCode.TOOLCHAIN_MISSING,
                message="Mermaid CLI (`mmdc`) not found on PATH; cannot render Mermaid diagram without custom fallback",
                repair_hints=["Install `@mermaid-js/mermaid-cli` (`mmdc`) or switch diagram format to `dot` (Graphviz)."],
            )
        src_file = in_dir / f"{logical_name}.mmd"
        src_file.write_text(source, encoding="utf-8")
        cfg_file = in_dir / "mermaid_cfg.json"
        cfg_file.write_text(
            json.dumps({
                "theme": "dark" if theme == "dark" else "default",
                "htmlLabels": False,
                "flowchart": {"htmlLabels": False},
            }),
            encoding="utf-8",
        )
        res = run_in_sandbox(
            cmd_inside=[
                mmdc_bin,
                "-i", f"/work/in/{logical_name}.mmd",
                "-o", out_svg_inside,
                "-c", "/work/in/mermaid_cfg.json",
            ],
            job_tmp=job_tmp,
            venv_dir=venv_dir,
            runner_dir=runner_dir,
            timeout_ms=timeout_ms,
            rlimit_as_bytes=4 * 1024**3,
            rlimit_cpu_sec=max(10, timeout_ms // 1000 + 5),
        )
        if res.returncode != 0:
            raise ToolError(
                error_code=ErrorCode.SYNTAX_ERROR,
                message=f"Mermaid CLI (`mmdc`) failed with exit code {res.returncode}",
                traceback=res.stderr or res.stdout,
                repair_hints=["Fix Mermaid diagram syntax errors reported in stderr."],
                sandbox_mode=res.sandbox_mode,
            )
        renderer_used = "mermaid_cli"
    else:
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message=f"Unsupported diagram format `{fmt}`; expected `dot` or `mermaid`",
        )

    svg_file = out_dir / f"{logical_name}.svg"
    if not svg_file.is_file():
        raise ToolError(
            error_code=ErrorCode.KERNEL_ERROR,
            message="Diagram compiler produced no SVG output file",
            sandbox_mode=res.sandbox_mode,
        )
    svg_text = svg_file.read_text(encoding="utf-8")
    w_px, h_px, _ = _validate_and_measure_svg(svg_text)
    return renderer_used, w_px, h_px, res.sandbox_mode
