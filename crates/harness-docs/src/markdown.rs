//! Markdown companion bundle for the Master Engineering Packet.
//!
//! The Markdown bundle mirrors the Typst packet sections for reviewers who need
//! a diff-friendly text artifact. Untrusted prose is escaped with the crate's
//! Typst/Markdown-compatible escaping helper, table cells additionally escape
//! pipes, and code/metrics blocks use the safe raw-fencing helper.

use std::fmt::Write;

use serde_json::Value;

use crate::escape::{escape_typst_markup, raw_code_block};
use crate::model::PacketDataModel;

/// Renders the complete Markdown companion bundle for `model`.
#[must_use]
pub fn render_markdown_bundle(model: &PacketDataModel) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Master Engineering Packet");
    let _ = writeln!(out);
    let _ = writeln!(out, "**Project:** {}", md_text(&model.header.project_name));
    let _ = writeln!(out, "**Version:** {}", md_text(&model.header.version_tag));
    let _ = writeln!(out, "**Iteration:** `{}`", model.header.iteration_id);
    let _ = writeln!(out, "**Status:** {}", model.header.status.as_str());
    let _ = writeln!(out, "**Stage:** {}", model.header.current_stage);
    let _ = writeln!(
        out,
        "**Generated:** {}",
        model.header.generated_at.to_rfc3339()
    );
    let _ = writeln!(out);

    out.push_str("## Revision & Lineage\n\n");
    let _ = writeln!(
        out,
        "- **Lineage:** {}",
        model
            .header
            .lineage_tags
            .iter()
            .map(|tag| md_cell(tag))
            .collect::<Vec<_>>()
            .join(" → ")
    );
    let _ = writeln!(
        out,
        "- **Parent:** {}",
        md_opt(model.header.parent_version_tag.as_deref())
    );
    let _ = writeln!(
        out,
        "- **Parent ID:** `{}`",
        model
            .header
            .parent_iteration_id
            .map_or_else(|| "—".to_owned(), |id| id.to_string())
    );
    let _ = writeln!(
        out,
        "- **Branch stage:** {}",
        model
            .header
            .branch_stage
            .map_or_else(|| "—".to_owned(), |stage| stage.to_string())
    );
    let _ = writeln!(
        out,
        "- **Project description:** {}",
        md_text(&model.header.project_description)
    );
    let _ = writeln!(out);

    out.push_str("### Prompt & Model Provenance\n\n");
    if model.header.provenance.is_empty() {
        push_missing(&mut out, "prompt/model provenance");
    } else {
        out.push_str("| Stage | Artifact | Kind | Model | Prompt version | Prompt digest |\n");
        out.push_str("|---|---|---|---|---|---|\n");
        for entry in &model.header.provenance {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} |",
                md_cell(&entry.stage.to_string()),
                md_cell(&entry.artifact_logical_name),
                md_cell(&entry.kind),
                md_opt(entry.model_id.as_deref()),
                md_opt(entry.prompt_version.as_deref()),
                md_opt(entry.prompt_digest.as_deref())
            );
        }
        out.push('\n');
    }

    render_stage0(&mut out, model);
    render_stage1(&mut out, model);
    render_stage2(&mut out, model);
    render_stage3(&mut out, model);
    render_decisions(&mut out, model);
    render_subsystems(&mut out, model);
    render_bom(&mut out, model);
    render_verifications(&mut out, model);
    render_stage5(&mut out, model);
    render_notices(&mut out, model);

    out.push_str("## Appendix: Sanitized BibTeX\n\n");
    if model.sanitized_bibtex.trim().is_empty() {
        push_missing(&mut out, "sanitized BibTeX bundle");
    } else {
        out.push_str(&raw_code_block(Some("bibtex"), &model.sanitized_bibtex));
        out.push_str("\n\n");
    }

    out
}

