//! Laptop-safe `ResourceScheduler` for Tier 2 solver jobs.
//!
//! The scheduler caps solver concurrency, threads, niceness, memory, and wall-clock time, and
//! pauses/drains local LLM inference while heavy Tier 2 solvers (Gmsh/CalculiX/OpenFOAM) run so a
//! laptop does not freeze under competing CPU/RAM pressure.

use std::sync::Arc;
use std::time::Duration;

use harness_llm::{DrainTimeout, LocalInferenceGate, LocalInferencePauseGuard};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::error::SchedulerError;

/// Highest accepted POSIX niceness value.
const MAX_NICENESS: u8 = 19;

/// Resource budgets and concurrency caps enforced for Tier 2 solver jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceLimits {
    /// Maximum worker threads handed to the solver (`>= 1`).
    pub max_solver_threads: usize,
    /// POSIX niceness applied to solver subprocesses (`0..=19`).
    pub process_niceness: u8,
    /// Soft memory ceiling for solver jobs, in MiB (`>= 1`).
    pub max_memory_mib: u64,
    /// Hard wall-clock timeout for a solver job, in milliseconds (`>= 1`).
    pub wall_clock_timeout_ms: u64,
    /// Maximum time to wait for in-flight local LLM requests to drain, in milliseconds (`>= 1`).
    pub llm_drain_timeout_ms: u64,
    /// Maximum Tier 2 jobs allowed to execute concurrently (`>= 1`).
    pub max_concurrent_tier2_jobs: usize,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_solver_threads: ResourceScheduler::recommended_solver_threads(),
            process_niceness: 10,
            max_memory_mib: 4096,
            wall_clock_timeout_ms: 300_000,
            llm_drain_timeout_ms: 15_000,
            max_concurrent_tier2_jobs: 1,
        }
    }
}

