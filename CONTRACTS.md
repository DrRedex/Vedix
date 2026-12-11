# WP6 Contracts: Multi-Domain CAD / EDA / Software Toolchain & Stage 4 Orchestration

**Status:** Locked Specification (Pre-Implementation)  
**Scope:** `mcp-servers/{cad,eda,sw}`, `prompts/v1/icd_v2.schema.json`, Stage 4 Domain Agents & Orchestrator (`harness-core`), WP1 `ArtifactKind` extensions, and WP2 `UiCommand::RecompileAndVerify` live-edit loop.

---

## 1. Locked Toolchain & Architecture Decisions

| Decision | Locked Pick | Summary & Rationale |
| :--- | :--- | :--- |
| **1. Mechanical Parametric CAD** | **1A — CadQuery** | Python `cadquery` + OpenCASCADE (`cadquery-ocp`) B-Rep kernel exporting native `.step` (ISO 10303), `.stl`, `.3mf`, and single-binary `.glb` (never split `.gltf` + `.bin`). Highest LLM codegen reliability within bounded retries. |
| **2. Electronics / PCB Source** | **2A — Typed Python → KiCad 8 S-expr + `kicad-cli`** | Typed parametric Python PCB/schematic DSL compiled deterministically into native KiCad 8 `.kicad_sch` and `.kicad_pcb` S-expressions, then validated & exported by headless `kicad-cli` (ERC, DRC, Gerber/Excellon ZIP, BOM CSV, PnP CSV). |
| **3. Software Stage 4 Scope** | **3B — Validated Specs + Pure SVGs + Repo Scaffold ZIP** | Validates `CrossDomainIcdV2`, OpenAPI 3.0/3.1 YAML, and JSON Schemas; renders `resvg`-compatible pure SVGs (`dot` and/or Mermaid `htmlLabels: false`, zero `<foreignObject>`); generates a deterministic compilable firmware/service repo scaffold ZIP directly from the locked ICD & OpenAPI spec. |
| **4. Environment Isolation** | **4A — `uv`-managed per-server venvs** | Each Python MCP server owns `mcp-servers/{cad,eda,sw}/pyproject.toml` + committed `uv.lock` and pre-synced `.venv`. `mcp-servers/cad` pins `requires-python = ">=3.11,<3.13"` for prebuilt OCCT wheels. Runtime execution invokes pre-synced `.venv/bin/python` (or `uv run --frozen --offline --no-sync`) with zero runtime network access. |
| **5. Script Execution Sandboxing** | **5B — AST Pre-check + Fail-Closed Linux `bwrap`** | Pre-flight Python AST checks (top-of-file `PARAMS` header + import/safety rules) paired with an OS-level Linux `bwrap` (bubblewrap) sandbox restricting writes exclusively to an ephemeral `<job_tmp>:/work` mount. |

---

## 2. WP1 `ArtifactKind` Extensions & Routing Table

`crates/harness-core/src/models.rs` adds 6 first-class `ArtifactKind` variants while preserving `Other(String)` backward-compatible SQLite string serialization:

| Rust Variant (`ArtifactKind`) | Canonical String (`as_str`) | Producer Domain | Editable in WP2 Parametric Source? | WP4 `ViewportKind` Mapping |
| :--- | :--- | :--- | :--- | :--- |
| `ThreeMf` | `"three_mf"` | `Domain::Mechanical` | No | `None` (export/interchange) |
| `PcbScript` | `"pcb_script"` | `Domain::Pcb` | **Yes** → triggers `eda/eda_compile_board` | `None` |
| `PnpCsv` | `"pnp_csv"` | `Domain::Pcb` | No | `None` (fab output) |
| `ErcDrcJson` | `"erc_drc_json"` | `Domain::Pcb` | No | `None` (verification telemetry) |
| `OpenApiYaml` | `"openapi_yaml"` | `Domain::Software` | **Yes** → triggers `sw/sw_validate_icd_and_openapi` | `None` |
| `RepoScaffoldZip` | `"repo_scaffold_zip"` | `Domain::Software` | No | `None` (download/export) |

Existing WP1 variants remain unchanged and map as follows:
- `CadScript` (`"cad_script"`) → `Domain::Mechanical`, editable in WP2 → triggers `cad/cad_compile_parametric`.
- `Gltf` (`"gltf"`), `Step` (`"step"`), `Stl` (`"stl"`) → `ViewportKind::Cad3D` (`.glb` primary viewport asset).
- `KicadSch` (`"kicad_sch"`), `KicadPcb` (`"kicad_pcb"`), `DiagramSvg` (`"diagram_svg"`) → `ViewportKind::Drawing2D`.
- `IcdJson` (`"icd_json"`), `SwSpec` (`"sw_spec"`) → `Domain::Software` / `Domain::System`.

---

## 3. Staging Directory Artifact Transfer Protocol (No Multi-MB Base64 over JSON-RPC)

To prevent multi-MB binary base64 blobs from bloating stdio JSON-RPC frames, SQLite message logs, or WP2 Transparency blocks:

1. **Caller-Allocated `staging_dir`:**
   - Before calling any compile/generation tool (`cad_compile_parametric`, `eda_compile_board`, `sw_generate_scaffold`), `harness-core` (or `harness-gui` bridge) creates a unique per-job staging directory (e.g., `<cas_staging>/<job_uuid>/`) and passes `staging_dir` as a required tool argument.
2. **Sandbox Isolation Boundary:**
   - `staging_dir` is **never** mounted inside `bwrap`.
   - Untrusted scripts execute inside `bwrap` where the only writable mount is an isolated scratch directory `<job_tmp>:/work` and compiled outputs are written into `/work/out/`.
3. **Trusted Outer Wrapper Staging & Hashing:**
   - After the sandboxed child exits cleanly, the trusted outer MCP server process:
     1. Enumerates `<job_tmp>/out` using a strict filename/extension whitelist per tool.
     2. Rejects symlinks (`os.path.islink`), path traversal (`..`), and files exceeding per-artifact size ceilings (e.g., 128 MiB).
     3. Copies validated regular files from `<job_tmp>/out/<filename>` into `<staging_dir>/<filename>`.
     4. Computes the exact SHA/BLAKE3 digest (`blake3_hex`) and byte length (`size_bytes`) on the copied file.
     5. Deletes `<job_tmp>` immediately in a `finally` block.
4. **Canonical `ArtifactDescriptor` Returned over JSON-RPC:**
   ```json
   {
     "kind": "gltf",
     "logical_name": "enclosure_main.glb",
     "filename": "enclosure_main.glb",
     "mime_type": "model/gltf-binary",
     "size_bytes": 61200,
     "blake3_hex": "0123456789abcdef...",
     "staging_path": "/abs/path/to/staging_dir/enclosure_main.glb",
     "inline_utf8": null
   }
   ```
   - **Strict Inline Text Cap:** `inline_utf8` is permitted **only** for small UTF-8 text artifacts (`<= 65536` bytes / 64 KiB, e.g., small `.svg` diagrams or `.json` diagnostics). Any file larger than 64 KiB—and **all** binary artifacts (`.glb`, `.step`, `.stl`, `.3mf`, `.zip`)—must set `inline_utf8: null` and transfer solely via `staging_path`.
   - `harness-core` ingests each `staging_path` into WP1's BLAKE3 CAS (`HarnessStore::store_artifact_bytes`), verifies `blake3_hex` matches the CAS digest, and cleans up `staging_dir`.

---

## 4. Fail-Closed `bwrap` Sandbox & Resource Guardrails

All untrusted script execution (`cad` Python/CadQuery scripts and `eda` Python/KiCad DSL scripts) and child compiler invocations (`kicad-cli`) enforce OS-level containment:

