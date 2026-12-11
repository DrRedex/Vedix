//! [`McpHost`] trait and [`McpSupervisor`] lifecycle manager for stdio & HTTP/SSE MCP servers.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use tokio::sync::{broadcast, Mutex, RwLock};
use tokio_util::sync::CancellationToken;

use crate::config::{McpConfig, McpServerConfig, TransportConfig};
use crate::error::{McpError, McpResult};
use crate::events::{
    BroadcastEventSink, FanoutEventSink, McpEventSink, McpServerHealthSnapshot,
    McpTransparencyEvent, ServerLifecycleState,
};
use crate::protocol::{RegisteredTool, ToolCallOutcome, ToolCallRequest, ToolSpec};
use crate::secrets::{DefaultSecretResolver, SecretResolver, SecretString};
use crate::session::McpSession;
use crate::transport::http_sse::HttpSseTransport;
use crate::transport::stdio::StdioTransport;
use crate::transport::McpTransport;

const EVENT_BROADCAST_CAPACITY: usize = 1_024;

/// High-level Model Context Protocol (MCP) Host trait consumed by stage orchestrators and `harness-gui`.
#[async_trait]
pub trait McpHost: Send + Sync {
    /// Starts all configured servers with `auto_start = true`.
    async fn start_all(&self) -> McpResult<Vec<McpServerHealthSnapshot>>;

    /// Starts (or connects) a single configured server, executing `initialize` and `tools/list`.
    async fn start_server(&self, server_name: &str) -> McpResult<McpServerHealthSnapshot>;

    /// Cleanly terminates a running server (killing & reaping its child process tree) and removes its session.
    async fn stop_server(&self, server_name: &str) -> McpResult<()>;

    /// Manually restarts a server: clean stop + re-spawn + MCP handshake + tool registry refresh.
    async fn restart_server(&self, server_name: &str) -> McpResult<McpServerHealthSnapshot>;

    /// Performs an active `ping` health check against a single server and returns its health snapshot.
    async fn health_check(&self, server_name: &str) -> McpServerHealthSnapshot;

    /// Performs active health checks across all configured servers.
    async fn health_check_all(&self) -> Vec<McpServerHealthSnapshot>;

    /// Lists discovered tools across connected servers (or filtered to one `server_name`).
    async fn list_tools(&self, server_name: Option<&str>) -> McpResult<Vec<RegisteredTool>>;

    /// Invokes a tool with hard timeout, `CancellationToken` abort support, and transparency emission.
    async fn call_tool(
        &self,
        request: ToolCallRequest,
        cancel: CancellationToken,
    ) -> McpResult<ToolCallOutcome>;

    /// Subscribes to the live broadcast stream of JSON-RPC, stderr, and lifecycle transparency events.
    fn subscribe_events(&self) -> broadcast::Receiver<McpTransparencyEvent>;

    /// Cleanly shuts down and reaps every managed server (must be invoked on app exit).
    async fn shutdown_all(&self) -> McpResult<()>;
}

struct ActiveServer {
    session: Arc<McpSession>,
    tools: Vec<ToolSpec>,
    server_cancel: CancellationToken,
}

/// Production [`McpHost`] supervisor managing stdio child processes and HTTP/SSE MCP servers.
pub struct McpSupervisor {
    config: McpConfig,
    secrets: Arc<dyn SecretResolver>,
    event_tx: broadcast::Sender<McpTransparencyEvent>,
    sink: Arc<FanoutEventSink>,
    active: RwLock<HashMap<String, ActiveServer>>,
    lifecycle_locks: HashMap<String, Arc<Mutex<()>>>,
    host_cancel: StdMutex<CancellationToken>,
}

impl McpSupervisor {
    /// Creates an [`McpSupervisor`] using the default environment/keychain [`DefaultSecretResolver`].
    pub fn new(config: McpConfig) -> McpResult<Self> {
        Self::with_secret_resolver(config, Arc::new(DefaultSecretResolver::default()))
    }