impl ResourceLimits {
    /// Validates every limit, returning [`SchedulerError::InvalidLimits`] for out-of-range values.
    pub fn validate(&self) -> Result<(), SchedulerError> {
        if self.max_solver_threads == 0 {
            return Err(SchedulerError::InvalidLimits(
                "max_solver_threads must be >= 1".to_owned(),
            ));
        }
        if self.process_niceness > MAX_NICENESS {
            return Err(SchedulerError::InvalidLimits(format!(
                "process_niceness must be <= {MAX_NICENESS} (got {})",
                self.process_niceness
            )));
        }
        if self.max_memory_mib == 0 {
            return Err(SchedulerError::InvalidLimits(
                "max_memory_mib must be >= 1".to_owned(),
            ));
        }
        if self.wall_clock_timeout_ms == 0 {
            return Err(SchedulerError::InvalidLimits(
                "wall_clock_timeout_ms must be >= 1".to_owned(),
            ));
        }
        if self.llm_drain_timeout_ms == 0 {
            return Err(SchedulerError::InvalidLimits(
                "llm_drain_timeout_ms must be >= 1".to_owned(),
            ));
        }
        if self.max_concurrent_tier2_jobs == 0 {
            return Err(SchedulerError::InvalidLimits(
                "max_concurrent_tier2_jobs must be >= 1".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Request to acquire one Tier 2 solver execution slot.
#[derive(Debug, Clone)]
pub struct Tier2JobPermitRequest {
    /// Stable identifier for the solver job (used in logs and cancellation errors).
    pub job_id: Uuid,
    /// Human-readable job label (e.g. `"OpenFOAM CFD"`).
    pub label: String,
    /// Optional estimated runtime, used by callers to decide whether confirmation is required.
    pub estimated_duration_sec: Option<u64>,
    /// Set only after a human explicitly approved launching this long-running job.
    pub human_confirmed: bool,
    /// Optional per-job limits overriding the scheduler defaults.
    pub override_limits: Option<ResourceLimits>,
}

/// RAII guard owning a Tier 2 concurrency slot and the local-LLM pause hold for its lifetime.
///
/// Field order is significant: `_pause_guard` MUST be declared before `_permit` so Rust drops the
/// pause guard first (resuming local inference) and only then releases the semaphore permit. This
/// ordering prevents a queued local LLM request from resuming while the next Tier 2 job is already
/// waiting on a permit.
pub struct SolverExecutionGuard {
    job_id: Uuid,
    label: String,
    effective_limits: ResourceLimits,
    _pause_guard: Option<LocalInferencePauseGuard>,
    _permit: OwnedSemaphorePermit,
}

impl SolverExecutionGuard {
    /// Identifier of the running solver job.
    #[must_use]
    pub fn job_id(&self) -> Uuid {
        self.job_id
    }

    /// Human-readable label of the running solver job.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Limits actually applied to this job (including any override and hardware cap).
    #[must_use]
    pub fn effective_limits(&self) -> &ResourceLimits {
        &self.effective_limits
    }
}

impl std::fmt::Debug for SolverExecutionGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SolverExecutionGuard")
            .field("job_id", &self.job_id)
            .field("label", &self.label)
            .field("effective_limits", &self.effective_limits)
            .finish_non_exhaustive()
    }
}

/// Laptop-safe scheduler for Tier 2 solver execution.
pub struct ResourceScheduler {
    limits: ResourceLimits,
    llm_gate: Option<Arc<LocalInferenceGate>>,
    semaphore: Arc<Semaphore>,
}

impl ResourceScheduler {
    /// Creates a scheduler after validating `limits`.
    pub fn new(
        limits: ResourceLimits,
        llm_gate: Option<Arc<LocalInferenceGate>>,
    ) -> Result<Self, SchedulerError> {
        limits.validate()?;
        let semaphore = Arc::new(Semaphore::new(limits.max_concurrent_tier2_jobs));
        Ok(Self {
            limits,
            llm_gate,
            semaphore,
        })
    }

    /// Number of solver threads that leave two cores free for the UI and local LLM, minimum 1.
    #[must_use]
    pub fn recommended_solver_threads() -> usize {
        std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(2).max(1))
            .unwrap_or(1)
    }

    /// Number of Tier 2 slots currently available without waiting.
    #[must_use]
    pub fn available_tier2_slots(&self) -> usize {
        self.semaphore.available_permits()
    }

    /// Acquires a Tier 2 execution slot, transparently pausing and draining local LLM inference.
    ///
    /// Human confirmation is checked before any scheduler state is touched. Both the semaphore
    /// wait and the LLM drain wait honour `cancel`; cancelling mid-drain drops the permit and the
    /// in-progress pause hold so the gate is never left stuck paused.
    pub async fn acquire_tier2(
        &self,
        req: Tier2JobPermitRequest,
        cancel: &CancellationToken,
    ) -> Result<SolverExecutionGuard, SchedulerError> {
        let Tier2JobPermitRequest {
            job_id,
            label,
            estimated_duration_sec: _,
            human_confirmed,
            override_limits,
        } = req;

        // 1. Human confirmation gate: never touch the semaphore or LLM gate before this check.
        if !human_confirmed {
            return Err(SchedulerError::HumanConfirmationRequired { job_id, label });
        }

        // 2. Resolve, validate, and hardware-cap effective limits.
        let effective_limits = match override_limits {
            Some(limits) => {
                limits.validate()?;
                let hardware_threads = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1);
                let mut capped = limits;
                capped.max_solver_threads = capped.max_solver_threads.min(hardware_threads);
                capped
            }
            None => self.limits.clone(),
        };

        // 3. Acquire a concurrency permit, aborting promptly if the caller cancels while queued.
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(SchedulerError::Cancelled { job_id });
            }
            acquired = Arc::clone(&self.semaphore).acquire_owned() => {
                acquired.map_err(|_| SchedulerError::SchedulerClosed)?
            }
        };

        // 4. Pause and drain local LLM inference, again honouring cancellation mid-drain.
        let pause_guard = match &self.llm_gate {
            Some(gate) => {
                let reason = format!("tier2:{job_id}:{label}");
                let drain = gate.pause_and_drain(
                    reason,
                    Duration::from_millis(effective_limits.llm_drain_timeout_ms),
                );
                let drained = tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        return Err(SchedulerError::Cancelled { job_id });
                    }
                    result = drain => result,
                };
                match drained {
                    Ok(guard) => Some(guard),
                    Err(DrainTimeout { .. }) => {
                        return Err(SchedulerError::LlmDrainTimeout {
                            job_id,
                            timeout_ms: effective_limits.llm_drain_timeout_ms,
                        });
                    }
                }
            }
            None => None,
        };

        Ok(SolverExecutionGuard {
            job_id,
            label,
            effective_limits,
            _pause_guard: pause_guard,
            _permit: permit,
        })
    }
}
