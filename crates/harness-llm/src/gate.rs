//! `LocalInferenceGate` allowing a `ResourceScheduler` to pause and drain local LLM inference
//! while heavy Tier 2 physics solvers (Gmsh/CalculiX/OpenFOAM) run.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::error::{LlmError, LlmResult};
use crate::events::LlmTransparencyEvent;

/// Observable state of [`LocalInferenceGate`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalGateState {
    pub paused: bool,
    pub active_local_requests: usize,
    pub reason: Option<String>,
}

/// Error returned when [`LocalInferenceGate::pause_and_drain`] times out while local requests remain in flight.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("timed out after {waited_ms}ms draining {active_local_requests} in-flight local LLM request(s)")]
pub struct DrainTimeout {
    pub active_local_requests: usize,
    pub waited_ms: u64,
}

#[derive(Debug, Default)]
struct GateInner {
    pause_holders: usize,
    active_local_requests: usize,
    reasons: Vec<String>,
}

/// Reference-counted pause/drain gate for local model inference.
pub struct LocalInferenceGate {
    inner: Mutex<GateInner>,
    resume_notify: Notify,
    drained_notify: Notify,
    state_tx: watch::Sender<LocalGateState>,
    event_tx: Option<broadcast::Sender<LlmTransparencyEvent>>,
}

impl Default for LocalInferenceGate {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalInferenceGate {
    /// Creates a standalone gate without an attached transparency event bus.
    #[must_use]
    pub fn new() -> Self {
        let (state_tx, _) = watch::channel(LocalGateState::default());
        Self {
            inner: Mutex::new(GateInner::default()),
            resume_notify: Notify::new(),
            drained_notify: Notify::new(),
            state_tx,
            event_tx: None,
        }
    }

    /// Creates a gate wired to emit [`LlmTransparencyEvent::LocalGateChanged`] onto `event_tx`.
    #[must_use]
    pub fn with_event_sender(event_tx: broadcast::Sender<LlmTransparencyEvent>) -> Self {
        let (state_tx, _) = watch::channel(LocalGateState::default());
        Self {
            inner: Mutex::new(GateInner::default()),
            resume_notify: Notify::new(),
            drained_notify: Notify::new(),
            state_tx,
            event_tx: Some(event_tx),
        }
    }

    /// Engages local inference pause immediately. Dropping the returned [`LocalInferencePauseGuard`]
    /// releases this hold and resumes local inference once no other guards remain active.
    #[must_use]
    pub fn pause_local_inference(
        self: &Arc<Self>,
        reason: impl Into<String>,
    ) -> LocalInferencePauseGuard {
        let reason = reason.into();
        let snapshot = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.pause_holders = guard.pause_holders.saturating_add(1);
            guard.reasons.push(reason.clone());
            self.snapshot_locked(&guard)
        };
        self.publish_state(snapshot, true);
        LocalInferencePauseGuard {
            gate: Arc::clone(self),
            reason,
        }
    }

    /// Engages pause AND waits up to `drain_timeout` for all currently in-flight local requests to finish.
    ///
    /// If draining times out, the pause guard is released automatically and [`DrainTimeout`] is returned.
    pub async fn pause_and_drain(
        self: &Arc<Self>,
        reason: impl Into<String>,
        drain_timeout: Duration,
    ) -> Result<LocalInferencePauseGuard, DrainTimeout> {
        let pause_guard = self.pause_local_inference(reason);
        let deadline = Instant::now() + drain_timeout;

        loop {
            let notified = self.drained_notify.notified();
            tokio::pin!(notified);
            // Register waiter before reading `active_local_requests` so a concurrent
            // `release_permit()` -> `notify_waiters()` cannot be missed.
            notified.as_mut().enable();
            let active = {
                let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.active_local_requests
            };
            if active == 0 {
                return Ok(pause_guard);
            }

            let now = Instant::now();
            if now >= deadline {
                drop(pause_guard);
                return Err(DrainTimeout {
                    active_local_requests: active,
                    waited_ms: u64::try_from(drain_timeout.as_millis()).unwrap_or(u64::MAX),
                });
            }

            if tokio::time::timeout(deadline - now, notified.as_mut())
                .await
                .is_err()
            {
                let remaining = {
                    let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.active_local_requests
                };
                if remaining == 0 {
                    return Ok(pause_guard);
                }
                drop(pause_guard);
                return Err(DrainTimeout {
                    active_local_requests: remaining,
                    waited_ms: u64::try_from(drain_timeout.as_millis()).unwrap_or(u64::MAX),
                });
            }
        }
    }

