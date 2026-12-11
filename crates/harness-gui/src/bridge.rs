//! Decoupled UI ↔ Tokio runtime bridge.
//!
//! Architecture:
//! - A dedicated OS thread owns the multi-threaded `tokio` runtime so the `egui` render thread
//!   never blocks on SQLite, CAS filesystem I/O, LLM streaming, or verification subprocesses.
//! - UI → Backend: bounded `tokio::sync::mpsc::Sender<UiCommand>` (`try_send` only).
//! - Backend → UI State: `tokio::sync::watch::Receiver<Arc<AppSnapshot>>` (latest-state-wins,
//!   O(1) `Arc` clone, structural sharing via `Arc<[T]>`).
//! - Backend → UI Streams: lock-free `ArrayQueue<TokenDelta>` for live LLM/tool tokens and a
//!   bounded `LogRingBuffer` (`parking_lot::Mutex` with `try_lock()` on UI thread) for solver logs.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use crossbeam_queue::ArrayQueue;
use harness_core::{
    compile_and_ingest, Artifact, ArtifactId, ArtifactKind, Blake3Hash, CompileAndIngestRequest,
    ContextAssembler, CriticalityTier, Decision, Domain, Iteration, IterationId, IterationStatus,
    Message, MessageId, MessageRole, OrchestratorError, Project, ProjectId, PromptRegistry, Stage,
    Stage0IntakeOutput, Stage1PriorArtOutput, Stage2TradeoffsOutput, Stage3FeasibilityOutput,
    StageFsm, StageGateApproval, StageGateContext, StageGateOutcome, StageLlmPort, StageLlmRequest,
    StageLlmResponse, StageMcpCall, StageMcpPort, StageMcpResult, StageOrchestrator,
    StageOrchestratorConfig, Thread, ThreadId, TokenUsage, TransitionOutcome, Verification,
    VerificationStatus,
};
use harness_docs::{
    aggregate_packet_data, compare_iterations, compile_master_packet, export_iteration_bundle,
    export_packet_pdf, recompile_packet_from_cas, BundleExportOptions, CompiledPacket,
    IterationComparisonReport, MasterPacketCompileOptions, PacketAggregationOptions,
    RenderablePacket, SnapshotPolicy,
};
use harness_store::{HarnessStore, NewArtifactBytes, NewDecision, NewMessage, NewVerification};
use parking_lot::Mutex;
use serde_json::json;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::viewport::{EntityId, ViewportArtifact, ViewportPayload};

/// Capacity of the bounded UI → Backend command channel.
pub const UI_COMMAND_CAPACITY: usize = 256;
/// Capacity of the lock-free streaming token delta queue.
pub const TOKEN_DELTA_CAPACITY: usize = 4_096;
/// Maximum number of log lines retained in the bounded solver/verification ring buffer.
pub const LOG_RING_CAPACITY: usize = 10_000;

/// Optional WP3/WP5/WP6 orchestration dependencies supplied to [`RuntimeBridge::spawn_with_orchestrator`].
#[derive(Clone)]
pub struct OrchestrationPorts {
    pub llm: Arc<dyn StageLlmPort>,
    pub mcp: Arc<dyn StageMcpPort>,
    pub mcp_host: Option<Arc<dyn harness_mcp::McpHost>>,
    pub prompt_registry: PromptRegistry,
    pub orchestrator_config: StageOrchestratorConfig,
}

impl OrchestrationPorts {
    /// Convenience constructor wiring concrete WP3 [`harness_llm::LlmRouter`] and
    /// [`harness_mcp::McpHost`] handles directly into the GUI runtime bridge.
    #[must_use]
    pub fn from_wp3(
        router: Arc<dyn harness_llm::LlmRouter>,
        mcp_host: Arc<dyn harness_mcp::McpHost>,
        prompt_registry: PromptRegistry,
        orchestrator_config: StageOrchestratorConfig,
    ) -> Self {
        Self {
            llm: Arc::new(harness_llm::LlmRouterStageAdapter::new(router)),
            mcp: Arc::new(harness_mcp::McpHostStageAdapter::new(Arc::clone(&mcp_host))),
            mcp_host: Some(mcp_host),
            prompt_registry,
            orchestrator_config,
        }
    }

    /// Production desktop bootstrap registering default WP6 `cad`, `eda`, and `sw` MCP servers
    /// (preserving any explicit custom overrides) so Bottom Dock live-edit recompile works out of
    /// the box without configuring an external LLM provider first.
    pub fn default_wp6_desktop(
        workspace_root: &Path,
        custom_config_path: Option<&Path>,
    ) -> Result<Self, String> {
        let cfg = load_default_wp6_mcp_config(workspace_root, custom_config_path)
            .map_err(|e| format!("failed loading WP6 MCP config: {e}"))?;
        let supervisor: Arc<dyn harness_mcp::McpHost> = Arc::new(
            harness_mcp::McpSupervisor::new(cfg)
                .map_err(|e| format!("failed creating WP6 McpSupervisor: {e}"))?,
        );
        Ok(Self {
            llm: Arc::new(UnconfiguredPort),
            mcp: Arc::new(harness_mcp::McpHostStageAdapter::new(Arc::clone(
                &supervisor,
            ))),
            mcp_host: Some(supervisor),
            prompt_registry: PromptRegistry::bundled_v1(),
            orchestrator_config: StageOrchestratorConfig::default(),
        })
    }
}

/// Resolves the workspace/application root containing `mcp-servers/cad`, without hardcoded
/// developer home paths. Checks `VEDIX_WORKSPACE_ROOT` / `HARNESS_WORKSPACE_ROOT`, then walks
/// ancestors of `current_dir()` and `current_exe()`, falling back to `current_dir()`.
#[must_use]
pub fn resolve_workspace_root() -> PathBuf {
    for var in ["VEDIX_WORKSPACE_ROOT", "HARNESS_WORKSPACE_ROOT"] {
        if let Some(raw) = std::env::var_os(var) {
            let p = PathBuf::from(raw);
            if !p.as_os_str().is_empty() {
                return p;
            }
        }
    }

    let mut seeds = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        seeds.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            seeds.push(parent.to_path_buf());
        }
    }

    for seed in &seeds {
        for ancestor in seed.ancestors() {
            if ancestor.join("mcp-servers").join("cad").is_dir() {
                return ancestor.to_path_buf();
            }
        }
    }

    seeds
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Loads an optional TOML/JSON MCP config (explicit `custom_config_path` or `HARNESS_MCP_CONFIG`)
/// and fills in workspace-relative WP6 defaults (`cad`, `eda`, `sw`) via `McpConfig::with_wp6_servers`
/// for any server not explicitly overridden.
pub fn load_default_wp6_mcp_config(
    workspace_root: &Path,
    custom_config_path: Option<&Path>,
) -> harness_mcp::McpResult<harness_mcp::McpConfig> {
    let env_path = std::env::var_os("HARNESS_MCP_CONFIG").map(PathBuf::from);
    let effective_path = custom_config_path.or(env_path.as_deref());

    let base = if let Some(path) = effective_path {
        let raw = std::fs::read_to_string(path).map_err(|err| {
            harness_mcp::McpError::Config(format!(
                "failed reading custom MCP config `{}`: {err}",
                path.display()
            ))
        })?;
        let is_json = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        if is_json {
            harness_mcp::McpConfig::from_json_str(&raw)?
        } else {
            harness_mcp::McpConfig::from_toml_str(&raw)?
        }
    } else {
        harness_mcp::McpConfig::default()
    };

    let merged = base.with_wp6_servers(workspace_root);
    merged.validate()?;
    Ok(merged)
}

/// Dyn-object wrapper implementing [`StageLlmPort`] for `Arc<dyn StageLlmPort>`.
struct DynLlmPort(Arc<dyn StageLlmPort>);

#[async_trait::async_trait]
impl StageLlmPort for DynLlmPort {
    async fn complete_structured_json(
        &self,
        request: StageLlmRequest,
        cancel: CancellationToken,
    ) -> Result<StageLlmResponse, OrchestratorError> {
        self.0.complete_structured_json(request, cancel).await
    }
}

/// Dyn-object wrapper implementing [`StageMcpPort`] for `Arc<dyn StageMcpPort>`.
struct DynMcpPort(Arc<dyn StageMcpPort>);

#[async_trait::async_trait]
impl StageMcpPort for DynMcpPort {
    async fn call_tool(
        &self,
        call: StageMcpCall,
        cancel: CancellationToken,
    ) -> Result<StageMcpResult, OrchestratorError> {
        self.0.call_tool(call, cancel).await
    }
}

/// No-op ports used for pure-store Human Gate & Branching operations when no LLM/MCP is attached.
struct UnconfiguredPort;

#[async_trait::async_trait]
impl StageLlmPort for UnconfiguredPort {
    async fn complete_structured_json(
        &self,
        _request: StageLlmRequest,
        _cancel: CancellationToken,
    ) -> Result<StageLlmResponse, OrchestratorError> {
        Err(OrchestratorError::Llm(
            "LLM router is not configured for this session".to_owned(),
        ))
    }
}

#[async_trait::async_trait]
impl StageMcpPort for UnconfiguredPort {
    async fn call_tool(
        &self,
        call: StageMcpCall,
        _cancel: CancellationToken,
    ) -> Result<StageMcpResult, OrchestratorError> {
        Err(OrchestratorError::Mcp {
            server: call.server_name,
            tool: call.tool_name,
            message: "MCP host is not configured for this session".to_owned(),
        })
    }
}

/// Configuration for bootstrapping the background runtime and persistence layer.
#[derive(Debug, Clone)]
pub enum StoreConfig {
    /// Persistent SQLite WAL database + BLAKE3 CAS directory.
    Persistent { db_path: PathBuf, cas_root: PathBuf },
    /// In-memory SQLite database + CAS directory (useful for tests or ephemeral demo sessions).
    InMemory { cas_root: PathBuf },
}

/// Identifies a collapsible inline Transparency Block attached to a [`Message`].
///
/// TODO(WP1/WP3): Replace with a first-class `TransparencyBlockId` once WP3 persists raw LLM
/// prompt envelopes, MCP JSON-RPC frames, and tool stdout/stderr outside `Message::tool_calls_json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TransparencyBlockId {
    pub message_id: MessageId,
    pub index: usize,
}

/// Category of an inline Transparency Block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransparencyKind {
    RawPrompt,
    McpJsonRpc,
    ToolStdout,
}

impl TransparencyKind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::RawPrompt => "LLM Prompt",
            Self::McpJsonRpc => "MCP JSON-RPC",
            Self::ToolStdout => "Tool stdout",
        }
    }
}

/// Lightweight header rendered inline on a message before the user expands the raw payload.
#[derive(Debug, Clone)]
pub struct TransparencyBlockHeader {
    pub id: TransparencyBlockId,
    pub kind: TransparencyKind,
    pub title: String,
    pub byte_len: usize,
}

/// Lazy-loaded raw transparency payload stored in `AppSnapshot::transparency_cache`.
#[derive(Debug, Clone)]
pub struct TransparencyPayload {
    pub id: TransparencyBlockId,
    pub kind: TransparencyKind,
    pub body: Arc<str>,
}

/// Commands dispatched from the `egui` UI thread to the background `tokio` runtime via `try_send`.
#[derive(Debug, Clone)]
pub enum UiCommand {
    // Navigation
    SelectProject(ProjectId),
    CreateProject {
        name: String,
        description: String,
    },
    SelectIteration(IterationId),
    BranchIteration {
        from_iteration: IterationId,
        from_stage: Stage,
        version_tag: String,
    },
    SelectStage(Stage),
    SelectThread(ThreadId),

    // Active Thread chat
    SendUserMessage {
        thread_id: ThreadId,
        content: String,
    },
    CancelActiveGeneration(ThreadId),

