## **1. System Architecture & Workspace Topology**
The harness is structured as a **single-binary native Rust desktop application** with an asynchronous local orchestration engine decoupled from the UI thread. Heavy work (LLM calls, MCP tool execution, meshing, and dedicated physics solvers) runs on a dedicated tokio worker runtime and communicates with the 60 FPS GUI via lock-free state channels (watch for snapshots, mpsc for commands and streaming logs).

### **Architectural Layers**
| **Layer** | **Responsibility** | **Key Crates / Tech** |
| :--- | :--- | :--- |
| **Presentation (Native GUI)** | Dockable IDE-style desktop workspace (Project → Iteration → Thread), transparent code/log inspectors, trade-off approval cards, and interactive hardware viewports. | eframe, egui, egui_dock, egui_commonmark |
| **Hardware Renderer** | Hardware-accelerated 3D CAD inspection (orbit, section plane, clearance overlay, headless screenshot capture) and multi-layer 2D PCB viewer. | wgpu, egui-wgpu, gltf, nalgebra, parry3d |
| **Stage Orchestrator** | Finite-state machine driving the guided stage pipeline, enforcing human decision gates, spawning new iterations on upstream edits, and tracking stage staleness. | tokio, serde, uuid, petgraph (DAG tracking) |
| **Hybrid LLM Router** | Routes prompts between local models (fast formatting, offline summarization, lightweight checks) and cloud APIs (deep research, parametric codegen, cross-domain grading) with token/cost accounting. | reqwest, async-openai / provider adapters, local Ollama / llama.cpp HTTP |
| **MCP Client Hub** | Manages local and remote Model Context Protocol servers over stdio/HTTP-SSE for web/patent search, parametric CAD/PCB compilation, native interchange export, and external solvers. | Rust MCP JSON-RPC client (rmcp or custom stdio/SSE transport) |
| **Verification Engine** | Executes criticality-routed checks: Tier 1 in-process Rust analytical/geometric checks, Tier 2 external solver orchestration with CPU/RAM/timeout guardrails, and Stage 5 LLM integration audits. | parry3d, nalgebra, tokio::process (sandboxed/niced subprocesses) |
| **Storage & Ledger** | Immutable iteration snapshots, full-text decision ledger, and content-addressed artifact blobs (scripts, meshes, schematics, solver logs, packets). | sqlx (SQLite WAL mode), blake3, local filesystem CAS |
| **Packet Compiler** | Assembles all approved stage outputs, decision traces, BOMs, schematics, and automated 3D viewport renders into a unified Master Engineering Packet. | Embedded **Typst** (pure Rust PDF engine) + Markdown bundle exporter |

### **Cargo Workspace Layout**
```text
eng-harness/  
├── Cargo.toml                  # Workspace root  
├── crates/  
│   ├── harness-core/           # Domain types, Stage FSM, Iteration/Branch logic, Criticality rules  
│   ├── harness-store/          # SQLite schema/migrations, Decision Ledger, BLAKE3 artifact CAS  
│   ├── harness-llm/            # Hybrid local/cloud router, structured outputs, cost/budget tracker  
│   ├── harness-mcp/            # MCP host, tool registry, stdio/SSE lifecycle & sandboxing  
│   ├── harness-verify/         # Tier 1 Rust geometry/heuristic checks + Tier 2 solver runners + LLM grader  
│   ├── harness-render/         # Shared wgpu 3D CAD viewer, 2D PCB layer renderer, headless snapshotter  
│   ├── harness-docs/           # Typst template generator & Master Engineering Packet compiler  
│   └── harness-gui/            # Native desktop binary (eframe/egui + egui_dock + thread/gate UI)  
└── mcp-servers/                # Bundled/configured MCP adapters (CadQuery, KiCad/atopile, Search, Solvers)  
```

## **2. Guided Stage Pipeline & Human-in-the-Loop Gates**
Every iteration moves linearly through **7 gated stages**. Each stage runs inside a dedicated **Thread** where the user can converse with the active specialist agent, inspect raw tool calls or parametric scripts, adjust constraints, and click **Approve & Commit Decision** to advance.

