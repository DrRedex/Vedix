//! Fail-closed ERC/DRC evaluation for normalized WP6 payloads and raw `kicad-cli` JSON.

use harness_core::VerificationStatus;
use harness_render::{MarkerSeverity, PcbMarker};
use serde_json::{json, Map, Value};

use super::VerificationCheckItem;
use crate::error::VerifyError;

const CHECK_ID: &str = "erc_drc";

/// Extracts an exact-millimetre 2D point from a JSON value (`[x, y]` or `{ "x": .., "y": .. }`).
fn parse_point(value: &Value) -> Option<[f32; 2]> {
    if let Some(array) = value.as_array() {
        if array.len() == 2 {
            let x = array[0].as_f64()?;
            let y = array[1].as_f64()?;
            if x.is_finite() && y.is_finite() {
                return Some([x as f32, y as f32]);
            }
        }
        return None;
    }
    let object = value.as_object()?;
    let x = object.get("x").and_then(Value::as_f64)?;
    let y = object.get("y").and_then(Value::as_f64)?;
    if x.is_finite() && y.is_finite() {
        Some([x as f32, y as f32])
    } else {
        None
    }
}

/// Finds a board position across the normalized (`position_mm`) and raw (`items[0].pos`) shapes.
fn extract_position(value: &Value) -> Option<[f32; 2]> {
    for key in ["position_mm", "pos", "position"] {
        if let Some(candidate) = value.get(key) {
            if let Some(point) = parse_point(candidate) {
                return Some(point);
            }
        }
    }
    value
        .get("items")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("pos"))
        .and_then(parse_point)
}

fn severity_of(value: &Value) -> MarkerSeverity {
    match value.get("severity").and_then(Value::as_str) {
        Some(sev) if sev.eq_ignore_ascii_case("error") => MarkerSeverity::Error,
        _ => MarkerSeverity::Warning,
    }
}

fn code_of(value: &Value, default_code: &str) -> String {
    value
        .get("rule")
        .or_else(|| value.get("type"))
        .and_then(Value::as_str)
        .unwrap_or(default_code)
        .to_owned()
}

fn message_of(value: &Value) -> String {
    value
        .get("message")
        .or_else(|| value.get("description"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Converts a violation into a [`PcbMarker`] only when it carries a valid 2D position.
fn marker_for(value: &Value, id: String, default_code: &str) -> Option<PcbMarker> {
    let position_mm = extract_position(value)?;
    Some(PcbMarker {
        id,
        position_mm,
        severity: severity_of(value),
        code: code_of(value, default_code),
        message: message_of(value),
    })
}

fn require_count(object: &Map<String, Value>, key: &str) -> Result<u64, VerifyError> {
    match object.get(key) {
        Some(Value::Number(number)) => number.as_u64().ok_or_else(|| {
            VerifyError::InvalidInput(format!(
                "normalized ERC/DRC `{key}` must be a non-negative integer"
            ))
        }),
        Some(_) => Err(VerifyError::InvalidInput(format!(
            "normalized ERC/DRC `{key}` must be a non-negative integer"
        ))),
        None => Err(VerifyError::InvalidInput(format!(
            "normalized ERC/DRC JSON is missing `{key}`; refusing to default it to zero"
        ))),
    }
}

fn array_field<'a>(
    object: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a Vec<Value>>, VerifyError> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::Array(items)) => Ok(Some(items)),
        Some(_) => Err(VerifyError::InvalidInput(format!(
            "ERC/DRC `{key}` must be an array"
        ))),
    }
}

struct RawAccumulator {
    errors: u64,
    warnings: u64,
    unconnected: u64,
    checked: u64,
    markers: Vec<PcbMarker>,
}

impl RawAccumulator {
    fn new() -> Self {
        Self {
            errors: 0,
            warnings: 0,
            unconnected: 0,
            checked: 0,
            markers: Vec::new(),
        }
    }

