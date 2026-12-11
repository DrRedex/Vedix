"""CalculiX structural/thermal adapter driven by headless Gmsh + `ccx`."""

from __future__ import annotations

import shlex
from pathlib import Path
from typing import Any, Iterable

from vedix_mcp_common import ErrorCode, StagedFileSpec, ToolError

from ..frd import parse_frd_file
from ..scalar_mapper import map_nodal_scalars_to_glb, write_scalar_field_json
from .base import (
    AdapterOutcome,
    SolverAdapter,
    binary_binds,
    binary_versions,
    resolve_binary,
    run_sandboxed,
    stage_outputs,
)

NodeCoordinates = dict[int, tuple[float, float, float]]


def _fail(message: str, *, code: str = ErrorCode.INVALID_SPEC) -> ToolError:
    return ToolError(
        error_code=code,
        message=message,
        repair_hints=[
            "Ensure every structural/thermal boundary-condition box intersects the meshed "
            "geometry; an unconstrained model must never run."
        ],
    )


def select_nodes_in_box(
    nodes_m: NodeCoordinates,
    box_min_m: Iterable[float],
    box_max_m: Iterable[float],
) -> list[int]:
    box_min = tuple(float(value) for value in box_min_m)
    box_max = tuple(float(value) for value in box_max_m)
    selected: list[int] = []
    for node_id, coords in nodes_m.items():
        if all(box_min[axis] <= coords[axis] <= box_max[axis] for axis in range(3)):
            selected.append(node_id)
    return sorted(selected)


def build_bc_node_sets(nodes_m: NodeCoordinates, spec: dict[str, Any]) -> dict[str, list[int]]:
    """Selects every BC node set and fails closed if any box matches zero mesh nodes."""
    backend = spec["backend"]
    if backend == "calculix_structural":
        structural = spec["structural"]
        sets = {
            "FIXED": select_nodes_in_box(
                nodes_m, structural["fixed_box_min_m"], structural["fixed_box_max_m"]
            ),
            "LOAD": select_nodes_in_box(
                nodes_m, structural["load_box_min_m"], structural["load_box_max_m"]
            ),
        }
    elif backend == "calculix_thermal":
        thermal = spec["thermal"]
        sets = {
            "FIXED": select_nodes_in_box(
                nodes_m, thermal["fixed_box_min_m"], thermal["fixed_box_max_m"]
            ),
            "HEAT": select_nodes_in_box(
                nodes_m, thermal["heat_box_min_m"], thermal["heat_box_max_m"]
            ),
        }
    else:  # pragma: no cover - validator restricts backend
        raise _fail(f"unsupported CalculiX backend {backend!r}")

    empty = [name for name, ids in sets.items() if not ids]
    if empty:
        raise _fail(
            "spatial boundary-condition box matched 0 mesh nodes for set(s) "
            f"{empty}; refusing to run an unconstrained model"
        )
    return sets


def parse_inp_nodes(text: str) -> NodeCoordinates:
    """Parses a Gmsh-written CalculiX `.inp` `*NODE` block."""
    nodes: NodeCoordinates = {}
    in_nodes = False
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if line.startswith("*"):
            in_nodes = line.upper().startswith("*NODE")
            continue
        if not in_nodes or not line:
            continue
        fields = [field.strip() for field in line.split(",")]
        if len(fields) < 4:
            continue
        try:
            node_id = int(fields[0])
            nodes[node_id] = (float(fields[1]), float(fields[2]), float(fields[3]))
        except ValueError as exc:
            raise _fail("Gmsh-produced `.inp` contains a malformed `*NODE` record") from exc
    if not nodes:
        raise _fail("Gmsh-produced `.inp` contains no nodes")
    return nodes


def scale_inp_nodes(text: str, unit_scale: float) -> str:
    """Rewrites `*NODE` coordinates to SI meters while preserving element sections."""
    out: list[str] = []
    in_nodes = False
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if line.startswith("*"):
            in_nodes = line.upper().startswith("*NODE")
            out.append(raw_line)
            continue
        if in_nodes and line:
            fields = [field.strip() for field in line.split(",")]
            if len(fields) >= 4:
                try:
                    node_id = int(fields[0])
                    x, y, z = (float(fields[1]) * unit_scale, float(fields[2]) * unit_scale, float(fields[3]) * unit_scale)
                except ValueError as exc:
                    raise _fail("Gmsh-produced `.inp` contains a malformed `*NODE` record") from exc
                out.append(f"{node_id}, {x:.12e}, {y:.12e}, {z:.12e}")
                continue
        out.append(raw_line)
    return "\n".join(out) + "\n"


def _nset(name: str, node_ids: list[int]) -> list[str]:
    lines = [f"*NSET, NSET={name}"]
    lines.extend(str(node_id) for node_id in node_ids)
    return lines


