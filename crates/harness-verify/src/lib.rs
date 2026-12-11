//! Criticality-routed verification engine and laptop-safe Tier 2 resource scheduler.

#![forbid(unsafe_code)]

pub mod error;
pub mod scheduler;
pub mod stage5;
pub mod tier1;
pub mod tier2;

pub use error::{SchedulerError, VerifyError};
pub use harness_core::orchestrator::DEFAULT_SOLVER_MCP_SERVER;
pub use harness_core::{CriticalityTier, Verification, VerificationStatus};
pub use scheduler::{
    ResourceLimits, ResourceScheduler, SolverExecutionGuard, Tier2JobPermitRequest,
};
pub use tier2::{
    check_solver_health, run_tier2_simulation, GeometryUnit, SolverBackend, SolverBoundaryCondition,
    SolverCfdSpec, SolverColorMap, SolverGeometrySpec, SolverHealthReport, SolverLimitsSpec,
    SolverMaterialSpec, SolverOutputSpec, SolverScalarKind, SolverSpecV1, SolverSpiceSpec,
    SolverThermalSpec, Tier2IngestedArtifact, Tier2SimulationRequest, Tier2SimulationResult,
    MAX_STAGED_ARTIFACT_BYTES, TIER2_STAGE,
};
pub use stage5::{
    apply_stage5_action, run_deterministic_stage5_checks, run_stage5_integration_audit,
    CrossDomainIcdV2, DeterministicCheckFinding, IcdBoxMm, IcdCommsProtocol, IcdConnector,
    IcdConnectorCutout, IcdConsumer, IcdCoordinateFrame, IcdElectrical, IcdKeepoutZone,
    IcdMechanical, IcdMechanicalHole, IcdPcb, IcdPcbHole, IcdPin, IcdPowerRail, IcdSoftware,
    IcdThermal, SemanticAuditFinding, Stage5ActionOutcome, Stage5AuditInput, Stage5AuditReport,
    Stage5DeterministicInput, Stage5RoutingAction, WaiverRecord,
};
pub use tier1::{
    analyze_meshes_async, check_collisions_async, run_tier1_verification, to_collision_overlay,
    AnalyticalCheckKind, AnalyticalCheckSpec, CollidingTriangleRef, CollisionCheckResult,
    InterPartClearance, LengthUnit, MeshInput, MeshMassPropertiesSi, Tier1CheckInput,
    VerificationCheckItem, VerificationReport, CLEARANCE_EPSILON_M, MM_TO_M,
    VERTEX_WELD_TOLERANCE_M,
};
