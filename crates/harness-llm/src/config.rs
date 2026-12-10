//! Declarative TOML/JSON configuration schema for the hybrid local/cloud LLM router.

use std::collections::BTreeMap;

use harness_core::Stage;
use serde::{Deserialize, Serialize};

use crate::error::{LlmError, LlmResult};
use crate::secrets::CredentialSource;
use crate::types::RoutingTask;

const fn default_timeout_ms() -> u64 {
    120_000
}

const fn default_repair_retries() -> usize {
    2
}

const fn default_wait_timeout_ms() -> u64 {
    30_000
}

/// Top-level `[llm]` router configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmConfig {
    /// Fallback model profile name when no stage/task override matches.
    pub default_profile: String,
    /// Default request timeout in milliseconds.
    #[serde(default = "default_timeout_ms")]
    pub default_timeout_ms: u64,
    /// Default maximum repair attempts for structured JSON output validation.
    #[serde(default = "default_repair_retries")]
    pub max_structured_repair_retries: usize,
    /// Behavior when `LocalInferenceGate::pause_local_inference` is engaged.
    #[serde(default)]
    pub local_gate: LocalGateConfig,
    /// Optional per-iteration cost warning and hard budget cap.
    #[serde(default)]
    pub budget: BudgetConfig,
    /// Named provider endpoints (local Ollama/OpenAI-compat and cloud BYOK).
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderConfig>,
    /// Named model profiles binding provider + model ID + pricing/sampling defaults.
    #[serde(default)]
    pub profiles: BTreeMap<String, ModelProfile>,
    /// Per-stage and per-task routing rules.
    #[serde(default)]
    pub routing: RoutingConfig,
}

impl LlmConfig {
    /// Parses `[llm]` from a standalone TOML document or a root harness TOML containing `[llm]`.
    pub fn from_toml_str(input: &str) -> LlmResult<Self> {
        #[derive(Deserialize)]
        struct RootWrapper {
            llm: LlmConfig,
        }

        let cfg = match toml::from_str::<RootWrapper>(input) {
            Ok(wrapper) => wrapper.llm,
            Err(wrapper_err) => toml::from_str::<LlmConfig>(input).map_err(|direct_err| {
                LlmError::Config(format!(
                    "failed to parse LLM TOML config (root `[llm]` error: {wrapper_err}; direct error: {direct_err})"
                ))
            })?,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Parses an [`LlmConfig`] from JSON and validates all references.
    pub fn from_json_str(input: &str) -> LlmResult<Self> {
        let cfg: LlmConfig = serde_json::from_str(input)
            .map_err(|err| LlmError::Config(format!("failed to parse LLM JSON config: {err}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates that every profile, provider, fallback, and routing rule resolves cleanly.
    pub fn validate(&self) -> LlmResult<()> {
        if self.providers.is_empty() {
            return Err(LlmError::Config(
                "at least one LLM provider must be configured".to_owned(),
            ));
        }
        if self.profiles.is_empty() {
            return Err(LlmError::Config(
                "at least one LLM model profile must be configured".to_owned(),
            ));
        }
        if !self.profiles.contains_key(&self.default_profile) {
            return Err(LlmError::Config(format!(
                "default_profile `{}` does not exist in `profiles`",
                self.default_profile
            )));
        }

        for (provider_id, provider) in &self.providers {
            let trimmed_url = provider.base_url.trim();
            if trimmed_url.is_empty() {
                return Err(LlmError::Config(format!(
                    "provider `{provider_id}` has an empty base_url"
                )));
            }
            validate_no_url_credentials(& format!("provider `{provider_id}` base_url"), trimmed_url)?;

            for header_name in provider.extra_headers.keys() {
                if is_forbidden_plaintext_auth_header(header_name) {
                    return Err(LlmError::Config(format!(
                        "provider `{provider_id}` must not hardcode auth header `{header_name}` in `extra_headers`; use `credential` instead"
                    )));
                }
            }
        }

        for (profile_name, profile) in &self.profiles {
            if !self.providers.contains_key(&profile.provider) {
                return Err(LlmError::Config(format!(
                    "profile `{profile_name}` references unknown provider `{}`",
                    profile.provider
                )));
            }
            if profile.model.trim().is_empty() {
                return Err(LlmError::Config(format!(
                    "profile `{profile_name}` has an empty model identifier"
                )));
            }
            if profile.input_usd_per_1m < 0.0 || profile.output_usd_per_1m < 0.0 {
                return Err(LlmError::Config(format!(
                    "profile `{profile_name}` has negative pricing"
                )));
            }
        }

        for (stage, profile_name) in &self.routing.stages {
            if !self.profiles.contains_key(profile_name) {
                return Err(LlmError::Config(format!(
                    "stage route `{stage}` references unknown profile `{profile_name}`"
                )));
            }
        }
        for (task, profile_name) in &self.routing.tasks {
            if !self.profiles.contains_key(profile_name) {
                return Err(LlmError::Config(format!(
                    "task route `{task:?}` references unknown profile `{profile_name}`"
                )));
            }
        }
        for ov in &self.routing.overrides {
            if !self.profiles.contains_key(&ov.profile) {
                return Err(LlmError::Config(format!(
                    "override ({}, {:?}) references unknown profile `{}`",
                    ov.stage, ov.task, ov.profile
                )));
            }
        }

        if self.local_gate.on_paused == LocalPausePolicy::FallbackToCloud {
            let fallback = self.local_gate.fallback_profile.as_deref().ok_or_else(|| {
                LlmError::Config(
                    "local_gate.on_paused = \"fallback_to_cloud\" requires `local_gate.fallback_profile`"
                        .to_owned(),
                )
            })?;
            let profile = self.profiles.get(fallback).ok_or_else(|| {
                LlmError::Config(format!(
                    "local_gate.fallback_profile `{fallback}` does not exist in `profiles`"
                ))
            })?;
            let provider = &self.providers[&profile.provider];
            if provider.locality != ProviderLocality::Cloud {
                return Err(LlmError::Config(format!(
                    "local_gate.fallback_profile `{fallback}` must point to a `cloud` provider (got `{:?}`)",
                    provider.locality
                )));
            }
        }

        if let (Some(warn), Some(hard)) = (
            self.budget.warn_iteration_usd,
            self.budget.hard_limit_iteration_usd,
        ) {
            if warn < 0.0 || hard < 0.0 || warn > hard {
                return Err(LlmError::Config(
                    "budget thresholds must be non-negative and warn_iteration_usd <= hard_limit_iteration_usd"
                        .to_owned(),
                ));
            }
        }

        Ok(())
    }
}

/// Policy enforced when `LocalInferenceGate` is paused (e.g., during Tier 2 physics solvers).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalPausePolicy {
    /// Wait up to `wait_timeout_ms` for local inference to resume (or cancellation).
    #[default]
    Wait,
    /// Immediately route the request to `fallback_profile` (must be a cloud profile).
    FallbackToCloud,
    /// Immediately return [`LlmError::LocalInferencePaused`].
    FailFast,
}

/// Configuration for `[llm.local_gate]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalGateConfig {
    /// Defaults to `"wait"` so local calls pause cleanly rather than unexpectedly spending cloud quota.
    #[serde(default)]
    pub on_paused: LocalPausePolicy,
    /// Cloud model profile used when `on_paused = "fallback_to_cloud"`.
    #[serde(default)]
    pub fallback_profile: Option<String>,
    /// Maximum wait duration in milliseconds when `on_paused = "wait"`.
    #[serde(default = "default_wait_timeout_ms")]
    pub wait_timeout_ms: u64,
}

impl Default for LocalGateConfig {
    fn default() -> Self {
        Self {
            on_paused: LocalPausePolicy::Wait,
            fallback_profile: None,
            wait_timeout_ms: default_wait_timeout_ms(),
        }
    }
}

/// Optional per-iteration cost accounting thresholds.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetConfig {
    #[serde(default)]
    pub warn_iteration_usd: Option<f64>,
    #[serde(default)]
    pub hard_limit_iteration_usd: Option<f64>,
}

/// Supported wire protocol adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Ollama,
    OpenaiCompatible,
    Openai,
    Anthropic,
    Gemini,
}

/// Distinguishes local GPU/CPU inference from remote cloud APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderLocality {
    Local,
    Cloud,
}

/// Provider endpoint configuration.
///
/// Rejects unknown fields (including any plaintext `api_key`) via `deny_unknown_fields`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    pub locality: ProviderLocality,
    pub base_url: String,
    #[serde(default)]
    pub api_version: Option<String>,
    #[serde(default)]
    pub credential: CredentialSource,
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// Named model profile combining provider, model name, defaults, and USD token pricing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelProfile {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub input_usd_per_1m: f64,
    #[serde(default)]
    pub output_usd_per_1m: f64,
}

