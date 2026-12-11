//! Consolidated BOM parsing for KiCad/EDA CSV exports and Stage 3 items.
//!
//! The parser is deliberately forgiving: KiCad exports vary by version and
//! vendor tooling adds preamble lines and extra columns. Malformed rows become
//! structured diagnostics rather than panics, and non-UTF-8 bytes are decoded
//! lossily so a single bad cell can never abort packet generation.

use std::collections::{BTreeMap, BTreeSet};

use csv::StringRecord;
use harness_core::{Domain, Stage, SubsystemSpec};

use crate::model::{BomLineItem, ConsolidatedBom, DataNotice};

const REFERENCE_HEADERS: &[&str] = &[
    "reference",
    "references",
    "ref",
    "refs",
    "designator",
    "designators",
    "refdes",
];
const VALUE_HEADERS: &[&str] = &[
    "value",
    "val",
    "comment",
    "part",
    "partnumber",
    "mpn",
    "manufacturerpartnumber",
    "component",
    "device",
];
const DESCRIPTION_HEADERS: &[&str] = &[
    "description",
    "desc",
    "notes",
    "note",
    "details",
    "function",
];
const FOOTPRINT_HEADERS: &[&str] = &[
    "footprint",
    "package",
    "pattern",
    "footprintname",
    "packagefootprint",
];
const QUANTITY_HEADERS: &[&str] = &["qty", "quantity", "count", "amount", "qnty"];
const UNIT_COST_HEADERS: &[&str] = &[
    "unitcost",
    "unitprice",
    "price",
    "cost",
    "unitcostusd",
    "unitpriceusd",
    "costusd",
    "costperunit",
];
const MANUFACTURER_HEADERS: &[&str] = &["manufacturer", "mfr", "mfg", "maker"];
const SUPPLIER_HEADERS: &[&str] = &["supplier", "vendor", "distributor"];
const MPN_HEADERS: &[&str] = &[
    "mpn",
    "manufacturerpartnumber",
    "manufacturerpart",
    "partnumber",
    "partnum",
    "supplierpartnumber",
    "supplierpart",
];
const DNP_HEADERS: &[&str] = &[
    "dnp",
    "donotpopulate",
    "excludefrombom",
    "exclude",
    "fitted",
    "populate",
    "populated",
];

/// Result of parsing one EDA BOM CSV artifact.
#[derive(Debug, Clone, Default)]
pub struct BomParseResult {
    /// Parsed BOM line items (category `"PCB/EDA"`).
    pub items: Vec<BomLineItem>,
    /// Non-fatal row/header diagnostics.
    pub diagnostics: Vec<DataNotice>,
    /// Detected header roles mapped to zero-based column indexes.
    pub detected_columns: BTreeMap<String, usize>,
    /// Zero-based index of the detected header row, if any.
    pub header_row: Option<usize>,
}

/// Fatal BOM parser error. Row-level problems are reported as diagnostics.
#[derive(Debug, thiserror::Error)]
pub enum BomError {
    /// The CSV reader failed for every row.
    #[error("BOM CSV parse error: {0}")]
    Csv(String),
}

#[derive(Debug, Clone, Copy, Default)]
struct ColumnMap {
    reference: Option<usize>,
    value: Option<usize>,
    description: Option<usize>,
    footprint: Option<usize>,
    quantity: Option<usize>,
    unit_cost: Option<usize>,
    manufacturer: Option<usize>,
    supplier: Option<usize>,
    mpn: Option<usize>,
    dnp: Option<usize>,
}

impl ColumnMap {
    fn from_row(row: &StringRecord) -> Self {
        let value = find_column(row, VALUE_HEADERS);
        let description = find_column(row, DESCRIPTION_HEADERS);
        Self {
            reference: find_column(row, REFERENCE_HEADERS),
            value,
            description,
            footprint: find_column(row, FOOTPRINT_HEADERS),
            quantity: find_column(row, QUANTITY_HEADERS),
            unit_cost: find_column(row, UNIT_COST_HEADERS),
            manufacturer: find_column(row, MANUFACTURER_HEADERS),
            supplier: find_column(row, SUPPLIER_HEADERS),
            mpn: find_column(row, MPN_HEADERS),
            dnp: find_column(row, DNP_HEADERS),
        }
    }

