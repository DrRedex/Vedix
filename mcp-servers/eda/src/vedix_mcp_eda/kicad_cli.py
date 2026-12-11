"""Headless kicad-cli runner executed inside bwrap for ERC, DRC, Gerbers, BOM, and PnP."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import zipfile
from pathlib import Path
from typing import Any

from vedix_mcp_common import ErrorCode, ToolError, run_in_sandbox


def detect_kicad_cli() -> str | None:
    override = os.environ.get("VEDIX_KICAD_CLI_PATH")
    if override is not None:
        return override if (override and Path(override).exists()) else None
    return shutil.which("kicad-cli")


def get_kicad_cli_version(kicad_cli_path: str | None) -> str | None:
    if not kicad_cli_path:
        return None
    try:
        r = subprocess.run(
            [kicad_cli_path, "--version"],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
        for line in reversed(r.stdout.strip().splitlines()):
            s = line.strip()
            if s:
                return s
    except Exception:
        return None
    return None


def _run_kicad_cli_batch_inside_bwrap(
    *,
    kicad_cli_path: str,
    job_tmp: Path,
    venv_dir: Path,
    runner_dir: Path,
    logical_name: str,
    run_erc_drc: bool,
    export_fab: bool,
    timeout_ms: int,
) -> tuple[dict[str, Any], str, str]:
    """Run kicad-cli subcommands inside bwrap on files in `/work/out`."""
    # Seed minimal empty library tables so kicad-cli does not scan 15,000+ unused global footprints.
    for cfg_sub in (job_tmp / ".config/kicad/10.0", job_tmp / ".config/kicad"):
        cfg_sub.mkdir(parents=True, exist_ok=True)
        (cfg_sub / "sym-lib-table").write_text("(sym_lib_table\n  (version 7)\n)\n", encoding="utf-8")
        (cfg_sub / "fp-lib-table").write_text("(fp_lib_table\n  (version 7)\n)\n", encoding="utf-8")

    # Create a tiny bash/python driver in job_tmp/in/run_kicad.py to invoke kicad-cli inside bwrap.
    driver_cfg = {
        "kicad_cli": kicad_cli_path,
        "logical_name": logical_name,
        "run_erc_drc": run_erc_drc,
        "export_fab": export_fab,
    }
    (job_tmp / "in" / "kicad_job.json").write_text(
        json.dumps(driver_cfg), encoding="utf-8"
    )
    (job_tmp / "in" / "run_kicad.py").write_text(
        '''import json, os, subprocess, sys, zipfile
from pathlib import Path

cfg = json.loads(Path("/work/in/kicad_job.json").read_text())
cli = cfg["kicad_cli"]
name = cfg["logical_name"]
out = Path("/work/out")
sch = out / f"{name}.kicad_sch"
pcb = out / f"{name}.kicad_pcb"
tmp = Path("/work/tmp")

def run(cmd):
    r = subprocess.run(cmd, capture_output=True, text=True)
    return r.returncode, r.stdout, r.stderr

results = {}
if cfg["run_erc_drc"]:
    rc, so, se = run([cli, "sch", "erc", "--format", "json", "--severity-all", "--units", "mm", "-o", str(tmp / "erc.json"), str(sch)])
    results["erc_rc"] = rc
    results["erc_stdout"] = so
    results["erc_stderr"] = se
    rc2, so2, se2 = run([cli, "pcb", "drc", "--format", "json", "--severity-all", "--units", "mm", "-o", str(tmp / "drc.json"), str(pcb)])
    results["drc_rc"] = rc2
    results["drc_stdout"] = so2
    results["drc_stderr"] = se2

if cfg["export_fab"]:
    gerb_dir = tmp / "gerbers"
    gerb_dir.mkdir(parents=True, exist_ok=True)
    rc_g, _, se_g = run([cli, "pcb", "export", "gerbers", "-o", str(gerb_dir), str(pcb)])
    rc_d, _, se_d = run([cli, "pcb", "export", "drill", "--format", "excellon", "--excellon-units", "mm", "-o", str(gerb_dir), str(pcb)])
    results["gerber_rc"] = rc_g
    results["drill_rc"] = rc_d
    results["fab_stderr"] = (se_g + "\\n" + se_d).strip()
    if rc_g == 0 and rc_d == 0:
        zip_path = out / f"{name}_gerbers.zip"
        with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            for p in sorted(gerb_dir.iterdir()):
                if p.is_file():
                    zi = zipfile.ZipInfo(p.name, date_time=(2026, 1, 1, 0, 0, 0))
                    zf.writestr(zi, p.read_bytes())
    rc_b, _, se_b = run([cli, "sch", "export", "bom", "-o", str(out / f"{name}_bom.csv"), str(sch)])
    rc_p, _, se_p = run([cli, "pcb", "export", "pos", "--format", "csv", "--units", "mm", "-o", str(out / f"{name}_pnp.csv"), str(pcb)])
    results["bom_rc"] = rc_b
    results["pnp_rc"] = rc_p
    results["bom_pnp_stderr"] = (se_b + "\\n" + se_p).strip()

if (tmp / "erc.json").exists():
    results["erc_raw"] = json.loads((tmp / "erc.json").read_text())
if (tmp / "drc.json").exists():
    results["drc_raw"] = json.loads((tmp / "drc.json").read_text())

(out / "_kicad_cli_results.json").write_text(json.dumps(results))
''',
        encoding="utf-8",
    )

    res = run_in_sandbox(
        cmd_inside=["/opt/venv/bin/python", "/work/in/run_kicad.py"],
        job_tmp=job_tmp,
        venv_dir=venv_dir,
        runner_dir=runner_dir,
        timeout_ms=timeout_ms,
        rlimit_as_bytes=4 * 1024**3,
        rlimit_cpu_sec=max(10, timeout_ms // 1000 + 5),
    )
    if res.returncode != 0:
        raise ToolError(
            error_code=ErrorCode.KERNEL_ERROR,
            message=f"kicad-cli sandbox wrapper exited with code {res.returncode}",
            traceback=res.stderr or res.stdout,
            sandbox_mode=res.sandbox_mode,
        )
    res_file = job_tmp / "out" / "_kicad_cli_results.json"
    if not res_file.exists():
        raise ToolError(
            error_code=ErrorCode.KERNEL_ERROR,
            message="kicad-cli runner produced no results payload",
            traceback=res.stderr or res.stdout,
            sandbox_mode=res.sandbox_mode,
        )
    return json.loads(res_file.read_text(encoding="utf-8")), res.sandbox_mode, res.stderr


def _normalize_erc_drc(raw_results: dict[str, Any]) -> dict[str, Any]:
    violations: list[dict[str, Any]] = []
    erc_errors = 0
    erc_warnings = 0
    drc_errors = 0
    drc_warnings = 0
    unconnected_items = 0

    erc_raw = raw_results.get("erc_raw")
    if isinstance(erc_raw, dict):
        for sheet in erc_raw.get("sheets", []):
            for v in sheet.get("violations", []):
                sev = str(v.get("severity", "warning")).lower()
                vtype = str(v.get("type", "erc_violation"))
                # Missing host symbol/footprint library tables in synthetic boards are non-blocking warnings.
                if sev == "error":
                    erc_errors += 1
                else:
                    erc_warnings += 1
                pos = None
                items = v.get("items", [])
                if items and isinstance(items[0].get("pos"), dict):
                    p = items[0]["pos"]
                    pos = [float(p.get("x", 0.0)), float(p.get("y", 0.0))]
                violations.append(
                    {
                        "domain": "erc",
                        "severity": sev,
                        "rule": vtype,
                        "message": str(v.get("description", "")),
                        "position_mm": pos,
                    }
                )

    drc_raw = raw_results.get("drc_raw")
    if isinstance(drc_raw, dict):
        for v in drc_raw.get("violations", []):
            sev = str(v.get("severity", "warning")).lower()
            vtype = str(v.get("type", "drc_violation"))
            if sev == "error":
                drc_errors += 1
            else:
                drc_warnings += 1
            pos = None
            items = v.get("items", [])
            if items and isinstance(items[0].get("pos"), dict):
                p = items[0]["pos"]
                pos = [float(p.get("x", 0.0)), float(p.get("y", 0.0))]
            violations.append(
                {
                    "domain": "drc",
                    "severity": sev,
                    "rule": vtype,
                    "message": str(v.get("description", "")),
                    "position_mm": pos,
                }
            )
        for u in drc_raw.get("unconnected_items", []):
            unconnected_items += 1
            drc_errors += 1
            pos = None
            items = u.get("items", [])
            if items and isinstance(items[0].get("pos"), dict):
                p = items[0]["pos"]
                pos = [float(p.get("x", 0.0)), float(p.get("y", 0.0))]
            violations.append(
                {
                    "domain": "drc",
                    "severity": "error",
                    "rule": str(u.get("type", "unconnected_items")),
                    "message": str(u.get("description", "Unconnected net items")),
                    "position_mm": pos,
                }
            )

    passed = (erc_errors == 0) and (drc_errors == 0) and (unconnected_items == 0)
    return {
        "executed_with_kicad_cli": True,
        "passed": passed,
        "erc_errors": erc_errors,
        "erc_warnings": erc_warnings,
        "drc_errors": drc_errors,
        "drc_warnings": drc_warnings,
        "unconnected_items": unconnected_items,
        "violations": violations,
    }


def run_kicad_cli_checks_and_exports(
    *,
    job_tmp: Path,
    venv_dir: Path,
    runner_dir: Path,
    logical_name: str,
    run_erc_drc: bool,
    export_fab: bool,
    timeout_ms: int,
    sandbox_mode_fallback: str,
) -> tuple[dict[str, Any], str | None, str]:
    """Run real kicad-cli checks/exports; never fakes green when kicad-cli is missing."""
    kicad_cli_path = detect_kicad_cli()
    if not kicad_cli_path:
        missing_diag = {
            "domain": "system",
            "severity": "warning",
            "rule": "TOOLCHAIN_MISSING",
            "message": "kicad-cli was not found on PATH; ERC/DRC checks were NOT executed.",
            "position_mm": None,
        }
        erc_drc = {
            "executed_with_kicad_cli": False,
            "passed": False,
            "erc_errors": 0,
            "erc_warnings": 1,
            "drc_errors": 0,
            "drc_warnings": 0,
            "unconnected_items": 0,
            "violations": [missing_diag],
        }
        if run_erc_drc or export_fab:
            raise ToolError(
                error_code=ErrorCode.TOOLCHAIN_MISSING,
                message="kicad-cli is not installed or missing from PATH; cannot run ERC/DRC or export fabrication outputs",
                diagnostics=[
                    {
                        "severity": "error",
                        "code": "TOOLCHAIN_MISSING",
                        "message": missing_diag["message"],
                        "location": None,
                    }
                ],
                repair_hints=["Install KiCad 8+ (`kicad-cli`) on the host and ensure it is on PATH."],
                sandbox_mode=sandbox_mode_fallback,
            )
        return erc_drc, None, sandbox_mode_fallback

    version = get_kicad_cli_version(kicad_cli_path)
    raw_results, sb_mode, cli_stderr = _run_kicad_cli_batch_inside_bwrap(
        kicad_cli_path=kicad_cli_path,
        job_tmp=job_tmp,
        venv_dir=venv_dir,
        runner_dir=runner_dir,
        logical_name=logical_name,
        run_erc_drc=run_erc_drc,
        export_fab=export_fab,
        timeout_ms=timeout_ms,
    )

    if run_erc_drc:
        if raw_results.get("erc_rc", 0) not in (0, 5) or "erc_raw" not in raw_results:
            raise ToolError(
                error_code=ErrorCode.KERNEL_ERROR,
                message="kicad-cli sch erc failed to parse or validate generated .kicad_sch",
                traceback=(
                    f"rc={raw_results.get('erc_rc')}\n"
                    f"stdout={raw_results.get('erc_stdout', '')}\n"
                    f"stderr={raw_results.get('erc_stderr', cli_stderr)}"
                ),
                sandbox_mode=sb_mode,
            )
        if raw_results.get("drc_rc", 0) not in (0, 5) or "drc_raw" not in raw_results:
            raise ToolError(
                error_code=ErrorCode.KERNEL_ERROR,
                message="kicad-cli pcb drc failed to parse or validate generated .kicad_pcb",
                traceback=(
                    f"rc={raw_results.get('drc_rc')}\n"
                    f"stdout={raw_results.get('drc_stdout', '')}\n"
                    f"stderr={raw_results.get('drc_stderr', cli_stderr)}"
                ),
                sandbox_mode=sb_mode,
            )
        erc_drc = _normalize_erc_drc(raw_results)
    else:
        erc_drc = {
            "executed_with_kicad_cli": False,
            "passed": False,
            "erc_errors": 0,
            "erc_warnings": 0,
            "drc_errors": 0,
            "drc_warnings": 0,
            "unconnected_items": 0,
            "violations": [],
        }

    (job_tmp / "out" / f"{logical_name}_erc_drc.json").write_text(
        json.dumps(erc_drc, indent=2),
        encoding="utf-8",
    )
    return erc_drc, version, sb_mode
