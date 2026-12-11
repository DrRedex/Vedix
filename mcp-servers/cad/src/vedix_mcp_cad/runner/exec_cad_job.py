"""Sandboxed CadQuery + OpenCASCADE job executor (runs inside bwrap at /opt/runner)."""

from __future__ import annotations

import errno
import json
import math
import struct
import sys
import traceback
import zipfile
from pathlib import Path
from typing import Any
from xml.sax.saxutils import escape as xml_escape

import cadquery as cq
from OCP.Bnd import Bnd_Box
from OCP.BRep import BRep_Tool
from OCP.BRepBndLib import BRepBndLib
from OCP.BRepBuilderAPI import BRepBuilderAPI_Sewing
from OCP.BRepCheck import BRepCheck_Analyzer
from OCP.BRepGProp import BRepGProp
from OCP.BRepMesh import BRepMesh_IncrementalMesh
from OCP.GProp import GProp_GProps
from OCP.TopAbs import TopAbs_FACE, TopAbs_REVERSED, TopAbs_SOLID
from OCP.TopExp import TopExp_Explorer
from OCP.TopLoc import TopLoc_Location
from OCP.TopoDS import TopoDS

SANDBOX_ERRNOS = frozenset({
    errno.EACCES,
    errno.EPERM,
    errno.EROFS,
    errno.ENETUNREACH,
    errno.EHOSTUNREACH,
    errno.ECONNREFUSED,
    errno.ENETDOWN,
})


def _write_error(
    out_dir: Path,
    *,
    error_code: str,
    message: str,
    line: int | None = None,
    tb: str = "",
    hints: list[str] | None = None,
) -> None:
    (out_dir / "_cad_error.json").write_text(
        json.dumps(
            {
                "error_code": error_code,
                "message": message,
                "line": line,
                "traceback": tb,
                "repair_hints": hints or [],
            }
        ),
        encoding="utf-8",
    )


def _extract_script_line(tb_exc: traceback.TracebackException, script_path: str) -> int | None:
    for frame in reversed(tb_exc.stack):
        if frame.filename == script_path:
            return frame.lineno
    return None


def _compute_repair_hints(exc: Exception) -> list[str]:
    msg = str(exc)
    hints = []
    if "BRep_API" in msg or "StdFail_NotDone" in msg or "Fillet" in msg or "Chamfer" in msg:
        hints.append(
            "Reduce fillet/chamfer radius or ensure edges exist after boolean operations."
        )
    if "No pending wires" in msg or "wire" in msg.lower():
        hints.append("Verify 2D sketch wires are closed before extrude/cut/loft.")
    if not hints:
        hints.append("Check CadQuery Workplane selection and boolean operation geometry.")
    return hints


def _to_shape_parts(obj: Any) -> tuple[cq.Shape, list[tuple[str, cq.Shape, list[float]]]]:
    """Return a compound/shape for global B-Rep stats plus named RGBA parts for GLB."""
    default_color = [0.72, 0.76, 0.82, 1.0]
    if isinstance(obj, cq.Assembly):
        parts: list[tuple[str, cq.Shape, list[float]]] = []
        for idx, (name, node) in enumerate(obj.traverse()):
            sub_obj = node.obj
            if sub_obj is None:
                continue
            loc = node.loc
            color = node.color
            rgba = list(color.toTuple()) if color is not None else list(default_color)
            if isinstance(sub_obj, cq.Workplane):
                shp = cq.Compound.makeCompound(sub_obj.vals())
            elif isinstance(sub_obj, cq.Shape):
                shp = sub_obj
            else:
                continue
            moved = shp.moved(loc) if loc is not None else shp
            parts.append((name or f"part_{idx}", moved, rgba))
        compound = obj.toCompound()
        if not parts:
            parts.append(("assembly", compound, default_color))
        return compound, parts

    if isinstance(obj, cq.Workplane):
        vals = [v for v in obj.vals() if isinstance(v, cq.Shape)]
        if not vals:
            raise ValueError("CadQuery Workplane contains no solid/shape geometry")
        shp = vals[0] if len(vals) == 1 else cq.Compound.makeCompound(vals)
        return shp, [("part_0", shp, default_color)]

    if isinstance(obj, cq.Shape):
        return obj, [("part_0", obj, default_color)]

    raise TypeError(
        f"Expected CadQuery Workplane, Shape, or Assembly; got `{type(obj).__name__}`"
    )