    // Stage Gate Bar & WP5 Stage 0–3 Orchestration
    RunStagePipeline {
        iteration_id: IterationId,
        stage: Stage,
        prompt_input: Option<String>,
    },
    SubmitStageGateApproval {
        iteration_id: IterationId,
        approval: StageGateApproval,
        branch_version_tag: Option<String>,
    },
    ApproveAndAdvance {
        iteration_id: IterationId,
        stage: Stage,
    },
    RequestRevision {
        iteration_id: IterationId,
        stage: Stage,
        rationale: String,
    },

    // Power-user transparency (lazy load on expand)
    FetchTransparencyPayload(TransparencyBlockId),

    // Bottom Dock: Parametric Source & Verification
    SelectSourceArtifact(ArtifactId),
    RecompileAndVerify {
        iteration_id: IterationId,
        artifact_id: Option<ArtifactId>,
        logical_name: String,
        file_path: String,
        domain: Domain,
        kind: ArtifactKind,
        updated_source: String,
    },
    CancelVerification(IterationId),

    // Viewport interaction
    SelectViewportArtifact(ArtifactId),
    ViewportEntitySelected(EntityId),

    // WP8 Master Packet preview / export / comparison
    CompileMasterPacket {
        iteration_id: IterationId,
    },
    ExportPacketPdf {
        iteration_id: IterationId,
        dest_path: PathBuf,
    },
    ExportReproducibleBundle {
        iteration_id: IterationId,
        dest_path: PathBuf,
    },
    CompareIterations {
        base_iteration_id: IterationId,
        target_iteration_id: IterationId,
    },
    ClearIterationComparison,

    /// Requests a graceful, bounded backend shutdown (MCP process trees + Tokio runtime).
    Shutdown,
}

/// Precomputed Stage Gate Bar state derived off-thread using [`StageFsm::validate_advance`].
#[derive(Debug, Clone)]
pub struct StageGateState {
    pub stage: Stage,
    pub iteration_status: IterationStatus,
    pub can_advance: bool,
    pub next_stage: Option<Stage>,
    pub blocking_reason: Option<String>,
    pub active_decision_count: usize,
    pub unwaived_failures: usize,
}

impl Default for StageGateState {
    fn default() -> Self {
        Self {
            stage: Stage::Intake,
            iteration_status: IterationStatus::InProgress,
            can_advance: false,
            next_stage: Some(Stage::PriorArt),
            blocking_reason: Some("No active iteration selected".to_owned()),
            active_decision_count: 0,
            unwaived_failures: 0,
        }
    }
}

/// View projection of a single message inside `ActiveThread`, paired with transparency headers.
#[derive(Debug, Clone)]
pub struct ThreadMessageView {
    pub message: Message,
    pub transparency_blocks: Arc<[TransparencyBlockHeader]>,
}

/// Active thread snapshot for the Center-Left pane.
#[derive(Debug, Clone)]
pub struct ThreadSnapshot {
    pub thread: Thread,
    pub messages: Arc<[ThreadMessageView]>,
    pub is_generating: bool,
}

/// Parametric source code view for the Bottom Dock editor.
#[derive(Debug, Clone)]
pub struct ParametricSourceSnapshot {
    pub artifact_id: ArtifactId,
    pub blake3_hash: Blake3Hash,
    pub logical_name: String,
    pub file_path: String,
    pub domain: Domain,
    pub kind: ArtifactKind,
    pub content: Arc<str>,
    pub is_compiling: bool,
}

/// Health status of a connected local MCP tool server.
///
/// TODO(WP3): Populate live status from `harness-mcp` supervisor once WP3 lands.
#[derive(Debug, Clone)]
pub struct McpServerHealth {
    pub name: Arc<str>,
    pub healthy: bool,
    pub latency_ms: Option<u32>,
    pub detail: Arc<str>,
}

/// System & LLM telemetry rendered in the Bottom Dock Telemetry tab.
///
/// TODO(WP1/WP3): Replace placeholder CPU/RAM/MCP probes with `harness-mcp` health feeds and an
/// aggregated `HarnessStore::iteration_token_usage(iteration_id)` query.
#[derive(Debug, Clone)]
pub struct TelemetrySnapshot {
    pub active_model: Arc<str>,
    pub iteration_tokens: TokenUsage,
    pub cpu_usage_pct: f32,
    pub ram_used_mb: f32,
    pub mcp_servers: Arc<[McpServerHealth]>,
}

impl Default for TelemetrySnapshot {
    fn default() -> Self {
        Self {
            active_model: Arc::from("unconfigured (WP3)"),
            iteration_tokens: TokenUsage {
                prompt_tokens: 0,
                completion_tokens: 0,
                total_tokens: 0,
                cost_usd: Some(0.0),
            },
            cpu_usage_pct: 0.0,
            ram_used_mb: 0.0,
            mcp_servers: Arc::from([]),
        }
    }
}

/// Decoded Stage 0–3 structured outputs projected off-thread from BLAKE3 CAS for GUI gate cards.
#[derive(Debug, Clone, Default)]
pub struct StageCardsSnapshot {
    pub stage0_hash: Option<String>,
    pub stage0_intake: Option<Arc<Stage0IntakeOutput>>,
    pub stage1_hash: Option<String>,
    pub stage1_prior_art: Option<Arc<Stage1PriorArtOutput>>,
    pub stage2_hash: Option<String>,
    pub stage2_tradeoffs: Option<Arc<Stage2TradeoffsOutput>>,
    pub stage3_hash: Option<String>,
    pub stage3_feasibility: Option<Arc<Stage3FeasibilityOutput>>,
}

/// Preview metadata for the compiled Master Packet.
#[derive(Debug, Clone)]
pub struct PacketPreviewSnapshot {
    pub artifact_id: ArtifactId,
    pub blake3_hash: Blake3Hash,
    pub page_count: usize,
    pub page_sizes_pt: Arc<[[f32; 2]]>,
    pub warnings: Arc<[String]>,
    pub is_compiling: bool,
}

/// Immutable, structurally shared UI state snapshot published via `watch::Sender<Arc<AppSnapshot>>`.
#[derive(Debug, Clone)]
pub struct AppSnapshot {
    pub revision: u64,
    pub status_banner: Option<Arc<str>>,
    pub orchestrator_configured: bool,
    pub is_stage_running: bool,

    // Left Rail
    pub projects: Arc<[Project]>,
    pub active_project_id: Option<ProjectId>,
    pub iterations: Arc<[Iteration]>,
    pub active_iteration_id: Option<IterationId>,
    pub selected_stage: Stage,
    pub threads: Arc<[Thread]>,
    pub active_thread_id: Option<ThreadId>,
    pub active_decisions: Arc<[Decision]>,

    // Center-Left
    pub active_thread: Option<Arc<ThreadSnapshot>>,
    pub stage_cards: StageCardsSnapshot,
    pub transparency_cache: Arc<HashMap<TransparencyBlockId, Arc<TransparencyPayload>>>,
    pub stage_gate: StageGateState,

    // Center-Right (WP4 input)
    pub artifacts: Arc<[Artifact]>,
    pub verifications: Arc<[Verification]>,
    pub active_viewport_artifact: Option<Arc<ViewportArtifact>>,

    // Bottom Dock
    pub active_source: Option<Arc<ParametricSourceSnapshot>>,
    pub telemetry: TelemetrySnapshot,

    // WP8 Master Packet preview / export / iteration comparison
    pub packet_preview: Option<Arc<PacketPreviewSnapshot>>,
    pub is_packet_compiling: bool,
    pub last_export_notice: Option<Arc<str>>,
    pub iteration_comparison: Option<Arc<IterationComparisonReport>>,
}

impl Default for AppSnapshot {
    fn default() -> Self {
        Self {
            revision: 0,
            status_banner: None,
            orchestrator_configured: false,
            is_stage_running: false,
            projects: Arc::from([]),
            active_project_id: None,
            iterations: Arc::from([]),
            active_iteration_id: None,
            selected_stage: Stage::Intake,
            threads: Arc::from([]),
            active_thread_id: None,
            active_decisions: Arc::from([]),
            active_thread: None,
            stage_cards: StageCardsSnapshot::default(),
            transparency_cache: Arc::new(HashMap::new()),
            stage_gate: StageGateState::default(),
            artifacts: Arc::from([]),
            verifications: Arc::from([]),
            active_viewport_artifact: None,
            active_source: None,
            telemetry: TelemetrySnapshot::default(),
            packet_preview: None,
            is_packet_compiling: false,
            last_export_notice: None,
            iteration_comparison: None,
        }
    }
}

/// Incremental token or tool-stdout chunk streamed lock-free from the background runtime.
#[derive(Debug, Clone)]
pub struct TokenDelta {
    pub thread_id: ThreadId,
    pub message_id: MessageId,
    pub chunk: String,
    pub is_final: bool,
}

/// Severity level for verification/solver log entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// Single structured verification/solver log line with a monotonic sequence number.
#[derive(Debug, Clone)]
pub struct LogEntry {
    pub seq: u64,
    pub timestamp: DateTime<Utc>,
    pub level: LogLevel,
    pub source: Arc<str>,
    pub message: String,
}

/// Bounded FIFO ring buffer for high-frequency verification/solver logs.
///
/// The UI thread **only** accesses this via [`Self::try_copy_since`], which uses `try_lock()`
/// so a busy solver can never stall a render frame.
pub struct LogRingBuffer {
    capacity: usize,
    next_seq: AtomicU64,
    entries: Mutex<VecDeque<LogEntry>>,
}

impl LogRingBuffer {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            next_seq: AtomicU64::new(1),
            entries: Mutex::new(VecDeque::with_capacity(capacity.min(1024))),
        }
    }

    /// Appends a log line from the background runtime, evicting the oldest entry if full.
    pub fn push(&self, level: LogLevel, source: impl Into<Arc<str>>, message: impl Into<String>) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let entry = LogEntry {
            seq,
            timestamp: Utc::now(),
            level,
            source: source.into(),
            message: message.into(),
        };
        let mut guard = self.entries.lock();
        if guard.len() >= self.capacity {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    /// Non-blocking UI-thread read: copies up to `max_items` entries with `seq > after_seq`.
    ///
    /// Returns `None` if the lock is currently contended so the UI thread simply retries next frame.
    #[must_use]
    pub fn try_copy_since(&self, after_seq: u64, max_items: usize) -> Option<Vec<LogEntry>> {
        let guard = self.entries.try_lock()?;
        if match guard.back() {
            Some(last) => last.seq <= after_seq,
            None => true,
        } {
            return Some(Vec::new());
        }
        let mut out = Vec::with_capacity(max_items.min(guard.len()));
        for entry in guard.iter() {
            if entry.seq > after_seq {
                out.push(entry.clone());
                if out.len() >= max_items {
                    break;
                }
            }
        }
        Some(out)
    }

    /// Clears all buffered log entries.
    pub fn clear(&self) {
        if let Some(mut guard) = self.entries.try_lock() {
            guard.clear();
        }
    }
}

/// High-frequency streaming buffers shared between the background runtime and the UI thread.
pub struct StreamBuffers {
    pub token_deltas: ArrayQueue<TokenDelta>,
    pub verification_logs: LogRingBuffer,
}

impl Default for StreamBuffers {
    fn default() -> Self {
        Self {
            token_deltas: ArrayQueue::new(TOKEN_DELTA_CAPACITY),
            verification_logs: LogRingBuffer::new(LOG_RING_CAPACITY),
        }
    }
}

/// UI-side handle to the dedicated background `tokio` runtime thread.
pub struct RuntimeBridge {
    cmd_tx: Option<mpsc::Sender<UiCommand>>,
    snapshot_rx: watch::Receiver<Arc<AppSnapshot>>,
    streams: Arc<StreamBuffers>,
    root_cancel: CancellationToken,
    runtime_thread: Mutex<Option<JoinHandle<()>>>,
    shutdown_requested: AtomicBool,
}

impl RuntimeBridge {
    /// Spawns a dedicated OS thread hosting a `tokio` runtime and opens `HarnessStore` off-thread.
    #[must_use]
    pub fn spawn(store_config: StoreConfig, egui_ctx: egui::Context) -> Self {
        Self::spawn_inner(store_config, None, egui_ctx)
    }

