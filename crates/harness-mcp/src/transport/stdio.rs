//! `stdio` MCP child-process transport with bounded framing, live stderr streaming,
//! non-blocking cancellation, spontaneous crash reaping, and process-tree cleanup.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::{McpError, McpResult};
use crate::events::{McpEventSink, McpTransparencyEvent, ServerLifecycleState};
use crate::jsonrpc::{extract_response_id, JsonRpcId};
use crate::secrets::SecretString;
use crate::transport::process_guard::ManagedChild;
use crate::transport::{
    read_bounded_line, McpTransport, MAX_STDERR_LINE_BYTES, MAX_STDIO_FRAME_BYTES,
};

const OUTBOUND_CHANNEL_CAPACITY: usize = 256;
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_millis(100);

/// MCP transport communicating with a local child process via newline-delimited JSON-RPC 2.0.
pub struct StdioTransport {
    server_name: String,
    pid: Option<u32>,
    alive: Arc<AtomicBool>,
    shutdown_grace: Duration,
    shutdown_token: CancellationToken,
    stderr_cancel: CancellationToken,
    outbound_tx: StdMutex<Option<mpsc::Sender<String>>>,
    pending: Arc<StdMutex<HashMap<JsonRpcId, oneshot::Sender<McpResult<String>>>>>,
    child: Arc<Mutex<Option<ManagedChild>>>,
    io_tasks: Mutex<Vec<JoinHandle<()>>>,
    stderr_task: Mutex<Option<JoinHandle<()>>>,
}

