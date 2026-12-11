"""Newline-delimited stdio JSON-RPC 2.0 MCP server compatible with harness-mcp."""

from __future__ import annotations

import json
import sys
import time
import traceback
from dataclasses import dataclass
from typing import Any, Callable

from .errors import ErrorCode, ToolError, make_error_result

PROTOCOL_VERSION = "2024-11-05"


@dataclass(frozen=True)
class ToolDefinition:
    name: str
    description: str
    input_schema: dict[str, Any]
    handler: Callable[[dict[str, Any]], dict[str, Any]]

    def to_mcp_spec(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
        }


class StdioMcpServer:
    def __init__(
        self,
        *,
        server_name: str,
        server_version: str = "0.1.0",
        tools: list[ToolDefinition] | None = None,
    ) -> None:
        self.server_name = server_name
        self.server_version = server_version
        self._tools: dict[str, ToolDefinition] = {}
        for tool in tools or []:
            self.register_tool(tool)

    def register_tool(self, tool: ToolDefinition) -> None:
        self._tools[tool.name] = tool

    def handle_message(self, raw_line: str) -> dict[str, Any] | None:
        try:
            msg = json.loads(raw_line)
        except json.JSONDecodeError as exc:
            return {
                "jsonrpc": "2.0",
                "id": None,
                "error": {"code": -32700, "message": f"parse error: {exc}"},
            }

        if not isinstance(msg, dict):
            return {
                "jsonrpc": "2.0",
                "id": None,
                "error": {"code": -32600, "message": "invalid request object"},
            }

        method = msg.get("method", "")
        req_id = msg.get("id")
        params = msg.get("params")

        if method == "initialize":
            if req_id is None:
                return None
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {"tools": {}},
                    "serverInfo": {
                        "name": self.server_name,
                        "version": self.server_version,
                    },
                },
            }

        if method in ("notifications/initialized", "notifications/cancelled"):
            return None

        if method == "ping":
            if req_id is None:
                return None
            return {"jsonrpc": "2.0", "id": req_id, "result": {}}

        if method == "tools/list":
            if req_id is None:
                return None
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"tools": [t.to_mcp_spec() for t in self._tools.values()]},
            }

        if method == "tools/call":
            if req_id is None:
                return None
            if not isinstance(params, dict):
                return {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32602, "message": "params must be an object"},
                }
            tool_name = params.get("name", "")
            arguments = params.get("arguments")
            if arguments is None:
                arguments = {}
            if not isinstance(arguments, dict):
                return {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32602, "message": "arguments must be an object"},
                }
            tool = self._tools.get(tool_name)
            if tool is None:
                return {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32601, "message": f"unknown tool: {tool_name}"},
                }

            t0 = time.monotonic()
            try:
                result = tool.handler(arguments)
            except ToolError as exc:
                elapsed = int((time.monotonic() - t0) * 1000)
                result = make_error_result(exc, elapsed)
            except Exception as exc:
                elapsed = int((time.monotonic() - t0) * 1000)
                result = make_error_result(
                    ToolError(
                        error_code=ErrorCode.INTERNAL_ERROR,
                        message=f"Unhandled server error in `{tool_name}`: {exc}",
                        traceback=traceback.format_exc(),
                    ),
                    elapsed,
                )
            return {"jsonrpc": "2.0", "id": req_id, "result": result}

        if req_id is None:
            return None
        return {
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": -32601, "message": f"method not found: {method}"},
        }

    def run_stdio(self) -> None:
        print(
            f"{self.server_name}: ready on stdio (protocol {PROTOCOL_VERSION})",
            file=sys.stderr,
            flush=True,
        )
        for line in sys.stdin:
            stripped = line.strip()
            if not stripped:
                continue
            resp = self.handle_message(stripped)
            if resp is not None:
                sys.stdout.write(json.dumps(resp, separators=(",", ":")) + "\n")
                sys.stdout.flush()
