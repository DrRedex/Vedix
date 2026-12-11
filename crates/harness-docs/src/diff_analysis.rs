//! Iteration comparison engine: structured metric deltas and line-level
//! parametric source diffs.
//!
//! Core iteration diffing remains authoritative in `harness_core`; this module
//! only adds numeric delta extraction and text hunks on top of
//! [`harness_core::IterationDiff`]. All text diffing is bounded to 4 MiB per
//! file, skips binary/UTF-8/NUL-invalid blobs, and runs in `spawn_blocking`.

use std::fmt::Display;

use harness_core::{
    ArtifactKind, Blake3Hash, CriticalityTier, Domain, IterationDiff, IterationSnapshot,
    Stage3FeasibilityOutput, Verification,
};
use harness_store::HarnessStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bom::{merge_subsystem_items, parse_bom_csv};
use crate::error::DocsError;
use crate::model::ConsolidatedBom;

/// Hard per-file limit for text diffing (`4 MiB`).
pub const MAX_DIFF_BYTES: usize = 4 * 1024 * 1024;

/// Direction in which a metric is considered better.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricPolarity {
    /// Larger values are better (clearance, safety factor, temperature margin).
    HigherIsBetter,
    /// Smaller values are better (mass, stress, error counts, cost).
    LowerIsBetter,
    /// The metric is descriptive rather than inherently good/bad.
    Neutral,
}

/// Trend classification for a numeric metric delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaTrend {
    /// The metric moved in the favourable direction.
    Improved,
    /// The metric moved in the unfavourable direction.
    Regressed,
    /// No numeric change (or no comparable values).
    Unchanged,
    /// Numeric change with no inherent good/bad direction.
    ChangedNeutral,
}

/// One numeric metric comparison between a base and target iteration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricDelta {
    /// Stable metric key (e.g. `mass_kg`, `safety_factor`).
    pub metric_key: String,
    /// Human-readable label.
    pub label: String,
    /// Engineering domain that owns the metric.
    pub domain: Domain,
    /// Display unit.
    pub unit: String,
    /// Base iteration value, when available.
    pub base_value: Option<f64>,
    /// Target iteration value, when available.
    pub target_value: Option<f64>,
    /// `target - base`, when both values are finite.
    pub delta: Option<f64>,
    /// Percentage delta (`delta / base * 100`), `None` when base is zero or non-finite.
    pub delta_pct: Option<f64>,
    /// Direction in which the metric is considered better.
    pub polarity: MetricPolarity,
    /// Trend derived from `delta` and `polarity`.
    pub trend: DeltaTrend,
    /// Human-readable source of the measurement.
    pub source_label: String,
}

/// Line classification in a text diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineTag {
    /// Unchanged context line.
    Equal,
    /// Line inserted in the target.
    Insert,
    /// Line deleted from the base.
    Delete,
}

/// One line in a text diff hunk with exact 1-based line numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextDiffLine {
    /// Line classification.
    pub tag: DiffLineTag,
    /// 1-based base line number, when the line exists in the base.
    pub base_line_no: Option<usize>,
    /// 1-based target line number, when the line exists in the target.
    pub target_line_no: Option<usize>,
    /// Line content without the trailing newline.
    pub content: String,
}

/// Compact grouped text diff hunk (3 context lines).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextDiffHunk {
    /// 1-based first base line in the grouping.
    pub base_start_line: usize,
    /// 1-based first target line in the grouping.
    pub target_start_line: usize,
    /// Hunk lines.
    pub lines: Vec<TextDiffLine>,
}

/// Line-level diff for one modified textual/parametric artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModifiedSourceDiff {
    /// Artifact logical name.
    pub logical_name: String,
    /// Engineering domain.
    pub domain: Domain,
    /// Artifact kind.
    pub kind: ArtifactKind,
    /// Base artifact identifier.
    pub base_artifact_id: harness_core::ArtifactId,
    /// Target artifact identifier.
    pub target_artifact_id: harness_core::ArtifactId,
    /// Base content digest.
    pub base_hash: Blake3Hash,
    /// Target content digest.
    pub target_hash: Blake3Hash,
    /// Number of inserted lines.
    pub added_lines: usize,
    /// Number of deleted lines.
    pub removed_lines: usize,
    /// Context-grouped hunks.
    pub hunks: Vec<TextDiffHunk>,
}

/// Complete iteration comparison result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IterationComparisonReport {
    /// Core deterministic iteration diff (never altered).
    pub diff: IterationDiff,
    /// Numeric metric deltas.
    pub metric_deltas: Vec<MetricDelta>,
    /// Line-level diffs for modified textual/parametric sources.
    pub modified_sources: Vec<ModifiedSourceDiff>,
}

#[derive(Debug, Default)]
struct SnapshotMetrics {
    mass_kg: Option<f64>,
    cog_m: Option<[f64; 3]>,
    min_clearance_m: Option<f64>,
    safety_factor: Option<f64>,
    max_stress_pa: Option<f64>,
    max_temp_k: Option<f64>,
    temp_margin_k: Option<f64>,
    power_margin_pct: Option<f64>,
    erc_errors: Option<f64>,
    drc_errors: Option<f64>,
    bom_cost_usd: Option<f64>,
}

