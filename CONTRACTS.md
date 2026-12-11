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
   - Unsandboxed execution is permitted **only** when `VEDI_ALLOW_UNSANDBOXED_DEV=1` is explicitly set in the environment (intended solely for non-Linux hosts or nested container CI where user namespaces are unavailable).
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
   - Workspace directories (`/home/faiz/Projects/Vedi`, `$HOME`, `staging_dir`) are **not** bound into the sandbox.
3. **Process & Resource Limits (`RLIMIT` + Wall-Clock):**
   - Inside the `preexec_fn` launcher (`mcp-servers/common/src/vedi_mcp_common/sandbox.py`), set:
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