    /// Spawns the background runtime wired with WP3/WP5 LLM & MCP orchestration ports.
    #[must_use]
    pub fn spawn_with_orchestrator(
        store_config: StoreConfig,
        ports: OrchestrationPorts,
        egui_ctx: egui::Context,
    ) -> Self {
        Self::spawn_inner(store_config, Some(ports), egui_ctx)
    }

    #[must_use]
    fn spawn_inner(
        store_config: StoreConfig,
        ports: Option<OrchestrationPorts>,
        egui_ctx: egui::Context,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<UiCommand>(UI_COMMAND_CAPACITY);
        let initial_snapshot = Arc::new(AppSnapshot::default());
        let (snapshot_tx, snapshot_rx) = watch::channel(initial_snapshot);
        let streams = Arc::new(StreamBuffers::default());
        let streams_bg = Arc::clone(&streams);
        let root_cancel = CancellationToken::new();
        let root_cancel_bg = root_cancel.clone();

        let thread_handle = std::thread::Builder::new()
            .name("harness-tokio-rt".to_owned())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .thread_name("harness-worker")
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        streams_bg.verification_logs.push(
                            LogLevel::Error,
                            "runtime",
                            format!("failed to build tokio runtime: {err}"),
                        );
                        egui_ctx.request_repaint();
                        return;
                    }
                };

                rt.block_on(async move {
                    run_backend_loop(
                        store_config,
                        ports,
                        cmd_rx,
                        snapshot_tx,
                        streams_bg,
                        egui_ctx,
                        root_cancel_bg,
                    )
                    .await;
                });

                // `shutdown_timeout` is bounded, unlike `Runtime::drop`, so stray
                // `spawn_blocking` work (SQLite, subprocess reaping) cannot hang process exit.
                rt.shutdown_timeout(Duration::from_secs(1));
            })
            .ok();

        Self {
            cmd_tx: Some(cmd_tx),
            snapshot_rx,
            streams,
            root_cancel,
            runtime_thread: Mutex::new(thread_handle),
            shutdown_requested: AtomicBool::new(false),
        }
    }

    /// Sends a [`UiCommand`] to the background runtime without ever blocking the UI thread.
    pub fn send(&self, cmd: UiCommand) -> bool {
        let Some(tx) = &self.cmd_tx else {
            return false;
        };
        match tx.try_send(cmd) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.streams.verification_logs.push(
                    LogLevel::Warn,
                    "bridge",
                    "UI command queue full; command dropped to preserve frame rate",
                );
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// Checks whether a newer [`AppSnapshot`] is available and returns an O(1) `Arc` clone if so.
    #[must_use]
    pub fn poll_snapshot(&mut self) -> Option<Arc<AppSnapshot>> {
        if self.snapshot_rx.has_changed().unwrap_or(false) {
            Some(self.snapshot_rx.borrow_and_update().clone())
        } else {
            None
        }
    }

    /// Returns the latest available [`AppSnapshot`] without blocking.
    #[must_use]
    pub fn current_snapshot(&self) -> Arc<AppSnapshot> {
        self.snapshot_rx.borrow().clone()
    }

    /// Shared handle to the streaming token queue and bounded verification log ring buffer.
    #[must_use]
    pub fn streams(&self) -> &Arc<StreamBuffers> {
        &self.streams
    }

    /// Non-blocking shutdown signal: cancels the root token, asks `run_backend_loop` to exit,
    /// and is safe to call repeatedly from the UI thread or `Drop`.
    pub fn request_shutdown(&self) {
        if self.shutdown_requested.swap(true, Ordering::SeqCst) {
            return;
        }
        self.root_cancel.cancel();
        self.send(UiCommand::Shutdown);
    }

    /// Idempotent, bounded shutdown that signals the backend and joins the `harness-tokio-rt`
    /// thread once it finishes. The wait is capped so a wedged backend can never hang process exit.
    pub fn shutdown(&self) {
        self.request_shutdown();

        let Some(handle) = self.runtime_thread.lock().take() else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !handle.is_finished() {
            if Instant::now() >= deadline {
                tracing::warn!(
                    "harness-tokio-rt did not stop within 3s; detaching runtime thread"
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if handle.join().is_err() {
            tracing::warn!("harness-tokio-rt panicked during shutdown");
        }
    }
}

impl Drop for RuntimeBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Internal mutable state owned exclusively by the background `tokio` runtime task.
struct BackendState {
    store: Arc<HarnessStore>,
    orchestrator: Option<Arc<StageOrchestrator<HarnessStore, DynLlmPort, DynMcpPort>>>,
    gate_orchestrator: StageOrchestrator<HarnessStore, UnconfiguredPort, UnconfiguredPort>,
    mcp_host: Option<Arc<dyn harness_mcp::McpHost>>,
    mcp_health: Vec<McpServerHealth>,
    active_cancel: Option<CancellationToken>,
    is_stage_running: bool,
    revision: u64,
    viewport_revision: u64,
    active_project_id: Option<ProjectId>,
    active_iteration_id: Option<IterationId>,
    selected_stage: Stage,
    active_thread_id: Option<ThreadId>,
    active_source_artifact_id: Option<ArtifactId>,
    active_viewport_artifact_id: Option<ArtifactId>,
    cached_source: Option<(ArtifactId, Blake3Hash, Arc<ParametricSourceSnapshot>)>,
    cached_viewport: Option<(ArtifactId, Blake3Hash, Arc<ViewportArtifact>)>,
    cached_stage_cards: StageCardsSnapshot,
    transparency_cache: HashMap<TransparencyBlockId, Arc<TransparencyPayload>>,
    status_banner: Option<Arc<str>>,
    cached_compiled_packet: Option<CompiledPacket>,
    cached_packet_renderable: Option<(ArtifactId, Blake3Hash, Arc<RenderablePacket>)>,
    packet_preview: Option<Arc<PacketPreviewSnapshot>>,
    packet_compiled_iteration: Option<IterationId>,
    is_packet_compiling: bool,
    last_export_notice: Option<Arc<str>>,
    iteration_comparison: Option<Arc<IterationComparisonReport>>,
}

struct PacketCompileOutcome {
    iteration_id: IterationId,
    compiled: CompiledPacket,
}

async fn run_backend_loop(
    config: StoreConfig,
    ports: Option<OrchestrationPorts>,
    mut cmd_rx: mpsc::Receiver<UiCommand>,
    snapshot_tx: watch::Sender<Arc<AppSnapshot>>,
    streams: Arc<StreamBuffers>,
    egui_ctx: egui::Context,
    root_cancel: CancellationToken,
) {
    streams.verification_logs.push(
        LogLevel::Info,
        "runtime",
        "Initializing HarnessStore on background Tokio runtime...",
    );
    egui_ctx.request_repaint();

    let store_result = match config {
        StoreConfig::Persistent { db_path, cas_root } => {
            HarnessStore::open(db_path, cas_root).await
        }
        StoreConfig::InMemory { cas_root } => HarnessStore::open_in_memory(cas_root).await,
    };

    let store = match store_result {
        Ok(store) => Arc::new(store),
        Err(err) => {
            streams.verification_logs.push(
                LogLevel::Error,
                "store",
                format!("Failed to open HarnessStore: {err}"),
            );
            let snap = AppSnapshot {
                revision: 1,
                status_banner: Some(Arc::from(format!("Store error: {err}"))),
                ..AppSnapshot::default()
            };
            let _ = snapshot_tx.send(Arc::new(snap));
            egui_ctx.request_repaint();
            return;
        }
    };

    let mcp_host = ports.as_ref().and_then(|p| p.mcp_host.clone());
    let orchestrator = ports.map(|p| {
        Arc::new(StageOrchestrator::with_config(
            Arc::clone(&store),
            Arc::new(DynLlmPort(p.llm)),
            Arc::new(DynMcpPort(p.mcp)),
            ContextAssembler::new(p.prompt_registry),
            p.orchestrator_config,
        ))
    });

    let gate_orchestrator = StageOrchestrator::new(
        Arc::clone(&store),
        Arc::new(UnconfiguredPort),
        Arc::new(UnconfiguredPort),
        ContextAssembler::new(PromptRegistry::bundled_v1()),
    );

    let mut state = BackendState {
        store,
        orchestrator,
        gate_orchestrator,
        mcp_host,
        mcp_health: Vec::new(),
        active_cancel: None,
        is_stage_running: false,
        revision: 0,
        viewport_revision: 0,
        active_project_id: None,
        active_iteration_id: None,
        selected_stage: Stage::Intake,
        active_thread_id: None,
        active_source_artifact_id: None,
        active_viewport_artifact_id: None,
        cached_source: None,
        cached_viewport: None,
        cached_stage_cards: StageCardsSnapshot::default(),
        transparency_cache: HashMap::new(),
        status_banner: None,
        cached_compiled_packet: None,
        cached_packet_renderable: None,
        packet_preview: None,
        packet_compiled_iteration: None,
        is_packet_compiling: false,
        last_export_notice: None,
        iteration_comparison: None,
    };

    if let Err(err) = bootstrap_initial_workspace(&mut state, &streams).await {
        streams.verification_logs.push(
            LogLevel::Error,
            "bootstrap",
            format!("Failed to bootstrap workspace: {err}"),
        );
    }

    if let Some(host) = state.mcp_host.clone() {
        let snapshots = match host.start_all().await {
            Ok(snaps) => {
                streams.verification_logs.push(
                    LogLevel::Info,
                    "mcp",
                    format!("Started {} WP6 MCP server(s).", snaps.len()),
                );
                snaps
            }
            Err(err) => {
                streams.verification_logs.push(
                    LogLevel::Warn,
                    "mcp",
                    format!("Partial MCP startup warning: {err}"),
                );
                host.health_check_all().await
            }
        };
        state.mcp_health = snapshots
            .into_iter()
            .map(|s| McpServerHealth {
                name: Arc::from(s.server_name),
                healthy: s.healthy,
                latency_ms: s.latency_ms,
                detail: Arc::from(s.detail),
            })
            .collect();
    }

    let (stage_done_tx, mut stage_done_rx) = mpsc::channel::<Result<(Stage, String), String>>(16);
    let (packet_done_tx, mut packet_done_rx) =
        mpsc::channel::<Result<PacketCompileOutcome, String>>(4);

    publish_snapshot(&mut state, &snapshot_tx, &streams, &egui_ctx).await;

    loop {
        tokio::select! {
            _ = root_cancel.cancelled() => break,
            maybe_cmd = cmd_rx.recv() => {
                let Some(first_cmd) = maybe_cmd else {
                    break;
                };
                if matches!(first_cmd, UiCommand::Shutdown) {
                    break;
                }
                let dirty = tokio::select! {
                    _ = root_cancel.cancelled() => None,
                    dirty = handle_command(
                        &mut state,
                        first_cmd,
                        &stage_done_tx,
                        &packet_done_tx,
                        &streams,
                        &egui_ctx,
                        &root_cancel,
                    ) => Some(dirty),
                };
                let Some(mut dirty) = dirty else {
                    break;
                };
                let mut shutdown_requested = false;
                // Coalesce burst commands before rebuilding and publishing AppSnapshot.
                while let Ok(next_cmd) = cmd_rx.try_recv() {
                    if matches!(next_cmd, UiCommand::Shutdown) {
                        shutdown_requested = true;
                        break;
                    }
                    let next_dirty = tokio::select! {
                        _ = root_cancel.cancelled() => None,
                        dirty = handle_command(
                            &mut state,
                            next_cmd,
                            &stage_done_tx,
                            &packet_done_tx,
                            &streams,
                            &egui_ctx,
                            &root_cancel,
                        ) => Some(dirty),
                    };
                    let Some(next_dirty) = next_dirty else {
                        shutdown_requested = true;
                        break;
                    };
                    if next_dirty {
                        dirty = true;
                    }
                }
                if shutdown_requested {
                    break;
                }
                if dirty {
                    publish_snapshot(&mut state, &snapshot_tx, &streams, &egui_ctx).await;
                }
            }
            Some(stage_outcome) = stage_done_rx.recv() => {
                state.is_stage_running = false;
                state.active_cancel = None;
                match stage_outcome {
                    Ok((stage, summary)) => {
                        streams.verification_logs.push(
                            LogLevel::Info,
                            "orchestrator",
                            format!("Completed {}: {summary}", stage.title()),
                        );
                    }
                    Err(err_msg) => {
                        state.status_banner = Some(Arc::from(err_msg.clone()));
                        streams.verification_logs.push(
                            LogLevel::Error,
                            "orchestrator",
                            err_msg,
                        );
                    }
                }
                publish_snapshot(&mut state, &snapshot_tx, &streams, &egui_ctx).await;
            }
            Some(packet_outcome) = packet_done_rx.recv() => {
                state.is_packet_compiling = false;
                match packet_outcome {
                    Ok(outcome) => {
                        let PacketCompileOutcome { iteration_id, compiled } = outcome;
                        let pdf_artifact = compiled.packet_pdf_artifact.clone();
                        let pages = compiled.page_count;
                        cache_compiled_packet(&mut state, iteration_id, compiled, pdf_artifact);
                        state.status_banner = Some(Arc::from(format!(
                            "Master packet compiled ({pages} page(s))."
                        )));
                        streams.verification_logs.push(
                            LogLevel::Info,
                            "wp8",
                            format!("Compiled Master Engineering Packet ({pages} page(s))."),
                        );
                    }
                    Err(err_msg) => {
                        state.status_banner = Some(Arc::from(err_msg.clone()));
                        streams.verification_logs.push(LogLevel::Error, "wp8", err_msg);
                    }
                }
                publish_snapshot(&mut state, &snapshot_tx, &streams, &egui_ctx).await;
            }
        }
    }

    if let Some(cancel) = state.active_cancel.take() {
        cancel.cancel();
    }
    if let Some(host) = state.mcp_host.take() {
        match tokio::time::timeout(Duration::from_secs(2), host.shutdown_all()).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "MCP shutdown completed with errors");
            }
            Err(_) => {
                tracing::warn!("MCP shutdown timed out after 2s");
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), state.store.close()).await;
}

/// Ensures at least one project, root iteration, and Stage 0 thread exist so the workbench opens
/// directly into a usable state.
async fn bootstrap_initial_workspace(
    state: &mut BackendState,
    streams: &StreamBuffers,
) -> harness_store::StoreResult<()> {
    let projects = state.store.list_projects().await?;
    let (project, iteration_id) = if let Some(existing) = projects.into_iter().next() {
        let iter_id = existing.active_iteration_id;
        (existing, iter_id)
    } else {
        let (proj, iter) = state
            .store
            .create_project_with_root_iteration(
                "Default Engineering Project",
                "Local human-gated engineering harness workspace",
                "v1.0",
            )
            .await?;

        let thread = state
            .store
            .create_thread(iter.id, Stage::Intake, Domain::System, "Stage 0 Intake")
            .await?;

        let _ = state
            .store
            .append_message(NewMessage {
                thread_id: thread.id,
                role: MessageRole::System,
                content: "Welcome to the Engineering Harness. Define requirements in Stage 0, commit a gate decision, and advance sequentially through Stages 0–6."
                    .to_owned(),
                model_id: None,
                token_usage: None,
                tool_calls_json: Some(json!([
                    {
                        "kind": "raw_prompt",
                        "title": "System Harness Bootstrap Prompt",
                        "body": "You are operating inside a 7-stage human-gated engineering harness. All artifacts are immutable in BLAKE3 CAS."
                    }
                ])),
            })
            .await?;

        let _ = state
            .store
            .store_artifact_bytes(NewArtifactBytes {
                iteration_id: iter.id,
                stage: Stage::Intake,
                domain: Domain::Mechanical,
                kind: ArtifactKind::CadScript,
                logical_name: "enclosure_param.py".to_owned(),
                file_path: "mechanical/enclosure_param.py".to_owned(),
                bytes: b"# Parametric CAD source (CadQuery / build123d)\nWALL_MM = 2.4\nWIDTH_MM = 120.0\nHEIGHT_MM = 45.0\n".to_vec(),
                mime_type: Some("text/x-python".to_owned()),
                metadata_json: json!({"language": "python"}),
            })
            .await?;

        streams.verification_logs.push(
            LogLevel::Info,
            "bootstrap",
            "Created initial project `Default Engineering Project` (v1.0)",
        );
        (proj, Some(iter.id))
    };

    state.active_project_id = Some(project.id);
    if let Some(iter_id) = iteration_id {
        select_iteration_internal(state, iter_id).await?;
    } else if let Some(first_iter) = state
        .store
        .list_iterations_for_project(project.id)
        .await?
        .into_iter()
        .next()
    {
        select_iteration_internal(state, first_iter.id).await?;
    }

    Ok(())
}

async fn select_iteration_internal(
    state: &mut BackendState,
    iteration_id: IterationId,
) -> harness_store::StoreResult<()> {
    let iter = state.store.get_iteration(iteration_id).await?;
    state.active_iteration_id = Some(iter.id);
    state.selected_stage = iter.current_stage;
    state.transparency_cache.clear();
    state.cached_compiled_packet = None;
    state.cached_packet_renderable = None;
    state.packet_preview = None;
    state.packet_compiled_iteration = None;
    state.is_packet_compiling = false;
    state.last_export_notice = None;
    state.iteration_comparison = None;
    state.cached_viewport = None;

    let threads = state
        .store
        .list_threads_for_iteration(iter.id, Some(iter.current_stage))
        .await?;
    state.active_thread_id = threads.first().map(|t| t.id);

    let artifacts = state
        .store
        .list_artifacts_for_iteration(iter.id, None)
        .await?;
    state.active_source_artifact_id = artifacts
        .iter()
        .rev()
        .find(|a| is_editable_source_kind(&a.kind))
        .map(|a| a.id);
    state.active_viewport_artifact_id = artifacts
        .iter()
        .rev()
        .find(|a| crate::viewport::ViewportKind::from_artifact_kind(&a.kind).is_some())
        .map(|a| a.id);

    Ok(())
}

/// Handles a single [`UiCommand`], returning `true` if `AppSnapshot` should be republished.
async fn handle_command(
    state: &mut BackendState,
    cmd: UiCommand,
    stage_done_tx: &mpsc::Sender<Result<(Stage, String), String>>,
    packet_done_tx: &mpsc::Sender<Result<PacketCompileOutcome, String>>,
    streams: &StreamBuffers,
    egui_ctx: &egui::Context,
    root_cancel: &CancellationToken,
) -> bool {
    let had_banner = state.status_banner.take().is_some();

    match cmd {
        UiCommand::SelectProject(project_id) => {
            match state.store.get_project(project_id).await {
                Ok(proj) => {
                    state.active_project_id = Some(proj.id);
                    state.transparency_cache.clear();
                    if let Some(iter_id) = proj.active_iteration_id {
                        let _ = select_iteration_internal(state, iter_id).await;
                    } else if let Ok(iters) = state.store.list_iterations_for_project(proj.id).await
                    {
                        if let Some(first) = iters.first() {
                            let _ = select_iteration_internal(state, first.id).await;
                        } else {
                            state.active_iteration_id = None;
                            state.active_thread_id = None;
                            state.active_source_artifact_id = None;
                            state.active_viewport_artifact_id = None;
                        }
                    }
                }
                Err(err) => {
                    state.status_banner = Some(Arc::from(format!("SelectProject failed: {err}")));
                }
            }
            true
        }
        UiCommand::CreateProject { name, description } => {
            match state
                .store
                .create_project_with_root_iteration(name, description, "v1.0")
                .await
            {
                Ok((proj, iter)) => {
                    let _ = state
                        .store
                        .create_thread(iter.id, Stage::Intake, Domain::System, "Stage 0 Intake")
                        .await;
                    state.active_project_id = Some(proj.id);
                    let _ = select_iteration_internal(state, iter.id).await;
                }
                Err(err) => {
                    state.status_banner = Some(Arc::from(format!("CreateProject failed: {err}")));
                }
            }
            true
        }
        UiCommand::SelectIteration(iteration_id) => {
            if let Err(err) = select_iteration_internal(state, iteration_id).await {
                state.status_banner = Some(Arc::from(format!("SelectIteration failed: {err}")));
            }
            true
        }
        UiCommand::BranchIteration {
            from_iteration,
            from_stage,
            version_tag,
        } => {
            match state
                .store
                .branch_iteration(from_iteration, from_stage, version_tag)
                .await
            {
                Ok(child) => {
                    let _ = state
                        .store
                        .create_thread(
                            child.id,
                            from_stage,
                            Domain::System,
                            format!("{} — {}", child.version_tag, from_stage.title()),
                        )
                        .await;
                    let _ = select_iteration_internal(state, child.id).await;
                    streams.verification_logs.push(
                        LogLevel::Info,
                        "fsm",
                        format!(
                            "Branched iteration `{}` at {}",
                            child.version_tag,
                            from_stage.title()
                        ),
                    );
                }
                Err(err) => {
                    state.status_banner = Some(Arc::from(format!("Branch failed: {err}")));
                    streams.verification_logs.push(
                        LogLevel::Error,
                        "fsm",
                        format!("Branch failed: {err}"),
                    );
                }
            }
            true
        }
        UiCommand::SelectStage(stage) => {
            state.selected_stage = stage;
            if let Some(iter_id) = state.active_iteration_id {
                if let Ok(threads) = state
                    .store
                    .list_threads_for_iteration(iter_id, Some(stage))
                    .await
                {
                    if let Some(first) = threads.first() {
                        state.active_thread_id = Some(first.id);
                    } else if let Ok(created) = state
                        .store
                        .create_thread(iter_id, stage, Domain::System, stage.title())
                        .await
                    {
                        state.active_thread_id = Some(created.id);
                    }
                }
            }
            true
        }
        UiCommand::SelectThread(thread_id) => {
            if let Ok(thread) = state.store.get_thread(thread_id).await {
                state.selected_stage = thread.stage;
                state.active_thread_id = Some(thread.id);
                return true;
            }
            had_banner
        }
        UiCommand::SendUserMessage { thread_id, content } => {
            let trimmed = content.trim();
            if trimmed.is_empty() {
                return had_banner;
            }
            match state
                .store
                .append_message(NewMessage {
                    thread_id,
                    role: MessageRole::User,
                    content: trimmed.to_owned(),
                    model_id: None,
                    token_usage: None,
                    tool_calls_json: None,
                })
                .await
            {
                Ok(_) => {
                    // TODO(WP3): Route user prompt to `harness-llm` streaming orchestrator and
                    // push real token chunks into `streams.token_deltas`.
                    let stub_msg_id = MessageId::new();
                    let _ = streams.token_deltas.push(TokenDelta {
                        thread_id,
                        message_id: stub_msg_id,
                        chunk: "Queued for WP3 LLM orchestrator (stub response persisted)."
                            .to_owned(),
                        is_final: true,
                    });
                    egui_ctx.request_repaint();
                }
                Err(err) => {
                    state.status_banner = Some(Arc::from(format!("Send message failed: {err}")));
                }
            }
            true
        }
        UiCommand::CancelActiveGeneration(thread_id) => {
            if let Some(cancel) = state.active_cancel.take() {
                cancel.cancel();
                state.is_stage_running = false;
            }
            streams.verification_logs.push(
                LogLevel::Info,
                "llm",
                format!("Cancel requested for thread {thread_id}"),
            );
            egui_ctx.request_repaint();
            true
        }
        UiCommand::RunStagePipeline {
            iteration_id,
            stage,
            prompt_input,
        } => {
            let Some(orch) = state.orchestrator.clone() else {
                state.status_banner = Some(Arc::from(
                    "LLM/MCP orchestrator is not configured for this session.",
                ));
                return true;
            };
            if state.is_stage_running {
                state.status_banner =
                    Some(Arc::from("A stage pipeline run is already in progress."));
                return true;
            }

            let thread_id = if let Some(tid) = state.active_thread_id {
                tid
            } else {
                match state
                    .store
                    .list_threads_for_iteration(iteration_id, Some(stage))
                    .await
                {
                    Ok(threads) if !threads.is_empty() => threads[0].id,
                    _ => match state
                        .store
                        .create_thread(iteration_id, stage, Domain::System, stage.title())
                        .await
                    {
                        Ok(t) => {
                            state.active_thread_id = Some(t.id);
                            t.id
                        }
                        Err(err) => {
                            state.status_banner =
                                Some(Arc::from(format!("Failed to create stage thread: {err}")));
                            return true;
                        }
                    },
                }
            };

            let cancel = root_cancel.child_token();
            state.active_cancel = Some(cancel.clone());
            state.is_stage_running = true;

            streams.verification_logs.push(
                LogLevel::Info,
                "orchestrator",
                format!(
                    "Starting {} pipeline on iteration {iteration_id}",
                    stage.title()
                ),
            );

            let done_tx = stage_done_tx.clone();
            let store_ref = Arc::clone(&state.store);
            tokio::spawn(async move {
                let res: Result<(Stage, String), String> = match stage {
                    Stage::Intake => {
                        let idea = match prompt_input.filter(|s| !s.trim().is_empty()) {
                            Some(text) => text,
                            None => store_ref
                                .list_messages_for_thread(thread_id)
                                .await
                                .ok()
                                .and_then(|msgs| {
                                    msgs.into_iter()
                                        .rev()
                                        .find(|m| m.role == MessageRole::User)
                                        .map(|m| m.content)
                                })
                                .unwrap_or_else(|| {
                                    "Define initial engineering requirements and constraints."
                                        .to_owned()
                                }),
                        };
                        orch.run_stage0_intake(iteration_id, thread_id, idea, None, cancel)
                            .await
                            .map(|r| {
                                (
                                    Stage::Intake,
                                    format!(
                                        "{} requirements, {} constraints",
                                        r.output.functional_requirements.len(),
                                        r.output.non_functional_constraints.len()
                                    ),
                                )
                            })
                            .map_err(|e| format!("Stage 0 failed: {e}"))
                    }
                    Stage::PriorArt => orch
                        .run_stage1_prior_art(iteration_id, thread_id, prompt_input, None, cancel)
                        .await
                        .map(|r| {
                            (
                                Stage::PriorArt,
                                format!("{} citations synthesized", r.output.citations.len()),
                            )
                        })
                        .map_err(|e| format!("Stage 1 failed: {e}")),
                    Stage::Modifications => orch
                        .run_stage2_modifications(iteration_id, thread_id, prompt_input, cancel)
                        .await
                        .map(|r| {
                            (
                                Stage::Modifications,
                                format!(
                                    "{} concepts (recommended: {})",
                                    r.output.concepts.len(),
                                    r.output.recommended_concept_id
                                ),
                            )
                        })
                        .map_err(|e| format!("Stage 2 failed: {e}")),
                    Stage::Feasibility => orch
                        .run_stage3_feasibility(iteration_id, thread_id, prompt_input, cancel)
                        .await
                        .map(|r| {
                            (
                                Stage::Feasibility,
                                format!(
                                    "verdict={:?}, {} criticality tasks",
                                    r.output.feasibility_verdict,
                                    r.output.criticality_matrix.len()
                                ),
                            )
                        })
                        .map_err(|e| format!("Stage 3 failed: {e}")),
                    other => Err(format!(
                        "RunStagePipeline supports Stages 0–3; got {}",
                        other.title()
                    )),
                };
                let _ = done_tx.send(res).await;
            });

            true
        }
        UiCommand::SubmitStageGateApproval {
            iteration_id,
            approval,
            branch_version_tag,
        } => {
            match state
                .gate_orchestrator
                .submit_stage_gate(iteration_id, approval, branch_version_tag)
                .await
            {
                Ok(StageGateOutcome::ApprovedAndAdvanced {
                    iteration,
                    decision,
                    next_stage,
                    next_thread_id,
                }) => {
                    state.active_iteration_id = Some(iteration.id);
                    state.selected_stage = iteration.current_stage;
                    if let Some(tid) = next_thread_id {
                        state.active_thread_id = Some(tid);
                    }
                    streams.verification_logs.push(
                        LogLevel::Info,
                        "gate",
                        format!(
                            "Committed Ledger decision `{}` → advanced to {:?}",
                            decision.title, next_stage
                        ),
                    );
                }
                Ok(StageGateOutcome::BranchedAndAdvanced {
                    parent_iteration_id,
                    new_iteration,
                    branch_stage,
                    decision,
                    superseded_decision_id,
                    next_stage,
                    next_thread_id,
                }) => {
                    state.active_iteration_id = Some(new_iteration.id);
                    state.selected_stage = new_iteration.current_stage;
                    state.transparency_cache.clear();
                    if let Some(tid) = next_thread_id {
                        state.active_thread_id = Some(tid);
                    }
                    streams.verification_logs.push(
                        LogLevel::Info,
                        "gate",
                        format!(
                            "Upstream revision at {} froze {parent_iteration_id} and branched `{}` (decision `{}`, supersedes {:?}) → queued {:?}",
                            branch_stage.title(),
                            new_iteration.version_tag,
                            decision.title,
                            superseded_decision_id,
                            next_stage
                        ),
                    );
                }
                Err(err) => {
                    state.status_banner = Some(Arc::from(format!("Gate submission failed: {err}")));
                    streams.verification_logs.push(
                        LogLevel::Warn,
                        "gate",
                        format!("Gate submission failed: {err}"),
                    );
                }
            }
            true
        }
        UiCommand::ApproveAndAdvance {
            iteration_id,
            stage,
        } => {
            // Ensure an explicit gate approval decision exists for this stage if the user clicks
            // Approve & Advance directly, then validate and advance atomically via HarnessStore.
            let _ = state
                .store
                .commit_decision(NewDecision {
                    iteration_id,
                    stage,
                    domain: Domain::System,
                    title: format!("Gate approval: {}", stage.title()),
                    rationale: "Approved via Stage Gate Bar".to_owned(),
                    constraint_json: json!({ "gate_approved": true }),
                    supersedes_decision_id: None,
                })
                .await;

            let required_domains: &[Domain] = if stage == Stage::DomainEngineering {
                &Domain::SPECIALIST_DOMAINS
            } else {
                &[]
            };

            match state
                .store
                .advance_iteration_stage(iteration_id, required_domains)
                .await
            {
                Ok((updated_iter, outcome)) => {
                    state.selected_stage = updated_iter.current_stage;
                    streams.verification_logs.push(
                        LogLevel::Info,
                        "fsm",
                        format!("Stage gate passed: {outcome:?}"),
                    );
                    if let TransitionOutcome::AdvanceTo(next_stage) = outcome {
                        if let Ok(existing) = state
                            .store
                            .list_threads_for_iteration(iteration_id, Some(next_stage))
                            .await
                        {
                            if let Some(first) = existing.first() {
                                state.active_thread_id = Some(first.id);
                            } else if let Ok(new_thread) = state
                                .store
                                .create_thread(
                                    iteration_id,
                                    next_stage,
                                    Domain::System,
                                    next_stage.title(),
                                )
                                .await
                            {
                                state.active_thread_id = Some(new_thread.id);
                            }
                        }
                    }
                }
                Err(err) => {
                    state.status_banner = Some(Arc::from(format!("Gate blocked: {err}")));
                    streams.verification_logs.push(
                        LogLevel::Warn,
                        "fsm",
                        format!("Stage gate rejected: {err}"),
                    );
                }
            }
            true
        }
        UiCommand::RequestRevision {
            iteration_id,
            stage,
            rationale,
        } => {
            if let Some(thread_id) = state.active_thread_id {
                let _ = state
                    .store
                    .append_message(NewMessage {
                        thread_id,
                        role: MessageRole::User,
                        content: format!(
                            "**Revision Requested ({}):** {}",
                            stage.title(),
                            if rationale.trim().is_empty() {
                                "Please revise current stage outputs."
                            } else {
                                rationale.trim()
                            }
                        ),
                        model_id: None,
                        token_usage: None,
                        tool_calls_json: None,
                    })
                    .await;
            }
            streams.verification_logs.push(
                LogLevel::Info,
                "fsm",
                format!(
                    "Revision requested on iteration {iteration_id} at {}",
                    stage.title()
                ),
            );
            true
        }
        UiCommand::FetchTransparencyPayload(block_id) => {
            if state.transparency_cache.contains_key(&block_id) {
                return had_banner;
            }
            if let Some(thread_id) = state.active_thread_id {
                if let Ok(messages) = state.store.list_messages_for_thread(thread_id).await {
                    if let Some(msg) = messages.iter().find(|m| m.id == block_id.message_id) {
                        if let Some(payload) = extract_transparency_payload(msg, block_id.index) {
                            state.transparency_cache.insert(block_id, Arc::new(payload));
                            return true;
                        }
                    }
                }
            }
            had_banner
        }
        UiCommand::SelectSourceArtifact(artifact_id) => {
            if state.active_source_artifact_id == Some(artifact_id) {
                return had_banner;
            }
            state.active_source_artifact_id = Some(artifact_id);
            true
        }
        UiCommand::RecompileAndVerify {
            iteration_id,
            artifact_id: _,
            logical_name,
            file_path,
            domain,
            kind,
            updated_source,
        } => {
            match state.store.get_iteration(iteration_id).await {
                Ok(iter) if !iter.status.is_mutable() => {
                    let msg = format!(
                        "Recompile rejected: iteration {} is {:?}. Branch a new iteration to edit.",
                        iter.version_tag, iter.status
                    );
                    state.status_banner = Some(Arc::from(msg.as_str()));
                    streams
                        .verification_logs
                        .push(LogLevel::Error, "verify", msg);
                    return true;
                }
                Err(err) => {
                    let msg = format!(
                        "Recompile rejected: failed loading iteration {iteration_id}: {err}"
                    );
                    state.status_banner = Some(Arc::from(msg.as_str()));
                    streams
                        .verification_logs
                        .push(LogLevel::Error, "verify", msg);
                    return true;
                }
                Ok(_) => {}
            }

            let source_for_compile = updated_source.clone();
            let stored_source = match state
                .store
                .store_artifact_bytes(NewArtifactBytes {
                    iteration_id,
                    stage: state.selected_stage,
                    domain,
                    kind: kind.clone(),
                    logical_name: logical_name.clone(),
                    file_path,
                    bytes: updated_source.into_bytes(),
                    mime_type: Some("text/plain".to_owned()),
                    metadata_json: json!({ "origin": "parametric_editor" }),
                })
                .await
            {
                Ok(new_art) => {
                    state.active_source_artifact_id = Some(new_art.id);
                    streams.verification_logs.push(
                        LogLevel::Info,
                        "verify",
                        format!(
                            "Stored `{logical_name}` in CAS ({}...).",
                            &new_art.blake3_hash.as_str()[..12]
                        ),
                    );
                    new_art
                }
                Err(err) => {
                    state.status_banner = Some(Arc::from(format!("Recompile failed: {err}")));
                    streams.verification_logs.push(
                        LogLevel::Error,
                        "verify",
                        format!("Failed to store parametric source: {err}"),
                    );
                    return true;
                }
            };

            if let Some(orch) = state.orchestrator.clone() {
                let cfg = orch.config();
                let stem = strip_source_extension(&logical_name);
                let compile_spec: Result<(String, String, serde_json::Value, Domain), String> =
                    match (domain, &kind) {
                        (Domain::Mechanical, ArtifactKind::CadScript) => Ok((
                            cfg.cad_mcp_server.clone(),
                            "cad_compile_parametric".to_owned(),
                            json!({
                                "source_code": source_for_compile,
                                "engine": "cadquery",
                                "logical_name": stem,
                                "export_formats": ["step", "stl", "3mf", "glb"],
                                "timeout_ms": cfg.stage4_tool_timeout_ms,
                            }),
                            Domain::Mechanical,
                        )),
                        (Domain::Pcb, ArtifactKind::PcbScript) => Ok((
                            cfg.eda_mcp_server.clone(),
                            "eda_compile_board".to_owned(),
                            json!({
                                "source_code": source_for_compile,
                                "source_format": "py_kicad",
                                "logical_name": stem,
                                "run_erc_drc": true,
                                "export_fab": true,
                                "fail_on_drc_errors": false,
                                "timeout_ms": cfg.stage4_tool_timeout_ms,
                            }),
                            Domain::Pcb,
                        )),
                        (Domain::Software | Domain::System, ArtifactKind::IcdJson) => {
                            match serde_json::from_str::<serde_json::Value>(&source_for_compile) {
                                Ok(icd_val) => Ok((
                                    cfg.sw_mcp_server.clone(),
                                    "sw_validate_icd_and_openapi".to_owned(),
                                    json!({ "icd_json": icd_val, "openapi_yaml": null }),
                                    domain,
                                )),
                                Err(e) => Err(format!("Invalid ICD JSON: {e}")),
                            }
                        }
                        (Domain::Software, ArtifactKind::OpenApiYaml) => {
                            let locked_icd = load_latest_icd_json(&state.store, iteration_id).await;
                            match locked_icd {
                            Some(icd_val) => Ok((
                                cfg.sw_mcp_server.clone(),
                                "sw_validate_icd_and_openapi".to_owned(),
                                json!({ "icd_json": icd_val, "openapi_yaml": source_for_compile }),
                                Domain::Software,
                            )),
                            None => Err("Cannot validate OpenAPI YAML without a locked CrossDomainIcdV2 artifact".to_owned()),
                        }
                        }
                        (Domain::Software, ArtifactKind::Other(fmt))
                            if fmt == "dot" || fmt == "mermaid" =>
                        {
                            Ok((
                                cfg.sw_mcp_server.clone(),
                                "sw_render_diagram_svg".to_owned(),
                                json!({
                                    "source": source_for_compile,
                                    "format": fmt,
                                    "logical_name": stem,
                                    "theme": "dark",
                                }),
                                Domain::Software,
                            ))
                        }
                        (Domain::Software, ArtifactKind::SwSpec) => {
                            if let Ok(val) =
                                serde_json::from_str::<serde_json::Value>(&source_for_compile)
                            {
                                if let Some(target_stack) =
                                    val.get("target_stack").and_then(|v| v.as_str())
                                {
                                    let sw_spec = val
                                        .get("sw_spec_json")
                                        .cloned()
                                        .unwrap_or_else(|| val.clone());
                                    let openapi = val
                                        .get("openapi_yaml")
                                        .and_then(|v| v.as_str())
                                        .map(str::to_owned);
                                    match load_latest_icd_json(&state.store, iteration_id).await {
                                    Some(icd_val) => Ok((
                                        cfg.sw_mcp_server.clone(),
                                        "sw_generate_scaffold".to_owned(),
                                        json!({
                                            "logical_name": stem,
                                            "target_stack": target_stack,
                                            "sw_spec_json": sw_spec,
                                            "icd_json": icd_val,
                                            "openapi_yaml": openapi,
                                        }),
                                        Domain::Software,
                                    )),
                                    None => Err("Cannot generate software scaffold without locked CrossDomainIcdV2".to_owned()),
                                }
                                } else if let Some(dot_src) =
                                    val.get("diagram_dot").and_then(|v| v.as_str())
                                {
                                    Ok((
                                        cfg.sw_mcp_server.clone(),
                                        "sw_render_diagram_svg".to_owned(),
                                        json!({
                                            "source": dot_src,
                                            "format": "dot",
                                            "logical_name": stem,
                                            "theme": "dark",
                                        }),
                                        Domain::Software,
                                    ))
                                } else {
                                    Err("SwSpec JSON has neither `target_stack` nor `diagram_dot`"
                                        .to_owned())
                                }
                            } else {
                                Ok((
                                    cfg.sw_mcp_server.clone(),
                                    "sw_render_diagram_svg".to_owned(),
                                    json!({
                                        "source": source_for_compile,
                                        "format": "dot",
                                        "logical_name": stem,
                                        "theme": "dark",
                                    }),
                                    Domain::Software,
                                ))
                            }
                        }
                        _ => Err(format!(
                            "No live-edit compiler registered for ({domain}, {kind})"
                        )),
                    };

                match compile_spec {
                    Ok((server_name, tool_name, arguments, target_domain)) => {
                        let thread_id = state.active_thread_id.unwrap_or_default();
                        streams.verification_logs.push(
                            LogLevel::Info,
                            "verify",
                            format!("Invoking {server_name}/{tool_name} for `{logical_name}`..."),
                        );
                        let cancel = CancellationToken::new();
                        match compile_and_ingest(
                            state.store.as_ref(),
                            orch.mcp().as_ref(),
                            CompileAndIngestRequest {
                                iteration_id,
                                stage: state.selected_stage,
                                domain: target_domain,
                                thread_id,
                                server_name: server_name.clone(),
                                tool_name: tool_name.clone(),
                                arguments,
                                timeout_ms: Some(cfg.stage4_tool_timeout_ms),
                                fallback_verification_artifact_id: Some(stored_source.id),
                                verification_tier: CriticalityTier::Tier1Heuristic,
                            },
                            cancel,
                        )
                        .await
                        {
                            Ok(Ok(outcome)) => {
                                let status_str = outcome
                                    .verification
                                    .as_ref()
                                    .map_or("ok", |v| v.status.as_str());
                                streams.verification_logs.push(
                                    LogLevel::Info,
                                    "verify",
                                    format!(
                                        "Compiled `{logical_name}` via {server_name}/{tool_name} ({} ms, status={status_str}, {} artifact(s)).",
                                        outcome.duration_ms,
                                        outcome.ingested_artifacts.len()
                                    ),
                                );
                                if let Some(vp_art) = outcome.primary_viewport_artifact {
                                    state.active_viewport_artifact_id = Some(vp_art.id);
                                }
                                if outcome
                                    .verification
                                    .as_ref()
                                    .is_some_and(|v| v.status == VerificationStatus::Failed)
                                {
                                    state.status_banner = Some(Arc::from(format!(
                                        "Compiled `{logical_name}` with verification failures; inspect Verification Logs."
                                    )));
                                }
                            }
                            Ok(Err(mcp_err)) => {
                                let err_msg = format!(
                                    "{server_name}/{tool_name} failed [{}]: {}",
                                    mcp_err.error_code, mcp_err.message
                                );
                                let _ = state
                                    .store
                                    .record_verification(NewVerification {
                                        artifact_id: stored_source.id,
                                        tier: CriticalityTier::Tier1Heuristic,
                                        status: VerificationStatus::Failed,
                                        metrics_json: serde_json::to_value(&mcp_err)
                                            .unwrap_or(serde_json::Value::Null),
                                        report_md: format!("{err_msg}\n\n{}", mcp_err.traceback),
                                    })
                                    .await;
                                state.status_banner = Some(Arc::from(err_msg.as_str()));
                                streams.verification_logs.push(
                                    LogLevel::Error,
                                    "verify",
                                    format!("{err_msg}\n{}", mcp_err.traceback),
                                );
                            }
                            Err(err) => {
                                let err_msg = format!("Recompile failed: {err}");
                                state.status_banner = Some(Arc::from(err_msg.as_str()));
                                streams
                                    .verification_logs
                                    .push(LogLevel::Error, "verify", err_msg);
                            }
                        }
                    }
                    Err(msg) => {
                        let _ = state
                            .store
                            .record_verification(NewVerification {
                                artifact_id: stored_source.id,
                                tier: CriticalityTier::Tier1Heuristic,
                                status: VerificationStatus::Failed,
                                metrics_json: json!({ "error": msg }),
                                report_md: msg.clone(),
                            })
                            .await;
                        state.status_banner = Some(Arc::from(msg.as_str()));
                        streams
                            .verification_logs
                            .push(LogLevel::Error, "verify", msg);
                    }
                }
            }
            true
        }
        UiCommand::CancelVerification(iteration_id) => {
            // TODO(WP3): Cancel running `harness-verify` subprocess for `iteration_id`.
            streams.verification_logs.push(
                LogLevel::Warn,
                "verify",
                format!("Verification cancel requested for iteration {iteration_id}"),
            );
            egui_ctx.request_repaint();
            had_banner
        }
        UiCommand::SelectViewportArtifact(artifact_id) => {
            if state.active_viewport_artifact_id == Some(artifact_id) {
                return had_banner;
            }
            state.active_viewport_artifact_id = Some(artifact_id);
            true
        }
        UiCommand::ViewportEntitySelected(entity) => {
            streams.verification_logs.push(
                LogLevel::Debug,
                "viewport",
                format!("Selected viewport entity `{}`", entity.0),
            );
            egui_ctx.request_repaint();
            had_banner
        }
        UiCommand::CompileMasterPacket { iteration_id } => {
            if state.is_packet_compiling {
                streams.verification_logs.push(
                    LogLevel::Warn,
                    "wp8",
                    "Master packet compilation is already running.",
                );
                return true;
            }
            match state.store.get_iteration(iteration_id).await {
                Ok(iter) if iter.status.is_mutable() => {}
                Ok(iter) => {
                    let msg = format!(
                        "Master packet compilation rejected: iteration {} is {:?}. Branch a new iteration first.",
                        iter.version_tag, iter.status
                    );
                    state.status_banner = Some(Arc::from(msg.as_str()));
                    streams.verification_logs.push(LogLevel::Error, "wp8", msg);
                    return true;
                }
                Err(err) => {
                    let msg = format!("Master packet compilation failed: {err}");
                    state.status_banner = Some(Arc::from(msg.as_str()));
                    streams.verification_logs.push(LogLevel::Error, "wp8", msg);
                    return true;
                }
            }

            state.is_packet_compiling = true;
            state.last_export_notice = None;
            streams.verification_logs.push(
                LogLevel::Info,
                "wp8",
                format!("Compiling Master Engineering Packet for iteration {iteration_id}..."),
            );
            let store = Arc::clone(&state.store);
            let done_tx = packet_done_tx.clone();
            let options = MasterPacketCompileOptions {
                persist_to_store: true,
                fixed_date: None,
                snapshot_policy: SnapshotPolicy::BestEffort,
                include_cad_section_view: true,
                cad_snapshot_size: (1200, 900),
                pcb_snapshot_size: (1200, 900),
            };
            tokio::spawn(async move {
                let result = compile_master_packet(store.as_ref(), iteration_id, &options)
                    .await
                    .map(|compiled| PacketCompileOutcome {
                        iteration_id,
                        compiled,
                    })
                    .map_err(|error| error.to_string());
                let _ = done_tx.send(result).await;
            });
            true
        }
        UiCommand::ExportPacketPdf {
            iteration_id,
            dest_path,
        } => {
            if !ensure_packet_compiled(state, iteration_id, streams).await {
                return true;
            }
            let Some(compiled) = state.cached_compiled_packet.as_ref() else {
                return true;
            };
            match export_packet_pdf(compiled, &dest_path) {
                Ok(()) => {
                    let notice = format!("PDF exported to {}", dest_path.display());
                    state.last_export_notice = Some(Arc::from(notice.as_str()));
                    state.status_banner = Some(Arc::from(notice.as_str()));
                    streams
                        .verification_logs
                        .push(LogLevel::Info, "wp8", notice);
                }
                Err(error) => {
                    let notice = format!("PDF export failed: {error}");
                    state.last_export_notice = Some(Arc::from(notice.as_str()));
                    state.status_banner = Some(Arc::from(notice.as_str()));
                    streams
                        .verification_logs
                        .push(LogLevel::Error, "wp8", notice);
                }
            }
            true
        }
        UiCommand::ExportReproducibleBundle {
            iteration_id,
            dest_path,
        } => {
            if !ensure_packet_compiled(state, iteration_id, streams).await {
                return true;
            }
            let aggregation_options = PacketAggregationOptions {
                snapshot_policy: SnapshotPolicy::BestEffort,
                include_cad_section_view: true,
                cad_snapshot_size: (1200, 900),
                pcb_snapshot_size: (1200, 900),
                generated_at: None,
            };
            match aggregate_packet_data(&state.store, iteration_id, &aggregation_options).await {
                Ok(model) => {
                    let Some(compiled) = state.cached_compiled_packet.as_ref() else {
                        return true;
                    };
                    match export_iteration_bundle(
                        &state.store,
                        iteration_id,
                        &model,
                        compiled,
                        &dest_path,
                        &BundleExportOptions::default(),
                    )
                    .await
                    {
                        Ok(report) => {
                            let notice = format!(
                                "ZIP bundle exported to {} ({} bytes, BLAKE3 {}...)",
                                dest_path.display(),
                                report.size_bytes,
                                &report.zip_blake3[..12.min(report.zip_blake3.len())]
                            );
                            state.last_export_notice = Some(Arc::from(notice.as_str()));
                            state.status_banner = Some(Arc::from(notice.as_str()));
                            streams
                                .verification_logs
                                .push(LogLevel::Info, "wp8", notice);
                        }
                        Err(error) => {
                            let notice = format!("ZIP bundle export failed: {error}");
                            state.last_export_notice = Some(Arc::from(notice.as_str()));
                            state.status_banner = Some(Arc::from(notice.as_str()));
                            streams
                                .verification_logs
                                .push(LogLevel::Error, "wp8", notice);
                        }
                    }
                }
                Err(error) => {
                    let notice = format!("ZIP bundle aggregation failed: {error}");
                    state.last_export_notice = Some(Arc::from(notice.as_str()));
                    state.status_banner = Some(Arc::from(notice.as_str()));
                    streams
                        .verification_logs
                        .push(LogLevel::Error, "wp8", notice);
                }
            }
            true
        }
        UiCommand::CompareIterations {
            base_iteration_id,
            target_iteration_id,
        } => {
            match compare_iterations(&state.store, base_iteration_id, target_iteration_id).await {
                Ok(report) => {
                    state.iteration_comparison = Some(Arc::new(report));
                    streams.verification_logs.push(
                        LogLevel::Info,
                        "wp8",
                        format!("Compared iterations {base_iteration_id} -> {target_iteration_id}"),
                    );
                }
                Err(error) => {
                    state.status_banner =
                        Some(Arc::from(format!("Iteration comparison failed: {error}")));
                    streams.verification_logs.push(
                        LogLevel::Error,
                        "wp8",
                        format!("Iteration comparison failed: {error}"),
                    );
                }
            }
            true
        }
        UiCommand::ClearIterationComparison => {
            state.iteration_comparison = None;
            streams.verification_logs.push(
                LogLevel::Info,
                "wp8",
                "Cleared iteration comparison view.",
            );
            true
        }
        UiCommand::Shutdown => false,
    }
}

fn cache_compiled_packet(
    state: &mut BackendState,
    iteration_id: IterationId,
    compiled: CompiledPacket,
    packet_pdf: Option<Artifact>,
) {
    let page_count = compiled.page_count;
    let warnings: Arc<[String]> = Arc::from(
        compiled
            .warnings
            .iter()
            .map(|warning| warning.message.clone())
            .collect::<Vec<_>>(),
    );
    let page_sizes_pt: Arc<[[f32; 2]]> = Arc::from(compiled.renderable.page_sizes_pt().to_vec());

    if let Some(pdf) = packet_pdf {
        state.packet_preview = Some(Arc::new(PacketPreviewSnapshot {
            artifact_id: pdf.id,
            blake3_hash: pdf.blake3_hash.clone(),
            page_count,
            page_sizes_pt,
            warnings,
            is_compiling: false,
        }));
        state.active_viewport_artifact_id = Some(pdf.id);
        state.cached_packet_renderable = Some((
            pdf.id,
            pdf.blake3_hash.clone(),
            Arc::new(compiled.renderable.clone()),
        ));
        state.cached_viewport = None;
    }

    state.packet_compiled_iteration = Some(iteration_id);
    state.cached_compiled_packet = Some(compiled);
}

fn latest_artifact_of_kind<'a>(
    artifacts: &'a [Artifact],
    kind: &ArtifactKind,
) -> Option<&'a Artifact> {
    artifacts
        .iter()
        .filter(|artifact| &artifact.kind == kind)
        .max_by_key(|artifact| (artifact.created_at, artifact.id))
}

