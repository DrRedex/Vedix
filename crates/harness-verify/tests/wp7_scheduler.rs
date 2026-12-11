//! WP7 adversarial tests for the laptop-safe `ResourceScheduler` and its interaction with
//! `LocalInferenceGate`.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use harness_core::{Domain, Stage, TokenUsage};
use harness_llm::{
    BudgetConfig, ChatMessage, CompletionRequest, CompletionResponse, FinishReason,
    HybridLlmRouter, LlmClient, LlmConfig, LlmError, LlmResult, LlmRouter, LocalGateConfig,
    LocalInferenceGate, ModelProfile, ProviderConfig, ProviderKind, ProviderLocality,
    ProviderRequest, RoutingConfig, RoutingContext, RoutingTask, StreamEvent,
};
use harness_verify::{ResourceLimits, ResourceScheduler, SchedulerError, Tier2JobPermitRequest};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Local provider client that keeps a request "in flight" until the test releases it.
///
/// The router registers a `LocalRequestPermit` before calling `complete`, so awaiting this future
/// keeps `LocalInferenceGate::active_local_requests` at 1 until `release` is notified.
struct GatedLocalClient {
    release: Arc<Notify>,
}

impl LlmClient for GatedLocalClient {
    fn provider_id(&self) -> &str {
        "local"
    }

    fn locality(&self) -> ProviderLocality {
        ProviderLocality::Local
    }

    fn serialize_request_payload(
        &self,
        _request: &ProviderRequest,
        _stream: bool,
    ) -> LlmResult<String> {
        Ok("{}".to_owned())
    }

    fn complete<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _request: &'life1 ProviderRequest,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = LlmResult<CompletionResponse>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(LlmError::Cancelled),
                () = release.notified() => Ok(CompletionResponse {
                    model_id: "mock-local".to_owned(),
                    content: "ok".to_owned(),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    finish_reason: FinishReason::Stop,
                    usage: TokenUsage {
                        prompt_tokens: 1,
                        completion_tokens: 1,
                        total_tokens: 2,
                        cost_usd: None,
                    },
                    raw_request_json: "{}".to_owned(),
                    raw_response_json: Some("{}".to_owned()),
                }),
            }
        })
    }

    fn stream_complete<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _request: &'life1 ProviderRequest,
        _tx: mpsc::Sender<StreamEvent>,
        _cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = LlmResult<CompletionResponse>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            Err(LlmError::Config(
                "streaming is not supported by the gated test client".to_owned(),
            ))
        })
    }
}

fn build_router(release: Arc<Notify>) -> (Arc<HybridLlmRouter>, Arc<LocalInferenceGate>) {
    let mut providers = BTreeMap::new();
    providers.insert(
        "local".to_owned(),
        ProviderConfig {
            kind: ProviderKind::Ollama,
            locality: ProviderLocality::Local,
            base_url: "http://127.0.0.1:1".to_owned(),
            api_version: None,
            credential: Default::default(),
            extra_headers: BTreeMap::new(),
            timeout_ms: Some(30_000),
        },
    );

    let mut profiles = BTreeMap::new();
    profiles.insert(
        "local".to_owned(),
        ModelProfile {
            provider: "local".to_owned(),
            model: "mock-local".to_owned(),
            temperature: None,
            max_tokens: None,
            input_usd_per_1m: 0.0,
            output_usd_per_1m: 0.0,
        },
    );

    let config = LlmConfig {
        default_profile: "local".to_owned(),
        default_timeout_ms: 30_000,
        max_structured_repair_retries: 0,
        local_gate: LocalGateConfig::default(),
        budget: BudgetConfig::default(),
        providers,
        profiles,
        routing: RoutingConfig::default(),
    };

    let mut clients: HashMap<String, Arc<dyn LlmClient>> = HashMap::new();
    clients.insert("local".to_owned(), Arc::new(GatedLocalClient { release }));
    let router = Arc::new(
        HybridLlmRouter::from_clients(config, clients).expect("valid mock router config"),
    );
    let gate = router.local_inference_gate();
    (router, gate)
}

