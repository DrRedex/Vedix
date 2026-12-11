//! WP7 adversarial tests for Tier 1 analytical calculators, ERC/DRC grading, and the unified
//! `run_tier1_verification` pipeline.

use std::f64::consts::PI;

use harness_core::{ArtifactId, Blake3Hash};
use harness_verify::tier1::analytical::evaluate_check;
use harness_verify::tier1::erc_drc::evaluate_erc_drc;
use harness_verify::{
    run_tier1_verification, AnalyticalCheckKind, AnalyticalCheckSpec, LengthUnit, MeshInput,
    Tier1CheckInput, VerificationStatus, VerifyError,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn sample_hash() -> Blake3Hash {
    Blake3Hash::from_bytes([0x5a; 32])
}

fn push_quad(positions: &mut Vec<[f32; 3]>, indices: &mut Vec<u32>, quad: [[f32; 3]; 4]) {
    let base = positions.len() as u32;
    positions.extend_from_slice(&quad);
    indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
}

/// Outward-wound 24-vertex (split-normal) axis-aligned cube in millimetres.
fn cube_mm(part_id: &str, min: [f32; 3], edge: f32) -> MeshInput {
    let [x0, y0, z0] = min;
    let x1 = x0 + edge;
    let y1 = y0 + edge;
    let z1 = z0 + edge;
    let quads: [[[f32; 3]; 4]; 6] = [
        [[x0, y0, z1], [x1, y0, z1], [x1, y1, z1], [x0, y1, z1]],
        [[x0, y0, z0], [x0, y1, z0], [x1, y1, z0], [x1, y0, z0]],
        [[x0, y1, z0], [x0, y1, z1], [x1, y1, z1], [x1, y1, z0]],
        [[x0, y0, z0], [x1, y0, z0], [x1, y0, z1], [x0, y0, z1]],
        [[x1, y0, z0], [x1, y1, z0], [x1, y1, z1], [x1, y0, z1]],
        [[x0, y0, z0], [x0, y0, z1], [x0, y1, z1], [x0, y1, z0]],
    ];
    let mut positions = Vec::with_capacity(24);
    let mut indices = Vec::with_capacity(36);
    for quad in quads {
        push_quad(&mut positions, &mut indices, quad);
    }
    MeshInput {
        part_id: part_id.to_owned(),
        unit: LengthUnit::Millimeters,
        positions,
        indices,
        density_kg_m3: Some(2700.0),
    }
}

fn input_with(
    meshes: Vec<MeshInput>,
    analytical_checks: Vec<AnalyticalCheckSpec>,
    erc_drc_json: Option<serde_json::Value>,
) -> Tier1CheckInput {
    Tier1CheckInput {
        artifact_id: ArtifactId::new(),
        artifact_blake3_hash: sample_hash(),
        meshes,
        min_clearance_m: 0.0,
        analytical_checks,
        erc_drc_json,
    }
}

fn number(item: &harness_verify::VerificationCheckItem, key: &str) -> f64 {
    item.details_json[key]
        .as_f64()
        .unwrap_or_else(|| panic!("missing numeric detail `{key}` in {:?}", item.details_json))
}

#[tokio::test]
async fn cantilever_beam_exact_sf_pass_and_fail() {
    let pass = AnalyticalCheckSpec {
        check_id: "cantilever-pass".to_owned(),
        check: AnalyticalCheckKind::CantileverBeamStress {
            tip_force_n: 100.0,
            length_m: 0.5,
            section_modulus_m3: 2.0e-6,
            yield_strength_pa: 250.0e6,
            min_safety_factor: 2.0,
        },
    };
    let item = evaluate_check(&pass).expect("valid cantilever input");
    assert_eq!(item.status, VerificationStatus::Passed);
    assert!((number(&item, "bending_moment_nm") - 50.0).abs() <= 1e-6);
    assert!((number(&item, "max_stress_pa") - 25.0e6).abs() <= 1e-6);
    assert!((number(&item, "safety_factor") - 10.0).abs() <= 1e-6);

    let fail = AnalyticalCheckSpec {
        check_id: "cantilever-fail".to_owned(),
        check: AnalyticalCheckKind::CantileverBeamStress {
            tip_force_n: 100.0,
            length_m: 0.5,
            section_modulus_m3: 2.0e-6,
            yield_strength_pa: 10.0e6,
            min_safety_factor: 2.0,
        },
    };
    let item = evaluate_check(&fail).expect("valid cantilever input");
    assert_eq!(item.status, VerificationStatus::Failed);
    assert!((number(&item, "max_stress_pa") - 25.0e6).abs() <= 1e-6);
    assert!((number(&item, "safety_factor") - 0.4).abs() <= 1e-6);
}

#[tokio::test]
async fn axial_and_euler_buckling_exact_si_calculations() {
    let axial = AnalyticalCheckSpec {
        check_id: "axial".to_owned(),
        check: AnalyticalCheckKind::AxialLoad {
            axial_force_n: 1000.0,
            cross_section_area_m2: 1.0e-4,
            yield_strength_pa: 250.0e6,
            min_safety_factor: 2.0,
        },
    };
    let item = evaluate_check(&axial).expect("valid axial input");
    assert_eq!(item.status, VerificationStatus::Passed);
    assert!((number(&item, "stress_pa") - 10.0e6).abs() <= 1e-6);
    assert!((number(&item, "safety_factor") - 25.0).abs() <= 1e-6);

    let youngs_modulus_pa = 200.0e9;
    let inertia = 1.0e-8;
    let length_m = 1.0;
    let compressive_force_n = 10_000.0;

    for (k, expected_status) in [
        (1.0_f64, VerificationStatus::Passed),
        (2.0_f64, VerificationStatus::Failed),
    ] {
        // Explicitly mirror the documented formula: PI^2*E*I / (K*L)^2.
        let expected_critical = PI * PI * youngs_modulus_pa * inertia
            / ((k * length_m) * (k * length_m));
        let expected_sf = expected_critical / compressive_force_n;

        let spec = AnalyticalCheckSpec {
            check_id: format!("euler-k{k}"),
            check: AnalyticalCheckKind::EulerBuckling {
                compressive_force_n,
                youngs_modulus_pa,
                min_moment_of_inertia_m4: inertia,
                length_m,
                effective_length_factor_k: k,
                min_safety_factor: 1.5,
            },
        };
        let item = evaluate_check(&spec).expect("valid Euler input");
        assert_eq!(item.status, expected_status, "unexpected status for K={k}");
        assert!(
            (number(&item, "critical_load_n") - expected_critical).abs() <= 1e-6,
            "critical load mismatch for K={k}"
        );
        assert!((number(&item, "safety_factor") - expected_sf).abs() <= 1e-6);
    }
}

#[tokio::test]
async fn thermal_conduction_convection_junction_temp_and_margin() {
    let base = |max_junction_temp_k: f64, min_temp_margin_k: f64| AnalyticalCheckSpec {
        check_id: "thermal".to_owned(),
        check: AnalyticalCheckKind::ThermalConductionConvection {
            power_dissipation_w: 10.0,
            ambient_temp_k: 300.0,
            max_junction_temp_k,
            conduction_thickness_m: 0.001,
            thermal_conductivity_w_mk: 200.0,
            conduction_area_m2: 0.01,
            convection_h_w_m2k: 50.0,
            convection_area_m2: 0.02,
            min_temp_margin_k,
        },
    };

    let item = evaluate_check(&base(400.0, 10.0)).expect("valid thermal input");
    assert_eq!(item.status, VerificationStatus::Passed);
    assert!((number(&item, "r_cond_k_per_w") - 0.0005).abs() <= 1e-6);
    assert!((number(&item, "r_conv_k_per_w") - 1.0).abs() <= 1e-6);
    assert!((number(&item, "junction_temp_k") - 310.005).abs() <= 1e-6);
    assert!((number(&item, "temp_margin_k") - 89.995).abs() <= 1e-6);

    // Junction temperature exceeds the ceiling (310.005 K > 305 K).
    let item = evaluate_check(&base(305.0, 0.0)).expect("valid thermal input");
    assert_eq!(item.status, VerificationStatus::Failed);
    assert!((number(&item, "junction_temp_k") - 310.005).abs() <= 1e-6);
    assert!((number(&item, "temp_margin_k") - (-5.005)).abs() <= 1e-6);

    // Junction temperature is fine, but the required minimum margin is violated.
    let item = evaluate_check(&base(400.0, 100.0)).expect("valid thermal input");
    assert_eq!(item.status, VerificationStatus::Failed);
}

#[tokio::test]
async fn analytical_rejects_nan_inf_and_non_positive_inputs() {
    let cantilever = |tip_force_n: f64| AnalyticalCheckSpec {
        check_id: "invalid".to_owned(),
        check: AnalyticalCheckKind::CantileverBeamStress {
            tip_force_n,
            length_m: 1.0,
            section_modulus_m3: 1.0e-6,
            yield_strength_pa: 250.0e6,
            min_safety_factor: 1.0,
        },
    };
    let axial = |force: f64, area: f64| AnalyticalCheckSpec {
        check_id: "invalid".to_owned(),
        check: AnalyticalCheckKind::AxialLoad {
            axial_force_n: force,
            cross_section_area_m2: area,
            yield_strength_pa: 250.0e6,
            min_safety_factor: 1.0,
        },
    };
    let euler = |modulus: f64| AnalyticalCheckSpec {
        check_id: "invalid".to_owned(),
        check: AnalyticalCheckKind::EulerBuckling {
            compressive_force_n: 100.0,
            youngs_modulus_pa: modulus,
            min_moment_of_inertia_m4: 1.0e-8,
            length_m: 1.0,
            effective_length_factor_k: 1.0,
            min_safety_factor: 1.0,
        },
    };
    let thermal = |max_junction_temp_k: f64| AnalyticalCheckSpec {
        check_id: "invalid".to_owned(),
        check: AnalyticalCheckKind::ThermalConductionConvection {
            power_dissipation_w: 10.0,
            ambient_temp_k: 300.0,
            max_junction_temp_k,
            conduction_thickness_m: 0.001,
            thermal_conductivity_w_mk: 200.0,
            conduction_area_m2: 0.01,
            convection_h_w_m2k: 50.0,
            convection_area_m2: 0.02,
            min_temp_margin_k: 0.0,
        },
    };

    let cases = vec![
        cantilever(f64::NAN),
        cantilever(-1.0),
        axial(f64::INFINITY, 1.0e-4),
        axial(1000.0, 0.0),
        euler(0.0),
        thermal(300.0),
    ];
    for spec in cases {
        match evaluate_check(&spec) {
            Err(VerifyError::InvalidInput(_)) => {}
            other => panic!("expected InvalidInput, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn erc_drc_rejects_unexecuted_kicad_cli_no_fake_green() {
    let raw = json!({
        "executed_with_kicad_cli": false,
        "passed": true,
        "erc_errors": 0,
        "erc_warnings": 0,
        "drc_errors": 0,
        "drc_warnings": 0,
        "unconnected_items": 0,
        "violations": []
    });
    let (item, markers) = evaluate_erc_drc(&raw).expect("normalized schema is valid");
    assert_eq!(item.status, VerificationStatus::Failed);
    assert!(item.summary.contains("KiCad CLI"));
    assert!(markers.is_empty());
}

#[tokio::test]
async fn erc_drc_unconnected_net_fails_and_emits_exact_pcb_marker() {
    let raw = json!({
        "executed_with_kicad_cli": true,
        "passed": false,
        "erc_errors": 0,
        "erc_warnings": 0,
        "drc_errors": 1,
        "drc_warnings": 0,
        "unconnected_items": 1,
        "violations": [{
            "domain": "drc",
            "severity": "error",
            "rule": "unconnected_items",
            "message": "Unconnected net items",
            "position_mm": [42.5, 18.25]
        }]
    });
    let (item, markers) = evaluate_erc_drc(&raw).expect("normalized schema is valid");
    assert_eq!(item.status, VerificationStatus::Failed);
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].position_mm, [42.5, 18.25]);
    assert_eq!(markers[0].code, "unconnected_items");
}

#[tokio::test]
async fn erc_drc_parses_raw_kicad_cli_json_and_rejects_garbage_json() {
    let raw = json!({
        "violations": [{
            "type": "clearance",
            "severity": "error",
            "description": "Pad clearance violation",
            "items": [{"pos": {"x": 12.0, "y": 34.0}}]
        }],
        "unconnected_items": []
    });
    let (item, markers) = evaluate_erc_drc(&raw).expect("raw kicad-cli DRC schema is valid");
    assert_eq!(item.status, VerificationStatus::Failed);
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].position_mm, [12.0, 34.0]);
    assert_eq!(markers[0].code, "clearance");

    let raw_erc = json!({
        "sheets": [{
            "violations": [{
                "type": "power_pin_not_driven",
                "severity": "error",
                "description": "Power input not driven",
                "items": [{"pos": {"x": 1.5, "y": 2.5}}]
            }]
        }]
    });
    let (item, markers) = evaluate_erc_drc(&raw_erc).expect("raw kicad-cli ERC schema is valid");
    assert_eq!(item.status, VerificationStatus::Failed);
    assert_eq!(markers[0].position_mm, [1.5, 2.5]);

    let garbage = json!({ "foo": "bar" });
    match evaluate_erc_drc(&garbage) {
        Err(VerifyError::InvalidInput(_)) => {}
        other => panic!("garbage JSON must be rejected, got {other:?}"),
    }
}

