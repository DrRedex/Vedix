"""Sandboxed parametric PCB script executor (runs inside bwrap at /opt/runner)."""

from __future__ import annotations

import errno
import json
import sys
import traceback
from pathlib import Path
from typing import Any

from kicad_sexpr import (
    BoardDesign,
    _collect_nets,
    compute_board_metadata,
    emit_kicad_pcb,
    emit_kicad_sch,
    normalize_board_design,
)

SANDBOX_ERRNOS = frozenset({
    errno.EACCES,
    errno.EPERM,
    errno.EROFS,
    errno.ENETUNREACH,
    errno.EHOSTUNREACH,
    errno.ECONNREFUSED,
    errno.ENETDOWN,
})


def _write_error(
    out_dir: Path,
    *,
    error_code: str,
    message: str,
    line: int | None = None,
    tb: str = "",
    hints: list[str] | None = None,
) -> None:
    (out_dir / "_eda_error.json").write_text(
        json.dumps(
            {
                "error_code": error_code,
                "message": message,
                "line": line,
                "traceback": tb,
                "repair_hints": hints or [],
            }
        ),
        encoding="utf-8",
    )


def _extract_script_line(tb_exc: traceback.TracebackException, script_path: str) -> int | None:
    for frame in reversed(tb_exc.stack):
        if frame.filename == script_path:
            return frame.lineno
    return None


def main() -> int:
    in_dir = Path("/work/in")
    out_dir = Path("/work/out")
    out_dir.mkdir(parents=True, exist_ok=True)
    job = json.loads((in_dir / "job.json").read_text(encoding="utf-8"))
    logical_name = job["logical_name"]
    script_path = in_dir / "script.py"
    source = script_path.read_text(encoding="utf-8")

    ns: dict[str, Any] = {
        "__name__": "__main__",
        "__file__": str(script_path),
        "BoardDesign": BoardDesign,
    }
    try:
        code = compile(source, str(script_path), "exec")
        exec(code, ns, ns)
        if callable(ns.get("build")):
            raw_design = ns["build"](ns["PARAMS"])
        else:
            raw_design = (
                ns.get("DESIGN")
                if ns.get("DESIGN") is not None
                else ns.get("board")
                if ns.get("board") is not None
                else ns.get("result")
            )
        if raw_design is None:
            raise ValueError(
                "PCB script must define `def build(params)` or assign `DESIGN`, `board`, or `result`"
            )

        design = normalize_board_design(raw_design, default_name=logical_name)
        sch_text = emit_kicad_sch(design)
        pcb_text = emit_kicad_pcb(design)
        net_map = _collect_nets(design)
        board_meta = compute_board_metadata(design, net_map)

        (out_dir / f"{logical_name}.kicad_sch").write_text(sch_text, encoding="utf-8")
        (out_dir / f"{logical_name}.kicad_pcb").write_text(pcb_text, encoding="utf-8")
        (out_dir / "_board_meta.json").write_text(
            json.dumps({"board_metadata": board_meta}),
            encoding="utf-8",
        )
        return 0
    except OSError as exc:
        if exc.errno in SANDBOX_ERRNOS:
            tb_exc = traceback.TracebackException.from_exception(exc)
            _write_error(
                out_dir,
                error_code="SANDBOX_VIOLATION",
                message=f"Sandbox blocked disallowed OS/network operation: {exc}",
                line=_extract_script_line(tb_exc, str(script_path)),
                tb=traceback.format_exc(),
                hints=["Remove filesystem access outside /work and remove network calls."],
            )
            return 2
        tb_exc = traceback.TracebackException.from_exception(exc)
        _write_error(
            out_dir,
            error_code="KERNEL_ERROR",
            message=str(exc),
            line=_extract_script_line(tb_exc, str(script_path)),
            tb=traceback.format_exc(),
            hints=["Check BoardDesign structure, coordinates, and pin definitions."],
        )
        return 1
    except Exception as exc:
        tb_exc = traceback.TracebackException.from_exception(exc)
        _write_error(
            out_dir,
            error_code="KERNEL_ERROR",
            message=f"{type(exc).__name__}: {exc}",
            line=_extract_script_line(tb_exc, str(script_path)),
            tb=traceback.format_exc(),
            hints=["Ensure `build(PARAMS)` returns a valid BoardDesign or dict spec."],
        )
        return 1


if __name__ == "__main__":
    sys.exit(main())
