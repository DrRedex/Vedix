"""Pluggable OpenFOAM CFD adapter (probes `simpleFoam` / `icoFoam`)."""

from __future__ import annotations

import re
import shutil
from pathlib import Path
from typing import Any

from vedix_mcp_common import ErrorCode, ToolError

from .base import (
    AdapterOutcome,
    SolverAdapter,
    binary_binds,
    binary_versions,
    resolve_binary,
    run_sandboxed,
)


class OpenFoamAdapter(SolverAdapter):
    name = "openfoam"

    def check_health(self) -> dict[str, Any]:
        simple = resolve_binary("simpleFoam")
        ico = resolve_binary("icoFoam")
        versions = binary_versions(
            [("simpleFoam", ["-help"]), ("icoFoam", ["-help"])]
        )
        return {
            "adapter": self.name,
            "simpleFoam_available": simple is not None,
            "icoFoam_available": ico is not None,
            "openfoam_available": simple is not None or ico is not None,
            "simpleFoam_path": simple,
            "icoFoam_path": ico,
            "versions": versions,
        }

    def run(
        self,
        spec: dict[str, Any],
        work_dir: Path,
        staging_dir: Path,
        emit_stderr,
    ) -> AdapterOutcome:
        simple = resolve_binary("simpleFoam")
        ico = resolve_binary("icoFoam")
        if simple is None and ico is None:
            raise ToolError(
                error_code=ErrorCode.TOOLCHAIN_MISSING,
                message="OpenFOAM is not installed (`simpleFoam` and `icoFoam` not found)",
                repair_hints=["Install OpenFOAM or disable the `openfoam_cfd` backend."],
                diagnostics=[
                    {
                        "severity": "error",
                        "code": "TOOLCHAIN_MISSING",
                        "message": "missing simpleFoam/icoFoam",
                        "location": None,
                    }
                ],
            )

        cfd = spec.get("cfd") or {}
        case_dir_name = cfd.get("case_dir")
        if not case_dir_name:
            raise ToolError(
                error_code=ErrorCode.NOT_IMPLEMENTED_BACKEND,
                message=(
                    "OpenFOAM binaries are present but no solver case is configured; provide "
                    "`cfd.case_dir` with a complete OpenFOAM case inside the staging directory"
                ),
                repair_hints=[
                    "Add `cfd.case_dir` pointing at a staged OpenFOAM case (system/, constant/, 0/) "
                    "or generate one from the CAD geometry before enabling CFD."
                ],
                diagnostics=[
                    {
                        "severity": "warning",
                        "code": "NOT_IMPLEMENTED_BACKEND",
                        "message": "OpenFOAM case not configured",
                        "location": None,
                    }
                ],
            )

        solver_name = cfd.get("solver", "simpleFoam")
        solver = resolve_binary(solver_name)
        if solver is None:
            raise ToolError(
                error_code=ErrorCode.TOOLCHAIN_MISSING,
                message=f"Configured OpenFOAM solver `{solver_name}` is not installed on PATH",
                repair_hints=[f"Install `{solver_name}` or choose an installed OpenFOAM solver."],
            )
        in_dir = work_dir / "in"
        out_dir = work_dir / "out"
        in_dir.mkdir(parents=True, exist_ok=True)
        out_dir.mkdir(parents=True, exist_ok=True)

        source_case = in_dir / case_dir_name
        if not source_case.exists() or source_case.is_symlink():
            raise ToolError(
                error_code=ErrorCode.INVALID_SPEC,
                message=f"OpenFOAM case `{case_dir_name}` is missing from the staging input",
            )
        target_case = out_dir / "case"
        if target_case.exists():
            shutil.rmtree(target_case)
        shutil.copytree(source_case, target_case, symlinks=True)

        result = run_sandboxed(
            [solver, "-case", "/work/out/case"],
            spec=spec,
            job_tmp=work_dir,
            stderr_prefix="openfoam",
            emit_stderr=emit_stderr,
            extra_ro_binds=binary_binds(solver),
        )
        log_path = target_case / f"log.{solver_name}"
        try:
            log_text = log_path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            log_text = result.stderr or result.stdout

        if "FOAM FATAL ERROR" in log_text or result.returncode != 0:
            raise ToolError(
                error_code=ErrorCode.KERNEL_ERROR,
                message=f"{solver_name} failed with exit code {result.returncode}",
                traceback=log_text,
                sandbox_mode=result.sandbox_mode,
            )

        time_values = [
            float(value)
            for value in re.findall(r"^Time = ([0-9.eE+-]+)$", log_text, re.MULTILINE)
        ]
        residuals = [
            float(value)
            for value in re.findall(r"Initial residual = ([0-9.eE+-]+)", log_text)
        ]
        summary = {
            "final_time_s": time_values[-1] if time_values else 0.0,
            "time_step_count": len(time_values),
            "max_initial_residual": max(residuals) if residuals else None,
        }
        prefixed = "\n".join("[openfoam] " + line for line in log_text.splitlines()) + "\n"
        return AdapterOutcome(
            converged=True,
            summary_metrics_si=summary,
            log_text=prefixed,
            sandbox_mode=result.sandbox_mode,
            scalar_field=None,
            artifacts=[],
        )
