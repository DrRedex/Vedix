//! Versioned Prompt & JSON Schema Registry loaded from `prompts/<version>/`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use jsonschema::JSONSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::models::Stage;

/// Canonical prompt/schema registry key for Stages 0–5.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptKey {
    Stage0Intake,
    Stage1SearchPlan,
    Stage1PriorArt,
    Stage2Modifications,
    Stage3Feasibility,
    Stage4IcdSynthesis,
    Stage4Mechanical,
    Stage4Pcb,
    Stage4Software,
    Stage4Repair,
    Stage5IntegrationGrader,
}

impl PromptKey {
    pub const ALL: [Self; 11] = [
        Self::Stage0Intake,
        Self::Stage1SearchPlan,
        Self::Stage1PriorArt,
        Self::Stage2Modifications,
        Self::Stage3Feasibility,
        Self::Stage4IcdSynthesis,
        Self::Stage4Mechanical,
        Self::Stage4Pcb,
        Self::Stage4Software,
        Self::Stage4Repair,
        Self::Stage5IntegrationGrader,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stage0Intake => "stage0_intake",
            Self::Stage1SearchPlan => "stage1_search_plan",
            Self::Stage1PriorArt => "stage1_prior_art",
            Self::Stage2Modifications => "stage2_modifications",
            Self::Stage3Feasibility => "stage3_feasibility",
            Self::Stage4IcdSynthesis => "stage4_icd_synthesis",
            Self::Stage4Mechanical => "stage4_mechanical",
            Self::Stage4Pcb => "stage4_pcb",
            Self::Stage4Software => "stage4_software",
            Self::Stage4Repair => "stage4_repair",
            Self::Stage5IntegrationGrader => "stage5_integration_grader",
        }
    }

    #[must_use]
    pub const fn stage(self) -> Stage {
        match self {
            Self::Stage0Intake => Stage::Intake,
            Self::Stage1SearchPlan | Self::Stage1PriorArt => Stage::PriorArt,
            Self::Stage2Modifications => Stage::Modifications,
            Self::Stage3Feasibility => Stage::Feasibility,
            Self::Stage4IcdSynthesis
            | Self::Stage4Mechanical
            | Self::Stage4Pcb
            | Self::Stage4Software
            | Self::Stage4Repair => Stage::DomainEngineering,
            Self::Stage5IntegrationGrader => Stage::IntegrationAudit,
        }
    }
}

/// Errors raised while loading or validating versioned prompts and schemas.
#[derive(Debug, thiserror::Error)]
pub enum PromptRegistryError {
    #[error("prompt manifest not found at {0}")]
    MissingManifest(PathBuf),
    #[error("failed reading prompt file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed parsing JSON in {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("prompt manifest version mismatch: expected `{expected}`, found `{found}`")]
    VersionMismatch { expected: String, found: String },
    #[error("prompt registry missing required key `{0}`")]
    MissingKey(String),
    #[error("invalid JSON schema for `{key}`: {message}")]
    InvalidSchema { key: String, message: String },
    #[error("payload failed JSON schema `{schema_name}` validation: {errors:?}")]
    SchemaValidationFailed {
        schema_name: String,
        errors: Vec<String>,
    },
}

#[derive(Debug, Deserialize)]
struct PromptManifest {
    version: String,
    #[serde(default)]
    description: String,
    entries: BTreeMap<PromptKey, PromptManifestEntry>,
}

#[derive(Debug, Deserialize)]
struct PromptManifestEntry {
    prompt_file: String,
    schema_file: String,
    schema_name: String,
}

/// Loaded, immutable stage prompt + JSON schema pair with deterministic BLAKE3 digest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptTemplate {
    pub key: PromptKey,
    pub version: String,
    pub system_prompt: String,
    pub schema_name: String,
    pub output_schema: Value,
    pub prompt_digest: String,
}

/// Versioned registry of stage system prompts and compiled Draft-07 JSON schemas.
#[derive(Debug)]
pub struct PromptRegistry {
    version: String,
    description: String,
    templates: BTreeMap<PromptKey, PromptTemplate>,
    compiled_schemas: HashMap<PromptKey, JSONSchema>,
}

impl Clone for PromptRegistry {
    fn clone(&self) -> Self {
        let mut compiled_schemas = HashMap::with_capacity(self.templates.len());
        for (&key, tmpl) in &self.templates {
            if let Ok(compiled) = JSONSchema::compile(&tmpl.output_schema) {
                compiled_schemas.insert(key, compiled);
            }
        }
        Self {
            version: self.version.clone(),
            description: self.description.clone(),
            templates: self.templates.clone(),
            compiled_schemas,
        }
    }
}

