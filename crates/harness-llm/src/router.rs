//! Hybrid local/cloud [`LlmRouter`], dyn-safe structured validation, and [`LlmRouterExt`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use harness_core::{IterationId, MessageId, TokenUsage};
use serde::de::DeserializeOwned;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::accounting::{CostCalculator, IterationUsageSummary, MessageUsageRecord, UsageTracker};
use crate::client::LlmClient;
use crate::config::{LlmConfig, LocalPausePolicy, ModelProfile, ProviderLocality};
use crate::error::{LlmError, LlmResult};
use crate::events::LlmTransparencyEvent;
use crate::gate::{LocalInferenceGate, LocalRequestPermit};
use crate::providers::build_provider_client;
use crate::secrets::{DefaultSecretResolver, SecretResolver};
use crate::structured::{
    compile_schema, extract_and_parse_json, sum_token_usage, validate_against_schema,
    StructuredOutputSpec, StructuredResponse, ValidatedJsonResponse,
};
use crate::types::{
    ChatMessage, CompletionRequest, ProviderRequest, ResolvedRoute, ResponseFormat,
    RoutedCompletion, RoutingContext, StreamEvent,
};

const EVENT_CHANNEL_CAPACITY: usize = 512;

/// Dyn-compatible hybrid local/cloud LLM router trait.
///
/// Strongly typed deserialization (`complete_structured<T>`) is provided via [`LlmRouterExt`].
#[async_trait]
pub trait LlmRouter: Send + Sync {
    /// Resolves the target model profile for `ctx` given the current `LocalInferenceGate` state.
    fn resolve_route(&self, ctx: &RoutingContext) -> LlmResult<ResolvedRoute>;

    /// Executes a non-streaming completion through the hybrid router.
    async fn complete(
        &self,
        ctx: RoutingContext,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> LlmResult<RoutedCompletion>;

    /// Executes a streaming completion through the hybrid router, delivering incremental chunks on `tx`.
    async fn stream_complete(
        &self,
        ctx: RoutingContext,
        request: CompletionRequest,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> LlmResult<RoutedCompletion>;

    /// Requests structured JSON output, validates against `spec.schema`, and runs bounded repair
    /// retries on parse/schema failures. Every attempt is recorded in `UsageTracker` and emitted
    /// via `LlmTransparencyEvent`.
    async fn complete_json_validated(
        &self,
        ctx: RoutingContext,
        request: CompletionRequest,
        spec: StructuredOutputSpec,
        cancel: CancellationToken,
    ) -> LlmResult<ValidatedJsonResponse>;

    /// Returns the shared [`LocalInferenceGate`] handle for a `ResourceScheduler`.
    fn local_inference_gate(&self) -> Arc<LocalInferenceGate>;

    /// Returns accumulated per-iteration token & USD usage telemetry.
    fn iteration_usage(&self, iteration_id: IterationId) -> IterationUsageSummary;

    /// Returns accumulated token & USD usage for a specific message ID, if recorded.
    fn message_usage(&self, message_id: MessageId) -> Option<TokenUsage>;

    /// Subscribes to live transparency & local-gate events.
    fn subscribe_events(&self) -> broadcast::Receiver<LlmTransparencyEvent>;
}

/// Extension trait adding strongly typed `complete_structured<T>` on top of any dyn-safe [`LlmRouter`].
#[async_trait]
pub trait LlmRouterExt: LlmRouter {
    async fn complete_structured<T>(
        &self,
        ctx: RoutingContext,
        request: CompletionRequest,
        spec: StructuredOutputSpec,
        cancel: CancellationToken,
    ) -> LlmResult<StructuredResponse<T>>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let validated = self
            .complete_json_validated(ctx, request, spec, cancel)
            .await?;
        let raw_output = validated.value.to_string();
        let parsed = serde_json::from_value::<T>(validated.value.clone()).map_err(|err| {
            LlmError::StructuredOutputParse {
                raw_output,
                message: format!("validated JSON failed Rust target deserialization: {err}"),
            }
        })?;
        Ok(StructuredResponse {
            parsed,
            raw_value: validated.value,
            attempts: validated.attempts,
            total_usage: validated.total_usage,
        })
    }
}

impl<R: LlmRouter + ?Sized> LlmRouterExt for R {}

/// Default production implementation of [`LlmRouter`].
pub struct HybridLlmRouter {
    config: LlmConfig,
    clients: HashMap<String, Arc<dyn LlmClient>>,
    gate: Arc<LocalInferenceGate>,
    usage: Arc<UsageTracker>,
    event_tx: broadcast::Sender<LlmTransparencyEvent>,
}

impl HybridLlmRouter {
    /// Builds a [`HybridLlmRouter`] using the default env/keychain [`DefaultSecretResolver`].
    pub fn new(config: LlmConfig) -> LlmResult<Self> {
        Self::with_secret_resolver(config, Arc::new(DefaultSecretResolver::default()))
    }