#[tokio::test]
async fn unified_tier1_aggregates_failures_warnings_and_converts_to_stage_write() {
    // (a) Empty input is rejected.
    let empty = input_with(Vec::new(), Vec::new(), None);
    match run_tier1_verification(empty, CancellationToken::new()).await {
        Err(VerifyError::InvalidInput(_)) => {}
        other => panic!("empty input must be rejected, got {other:?}"),
    }

    // (b) A single failing analytical check forces overall failure.
    let failing = AnalyticalCheckSpec {
        check_id: "cantilever-fail".to_owned(),
        check: AnalyticalCheckKind::CantileverBeamStress {
            tip_force_n: 100.0,
            length_m: 0.5,
            section_modulus_m3: 2.0e-6,
            yield_strength_pa: 10.0e6,
            min_safety_factor: 2.0,
        },
    };
    let passing_erc = json!({
        "executed_with_kicad_cli": true,
        "passed": true,
        "erc_errors": 0,
        "erc_warnings": 0,
        "drc_errors": 0,
        "drc_warnings": 0,
        "unconnected_items": 0,
        "violations": []
    });
    let report = run_tier1_verification(
        input_with(
            vec![cube_mm("cube", [0.0; 3], 100.0)],
            vec![failing],
            Some(passing_erc),
        ),
        CancellationToken::new(),
    )
    .await
    .expect("verification runs");
    assert_eq!(report.status, VerificationStatus::Failed);
    assert_eq!(report.tier.as_str(), "heuristic");
    assert!(report.checks.iter().any(|check| check.status == VerificationStatus::Failed));
    let stage = report.to_stage_verification_write();
    assert_eq!(stage.status, VerificationStatus::Failed);
    assert_eq!(stage.metrics_json["passed"], json!(false));
    assert!(stage.report_md.contains("Tier 1 Verification Report"));

    // (c) Warnings-only (ERC warnings, no errors) aggregates to Warning.
    let warning_erc = json!({
        "executed_with_kicad_cli": true,
        "passed": true,
        "erc_errors": 0,
        "erc_warnings": 1,
        "drc_errors": 0,
        "drc_warnings": 0,
        "unconnected_items": 0,
        "violations": [{
            "domain": "erc",
            "severity": "warning",
            "rule": "library_symbol_warning",
            "message": "Missing library table entry",
            "position_mm": null
        }]
    });
    let warning_report = run_tier1_verification(
        input_with(Vec::new(), Vec::new(), Some(warning_erc)),
        CancellationToken::new(),
    )
    .await
    .expect("warning-only verification runs");
    assert_eq!(warning_report.status, VerificationStatus::Warning);
    let warning_stage = warning_report.to_stage_verification_write();
    assert_eq!(warning_stage.metrics_json["passed"], json!(true));

    // (d) Collision overlay preserves exact colliding triangles.
    let overlap_report = run_tier1_verification(
        input_with(
            vec![
                cube_mm("box-a", [0.0, 0.0, 0.0], 100.0),
                cube_mm("box-b", [50.0, 50.0, 50.0], 100.0),
            ],
            Vec::new(),
            None,
        ),
        CancellationToken::new(),
    )
    .await
    .expect("overlap verification runs");
    assert_eq!(overlap_report.status, VerificationStatus::Failed);
    assert!(!overlap_report.colliding_triangles.is_empty());
    let overlay = overlap_report.to_collision_overlay();
    assert_eq!(
        overlay.triangles.len(),
        overlap_report.colliding_triangles.len()
    );
    for (triangle, source) in overlay
        .triangles
        .iter()
        .zip(overlap_report.colliding_triangles.iter())
    {
        for (vertex_index, vertex) in source.vertices.iter().enumerate() {
            assert_eq!(triangle[vertex_index].x, vertex[0]);
            assert_eq!(triangle[vertex_index].y, vertex[1]);
            assert_eq!(triangle[vertex_index].z, vertex[2]);
        }
    }
}