1. **Fail-Closed Default on Linux:**
   - On Linux (`sys.platform == "linux"`), if `bwrap` is missing, unreadable, or fails to initialize namespaces, the MCP server **must fail closed** with `error_code: "SANDBOX_VIOLATION"` and must **never** silently fall back to unsandboxed execution.
   - Unsandboxed execution is permitted **only** when `VEDIX_ALLOW_UNSANDBOXED_DEV=1` is explicitly set in the environment (intended solely for non-Linux hosts or nested container CI where user namespaces are unavailable).
   - Every tool response (success and error) must report `sandbox_mode`: `"bwrap"` or `"unsandboxed_dev_override"`.
2. **Mandatory `bwrap` Invocation Flags:**
   ```text
   bwrap \
     --unshare-net \
     --unshare-pid \
     --unshare-ipc \
     --unshare-uts \
     --die-with-parent \
     --new-session \
     --clearenv \
     --dev /dev \
     --proc /proc \
     --tmpfs /tmp \
     --ro-bind /usr /usr \
     --ro-bind /lib /lib \
     --ro-bind-try /lib64 /lib64 \
     --ro-bind /bin /bin \
     --ro-bind /etc /etc \
     --ro-bind <server_venv> /opt/venv \
     --ro-bind <server_runner_dir> /opt/runner \
     --bind <job_tmp> /work \
     --chdir /work \
     --setenv PATH /opt/venv/bin:/usr/bin:/bin \
     --setenv HOME /work \
     --setenv TMPDIR /work/tmp \
     --setenv XDG_CONFIG_HOME /work/.config \
     --setenv XDG_CACHE_HOME /work/.cache \
     --setenv PYTHONDONTWRITEBYTECODE 1 \
     /opt/venv/bin/python /opt/runner/exec_job.py ...
   ```
   - `<job_tmp>/tmp`, `<job_tmp>/.config`, `<job_tmp>/.cache`, and `<job_tmp>/out` are pre-created by the trusted wrapper before invoking `bwrap`, ensuring OpenCASCADE, `cadquery`, and `kicad-cli` never fail when writing temp/config/cache files against a read-only `$HOME`.
   - Workspace directories (`/home/faiz/Projects/Vedix`, `$HOME`, `staging_dir`) are **not** bound into the sandbox.
3. **Process & Resource Limits (`RLIMIT` + Wall-Clock):**
   - Inside the `preexec_fn` launcher (`mcp-servers/common/src/vedix_mcp_common/sandbox.py`), set:
     - `RLIMIT_CPU`: `max(rlimit_cpu_sec, ((timeout_ms // 1000) + 5) * min(8, cpu_count))` (scaling CPU-seconds for multi-threaded C++ kernels like OpenCASCADE and `kicad-cli`, while the parent still kills the process group at exact wall-clock `timeout_ms`).
     - `RLIMIT_AS`: `2 GiB` for pure-Python untrusted scripts (`exec_eda_job.py`) and Graphviz `dot`; `4 GiB` for `kicad-cli` and `mmdc`; `8 GiB` for CadQuery/OpenCASCADE (`exec_cad_job.py`, paired with `MALLOC_ARENA_MAX=2` and `OMP_NUM_THREADS=2`).
     - `RLIMIT_FSIZE`: `256 MiB` per file; `RLIMIT_NOFILE`: `512`.
   - The outer MCP server enforces a hard wall-clock `timeout_ms` (killed via process-group `SIGKILL` on expiry, returning `error_code: "TIMEOUT"`), aligned with `harness-mcp`'s `kill_on_timeout` supervision.
4. **Offline Runtime Guarantee:**
   - All server environments are pre-synced during setup (`uv sync --frozen`). Runtime calls invoke `.venv/bin/python` directly (or `uv run --frozen --offline --no-sync`), guaranteeing zero runtime network fetches.

---

## 5. Parametric Source Header Invariant (`PARAMS`)

Every LLM-generated or user-edited `CadScript` (`Domain::Mechanical`) and `PcbScript` (`Domain::Pcb`) **must** declare explicit typed parameters at the top of the file:

- **Canonical Python Pattern (checked via AST before execution):**
  ```python
  from dataclasses import dataclass

  @dataclass
  class Params:
      enclosure_length_mm: float = 92.0  # mm
      enclosure_width_mm: float = 64.0   # mm
      wall_thickness_mm: float = 2.4     # mm
      mounting_hole_dia_mm: float = 3.2  # mm

  PARAMS = Params()
  ```
  *(Also supported: a top-level typed `PARAMS: dict[str, float | int | bool | str] = { ... }` literal when `@dataclass class Params` is not used, though `@dataclass class Params` + `PARAMS = Params()` is canonical.)*
- **Pre-Flight AST Validation Rules:**
  1. Source must parse cleanly with `ast.parse` (syntax errors return `SYNTAX_ERROR` with exact `line` & `column`).
  2. Either `@dataclass class Params` (with `PARAMS = Params(...)`) or top-level `PARAMS = { ... }` must appear near the top of the module (before geometry/board construction statements) with explicit primitive types/literals (`int`, `float`, `bool`, `str`) and at least 1 parameter. Violations return `MISSING_PARAMS_HEADER`.
  3. Forbidden imports/builtins (`subprocess`, `socket`, `urllib`, `http`, `ctypes`, `os.system`, `eval`, `exec`) are rejected at AST pre-check with `SANDBOX_VIOLATION` before spawning `bwrap`.
- **Override Injection:**
  - `parameter_overrides` passed to `cad_compile_parametric` or `eda_compile_board` are validated against the parsed parameter names/types and applied deterministically to `PARAMS` inside the sandboxed runner before calling `build(PARAMS)`.

---

## 6. Stage 4 Two-Phase Orchestration & `CrossDomainIcdV2` Contract

Stage 4 (`Stage::DomainEngineering`) runs strictly as a two-phase pipeline inside `harness-core`:

### Phase 4A — ICD Synthesis, Cross-Reference Validation & Freeze
1. **Inputs (Context Isolation Invariant):** Only active Decision Ledger records (`filter_active_decisions_at_stage`) + approved `Stage3FeasibilityOutput` (including `initial_icd`, `subsystems`, `system_budgets`, `criticality_matrix`) — **never** raw historical chat messages from Stages 0–3.
2. **Synthesis:** Systems/Integration LLM generates a candidate `CrossDomainIcdV2` conforming strictly to `prompts/v1/icd_v2.schema.json`.
3. **Validation:** `harness-core` validates the candidate via `sw/sw_validate_icd_and_openapi` (Schema Draft-07 + geometric/electrical/software cross-reference checks below), running up to the bounded repair loop on `SCHEMA_VALIDATION_ERROR`.
4. **Freeze:** Once valid, `CrossDomainIcdV2` is stored in the BLAKE3 CAS as `Domain::System`, `ArtifactKind::IcdJson`, `logical_name: "cross_domain_icd_v2.json"`.

### Phase 4B — Coupled Multi-Domain Generation
Mechanical (`cad`), PCB (`eda`), and Software (`sw`) agents run against the **identical frozen `CrossDomainIcdV2`**, active Decision Ledger, and their domain's Stage 3 subsystem/criticality specs.

### Coordinate Frame & Semantic Cross-Reference Rules (`icd_v2.schema.json`)
- **Coordinate Frames:**
  - `mechanical.*` (`enclosure_outer_bbox_mm`, `enclosure_cavity_mm`, `mounting_holes[].position_mm`, `connector_cutouts[].center_mm`) are in the **Enclosure Global Coordinate Frame (`mm`)**.
  - `pcb.*` (`outline_polygon_mm`, `mounting_holes[].position_mm` as 2D `[x, y]`, `keepout_zones[].polygon_mm`) and `electrical.connectors[].position_mm` (2D `[x, y]`) are in the **PCB Local 2D Coordinate Frame (`mm`)**.
  - Mapping from PCB Local `(x_pcb, y_pcb, z_local)` to Enclosure Global `P_enc`:
    $$P_{\text{enc}} = R_{xyz}(\text{pcb\_rotation\_deg}) \cdot [x_{\text{pcb}}, y_{\text{pcb}}, z_{\text{local}}]^T + \text{pcb\_origin\_in\_enclosure\_mm}$$
