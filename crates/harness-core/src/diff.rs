//! Deterministic diffing between two [`Iteration`] snapshots (Decision Ledger, Artifacts, Verifications).

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::ids::{ArtifactId, DecisionId, IterationId};
use crate::models::{
    filter_active_decisions, Artifact, ArtifactKind, CriticalityTier, Decision, Domain, Iteration,
    Stage, Verification,
};

/// Complete self-contained snapshot of an [`Iteration`] used to compute an [`IterationDiff`].
///
/// `decisions` may contain either all ledger entries for the iteration (including historical
/// superseded entries for transitive supersession resolution) or pre-filtered entries;
/// [`IterationDiff::compute`] always filters out superseded decisions explicitly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IterationSnapshot {
    pub iteration: Iteration,
    pub decisions: Vec<Decision>,
    pub artifacts: Vec<Artifact>,
    pub verifications: Vec<Verification>,
}

/// Structured comparison between a `base` iteration (e.g., `v1.0`) and a `target` iteration (e.g., `v1.1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IterationDiff {
    pub base_iteration_id: IterationId,
    pub base_version_tag: String,
    pub target_iteration_id: IterationId,
    pub target_version_tag: String,
    pub branch_stage: Option<Stage>,
    pub decisions: DecisionLedgerDiff,
    pub artifacts: ArtifactDiff,
    pub verifications: VerificationDiff,
}

/// Decision Ledger differences between two active decision sets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionLedgerDiff {
    pub added: Vec<Decision>,
    pub removed: Vec<Decision>,
    pub superseded: Vec<DecisionSupersession>,
    pub unchanged_count: usize,
}

/// Pair linking an active decision in `base` to the active decision that superseded it in `target`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionSupersession {
    pub previous: Decision,
    pub replacement: Decision,
}

/// Artifact differences between two iterations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArtifactDiff {
    pub added: Vec<Artifact>,
    pub removed: Vec<Artifact>,
    pub modified: Vec<ArtifactChange>,
    /// Count of matched logical artifacts sharing the exact same BLAKE3 content hash.
    pub reused_count: usize,
}

/// Logical artifact whose BLAKE3 content digest changed between `base` and `target`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArtifactChange {
    pub base: Artifact,
    pub target: Artifact,
}

/// Verification telemetry differences between two iterations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerificationDiff {
    /// Verifications that changed from passing (`passed == true`) in `base` to failing in `target`.
    pub regressions: Vec<VerificationChange>,
    /// Verifications that changed from failing in `base` to passing in `target`.
    pub fixes: Vec<VerificationChange>,
    pub added: Vec<Verification>,
    pub removed: Vec<Verification>,
    pub unchanged_count: usize,
}

/// Paired verification comparison for the same logical artifact and criticality tier.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerificationChange {
    pub base: Verification,
    pub target: Verification,
}

type ArtifactLogicalKey = (Stage, Domain, ArtifactKind, String);
type VerificationLogicalKey = (ArtifactLogicalKey, CriticalityTier);

impl IterationDiff {
    /// Computes a deterministic [`IterationDiff`] between `base` and `target`.
    ///
    /// Superseded decisions within `base` and `target` are explicitly filtered out before
    /// computing `added`, `removed`, `superseded`, and `unchanged_count`.
    #[must_use]
    pub fn compute(base: &IterationSnapshot, target: &IterationSnapshot) -> Self {
        let branch_stage = infer_branch_stage(&base.iteration, &target.iteration);
        let decisions = compute_decision_diff(&base.decisions, &target.decisions);
        let artifacts = compute_artifact_diff(&base.artifacts, &target.artifacts);
        let verifications = compute_verification_diff(
            &base.artifacts,
            &base.verifications,
            &target.artifacts,
            &target.verifications,
        );

        Self {
            base_iteration_id: base.iteration.id,
            base_version_tag: base.iteration.version_tag.clone(),
            target_iteration_id: target.iteration.id,
            target_version_tag: target.iteration.version_tag.clone(),
            branch_stage,
            decisions,
            artifacts,
            verifications,
        }
    }
}

fn infer_branch_stage(base: &Iteration, target: &Iteration) -> Option<Stage> {
    if target.parent_iteration_id == Some(base.id) {
        target.branch_stage
    } else if base.parent_iteration_id == Some(target.id) {
        base.branch_stage
    } else if base.parent_iteration_id.is_some()
        && base.parent_iteration_id == target.parent_iteration_id
    {
        match (base.branch_stage, target.branch_stage) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    } else {
        target.branch_stage
    }
}

