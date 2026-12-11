//! Pure synchronous iteration comparison view (`v1.0` vs. `v1.1`).
//!
//! The view renders exclusively from [`AppSnapshot::iteration_comparison`] and
//! [`UiLocalState`]. All persistence, diffing, and CAS reads happen off-thread in the
//! [`RuntimeBridge`] background runtime; clicking **Compare** or **Clear** only enqueues a
//! non-blocking [`UiCommand`].

use egui::{Color32, RichText, Ui};
use harness_core::IterationId;
use harness_docs::{
    DeltaTrend, DiffLineTag, IterationComparisonReport, MetricDelta, ModifiedSourceDiff,
    TextDiffHunk, TextDiffLine,
};

use crate::bridge::{AppSnapshot, RuntimeBridge, UiCommand};
use crate::state::UiLocalState;

const GREEN: Color32 = Color32::from_rgb(112, 220, 146);
const RED: Color32 = Color32::from_rgb(242, 118, 118);
const AMBER: Color32 = Color32::from_rgb(245, 190, 95);
const BLUE: Color32 = Color32::from_rgb(112, 176, 255);
const GRAY: Color32 = Color32::from_rgb(156, 160, 172);
const TEXT: Color32 = Color32::from_rgb(214, 218, 228);

const INSERT_FILL: Color32 = Color32::from_rgba_premultiplied(36, 84, 48, 48);
const DELETE_FILL: Color32 = Color32::from_rgba_premultiplied(92, 36, 40, 48);

/// Presentation mode for parametric source diffs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComparisonDiffMode {
    /// Interleaved `-`/`+` lines with base and target line numbers.
    Unified,
    /// Paired base/target rows with deletions on the left and insertions on the right.
    SideBySide,
}

/// One virtualized row in the parametric source diff viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffRow {
    /// `@@ -base_start,base_count +target_start,target_count @@` summary for a hunk.
    HunkHeader {
        base_start_line: usize,
        target_start_line: usize,
        base_lines: usize,
        target_lines: usize,
    },
    /// One unified diff line.
    Unified(TextDiffLine),
    /// One paired side-by-side row (`None` fills an empty alignment cell).
    SideBySide {
        left: Option<TextDiffLine>,
        right: Option<TextDiffLine>,
    },
}

/// Flattens structured [`TextDiffHunk`]s into renderable rows.
///
/// Unified rows preserve every line in source order. Side-by-side rows pair adjacent
/// deletion/insertion blocks index-by-index; unbalanced blocks leave one cell empty.
#[must_use]
pub fn flatten_diff_rows(hunks: &[TextDiffHunk], mode: ComparisonDiffMode) -> Vec<DiffRow> {
    let mut rows = Vec::new();
    for hunk in hunks {
        let base_lines = hunk
            .lines
            .iter()
            .filter(|line| line.base_line_no.is_some())
            .count();
        let target_lines = hunk
            .lines
            .iter()
            .filter(|line| line.target_line_no.is_some())
            .count();
        rows.push(DiffRow::HunkHeader {
            base_start_line: hunk.base_start_line,
            target_start_line: hunk.target_start_line,
            base_lines,
            target_lines,
        });

        match mode {
            ComparisonDiffMode::Unified => {
                rows.extend(hunk.lines.iter().cloned().map(DiffRow::Unified));
            }
            ComparisonDiffMode::SideBySide => {
                push_side_by_side_rows(&hunk.lines, &mut rows);
            }
        }
    }
    rows
}

