"""AST validation and extraction for top-of-file typed PARAMS headers."""

from __future__ import annotations

import ast
import re
import traceback
from dataclasses import dataclass
from typing import Any

from .errors import ErrorCode, ToolError

FORBIDDEN_IMPORTS = frozenset({
    "subprocess",
    "ctypes",
    "cffi",
    "multiprocessing",
    "pty",
    "resource",
    "importlib",
})

FORBIDDEN_BUILTINS = frozenset({
    "eval",
    "exec",
    "compile",
    "__import__",
    "breakpoint",
})

ALLOWED_PRIMITIVE_TYPES = frozenset({"float", "int", "bool", "str"})

_SUFFIX_UNITS = (
    ("_mm", "mm"),
    ("_deg", "deg"),
    ("_rad", "rad"),
    ("_hz", "Hz"),
    ("_khz", "kHz"),
    ("_mhz", "MHz"),
    ("_mv", "mV"),
    ("_ma", "mA"),
    ("_v", "V"),
    ("_a", "A"),
    ("_w", "W"),
    ("_c", "C"),
    ("_g", "g"),
    ("_s", "s"),
    ("_ms", "ms"),
)

_COMMENT_UNIT_RE = re.compile(r"#\s*(mm|deg|rad|Hz|kHz|MHz|mV|mA|V|A|W|C|g|s|ms)\b")


@dataclass(frozen=True)
class ParamSpec:
    name: str
    type_name: str
    value: float | int | bool | str
    unit: str | None
    line: int

    def to_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "type": self.type_name,
            "value": self.value,
            "unit": self.unit,
            "line": self.line,
        }


def _infer_unit(name: str, source_line: str) -> str | None:
    m = _COMMENT_UNIT_RE.search(source_line)
    if m:
        return m.group(1)
    lower = name.lower()
    for suffix, unit in _SUFFIX_UNITS:
        if lower.endswith(suffix):
            return unit
    return None


def _eval_literal(node: ast.AST) -> float | int | bool | str:
    try:
        val = ast.literal_eval(node)
    except Exception as exc:
        raise ToolError(
            error_code=ErrorCode.MISSING_PARAMS_HEADER,
            message="Parameter default must be a primitive literal (float, int, bool, or str)",
            line=getattr(node, "lineno", None),
            column=getattr(node, "col_offset", None),
            repair_hints=[
                "Use literal numbers, booleans, or strings for all top-level PARAMS defaults."
            ],
        ) from exc
    if not isinstance(val, (bool, int, float, str)):
        raise ToolError(
            error_code=ErrorCode.MISSING_PARAMS_HEADER,
            message=f"Unsupported parameter literal type `{type(val).__name__}`; expected float, int, bool, or str",
            line=getattr(node, "lineno", None),
            repair_hints=["Use float, int, bool, or str values in PARAMS."],
        )
    return val


def _type_name_of_value(val: Any) -> str:
    # Check bool before int because bool subclasses int in Python.
    if isinstance(val, bool):
        return "bool"
    if isinstance(val, int):
        return "int"
    if isinstance(val, float):
        return "float"
    if isinstance(val, str):
        return "str"
    raise TypeError(f"Unsupported parameter type: {type(val).__name__}")


def _annotation_name(ann: ast.AST | None) -> str | None:
    if ann is None:
        return None
    if isinstance(ann, ast.Name) and ann.id in ALLOWED_PRIMITIVE_TYPES:
        return ann.id
    return None