/// Compares two iterations using the core diff plus metric and source deltas.
///
/// # Errors
///
/// Returns [`DocsError::InvalidRequest`] when the underlying store cannot load
/// either snapshot or compute the core [`IterationDiff`]. Optional metric or
/// text-diff read failures are skipped without panicking.
pub async fn compare_iterations(
    store: &HarnessStore,
    base_id: harness_core::IterationId,
    target_id: harness_core::IterationId,
) -> Result<IterationComparisonReport, DocsError> {
    let base = store
        .load_iteration_snapshot(base_id)
        .await
        .map_err(store_error)?;
    let target = store
        .load_iteration_snapshot(target_id)
        .await
        .map_err(store_error)?;
    let diff = store
        .diff_iterations(base_id, target_id)
        .await
        .map_err(store_error)?;

    let mut base_metrics = extract_snapshot_metrics(&base);
    let mut target_metrics = extract_snapshot_metrics(&target);
    base_metrics.bom_cost_usd = bom_cost_for_snapshot(store, &base).await;
    target_metrics.bom_cost_usd = bom_cost_for_snapshot(store, &target).await;

    let metric_deltas = build_metric_deltas(&base_metrics, &target_metrics);
    let modified_sources = diff_modified_sources(store, &diff).await;

    Ok(IterationComparisonReport {
        diff,
        metric_deltas,
        modified_sources,
    })
}

fn store_error(error: impl Display) -> DocsError {
    DocsError::InvalidRequest(format!("iteration comparison store error: {error}"))
}

fn extract_snapshot_metrics(snapshot: &IterationSnapshot) -> SnapshotMetrics {
    let mut metrics = SnapshotMetrics::default();
    if let Some(verification) = latest_verification(snapshot, CriticalityTier::Tier1Heuristic) {
        extract_tier1(&verification.metrics_json, &mut metrics);
    }
    if let Some(verification) = latest_verification(snapshot, CriticalityTier::Tier2Solver) {
        extract_tier2(&verification.metrics_json, &mut metrics);
    }
    for verification in snapshot
        .verifications
        .iter()
        .filter(|verification| verification.tier == CriticalityTier::Tier3Integration)
    {
        extract_tier3(&verification.metrics_json, &mut metrics);
    }
    metrics
}

fn latest_verification(
    snapshot: &IterationSnapshot,
    tier: CriticalityTier,
) -> Option<&Verification> {
    snapshot
        .verifications
        .iter()
        .filter(|verification| verification.tier == tier)
        .max_by_key(|verification| (verification.executed_at, verification.id))
}

fn extract_tier1(metrics: &Value, out: &mut SnapshotMetrics) {
    if let Some(properties) = metrics.get("mass_properties").and_then(Value::as_array) {
        let mut total_mass = 0.0f64;
        let mut weighted_mass = 0.0f64;
        let mut weighted_cog = [0.0f64; 3];
        let mut cog_sum = [0.0f64; 3];
        let mut cog_count = 0usize;
        for property in properties {
            let mass = property.get("mass_kg").and_then(finite);
            let cog = property.get("center_of_gravity_m").and_then(vector3);
            if let Some(mass) = mass {
                total_mass += mass;
                if let Some(cog) = cog {
                    weighted_mass += mass;
                    for axis in 0..3 {
                        weighted_cog[axis] += mass * cog[axis];
                    }
                }
            }
            if let Some(cog) = cog {
                for axis in 0..3 {
                    cog_sum[axis] += cog[axis];
                }
                cog_count += 1;
            }
        }
        if total_mass > 0.0 {
            out.mass_kg = Some(total_mass);
        }
        if weighted_mass > 0.0 {
            out.cog_m = Some([
                weighted_cog[0] / weighted_mass,
                weighted_cog[1] / weighted_mass,
                weighted_cog[2] / weighted_mass,
            ]);
        } else if cog_count > 0 {
            out.cog_m = Some([
                cog_sum[0] / cog_count as f64,
                cog_sum[1] / cog_count as f64,
                cog_sum[2] / cog_count as f64,
            ]);
        }
    }
    if out.mass_kg.is_none() {
        out.mass_kg = sum_number(metrics, &["mass_kg", "total_mass_kg"]);
    }
    if out.cog_m.is_none() {
        out.cog_m = find_vector(
            metrics,
            &["center_of_gravity_m", "cog_m", "center_of_gravity"],
        );
    }
    if let Some(value) = min_number(metrics, &["min_inter_part_clearance_m"]) {
        out.min_clearance_m = Some(
            out.min_clearance_m
                .map_or(value, |existing| existing.min(value)),
        );
    }
    if let Some(value) = min_number(metrics, &["safety_factor"]) {
        out.safety_factor = Some(
            out.safety_factor
                .map_or(value, |existing| existing.min(value)),
        );
    }
    if let Some(value) = max_number(
        metrics,
        &["max_stress_pa", "stress_pa", "von_mises_stress_pa"],
    ) {
        out.max_stress_pa = Some(
            out.max_stress_pa
                .map_or(value, |existing| existing.max(value)),
        );
    }
    if let Some(value) = max_number(
        metrics,
        &[
            "max_temp_k",
            "max_temperature_k",
            "junction_temp_k",
            "temperature_k",
        ],
    ) {
        out.max_temp_k = Some(out.max_temp_k.map_or(value, |existing| existing.max(value)));
    }
    if let Some(value) = min_number(metrics, &["temp_margin_k"]) {
        out.temp_margin_k = Some(
            out.temp_margin_k
                .map_or(value, |existing| existing.min(value)),
        );
    }
    out.erc_errors = metrics
        .get("erc_errors")
        .and_then(finite)
        .or_else(|| sum_number(metrics, &["erc_errors"]));
    out.drc_errors = metrics
        .get("drc_errors")
        .and_then(finite)
        .or_else(|| sum_number(metrics, &["drc_errors"]));
}