fn push_side_by_side_rows(lines: &[TextDiffLine], rows: &mut Vec<DiffRow>) {
    let mut index = 0usize;
    while index < lines.len() {
        if lines[index].tag == DiffLineTag::Equal {
            let line = lines[index].clone();
            rows.push(DiffRow::SideBySide {
                left: Some(line.clone()),
                right: Some(line),
            });
            index += 1;
            continue;
        }

        let mut deletions = Vec::new();
        while index < lines.len() && lines[index].tag == DiffLineTag::Delete {
            deletions.push(lines[index].clone());
            index += 1;
        }
        let mut insertions = Vec::new();
        while index < lines.len() && lines[index].tag == DiffLineTag::Insert {
            insertions.push(lines[index].clone());
            index += 1;
        }

        let pairs = deletions.len().max(insertions.len());
        for pair in 0..pairs {
            rows.push(DiffRow::SideBySide {
                left: deletions.get(pair).cloned(),
                right: insertions.get(pair).cloned(),
            });
        }
    }
}

/// Renders the full iteration comparison pane.
pub fn render_iteration_comparison(
    ui: &mut Ui,
    snapshot: &AppSnapshot,
    local: &mut UiLocalState,
    bridge: &RuntimeBridge,
) {
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.heading("Iteration Comparison");
        ui.label(
            RichText::new("base vs. target decision ledger, verification and source deltas")
                .small()
                .weak(),
        );
    });

    let default_target = snapshot
        .active_iteration_id
        .or_else(|| snapshot.iterations.last().map(|iteration| iteration.id));
    let default_base = default_target
        .and_then(|target| {
            snapshot
                .iterations
                .iter()
                .find(|iteration| iteration.id == target)
                .and_then(|iteration| iteration.parent_iteration_id)
        })
        .or_else(|| {
            default_target.and_then(|target| {
                snapshot
                    .iterations
                    .iter()
                    .find(|iteration| iteration.id != target)
                    .map(|iteration| iteration.id)
            })
        });

    let mut base = local.comparison_base_iteration_id.or(default_base);
    let mut target = local.comparison_target_iteration_id.or(default_target);

    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("Base").strong());
        iteration_selector(
            ui,
            "wp8_compare_base",
            snapshot,
            &mut base,
            &mut local.comparison_base_iteration_id,
        );
        ui.label(RichText::new("→").strong().color(BLUE));
        ui.label(RichText::new("Target").strong());
        iteration_selector(
            ui,
            "wp8_compare_target",
            snapshot,
            &mut target,
            &mut local.comparison_target_iteration_id,
        );

        let can_compare = matches!((base, target), (Some(base), Some(target)) if base != target);
        if ui
            .add_enabled(can_compare, egui::Button::new("Compare"))
            .clicked()
        {
            if let (Some(base), Some(target)) = (base, target) {
                local.comparison_base_iteration_id = Some(base);
                local.comparison_target_iteration_id = Some(target);
                local.comparison_selected_source = 0;
                bridge.send(UiCommand::CompareIterations {
                    base_iteration_id: base,
                    target_iteration_id: target,
                });
            }
        }
        if ui
            .add_enabled(
                snapshot.iteration_comparison.is_some(),
                egui::Button::new("Clear"),
            )
            .clicked()
        {
            local.comparison_selected_source = 0;
            bridge.send(UiCommand::ClearIterationComparison);
        }
    });

    if base == target {
        ui.label(
            RichText::new("Select two distinct iterations to compare.")
                .small()
                .color(AMBER),
        );
    }

    let Some(report) = snapshot.iteration_comparison.as_deref() else {
        ui.add_space(8.0);
        ui.label(
            RichText::new(
                "Choose a base and target iteration, then press Compare to load a structured diff.",
            )
            .italics()
            .weak(),
        );
        return;
    };

    if let Some(stage) = report.diff.branch_stage {
        ui.label(
            RichText::new(format!(
                "Branched at Stage {} · {}",
                stage.as_u8(),
                stage.title()
            ))
            .small()
            .strong()
            .color(BLUE),
        );
    }

    render_decision_section(ui, report);
    render_verification_section(ui, report);
    render_source_section(ui, report, local);
}