fn render_stage0(out: &mut String, model: &PacketDataModel) {
    out.push_str("## Executive Summary & Functional Requirements (Stage 0)\n\n");
    let Some(stage0) = &model.stage0_intake else {
        push_missing(out, "Stage 0 intake output");
        return;
    };

    let _ = writeln!(
        out,
        "### Problem statement\n\n{}\n",
        md_text(&stage0.problem_statement)
    );
    let _ = writeln!(
        out,
        "### Target users and context\n\n{}\n",
        md_text(&stage0.target_users_and_context)
    );

    out.push_str("### Functional requirements\n\n");
    out.push_str("| ID | Title | Description | Priority |\n|---|---|---|---|\n");
    for requirement in &stage0.functional_requirements {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} |",
            md_cell(&requirement.id),
            md_cell(&requirement.title),
            md_cell(&requirement.description),
            md_cell(&md_debug(&requirement.priority))
        );
    }
    out.push('\n');

    out.push_str("### Non-functional constraints\n\n");
    out.push_str(
        "| ID | Category | Description | Hard limit | Numeric limit |\n|---|---|---|---|---|\n",
    );
    for constraint in &stage0.non_functional_constraints {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} {} |",
            md_cell(&constraint.id),
            md_cell(&md_debug(&constraint.category)),
            md_cell(&constraint.description),
            constraint.hard_limit,
            md_num(constraint.numeric_limit),
            md_opt(constraint.unit.as_deref())
        );
    }
    out.push('\n');

    out.push_str("### Target envelope and budget\n\n");
    let envelope = &stage0.target_envelope;
    let _ = writeln!(
        out,
        "- **Envelope:** length {} mm, width {} mm, height {} mm, mass {} g, power {} W",
        md_num(envelope.max_length_mm),
        md_num(envelope.max_width_mm),
        md_num(envelope.max_height_mm),
        md_num(envelope.max_mass_g),
        md_num(envelope.max_power_w)
    );
    let _ = writeln!(
        out,
        "- **Budget:** unit BOM {} {}, prototype {} {}, volume {} units",
        md_num(stage0.target_budget.bom_unit_cost_usd),
        md_cell(&stage0.target_budget.currency),
        md_num(stage0.target_budget.prototype_budget_usd),
        md_cell(&stage0.target_budget.currency),
        md_num(
            stage0
                .target_budget
                .target_volume_units
                .map(|value| value as f64)
        )
    );
    let _ = writeln!(out, "- **Envelope notes:** {}", md_text(&envelope.notes));
    let _ = writeln!(
        out,
        "- **Budget notes:** {}",
        md_text(&stage0.target_budget.notes)
    );
    out.push('\n');

    out.push_str("### Assumptions\n\n");
    push_list(out, &stage0.assumptions);

    out.push_str("### Open questions\n\n");
    if stage0.open_questions.is_empty() {
        push_missing(out, "open questions");
    } else {
        out.push_str("| ID | Question | Impact | Default assumption |\n|---|---|---|---|\n");
        for question in &stage0.open_questions {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} |",
                md_cell(&question.id),
                md_cell(&question.question),
                md_cell(&question.impact),
                md_cell(&question.default_assumption)
            );
        }
        out.push('\n');
    }
}

fn render_stage1(out: &mut String, model: &PacketDataModel) {
    out.push_str("## Prior Art & Literature Review (Stage 1)\n\n");
    let Some(stage1) = &model.stage1_prior_art else {
        push_missing(out, "Stage 1 prior-art output");
        return;
    };

    let _ = writeln!(
        out,
        "### Executive summary\n\n{}\n",
        md_text(&stage1.executive_summary)
    );
    let _ = writeln!(
        out,
        "### State of the art\n\n{}\n",
        md_text(&stage1.state_of_the_art_brief_md)
    );

    out.push_str("### Citations\n\n");
    if stage1.citations.is_empty() {
        push_missing(out, "citations");
    } else {
        out.push_str("| Cite key | Title | Authors | Year | Venue / publisher | URL |\n|---|---|---|---|---|---|\n");
        for citation in &stage1.citations {
            let mapped_key = model
                .cite_key_map
                .get(&citation.cite_key)
                .map_or(citation.cite_key.as_str(), String::as_str);
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} |",
                md_cell(mapped_key),
                md_cell(&citation.title),
                md_cell(&citation.authors.join(", ")),
                md_num(citation.year.map(f64::from)),
                md_opt(citation.venue_or_publisher.as_deref()),
                md_cell(&citation.url)
            );
        }
        out.push('\n');
    }

    out.push_str("### Comparison table\n\n");
    if stage1.comparison_table.is_empty() {
        push_missing(out, "prior-art comparison table");
    } else {
        out.push_str("| Name | Source | Architecture | Strengths | Limitations | Disposition |\n|---|---|---|---|---|---|\n");
        for row in &stage1.comparison_table {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} |",
                md_cell(&row.name),
                md_cell(&md_debug(&row.source_kind)),
                md_cell(&row.key_architecture),
                md_cell(&row.strengths.join("; ")),
                md_cell(&row.limitations.join("; ")),
                md_cell(&md_debug(&row.recommendation))
            );
        }
        out.push('\n');
    }

    out.push_str("### Gaps, opportunities, and IP notes\n\n");
    push_list(out, &stage1.key_gaps_and_opportunities);
    let _ = writeln!(
        out,
        "### IP and freedom-to-operate notes\n\n{}\n",
        md_text(&stage1.ip_and_freedom_to_operate_notes)
    );
}