async fn ensure_packet_compiled(
    state: &mut BackendState,
    iteration_id: IterationId,
    streams: &StreamBuffers,
) -> bool {
    if state.packet_compiled_iteration == Some(iteration_id)
        && state.cached_compiled_packet.is_some()
    {
        return true;
    }

    let artifacts = match state
        .store
        .list_artifacts_for_iteration(iteration_id, Some(Stage::MasterPacket))
        .await
    {
        Ok(artifacts) => artifacts,
        Err(error) => {
            let message = format!("Could not load Stage 6 artifacts: {error}");
            state.status_banner = Some(Arc::from(message.as_str()));
            streams
                .verification_logs
                .push(LogLevel::Error, "wp8", message);
            return false;
        }
    };
    let pdf_artifact = latest_artifact_of_kind(&artifacts, &ArtifactKind::PacketPdf).cloned();
    let source_id = pdf_artifact.as_ref().and_then(|artifact| {
        artifact
            .metadata_json
            .get("source_typst_artifact_id")
            .and_then(serde_json::Value::as_str)
            .and_then(|value| value.parse::<ArtifactId>().ok())
    });
    let typst_source = artifacts
        .iter()
        .filter(|artifact| artifact.kind == ArtifactKind::TypstSource)
        .find(|artifact| Some(artifact.id) == source_id)
        .or_else(|| latest_artifact_of_kind(&artifacts, &ArtifactKind::TypstSource))
        .cloned();

    let Some(typst_source) = typst_source else {
        let message =
            "Packet PDF is present but its paired TypstSource artifact is missing; launch a fresh compile."
                .to_owned();
        state.status_banner = Some(Arc::from(message.as_str()));
        streams
            .verification_logs
            .push(LogLevel::Warn, "wp8", message);
        return false;
    };

    match recompile_packet_from_cas(&state.store, &typst_source).await {
        Ok(compiled) => {
            cache_compiled_packet(state, iteration_id, compiled, pdf_artifact);
            streams.verification_logs.push(
                LogLevel::Info,
                "wp8",
                "Reconstructed Master Packet renderable from TypstSource + CAS assets.",
            );
            true
        }
        Err(error) => {
            let message = format!("Cold-start packet recompilation failed: {error}");
            state.status_banner = Some(Arc::from(message.as_str()));
            streams
                .verification_logs
                .push(LogLevel::Error, "wp8", message);
            false
        }
    }
}

