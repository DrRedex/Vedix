//! WP7 adversarial integration tests for the Rust Tier 2 orchestration bridge.
//!
//! Each test spawns a real `McpSupervisor` around a local Python stdio solver mock, uses the real
//! `ResourceScheduler` + `LocalInferenceGate`, and records persistence calls through a mock
//! `StageStorePort`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use harness_core::{
    Artifact, ArtifactId, Blake3Hash, CriticalityTier, Decision, Domain, Iteration,
    IterationId, Message, OrchestratorError, Project, ProjectId, Stage,
    StageArtifactWrite, StageDecisionWrite, StageMessageWrite, StageStorePort,
    StageVerificationWrite, Thread, ThreadId, ThreadStatus, TransitionOutcome, Verification,
    VerificationId, VerificationStatus,
};
use harness_llm::LocalInferenceGate;
use harness_mcp::{
    CallCorrelation, McpConfig, McpHost, McpServerConfig, McpSupervisor, TransportConfig,
};
use harness_render::ColorMapKind;
use harness_verify::{
    check_solver_health, run_tier2_simulation, GeometryUnit, ResourceLimits, ResourceScheduler,
    SolverBackend, SolverBoundaryCondition, SolverColorMap, SolverGeometrySpec, SolverLimitsSpec,
    SolverMaterialSpec, SolverOutputSpec, SolverScalarKind, SolverSpecV1, SchedulerError,
    Tier2SimulationRequest, VerifyError,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MOCK_SOLVER_PY: &str = r#"
import json
import os
import subprocess
import sys
import threading
import time

MODE = os.environ.get("MOCK_SOLVER_MODE", "success")
PID_FILE = os.environ.get("MOCK_PID_FILE", "")
STAGING_FILE = os.environ.get("MOCK_STAGING_FILE", "")
LIMIT_FILE = os.environ.get("MOCK_LIMIT_FILE", "")
CALLED_FILE = os.environ.get("MOCK_CALLED_FILE", "")
STARTED_FILE = os.environ.get("MOCK_STARTED_FILE", "")
SLEEP_SEC = float(os.environ.get("MOCK_SLEEP_SEC", "0.6"))

lock = threading.Lock()


def send(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()


def write_file(path, text):
    if path:
        with open(path, "w", encoding="utf-8") as handle:
            handle.write(text)


def descriptor(kind, filename, mime, staging_dir, blake3_hex=None):
    path = os.path.join(staging_dir, filename)
    size = os.path.getsize(path)
    item = {
        "kind": kind,
        "logical_name": filename,
        "filename": filename,
        "mime_type": mime,
        "size_bytes": size,
        "staging_path": path,
        "inline_utf8": None,
    }
    if blake3_hex is not None:
        item["blake3_hex"] = blake3_hex
    return item


def scalar_payload():
    if MODE == "vertex_mismatch":
        return {
            "per_mesh_scalars": [[1.0, 2.0]],
            "min_value": 1.0,
            "max_value": 2.0,
            "unit_label": "Pa",
            "colormap": "Viridis",
            "field_name": "von_mises_stress",
        }
    if MODE == "nan_scalar":
        # Valid JSON numeric literal that overflows f32 to +inf when deserialized by the bridge.
        return {
            "per_mesh_scalars": [[1.0, 1.0e39, 3.0]],
            "min_value": 1.0,
            "max_value": 3.0,
            "unit_label": "Pa",
            "colormap": "Viridis",
            "field_name": "von_mises_stress",
        }
    return {
        "per_mesh_scalars": [[1.0, 2.0, 3.0], [4.0, 5.0, 6.0]],
        "min_value": 1.0,
        "max_value": 6.0,
        "unit_label": "Pa",
        "colormap": "Viridis",
        "field_name": "von_mises_stress",
    }


def handle_health(req_id):
    send({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": {
            "content": [{"type": "text", "text": "health"}],
            "isError": False,
            "structuredContent": {
                "ok": True,
                "gmsh_available": True,
                "ccx_available": True,
                "ngspice_available": False,
                "openfoam_available": False,
                "bwrap_available": True,
                "bwrap_path": "/usr/bin/bwrap",
                "allow_unsandboxed_dev": False,
                "versions": {"mock-solver": "1.0"},
            },
        },
    })


def handle_run(req_id, args):
    write_file(CALLED_FILE, "called\n")
    spec = args.get("spec") or {}
    limits = spec.get("limits") or {}
    if LIMIT_FILE:
        with open(LIMIT_FILE, "w", encoding="utf-8") as handle:
            json.dump(limits, handle)

    if MODE == "toolchain_missing":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{"type": "text", "text": "missing toolchain"}],
                "isError": True,
                "structuredContent": {
                    "ok": False,
                    "error_code": "TOOLCHAIN_MISSING",
                    "code": "TOOLCHAIN_MISSING",
                    "message": "mock gmsh/ccx missing",
                },
            },
        })
        return

    if MODE == "cancel":
        code = "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(60)"
        child = subprocess.Popen([sys.executable, "-c", code])
        write_file(PID_FILE, f"parent={os.getpid()}\nchild={child.pid}\n")
        time.sleep(60)
        return

    staging_dir = args["staging_dir"]
    os.makedirs(staging_dir, exist_ok=True)
    write_file(STAGING_FILE, staging_dir)
    write_file(STARTED_FILE, "started\n")

    with open(os.path.join(staging_dir, "solver_spec.json"), "w", encoding="utf-8") as handle:
        handle.write('{"mock":true}')
    with open(os.path.join(staging_dir, "solver.log"), "w", encoding="utf-8") as handle:
        handle.write("mock solver log\n")

    scalar = scalar_payload()
    scalar_bytes = json.dumps(scalar, separators=(",", ":")).encode("utf-8")
    scalar_path = os.path.join(staging_dir, "scalar_field.json")
    if MODE == "symlink_escape":
        outside = os.path.join(os.path.dirname(staging_dir), "outside_scalar.json")
        with open(outside, "wb") as handle:
            handle.write(scalar_bytes)
        os.symlink(outside, scalar_path)
    else:
        with open(scalar_path, "wb") as handle:
            handle.write(scalar_bytes)

    descriptors = [
        descriptor("solver_spec", "solver_spec.json", "application/json", staging_dir),
        descriptor(
            "solver_log",
            "solver.log",
            "text/plain",
            staging_dir,
            "0" * 64 if MODE == "hash_mismatch" else None,
        ),
        descriptor("scalar_field", "scalar_field.json", "application/json", staging_dir),
    ]

    time.sleep(SLEEP_SEC)
    send({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": {
            "content": [{"type": "text", "text": "simulated"}],
            "isError": False,
            "structuredContent": {
                "ok": True,
                "backend": "calculix_structural",
                "sandbox_mode": "bwrap",
                "duration_ms": 42,
                "converged": MODE != "non_converged",
                "summary_metrics_si": {"max_von_mises_stress_pa": 6.0, "node_count": 3},
                "scalar_field": scalar,
                "artifacts": descriptors,
            },
        },
    })