fn render_stage2(out: &mut String, model: &PacketDataModel) {
    out.push_str("## Architectural Concepts & Trade-off Matrix (Stage 2)\n\n");
    let Some(stage2) = &model.stage2_tradeoffs else {
        push_missing(out, "Stage 2 trade-off output");
        return;
    };

    let _ = writeln!(
        out,
        "### Design goals\n\n{}\n",
        md_text(&stage2.design_goals_summary)
    );

    out.push_str("### Concepts\n\n");
    if stage2.concepts.is_empty() {
        push_missing(out, "design concepts");
    } else {
        out.push_str("| ID | Name | Architecture | Modifications | Mass g | Power W | BOM USD | Complexity |\n|---|---|---|---|---|---|---|---|\n");
        for concept in &stage2.concepts {
            let envelope = &concept.estimated_envelope;
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} |",
                md_cell(&concept.concept_id),
                md_cell(&concept.name),
                md_cell(&concept.architecture_summary),
                md_cell(&concept.key_modifications.join("; ")),
                md_num(envelope.mass_g),
                md_num(envelope.power_w),
                md_num(envelope.unit_bom_usd),
                md_cell(&md_debug(&envelope.complexity))
            );
        }
        out.push('\n');
    }

    out.push_str("### Criteria\n\n");
    out.push_str("| Criterion | Name | Weight | Description |\n|---|---|---|---|\n");
    for criterion in &stage2.tradeoff_criteria {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} |",
            md_cell(&criterion.criterion_id),
            md_cell(&criterion.name),
            criterion.weight,
            md_cell(&criterion.description)
        );
    }
    out.push('\n');

    out.push_str("### Trade-off matrix\n\n");
    out.push_str("| Concept | Weighted total | Scores |\n|---|---|---|\n");
    for row in &stage2.tradeoff_matrix {
        let scores = row
            .scores
            .iter()
            .map(|score| format!("{}: {}", md_cell(&score.criterion_id), score.score_1_to_10))
            .collect::<Vec<_>>()
            .join("; ");
        let _ = writeln!(
            out,
            "| {} | {} | {} |",
            md_cell(&row.concept_id),
            row.weighted_total,
            scores
        );
    }
    out.push('\n');

    let _ = writeln!(
        out,
        "### Recommendation\n\n**Recommended concept:** `{}`\n\n{}\n",
        md_cell(&stage2.recommended_concept_id),
        md_text(&stage2.recommendation_rationale)
    );
}