    fn positional(width: usize) -> Self {
        let column = |index: usize| (index < width).then_some(index);
        Self {
            reference: column(0),
            value: column(1),
            description: None,
            footprint: column(2),
            quantity: column(3),
            unit_cost: column(4),
            manufacturer: None,
            supplier: None,
            mpn: None,
            dnp: None,
        }
    }

    fn detected_columns(self) -> BTreeMap<String, usize> {
        let mut columns = BTreeMap::new();
        for (name, column) in [
            ("reference", self.reference),
            ("value", self.value),
            ("description", self.description),
            ("footprint", self.footprint),
            ("quantity", self.quantity),
            ("unit_cost", self.unit_cost),
            ("manufacturer", self.manufacturer),
            ("supplier", self.supplier),
            ("mpn", self.mpn),
            ("dnp", self.dnp),
        ] {
            if let Some(column) = column {
                columns.insert(name.to_owned(), column);
            }
        }
        columns
    }
}

fn normalize_header(cell: &str) -> String {
    cell.trim_matches(|character: char| character == '\u{feff}' || character.is_whitespace())
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

fn find_column(row: &StringRecord, accepted: &[&str]) -> Option<usize> {
    row.iter()
        .position(|cell| accepted.contains(&normalize_header(cell).as_str()))
}

fn cell(row: &StringRecord, column: Option<usize>) -> &str {
    column.and_then(|index| row.get(index)).unwrap_or("").trim()
}

/// Parses an EDA BOM CSV with KiCad/vendor header variations.
///
/// # Errors
///
/// Returns [`BomError::Csv`] only when every CSV record failed to parse.
pub fn parse_bom_csv(bytes: &[u8]) -> Result<BomParseResult, BomError> {
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);

    let mut diagnostics = Vec::new();
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes());

    let mut rows = Vec::new();
    let mut row_errors = 0usize;
    for (index, record) in reader.records().enumerate() {
        match record {
            Ok(record) => rows.push(record),
            Err(error) => {
                row_errors += 1;
                diagnostics.push(
                    DataNotice::warning(
                        "bom_csv_row",
                        format!("BOM row {} could not be parsed: {error}", index + 1),
                    )
                    .with_stage(Stage::DomainEngineering),
                );
            }
        }
    }

    if rows.is_empty() && row_errors > 0 {
        return Err(BomError::Csv(format!(
            "all {row_errors} CSV row(s) failed to parse"
        )));
    }

    let (header_row, columns, recognized_header) = detect_header(&rows);
    if !recognized_header && !rows.is_empty() {
        diagnostics.push(
            DataNotice::warning(
                "bom_header",
                "No recognized reference/designator column; using positional BOM columns",
            )
            .with_stage(Stage::DomainEngineering),
        );
    }

    let mut items = Vec::new();
    let start = header_row.map_or(0, |index| index + 1);
    for (offset, row) in rows.iter().enumerate().skip(start) {
        let row_number = offset + 1;
        if row.iter().all(|value| value.trim().is_empty()) {
            continue;
        }

        let reference = cell(row, columns.reference);
        let mpn = cell(row, columns.mpn);
        let designator = if reference.is_empty() { mpn } else { reference };
        if designator.is_empty() {
            diagnostics.push(
                DataNotice::warning(
                    "bom_row_missing_designator",
                    format!("BOM row {row_number} has no reference/MPN and was skipped"),
                )
                .with_stage(Stage::DomainEngineering),
            );
            continue;
        }

        if is_excluded(cell(row, columns.dnp)) {
            diagnostics.push(
                DataNotice::info(
                    "bom_row_dnp",
                    format!("BOM row {row_number} (`{designator}`) is marked DNP/excluded"),
                )
                .with_stage(Stage::DomainEngineering),
            );
            continue;
        }

        let raw_value = cell(row, columns.value);
        let raw_description = cell(row, columns.description);
        let description = if raw_value.is_empty() {
            raw_description.to_owned()
        } else if raw_description.is_empty() {
            raw_value.to_owned()
        } else {
            format!("{raw_value} — {raw_description}")
        };

        let (quantity, quantity_error) = parse_quantity(cell(row, columns.quantity));
        if let Some(error) = quantity_error {
            diagnostics.push(
                DataNotice::warning(
                    "bom_invalid_quantity",
                    format!("BOM row {row_number} (`{designator}`): {error}; defaulted to 1"),
                )
                .with_stage(Stage::DomainEngineering),
            );
        }

        let (unit_cost, cost_error) = parse_cost(cell(row, columns.unit_cost));
        if let Some(error) = cost_error {
            diagnostics.push(
                DataNotice::warning(
                    "bom_invalid_cost",
                    format!("BOM row {row_number} (`{designator}`): {error}; cost left unset"),
                )
                .with_stage(Stage::DomainEngineering),
            );
        }

        let extended_cost = unit_cost.map(|cost| cost * f64::from(quantity));
        let mut notes = Vec::new();
        for (label, column) in [
            ("Manufacturer", columns.manufacturer),
            ("Supplier", columns.supplier),
            ("MPN", columns.mpn),
        ] {
            let value = cell(row, column);
            if !value.is_empty() {
                notes.push(format!("{label}: {value}"));
            }
        }

        items.push(BomLineItem {
            category: "PCB/EDA".to_owned(),
            designator_or_part: designator.to_owned(),
            description,
            footprint_or_spec: cell(row, columns.footprint).to_owned(),
            quantity,
            unit_cost_usd: unit_cost,
            extended_cost_usd: extended_cost,
            notes: notes.join("; "),
        });
    }

    if items.is_empty() {
        diagnostics.push(
            DataNotice::warning("bom_empty", "BOM CSV contains no usable line items")
                .with_stage(Stage::DomainEngineering),
        );
    }
    sort_items(&mut items);

    Ok(BomParseResult {
        items,
        diagnostics,
        detected_columns: columns.detected_columns(),
        header_row,
    })
}

