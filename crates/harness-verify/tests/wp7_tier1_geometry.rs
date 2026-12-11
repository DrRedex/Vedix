//! WP7 adversarial tests for Tier 1 mesh watertightness, mass properties, and collision checks.

use harness_verify::{
    analyze_meshes_async, check_collisions_async, to_collision_overlay, LengthUnit, MeshInput,
    VerifyError,
};
use tokio_util::sync::CancellationToken;

const MM: LengthUnit = LengthUnit::Millimeters;
const M: LengthUnit = LengthUnit::Meters;

fn push_quad(positions: &mut Vec<[f32; 3]>, indices: &mut Vec<u32>, quad: [[f32; 3]; 4]) {
    let base = positions.len() as u32;
    positions.extend_from_slice(&quad);
    indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
}

/// Builds a 24-vertex (split-normal) axis-aligned cube with outward-facing winding.
///
/// `skip_face` lets callers drop one face (`+Z == 0`, `-Z == 1`, ...) to create an open shell.
fn cube(
    part_id: &str,
    unit: LengthUnit,
    min: [f32; 3],
    edge: f32,
    density_kg_m3: Option<f64>,
    skip_face: Option<usize>,
) -> MeshInput {
    let [x0, y0, z0] = min;
    let x1 = x0 + edge;
    let y1 = y0 + edge;
    let z1 = z0 + edge;

    let quads: [[[f32; 3]; 4]; 6] = [
        // +Z
        [
            [x0, y0, z1],
            [x1, y0, z1],
            [x1, y1, z1],
            [x0, y1, z1],
        ],
        // -Z
        [
            [x0, y0, z0],
            [x0, y1, z0],
            [x1, y1, z0],
            [x1, y0, z0],
        ],
        // +Y
        [
            [x0, y1, z0],
            [x0, y1, z1],
            [x1, y1, z1],
            [x1, y1, z0],
        ],
        // -Y
        [
            [x0, y0, z0],
            [x1, y0, z0],
            [x1, y0, z1],
            [x0, y0, z1],
        ],
        // +X
        [
            [x1, y0, z0],
            [x1, y1, z0],
            [x1, y1, z1],
            [x1, y0, z1],
        ],
        // -X
        [
            [x0, y0, z0],
            [x0, y0, z1],
            [x0, y1, z1],
            [x0, y1, z0],
        ],
    ];

    let mut positions = Vec::with_capacity(24);
    let mut indices = Vec::with_capacity(36);
    for (face, quad) in quads.into_iter().enumerate() {
        if Some(face) == skip_face {
            continue;
        }
        push_quad(&mut positions, &mut indices, quad);
    }

    MeshInput {
        part_id: part_id.to_owned(),
        unit,
        positions,
        indices,
        density_kg_m3,
    }
}

async fn analyze_one(mesh: MeshInput) -> harness_verify::MeshMassPropertiesSi {
    let mut results = analyze_meshes_async(vec![mesh], CancellationToken::new())
        .await
        .expect("mesh analysis should succeed");
    assert_eq!(results.len(), 1);
    results.pop().expect("one result")
}

#[tokio::test]
async fn closed_cube_split_normals_mm_mass_and_cog() {
    let result = analyze_one(cube("cube", MM, [0.0, 0.0, 0.0], 100.0, Some(2700.0), None)).await;

    assert!(result.is_watertight, "cube must be watertight");
    assert!(result.is_manifold, "cube must be manifold");
    assert_eq!(result.open_boundary_edges, 0);
    assert_eq!(result.non_manifold_edges, 0);
    assert_eq!(result.inconsistent_winding_edges, 0);
    assert!(!result.is_inverted_winding);

    let volume = result.volume_m3.expect("closed cube volume");
    assert!((volume - 0.001).abs() <= 1e-9, "volume was {volume}");

    let mass = result.mass_kg.expect("closed cube mass");
    assert!((mass - 2.7).abs() <= 1e-9, "mass was {mass}");

    let cog = result.center_of_gravity_m.expect("closed cube CoG");
    for (axis, got) in cog.iter().enumerate() {
        assert!(
            (got - 0.05).abs() <= 1e-9,
            "CoG axis {axis} was {got} (expected 0.05)"
        );
    }
}