fn iteration_selector(
    ui: &mut Ui,
    id_salt: &str,
    snapshot: &AppSnapshot,
    selected: &mut Option<IterationId>,
    persisted: &mut Option<IterationId>,
) {
    let label = selected
        .and_then(|id| {
            snapshot
                .iterations
                .iter()
                .find(|iteration| iteration.id == id)
        })
        .map_or_else(|| "Select iteration".to_owned(), iteration_selection_label);

    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(label)
        .width(190.0)
        .show_ui(ui, |ui| {
            for iteration in snapshot.iterations.iter() {
                let is_selected = *selected == Some(iteration.id);
                if ui
                    .selectable_label(is_selected, iteration_selection_label(iteration))
                    .clicked()
                {
                    *selected = Some(iteration.id);
                    *persisted = Some(iteration.id);
                }
            }
        });
}

fn iteration_selection_label(iteration: &harness_core::Iteration) -> String {
    let status = match iteration.status {
        harness_core::IterationStatus::InProgress => "in progress",
        harness_core::IterationStatus::Verified => "verified",
        harness_core::IterationStatus::Frozen => "frozen",
    };
    format!("{} · {status}", iteration.version_tag)
}

fn render_decision_section(ui: &mut Ui, report: &IterationComparisonReport) {
    ui.separator();
    ui.heading("Decision Ledger Diff");
    let decisions = &report.diff.decisions;
    ui.horizontal_wrapped(|ui| {
        count_badge(ui, "Added", decisions.added.len(), GREEN);
        count_badge(ui, "Removed", decisions.removed.len(), RED);
        count_badge(ui, "Superseded", decisions.superseded.len(), AMBER);
        count_badge(ui, "Unchanged", decisions.unchanged_count, GRAY);
    });

    if decisions.superseded.is_empty() && decisions.added.is_empty() && decisions.removed.is_empty()
    {
        ui.label(
            RichText::new("No decision ledger changes between these iterations.")
                .italics()
                .weak(),
        );
        return;
    }

    for supersession in &decisions.superseded {
        egui::Frame::group(ui.style())
            .fill(Color32::from_rgba_premultiplied(52, 44, 22, 40))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Superseded").small().strong().color(AMBER));
                    ui.label(
                        RichText::new(decision_meta(&supersession.previous))
                            .small()
                            .weak(),
                    );
                    ui.label("→");
                    ui.label(
                        RichText::new(decision_meta(&supersession.replacement))
                            .small()
                            .weak(),
                    );
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(&supersession.previous.title)
                            .strikethrough()
                            .color(GRAY),
                    );
                    ui.label("→");
                    ui.strong(&supersession.replacement.title);
                });
                if !supersession.previous.rationale.is_empty() {
                    ui.label(
                        RichText::new(format!(
                            "Previous rationale: {}",
                            supersession.previous.rationale
                        ))
                        .small()
                        .weak(),
                    );
                }
                if !supersession.replacement.rationale.is_empty() {
                    ui.label(
                        RichText::new(format!(
                            "Replacement rationale: {}",
                            supersession.replacement.rationale
                        ))
                        .small()
                        .color(GREEN),
                    );
                }
            });
    }

    for decision in &decisions.added {
        render_decision_row(ui, "Added", decision, GREEN);
    }
    for decision in &decisions.removed {
        render_decision_row(ui, "Removed", decision, RED);
    }
}

fn decision_meta(decision: &harness_core::Decision) -> String {
    format!(
        "S{} · {} · {}",
        decision.stage.as_u8(),
        decision.domain.as_str(),
        decision.stage.title()
    )
}

fn render_decision_row(
    ui: &mut Ui,
    label: &str,
    decision: &harness_core::Decision,
    color: Color32,
) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(label).small().strong().color(color));
            ui.label(RichText::new(decision_meta(decision)).small().weak());
            ui.strong(&decision.title);
        });
        if !decision.rationale.is_empty() {
            ui.label(RichText::new(&decision.rationale).small().weak());
        }
    });
}