fn detect_header(rows: &[StringRecord]) -> (Option<usize>, ColumnMap, bool) {
    for (index, row) in rows.iter().enumerate().take(25) {
        let map = ColumnMap::from_row(row);
        if map.reference.is_some() && row.len() >= 2 {
            return (Some(index), map, true);
        }
    }

    let first_data_row = rows
        .iter()
        .position(|row| !row.iter().all(|cell| cell.trim().is_empty()))
        .unwrap_or(0);
    let width = rows.get(first_data_row).map_or(0, StringRecord::len);
    (None, ColumnMap::positional(width), false)
}

fn is_excluded(value: &str) -> bool {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }
    matches!(
        normalized.as_str(),
        "yes" | "y" | "true" | "1" | "x" | "dnp" | "excluded"
    ) || normalized.contains("do not populate")
        || normalized.contains("exclude")
}

fn parse_quantity(value: &str) -> (u32, Option<String>) {
    let value = value.trim();
    if value.is_empty() {
        return (1, None);
    }
    let cleaned = value.replace(',', "");
    if let Ok(quantity) = cleaned.parse::<u32>() {
        return (quantity.max(1), None);
    }
    if let Ok(quantity) = cleaned.parse::<f64>() {
        if quantity.is_finite() && quantity >= 1.0 {
            return (quantity.round().max(1.0) as u32, None);
        }
    }
    (1, Some(format!("`{value}` is not a positive quantity")))
}

fn parse_cost(value: &str) -> (Option<f64>, Option<String>) {
    let value = value.trim();
    if value.is_empty() {
        return (None, None);
    }
    let cleaned: String = value
        .chars()
        .filter(|character| character.is_ascii_digit() || *character == '.' || *character == '-')
        .collect();
    if cleaned.is_empty() {
        return (None, Some(format!("`{value}` is not a numeric cost")));
    }
    match cleaned.parse::<f64>() {
        Ok(cost) if cost.is_finite() && cost >= 0.0 => (Some(cost), None),
        _ => (None, Some(format!("`{value}` is not a non-negative cost"))),
    }
}