impl StdioTransport {
    /// Spawns a stdio MCP child process and launches dedicated stdin writer, stdout reader,
    /// and stderr log-streaming tasks.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        server_name: String,
        command: &str,
        args: &[String],
        cwd: Option<&Path>,
        env: &BTreeMap<String, String>,
        env_secrets: &BTreeMap<String, SecretString>,
        shutdown_grace: Duration,
        sink: Arc<dyn McpEventSink>,
    ) -> McpResult<Self> {
        let spawned = ManagedChild::spawn(&server_name, command, args, cwd, env, env_secrets)?;
        let pid = spawned.pid;
        let alive = Arc::new(AtomicBool::new(true));
        let shutdown_token = CancellationToken::new();
        let stderr_cancel = CancellationToken::new();
        let pending: Arc<StdMutex<HashMap<JsonRpcId, oneshot::Sender<McpResult<String>>>>> =
            Arc::new(StdMutex::new(HashMap::new()));
        let child_slot = Arc::new(Mutex::new(Some(spawned.child)));

        let (outbound_tx, mut outbound_rx) = mpsc::channel::<String>(OUTBOUND_CHANNEL_CAPACITY);

        // 1. Dedicated stdin writer task: drops stdin cleanly on shutdown_token cancellation.
        let writer_server = server_name.clone();
        let writer_alive = Arc::clone(&alive);
        let writer_pending = Arc::clone(&pending);
        let writer_shutdown = shutdown_token.clone();
        let mut stdin = spawned.stdin;
        let writer_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = writer_shutdown.cancelled() => {
                        break;
                    }
                    maybe_frame = outbound_rx.recv() => {
                        let Some(frame) = maybe_frame else {
                            break;
                        };
                        let mut line = frame;
                        if !line.ends_with('\n') {
                            line.push('\n');
                        }
                        let write_res = tokio::select! {
                            biased;
                            () = writer_shutdown.cancelled() => break,
                            res = async {
                                stdin.write_all(line.as_bytes()).await?;
                                stdin.flush().await
                            } => res,
                        };
                        if let Err(err) = write_res {
                            writer_alive.store(false, Ordering::SeqCst);
                            fail_all_pending(
                                &writer_pending,
                                &writer_server,
                                format!("stdin write failed: {err}"),
                            );
                            break;
                        }
                    }
                }
            }
            drop(stdin);
        });

        // 2. Dedicated stdout JSON-RPC frame reader task (bounded to MAX_STDIO_FRAME_BYTES).
        let reader_server = server_name.clone();
        let reader_alive = Arc::clone(&alive);
        let reader_pending = Arc::clone(&pending);
        let reader_sink = Arc::clone(&sink);
        let reader_shutdown = shutdown_token.clone();
        let reader_child = Arc::clone(&child_slot);
        let mut stdout_reader = BufReader::new(spawned.stdout);
        let stdout_handle = tokio::spawn(async move {
            loop {
                let read_res = tokio::select! {
                    biased;
                    () = reader_shutdown.cancelled() => break,
                    res = read_bounded_line(&mut stdout_reader, MAX_STDIO_FRAME_BYTES) => res,
                };

                match read_res {
                    Ok(Some(bounded)) => {
                        if bounded.truncated {
                            fail_all_pending(
                                &reader_pending,
                                &reader_server,
                                format!(
                                    "stdout JSON-RPC frame exceeded maximum size of {MAX_STDIO_FRAME_BYTES} bytes"
                                ),
                            );
                            continue;
                        }
                        if bounded.bytes.is_empty() {
                            continue;
                        }
                        let raw_line = String::from_utf8_lossy(&bounded.bytes).into_owned();
                        let trimmed = raw_line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Some(id) = extract_response_id(trimmed) {
                            let waiter = reader_pending
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&id);
                            if let Some(tx) = waiter {
                                let _ = tx.send(Ok(trimmed.to_owned()));
                            }
                        } else if serde_json::from_str::<serde_json::Value>(trimmed).is_err() {
                            // Surface stray non-JSON stdout diagnostic lines rather than hiding them.
                            reader_sink.on_event(McpTransparencyEvent::ServerStderrLine {
                                timestamp: Utc::now(),
                                server_name: reader_server.clone(),
                                line: format!("[stdout diagnostic] {trimmed}"),
                            });
                        } else {
                            tracing::debug!(
                                server = %reader_server,
                                frame = %trimmed,
                                "received JSON-RPC notification from stdio MCP server"
                            );
                        }
                    }
                    Ok(None) => {
                        // EOF: child closed stdout / exited spontaneously.
                        reader_alive.store(false, Ordering::SeqCst);
                        fail_all_pending(
                            &reader_pending,
                            &reader_server,
                            "MCP stdio child closed stdout (process exited)".to_owned(),
                        );
                        if !reader_shutdown.is_cancelled() {
                            // Reap the exited child immediately so it never lingers as a zombie
                            // and capture its real OS exit code.
                            let mut exit_code = None;
                            if let Some(mut managed) = reader_child.lock().await.take() {
                                if let Some(status) =
                                    managed.terminate_and_reap(Duration::from_millis(50)).await
                                {
                                    exit_code = status.code();
                                }
                            }
                            reader_sink.on_event(McpTransparencyEvent::ServerLifecycle {
                                timestamp: Utc::now(),
                                server_name: reader_server.clone(),
                                state: ServerLifecycleState::Exited { code: exit_code },
                                detail: Some("stdout EOF observed".to_owned()),
                            });
                        }
                        break;
                    }
                    Err(err) => {
                        reader_alive.store(false, Ordering::SeqCst);
                        fail_all_pending(
                            &reader_pending,
                            &reader_server,
                            format!("stdout read error: {err}"),
                        );
                        reader_sink.on_event(McpTransparencyEvent::ServerStderrLine {
                            timestamp: Utc::now(),
                            server_name: reader_server.clone(),
                            line: format!("[stdout read error] {err}"),
                        });
                        break;
                    }
                }
            }
        });

        // 3. Dedicated stderr log-streaming task emitting McpTransparencyEvent::ServerStderrLine immediately.
        // Uses its own `stderr_cancel` token so shutdown can drain final crash/exit stderr lines before aborting.
        let stderr_server = server_name.clone();
        let stderr_sink = Arc::clone(&sink);
        let stderr_stop = stderr_cancel.clone();
        let mut stderr_reader = BufReader::new(spawned.stderr);
        let stderr_handle = tokio::spawn(async move {
            loop {
                let read_res = tokio::select! {
                    biased;
                    () = stderr_stop.cancelled() => break,
                    res = read_bounded_line(&mut stderr_reader, MAX_STDERR_LINE_BYTES) => res,
                };
                match read_res {
                    Ok(Some(bounded)) => {
                        let mut line = String::from_utf8_lossy(&bounded.bytes).into_owned();
                        if bounded.truncated {
                            line.push_str(" ... [truncated]");
                        }
                        stderr_sink.on_event(McpTransparencyEvent::ServerStderrLine {
                            timestamp: Utc::now(),
                            server_name: stderr_server.clone(),
                            line,
                        });
                    }
                    Ok(None) => break,
                    Err(err) => {
                        stderr_sink.on_event(McpTransparencyEvent::ServerStderrLine {
                            timestamp: Utc::now(),
                            server_name: stderr_server.clone(),
                            line: format!("[stderr read error] {err}"),
                        });
                        break;
                    }
                }
            }
        });

        Ok(Self {
            server_name,
            pid,
            alive,
            shutdown_grace,
            shutdown_token,
            stderr_cancel,
            outbound_tx: StdMutex::new(Some(outbound_tx)),
            pending,
            child: child_slot,
            io_tasks: Mutex::new(vec![writer_handle, stdout_handle]),
            stderr_task: Mutex::new(Some(stderr_handle)),
        })
    }

    fn get_sender(&self) -> McpResult<mpsc::Sender<String>> {
        self.outbound_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| McpError::Transport {
                server: self.server_name.clone(),
                message: "stdio transport is shut down".to_owned(),
            })
    }

    async fn shutdown_with_grace(&self, grace: Duration) -> McpResult<()> {
        self.alive.store(false, Ordering::SeqCst);
        // Drop sender first so stdin closes cleanly.
        self.outbound_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.shutdown_token.cancel();

        fail_all_pending(
            &self.pending,
            &self.server_name,
            "MCP stdio server shut down".to_owned(),
        );

        if let Some(mut managed) = self.child.lock().await.take() {
            let _ = managed.terminate_and_reap(grace).await;
        }

        let io_handles: Vec<JoinHandle<()>> = {
            let mut guard = self.io_tasks.lock().await;
            std::mem::take(&mut *guard)
        };
        for handle in io_handles {
            handle.abort();
            let _ = handle.await;
        }

        // Allow stderr reader to finish draining any final buffered lines until pipe EOF.
        if let Some(mut stderr_handle) = self.stderr_task.lock().await.take() {
            if tokio::time::timeout(STDERR_DRAIN_TIMEOUT, &mut stderr_handle)
                .await
                .is_err()
            {
                self.stderr_cancel.cancel();
                stderr_handle.abort();
                let _ = stderr_handle.await;
            }
        } else {
            self.stderr_cancel.cancel();
        }

        Ok(())
    }
}