def build_calculix_input(spec: dict[str, Any], scaled_mesh_text: str, bc_sets: dict[str, list[int]]) -> str:
    backend = spec["backend"]
    material = spec["material"]
    lines = [scaled_mesh_text.rstrip("\n"), ""]

    for name, node_ids in bc_sets.items():
        lines.extend(_nset(name, node_ids))
        lines.append("")

    lines.extend(
        [
            "*MATERIAL, NAME=MAT",
        ]
    )
    if backend == "calculix_structural":
        lines.extend(
            [
                "*ELASTIC",
                f"{material['youngs_modulus_pa']:.12e}, {material['poisson_ratio']:.12e}",
            ]
        )
        if "density_kg_m3" in material:
            lines.extend(["*DENSITY", f"{material['density_kg_m3']:.12e}"])
        lines.extend(
            [
                "",
                "*STEP, NAME=STATIC",
                "*STATIC",
                "*BOUNDARY",
                "FIXED, 1, 3, 0.0",
                "*CLOAD",
            ]
        )
        for dof, force in enumerate(spec["structural"]["force_n"], start=1):
            if force != 0.0:
                lines.append(f"LOAD, {dof}, {force:.12e}")
        lines.extend(
            [
                "*NODE FILE",
                "U",
                "*EL FILE",
                "S",
                "*END STEP",
            ]
        )
    else:
        lines.extend(
            [
                "*CONDUCTIVITY",
                f"{material['thermal_conductivity_w_mk']:.12e}",
            ]
        )
        if "density_kg_m3" in material:
            lines.extend(["*DENSITY", f"{material['density_kg_m3']:.12e}"])
        if "specific_heat_j_kgk" in material:
            lines.extend(["*SPECIFIC HEAT", f"{material['specific_heat_j_kgk']:.12e}"])
        lines.extend(
            [
                "",
                "*STEP, NAME=THERMAL",
                "*HEAT TRANSFER",
                "*BOUNDARY",
                (
                    "FIXED, 11, 11, "
                    f"{spec['thermal']['fixed_temperature_k']:.12e}"
                ),
                "*CFLUX",
            ]
        )
        heat_nodes = bc_sets["HEAT"]
        per_node = spec["thermal"]["heat_power_w"] / len(heat_nodes)
        for node_id in heat_nodes:
            lines.append(f"{node_id}, 11, {per_node:.12e}")
        lines.extend(
            [
                "*NODE FILE",
                "NT",
                "*END STEP",
            ]
        )
    return "\n".join(lines) + "\n"