fn render_stage3(out: &mut String, model: &PacketDataModel) {
    out.push_str("## Feasibility Verdict, Budgets & Criticality (Stage 3)\n\n");
    let Some(stage3) = &model.stage3_feasibility else {
        push_missing(out, "Stage 3 feasibility output");
        return;
    };

    let _ = writeln!(
        out,
        "### Verdict\n\n**{}**\n\n{}\n",
        md_cell(&md_debug(&stage3.feasibility_verdict)),
        md_text(&stage3.verdict_rationale)
    );

    out.push_str("### Budgets\n\n");
    out.push_str("| Budget | Allocated | Limit | Margin % |\n|---|---|---|---|\n");
    for (label, budget) in [
        ("Mass (g)", &stage3.system_budgets.mass_budget_g),
        ("Power (W)", &stage3.system_budgets.power_budget_w),
        ("Cost (USD)", &stage3.system_budgets.cost_budget_usd),
    ] {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} |",
            label,
            budget.allocated,
            md_num(budget.limit),
            md_num(budget.margin_pct)
        );
    }
    out.push('\n');

    out.push_str("### Subsystems\n\n");
    out.push_str("| ID | Name | Domain | Mass g | Power W | Cost USD | Description |\n|---|---|---|---|---|---|---|\n");
    for subsystem in &stage3.subsystems {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} |",
            md_cell(&subsystem.subsystem_id),
            md_cell(&subsystem.name),
            md_cell(&subsystem.domain.to_string()),
            subsystem.mass_g,
            subsystem.power_w,
            subsystem.cost_usd,
            md_cell(&subsystem.description)
        );
    }
    out.push('\n');

    out.push_str("### Effective criticality matrix\n\n");
    if model.effective_criticality.is_empty() {
        push_missing(out, "criticality matrix");
    } else {
        out.push_str("| Task | Subsystem | Domain | Failure mode | Consequence | Tier | Rationale |\n|---|---|---|---|---|---|---|\n");
        for entry in &model.effective_criticality {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} |",
                md_cell(&entry.task_id),
                md_cell(&entry.subsystem_id),
                md_cell(&entry.domain.to_string()),
                md_cell(&entry.failure_mode),
                md_cell(&md_debug(&entry.failure_consequence)),
                md_cell(&md_debug(&entry.assigned_tier)),
                md_cell(&entry.rationale)
            );
        }
        out.push('\n');
    }

    out.push_str("### Initial ICD\n\n");
    push_json(
        out,
        &serde_json::to_value(&stage3.initial_icd).unwrap_or(Value::Null),
    );
}

fn render_decisions(out: &mut String, model: &PacketDataModel) {
    out.push_str("## Decision Ledger Audit Trail\n\n");
    out.push_str("### Active decisions\n\n");
    if model.decision_audit.active_decisions.is_empty() {
        push_missing(out, "active decisions");
    } else {
        out.push_str("| Stage | Domain | Title | Rationale | Committed |\n|---|---|---|---|---|\n");
        for decision in &model.decision_audit.active_decisions {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} |",
                md_cell(&decision.stage.to_string()),
                md_cell(&decision.domain.to_string()),
                md_cell(&decision.title),
                md_cell(&decision.rationale),
                decision.committed_at.to_rfc3339()
            );
        }
        out.push('\n');
    }

    out.push_str("### Supersession chains\n\n");
    if model.decision_audit.supersession_chains.is_empty() {
        push_missing(out, "supersession history");
    } else {
        for chain in &model.decision_audit.supersession_chains {
            let titles = chain
                .iter()
                .map(|decision| md_cell(&decision.title))
                .collect::<Vec<_>>()
                .join(" → ");
            let _ = writeln!(out, "- **{titles}**");
            for decision in chain {
                let _ = writeln!(
                    out,
                    "  - `{}` / `{}` — {}: {}",
                    decision.stage,
                    decision.domain,
                    md_cell(&decision.title),
                    md_cell(&decision.rationale)
                );
            }
        }
        out.push('\n');
    }

    out.push_str("### Historical decisions\n\n");
    if model.decision_audit.historical_decisions.is_empty() {
        push_missing(out, "historical decisions");
    } else {
        out.push_str("| Stage | Domain | Title | Rationale | Committed |\n|---|---|---|---|---|\n");
        for decision in &model.decision_audit.historical_decisions {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} |",
                md_cell(&decision.stage.to_string()),
                md_cell(&decision.domain.to_string()),
                md_cell(&decision.title),
                md_cell(&decision.rationale),
                decision.committed_at.to_rfc3339()
            );
        }
        out.push('\n');
    }
}