fn render_verification_section(ui: &mut Ui, report: &IterationComparisonReport) {
    ui.separator();
    ui.heading("Verification Deltas");
    let verifications = &report.diff.verifications;
    ui.horizontal_wrapped(|ui| {
        count_badge(ui, "Regressions", verifications.regressions.len(), RED);
        count_badge(ui, "Fixes", verifications.fixes.len(), GREEN);
        count_badge(ui, "Added", verifications.added.len(), BLUE);
        count_badge(ui, "Removed", verifications.removed.len(), AMBER);
        count_badge(ui, "Unchanged", verifications.unchanged_count, GRAY);
    });

    for change in &verifications.regressions {
        render_verification_change(ui, "Regression", change, RED);
    }
    for change in &verifications.fixes {
        render_verification_change(ui, "Fix", change, GREEN);
    }

    if report.metric_deltas.is_empty() {
        ui.label(
            RichText::new("No numeric metric telemetry is available for this pair.")
                .italics()
                .weak(),
        );
        return;
    }

    ui.add_space(4.0);
    egui::Grid::new("wp8_metric_delta_grid")
        .num_columns(8)
        .striped(true)
        .spacing([12.0, 4.0])
        .show(ui, |ui| {
            for heading in [
                "Metric", "Domain", "Base", "Target", "Delta", "% Delta", "Unit", "Trend",
            ] {
                ui.label(RichText::new(heading).small().strong().weak());
            }
            ui.end_row();

            for metric in &report.metric_deltas {
                render_metric_row(ui, metric);
            }
        });
}

fn render_metric_row(ui: &mut Ui, metric: &MetricDelta) {
    ui.label(&metric.label);
    ui.label(RichText::new(metric.domain.as_str()).small().weak());
    ui.monospace(format_metric_value(metric.base_value));
    ui.monospace(format_metric_value(metric.target_value));
    ui.monospace(format_signed(metric.delta));
    ui.monospace(format_percent(metric.delta_pct));
    ui.label(RichText::new(&metric.unit).small().weak());
    let (label, color) = trend_badge(metric.trend);
    ui.label(RichText::new(label).small().strong().color(color));
    ui.end_row();
}

fn render_verification_change(
    ui: &mut Ui,
    label: &str,
    change: &harness_core::VerificationChange,
    color: Color32,
) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(label).small().strong().color(color));
            ui.label(
                RichText::new(change.target.tier.as_str())
                    .small()
                    .monospace()
                    .weak(),
            );
            ui.label(
                RichText::new(format!(
                    "{} → {}",
                    verification_status_label(&change.base),
                    verification_status_label(&change.target)
                ))
                .small()
                .color(color),
            );
            ui.label(
                RichText::new(format!(
                    "artifact {}",
                    short_id(&change.target.artifact_id.to_string())
                ))
                .small()
                .monospace()
                .weak(),
            );
        });
        if !change.target.report_md.is_empty() {
            ui.label(RichText::new(&change.target.report_md).small().weak());
        }
    });
}

fn verification_status_label(verification: &harness_core::Verification) -> &'static str {
    if verification.passed {
        "passed"
    } else {
        "failed"
    }
}