fn sort_items(items: &mut [BomLineItem]) {
    items.sort_by(|left, right| {
        left.category
            .cmp(&right.category)
            .then_with(|| left.designator_or_part.cmp(&right.designator_or_part))
            .then_with(|| left.footprint_or_spec.cmp(&right.footprint_or_spec))
    });
}

fn recompute_total(bom: &mut ConsolidatedBom) {
    let mut total = 0.0f64;
    let mut has_cost = false;
    for item in &bom.items {
        if let Some(cost) = item.extended_cost_usd {
            total += cost;
            has_cost = true;
        }
    }
    bom.total_estimated_cost_usd = has_cost.then_some(total);
}

/// Merges Stage 3 mechanical/software subsystem items into a consolidated BOM.
///
/// PCB/EDA items come from the KiCad BOM CSV; this function adds mechanical and
/// software modules so the packet's BOM is not electronics-only. It never
/// fabricates unit costs from subsystem budget allocations.
pub fn merge_subsystem_items(bom: &mut ConsolidatedBom, subsystems: &[SubsystemSpec]) {
    let mut seen: BTreeSet<(String, String, String)> = bom
        .items
        .iter()
        .map(|item| {
            (
                item.category.clone(),
                item.designator_or_part.clone(),
                item.footprint_or_spec.clone(),
            )
        })
        .collect();

    for subsystem in subsystems {
        let category = match subsystem.domain {
            Domain::Mechanical => "Mechanical",
            Domain::Software => "Software",
            Domain::Pcb | Domain::System => continue,
        };
        let components: Vec<String> = if subsystem.key_components_or_modules.is_empty() {
            vec![subsystem.name.clone()]
        } else {
            subsystem.key_components_or_modules.clone()
        };
        for component in components {
            let key = (
                category.to_owned(),
                component.clone(),
                subsystem.subsystem_id.clone(),
            );
            if !seen.insert(key) {
                continue;
            }
            bom.items.push(BomLineItem {
                category: category.to_owned(),
                designator_or_part: component,
                description: subsystem.description.clone(),
                footprint_or_spec: subsystem.subsystem_id.clone(),
                quantity: 1,
                unit_cost_usd: None,
                extended_cost_usd: None,
                notes: format!(
                    "Stage 3 subsystem {} ({})",
                    subsystem.name,
                    subsystem.domain.as_str()
                ),
            });
        }
    }

    sort_items(&mut bom.items);
    recompute_total(bom);
}

#[cfg(test)]
mod tests {
    use harness_core::stage_schemas::SubsystemSpec;
    use harness_core::Domain;

    use super::{merge_subsystem_items, parse_bom_csv};
    use crate::model::ConsolidatedBom;

    fn sample_subsystem(
        id: &str,
        name: &str,
        domain: Domain,
        components: &[&str],
    ) -> SubsystemSpec {
        SubsystemSpec {
            subsystem_id: id.to_owned(),
            name: name.to_owned(),
            domain,
            description: format!("{name} description"),
            key_components_or_modules: components.iter().map(|c| (*c).to_owned()).collect(),
            mass_g: 1.0,
            power_w: 0.0,
            cost_usd: 2.0,
            design_constraints: Vec::new(),
            risks: Vec::new(),
        }
    }

    #[test]
    fn parses_kicad_bom_with_preamble_quotes_and_costs() {
        let csv = "\u{feff}KiCad BOM export\n\
            Ref,Value,Footprint,Qty,Unit Cost,Description,Manufacturer,MPN\n\
            R1,10k,0603,2,$0.10,Resistor,Yageo,RC0603\n\
            C1,\"100nF, 50V\",0603,1,0.05,Capacitor,,CC0603\n";
        let parsed = parse_bom_csv(csv.as_bytes()).expect("BOM should parse");

        assert_eq!(parsed.items.len(), 2);
        assert_eq!(parsed.header_row, Some(1));
        let resistor = parsed
            .items
            .iter()
            .find(|item| item.designator_or_part == "R1")
            .expect("R1");
        assert_eq!(resistor.quantity, 2);
        assert_eq!(resistor.description, "10k — Resistor");
        assert_eq!(resistor.extended_cost_usd, Some(0.2));
        let capacitor = parsed
            .items
            .iter()
            .find(|item| item.designator_or_part == "C1")
            .expect("C1");
        assert!(capacitor.description.contains("100nF, 50V"));
    }