def _tessellate_shape(
    occ_shape: Any, linear_deflection: float, angular_deflection_deg: float
) -> tuple[list[list[float]], list[list[float]], list[int]]:
    """Tessellate an OpenCASCADE TopoDS_Shape with outward CCW winding."""
    BRepMesh_IncrementalMesh(
        occ_shape,
        max(1e-3, float(linear_deflection)),
        False,
        math.radians(max(1.0, float(angular_deflection_deg))),
        True,
    )

    positions: list[list[float]] = []
    normals: list[list[float]] = []
    indices: list[int] = []

    exp = TopExp_Explorer(occ_shape, TopAbs_FACE)
    while exp.More():
        face = TopoDS.Face_s(exp.Current())
        loc = TopLoc_Location()
        tri = BRep_Tool.Triangulation_s(face, loc)
        if tri is not None and tri.NbTriangles() > 0:
            trsf = loc.Transformation()
            reversed_face = face.Orientation() == TopAbs_REVERSED
            base_idx = len(positions)
            nb_nodes = tri.NbNodes()

            face_verts: list[list[float]] = []
            for i in range(1, nb_nodes + 1):
                pnt = tri.Node(i).Transformed(trsf)
                face_verts.append([float(pnt.X()), float(pnt.Y()), float(pnt.Z())])
            positions.extend(face_verts)

            accum = [[0.0, 0.0, 0.0] for _ in range(nb_nodes)]
            for t_idx in range(1, tri.NbTriangles() + 1):
                t = tri.Triangle(t_idx)
                n1, n2, n3 = t.Get()
                i0, i1, i2 = n1 - 1, n2 - 1, n3 - 1
                if reversed_face:
                    i1, i2 = i2, i1
                indices.extend([base_idx + i0, base_idx + i1, base_idx + i2])

                p0 = face_verts[i0]
                p1 = face_verts[i1]
                p2 = face_verts[i2]
                ux, uy, uz = p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]
                vx, vy, vz = p2[0] - p0[0], p2[1] - p0[1], p2[2] - p0[2]
                nx = uy * vz - uz * vy
                ny = uz * vx - ux * vz
                nz = ux * vy - uy * vx
                for idx_v in (i0, i1, i2):
                    accum[idx_v][0] += nx
                    accum[idx_v][1] += ny
                    accum[idx_v][2] += nz

            for nx, ny, nz in accum:
                length = math.sqrt(nx * nx + ny * ny + nz * nz)
                if length > 1e-12:
                    normals.append([nx / length, ny / length, nz / length])
                else:
                    normals.append([0.0, 0.0, 1.0])
        exp.Next()

    return positions, normals, indices


