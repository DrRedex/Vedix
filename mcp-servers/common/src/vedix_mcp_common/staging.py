"""Trusted outer staging-dir artifact validator, copier, and BLAKE3 hasher."""

from __future__ import annotations

import os
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from blake3 import blake3

from .errors import ErrorCode, ToolError

INLINE_UTF8_MAX_BYTES = 65_536
DEFAULT_MAX_ARTIFACT_BYTES = 128 * 1024 * 1024


@dataclass(frozen=True)
class StagedFileSpec:
    filename: str
    kind: str
    logical_name: str
    mime_type: str
    is_binary: bool = True
    allow_inline: bool = False
    required: bool = True
    max_bytes: int = DEFAULT_MAX_ARTIFACT_BYTES


def _ensure_no_symlinks(root: Path) -> None:
    if root.is_symlink():
        raise ToolError(
            error_code=ErrorCode.SANDBOX_VIOLATION,
            message=f"Symlink not permitted for sandbox output root: {root}",
        )
    if not root.exists():
        return
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dp = Path(dirpath)
        for name in dirnames + filenames:
            entry = dp / name
            if entry.is_symlink():
                raise ToolError(
                    error_code=ErrorCode.SANDBOX_VIOLATION,
                    message=f"Symlink escape detected in sandbox output directory: {entry.name}",
                    repair_hints=["Untrusted scripts must never create symlinks inside /work/out."],
                )


def _validate_filename(filename: str) -> None:
    if not filename or "/" in filename or "\\" in filename or filename in (".", ".."):
        raise ToolError(
            error_code=ErrorCode.SANDBOX_VIOLATION,
            message=f"Invalid artifact filename `{filename}`",
        )


def validate_staging_dir(staging_dir_raw: str) -> Path:
    if not staging_dir_raw or not isinstance(staging_dir_raw, str):
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message="`staging_dir` is required and must be a directory path",
        )
    staging_dir = Path(staging_dir_raw)
    if staging_dir.is_symlink():
        raise ToolError(
            error_code=ErrorCode.SANDBOX_VIOLATION,
            message="`staging_dir` must not be a symlink",
        )
    staging_dir.mkdir(parents=True, exist_ok=True)
    if not staging_dir.is_dir():
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message=f"`staging_dir` is not a directory: {staging_dir}",
        )
    return staging_dir.resolve()


def stage_artifacts(
    *,
    job_out_dir: Path,
    staging_dir: Path,
    specs: list[StagedFileSpec],
    sandbox_mode: str = "bwrap",
) -> list[dict[str, Any]]:
    """Validate outputs in `job_out_dir`, copy safely to `staging_dir`, and compute BLAKE3 hashes."""
    _ensure_no_symlinks(job_out_dir)
    if staging_dir.is_symlink() or not staging_dir.is_dir():
        raise ToolError(
            error_code=ErrorCode.SANDBOX_VIOLATION,
            message=f"Invalid staging directory: {staging_dir}",
            sandbox_mode=sandbox_mode,
        )

    resolved_out = job_out_dir.resolve()
    resolved_staging = staging_dir.resolve()
    descriptors: list[dict[str, Any]] = []

    for spec in specs:
        _validate_filename(spec.filename)
        src = job_out_dir / spec.filename
        if src.is_symlink():
            raise ToolError(
                error_code=ErrorCode.SANDBOX_VIOLATION,
                message=f"Symlink rejected for output `{spec.filename}`",
                sandbox_mode=sandbox_mode,
            )
        if not src.exists():
            if spec.required:
                raise ToolError(
                    error_code=ErrorCode.KERNEL_ERROR,
                    message=f"Expected output artifact `{spec.filename}` was not produced",
                    sandbox_mode=sandbox_mode,
                )
            continue

        resolved_src = src.resolve()
        if resolved_src.parent != resolved_out or not resolved_src.is_file():
            raise ToolError(
                error_code=ErrorCode.SANDBOX_VIOLATION,
                message=f"Path traversal or non-regular file rejected for `{spec.filename}`",
                sandbox_mode=sandbox_mode,
            )

        data = resolved_src.read_bytes()
        if len(data) > spec.max_bytes:
            raise ToolError(
                error_code=ErrorCode.KERNEL_ERROR,
                message=f"Artifact `{spec.filename}` ({len(data)} bytes) exceeds max allowed size ({spec.max_bytes} bytes)",
                sandbox_mode=sandbox_mode,
            )

        dest = resolved_staging / spec.filename
        if dest.is_symlink():
            raise ToolError(
                error_code=ErrorCode.SANDBOX_VIOLATION,
                message=f"Destination `{dest}` is a symlink",
                sandbox_mode=sandbox_mode,
            )
        if dest.resolve(strict=False).parent != resolved_staging:
            raise ToolError(
                error_code=ErrorCode.SANDBOX_VIOLATION,
                message=f"Destination path escaped staging_dir for `{spec.filename}`",
                sandbox_mode=sandbox_mode,
            )

        tmp_dest = resolved_staging / f".tmp.{spec.filename}.{os.getpid()}"
        tmp_dest.write_bytes(data)
        os.replace(tmp_dest, dest)

        digest = blake3(data).hexdigest()
        inline_utf8: str | None = None
        if (not spec.is_binary) and spec.allow_inline and len(data) <= INLINE_UTF8_MAX_BYTES:
            try:
                inline_utf8 = data.decode("utf-8")
            except UnicodeDecodeError:
                inline_utf8 = None

        descriptors.append(
            {
                "kind": spec.kind,
                "logical_name": spec.logical_name,
                "filename": spec.filename,
                "mime_type": spec.mime_type,
                "size_bytes": len(data),
                "blake3_hex": digest,
                "staging_path": str(dest),
                "inline_utf8": inline_utf8,
            }
        )

    return descriptors