fn extract_tier2(metrics: &Value, out: &mut SnapshotMetrics) {
    let summary = metrics.get("summary_metrics_si").unwrap_or(metrics);
    if let Some(value) = sum_number(summary, &["mass_kg", "total_mass_kg"]) {
        out.mass_kg = Some(value);
    }
    if out.cog_m.is_none() {
        out.cog_m = find_vector(
            summary,
            &["center_of_gravity_m", "cog_m", "center_of_gravity"],
        );
    }
    if let Some(value) = min_number(summary, &["min_inter_part_clearance_m"]) {
        out.min_clearance_m = Some(
            out.min_clearance_m
                .map_or(value, |existing| existing.min(value)),
        );
    }
    if let Some(value) = min_number(summary, &["safety_factor"]) {
        out.safety_factor = Some(
            out.safety_factor
                .map_or(value, |existing| existing.min(value)),
        );
    }
    if let Some(value) = max_number(
        summary,
        &[
            "max_stress_pa",
            "stress_pa",
            "von_mises_stress_pa",
            "max_von_mises_stress_pa",
        ],
    ) {
        out.max_stress_pa = Some(
            out.max_stress_pa
                .map_or(value, |existing| existing.max(value)),
        );
    }
    if let Some(value) = max_number(
        summary,
        &[
            "max_temp_k",
            "max_temperature_k",
            "junction_temp_k",
            "temperature_k",
        ],
    ) {
        out.max_temp_k = Some(out.max_temp_k.map_or(value, |existing| existing.max(value)));
    }
    if let Some(value) = min_number(summary, &["temp_margin_k"]) {
        out.temp_margin_k = Some(
            out.temp_margin_k
                .map_or(value, |existing| existing.min(value)),
        );
    }
}

fn extract_tier3(metrics: &Value, out: &mut SnapshotMetrics) {
    let Some(check_id) = metrics.get("check_id").and_then(Value::as_str) else {
        return;
    };
    if check_id != "power_rail_budget" {
        return;
    }
    let unit = metrics
        .get("unit")
        .and_then(Value::as_str)
        .unwrap_or("ratio");
    let measured = metrics
        .get("measured_si_or_mm")
        .and_then(finite)
        .or_else(|| {
            metrics
                .get("evidence")
                .and_then(|evidence| max_number(evidence, &["utilization"]))
        });
    let Some(measured) = measured else {
        return;
    };
    let limit = metrics
        .get("limit_si_or_mm")
        .and_then(finite)
        .unwrap_or(if unit == "%" { 100.0 } else { 1.0 });
    let margin_pct = if unit == "%" {
        limit - measured
    } else {
        (limit - measured) * 100.0
    };
    if margin_pct.is_finite() {
        out.power_margin_pct = Some(
            out.power_margin_pct
                .map_or(margin_pct, |existing| existing.min(margin_pct)),
        );
    }
}

fn build_metric_deltas(base: &SnapshotMetrics, target: &SnapshotMetrics) -> Vec<MetricDelta> {
    let mut deltas = Vec::new();

    push_metric(
        &mut deltas,
        "mass_kg",
        "System mass",
        Domain::Mechanical,
        "kg",
        base.mass_kg,
        target.mass_kg,
        MetricPolarity::LowerIsBetter,
        "Tier 1 mass properties / Tier 2 summary",
    );

    // `cog_shift_mm` is a derived displacement, not a scalar endpoint. Its
    // `base_value` is 0 and `target_value` is the Euclidean CoG movement in mm;
    // `Neutral` avoids labelling any movement as inherently good or bad.
    if let (Some(base_cog), Some(target_cog)) = (base.cog_m, target.cog_m) {
        let dx = target_cog[0] - base_cog[0];
        let dy = target_cog[1] - base_cog[1];
        let dz = target_cog[2] - base_cog[2];
        let shift_mm = (dx * dx + dy * dy + dz * dz).sqrt() * 1000.0;
        if shift_mm.is_finite() {
            deltas.push(MetricDelta {
                metric_key: "cog_shift_mm".to_owned(),
                label: "Center-of-gravity shift".to_owned(),
                domain: Domain::Mechanical,
                unit: "mm".to_owned(),
                base_value: Some(0.0),
                target_value: Some(shift_mm),
                delta: Some(shift_mm),
                delta_pct: None,
                polarity: MetricPolarity::Neutral,
                trend: if shift_mm.abs() <= f64::EPSILON {
                    DeltaTrend::Unchanged
                } else {
                    DeltaTrend::ChangedNeutral
                },
                source_label: "Tier 1 mass properties (3D Euclidean CoG displacement)".to_owned(),
            });
        }
    }

    push_metric(
        &mut deltas,
        "min_inter_part_clearance_m",
        "Minimum inter-part clearance",
        Domain::Mechanical,
        "m",
        base.min_clearance_m,
        target.min_clearance_m,
        MetricPolarity::HigherIsBetter,
        "Tier 1 collision/clearance telemetry",
    );
    push_metric(
        &mut deltas,
        "safety_factor",
        "Minimum structural safety factor",
        Domain::Mechanical,
        "ratio",
        base.safety_factor,
        target.safety_factor,
        MetricPolarity::HigherIsBetter,
        "Tier 1 analytical checks / Tier 2 solver metrics",
    );
    push_metric(
        &mut deltas,
        "max_stress_pa",
        "Maximum stress",
        Domain::Mechanical,
        "Pa",
        base.max_stress_pa,
        target.max_stress_pa,
        MetricPolarity::LowerIsBetter,
        "Tier 1 analytical checks / Tier 2 solver metrics",
    );
    push_metric(
        &mut deltas,
        "max_temp_k",
        "Maximum temperature",
        Domain::Mechanical,
        "K",
        base.max_temp_k,
        target.max_temp_k,
        MetricPolarity::LowerIsBetter,
        "Tier 1 thermal checks / Tier 2 solver metrics",
    );
    push_metric(
        &mut deltas,
        "temp_margin_k",
        "Minimum temperature margin",
        Domain::Mechanical,
        "K",
        base.temp_margin_k,
        target.temp_margin_k,
        MetricPolarity::HigherIsBetter,
        "Tier 1 thermal checks / Tier 2 solver metrics",
    );
    push_metric(
        &mut deltas,
        "power_margin_pct",
        "Power-rail margin",
        Domain::Pcb,
        "%",
        base.power_margin_pct,
        target.power_margin_pct,
        MetricPolarity::HigherIsBetter,
        "Stage 5 power_rail_budget (1 − worst utilization)",
    );
    push_metric(
        &mut deltas,
        "erc_errors",
        "ERC errors",
        Domain::Pcb,
        "count",
        base.erc_errors,
        target.erc_errors,
        MetricPolarity::LowerIsBetter,
        "Tier 1 ERC/DRC telemetry",
    );
    push_metric(
        &mut deltas,
        "drc_errors",
        "DRC errors",
        Domain::Pcb,
        "count",
        base.drc_errors,
        target.drc_errors,
        MetricPolarity::LowerIsBetter,
        "Tier 1 ERC/DRC telemetry",
    );
    push_metric(
        &mut deltas,
        "bom_cost_usd",
        "Consolidated BOM cost",
        Domain::System,
        "USD",
        base.bom_cost_usd,
        target.bom_cost_usd,
        MetricPolarity::LowerIsBetter,
        "BOM CSV + Stage 3 mechanical/software items",
    );

    deltas
}

