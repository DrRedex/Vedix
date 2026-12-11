//! WP3 stdio child-process MCP integration tests: lifecycle, stderr streaming, bounded buffers,
//! manual restart, CancellationToken abort, hard timeout, and zero-orphan/zero-zombie cleanup.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use harness_mcp::{
    McpConfig, McpError, McpHost, McpSupervisor, McpTransparencyEvent, MapSecretResolver,
    RecordingEventSink, RpcCallStatus, ToolCallRequest,
};
use serde_json::json;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const MOCK_STDIO_MCP_PY: &str = r#"
import json
import os
import subprocess
import sys
import threading
import time

sys.stderr.write("mock-mcp-stdio: booting\n")
sys.stderr.flush()

cancel_events = {}
lock = threading.Lock()

def send(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def handle_call(req_id, tool_name, args):
    if tool_name == "echo":
        secret_seen = os.environ.get("MOCK_TOOL_SECRET", "")
        sys.stderr.write(f"mock-mcp-stdio: echo called (has_secret={bool(secret_seen)})\n")
        sys.stderr.flush()
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{"type": "text", "text": args.get("text", "")}],
                "isError": False,
                "structuredContent": {"pid": os.getpid(), "has_secret": bool(secret_seen)}
            }
        })
    elif tool_name == "huge_stderr":
        sys.stderr.write("X" * 90000 + "\n")
        sys.stderr.flush()
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"content": [{"type": "text", "text": "emitted"}], "isError": False}
        })
    elif tool_name == "slow_sleep":
        ev = threading.Event()
        with lock:
            cancel_events[req_id] = ev
        duration_s = float(args.get("seconds", 10.0))
        if ev.wait(timeout=duration_s):
            sys.stderr.write(f"mock-mcp-stdio: request {req_id} observed notifications/cancelled\n")
            sys.stderr.flush()
            return
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"content": [{"type": "text", "text": "finished"}], "isError": False}
        })
    elif tool_name == "spawn_grandchild_and_sleep":
        pid_file = args["pid_file"]
        ignore_sigterm = bool(args.get("ignore_sigterm", False))
        code = (
            "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(60)"
            if ignore_sigterm
            else "import time; time.sleep(60)"
        )
        child = subprocess.Popen([sys.executable, "-c", code])
        with open(pid_file, "w") as f:
            f.write(str(child.pid))
        sys.stderr.write(f"mock-mcp-stdio: spawned grandchild pid={child.pid} ignore_sigterm={ignore_sigterm}\n")
        sys.stderr.flush()
        if args.get("return_immediately", False):
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": str(child.pid)}], "isError": False}
            })
            return
        time.sleep(60)
    elif tool_name == "crash_with_stderr":
        sys.stderr.write("FATAL_TRACEBACK_LAST_LINE\n")
        sys.stderr.flush()
        os._exit(7)
    elif tool_name == "rpc_error":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": -32042, "message": "simulated tool failure"}
        })
    else:
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": -32601, "message": f"unknown tool {tool_name}"}
        })

for raw_line in sys.stdin:
    line = raw_line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-stdio-mcp", "version": "0.1.0"}
            }
        })
    elif method == "notifications/initialized":
        sys.stderr.write("mock-mcp-stdio: initialized\n")
        sys.stderr.flush()
    elif method == "notifications/cancelled":
        target_id = params.get("requestId")
        with lock:
            ev = cancel_events.get(target_id)
        if ev is not None:
            ev.set()
        sys.stderr.write(f"mock-mcp-stdio: cancelled {target_id}\n")
        sys.stderr.flush()
    elif method == "ping":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "tools/list":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [
                    {"name": "echo", "description": "Echo text", "inputSchema": {"type": "object"}},
                    {"name": "huge_stderr", "description": "Emit >64KB stderr line", "inputSchema": {"type": "object"}},
                    {"name": "slow_sleep", "description": "Cancellable sleep", "inputSchema": {"type": "object"}},
                    {"name": "spawn_grandchild_and_sleep", "description": "Spawn grandchild", "inputSchema": {"type": "object"}},
                    {"name": "crash_with_stderr", "description": "Crash with exit code 7", "inputSchema": {"type": "object"}},
                    {"name": "rpc_error", "description": "Return JSON-RPC error", "inputSchema": {"type": "object"}}
                ]
            }
        })
    elif method == "tools/call":
        t = threading.Thread(
            target=handle_call,
            args=(req_id, params.get("name"), params.get("arguments") or {}),
            daemon=True,
        )
        t.start()