- **Mandatory Semantic Checks enforced by `sw_validate_icd_and_openapi`:**
  1. **Bounding Box & Cavity Fit:** Transformed `pcb.outline_polygon_mm` + `pcb.thickness_mm` + `max_component_height_top_mm` + `max_component_height_bottom_mm` must fit inside `mechanical.enclosure_cavity_mm` with at least `mechanical.min_clearance_mm` (where applicable, excluding intentional connector protrusion into cutouts).
  2. **Mounting Hole Alignment:** Every `pcb.mounting_holes[i].id` with a mating standoff must match a `mechanical.mounting_holes[j].id`, and the transformed 2D PCB hole center must align with the enclosure hole center projected onto the board plane within `max(tol_pcb, tol_mech)`.
  3. **Connector Cutout Integrity:** Every `electrical.connectors[]` with `has_enclosure_cutout == true` must be referenced by at least one `mechanical.connector_cutouts[].connector_id`, and every `mechanical.connector_cutouts[].connector_id` must exist in `electrical.connectors[]`.
  4. **Power Rail Budget Sum:** For every rail in `electrical.power_rails[]`, `sum(consumers[].peak_current_a) <= max_current_a` (warn if > 85% utilization, error if > 100%).
  5. **Software Protocol Binding:**
     - If `scope == "external_connector"`, `connector_id` **must** be non-null and match an existing `electrical.connectors[].connector_id`, and `signal_nets` must appear on that connector's `pins[].net_name`.
     - If `scope == "board_internal"` or `"wireless_or_network"`, `connector_id` **may be `null`** (and is not required to exist in `electrical.connectors[]`), allowing internal MCU↔sensor SPI/I2C/UART/GPIO/ADC/PWM buses and BLE/Wi-Fi/HTTP endpoints without failing cross-ref validation.

---

## 7. Exact MCP Tool Signatures, Uniform Error Payload & Real Toolchain Verification

All 3 MCP servers speak newline-delimited JSON-RPC 2.0 over stdio (`crates/harness-mcp/src/protocol.rs`).

### 7.1 Uniform Structured Error Payload (`is_error: true`, `structuredContent`)

```json
{
  "ok": false,
  "error_code": "SYNTAX_ERROR | MISSING_PARAMS_HEADER | SANDBOX_VIOLATION | KERNEL_ERROR | TOOLCHAIN_MISSING | ERC_DRC_FAILED | SCHEMA_VALIDATION_ERROR | TIMEOUT | INTERNAL_ERROR",
  "message": "Short actionable summary",
  "line": 42,
  "column": 8,
  "traceback": "Captured stderr / traceback (UTF-8, truncated to 32768 bytes)",
  "diagnostics": [
    {
      "severity": "error | warning",
      "code": "string",
      "message": "string",
      "location": "optional file:line or (x,y) mm"
    }
  ],
  "repair_hints": ["Concrete compiler/validator hints injected into the LLM repair prompt"],
  "sandbox_mode": "bwrap | unsandboxed_dev_override | none",
  "duration_ms": 412
}
```

### 7.2 `mcp-servers/cad` (`server_name = "cad"`)

- **`cad_compile_parametric`**
  - **Input:**
    ```json
    {
      "source_code": "string",
      "engine": "cadquery",
      "logical_name": "enclosure_main",
      "staging_dir": "/abs/path/to/job_staging_dir",
      "parameter_overrides": { "wall_thickness_mm": 2.4 },
      "export_formats": ["step", "stl", "3mf", "glb"],
      "mesh_linear_deflection_mm": 0.1,
      "mesh_angular_deflection_deg": 15.0,
      "icd_json": null,
      "timeout_ms": 45000
    }
    ```
  - **Invariants & Real Verification:**
    - `.glb` export must be a **single self-contained binary glTF 2.0 `.glb` container** (not split `.gltf` + `.bin`) compatible with `harness_render::cad::loader::load_gltf_slice`.
    - Computes exact OpenCASCADE B-Rep `bounding_box_mm`, `volume_mm3`, `surface_area_mm2`, `center_of_gravity_mm`, `solid_count`, `face_count`, `is_watertight`, and optional `named_interfaces` (tagged via assembly/workplane metadata).
  - **Output (`ok: true`):**
    ```json
    {
      "ok": true,
      "engine": "cadquery",
      "sandbox_mode": "bwrap",
      "duration_ms": 1840,
      "parameters": [
        { "name": "wall_thickness_mm", "type": "float", "value": 2.4, "unit": "mm", "line": 7 }
      ],
      "geometry_metadata": {
        "units": "mm",
        "bounding_box_mm": { "min": [0.0, 0.0, 0.0], "max": [92.0, 64.0, 28.0], "size": [92.0, 64.0, 28.0] },
        "volume_mm3": 34812.4,
        "surface_area_mm2": 21940.1,
        "center_of_gravity_mm": [46.0, 32.0, 13.8],
        "solid_count": 2,
        "face_count": 114,
        "is_watertight": true,
        "named_interfaces": []
      },
      "artifacts": [
        { "kind": "step", "logical_name": "enclosure_main.step", "filename": "enclosure_main.step", "mime_type": "model/step", "size_bytes": 48120, "blake3_hex": "...", "staging_path": ".../enclosure_main.step", "inline_utf8": null },
        { "kind": "stl", "logical_name": "enclosure_main.stl", "filename": "enclosure_main.stl", "mime_type": "model/stl", "size_bytes": 82010, "blake3_hex": "...", "staging_path": ".../enclosure_main.stl", "inline_utf8": null },
        { "kind": "three_mf", "logical_name": "enclosure_main.3mf", "filename": "enclosure_main.3mf", "mime_type": "model/3mf", "size_bytes": 29440, "blake3_hex": "...", "staging_path": ".../enclosure_main.3mf", "inline_utf8": null },
        { "kind": "gltf", "logical_name": "enclosure_main.glb", "filename": "enclosure_main.glb", "mime_type": "model/gltf-binary", "size_bytes": 61200, "blake3_hex": "...", "staging_path": ".../enclosure_main.glb", "inline_utf8": null }
      ],
      "stdout": "string",
      "stderr": "string"
    }
    ```
- **`cad_extract_parameters`**
  - **Input:** `{ "source_code": "string" }`
  - **Output:** `{ "ok": true, "has_params_header": true, "parameters": [ ... ] }`
- **`cad_check_health`**
  - **Input:** `{}`
  - **Output:** `{ "ok": true, "cadquery_version": "...", "ocp_version": "...", "bwrap_available": true, "bwrap_path": "/usr/bin/bwrap", "allow_unsandboxed_dev": false }`

### 7.3 `mcp-servers/eda` (`server_name = "eda"`)