#[allow(clippy::too_many_arguments)]
fn push_metric(
    deltas: &mut Vec<MetricDelta>,
    key: &str,
    label: &str,
    domain: Domain,
    unit: &str,
    base_value: Option<f64>,
    target_value: Option<f64>,
    polarity: MetricPolarity,
    source_label: &str,
) {
    let base_value = base_value.filter(|value| value.is_finite());
    let target_value = target_value.filter(|value| value.is_finite());
    if base_value.is_none() && target_value.is_none() {
        return;
    }

    let delta = match (base_value, target_value) {
        (Some(base), Some(target)) => {
            let delta = target - base;
            delta.is_finite().then_some(delta)
        }
        _ => None,
    };
    let delta_pct = match (base_value, delta) {
        (Some(base), Some(delta)) if base != 0.0 => {
            let pct = delta / base * 100.0;
            pct.is_finite().then_some(pct)
        }
        _ => None,
    };
    let trend = match delta {
        Some(delta) if delta.abs() <= f64::EPSILON => DeltaTrend::Unchanged,
        Some(delta) => match polarity {
            MetricPolarity::HigherIsBetter if delta > 0.0 => DeltaTrend::Improved,
            MetricPolarity::HigherIsBetter => DeltaTrend::Regressed,
            MetricPolarity::LowerIsBetter if delta < 0.0 => DeltaTrend::Improved,
            MetricPolarity::LowerIsBetter => DeltaTrend::Regressed,
            MetricPolarity::Neutral => DeltaTrend::ChangedNeutral,
        },
        None if base_value.is_some() != target_value.is_some() => DeltaTrend::ChangedNeutral,
        None => DeltaTrend::Unchanged,
    };

    deltas.push(MetricDelta {
        metric_key: key.to_owned(),
        label: label.to_owned(),
        domain,
        unit: unit.to_owned(),
        base_value,
        target_value,
        delta,
        delta_pct,
        polarity,
        trend,
        source_label: source_label.to_owned(),
    });
}

async fn bom_cost_for_snapshot(store: &HarnessStore, snapshot: &IterationSnapshot) -> Option<f64> {
    let mut bom = ConsolidatedBom::default();
    if let Some(artifact) = latest_artifact(&snapshot.artifacts, &ArtifactKind::BomCsv) {
        if let Ok(bytes) = store.read_cas_bytes(&artifact.blake3_hash).await {
            if let Ok(parsed) = parse_bom_csv(&bytes) {
                bom.items = parsed.items;
            }
        }
    }
    let mut subsystems = Vec::new();
    if let Some(artifact) = latest_artifact(&snapshot.artifacts, &ArtifactKind::FeasibilityReport) {
        if let Ok(bytes) = store.read_cas_bytes(&artifact.blake3_hash).await {
            if let Ok(stage3) = serde_json::from_slice::<Stage3FeasibilityOutput>(&bytes) {
                subsystems = stage3.subsystems;
            }
        }
    }
    merge_subsystem_items(&mut bom, &subsystems);
    bom.total_estimated_cost_usd
}

fn latest_artifact<'a>(
    artifacts: &'a [harness_core::Artifact],
    kind: &ArtifactKind,
) -> Option<&'a harness_core::Artifact> {
    artifacts
        .iter()
        .filter(|artifact| &artifact.kind == kind)
        .max_by_key(|artifact| (artifact.created_at, artifact.id))
}

async fn diff_modified_sources(
    store: &HarnessStore,
    diff: &IterationDiff,
) -> Vec<ModifiedSourceDiff> {
    let mut results = Vec::new();
    for change in &diff.artifacts.modified {
        if !is_text_kind(&change.target.kind) {
            continue;
        }
        let Ok(base_bytes) = store.read_cas_bytes(&change.base.blake3_hash).await else {
            continue;
        };
        let Ok(target_bytes) = store.read_cas_bytes(&change.target.blake3_hash).await else {
            continue;
        };
        if base_bytes.len() > MAX_DIFF_BYTES || target_bytes.len() > MAX_DIFF_BYTES {
            continue;
        }
        if base_bytes.contains(&0) || target_bytes.contains(&0) {
            continue;
        }
        let Ok(base_text) = String::from_utf8(base_bytes) else {
            continue;
        };
        let Ok(target_text) = String::from_utf8(target_bytes) else {
            continue;
        };

        let logical_name = change.target.logical_name.clone();
        let domain = change.target.domain;
        let kind = change.target.kind.clone();
        let base_artifact_id = change.base.id;
        let target_artifact_id = change.target.id;
        let base_hash = change.base.blake3_hash.clone();
        let target_hash = change.target.blake3_hash.clone();

        let Ok((hunks, added_lines, removed_lines)) =
            tokio::task::spawn_blocking(move || build_text_diff(&base_text, &target_text)).await
        else {
            continue;
        };

        results.push(ModifiedSourceDiff {
            logical_name,
            domain,
            kind,
            base_artifact_id,
            target_artifact_id,
            base_hash,
            target_hash,
            added_lines,
            removed_lines,
            hunks,
        });
    }
    results.sort_by(|left, right| {
        left.logical_name
            .cmp(&right.logical_name)
            .then_with(|| left.kind.as_str().cmp(right.kind.as_str()))
    });
    results
}