fn render_subsystems(out: &mut String, model: &PacketDataModel) {
    out.push_str("## Mechanical, PCB & Software Subsystem Specifications (Stage 4)\n\n");
    for (label, artifacts) in [
        ("Mechanical", &model.subsystem_specs.mechanical),
        ("PCB", &model.subsystem_specs.pcb),
        ("Software", &model.subsystem_specs.software),
        ("System", &model.subsystem_specs.system),
    ] {
        let _ = writeln!(out, "### {label} artifacts\n\n");
        if artifacts.is_empty() {
            push_missing(out, &format!("{label} artifacts"));
        } else {
            out.push_str(
                "| Artifact | Kind | Domain | Size | BLAKE3 | Path |\n|---|---|---|---|---|---|\n",
            );
            for artifact in artifacts {
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | `{}` | {} |",
                    md_cell(&artifact.logical_name),
                    md_cell(&artifact.kind),
                    md_cell(&artifact.domain.to_string()),
                    artifact.size_bytes,
                    artifact.blake3_hex,
                    md_cell(&artifact.file_path)
                );
            }
            out.push('\n');
        }
    }

    out.push_str("### Embedded figures\n\n");
    if model.embedded_figures.is_empty() {
        push_missing(out, "CAD/PCB snapshot figures and Stage 4 SVGs");
    } else {
        for figure in &model.embedded_figures {
            let _ = writeln!(
                out,
                "- ![{}]({}) — `{}`",
                md_cell(&figure.caption),
                md_cell(&figure.virtual_path),
                md_cell(&figure.kind)
            );
        }
        out.push('\n');
    }
}

fn render_bom(out: &mut String, model: &PacketDataModel) {
    out.push_str("## Consolidated Bill of Materials\n\n");
    if model.bom.items.is_empty() {
        push_missing(out, "consolidated BOM line items");
        return;
    }

    out.push_str("| Category | Designator / part | Description | Footprint / spec | Qty | Unit USD | Extended USD | Notes |\n|---|---|---|---|---|---|---|---|\n");
    for item in &model.bom.items {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} |",
            md_cell(&item.category),
            md_cell(&item.designator_or_part),
            md_cell(&item.description),
            md_cell(&item.footprint_or_spec),
            item.quantity,
            md_num(item.unit_cost_usd),
            md_num(item.extended_cost_usd),
            md_cell(&item.notes)
        );
    }
    out.push('\n');
    let _ = writeln!(
        out,
        "**Total estimated cost:** {} USD\n",
        md_num(model.bom.total_estimated_cost_usd)
    );
}

fn render_verifications(out: &mut String, model: &PacketDataModel) {
    out.push_str("## Tier 1 & Tier 2 Verification Reports\n\n");
    for (label, items) in [
        ("Tier 1 heuristic verification", &model.verifications.tier1),
        ("Tier 2 solver verification", &model.verifications.tier2),
    ] {
        let _ = writeln!(out, "### {label}\n");
        if items.is_empty() {
            push_missing(out, label);
            continue;
        }
        for item in items {
            let _ = writeln!(
                out,
                "#### {} — {}\n\n- **Status:** {}\n- **Tier:** {}\n- **Executed:** {}\n\n",
                md_opt(item.artifact_logical_name.as_deref()),
                md_cell(&item.status.to_string()),
                md_cell(&item.status.to_string()),
                md_cell(item.tier.as_str()),
                item.executed_at.to_rfc3339()
            );
            out.push_str("**Report**\n\n");
            out.push_str(&raw_code_block(None, &item.report_md));
            out.push_str("\n\n**Metrics**\n\n");
            push_json(out, &item.metrics_json);
        }
    }
    let _ = writeln!(
        out,
        "**Verification totals:** {} total, {} failed. Failed reports are always retained.\n",
        model.verifications.total_count, model.verifications.failed_count
    );
}

