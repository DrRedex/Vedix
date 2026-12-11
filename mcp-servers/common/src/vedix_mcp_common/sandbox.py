"""Fail-closed Linux bubblewrap (bwrap) sandbox launcher and resource guardrails."""

from __future__ import annotations

import os
import resource
import shutil
import signal
import subprocess
import sys
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Iterable

from .errors import ErrorCode, ToolError

DEFAULT_FSIZE_BYTES = 256 * 1024 * 1024  # 256 MiB per file
DEFAULT_NOFILE = 512
DEFAULT_MEMORY_HEADROOM_MIB = 16_384
RSS_MONITOR_INTERVAL_SEC = 0.05
PROCESS_GROUP_GRACE_SEC = 0.5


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
    return os.environ.get("VEDIX_ALLOW_UNSANDBOXED_DEV") == "1"


def _validate_guardrail_args(niceness: int, max_memory_mib: int | None) -> None:
    if (
        not isinstance(niceness, int)
        or isinstance(niceness, bool)
        or not 0 <= niceness <= 19
    ):
        raise ToolError(
            error_code=ErrorCode.INVALID_SPEC,
            message=f"`niceness` must be an integer in 0..=19 (got {niceness!r})",
        )
    if max_memory_mib is not None and (
        not isinstance(max_memory_mib, int)
        or isinstance(max_memory_mib, bool)
        or max_memory_mib <= 0
    ):
        raise ToolError(
            error_code=ErrorCode.INVALID_SPEC,
            message=f"`max_memory_mib` must be a positive integer (got {max_memory_mib!r})",
        )


def _make_rlimit_preexec(
    rlimit_cpu_sec: int,
    rlimit_as_bytes: int,
    rlimit_fsize_bytes: int,
    rlimit_nofile: int,
    niceness: int = 0,
):
    def _apply() -> None:
        resource.setrlimit(resource.RLIMIT_CPU, (rlimit_cpu_sec, rlimit_cpu_sec))
        resource.setrlimit(resource.RLIMIT_AS, (rlimit_as_bytes, rlimit_as_bytes))
        resource.setrlimit(resource.RLIMIT_FSIZE, (rlimit_fsize_bytes, rlimit_fsize_bytes))
        resource.setrlimit(resource.RLIMIT_NOFILE, (rlimit_nofile, rlimit_nofile))
        if niceness:
            os.nice(niceness)

    return _apply


def _read_process_table() -> dict[int, tuple[int, int]]:
    """Returns `pid -> (ppid, pgrp)` for every readable `/proc` entry."""
    table: dict[int, tuple[int, int]] = {}
    try:
        proc_entries = os.scandir("/proc")
    except OSError:
        return table
    with proc_entries:
        for entry in proc_entries:
            if not entry.name.isdigit():
                continue
            try:
                with open(
                    f"/proc/{entry.name}/stat", encoding="utf-8", errors="replace"
                ) as handle:
                    stat = handle.read()
            except OSError:
                continue
            # Fields 4/5 (ppid/pgrp) follow the comm field, which may contain spaces/parens.
            rparen = stat.rfind(")")
            if rparen < 0:
                continue
            fields = stat[rparen + 2 :].split()
            if len(fields) < 3:
                continue
            try:
                table[int(entry.name)] = (int(fields[1]), int(fields[2]))
            except ValueError:
                continue
    return table


def _process_group_members(pgid: int, root_pid: int | None = None) -> set[int]:
    """PIDs in `pgid`, plus every descendant of `root_pid` (for bwrap's `--new-session`)."""
    table = _read_process_table()
    members = {pid for pid, (_, process_group) in table.items() if process_group == pgid}
    if root_pid is not None:
        children: dict[int, list[int]] = {}
        for pid, (ppid, _) in table.items():
            children.setdefault(ppid, []).append(pid)
        visited: set[int] = set()
        stack = [root_pid]
        while stack:
            pid = stack.pop()
            if pid in visited:
                continue
            visited.add(pid)
            members.add(pid)
            stack.extend(children.get(pid, ()))
    return members


