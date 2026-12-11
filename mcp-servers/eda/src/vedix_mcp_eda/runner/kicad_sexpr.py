"""Deterministic KiCad 8/10 .kicad_sch and .kicad_pcb S-expression emitter."""

from __future__ import annotations

import math
import uuid
from dataclasses import dataclass, field
from typing import Any


def _det_uuid(seed: str) -> str:
    return str(uuid.uuid5(uuid.NAMESPACE_DNS, f"vedix.eda:{seed}"))


def _q(val: str) -> str:
    escaped = val.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")
    return f'"{escaped}"'


@dataclass
class PinSpec:
    number: str
    name: str = "~"
    net: str = ""
    electrical_type: str = "passive"  # passive, input, output, bidirectional, power_in, power_out, no_connect
    local_x_mm: float = 0.0
    local_y_mm: float = 0.0
    pad_size_mm: tuple[float, float] = (0.9, 0.95)
    pad_shape: str = "roundrect"  # roundrect, rect, circle, oval
    pad_type: str = "smd"  # smd, thru_hole, np_thru_hole
    drill_mm: float | None = None


@dataclass
class ComponentSpec:
    ref_des: str
    value: str
    footprint: str
    x_mm: float
    y_mm: float
    rotation_deg: float = 0.0
    side: str = "top"  # top | bottom
    is_connector: bool = False
    courtyard_size_mm: tuple[float, float] = (3.0, 2.0)
    pins: list[PinSpec] = field(default_factory=list)
    dnp: bool = False


@dataclass
class MountingHoleSpec:
    hole_id: str
    x_mm: float
    y_mm: float
    diameter_mm: float = 3.2
    pad_diameter_mm: float | None = None
    plated: bool = False
    net: str = ""


@dataclass
class TrackSegment:
    start_mm: tuple[float, float]
    end_mm: tuple[float, float]
    width_mm: float = 0.25
    layer: str = "F.Cu"
    net: str = ""


@dataclass
class ViaSpec:
    x_mm: float
    y_mm: float
    size_mm: float = 0.6
    drill_mm: float = 0.3
    net: str = ""
    layers: tuple[str, str] = ("F.Cu", "B.Cu")


@dataclass
class SilkGraphic:
    kind: str  # line, rect, text
    layer: str = "F.SilkS"
    start_mm: tuple[float, float] = (0.0, 0.0)
    end_mm: tuple[float, float] = (0.0, 0.0)
    text: str = ""
    width_mm: float = 0.15


@dataclass
class BoardDesign:
    board_name: str = "vedix_board"
    outline_polygon_mm: list[tuple[float, float]] = field(
        default_factory=lambda: [(0.0, 0.0), (60.0, 0.0), (60.0, 40.0), (0.0, 40.0)]
    )
    thickness_mm: float = 1.6
    layer_count: int = 2
    components: list[ComponentSpec] = field(default_factory=list)
    mounting_holes: list[MountingHoleSpec] = field(default_factory=list)
    tracks: list[TrackSegment] = field(default_factory=list)
    vias: list[ViaSpec] = field(default_factory=list)
    silk_graphics: list[SilkGraphic] = field(default_factory=list)
    auto_pwr_flag: bool = True