"#;

fn write_mock_script(dir: &TempDir) -> PathBuf {
    let path = dir.path().join("mock_mcp_stdio.py");
    std::fs::write(&path, MOCK_STDIO_MCP_PY).expect("write mock stdio script");
    path
}

fn process_exists_or_zombie(pid: u32) -> (bool, bool) {
    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{pid}/stat");
        match std::fs::read_to_string(stat_path) {
            Ok(stat) => {
                // Format: "pid (comm) state ..."
                let state = stat
                    .rsplit_once(')')
                    .and_then(|(_, rest)| rest.trim_start().chars().next());
                let is_zombie = state == Some('Z');
                (true, is_zombie)
            }
            Err(_) => (false, false),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        (false, false)
    }
}

async fn wait_for_child_reaped(pid: u32, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    loop {
        let (exists, is_zombie) = process_exists_or_zombie(pid);
        if !exists {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "direct child PID {pid} still exists after {:?} (zombie={is_zombie})",
            max_wait
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Verifies a reparented grandchild process is no longer alive/running.
///
/// Note: After its parent is killed and reaped, Linux reparents a dead grandchild to PID 1;
/// in minimal container sandboxes where PID 1 does not run a subreaper loop until exit, a
/// terminated grandchild may remain briefly in `Z` (zombie, zero memory/CPU/FDs) under PID 1.
async fn wait_for_grandchild_terminated(pid: u32, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    loop {
        let (exists, is_zombie) = process_exists_or_zombie(pid);
        if !exists || is_zombie {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "grandchild PID {pid} is still running after {:?}",
            max_wait
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_file_pid(path: &Path, max_wait: Duration) -> u32 {
    let deadline = Instant::now() + max_wait;
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                return pid;
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for grandchild pid file");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn stdio_toml(script_path: &Path, kill_on_timeout: bool, call_timeout_ms: u64) -> String {
    let script = script_path.to_string_lossy().replace('\\', "\\\\");
    format!(
        r#"
[mcp]
default_startup_timeout_ms = 5000
default_call_timeout_ms = {call_timeout_ms}
health_check_timeout_ms = 2000
shutdown_grace_ms = 200

[mcp.servers.mock_cad]
transport = "stdio"
command = "python3"
args = ["-u", "{script}"]
auto_start = true
call_timeout_ms = {call_timeout_ms}
kill_on_timeout = {kill_on_timeout}
env = {{ PYTHONUNBUFFERED = "1" }}
env_secrets = {{ MOCK_TOOL_SECRET = {{ kind = "env", var = "TEST_MCP_SECRET" }} }}
"#
    )
}

#[tokio::test]
async fn stdio_lifecycle_transparency_bounded_stderr_and_manual_restart() {
    let dir = TempDir::new().unwrap();
    let script = write_mock_script(&dir);

    // Also verify standard `mcpServers` JSON parsing compatibility.
    let json_cfg = json!({
        "mcpServers": {
            "json_srv": {
                "command": "python3",
                "args": ["-u", script.to_string_lossy()]
            }
        }
    });
    let parsed_json = McpConfig::from_json_str(&json_cfg.to_string()).expect("parse mcpServers JSON");
    assert!(parsed_json.servers.contains_key("json_srv"));

    let cfg = McpConfig::from_toml_str(&stdio_toml(&script, false, 5_000)).unwrap();
    let secrets = Arc::new(MapSecretResolver::new().with_env("TEST_MCP_SECRET", "s3cr3t-val"));
    let supervisor = McpSupervisor::with_secret_resolver(cfg, secrets).unwrap();
    let recorder = Arc::new(RecordingEventSink::new());
    supervisor.add_event_sink(Arc::clone(&recorder) as Arc<dyn harness_mcp::McpEventSink>);

    let started = supervisor.start_all().await.expect("start_all");
    assert_eq!(started.len(), 1);
    assert!(started[0].healthy);
    assert_eq!(started[0].tool_count, 6);

    let pid_before = supervisor.server_pid("mock_cad").await.expect("stdio PID");

    let tools = supervisor.list_tools(Some("mock_cad")).await.unwrap();
    assert_eq!(tools.len(), 6);

    // Echo call verifies env_secrets resolution and full JSON-RPC transparency.
    let outcome = supervisor
        .call_tool(
            ToolCallRequest::new("mock_cad", "echo", json!({ "text": "hello-cad" })),
            CancellationToken::new(),
        )
        .await
        .expect("echo tool");
    assert_eq!(outcome.result.content[0]["text"], "hello-cad");
    assert_eq!(outcome.result.structured_content.as_ref().unwrap()["has_secret"], true);
    assert!(outcome.raw_request_json.contains("\"tools/call\""));
    assert!(outcome.raw_response_json.contains("hello-cad"));

    // Oversized >64KB stderr line must be bounded & truncated cleanly without OOM/error.
    let _ = supervisor
        .call_tool(
            ToolCallRequest::new("mock_cad", "huge_stderr", json!({})),
            CancellationToken::new(),
        )
        .await
        .expect("huge_stderr");

    // JSON-RPC error from server must propagate as McpError::JsonRpc.
    let rpc_err = supervisor
        .call_tool(
            ToolCallRequest::new("mock_cad", "rpc_error", json!({})),
            CancellationToken::new(),
        )
        .await
        .expect_err("rpc_error must fail");
    assert!(matches!(rpc_err, McpError::JsonRpc { code: -32042, .. }));

    // Active ping health check
    let health = supervisor.health_check("mock_cad").await;
    assert!(health.healthy);
    assert!(health.latency_ms.is_some());

    // Manual restart spawns a fresh process and reaps the previous PID cleanly.
    let restarted = supervisor.restart_server("mock_cad").await.expect("restart");
    assert!(restarted.healthy);
    let pid_after = supervisor.server_pid("mock_cad").await.expect("new PID");
    assert_ne!(pid_before, pid_after);
    wait_for_child_reaped(pid_before, Duration::from_secs(3)).await;

    // Verify transparency events & GUI TransparencyBlock JSON format
    tokio::time::sleep(Duration::from_millis(50)).await;
    let events = recorder.snapshot();
    let mut saw_req = false;
    let mut saw_resp_ok = false;
    let mut saw_resp_rpc_err = false;
    let mut saw_stderr = false;
    let mut saw_truncated_stderr = false;

    for ev in &events {
        let block = ev.to_transparency_block_json();
        assert!(block.get("kind").is_some());
        assert!(block.get("title").is_some());
        assert!(block.get("body").is_some());

        match ev {
            McpTransparencyEvent::JsonRpcRequestSent {
                tool_name: Some(t), ..
            } if t == "echo" => {
                assert_eq!(block["kind"], "mcp_json_rpc");
                saw_req = true;
            }
            McpTransparencyEvent::JsonRpcResponseReceived {
                tool_name: Some(t),
                outcome: RpcCallStatus::Ok,
                raw_json: Some(raw),
                ..
            } if t == "echo" => {
                assert_eq!(block["kind"], "mcp_json_rpc");
                assert!(raw.contains("hello-cad"));
                saw_resp_ok = true;
            }
            McpTransparencyEvent::JsonRpcResponseReceived {
                outcome: RpcCallStatus::RpcError { code: -32042, .. },
                ..
            } => {
                saw_resp_rpc_err = true;
            }
            McpTransparencyEvent::ServerStderrLine { line, .. } => {
                assert_eq!(block["kind"], "tool_stdout");
                if line.contains("mock-mcp-stdio: booting") {
                    saw_stderr = true;
                }
                if line.ends_with("... [truncated]") {
                    assert!(line.len() <= 64 * 1024 + 32);
                    saw_truncated_stderr = true;
                }
            }
            _ => {}
        }
    }
    assert!(saw_req && saw_resp_ok && saw_resp_rpc_err && saw_stderr && saw_truncated_stderr);

    supervisor.shutdown_all().await.expect("shutdown_all");
    wait_for_child_reaped(pid_after, Duration::from_secs(3)).await;

    // Verify supervisor remains reusable after `shutdown_all()` (fresh `host_cancel` generation).
    let restarted_after_shutdown = supervisor
        .start_server("mock_cad")
        .await
        .expect("start_server after shutdown_all must succeed");
    assert!(restarted_after_shutdown.healthy);
    let pid_reopened = supervisor.server_pid("mock_cad").await.unwrap();
    let echo_again = supervisor
        .call_tool(
            ToolCallRequest::new("mock_cad", "echo", json!({ "text": "post-shutdown" })),
            CancellationToken::new(),
        )
        .await
        .expect("call_tool after shutdown_all + start_server");
    assert_eq!(echo_again.result.content[0]["text"], "post-shutdown");
    supervisor.shutdown_all().await.expect("second shutdown_all");
    wait_for_child_reaped(pid_reopened, Duration::from_secs(3)).await;
}

#[tokio::test]
async fn stdio_cancellation_token_aborts_promptly_and_sends_cancelled_notification() {
    let dir = TempDir::new().unwrap();
    let script = write_mock_script(&dir);
    let cfg = McpConfig::from_toml_str(&stdio_toml(&script, false, 15_000)).unwrap();
    let secrets = Arc::new(MapSecretResolver::new().with_env("TEST_MCP_SECRET", "tok"));
    let supervisor = McpSupervisor::with_secret_resolver(cfg, secrets).unwrap();
    let recorder = Arc::new(RecordingEventSink::new());
    supervisor.add_event_sink(Arc::clone(&recorder) as Arc<dyn harness_mcp::McpEventSink>);

    supervisor.start_all().await.unwrap();

    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        cancel_bg.cancel();
    });

    let started = Instant::now();
    let res = supervisor
        .call_tool(
            ToolCallRequest::new("mock_cad", "slow_sleep", json!({ "seconds": 10.0 })),
            cancel,
        )
        .await;
    let elapsed = started.elapsed();

    assert!(matches!(res, Err(McpError::Cancelled { .. })));
    assert!(
        elapsed < Duration::from_secs(2),
        "cancellation took too long: {elapsed:?}"
    );

    // Wait briefly for server stderr confirming notifications/cancelled arrived
    tokio::time::sleep(Duration::from_millis(150)).await;
    let events = recorder.snapshot();
    assert!(events.iter().any(|ev| matches!(
        ev,
        McpTransparencyEvent::JsonRpcResponseReceived {
            outcome: RpcCallStatus::Cancelled,
            ..
        }
    )));
    assert!(events.iter().any(|ev| matches!(
        ev,
        McpTransparencyEvent::ServerStderrLine { line, .. }
            if line.contains("observed notifications/cancelled")
    )));

    let pid = supervisor.server_pid("mock_cad").await.unwrap();
    supervisor.shutdown_all().await.unwrap();
    wait_for_child_reaped(pid, Duration::from_secs(3)).await;
}

#[tokio::test]
async fn stdio_hard_timeout_and_drop_kill_entire_process_tree_without_zombies() {
    let dir = TempDir::new().unwrap();
    let script = write_mock_script(&dir);

    // 1. Hard timeout with `kill_on_timeout = true` kills both child and grandchild process tree.
    let cfg = McpConfig::from_toml_str(&stdio_toml(&script, true, 300)).unwrap();
    let secrets = Arc::new(MapSecretResolver::new().with_env("TEST_MCP_SECRET", "tok"));
    let supervisor = McpSupervisor::with_secret_resolver(cfg, secrets.clone()).unwrap();
    let recorder = Arc::new(RecordingEventSink::new());
    supervisor.add_event_sink(Arc::clone(&recorder) as Arc<dyn harness_mcp::McpEventSink>);

    supervisor.start_all().await.unwrap();
    let child_pid = supervisor.server_pid("mock_cad").await.unwrap();
    let pid_file_1 = dir.path().join("grandchild1.pid");

    let timeout_res = supervisor
        .call_tool(
            ToolCallRequest::new(
                "mock_cad",
                "spawn_grandchild_and_sleep",
                json!({ "pid_file": pid_file_1.to_string_lossy() }),
            ),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(timeout_res, Err(McpError::Timeout { .. })));
    assert!(recorder.snapshot().iter().any(|ev| matches!(
        ev,
        McpTransparencyEvent::JsonRpcResponseReceived {
            outcome: RpcCallStatus::TimedOut,
            ..
        }
    )));

    let grandchild_pid_1 = wait_for_file_pid(&pid_file_1, Duration::from_secs(2)).await;
    wait_for_child_reaped(child_pid, Duration::from_secs(3)).await;
    wait_for_grandchild_terminated(grandchild_pid_1, Duration::from_secs(3)).await;

    // 2. Dropping `McpSupervisor` directly (simulating abrupt app exit) still kills entire process tree!
    let cfg_drop = McpConfig::from_toml_str(&stdio_toml(&script, false, 15_000)).unwrap();
    let sup_drop = McpSupervisor::with_secret_resolver(cfg_drop, secrets).unwrap();
    sup_drop.start_all().await.unwrap();
    let child_pid_2 = sup_drop.server_pid("mock_cad").await.unwrap();
    let pid_file_2 = dir.path().join("grandchild2.pid");

    let sup_arc = Arc::new(sup_drop);
    let sup_bg = Arc::clone(&sup_arc);
    let pid_file_2_str = pid_file_2.to_string_lossy().into_owned();
    let call_task = tokio::spawn(async move {
        let _ = sup_bg
            .call_tool(
                ToolCallRequest::new(
                    "mock_cad",
                    "spawn_grandchild_and_sleep",
                    json!({ "pid_file": pid_file_2_str }),
                ),
                CancellationToken::new(),
            )
            .await;
    });

    let grandchild_pid_2 = wait_for_file_pid(&pid_file_2, Duration::from_secs(3)).await;
    call_task.abort();
    let _ = call_task.await;
    drop(sup_arc);

    wait_for_child_reaped(child_pid_2, Duration::from_secs(3)).await;
    wait_for_grandchild_terminated(grandchild_pid_2, Duration::from_secs(3)).await;

    // 3. SIGTERM-ignoring grandchild + graceful `stop_server` (leader exits immediately on EOF,
    //    follow-up group SIGKILL must still sweep the SIGTERM-ignoring grandchild!) + crash stderr drain.
    let cfg_sigign = McpConfig::from_toml_str(&stdio_toml(&script, false, 5_000)).unwrap();
    let secrets_sigign = Arc::new(MapSecretResolver::new().with_env("TEST_MCP_SECRET", "tok"));
    let sup_sigign = McpSupervisor::with_secret_resolver(cfg_sigign, secrets_sigign).unwrap();
    let rec_sigign = Arc::new(RecordingEventSink::new());
    sup_sigign.add_event_sink(Arc::clone(&rec_sigign) as Arc<dyn harness_mcp::McpEventSink>);
    sup_sigign.start_all().await.unwrap();

    let child_pid_3 = sup_sigign.server_pid("mock_cad").await.unwrap();
    let pid_file_3 = dir.path().join("grandchild_sigign.pid");
    let _ = sup_sigign
        .call_tool(
            ToolCallRequest::new(
                "mock_cad",
                "spawn_grandchild_and_sleep",
                json!({
                    "pid_file": pid_file_3.to_string_lossy(),
                    "ignore_sigterm": true,
                    "return_immediately": true
                }),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("spawn sigterm-ignoring grandchild");
    let grandchild_pid_3 = wait_for_file_pid(&pid_file_3, Duration::from_secs(2)).await;

    sup_sigign.stop_server("mock_cad").await.unwrap();
    wait_for_child_reaped(child_pid_3, Duration::from_secs(3)).await;
    wait_for_grandchild_terminated(grandchild_pid_3, Duration::from_secs(3)).await;

    // 4. Spontaneous crash reaps child immediately, preserves final stderr line, and reports exit code 7.
    sup_sigign.start_server("mock_cad").await.unwrap();
    let crash_pid = sup_sigign.server_pid("mock_cad").await.unwrap();
    let _ = sup_sigign
        .call_tool(
            ToolCallRequest::new("mock_cad", "crash_with_stderr", json!({})),
            CancellationToken::new(),
        )
        .await;
    wait_for_child_reaped(crash_pid, Duration::from_secs(3)).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let crash_events = rec_sigign.snapshot();
    assert!(crash_events.iter().any(|ev| matches!(
        ev,
        McpTransparencyEvent::ServerStderrLine { line, .. }
            if line.contains("FATAL_TRACEBACK_LAST_LINE")
    )));
    assert!(crash_events.iter().any(|ev| matches!(
        ev,
        McpTransparencyEvent::ServerLifecycle {
            state: harness_mcp::ServerLifecycleState::Exited { code: Some(7) },
            ..
        }
    )));
}

/// WP7 adversarial: `kill_on_cancel = true` must group-kill a SIGTERM-ignoring grandchild,
/// reap the leader, invalidate the cached session, and transparently respawn on the next call.
#[tokio::test]
async fn stdio_cancel_with_kill_on_cancel_kills_process_group_and_respawns() {
    let dir = TempDir::new().unwrap();
    let script = write_mock_script(&dir);

    let mut toml = stdio_toml(&script, false, 60_000);
    toml.push_str("kill_on_cancel = true\n");
    let cfg = McpConfig::from_toml_str(&toml).expect("parse kill_on_cancel config");
    assert!(cfg.servers["mock_cad"].kill_on_cancel);

    let secrets = Arc::new(MapSecretResolver::new().with_env("TEST_MCP_SECRET", "tok"));
    let supervisor = McpSupervisor::with_secret_resolver(cfg, secrets).unwrap();
    let recorder = Arc::new(RecordingEventSink::new());
    supervisor.add_event_sink(Arc::clone(&recorder) as Arc<dyn harness_mcp::McpEventSink>);

    supervisor.start_all().await.unwrap();
    let first_pid = supervisor.server_pid("mock_cad").await.unwrap();

    let pid_file = dir.path().join("cancel_grandchild.pid");
    let pid_file_bg = pid_file.clone();
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    let canceller = tokio::spawn(async move {
        // Cancel only once the mock tool has actually spawned its grandchild.
        for _ in 0..500 {
            if std::fs::read_to_string(&pid_file_bg).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel_bg.cancel();
    });

    let started = Instant::now();
    let res = supervisor
        .call_tool(
            ToolCallRequest::new(
                "mock_cad",
                "spawn_grandchild_and_sleep",
                json!({
                    "pid_file": pid_file.to_string_lossy(),
                    "ignore_sigterm": true,
                    "return_immediately": false
                }),
            ),
            cancel,
        )
        .await;
    let elapsed = started.elapsed();
    canceller.await.unwrap();

    assert!(matches!(res, Err(McpError::Cancelled { .. })));
    assert!(
        elapsed < Duration::from_secs(5),
        "kill_on_cancel teardown took too long: {elapsed:?}"
    );

    let grandchild_pid = wait_for_file_pid(&pid_file, Duration::from_secs(2)).await;
    wait_for_grandchild_terminated(grandchild_pid, Duration::from_secs(5)).await;
    wait_for_child_reaped(first_pid, Duration::from_secs(5)).await;
    assert!(supervisor.server_pid("mock_cad").await.is_none());

    // Next call must transparently respawn a fresh session and succeed.
    let echo = supervisor
        .call_tool(
            ToolCallRequest::new("mock_cad", "echo", json!({ "text": "after-cancel" })),
            CancellationToken::new(),
        )
        .await
        .expect("auto-respawn after kill_on_cancel");
    assert_eq!(echo.result.content[0]["text"], "after-cancel");
    let second_pid = supervisor.server_pid("mock_cad").await.unwrap();
    assert_ne!(first_pid, second_pid, "respawn must create a fresh process");

    let events = recorder.snapshot();
    assert!(events.iter().any(|ev| matches!(
        ev,
        McpTransparencyEvent::ServerLifecycle {
            state: harness_mcp::ServerLifecycleState::Stopped,
            detail: Some(detail),
            ..
        } if detail.contains("kill_on_cancel")
    )));

    supervisor.shutdown_all().await.unwrap();
    wait_for_child_reaped(second_pid, Duration::from_secs(5)).await;
}
