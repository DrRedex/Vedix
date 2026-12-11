"""Strict SI `SolverSpecV1` validator for the Vedix Tier 2 solver MCP server.

The validator is intentionally fail-closed: unknown fields, unit-ambiguous values, non-finite
numbers, non-positive physical constants, and unsafe relative filenames are rejected with
`INVALID_SPEC` before any external solver binary is invoked.
"""

from __future__ import annotations

import copy
import json
import math
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from vedix_mcp_common import ErrorCode, ToolError

SCHEMA_VERSION = "1.0"

VALID_BACKENDS = frozenset(
    {
        "calculix_structural",
        "calculix_thermal",
        "ngspice_transient",
        "openfoam_cfd",
    }
)
VALID_GEOMETRY_UNITS = frozenset({"mm", "m"})
VALID_COLORMAPS = {
    "viridis": "Viridis",
    "inferno": "Inferno",
    "turbo": "Turbo",
    "coolwarm": "Coolwarm",
}
VALID_SCALAR_KINDS = frozenset(
    {
        "von_mises_stress_pa",
        "displacement_m",
        "temperature_k",
        "voltage_v",
        "pressure_pa",
    }
)
VALID_CFD_SOLVERS = frozenset({"simpleFoam", "icoFoam"})


def _fail(message: str, *, path: str = "spec") -> ToolError:
    return ToolError(
        error_code=ErrorCode.INVALID_SPEC,
        message=f"{path}: {message}",
        repair_hints=[
            "Provide a complete SolverSpecV1 in strict SI units (meters, pascals, kilograms, "
            "seconds, kelvin) with no unknown fields."
        ],
    )


def _is_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _require_object(value: Any, *, path: str) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise _fail("must be a JSON object", path=path)
    return value


def _check_unknown_keys(
    obj: dict[str, Any],
    *,
    required: set[str],
    optional: set[str] = frozenset(),
    path: str,
) -> None:
    unknown = sorted(set(obj) - required - optional)
    if unknown:
        raise _fail(f"unknown field(s) {unknown}", path=path)
    missing = sorted(required - set(obj))
    if missing:
        raise _fail(f"missing required field(s) {missing}", path=path)


def _finite_number(value: Any, *, path: str, positive: bool = False, non_negative: bool = False) -> float:
    if not _is_number(value):
        raise _fail("must be a number", path=path)
    number = float(value)
    if not math.isfinite(number):
        raise _fail("must be finite (NaN/Inf are rejected)", path=path)
    if positive and number <= 0.0:
        raise _fail(f"must be > 0 (got {number})", path=path)
    if non_negative and number < 0.0:
        raise _fail(f"must be >= 0 (got {number})", path=path)
    return number


def _positive_int(value: Any, *, path: str) -> int:
    if not isinstance(value, int) or isinstance(value, bool):
        raise _fail("must be an integer", path=path)
    if value <= 0:
        raise _fail(f"must be > 0 (got {value})", path=path)
    return value