def normalize_board_design(raw: BoardDesign | dict[str, Any], default_name: str) -> BoardDesign:
    if isinstance(raw, BoardDesign):
        return raw
    if not isinstance(raw, dict):
        raise TypeError(f"Expected BoardDesign or dict, got {type(raw).__name__}")

    outline_raw = raw.get("outline_polygon_mm")
    if outline_raw is None:
        w = float(raw.get("width_mm", 60.0))
        h = float(raw.get("height_mm", 40.0))
        outline = [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)]
    else:
        outline = [(float(pt[0]), float(pt[1])) for pt in outline_raw]

    components: list[ComponentSpec] = []
    for c in raw.get("components", []):
        pins = [
            PinSpec(
                number=str(p["number"]),
                name=str(p.get("name", "~")),
                net=str(p.get("net", "")),
                electrical_type=str(p.get("electrical_type", "passive")),
                local_x_mm=float(p.get("local_x_mm", 0.0)),
                local_y_mm=float(p.get("local_y_mm", 0.0)),
                pad_size_mm=(
                    float(p.get("pad_size_mm", [0.9, 0.95])[0]),
                    float(p.get("pad_size_mm", [0.9, 0.95])[1]),
                ),
                pad_shape=str(p.get("pad_shape", "roundrect")),
                pad_type=str(p.get("pad_type", "smd")),
                drill_mm=float(p["drill_mm"]) if p.get("drill_mm") is not None else None,
            )
            for p in c.get("pins", [])
        ]
        cy = c.get("courtyard_size_mm", [3.0, 2.0])
        components.append(
            ComponentSpec(
                ref_des=str(c["ref_des"]),
                value=str(c.get("value", "")),
                footprint=str(c.get("footprint", "Vedix:Generic")),
                x_mm=float(c["x_mm"]),
                y_mm=float(c["y_mm"]),
                rotation_deg=float(c.get("rotation_deg", 0.0)),
                side=str(c.get("side", "top")),
                is_connector=bool(c.get("is_connector", False)),
                courtyard_size_mm=(float(cy[0]), float(cy[1])),
                pins=pins,
                dnp=bool(c.get("dnp", False)),
            )
        )

    holes = [
        MountingHoleSpec(
            hole_id=str(h.get("hole_id", f"H{i+1}")),
            x_mm=float(h["x_mm"]),
            y_mm=float(h["y_mm"]),
            diameter_mm=float(h.get("diameter_mm", 3.2)),
            pad_diameter_mm=(
                float(h["pad_diameter_mm"]) if h.get("pad_diameter_mm") is not None else None
            ),
            plated=bool(h.get("plated", False)),
            net=str(h.get("net", "")),
        )
        for i, h in enumerate(raw.get("mounting_holes", []))
    ]

    tracks = [
        TrackSegment(
            start_mm=(float(t["start_mm"][0]), float(t["start_mm"][1])),
            end_mm=(float(t["end_mm"][0]), float(t["end_mm"][1])),
            width_mm=float(t.get("width_mm", 0.25)),
            layer=str(t.get("layer", "F.Cu")),
            net=str(t.get("net", "")),
        )
        for t in raw.get("tracks", [])
    ]

    vias = [
        ViaSpec(
            x_mm=float(v["x_mm"]),
            y_mm=float(v["y_mm"]),
            size_mm=float(v.get("size_mm", 0.6)),
            drill_mm=float(v.get("drill_mm", 0.3)),
            net=str(v.get("net", "")),
        )
        for v in raw.get("vias", [])
    ]

    silk = [
        SilkGraphic(
            kind=str(g.get("kind", "line")),
            layer=str(g.get("layer", "F.SilkS")),
            start_mm=(float(g.get("start_mm", [0.0, 0.0])[0]), float(g.get("start_mm", [0.0, 0.0])[1])),
            end_mm=(float(g.get("end_mm", [0.0, 0.0])[0]), float(g.get("end_mm", [0.0, 0.0])[1])),
            text=str(g.get("text", "")),
            width_mm=float(g.get("width_mm", 0.15)),
        )
        for g in raw.get("silk_graphics", [])
    ]

    return BoardDesign(
        board_name=str(raw.get("board_name", default_name)),
        outline_polygon_mm=outline,
        thickness_mm=float(raw.get("thickness_mm", 1.6)),
        layer_count=int(raw.get("layer_count", 2)),
        components=components,
        mounting_holes=holes,
        tracks=tracks,
        vias=vias,
        silk_graphics=silk,
        auto_pwr_flag=bool(raw.get("auto_pwr_flag", True)),
    )


