# Vedix (derived from:വെടി which means shot or explosion)

[![Version](https://img.shields.io/badge/version-0.1.0-blue.svg)](Cargo.toml)
[![Rust](https://img.shields.io/badge/rust-1.80%2B-orange.svg)](Cargo.toml)
[![Safety](https://img.shields.io/badge/unsafe__code-forbid-brightgreen.svg)](Cargo.toml)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-lightgrey.svg)](Cargo.toml)

**Vedix** (`eng-harness`) is a pure-Rust, local-first multi-domain engineering workbench that guides hardware and mechatronic designs from raw idea to an offline-compiled Master Engineering Packet. It combines a 60 FPS native desktop GUI (`eframe`/`egui` + `wgpu`), a 7-stage human-gated orchestration pipeline, hybrid local/cloud LLM routing, sandboxed Model Context Protocol (MCP) tool bridges for CAD/EDA/Software/Solvers, and embedded Typst PDF compilation.

---

## Why Vedix?

Multi-domain engineering workflows typically break down across disconnected tools, opaque chat logs, unverified AI-generated geometry, and brittle manual documentation. Vedix addresses these gaps with a reproducible, local-first architecture:

- **7-Stage Human-Gated Pipeline & Decision Ledger** — Progresses linearly through *Idea Intake → Prior Art → Modifications & Trade-offs → Feasibility & Criticality → Domain Engineering → System Integration Audit → Master Engineering Packet*. Locked human decisions and a frozen cross-domain Interface Control Document (`CrossDomainIcdV2`) are injected downstream instead of raw chat history, preventing context drift.
- **Immutable Iteration Branching & BLAKE3 CAS** — Revisiting an earlier stage freezes the current iteration (e.g., `v1.0`) and spawns a branched iteration (`v1.1`) in SQLite (WAL mode) with zero-duplication BLAKE3 content-addressed storage and structured diffing across ledgers, verification metrics, and parametric scripts.
- **Native 60 FPS Hardware Viewports (Zero Webviews)** — Interactive `wgpu` 3D CAD viewer (`.glb` with orbit camera, X/Y/Z cross-section slicing, wireframe, AABB/CoG display, collision highlights, and scalar colormaps), 2D KiCad `.kicad_pcb` layer renderer, `resvg` SVG architecture viewer, and live Typst PDF page rasterization—all decoupled from a dedicated Tokio worker runtime.
- **Parametric-First MCP Toolchain with Fail-Closed Sandboxing** — Generates editable, typed-parameter (`PARAMS`) source code for Mechanical (CadQuery/OpenCASCADE → `.step`/`.stl`/`.3mf`/`.glb`), PCB (Python → KiCad S-expressions + `kicad-cli` ERC/DRC/Gerbers/BOM/PnP), and Software (ICD/OpenAPI validation, pure SVGs, compilable repo scaffold ZIP) inside a fail-closed Linux `bwrap` sandbox with bounded compile-error self-repair.
- **Criticality-Routed Verification Engine** — Allocates laptop compute where failure matters: sub-second in-process Tier 1 Rust checks (`parry3d` collisions/clearances, mass/CoG, analytical thermal/structural/power calculators), laptop-safe Tier 2 external solvers (Gmsh, CalculiX, `ngspice`, OpenFOAM) guarded by `ResourceScheduler`, and Stage 5 deterministic + Cloud LLM cross-domain integration grading.
- **Hybrid Local/Cloud LLM Router** — Routes tasks across local models (Ollama, OpenAI-compatible) and cloud providers (OpenAI, Anthropic, Gemini) with JSON-schema enforcement, token/USD cost budgets, and automatic local inference pausing during heavy Tier 2 solver runs.
- **Offline Master Engineering Packet** — Compiles executive summaries, citations, trade-offs, Decision Ledger audits, consolidated BOMs, headless 3D/2D viewport snapshots, and verification reports into a cross-linked PDF and reproducible source bundle using embedded Typst `0.13.1` with zero external binaries or network calls.

---

## Getting Started

### Prerequisites

- **Rust toolchain:** Rust `1.80+` (`rustup`, `cargo`)
- **Python & `uv`:** [`uv`](https://docs.astral.sh/uv/) with Python `3.11` or `3.12` (required for `mcp-servers/cad` and `mcp-servers/solver` prebuilt OpenCASCADE/solver wheels)
- **Linux sandboxing (recommended):** `bubblewrap` (`bwrap`) with unprivileged user namespaces enabled
- **Optional external engineering toolchains** (used when invoking their respective MCP servers):
  - **EDA / PCB:** `kicad-cli` (KiCad 8+) for ERC, DRC, Gerber/Excellon, BOM, and Pick-and-Place export
  - **Software diagrams:** Graphviz `dot` and/or Mermaid CLI (`mmdc`)
  - **Tier 2 Physics Solvers:** `gmsh`, CalculiX (`ccx`), `ngspice`, and/or OpenFOAM

### 1. Clone and Build the Rust Workspace

```bash
git clone https://github.com/DrRedex/Vedix.git
cd Vedix
cargo build --workspace
```

This builds the two primary workspace binaries:
- `eng-harness` — Native desktop workbench (`crates/harness-gui`)
- `harness-mcp-search` — Prior-art & literature stdio MCP server (`mcp-servers/search`)

### 2. Sync Python MCP Server Environments (Offline-Ready)

Each Python MCP server manages an isolated, locked `uv` virtual environment so runtime execution requires zero network access:

```bash
for server in cad eda sw solver; do
  (cd "mcp-servers/$server" && uv sync --frozen)
done
```

### 3. Launch the Desktop Workbench

```bash
cargo run --bin eng-harness
```

On startup, `eng-harness` initializes a local SQLite database and BLAKE3 artifact store under `.harness_data/` and automatically registers the workspace's `cad`, `eda`, and `sw` stdio MCP servers so live parametric source editing and recompilation work out of the box.

#### Runtime Environment Variables

| Variable | Default | Purpose |
| :--- | :--- | :--- |
| `HARNESS_DATA_DIR` | `.harness_data` | Directory for `harness.sqlite` and the BLAKE3 `cas/` store |
| `HARNESS_MCP_CONFIG` | *(unset)* | Path to a custom TOML or JSON MCP server config (merged with workspace defaults) |
| `VEDIX_WORKSPACE_ROOT` | *(auto-detected)* | Explicit path to the repository root containing `mcp-servers/` |
| `VEDIX_ALLOW_UNSANDBOXED_DEV` | `0` | Set to `1` **only** on non-Linux hosts or nested CI where Linux `bwrap` namespaces are unavailable |
| `VEDIX_KICAD_CLI_PATH` | *(PATH lookup)* | Explicit path override for `kicad-cli` |
| `VEDIX_DOT_PATH` / `VEDIX_MMDC_PATH` | *(PATH lookup)* | Explicit path overrides for Graphviz `dot` or Mermaid `mmdc` |

---

## Configuration Examples

### Custom MCP Server Configuration (`HARNESS_MCP_CONFIG`)

You can register additional servers (such as `search` or `solver`) via TOML or standard `{"mcpServers": { ... }}` JSON and pass the file path through `HARNESS_MCP_CONFIG`:

```toml
[mcp]
default_startup_timeout_ms = 10000
default_call_timeout_ms = 60000

[mcp.servers.search]
transport = "stdio"
command = "./target/debug/harness-mcp-search"
args = []
auto_start = true
kill_on_timeout = true

[mcp.servers.solver]
transport = "stdio"
command = "./mcp-servers/solver/.venv/bin/python"
args = ["-m", "vedix_mcp_solver.server"]
cwd = "./mcp-servers/solver"
auto_start = true
call_timeout_ms = 300000
kill_on_timeout = true
kill_on_cancel = true
```

To enable live web/academic/patent APIs in `harness-mcp-search`, set any combination of `BRAVE_SEARCH_API_KEY`, `TAVILY_API_KEY`, `SEMANTIC_SCHOLAR_API_KEY`, and `PATENTSVIEW_API_KEY` (arXiv and DuckDuckGo work without keys).

### Hybrid Local/Cloud LLM Routing (`harness-llm`)

`harness-llm` accepts declarative TOML/JSON routing profiles and rejects plaintext API keys at parse time (secrets are loaded via environment variables or optional OS keychain integration with `--features keychain`):

```toml
[llm]
default_profile = "cloud_reasoning"

[llm.local_gate]
on_paused = "wait"
wait_timeout_ms = 30000

[llm.budget]
warn_iteration_usd = 5.0
hard_limit_iteration_usd = 20.0

[llm.providers.ollama_local]
kind = "ollama"
locality = "local"
base_url = "http://127.0.0.1:11434"
credential = { kind = "none" }

[llm.providers.anthropic_cloud]
kind = "anthropic"
locality = "cloud"
base_url = "https://api.anthropic.com"
api_version = "2023-06-01"
credential = { kind = "env", var = "ANTHROPIC_API_KEY" }

[llm.profiles.local_fast]
provider = "ollama_local"
model = "qwen2.5:14b"

[llm.profiles.cloud_reasoning]
provider = "anthropic_cloud"
model = "claude-sonnet-4-20250514"
input_usd_per_1m = 3.0
output_usd_per_1m = 15.0

[llm.routing.stages]
prior_art = "cloud_reasoning"
domain_engineering = "cloud_reasoning"

[llm.routing.tasks]
log_summarization = "local_fast"
ledger_extraction = "local_fast"
```

### Running the Test Suites

```bash
# Rust workspace tests (unit + integration + end-to-end packet compilation)
cargo test --workspace

# Python MCP server test suites
for pkg in common cad eda sw solver; do
  (cd "mcp-servers/$pkg" && uv run --frozen pytest)
done
```

---

## Workspace Overview

| Path | Role |
| :--- | :--- |
| [`crates/harness-core`](crates/harness-core) | Domain models, 7-stage human-gated FSM, prompt registry, Stage 4 repair loop, and iteration diffing |
| [`crates/harness-store`](crates/harness-store) | SQLite WAL persistence, Decision Ledger queries, atomic iteration branching, and BLAKE3 CAS |
| [`crates/harness-llm`](crates/harness-llm) | Hybrid local/cloud LLM router, JSON-schema structured outputs, `LocalInferenceGate`, and cost tracking |
| [`crates/harness-mcp`](crates/harness-mcp) | MCP client host, stdio & HTTP-SSE transports, process-group supervision, and transparency logging |
| [`crates/harness-verify`](crates/harness-verify) | Tier 1 Rust geometry/heuristic checks (`parry3d`), Tier 2 solver bridge & `ResourceScheduler`, Stage 5 grader |
| [`crates/harness-render`](crates/harness-render) | Pure-Rust `wgpu` 3D CAD viewer, 2D KiCad PCB renderer, `resvg` SVG viewer, and headless PNG snapshotter |
| [`crates/harness-docs`](crates/harness-docs) | Embedded Typst `0.13.1` Master Engineering Packet compiler, BOM merger, and reproducible bundle exporter |
| [`crates/harness-gui`](crates/harness-gui) | Native desktop workbench binary (`eng-harness`), dockable 4-zone UI, runtime bridge, and comparison view |
| [`mcp-servers/search`](mcp-servers/search) | Rust stdio MCP server (`harness-mcp-search`) for web, arXiv, Semantic Scholar, and patent prior-art search |
| [`mcp-servers/cad`](mcp-servers/cad) | Python CadQuery + OpenCASCADE MCP server exporting `.step`, `.stl`, `.3mf`, and `.glb` |
| [`mcp-servers/eda`](mcp-servers/eda) | Python parametric KiCad S-expression + `kicad-cli` MCP server for ERC/DRC and fabrication outputs |
| [`mcp-servers/sw`](mcp-servers/sw) | Python `CrossDomainIcdV2`/OpenAPI validator, pure SVG compiler, and repo scaffold generator |
| [`mcp-servers/solver`](mcp-servers/solver) | Python Tier 2 physics solver MCP server wrapping Gmsh, CalculiX, `ngspice`, and OpenFOAM |
| [`mcp-servers/common`](mcp-servers/common) | Shared fail-closed `bwrap` sandbox, AST `PARAMS` validator, staging copier, and stdio JSON-RPC utilities |
| [`prompts/v1`](prompts/v1) | Versioned stage prompt templates and JSON Schemas (including `icd_v2.schema.json`) |

---

## Documentation & Getting Help

- **System Architecture & Pipeline Design:** [`system_architecture_and_implementation_plan.md`](system_architecture_and_implementation_plan.md)
- **MCP Tool, Sandbox & ICD Contracts:** [`CONTRACTS.md`](CONTRACTS.md)
- **Prompt & Schema Manifest:** [`prompts/v1/manifest.json`](prompts/v1/manifest.json) and [`prompts/v1/icd_v2.schema.json`](prompts/v1/icd_v2.schema.json)
- **Bug Reports & Feature Requests:** Open an issue on [GitHub Issues](https://github.com/DrRedex/Vedix/issues)

---

## Maintainers & Contributing

Vedix is maintained by **Mohamed Faiz Padinjara Valappil** ([@DrRedex](https://github.com/DrRedex)) and the Engineering Harness Contributors.

Contributions are welcome via GitHub issues and pull requests. Before opening a PR, please ensure:

1. **No unsafe Rust:** The workspace enforces `unsafe_code = "forbid"` in [`Cargo.toml`](Cargo.toml).
2. **Lint & test checks pass:**
   ```bash
   cargo clippy --workspace --all-targets
   cargo test --workspace
   ```
3. **Python MCP changes stay locked & tested:** Update `uv.lock` if dependencies change and run `uv run --frozen pytest` in the modified server directory.
4. **Contracts stay in sync:** Any change to MCP tool payloads, sandboxing invariants, or `CrossDomainIcdV2` should be reflected in [`CONTRACTS.md`](CONTRACTS.md) and [`prompts/v1`](prompts/v1).

---

## License

Dual-licensed under **MIT** or **Apache-2.0**, at your option. See [`Cargo.toml`](Cargo.toml) for workspace license metadata.