    /// Creates an [`McpSupervisor`] with a custom [`SecretResolver`].
    pub fn with_secret_resolver(
        config: McpConfig,
        secrets: Arc<dyn SecretResolver>,
    ) -> McpResult<Self> {
        config.validate()?;
        let (event_tx, _) = broadcast::channel(EVENT_BROADCAST_CAPACITY);
        let broadcast_sink: Arc<dyn McpEventSink> =
            Arc::new(BroadcastEventSink::new(event_tx.clone()));
        let sink = Arc::new(FanoutEventSink::new(vec![broadcast_sink]));

        let lifecycle_locks = config
            .servers
            .keys()
            .map(|name| (name.clone(), Arc::new(Mutex::new(()))))
            .collect();

        Ok(Self {
            config,
            secrets,
            event_tx,
            sink,
            active: RwLock::new(HashMap::new()),
            lifecycle_locks,
            host_cancel: StdMutex::new(CancellationToken::new()),
        })
    }

    /// Registers an additional synchronous [`McpEventSink`] (e.g., persistence logger or GUI bridge).
    pub fn add_event_sink(&self, sink: Arc<dyn McpEventSink>) {
        self.sink.add_sink(sink);
    }

    /// Returns the live OS PID for a running `stdio` server, if any.
    pub async fn server_pid(&self, server_name: &str) -> Option<u32> {
        let guard = self.active.read().await;
        guard
            .get(server_name)
            .and_then(|entry| entry.session.process_id())
    }