def _check_ast_safety(tree: ast.Module) -> None:
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                root = alias.name.split(".")[0]
                if root in FORBIDDEN_IMPORTS:
                    raise ToolError(
                        error_code=ErrorCode.SANDBOX_VIOLATION,
                        message=f"Forbidden import `{alias.name}` in parametric script",
                        line=node.lineno,
                        column=node.col_offset,
                        repair_hints=[f"Remove import `{alias.name}`; only pure CAD/EDA computation is allowed."],
                    )
        elif isinstance(node, ast.ImportFrom):
            mod = (node.module or "").split(".")[0]
            if mod in FORBIDDEN_IMPORTS:
                raise ToolError(
                    error_code=ErrorCode.SANDBOX_VIOLATION,
                    message=f"Forbidden import from `{node.module}` in parametric script",
                    line=node.lineno,
                    column=node.col_offset,
                    repair_hints=[f"Remove import from `{node.module}`."],
                )
        elif isinstance(node, ast.Call):
            if isinstance(node.func, ast.Name) and node.func.id in FORBIDDEN_BUILTINS:
                raise ToolError(
                    error_code=ErrorCode.SANDBOX_VIOLATION,
                    message=f"Forbidden dynamic execution call `{node.func.id}()`",
                    line=node.lineno,
                    column=node.col_offset,
                    repair_hints=[f"Remove `{node.func.id}()` call."],
                )


def _is_docstring_stmt(stmt: ast.stmt) -> bool:
    return (
        isinstance(stmt, ast.Expr)
        and isinstance(stmt.value, ast.Constant)
        and isinstance(stmt.value.value, str)
    )


def _is_dataclass_decorator(dec: ast.AST) -> bool:
    if isinstance(dec, ast.Name):
        return dec.id == "dataclass"
    if isinstance(dec, ast.Attribute):
        return dec.attr == "dataclass"
    if isinstance(dec, ast.Call):
        return _is_dataclass_decorator(dec.func)
    return False


