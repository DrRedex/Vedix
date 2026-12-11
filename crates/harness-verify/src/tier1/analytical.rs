//! Strict-SI closed-form structural and thermal analytical checks for Tier 1 verification.
//!
//! Every input is validated before use; non-finite, zero, negative, or physically nonsensical
//! values are rejected with [`VerifyError::InvalidInput`] rather than silently producing a pass.

use std::f64::consts::PI;

use harness_core::VerificationStatus;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::VerificationCheckItem;
use crate::error::VerifyError;

/// One analytical check request, identified by a caller-supplied stable `check_id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnalyticalCheckSpec {
    pub check_id: String,
    pub check: AnalyticalCheckKind,
}

/// Closed-form analytical check kinds (all quantities in strict SI units).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AnalyticalCheckKind {
    /// Cantilever beam bending stress from a tip force and section modulus.
    CantileverBeamStress {
        tip_force_n: f64,
        length_m: f64,
        section_modulus_m3: f64,
        yield_strength_pa: f64,
        min_safety_factor: f64,
    },
    /// Uniform axial stress and safety factor.
    AxialLoad {
        axial_force_n: f64,
        cross_section_area_m2: f64,
        yield_strength_pa: f64,
        min_safety_factor: f64,
    },
    /// Euler column buckling load with an effective-length factor `K`.
    EulerBuckling {
        compressive_force_n: f64,
        youngs_modulus_pa: f64,
        min_moment_of_inertia_m4: f64,
        length_m: f64,
        effective_length_factor_k: f64,
        min_safety_factor: f64,
    },
    /// One-dimensional steady conduction plus convection thermal network.
    ThermalConductionConvection {
        power_dissipation_w: f64,
        ambient_temp_k: f64,
        max_junction_temp_k: f64,
        conduction_thickness_m: f64,
        thermal_conductivity_w_mk: f64,
        conduction_area_m2: f64,
        convection_h_w_m2k: f64,
        convection_area_m2: f64,
        min_temp_margin_k: f64,
    },
}

fn require_positive(field: &str, value: f64) -> Result<(), VerifyError> {
    if !value.is_finite() || value <= 0.0 {
        return Err(VerifyError::InvalidInput(format!(
            "`{field}` must be finite and > 0 (got {value})"
        )));
    }
    Ok(())
}

fn require_non_negative(field: &str, value: f64) -> Result<(), VerifyError> {
    if !value.is_finite() || value < 0.0 {
        return Err(VerifyError::InvalidInput(format!(
            "`{field}` must be finite and >= 0 (got {value})"
        )));
    }
    Ok(())
}

fn validate_check_id(check_id: &str) -> Result<(), VerifyError> {
    if check_id.trim().is_empty() {
        return Err(VerifyError::InvalidInput(
            "analytical check_id must not be empty".to_owned(),
        ));
    }
    Ok(())
}