fn build_text_diff(base: &str, target: &str) -> (Vec<TextDiffHunk>, usize, usize) {
    let diff = similar::TextDiff::from_lines(base, target);
    let old = diff.old_slices();
    let new = diff.new_slices();
    let mut hunks = Vec::new();
    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;

    for group in diff.grouped_ops(3) {
        if group.is_empty() {
            continue;
        }
        let base_start_line = group[0].old_range().start + 1;
        let target_start_line = group[0].new_range().start + 1;
        let mut lines = Vec::new();

        for op in &group {
            match op {
                similar::DiffOp::Equal {
                    old_index,
                    new_index,
                    len,
                } => {
                    for offset in 0..*len {
                        let old_index = *old_index + offset;
                        let new_index = *new_index + offset;
                        lines.push(TextDiffLine {
                            tag: DiffLineTag::Equal,
                            base_line_no: Some(old_index + 1),
                            target_line_no: Some(new_index + 1),
                            content: clean_line(old[old_index]),
                        });
                    }
                }
                similar::DiffOp::Delete {
                    old_index, old_len, ..
                } => {
                    removed_lines += *old_len;
                    for offset in 0..*old_len {
                        let index = *old_index + offset;
                        lines.push(TextDiffLine {
                            tag: DiffLineTag::Delete,
                            base_line_no: Some(index + 1),
                            target_line_no: None,
                            content: clean_line(old[index]),
                        });
                    }
                }
                similar::DiffOp::Insert {
                    new_index, new_len, ..
                } => {
                    added_lines += *new_len;
                    for offset in 0..*new_len {
                        let index = *new_index + offset;
                        lines.push(TextDiffLine {
                            tag: DiffLineTag::Insert,
                            base_line_no: None,
                            target_line_no: Some(index + 1),
                            content: clean_line(new[index]),
                        });
                    }
                }
                similar::DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => {
                    removed_lines += *old_len;
                    added_lines += *new_len;
                    for offset in 0..*old_len {
                        let index = *old_index + offset;
                        lines.push(TextDiffLine {
                            tag: DiffLineTag::Delete,
                            base_line_no: Some(index + 1),
                            target_line_no: None,
                            content: clean_line(old[index]),
                        });
                    }
                    for offset in 0..*new_len {
                        let index = *new_index + offset;
                        lines.push(TextDiffLine {
                            tag: DiffLineTag::Insert,
                            base_line_no: None,
                            target_line_no: Some(index + 1),
                            content: clean_line(new[index]),
                        });
                    }
                }
            }
        }

        hunks.push(TextDiffHunk {
            base_start_line,
            target_start_line,
            lines,
        });
    }

    (hunks, added_lines, removed_lines)
}

fn clean_line(line: &str) -> String {
    line.trim_end_matches(['\n', '\r']).to_owned()
}

fn is_text_kind(kind: &ArtifactKind) -> bool {
    matches!(
        kind,
        ArtifactKind::CadScript
            | ArtifactKind::PcbScript
            | ArtifactKind::IcdJson
            | ArtifactKind::OpenApiYaml
            | ArtifactKind::SwSpec
            | ArtifactKind::TypstSource
            | ArtifactKind::SolverSpec
            | ArtifactKind::IntegrationReport
            | ArtifactKind::IntakeSpec
            | ArtifactKind::PriorArtBrief
            | ArtifactKind::TradeoffMatrix
            | ArtifactKind::FeasibilityReport
            | ArtifactKind::BomCsv
            | ArtifactKind::PnpCsv
    )
}

fn finite(value: &Value) -> Option<f64> {
    value.as_f64().filter(|number| number.is_finite())
}

fn vector3(value: &Value) -> Option<[f64; 3]> {
    let array = value.as_array()?;
    if array.len() != 3 {
        return None;
    }
    Some([finite(&array[0])?, finite(&array[1])?, finite(&array[2])?])
}

fn collect_numbers(value: &Value, keys: &[&str], output: &mut Vec<f64>) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                if keys.contains(&key.as_str()) {
                    if let Some(number) = finite(value) {
                        output.push(number);
                    }
                }
                collect_numbers(value, keys, output);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_numbers(item, keys, output);
            }
        }
        _ => {}
    }
}

fn find_vector(value: &Value, keys: &[&str]) -> Option<[f64; 3]> {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                if keys.contains(&key.as_str()) {
                    if let Some(vector) = vector3(value) {
                        return Some(vector);
                    }
                }
                if let Some(vector) = find_vector(value, keys) {
                    return Some(vector);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(|item| find_vector(item, keys)),
        _ => None,
    }
}

fn min_number(value: &Value, keys: &[&str]) -> Option<f64> {
    let mut numbers = Vec::new();
    collect_numbers(value, keys, &mut numbers);
    numbers.into_iter().reduce(f64::min)
}

fn max_number(value: &Value, keys: &[&str]) -> Option<f64> {
    let mut numbers = Vec::new();
    collect_numbers(value, keys, &mut numbers);
    numbers.into_iter().reduce(f64::max)
}

fn sum_number(value: &Value, keys: &[&str]) -> Option<f64> {
    let mut numbers = Vec::new();
    collect_numbers(value, keys, &mut numbers);
    if numbers.is_empty() {
        None
    } else {
        Some(numbers.into_iter().sum())
    }
}

#[cfg(test)]
mod tests {
    use harness_core::{
        Artifact, ArtifactKind, CriticalityTier, Decision, Domain, Iteration, IterationId, Stage,
        VerificationStatus,
    };
    use harness_store::{HarnessStore, NewArtifactBytes, NewDecision, NewVerification};
    use serde_json::json;