async fn publish_snapshot(
    state: &mut BackendState,
    snapshot_tx: &watch::Sender<Arc<AppSnapshot>>,
    streams: &StreamBuffers,
    egui_ctx: &egui::Context,
) {
    state.revision = state.revision.saturating_add(1);

    let projects = state.store.list_projects().await.unwrap_or_default();

    let iterations = match state.active_project_id {
        Some(pid) => state
            .store
            .list_iterations_for_project(pid)
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };

    let active_iteration = state
        .active_iteration_id
        .and_then(|id| iterations.iter().find(|it| it.id == id).cloned());

    let (threads, active_decisions, artifacts, verifications, stage_gate) =
        if let Some(iter) = &active_iteration {
            let threads = state
                .store
                .list_threads_for_iteration(iter.id, None)
                .await
                .unwrap_or_default();
            let active_decisions = state
                .store
                .active_decisions_for_iteration(iter.id)
                .await
                .unwrap_or_default();
            let artifacts = state
                .store
                .list_artifacts_for_iteration(iter.id, None)
                .await
                .unwrap_or_default();
            let verifications = state
                .store
                .list_verifications_for_iteration(iter.id, None)
                .await
                .unwrap_or_default();

            let gate = compute_stage_gate(iter, &active_decisions, &artifacts, &verifications);
            (threads, active_decisions, artifacts, verifications, gate)
        } else {
            (
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                StageGateState::default(),
            )
        };

    let active_thread = if let Some(tid) = state.active_thread_id {
        if let Some(thread) = threads.iter().find(|t| t.id == tid).cloned() {
            let messages = state
                .store
                .list_messages_for_thread(tid)
                .await
                .unwrap_or_default();
            let views: Vec<ThreadMessageView> = messages
                .into_iter()
                .map(|message| {
                    let headers = extract_transparency_headers(&message);
                    ThreadMessageView {
                        message,
                        transparency_blocks: Arc::from(headers),
                    }
                })
                .collect();
            Some(Arc::new(ThreadSnapshot {
                thread,
                messages: Arc::from(views),
                is_generating: false,
            }))
        } else {
            None
        }
    } else {
        None
    };

    // Load active parametric source text off-thread from BLAKE3 CAS (cached by artifact_id + hash).
    let active_source = if let Some(src_id) = state.active_source_artifact_id {
        if let Some(art) = artifacts.iter().find(|a| a.id == src_id) {
            if let Some((cached_id, cached_hash, cached_arc)) = &state.cached_source {
                if *cached_id == art.id && *cached_hash == art.blake3_hash {
                    Some(Arc::clone(cached_arc))
                } else {
                    load_and_cache_source(state, art, streams).await
                }
            } else {
                load_and_cache_source(state, art, streams).await
            }
        } else {
            state.cached_source = None;
            None
        }
    } else {
        state.cached_source = None;
        None
    };

    // Load active viewport artifact payload off-thread from BLAKE3 CAS (cached by artifact_id + hash
    // so unrelated AppSnapshot updates never bump ViewportArtifact::revision or trigger GPU re-uploads).
    let active_viewport_artifact = if let Some(vp_id) = state.active_viewport_artifact_id {
        if let Some(art) = artifacts.iter().find(|a| a.id == vp_id) {
            if let Some((cached_id, cached_hash, cached_arc)) = &state.cached_viewport {
                if *cached_id == art.id && *cached_hash == art.blake3_hash {
                    Some(Arc::clone(cached_arc))
                } else {
                    load_and_cache_viewport(state, art, streams).await
                }
            } else {
                load_and_cache_viewport(state, art, streams).await
            }
        } else {
            state.cached_viewport = None;
            None
        }
    } else {
        state.cached_viewport = None;
        None
    };

    // Aggregate token usage from currently loaded thread messages.
    // TODO(WP1): Add `HarnessStore::iteration_token_usage(iteration_id)` for full-iteration totals.
    let mut telemetry = TelemetrySnapshot {
        mcp_servers: Arc::from(state.mcp_health.clone()),
        ..TelemetrySnapshot::default()
    };
    if let Some(thread_snap) = &active_thread {
        for mv in thread_snap.messages.iter() {
            if let Some(model) = &mv.message.model_id {
                telemetry.active_model = Arc::from(model.as_str());
            }
            if let Some(usage) = &mv.message.token_usage {
                telemetry.iteration_tokens.prompt_tokens = telemetry
                    .iteration_tokens
                    .prompt_tokens
                    .saturating_add(usage.prompt_tokens);
                telemetry.iteration_tokens.completion_tokens = telemetry
                    .iteration_tokens
                    .completion_tokens
                    .saturating_add(usage.completion_tokens);
                telemetry.iteration_tokens.total_tokens = telemetry
                    .iteration_tokens
                    .total_tokens
                    .saturating_add(usage.total_tokens);
                if let Some(cost) = usage.cost_usd {
                    let prev = telemetry.iteration_tokens.cost_usd.unwrap_or(0.0);
                    telemetry.iteration_tokens.cost_usd = Some(prev + cost);
                }
            }
        }
    }

    // Load Stage 0–3 structured outputs off-thread from CAS (cached by BLAKE3 hash).
    let stage_cards = refresh_stage_cards_cache(state, &artifacts).await;

    let snapshot = Arc::new(AppSnapshot {
        revision: state.revision,
        status_banner: state.status_banner.clone(),
        orchestrator_configured: state.orchestrator.is_some(),
        is_stage_running: state.is_stage_running,
        projects: Arc::from(projects),
        active_project_id: state.active_project_id,
        iterations: Arc::from(iterations),
        active_iteration_id: state.active_iteration_id,
        selected_stage: state.selected_stage,
        threads: Arc::from(threads),
        active_thread_id: state.active_thread_id,
        active_decisions: Arc::from(active_decisions),
        active_thread,
        stage_cards,
        transparency_cache: Arc::new(state.transparency_cache.clone()),
        stage_gate,
        artifacts: Arc::from(artifacts),
        verifications: Arc::from(verifications),
        active_viewport_artifact,
        active_source,
        telemetry,
        packet_preview: state.packet_preview.clone(),
        is_packet_compiling: state.is_packet_compiling,
        last_export_notice: state.last_export_notice.clone(),
        iteration_comparison: state.iteration_comparison.clone(),
    });

    let _ = snapshot_tx.send(snapshot);
    egui_ctx.request_repaint();
}