class CalculiXAdapter(SolverAdapter):
    name = "calculix"

    def check_health(self) -> dict[str, Any]:
        gmsh = resolve_binary("gmsh")
        ccx = resolve_binary("ccx")
        versions = binary_versions([("gmsh", ["-version"]), ("ccx", ["-v"])])
        return {
            "adapter": self.name,
            "gmsh_available": gmsh is not None,
            "ccx_available": ccx is not None,
            "gmsh_path": gmsh,
            "ccx_path": ccx,
            "versions": versions,
        }

    def run(
        self,
        spec: dict[str, Any],
        work_dir: Path,
        staging_dir: Path,
        emit_stderr,
    ) -> AdapterOutcome:
        gmsh = resolve_binary("gmsh")
        ccx = resolve_binary("ccx")
        if gmsh is None or ccx is None:
            missing = [name for name, path in (("gmsh", gmsh), ("ccx", ccx)) if path is None]
            raise ToolError(
                error_code=ErrorCode.TOOLCHAIN_MISSING,
                message=f"CalculiX toolchain is incomplete; missing: {', '.join(missing)}",
                repair_hints=["Install `gmsh` and CalculiX `ccx` on the host PATH."],
                diagnostics=[
                    {"severity": "error", "code": "TOOLCHAIN_MISSING", "message": f"missing {name}", "location": None}
                    for name in missing
                ],
            )

        in_dir = work_dir / "in"
        out_dir = work_dir / "out"
        in_dir.mkdir(parents=True, exist_ok=True)
        out_dir.mkdir(parents=True, exist_ok=True)

        step_file = spec["geometry"]["step_file"]
        if step_file is None:
            raise _fail("CalculiX requires `geometry.step_file`")
        step_path = in_dir / step_file
        if not step_path.exists() or step_path.is_symlink():
            raise _fail(f"STEP geometry `{step_file}` is missing from the staging input")

        gmsh_result = run_sandboxed(
            [
                gmsh,
                f"/work/in/{step_file}",
                "-3",
                "-order",
                "1",
                "-format",
                "inp",
                "-o",
                "/work/out/mesh.inp",
                "-v",
                "2",
            ],
            spec=spec,
            job_tmp=work_dir,
            stderr_prefix="gmsh",
            emit_stderr=emit_stderr,
            extra_ro_binds=binary_binds(gmsh),
        )
        log_parts = [
            "[gmsh] " + line
            for line in (gmsh_result.stdout + "\n" + gmsh_result.stderr).splitlines()
            if line.strip()
        ]
        if gmsh_result.returncode != 0:
            raise ToolError(
                error_code=ErrorCode.KERNEL_ERROR,
                message=f"gmsh meshing failed with exit code {gmsh_result.returncode}",
                traceback=gmsh_result.stderr or gmsh_result.stdout,
                sandbox_mode=gmsh_result.sandbox_mode,
            )

        mesh_path = out_dir / "mesh.inp"
        if not mesh_path.exists() or mesh_path.is_symlink():
            raise ToolError(
                error_code=ErrorCode.KERNEL_ERROR,
                message="gmsh produced no CalculiX `.inp` mesh",
                traceback=gmsh_result.stderr,
                sandbox_mode=gmsh_result.sandbox_mode,
            )
        raw_mesh = mesh_path.read_text(encoding="utf-8", errors="replace")
        nodes = parse_inp_nodes(raw_mesh)
        unit_scale = 1e-3 if spec["geometry_unit"] == "mm" else 1.0
        scaled_nodes = {
            node_id: (x * unit_scale, y * unit_scale, z * unit_scale)
            for node_id, (x, y, z) in nodes.items()
        }
        bc_sets = build_bc_node_sets(scaled_nodes, spec)
        scaled_mesh = scale_inp_nodes(raw_mesh, unit_scale)
        model_text = build_calculix_input(spec, scaled_mesh, bc_sets)
        (out_dir / "model.inp").write_text(model_text, encoding="utf-8")

        ccx_result = run_sandboxed(
            ["/bin/sh", "-c", f"cd /work/out && exec {shlex.quote(ccx)} model"],
            spec=spec,
            job_tmp=work_dir,
            stderr_prefix="ccx",
            emit_stderr=emit_stderr,
            extra_ro_binds=binary_binds(ccx),
        )
        log_parts.extend(
            "[ccx] " + line
            for line in (ccx_result.stdout + "\n" + ccx_result.stderr).splitlines()
            if line.strip()
        )
        log_text = "\n".join(log_parts) + "\n"

        frd_path = out_dir / "model.frd"
        if ccx_result.returncode != 0 or not frd_path.exists() or frd_path.is_symlink():
            raise ToolError(
                error_code=ErrorCode.KERNEL_ERROR,
                message=(
                    "CalculiX solve failed"
                    if ccx_result.returncode != 0
                    else "CalculiX produced no `.frd` result file"
                ),
                traceback=ccx_result.stderr or ccx_result.stdout,
                sandbox_mode=ccx_result.sandbox_mode,
            )

        results = parse_frd_file(frd_path, unit_scale=1.0)
        backend = spec["backend"]
        if backend == "calculix_structural":
            values = results.von_mises_pa
            unit_label = "Pa"
            field_name = spec["output"]["field_name"]
            scalar_kind = spec["output"]["scalar_kind"]
            if scalar_kind == "displacement_m":
                values = results.displacement_m
                unit_label = "m"
            max_value = max(values.values()) if values else None
            summary = {
                "max_von_mises_stress_pa": max(results.von_mises_pa.values())
                if results.von_mises_pa
                else None,
                "max_displacement_m": max(results.displacement_m.values())
                if results.displacement_m
                else None,
                "node_count": len(results.node_coordinates_m),
                "result_field_max": max_value,
            }
        else:
            values = results.temperature_k
            unit_label = "K"
            field_name = spec["output"]["field_name"]
            summary = {
                "min_temperature_k": min(values.values()) if values else None,
                "max_temperature_k": max(values.values()) if values else None,
                "node_count": len(results.node_coordinates_m),
                "result_field_max": max(values.values()) if values else None,
            }

        scalar_field = None
        artifacts: list[dict[str, Any]] = []
        glb_file = spec["geometry"]["glb_file"]
        if values and glb_file is not None:
            glb_path = in_dir / glb_file
            if not glb_path.exists() or glb_path.is_symlink():
                raise _fail(f"GLB geometry `{glb_file}` is missing from the staging input")
            nodal_scalars = [
                (results.node_coordinates_m[node_id], value)
                for node_id, value in values.items()
                if node_id in results.node_coordinates_m
            ]
            if not nodal_scalars:
                raise _fail("FEA results contain no node IDs matching the `.frd` coordinates")
            scalar_field = map_nodal_scalars_to_glb(
                glb_path.read_bytes(),
                geometry_unit=spec["geometry_unit"],
                nodal_scalars=nodal_scalars,
                unit_label=unit_label,
                colormap=spec["output"]["colormap"],
                field_name=field_name,
            )
            write_scalar_field_json(out_dir / "scalar_field.json", scalar_field)
            artifacts = stage_outputs(
                work_dir,
                staging_dir,
                [
                    StagedFileSpec(
                        filename="scalar_field.json",
                        kind="scalar_field",
                        logical_name="scalar_field.json",
                        mime_type="application/json",
                        is_binary=False,
                        allow_inline=False,
                        required=True,
                    )
                ],
                sandbox_mode=ccx_result.sandbox_mode,
            )
            log_text += f"[ccx] scalar field mapped onto {sum(len(mesh) for mesh in scalar_field['per_mesh_scalars'])} vertices\n"

        return AdapterOutcome(
            converged=True,
            summary_metrics_si=summary,
            log_text=log_text,
            sandbox_mode=ccx_result.sandbox_mode,
            scalar_field=scalar_field,
            artifacts=artifacts,
        )