    /// Builds a [`HybridLlmRouter`] using a caller-supplied [`SecretResolver`].
    pub fn with_secret_resolver(
        config: LlmConfig,
        secrets: Arc<dyn SecretResolver>,
    ) -> LlmResult<Self> {
        config.validate()?;
        let mut clients = HashMap::with_capacity(config.providers.len());
        for (provider_id, provider_cfg) in &config.providers {
            let client =
                build_provider_client(provider_id.clone(), provider_cfg.clone(), Arc::clone(&secrets))?;
            clients.insert(provider_id.clone(), client);
        }
        Self::from_clients(config, clients)
    }

    /// Builds a [`HybridLlmRouter`] with pre-constructed [`LlmClient`] instances (ideal for custom adapters or mocks).
    pub fn from_clients(
        config: LlmConfig,
        clients: HashMap<String, Arc<dyn LlmClient>>,
    ) -> LlmResult<Self> {
        config.validate()?;
        for provider_id in config.providers.keys() {
            if !clients.contains_key(provider_id) {
                return Err(LlmError::UnknownProvider(provider_id.clone()));
            }
        }
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let gate = Arc::new(LocalInferenceGate::with_event_sender(event_tx.clone()));
        Ok(Self {
            config,
            clients,
            gate,
            usage: Arc::new(UsageTracker::new()),
            event_tx,
        })
    }

    /// Direct access to the underlying [`UsageTracker`].
    #[must_use]
    pub fn usage_tracker(&self) -> Arc<UsageTracker> {
        Arc::clone(&self.usage)
    }

    /// Resolves the nominal (unpaused) profile name for `ctx` according to routing precedence:
    /// `(stage, task)` override -> `task` -> `stage` -> `default_profile`.
    fn select_nominal_profile_name(&self, ctx: &RoutingContext) -> &str {
        if let Some(ov) = self
            .config
            .routing
            .overrides
            .iter()
            .find(|ov| ov.stage == ctx.stage && ov.task == ctx.task)
        {
            return ov.profile.as_str();
        }
        if let Some(profile) = self.config.routing.tasks.get(&ctx.task) {
            return profile.as_str();
        }
        if let Some(profile) = self.config.routing.stages.get(&ctx.stage) {
            return profile.as_str();
        }
        self.config.default_profile.as_str()
    }

    fn lookup_profile_and_client(
        &self,
        profile_name: &str,
    ) -> LlmResult<(&ModelProfile, Arc<dyn LlmClient>, ProviderLocality)> {
        let profile = self
            .config
            .profiles
            .get(profile_name)
            .ok_or_else(|| LlmError::UnknownProfile(profile_name.to_owned()))?;
        let client = self
            .clients
            .get(&profile.provider)
            .cloned()
            .ok_or_else(|| LlmError::UnknownProvider(profile.provider.clone()))?;
        let locality = client.locality();
        Ok((profile, client, locality))
    }