def _collect_nets(design: BoardDesign) -> dict[str, int]:
    names: list[str] = []
    seen: set[str] = {""}
    for c in design.components:
        for p in c.pins:
            n = p.net.strip()
            if n and n.upper() != "NC" and n not in seen:
                seen.add(n)
                names.append(n)
    for h in design.mounting_holes:
        n = h.net.strip()
        if n and n not in seen:
            seen.add(n)
            names.append(n)
    for t in design.tracks:
        n = t.net.strip()
        if n and n not in seen:
            seen.add(n)
            names.append(n)
    for v in design.vias:
        n = v.net.strip()
        if n and n not in seen:
            seen.add(n)
            names.append(n)
    net_map = {"": 0}
    for idx, name in enumerate(names, start=1):
        net_map[name] = idx
    return net_map


def _pcb_layers_block(layer_count: int) -> str:
    layers = ['    (0 "F.Cu" signal)']
    if layer_count >= 4:
        layers.append('    (1 "In1.Cu" signal)')
        layers.append('    (2 "In2.Cu" signal)')
    if layer_count >= 6:
        layers.append('    (3 "In3.Cu" signal)')
        layers.append('    (4 "In4.Cu" signal)')
    if layer_count >= 8:
        layers.append('    (5 "In5.Cu" signal)')
        layers.append('    (6 "In6.Cu" signal)')
    layers.extend([
        '    (31 "B.Cu" signal)',
        '    (32 "B.Adhes" user "B.Adhesive")',
        '    (33 "F.Adhes" user "F.Adhesive")',
        '    (34 "B.Paste" user)',
        '    (35 "F.Paste" user)',
        '    (36 "B.SilkS" user "B.Silkscreen")',
        '    (37 "F.SilkS" user "F.Silkscreen")',
        '    (38 "B.Mask" user)',
        '    (39 "F.Mask" user)',
        '    (44 "Edge.Cuts" user)',
        '    (46 "B.CrtYd" user "B.Courtyard")',
        '    (47 "F.CrtYd" user "F.Courtyard")',
        '    (48 "B.Fab" user)',
        '    (49 "F.Fab" user)',
    ])
    return "\n".join(layers)


