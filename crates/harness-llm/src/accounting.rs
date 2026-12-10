//! Per-message and per-iteration token & USD cost accounting with budget enforcement.

use std::collections::{BTreeMap, HashMap};
use std::sync::RwLock;

use chrono::{DateTime, Utc};
use harness_core::{IterationId, MessageId, Stage, TokenUsage};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::{BudgetConfig, ModelProfile, ProviderLocality};
use crate::error::{LlmError, LlmResult};

/// Pure pricing calculator mapping token counts + [`ModelProfile`] rates into [`TokenUsage`].
pub struct CostCalculator;

impl CostCalculator {
    #[must_use]
    pub fn compute(prompt_tokens: u32, completion_tokens: u32, profile: &ModelProfile) -> TokenUsage {
        let total_tokens = prompt_tokens.saturating_add(completion_tokens);
        let input_cost = (f64::from(prompt_tokens) / 1_000_000.0) * profile.input_usd_per_1m;
        let output_cost = (f64::from(completion_tokens) / 1_000_000.0) * profile.output_usd_per_1m;
        TokenUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens,
            cost_usd: Some(input_cost + output_cost),
        }
    }

    /// Populates `cost_usd` on an existing [`TokenUsage`] using the resolved profile rates.
    #[must_use]
    pub fn apply_pricing(mut usage: TokenUsage, profile: &ModelProfile) -> TokenUsage {
        if usage.total_tokens == 0 {
            usage.total_tokens = usage
                .prompt_tokens
                .saturating_add(usage.completion_tokens);
        }
        let input_cost = (f64::from(usage.prompt_tokens) / 1_000_000.0) * profile.input_usd_per_1m;
        let output_cost =
            (f64::from(usage.completion_tokens) / 1_000_000.0) * profile.output_usd_per_1m;
        usage.cost_usd = Some(input_cost + output_cost);
        usage
    }
}

/// Single recorded LLM call attempt (including every structured-output repair attempt).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageUsageRecord {
    pub request_id: Uuid,
    pub iteration_id: Option<IterationId>,
    pub message_id: Option<MessageId>,
    pub stage: Stage,
    pub model_id: String,
    pub locality: ProviderLocality,
    pub usage: TokenUsage,
    pub timestamp: DateTime<Utc>,
}

/// Aggregated token & USD cost telemetry for an [`IterationId`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IterationUsageSummary {
    pub iteration_id: Option<IterationId>,
    pub total_usage: TokenUsage,
    pub local_calls: u64,
    pub cloud_calls: u64,
    pub by_stage: BTreeMap<Stage, TokenUsage>,
    pub by_model: BTreeMap<String, TokenUsage>,
    pub budget_warning_triggered: bool,
}

impl IterationUsageSummary {
    #[must_use]
    pub fn empty(iteration_id: Option<IterationId>) -> Self {
        Self {
            iteration_id,
            total_usage: zero_usage(),
            local_calls: 0,
            cloud_calls: 0,
            by_stage: BTreeMap::new(),
            by_model: BTreeMap::new(),
            budget_warning_triggered: false,
        }
    }
}

/// Thread-safe in-memory ledger tracking per-message and per-iteration token & cost usage.
#[derive(Debug, Default)]
pub struct UsageTracker {
    inner: RwLock<TrackerInner>,
}

#[derive(Debug, Default)]
struct TrackerInner {
    records: Vec<MessageUsageRecord>,
    by_message: HashMap<MessageId, TokenUsage>,
    by_iteration: HashMap<IterationId, IterationUsageSummary>,
}

impl UsageTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks whether `iteration_id` has already reached or exceeded `hard_limit_iteration_usd`.
    pub fn check_pre_flight_budget(
        &self,
        iteration_id: Option<IterationId>,
        budget: &BudgetConfig,
    ) -> LlmResult<()> {
        let (Some(iter_id), Some(limit_usd)) = (iteration_id, budget.hard_limit_iteration_usd)
        else {
            return Ok(());
        };
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if let Some(summary) = guard.by_iteration.get(&iter_id) {
            let spent = summary.total_usage.cost_usd.unwrap_or(0.0);
            if spent >= limit_usd {
                return Err(LlmError::BudgetExceeded {
                    iteration_id: iter_id,
                    spent_usd: spent,
                    limit_usd,
                });
            }
        }
        Ok(())
    }

    /// Records a completed attempt's usage into per-message, per-iteration, per-stage, and per-model buckets.
    pub fn record(&self, record: MessageUsageRecord, budget: &BudgetConfig) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());

        if let Some(msg_id) = record.message_id {
            let entry = guard.by_message.entry(msg_id).or_insert_with(zero_usage);
            add_usage(entry, &record.usage);
        }

        if let Some(iter_id) = record.iteration_id {
            let summary = guard
                .by_iteration
                .entry(iter_id)
                .or_insert_with(|| IterationUsageSummary::empty(Some(iter_id)));
            add_usage(&mut summary.total_usage, &record.usage);
            match record.locality {
                ProviderLocality::Local => summary.local_calls = summary.local_calls.saturating_add(1),
                ProviderLocality::Cloud => summary.cloud_calls = summary.cloud_calls.saturating_add(1),
            }
            let stage_entry = summary
                .by_stage
                .entry(record.stage)
                .or_insert_with(zero_usage);
            add_usage(stage_entry, &record.usage);

            let model_entry = summary
                .by_model
                .entry(record.model_id.clone())
                .or_insert_with(zero_usage);
            add_usage(model_entry, &record.usage);

            if let Some(warn_usd) = budget.warn_iteration_usd {
                if summary.total_usage.cost_usd.unwrap_or(0.0) >= warn_usd {
                    summary.budget_warning_triggered = true;
                }
            }
        }

        guard.records.push(record);
    }

    /// Returns accumulated usage for a specific message (summing all attempts attached to `message_id`).
    #[must_use]
    pub fn message_usage(&self, message_id: MessageId) -> Option<TokenUsage> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.by_message.get(&message_id).cloned()
    }

    /// Returns accumulated usage summary for `iteration_id`.
    #[must_use]
    pub fn iteration_summary(&self, iteration_id: IterationId) -> IterationUsageSummary {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .by_iteration
            .get(&iteration_id)
            .cloned()
            .unwrap_or_else(|| IterationUsageSummary::empty(Some(iteration_id)))
    }

    /// Returns a snapshot of every recorded attempt in chronological order.
    #[must_use]
    pub fn all_records(&self) -> Vec<MessageUsageRecord> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.records.clone()
    }
}

fn zero_usage() -> TokenUsage {
    TokenUsage {
        prompt_tokens: 0,
        completion_tokens: 0,
        total_tokens: 0,
        cost_usd: Some(0.0),
    }
}

fn add_usage(target: &mut TokenUsage, delta: &TokenUsage) {
    target.prompt_tokens = target.prompt_tokens.saturating_add(delta.prompt_tokens);
    target.completion_tokens = target
        .completion_tokens
        .saturating_add(delta.completion_tokens);
    target.total_tokens = target.total_tokens.saturating_add(delta.total_tokens);
    if let Some(cost) = delta.cost_usd {
        let prev = target.cost_usd.unwrap_or(0.0);
        target.cost_usd = Some(prev + cost);
    }
}