- **`eda_compile_board`**
  - **Input:**
    ```json
    {
      "source_code": "string",
      "source_format": "py_kicad",
      "logical_name": "main_controller_pcb",
      "staging_dir": "/abs/path/to/job_staging_dir",
      "parameter_overrides": { "board_width_mm": 80.0 },
      "run_erc_drc": true,
      "export_fab": true,
      "fail_on_drc_errors": false,
      "icd_json": null,
      "timeout_ms": 60000
    }
    ```
  - **Invariants & Real KiCad 8 / 10.0.8 Verification (No Fake-Green Fallback):**
    - Emits valid KiCad `.kicad_sch` (`(version 20250610)`) and `.kicad_pcb` (`(version 20240108)`) S-expressions compatible with both `kicad-cli` 8/10.0.8+ and WP4's `harness_render::pcb::parser::parse_kicad_pcb` (KiCad 6/7/8/10 S-expression lowering).
    - Seeds minimal empty `sym-lib-table` and `fp-lib-table` (`(version 7)`) inside `/work/.config/kicad/` so `kicad-cli` executes fast without scanning unused global host libraries.
    - When `run_erc_drc == true` or `export_fab == true`, invokes real `kicad-cli` inside `bwrap`:
      - `kicad-cli sch erc --format json`
      - `kicad-cli pcb drc --format json`
      - `kicad-cli pcb export gerbers` + `kicad-cli pcb export drill` → packaged into `gerber_zip`
      - `kicad-cli sch export bom` → `bom_csv`
      - `kicad-cli pcb export pos --format csv` → `pnp_csv`
    - **If `kicad-cli` is missing at runtime:** sets `erc_drc.executed_with_kicad_cli = false`, emits an explicit `TOOLCHAIN_MISSING` diagnostic (`severity: "warning"` if `run_erc_drc == false`, or returns `is_error: true, error_code: "TOOLCHAIN_MISSING"` if `run_erc_drc == true` or `export_fab == true`), and **never** marks ERC/DRC as passed.
    - If `fail_on_drc_errors == true` and `(erc_errors > 0 || drc_errors > 0)`, returns `is_error: true, error_code: "ERC_DRC_FAILED"` with full JSON violations and `repair_hints`.
  - **Output (`ok: true`):**
    ```json
    {
      "ok": true,
      "source_format": "py_kicad",
      "kicad_cli_version": "8.0.x",
      "sandbox_mode": "bwrap",
      "duration_ms": 2310,
      "parameters": [ ... ],
      "board_metadata": {
        "units": "mm",
        "outline_bbox_mm": { "min": [0.0, 0.0], "max": [80.0, 52.0], "size": [80.0, 52.0] },
        "thickness_mm": 1.6,
        "layer_count": 4,
        "component_count": 28,
        "net_count": 19,
        "mounting_holes": [ { "id": "H1", "position_mm": [4.0, 4.0], "diameter_mm": 3.2 } ],
        "connectors": [ { "ref_des": "J1", "footprint": "USB_C_Receptacle", "side": "top", "position_mm": [40.0, 0.0], "rotation_deg": 0.0 } ]
      },
      "erc_drc": {
        "executed_with_kicad_cli": true,
        "passed": true,
        "erc_errors": 0,
        "erc_warnings": 1,
        "drc_errors": 0,
        "drc_warnings": 0,
        "unconnected_items": 0,
        "violations": []
      },
      "artifacts": [
        { "kind": "kicad_sch", "logical_name": "main_controller_pcb.kicad_sch", "filename": "main_controller_pcb.kicad_sch", "mime_type": "text/plain", "size_bytes": 18400, "blake3_hex": "...", "staging_path": ".../main_controller_pcb.kicad_sch", "inline_utf8": null },
        { "kind": "kicad_pcb", "logical_name": "main_controller_pcb.kicad_pcb", "filename": "main_controller_pcb.kicad_pcb", "mime_type": "text/plain", "size_bytes": 42100, "blake3_hex": "...", "staging_path": ".../main_controller_pcb.kicad_pcb", "inline_utf8": null },
        { "kind": "gerber_zip", "logical_name": "main_controller_pcb_gerbers.zip", "filename": "main_controller_pcb_gerbers.zip", "mime_type": "application/zip", "size_bytes": 95200, "blake3_hex": "...", "staging_path": ".../main_controller_pcb_gerbers.zip", "inline_utf8": null },
        { "kind": "bom_csv", "logical_name": "main_controller_pcb_bom.csv", "filename": "main_controller_pcb_bom.csv", "mime_type": "text/csv", "size_bytes": 1820, "blake3_hex": "...", "staging_path": ".../main_controller_pcb_bom.csv", "inline_utf8": null },
        { "kind": "pnp_csv", "logical_name": "main_controller_pcb_pnp.csv", "filename": "main_controller_pcb_pnp.csv", "mime_type": "text/csv", "size_bytes": 2150, "blake3_hex": "...", "staging_path": ".../main_controller_pcb_pnp.csv", "inline_utf8": null },
        { "kind": "erc_drc_json", "logical_name": "main_controller_pcb_erc_drc.json", "filename": "main_controller_pcb_erc_drc.json", "mime_type": "application/json", "size_bytes": 4120, "blake3_hex": "...", "staging_path": ".../main_controller_pcb_erc_drc.json", "inline_utf8": null }
      ],
      "stdout": "string",
      "stderr": "string"
    }
    ```
- **`eda_run_erc_drc`**
  - **Input:** `{ "kicad_sch_path": "string", "kicad_pcb_path": "string", "staging_dir": "string", "timeout_ms": 30000 }`
  - **Output:** `{ "ok": true, "sandbox_mode": "bwrap", "kicad_cli_version": "...", "erc_drc": { ... }, "artifacts": [ ... ] }`
- **`eda_check_health`**
  - **Input:** `{}`
  - **Output:** `{ "ok": true, "kicad_cli_available": true, "kicad_cli_version": "8.0.x", "bwrap_available": true, "bwrap_path": "/usr/bin/bwrap" }`

### 7.4 `mcp-servers/sw` (`server_name = "sw"`)

- **`sw_validate_icd_and_openapi`**
  - **Input:** `{ "icd_json": { ... }, "openapi_yaml": "string | null", "extra_json_schemas": {}, "staging_dir": "/abs/path/to/job_staging_dir" }`
  - **Output (`ok: true`):**
    ```json
    {
      "ok": true,
      "icd_valid": true,
      "openapi_valid": true,
      "cross_ref_checks": [
        { "check": "cavity_and_board_fit", "passed": true, "details": "..." },
        { "check": "mounting_hole_alignment", "passed": true, "details": "..." },
        { "check": "connector_cutout_refs", "passed": true, "details": "..." },
        { "check": "power_rail_budget", "passed": true, "details": "..." },
        { "check": "comms_protocol_bindings", "passed": true, "details": "..." }
      ],
      "warnings": [],
      "artifacts": [
        { "kind": "icd_json", "logical_name": "cross_domain_icd_v2.json", "filename": "cross_domain_icd_v2.json", "mime_type": "application/json", "size_bytes": 5120, "blake3_hex": "...", "staging_path": ".../cross_domain_icd_v2.json", "inline_utf8": null },
        { "kind": "openapi_yaml", "logical_name": "api_spec.yaml", "filename": "api_spec.yaml", "mime_type": "application/yaml", "size_bytes": 3200, "blake3_hex": "...", "staging_path": ".../api_spec.yaml", "inline_utf8": null }
      ]
    }
    ```
- **`sw_render_diagram_svg`**
  - **Invariants:** Uses Graphviz `dot -Tsvg` and/or Mermaid CLI (`mmdc`) configured with `htmlLabels: false` (pure SVG `<text>`/`<tspan>`, strictly zero `<foreignObject>` tags) so `harness_render::svg::SvgViewport` (`resvg`/`usvg`) renders every label cleanly. Do **not** build a custom Python graph-layout engine fallback; if the requested renderer binary (`dot` or `mmdc`) is absent, return `is_error: true, error_code: "TOOLCHAIN_MISSING"`.
  - **Input:** `{ "source": "string", "format": "dot | mermaid", "logical_name": "system_arch", "theme": "dark | light", "staging_dir": "/abs/path/to/job_staging_dir", "timeout_ms": 15000 }`
  - **Output (`ok: true`):**
    ```json
    {
      "ok": true,
      "renderer_used": "graphviz_dot | mermaid_cli",
      "sandbox_mode": "bwrap",
      "width_px": 960,
      "height_px": 540,
      "has_foreign_object": false,
      "artifacts": [
        {
          "kind": "diagram_svg",
          "logical_name": "system_arch.svg",
          "filename": "system_arch.svg",
          "mime_type": "image/svg+xml",
          "size_bytes": 14200,
          "blake3_hex": "...",
          "staging_path": ".../system_arch.svg",
          "inline_utf8": "<svg ... (only if <= 65536 bytes)>"
        }
      ]
    }
    ```