def handle_call(req_id, tool_name, args):
    if tool_name == "solver_check_health":
        handle_health(req_id)
    elif tool_name == "solver_run_simulation":
        handle_run(req_id, args)
    else:
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": -32601, "message": f"unknown tool {tool_name}"},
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
                "serverInfo": {"name": "mock-solver", "version": "0.1.0"},
            },
        })
    elif method == "notifications/initialized":
        pass
    elif method == "notifications/cancelled":
        pass
    elif method == "ping":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "tools/list":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [
                    {
                        "name": "solver_check_health",
                        "description": "mock health",
                        "inputSchema": {"type": "object"},
                    },
                    {
                        "name": "solver_run_simulation",
                        "description": "mock solver",
                        "inputSchema": {"type": "object"},
                    },
                ]
            },
        })
    elif method == "tools/call":
        threading.Thread(
            target=handle_call,
            args=(req_id, params.get("name"), params.get("arguments") or {}),
            daemon=True,
        ).start()
"#;

#[derive(Clone)]
struct StoredArtifact {
    write: StageArtifactWrite,
    artifact: Artifact,
}

struct MockStore {
    target_hash: Blake3Hash,
    artifacts: Mutex<Vec<StoredArtifact>>,
    verifications: Mutex<Vec<Verification>>,
}