fn render_source_section(
    ui: &mut Ui,
    report: &IterationComparisonReport,
    local: &mut UiLocalState,
) {
    ui.separator();
    ui.heading("Parametric Source Diffs");
    let sources = &report.modified_sources;
    if sources.is_empty() {
        ui.label(
            RichText::new(
                "No modified text/parametric sources in this pair. Binary or byte-identical \
                 artifacts are summarized by the core artifact diff above.",
            )
            .italics()
            .weak(),
        );
        return;
    }

    if local.comparison_selected_source >= sources.len() {
        local.comparison_selected_source = 0;
    }
    let selected = local.comparison_selected_source;
    egui::ComboBox::from_id_salt("wp8_source_selector")
        .selected_text(source_label(&sources[selected]))
        .width(ui.available_width().min(620.0))
        .show_ui(ui, |ui| {
            for (index, source) in sources.iter().enumerate() {
                if ui
                    .selectable_label(index == selected, source_label(source))
                    .clicked()
                {
                    local.comparison_selected_source = index;
                }
            }
        });

    let selected = local.comparison_selected_source.min(sources.len() - 1);
    let source = &sources[selected];
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(
            &mut local.comparison_diff_mode,
            ComparisonDiffMode::Unified,
            "Unified",
        );
        ui.selectable_value(
            &mut local.comparison_diff_mode,
            ComparisonDiffMode::SideBySide,
            "Side-by-Side",
        );
        ui.label(
            RichText::new(format!(
                "+{} / -{} lines",
                source.added_lines, source.removed_lines
            ))
            .small()
            .color(if source.added_lines + source.removed_lines == 0 {
                GRAY
            } else {
                BLUE
            }),
        );
        ui.label(
            RichText::new(format!(
                "{} · {}",
                source.domain.as_str(),
                source.kind.as_str()
            ))
            .small()
            .weak(),
        );
    });

    let rows = flatten_diff_rows(&source.hunks, local.comparison_diff_mode);
    if rows.is_empty() {
        ui.label(
            RichText::new("This source has no hunk-level line changes.")
                .italics()
                .weak(),
        );
        return;
    }

    let row_height = ui.text_style_height(&egui::TextStyle::Monospace) + 3.0;
    egui::ScrollArea::vertical()
        .id_salt("wp8_source_diff_scroll")
        .auto_shrink([false, false])
        .show_rows(ui, row_height, rows.len(), |ui, range| {
            for index in range {
                render_diff_row(ui, &rows[index]);
            }
        });
}

fn source_label(source: &ModifiedSourceDiff) -> String {
    format!(
        "{}  [{} · {}]  +{} / -{}",
        source.logical_name,
        source.domain.as_str(),
        source.kind.as_str(),
        source.added_lines,
        source.removed_lines
    )
}

fn render_diff_row(ui: &mut Ui, row: &DiffRow) {
    match row {
        DiffRow::HunkHeader {
            base_start_line,
            target_start_line,
            base_lines,
            target_lines,
        } => {
            ui.label(
                RichText::new(format!(
                    "@@ -{base_start_line},{base_lines} +{target_start_line},{target_lines} @@"
                ))
                .monospace()
                .small()
                .color(BLUE),
            );
        }
        DiffRow::Unified(line) => {
            let (marker, color, fill) = line_style(line.tag);
            let text = format!(
                "{:>5} {:>5}  {marker} {}",
                line_number(line.base_line_no),
                line_number(line.target_line_no),
                line.content
            );
            egui::Frame::none().fill(fill).show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(text).monospace().color(color)).truncate());
            });
        }
        DiffRow::SideBySide { left, right } => {
            let half_width = ((ui.available_width() - 18.0) / 2.0).max(60.0);
            ui.horizontal(|ui| {
                render_side_cell(ui, left.as_ref(), half_width, true);
                ui.separator();
                render_side_cell(ui, right.as_ref(), half_width, false);
            });
        }
    }
}

fn render_side_cell(ui: &mut Ui, line: Option<&TextDiffLine>, width: f32, left: bool) {
    let Some(line) = line else {
        ui.add_sized(
            [
                width,
                ui.text_style_height(&egui::TextStyle::Monospace) + 3.0,
            ],
            egui::Label::new(""),
        );
        return;
    };
    let (marker, color, fill) = line_style(line.tag);
    let number = if left {
        line.base_line_no.or(line.target_line_no)
    } else {
        line.target_line_no.or(line.base_line_no)
    };
    let text = format!("{:>5}  {marker} {}", line_number(number), line.content);
    egui::Frame::none().fill(fill).show(ui, |ui| {
        ui.add_sized(
            [
                width,
                ui.text_style_height(&egui::TextStyle::Monospace) + 3.0,
            ],
            egui::Label::new(RichText::new(text).monospace().color(color)).truncate(),
        );
    });
}