fn compute_stage_gate(
    iter: &Iteration,
    active_decisions: &[Decision],
    artifacts: &[Artifact],
    verifications: &[Verification],
) -> StageGateState {
    let stage = iter.current_stage;
    let stage_decisions: Vec<Decision> = active_decisions
        .iter()
        .filter(|d| d.stage == stage)
        .cloned()
        .collect();
    let stage_artifacts: Vec<Artifact> = artifacts
        .iter()
        .filter(|a| a.stage == stage)
        .cloned()
        .collect();

    let ctx = StageGateContext {
        stage_decisions: active_decisions.to_vec(),
        required_domains: if stage == Stage::DomainEngineering {
            Domain::SPECIALIST_DOMAINS.to_vec()
        } else {
            Vec::new()
        },
        stage_artifacts,
        stage_verifications: verifications.to_vec(),
    };

    let validation = StageFsm::validate_advance(iter, None, &ctx);
    let (can_advance, blocking_reason) = match validation {
        Ok(TransitionOutcome::AdvanceTo(_) | TransitionOutcome::CompleteIteration) => (true, None),
        Ok(_) => (false, None),
        Err(err) => (false, Some(err.to_string())),
    };

    let unwaived_failures = verifications.iter().filter(|v| !v.passed).count();

    StageGateState {
        stage,
        iteration_status: iter.status,
        can_advance,
        next_stage: stage.next(),
        blocking_reason,
        active_decision_count: stage_decisions.len(),
        unwaived_failures,
    }
}