fn start_local_request(
    router: &Arc<HybridLlmRouter>,
) -> tokio::task::JoinHandle<LlmResult<harness_llm::RoutedCompletion>> {
    let router = Arc::clone(router);
    tokio::spawn(async move {
        router
            .complete(
                RoutingContext::for_stage(
                    Stage::DomainEngineering,
                    Domain::Mechanical,
                    RoutingTask::LogSummarization,
                ),
                CompletionRequest {
                    messages: vec![ChatMessage::user("hold this local inference slot")],
                    ..CompletionRequest::default()
                },
                CancellationToken::new(),
            )
            .await
    })
}

async fn wait_for_active_requests(gate: &LocalInferenceGate, expected: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if gate.state().active_local_requests == expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for active_local_requests == {expected} (currently {})",
            gate.state().active_local_requests
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_until_paused(gate: &LocalInferenceGate) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !gate.is_paused() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for LocalInferenceGate to pause"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn request(job_id: Uuid, label: &str, human_confirmed: bool) -> Tier2JobPermitRequest {
    Tier2JobPermitRequest {
        job_id,
        label: label.to_owned(),
        estimated_duration_sec: Some(120),
        human_confirmed,
        override_limits: None,
    }
}

fn single_slot_limits() -> ResourceLimits {
    ResourceLimits {
        max_concurrent_tier2_jobs: 1,
        ..ResourceLimits::default()
    }
}

#[tokio::test]
async fn rejects_unconfirmed_tier2_without_pausing_llm() {
    let gate = Arc::new(LocalInferenceGate::new());
    let scheduler =
        ResourceScheduler::new(ResourceLimits::default(), Some(Arc::clone(&gate))).unwrap();
    let job_id = Uuid::now_v7();
    let slots_before = scheduler.available_tier2_slots();

    let err = match scheduler
        .acquire_tier2(
            request(job_id, "OpenFOAM CFD", false),
            &CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("unconfirmed Tier 2 job must be rejected"),
        Err(err) => err,
    };

    match err {
        SchedulerError::HumanConfirmationRequired {
            job_id: got_id,
            label,
        } => {
            assert_eq!(got_id, job_id);
            assert_eq!(label, "OpenFOAM CFD");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(!gate.is_paused(), "gate must not be paused for rejected jobs");
    assert_eq!(scheduler.available_tier2_slots(), slots_before);
}

#[tokio::test]
async fn drains_inflight_local_llm_before_granting_permit_and_resumes_on_drop() {
    let release = Arc::new(Notify::new());
    let (router, gate) = build_router(Arc::clone(&release));
    let in_flight = start_local_request(&router);
    wait_for_active_requests(&gate, 1).await;

    let scheduler = Arc::new(
        ResourceScheduler::new(ResourceLimits::default(), Some(Arc::clone(&gate))).unwrap(),
    );
    let sched = Arc::clone(&scheduler);
    let job_id = Uuid::now_v7();
    let acquire = tokio::spawn(async move {
        sched
            .acquire_tier2(
                request(job_id, "CalculiX FEA", true),
                &CancellationToken::new(),
            )
            .await
    });

    wait_until_paused(&gate).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !acquire.is_finished(),
        "acquire_tier2 must block while a local LLM request is in flight"
    );

    release.notify_one();
    let guard = acquire.await.unwrap().expect("permit after drain");
    assert!(
        gate.is_paused(),
        "gate must remain paused for the lifetime of the guard"
    );
    assert_eq!(scheduler.available_tier2_slots(), 0);
    assert_eq!(guard.job_id(), job_id);
    assert_eq!(guard.label(), "CalculiX FEA");

    drop(guard);
    assert!(
        !gate.is_paused(),
        "dropping the guard must auto-resume local inference"
    );
    assert_eq!(scheduler.available_tier2_slots(), 1);
    in_flight.await.unwrap().expect("in-flight request completes");
}

#[tokio::test]
async fn panic_inside_tier2_task_auto_resumes_llm_and_releases_permit() {
    let gate = Arc::new(LocalInferenceGate::new());
    let scheduler = Arc::new(
        ResourceScheduler::new(ResourceLimits::default(), Some(Arc::clone(&gate))).unwrap(),
    );
    let sched = Arc::clone(&scheduler);
    let gate_bg = Arc::clone(&gate);

    let task = tokio::spawn(async move {
        let _guard = sched
            .acquire_tier2(
                request(Uuid::now_v7(), "panicking solver", true),
                &CancellationToken::new(),
            )
            .await
            .expect("acquire before panic");
        assert!(gate_bg.is_paused(), "solver must run with local LLM paused");
        panic!("solver worker panicked");
    });

    let join_err = task.await.expect_err("worker task must panic");
    assert!(join_err.is_panic());
    assert!(
        !gate.is_paused(),
        "unwinding must drop the pause guard and resume local inference"
    );
    assert_eq!(
        scheduler.available_tier2_slots(),
        1,
        "unwinding must release the semaphore permit"
    );
}

#[tokio::test]
async fn serializes_concurrent_tier2_jobs_and_cancels_queued_waiter() {
    let scheduler = Arc::new(ResourceScheduler::new(single_slot_limits(), None).unwrap());
    let first_job = Uuid::now_v7();
    let permit = scheduler
        .acquire_tier2(request(first_job, "job-1", true), &CancellationToken::new())
        .await
        .expect("first permit");
    assert_eq!(scheduler.available_tier2_slots(), 0);

    let cancel = CancellationToken::new();
    let waiter_cancel = cancel.clone();
    let sched = Arc::clone(&scheduler);
    let second_job = Uuid::now_v7();
    let waiter = tokio::spawn(async move {
        sched
            .acquire_tier2(request(second_job, "job-2", true), &waiter_cancel)
            .await
    });

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !waiter.is_finished(),
        "second job must queue while the only slot is held"
    );

    cancel.cancel();
    match waiter.await.unwrap() {
        Err(SchedulerError::Cancelled { job_id }) => assert_eq!(job_id, second_job),
        Ok(_) => panic!("queued waiter must be cancelled"),
        Err(other) => panic!("unexpected error: {other:?}"),
    }

    assert_eq!(
        scheduler.available_tier2_slots(),
        0,
        "cancelling the queued waiter must not disturb the held permit"
    );
    drop(permit);
    assert_eq!(
        scheduler.available_tier2_slots(),
        1,
        "slot must return cleanly when the held permit drops"
    );
}