    fn current_host_cancel(&self) -> CancellationToken {
        self.host_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn get_server_config(&self, server_name: &str) -> McpResult<&McpServerConfig> {
        self.config
            .servers
            .get(server_name)
            .ok_or_else(|| McpError::UnknownServer(server_name.to_owned()))
    }

    fn get_lifecycle_lock(&self, server_name: &str) -> McpResult<Arc<Mutex<()>>> {
        self.lifecycle_locks
            .get(server_name)
            .cloned()
            .ok_or_else(|| McpError::UnknownServer(server_name.to_owned()))
    }

    fn emit_lifecycle(&self, server_name: &str, state: ServerLifecycleState, detail: Option<String>) {
        self.sink.on_event(McpTransparencyEvent::ServerLifecycle {
            timestamp: Utc::now(),
            server_name: server_name.to_owned(),
            state,
            detail,
        });
    }

    async fn connect_transport(
        &self,
        server_name: &str,
        cfg: &McpServerConfig,
        startup_timeout: Duration,
        cancel: CancellationToken,
    ) -> McpResult<Arc<dyn McpTransport>> {
        let sink: Arc<dyn McpEventSink> = Arc::clone(&self.sink) as Arc<dyn McpEventSink>;
        match &cfg.transport {
            TransportConfig::Stdio {
                command,
                args,
                cwd,
                env,
                env_secrets,
            } => {
                let mut resolved_secrets: BTreeMap<String, SecretString> = BTreeMap::new();
                for (env_key, source) in env_secrets {
                    if let Some(secret) = self.secrets.resolve(source)? {
                        resolved_secrets.insert(env_key.clone(), secret);
                    }
                }
                let transport = StdioTransport::spawn(
                    server_name.to_owned(),
                    command,
                    args,
                    cwd.as_deref(),
                    env,
                    &resolved_secrets,
                    Duration::from_millis(self.config.shutdown_grace_ms),
                    sink,
                )?;
                Ok(Arc::new(transport))
            }
            TransportConfig::HttpSse {
                url,
                headers,
                bearer_secret,
                header_secrets,
            } => {
                let transport = HttpSseTransport::connect(
                    server_name.to_owned(),
                    url.clone(),
                    headers.clone(),
                    bearer_secret.clone(),
                    header_secrets.clone(),
                    Arc::clone(&self.secrets),
                    startup_timeout,
                    cancel,
                    sink,
                )
                .await?;
                Ok(Arc::new(transport))
            }
        }
    }

    async fn stop_server_locked(&self, server_name: &str) -> McpResult<()> {
        let removed = {
            let mut guard = self.active.write().await;
            guard.remove(server_name)
        };
        if let Some(entry) = removed {
            entry.server_cancel.cancel();
            let res = entry.session.shutdown().await;
            self.emit_lifecycle(server_name, ServerLifecycleState::Stopped, None);
            res?;
        }
        Ok(())
    }

    async fn start_server_locked(&self, server_name: &str) -> McpResult<McpServerHealthSnapshot> {
        let cfg = self.get_server_config(server_name)?.clone();
        // Cleanly stop any prior session before starting a fresh one, propagating teardown errors.
        self.stop_server_locked(server_name).await?;

        self.emit_lifecycle(server_name, ServerLifecycleState::Starting, None);
        let startup_timeout = Duration::from_millis(
            cfg.startup_timeout_ms
                .unwrap_or(self.config.default_startup_timeout_ms),
        );
        let server_cancel = self.current_host_cancel().child_token();
        let transport = self
            .connect_transport(server_name, &cfg, startup_timeout, server_cancel.clone())
            .await?;

        let sink: Arc<dyn McpEventSink> = Arc::clone(&self.sink) as Arc<dyn McpEventSink>;
        let session = Arc::new(McpSession::new(
            server_name.to_owned(),
            cfg.transport.kind_str(),
            transport,
            sink,
        ));

        let init_res = match session
            .initialize(startup_timeout, server_cancel.clone())
            .await
        {
            Ok(info) => info,
            Err(err) => {
                server_cancel.cancel();
                let _ = session.shutdown().await;
                self.emit_lifecycle(
                    server_name,
                    ServerLifecycleState::Degraded,
                    Some(format!("initialize failed: {err}")),
                );
                return Err(err);
            }
        };

        let tools = match session
            .list_tools(startup_timeout, server_cancel.clone())
            .await
        {
            Ok(tools) => tools,
            Err(err) => {
                server_cancel.cancel();
                let _ = session.shutdown().await;
                self.emit_lifecycle(
                    server_name,
                    ServerLifecycleState::Degraded,
                    Some(format!("tools/list failed: {err}")),
                );
                return Err(err);
            }
        };

        let tool_count = tools.len();
        let server_detail = init_res
            .server_info
            .map(|si| format!("{} v{}", si.name, si.version))
            .unwrap_or_else(|| "connected".to_owned());

        {
            let mut guard = self.active.write().await;
            guard.insert(
                server_name.to_owned(),
                ActiveServer {
                    session: Arc::clone(&session),
                    tools,
                    server_cancel,
                },
            );
        }

        self.emit_lifecycle(
            server_name,
            ServerLifecycleState::Ready,
            Some(format!("{server_detail} ({tool_count} tools)")),
        );

        Ok(McpServerHealthSnapshot {
            server_name: server_name.to_owned(),
            transport: cfg.transport.kind_str().to_owned(),
            healthy: true,
            state: ServerLifecycleState::Ready,
            latency_ms: Some(0),
            tool_count,
            detail: server_detail,
            checked_at: Utc::now(),
        })
    }
}

#[async_trait]
impl McpHost for McpSupervisor {
    async fn start_all(&self) -> McpResult<Vec<McpServerHealthSnapshot>> {
        let mut results = Vec::new();
        let names: Vec<String> = self
            .config
            .servers
            .iter()
            .filter(|(_, cfg)| cfg.auto_start)
            .map(|(name, _)| name.clone())
            .collect();

        for name in names {
            let health = self.start_server(&name).await?;
            results.push(health);
        }
        Ok(results)
    }

    async fn start_server(&self, server_name: &str) -> McpResult<McpServerHealthSnapshot> {
        let lock = self.get_lifecycle_lock(server_name)?;
        let _guard = lock.lock().await;
        self.start_server_locked(server_name).await
    }

