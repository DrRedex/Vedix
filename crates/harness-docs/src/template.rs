//! Master Engineering Packet Typst template wiring.
//!
//! The static Typst template is embedded at compile time. Dynamic content is
//! injected as JSON into `/data/packet.json`; escaped prose is placed in a
//! generated preamble, and sanitized BibTeX plus figure bytes become virtual
//! files. No filesystem, network, or external command is used.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{json, Value};

use crate::bibtex::sanitize_bibtex_bundle;
use crate::escape::escape_typst_markup;
use crate::model::PacketDataModel;

/// Embedded Master Engineering Packet Typst template.
pub const MASTER_PACKET_TYP: &str = include_str!("../assets/master_packet.typ");

/// Virtual filesystem and source produced for one packet compilation.
#[derive(Debug, Clone)]
pub struct TemplateOutput {
    /// Main `main.typ` source (the static template).
    pub source: String,
    /// Virtual files keyed by root-relative path (no leading slash).
    pub virtual_files: BTreeMap<String, Vec<u8>>,
    /// BLAKE3 digest for every virtual file, suitable for `TypstSource` metadata.
    pub virtual_asset_hashes: BTreeMap<String, String>,
}

/// Template assembly failure.
#[derive(Debug, thiserror::Error)]
pub enum TemplateError {
    /// Packet model could not be serialized into JSON.
    #[error("template JSON serialization failed: {0}")]
    Json(#[from] serde_json::Error),
    /// A figure path is empty, absolute, or escapes the virtual root.
    #[error("invalid virtual asset path `{0}`")]
    InvalidPath(String),
    /// A virtual asset has no bytes.
    #[error("virtual asset `{0}` is empty")]
    EmptyAsset(String),
}

/// Builds the Template-world inputs for a packet data model.
///
/// # Errors
///
/// Returns [`TemplateError`] for JSON serialization failures, invalid figure
/// paths, or empty figure assets.
pub fn render_template(model: &PacketDataModel) -> Result<TemplateOutput, TemplateError> {
    let mut value = serde_json::to_value(model)?;

    let bib_source = if model.sanitized_bibtex.trim().is_empty() {
        model
            .stage1_prior_art
            .as_ref()
            .map(|prior_art| prior_art.bibtex_bundle())
            .unwrap_or_default()
    } else {
        model.sanitized_bibtex.clone()
    };
    let sanitized = sanitize_bibtex_bundle(&bib_source);
    // Hayagriva's BibLaTeX parser treats an unbalanced `$` as math and fails
    // at EOF. Escape every dollar so arbitrary LLM prose can never break the
    // bibliography loader.
    let safe_bibtex = sanitized.bibtex.replace('$', "\\$");
    value["sanitized_bibtex"] = Value::String(safe_bibtex.clone());
    value["cite_key_map"] = serde_json::to_value(&sanitized.cite_key_map)?;

    let mut virtual_files = BTreeMap::new();
    let mut virtual_asset_hashes = BTreeMap::new();

    let mut normalized_assets: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, bytes) in &model.figure_assets {
        let normalized = validate_figure_path(path)?;
        normalized_assets.insert(normalized, bytes.clone());
    }

    let mut figures = Vec::new();
    let mut missing_figures = Vec::new();
    for figure in &model.embedded_figures {
        let normalized = validate_figure_path(&figure.virtual_path)?;
        if normalized_assets.contains_key(&normalized) {
            let mut figure_value = serde_json::to_value(figure)?;
            figure_value["virtual_path"] = Value::String(normalized);
            figures.push(figure_value);
        } else {
            missing_figures.push(json!({
                "severity": "warning",
                "code": "figure_asset_missing",
                "message": format!(
                    "Figure `{}` is referenced by the packet but has no in-memory asset",
                    figure.virtual_path
                ),
                "stage": "domain_engineering",
                "artifact": figure.virtual_path,
            }));
        }
    }
    value["embedded_figures"] = Value::Array(figures);
    if let Some(notices) = value.get_mut("data_notices").and_then(Value::as_array_mut) {
        notices.extend(missing_figures);
    }

    let data_bytes = serde_json::to_vec_pretty(&value)?;
    insert_asset(
        &mut virtual_files,
        &mut virtual_asset_hashes,
        "data/packet.json",
        data_bytes,
    )?;

    if !safe_bibtex.is_empty() {
        insert_asset(
            &mut virtual_files,
            &mut virtual_asset_hashes,
            "refs/stage1_references.bib",
            safe_bibtex.into_bytes(),
        )?;
    }

    let preamble = format!(
        "#let data = json(\"/data/packet.json\")\n#let packet-title = [{}]\n",
        escape_typst_markup(&model.header.project_name)
    );

    for (path, bytes) in normalized_assets {
        insert_asset(&mut virtual_files, &mut virtual_asset_hashes, &path, bytes)?;
    }

    Ok(TemplateOutput {
        source: format!("{preamble}\n{MASTER_PACKET_TYP}"),
        virtual_files,
        virtual_asset_hashes,
    })
}

fn validate_figure_path(path: &str) -> Result<String, TemplateError> {
    let path = path.replace('\\', "/");
    let normalized = path.trim_start_matches('/').to_owned();
    let reserved = normalized == "main.typ"
        || normalized.starts_with("data/")
        || normalized.starts_with("refs/")
        || normalized.starts_with("generated/");
    let unsafe_component = normalized
        .split('/')
        .any(|component| component.is_empty() || component == "." || component == "..");
    if normalized.is_empty() || normalized.contains('\0') || reserved || unsafe_component {
        Err(TemplateError::InvalidPath(path))
    } else {
        Ok(normalized)
    }
}

fn insert_asset(
    files: &mut BTreeMap<String, Vec<u8>>,
    hashes: &mut BTreeMap<String, String>,
    path: &str,
    bytes: Vec<u8>,
) -> Result<(), TemplateError> {
    let path = path.trim_start_matches('/').to_owned();
    if bytes.is_empty() {
        return Err(TemplateError::EmptyAsset(path));
    }
    let digest = blake3::hash(&bytes).to_hex().to_string();
    files.insert(path.clone(), bytes);
    hashes.insert(path, digest);
    Ok(())
}

/// Returns the set of virtual paths that a template output will provide.
#[must_use]
pub fn virtual_asset_paths(output: &TemplateOutput) -> BTreeSet<String> {
    output.virtual_files.keys().cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::MASTER_PACKET_TYP;

    #[test]
    fn embedded_template_contains_all_required_sections() {
        for heading in [
            "Revision & Lineage",
            "Executive Summary & Functional Requirements (Stage 0)",
            "Prior Art & Literature Review (Stage 1)",
            "Architectural Concepts & Trade-off Matrix (Stage 2)",
            "Feasibility Verdict, Budgets & Criticality (Stage 3)",
            "Decision Ledger Audit Trail",
            "Mechanical, PCB & Software Subsystem Specifications (Stage 4)",
            "Consolidated Bill of Materials",
            "Tier 1 & Tier 2 Verification Reports",
            "Stage 5 Cross-Domain Integration Audit & Human Waivers",
            "Data Quality & Missing-Input Notices",
        ] {
            assert!(
                MASTER_PACKET_TYP.contains(heading),
                "template is missing heading {heading:?}"
            );
        }
    }

    #[test]
    fn template_is_offline_and_has_bibliography_hook() {
        assert!(MASTER_PACKET_TYP.contains("#bibliography(\"/refs/stage1_references.bib\""));
        assert!(!MASTER_PACKET_TYP.contains("@preview/"));
    }
}