    use super::{compare_iterations, MetricDelta, MAX_DIFF_BYTES};

    async fn new_store(name: &str) -> (HarnessStore, tempfile::TempDir, Iteration) {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = HarnessStore::open_in_memory(temp.path().join("cas"))
            .await
            .expect("store");
        let (_project, iteration) = store
            .create_project_with_root_iteration(name, "Comparison fixture", "v1.0")
            .await
            .expect("project");
        (store, temp, iteration)
    }

    async fn seed_bytes(
        store: &HarnessStore,
        iteration_id: IterationId,
        stage: Stage,
        domain: Domain,
        kind: ArtifactKind,
        logical_name: &str,
        bytes: Vec<u8>,
    ) -> Artifact {
        store
            .store_artifact_bytes(NewArtifactBytes {
                iteration_id,
                stage,
                domain,
                kind,
                logical_name: logical_name.to_owned(),
                file_path: format!("stage{}/{logical_name}", stage.as_u8()),
                bytes,
                mime_type: Some("application/octet-stream".to_owned()),
                metadata_json: json!({}),
            })
            .await
            .expect("artifact")
    }

    async fn commit_decision(
        store: &HarnessStore,
        iteration_id: IterationId,
        stage: Stage,
        supersedes: Option<harness_core::DecisionId>,
        title: &str,
    ) -> Decision {
        store
            .commit_decision(NewDecision {
                iteration_id,
                stage,
                domain: Domain::System,
                title: title.to_owned(),
                rationale: format!("{title} rationale"),
                constraint_json: json!({}),
                supersedes_decision_id: supersedes,
            })
            .await
            .expect("decision")
    }

    async fn record_tier(
        store: &HarnessStore,
        artifact_id: harness_core::ArtifactId,
        tier: CriticalityTier,
        metrics_json: serde_json::Value,
    ) {
        store
            .record_verification(NewVerification {
                artifact_id,
                tier,
                status: VerificationStatus::Passed,
                metrics_json,
                report_md: format!("{tier:?} report"),
            })
            .await
            .expect("verification");
    }