fn line_style(tag: DiffLineTag) -> (char, Color32, Color32) {
    match tag {
        DiffLineTag::Equal => (' ', TEXT, Color32::TRANSPARENT),
        DiffLineTag::Insert => ('+', GREEN, INSERT_FILL),
        DiffLineTag::Delete => ('-', RED, DELETE_FILL),
    }
}

fn line_number(value: Option<usize>) -> String {
    value.map_or_else(|| "·".to_owned(), |number| number.to_string())
}

fn count_badge(ui: &mut Ui, label: &str, count: usize, color: Color32) {
    ui.label(
        RichText::new(format!("{label}: {count}"))
            .small()
            .strong()
            .color(color),
    );
}

fn trend_badge(trend: DeltaTrend) -> (&'static str, Color32) {
    match trend {
        DeltaTrend::Improved => ("Improved", GREEN),
        DeltaTrend::Regressed => ("Regressed", RED),
        DeltaTrend::Unchanged => ("Unchanged", GRAY),
        DeltaTrend::ChangedNeutral => ("Changed", AMBER),
    }
}

fn format_metric_value(value: Option<f64>) -> String {
    value.map_or_else(
        || "—".to_owned(),
        |value| trim_number(format!("{value:.4}")),
    )
}

fn format_signed(value: Option<f64>) -> String {
    value.map_or_else(
        || "—".to_owned(),
        |value| trim_number(format!("{value:+.4}")),
    )
}

fn format_percent(value: Option<f64>) -> String {
    value.map_or_else(|| "—".to_owned(), |value| format!("{value:+.2}%"))
}