| **Stage** | **Primary Agent(s)** | **Core Inputs & Tools** | **Outputs & Artifacts** | **Human Decision Gate** |
| :--- | :--- | :--- | :--- | :--- |
| **0. Idea Intake** | Systems Architect | Raw user prompt, rough constraints, target budget/envelope | Problem statement, functional requirements, initial constraints | Confirm scope, primary objectives, and hard constraints |
| **1. Prior Art & Literature** | Research Agent | Live Web, Semantic Scholar/arXiv, patent APIs, open-source repos via MCP | Citation-backed state-of-the-art brief, competing products/designs table | Mark relevant prior art to build upon vs. approaches to discard |
| **2. Modifications & Trade-offs** | Concept Designer | Stage 1 brief + user goals | 2–3 concrete architectural concepts with pros/cons and trade-off matrix | Select target architecture and key design modifications |
| **3. Feasibility & Criticality** | Feasibility Analyst | Selected concept + physics/cost rules | Feasibility verdict, subsystem breakdown, **Criticality Matrix** (Tier 1 vs. Tier 2 per subsystem) | Approve subsystem interfaces, budgets (mass, power, cost), and verification tiers |
| **4. Domain Engineering** | Mechanical, Electrical/PCB, Software Agents | Approved requirements, subsystem specs, parametric templates + MCP | **Mech:** Parametric scripts + STEP/STL/glTF + physics report.<br>**PCB:** Parametric netlist/board + KiCad/Gerber + ERC/DRC.<br>**SW:** Architecture spec, ICDs, state machines, API/firmware scaffolding | Approve each domain's artifacts and review verification logs |
| **5. System Integration Audit** | Integration Grader (Cloud LLM + Rust checks) | All Stage 4 artifacts, bounding boxes, pinouts, power/thermal/data interfaces | Cross-domain fit report (mechanical interference, connector/pin mismatches, power/thermal margin, software-hardware ICD drift) | Resolve flagged cross-domain conflicts or accept waivers into Ledger |
| **6. Master Engineering Packet** | Technical Writer + Typst Engine | Approved stages 0–5, Decision Ledger, headless 3D/2D renders, BOM | Unified cross-linked PDF specification + reproducible source bundle | Final sign-off & export |

### **Criticality-Routed Physics & Verification Engine**
During Stage 3, every engineering task is tagged with a **Criticality Class** (modifiable by the user at the Stage 3 gate). The verification engine routes tasks accordingly so laptop compute is spent only where failure actually matters:
1. **Tier 1 — Fast Local Heuristics (In-Process Rust, sub-second to a few seconds):**
   - *Use case:* Enclosures, brackets, drone PCB cooling (secondary), standard power rails, cable routing.
   - *Checks:* Mesh watertightness/manifold check, bounding-box clearance and inter-part collision (parry3d), exact volume/mass/center-of-gravity integration, analytical safety-factor & lumped thermal resistance calculators, KiCad CLI ERC/DRC.
2. **Tier 2 — Dedicated Numerical Solvers (MCP Subprocess, seconds to minutes):**
   - *Use case:* Rocket thruster regenerative cooling, primary load-bearing airframes, high-current/high-voltage power stages, pressure vessels.
   - *Checks:* Automated meshing (Gmsh) + FEA structural/thermal (CalculiX / ElmerFEM), CFD (OpenFOAM), or circuit transient simulation (ngspice).
   - *Laptop Guardrails:* Executed at lowered OS priority (nice), capped thread count (leaving at least 2 cores free for the GUI), strict memory ceiling, live streaming convergence logs, and one-click cancellation.
3. **Tier 3 — Cross-Domain Integration Grading (Stage 5):**
   - Combines deterministic interface checks (comparing PCB board outline against CAD enclosure cavity, verifying mounting hole coordinates, summing electrical loads vs. supply capacity) with a structured **Cloud LLM Grader** that checks semantic alignment across Mechanical, PCB, and Software documents against every active Decision Ledger entry.

## **3. Data Model, Decision Ledger & Iteration Branching**
Reproducibility rests on two mechanisms working together: **immutable iteration snapshots** (every prompt, tool output, model version, and file hash is preserved) and an explicit **Decision Ledger** that injects locked human choices as high-priority constraints into every downstream stage.

### **Core Relational Schema (SQLite)**
| **Table** | **Key Columns** | **Purpose** |
| :--- | :--- | :--- |
| projects | id, name, description, created_at, active_iteration_id | Top-level workspace container. |
| iterations | id, project_id, parent_iteration_id, branch_stage, version_tag (e.g., v1.0, v1.1), status, created_at | Immutable snapshot lineage; forms a clean version tree. |
| decisions | id, iteration_id, stage, domain, title, rationale, constraint_json, supersedes_decision_id, committed_at | **The Decision Ledger.** Structured human commitments that seed downstream prompts and verification rules. |
| threads | id, iteration_id, stage, domain, title, status | Conversational workspace scoped to a specific stage or domain sub-task. |
| messages | id, thread_id, role, content, model_id, token_usage, tool_calls_json, created_at | Full auditable chat and agent tool-call trace. |
| artifacts | id, iteration_id, stage, domain, kind (cad_script, gltf, step, kicad_pcb, solver_log, packet_pdf), blake3_hash, file_path, metadata_json | References to immutable files in the local BLAKE3 Content-Addressed Store. |
| verifications | id, artifact_id, tier (heuristic, solver, llm_grade), passed, metrics_json, report_md, executed_at | Structured pass/fail/warning telemetry tied to exact artifact hashes. |