    async fn stop_server(&self, server_name: &str) -> McpResult<()> {
        let lock = self.get_lifecycle_lock(server_name)?;
        let _guard = lock.lock().await;
        self.stop_server_locked(server_name).await
    }

    async fn restart_server(&self, server_name: &str) -> McpResult<McpServerHealthSnapshot> {
        let lock = self.get_lifecycle_lock(server_name)?;
        let _guard = lock.lock().await;
        self.emit_lifecycle(
            server_name,
            ServerLifecycleState::Restarting,
            Some("manual restart requested".to_owned()),
        );
        self.stop_server_locked(server_name).await?;
        self.start_server_locked(server_name).await
    }

    async fn health_check(&self, server_name: &str) -> McpServerHealthSnapshot {
        let Ok(cfg) = self.get_server_config(server_name) else {
            return McpServerHealthSnapshot {
                server_name: server_name.to_owned(),
                transport: "unknown".to_owned(),
                healthy: false,
                state: ServerLifecycleState::Stopped,
                latency_ms: None,
                tool_count: 0,
                detail: format!("unknown server `{server_name}`"),
                checked_at: Utc::now(),
            };
        };

        let entry = {
            let guard = self.active.read().await;
            guard.get(server_name).map(|e| {
                (
                    Arc::clone(&e.session),
                    e.tools.len(),
                    e.server_cancel.clone(),
                )
            })
        };

        let Some((session, tool_count, server_cancel)) = entry else {
            return McpServerHealthSnapshot {
                server_name: server_name.to_owned(),
                transport: cfg.transport.kind_str().to_owned(),
                healthy: false,
                state: ServerLifecycleState::Stopped,
                latency_ms: None,
                tool_count: 0,
                detail: "server is stopped".to_owned(),
                checked_at: Utc::now(),
            };
        };

        if !session.is_alive() {
            return McpServerHealthSnapshot {
                server_name: server_name.to_owned(),
                transport: cfg.transport.kind_str().to_owned(),
                healthy: false,
                state: ServerLifecycleState::Exited { code: None },
                latency_ms: None,
                tool_count,
                detail: "transport is no longer alive".to_owned(),
                checked_at: Utc::now(),
            };
        }

        let ping_timeout = Duration::from_millis(self.config.health_check_timeout_ms);
        match session
            .ping(ping_timeout, server_cancel.child_token())
            .await
        {
            Ok(latency_ms) => McpServerHealthSnapshot {
                server_name: server_name.to_owned(),
                transport: cfg.transport.kind_str().to_owned(),
                healthy: true,
                state: ServerLifecycleState::Ready,
                latency_ms: Some(latency_ms),
                tool_count,
                detail: format!("ping ok ({latency_ms}ms)"),
                checked_at: Utc::now(),
            },
            Err(err) => McpServerHealthSnapshot {
                server_name: server_name.to_owned(),
                transport: cfg.transport.kind_str().to_owned(),
                healthy: false,
                state: ServerLifecycleState::Degraded,
                latency_ms: None,
                tool_count,
                detail: format!("ping failed: {err}"),
                checked_at: Utc::now(),
            },
        }
    }

    async fn health_check_all(&self) -> Vec<McpServerHealthSnapshot> {
        let names: Vec<String> = self.config.servers.keys().cloned().collect();
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            out.push(self.health_check(&name).await);
        }
        out
    }

    async fn list_tools(&self, server_name: Option<&str>) -> McpResult<Vec<RegisteredTool>> {
        if let Some(name) = server_name {
            let _ = self.get_server_config(name)?;
            let guard = self.active.read().await;
            let entry = guard
                .get(name)
                .ok_or_else(|| McpError::ServerNotRunning(name.to_owned()))?;
            return Ok(entry
                .tools
                .iter()
                .cloned()
                .map(|spec| RegisteredTool {
                    server_name: name.to_owned(),
                    spec,
                })
                .collect());
        }

        let guard = self.active.read().await;
        let mut all = Vec::new();
        for (name, entry) in guard.iter() {
            for spec in &entry.tools {
                all.push(RegisteredTool {
                    server_name: name.clone(),
                    spec: spec.clone(),
                });
            }
        }
        all.sort_by(|a, b| {
            a.server_name
                .cmp(&b.server_name)
                .then_with(|| a.spec.name.cmp(&b.spec.name))
        });
        Ok(all)
    }