def _parse_params_header(
    tree: ast.Module, source_lines: list[str]
) -> tuple[list[ParamSpec], ast.ClassDef | None, ast.Assign | ast.AnnAssign | None]:
    """Locate and validate top-of-file @dataclass Params + PARAMS=Params() or PARAMS={...}."""
    header_params_cls: ast.ClassDef | None = None
    header_params_assign: ast.Assign | ast.AnnAssign | None = None

    for idx, stmt in enumerate(tree.body):
        if idx == 0 and _is_docstring_stmt(stmt):
            continue
        if isinstance(stmt, (ast.Import, ast.ImportFrom)):
            continue
        if isinstance(stmt, ast.ClassDef) and stmt.name == "Params" and header_params_cls is None:
            if not any(_is_dataclass_decorator(d) for d in stmt.decorator_list):
                raise ToolError(
                    error_code=ErrorCode.MISSING_PARAMS_HEADER,
                    message="`class Params` must be decorated with `@dataclass`",
                    line=stmt.lineno,
                    repair_hints=["Decorate `class Params:` with `@dataclass` from `dataclasses`."],
                )
            header_params_cls = stmt
            continue

        is_params_assign = False
        if isinstance(stmt, ast.Assign):
            is_params_assign = (
                len(stmt.targets) == 1
                and isinstance(stmt.targets[0], ast.Name)
                and stmt.targets[0].id == "PARAMS"
            )
        elif isinstance(stmt, ast.AnnAssign):
            is_params_assign = (
                isinstance(stmt.target, ast.Name) and stmt.target.id == "PARAMS"
            )

        if is_params_assign:
            header_params_assign = stmt
            break

        # Any other executable statement before PARAMS violates top-of-file invariant.
        raise ToolError(
            error_code=ErrorCode.MISSING_PARAMS_HEADER,
            message="Top-of-file typed PARAMS header must appear before executable statements",
            line=stmt.lineno,
            repair_hints=[
                "Declare `@dataclass class Params:` and `PARAMS = Params()` (or `PARAMS = {...}`) at the top of the file immediately after imports."
            ],
        )

    if header_params_assign is None:
        raise ToolError(
            error_code=ErrorCode.MISSING_PARAMS_HEADER,
            message="Script must declare explicit typed `PARAMS` at the top of the file",
            line=1,
            repair_hints=[
                "Add `@dataclass\\nclass Params:\\n    width_mm: float = 50.0\\nPARAMS = Params()` at the top of the script."
            ],
        )

    specs: list[ParamSpec] = []
    if header_params_cls is not None:
        val_node = (
            header_params_assign.value
            if isinstance(header_params_assign, (ast.Assign, ast.AnnAssign))
            else None
        )
        if not (
            isinstance(val_node, ast.Call)
            and isinstance(val_node.func, ast.Name)
            and val_node.func.id == "Params"
        ):
            raise ToolError(
                error_code=ErrorCode.MISSING_PARAMS_HEADER,
                message="`PARAMS` must be initialized from `Params(...)`",
                line=header_params_assign.lineno,
                repair_hints=["Set `PARAMS = Params()` directly below `class Params:`."],
            )
        for member in header_params_cls.body:
            if _is_docstring_stmt(member):
                continue
            if not isinstance(member, ast.AnnAssign) or not isinstance(member.target, ast.Name):
                raise ToolError(
                    error_code=ErrorCode.MISSING_PARAMS_HEADER,
                    message="Every field in `class Params` must have a type annotation and literal default",
                    line=member.lineno,
                    repair_hints=["Annotate each parameter field, e.g. `wall_mm: float = 2.0`."],
                )
            ann_type = _annotation_name(member.annotation)
            if ann_type is None:
                raise ToolError(
                    error_code=ErrorCode.MISSING_PARAMS_HEADER,
                    message=f"Parameter `{member.target.id}` must use a primitive type annotation (float, int, bool, or str)",
                    line=member.lineno,
                    repair_hints=["Use `float`, `int`, `bool`, or `str` annotations in `class Params`."],
                )
            if member.value is None:
                raise ToolError(
                    error_code=ErrorCode.MISSING_PARAMS_HEADER,
                    message=f"Parameter `{member.target.id}` must provide a default literal value",
                    line=member.lineno,
                )
            lit_val = _eval_literal(member.value)
            val_type = _type_name_of_value(lit_val)
            # Allow int literal for float annotation (e.g. `length_mm: float = 50`).
            if ann_type == "float" and val_type == "int":
                lit_val = float(lit_val)
                val_type = "float"
            elif ann_type != val_type:
                raise ToolError(
                    error_code=ErrorCode.MISSING_PARAMS_HEADER,
                    message=f"Parameter `{member.target.id}` annotated as `{ann_type}` has `{val_type}` default",
                    line=member.lineno,
                )
            src_line = (
                source_lines[member.lineno - 1]
                if 1 <= member.lineno <= len(source_lines)
                else ""
            )
            specs.append(
                ParamSpec(
                    name=member.target.id,
                    type_name=ann_type,
                    value=lit_val,
                    unit=_infer_unit(member.target.id, src_line),
                    line=member.lineno,
                )
            )
    else:
        dict_node = header_params_assign.value
        if not isinstance(dict_node, ast.Dict):
            raise ToolError(
                error_code=ErrorCode.MISSING_PARAMS_HEADER,
                message="`PARAMS` must be a `Params()` instance or a dict literal `{...}`",
                line=header_params_assign.lineno,
                repair_hints=["Declare `@dataclass class Params:` + `PARAMS = Params()` or `PARAMS = {...}`."],
            )
        for k_node, v_node in zip(dict_node.keys, dict_node.values):
            if k_node is None:
                raise ToolError(
                    error_code=ErrorCode.MISSING_PARAMS_HEADER,
                    message="Dict unpacking is not allowed in top-level `PARAMS`",
                    line=dict_node.lineno,
                )
            key_val = _eval_literal(k_node)
            if not isinstance(key_val, str) or not key_val:
                raise ToolError(
                    error_code=ErrorCode.MISSING_PARAMS_HEADER,
                    message="`PARAMS` dict keys must be non-empty strings",
                    line=getattr(k_node, "lineno", dict_node.lineno),
                )
            lit_val = _eval_literal(v_node)
            val_type = _type_name_of_value(lit_val)
            line_no = getattr(v_node, "lineno", dict_node.lineno)
            src_line = (
                source_lines[line_no - 1] if 1 <= line_no <= len(source_lines) else ""
            )
            specs.append(
                ParamSpec(
                    name=key_val,
                    type_name=val_type,
                    value=lit_val,
                    unit=_infer_unit(key_val, src_line),
                    line=line_no,
                )
            )

    if not specs:
        raise ToolError(
            error_code=ErrorCode.MISSING_PARAMS_HEADER,
            message="`PARAMS` header must declare at least 1 editable parameter",
            line=header_params_assign.lineno,
            repair_hints=["Add at least one typed parameter inside `Params` / `PARAMS`."],
        )

    return specs, header_params_cls, header_params_assign


