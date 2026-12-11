"""Binary glTF 2.0 vertex traversal and nearest-node FEA scalar mapping.

Traversal deliberately mirrors `crates/harness-render/src/cad/loader.rs`:

* the default scene (`scene` index) is walked; when the document has no `scene`
  field, every scene is walked in document order (matching `default_scene() == None`),
* nodes are visited pre-order (the node's mesh primitives first, then children),
* primitives are emitted in mesh order, triangle primitives only,
* each primitive becomes one `CadMesh` with the world-space node transform applied.

The only difference is that positions are converted from `geometry_unit` (`mm` or `m`) to SI
meters before mapping.
"""

from __future__ import annotations

import json
import math
import os
import struct
from pathlib import Path
from typing import Any, Iterable, Sequence

from vedix_mcp_common import ErrorCode, ToolError

MAX_SCALAR_FIELD_BYTES = 128 * 1024 * 1024

_GLB_MAGIC = b"glTF"
_GLB_VERSION = 2
_CHUNK_JSON = 0x4E4F534A
_CHUNK_BIN = 0x004E4942

_COMPONENT_LAYOUT = {
    5120: ("b", 1),
    5121: ("B", 1),
    5122: ("h", 2),
    5123: ("H", 2),
    5125: ("I", 4),
    5126: ("f", 4),
}
_TYPE_COMPONENTS = {
    "SCALAR": 1,
    "VEC2": 2,
    "VEC3": 3,
    "VEC4": 4,
    "MAT2": 4,
    "MAT3": 9,
    "MAT4": 16,
}
_COLORMAPS = {
    "viridis": "Viridis",
    "inferno": "Inferno",
    "turbo": "Turbo",
    "coolwarm": "Coolwarm",
}


def _fail(message: str, *, code: str = ErrorCode.INVALID_SPEC) -> ToolError:
    return ToolError(
        error_code=code,
        message=message,
        repair_hints=[
            "Export a single self-contained binary glTF 2.0 `.glb` and provide finite SI-meter "
            "FEA nodal coordinates/scalars."
        ],
    )


def _identity() -> list[float]:
    return [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0]


def _mat_mul(a: Sequence[float], b: Sequence[float]) -> list[float]:
    """Column-major 4x4 matrix product `a * b`."""
    out = [0.0] * 16
    for col in range(4):
        for row in range(4):
            out[col * 4 + row] = sum(a[k * 4 + row] * b[col * 4 + k] for k in range(4))
    return out


def _node_matrix(node: dict[str, Any]) -> list[float]:
    if "matrix" in node:
        matrix = node["matrix"]
        if not isinstance(matrix, list) or len(matrix) != 16:
            raise _fail("node `matrix` must contain 16 numbers")
        values = [float(value) for value in matrix]
        if not all(math.isfinite(value) for value in values):
            raise _fail("node `matrix` contains non-finite values")
        return values

    tx, ty, tz = node.get("translation", [0.0, 0.0, 0.0])
    qx, qy, qz, qw = node.get("rotation", [0.0, 0.0, 0.0, 1.0])
    sx, sy, sz = node.get("scale", [1.0, 1.0, 1.0])
    numbers = [tx, ty, tz, qx, qy, qz, qw, sx, sy, sz]
    if not all(isinstance(value, (int, float)) and not isinstance(value, bool) for value in numbers):
        raise _fail("node transform contains non-numeric values")
    if not all(math.isfinite(float(value)) for value in numbers):
        raise _fail("node transform contains non-finite values")

    tx, ty, tz = float(tx), float(ty), float(tz)
    qx, qy, qz, qw = float(qx), float(qy), float(qz), float(qw)
    sx, sy, sz = float(sx), float(sy), float(sz)
    norm = math.sqrt(qx * qx + qy * qy + qz * qz + qw * qw)
    if norm == 0.0:
        raise _fail("node rotation quaternion has zero length")
    qx, qy, qz, qw = qx / norm, qy / norm, qz / norm, qw / norm

    xx, yy, zz = qx * qx, qy * qy, qz * qz
    xy, xz, yz = qx * qy, qx * qz, qy * qz
    wx, wy, wz = qw * qx, qw * qy, qw * qz

    matrix = [
        (1.0 - 2.0 * (yy + zz)) * sx,
        (2.0 * (xy + wz)) * sx,
        (2.0 * (xz - wy)) * sx,
        0.0,
        (2.0 * (xy - wz)) * sy,
        (1.0 - 2.0 * (xx + zz)) * sy,
        (2.0 * (yz + wx)) * sy,
        0.0,
        (2.0 * (xz + wy)) * sz,
        (2.0 * (yz - wx)) * sz,
        (1.0 - 2.0 * (xx + yy)) * sz,
        0.0,
        tx,
        ty,
        tz,
        1.0,
    ]
    return matrix