    #[test]
    fn handles_alternative_headers_and_non_utf8_bytes() {
        let mut csv = b"Reference,Value,Footprint,Quantity,UnitCost,Description\nR2,\xFF,0805,3,0.25,Resistor\n".to_vec();
        csv.extend_from_slice(b"R3,1k,0603,abc,not-a-cost,Weird row\n");
        csv.extend_from_slice(b"R4,2k,0603,1\n");
        let parsed = parse_bom_csv(&csv).expect("lossy BOM should parse");

        assert!(parsed
            .items
            .iter()
            .any(|item| item.designator_or_part == "R2" && item.quantity == 3));
        assert!(parsed
            .diagnostics
            .iter()
            .any(|notice| notice.code == "bom_invalid_quantity"));
        assert!(parsed
            .diagnostics
            .iter()
            .any(|notice| notice.code == "bom_invalid_cost"));
        assert!(parsed
            .items
            .iter()
            .all(|item| !item.description.contains('\u{fffd}') || item.designator_or_part == "R2"));
    }

    #[test]
    fn skips_dnp_rows_and_missing_designators() {
        let csv = "Ref,Value,Footprint,Qty,DNP\n\
                   R1,10k,0603,1,no\n\
                   R2,10k,0603,1,yes\n\
                   ,orphan,0603,1,no\n";
        let parsed = parse_bom_csv(csv.as_bytes()).expect("BOM should parse");

        assert_eq!(parsed.items.len(), 1);
        assert_eq!(parsed.items[0].designator_or_part, "R1");
        assert!(parsed
            .diagnostics
            .iter()
            .any(|notice| notice.code == "bom_row_dnp"));
        assert!(parsed
            .diagnostics
            .iter()
            .any(|notice| notice.code == "bom_row_missing_designator"));
    }

    #[test]
    fn merges_mechanical_and_software_subsystems() {
        let mut bom = ConsolidatedBom::default();
        let subsystems = vec![
            sample_subsystem(
                "mech-1",
                "Enclosure",
                Domain::Mechanical,
                &["M3 screw", "Gasket"],
            ),
            sample_subsystem("sw-1", "Firmware", Domain::Software, &["sensor_task"]),
            sample_subsystem("pcb-1", "Main PCB", Domain::Pcb, &["MCU"]),
        ];
        merge_subsystem_items(&mut bom, &subsystems);

        assert_eq!(bom.items.len(), 3);
        assert!(bom
            .items
            .iter()
            .any(|item| item.category == "Mechanical" && item.designator_or_part == "M3 screw"));
        assert!(bom
            .items
            .iter()
            .any(|item| item.category == "Software" && item.designator_or_part == "sensor_task"));
        assert!(!bom
            .items
            .iter()
            .any(|item| item.designator_or_part == "MCU"));
        assert!(bom.total_estimated_cost_usd.is_none());
    }

    #[test]
    fn parses_positional_bom_without_a_recognized_header() {
        let csv = "R1,10k,0603,2,0.10\nC1,100nF,0603,1,0.05\n";
        let parsed = parse_bom_csv(csv.as_bytes()).expect("positional BOM");

        assert_eq!(parsed.items.len(), 2);
        assert_eq!(parsed.header_row, None);
        assert!(parsed
            .diagnostics
            .iter()
            .any(|notice| notice.code == "bom_header"));
    }

    #[test]
    fn empty_or_nonsense_csv_is_a_warning_not_a_panic() {
        let parsed = parse_bom_csv(b"\n\n").expect("empty BOM");
        assert!(parsed.items.is_empty());
        assert!(parsed
            .diagnostics
            .iter()
            .any(|notice| notice.code == "bom_empty" || notice.code == "bom_header"));
    }
}