def _safe_relative_name(value: Any, *, path: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise _fail("must be a non-empty relative filename", path=path)
    candidate = Path(value)
    if candidate.is_absolute() or ".." in candidate.parts or "\\" in value:
        raise _fail("must be a safe relative filename without `..`", path=path)
    if len(candidate.parts) != 1:
        raise _fail("must be a filename inside the staging directory (no subdirectories)", path=path)
    return value


def _vector3(value: Any, *, path: str) -> list[float]:
    if not isinstance(value, (list, tuple)) or len(value) != 3:
        raise _fail("must be an array of exactly 3 numbers", path=path)
    return [_finite_number(item, path=f"{path}[{index}]") for index, item in enumerate(value)]


def _box(min_value: Any, max_value: Any, *, path: str) -> tuple[list[float], list[float]]:
    box_min = _vector3(min_value, path=f"{path}.min_m")
    box_max = _vector3(max_value, path=f"{path}.max_m")
    for axis in range(3):
        if box_min[axis] > box_max[axis]:
            raise _fail(
                f"min_m[{axis}] ({box_min[axis]}) must be <= max_m[{axis}] ({box_max[axis]})",
                path=path,
            )
    return box_min, box_max


def _validate_material(raw: Any) -> dict[str, Any]:
    material = _require_object(raw, path="material")
    _check_unknown_keys(
        material,
        required=set(),
        optional={
            "name",
            "density_kg_m3",
            "youngs_modulus_pa",
            "poisson_ratio",
            "yield_strength_pa",
            "thermal_conductivity_w_mk",
            "specific_heat_j_kgk",
            "thermal_expansion_per_k",
        },
        path="material",
    )
    out: dict[str, Any] = {"name": "unspecified"}
    if "name" in material:
        name = material["name"]
        if not isinstance(name, str) or not name.strip():
            raise _fail("must be a non-empty string", path="material.name")
        out["name"] = name
    for key in (
        "density_kg_m3",
        "youngs_modulus_pa",
        "yield_strength_pa",
        "thermal_conductivity_w_mk",
        "specific_heat_j_kgk",
    ):
        if key in material:
            out[key] = _finite_number(material[key], path=f"material.{key}", positive=True)
    if "poisson_ratio" in material:
        poisson = _finite_number(material["poisson_ratio"], path="material.poisson_ratio")
        if not -1.0 < poisson < 0.5:
            raise _fail(
                f"must satisfy -1 < poisson_ratio < 0.5 (got {poisson})",
                path="material.poisson_ratio",
            )
        out["poisson_ratio"] = poisson
    if "thermal_expansion_per_k" in material:
        out["thermal_expansion_per_k"] = _finite_number(
            material["thermal_expansion_per_k"],
            path="material.thermal_expansion_per_k",
            non_negative=True,
        )
    return out


def _validate_limits(raw: Any) -> dict[str, int]:
    limits = _require_object(raw, path="limits")
    _check_unknown_keys(
        limits,
        required={"max_threads", "niceness", "max_memory_mib", "timeout_ms"},
        path="limits",
    )
    max_threads = _positive_int(limits["max_threads"], path="limits.max_threads")
    niceness = limits["niceness"]
    if not isinstance(niceness, int) or isinstance(niceness, bool) or not 0 <= niceness <= 19:
        raise _fail("must be an integer in 0..=19", path="limits.niceness")
    max_memory_mib = _positive_int(limits["max_memory_mib"], path="limits.max_memory_mib")
    timeout_ms = _positive_int(limits["timeout_ms"], path="limits.timeout_ms")
    return {
        "max_threads": max_threads,
        "niceness": niceness,
        "max_memory_mib": max_memory_mib,
        "timeout_ms": timeout_ms,
    }


def _validate_geometry(raw: Any) -> dict[str, Any]:
    geometry = _require_object(raw, path="geometry")
    _check_unknown_keys(
        geometry,
        required=set(),
        optional={"step_file", "glb_file"},
        path="geometry",
    )
    out: dict[str, Any] = {"step_file": None, "glb_file": None}
    for key in ("step_file", "glb_file"):
        if key in geometry and geometry[key] is not None:
            out[key] = _safe_relative_name(geometry[key], path=f"geometry.{key}")
    if out["step_file"] is None and out["glb_file"] is None:
        raise _fail("must define at least one of `step_file` or `glb_file`", path="geometry")
    return out


def _validate_structural(raw: Any) -> dict[str, Any]:
    structural = _require_object(raw, path="structural")
    _check_unknown_keys(
        structural,
        required={
            "fixed_box_min_m",
            "fixed_box_max_m",
            "load_box_min_m",
            "load_box_max_m",
            "force_n",
        },
        optional=set(),
        path="structural",
    )
    fixed_min, fixed_max = _box(
        structural["fixed_box_min_m"],
        structural["fixed_box_max_m"],
        path="structural.fixed_box",
    )
    load_min, load_max = _box(
        structural["load_box_min_m"],
        structural["load_box_max_m"],
        path="structural.load_box",
    )
    force = _vector3(structural["force_n"], path="structural.force_n")
    if all(component == 0.0 for component in force):
        raise _fail("force_n must be non-zero", path="structural.force_n")
    return {
        "fixed_box_min_m": fixed_min,
        "fixed_box_max_m": fixed_max,
        "load_box_min_m": load_min,
        "load_box_max_m": load_max,
        "force_n": force,
    }


def _validate_thermal(raw: Any) -> dict[str, Any]:
    thermal = _require_object(raw, path="thermal")
    _check_unknown_keys(
        thermal,
        required={
            "fixed_box_min_m",
            "fixed_box_max_m",
            "heat_box_min_m",
            "heat_box_max_m",
            "fixed_temperature_k",
            "heat_power_w",
        },
        optional=set(),
        path="thermal",
    )
    fixed_min, fixed_max = _box(
        thermal["fixed_box_min_m"],
        thermal["fixed_box_max_m"],
        path="thermal.fixed_box",
    )
    heat_min, heat_max = _box(
        thermal["heat_box_min_m"],
        thermal["heat_box_max_m"],
        path="thermal.heat_box",
    )
    return {
        "fixed_box_min_m": fixed_min,
        "fixed_box_max_m": fixed_max,
        "heat_box_min_m": heat_min,
        "heat_box_max_m": heat_max,
        "fixed_temperature_k": _finite_number(
            thermal["fixed_temperature_k"],
            path="thermal.fixed_temperature_k",
            positive=True,
        ),
        "heat_power_w": _finite_number(
            thermal["heat_power_w"], path="thermal.heat_power_w", positive=True
        ),
    }


def _validate_electrical(raw: Any) -> dict[str, Any]:
    electrical = _require_object(raw, path="electrical")
    _check_unknown_keys(
        electrical,
        required={"netlist_file", "step_s", "stop_s", "probe_nodes"},
        path="electrical",
    )
    netlist_file = _safe_relative_name(electrical["netlist_file"], path="electrical.netlist_file")
    step_s = _finite_number(electrical["step_s"], path="electrical.step_s", positive=True)
    stop_s = _finite_number(electrical["stop_s"], path="electrical.stop_s", positive=True)
    if stop_s <= step_s:
        raise _fail(
            f"stop_s ({stop_s}) must be > step_s ({step_s})",
            path="electrical",
        )
    probes = electrical["probe_nodes"]
    if not isinstance(probes, list) or not probes:
        raise _fail("must be a non-empty array of probe expressions", path="electrical.probe_nodes")
    clean_probes: list[str] = []
    for index, probe in enumerate(probes):
        if not isinstance(probe, str) or not probe.strip():
            raise _fail(
                "must be non-empty strings", path=f"electrical.probe_nodes[{index}]"
            )
        clean_probes.append(probe.strip())
    return {
        "netlist_file": netlist_file,
        "step_s": step_s,
        "stop_s": stop_s,
        "probe_nodes": clean_probes,
    }


def _validate_cfd(raw: Any) -> dict[str, Any]:
    cfd = _require_object(raw, path="cfd")
    _check_unknown_keys(
        cfd,
        required=set(),
        optional={"case_dir", "solver"},
        path="cfd",
    )
    out: dict[str, Any] = {"case_dir": None, "solver": "simpleFoam"}
    if "case_dir" in cfd and cfd["case_dir"] is not None:
        out["case_dir"] = _safe_relative_name(cfd["case_dir"], path="cfd.case_dir")
    if "solver" in cfd:
        solver = cfd["solver"]
        if solver not in VALID_CFD_SOLVERS:
            raise _fail(
                f"must be one of {sorted(VALID_CFD_SOLVERS)} (got {solver!r})",
                path="cfd.solver",
            )
        out["solver"] = solver
    return out


def _validate_output(raw: Any, backend: str) -> dict[str, Any]:
    output = _require_object(raw, path="output")
    _check_unknown_keys(
        output,
        required=set(),
        optional={"field_name", "unit_label", "colormap", "scalar_kind"},
        path="output",
    )
    backend_kinds = {
        "calculix_structural": {"von_mises_stress_pa", "displacement_m"},
        "calculix_thermal": {"temperature_k"},
        "ngspice_transient": {"voltage_v"},
        "openfoam_cfd": {"pressure_pa"},
    }
    default_kind = {
        "calculix_structural": "von_mises_stress_pa",
        "calculix_thermal": "temperature_k",
        "ngspice_transient": "voltage_v",
        "openfoam_cfd": "pressure_pa",
    }[backend]
    default_unit = {
        "von_mises_stress_pa": "Pa",
        "displacement_m": "m",
        "temperature_k": "K",
        "voltage_v": "V",
        "pressure_pa": "Pa",
    }
    scalar_kind = output.get("scalar_kind", default_kind)
    if scalar_kind not in VALID_SCALAR_KINDS or scalar_kind not in backend_kinds[backend]:
        raise _fail(
            f"must be one of {sorted(backend_kinds[backend])} for `{backend}` "
            f"(got {scalar_kind!r})",
            path="output.scalar_kind",
        )
    field_name = output.get("field_name", scalar_kind)
    if not isinstance(field_name, str) or not field_name.strip():
        raise _fail("must be a non-empty string", path="output.field_name")
    expected_unit = default_unit[scalar_kind]
    unit_label = output.get("unit_label", expected_unit)
    if not isinstance(unit_label, str) or not unit_label.strip():
        raise _fail("must be a non-empty string", path="output.unit_label")
    if unit_label != expected_unit:
        # Every value crossing the MCP boundary is strict SI; non-SI/ambiguous labels are
        # rejected instead of silently mislabelling the rendered scalar field.
        raise _fail(
            f"must be the canonical SI unit {expected_unit!r} for `{scalar_kind}` "
            f"(got {unit_label!r})",
            path="output.unit_label",
        )
    colormap_raw = output.get("colormap", "viridis")
    if not isinstance(colormap_raw, str):
        raise _fail("must be a string", path="output.colormap")
    colormap = VALID_COLORMAPS.get(colormap_raw.lower())
    if colormap is None:
        raise _fail(
            f"must be one of {sorted(VALID_COLORMAPS)} (got {colormap_raw!r})",
            path="output.colormap",
        )
    return {
        "field_name": field_name,
        "unit_label": unit_label,
        "colormap": colormap,
        "scalar_kind": scalar_kind,
    }


def validate_solver_spec(raw: Any) -> dict[str, Any]:
    """Validates and normalizes a `SolverSpecV1` mapping, returning a fresh dict."""
    spec = _require_object(raw, path="spec")
    _check_unknown_keys(
        spec,
        required={"schema_version", "backend", "geometry_unit", "limits"},
        optional={
            "geometry",
            "material",
            "structural",
            "thermal",
            "electrical",
            "cfd",
            "output",
        },
        path="spec",
    )
    if spec["schema_version"] != SCHEMA_VERSION:
        raise _fail(
            f"schema_version must be exactly {SCHEMA_VERSION!r} (got {spec['schema_version']!r})",
            path="spec.schema_version",
        )
    backend = spec["backend"]
    if backend not in VALID_BACKENDS:
        raise _fail(
            f"backend must be one of {sorted(VALID_BACKENDS)} (got {backend!r})",
            path="spec.backend",
        )
    geometry_unit = spec["geometry_unit"]
    if geometry_unit not in VALID_GEOMETRY_UNITS:
        raise _fail(
            f"geometry_unit must be one of {sorted(VALID_GEOMETRY_UNITS)} (got {geometry_unit!r})",
            path="spec.geometry_unit",
        )

    out: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "backend": backend,
        "geometry_unit": geometry_unit,
        "limits": _validate_limits(spec["limits"]),
    }

    if "geometry" in spec:
        out["geometry"] = _validate_geometry(spec["geometry"])
    else:
        out["geometry"] = {"step_file": None, "glb_file": None}

    if "material" in spec:
        out["material"] = _validate_material(spec["material"])
    else:
        out["material"] = None

    for section, validator in (
        ("structural", _validate_structural),
        ("thermal", _validate_thermal),
        ("electrical", _validate_electrical),
        ("cfd", _validate_cfd),
    ):
        out[section] = validator(spec[section]) if section in spec else None

    out["output"] = (
        _validate_output(spec["output"], backend)
        if "output" in spec
        else _validate_output({}, backend)
    )

    geometry = out["geometry"]
    material = out["material"]

    if backend == "calculix_structural":
        if geometry["step_file"] is None:
            raise _fail(
                "`geometry.step_file` is required for calculix_structural", path="geometry"
            )
        if material is None:
            raise _fail("`material` is required for calculix_structural", path="material")
        for key in ("youngs_modulus_pa", "poisson_ratio"):
            if key not in material:
                raise _fail(f"`{key}` is required for calculix_structural", path="material")
        if out["structural"] is None:
            raise _fail("`structural` is required for calculix_structural", path="structural")
    elif backend == "calculix_thermal":
        if geometry["step_file"] is None:
            raise _fail("`geometry.step_file` is required for calculix_thermal", path="geometry")
        if material is None:
            raise _fail("`material` is required for calculix_thermal", path="material")
        if "thermal_conductivity_w_mk" not in material:
            raise _fail(
                "`thermal_conductivity_w_mk` is required for calculix_thermal",
                path="material",
            )
        if out["thermal"] is None:
            raise _fail("`thermal` is required for calculix_thermal", path="thermal")
    elif backend == "ngspice_transient":
        if out["electrical"] is None:
            raise _fail("`electrical` is required for ngspice_transient", path="electrical")
    elif backend == "openfoam_cfd":
        # A missing `cfd` block is valid; the adapter reports NOT_IMPLEMENTED_BACKEND until a
        # concrete solver case is configured.
        pass

    return out


@dataclass(frozen=True)
class SolverSpecV1:
    """Validated immutable wrapper around a normalized `SolverSpecV1` mapping."""

    raw: dict[str, Any]

    @classmethod
    def from_dict(cls, raw: Any) -> "SolverSpecV1":
        return cls(validate_solver_spec(raw))

    @classmethod
    def from_json(cls, text: str) -> "SolverSpecV1":
        try:
            parsed = json.loads(text)
        except json.JSONDecodeError as exc:
            raise _fail(f"invalid JSON: {exc}") from exc
        return cls.from_dict(parsed)

    @classmethod
    def load(cls, path: Path) -> "SolverSpecV1":
        try:
            text = Path(path).read_text(encoding="utf-8")
        except OSError as exc:
            raise _fail(f"cannot read spec file: {exc}") from exc
        return cls.from_json(text)

    def to_dict(self) -> dict[str, Any]:
        return copy.deepcopy(self.raw)

    def __getitem__(self, key: str) -> Any:
        return self.raw[key]

    def get(self, key: str, default: Any = None) -> Any:
        return self.raw.get(key, default)

    def __contains__(self, key: str) -> bool:
        return key in self.raw


# Backwards-friendly alias used by adapters and tests.
parse_solver_spec = validate_solver_spec