#[tokio::test]
async fn cancellation_during_llm_drain_aborts_and_leaves_gate_unpaused() {
    let release = Arc::new(Notify::new());
    let (router, gate) = build_router(Arc::clone(&release));
    let in_flight = start_local_request(&router);
    wait_for_active_requests(&gate, 1).await;

    let scheduler = Arc::new(
        ResourceScheduler::new(ResourceLimits::default(), Some(Arc::clone(&gate))).unwrap(),
    );
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let sched = Arc::clone(&scheduler);
    let job_id = Uuid::now_v7();
    let acquire = tokio::spawn(async move {
        sched
            .acquire_tier2(request(job_id, "ngspice", true), &task_cancel)
            .await
    });

    wait_until_paused(&gate).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !acquire.is_finished(),
        "acquire_tier2 must still be draining when cancelled"
    );

    cancel.cancel();
    match acquire.await.unwrap() {
        Err(SchedulerError::Cancelled { job_id: got_id }) => assert_eq!(got_id, job_id),
        Ok(_) => panic!("cancellation during LLM drain must abort acquisition"),
        Err(other) => panic!("unexpected error: {other:?}"),
    }

    assert!(
        !gate.is_paused(),
        "cancelling mid-drain must not leave the gate stuck paused"
    );
    assert_eq!(
        scheduler.available_tier2_slots(),
        1,
        "cancelling mid-drain must release the acquired semaphore permit"
    );

    release.notify_one();
    in_flight.await.unwrap().expect("in-flight request completes");
}

#[test]
fn rejects_invalid_resource_limits() {
    assert!(matches!(
        ResourceScheduler::new(
            ResourceLimits {
                max_solver_threads: 0,
                ..ResourceLimits::default()
            },
            None,
        ),
        Err(SchedulerError::InvalidLimits(_))
    ));

    assert!(matches!(
        ResourceScheduler::new(
            ResourceLimits {
                process_niceness: 20,
                ..ResourceLimits::default()
            },
            None,
        ),
        Err(SchedulerError::InvalidLimits(_))
    ));

    assert!(matches!(
        ResourceScheduler::new(
            ResourceLimits {
                max_memory_mib: 0,
                ..ResourceLimits::default()
            },
            None,
        ),
        Err(SchedulerError::InvalidLimits(_))
    ));
}