#[tokio::test]
async fn far_from_origin_cube_preserves_precision() {
    // 100 mm cube whose minimum corner sits 10 km from the origin, expressed in metres.
    let shift = 10_000.0_f32;
    let edge = 0.1_f32;
    let mesh = cube("far-cube", M, [shift, shift, shift], edge, Some(1000.0), None);

    // The f32 input quantises `0.1 m` at this magnitude, so derive the exact expected geometry
    // from the stored vertices rather than from the idealised `0.1 m` value.
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for vertex in &mesh.positions {
        for axis in 0..3 {
            min[axis] = min[axis].min(vertex[axis]);
            max[axis] = max[axis].max(vertex[axis]);
        }
    }
    let extents = [
        f64::from(max[0]) - f64::from(min[0]),
        f64::from(max[1]) - f64::from(min[1]),
        f64::from(max[2]) - f64::from(min[2]),
    ];
    let expected_volume = extents[0] * extents[1] * extents[2];
    let expected_cog = [
        (f64::from(min[0]) + f64::from(max[0])) * 0.5,
        (f64::from(min[1]) + f64::from(max[1])) * 0.5,
        (f64::from(min[2]) + f64::from(max[2])) * 0.5,
    ];

    let result = analyze_one(mesh).await;
    assert!(result.is_watertight);
    assert!(!result.is_inverted_winding);

    let volume = result.volume_m3.expect("far cube volume");
    assert!(
        (volume - expected_volume).abs() <= 1e-9,
        "volume {volume} diverged from expected {expected_volume}"
    );

    let cog = result.center_of_gravity_m.expect("far cube CoG");
    for (axis, got) in cog.iter().enumerate() {
        assert!(
            (got - expected_cog[axis]).abs() <= 1e-9,
            "CoG axis {axis} was {got} (expected {})",
            expected_cog[axis]
        );
    }
}

#[tokio::test]
async fn open_shell_missing_face_fails_watertight_with_no_fake_cog() {
    let result = analyze_one(cube("open-cube", MM, [0.0; 3], 100.0, Some(2700.0), Some(0))).await;

    assert!(!result.is_watertight, "open shell must not be watertight");
    assert_eq!(
        result.open_boundary_edges, 4,
        "removing the +Z face leaves four boundary edges"
    );
    assert!(result.volume_m3.is_none(), "open shell must not report volume");
    assert!(
        result.center_of_gravity_m.is_none(),
        "open shell must not report a fake CoG"
    );
    assert!(result.mass_kg.is_none());
}

#[tokio::test]
async fn t_junction_three_faces_shared_edge_fails_manifold() {
    let mesh = MeshInput {
        part_id: "t-junction".to_owned(),
        unit: M,
        positions: vec![
            [0.0, 0.0, 0.0],
            [0.1, 0.0, 0.0],
            [0.0, 0.1, 0.0],
            [0.0, -0.1, 0.0],
            [0.0, 0.0, 0.1],
        ],
        indices: vec![0, 1, 2, 0, 1, 3, 0, 1, 4],
        density_kg_m3: None,
    };

    let result = analyze_one(mesh).await;
    assert!(!result.is_manifold, "edge shared by 3 faces is non-manifold");
    assert!(
        result.non_manifold_edges >= 1,
        "expected >= 1 non-manifold edge, got {}",
        result.non_manifold_edges
    );
    assert!(result.volume_m3.is_none());
    assert!(result.center_of_gravity_m.is_none());
}

#[tokio::test]
async fn flipped_single_face_detects_inconsistent_winding() {
    let mut mesh = cube("flipped", MM, [0.0; 3], 100.0, Some(2700.0), None);
    // Reverse the winding of the first triangle of the +Z face.
    mesh.indices.swap(1, 2);

    let result = analyze_one(mesh).await;
    assert!(
        result.has_inconsistent_winding,
        "flipping one triangle must surface inconsistent winding"
    );
    assert!(result.inconsistent_winding_edges >= 1);
    assert!(!result.is_watertight);
    assert!(result.volume_m3.is_none());
}