    async fn call_tool(
        &self,
        request: ToolCallRequest,
        cancel: CancellationToken,
    ) -> McpResult<ToolCallOutcome> {
        let cfg = self.get_server_config(&request.server_name)?.clone();
        let server_name = request.server_name.clone();

        // Auto-(re)spawn: a `kill_on_cancel`/`kill_on_timeout` teardown removes the cached
        // process handle, so the next call to the same server must transparently start a fresh one.
        let needs_start = {
            let guard = self.active.read().await;
            !guard.contains_key(&server_name)
        };
        if needs_start {
            McpHost::start_server(self, &server_name).await?;
        }

        let (session, server_cancel) = {
            let guard = self.active.read().await;
            guard
                .get(&server_name)
                .map(|e| (Arc::clone(&e.session), e.server_cancel.clone()))
                .ok_or_else(|| McpError::ServerNotRunning(server_name.clone()))?
        };

        let timeout_ms = request
            .timeout_ms
            .or(cfg.call_timeout_ms)
            .unwrap_or(self.config.default_call_timeout_ms);

        let result = session
            .call_tool_supervised(
                request,
                Duration::from_millis(timeout_ms),
                cancel,
                Some(server_cancel),
                !cfg.kill_on_timeout,
            )
            .await;

        let kill_reason = match &result {
            Err(McpError::Timeout { .. }) if cfg.kill_on_timeout => {
                Some("killed after hard tool execution timeout")
            }
            Err(McpError::Cancelled { .. }) if cfg.kill_on_cancel => {
                Some("killed after caller cancellation (kill_on_cancel)")
            }
            _ => None,
        };

        if let Some(reason) = kill_reason {
            // Remove from active map only if this exact session is still current
            // (never clobbering a concurrent restart_server), and force-kill immediately.
            let was_active = {
                let mut guard = self.active.write().await;
                let matches_current = guard
                    .get(&server_name)
                    .is_some_and(|e| Arc::ptr_eq(&e.session, &session));
                if matches_current {
                    if let Some(removed) = guard.remove(&server_name) {
                        removed.server_cancel.cancel();
                    }
                    true
                } else {
                    false
                }
            };
            let _ = session.shutdown_immediate().await;
            if was_active {
                self.emit_lifecycle(
                    &server_name,
                    ServerLifecycleState::Stopped,
                    Some(reason.to_owned()),
                );
            }
        }

        result
    }

    fn subscribe_events(&self) -> broadcast::Receiver<McpTransparencyEvent> {
        self.event_tx.subscribe()
    }

    async fn shutdown_all(&self) -> McpResult<()> {
        // Atomically rotate `host_cancel`: cancel the old generation to wake all in-flight calls,
        // while installing a fresh token so future `start_server` / `restart_server` calls work.
        let prev_cancel = {
            let mut guard = self.host_cancel.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *guard, CancellationToken::new())
        };
        prev_cancel.cancel();

        let sessions: Vec<(String, ActiveServer)> = {
            let mut guard = self.active.write().await;
            guard.drain().collect()
        };
        let mut first_err: Option<McpError> = None;
        for (name, entry) in sessions {
            entry.server_cancel.cancel();
            if let Err(err) = entry.session.shutdown().await {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
            self.emit_lifecycle(&name, ServerLifecycleState::Stopped, None);
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl Drop for McpSupervisor {
    fn drop(&mut self) {
        if let Ok(guard) = self.host_cancel.lock() {
            guard.cancel();
        }
        // Dropping `self.active` drops every `StdioTransport` -> `ManagedChild` (`KillOnDrop` +
        // `ProcessGroup`/`JobObject`) and aborts every `HttpSseTransport` reader task cleanly.
    }
}