    /// Returns `true` if at least one pause guard is currently active.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.pause_holders > 0
    }

    /// Returns the most recent pause reason, if paused.
    #[must_use]
    pub fn current_reason(&self) -> Option<String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.reasons.last().cloned()
    }

    /// Returns the current [`LocalGateState`] snapshot.
    #[must_use]
    pub fn state(&self) -> LocalGateState {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.snapshot_locked(&guard)
    }

    /// Subscribes to reactive state updates for UI telemetry.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<LocalGateState> {
        self.state_tx.subscribe()
    }

    /// Atomically checks that the gate is unpaused and acquires an in-flight local request permit.
    pub(crate) fn try_acquire_permit(self: &Arc<Self>) -> Result<LocalRequestPermit, Option<String>> {
        let (result, snapshot) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.pause_holders > 0 {
                (Err(guard.reasons.last().cloned()), None)
            } else {
                guard.active_local_requests = guard.active_local_requests.saturating_add(1);
                (
                    Ok(LocalRequestPermit {
                        gate: Arc::clone(self),
                    }),
                    Some(self.snapshot_locked(&guard)),
                )
            }
        };
        if let Some(snap) = snapshot {
            self.publish_state(snap, false);
        }
        result
    }

    /// Acquires an in-flight local request permit, waiting up to `wait_timeout` if paused.
    ///
    /// Responds promptly to `cancel` while waiting and never misses a resume notification.
    pub(crate) async fn acquire_or_wait(
        self: &Arc<Self>,
        wait_timeout: Duration,
        cancel: &CancellationToken,
    ) -> LlmResult<LocalRequestPermit> {
        let deadline = Instant::now() + wait_timeout;
        loop {
            if cancel.is_cancelled() {
                return Err(LlmError::Cancelled);
            }

            // Register notification BEFORE checking pause state to avoid missed wakeups.
            let notified = self.resume_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.try_acquire_permit() {
                Ok(permit) => return Ok(permit),
                Err(reason) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(LlmError::LocalPauseWaitTimeout {
                            waited_ms: u64::try_from(wait_timeout.as_millis()).unwrap_or(u64::MAX),
                            reason,
                        });
                    }
                    let remaining = deadline - now;
                    tokio::select! {
                        () = cancel.cancelled() => {
                            return Err(LlmError::Cancelled);
                        }
                        () = notified.as_mut() => {}
                        () = tokio::time::sleep(remaining) => {
                            let latest_reason = self.current_reason().or(reason);
                            return Err(LlmError::LocalPauseWaitTimeout {
                                waited_ms: u64::try_from(wait_timeout.as_millis()).unwrap_or(u64::MAX),
                                reason: latest_reason,
                            });
                        }
                    }
                }
            }
        }
    }

    fn release_pause(&self, reason: &str) {
        let (snapshot, resumed) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.pause_holders = guard.pause_holders.saturating_sub(1);
            if let Some(pos) = guard.reasons.iter().rposition(|r| r == reason) {
                guard.reasons.remove(pos);
            }
            let resumed = guard.pause_holders == 0;
            (self.snapshot_locked(&guard), resumed)
        };
        self.publish_state(snapshot, true);
        if resumed {
            self.resume_notify.notify_waiters();
        }
    }

    fn release_permit(&self) {
        let (snapshot, drained, emit_event) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.active_local_requests = guard.active_local_requests.saturating_sub(1);
            let drained = guard.active_local_requests == 0;
            let emit_event = guard.pause_holders > 0 && drained;
            (self.snapshot_locked(&guard), drained, emit_event)
        };
        self.publish_state(snapshot, emit_event);
        if drained {
            self.drained_notify.notify_waiters();
        }
    }

    fn snapshot_locked(&self, guard: &GateInner) -> LocalGateState {
        LocalGateState {
            paused: guard.pause_holders > 0,
            active_local_requests: guard.active_local_requests,
            reason: guard.reasons.last().cloned(),
        }
    }

    fn publish_state(&self, snapshot: LocalGateState, emit_event: bool) {
        let _ = self.state_tx.send(snapshot.clone());
        if emit_event {
            if let Some(tx) = &self.event_tx {
                let _ = tx.send(LlmTransparencyEvent::LocalGateChanged {
                    timestamp: Utc::now(),
                    paused: snapshot.paused,
                    active_local_requests: snapshot.active_local_requests,
                    reason: snapshot.reason,
                });
            }
        }
    }
}

/// RAII guard holding local LLM inference paused until dropped.
pub struct LocalInferencePauseGuard {
    gate: Arc<LocalInferenceGate>,
    reason: String,
}

impl Drop for LocalInferencePauseGuard {
    fn drop(&mut self) {
        self.gate.release_pause(&self.reason);
    }
}

/// RAII permit tracking an active local LLM inference call for `pause_and_drain`.
pub(crate) struct LocalRequestPermit {
    gate: Arc<LocalInferenceGate>,
}

impl Drop for LocalRequestPermit {
    fn drop(&mut self) {
        self.gate.release_permit();
    }
}
