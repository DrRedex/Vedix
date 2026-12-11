"""Fail-closed Linux bubblewrap (bwrap) sandbox launcher and resource guardrails."""

from __future__ import annotations

import os
import resource
import shutil
import signal
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Iterable

from .errors import ErrorCode, ToolError

DEFAULT_FSIZE_BYTES = 256 * 1024 * 1024  # 256 MiB per file
DEFAULT_NOFILE = 512


@dataclass(frozen=True)
class SandboxResult:
    returncode: int
    stdout: str
    stderr: str
    sandbox_mode: str
    duration_ms: int


def detect_bwrap() -> str | None:
    return shutil.which("bwrap")


def _allow_unsandboxed_dev() -> bool:
    return os.environ.get("VEDI_ALLOW_UNSANDBOXED_DEV") == "1"


def _make_rlimit_preexec(
    rlimit_cpu_sec: int,
    rlimit_as_bytes: int,
    rlimit_fsize_bytes: int,
    rlimit_nofile: int,
):
    def _apply() -> None:
        resource.setrlimit(resource.RLIMIT_CPU, (rlimit_cpu_sec, rlimit_cpu_sec))
        resource.setrlimit(resource.RLIMIT_AS, (rlimit_as_bytes, rlimit_as_bytes))
        resource.setrlimit(resource.RLIMIT_FSIZE, (rlimit_fsize_bytes, rlimit_fsize_bytes))
        resource.setrlimit(resource.RLIMIT_NOFILE, (rlimit_nofile, rlimit_nofile))

    return _apply


def _prepare_job_dirs(job_tmp: Path) -> None:
    for sub in ("in", "out", "tmp", ".config", ".cache", ".local/share"):
        (job_tmp / sub).mkdir(parents=True, exist_ok=True)


def _build_bwrap_args(
    *,
    bwrap_path: str,
    cmd_inside: list[str],
    job_tmp: Path,
    venv_dir: Path,
    runner_dir: Path,
    extra_ro_binds: Iterable[tuple[Path, Path]],
    extra_env: dict[str, str],
) -> list[str]:
    args: list[str] = [
        bwrap_path,
        "--unshare-net",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
        "--ro-bind",
        "/usr",
        "/usr",
    ]

    for root_link in ("/bin", "/sbin", "/lib", "/lib64"):
        p = Path(root_link)
        if p.is_symlink():
            args.extend(["--symlink", os.readlink(p), root_link])
        elif p.is_dir():
            args.extend(["--ro-bind", root_link, root_link])

    for etc_entry in (
        "/etc/ld.so.cache",
        "/etc/ld.so.conf",
        "/etc/ld.so.conf.d",
        "/etc/fonts",
        "/etc/alternatives",
        "/etc/localtime",
        "/etc/ssl/certs",
        "/etc/nsswitch.conf",
    ):
        args.extend(["--ro-bind-try", etc_entry, etc_entry])

    # Bind underlying uv/system Python installation if outside /usr so .venv/bin/python resolves.
    venv_python = venv_dir / "bin" / "python"
    if venv_python.exists() or venv_python.is_symlink():
        real_py = venv_python.resolve()
        real_base = real_py.parent.parent
        bound_bases: set[Path] = set()
        if not str(real_base).startswith("/usr") and real_base.exists():
            args.extend(["--ro-bind", str(real_base), str(real_base)])
            bound_bases.add(real_base)
        if venv_python.is_symlink():
            raw_target = Path(os.readlink(venv_python))
            if not raw_target.is_absolute():
                raw_target = (venv_python.parent / raw_target)
            link_base = raw_target.parent.parent
            if (
                not str(link_base).startswith("/usr")
                and link_base not in bound_bases
                and real_base.exists()
            ):
                args.extend(["--ro-bind", str(real_base), str(link_base)])

    args.extend(["--ro-bind", str(venv_dir), "/opt/venv"])
    args.extend(["--ro-bind", str(runner_dir), "/opt/runner"])

    for src, dst in extra_ro_binds:
        if src.exists():
            args.extend(["--ro-bind", str(src), str(dst)])

    args.extend([
        "--bind",
        str(job_tmp),
        "/work",
        "--chdir",
        "/work",
        "--setenv",
        "PATH",
        "/opt/venv/bin:/usr/bin:/bin",
        "--setenv",
        "HOME",
        "/work",
        "--setenv",
        "TMPDIR",
        "/work/tmp",
        "--setenv",
        "XDG_CONFIG_HOME",
        "/work/.config",
        "--setenv",
        "XDG_CACHE_HOME",
        "/work/.cache",
        "--setenv",
        "XDG_DATA_HOME",
        "/work/.local/share",
        "--setenv",
        "PYTHONDONTWRITEBYTECODE",
        "1",
        "--setenv",
        "PYTHONNOUSERSITE",
        "1",
        "--setenv",
        "OMP_NUM_THREADS",
        "2",
        "--setenv",
        "MALLOC_ARENA_MAX",
        "2",
    ])

    for k, v in extra_env.items():
        args.extend(["--setenv", k, v])

    args.extend(cmd_inside)
    return args