    fn push(&mut self, value: &Value, domain: &str, force_error: bool, default_code: &str) -> Result<(), VerifyError> {
        if !value.is_object() {
            return Err(VerifyError::InvalidInput(format!(
                "ERC/DRC {domain} entry is not a JSON object"
            )));
        }
        self.checked += 1;
        let is_error = force_error || severity_of(value) == MarkerSeverity::Error;
        if is_error {
            self.errors += 1;
        } else {
            self.warnings += 1;
        }
        if force_error {
            self.unconnected += 1;
        }
        if let Some(marker) = marker_for(
            value,
            format!("{domain}-{}", self.checked),
            default_code,
        ) {
            self.markers.push(marker);
        }
        Ok(())
    }
}

fn parse_normalized(
    object: &Map<String, Value>,
) -> Result<(VerificationCheckItem, Vec<PcbMarker>), VerifyError> {
    let executed = match object.get("executed_with_kicad_cli") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(VerifyError::InvalidInput(
                "`executed_with_kicad_cli` must be a boolean".to_owned(),
            ));
        }
    };
    let passed_field = match object.get("passed") {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => {
            return Err(VerifyError::InvalidInput(
                "`passed` must be a boolean".to_owned(),
            ));
        }
    };

    // These counts are mandatory in the normalized WP6 schema: a missing count is never treated as
    // zero, because that would let an incomplete payload fake a green result.
    let erc_errors = require_count(object, "erc_errors")?;
    let erc_warnings = require_count(object, "erc_warnings")?;
    let drc_errors = require_count(object, "drc_errors")?;
    let drc_warnings = require_count(object, "drc_warnings")?;
    let unconnected_items = require_count(object, "unconnected_items")?;

    let violations = array_field(object, "violations")?;
    let mut markers = Vec::new();
    if let Some(violations) = violations {
        for (index, violation) in violations.iter().enumerate() {
            if !violation.is_object() {
                return Err(VerifyError::InvalidInput(
                    "normalized ERC/DRC violation is not a JSON object".to_owned(),
                ));
            }
            let domain = violation
                .get("domain")
                .and_then(Value::as_str)
                .unwrap_or("erc_drc");
            if let Some(marker) = marker_for(
                violation,
                format!("{domain}-{index}"),
                "erc_drc_violation",
            ) {
                markers.push(marker);
            }
        }
    }

    let has_errors = erc_errors > 0 || drc_errors > 0 || unconnected_items > 0
        || passed_field == Some(false);
    let has_warnings = erc_warnings > 0 || drc_warnings > 0;

    let (status, summary) = if !executed {
        (
            VerificationStatus::Failed,
            "KiCad CLI was NOT executed (`executed_with_kicad_cli` != true); \
             ERC/DRC results cannot be treated as passing."
                .to_owned(),
        )
    } else if has_errors {
        (
            VerificationStatus::Failed,
            format!(
                "ERC/DRC failed: {erc_errors} ERC error(s), {erc_warnings} ERC warning(s), \
                 {drc_errors} DRC error(s), {drc_warnings} DRC warning(s), \
                 {unconnected_items} unconnected item(s)."
            ),
        )
    } else if has_warnings {
        (
            VerificationStatus::Warning,
            format!(
                "ERC/DRC passed with warnings: {erc_warnings} ERC warning(s), \
                 {drc_warnings} DRC warning(s), no errors or unconnected items."
            ),
        )
    } else {
        (
            VerificationStatus::Passed,
            "ERC/DRC passed with zero errors, warnings, and unconnected items.".to_owned(),
        )
    };

    let item = VerificationCheckItem {
        check_id: CHECK_ID.to_owned(),
        status,
        summary,
        details_json: json!({
            "schema": "normalized",
            "executed_with_kicad_cli": executed,
            "passed_field": passed_field,
            "erc_errors": erc_errors,
            "erc_warnings": erc_warnings,
            "drc_errors": drc_errors,
            "drc_warnings": drc_warnings,
            "unconnected_items": unconnected_items,
            "violation_count": violations.map_or(0, Vec::len),
            "marker_count": markers.len(),
        }),
    };
    Ok((item, markers))
}