### **Upstream Change & New-Iteration Semantics**
When you revisit an earlier stage (e.g., changing battery chemistry or enclosure material in Stage 2 or Stage 3) after downstream stages have already run:
1. **Snapshot Freeze:** The current iteration (v1.0) is locked as read-only; no artifacts or chat logs are overwritten.
2. **Branch Creation:** The orchestrator creates a new iteration (v1.1) pointing to `parent_iteration_id = v1.0` and `branch_stage = 2`.
3. **Prefix Reuse:** Stages 0 through the unchanged prefix copy artifact references (zero disk duplication thanks to BLAKE3 CAS) and carry forward all prior active Decision Ledger records.
4. **Decision Override:** The modified choice is recorded as a new ledger entry (`supersedes_decision_id`), immediately visible in the Decision Ledger diff between v1.0 and v1.1.
5. **Full Downstream Regeneration:** Stages after `branch_stage` are queued cleanly from scratch using the updated Decision Ledger context, pausing at each stage's human gate for review before committing.

## **4. Native Desktop GUI & Screen Map (egui + wgpu)**
Choosing **eframe + egui + egui_dock + egui-wgpu** over iced is strongly recommended for a power-user engineering harness: egui's immediate-mode paradigm handles rapidly streaming logs, dense data tables, dockable/splittable IDE panes, and custom wgpu 3D/2D render callbacks with far less boilerplate.

### **Primary Workspace Layout (Dockable 4-Zone Workbench)**
1. **Left Rail — Hierarchy & Ledger Navigator:**
   - **Project Switcher** at top.
   - **Iteration Tree:** Visual branch list (v1.0 → v1.1) with status badges (In Progress, Verified, Frozen) and one-click iteration diffing.
   - **Stage & Thread Tree:** Stages 0–6 listed sequentially with completion indicators; clicking a stage expands its domain threads (e.g., Stage 4 → *Mechanical*, *PCB*, *Software*).
   - **Quick Ledger Pin:** Collapsible list of all committed human decisions for the active iteration so constraints stay visible at all times.
2. **Center-Left Pane — Active Thread & Decision Gate:**
   - Conversational stream with plain-English summaries, citation cards (Stage 1), and structured trade-off comparison cards (Stage 2/3).
   - Inline **Expandable Transparency Blocks** showing raw LLM prompts, MCP JSON-RPC calls, and tool stdout/stderr.
   - Pinned bottom **Stage Gate Action Bar** (Approve & Advance, Request Revision, Branch New Iteration from Here).
3. **Center-Right Pane — Live Hardware Viewport & Artifact Inspector:**
   - **3D CAD Mode (wgpu):** Renders compiled glTF/mesh artifacts with orbital camera, pan/zoom, wireframe toggle, X/Y/Z cross-section slicing plane, center-of-gravity marker, bounding-box dimensions, and red collision/interference highlights from parry3d.
   - **2D PCB Mode (wgpu):** Interactive pan/zoom board view with layer toggles (F.Cu, B.Cu, Edge.Cuts, F.SilkS, drill holes, ratsnest/nets) and ERC/DRC marker pins.
   - **Software / Docs Mode:** Rendered architecture diagrams (SVG/graph layout), interface tables, and live preview of the compiled Typst Master Engineering Packet.
4. **Bottom Dock — Power-User Transparent Console (Tabbed):**
   - **Parametric Source:** Syntax-highlighted, editable view of the generated CadQuery/build123d, atopile/KiCad, or software spec code (with a "Recompile & Re-verify" button for manual tweaks).
   - **Verification & Solver Logs:** Real-time streaming output from Tier 1 checks, Tier 2 solvers (CalculiX, OpenFOAM, ngspice), and Stage 5 LLM grading rubrics.
   - **System Telemetry:** Active local/cloud model indicator, token/cost meter for the current iteration, CPU/RAM usage bar, and MCP server health/restart controls.

## **5. Parametric-First & MCP Tool Ecosystem**
To ensure designs remain editable, diffable, and reproducible while still producing industry-standard files, every engineering domain follows a strict two-step pattern: **Generate Parametric Source → Compile via MCP to Native Interchange + Preview Mesh**.