/// Exact `(Stage, RoutingTask)` routing override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageTaskOverride {
    pub stage: Stage,
    pub task: RoutingTask,
    pub profile: String,
}

/// Per-stage and per-task profile mapping.
///
/// Resolution precedence: `(stage, task)` override -> `task` -> `stage` -> `LlmConfig::default_profile`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingConfig {
    #[serde(default)]
    pub stages: BTreeMap<Stage, String>,
    #[serde(default)]
    pub tasks: BTreeMap<RoutingTask, String>,
    #[serde(default)]
    pub overrides: Vec<StageTaskOverride>,
}

fn is_forbidden_plaintext_auth_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "authorization" | "proxy-authorization" | "x-api-key" | "x-goog-api-key"
    )
}

fn validate_no_url_credentials(context: &str, raw_url: &str) -> LlmResult<()> {
    if let Some(scheme_pos) = raw_url.find("://") {
        let after_scheme = &raw_url[scheme_pos + 3..];
        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        if after_scheme[..authority_end].contains('@') {
            return Err(LlmError::Config(format!(
                "{context} must not embed userinfo credentials (`user:pass@host`); use `credential` instead"
            )));
        }
    }
    if let Some(q_pos) = raw_url.find('?') {
        let query = &raw_url[q_pos + 1..];
        let query = query.split('#').next().unwrap_or(query);
        for pair in query.split('&') {
            let key = pair.split('=').next().unwrap_or_default().trim().to_ascii_lowercase();
            if matches!(
                key.as_str(),
                "key" | "api_key" | "apikey" | "token" | "access_token" | "secret"
            ) {
                return Err(LlmError::Config(format!(
                    "{context} must not hardcode `{key}=...` query credentials; use `credential` instead"
                )));
            }
        }
    }
    Ok(())
}