/// Evaluates one analytical check, returning a [`VerificationCheckItem`] with rich SI details.
///
/// Structural checks compare the exact computed safety factor with `>= min_safety_factor` (no
/// epsilon is applied, so boundary behaviour is deterministic and caller-controlled). Thermal
/// checks pass only when both the junction-temperature ceiling and the temperature-margin floor are
/// satisfied.
pub fn evaluate_check(
    spec: &AnalyticalCheckSpec,
) -> Result<VerificationCheckItem, VerifyError> {
    validate_check_id(&spec.check_id)?;
    match &spec.check {
        AnalyticalCheckKind::CantileverBeamStress {
            tip_force_n,
            length_m,
            section_modulus_m3,
            yield_strength_pa,
            min_safety_factor,
        } => {
            require_positive("tip_force_n", *tip_force_n)?;
            require_positive("length_m", *length_m)?;
            require_positive("section_modulus_m3", *section_modulus_m3)?;
            require_positive("yield_strength_pa", *yield_strength_pa)?;
            require_positive("min_safety_factor", *min_safety_factor)?;

            let bending_moment_nm = tip_force_n * length_m;
            let max_stress_pa = bending_moment_nm / section_modulus_m3;
            let safety_factor = yield_strength_pa / max_stress_pa;
            let status = if safety_factor >= *min_safety_factor {
                VerificationStatus::Passed
            } else {
                VerificationStatus::Failed
            };
            Ok(VerificationCheckItem {
                check_id: spec.check_id.clone(),
                status,
                summary: format!(
                    "Cantilever bending stress {:.6e} Pa, safety factor {:.4} \
                     (minimum {:.4}, yield {:.6e} Pa)",
                    max_stress_pa, safety_factor, min_safety_factor, yield_strength_pa
                ),
                details_json: json!({
                    "kind": "cantilever_beam_stress",
                    "tip_force_n": tip_force_n,
                    "length_m": length_m,
                    "section_modulus_m3": section_modulus_m3,
                    "yield_strength_pa": yield_strength_pa,
                    "bending_moment_nm": bending_moment_nm,
                    "max_stress_pa": max_stress_pa,
                    "safety_factor": safety_factor,
                    "min_safety_factor": min_safety_factor,
                }),
            })
        }
        AnalyticalCheckKind::AxialLoad {
            axial_force_n,
            cross_section_area_m2,
            yield_strength_pa,
            min_safety_factor,
        } => {
            require_positive("axial_force_n", *axial_force_n)?;
            require_positive("cross_section_area_m2", *cross_section_area_m2)?;
            require_positive("yield_strength_pa", *yield_strength_pa)?;
            require_positive("min_safety_factor", *min_safety_factor)?;

            let stress_pa = axial_force_n / cross_section_area_m2;
            let safety_factor = yield_strength_pa / stress_pa;
            let status = if safety_factor >= *min_safety_factor {
                VerificationStatus::Passed
            } else {
                VerificationStatus::Failed
            };
            Ok(VerificationCheckItem {
                check_id: spec.check_id.clone(),
                status,
                summary: format!(
                    "Axial stress {:.6e} Pa, safety factor {:.4} (minimum {:.4})",
                    stress_pa, safety_factor, min_safety_factor
                ),
                details_json: json!({
                    "kind": "axial_load",
                    "axial_force_n": axial_force_n,
                    "cross_section_area_m2": cross_section_area_m2,
                    "yield_strength_pa": yield_strength_pa,
                    "stress_pa": stress_pa,
                    "safety_factor": safety_factor,
                    "min_safety_factor": min_safety_factor,
                }),
            })
        }
        AnalyticalCheckKind::EulerBuckling {
            compressive_force_n,
            youngs_modulus_pa,
            min_moment_of_inertia_m4,
            length_m,
            effective_length_factor_k,
            min_safety_factor,
        } => {
            require_positive("compressive_force_n", *compressive_force_n)?;
            require_positive("youngs_modulus_pa", *youngs_modulus_pa)?;
            require_positive("min_moment_of_inertia_m4", *min_moment_of_inertia_m4)?;
            require_positive("length_m", *length_m)?;
            require_positive("effective_length_factor_k", *effective_length_factor_k)?;
            require_positive("min_safety_factor", *min_safety_factor)?;

            let effective_length_m = effective_length_factor_k * length_m;
            let critical_load_n =
                (PI * PI * youngs_modulus_pa * min_moment_of_inertia_m4)
                    / (effective_length_m * effective_length_m);
            let safety_factor = critical_load_n / compressive_force_n;
            let status = if safety_factor >= *min_safety_factor {
                VerificationStatus::Passed
            } else {
                VerificationStatus::Failed
            };
            Ok(VerificationCheckItem {
                check_id: spec.check_id.clone(),
                status,
                summary: format!(
                    "Euler critical load {:.6e} N (K={:.3}), safety factor {:.4} (minimum {:.4})",
                    critical_load_n, effective_length_factor_k, safety_factor, min_safety_factor
                ),
                details_json: json!({
                    "kind": "euler_buckling",
                    "compressive_force_n": compressive_force_n,
                    "youngs_modulus_pa": youngs_modulus_pa,
                    "min_moment_of_inertia_m4": min_moment_of_inertia_m4,
                    "length_m": length_m,
                    "effective_length_factor_k": effective_length_factor_k,
                    "effective_length_m": effective_length_m,
                    "critical_load_n": critical_load_n,
                    "safety_factor": safety_factor,
                    "min_safety_factor": min_safety_factor,
                }),
            })
        }
        AnalyticalCheckKind::ThermalConductionConvection {
            power_dissipation_w,
            ambient_temp_k,
            max_junction_temp_k,
            conduction_thickness_m,
            thermal_conductivity_w_mk,
            conduction_area_m2,
            convection_h_w_m2k,
            convection_area_m2,
            min_temp_margin_k,
        } => {
            require_non_negative("power_dissipation_w", *power_dissipation_w)?;
            require_positive("ambient_temp_k", *ambient_temp_k)?;
            require_positive("max_junction_temp_k", *max_junction_temp_k)?;
            if max_junction_temp_k <= ambient_temp_k {
                return Err(VerifyError::InvalidInput(format!(
                    "`max_junction_temp_k` ({max_junction_temp_k}) must be > \
                     `ambient_temp_k` ({ambient_temp_k})"
                )));
            }
            require_non_negative("conduction_thickness_m", *conduction_thickness_m)?;
            require_positive("thermal_conductivity_w_mk", *thermal_conductivity_w_mk)?;
            require_positive("conduction_area_m2", *conduction_area_m2)?;
            require_positive("convection_h_w_m2k", *convection_h_w_m2k)?;
            require_positive("convection_area_m2", *convection_area_m2)?;
            require_non_negative("min_temp_margin_k", *min_temp_margin_k)?;

            let r_cond_k_per_w =
                conduction_thickness_m / (thermal_conductivity_w_mk * conduction_area_m2);
            let r_conv_k_per_w = 1.0 / (convection_h_w_m2k * convection_area_m2);
            let total_thermal_resistance_k_per_w = r_cond_k_per_w + r_conv_k_per_w;
            let junction_temp_k =
                ambient_temp_k + power_dissipation_w * total_thermal_resistance_k_per_w;
            let temp_margin_k = max_junction_temp_k - junction_temp_k;
            let status = if junction_temp_k <= *max_junction_temp_k
                && temp_margin_k >= *min_temp_margin_k
            {
                VerificationStatus::Passed
            } else {
                VerificationStatus::Failed
            };
            Ok(VerificationCheckItem {
                check_id: spec.check_id.clone(),
                status,
                summary: format!(
                    "Junction temperature {:.4} K (limit {:.4} K), margin {:.4} K \
                     (minimum {:.4} K)",
                    junction_temp_k, max_junction_temp_k, temp_margin_k, min_temp_margin_k
                ),
                details_json: json!({
                    "kind": "thermal_conduction_convection",
                    "power_dissipation_w": power_dissipation_w,
                    "ambient_temp_k": ambient_temp_k,
                    "max_junction_temp_k": max_junction_temp_k,
                    "conduction_thickness_m": conduction_thickness_m,
                    "thermal_conductivity_w_mk": thermal_conductivity_w_mk,
                    "conduction_area_m2": conduction_area_m2,
                    "convection_h_w_m2k": convection_h_w_m2k,
                    "convection_area_m2": convection_area_m2,
                    "r_cond_k_per_w": r_cond_k_per_w,
                    "r_conv_k_per_w": r_conv_k_per_w,
                    "total_thermal_resistance_k_per_w": total_thermal_resistance_k_per_w,
                    "junction_temp_k": junction_temp_k,
                    "temp_margin_k": temp_margin_k,
                    "min_temp_margin_k": min_temp_margin_k,
                }),
            })
        }
    }
}