| **Domain** | **Parametric Source (Editable Text)** | **MCP Tool Bridge** | **Standard Interchange Outputs** | **In-App Viewer Input** |
| :--- | :--- | :--- | :--- | :--- |
| **Literature & Prior Art** | Structured search queries & citation JSON | Web Search MCP + Academic/Patent MCP (Semantic Scholar, arXiv, USPTO/EPO/Google Patents) | BibTeX, Markdown citation index, cached source summaries | Citation cards & comparison tables |
| **Mechanical / CAD** | **CadQuery** or **build123d** Python scripts (strictly typed parameter header at top of file) | cad-mcp (runs headless Python CAD kernel + OpenCASCADE) | .step (ISO 10303), .stl, .3mf, .glb (glTF binary) | .glb mesh loaded directly into wgpu 3D viewport |
| **Electronics / PCB** | **atopile** (.ato) or **SKiDL** / parametric KiCad S-expression generator | eda-mcp (invokes atopile / kicad-cli headless) | .kicad_sch, .kicad_pcb, Gerber/Excellon ZIP, Pick-and-Place CSV, BOM | Parsed board layers rendered in wgpu 2D viewport |
| **Physics Solvers** | Declarative simulation spec (materials, loads, boundary conditions, mesh density) | solver-mcp (wraps Gmsh, CalculiX, OpenFOAM, ngspice) | VTK/result meshes, CSV convergence curves, summary JSON | Stress/thermal color-mapped mesh overlay in wgpu + metric tables |
| **Software Architecture** | OpenAPI/JSON schemas, Interface Control Documents (ICDs), Mermaid/DOT graphs, project scaffolds | sw-mcp (schema validators, static analyzers, diagram-to-SVG renderers) | OpenAPI YAML, Markdown ICDs, SVG architecture diagrams, scaffolded repo | Rendered SVG diagrams + tabbed code/spec viewer |
| **Master Packet** | Auto-assembled Typst (.typ) source referencing iteration artifacts & headless viewport PNGs | Built-in Rust harness-docs (typst crate, no external process needed) | Unified cross-linked .pdf + self-contained Markdown/assets ZIP | Built-in PDF page raster preview (pdfium or typst-render directly to egui textures) |

### **Hybrid LLM Routing Policy**
- **Local Model Tier (Ollama / llama.cpp):** Thread title generation, log summarization, quick Decision Ledger extraction, and offline Q&A over local project artifacts. Automatically throttled or paused while a Tier 2 physics solver is running so VRAM/RAM do not contend.
- **Cloud Reasoning Tier (Configurable BYOK APIs):** Stage 1 literature synthesis, Stage 2/3 engineering trade-offs, Stage 4 parametric CAD/PCB code generation (using structured JSON/tool-calling loops with compiler error feedback), and Stage 5 cross-domain integration grading.

## **6. Phased Implementation Plan & Risk Mitigations**
Because v1 targets full multi-domain support (Mechanical, PCB, Software) in pure Rust, the safest build sequence locks down the **core engine, storage, MCP plumbing, and viewport** before adding domain agents in parallel.

### **Phase 1: Core Foundation, Storage & GUI Shell (Weeks 1–3)**
- **Deliverables:**
  - Initialize the Cargo workspace (`harness-core`, `harness-store`, `harness-gui`).
  - Implement SQLite schema, migrations, BLAKE3 content-addressed artifact store, and Decision Ledger CRUD.
  - Build the `eframe` + `egui_dock` desktop shell displaying Project → Iteration → Thread navigation, mock stage pipeline state machine, iteration branching logic, and the bottom transparent log console.
- **Exit Criteria:** You can create a project, step through dummy stages, commit decisions to the Ledger, edit an earlier decision, and watch it cleanly spawn a branched iteration (v1.0 → v1.1) without mutating v1.0.

### **Phase 2: Hybrid LLM Router, MCP Host & Stages 0–3 (Weeks 4–6)**
- **Deliverables:**
  - Implement `harness-llm` with streaming responses, token/cost tracking, and configurable local/cloud model profiles per stage.
  - Build `harness-mcp` (stdio + HTTP-SSE JSON-RPC client, process supervision, timeout/kill handles, and raw tool-call logging into the UI).
  - Wire up Literature & Prior-Art Search MCPs and implement Stages 0, 1, 2, and 3—including the **Criticality Matrix** UI where subsystems are assigned Tier 1 vs. Tier 2 verification.
- **Exit Criteria:** Typing a raw product idea produces a real citation-backed literature review, trade-off matrix, feasibility report, and approved subsystem requirements saved into the Decision Ledger.