fn render_stage5(out: &mut String, model: &PacketDataModel) {
    let audit = &model.stage5_audit;
    out.push_str("## Stage 5 Cross-Domain Integration Audit & Human Waivers\n\n");
    let _ = writeln!(
        out,
        "- **Overall status:** {}\n- **Tier 3 checks:** {}\n- **Unwaived failures:** {}\n",
        md_cell(&audit.overall_status.to_string()),
        audit.tier3_verification_count,
        audit.unwaived_failure_count
    );
    if audit.unwaived_failure_count > 0 {
        let _ = writeln!(
            out,
            "> **Integration failures require action.** {} failed check(s) are not covered by an explicit human waiver.\n",
            audit.unwaived_failure_count
        );
    }

    out.push_str("### Deterministic checks\n\n");
    if audit.deterministic_checks.is_empty() {
        push_missing(out, "structured Tier 3 deterministic checks");
    } else {
        out.push_str("| Check | Status | Domain | Measured | Limit | Unit | Report |\n|---|---|---|---|---|---|---|\n");
        for check in &audit.deterministic_checks {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} |",
                md_cell(&check.check_id),
                md_cell(&check.status.to_string()),
                check
                    .owning_domain
                    .map_or_else(|| "—".to_owned(), |domain| md_cell(&domain.to_string())),
                md_num(check.measured_si_or_mm),
                md_num(check.limit_si_or_mm),
                md_opt(check.unit.as_deref()),
                md_cell(&check.report_md)
            );
        }
        out.push('\n');
    }

    out.push_str("### Explicit human engineering waivers\n\n");
    if audit.waivers.is_empty() {
        out.push_str("_No explicit engineering waivers were committed at Stage 5._\n\n");
    } else {
        out.push_str("| Decision | Title | Reason | Target verification | Target artifact | Findings | Committed |\n|---|---|---|---|---|---|---|\n");
        for waiver in &audit.waivers {
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} | {} | {} | {} |",
                waiver.decision_id,
                md_cell(&waiver.title),
                md_cell(&waiver.reason),
                waiver
                    .target_verification_id
                    .map_or_else(|| "—".to_owned(), |id| format!("`{id}`")),
                waiver
                    .target_artifact_id
                    .map_or_else(|| "—".to_owned(), |id| format!("`{id}`")),
                md_cell(&waiver.waived_finding_ids.join(", ")),
                waiver.committed_at.to_rfc3339()
            );
        }
        out.push('\n');
        for waiver in &audit.waivers {
            let _ = writeln!(
                out,
                "#### Waiver rationale — {}\n\n{}\n",
                md_cell(&waiver.title),
                md_text(&waiver.rationale)
            );
        }
    }

    out.push_str("### Integration report\n\n");
    if let Some(report) = &audit.report_markdown {
        out.push_str(&raw_code_block(None, report));
        out.push_str("\n\n");
    } else {
        push_missing(out, "Stage 5 integration report");
    }
}

fn render_notices(out: &mut String, model: &PacketDataModel) {
    out.push_str("## Data Quality & Missing-Input Notices\n\n");
    if model.data_notices.is_empty() {
        out.push_str("_No data-quality notices were recorded._\n\n");
        return;
    }
    out.push_str("| Severity | Code | Message | Stage | Artifact |\n|---|---|---|---|---|\n");
    for notice in &model.data_notices {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} |",
            md_cell(notice.severity.as_str()),
            md_cell(&notice.code),
            md_cell(&notice.message),
            notice
                .stage
                .map_or_else(|| "—".to_owned(), |stage| md_cell(&stage.to_string())),
            md_opt(notice.artifact.as_deref())
        );
    }
    out.push('\n');
}

fn md_debug<T: std::fmt::Debug>(value: &T) -> String {
    format!("{value:?}")
}

fn md_text(value: &str) -> String {
    escape_typst_markup(value)
}

fn md_cell(value: &str) -> String {
    escape_typst_markup(value)
        .replace('|', "\\|")
        .replace('\n', " ")
}

fn md_opt(value: Option<&str>) -> String {
    value.map_or_else(|| "—".to_owned(), md_cell)
}

fn md_num(value: Option<f64>) -> String {
    value.map_or_else(|| "—".to_owned(), |number| number.to_string())
}

fn push_missing(out: &mut String, what: &str) {
    let _ = writeln!(out, "_Not Provided / Missing: {}._\n", md_text(what));
}

fn push_list(out: &mut String, items: &[String]) {
    if items.is_empty() {
        push_missing(out, "list items");
        return;
    }
    for item in items {
        let _ = writeln!(out, "- {}", md_text(item));
    }
    out.push('\n');
}

fn push_json(out: &mut String, value: &Value) {
    let encoded = serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_owned());
    out.push_str(&raw_code_block(Some("json"), &encoded));
    out.push_str("\n\n");
}

#[cfg(test)]
mod tests {
    use super::{md_cell, md_text};

    #[test]
    fn markdown_escaping_preserves_literal_specials() {
        let escaped = md_text("# import <bad> *bold* _under_ `tick` $x$ @cite");
        assert!(escaped.contains("\\#"));
        assert!(escaped.contains("\\<"));
        assert!(escaped.contains("\\*"));
        assert!(escaped.contains("\\`"));
        assert!(escaped.contains("\\@"));
    }

    #[test]
    fn table_cells_escape_pipes_and_newlines() {
        let cell = md_cell("a | b\nc");
        assert!(cell.contains("a \\| b"));
        assert!(!cell.contains('\n'));
    }
}
