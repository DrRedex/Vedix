"""Common `SolverAdapter` interface and sandbox/staging helpers."""

from __future__ import annotations

import shutil
from abc import ABC, abstractmethod
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Iterable

from vedix_mcp_common import StagedFileSpec, SandboxResult, run_in_sandbox, stage_artifacts

SERVER_ROOT = Path(__file__).resolve().parents[3]
VENV_DIR = SERVER_ROOT / ".venv"
RUNNER_DIR = Path(__file__).resolve().parents[1]

StderrEmitter = Callable[[str], None]


@dataclass
class AdapterOutcome:
    converged: bool
    summary_metrics_si: dict[str, Any]
    log_text: str
    sandbox_mode: str
    scalar_field: dict[str, Any] | None = None
    artifacts: list[dict[str, Any]] = field(default_factory=list)


class SolverAdapter(ABC):
    name: str

    @abstractmethod
    def check_health(self) -> dict[str, Any]:
        """Returns best-effort availability/version metadata without invoking a solve."""

    @abstractmethod
    def run(
        self,
        spec: dict[str, Any],
        work_dir: Path,
        staging_dir: Path,
        emit_stderr: StderrEmitter,
    ) -> AdapterOutcome:
        """Runs one validated job inside an isolated temp `work_dir`."""


def prefixed_emitter(prefix: str, emit_stderr: StderrEmitter) -> Callable[[str], None]:
    def _emit(line: str) -> None:
        emit_stderr(f"[{prefix}] {line}")

    return _emit


def resolve_binary(name: str) -> str | None:
    return shutil.which(name)


def binary_binds(binary_path: str | None) -> list[tuple[Path, Path]]:
    """Binds a non-`/usr` toolchain prefix so bwrap can exec it read-only."""
    if not binary_path:
        return []
    resolved = Path(binary_path).resolve()
    if str(resolved).startswith("/usr"):
        return []
    return [(resolved.parent, resolved.parent)]


def binary_versions(binaries: Iterable[tuple[str, list[str]]]) -> dict[str, str]:
    import subprocess

    versions: dict[str, str] = {}
    for name, args in binaries:
        path = shutil.which(name)
        if path is None:
            continue
        try:
            proc = subprocess.run(
                [path, *args],
                capture_output=True,
                text=True,
                timeout=2,
                check=False,
            )
            text = (proc.stdout or proc.stderr or "").strip().splitlines()
            versions[name] = text[0][:200] if text else path
        except (OSError, subprocess.SubprocessError):
            versions[name] = path
    return versions


def run_sandboxed(
    cmd_inside: list[str],
    *,
    spec: dict[str, Any],
    job_tmp: Path,
    stderr_prefix: str,
    emit_stderr: StderrEmitter,
    extra_ro_binds: Iterable[tuple[Path, Path]] = (),
    extra_env: dict[str, str] | None = None,
) -> SandboxResult:
    limits = spec["limits"]
    timeout_ms = int(limits["timeout_ms"])
    env = {"OMP_NUM_THREADS": str(int(limits["max_threads"]))}
    if extra_env:
        env.update(extra_env)
    return run_in_sandbox(
        cmd_inside=cmd_inside,
        job_tmp=job_tmp,
        venv_dir=VENV_DIR,
        runner_dir=RUNNER_DIR,
        timeout_ms=timeout_ms,
        rlimit_as_bytes=4 * 1024**3,
        rlimit_cpu_sec=max(10, timeout_ms // 1000 + 5),
        extra_ro_binds=extra_ro_binds,
        extra_env=env,
        niceness=int(limits["niceness"]),
        max_memory_mib=int(limits["max_memory_mib"]),
        on_stderr_line=prefixed_emitter(stderr_prefix, emit_stderr),
    )


def stage_outputs(
    work_dir: Path,
    staging_dir: Path,
    specs: list[StagedFileSpec],
    *,
    sandbox_mode: str,
) -> list[dict[str, Any]]:
    return stage_artifacts(
        job_out_dir=work_dir / "out",
        staging_dir=staging_dir,
        specs=specs,
        sandbox_mode=sandbox_mode,
    )