def emit_kicad_pcb(design: BoardDesign) -> str:
    net_map = _collect_nets(design)
    lines: list[str] = [
        "(kicad_pcb",
        "  (version 20240108)",
        '  (generator "vedix_eda")',
        '  (generator_version "8.0")',
        f"  (general (thickness {design.thickness_mm:.3f}))",
        '  (paper "A4")',
        "  (layers",
        _pcb_layers_block(design.layer_count),
        "  )",
        "  (setup (pad_to_mask_clearance 0))",
    ]

    for name, nid in sorted(net_map.items(), key=lambda kv: kv[1]):
        lines.append(f"  (net {nid} {_q(name)})")

    # Board Edge.Cuts closed polygon
    pts = design.outline_polygon_mm
    if len(pts) < 3:
        raise ValueError("Board outline_polygon_mm requires at least 3 vertices")
    for idx in range(len(pts)):
        x1, y1 = pts[idx]
        x2, y2 = pts[(idx + 1) % len(pts)]
        lines.append(
            f"  (gr_line (start {x1:.4f} {y1:.4f}) (end {x2:.4f} {y2:.4f}) "
            f'(stroke (width 0.15) (type solid)) (layer "Edge.Cuts") '
            f"(uuid {_q(_det_uuid(f'edge:{idx}:{x1}:{y1}:{x2}:{y2}'))}))"
        )

    # Silkscreen graphics
    for idx, g in enumerate(design.silk_graphics):
        u = _q(_det_uuid(f"silk:{idx}:{g.kind}:{g.text}"))
        if g.kind == "line":
            lines.append(
                f"  (gr_line (start {g.start_mm[0]:.4f} {g.start_mm[1]:.4f}) "
                f"(end {g.end_mm[0]:.4f} {g.end_mm[1]:.4f}) "
                f"(stroke (width {g.width_mm:.3f}) (type solid)) (layer {_q(g.layer)}) (uuid {u}))"
            )
        elif g.kind == "rect":
            lines.append(
                f"  (gr_rect (start {g.start_mm[0]:.4f} {g.start_mm[1]:.4f}) "
                f"(end {g.end_mm[0]:.4f} {g.end_mm[1]:.4f}) "
                f"(stroke (width {g.width_mm:.3f}) (type solid)) (fill none) (layer {_q(g.layer)}) (uuid {u}))"
            )
        elif g.kind == "text" and g.text:
            lines.append(
                f"  (gr_text {_q(g.text)} (at {g.start_mm[0]:.4f} {g.start_mm[1]:.4f} 0) "
                f"(layer {_q(g.layer)}) (uuid {u}) (effects (font (size 1 1) (thickness 0.15))))"
            )

    # Mounting holes
    for mh in design.mounting_holes:
        pad_dia = mh.pad_diameter_mm if mh.pad_diameter_mm is not None else (mh.diameter_mm + 1.8 if mh.plated else mh.diameter_mm)
        pad_type = "thru_hole" if mh.plated else "np_thru_hole"
        nid = net_map.get(mh.net.strip(), 0)
        net_expr = f" (net {nid} {_q(mh.net.strip())})" if (mh.plated and nid > 0) else ""
        u_fp = _q(_det_uuid(f"mh_fp:{mh.hole_id}"))
        lines.extend([
            f'  (footprint "MountingHole:MountingHole_{mh.diameter_mm:.1f}mm"',
            '    (layer "F.Cu")',
            f"    (uuid {u_fp})",
            f"    (at {mh.x_mm:.4f} {mh.y_mm:.4f} 0)",
            f'    (property "Reference" {_q(mh.hole_id)} (at 0 {-pad_dia * 0.75:.3f} 0) (layer "F.SilkS") (uuid {_q(_det_uuid(f"mh_ref:{mh.hole_id}"))}) (effects (font (size 0.8 0.8) (thickness 0.12))))',
            f'    (property "Value" "MountingHole" (at 0 {pad_dia * 0.75:.3f} 0) (layer "F.Fab") (uuid {_q(_det_uuid(f"mh_val:{mh.hole_id}"))}) (effects (font (size 0.8 0.8) (thickness 0.12))))',
            "    (attr exclude_from_pos_files exclude_from_bom)",
            f'    (fp_circle (center 0 0) (end {pad_dia * 0.5 + 0.4:.3f} 0) (stroke (width 0.05) (type solid)) (fill none) (layer "F.CrtYd") (uuid {_q(_det_uuid(f"mh_cy:{mh.hole_id}"))}))',
            f'    (pad "1" {pad_type} circle (at 0 0) (size {pad_dia:.4f} {pad_dia:.4f}) (drill {mh.diameter_mm:.4f}) (layers "*.Cu" "*.Mask"){net_expr} (uuid {_q(_det_uuid(f"mh_pad:{mh.hole_id}"))}))',
            "  )",
        ])

    # Components
    for comp in design.components:
        is_bottom = comp.side == "bottom"
        cu_layer = "B.Cu" if is_bottom else "F.Cu"
        silk_layer = "B.SilkS" if is_bottom else "F.SilkS"
        fab_layer = "B.Fab" if is_bottom else "F.Fab"
        cy_layer = "B.CrtYd" if is_bottom else "F.CrtYd"
        mask_layer = "B.Mask" if is_bottom else "F.Mask"
        paste_layer = "B.Paste" if is_bottom else "F.Paste"

        cw, ch = comp.courtyard_size_mm
        hx, hy = cw * 0.5, ch * 0.5
        has_th = any(p.pad_type in ("thru_hole", "np_thru_hole") for p in comp.pins)
        attr_str = "through_hole" if has_th else "smd"
        if comp.dnp:
            attr_str += " dnp"

        lines.extend([
            f"  (footprint {_q(comp.footprint)}",
            f"    (layer {_q(cu_layer)})",
            f"    (uuid {_q(_det_uuid(f'fp:{comp.ref_des}'))})",
            f"    (at {comp.x_mm:.4f} {comp.y_mm:.4f} {comp.rotation_deg:.3f})",
            f'    (property "Reference" {_q(comp.ref_des)} (at 0 {-hy - 0.8:.3f} 0) (layer {_q(silk_layer)}) (uuid {_q(_det_uuid(f"fp_ref:{comp.ref_des}"))}) (effects (font (size 1 1) (thickness 0.15))))',
            f'    (property "Value" {_q(comp.value)} (at 0 {hy + 0.8:.3f} 0) (layer {_q(fab_layer)}) (uuid {_q(_det_uuid(f"fp_val:{comp.ref_des}"))}) (effects (font (size 1 1) (thickness 0.15))))',
            f"    (attr {attr_str})",
            f"    (fp_rect (start {-hx:.4f} {-hy:.4f}) (end {hx:.4f} {hy:.4f}) (stroke (width 0.05) (type solid)) (fill none) (layer {_q(cy_layer)}) (uuid {_q(_det_uuid(f'fp_cy:{comp.ref_des}'))}))",
            f"    (fp_rect (start {-hx * 0.85:.4f} {-hy * 0.85:.4f}) (end {hx * 0.85:.4f} {hy * 0.85:.4f}) (stroke (width 0.12) (type solid)) (fill none) (layer {_q(silk_layer)}) (uuid {_q(_det_uuid(f'fp_sk:{comp.ref_des}'))}))",
        ])

        for p_idx, p in enumerate(comp.pins):
            net_name = "" if p.net.strip().upper() == "NC" else p.net.strip()
            nid = net_map.get(net_name, 0)
            net_expr = f" (net {nid} {_q(net_name)})" if nid > 0 else ""
            pw, ph = p.pad_size_mm
            rr = " (roundrect_rratio 0.25)" if p.pad_shape == "roundrect" else ""
            if p.pad_type == "smd":
                pad_layers = f"(layers {_q(cu_layer)} {_q(mask_layer)} {_q(paste_layer)})"
                drill_expr = ""
            else:
                pad_layers = '(layers "*.Cu" "*.Mask")'
                drill_d = p.drill_mm if p.drill_mm is not None else min(pw, ph) * 0.55
                drill_expr = f" (drill {drill_d:.4f})"
            u_pad = _q(_det_uuid(f"pad:{comp.ref_des}:{p.number}:{p_idx}"))
            lines.append(
                f"    (pad {_q(p.number)} {p.pad_type} {p.pad_shape} "
                f"(at {p.local_x_mm:.4f} {p.local_y_mm:.4f}) (size {pw:.4f} {ph:.4f})"
                f"{drill_expr} {pad_layers}{rr}{net_expr} (uuid {u_pad}))"
            )
        lines.append("  )")

    # Routed copper tracks
    for idx, t in enumerate(design.tracks):
        nid = net_map.get(t.net.strip(), 0)
        lines.append(
            f"  (segment (start {t.start_mm[0]:.4f} {t.start_mm[1]:.4f}) "
            f"(end {t.end_mm[0]:.4f} {t.end_mm[1]:.4f}) "
            f"(width {t.width_mm:.4f}) (layer {_q(t.layer)}) (net {nid}) "
            f"(uuid {_q(_det_uuid(f'seg:{idx}:{t.net}'))}))"
        )

    # Vias
    for idx, v in enumerate(design.vias):
        nid = net_map.get(v.net.strip(), 0)
        lines.append(
            f"  (via (at {v.x_mm:.4f} {v.y_mm:.4f}) (size {v.size_mm:.4f}) (drill {v.drill_mm:.4f}) "
            f"(layers {_q(v.layers[0])} {_q(v.layers[1])}) (net {nid}) "
            f"(uuid {_q(_det_uuid(f'via:{idx}:{v.net}'))}))"
        )

    lines.append(")")
    return "\n".join(lines) + "\n"