def _run_subprocess_guarded(
    cmd: list[str],
    *,
    cwd: Path,
    env: dict[str, str] | None,
    timeout_ms: int,
    rlimit_cpu_sec: int,
    rlimit_as_bytes: int,
    sandbox_mode: str,
) -> tuple[int, str, str, int]:
    t0 = time.monotonic()
    cpu_multiplier = max(1, min(8, os.cpu_count() or 4))
    effective_cpu_sec = max(rlimit_cpu_sec, ((timeout_ms // 1000) + 5) * cpu_multiplier)
    proc = subprocess.Popen(
        cmd,
        cwd=str(cwd),
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        start_new_session=True,
        preexec_fn=_make_rlimit_preexec(
            rlimit_cpu_sec=effective_cpu_sec,
            rlimit_as_bytes=rlimit_as_bytes,
            rlimit_fsize_bytes=DEFAULT_FSIZE_BYTES,
            rlimit_nofile=DEFAULT_NOFILE,
        ),
    )
    try:
        stdout, stderr = proc.communicate(timeout=max(0.1, timeout_ms / 1000.0))
    except subprocess.TimeoutExpired as exc:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        out_part, err_part = proc.communicate()
        elapsed = int((time.monotonic() - t0) * 1000)
        raise ToolError(
            error_code=ErrorCode.TIMEOUT,
            message=f"Sandboxed compile exceeded wall-clock timeout ({timeout_ms} ms)",
            traceback=(err_part or out_part or str(exc)),
            repair_hints=[
                "Simplify geometry/board complexity or remove infinite loops so compilation finishes within timeout."
            ],
            sandbox_mode=sandbox_mode,
        ) from exc
    elapsed = int((time.monotonic() - t0) * 1000)
    return proc.returncode, stdout, stderr, elapsed


def run_in_sandbox(
    *,
    cmd_inside: list[str],
    job_tmp: Path,
    venv_dir: Path,
    runner_dir: Path,
    timeout_ms: int = 45_000,
    rlimit_as_bytes: int = 4 * 1024**3,
    rlimit_cpu_sec: int = 60,
    extra_ro_binds: Iterable[tuple[Path, Path]] = (),
    extra_env: dict[str, str] | None = None,
) -> SandboxResult:
    """Execute `cmd_inside` in a fail-closed Linux `bwrap` sandbox with `/work` writable."""
    _prepare_job_dirs(job_tmp)
    extra_env = dict(extra_env or {})
    allow_dev = _allow_unsandboxed_dev()
    bwrap_path = detect_bwrap()

    if sys.platform == "linux":
        if not bwrap_path:
            if not allow_dev:
                raise ToolError(
                    error_code=ErrorCode.SANDBOX_VIOLATION,
                    message="bubblewrap (`bwrap`) is required on Linux and was not found on PATH",
                    repair_hints=["Install bubblewrap (`bwrap`) on the host."],
                    sandbox_mode="none",
                )
        else:
            bwrap_cmd = _build_bwrap_args(
                bwrap_path=bwrap_path,
                cmd_inside=cmd_inside,
                job_tmp=job_tmp,
                venv_dir=venv_dir,
                runner_dir=runner_dir,
                extra_ro_binds=extra_ro_binds,
                extra_env=extra_env,
            )
            rc, stdout, stderr, elapsed = _run_subprocess_guarded(
                bwrap_cmd,
                cwd=job_tmp,
                env=None,
                timeout_ms=timeout_ms,
                rlimit_cpu_sec=rlimit_cpu_sec,
                rlimit_as_bytes=rlimit_as_bytes,
                sandbox_mode="bwrap",
            )
            # Detect bwrap itself failing to set up namespaces (fail-closed unless dev override).
            if rc != 0 and any(
                line.lstrip().startswith("bwrap:") for line in stderr.splitlines()
            ):
                if not allow_dev:
                    raise ToolError(
                        error_code=ErrorCode.SANDBOX_VIOLATION,
                        message="bubblewrap failed to initialize sandbox namespaces",
                        traceback=stderr,
                        repair_hints=[
                            "Ensure unprivileged user namespaces are enabled on this Linux host (or set VEDI_ALLOW_UNSANDBOXED_DEV=1 in nested CI only)."
                        ],
                        sandbox_mode="none",
                    )
            else:
                return SandboxResult(
                    returncode=rc,
                    stdout=stdout,
                    stderr=stderr,
                    sandbox_mode="bwrap",
                    duration_ms=elapsed,
                )
    elif not allow_dev:
        raise ToolError(
            error_code=ErrorCode.SANDBOX_VIOLATION,
            message=f"Fail-closed bwrap sandbox is unsupported on platform `{sys.platform}` without VEDI_ALLOW_UNSANDBOXED_DEV=1",
            sandbox_mode="none",
        )

    # Explicit dev override path (never reached on Linux unless VEDI_ALLOW_UNSANDBOXED_DEV=1).
    mapped_cmd = []
    for arg in cmd_inside:
        if arg.startswith("/opt/venv/"):
            mapped_cmd.append(str(venv_dir / arg[len("/opt/venv/") :]))
        elif arg.startswith("/opt/runner/"):
            mapped_cmd.append(str(runner_dir / arg[len("/opt/runner/") :]))
        elif arg == "/work":
            mapped_cmd.append(str(job_tmp))
        elif arg.startswith("/work/"):
            mapped_cmd.append(str(job_tmp / arg[len("/work/") :]))
        else:
            mapped_cmd.append(arg)

    dev_env = {
        "PATH": f"{venv_dir / 'bin'}:{os.environ.get('PATH', '/usr/bin:/bin')}",
        "HOME": str(job_tmp),
        "TMPDIR": str(job_tmp / "tmp"),
        "XDG_CONFIG_HOME": str(job_tmp / ".config"),
        "XDG_CACHE_HOME": str(job_tmp / ".cache"),
        "XDG_DATA_HOME": str(job_tmp / ".local" / "share"),
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONNOUSERSITE": "1",
        "OMP_NUM_THREADS": "2",
        "MALLOC_ARENA_MAX": "2",
        **extra_env,
    }
    rc, stdout, stderr, elapsed = _run_subprocess_guarded(
        mapped_cmd,
        cwd=job_tmp,
        env=dev_env,
        timeout_ms=timeout_ms,
        rlimit_cpu_sec=rlimit_cpu_sec,
        rlimit_as_bytes=rlimit_as_bytes,
        sandbox_mode="unsandboxed_dev_override",
    )
    return SandboxResult(
        returncode=rc,
        stdout=stdout,
        stderr=stderr,
        sandbox_mode="unsandboxed_dev_override",
        duration_ms=elapsed,
    )
