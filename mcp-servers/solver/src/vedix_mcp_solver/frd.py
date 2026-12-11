"""Fixed-width CalculiX `.frd` ASCII result parser.

CalculiX writes negative floating-point values contiguously (for example
``-1.00000E+07-2.00000E+07``), so this parser never calls ``line.split()`` for numeric records.
It slices the exact 12-character columns used by the FRD format instead.
"""

from __future__ import annotations

import math
from dataclasses import dataclass, field
from pathlib import Path

from vedix_mcp_common import ErrorCode, ToolError

_VALUE_WIDTH = 12
_NODE_ID_START = 3
_NODE_ID_WIDTH = 10


@dataclass
class FrdResults:
    node_coordinates_m: dict[int, tuple[float, float, float]] = field(default_factory=dict)
    von_mises_pa: dict[int, float] = field(default_factory=dict)
    displacement_m: dict[int, float] = field(default_factory=dict)
    temperature_k: dict[int, float] = field(default_factory=dict)


def _fail(message: str) -> ToolError:
    return ToolError(
        error_code=ErrorCode.KERNEL_ERROR,
        message=f"Invalid CalculiX `.frd` result: {message}",
        repair_hints=["Re-run CalculiX and verify the `.frd` file was written completely."],
    )


def von_mises_stress(
    sxx: float, syy: float, szz: float, sxy: float, syz: float, szx: float
) -> float:
    """Von Mises equivalent stress in SI Pa from the six FRD stress components."""
    deviatoric = (
        (sxx - syy) ** 2
        + (syy - szz) ** 2
        + (szz - sxx) ** 2
        + 6.0 * (sxy * sxy + syz * syz + szx * szx)
    )
    return math.sqrt(max(0.0, 0.5 * deviatoric))


def _parse_record(line: str) -> tuple[int, list[float]] | None:
    if not line.lstrip().startswith("-1"):
        return None
    stripped = line.rstrip("\r\n")
    node_text = stripped[_NODE_ID_START : _NODE_ID_START + _NODE_ID_WIDTH].strip()
    data = stripped[_NODE_ID_START + _NODE_ID_WIDTH :]
    if not node_text.isdigit():
        # Tolerate a missing padding column while still using fixed 12-character value slices.
        marker = stripped.find("-1")
        cursor = marker + 2
        while cursor < len(stripped) and stripped[cursor].isspace():
            cursor += 1
        start = cursor
        while cursor < len(stripped) and stripped[cursor].isdigit():
            cursor += 1
        node_text = stripped[start:cursor]
        data = stripped[cursor:]
    if not node_text.isdigit():
        return None

    values: list[float] = []
    for offset in range(0, len(data), _VALUE_WIDTH):
        chunk = data[offset : offset + _VALUE_WIDTH].strip()
        if not chunk:
            continue
        try:
            parsed = float(chunk)
        except ValueError as exc:
            raise _fail(f"non-numeric fixed-width field {chunk!r}") from exc
        if not math.isfinite(parsed):
            raise _fail("non-finite value in fixed-width field")
        values.append(parsed)
    return int(node_text), values


def parse_frd_text(text: str, *, unit_scale: float = 1.0) -> FrdResults:
    """Parses node coordinates, displacement, von Mises stress, and NDTEMP blocks."""
    if not isinstance(unit_scale, (int, float)) or not math.isfinite(float(unit_scale)):
        raise _fail("unit_scale must be finite")
    results = FrdResults()
    block: str | None = None

    for raw_line in text.splitlines():
        stripped = raw_line.strip()
        if not stripped:
            continue
        if stripped.startswith("2C"):
            block = "NODES"
            continue
        if stripped.startswith("-4"):
            tokens = stripped.split()
            block = tokens[1].upper() if len(tokens) >= 2 else None
            continue
        if stripped.startswith("-3"):
            block = None
            continue
        if stripped.startswith("-5") or stripped.startswith("1P") or stripped.startswith("1U"):
            continue

        record = _parse_record(raw_line)
        if record is None:
            continue
        node_id, values = record
        if block == "NODES":
            if len(values) < 3:
                raise _fail(f"node {node_id} has fewer than 3 coordinates")
            results.node_coordinates_m[node_id] = (
                values[0] * unit_scale,
                values[1] * unit_scale,
                values[2] * unit_scale,
            )
        elif block == "STRESS":
            if len(values) < 6:
                raise _fail(f"STRESS record for node {node_id} has fewer than 6 components")
            results.von_mises_pa[node_id] = von_mises_stress(*values[:6])
        elif block == "DISP":
            if len(values) < 3:
                raise _fail(f"DISP record for node {node_id} has fewer than 3 components")
            results.displacement_m[node_id] = math.sqrt(sum(value * value for value in values[:3]))
        elif block == "NDTEMP":
            if not values:
                raise _fail(f"NDTEMP record for node {node_id} has no temperature")
            results.temperature_k[node_id] = values[0]

    if not results.node_coordinates_m:
        raise _fail("no `2C` node coordinate block was found")
    return results


def parse_frd_file(path: Path, *, unit_scale: float = 1.0) -> FrdResults:
    try:
        text = Path(path).read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        raise _fail(f"cannot read `{path}`: {exc}") from exc
    return parse_frd_text(text, unit_scale=unit_scale)