def emit_kicad_sch(design: BoardDesign) -> str:
    root_uuid = _det_uuid(f"sch_root:{design.board_name}")
    lines: list[str] = [
        "(kicad_sch",
        "  (version 20250610)",
        '  (generator "vedix_eda")',
        '  (generator_version "8.0")',
        f"  (uuid {_q(root_uuid)})",
        '  (paper "A3")',
        "  (lib_symbols",
    ]

    # Define a custom per-component symbol cleanly inside lib_symbols so any pin count works offline.
    comp_pin_layout: dict[str, list[tuple[PinSpec, float, float]]] = {}
    needs_pwr_flag_nets: set[str] = set()
    driven_power_nets: set[str] = set()

    for c in design.components:
        for p in c.pins:
            n = p.net.strip()
            if n and p.electrical_type == "power_out":
                driven_power_nets.add(n)
    for c in design.components:
        for p in c.pins:
            n = p.net.strip()
            if n and n.upper() != "NC" and p.electrical_type == "power_in" and n not in driven_power_nets:
                needs_pwr_flag_nets.add(n)

    if design.auto_pwr_flag and needs_pwr_flag_nets:
        lines.extend([
            '    (symbol "power:PWR_FLAG"',
            "      (power)",
            "      (pin_numbers (hide yes))",
            "      (pin_names (offset 0) (hide yes))",
            "      (exclude_from_sim no)",
            "      (in_bom yes)",
            "      (on_board yes)",
            '      (property "Reference" "#FLG" (at 0 1.905 0) (hide yes) (effects (font (size 1.27 1.27))))',
            '      (property "Value" "PWR_FLAG" (at 0 3.81 0) (effects (font (size 1.27 1.27))))',
            '      (property "Footprint" "" (at 0 0 0) (hide yes) (effects (font (size 1.27 1.27))))',
            '      (property "Datasheet" "" (at 0 0 0) (hide yes) (effects (font (size 1.27 1.27))))',
            '      (symbol "PWR_FLAG_0_1"',
            "        (pin power_out line (at 0 0 90) (length 0) (name \"pwr\" (effects (font (size 1.27 1.27)))) (number \"1\" (effects (font (size 1.27 1.27)))))",
            "      )",
            "      (embedded_fonts no)",
            "    )",
        ])

    for comp in design.components:
        sym_id = f"Vedix:{comp.ref_des}"
        pin_count = max(1, len(comp.pins))
        half_h = max(2.54, math.ceil(pin_count / 2) * 2.54 + 1.27)
        half_w = 5.08
        ref_prefix = "".join(ch for ch in comp.ref_des if ch.isalpha()) or "U"

        lines.extend([
            f"    (symbol {_q(sym_id)}",
            "      (pin_numbers (hide no))",
            "      (pin_names (offset 1.016))",
            "      (exclude_from_sim no)",
            "      (in_bom yes)",
            "      (on_board yes)",
            f'      (property "Reference" {_q(ref_prefix)} (at 0 {half_h + 1.27:.3f} 0) (effects (font (size 1.27 1.27))))',
            f'      (property "Value" {_q(comp.value or comp.ref_des)} (at 0 {-half_h - 1.27:.3f} 0) (effects (font (size 1.27 1.27))))',
            f'      (property "Footprint" {_q(comp.footprint)} (at 0 0 0) (hide yes) (effects (font (size 1.27 1.27))))',
            '      (property "Datasheet" "~" (at 0 0 0) (hide yes) (effects (font (size 1.27 1.27))))',
            f'      (symbol "{comp.ref_des}_0_1"',
            f"        (rectangle (start {-half_w:.3f} {-half_h:.3f}) (end {half_w:.3f} {half_h:.3f}) (stroke (width 0.254) (type default)) (fill (type background)))",
            "      )",
            f'      (symbol "{comp.ref_des}_1_1"',
        ])

        placed_pins: list[tuple[PinSpec, float, float]] = []
        for idx, p in enumerate(comp.pins):
            # Alternate left / right pins on standard 2.54mm grid
            left_side = idx % 2 == 0
            row = idx // 2
            py = half_h - 2.54 - row * 2.54
            if left_side:
                px = -half_w - 2.54
                angle = 0
            else:
                px = half_w + 2.54
                angle = 180
            etype = "passive" if p.electrical_type == "no_connect" else p.electrical_type
            lines.append(
                f"        (pin {etype} line (at {px:.3f} {py:.3f} {angle}) (length 2.54) "
                f"(name {_q(p.name or '~')} (effects (font (size 1.27 1.27)))) "
                f"(number {_q(p.number)} (effects (font (size 1.27 1.27)))))"
            )
            placed_pins.append((p, px, py))
        comp_pin_layout[comp.ref_des] = placed_pins
        lines.extend([
            "      )",
            "      (embedded_fonts no)",
            "    )",
        ])

    lines.append("  )")  # end lib_symbols

    # Place schematic instances in a clean grid (5 columns, 76.2mm horizontal, 63.5mm vertical pitch)
    for c_idx, comp in enumerate(design.components):
        col = c_idx % 4
        row = c_idx // 4
        sx = round(50.8 + col * 81.28, 3)
        sy = round(50.8 + row * 63.5, 3)
        sym_uuid = _det_uuid(f"sch_sym:{comp.ref_des}")
        pin_count = max(1, len(comp.pins))
        half_h = max(2.54, math.ceil(pin_count / 2) * 2.54 + 1.27)

        lines.extend([
            "  (symbol",
            f'    (lib_id {_q(f"Vedix:{comp.ref_des}")})',
            f"    (at {sx:.3f} {sy:.3f} 0)",
            "    (unit 1)",
            "    (exclude_from_sim no)",
            "    (in_bom yes)",
            "    (on_board yes)",
            f"    (dnp {'yes' if comp.dnp else 'no'})",
            f"    (uuid {_q(sym_uuid)})",
            f'    (property "Reference" {_q(comp.ref_des)} (at {sx:.3f} {sy - half_h - 1.27:.3f} 0) (effects (font (size 1.27 1.27))))',
            f'    (property "Value" {_q(comp.value or comp.ref_des)} (at {sx:.3f} {sy + half_h + 1.27:.3f} 0) (effects (font (size 1.27 1.27))))',
            f'    (property "Footprint" {_q(comp.footprint)} (at {sx:.3f} {sy:.3f} 0) (hide yes) (effects (font (size 1.27 1.27))))',
            f'    (property "Datasheet" "~" (at {sx:.3f} {sy:.3f} 0) (hide yes) (effects (font (size 1.27 1.27))))',
        ])
        for p_idx, (p, _, _) in enumerate(comp_pin_layout[comp.ref_des]):
            lines.append(
                f"    (pin {_q(p.number)} (uuid {_q(_det_uuid(f'sch_pin:{comp.ref_des}:{p.number}:{p_idx}'))}))"
            )
        lines.extend([
            "    (instances",
            f"      (project {_q(design.board_name)}",
            f"        (path {_q('/' + root_uuid)}",
            f"          (reference {_q(comp.ref_des)})",
            "          (unit 1)",
            "        )",
            "      )",
            "    )",
            "  )",
        ])

        # Emit 2-point wire stubs + global_label or no_connect (note KiCad schematic +Y is DOWN).
        for p_idx, (p, lpx, lpy) in enumerate(comp_pin_layout[comp.ref_des]):
            sheet_px = round(sx + lpx, 3)
            sheet_py = round(sy - lpy, 3)
            net = p.net.strip()
            if not net or net.upper() == "NC" or p.electrical_type == "no_connect":
                lines.append(
                    f"  (no_connect (at {sheet_px:.3f} {sheet_py:.3f}) "
                    f"(uuid {_q(_det_uuid(f'nc:{comp.ref_des}:{p.number}:{p_idx}'))}))"
                )
            else:
                dx = -5.08 if lpx < 0 else 5.08
                gx = round(sheet_px + dx, 3)
                gy = sheet_py
                lbl_angle = 180 if lpx < 0 else 0
                lines.append(
                    f"  (wire (pts (xy {sheet_px:.3f} {sheet_py:.3f}) (xy {gx:.3f} {gy:.3f})) "
                    f"(stroke (width 0) (type default)) "
                    f"(uuid {_q(_det_uuid(f'wire:{comp.ref_des}:{p.number}:{p_idx}'))}))"
                )
                lines.append(
                    f"  (global_label {_q(net)} (shape bidirectional) (at {gx:.3f} {gy:.3f} {lbl_angle}) "
                    f"(effects (font (size 1.27 1.27))) "
                    f"(uuid {_q(_det_uuid(f'glbl:{comp.ref_des}:{p.number}:{p_idx}'))}))"
                )

    if design.auto_pwr_flag and needs_pwr_flag_nets:
        for idx, net in enumerate(sorted(needs_pwr_flag_nets)):
            fx = round(30.48 + idx * 25.4, 3)
            fy = 20.32
            ref = f"#FLG{idx + 1:02d}"
            lines.extend([
                "  (symbol",
                '    (lib_id "power:PWR_FLAG")',
                f"    (at {fx:.3f} {fy:.3f} 0)",
                "    (unit 1)",
                "    (exclude_from_sim no)",
                "    (in_bom yes)",
                "    (on_board yes)",
                "    (dnp no)",
                f"    (uuid {_q(_det_uuid(f'pwr_flg:{net}'))})",
                f'    (property "Reference" {_q(ref)} (at {fx:.3f} {fy - 2.54:.3f} 0) (hide yes) (effects (font (size 1.27 1.27))))',
                f'    (property "Value" "PWR_FLAG" (at {fx:.3f} {fy - 3.81:.3f} 0) (effects (font (size 1.27 1.27))))',
                f'    (property "Footprint" "" (at {fx:.3f} {fy:.3f} 0) (hide yes) (effects (font (size 1.27 1.27))))',
                f'    (property "Datasheet" "" (at {fx:.3f} {fy:.3f} 0) (hide yes) (effects (font (size 1.27 1.27))))',
                f"    (pin \"1\" (uuid {_q(_det_uuid(f'pwr_flg_pin:{net}'))}))",
                "    (instances",
                f"      (project {_q(design.board_name)}",
                f"        (path {_q('/' + root_uuid)}",
                f"          (reference {_q(ref)})",
                "          (unit 1)",
                "        )",
                "      )",
                "    )",
                "  )",
                f"  (wire (pts (xy {fx:.3f} {fy:.3f}) (xy {fx:.3f} {fy + 2.54:.3f})) "
                f"(stroke (width 0) (type default)) (uuid {_q(_det_uuid(f'pwr_wire:{net}'))}))",
                f"  (global_label {_q(net)} (shape bidirectional) (at {fx:.3f} {fy + 2.54:.3f} 270) "
                f"(effects (font (size 1.27 1.27))) (uuid {_q(_det_uuid(f'pwr_lbl:{net}'))}))",
            ])

    lines.extend([
        "  (sheet_instances",
        '    (path "/" (page "1"))',
        "  )",
        ")",
    ])
    return "\n".join(lines) + "\n"