### **Phase 3: Native wgpu Hardware Viewports & Parametric Domain Bridges (Weeks 7–10)**
- **Deliverables:**
  - Build `harness-render`: wgpu 3D glTF viewer (orbit, section plane, wireframe, bounding box, headless PNG snapshotter) and 2D PCB layer viewer (pan/zoom, toggleable copper/silkscreen/edge layers).
  - Implement the three Stage 4 domain agents and MCP servers:
    - `cad-mcp` (CadQuery/build123d → STEP/STL/glTF) with compile-error self-repair loop (capped retries).
    - `eda-mcp` (atopile / KiCad CLI → `.kicad_sch`, `.kicad_pcb`, Gerbers, ERC/DRC).
    - `sw-mcp` (ICDs, OpenAPI/firmware specs, SVG architecture diagrams).
  - Expose live parametric code editing + manual recompile in the bottom inspector tab.
- **Exit Criteria:** Stage 4 generates valid parametric CAD, PCB, and Software artifacts, exports native interchange files, and renders both the 3D CAD assembly and 2D PCB inside the native Rust GUI.

### **Phase 4: Criticality-Routed Verification & Stage 5 Integration Grader (Weeks 11–13)**
- **Deliverables:**
  - Implement Tier 1 in-process Rust checks in `harness-verify` (parry3d collision/clearance, mass/CoG integration, analytical thermal/structural/power checks).
  - Implement `solver-mcp` for Tier 2 runs (Gmsh + CalculiX / ngspice, with optional OpenFOAM adapter), including OS priority throttling, RAM/time caps, cancellation, and color-mapped stress/thermal result viewing in wgpu.
  - Build the Stage 5 Cross-Domain Integration Grader combining deterministic interface checks (PCB-to-enclosure fit, mounting hole alignment, power budget summation) with Cloud LLM rubric evaluation against the Decision Ledger.
- **Exit Criteria:** A secondary task completes Tier 1 verification in seconds; a failure-critical task triggers a Tier 2 solver without freezing the GUI; Stage 5 catches an intentional mechanical/PCB mismatch (e.g., an oversized board or missing mounting hole).

### **Phase 5: Unified Master Engineering Packet & Polish (Weeks 14–16)**
- **Deliverables:**
  - Integrate embedded **Typst** (`harness-docs`) with clean engineering specification templates covering Executive Summary, Prior Art, Trade-offs, Decision Ledger, Subsystem Specs, BOM, Verification Reports, and auto-captured headless 3D/2D renders.
  - Render live packet pages directly inside the GUI with one-click export to PDF + reproducible source bundle.
  - Add iteration comparison view (diffing Decision Ledgers, verification metrics, and parametric scripts between v1.0 and v1.1).
- **Exit Criteria:** Complete end-to-end test on two contrasting projects (one electronics-heavy consumer device, one physics-critical mechanical system) running cleanly on a single laptop.

### **Key Technical Risks & Built-in Mitigations**
| **Risk** | **Why It Happens** | **Concrete Mitigation** |
| :--- | :--- | :--- |
| **LLM parametric CAD/PCB code fails to compile** | LLMs frequently hallucinate CAD boolean operations or pin names on the first try. | Run a bounded **generate → compile → capture traceback → fix** loop (max 3–4 retries) inside the MCP bridge before surfacing to the user, and keep the raw script directly editable in the bottom dock. |
| **Laptop freezes during heavy meshing/solving** | External FEA/CFD solvers and local LLMs compete for all CPU cores and RAM. | Enforce a global `ResourceScheduler` semaphore in `harness-core`: pause local LLM inference during Tier 2 solver runs, cap solver threads to `num_cpus - 2`, run subprocesses with `nice`, and require explicit confirmation before launching long Tier 2 runs. |
| **Pure Rust GUI complexity for rich docs & diagrams** | Rendering complex formatted reports and vector diagrams manually in egui is slow to build. | Use `typst-render` to rasterize Typst pages directly to wgpu/egui textures for crisp document previews, and `resvg` to rasterize SVG architecture diagrams cleanly with zero browser engine overhead. |
| **Context drift across multi-domain stages** | Mechanical, PCB, and Software agents drift out of sync as threads grow long. | Never feed raw multi-stage chat histories downstream; inject only the **structured Decision Ledger** + **Interface Control Document (ICD) JSON** + exact artifact specs into each stage prompt. |

A practical first move to validate the riskiest parts early is scaffolding the Cargo workspace with an `egui` + `wgpu` test window loading a single `.glb` mesh alongside an SQLite Decision Ledger table, confirming smooth frame times and clean workspace ergonomics on your laptop before writing the agent orchestration layer.