def extract_and_validate_params(
    source_code: str, check_safety: bool = True
) -> list[dict[str, Any]]:
    """Parse `source_code`, enforce AST safety & top-of-file `PARAMS`, and return param dicts."""
    try:
        tree = ast.parse(source_code)
    except SyntaxError as exc:
        raise ToolError(
            error_code=ErrorCode.SYNTAX_ERROR,
            message=f"Python syntax error: {exc.msg}",
            line=exc.lineno,
            column=exc.offset,
            traceback=traceback.format_exc(),
            repair_hints=[
                f"Fix Python syntax at line {exc.lineno}, column {exc.offset}: {exc.msg}"
            ],
        ) from exc

    if check_safety:
        _check_ast_safety(tree)

    specs, _, _ = _parse_params_header(tree, source_code.splitlines())
    return [s.to_dict() for s in specs]


def apply_overrides_to_source(
    source_code: str, overrides: dict[str, Any] | None
) -> tuple[str, list[dict[str, Any]]]:
    """Validate `PARAMS` and deterministically apply `parameter_overrides` into source."""
    specs_dicts = extract_and_validate_params(source_code, check_safety=True)
    if not overrides:
        return source_code, specs_dicts

    by_name = {p["name"]: p for p in specs_dicts}
    coerced: dict[str, Any] = {}
    for key, raw_val in overrides.items():
        if key not in by_name:
            raise ToolError(
                error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
                message=f"Unknown parameter override `{key}`; declared parameters: {sorted(by_name)}",
                repair_hints=[f"Use one of the declared parameter names: {sorted(by_name)}"],
            )
        expected_type = by_name[key]["type"]
        if expected_type == "bool":
            if not isinstance(raw_val, bool):
                raise ToolError(
                    error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
                    message=f"Parameter `{key}` expects bool, got {type(raw_val).__name__}",
                )
            coerced[key] = raw_val
        elif expected_type == "int":
            if isinstance(raw_val, bool) or not isinstance(raw_val, int):
                raise ToolError(
                    error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
                    message=f"Parameter `{key}` expects int, got {type(raw_val).__name__}",
                )
            coerced[key] = raw_val
        elif expected_type == "float":
            if isinstance(raw_val, bool) or not isinstance(raw_val, (int, float)):
                raise ToolError(
                    error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
                    message=f"Parameter `{key}` expects float, got {type(raw_val).__name__}",
                )
            coerced[key] = float(raw_val)
        elif expected_type == "str":
            if not isinstance(raw_val, str):
                raise ToolError(
                    error_code=ErrorCode.SCHEMA_VALIDATION_ERROR,
                    message=f"Parameter `{key}` expects str, got {type(raw_val).__name__}",
                )
            coerced[key] = raw_val

    tree = ast.parse(source_code)
    _, cls_node, assign_node = _parse_params_header(tree, source_code.splitlines())

    if cls_node is not None:
        for member in cls_node.body:
            if isinstance(member, ast.AnnAssign) and isinstance(member.target, ast.Name):
                if member.target.id in coerced:
                    member.value = ast.Constant(value=coerced[member.target.id])
    elif assign_node is not None and isinstance(assign_node.value, ast.Dict):
        for k_node, idx in zip(assign_node.value.keys, range(len(assign_node.value.values))):
            if k_node is not None:
                k_val = ast.literal_eval(k_node)
                if k_val in coerced:
                    assign_node.value.values[idx] = ast.Constant(value=coerced[k_val])

    ast.fix_missing_locations(tree)
    patched_source = ast.unparse(tree)
    updated_specs = []
    for item in specs_dicts:
        copy = dict(item)
        if copy["name"] in coerced:
            copy["value"] = coerced[copy["name"]]
        updated_specs.append(copy)
    return patched_source, updated_specs
