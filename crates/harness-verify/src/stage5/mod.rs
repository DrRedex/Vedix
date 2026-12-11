//! Stage 5 cross-domain integration audit: deterministic checks, semantic LLM grading, and
//! engineering-waiver routing.

pub mod deterministic;
pub mod grader;

pub use deterministic::{
    run_deterministic_stage5_checks, DeterministicCheckFinding, Stage5DeterministicInput,
};
pub use grader::{
    apply_stage5_action, run_stage5_integration_audit, SemanticAuditFinding, Stage5ActionOutcome,
    Stage5AuditInput, Stage5AuditReport, Stage5RoutingAction, WaiverRecord,
};

use serde::{Deserialize, Serialize};

/// WGS-84-independent Stage 4 CrossDomainIcdV2 document (all lengths in millimetres).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CrossDomainIcdV2 {
    pub schema_version: String,
    pub icd_version: String,
    pub coordinate_frame: IcdCoordinateFrame,
    pub thermal: IcdThermal,
    pub mechanical: IcdMechanical,
    pub pcb: IcdPcb,
    pub electrical: IcdElectrical,
    pub software: IcdSoftware,
}

/// Enclosure-global to PCB-local rigid transform definition.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdCoordinateFrame {
    pub units: String,
    pub enclosure_frame_description: String,
    pub pcb_local_frame_description: String,
    pub up_axis: String,
    pub pcb_origin_in_enclosure_mm: [f64; 3],
    pub pcb_rotation_deg: [f64; 3],
}

impl IcdCoordinateFrame {
    /// Applies `P_enc = R_z(theta_z) * R_y(theta_y) * R_x(theta_x) * [x_pcb, y_pcb, z_local]^T
    /// + pcb_origin_in_enclosure_mm`.
    #[must_use]
    pub fn transform_pcb_to_enclosure(&self, x_pcb: f64, y_pcb: f64, z_local: f64) -> [f64; 3] {
        let [rx, ry, rz] = self.pcb_rotation_deg.map(f64::to_radians);
        let (sx, cx) = rx.sin_cos();
        let (sy, cy) = ry.sin_cos();
        let (sz, cz) = rz.sin_cos();

        // R_x
        let (x1, y1, z1) = (x_pcb, y_pcb * cx - z_local * sx, y_pcb * sx + z_local * cx);
        // R_y
        let (x2, y2, z2) = (x1 * cy + z1 * sy, y1, -x1 * sy + z1 * cy);
        // R_z
        let (x3, y3, z3) = (x2 * cz - y2 * sz, x2 * sz + y2 * cz, z2);

        [
            x3 + self.pcb_origin_in_enclosure_mm[0],
            y3 + self.pcb_origin_in_enclosure_mm[1],
            z3 + self.pcb_origin_in_enclosure_mm[2],
        ]
    }
}

/// Shared thermal envelope constraints.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdThermal {
    pub estimated_power_w: Option<f64>,
    pub max_ambient_temp_c: Option<f64>,
    pub max_component_temp_c: Option<f64>,
    pub cooling_strategy: Option<String>,
    pub notes: String,
}

/// Axis-aligned enclosure/enclosure-cavity box in enclosure-global millimetres.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdBoxMm {
    pub min_mm: [f64; 3],
    pub max_mm: [f64; 3],
}

/// Mechanical enclosure, cavity, mounting-hole, and connector-cutout constraints.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdMechanical {
    pub enclosure_outer_bbox_mm: IcdBoxMm,
    pub enclosure_cavity_mm: IcdBoxMm,
    pub wall_thickness_mm: f64,
    pub min_clearance_mm: f64,
    pub mounting_holes: Vec<IcdMechanicalHole>,
    pub connector_cutouts: Vec<IcdConnectorCutout>,
}

/// Enclosure-side mounting hole in enclosure-global millimetres.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdMechanicalHole {
    pub id: String,
    pub source_interface_id: Option<String>,
    pub position_mm: [f64; 3],
    pub axis_normal: [f64; 3],
    pub diameter_mm: f64,
    pub thread_or_fastener: Option<String>,
    pub boss_height_mm: Option<f64>,
    pub keepout_radius_mm: f64,
    pub tolerance_mm: f64,
}

/// Enclosure connector cutout.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdConnectorCutout {
    pub id: String,
    pub source_interface_id: Option<String>,
    pub connector_id: String,
    pub face: String,
    pub center_mm: [f64; 3],
    pub size_mm: [f64; 2],
    pub clearance_mm: f64,
}

/// PCB physical geometry in PCB-local millimetres.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdPcb {
    pub board_id: String,
    pub thickness_mm: f64,
    pub layer_count: u32,
    pub outline_polygon_mm: Vec<[f64; 2]>,
    pub max_component_height_top_mm: f64,
    pub max_component_height_bottom_mm: f64,
    pub estimated_power_w: Option<f64>,
    pub mounting_holes: Vec<IcdPcbHole>,
    pub keepout_zones: Vec<IcdKeepoutZone>,
}

/// PCB-side mounting hole in PCB-local millimetres.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdPcbHole {
    pub id: String,
    pub source_interface_id: Option<String>,
    pub position_mm: [f64; 2],
    pub diameter_mm: f64,
    pub keepout_radius_mm: f64,
    pub plated: bool,
    pub tolerance_mm: f64,
}

/// PCB keepout polygon.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdKeepoutZone {
    pub name: String,
    pub layer: String,
    pub polygon_mm: Vec<[f64; 2]>,
    pub reason: String,
}

/// Electrical power rails and connectors.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdElectrical {
    pub power_rails: Vec<IcdPowerRail>,
    pub connectors: Vec<IcdConnector>,
}

/// Power rail budget and consumers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdPowerRail {
    pub rail_id: String,
    pub source_interface_id: Option<String>,
    pub net_name: String,
    pub nominal_v: f64,
    pub tolerance_pct: f64,
    pub max_current_a: f64,
    pub max_ripple_mv: Option<f64>,
    pub source_subsystem: String,
    pub consumers: Vec<IcdConsumer>,
}

/// Single rail consumer peak/typical current.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdConsumer {
    pub subsystem_id: String,
    pub typical_current_a: f64,
    pub peak_current_a: f64,
    /// Optional cross-reference used to reject consumers pointing at undefined rails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rail_id: Option<String>,
}

/// Physical connector placement and pinout.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdConnector {
    pub connector_id: String,
    pub source_interface_id: Option<String>,
    pub ref_des: String,
    pub part_type: String,
    pub footprint: String,
    pub side: String,
    pub position_mm: [f64; 2],
    pub rotation_deg: f64,
    pub has_enclosure_cutout: bool,
    pub pins: Vec<IcdPin>,
}

/// Connector pin signal/net mapping.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdPin {
    pub pin_number: String,
    pub signal_name: String,
    pub net_name: String,
    pub direction: String,
    pub voltage_domain_v: Option<f64>,
}

/// Software protocols and signal-net bindings.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdSoftware {
    pub openapi_spec_ref: Option<String>,
    pub comms_protocols: Vec<IcdCommsProtocol>,
}

/// One software communications protocol.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IcdCommsProtocol {
    pub protocol_id: String,
    pub source_interface_id: Option<String>,
    pub bus_type: String,
    pub scope: String,
    pub connector_id: Option<String>,
    pub signal_nets: Vec<String>,
    pub data_rate_bps: Option<u64>,
    pub framing: String,
    pub endpoints_or_messages: Vec<serde_json::Value>,
}