def _export_glb(
    parts: list[tuple[str, cq.Shape, list[float]]],
    out_path: Path,
    linear_deflection: float,
    angular_deflection_deg: float,
) -> None:
    bin_buf = bytearray()
    buffer_views: list[dict[str, Any]] = []
    accessors: list[dict[str, Any]] = []
    materials: list[dict[str, Any]] = []
    meshes: list[dict[str, Any]] = []
    nodes: list[dict[str, Any]] = []

    for part_idx, (name, shp, rgba) in enumerate(parts):
        pos, norm, idx = _tessellate_shape(
            shp.wrapped, linear_deflection, angular_deflection_deg
        )
        if not pos or not idx:
            continue

        mat_idx = len(materials)
        materials.append(
            {
                "name": f"mat_{part_idx}",
                "pbrMetallicRoughness": {
                    "baseColorFactor": [float(c) for c in rgba[:4]],
                    "metallicFactor": 0.25,
                    "roughnessFactor": 0.55,
                },
            }
        )

        # POSITION buffer view
        pos_offset = len(bin_buf)
        min_v = [min(p[k] for p in pos) for k in range(3)]
        max_v = [max(p[k] for p in pos) for k in range(3)]
        for p in pos:
            bin_buf.extend(struct.pack("<3f", *p))
        pos_len = len(bin_buf) - pos_offset
        pos_bv = len(buffer_views)
        buffer_views.append(
            {"buffer": 0, "byteOffset": pos_offset, "byteLength": pos_len, "target": 34962}
        )
        pos_acc = len(accessors)
        accessors.append(
            {
                "bufferView": pos_bv,
                "componentType": 5126,
                "count": len(pos),
                "type": "VEC3",
                "min": min_v,
                "max": max_v,
            }
        )

        # NORMAL buffer view
        norm_offset = len(bin_buf)
        for n in norm:
            bin_buf.extend(struct.pack("<3f", *n))
        norm_len = len(bin_buf) - norm_offset
        norm_bv = len(buffer_views)
        buffer_views.append(
            {"buffer": 0, "byteOffset": norm_offset, "byteLength": norm_len, "target": 34962}
        )
        norm_acc = len(accessors)
        accessors.append(
            {
                "bufferView": norm_bv,
                "componentType": 5126,
                "count": len(norm),
                "type": "VEC3",
            }
        )

        # INDICES buffer view
        idx_offset = len(bin_buf)
        for i in idx:
            bin_buf.extend(struct.pack("<I", i))
        idx_len = len(bin_buf) - idx_offset
        while len(bin_buf) % 4 != 0:
            bin_buf.append(0)
        idx_bv = len(buffer_views)
        buffer_views.append(
            {"buffer": 0, "byteOffset": idx_offset, "byteLength": idx_len, "target": 34963}
        )
        idx_acc = len(accessors)
        accessors.append(
            {
                "bufferView": idx_bv,
                "componentType": 5125,
                "count": len(idx),
                "type": "SCALAR",
            }
        )

        mesh_idx = len(meshes)
        meshes.append(
            {
                "name": name,
                "primitives": [
                    {
                        "attributes": {"POSITION": pos_acc, "NORMAL": norm_acc},
                        "indices": idx_acc,
                        "material": mat_idx,
                    }
                ],
            }
        )
        nodes.append({"name": name, "mesh": mesh_idx})

    if not meshes:
        raise ValueError("Tessellation produced zero triangles for GLB export")

    gltf_doc = {
        "asset": {"version": "2.0", "generator": "vedix-mcp-cad"},
        "scene": 0,
        "scenes": [{"nodes": list(range(len(nodes)))}],
        "nodes": nodes,
        "meshes": meshes,
        "materials": materials,
        "buffers": [{"byteLength": len(bin_buf)}],
        "bufferViews": buffer_views,
        "accessors": accessors,
    }
    json_bytes = bytearray(json.dumps(gltf_doc, separators=(",", ":")).encode("utf-8"))
    while len(json_bytes) % 4 != 0:
        json_bytes.append(0x20)
    while len(bin_buf) % 4 != 0:
        bin_buf.append(0x00)

    total_len = 12 + 8 + len(json_bytes) + 8 + len(bin_buf)
    header = struct.pack("<III", 0x46546C67, 2, total_len)
    json_chunk = struct.pack("<II", len(json_bytes), 0x4E4F534A) + bytes(json_bytes)
    bin_chunk = struct.pack("<II", len(bin_buf), 0x004E4942) + bytes(bin_buf)
    glb_bytes = header + json_chunk + bin_chunk
    assert glb_bytes[:4] == b"glTF"
    out_path.write_bytes(glb_bytes)