- **`sw_generate_scaffold`**
  - **Input:** `{ "logical_name": "firmware_app", "target_stack": "rust_embedded | cpp_freertos | python_service | rust_service", "sw_spec_json": { ... }, "icd_json": { ... }, "openapi_yaml": "string | null", "staging_dir": "/abs/path/to/job_staging_dir", "timeout_ms": 30000 }`
  - **Output (`ok: true`):**
    ```json
    {
      "ok": true,
      "target_stack": "rust_embedded",
      "file_count": 12,
      "files_manifest": ["Cargo.toml", "src/main.rs", "src/icd_bindings.rs", "..."],
      "artifacts": [
        { "kind": "sw_spec", "logical_name": "firmware_app_spec.md", "filename": "firmware_app_spec.md", "mime_type": "text/markdown", "size_bytes": 6400, "blake3_hex": "...", "staging_path": ".../firmware_app_spec.md", "inline_utf8": null },
        { "kind": "repo_scaffold_zip", "logical_name": "firmware_app_scaffold.zip", "filename": "firmware_app_scaffold.zip", "mime_type": "application/zip", "size_bytes": 18900, "blake3_hex": "...", "staging_path": ".../firmware_app_scaffold.zip", "inline_utf8": null }
      ]
    }
    ```
- **`sw_check_health`**
  - **Input:** `{}`
  - **Output:** `{ "ok": true, "dot_available": true, "dot_version": "...", "mmdc_available": false, "bwrap_available": true }`

---

## 8. Bounded Repair Loop & Short-Circuit Contract

`StageOrchestrator` executes Stage 4 domain generation (`Mechanical`, `Pcb`, `Software`) with a bounded self-repair loop:

1. **Retry Bounds:**
   - `max_retries` is clamped to `0..=4` (default `3`, hard cap `4`, meaning at most 5 total compile attempts: initial generation + 4 repairs).
2. **Error Classification & Immediate Short-Circuit (0 Retries):**
   - **Non-retryable (abort immediately, 0 LLM repair calls):**
     - `TOOLCHAIN_MISSING`
     - `SANDBOX_VIOLATION`
     - `INTERNAL_ERROR`
   - **Retryable (up to `max_retries`):**
     - `SYNTAX_ERROR`
     - `MISSING_PARAMS_HEADER`
     - `KERNEL_ERROR`
     - `ERC_DRC_FAILED`
     - `SCHEMA_VALIDATION_ERROR`
     - `TIMEOUT`
3. **Budget Gate & Transparency Emission:**
   - Before each repair LLM call, `harness-llm` evaluates its token/cost budget guard (`LlmBudgetGate`); if exhausted or cancelled via `CancellationToken`, the loop halts cleanly.
   - Every attempt (`attempt k / (1 + max_retries)`) records:
     - Structured `Message` / transparency payload (`RawPrompt`, `McpJsonRpc`, `ToolStdout` — capped, never raw binary base64) in SQLite.
     - Live status entry in WP2's `verification_logs` stream (`[cad|eda|sw] attempt k/N: <outcome>`).
   - Repair prompts include **only** the previous parametric script, structured `error_code`, `line`/`column`, truncated `traceback`, `diagnostics`, and `repair_hints` (never raw upstream chat transcripts).
   - On success, all staged artifacts are ingested into BLAKE3 CAS, a `Verification` record (`Tier1Heuristic`) is persisted, and the primary viewport artifact (`.glb`, `.kicad_pcb`, `.svg`) is published.
   - On retry exhaustion, the final failed script is still persisted as an editable CAS artifact (`metadata_json: { "compile_passed": false }`) so the engineer can inspect and fix it manually in WP2's Bottom Dock.

---

## 9. GUI Live-Edit Recompile Contract (`UiCommand::RecompileAndVerify`)

When the user edits a parametric source in WP2's Bottom Dock and clicks **Recompile & Re-verify** (`crates/harness-gui/src/bridge.rs`):

1. **Iteration Mutability Guard:**
   - Look up `Iteration` from `HarnessStore`; if `iteration.status != IterationStatus::InProgress` (`Frozen` or `Verified`), **reject immediately**, push an error to `streams.verification_logs`, set `status_banner`, and instruct the user to branch a new iteration before editing.
2. **Exact Same MCP Compile Path:**
   - Store the edited source text in BLAKE3 CAS (`active_source_artifact_id = Some(new_art.id)`).
   - Route by `(domain, kind)`:
     - `(Domain::Mechanical, ArtifactKind::CadScript)` → allocate `staging_dir` → call `cad/cad_compile_parametric`.
     - `(Domain::Pcb, ArtifactKind::PcbScript)` → allocate `staging_dir` → call `eda/eda_compile_board`.
     - `(Domain::Software | Domain::System, ArtifactKind::IcdJson | ArtifactKind::OpenApiYaml)` → allocate `staging_dir` → call `sw/sw_validate_icd_and_openapi`.
     - `(Domain::Software, ArtifactKind::Other("dot" | "mermaid"))` → allocate `staging_dir` → call `sw/sw_render_diagram_svg`.
   - Stream compiler stdout/stderr and structured diagnostics to `streams.verification_logs`.
3. **CAS Ingestion, Verification Persistence & Viewport Hot-Reload:**
   - Ingest every returned `staging_path` artifact into BLAKE3 CAS (`origin_artifact_id` / `logical_name` preserved for iteration diffing).
   - Persist a `Verification` record tied to the new source/output artifact hash (`VerificationStatus::Passed`, `Warning`, or `Failed` based on real `erc_drc` / compiler outcome).
   - Update `state.active_viewport_artifact_id` to the newly compiled primary viewport artifact (`.glb`, `.kicad_pcb`, or `.svg`) and call `publish_snapshot` + `egui_ctx.request_repaint()`, hot-reloading WP4's `wgpu` viewport automatically.

---

## 10. WP7: Criticality-Routed Verification & Stage 5 Integration Grader

This section locks the verification contracts implemented by `harness-verify` and the Tier 2 solver MCP. Units are never inferred: CAD/KiCad geometry stays in millimetres at the artifact boundary, while all physics and verification math is strict SI.

### 10.1 Unit & Coordinate Standard

1. **CAD/KiCad vs. physics units:**
   - CAD and `.kicad_pcb` coordinates, enclosure/cavity dimensions, PCB outlines, keepouts, and mounting-hole/connector positions remain in **millimetres (`mm`)**.
   - Physics/verification values are strict SI: `m`, `kg`, `s`, `K`, `Pa`, `W`, `N`, `A`, `V`.
   - `harness_verify::MM_TO_M = 1.0e-3`; conversion happens only at the verification/solver boundary.
   - Locked tolerances: `VERTEX_WELD_TOLERANCE_M = 1.0e-6` (1 micrometre), `CLEARANCE_EPSILON_M = 1.0e-5` (10 micrometres), and Stage 5 cavity/mounting-hole epsilon `1.0e-4 mm`.
2. **`CrossDomainIcdV2` PCB → enclosure transform:**
   - PCB local `[x_pcb, y_pcb, z_local]` maps to enclosure-global millimetres via:
     `P_enc = R_z(theta_z) * R_y(theta_y) * R_x(theta_x) * [x_pcb, y_pcb, z_local]^T + pcb_origin_in_enclosure_mm`.
   - The PCB component envelope uses `z_local ∈ [-max_component_height_bottom_mm, thickness_mm + max_component_height_top_mm]`.
   - Mounting-hole transforms use `z_local = 0`.
3. **Power-rail thresholds:**
   - `utilization = sum_peak_current_a / max_current_a`.
   - `<= 0.85` → `Passed`; `(0.85, 1.00]` → `Warning`; `> 1.00` → `Failed`.

### 10.2 `ResourceScheduler` & MCP Cancellation

1. **`ResourceLimits` defaults:**
   - `max_solver_threads = max(1, available_parallelism - 2)` (`ResourceScheduler::recommended_solver_threads()`).
   - `process_niceness = 10`; `max_memory_mib = 4096`; `wall_clock_timeout_ms = 300_000`.
   - `llm_drain_timeout_ms = 15_000`; `max_concurrent_tier2_jobs = 1`.