fn collect_sheet_violations(
    object: &Map<String, Value>,
    accumulator: &mut RawAccumulator,
) -> Result<(), VerifyError> {
    let Some(sheets) = array_field(object, "sheets")? else {
        return Ok(());
    };
    for sheet in sheets {
        let sheet_object = sheet.as_object().ok_or_else(|| {
            VerifyError::InvalidInput("ERC `sheets` entry is not a JSON object".to_owned())
        })?;
        if let Some(violations) = array_field(sheet_object, "violations")? {
            for violation in violations {
                accumulator.push(violation, "erc", false, "erc_violation")?;
            }
        }
    }
    Ok(())
}

fn parse_raw(
    object: &Map<String, Value>,
) -> Result<(VerificationCheckItem, Vec<PcbMarker>), VerifyError> {
    let mut accumulator = RawAccumulator::new();

    if let Some(violations) = array_field(object, "violations")? {
        for violation in violations {
            accumulator.push(violation, "drc", false, "drc_violation")?;
        }
    }
    if let Some(unconnected_items) = array_field(object, "unconnected_items")? {
        for item in unconnected_items {
            accumulator.push(item, "unconnected", true, "unconnected_items")?;
        }
    }
    collect_sheet_violations(object, &mut accumulator)?;

    let status = if accumulator.errors > 0 {
        VerificationStatus::Failed
    } else if accumulator.warnings > 0 {
        VerificationStatus::Warning
    } else {
        VerificationStatus::Passed
    };
    let summary = match status {
        VerificationStatus::Failed => format!(
            "Raw kicad-cli ERC/DRC failed: {} error(s), {} warning(s), \
             {} unconnected item(s).",
            accumulator.errors, accumulator.warnings, accumulator.unconnected
        ),
        VerificationStatus::Warning => format!(
            "Raw kicad-cli ERC/DRC passed with {} warning(s) and no errors.",
            accumulator.warnings
        ),
        VerificationStatus::Passed => {
            "Raw kicad-cli ERC/DRC passed with no violations.".to_owned()
        }
    };

    let item = VerificationCheckItem {
        check_id: CHECK_ID.to_owned(),
        status,
        summary,
        details_json: json!({
            "schema": "kicad_cli_raw",
            "violation_errors": accumulator.errors,
            "violation_warnings": accumulator.warnings,
            "unconnected_items": accumulator.unconnected,
            "violation_count": accumulator.checked,
            "marker_count": accumulator.markers.len(),
        }),
    };
    Ok((item, accumulator.markers))
}

/// Evaluates ERC/DRC JSON, returning a check item plus exact-millimetre PCB markers.
///
/// Two schemas are recognized:
/// 1. The normalized `erc_drc_json` emitted by the WP6 EDA server (`executed_with_kicad_cli`,
///    `erc_errors`, `drc_errors`, `unconnected_items`, `violations`).
/// 2. Raw `kicad-cli` JSON (`violations`, `unconnected_items`, or `sheets[].violations`).
///
/// Anything else fails closed with [`VerifyError::InvalidInput`]; missing normalized counts are
/// never defaulted to zero.
pub fn evaluate_erc_drc(
    raw: &Value,
) -> Result<(VerificationCheckItem, Vec<PcbMarker>), VerifyError> {
    let object = raw.as_object().ok_or_else(|| {
        VerifyError::InvalidInput("ERC/DRC payload must be a JSON object".to_owned())
    })?;

    let is_normalized = object.contains_key("executed_with_kicad_cli")
        || object.contains_key("erc_errors")
        || object.contains_key("drc_errors")
        || object.contains_key("erc_warnings")
        || object.contains_key("drc_warnings");
    let is_raw = object.get("violations").is_some()
        || object.get("unconnected_items").is_some()
        || object.get("sheets").is_some();

    if is_normalized {
        parse_normalized(object)
    } else if is_raw {
        parse_raw(object)
    } else {
        Err(VerifyError::InvalidInput(
            "unrecognized ERC/DRC JSON schema; expected normalized WP6 fields or raw \
             kicad-cli `violations`/`unconnected_items`/`sheets`"
                .to_owned(),
        ))
    }
}