def _transform_point(matrix: Sequence[float], point: Sequence[float]) -> tuple[float, float, float]:
    x, y, z = point
    return (
        matrix[0] * x + matrix[4] * y + matrix[8] * z + matrix[12],
        matrix[1] * x + matrix[5] * y + matrix[9] * z + matrix[13],
        matrix[2] * x + matrix[6] * y + matrix[10] * z + matrix[14],
    )


def _parse_glb(glb_bytes: bytes) -> tuple[dict[str, Any], bytes]:
    if len(glb_bytes) < 12:
        raise _fail("GLB is shorter than the 12-byte header")
    magic, version, length = struct.unpack_from("<4sII", glb_bytes, 0)
    if magic != _GLB_MAGIC:
        raise _fail("not a binary glTF container (bad magic)")
    if version != _GLB_VERSION:
        raise _fail(f"unsupported glTF container version {version}")
    if length > len(glb_bytes):
        raise _fail("GLB declared length exceeds the supplied byte slice")

    document: dict[str, Any] | None = None
    bin_chunk = b""
    offset = 12
    while offset + 8 <= length:
        chunk_length, chunk_type = struct.unpack_from("<II", glb_bytes, offset)
        offset += 8
        end = offset + chunk_length
        if end > length:
            raise _fail("GLB chunk extends past the container length")
        payload = glb_bytes[offset:end]
        offset = end
        if chunk_type == _CHUNK_JSON:
            try:
                document = json.loads(payload.decode("utf-8").rstrip("\x00 \t\r\n"))
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                raise _fail(f"invalid GLB JSON chunk: {exc}") from exc
        elif chunk_type == _CHUNK_BIN:
            bin_chunk = payload
    if document is None:
        raise _fail("GLB contains no JSON chunk")
    if not isinstance(document, dict):
        raise _fail("GLB JSON root must be an object")
    return document, bin_chunk


def _read_accessor(
    document: dict[str, Any],
    bin_chunk: bytes,
    accessor_index: int,
    *,
    expected_type: str | None = None,
) -> list[tuple[float, ...]]:
    accessors = document.get("accessors")
    views = document.get("bufferViews")
    buffers = document.get("buffers")
    if not isinstance(accessors, list) or not isinstance(views, list) or not isinstance(buffers, list):
        raise _fail("GLB is missing accessors/bufferViews/buffers")
    if not buffers:
        raise _fail("GLB contains no buffers")
    if not isinstance(accessor_index, int) or not 0 <= accessor_index < len(accessors):
        raise _fail(f"accessor index {accessor_index} is out of bounds")
    accessor = accessors[accessor_index]
    if not isinstance(accessor, dict):
        raise _fail("accessor descriptor must be an object")
    accessor_type = accessor.get("type")
    if expected_type is not None and accessor_type != expected_type:
        raise _fail(f"accessor type {accessor_type!r} is not {expected_type!r}")
    components = _TYPE_COMPONENTS.get(accessor_type)
    if components is None:
        raise _fail(f"unsupported accessor type {accessor_type!r}")
    component_type = accessor.get("componentType")
    layout = _COMPONENT_LAYOUT.get(component_type)
    if layout is None:
        raise _fail(f"unsupported accessor componentType {component_type!r}")
    fmt, component_size = layout
    count = accessor.get("count")
    if not isinstance(count, int) or count < 0:
        raise _fail("accessor count must be a non-negative integer")
    if count == 0:
        return []
    if "bufferView" not in accessor:
        raise _fail("sparse/zero-buffer accessors are not supported")

    view_index = accessor["bufferView"]
    if not isinstance(view_index, int) or not 0 <= view_index < len(views):
        raise _fail(f"bufferView index {view_index} is out of bounds")
    view = views[view_index]
    if not isinstance(view, dict):
        raise _fail("bufferView descriptor must be an object")
    if view.get("buffer") != 0:
        raise _fail("only the embedded GLB buffer (index 0) is supported")
    if not isinstance(buffers[0], dict):
        raise _fail("buffer descriptor must be an object")
    if buffers[0].get("uri") not in (None, ""):
        raise _fail("external `.bin` buffers are not supported; export a self-contained `.glb`")

    view_offset = int(view.get("byteOffset", 0))
    view_length = int(view.get("byteLength", 0))
    if view_offset < 0 or view_length < 0 or view_offset + view_length > len(bin_chunk):
        raise _fail("bufferView extends past the embedded GLB BIN chunk")
    accessor_offset = int(accessor.get("byteOffset", 0))
    element_size = component_size * components
    stride = int(view.get("byteStride", element_size))
    if stride < element_size:
        raise _fail("bufferView byteStride is smaller than the accessor element size")
    base = view_offset + accessor_offset
    if base < 0 or base + (count - 1) * stride + element_size > view_offset + view_length:
        raise _fail("accessor data extends past its bufferView")

    normalized = bool(accessor.get("normalized", False))
    values: list[tuple[float, ...]] = []
    for index in range(count):
        offset = base + index * stride
        raw = struct.unpack_from("<" + fmt * components, bin_chunk, offset)
        if normalized and component_type in (5120, 5121, 5122, 5123):
            divisor = {5120: 127.0, 5121: 255.0, 5122: 32767.0, 5123: 65535.0}[component_type]
            raw = tuple(max(-1.0, value / divisor) for value in raw)
        values.append(tuple(float(value) for value in raw))
    return values