fn compute_decision_diff(
    base_all: &[Decision],
    target_all: &[Decision],
) -> DecisionLedgerDiff {
    // Build a lookup of all known `id -> supersedes_decision_id` links so multi-hop
    // intra-iteration supersessions (`d_v1_0 <- d_v1_1_draft <- d_v1_1_final`) still link cleanly.
    let mut supersedes_parent: HashMap<DecisionId, DecisionId> = HashMap::new();
    for d in base_all.iter().chain(target_all.iter()) {
        if let Some(sup) = d.supersedes_decision_id {
            supersedes_parent.insert(d.id, sup);
            supersedes_parent.insert(d.canonical_id(), sup);
        }
    }

    // Explicitly filter out superseded decisions in both snapshots.
    let mut base_active = filter_active_decisions(base_all);
    let mut target_active = filter_active_decisions(target_all);

    base_active.sort_by_key(|a| (a.stage, a.committed_at, a.id));
    target_active.sort_by_key(|a| (a.stage, a.committed_at, a.id));

    // Map both exact ID and canonical root ID to index in `base_active`.
    let mut base_index_by_id: HashMap<DecisionId, usize> = HashMap::new();
    for (idx, b) in base_active.iter().enumerate() {
        base_index_by_id.insert(b.id, idx);
        base_index_by_id.insert(b.canonical_id(), idx);
    }

    let mut matched_base_indices: HashSet<usize> = HashSet::new();
    let mut added = Vec::new();
    let mut superseded = Vec::new();
    let mut unchanged_count = 0usize;

    for t in target_active {
        // 1. Check if `t` is the exact same unchanged decision (by canonical lineage ID).
        if let Some(&base_idx) = base_index_by_id.get(&t.canonical_id()) {
            let b = &base_active[base_idx];
            if b.canonical_id() == t.canonical_id() && !matched_base_indices.contains(&base_idx) {
                matched_base_indices.insert(base_idx);
                unchanged_count += 1;
                continue;
            }
        }

        // 2. Walk `t`'s supersession chain to see if it supersedes an active decision in `base`.
        let mut cursor = t.supersedes_decision_id;
        let mut visited = HashSet::new();
        let mut matched_superseded_idx = None;

        while let Some(sup_id) = cursor {
            if !visited.insert(sup_id) {
                break;
            }
            if let Some(&base_idx) = base_index_by_id.get(&sup_id) {
                if !matched_base_indices.contains(&base_idx) {
                    matched_superseded_idx = Some(base_idx);
                    break;
                }
            }
            cursor = supersedes_parent.get(&sup_id).copied();
        }

        if let Some(base_idx) = matched_superseded_idx {
            matched_base_indices.insert(base_idx);
            superseded.push(DecisionSupersession {
                previous: base_active[base_idx].clone(),
                replacement: t,
            });
        } else {
            added.push(t);
        }
    }

    let removed = base_active
        .into_iter()
        .enumerate()
        .filter_map(|(idx, b)| (!matched_base_indices.contains(&idx)).then_some(b))
        .collect();

    DecisionLedgerDiff {
        added,
        removed,
        superseded,
        unchanged_count,
    }
}

fn artifact_key(a: &Artifact) -> ArtifactLogicalKey {
    (
        a.stage,
        a.domain,
        a.kind.clone(),
        a.logical_name.clone(),
    )
}

fn latest_artifacts_by_key(artifacts: &[Artifact]) -> BTreeMap<ArtifactLogicalKey, Artifact> {
    let mut map: BTreeMap<ArtifactLogicalKey, Artifact> = BTreeMap::new();
    for artifact in artifacts {
        let key = artifact_key(artifact);
        match map.get(&key) {
            Some(existing) if existing.created_at > artifact.created_at => {}
            _ => {
                map.insert(key, artifact.clone());
            }
        }
    }
    map
}

fn compute_artifact_diff(base_artifacts: &[Artifact], target_artifacts: &[Artifact]) -> ArtifactDiff {
    let mut base_map = latest_artifacts_by_key(base_artifacts);
    let target_map = latest_artifacts_by_key(target_artifacts);

    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut reused_count = 0usize;

    for (key, target_art) in target_map {
        if let Some(base_art) = base_map.remove(&key) {
            if base_art.blake3_hash == target_art.blake3_hash {
                reused_count += 1;
            } else {
                modified.push(ArtifactChange {
                    base: base_art,
                    target: target_art,
                });
            }
        } else {
            added.push(target_art);
        }
    }

    let removed = base_map.into_values().collect();

    ArtifactDiff {
        added,
        removed,
        modified,
        reused_count,
    }
}

fn latest_verifications_by_key(
    artifacts: &[Artifact],
    verifications: &[Verification],
) -> BTreeMap<VerificationLogicalKey, Verification> {
    let artifact_lookup: HashMap<ArtifactId, ArtifactLogicalKey> = artifacts
        .iter()
        .map(|a| (a.id, artifact_key(a)))
        .collect();

    let mut map: BTreeMap<VerificationLogicalKey, Verification> = BTreeMap::new();
    for v in verifications {
        let Some(art_key) = artifact_lookup.get(&v.artifact_id) else {
            continue;
        };
        let key = (art_key.clone(), v.tier);
        match map.get(&key) {
            Some(existing) if existing.executed_at > v.executed_at => {}
            _ => {
                map.insert(key, v.clone());
            }
        }
    }
    map
}

fn compute_verification_diff(
    base_artifacts: &[Artifact],
    base_verifications: &[Verification],
    target_artifacts: &[Artifact],
    target_verifications: &[Verification],
) -> VerificationDiff {
    let mut base_map = latest_verifications_by_key(base_artifacts, base_verifications);
    let target_map = latest_verifications_by_key(target_artifacts, target_verifications);

    let mut regressions = Vec::new();
    let mut fixes = Vec::new();
    let mut added = Vec::new();
    let mut unchanged_count = 0usize;

    for (key, target_v) in target_map {
        if let Some(base_v) = base_map.remove(&key) {
            match (base_v.passed, target_v.passed) {
                (true, false) => regressions.push(VerificationChange {
                    base: base_v,
                    target: target_v,
                }),
                (false, true) => fixes.push(VerificationChange {
                    base: base_v,
                    target: target_v,
                }),
                _ => unchanged_count += 1,
            }
        } else {
            added.push(target_v);
        }
    }

    let removed = base_map.into_values().collect();

    VerificationDiff {
        regressions,
        fixes,
        added,
        removed,
        unchanged_count,
    }
}