def compute_board_metadata(design: BoardDesign, net_map: dict[str, int]) -> dict[str, Any]:
    xs = [p[0] for p in design.outline_polygon_mm]
    ys = [p[1] for p in design.outline_polygon_mm]
    min_x, max_x = min(xs), max(xs)
    min_y, max_y = min(ys), max(ys)

    return {
        "units": "mm",
        "outline_bbox_mm": {
            "min": [round(min_x, 4), round(min_y, 4)],
            "max": [round(max_x, 4), round(max_y, 4)],
            "size": [round(max_x - min_x, 4), round(max_y - min_y, 4)],
        },
        "thickness_mm": design.thickness_mm,
        "layer_count": design.layer_count,
        "component_count": len(design.components),
        "net_count": max(0, len(net_map) - 1),
        "mounting_holes": [
            {
                "id": mh.hole_id,
                "position_mm": [round(mh.x_mm, 4), round(mh.y_mm, 4)],
                "diameter_mm": mh.diameter_mm,
            }
            for mh in design.mounting_holes
        ],
        "connectors": [
            {
                "ref_des": c.ref_des,
                "footprint": c.footprint,
                "side": c.side,
                "position_mm": [round(c.x_mm, 4), round(c.y_mm, 4)],
                "rotation_deg": c.rotation_deg,
            }
            for c in design.components
            if c.is_connector
        ],
    }