#[async_trait]
impl McpTransport for StdioTransport {
    async fn send_request(
        &self,
        id: JsonRpcId,
        raw_frame: String,
        cancel: CancellationToken,
    ) -> McpResult<String> {
        if cancel.is_cancelled() {
            return Err(McpError::Cancelled {
                server: self.server_name.clone(),
                method: "request".to_owned(),
            });
        }
        if !self.is_alive() {
            return Err(McpError::ServerNotRunning(self.server_name.clone()));
        }

        let tx = self.get_sender()?;
        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(id.clone(), resp_tx);
        }

        // Enqueue outbound frame without blocking forever on a full pipe if cancelled.
        let send_res = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                return Err(McpError::Cancelled {
                    server: self.server_name.clone(),
                    method: "request".to_owned(),
                });
            }
            () = self.shutdown_token.cancelled() => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                return Err(McpError::Transport {
                    server: self.server_name.clone(),
                    message: "stdio transport shut down while enqueuing request".to_owned(),
                });
            }
            res = tx.send(raw_frame) => res,
        };

        if send_res.is_err() {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Err(McpError::Transport {
                server: self.server_name.clone(),
                message: "stdio writer channel closed".to_owned(),
            });
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                Err(McpError::Cancelled {
                    server: self.server_name.clone(),
                    method: "request".to_owned(),
                })
            }
            () = self.shutdown_token.cancelled() => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                Err(McpError::Transport {
                    server: self.server_name.clone(),
                    message: "stdio transport shut down while awaiting response".to_owned(),
                })
            }
            resp = resp_rx => {
                match resp {
                    Ok(inner) => inner,
                    Err(_) => Err(McpError::Transport {
                        server: self.server_name.clone(),
                        message: "response channel dropped (child exited)".to_owned(),
                    }),
                }
            }
        }
    }

    async fn send_notification(&self, raw_frame: String) -> McpResult<()> {
        if !self.is_alive() {
            return Err(McpError::ServerNotRunning(self.server_name.clone()));
        }
        let tx = self.get_sender()?;
        // Short bounded timeout so notifications (e.g. `notifications/cancelled`) never hang on a dead pipe.
        match tokio::time::timeout(Duration::from_millis(200), tx.send(raw_frame)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(McpError::Transport {
                server: self.server_name.clone(),
                message: "stdio writer channel closed".to_owned(),
            }),
            Err(_) => Err(McpError::Transport {
                server: self.server_name.clone(),
                message: "timed out queuing notification to stalled stdio pipe".to_owned(),
            }),
        }
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && !self.shutdown_token.is_cancelled()
    }

    fn process_id(&self) -> Option<u32> {
        self.pid
    }

    async fn shutdown(&self) -> McpResult<()> {
        self.shutdown_with_grace(self.shutdown_grace).await
    }

    async fn shutdown_immediate(&self) -> McpResult<()> {
        self.shutdown_with_grace(Duration::ZERO).await
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        self.shutdown_token.cancel();
        self.stderr_cancel.cancel();
        if let Ok(mut guard) = self.outbound_tx.lock() {
            guard.take();
        }
        if let Ok(mut tasks) = self.io_tasks.try_lock() {
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
        if let Ok(mut stderr_guard) = self.stderr_task.try_lock() {
            if let Some(handle) = stderr_guard.take() {
                handle.abort();
            }
        }
        // If `shutdown().await` was not called before drop, send group-wide SIGKILL synchronously
        // right now and reap asynchronously on the active Tokio runtime so zero zombies remain.
        if let Ok(mut child_guard) = self.child.try_lock() {
            if let Some(mut managed) = child_guard.take() {
                managed.start_kill_now();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let _ = managed.wait_reap().await;
                    });
                }
            }
        }
    }
}

fn fail_all_pending(
    pending: &StdMutex<HashMap<JsonRpcId, oneshot::Sender<McpResult<String>>>>,
    server_name: &str,
    message: String,
) {
    let drained: Vec<oneshot::Sender<McpResult<String>>> = {
        let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain().map(|(_, tx)| tx).collect()
    };
    for tx in drained {
        let _ = tx.send(Err(McpError::Transport {
            server: server_name.to_owned(),
            message: message.clone(),
        }));
    }
}
