//! Structured JSON output parsing, fence extraction, and JSON Schema validation.

use harness_core::TokenUsage;
use jsonschema::JSONSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{LlmError, LlmResult};
use crate::types::RoutedCompletion;

/// Specification for requesting and validating structured JSON output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StructuredOutputSpec {
    /// Logical schema name (also forwarded to providers supporting native JSON Schema mode).
    pub name: String,
    /// Draft-2020-12 / Draft-7 compatible JSON Schema describing the expected output.
    pub schema: Value,
    /// Hint for provider-side strict schema adherence where supported.
    pub strict: bool,
    /// Optional per-call override for `LlmConfig::max_structured_repair_retries`.
    pub max_repair_retries: Option<usize>,
}

impl StructuredOutputSpec {
    #[must_use]
    pub fn new(name: impl Into<String>, schema: Value) -> Self {
        Self {
            name: name.into(),
            schema,
            strict: true,
            max_repair_retries: None,
        }
    }

    #[must_use]
    pub fn with_max_repair_retries(mut self, retries: usize) -> Self {
        self.max_repair_retries = Some(retries);
        self
    }
}

/// Dyn-safe validated JSON response returned by [`crate::LlmRouter::complete_json_validated`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatedJsonResponse {
    pub value: Value,
    /// Every routed completion attempt (initial attempt + any repair attempts).
    pub attempts: Vec<RoutedCompletion>,
    /// Summed token usage and cost across all attempts.
    pub total_usage: TokenUsage,
}

/// Strongly typed structured output returned by [`crate::LlmRouterExt::complete_structured`].
#[derive(Debug, Clone)]
pub struct StructuredResponse<T> {
    pub parsed: T,
    pub raw_value: Value,
    pub attempts: Vec<RoutedCompletion>,
    pub total_usage: TokenUsage,
}

/// Extracts a JSON payload from raw model text (supporting direct JSON, markdown code fences,
/// or JSON embedded inside surrounding prose) and parses it into [`serde_json::Value`].
pub fn extract_and_parse_json(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("model returned an empty response where JSON was expected".to_owned());
    }

    // 1. Direct parse
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return Ok(val);
    }

    // 2. Markdown code fence extraction (```json ... ``` or ``` ... ```)
    if let Some(fenced) = extract_fenced_block(trimmed) {
        if let Ok(val) = serde_json::from_str::<Value>(fenced.trim()) {
            return Ok(val);
        }
    }

    // 3. First balanced JSON object/array slice inside prose
    if let Some(candidate) = extract_first_json_slice(trimmed) {
        if let Ok(val) = serde_json::from_str::<Value>(candidate) {
            return Ok(val);
        }
    }

    Err(format!(
        "response could not be parsed as valid JSON: {}",
        serde_json::from_str::<Value>(trimmed)
            .err()
            .map_or_else(|| "invalid JSON syntax".to_owned(), |e| e.to_string())
    ))
}

fn extract_fenced_block(input: &str) -> Option<&str> {
    let start_fence = input.find("```")?;
    let after_open = &input[start_fence + 3..];
    let first_newline = after_open.find('\n')?;
    let body = &after_open[first_newline + 1..];
    let end_fence = body.find("```")?;
    Some(&body[..end_fence])
}

fn extract_first_json_slice(input: &str) -> Option<&str> {
    let bytes = input.as_bytes();
    let start = bytes.iter().position(|&b| b == b'{' || b == b'[')?;
    let open = bytes[start];
    let close = if open == b'{' { b'}' } else { b']' };

    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;

    for (offset, &b) in bytes[start..].iter().enumerate() {
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            c if c == open => depth += 1,
            c if c == close => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&input[start..=start + offset]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Compiles a JSON Schema up front so invalid caller schemas fail immediately before any LLM call.
pub fn compile_schema(schema: &Value) -> LlmResult<JSONSchema> {
    JSONSchema::compile(schema).map_err(|err| LlmError::InvalidSchema(err.to_string()))
}

/// Validates a parsed [`Value`] against a precompiled [`JSONSchema`].
pub fn validate_against_schema(
    compiled: &JSONSchema,
    schema_name: &str,
    value: &Value,
    raw_output: &str,
) -> LlmResult<()> {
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
        return Err(LlmError::SchemaValidation {
            schema_name: schema_name.to_owned(),
            errors: messages,
            raw_output: raw_output.to_owned(),
        });
    }
    Ok(())
}

/// Sums multiple [`TokenUsage`] values across structured-output attempts.
#[must_use]
pub fn sum_token_usage(usages: impl IntoIterator<Item = TokenUsage>) -> TokenUsage {
    let mut total = TokenUsage {
        prompt_tokens: 0,
        completion_tokens: 0,
        total_tokens: 0,
        cost_usd: None,
    };

    for u in usages {
        total.prompt_tokens = total.prompt_tokens.saturating_add(u.prompt_tokens);
        total.completion_tokens = total.completion_tokens.saturating_add(u.completion_tokens);
        total.total_tokens = total.total_tokens.saturating_add(u.total_tokens);
        if let Some(cost) = u.cost_usd {
            let prev = total.cost_usd.unwrap_or(0.0);
            total.cost_usd = Some(prev + cost);
        }
    }
    total
}