def _export_3mf_fallback(
    parts: list[tuple[str, cq.Shape, list[float]]],
    out_path: Path,
    linear_deflection: float,
    angular_deflection_deg: float,
) -> None:
    """Pure-Python 3MF exporter fallback if CadQuery build lacks native 3MF."""
    objects_xml: list[str] = []
    build_items: list[str] = []
    for obj_id, (name, shp, _rgba) in enumerate(parts, start=1):
        pos, _, idx = _tessellate_shape(
            shp.wrapped, linear_deflection, angular_deflection_deg
        )
        if not pos or not idx:
            continue
        verts_xml = "\n".join(
            f'          <vertex x="{p[0]:.6f}" y="{p[1]:.6f}" z="{p[2]:.6f}"/>'
            for p in pos
        )
        tris_xml = "\n".join(
            f'          <triangle v1="{idx[k]}" v2="{idx[k+1]}" v3="{idx[k+2]}"/>'
            for k in range(0, len(idx), 3)
        )
        objects_xml.append(
            f'    <object id="{obj_id}" name="{xml_escape(name)}" type="model">\n'
            f"      <mesh>\n        <vertices>\n{verts_xml}\n        </vertices>\n"
            f"        <triangles>\n{tris_xml}\n        </triangles>\n      </mesh>\n    </object>"
        )
        build_items.append(f'    <item objectid="{obj_id}"/>')

    model_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<model unit="millimeter" xml:lang="en-US" '
        'xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">\n'
        "  <resources>\n"
        + "\n".join(objects_xml)
        + "\n  </resources>\n  <build>\n"
        + "\n".join(build_items)
        + "\n  </build>\n</model>\n"
    )
    rels_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">\n'
        '  <Relationship Target="/3D/3dmodel.model" Id="rel0" '
        'Type="http://schemas.microsoft.com/3dmanufacturing/2013/01/3dmodel"/>\n'
        "</Relationships>\n"
    )
    content_types_xml = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">\n'
        '  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>\n'
        '  <Default Extension="model" ContentType="application/vnd.ms-package.3dmanufacturing-3dmodel+xml"/>\n'
        "</Types>\n"
    )
    with zipfile.ZipFile(out_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("[Content_Types].xml", content_types_xml)
        zf.writestr("_rels/.rels", rels_xml)
        zf.writestr("3D/3dmodel.model", model_xml)


def _compute_geometry_metadata(
    compound: cq.Shape, named_interfaces: list[dict[str, Any]]
) -> dict[str, Any]:
    occ = compound.wrapped
    bbox = Bnd_Box()
    BRepBndLib.AddOptimal_s(occ, bbox)
    xmin, ymin, zmin, xmax, ymax, zmax = bbox.Get()

    v_props = GProp_GProps()
    BRepGProp.VolumeProperties_s(occ, v_props)
    volume_mm3 = abs(float(v_props.Mass()))
    cog = v_props.CentreOfMass()

    s_props = GProp_GProps()
    BRepGProp.SurfaceProperties_s(occ, s_props)
    surface_area_mm2 = abs(float(s_props.Mass()))

    solid_count = 0
    s_exp = TopExp_Explorer(occ, TopAbs_SOLID)
    while s_exp.More():
        solid_count += 1
        s_exp.Next()

    face_count = 0
    f_exp = TopExp_Explorer(occ, TopAbs_FACE)
    while f_exp.More():
        face_count += 1
        f_exp.Next()

    analyzer = BRepCheck_Analyzer(occ)
    is_watertight = bool(analyzer.IsValid() and solid_count > 0 and volume_mm3 > 0.0)

    return {
        "units": "mm",
        "bounding_box_mm": {
            "min": [round(xmin, 6), round(ymin, 6), round(zmin, 6)],
            "max": [round(xmax, 6), round(ymax, 6), round(zmax, 6)],
            "size": [
                round(xmax - xmin, 6),
                round(ymax - ymin, 6),
                round(zmax - zmin, 6),
            ],
        },
        "volume_mm3": round(volume_mm3, 6),
        "surface_area_mm2": round(surface_area_mm2, 6),
        "center_of_gravity_mm": [
            round(float(cog.X()), 6),
            round(float(cog.Y()), 6),
            round(float(cog.Z()), 6),
        ],
        "solid_count": solid_count,
        "face_count": face_count,
        "is_watertight": is_watertight,
        "named_interfaces": named_interfaces,
    }


def main() -> int:
    in_dir = Path("/work/in")
    out_dir = Path("/work/out")
    out_dir.mkdir(parents=True, exist_ok=True)
    job = json.loads((in_dir / "job.json").read_text(encoding="utf-8"))
    script_path = in_dir / "script.py"
    source = script_path.read_text(encoding="utf-8")

    ns: dict[str, Any] = {"__name__": "__main__", "__file__": str(script_path), "cq": cq}
    try:
        code = compile(source, str(script_path), "exec")
        exec(code, ns, ns)
        if callable(ns.get("build")):
            target = ns["build"](ns["PARAMS"])
        else:
            target = (
                ns.get("result")
                if ns.get("result") is not None
                else ns.get("part")
                if ns.get("part") is not None
                else ns.get("assembly")
            )
        if target is None:
            raise ValueError(
                "CAD script must define `def build(params)` or assign `result`, `part`, or `assembly`"
            )

        named_interfaces: list[dict[str, Any]] = []
        if callable(ns.get("build_interfaces")):
            raw_if = ns["build_interfaces"](ns["PARAMS"])
            if isinstance(raw_if, list):
                named_interfaces = raw_if
        elif isinstance(ns.get("INTERFACES"), list):
            named_interfaces = ns["INTERFACES"]

        compound, parts = _to_shape_parts(target)
        logical_name = job["logical_name"]
        formats = job["export_formats"]
        lin_defl = float(job["mesh_linear_deflection_mm"])
        ang_defl = float(job["mesh_angular_deflection_deg"])

        if "step" in formats:
            step_path = out_dir / f"{logical_name}.step"
            if isinstance(target, cq.Assembly):
                target.export(str(step_path), exportType="STEP")
            else:
                cq.exporters.export(compound, str(step_path), exportType="STEP")

        if "stl" in formats:
            stl_path = out_dir / f"{logical_name}.stl"
            cq.exporters.export(
                compound,
                str(stl_path),
                exportType="STL",
                tolerance=lin_defl,
                angularTolerance=math.radians(ang_defl),
            )

        if "3mf" in formats:
            tmf_path = out_dir / f"{logical_name}.3mf"
            try:
                cq.exporters.export(
                    compound,
                    str(tmf_path),
                    exportType="3MF",
                    tolerance=lin_defl,
                    angularTolerance=math.radians(ang_defl),
                )
            except Exception:
                _export_3mf_fallback(parts, tmf_path, lin_defl, ang_defl)

        if "glb" in formats:
            glb_path = out_dir / f"{logical_name}.glb"
            _export_glb(parts, glb_path, lin_defl, ang_defl)

        geom_meta = _compute_geometry_metadata(compound, named_interfaces)
        (out_dir / "_cad_meta.json").write_text(
            json.dumps({"geometry_metadata": geom_meta}),
            encoding="utf-8",
        )
        return 0
    except OSError as exc:
        if exc.errno in SANDBOX_ERRNOS:
            tb_exc = traceback.TracebackException.from_exception(exc)
            _write_error(
                out_dir,
                error_code="SANDBOX_VIOLATION",
                message=f"Sandbox blocked disallowed OS/network operation: {exc}",
                line=_extract_script_line(tb_exc, str(script_path)),
                tb=traceback.format_exc(),
                hints=["Remove filesystem access outside /work and remove network calls."],
            )
            return 2
        tb_exc = traceback.TracebackException.from_exception(exc)
        _write_error(
            out_dir,
            error_code="KERNEL_ERROR",
            message=str(exc),
            line=_extract_script_line(tb_exc, str(script_path)),
            tb=traceback.format_exc(),
            hints=_compute_repair_hints(exc),
        )
        return 1
    except Exception as exc:
        tb_exc = traceback.TracebackException.from_exception(exc)
        _write_error(
            out_dir,
            error_code="KERNEL_ERROR",
            message=f"{type(exc).__name__}: {exc}",
            line=_extract_script_line(tb_exc, str(script_path)),
            tb=traceback.format_exc(),
            hints=_compute_repair_hints(exc),
        )
        return 1


if __name__ == "__main__":
    sys.exit(main())