#[tokio::test]
async fn rejects_nan_and_invalid_mesh_inputs() {
    let mut nan_mesh = cube("nan", MM, [0.0; 3], 100.0, None, None);
    nan_mesh.positions[0][0] = f32::NAN;
    match analyze_meshes_async(vec![nan_mesh], CancellationToken::new()).await {
        Err(VerifyError::InvalidInput(_)) => {}
        other => panic!("NaN vertex must be rejected, got {other:?}"),
    }

    let mut oob_mesh = cube("oob", MM, [0.0; 3], 100.0, None, None);
    oob_mesh.indices[0] = 9999;
    match analyze_meshes_async(vec![oob_mesh], CancellationToken::new()).await {
        Err(VerifyError::InvalidInput(_)) => {}
        other => panic!("out-of-bounds index must be rejected, got {other:?}"),
    }

    let bad_density = cube("density", MM, [0.0; 3], 100.0, Some(-1.0), None);
    match analyze_meshes_async(vec![bad_density], CancellationToken::new()).await {
        Err(VerifyError::InvalidInput(_)) => {}
        other => panic!("negative density must be rejected, got {other:?}"),
    }
}

#[tokio::test]
async fn overlapping_boxes_return_exact_colliding_triangles_and_overlay() {
    let box_a = cube("box-a", MM, [0.0, 0.0, 0.0], 100.0, None, None);
    let box_b = cube("box-b", MM, [50.0, 50.0, 50.0], 100.0, None, None);

    let result = check_collisions_async(vec![box_a, box_b], CancellationToken::new())
        .await
        .expect("collision check should succeed");

    assert_eq!(result.pair_clearances.len(), 1);
    assert!(result.pair_clearances[0].collides);
    assert_eq!(result.min_inter_part_clearance_m, Some(0.0));

    assert!(
        !result.colliding_triangles.is_empty(),
        "overlapping boxes must report colliding triangles"
    );
    assert!(
        result.colliding_triangles.iter().any(|tri| tri.mesh_index == 0),
        "collisions must reference the first mesh"
    );
    assert!(
        result.colliding_triangles.iter().any(|tri| tri.mesh_index == 1),
        "collisions must reference the second mesh"
    );

    for tri in &result.colliding_triangles {
        assert_eq!(tri.vertices.len(), 3);
        for vertex in tri.vertices {
            for coord in vertex {
                assert!(coord.is_finite());
                // Vertices remain in original millimetre coordinates, never SI metres.
                assert!(
                    (0.0..=150.0).contains(&coord),
                    "unexpected source coordinate {coord}"
                );
            }
        }
    }

    let overlay = to_collision_overlay(&result.colliding_triangles);
    assert_eq!(overlay.triangles.len(), result.colliding_triangles.len());
}

#[tokio::test]
async fn separated_boxes_measure_exact_clearance_in_si_meters() {
    let box_a = cube("near-a", MM, [0.0, 0.0, 0.0], 100.0, None, None);
    let box_b = cube("near-b", MM, [101.5, 0.0, 0.0], 100.0, None, None);

    let result = check_collisions_async(vec![box_a, box_b], CancellationToken::new())
        .await
        .expect("collision check should succeed");

    assert!(
        result.colliding_triangles.is_empty(),
        "separated boxes must not report collisions"
    );
    assert_eq!(result.pair_clearances.len(), 1);
    assert!(!result.pair_clearances[0].collides);

    let clearance = result
        .min_inter_part_clearance_m
        .expect("one separated pair has a clearance");
    assert!(
        (clearance - 0.0015).abs() <= 1e-5,
        "expected 0.0015 m clearance, got {clearance}"
    );
    assert!(clearance < 0.002, "must fail a 0.002 m clearance requirement");
}

#[tokio::test]
async fn async_collision_and_mesh_checks_respect_cancellation() {
    let mesh = cube("cancelled", MM, [0.0; 3], 100.0, None, None);

    let cancel = CancellationToken::new();
    cancel.cancel();
    match analyze_meshes_async(vec![mesh.clone()], cancel.clone()).await {
        Err(VerifyError::Cancelled) => {}
        other => panic!("pre-cancelled mesh analysis must abort, got {other:?}"),
    }

    match check_collisions_async(vec![mesh.clone(), mesh], cancel).await {
        Err(VerifyError::Cancelled) => {}
        other => panic!("pre-cancelled collision check must abort, got {other:?}"),
    }
}