    async fn resolve_and_acquire_for_execution(
        &self,
        ctx: &RoutingContext,
        cancel: &CancellationToken,
    ) -> LlmResult<(
        ResolvedRoute,
        &ModelProfile,
        Arc<dyn LlmClient>,
        Option<LocalRequestPermit>,
    )> {
        let nominal_name = self.select_nominal_profile_name(ctx);
        let (nominal_profile, nominal_client, nominal_locality) =
            self.lookup_profile_and_client(nominal_name)?;

        if nominal_locality == ProviderLocality::Cloud {
            return Ok((
                ResolvedRoute {
                    profile_name: nominal_name.to_owned(),
                    provider_id: nominal_profile.provider.clone(),
                    model_id: nominal_profile.model.clone(),
                    locality: ProviderLocality::Cloud,
                    fell_back_from_paused_local: false,
                },
                nominal_profile,
                nominal_client,
                None,
            ));
        }

        // Atomically check pause state and register an in-flight local request permit.
        match self.gate.try_acquire_permit() {
            Ok(permit) => Ok((
                ResolvedRoute {
                    profile_name: nominal_name.to_owned(),
                    provider_id: nominal_profile.provider.clone(),
                    model_id: nominal_profile.model.clone(),
                    locality: ProviderLocality::Local,
                    fell_back_from_paused_local: false,
                },
                nominal_profile,
                nominal_client,
                Some(permit),
            )),
            Err(reason) => match self.config.local_gate.on_paused {
                LocalPausePolicy::FailFast => Err(LlmError::LocalInferencePaused { reason }),
                LocalPausePolicy::Wait => {
                    let permit = self
                        .gate
                        .acquire_or_wait(
                            Duration::from_millis(self.config.local_gate.wait_timeout_ms),
                            cancel,
                        )
                        .await?;
                    Ok((
                        ResolvedRoute {
                            profile_name: nominal_name.to_owned(),
                            provider_id: nominal_profile.provider.clone(),
                            model_id: nominal_profile.model.clone(),
                            locality: ProviderLocality::Local,
                            fell_back_from_paused_local: false,
                        },
                        nominal_profile,
                        nominal_client,
                        Some(permit),
                    ))
                }
                LocalPausePolicy::FallbackToCloud => {
                    let fallback_name = self
                        .config
                        .local_gate
                        .fallback_profile
                        .as_deref()
                        .ok_or_else(|| {
                            LlmError::Config(
                                "local_gate.on_paused = \"fallback_to_cloud\" missing `fallback_profile`"
                                    .to_owned(),
                            )
                        })?;
                    let (fb_profile, fb_client, fb_locality) =
                        self.lookup_profile_and_client(fallback_name)?;
                    Ok((
                        ResolvedRoute {
                            profile_name: fallback_name.to_owned(),
                            provider_id: fb_profile.provider.clone(),
                            model_id: fb_profile.model.clone(),
                            locality: fb_locality,
                            fell_back_from_paused_local: true,
                        },
                        fb_profile,
                        fb_client,
                        None,
                    ))
                }
            },
        }
    }

    fn build_provider_request(
        &self,
        ctx: &RoutingContext,
        profile: &ModelProfile,
        request: &CompletionRequest,
    ) -> ProviderRequest {
        let provider_timeout = self
            .config
            .providers
            .get(&profile.provider)
            .and_then(|p| p.timeout_ms);
        let timeout_ms = request
            .timeout_ms
            .or(provider_timeout)
            .unwrap_or(self.config.default_timeout_ms);

        ProviderRequest {
            model: profile.model.clone(),
            system_prompt: request.system_prompt.clone(),
            messages: request.messages.clone(),
            tools: request.tools.clone(),
            temperature: request.temperature.or(profile.temperature),
            max_tokens: request.max_tokens.or(profile.max_tokens),
            response_format: request.response_format.clone(),
            timeout_ms,
            thread_id: ctx.thread_id,
            message_id: ctx.message_id,
        }
    }

    async fn execute_routed(
        &self,
        ctx: RoutingContext,
        request: CompletionRequest,
        stream_tx: Option<mpsc::Sender<StreamEvent>>,
        cancel: CancellationToken,
    ) -> LlmResult<RoutedCompletion> {
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }

        // Pre-flight hard budget check before contacting any provider.
        self.usage
            .check_pre_flight_budget(ctx.iteration_id, &self.config.budget)?;

        let (route, profile, client, _local_permit) =
            self.resolve_and_acquire_for_execution(&ctx, &cancel).await?;

        let provider_req = self.build_provider_request(&ctx, profile, &request);
        let is_stream = stream_tx.is_some();
        let raw_request_json = client.serialize_request_payload(&provider_req, is_stream)?;
        let request_id = Uuid::now_v7();