async fn refresh_stage_cards_cache(
    state: &mut BackendState,
    artifacts: &[Artifact],
) -> StageCardsSnapshot {
    // Stage 0
    if let Some(art) = artifacts
        .iter()
        .rev()
        .find(|a| a.stage == Stage::Intake && a.kind == ArtifactKind::IntakeSpec)
    {
        let h = art.blake3_hash.as_str();
        if state.cached_stage_cards.stage0_hash.as_deref() != Some(h) {
            if let Ok(bytes) = state.store.read_cas_bytes(&art.blake3_hash).await {
                if let Ok(parsed) = serde_json::from_slice::<Stage0IntakeOutput>(&bytes) {
                    state.cached_stage_cards.stage0_hash = Some(h.to_owned());
                    state.cached_stage_cards.stage0_intake = Some(Arc::new(parsed));
                }
            }
        }
    } else {
        state.cached_stage_cards.stage0_hash = None;
        state.cached_stage_cards.stage0_intake = None;
    }

    // Stage 1
    if let Some(art) = artifacts
        .iter()
        .rev()
        .find(|a| a.stage == Stage::PriorArt && a.kind == ArtifactKind::PriorArtBrief)
    {
        let h = art.blake3_hash.as_str();
        if state.cached_stage_cards.stage1_hash.as_deref() != Some(h) {
            if let Ok(bytes) = state.store.read_cas_bytes(&art.blake3_hash).await {
                if let Ok(parsed) = serde_json::from_slice::<Stage1PriorArtOutput>(&bytes) {
                    state.cached_stage_cards.stage1_hash = Some(h.to_owned());
                    state.cached_stage_cards.stage1_prior_art = Some(Arc::new(parsed));
                }
            }
        }
    } else {
        state.cached_stage_cards.stage1_hash = None;
        state.cached_stage_cards.stage1_prior_art = None;
    }

    // Stage 2
    if let Some(art) = artifacts
        .iter()
        .rev()
        .find(|a| a.stage == Stage::Modifications && a.kind == ArtifactKind::TradeoffMatrix)
    {
        let h = art.blake3_hash.as_str();
        if state.cached_stage_cards.stage2_hash.as_deref() != Some(h) {
            if let Ok(bytes) = state.store.read_cas_bytes(&art.blake3_hash).await {
                if let Ok(parsed) = serde_json::from_slice::<Stage2TradeoffsOutput>(&bytes) {
                    state.cached_stage_cards.stage2_hash = Some(h.to_owned());
                    state.cached_stage_cards.stage2_tradeoffs = Some(Arc::new(parsed));
                }
            }
        }
    } else {
        state.cached_stage_cards.stage2_hash = None;
        state.cached_stage_cards.stage2_tradeoffs = None;
    }

    // Stage 3
    if let Some(art) = artifacts
        .iter()
        .rev()
        .find(|a| a.stage == Stage::Feasibility && a.kind == ArtifactKind::FeasibilityReport)
    {
        let h = art.blake3_hash.as_str();
        if state.cached_stage_cards.stage3_hash.as_deref() != Some(h) {
            if let Ok(bytes) = state.store.read_cas_bytes(&art.blake3_hash).await {
                if let Ok(parsed) = serde_json::from_slice::<Stage3FeasibilityOutput>(&bytes) {
                    state.cached_stage_cards.stage3_hash = Some(h.to_owned());
                    state.cached_stage_cards.stage3_feasibility = Some(Arc::new(parsed));
                }
            }
        }
    } else {
        state.cached_stage_cards.stage3_hash = None;
        state.cached_stage_cards.stage3_feasibility = None;
    }

    state.cached_stage_cards.clone()
}