2. **Human gate & guard:**
   - `ResourceScheduler::acquire_tier2(...)` checks `human_confirmed` **before** touching the semaphore or `LocalInferenceGate`.
   - The RAII `SolverExecutionGuard` owns one semaphore permit plus an optional `LocalInferencePauseGuard`. Its field order drops the pause guard first, automatically resuming local inference, then releases the permit.
   - Caller `override_limits` are validated and hardware-capped; the guard exposes the final `effective_limits()`.
   - During `LocalInferenceGate` pause/drain, cancellation aborts the wait and releases both the pause hold and permit.
3. **MCP cancellation/teardown:**
   - `McpConfig::with_wp7_solver_server(...)` registers `solver` with `kill_on_timeout = true` and `kill_on_cancel = true`.
   - A cancelled Tier 2 call tears down the entire solver process group (including `bwrap --new-session` descendants), reaps the child, invalidates the cached session, and transparently respawns on the next call.

### 10.3 Tier 1 In-Process Rust Verifier (`harness-verify::tier1`)

1. **Inputs/outputs:**
   - `Tier1CheckInput { artifact_id, artifact_blake3_hash, meshes, min_clearance_m, analytical_checks, erc_drc_json }`.
   - `VerificationReport { artifact_id, artifact_blake3_hash, tier, status, checks, mass_properties, colliding_triangles, min_inter_part_clearance_m, pcb_markers, report_md }`.
   - `VerificationReport::to_collision_overlay()` preserves exact source-unit triangles; `VerificationReport::to_stage_verification_write()` produces the `StageVerificationWrite` persistence envelope.
2. **Mesh mass properties:**
   - `MeshMassPropertiesSi` reports `volume_m3`, `mass_kg`, and `center_of_gravity_m` as `Option`, and is `None` for non-watertight/open shells rather than fabricating values.
   - Watertightness, manifoldness, winding consistency, boundary/non-manifold edge counts, and degenerate triangles are always reported.
3. **Collision/PCB markers:**
   - `CollidingTriangleRef` → `harness_render::CollisionOverlay` via `to_collision_overlay`.
   - `evaluate_erc_drc()` returns `(VerificationCheckItem, Vec<harness_render::PcbMarker>)` with exact-millimetre marker positions.
4. **Strict-SI analytical checks (`AnalyticalCheckKind`):**
   - `CantileverBeamStress { tip_force_n, length_m, section_modulus_m3, yield_strength_pa, min_safety_factor }`
   - `AxialLoad { axial_force_n, cross_section_area_m2, yield_strength_pa, min_safety_factor }`
   - `EulerBuckling { compressive_force_n, youngs_modulus_pa, min_moment_of_inertia_m4, length_m, effective_length_factor_k, min_safety_factor }`
   - `ThermalConductionConvection { power_dissipation_w, ambient_temp_k, max_junction_temp_k, conduction_thickness_m, thermal_conductivity_w_mk, conduction_area_m2, convection_h_w_m2k, convection_area_m2, min_temp_margin_k }`
   - Non-finite, zero, negative, or physically nonsensical inputs fail with `VerifyError::InvalidInput`; boundary safety-factor comparisons are exact.
5. **Fail-closed KiCad ERC/DRC:**
   - Normalized ERC/DRC payloads must set `executed_with_kicad_cli == true`; `false` or missing forces `VerificationStatus::Failed`.
   - Missing normalized counts are never defaulted to zero. Raw `kicad-cli` JSON (`violations`, `unconnected_items`, `sheets[]`) is parsed; unrecognized schemas fail with `VerifyError::InvalidInput`.

### 10.4 Tier 2 Solver MCP (`mcp-servers/solver` + `harness-verify::tier2`)

1. **MCP surface:**
   - `solver_check_health` returns `{ ok, gmsh_available, ccx_available, ngspice_available, openfoam_available, bwrap_available, bwrap_path, allow_unsandboxed_dev, versions }`.
   - `solver_run_simulation` takes `{ spec, staging_dir, colormap }` and returns `{ ok, backend, sandbox_mode, duration_ms, converged, summary_metrics_si, scalar_field, artifacts }`.
   - Staged core artifacts are `solver_spec.json` and `solver.log`; FEA runs additionally stage `scalar_field.json`.
2. **`SolverSpecV1`:**
   - Strict `schema_version == "1.0"`, unknown-field rejection, finite/positive SI constants, `backend ∈ {calculix_structural, calculix_thermal, ngspice_transient, openfoam_cfd}`, `geometry_unit ∈ {mm, m}`, `max_threads >= 1`, `0 <= niceness <= 19`, `max_memory_mib > 0`, `timeout_ms > 0`.
   - Rust mirror types: `SolverBackend`, `GeometryUnit`, `SolverGeometrySpec`, `SolverMaterialSpec`, `SolverBoundaryCondition`, `SolverThermalSpec`, `SolverSpiceSpec`, `SolverCfdSpec`, `SolverOutputSpec`, `SolverLimitsSpec`, and `SolverSpecV1`.
3. **Sandbox/resource enforcement:**
   - `run_in_sandbox(..., niceness, max_memory_mib, on_stderr_line)` applies `os.nice()` in `preexec_fn`, `RLIMIT_AS` headroom `max(max_memory_mib * 4, 16384) MiB`, and a real RSS monitor over the solver process group plus `bwrap` descendants every ~50 ms.
   - Children run with `start_new_session=True`; timeout/RSS/exception teardown sends `SIGTERM`, waits `PROCESS_GROUP_GRACE_SEC = 0.5`, then `SIGKILL`, and reaps with `wait()`.
   - Solver stderr is streamed live with `[gmsh]`, `[ccx]`, `[ngspice]`, or `[openfoam]` prefixes.
4. **Result mapping:**
   - `.frd` parsing is fixed-width and produces von Mises stress in Pa, displacement in m, and temperature in K.
   - `.glb` traversal exactly matches `harness_render::cad::loader` (scene/node order, world transforms, triangle primitives, vertex order); `scalar_field.json` maps nodal results to every `.glb` vertex and emits `ScalarFieldOverlay` fields plus `field_name`.
   - `scalar_field.json` is hard-capped at `MAX_STAGED_ARTIFACT_BYTES = 128 * 1024 * 1024`.
   - `run_tier2_simulation()` acquires the scheduler guard first, clamps `spec.limits` to `guard.effective_limits()`, uses an isolated auto-deleted `TempDir`, fails closed on structured solver errors, canonicalizes and BLAKE3-verifies staged paths, validates expected mesh vertex counts, and persists artifacts/verifications when a `StageStorePort` is supplied.
5. **Error codes:**
   - `TOOLCHAIN_MISSING`, `INVALID_SPEC`, `MEMORY_LIMIT_EXCEEDED`, `NOT_IMPLEMENTED_BACKEND`, `TIMEOUT`, `SANDBOX_VIOLATION`, plus `KERNEL_ERROR` and `INTERNAL_ERROR` for execution failures. Solver errors are surfaced as `VerifyError::SolverFailed { code, message }`; missing binaries never produce a fake green result.

### 10.5 Stage 5 Cross-Domain Integration Grader (`harness-verify::stage5`)

1. **Mandatory zero-LLM deterministic checks** (`DeterministicCheckFinding { check_id, status, owning_domain, measured_si_or_mm, limit_si_or_mm, unit, message, evidence_json }`):
   - `pcb_cavity_clearance` — transformed PCB envelope vs. `mechanical.enclosure_cavity_mm`, optional `parry3d` enclosure-mesh clearance; `Passed` iff `clearance_mm + 1e-4 >= min_clearance_mm` and no mesh collision.
   - `mounting_hole_alignment` — transforms every PCB local hole, matches by ID or nearest unmatched mechanical hole, rejects unmatched/extra holes, and enforces `delta_mm <= max(tolerance_mm) + 1e-4` plus diameter consistency.
   - `power_rail_budget` — validates finite positive `max_current_a` and non-negative consumer peaks, rejects undefined rail references, and applies the `0.85`/`1.00` thresholds.
   - `hal_pinout_netlist_match` — parses `.kicad_pcb` nets and checks every `software.comms_protocols[].signal_nets`; when `repo_scaffold_zip_bytes` is supplied, inspects generated `icd_bindings`/`protocol` sources with a 4 MiB per-file and 64 MiB total decompressed cap. Without a scaffold it succeeds on the netlist check and records `"scaffold_zip_checked": false`.
   - All parsing and geometry/collision math runs inside `tokio::task::spawn_blocking` with `CancellationToken` checks.