def _process_group_rss_kib(pgid: int, root_pid: int | None = None) -> int:
    """Sums `VmRSS` across the process group and (optionally) `root_pid` descendants."""
    total_kib = 0
    for pid in _process_group_members(pgid, root_pid):
        try:
            with open(f"/proc/{pid}/status", encoding="utf-8", errors="replace") as handle:
                status = handle.read()
        except OSError:
            continue
        for line in status.splitlines():
            if not line.startswith("VmRSS:"):
                continue
            parts = line.split()
            if len(parts) >= 2:
                try:
                    total_kib += int(parts[1])
                except ValueError:
                    pass
            break
    return total_kib


def _process_group_alive(pgid: int) -> bool:
    try:
        os.killpg(pgid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False
    return True


def _signal_targets(pids: set[int], pgid: int, sig: int) -> None:
    for target in sorted({pgid, *pids}):
        try:
            if target == pgid:
                os.killpg(target, sig)
            else:
                os.kill(target, sig)
        except ProcessLookupError:
            continue
        except OSError:
            continue


def _any_pid_alive(pids: set[int]) -> bool:
    for pid in pids:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            continue
        except PermissionError:
            return True
        except OSError:
            continue
        else:
            return True
    return False


def _terminate_process_group(
    pgid: int,
    grace_sec: float = PROCESS_GROUP_GRACE_SEC,
    *,
    root_pid: int | None = None,
) -> None:
    """Terminates `pgid` and `root_pid` descendants (SIGTERM, grace, then SIGKILL).

    bwrap runs the sandboxed command inside a child PID namespace and `--new-session` gives it
    a *different* process group from the bwrap supervisor. Walking `root_pid` descendants keeps
    RSS accounting and teardown correct even when that happens.
    """
    known = _process_group_members(pgid, root_pid)
    if not known and not _process_group_alive(pgid):
        return
    _signal_targets(known, pgid, signal.SIGTERM)

    deadline = time.monotonic() + grace_sec
    while time.monotonic() < deadline:
        # Keep every PID discovered so far: after the bwrap supervisor exits, sandboxed
        # descendants may be reparented and no longer reachable from `root_pid`.
        known |= _process_group_members(pgid, root_pid)
        if not _any_pid_alive(known) and not _process_group_alive(pgid):
            return
        time.sleep(0.02)

    known |= _process_group_members(pgid, root_pid)
    _signal_targets(known, pgid, signal.SIGKILL)


def _pump_stream(
    stream,
    sink: list[str],
    on_line: Callable[[str], None] | None,
) -> None:
    """Drains one pipe on a background thread while optionally streaming lines live."""
    try:
        for line in iter(stream.readline, ""):
            sink.append(line)
            if on_line is not None:
                try:
                    on_line(line.rstrip("\n"))
                except Exception:
                    # A broken observer callback must never deadlock the child's pipe.
                    pass
    except (OSError, ValueError):
        pass
    finally:
        try:
            stream.close()
        except OSError:
            pass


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
    niceness: int = 0,
    max_memory_mib: int | None = None,
    on_stderr_line: Callable[[str], None] | None = None,
) -> tuple[int, str, str, int]:
    _validate_guardrail_args(niceness, max_memory_mib)
    t0 = time.monotonic()
    cpu_multiplier = max(1, min(8, os.cpu_count() or 4))
    effective_cpu_sec = max(rlimit_cpu_sec, ((timeout_ms // 1000) + 5) * cpu_multiplier)

    effective_rlimit_as = rlimit_as_bytes
    if max_memory_mib is not None:
        # libgomp/OpenMP reserve large virtual arenas; keep a generous RLIMIT_AS headroom and
        # enforce the real RSS ceiling with the parent monitor below.
        effective_rlimit_as = max(max_memory_mib * 4, DEFAULT_MEMORY_HEADROOM_MIB) * 1024**2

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
            rlimit_as_bytes=effective_rlimit_as,
            rlimit_fsize_bytes=DEFAULT_FSIZE_BYTES,
            rlimit_nofile=DEFAULT_NOFILE,
            niceness=niceness,
        ),
    )
    pgid = proc.pid
    stdout_parts: list[str] = []
    stderr_parts: list[str] = []
    stdout_thread = threading.Thread(
        target=_pump_stream,
        args=(proc.stdout, stdout_parts, None),
        name="vedix-sandbox-stdout",
        daemon=True,
    )
    stderr_thread = threading.Thread(
        target=_pump_stream,
        args=(proc.stderr, stderr_parts, on_stderr_line),
        name="vedix-sandbox-stderr",
        daemon=True,
    )
    stdout_thread.start()
    stderr_thread.start()

    timed_out = False
    memory_exceeded = False
    deadline = time.monotonic() + max(0.1, timeout_ms / 1000.0)
    try:
        while True:
            if proc.poll() is not None:
                break
            if time.monotonic() >= deadline:
                timed_out = True
                break
            if (
                max_memory_mib is not None
                and _process_group_rss_kib(pgid, proc.pid) > max_memory_mib * 1024
            ):
                memory_exceeded = True
                break
            time.sleep(RSS_MONITOR_INTERVAL_SEC)
    except BaseException:
        _terminate_process_group(pgid, root_pid=proc.pid)
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            pass
        stdout_thread.join(timeout=2.0)
        stderr_thread.join(timeout=2.0)
        raise

    if timed_out or memory_exceeded:
        _terminate_process_group(pgid, root_pid=proc.pid)
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            pass
        stdout_thread.join(timeout=2.0)
        stderr_thread.join(timeout=2.0)
        out_part = "".join(stdout_parts)
        err_part = "".join(stderr_parts)
        elapsed = int((time.monotonic() - t0) * 1000)
        if memory_exceeded:
            raise ToolError(
                error_code=ErrorCode.MEMORY_LIMIT_EXCEEDED,
                message=(
                    "Sandboxed process group exceeded the RSS limit "
                    f"({max_memory_mib} MiB); the entire process group was terminated"
                ),
                traceback=(err_part or out_part),
                repair_hints=[
                    "Reduce solver mesh density / thread count or raise `limits.max_memory_mib`."
                ],
                sandbox_mode=sandbox_mode,
            )
        raise ToolError(
            error_code=ErrorCode.TIMEOUT,
            message=f"Sandboxed process exceeded wall-clock timeout ({timeout_ms} ms)",
            traceback=(err_part or out_part),
            repair_hints=[
                "Simplify geometry/board complexity or remove infinite loops so execution finishes within timeout."
            ],
            sandbox_mode=sandbox_mode,
        )

    try:
        proc.wait(timeout=2.0)
    except subprocess.TimeoutExpired:
        _terminate_process_group(pgid, root_pid=proc.pid)
        proc.wait()
    stdout_thread.join(timeout=5.0)
    stderr_thread.join(timeout=5.0)
    # Reap any background grandchildren that outlived the direct child.
    _terminate_process_group(pgid)
    elapsed = int((time.monotonic() - t0) * 1000)
    return proc.returncode, "".join(stdout_parts), "".join(stderr_parts), elapsed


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
    niceness: int = 0,
    max_memory_mib: int | None = None,
    on_stderr_line: Callable[[str], None] | None = None,
) -> SandboxResult:
    """Execute `cmd_inside` in a fail-closed Linux `bwrap` sandbox with `/work` writable.

    `niceness` is applied with `os.nice` in the child. `max_memory_mib` enforces a real RSS
    ceiling (not just virtual address space) by monitoring every PID in the child's process
    group. `on_stderr_line` receives each stderr line live while stdout is drained concurrently.
    """
    _validate_guardrail_args(niceness, max_memory_mib)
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
                niceness=niceness,
                max_memory_mib=max_memory_mib,
                on_stderr_line=on_stderr_line,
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
                            "Ensure unprivileged user namespaces are enabled on this Linux host (or set VEDIX_ALLOW_UNSANDBOXED_DEV=1 in nested CI only)."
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
            message=f"Fail-closed bwrap sandbox is unsupported on platform `{sys.platform}` without VEDIX_ALLOW_UNSANDBOXED_DEV=1",
            sandbox_mode="none",
        )

    # Explicit dev override path (never reached on Linux unless VEDIX_ALLOW_UNSANDBOXED_DEV=1).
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
        niceness=niceness,
        max_memory_mib=max_memory_mib,
        on_stderr_line=on_stderr_line,
    )
    return SandboxResult(
        returncode=rc,
        stdout=stdout,
        stderr=stderr,
        sandbox_mode="unsandboxed_dev_override",
        duration_ms=elapsed,
    )