def _read_indices(document: dict[str, Any], bin_chunk: bytes, primitive: dict[str, Any], vertex_count: int) -> list[int]:
    if "indices" not in primitive:
        indices = list(range(vertex_count))
    else:
        raw_indices = _read_accessor(document, bin_chunk, primitive["indices"], expected_type="SCALAR")
        indices = [int(value[0]) for value in raw_indices]
    indices = indices[: (len(indices) // 3) * 3]
    if any(index < 0 or index >= vertex_count for index in indices):
        raise _fail("primitive contains an out-of-bounds vertex index")
    return indices


def parse_glb_positions(
    glb_bytes: bytes, geometry_unit: str
) -> list[list[tuple[float, float, float]]]:
    """Returns per-mesh SI-meter vertex positions matching `CadScene::meshes` order."""
    if geometry_unit not in ("mm", "m"):
        raise _fail(f"geometry_unit must be `mm` or `m` (got {geometry_unit!r})")
    unit_scale = 1e-3 if geometry_unit == "mm" else 1.0
    document, bin_chunk = _parse_glb(glb_bytes)

    nodes = document.get("nodes")
    meshes = document.get("meshes")
    if not isinstance(nodes, list) or not isinstance(meshes, list):
        raise _fail("GLB is missing `nodes` or `meshes` arrays")

    scenes = document.get("scenes")
    if not isinstance(scenes, list) or not scenes:
        raise _fail("GLB scene contains no triangle meshes (no scenes)")
    if "scene" in document:
        scene_index = document["scene"]
        if not isinstance(scene_index, int) or not 0 <= scene_index < len(scenes):
            raise _fail("GLB `scene` index is out of bounds")
        selected_scenes = [scenes[scene_index]]
    else:
        # `gltf::Document::default_scene()` returns None when the `scene` field is absent, in
        # which case the Rust loader walks every scene in document order.
        selected_scenes = list(scenes)

    out_meshes: list[list[tuple[float, float, float]]] = []

    def walk(node_index: int, parent: Sequence[float]) -> None:
        if not isinstance(node_index, int) or not 0 <= node_index < len(nodes):
            raise _fail("node index is out of bounds")
        node = nodes[node_index]
        if not isinstance(node, dict):
            raise _fail("node descriptor must be an object")
        world = _mat_mul(parent, _node_matrix(node))

        if "mesh" in node:
            mesh_index = node["mesh"]
            if not isinstance(mesh_index, int) or not 0 <= mesh_index < len(meshes):
                raise _fail("node mesh index is out of bounds")
            mesh = meshes[mesh_index]
            if not isinstance(mesh, dict):
                raise _fail("mesh descriptor must be an object")
            primitives = mesh.get("primitives")
            if not isinstance(primitives, list):
                raise _fail("mesh is missing a `primitives` array")
            for primitive in primitives:
                if not isinstance(primitive, dict):
                    raise _fail("primitive descriptor must be an object")
                if primitive.get("mode", 4) != 4:
                    continue
                attributes = primitive.get("attributes")
                if not isinstance(attributes, dict) or "POSITION" not in attributes:
                    continue
                local_positions = _read_accessor(
                    document, bin_chunk, attributes["POSITION"], expected_type="VEC3"
                )
                if not local_positions:
                    continue
                positions: list[tuple[float, float, float]] = []
                for local in local_positions:
                    wx, wy, wz = _transform_point(world, local)
                    if not (math.isfinite(wx) and math.isfinite(wy) and math.isfinite(wz)):
                        raise _fail("glTF vertex position is non-finite after transform")
                    positions.append((wx * unit_scale, wy * unit_scale, wz * unit_scale))
                indices = _read_indices(document, bin_chunk, primitive, len(positions))
                if not indices:
                    continue
                out_meshes.append(positions)

        children = node.get("children", [])
        if not isinstance(children, list):
            raise _fail("node `children` must be an array")
        for child in children:
            walk(child, world)

    for scene in selected_scenes:
        if not isinstance(scene, dict):
            raise _fail("scene descriptor must be an object")
        scene_nodes = scene.get("nodes", [])
        if not isinstance(scene_nodes, list):
            raise _fail("scene `nodes` must be an array")
        for node_index in scene_nodes:
            walk(node_index, _identity())

    if not out_meshes:
        raise _fail("GLB scene contains no triangle meshes")
    return out_meshes


def _normalize_nodal_scalars(
    nodal_scalars: Iterable[Any],
) -> list[tuple[tuple[float, float, float], float]]:
    normalized: list[tuple[tuple[float, float, float], float]] = []
    for index, item in enumerate(nodal_scalars):
        if isinstance(item, dict):
            coords = item.get("coordinates_m", item.get("position_m", item.get("coordinates")))
            if coords is None:
                raise _fail(f"nodal_scalars[{index}] is missing `coordinates_m`")
            value = item.get("value")
        elif isinstance(item, (list, tuple)) and len(item) == 2:
            coords, value = item
        else:
            raise _fail(
                f"nodal_scalars[{index}] must be (coords_m, value) or a dict with coordinates_m/value"
            )
        if not isinstance(coords, (list, tuple)) or len(coords) != 3:
            raise _fail(f"nodal_scalars[{index}] coordinates must contain 3 SI-meter values")
        try:
            x, y, z = (float(coords[0]), float(coords[1]), float(coords[2]))
        except (TypeError, ValueError) as exc:
            raise _fail(f"nodal_scalars[{index}] coordinates are not numeric") from exc
        if not (math.isfinite(x) and math.isfinite(y) and math.isfinite(z)):
            raise _fail(f"nodal_scalars[{index}] coordinates are non-finite")
        if not isinstance(value, (int, float)) or isinstance(value, bool):
            raise _fail(f"nodal_scalars[{index}].value must be numeric")
        scalar = float(value)
        if not math.isfinite(scalar):
            raise _fail(f"nodal_scalars[{index}].value is non-finite (NaN/Inf rejected)")
        normalized.append(((x, y, z), scalar))
    if not normalized:
        raise _fail("nodal_scalars must contain at least one FEA node")
    return normalized


class _NearestNodeIndex:
    """Small spatial hash with exact expanding-ring nearest-neighbour lookup."""

    def __init__(self, nodes: list[tuple[tuple[float, float, float], float]]) -> None:
        self._nodes = nodes
        self._coords = [coords for coords, _ in nodes]
        if len(nodes) <= 2048:
            self._use_brute_force = True
            return
        self._use_brute_force = False
        mins = [min(point[axis] for point in self._coords) for axis in range(3)]
        maxs = [max(point[axis] for point in self._coords) for axis in range(3)]
        diagonal = math.sqrt(sum((maxs[axis] - mins[axis]) ** 2 for axis in range(3)))
        target_cells = max(1.0, len(nodes) ** (1.0 / 3.0))
        self._cell = max(diagonal / target_cells, 1e-12)
        self._grid: dict[tuple[int, int, int], list[int]] = {}
        for index, point in enumerate(self._coords):
            key = self._key(point)
            self._grid.setdefault(key, []).append(index)

    def _key(self, point: Sequence[float]) -> tuple[int, int, int]:
        return (
            int(math.floor(point[0] / self._cell)),
            int(math.floor(point[1] / self._cell)),
            int(math.floor(point[2] / self._cell)),
        )

    def nearest_value(self, point: Sequence[float]) -> float:
        if self._use_brute_force:
            best_index = min(
                range(len(self._coords)),
                key=lambda index: (
                    (self._coords[index][0] - point[0]) ** 2
                    + (self._coords[index][1] - point[1]) ** 2
                    + (self._coords[index][2] - point[2]) ** 2
                ),
            )
            return self._nodes[best_index][1]

        key = self._key(point)
        best_index: int | None = None
        best_distance = math.inf
        ring = 0
        while True:
            for dx in range(-ring, ring + 1):
                for dy in range(-ring, ring + 1):
                    for dz in range(-ring, ring + 1):
                        if max(abs(dx), abs(dy), abs(dz)) != ring:
                            continue
                        for index in self._grid.get((key[0] + dx, key[1] + dy, key[2] + dz), ()):
                            node = self._coords[index]
                            distance = (
                                (node[0] - point[0]) ** 2
                                + (node[1] - point[1]) ** 2
                                + (node[2] - point[2]) ** 2
                            )
                            if distance < best_distance:
                                best_distance = distance
                                best_index = index
            # Every cell with Chebyshev distance > `ring` is at least `ring * cell` away, so
            # once that lower bound exceeds the best candidate we have proven nearest.
            if best_index is not None and (ring * self._cell) ** 2 > best_distance:
                break
            ring += 1
            if ring > 1_000_000:
                raise _fail("nearest-node spatial search failed to converge")
        assert best_index is not None
        return self._nodes[best_index][1]


def map_nodal_scalars_to_glb(
    glb_bytes: bytes,
    *,
    geometry_unit: str,
    nodal_scalars: Iterable[Any],
    unit_label: str = "Pa",
    colormap: str = "viridis",
    field_name: str = "field",
) -> dict[str, Any]:
    """Maps finite SI-meter FEA nodal scalars onto every `.glb` vertex by nearest node."""
    if not isinstance(unit_label, str) or not unit_label.strip():
        raise _fail("unit_label must be a non-empty string")
    if not isinstance(field_name, str) or not field_name.strip():
        raise _fail("field_name must be a non-empty string")
    colormap_key = str(colormap).lower()
    colormap_value = _COLORMAPS.get(colormap_key)
    if colormap_value is None:
        raise _fail(f"unsupported colormap {colormap!r}")

    per_mesh_positions = parse_glb_positions(glb_bytes, geometry_unit)
    nodes = _normalize_nodal_scalars(nodal_scalars)
    index = _NearestNodeIndex(nodes)

    per_mesh_scalars: list[list[float]] = []
    mapped_values: list[float] = []
    for positions in per_mesh_positions:
        mesh_values = [index.nearest_value(position) for position in positions]
        if not all(math.isfinite(value) for value in mesh_values):
            raise _fail("mapped scalar field contains non-finite values")
        per_mesh_scalars.append(mesh_values)
        mapped_values.extend(mesh_values)

    payload = {
        "per_mesh_scalars": per_mesh_scalars,
        "min_value": min(mapped_values),
        "max_value": max(mapped_values),
        "unit_label": unit_label,
        "colormap": colormap_value,
        "field_name": field_name,
    }
    # Fail closed on the 128 MiB serialized cap before the caller stages anything.
    serialize_scalar_field(payload)
    return payload


def serialize_scalar_field(payload: dict[str, Any]) -> bytes:
    try:
        data = json.dumps(payload, separators=(",", ":"), allow_nan=False).encode("utf-8")
    except (TypeError, ValueError) as exc:
        raise _fail(f"scalar field is not JSON-serializable with finite values: {exc}") from exc
    if len(data) > MAX_SCALAR_FIELD_BYTES:
        raise ToolError(
            error_code=ErrorCode.KERNEL_ERROR,
            message=(
                f"scalar_field.json would be {len(data)} bytes, exceeding the "
                f"{MAX_SCALAR_FIELD_BYTES}-byte cap"
            ),
            repair_hints=["Reduce mesh density / output field resolution."],
        )
    return data


def write_scalar_field_json(path: Path, payload: dict[str, Any]) -> int:
    data = serialize_scalar_field(payload)
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".tmp.{path.name}.{os.getpid()}")
    tmp.write_bytes(data)
    os.replace(tmp, path)
    return len(data)


# Convenience alias matching the module name.
map_scalars_to_glb = map_nodal_scalars_to_glb