2. **Semantic audit:**
   - `run_stage5_integration_audit(input, llm, store, prompt_registry, cancel)` runs all deterministic checks before any LLM call.
   - Only `filter_active_decisions(...)` entries are sent; superseded decisions and raw Stage 0–4 chat history are excluded, and `supersedes_decision_id` back-references are stripped from the prompt.
   - The request uses `PromptKey::Stage5IntegrationGrader`, `StageLlmTaskHint::IntegrationGrading`, the ICD, and structured deterministic findings JSON; the response is validated against the registered `stage5_integration_grader_output_v1` schema.
3. **Rust-authoritative boundary:**
   - `Stage5AuditReport.overall_status = max_severity(deterministic_findings ∪ semantic_findings)` (`Failed > Warning > Passed`). The LLM can never upgrade a deterministic failure.
   - If status is not `Failed`, `suggested_actions` includes `Stage5RoutingAction::AdvanceToMasterPacket`.
   - Any failed finding emits `Stage5RoutingAction::RouteBackToStage4` grouped by `owning_domain` with blocking finding IDs and `repair_brief_md`; `AdvanceToMasterPacket` is never emitted alongside a failure.
4. **Persistence and waivers:**
   - With a store, the Markdown `ArtifactKind::IntegrationReport` is persisted, and one `Verification` per deterministic check is written with `CriticalityTier::Tier3Integration`; `Stage5AuditReport.verification_ids` contains their IDs.
   - `WaiverRecord { engineer_rationale, approved_by, finding_ids, target_verification_id, target_artifact_id }` requires non-empty rationale/approver/findings and at least one target. `to_integration_waiver()` maps it to `IntegrationWaiver`; `apply_stage5_action(...)` commits a `Decision` at `Stage::IntegrationAudit` with `constraint_json = {"waiver": ...}`.
   - A committed waiver is recognized by `Decision::valid_waivers()` and `StageFsm::validate_advance`, unlocking `Stage::IntegrationAudit` → `Stage::MasterPacket` only after failed Tier 3 verifications are covered.

---

## 11. WP8: Master Engineering Packet Engine, Preview & Iteration Comparison

This section locks the WP8 contracts implemented by `harness-docs` and the WP8 additions in `harness-gui`. The packet engine is fully embedded: no `typst` CLI, LaTeX, Pandoc, browser, network call, or `@preview/...` package fetch is permitted at build time or runtime.

### 11.1 Crate & MSRV Matrix

1. **Workspace baseline (unchanged):**
   - `edition = "2021"`, `rust-version = "1.80"`, workspace lint `unsafe_code = "forbid"`.
   - `harness-docs` declares `#![forbid(unsafe_code)]`.
2. **Pinned packet dependencies (`crates/harness-docs/Cargo.toml`):**
   - `typst = "0.13.1"`, `typst-pdf = "0.13.1"`, `typst-render = "0.13.1"`.
   - `typst-assets = { version = "0.13.1", features = ["fonts"] }`.
   - `similar = "2.7"` for line diffs.
   - `zip = { version = "2", default-features = false, features = ["deflate"] }`.
   - `csv = "1.3"` for forgiving KiCad/EDA BOM parsing.
3. **Offline/pure-Rust invariant:**
   - All Typst layout, PDF export, rasterization, Markdown, BibTeX sanitization, BOM parsing, ZIP creation, and BLAKE3 hashing are in-process Rust.
   - No external binary execution, shell-out, HTTP, package download, or `@preview/...` resolution exists in the packet path.

### 11.2 `harness-docs` Public APIs & Invariants

1. **Embedded Typst world and rasterization:**
   - `HarnessTypstWorld::new(main_source, virtual_files, fixed_date)` builds the offline world; `.typ` virtual files are parsed and `fixed_date` deterministically drives `datetime.today()`.
   - `HarnessTypstWorld::compile() -> Result<(PagedDocument, Vec<TypstDiagnostic>), DocsError>`, `compile_pdf()`, `compile_renderable()`, and `export_pdf(&PagedDocument)` are the only packet compilation entry points.
   - `RenderablePacket::from_document(PagedDocument)`, `.page_count()`, `.page_sizes_pt() -> &[[f32; 2]]`, `.document()`, and `.render_page_rgba(page_index, pixel_per_pt)` preserve the layout tree for thread-safe page preview. `pixel_per_pt` is clamped to `0.05..=8.0`.
   - `RasterizedPage { page_index, width, height, rgba_premultiplied }` is tightly packed premultiplied RGBA8.
2. **Deterministic packet data model:**
   - `PacketDataModel { schema_version, header, stage0_intake, stage1_prior_art, sanitized_bibtex, cite_key_map, stage2_tradeoffs, stage3_feasibility, effective_criticality, decision_audit, icd_json, subsystem_specs, bom, verifications, stage5_audit, embedded_figures, figure_assets, data_notices }`.
   - `PacketHeader` carries project/iteration identity, lineage, status, stage, parent/branch metadata, `generated_at`, and `provenance`.
   - `Stage5IntegrationExport { overall_status, report_markdown, report_artifact_id, deterministic_checks, waivers, unwaived_failure_count, tier3_verification_count }` is authoritative: failed `Stage5CheckExport` rows and explicit `Stage5WaiverExport` rows are never removed, suppressed, or silently upgraded.
   - `Stage5CheckExport { verification_id, check_id, status, owning_domain, measured_si_or_mm, limit_si_or_mm, unit, evidence_json, report_md }`; `Stage5WaiverExport { decision_id, stage, domain, title, rationale, reason, target_verification_id, target_artifact_id, waived_finding_ids, committed_at }`.
   - `Decision::valid_waivers()` recognizes committed `IntegrationWaiver` records in active `Stage::IntegrationAudit` decisions; `unwaived_failure_count` counts only failed Tier 3 rows not covered by a valid waiver.
3. **Snapshot policy and serialized headless rendering:**
   - `SnapshotPolicy::{Skip, BestEffort, RequireSnapshots}` serializes as `skip`, `best_effort`, `require_snapshots`.
   - `capture_snapshots(...)` runs `HeadlessRenderer::new()` and CAD/PCB rendering inside `tokio::task::spawn_blocking`, guarded by a process-wide `HEADLESS_RENDER_LOCK` mutex so the live `eframe` surface never contends with packet capture.
   - `Skip` is GPU-free; `BestEffort` records `SnapshotNotice` rows and continues; `RequireSnapshots` fails closed when sources or snapshots are missing.
4. **Packet compilation and Stage 6 persistence:**
   - `compile_master_packet(store, iteration_id, &MasterPacketCompileOptions) -> Result<CompiledPacket, CompilerError>` aggregates Stages 0–5, renders the embedded template, compiles Typst, and optionally persists `ArtifactKind::TypstSource` and `ArtifactKind::PacketPdf` at `Stage::MasterPacket`.
   - `MasterPacketCompileOptions { persist_to_store, fixed_date, snapshot_policy, include_cad_section_view, cad_snapshot_size, pcb_snapshot_size }`.
   - `CompiledPacket { typst_source, virtual_asset_hashes, pdf_bytes, pdf_blake3, page_count, warnings, renderable, typst_source_artifact, packet_pdf_artifact }`.
   - `recompile_packet_from_cas(store, typst_artifact) -> Result<CompiledPacket, CompilerError>` restores the exact source, virtual-asset BLAKE3 digests, and fixed timestamp, and is expected to reproduce identical PDF bytes.