        let _ = self.event_tx.send(LlmTransparencyEvent::RequestDispatched {
            request_id,
            timestamp: Utc::now(),
            context: ctx.clone(),
            profile_name: route.profile_name.clone(),
            provider_id: route.provider_id.clone(),
            model_id: route.model_id.clone(),
            locality: route.locality,
            fell_back_from_paused_local: route.fell_back_from_paused_local,
            raw_request_json,
        });

        let started = Instant::now();
        let call_result = match stream_tx {
            None => client.complete(&provider_req, cancel).await,
            Some(caller_tx) => {
                let (inner_tx, mut inner_rx) = mpsc::channel::<StreamEvent>(128);
                let profile_for_pricing = profile.clone();
                let forward_cancel = cancel.clone();
                let forward_handle = tokio::spawn(async move {
                    loop {
                        let maybe_ev = tokio::select! {
                            biased;
                            () = forward_cancel.cancelled() => break,
                            ev = inner_rx.recv() => ev,
                        };
                        let Some(ev) = maybe_ev else {
                            break;
                        };
                        let enriched = match ev {
                            StreamEvent::Completed {
                                model_id,
                                finish_reason,
                                usage,
                            } => StreamEvent::Completed {
                                model_id,
                                finish_reason,
                                usage: CostCalculator::apply_pricing(usage, &profile_for_pricing),
                            },
                            other => other,
                        };
                        let send_res = tokio::select! {
                            biased;
                            () = forward_cancel.cancelled() => break,
                            res = caller_tx.send(enriched) => res,
                        };
                        if send_res.is_err() {
                            break;
                        }
                    }
                });
                let mut forward_guard = AbortOnDrop(Some(forward_handle));
                let res = client.stream_complete(&provider_req, inner_tx, cancel).await;
                if res.is_ok() {
                    // On normal completion `inner_tx` has been dropped; await clean drain.
                    if let Some(handle) = forward_guard.0.take() {
                        let _ = handle.await;
                    }
                } else if let Some(handle) = forward_guard.0.take() {
                    // On cancellation, timeout, or provider error, abort forwarder immediately
                    // so a full caller channel can never stall error return.
                    handle.abort();
                    let _ = handle.await;
                }
                res
            }
        };
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        match call_result {
            Ok(mut response) => {
                response.usage = CostCalculator::apply_pricing(response.usage, profile);

                self.usage.record(
                    MessageUsageRecord {
                        request_id,
                        iteration_id: ctx.iteration_id,
                        message_id: ctx.message_id,
                        stage: ctx.stage,
                        model_id: response.model_id.clone(),
                        locality: route.locality,
                        usage: response.usage.clone(),
                        timestamp: Utc::now(),
                    },
                    &self.config.budget,
                );

                let _ = self.event_tx.send(LlmTransparencyEvent::ResponseFinished {
                    request_id,
                    timestamp: Utc::now(),
                    context: ctx,
                    profile_name: route.profile_name.clone(),
                    provider_id: route.provider_id.clone(),
                    model_id: response.model_id.clone(),
                    locality: route.locality,
                    fell_back_from_paused_local: route.fell_back_from_paused_local,
                    duration_ms,
                    usage: response.usage.clone(),
                    finish_reason: Some(response.finish_reason.clone()),
                    error: None,
                });

                Ok(RoutedCompletion {
                    request_id,
                    route,
                    response,
                    duration_ms,
                })
            }
            Err(err) => {
                let _ = self.event_tx.send(LlmTransparencyEvent::ResponseFinished {
                    request_id,
                    timestamp: Utc::now(),
                    context: ctx,
                    profile_name: route.profile_name,
                    provider_id: route.provider_id,
                    model_id: route.model_id,
                    locality: route.locality,
                    fell_back_from_paused_local: route.fell_back_from_paused_local,
                    duration_ms,
                    usage: TokenUsage {
                        prompt_tokens: 0,
                        completion_tokens: 0,
                        total_tokens: 0,
                        cost_usd: Some(0.0),
                    },
                    finish_reason: None,
                    error: Some(err.to_string()),
                });
                Err(err)
            }
        }
    }
}

