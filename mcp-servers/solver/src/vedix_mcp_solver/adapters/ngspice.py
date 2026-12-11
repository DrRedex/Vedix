"""Headless ngspice transient adapter."""

from __future__ import annotations

import math
from pathlib import Path
from typing import Any

from vedix_mcp_common import ErrorCode, StagedFileSpec, ToolError

from .base import (
    AdapterOutcome,
    SolverAdapter,
    binary_binds,
    binary_versions,
    resolve_binary,
    run_sandboxed,
    stage_outputs,
)

_FAILURE_MARKERS = (
    "singular matrix",
    "timestep too small",
    "doAnalyses: tran:  Timestep too small",
    "simulation interrupted",
    "fatal error",
)


def _normalize_probe(probe: str) -> str:
    probe = probe.strip()
    if probe.startswith("v(") or probe.startswith("i(") or probe.startswith("@"):
        return probe
    return f"v({probe})"


class NgspiceAdapter(SolverAdapter):
    name = "ngspice"

    def check_health(self) -> dict[str, Any]:
        ngspice = resolve_binary("ngspice")
        versions = binary_versions([("ngspice", ["--version"])])
        return {
            "adapter": self.name,
            "ngspice_available": ngspice is not None,
            "ngspice_path": ngspice,
            "versions": versions,
        }

    def run(
        self,
        spec: dict[str, Any],
        work_dir: Path,
        staging_dir: Path,
        emit_stderr,
    ) -> AdapterOutcome:
        ngspice = resolve_binary("ngspice")
        if ngspice is None:
            raise ToolError(
                error_code=ErrorCode.TOOLCHAIN_MISSING,
                message="ngspice is not installed on PATH",
                repair_hints=["Install `ngspice` or disable the `ngspice_transient` backend."],
                diagnostics=[
                    {
                        "severity": "error",
                        "code": "TOOLCHAIN_MISSING",
                        "message": "missing ngspice",
                        "location": None,
                    }
                ],
            )

        electrical = spec["electrical"]
        in_dir = work_dir / "in"
        out_dir = work_dir / "out"
        in_dir.mkdir(parents=True, exist_ok=True)
        out_dir.mkdir(parents=True, exist_ok=True)

        netlist_path = in_dir / electrical["netlist_file"]
        if not netlist_path.exists() or netlist_path.is_symlink():
            raise ToolError(
                error_code=ErrorCode.INVALID_SPEC,
                message=f"SPICE netlist `{electrical['netlist_file']}` is missing from the staging input",
            )
        original = netlist_path.read_text(encoding="utf-8", errors="replace")
        lines = original.splitlines()
        while lines and lines[-1].strip().lower() in ("", ".end"):
            lines.pop()
        probes = [_normalize_probe(probe) for probe in electrical["probe_nodes"]]
        wrapper = "\n".join(
            [
                *lines,
                f".tran {electrical['step_s']:.12e} {electrical['stop_s']:.12e}",
                ".control",
                "set filetype=ascii",
                "run",
                f"wrdata /work/out/transient.dat {' '.join(probes)}",
                "quit",
                ".endc",
                ".end",
            ]
        )
        (out_dir / "netlist.cir").write_text(wrapper + "\n", encoding="utf-8")

        result = run_sandboxed(
            [
                ngspice,
                "-b",
                "-o",
                "/work/out/ngspice.log",
                "/work/out/netlist.cir",
            ],
            spec=spec,
            job_tmp=work_dir,
            stderr_prefix="ngspice",
            emit_stderr=emit_stderr,
            extra_ro_binds=binary_binds(ngspice),
        )
        log_path = out_dir / "ngspice.log"
        try:
            ngspice_log = log_path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            ngspice_log = result.stderr
        log_text = "\n".join(
            ["[ngspice] " + line for line in (result.stderr or ngspice_log).splitlines()]
        ) + "\n"

        lowered = ngspice_log.lower()
        failed_marker = next((marker for marker in _FAILURE_MARKERS if marker.lower() in lowered), None)
        if result.returncode != 0 or failed_marker is not None:
            raise ToolError(
                error_code=ErrorCode.KERNEL_ERROR,
                message=(
                    f"ngspice transient analysis failed ({failed_marker})"
                    if failed_marker
                    else f"ngspice exited with code {result.returncode}"
                ),
                traceback=ngspice_log or result.stderr,
                sandbox_mode=result.sandbox_mode,
            )

        data_path = out_dir / "transient.dat"
        stats = self._parse_wrdata(data_path, len(probes))
        artifacts: list[dict[str, Any]] = []
        if stats["sample_count"]:
            csv_path = out_dir / "ngspice_transient.csv"
            self._write_csv(csv_path, data_path, probes)
            artifacts = stage_outputs(
                work_dir,
                staging_dir,
                [
                    StagedFileSpec(
                        filename="ngspice_transient.csv",
                        kind="ngspice_transient_csv",
                        logical_name="ngspice_transient.csv",
                        mime_type="text/csv",
                        is_binary=False,
                        allow_inline=True,
                        required=True,
                    )
                ],
                sandbox_mode=result.sandbox_mode,
            )

        summary = {
            "v_min_v": stats["v_min_v"],
            "v_max_v": stats["v_max_v"],
            "i_max_a": stats["i_max_a"],
            "sample_count": stats["sample_count"],
            "probe_nodes": electrical["probe_nodes"],
        }
        return AdapterOutcome(
            converged=stats["sample_count"] > 0,
            summary_metrics_si=summary,
            log_text=log_text,
            sandbox_mode=result.sandbox_mode,
            scalar_field=None,
            artifacts=artifacts,
        )

    @staticmethod
    def _parse_wrdata(path: Path, probe_count: int) -> dict[str, Any]:
        if not path.exists() or path.is_symlink():
            return {"v_min_v": None, "v_max_v": None, "i_max_a": None, "sample_count": 0}
        values: list[list[float]] = [[] for _ in range(probe_count)]
        samples = 0
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            tokens = line.split()
            if len(tokens) < probe_count * 2:
                continue
            try:
                numeric = [float(token) for token in tokens[: probe_count * 2]]
            except ValueError:
                continue
            if not all(math.isfinite(value) for value in numeric):
                continue
            for index in range(probe_count):
                values[index].append(numeric[index * 2 + 1])
            samples += 1
        flattened = [value for probe_values in values for value in probe_values]
        if not flattened:
            return {"v_min_v": None, "v_max_v": None, "i_max_a": None, "sample_count": 0}
        return {
            "v_min_v": min(flattened),
            "v_max_v": max(flattened),
            "i_max_a": max(abs(value) for value in flattened),
            "sample_count": samples,
        }

    @staticmethod
    def _write_csv(path: Path, data_path: Path, probes: list[str]) -> None:
        lines = ["time_or_scale," + ",".join(probes)]
        for line in data_path.read_text(encoding="utf-8", errors="replace").splitlines():
            tokens = line.split()
            if len(tokens) < len(probes) * 2:
                continue
            # Each ngspice vector writes its own (scale, value) pair; keep the first scale.
            selected = [tokens[0]]
            selected.extend(tokens[index * 2 + 1] for index in range(len(probes)))
            lines.append(",".join(selected))
        path.write_text("\n".join(lines) + "\n", encoding="utf-8")
