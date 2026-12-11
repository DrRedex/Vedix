"""CrossDomainIcdV2, OpenAPI, and cross-domain geometric/electrical/software validator."""

from __future__ import annotations

import json
import math
import os
from pathlib import Path
from typing import Any

import yaml
from jsonschema import Draft7Validator
from openapi_spec_validator import validate as validate_openapi

from vedix_mcp_common import ErrorCode, ToolError

REPO_ROOT = Path(__file__).resolve().parents[4]


def _load_icd_v2_schema() -> dict[str, Any]:
    override = os.environ.get("VEDIX_ICD_V2_SCHEMA_PATH")
    schema_path = (
        Path(override)
        if override
        else REPO_ROOT / "prompts" / "v1" / "icd_v2.schema.json"
    )
    if not schema_path.is_file():
        raise ToolError(
            error_code=ErrorCode.INTERNAL_ERROR,
            message=f"Missing icd_v2.schema.json at {schema_path}",
        )
    return json.loads(schema_path.read_text(encoding="utf-8"))


def transform_pcb_to_enclosure(
    pt_xy: list[float],
    z_local: float,
    origin_mm: list[float],
    rotation_deg: list[float],
) -> tuple[float, float, float]:
    """Apply P_enc = R_xyz(pcb_rotation_deg) * [x_pcb, y_pcb, z_local]^T + pcb_origin_in_enclosure_mm."""
    x, y, z = float(pt_xy[0]), float(pt_xy[1]), float(z_local)
    rx, ry, rz = (math.radians(float(a)) for a in rotation_deg)

    # Rx
    cx, sx = math.cos(rx), math.sin(rx)
    y1 = y * cx - z * sx
    z1 = y * sx + z * cx
    x1 = x

    # Ry
    cy, sy = math.cos(ry), math.sin(ry)
    x2 = x1 * cy + z1 * sy
    z2 = -x1 * sy + z1 * cy
    y2 = y1

    # Rz
    cz, sz = math.cos(rz), math.sin(rz)
    x3 = x2 * cz - y2 * sz
    y3 = x2 * sz + y2 * cz
    z3 = z2

    return (
        x3 + float(origin_mm[0]),
        y3 + float(origin_mm[1]),
        z3 + float(origin_mm[2]),
    )