fn trim_number(value: String) -> String {
    let trimmed = value.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "+" || trimmed == "-" {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn short_id(value: &str) -> &str {
    &value[..value.len().min(8)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::AppSnapshot;
    use crate::state::SourceEditorBuffer;
    use harness_core::{ArtifactId, ProjectId};

    fn line(
        tag: DiffLineTag,
        base_line_no: Option<usize>,
        target_line_no: Option<usize>,
        content: &str,
    ) -> TextDiffLine {
        TextDiffLine {
            tag,
            base_line_no,
            target_line_no,
            content: content.to_owned(),
        }
    }

    #[test]
    fn unified_rows_preserve_hunk_headers_and_exact_line_numbers() {
        let hunk = TextDiffHunk {
            base_start_line: 10,
            target_start_line: 20,
            lines: vec![
                line(DiffLineTag::Equal, Some(10), Some(20), "context"),
                line(DiffLineTag::Delete, Some(11), None, "old"),
                line(DiffLineTag::Insert, None, Some(21), "new"),
            ],
        };

        let rows = flatten_diff_rows(&[hunk], ComparisonDiffMode::Unified);
        assert_eq!(
            rows[0],
            DiffRow::HunkHeader {
                base_start_line: 10,
                target_start_line: 20,
                base_lines: 2,
                target_lines: 2,
            }
        );
        assert_eq!(rows.len(), 4);
        assert!(matches!(&rows[1], DiffRow::Unified(line) if line.tag == DiffLineTag::Equal));
        assert!(matches!(&rows[2], DiffRow::Unified(line) if line.base_line_no == Some(11)));
        assert!(matches!(&rows[3], DiffRow::Unified(line) if line.target_line_no == Some(21)));
    }

    #[test]
    fn side_by_side_pairs_unbalanced_delete_insert_blocks_in_order() {
        let hunk = TextDiffHunk {
            base_start_line: 1,
            target_start_line: 1,
            lines: vec![
                line(DiffLineTag::Delete, Some(1), None, "old one"),
                line(DiffLineTag::Delete, Some(2), None, "old two"),
                line(DiffLineTag::Insert, None, Some(1), "new one"),
                line(DiffLineTag::Equal, Some(3), Some(2), "shared"),
            ],
        };

        let rows = flatten_diff_rows(&[hunk], ComparisonDiffMode::SideBySide);
        assert_eq!(rows.len(), 4);
        assert_eq!(
            rows[1],
            DiffRow::SideBySide {
                left: Some(line(DiffLineTag::Delete, Some(1), None, "old one")),
                right: Some(line(DiffLineTag::Insert, None, Some(1), "new one")),
            }
        );
        assert_eq!(
            rows[2],
            DiffRow::SideBySide {
                left: Some(line(DiffLineTag::Delete, Some(2), None, "old two")),
                right: None,
            }
        );
        assert_eq!(
            rows[3],
            DiffRow::SideBySide {
                left: Some(line(DiffLineTag::Equal, Some(3), Some(2), "shared")),
                right: Some(line(DiffLineTag::Equal, Some(3), Some(2), "shared")),
            }
        );
    }

    #[test]
    fn side_by_side_keeps_insert_only_and_empty_hunks_addressable() {
        let insert_only = TextDiffHunk {
            base_start_line: 7,
            target_start_line: 7,
            lines: vec![
                line(DiffLineTag::Insert, None, Some(7), "first"),
                line(DiffLineTag::Insert, None, Some(8), "second"),
            ],
        };
        let empty = TextDiffHunk {
            base_start_line: 9,
            target_start_line: 9,
            lines: Vec::new(),
        };

        let rows = flatten_diff_rows(&[insert_only, empty], ComparisonDiffMode::SideBySide);
        assert_eq!(
            rows[0],
            DiffRow::HunkHeader {
                base_start_line: 7,
                target_start_line: 7,
                base_lines: 0,
                target_lines: 2,
            }
        );
        assert_eq!(
            rows[1],
            DiffRow::SideBySide {
                left: None,
                right: Some(line(DiffLineTag::Insert, None, Some(7), "first")),
            }
        );
        assert_eq!(
            rows[2],
            DiffRow::SideBySide {
                left: None,
                right: Some(line(DiffLineTag::Insert, None, Some(8), "second")),
            }
        );
        assert_eq!(
            rows[3],
            DiffRow::HunkHeader {
                base_start_line: 9,
                target_start_line: 9,
                base_lines: 0,
                target_lines: 0,
            }
        );
        assert_eq!(rows.len(), 4);
        assert!(flatten_diff_rows(&[], ComparisonDiffMode::Unified).is_empty());
    }

    #[test]
    fn project_switch_resets_comparison_selection_but_keeps_dirty_buffers() {
        let mut local = UiLocalState::default();
        let project_a = ProjectId::new();
        let snapshot_a = AppSnapshot {
            active_project_id: Some(project_a),
            ..AppSnapshot::default()
        };
        local.on_snapshot_updated(&snapshot_a);

        let artifact_id = ArtifactId::new();
        local.source_buffers.insert(
            artifact_id,
            SourceEditorBuffer {
                text: "WALL_MM = 3.0\n".to_owned(),
                dirty: true,
                base_hash: "prior".to_owned(),
            },
        );
        local.comparison_base_iteration_id = Some(IterationId::new());
        local.comparison_target_iteration_id = Some(IterationId::new());
        local.comparison_diff_mode = ComparisonDiffMode::SideBySide;
        local.comparison_selected_source = 4;
        local.focus_iteration_comparison = true;

        let snapshot_b = AppSnapshot {
            active_project_id: Some(ProjectId::new()),
            ..AppSnapshot::default()
        };
        local.on_snapshot_updated(&snapshot_b);

        assert_eq!(local.comparison_base_iteration_id, None);
        assert_eq!(local.comparison_target_iteration_id, None);
        assert_eq!(local.comparison_diff_mode, ComparisonDiffMode::Unified);
        assert_eq!(local.comparison_selected_source, 0);
        assert!(!local.focus_iteration_comparison);
        assert!(local.source_buffers.contains_key(&artifact_id));
        assert!(local
            .source_buffers
            .get(&artifact_id)
            .is_some_and(|buffer| buffer.dirty));
    }
}