    fn metric<'a>(report: &'a super::IterationComparisonReport, key: &str) -> &'a MetricDelta {
        report
            .metric_deltas
            .iter()
            .find(|metric| metric.metric_key == key)
            .unwrap_or_else(|| panic!("missing metric {key}"))
    }

    fn approx(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    #[tokio::test]
    async fn branched_iteration_reports_metric_deltas_and_supersession() {
        let (store, _temp, base) = new_store("Metric Fixture").await;
        let old_decision =
            commit_decision(&store, base.id, Stage::Intake, None, "Original scope").await;

        let base_gltf = seed_bytes(
            &store,
            base.id,
            Stage::DomainEngineering,
            Domain::Mechanical,
            ArtifactKind::Gltf,
            "assembly.glb",
            b"glb-base".to_vec(),
        )
        .await;
        seed_bytes(
            &store,
            base.id,
            Stage::DomainEngineering,
            Domain::Pcb,
            ArtifactKind::BomCsv,
            "bom.csv",
            b"Ref,Value,Footprint,Qty,Unit Cost\nR1,10k,0603,1,0.10\n".to_vec(),
        )
        .await;
        record_tier(
            &store,
            base_gltf.id,
            CriticalityTier::Tier1Heuristic,
            json!({
                "mass_properties": [{
                    "mass_kg": 1.0,
                    "center_of_gravity_m": [0.01, 0.02, 0.03]
                }],
                "min_inter_part_clearance_m": 0.001,
                "erc_errors": 2.0,
                "drc_errors": 1.0,
                "checks": [{
                    "check_id": "beam",
                    "details_json": {
                        "safety_factor": 3.0,
                        "max_stress_pa": 100.0
                    }
                }]
            }),
        )
        .await;
        record_tier(
            &store,
            base_gltf.id,
            CriticalityTier::Tier2Solver,
            json!({
                "summary_metrics_si": {
                    "max_temp_k": 310.0,
                    "temp_margin_k": 20.0
                }
            }),
        )
        .await;
        record_tier(
            &store,
            base_gltf.id,
            CriticalityTier::Tier3Integration,
            json!({
                "check_id": "power_rail_budget",
                "measured_si_or_mm": 0.5,
                "limit_si_or_mm": 1.0,
                "unit": "ratio"
            }),
        )
        .await;

        let target = store
            .branch_iteration(base.id, Stage::Intake, "v1.1")
            .await
            .expect("branch");
        let _new_decision = commit_decision(
            &store,
            target.id,
            Stage::Intake,
            Some(old_decision.id),
            "Revised scope",
        )
        .await;

        let target_gltf = seed_bytes(
            &store,
            target.id,
            Stage::DomainEngineering,
            Domain::Mechanical,
            ArtifactKind::Gltf,
            "assembly.glb",
            b"glb-target".to_vec(),
        )
        .await;
        seed_bytes(
            &store,
            target.id,
            Stage::DomainEngineering,
            Domain::Pcb,
            ArtifactKind::BomCsv,
            "bom.csv",
            b"Ref,Value,Footprint,Qty,Unit Cost\nR1,10k,0603,1,0.25\n".to_vec(),
        )
        .await;
        record_tier(
            &store,
            target_gltf.id,
            CriticalityTier::Tier1Heuristic,
            json!({
                "mass_properties": [{
                    "mass_kg": 1.2,
                    "center_of_gravity_m": [0.01, 0.02, 0.05]
                }],
                "min_inter_part_clearance_m": 0.002,
                "erc_errors": 1.0,
                "drc_errors": 0.0,
                "checks": [{
                    "check_id": "beam",
                    "details_json": {
                        "safety_factor": 2.0,
                        "max_stress_pa": 150.0
                    }
                }]
            }),
        )
        .await;
        record_tier(
            &store,
            target_gltf.id,
            CriticalityTier::Tier2Solver,
            json!({
                "summary_metrics_si": {
                    "max_temp_k": 330.0,
                    "temp_margin_k": 10.0
                }
            }),
        )
        .await;
        record_tier(
            &store,
            target_gltf.id,
            CriticalityTier::Tier3Integration,
            json!({
                "check_id": "power_rail_budget",
                "measured_si_or_mm": 0.8,
                "limit_si_or_mm": 1.0,
                "unit": "ratio"
            }),
        )
        .await;

        let report = compare_iterations(&store, base.id, target.id)
            .await
            .expect("compare");

        assert_eq!(report.diff.decisions.superseded.len(), 1);
        assert_eq!(
            report.diff.decisions.superseded[0].previous.id,
            old_decision.id
        );
        assert_eq!(
            report.diff.decisions.superseded[0].replacement.title,
            "Revised scope"
        );

        let mass = metric(&report, "mass_kg");
        approx(mass.delta.unwrap(), 0.2);
        approx(mass.delta_pct.unwrap(), 20.0);
        assert_eq!(mass.trend, super::DeltaTrend::Regressed);

        let cog = metric(&report, "cog_shift_mm");
        approx(cog.delta.unwrap(), 20.0);
        assert_eq!(cog.polarity, super::MetricPolarity::Neutral);

        let clearance = metric(&report, "min_inter_part_clearance_m");
        approx(clearance.delta.unwrap(), 0.001);
        assert_eq!(clearance.trend, super::DeltaTrend::Improved);

        let safety = metric(&report, "safety_factor");
        approx(safety.delta.unwrap(), -1.0);
        assert_eq!(safety.trend, super::DeltaTrend::Regressed);

        let stress = metric(&report, "max_stress_pa");
        approx(stress.delta.unwrap(), 50.0);
        assert_eq!(stress.trend, super::DeltaTrend::Regressed);

        let temp = metric(&report, "max_temp_k");
        approx(temp.delta.unwrap(), 20.0);
        assert_eq!(temp.trend, super::DeltaTrend::Regressed);

        let margin = metric(&report, "temp_margin_k");
        approx(margin.delta.unwrap(), -10.0);
        assert_eq!(margin.trend, super::DeltaTrend::Regressed);

        let power = metric(&report, "power_margin_pct");
        approx(power.base_value.unwrap(), 50.0);
        approx(power.target_value.unwrap(), 20.0);
        approx(power.delta.unwrap(), -30.0);
        assert_eq!(power.trend, super::DeltaTrend::Regressed);

        let erc = metric(&report, "erc_errors");
        approx(erc.delta.unwrap(), -1.0);
        assert_eq!(erc.trend, super::DeltaTrend::Improved);
        let drc = metric(&report, "drc_errors");
        approx(drc.delta.unwrap(), -1.0);
        assert_eq!(drc.trend, super::DeltaTrend::Improved);

        let bom = metric(&report, "bom_cost_usd");
        approx(bom.base_value.unwrap(), 0.10);
        approx(bom.target_value.unwrap(), 0.25);
        approx(bom.delta.unwrap(), 0.15);
        assert_eq!(bom.trend, super::DeltaTrend::Regressed);
    }

    #[tokio::test]
    async fn cad_script_diff_has_exact_line_numbers_and_counts() {
        let (store, _temp, base) = new_store("Text Diff Fixture").await;
        let base_source = "import cadquery as cq\n\nlength = 10\nwidth = 20\nheight = 5\n";
        let target_source =
            "import cadquery as cq\n\nlength = 10\nwidth = 25\nheight = 5\nfillet_radius = 2\n";
        seed_bytes(
            &store,
            base.id,
            Stage::DomainEngineering,
            Domain::Mechanical,
            ArtifactKind::CadScript,
            "enclosure.py",
            base_source.as_bytes().to_vec(),
        )
        .await;
        let target = store
            .branch_iteration(base.id, Stage::Intake, "v1.1")
            .await
            .expect("branch");
        seed_bytes(
            &store,
            target.id,
            Stage::DomainEngineering,
            Domain::Mechanical,
            ArtifactKind::CadScript,
            "enclosure.py",
            target_source.as_bytes().to_vec(),
        )
        .await;

        let report = compare_iterations(&store, base.id, target.id)
            .await
            .expect("compare");
        let source = report
            .modified_sources
            .iter()
            .find(|source| source.logical_name == "enclosure.py")
            .expect("CAD script diff");

        assert_eq!(source.added_lines, 2);
        assert_eq!(source.removed_lines, 1);
        assert_eq!(source.hunks.len(), 1);
        let hunk = &source.hunks[0];
        assert_eq!(hunk.base_start_line, 1);
        assert_eq!(hunk.target_start_line, 1);
        let deleted = hunk
            .lines
            .iter()
            .find(|line| line.tag == super::DiffLineTag::Delete)
            .expect("deleted width line");
        assert_eq!(deleted.base_line_no, Some(4));
        assert_eq!(deleted.target_line_no, None);
        assert_eq!(deleted.content, "width = 20");
        let inserted = hunk
            .lines
            .iter()
            .find(|line| line.tag == super::DiffLineTag::Insert && line.target_line_no == Some(4))
            .expect("inserted width line");
        assert_eq!(inserted.content, "width = 25");
    }

    #[tokio::test]
    async fn binary_and_invalid_text_blobs_are_skipped() {
        let (store, _temp, base) = new_store("Adversarial Diff Fixture").await;
        let oversized = vec![b'a'; MAX_DIFF_BYTES + 1];
        let base_artifacts = [
            (
                ArtifactKind::Gltf,
                "assembly.glb",
                b"glb-base".to_vec(),
                Domain::Mechanical,
            ),
            (
                ArtifactKind::CadScript,
                "huge.py",
                oversized.clone(),
                Domain::Mechanical,
            ),
            (
                ArtifactKind::PcbScript,
                "board.py",
                vec![0xff, 0xfe, 0xfd],
                Domain::Pcb,
            ),
            (
                ArtifactKind::SwSpec,
                "sw.md",
                b"nul\0byte".to_vec(),
                Domain::Software,
            ),
            (
                ArtifactKind::IcdJson,
                "icd.json",
                b"{\"ok\":true}".to_vec(),
                Domain::System,
            ),
        ];
        for (kind, name, bytes, domain) in base_artifacts {
            seed_bytes(
                &store,
                base.id,
                Stage::DomainEngineering,
                domain,
                kind,
                name,
                bytes,
            )
            .await;
        }
        let target = store
            .branch_iteration(base.id, Stage::Intake, "v1.1")
            .await
            .expect("branch");
        seed_bytes(
            &store,
            target.id,
            Stage::DomainEngineering,
            Domain::Mechanical,
            ArtifactKind::Gltf,
            "assembly.glb",
            b"glb-target".to_vec(),
        )
        .await;
        seed_bytes(
            &store,
            target.id,
            Stage::DomainEngineering,
            Domain::Mechanical,
            ArtifactKind::CadScript,
            "huge.py",
            oversized,
        )
        .await;
        seed_bytes(
            &store,
            target.id,
            Stage::DomainEngineering,
            Domain::Pcb,
            ArtifactKind::PcbScript,
            "board.py",
            vec![0xfe, 0xff, 0xfc],
        )
        .await;
        seed_bytes(
            &store,
            target.id,
            Stage::DomainEngineering,
            Domain::Software,
            ArtifactKind::SwSpec,
            "sw.md",
            b"nul\0changed".to_vec(),
        )
        .await;
        let target_icd = seed_bytes(
            &store,
            target.id,
            Stage::DomainEngineering,
            Domain::System,
            ArtifactKind::IcdJson,
            "icd.json",
            b"{\"ok\":false}".to_vec(),
        )
        .await;
        tokio::fs::remove_file(store.cas().blob_abs_path(&target_icd.blake3_hash))
            .await
            .expect("remove target ICD CAS blob");

        let report = compare_iterations(&store, base.id, target.id)
            .await
            .expect("compare");
        assert!(
            report
                .modified_sources
                .iter()
                .all(|source| source.kind != ArtifactKind::CadScript
                    && source.kind != ArtifactKind::PcbScript
                    && source.kind != ArtifactKind::SwSpec
                    && source.kind != ArtifactKind::IcdJson),
            "adversarial text artifacts should be skipped"
        );
    }

    #[tokio::test]
    async fn zero_base_value_has_no_delta_pct() {
        let (store, _temp, base) = new_store("Zero Base Fixture").await;
        seed_bytes(
            &store,
            base.id,
            Stage::DomainEngineering,
            Domain::Pcb,
            ArtifactKind::BomCsv,
            "bom.csv",
            b"Ref,Value,Footprint,Qty,Unit Cost\nR1,10k,0603,1,0.00\n".to_vec(),
        )
        .await;
        let target = store
            .branch_iteration(base.id, Stage::Intake, "v1.1")
            .await
            .expect("branch");
        seed_bytes(
            &store,
            target.id,
            Stage::DomainEngineering,
            Domain::Pcb,
            ArtifactKind::BomCsv,
            "bom.csv",
            b"Ref,Value,Footprint,Qty,Unit Cost\nR1,10k,0603,1,0.10\n".to_vec(),
        )
        .await;

        let report = compare_iterations(&store, base.id, target.id)
            .await
            .expect("compare");
        let bom = metric(&report, "bom_cost_usd");
        approx(bom.base_value.unwrap(), 0.0);
        assert_eq!(bom.delta_pct, None);
        approx(bom.delta.unwrap(), 0.10);
    }

    #[tokio::test]
    async fn malformed_metrics_are_ignored_without_panicking() {
        let (store, _temp, base) = new_store("Malformed Metrics Fixture").await;
        let base_artifact = seed_bytes(
            &store,
            base.id,
            Stage::DomainEngineering,
            Domain::Mechanical,
            ArtifactKind::Gltf,
            "assembly.glb",
            b"glb-base".to_vec(),
        )
        .await;
        record_tier(
            &store,
            base_artifact.id,
            CriticalityTier::Tier1Heuristic,
            json!({
                "mass_properties": [{
                    "mass_kg": "not a number",
                    "center_of_gravity_m": [1.0, 2.0]
                }],
                "checks": [{
                    "details_json": {
                        "safety_factor": "bad",
                        "max_stress_pa": null
                    }
                }],
                "erc_errors": "x"
            }),
        )
        .await;
        let target = store
            .branch_iteration(base.id, Stage::Intake, "v1.1")
            .await
            .expect("branch");
        let target_artifact = seed_bytes(
            &store,
            target.id,
            Stage::DomainEngineering,
            Domain::Mechanical,
            ArtifactKind::Gltf,
            "assembly.glb",
            b"glb-target".to_vec(),
        )
        .await;
        record_tier(
            &store,
            target_artifact.id,
            CriticalityTier::Tier1Heuristic,
            json!({
                "mass_properties": [{
                    "mass_kg": ["bad"],
                    "center_of_gravity_m": null
                }],
                "checks": [{
                    "details_json": {
                        "safety_factor": -1.0,
                        "max_stress_pa": 42.0
                    }
                }],
                "erc_errors": "2"
            }),
        )
        .await;

        let report = compare_iterations(&store, base.id, target.id)
            .await
            .expect("compare");
        assert!(report.metric_deltas.iter().all(|metric| metric
            .base_value
            .map_or(true, f64::is_finite)
            && metric.target_value.map_or(true, f64::is_finite)
            && metric.delta.map_or(true, f64::is_finite)));
        assert!(!report.diff.base_version_tag.is_empty());
    }
}