impl PromptRegistry {
    /// Loads a versioned prompt registry from `<prompts_root>/<version>/manifest.json`.
    pub fn load_from_dir(
        prompts_root: impl AsRef<Path>,
        version: &str,
    ) -> Result<Self, PromptRegistryError> {
        let version_dir = prompts_root.as_ref().join(version);
        let manifest_path = version_dir.join("manifest.json");
        if !manifest_path.exists() {
            return Err(PromptRegistryError::MissingManifest(manifest_path));
        }

        let manifest_raw =
            std::fs::read_to_string(&manifest_path).map_err(|source| PromptRegistryError::Io {
                path: manifest_path.clone(),
                source,
            })?;
        let manifest: PromptManifest =
            serde_json::from_str(&manifest_raw).map_err(|source| PromptRegistryError::Json {
                path: manifest_path.clone(),
                source,
            })?;

        if manifest.version != version {
            return Err(PromptRegistryError::VersionMismatch {
                expected: version.to_owned(),
                found: manifest.version,
            });
        }

        let mut templates = BTreeMap::new();
        let mut compiled_schemas = HashMap::new();

        for key in PromptKey::ALL {
            let entry = manifest
                .entries
                .get(&key)
                .ok_or_else(|| PromptRegistryError::MissingKey(key.as_str().to_owned()))?;

            let prompt_path = version_dir.join(&entry.prompt_file);
            let schema_path = version_dir.join(&entry.schema_file);

            let system_prompt =
                std::fs::read_to_string(&prompt_path).map_err(|source| PromptRegistryError::Io {
                    path: prompt_path.clone(),
                    source,
                })?;
            let schema_raw =
                std::fs::read_to_string(&schema_path).map_err(|source| PromptRegistryError::Io {
                    path: schema_path.clone(),
                    source,
                })?;
            let output_schema: Value =
                serde_json::from_str(&schema_raw).map_err(|source| PromptRegistryError::Json {
                    path: schema_path.clone(),
                    source,
                })?;

            let compiled = JSONSchema::compile(&output_schema).map_err(|err| {
                PromptRegistryError::InvalidSchema {
                    key: key.as_str().to_owned(),
                    message: err.to_string(),
                }
            })?;

            let prompt_digest = compute_prompt_digest(&manifest.version, &system_prompt, &schema_raw);
            templates.insert(
                key,
                PromptTemplate {
                    key,
                    version: manifest.version.clone(),
                    system_prompt,
                    schema_name: entry.schema_name.clone(),
                    output_schema,
                    prompt_digest,
                },
            );
            compiled_schemas.insert(key, compiled);
        }

        Ok(Self {
            version: manifest.version,
            description: manifest.description,
            templates,
            compiled_schemas,
        })
    }