#[async_trait]
impl LlmRouter for HybridLlmRouter {
    fn resolve_route(&self, ctx: &RoutingContext) -> LlmResult<ResolvedRoute> {
        let nominal_name = self.select_nominal_profile_name(ctx);
        let (nominal_profile, _, nominal_locality) = self.lookup_profile_and_client(nominal_name)?;

        if nominal_locality == ProviderLocality::Local
            && self.gate.is_paused()
            && self.config.local_gate.on_paused == LocalPausePolicy::FallbackToCloud
        {
            if let Some(fb_name) = self.config.local_gate.fallback_profile.as_deref() {
                let (fb_profile, _, fb_locality) = self.lookup_profile_and_client(fb_name)?;
                return Ok(ResolvedRoute {
                    profile_name: fb_name.to_owned(),
                    provider_id: fb_profile.provider.clone(),
                    model_id: fb_profile.model.clone(),
                    locality: fb_locality,
                    fell_back_from_paused_local: true,
                });
            }
        }

        Ok(ResolvedRoute {
            profile_name: nominal_name.to_owned(),
            provider_id: nominal_profile.provider.clone(),
            model_id: nominal_profile.model.clone(),
            locality: nominal_locality,
            fell_back_from_paused_local: false,
        })
    }

    async fn complete(
        &self,
        ctx: RoutingContext,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> LlmResult<RoutedCompletion> {
        self.execute_routed(ctx, request, None, cancel).await
    }

    async fn stream_complete(
        &self,
        ctx: RoutingContext,
        request: CompletionRequest,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> LlmResult<RoutedCompletion> {
        self.execute_routed(ctx, request, Some(tx), cancel).await
    }

    async fn complete_json_validated(
        &self,
        ctx: RoutingContext,
        mut request: CompletionRequest,
        spec: StructuredOutputSpec,
        cancel: CancellationToken,
    ) -> LlmResult<ValidatedJsonResponse> {
        // Validate the JSON Schema itself before incurring any LLM request.
        let compiled_schema = compile_schema(&spec.schema)?;
        request.response_format = ResponseFormat::JsonSchema {
            name: spec.name.clone(),
            schema: spec.schema.clone(),
            strict: spec.strict,
        };

        let max_retries = spec
            .max_repair_retries
            .unwrap_or(self.config.max_structured_repair_retries);
        let mut attempts = Vec::with_capacity(max_retries + 1);

        for attempt_idx in 0..=max_retries {
            let completion = self
                .execute_routed(ctx.clone(), request.clone(), None, cancel.clone())
                .await?;
            let raw_text = completion.response.content.clone();
            attempts.push(completion);

            let validation_result = match extract_and_parse_json(&raw_text) {
                Ok(parsed_val) => {
                    match validate_against_schema(&compiled_schema, &spec.name, &parsed_val, &raw_text)
                    {
                        Ok(()) => {
                            let total_usage = sum_token_usage(
                                attempts.iter().map(|a| a.response.usage.clone()),
                            );
                            return Ok(ValidatedJsonResponse {
                                value: parsed_val,
                                attempts,
                                total_usage,
                            });
                        }
                        Err(err) => Err(err),
                    }
                }
                Err(msg) => Err(LlmError::StructuredOutputParse {
                    raw_output: raw_text.clone(),
                    message: msg,
                }),
            };

            let err = match validation_result {
                Ok(()) => unreachable!(),
                Err(err) => err,
            };

            if attempt_idx >= max_retries {
                return Err(err);
            }

            // Append assistant's invalid response + explicit repair feedback for the next attempt.
            request.messages.push(ChatMessage::assistant(raw_text));
            request.messages.push(ChatMessage::user(format!(
                "Your previous response did not match the required JSON schema `{}`.\nError: {err}\nReturn ONLY a valid JSON value conforming strictly to the schema:\n{}",
                spec.name, spec.schema
            )));
        }

        unreachable!("structured output loop always returns inside iteration")
    }

    fn local_inference_gate(&self) -> Arc<LocalInferenceGate> {
        Arc::clone(&self.gate)
    }

    fn iteration_usage(&self, iteration_id: IterationId) -> IterationUsageSummary {
        self.usage.iteration_summary(iteration_id)
    }

    fn message_usage(&self, message_id: MessageId) -> Option<TokenUsage> {
        self.usage.message_usage(message_id)
    }

    fn subscribe_events(&self) -> broadcast::Receiver<LlmTransparencyEvent> {
        self.event_tx.subscribe()
    }
}

/// Aborts a spawned forwarding task if the enclosing future is dropped externally.
struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}