impl MockStore {
    fn new(target_hash: Blake3Hash) -> Self {
        Self {
            target_hash,
            artifacts: Mutex::new(Vec::new()),
            verifications: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl StageStorePort for MockStore {
    async fn get_project(&self, _id: ProjectId) -> Result<Project, OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn get_iteration(&self, _id: IterationId) -> Result<Iteration, OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn list_iterations_for_project(
        &self,
        _project_id: ProjectId,
    ) -> Result<Vec<Iteration>, OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn active_decisions_at_stage(
        &self,
        _iteration_id: IterationId,
        _up_to_stage: Stage,
    ) -> Result<Vec<Decision>, OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn list_artifacts_for_iteration(
        &self,
        _iteration_id: IterationId,
        _stage: Option<Stage>,
    ) -> Result<Vec<Artifact>, OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn read_cas_bytes(&self, _hash: &Blake3Hash) -> Result<Vec<u8>, OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn store_artifact_bytes(
        &self,
        input: StageArtifactWrite,
    ) -> Result<Artifact, OrchestratorError> {
        let artifact = Artifact {
            id: ArtifactId::new(),
            iteration_id: input.iteration_id,
            stage: input.stage,
            domain: input.domain,
            kind: input.kind.clone(),
            logical_name: input.logical_name.clone(),
            blake3_hash: Blake3Hash::from_bytes(*blake3::hash(&input.bytes).as_bytes()),
            size_bytes: u64::try_from(input.bytes.len()).unwrap_or(u64::MAX),
            file_path: input.file_path.clone(),
            metadata_json: input.metadata_json.clone(),
            origin_artifact_id: None,
            created_at: Utc::now(),
        };
        self.artifacts
            .lock()
            .expect("mock store artifacts mutex")
            .push(StoredArtifact {
                write: input,
                artifact: artifact.clone(),
            });
        Ok(artifact)
    }

    async fn list_threads_for_iteration(
        &self,
        _iteration_id: IterationId,
        _stage: Option<Stage>,
    ) -> Result<Vec<Thread>, OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn create_thread(
        &self,
        _iteration_id: IterationId,
        _stage: Stage,
        _domain: Domain,
        _title: String,
    ) -> Result<Thread, OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn update_thread_status(
        &self,
        _thread_id: ThreadId,
        _status: ThreadStatus,
    ) -> Result<Thread, OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn append_message(
        &self,
        _input: StageMessageWrite,
    ) -> Result<Message, OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn commit_decision(
        &self,
        _input: StageDecisionWrite,
    ) -> Result<Decision, OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn advance_iteration_stage(
        &self,
        _iteration_id: IterationId,
        _required_domains: &[Domain],
    ) -> Result<(Iteration, TransitionOutcome), OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn branch_iteration(
        &self,
        _parent_id: IterationId,
        _branch_stage: Stage,
        _new_version_tag: String,
    ) -> Result<Iteration, OrchestratorError> {
        unimplemented!("mock store")
    }

    async fn record_verification(
        &self,
        input: StageVerificationWrite,
    ) -> Result<Verification, OrchestratorError> {
        let verification = Verification {
            id: VerificationId::new(),
            artifact_id: input.artifact_id,
            artifact_blake3_hash: self.target_hash.clone(),
            tier: input.tier,
            status: input.status,
            passed: input.status.is_passing(),
            metrics_json: input.metrics_json,
            report_md: input.report_md,
            executed_at: Utc::now(),
        };
        self.verifications
            .lock()
            .expect("mock store verifications mutex")
            .push(verification.clone());
        Ok(verification)
    }

    async fn list_verifications_for_iteration(
        &self,
        _iteration_id: IterationId,
    ) -> Result<Vec<Verification>, OrchestratorError> {
        unimplemented!("mock store")
    }
}

fn python_bin() -> String {
    std::env::var("PYTHON").unwrap_or_else(|_| "python3".to_owned())
}

fn mock_supervisor(mode: &str, dir: &TempDir, extra_env: &[(&str, String)]) -> McpSupervisor {
    let script = dir.path().join("mock_solver.py");
    fs::write(&script, MOCK_SOLVER_PY).expect("write mock solver");

    let mut env = BTreeMap::new();
    env.insert("MOCK_SOLVER_MODE".to_owned(), mode.to_owned());
    for (key, value) in extra_env {
        env.insert((*key).to_owned(), value.clone());
    }

    let config = McpConfig {
        servers: BTreeMap::from([(
            "solver".to_owned(),
            McpServerConfig {
                auto_start: true,
                startup_timeout_ms: Some(10_000),
                call_timeout_ms: Some(30_000),
                kill_on_timeout: true,
                kill_on_cancel: true,
                transport: TransportConfig::Stdio {
                    command: python_bin(),
                    args: vec!["-u".to_owned(), script.to_string_lossy().into_owned()],
                    cwd: None,
                    env,
                    env_secrets: BTreeMap::new(),
                },
            },
        )]),
        ..McpConfig::default()
    };
    McpSupervisor::new(config).expect("create mock McpSupervisor")
}

fn scheduler_with_gate() -> (Arc<LocalInferenceGate>, ResourceScheduler) {
    let gate = Arc::new(LocalInferenceGate::new());
    let limits = ResourceLimits {
        max_solver_threads: 2,
        process_niceness: 10,
        max_memory_mib: 1_024,
        wall_clock_timeout_ms: 30_000,
        llm_drain_timeout_ms: 5_000,
        max_concurrent_tier2_jobs: 1,
    };
    let scheduler = ResourceScheduler::new(limits, Some(Arc::clone(&gate)))
        .expect("create ResourceScheduler");
    (gate, scheduler)
}

fn structural_spec(max_threads: u64) -> SolverSpecV1 {
    SolverSpecV1 {
        schema_version: "1.0".to_owned(),
        backend: SolverBackend::CalculixStructural,
        geometry_unit: GeometryUnit::Millimeters,
        geometry: Some(SolverGeometrySpec {
            step_file: Some("part.step".to_owned()),
            glb_file: Some("part.glb".to_owned()),
        }),
        material: Some(SolverMaterialSpec {
            name: Some("steel".to_owned()),
            density_kg_m3: Some(7_850.0),
            youngs_modulus_pa: Some(200.0e9),
            poisson_ratio: Some(0.3),
            yield_strength_pa: Some(250.0e6),
            ..SolverMaterialSpec::default()
        }),
        structural: Some(SolverBoundaryCondition {
            fixed_box_min_m: [-1.0, -1.0, -1.0],
            fixed_box_max_m: [0.0, 10.0, 10.0],
            load_box_min_m: [9.0, -1.0, -1.0],
            load_box_max_m: [10.0, 10.0, 10.0],
            force_n: [0.0, 0.0, -100.0],
        }),
        thermal: None,
        electrical: None,
        cfd: None,
        output: Some(SolverOutputSpec {
            field_name: Some("von_mises_stress".to_owned()),
            unit_label: Some("Pa".to_owned()),
            colormap: Some(SolverColorMap::Viridis),
            scalar_kind: Some(SolverScalarKind::VonMisesStressPa),
        }),
        limits: SolverLimitsSpec {
            max_threads,
            niceness: 0,
            max_memory_mib: 256,
            timeout_ms: 5_000,
        },
    }
}

fn request_with(
    spec: SolverSpecV1,
    expected_mesh_vertex_counts: Option<Vec<usize>>,
    human_confirmed: bool,
) -> (Tier2SimulationRequest, Blake3Hash) {
    let target_hash = Blake3Hash::from_bytes([7_u8; 32]);
    (
        Tier2SimulationRequest {
            job_id: Uuid::now_v7(),
            label: "mock tier 2 job".to_owned(),
            iteration_id: IterationId::new(),
            target_artifact_id: ArtifactId::new(),
            target_artifact_blake3_hash: target_hash.clone(),
            server_name: "solver".to_owned(),
            spec,
            colormap: ColorMapKind::Viridis,
            human_confirmed,
            estimated_duration_sec: Some(1),
            override_limits: None,
            expected_mesh_vertex_counts,
            correlation: CallCorrelation::new(),
        },
        target_hash,
    )
}

async fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {}", path.display());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_until<F>(mut predicate: F, timeout: Duration, description: &str)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while !predicate() {
        assert!(Instant::now() < deadline, "timed out waiting for {description}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn pid_exists(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

async fn wait_for_pid_gone(pid: u32, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while pid_exists(pid) {
        assert!(Instant::now() < deadline, "PID {pid} is still alive");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn parse_pid_file(path: &Path) -> (u32, u32) {
    let text = fs::read_to_string(path).expect("read pid file");
    let mut parent = None;
    let mut child = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("parent=") {
            parent = value.trim().parse::<u32>().ok();
        }
        if let Some(value) = line.strip_prefix("child=") {
            child = value.trim().parse::<u32>().ok();
        }
    }
    (parent.expect("parent pid"), child.expect("child pid"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier2_success_pauses_llm_clamps_limits_validates_scalar_overlay_and_persists_verification() {
    let dir = TempDir::new().expect("temp dir");
    let limit_file = dir.path().join("limits.json");
    let staging_file = dir.path().join("staging.txt");
    let started_file = dir.path().join("started.txt");
    let supervisor = Arc::new(mock_supervisor(
        "success",
        &dir,
        &[
            ("MOCK_LIMIT_FILE", limit_file.to_string_lossy().into_owned()),
            ("MOCK_STAGING_FILE", staging_file.to_string_lossy().into_owned()),
            ("MOCK_STARTED_FILE", started_file.to_string_lossy().into_owned()),
        ],
    ));
    let (gate, scheduler) = scheduler_with_gate();
    let scheduler = Arc::new(scheduler);
    let (req, target_hash) = request_with(structural_spec(999), Some(vec![3, 3]), true);
    let target_artifact_id = req.target_artifact_id;
    let store = Arc::new(MockStore::new(target_hash));

    let health = check_solver_health(
        supervisor.as_ref(),
        "solver",
        CancellationToken::new(),
    )
    .await
    .expect("health report");
    assert!(health.ok);
    assert!(health.gmsh_available);

    let task_scheduler = Arc::clone(&scheduler);
    let task_supervisor = Arc::clone(&supervisor);
    let task_store = Arc::clone(&store);
    let handle = tokio::spawn(async move {
        run_tier2_simulation(
            task_scheduler.as_ref(),
            task_supervisor.as_ref(),
            Some(task_store.as_ref() as &dyn StageStorePort),
            req,
            CancellationToken::new(),
        )
        .await
    });

    wait_until(|| gate.is_paused(), Duration::from_secs(5), "LLM pause").await;
    wait_for_file(&started_file, Duration::from_secs(5)).await;
    assert!(gate.is_paused(), "LLM gate must stay paused while the solver is in flight");

    let result = handle
        .await
        .expect("join tier2 task")
        .expect("tier2 success");
    assert!(!gate.is_paused(), "LLM gate must resume immediately after the solver returns");
    assert_eq!(scheduler.available_tier2_slots(), 1);

    let limits: Value =
        serde_json::from_str(&fs::read_to_string(&limit_file).expect("read limits"))
            .expect("limits json");
    assert_eq!(limits["max_threads"], json!(2), "scheduler must clamp excessive threads");
    assert_eq!(limits["niceness"], json!(10));
    assert_eq!(limits["max_memory_mib"], json!(1_024));
    assert_eq!(limits["timeout_ms"], json!(30_000));

    let overlay = result.scalar_overlay.as_ref().expect("scalar overlay");
    assert_eq!(
        overlay.per_mesh_scalars,
        vec![vec![1.0, 2.0, 3.0], vec![4.0, 5.0, 6.0]]
    );
    assert_eq!(overlay.min_value, 1.0);
    assert_eq!(overlay.max_value, 6.0);
    assert_eq!(overlay.unit_label, "Pa");
    assert_eq!(overlay.colormap, ColorMapKind::Viridis);

    let names: Vec<&str> = result
        .artifacts
        .iter()
        .map(|artifact| artifact.logical_name.as_str())
        .collect();
    assert_eq!(names, vec!["solver_spec.json", "solver.log", "scalar_field.json"]);
    assert!(result
        .artifacts
        .iter()
        .all(|artifact| artifact.persisted_artifact_id.is_some()));

    let log_artifact = result
        .artifacts
        .iter()
        .find(|artifact| artifact.logical_name == "solver.log")
        .expect("solver.log artifact");
    assert_eq!(
        log_artifact.blake3_hash,
        Blake3Hash::from_bytes(*blake3::hash(b"mock solver log\n").as_bytes())
    );

    {
        let stored = store.artifacts.lock().expect("stored artifacts");
        assert_eq!(stored.len(), 3);
        for (stored_artifact, ingested) in stored.iter().zip(&result.artifacts) {
            assert_eq!(stored_artifact.artifact.blake3_hash, ingested.blake3_hash);
            assert_eq!(
                stored_artifact.write.bytes,
                match ingested.logical_name.as_str() {
                    "solver.log" => b"mock solver log\n".to_vec(),
                    "solver_spec.json" => b"{\"mock\":true}".to_vec(),
                    _ => stored_artifact.write.bytes.clone(),
                }
            );
        }
    }

    {
        let verifications = store.verifications.lock().expect("verifications");
        assert_eq!(verifications.len(), 1);
        assert_eq!(verifications[0].tier, CriticalityTier::Tier2Solver);
        assert_eq!(verifications[0].status, VerificationStatus::Passed);
        assert!(verifications[0].passed);
        assert_eq!(verifications[0].artifact_id, target_artifact_id);
        assert_eq!(result.persisted_verification_id, Some(verifications[0].id));
        assert_eq!(result.verification_write.tier, CriticalityTier::Tier2Solver);
        assert_eq!(result.verification_write.status, VerificationStatus::Passed);
    }

    let staging_path = fs::read_to_string(&staging_file).expect("read staging path");
    assert!(
        !Path::new(&staging_path).exists(),
        "temporary staging dir must be deleted"
    );

    supervisor.shutdown_all().await.expect("shutdown supervisor");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier2_cancellation_kills_solver_process_group_and_resumes_llm() {
    let dir = TempDir::new().expect("temp dir");
    let pid_file = dir.path().join("cancel.pids");
    let supervisor = Arc::new(mock_supervisor(
        "cancel",
        &dir,
        &[("MOCK_PID_FILE", pid_file.to_string_lossy().into_owned())],
    ));
    let (gate, scheduler) = scheduler_with_gate();
    let scheduler = Arc::new(scheduler);
    let (req, target_hash) = request_with(structural_spec(2), None, true);
    let store = Arc::new(MockStore::new(target_hash));
    let cancel = CancellationToken::new();

    let task_scheduler = Arc::clone(&scheduler);
    let task_supervisor = Arc::clone(&supervisor);
    let task_store = Arc::clone(&store);
    let task_cancel = cancel.clone();
    let handle = tokio::spawn(async move {
        run_tier2_simulation(
            task_scheduler.as_ref(),
            task_supervisor.as_ref(),
            Some(task_store.as_ref() as &dyn StageStorePort),
            req,
            task_cancel,
        )
        .await
    });

    wait_for_file(&pid_file, Duration::from_secs(10)).await;
    let (parent_pid, child_pid) = parse_pid_file(&pid_file);
    assert!(pid_exists(parent_pid));
    assert!(pid_exists(child_pid));

    cancel.cancel();
    let result = handle.await.expect("join cancellation task");
    assert!(result.is_err(), "cancelled solver call must return an error");

    wait_for_pid_gone(parent_pid, Duration::from_secs(10)).await;
    wait_for_pid_gone(child_pid, Duration::from_secs(10)).await;
    assert!(!gate.is_paused(), "LLM gate must resume after cancellation");
    assert_eq!(
        scheduler.available_tier2_slots(),
        1,
        "cancelled job must restore its scheduler slot"
    );

    supervisor.shutdown_all().await.expect("shutdown supervisor");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier2_rejects_unconfirmed_job_and_toolchain_missing_without_fake_green() {
    let dir = TempDir::new().expect("temp dir");
    let called_file = dir.path().join("called.txt");
    let supervisor = Arc::new(mock_supervisor(
        "toolchain_missing",
        &dir,
        &[("MOCK_CALLED_FILE", called_file.to_string_lossy().into_owned())],
    ));
    let (gate, scheduler) = scheduler_with_gate();
    let (req, target_hash) = request_with(structural_spec(2), None, false);
    let store = MockStore::new(target_hash);

    let err = run_tier2_simulation(
        &scheduler,
        supervisor.as_ref(),
        Some(&store as &dyn StageStorePort),
        req,
        CancellationToken::new(),
    )
    .await
    .expect_err("unconfirmed job must fail");
    assert!(matches!(
        err,
        VerifyError::Scheduler(SchedulerError::HumanConfirmationRequired { .. })
    ));
    assert!(!gate.is_paused());
    assert_eq!(scheduler.available_tier2_slots(), 1);
    assert!(!called_file.exists(), "unconfirmed job must never reach MCP");

    let (req, _) = request_with(structural_spec(2), None, true);
    let err = run_tier2_simulation(
        &scheduler,
        supervisor.as_ref(),
        Some(&store as &dyn StageStorePort),
        req,
        CancellationToken::new(),
    )
    .await
    .expect_err("missing toolchain must fail closed");
    match err {
        VerifyError::SolverFailed { code, .. } => assert_eq!(code, "TOOLCHAIN_MISSING"),
        other => panic!("expected SolverFailed, got {other:?}"),
    }
    assert!(
        store
            .verifications
            .lock()
            .expect("verifications")
            .is_empty(),
        "failed solver calls must not persist passing verifications"
    );
    assert!(!gate.is_paused());
    assert_eq!(scheduler.available_tier2_slots(), 1);

    supervisor.shutdown_all().await.expect("shutdown supervisor");
}

async fn run_mode_for_error(mode: &str, expected: Option<Vec<usize>>) -> VerifyError {
    let dir = TempDir::new().expect("temp dir");
    let supervisor = Arc::new(mock_supervisor(mode, &dir, &[]));
    let (_gate, scheduler) = scheduler_with_gate();
    let (req, target_hash) = request_with(structural_spec(2), expected, true);
    let store = MockStore::new(target_hash);
    let err = run_tier2_simulation(
        &scheduler,
        supervisor.as_ref(),
        Some(&store as &dyn StageStorePort),
        req,
        CancellationToken::new(),
    )
    .await
    .expect_err("mock solver mode must fail");
    supervisor.shutdown_all().await.expect("shutdown supervisor");
    err
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier2_rejects_scalar_vertex_count_mismatch_nan_and_staging_symlink_escape() {
    let mismatch = run_mode_for_error("vertex_mismatch", Some(vec![3, 3])).await;
    assert!(
        matches!(mismatch, VerifyError::ScalarFieldInvalid(_)),
        "unexpected mismatch error: {mismatch:?}"
    );

    let nan = run_mode_for_error("nan_scalar", Some(vec![3, 3])).await;
    assert!(
        matches!(nan, VerifyError::ScalarFieldInvalid(_)),
        "unexpected NaN error: {nan:?}"
    );

    let symlink = run_mode_for_error("symlink_escape", Some(vec![3, 3])).await;
    assert!(
        matches!(symlink, VerifyError::StagingViolation(_)),
        "unexpected symlink error: {symlink:?}"
    );

    let hash = run_mode_for_error("hash_mismatch", None).await;
    assert!(
        matches!(hash, VerifyError::StagingViolation(_)),
        "unexpected hash mismatch error: {hash:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier2_non_converged_solver_records_failed_verification() {
    let dir = TempDir::new().expect("temp dir");
    let supervisor = Arc::new(mock_supervisor("non_converged", &dir, &[]));
    let (_gate, scheduler) = scheduler_with_gate();
    let (req, target_hash) = request_with(structural_spec(2), Some(vec![3, 3]), true);
    let store = MockStore::new(target_hash);

    let result = run_tier2_simulation(
        &scheduler,
        supervisor.as_ref(),
        Some(&store as &dyn StageStorePort),
        req,
        CancellationToken::new(),
    )
    .await
    .expect("non-converged solver should still return a result");

    assert!(!result.converged);
    assert_eq!(result.verification_write.tier, CriticalityTier::Tier2Solver);
    assert_eq!(result.verification_write.status, VerificationStatus::Failed);
    {
        let verifications = store.verifications.lock().expect("verifications");
        assert_eq!(verifications.len(), 1);
        assert_eq!(verifications[0].tier, CriticalityTier::Tier2Solver);
        assert_eq!(verifications[0].status, VerificationStatus::Failed);
        assert!(!verifications[0].passed);
        assert_eq!(result.persisted_verification_id, Some(verifications[0].id));
    }

    supervisor.shutdown_all().await.expect("shutdown supervisor");
}