fn is_editable_source_kind(kind: &ArtifactKind) -> bool {
    kind.is_editable_parametric_source()
        || matches!(kind, ArtifactKind::SolverSpec | ArtifactKind::TypstSource)
}

fn strip_source_extension(logical_name: &str) -> String {
    for ext in [".py", ".dot", ".mmd", ".json", ".yaml", ".yml", ".md"] {
        if let Some(stem) = logical_name.strip_suffix(ext) {
            if !stem.is_empty() {
                return stem.to_owned();
            }
        }
    }
    logical_name.to_owned()
}

async fn load_latest_icd_json(
    store: &HarnessStore,
    iteration_id: IterationId,
) -> Option<serde_json::Value> {
    let artifacts = store
        .list_artifacts_for_iteration(iteration_id, Some(Stage::DomainEngineering))
        .await
        .ok()?;
    let icd_art = artifacts
        .iter()
        .rev()
        .find(|a| a.kind == ArtifactKind::IcdJson)?;
    let bytes = store.read_cas_bytes(&icd_art.blake3_hash).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn load_and_cache_source(
    state: &mut BackendState,
    art: &Artifact,
    streams: &StreamBuffers,
) -> Option<Arc<ParametricSourceSnapshot>> {
    match state.store.read_cas_bytes(&art.blake3_hash).await {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let snap = Arc::new(ParametricSourceSnapshot {
                artifact_id: art.id,
                blake3_hash: art.blake3_hash.clone(),
                logical_name: art.logical_name.clone(),
                file_path: art.file_path.clone(),
                domain: art.domain,
                kind: art.kind.clone(),
                content: Arc::from(text),
                is_compiling: false,
            });
            state.cached_source = Some((art.id, art.blake3_hash.clone(), Arc::clone(&snap)));
            Some(snap)
        }
        Err(err) => {
            streams.verification_logs.push(
                LogLevel::Warn,
                "cas",
                format!(
                    "Could not read source artifact `{}`: {err}",
                    art.logical_name
                ),
            );
            state.cached_source = None;
            None
        }
    }
}

async fn load_and_cache_viewport(
    state: &mut BackendState,
    art: &Artifact,
    streams: &StreamBuffers,
) -> Option<Arc<ViewportArtifact>> {
    let payload = if art.kind == ArtifactKind::PacketPdf {
        let cached_document = state
            .cached_packet_renderable
            .as_ref()
            .filter(|(id, hash, _)| *id == art.id && *hash == art.blake3_hash)
            .map(|(_, _, document)| Arc::clone(document));
        let document = match cached_document {
            Some(document) => Some(document),
            None => {
                if ensure_packet_compiled(state, art.iteration_id, streams).await {
                    state
                        .cached_packet_renderable
                        .as_ref()
                        .filter(|(id, hash, _)| *id == art.id && *hash == art.blake3_hash)
                        .map(|(_, _, document)| Arc::clone(document))
                } else {
                    None
                }
            }
        };
        if let Some(document) = document {
            ViewportPayload::PacketDocument(document)
        } else {
            streams.verification_logs.push(
                LogLevel::Warn,
                "wp8",
                format!(
                    "Packet PDF `{}` has no reconstructable Typst document; preview disabled.",
                    art.logical_name
                ),
            );
            ViewportPayload::CasReference {
                hash: art.blake3_hash.clone(),
                size_bytes: art.size_bytes,
            }
        }
    } else {
        match state.store.read_cas_bytes(&art.blake3_hash).await {
            Ok(bytes) => ViewportPayload::Bytes(Arc::from(bytes)),
            Err(_) => ViewportPayload::CasReference {
                hash: art.blake3_hash.clone(),
                size_bytes: art.size_bytes,
            },
        }
    };
    state.viewport_revision = state.viewport_revision.saturating_add(1);
    let vp = ViewportArtifact::from_artifact(art, state.viewport_revision, payload).map(Arc::new);
    if let Some(arc) = &vp {
        state.cached_viewport = Some((art.id, art.blake3_hash.clone(), Arc::clone(arc)));
    } else {
        state.cached_viewport = None;
    }
    vp
}

fn extract_transparency_headers(message: &Message) -> Vec<TransparencyBlockHeader> {
    let Some(raw) = &message.tool_calls_json else {
        return Vec::new();
    };
    let items: Vec<&serde_json::Value> = match raw {
        serde_json::Value::Array(arr) => arr.iter().collect(),
        other => vec![other],
    };

    items
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let kind = match item.get("kind").and_then(|v| v.as_str()) {
                Some("raw_prompt") => TransparencyKind::RawPrompt,
                Some("tool_stdout") => TransparencyKind::ToolStdout,
                _ => TransparencyKind::McpJsonRpc,
            };
            let title = item
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| kind.label())
                .to_owned();
            let byte_len = item
                .get("body")
                .and_then(|v| v.as_str())
                .map_or_else(|| item.to_string().len(), str::len);
            TransparencyBlockHeader {
                id: TransparencyBlockId {
                    message_id: message.id,
                    index,
                },
                kind,
                title,
                byte_len,
            }
        })
        .collect()
}

fn extract_transparency_payload(message: &Message, index: usize) -> Option<TransparencyPayload> {
    let raw = message.tool_calls_json.as_ref()?;
    let item = match raw {
        serde_json::Value::Array(arr) => arr.get(index)?,
        other if index == 0 => other,
        _ => return None,
    };

    let kind = match item.get("kind").and_then(|v| v.as_str()) {
        Some("raw_prompt") => TransparencyKind::RawPrompt,
        Some("tool_stdout") => TransparencyKind::ToolStdout,
        _ => TransparencyKind::McpJsonRpc,
    };
    let body_str = item
        .get("body")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| serde_json::to_string_pretty(item).unwrap_or_else(|_| item.to_string()));

    Some(TransparencyPayload {
        id: TransparencyBlockId {
            message_id: message.id,
            index,
        },
        kind,
        body: Arc::from(body_str),
    })
}