    /// Loads the compiled-in `prompts/v1/` registry so binaries and tests always have a valid
    /// baseline even when invoked outside the repository root.
    #[must_use]
    pub fn bundled_v1() -> Self {
        let entries: [(PromptKey, &str, &str, &str); 11] = [
            (
                PromptKey::Stage0Intake,
                "stage0_intake_output_v1",
                include_str!("../../../prompts/v1/stage0_intake.prompt.md"),
                include_str!("../../../prompts/v1/stage0_intake.schema.json"),
            ),
            (
                PromptKey::Stage1SearchPlan,
                "stage1_search_plan_v1",
                include_str!("../../../prompts/v1/stage1_search_plan.prompt.md"),
                include_str!("../../../prompts/v1/stage1_search_plan.schema.json"),
            ),
            (
                PromptKey::Stage1PriorArt,
                "stage1_prior_art_output_v1",
                include_str!("../../../prompts/v1/stage1_prior_art.prompt.md"),
                include_str!("../../../prompts/v1/stage1_prior_art.schema.json"),
            ),
            (
                PromptKey::Stage2Modifications,
                "stage2_modifications_output_v1",
                include_str!("../../../prompts/v1/stage2_modifications.prompt.md"),
                include_str!("../../../prompts/v1/stage2_modifications.schema.json"),
            ),
            (
                PromptKey::Stage3Feasibility,
                "stage3_feasibility_output_v1",
                include_str!("../../../prompts/v1/stage3_feasibility.prompt.md"),
                include_str!("../../../prompts/v1/stage3_feasibility.schema.json"),
            ),
            (
                PromptKey::Stage4IcdSynthesis,
                "cross_domain_icd_v2",
                include_str!("../../../prompts/v1/stage4_icd_synthesis.prompt.md"),
                include_str!("../../../prompts/v1/icd_v2.schema.json"),
            ),
            (
                PromptKey::Stage4Mechanical,
                "stage4_mechanical_output_v1",
                include_str!("../../../prompts/v1/stage4_mechanical.prompt.md"),
                include_str!("../../../prompts/v1/stage4_mechanical.schema.json"),
            ),
            (
                PromptKey::Stage4Pcb,
                "stage4_pcb_output_v1",
                include_str!("../../../prompts/v1/stage4_pcb.prompt.md"),
                include_str!("../../../prompts/v1/stage4_pcb.schema.json"),
            ),
            (
                PromptKey::Stage4Software,
                "stage4_software_output_v1",
                include_str!("../../../prompts/v1/stage4_software.prompt.md"),
                include_str!("../../../prompts/v1/stage4_software.schema.json"),
            ),
            (
                PromptKey::Stage4Repair,
                "stage4_repair_output_v1",
                include_str!("../../../prompts/v1/stage4_repair.prompt.md"),
                include_str!("../../../prompts/v1/stage4_repair.schema.json"),
            ),
            (
                PromptKey::Stage5IntegrationGrader,
                "stage5_integration_grader_output_v1",
                include_str!("../../../prompts/v1/stage5_integration_grader.prompt.md"),
                include_str!("../../../prompts/v1/stage5_integration_grader.schema.json"),
            ),
        ];

        let mut templates = BTreeMap::new();
        let mut compiled_schemas = HashMap::new();

        for (key, schema_name, system_prompt, schema_raw) in entries {
            let output_schema: Value = serde_json::from_str(schema_raw)
                .expect("bundled v1 JSON schema must be valid JSON");
            let compiled = JSONSchema::compile(&output_schema)
                .expect("bundled v1 JSON schema must compile cleanly");
            let prompt_digest = compute_prompt_digest("v1", system_prompt, schema_raw);
            templates.insert(
                key,
                PromptTemplate {
                    key,
                    version: "v1".to_owned(),
                    system_prompt: system_prompt.to_owned(),
                    schema_name: schema_name.to_owned(),
                    output_schema,
                    prompt_digest,
                },
            );
            compiled_schemas.insert(key, compiled);
        }

        Self {
            version: "v1".to_owned(),
            description: "Bundled v1 prompts and Draft-07 JSON schemas for Stages 0–3".to_owned(),
            templates,
            compiled_schemas,
        }
    }

    /// Attempts to load `<prompts_root>/<version>` from disk, falling back to [`Self::bundled_v1`]
    /// if the directory is not present and `version == "v1"`.
    pub fn load_or_bundled(
        prompts_root: impl AsRef<Path>,
        version: &str,
    ) -> Result<Self, PromptRegistryError> {
        match Self::load_from_dir(prompts_root, version) {
            Ok(reg) => Ok(reg),
            Err(PromptRegistryError::MissingManifest(_)) if version == "v1" => {
                Ok(Self::bundled_v1())
            }
            Err(err) => Err(err),
        }
    }

    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn get(&self, key: PromptKey) -> Result<&PromptTemplate, PromptRegistryError> {
        self.templates
            .get(&key)
            .ok_or_else(|| PromptRegistryError::MissingKey(key.as_str().to_owned()))
    }

    /// Validates a JSON value against the compiled Draft-07 schema for `key`.
    pub fn validate_value(&self, key: PromptKey, value: &Value) -> Result<(), PromptRegistryError> {
        let tmpl = self.get(key)?;
        let compiled = self
            .compiled_schemas
            .get(&key)
            .ok_or_else(|| PromptRegistryError::MissingKey(key.as_str().to_owned()))?;
        if let Err(errors) = compiled.validate(value) {
            let messages: Vec<String> = errors
                .map(|e| {
                    let path = e.instance_path.to_string();
                    if path.is_empty() {
                        e.to_string()
                    } else {
                        format!("{path}: {e}")
                    }
                })
                .collect();
            return Err(PromptRegistryError::SchemaValidationFailed {
                schema_name: tmpl.schema_name.clone(),
                errors: messages,
            });
        }
        Ok(())
    }
}

fn compute_prompt_digest(version: &str, prompt: &str, schema_raw: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(version.as_bytes());
    hasher.update(b"\n---\n");
    hasher.update(prompt.as_bytes());
    hasher.update(b"\n---\n");
    hasher.update(schema_raw.as_bytes());
    hasher.finalize().to_hex().to_string()
}