def validate_icd_cross_refs(
    icd: dict[str, Any],
) -> tuple[list[dict[str, Any]], list[str]]:
    checks: list[dict[str, Any]] = []
    warnings: list[str] = []
    failures: list[dict[str, Any]] = []
    hints: list[str] = []

    cf = icd["coordinate_frame"]
    origin = cf["pcb_origin_in_enclosure_mm"]
    rot = cf["pcb_rotation_deg"]
    mech = icd["mechanical"]
    pcb = icd["pcb"]
    elec = icd["electrical"]
    sw = icd["software"]

    # 1. Cavity & Board Fit
    cav_min = mech["enclosure_cavity_mm"]["min_mm"]
    cav_max = mech["enclosure_cavity_mm"]["max_mm"]
    clearance = float(mech["min_clearance_mm"])
    z_low = -float(pcb["max_component_height_bottom_mm"])
    z_high = float(pcb["thickness_mm"]) + float(pcb["max_component_height_top_mm"])

    fit_errors: list[str] = []
    for v_idx, xy in enumerate(pcb["outline_polygon_mm"]):
        for z_lbl, z_val in (("bottom", z_low), ("top", z_high)):
            px, py, pz = transform_pcb_to_enclosure(xy, z_val, origin, rot)
            if (
                px < cav_min[0] + clearance - 1e-6
                or px > cav_max[0] - clearance + 1e-6
                or py < cav_min[1] + clearance - 1e-6
                or py > cav_max[1] - clearance + 1e-6
                or pz < cav_min[2] - 1e-6
                or pz > cav_max[2] + 1e-6
            ):
                fit_errors.append(
                    f"vertex[{v_idx}] ({z_lbl}) transformed to ({px:.2f}, {py:.2f}, {pz:.2f}) mm "
                    f"exceeds cavity [{cav_min}, {cav_max}] with clearance {clearance} mm"
                )
    if fit_errors:
        checks.append({"check": "cavity_and_board_fit", "passed": False, "details": "; ".join(fit_errors[:3])})
        failures.append({"severity": "error", "code": "CAVITY_FIT", "message": fit_errors[0], "location": "pcb.outline_polygon_mm"})
        hints.append("Adjust enclosure_cavity_mm, pcb.outline_polygon_mm, component heights, or pcb_origin_in_enclosure_mm so PCB fits inside cavity.")
    else:
        checks.append({"check": "cavity_and_board_fit", "passed": True, "details": f"All {len(pcb['outline_polygon_mm'])} PCB vertices + component heights fit within enclosure cavity."})

    # 2. Mounting Hole Alignment
    mech_holes = {mh["id"]: mh for mh in mech["mounting_holes"]}
    mh_errors: list[str] = []
    for pcb_mh in pcb["mounting_holes"]:
        hid = pcb_mh["id"]
        if hid not in mech_holes:
            mh_errors.append(f"PCB mounting hole `{hid}` has no matching mechanical.mounting_holes entry")
            continue
        m_mh = mech_holes[hid]
        px, py, pz = transform_pcb_to_enclosure(pcb_mh["position_mm"], 0.0, origin, rot)
        mx, my, _mz = m_mh["position_mm"]
        dist_xy = math.hypot(px - mx, py - my)
        tol = float(pcb_mh["tolerance_mm"]) + float(m_mh["tolerance_mm"])
        if dist_xy > tol + 1e-6:
            mh_errors.append(
                f"Mounting hole `{hid}` misaligned by {dist_xy:.3f} mm (PCB->enc ({px:.2f},{py:.2f}) vs mech ({mx:.2f},{my:.2f}), tol={tol:.3f} mm)"
            )
    if mh_errors:
        checks.append({"check": "mounting_hole_alignment", "passed": False, "details": "; ".join(mh_errors)})
        failures.append({"severity": "error", "code": "MOUNTING_HOLE_MISMATCH", "message": mh_errors[0], "location": "pcb.mounting_holes"})
        hints.append("Ensure every PCB mounting_hole ID matches mechanical.mounting_holes and transformed coordinates align within tolerance.")
    else:
        checks.append({"check": "mounting_hole_alignment", "passed": True, "details": f"{len(pcb['mounting_holes'])} mounting hole(s) aligned within tolerance."})

    # 3. Connector Cutout References
    connectors = {c["connector_id"]: c for c in elec["connectors"]}
    cutout_by_conn = {co["connector_id"]: co for co in mech["connector_cutouts"]}
    cutout_errors: list[str] = []
    for cid, conn in connectors.items():
        if conn["has_enclosure_cutout"] and cid not in cutout_by_conn:
            cutout_errors.append(f"Connector `{cid}` sets has_enclosure_cutout=true but has no mechanical.connector_cutouts entry")
    for co in mech["connector_cutouts"]:
        if co["connector_id"] not in connectors:
            cutout_errors.append(f"Enclosure cutout `{co['id']}` references unknown connector_id `{co['connector_id']}`")
    if cutout_errors:
        checks.append({"check": "connector_cutout_refs", "passed": False, "details": "; ".join(cutout_errors)})
        failures.append({"severity": "error", "code": "CONNECTOR_CUTOUT_MISMATCH", "message": cutout_errors[0], "location": "mechanical.connector_cutouts"})
        hints.append("Add matching mechanical.connector_cutouts for every connector with has_enclosure_cutout=true.")
    else:
        checks.append({"check": "connector_cutout_refs", "passed": True, "details": f"{len(mech['connector_cutouts'])} connector cutout(s) verified."})

    # 4. Power Rail Budget
    rail_errors: list[str] = []
    for rail in elec["power_rails"]:
        peak_sum = sum(float(c["peak_current_a"]) for c in rail["consumers"])
        max_a = float(rail["max_current_a"])
        if peak_sum > max_a + 1e-6:
            rail_errors.append(
                f"Rail `{rail['rail_id']}` ({rail['net_name']}) peak load {peak_sum:.3f} A exceeds max_current_a {max_a:.3f} A"
            )
        elif max_a > 0 and peak_sum > 0.85 * max_a:
            warnings.append(
                f"Rail `{rail['rail_id']}` utilization is {100.0 * peak_sum / max_a:.1f}% ({peak_sum:.2f}A / {max_a:.2f}A)"
            )
    if rail_errors:
        checks.append({"check": "power_rail_budget", "passed": False, "details": "; ".join(rail_errors)})
        failures.append({"severity": "error", "code": "POWER_BUDGET_EXCEEDED", "message": rail_errors[0], "location": "electrical.power_rails"})
        hints.append("Increase power_rail max_current_a or reduce consumer peak_current_a.")
    else:
        checks.append({"check": "power_rail_budget", "passed": True, "details": f"{len(elec['power_rails'])} power rail(s) within current budget."})

    # 5. Software Comms Protocol Bindings
    proto_errors: list[str] = []
    for proto in sw["comms_protocols"]:
        pid = proto["protocol_id"]
        scope = proto["scope"]
        cid = proto["connector_id"]
        if scope == "external_connector":
            if not cid or cid not in connectors:
                proto_errors.append(
                    f"Protocol `{pid}` has scope=`external_connector` but connector_id `{cid}` does not exist in electrical.connectors"
                )
            else:
                pin_nets = {p["net_name"] for p in connectors[cid]["pins"]}
                for net in proto["signal_nets"]:
                    if net not in pin_nets:
                        proto_errors.append(
                            f"Protocol `{pid}` signal net `{net}` not found on connector `{cid}` pins"
                        )
        elif cid is not None and cid not in connectors:
            proto_errors.append(
                f"Protocol `{pid}` references unknown connector_id `{cid}`"
            )
    if proto_errors:
        checks.append({"check": "comms_protocol_bindings", "passed": False, "details": "; ".join(proto_errors)})
        failures.append({"severity": "error", "code": "PROTOCOL_BINDING_MISMATCH", "message": proto_errors[0], "location": "software.comms_protocols"})
        hints.append("Bind external_connector protocols to valid electrical.connectors[].connector_id and pin net_names; use scope='board_internal' or 'wireless_or_network' when connector_id is null.")
    else:
        checks.append({"check": "comms_protocol_bindings", "passed": True, "details": f"{len(sw['comms_protocols'])} comms protocol(s) verified."})

    if failures:
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message=f"CrossDomainIcdV2 cross-reference validation failed ({len(failures)} error(s))",
            diagnostics=failures,
            repair_hints=hints,
        )

    return checks, warnings


