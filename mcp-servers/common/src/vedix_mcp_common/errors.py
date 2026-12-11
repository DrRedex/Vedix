"""Uniform structured MCP error codes and CallToolResult builders."""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from typing import Any

MAX_TRACEBACK_BYTES = 32_768


class ErrorCode:
    SYNTAX_ERROR = "SYNTAX_ERROR"
    MISSING_PARAMS_HEADER = "MISSING_PARAMS_HEADER"
    SANDBOX_VIOLATION = "SANDBOX_VIOLATION"
    KERNEL_ERROR = "KERNEL_ERROR"
    TOOLCHAIN_MISSING = "TOOLCHAIN_MISSING"
    ERC_DRC_FAILED = "ERC_DRC_FAILED"
    SCHEMA_VALIDATION_ERROR = "SCHEMA_VALIDATION_ERROR"
    TIMEOUT = "TIMEOUT"
    MEMORY_LIMIT_EXCEEDED = "MEMORY_LIMIT_EXCEEDED"
    INVALID_SPEC = "INVALID_SPEC"
    NOT_IMPLEMENTED_BACKEND = "NOT_IMPLEMENTED_BACKEND"
    INTERNAL_ERROR = "INTERNAL_ERROR"


def truncate_utf8(text: str, max_bytes: int = MAX_TRACEBACK_BYTES) -> str:
    """Truncate a UTF-8 string cleanly at `max_bytes` without splitting codepoints."""
    if not text:
        return ""
    encoded = text.encode("utf-8", errors="replace")
    if len(encoded) <= max_bytes:
        return text
    marker = "\n...[truncated]"
    budget = max(0, max_bytes - len(marker.encode("utf-8")))
    sliced = encoded[:budget].decode("utf-8", errors="ignore")
    return f"{sliced}{marker}"


@dataclass
class ToolError(Exception):
    error_code: str
    message: str
    line: int | None = None
    column: int | None = None
    traceback: str = ""
    diagnostics: list[dict[str, Any]] = field(default_factory=list)
    repair_hints: list[str] = field(default_factory=list)
    sandbox_mode: str = "none"

    def __str__(self) -> str:
        return f"[{self.error_code}] {self.message}"

    def to_payload(self, duration_ms: int) -> dict[str, Any]:
        return {
            "ok": False,
            "error_code": self.error_code,
            "code": self.error_code,
            "message": self.message,
            "line": self.line,
            "column": self.column,
            "traceback": truncate_utf8(self.traceback, MAX_TRACEBACK_BYTES),
            "diagnostics": list(self.diagnostics),
            "repair_hints": list(self.repair_hints),
            "sandbox_mode": self.sandbox_mode,
            "duration_ms": int(duration_ms),
        }


def make_error_result(err: ToolError, duration_ms: int) -> dict[str, Any]:
    payload = err.to_payload(duration_ms)
    return {
        "content": [{"type": "text", "text": json.dumps(payload, indent=2)}],
        "isError": True,
        "structuredContent": payload,
    }


def make_success_result(
    payload: dict[str, Any], summary_text: str | None = None
) -> dict[str, Any]:
    text = summary_text if summary_text is not None else json.dumps(payload, indent=2)
    return {
        "content": [{"type": "text", "text": text}],
        "isError": False,
        "structuredContent": payload,
    }