5. **Atomic exports and reproducible bundles:**
   - `export_packet_pdf(compiled, dest)` delegates to `write_atomic`.
   - `write_atomic(dest, bytes)` creates a sibling temp file, `flush()`es, `sync_all()`s, renames into place, and removes the temp file on any failure. No partial destination is left behind.
   - `collect_bundle_entries(store, iteration_id)` reads CAS-backed artifacts and maps stable archive paths (`sources/cad/...`, `sources/pcb/...`, `sources/software/...`, `interchange/mechanical/...`, `interchange/pcb/...`, `interchange/software/...`, `records/solver/...`, `records/stage/...`).
   - `export_iteration_bundle(store, iteration_id, &PacketDataModel, &CompiledPacket, dest, &BundleExportOptions) -> Result<BundleExportReport, ExportError>` builds generated packet entries (`packet/master_engineering_packet.pdf`, `.typ`, `.md`, `refs/stage1_references.bib`, `data/packet.json`, `records/icd.json`, `records/decision_ledger.json`, `records/verifications.json`, `records/stage5_integration_report.json`) plus CAS artifacts and writes the ZIP atomically.
   - `BundleManifest` (`manifest.json`) is schema `BUNDLE_SCHEMA_VERSION = "1.0"` and lists every payload `ManifestFileEntry { archive_path, size_bytes, blake3_hex, artifact_id, stage, domain, kind }` in strict lexicographic order, excluding the manifest itself.
   - `verify_reproducible_bundle(path)` rejects zip-slip via `validate_archive_name` plus `ZipFile::enclosed_name()`, rejects unlisted/missing/duplicate entries, enforces exact sizes and BLAKE3 digests, and returns the parsed `BundleManifest`. A one-byte mutation is an `ExportError::HashMismatch`.
6. **Iteration comparison:**
   - `compare_iterations(store, base_id, target_id) -> Result<IterationComparisonReport, DocsError>` combines the core `IterationDiff` with numeric deltas and bounded text diffs.
   - `MetricDelta { metric_key, label, domain, unit, base_value, target_value, delta, delta_pct, polarity, trend, source_label }` uses `MetricPolarity::{HigherIsBetter, LowerIsBetter, Neutral}` and `DeltaTrend::{Improved, Regressed, Unchanged, ChangedNeutral}`.
   - `ModifiedSourceDiff { logical_name, domain, kind, base_artifact_id, target_artifact_id, base_hash, target_hash, added_lines, removed_lines, hunks }`; `TextDiffHunk { base_start_line, target_start_line, lines }`; `TextDiffLine { tag, base_line_no, target_line_no, content }`; `DiffLineTag::{Equal, Insert, Delete}` with exact 1-based line numbers.
   - `IterationComparisonReport { diff, metric_deltas, modified_sources }`. Text diffing is capped at `MAX_DIFF_BYTES = 4 MiB` per file and skips binary/NUL/non-UTF-8 blobs.

### 11.3 `harness-gui` WP8 Contracts

1. **Packet viewport payload and slot:**
   - `ViewportPayload::PacketDocument(Arc<harness_docs::RenderablePacket>)` is the only payload that carries a layouted Typst document. Its manual `Debug` reports `page_count`; `ViewportPayload::byte_len()` also reports `page_count` for this variant.
   - `PacketPreviewSlot` has slot id `"wp8.packet.typst"`, title `"Master Packet Preview"`, and supports `ViewportKind::PdfDocument`.
   - `PacketPreviewSlot::new(egui_ctx)` starts a dedicated `wp8-packet-raster` thread fed by a bounded `sync_channel` of capacity `2`. Raster results are polled with `try_recv()` on the UI thread; stale generations/request IDs are dropped.
   - Constants: `MAX_CACHED_PAGES = 8`, `MAX_CACHE_BYTES = 64 * 1024 * 1024` (64 MiB), `MAX_RASTER_DIM = 2560`, and `ZOOM_TIERS = [0.5, 0.75, 1.0, 1.5, 2.0, 3.0]`. The raster scale is clamped to `0.05..=8.0` and capped by `MAX_RASTER_DIM`.
   - The texture cache is a strict LRU: it evicts by page count and byte budget, ignores any single raster larger than `MAX_CACHE_BYTES`, and fully clears on artifact switch, clear, and teardown while bumping the monotonic `generation` token. `cached_page_count()`, `cached_bytes()`, and `generation()` expose cache/telemetry state for tests.
   - `register_wp8_slots(&mut ViewportRegistry, egui::Context) -> Result<(), ViewportError>` registers the slot; `HarnessApp::register_wp8_slots()` and `main.rs` call it.
2. **Top-level commands and snapshots:**
   - `UiCommand` WP8 additions:
     - `CompileMasterPacket { iteration_id }`
     - `ExportPacketPdf { iteration_id, dest_path }`
     - `ExportReproducibleBundle { iteration_id, dest_path }`
     - `CompareIterations { base_iteration_id, target_iteration_id }`
     - `ClearIterationComparison`
   - `AppSnapshot` WP8 additions:
     - `packet_preview: Option<Arc<PacketPreviewSnapshot>>`
     - `is_packet_compiling: bool`
     - `last_export_notice: Option<Arc<str>>`
     - `iteration_comparison: Option<Arc<IterationComparisonReport>>`
   - `PacketPreviewSnapshot { artifact_id, blake3_hash, page_count, page_sizes_pt: Arc<[[f32; 2]]>, warnings: Arc<[String]>, is_compiling }`.
   - All compilation, cold-start reconstruction (`recompile_packet_from_cas`), PDF/ZIP export, and `compare_iterations` work runs in the background runtime; the UI thread only sends `UiCommand`s and reads immutable snapshots.
3. **Stage 6 Master Packet card:**
   - `render_master_packet_card` is rendered for `Stage::MasterPacket`. It shows compile state (`packet_preview`, `is_packet_compiling`), page/warning counts, the latest Stage 6 `ArtifactKind::PacketPdf` digest, editable PDF/ZIP destinations, `Export PDF` / `Export ZIP Bundle`, the last export notice, and `Approve & Complete Iteration`.
   - Default destinations are `<HARNESS_DATA_DIR or .harness_data>/exports/<project>_<version>.pdf` and `.zip`.
   - Export buttons dispatch `UiCommand::ExportPacketPdf` / `UiCommand::ExportReproducibleBundle`; completion dispatches `UiCommand::ApproveAndAdvance { iteration_id, stage: Stage::MasterPacket }`.
4. **Iteration comparison dock view:**
   - `WorkbenchTab::IterationComparison` lives in the Center-Right zone alongside `Viewport(ViewportPaneId::PRIMARY)`, is non-closeable, and is rendered by `render_iteration_comparison(ui, &AppSnapshot, &mut UiLocalState, &RuntimeBridge)`.
   - The Left Rail `Compare…` action pre-selects the parent iteration (or the first other iteration) as base and the clicked/active iteration as target, dispatches `UiCommand::CompareIterations`, and sets `UiLocalState::focus_iteration_comparison`.
   - `ComparisonDiffMode::{Unified, SideBySide}` controls `flatten_diff_rows(&[TextDiffHunk], ComparisonDiffMode) -> Vec<DiffRow>`, where `DiffRow::{HunkHeader { base_start_line, target_start_line, base_lines, target_lines }, Unified(TextDiffLine), SideBySide { left: Option<TextDiffLine>, right: Option<TextDiffLine> }}`. Side-by-side rows pair adjacent deletion/insertion blocks index-by-index; unbalanced blocks leave one cell empty.
   - `UiLocalState` comparison state: `comparison_base_iteration_id`, `comparison_target_iteration_id`, `comparison_diff_mode`, `comparison_selected_source`, `focus_iteration_comparison`. `reset_comparison_state()` clears all of them without touching unrelated dirty source buffers; `on_snapshot_updated()` invokes it whenever `active_project_id` changes.
   - The view renders structured decision supersession, verification transitions, a metric-delta grid with `DeltaTrend` badges, and virtualized `ScrollArea::show_rows` source diffs with exact line numbers and green/red insertion/deletion tinting.