def validate_icd_and_openapi_payload(
    *,
    icd_json: dict[str, Any],
    openapi_yaml: str | None,
    extra_json_schemas: dict[str, Any] | None,
) -> tuple[list[dict[str, Any]], list[str]]:
    if not isinstance(icd_json, dict):
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message="`icd_json` must be a JSON object conforming to CrossDomainIcdV2",
        )

    icd_schema = _load_icd_v2_schema()
    validator = Draft7Validator(icd_schema)
    schema_errs = sorted(validator.iter_errors(icd_json), key=lambda e: list(e.path))
    if schema_errs:
        diags = [
            {
                "severity": "error",
                "code": "ICD_SCHEMA_ERROR",
                "message": err.message,
                "location": "/".join(str(p) for p in err.path) or "$",
            }
            for err in schema_errs[:10]
        ]
        raise ToolError(
            error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
            message=f"CrossDomainIcdV2 failed Draft-07 schema validation ({len(schema_errs)} error(s))",
            diagnostics=diags,
            repair_hints=[f"Fix schema violation at {diags[0]['location']}: {diags[0]['message']}"],
        )

    checks, warnings = validate_icd_cross_refs(icd_json)

    if openapi_yaml is not None:
        if not isinstance(openapi_yaml, str) or not openapi_yaml.strip():
            raise ToolError(
                error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
                message="`openapi_yaml` must be a non-empty YAML string when provided",
            )
        try:
            spec = yaml.safe_load(openapi_yaml)
            if not isinstance(spec, dict):
                raise ValueError("OpenAPI YAML root must be a mapping")
            validate_openapi(spec)
        except Exception as exc:
            raise ToolError(
                error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
                message=f"OpenAPI specification validation failed: {exc}",
                diagnostics=[{"severity": "error", "code": "OPENAPI_INVALID", "message": str(exc), "location": "openapi_yaml"}],
                repair_hints=["Fix OpenAPI 3.0/3.1 YAML structure, info/paths, or schema references."],
            ) from exc

    if extra_json_schemas:
        for name, sub_schema in extra_json_schemas.items():
            try:
                Draft7Validator.check_schema(sub_schema)
            except Exception as exc:
                raise ToolError(
                    error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
                    message=f"Extra JSON Schema `{name}` is invalid: {exc}",
                    diagnostics=[{"severity": "error", "code": "JSON_SCHEMA_INVALID", "message": str(exc), "location": name}],
                ) from exc

    return checks, warnings
