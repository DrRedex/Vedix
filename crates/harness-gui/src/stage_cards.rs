//! Structured Human Gate Approval Cards for Stages 0–3 in `harness-gui`.
//!
//! Pure synchronous `egui` renderers reading from `&AppSnapshot` + `&mut StageCardDraftState`
//! and emitting non-blocking [`UiCommand::SubmitStageGateApproval`] / [`UiCommand::RunStagePipeline`]
//! commands over [`RuntimeBridge`].

use egui::{Color32, RichText, TextEdit, Ui};
use harness_core::{
    CriticalityOverride, FeasibilityVerdict, PriorArtDisposition, PriorArtSelection, Stage,
    Stage0GateApproval, Stage0IntakeOutput, Stage1GateApproval, Stage1PriorArtOutput,
    Stage2GateApproval, Stage2TradeoffsOutput, Stage3FeasibilityOutput, Stage3GateApproval,
    StageFsm, StageGateApproval, TaskCriticalityTier, TransitionOutcome,
};

use crate::bridge::{AppSnapshot, RuntimeBridge, UiCommand};
use crate::state::StageCardDraftState;

/// Renders the Stage 0–3 interactive structured approval card inside the `ActiveThread` pane.
pub fn render_stage_approval_card(
    ui: &mut Ui,
    snapshot: &AppSnapshot,
    drafts: &mut StageCardDraftState,
    bridge: &RuntimeBridge,
) {
    let stage = snapshot.selected_stage;
    if stage > Stage::Feasibility {
        return;
    }

    let Some(iter_id) = snapshot.active_iteration_id else {
        return;
    };
    let Some(active_iter) = snapshot.iterations.iter().find(|it| it.id == iter_id) else {
        return;
    };

    let requires_branch = matches!(
        StageFsm::evaluate_edit(active_iter, stage),
        Ok(TransitionOutcome::RequiresBranch { .. })
    );

    egui::Frame::group(ui.style())
        .fill(Color32::from_rgba_unmultiplied(35, 42, 54, 180))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong(format!("Structured Gate Card — {}", stage.title()));
                if requires_branch {
                    ui.label(
                        RichText::new("UPSTREAM REVISION → WILL BRANCH ITERATION")
                            .small()
                            .strong()
                            .color(Color32::from_rgb(250, 195, 95)),
                    );
                }
                if snapshot.orchestrator_configured {
                    let run_label = if snapshot.is_stage_running {
                        "Running Stage Pipeline..."
                    } else {
                        "Run Stage Pipeline"
                    };
                    if ui
                        .add_enabled(
                            !snapshot.is_stage_running && !requires_branch,
                            egui::Button::new(run_label),
                        )
                        .clicked()
                    {
                        let prompt_input = if stage == Stage::Intake {
                            Some(drafts.stage0_idea_input.clone())
                        } else {
                            None
                        };
                        bridge.send(UiCommand::RunStagePipeline {
                            iteration_id: iter_id,
                            stage,
                            prompt_input,
                        });
                    }
                }
            });

            if requires_branch {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("New branch tag:").small().weak());
                    ui.add(
                        TextEdit::singleline(&mut drafts.upstream_branch_tag)
                            .desired_width(80.0)
                            .hint_text("auto (v1.1)"),
                    );
                });
            }

            ui.separator();

            match stage {
                Stage::Intake => {
                    if let Some(output) = &snapshot.stage_cards.stage0_intake {
                        render_stage0_card(
                            ui,
                            iter_id,
                            output,
                            drafts,
                            requires_branch,
                            bridge,
                        );
                    } else {
                        render_empty_stage_prompt(ui, stage, drafts);
                    }
                }
                Stage::PriorArt => {
                    if let Some(output) = &snapshot.stage_cards.stage1_prior_art {
                        render_stage1_card(
                            ui,
                            iter_id,
                            output,
                            drafts,
                            requires_branch,
                            bridge,
                        );
                    } else {
                        render_empty_stage_prompt(ui, stage, drafts);
                    }
                }
                Stage::Modifications => {
                    if let Some(output) = &snapshot.stage_cards.stage2_tradeoffs {
                        render_stage2_card(
                            ui,
                            iter_id,
                            output,
                            drafts,
                            requires_branch,
                            bridge,
                        );
                    } else {
                        render_empty_stage_prompt(ui, stage, drafts);
                    }
                }
                Stage::Feasibility => {
                    if let Some(output) = &snapshot.stage_cards.stage3_feasibility {
                        render_stage3_card(
                            ui,
                            iter_id,
                            output,
                            drafts,
                            requires_branch,
                            bridge,
                        );
                    } else {
                        render_empty_stage_prompt(ui, stage, drafts);
                    }
                }
                _ => {}
            }
        });
}

fn render_empty_stage_prompt(ui: &mut Ui, stage: Stage, drafts: &mut StageCardDraftState) {
    if stage == Stage::Intake {
        ui.label(RichText::new("Raw Engineering Idea Brief:").small().strong());
        ui.add(
            TextEdit::multiline(&mut drafts.stage0_idea_input)
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text("Describe product goals, physical envelope, power/mass targets, and BOM budget..."),
        );
    } else {
        ui.label(
            RichText::new(format!(
                "No structured {} artifact generated yet. Click \"Run Stage Pipeline\" to synthesize.",
                stage.title()
            ))
            .italics()
            .weak(),
        );
    }
}

fn render_stage0_card(
    ui: &mut Ui,
    iter_id: harness_core::IterationId,
    output: &Stage0IntakeOutput,
    drafts: &mut StageCardDraftState,
    requires_branch: bool,
    bridge: &RuntimeBridge,
) {
    ui.label(RichText::new(&output.project_title).strong());
    ui.label(&output.problem_statement);
    ui.add_space(4.0);

    ui.label(RichText::new("Functional Requirements (check to lock into Ledger):").small().strong());
    for req in &output.functional_requirements {
        let mut checked = drafts.stage0_locked_reqs.contains(&req.id);
        let label = format!("{} [{:?}] {}", req.id, req.priority, req.title);
        if ui.checkbox(&mut checked, label).changed() {
            if checked {
                drafts.stage0_locked_reqs.insert(req.id.clone());
            } else {
                drafts.stage0_locked_reqs.remove(&req.id);
            }
        }
    }

    ui.add_space(4.0);
    ui.label(RichText::new("Constraints:").small().strong());
    for c in &output.non_functional_constraints {
        let mut checked = drafts.stage0_locked_constraints.contains(&c.id);
        let tag = if c.hard_limit { "HARD" } else { "SOFT" };
        let label = format!("{} [{tag}] {}", c.id, c.description);
        if ui.checkbox(&mut checked, label).changed() {
            if checked {
                drafts.stage0_locked_constraints.insert(c.id.clone());
            } else {
                drafts.stage0_locked_constraints.remove(&c.id);
            }
        }
    }

    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(format!(
                "Envelope: mass {:?}g, power {:?}W | Budget: unit {:?} {}, proto {:?} {}",
                output.target_envelope.max_mass_g,
                output.target_envelope.max_power_w,
                output.target_budget.bom_unit_cost_usd,
                output.target_budget.currency,
                output.target_budget.prototype_budget_usd,
                output.target_budget.currency
            ))
            .small()
            .monospace(),
        );
    });

    ui.add(
        TextEdit::singleline(&mut drafts.stage0_notes)
            .desired_width(f32::INFINITY)
            .hint_text("Scope sign-off rationale or constraint adjustments..."),
    );

    let btn_label = if requires_branch {
        "Revise Scope & Branch Iteration"
    } else {
        "Confirm Stage 0 Scope & Advance → S1"
    };
    if ui.button(btn_label).clicked() {
        let mut req_ids: Vec<String> = drafts.stage0_locked_reqs.iter().cloned().collect();
        req_ids.sort();
        let mut con_ids: Vec<String> = drafts.stage0_locked_constraints.iter().cloned().collect();
        con_ids.sort();
        let approval = StageGateApproval::Stage0(Stage0GateApproval {
            confirmed_scope_summary: output.project_title.clone(),
            locked_requirement_ids: req_ids,
            locked_constraint_ids: con_ids,
            user_notes: drafts.stage0_notes.clone(),
        });
        bridge.send(UiCommand::SubmitStageGateApproval {
            iteration_id: iter_id,
            approval,
            branch_version_tag: non_empty_tag(&drafts.upstream_branch_tag),
        });
    }
}

fn render_stage1_card(
    ui: &mut Ui,
    iter_id: harness_core::IterationId,
    output: &Stage1PriorArtOutput,
    drafts: &mut StageCardDraftState,
    requires_branch: bool,
    bridge: &RuntimeBridge,
) {
    ui.label(&output.executive_summary);
    ui.add_space(4.0);

    ui.label(
        RichText::new(format!(
            "Prior-Art Comparison ({} items, {} citations):",
            output.comparison_table.len(),
            output.citations.len()
        ))
        .small()
        .strong(),
    );

    for row in &output.comparison_table {
        let current = drafts
            .stage1_dispositions
            .entry(row.cite_key.clone())
            .or_insert(row.recommendation);
        ui.horizontal_wrapped(|ui| {
            ui.strong(&row.name);
            ui.label(RichText::new(format!("[@{}]", row.cite_key)).small().monospace().weak());
            egui::ComboBox::from_id_salt(format!("s1_disp_{}", row.cite_key))
                .selected_text(current.label())
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        current,
                        PriorArtDisposition::BuildUpon,
                        PriorArtDisposition::BuildUpon.label(),
                    );
                    ui.selectable_value(
                        current,
                        PriorArtDisposition::ReferenceOnly,
                        PriorArtDisposition::ReferenceOnly.label(),
                    );
                    ui.selectable_value(
                        current,
                        PriorArtDisposition::Discard,
                        PriorArtDisposition::Discard.label(),
                    );
                });
        });
        ui.label(RichText::new(&row.key_architecture).small().weak());
    }

    if ui
        .small_button(if drafts.stage1_show_bibtex {
            "▾ Hide BibTeX Bundle"
        } else {
            "▸ Show BibTeX Bundle"
        })
        .clicked()
    {
        drafts.stage1_show_bibtex = !drafts.stage1_show_bibtex;
    }
    if drafts.stage1_show_bibtex {
        let bib = output.bibtex_bundle();
        let mut ro = bib.as_str();
        ui.add(
            TextEdit::multiline(&mut ro)
                .font(egui::TextStyle::Monospace)
                .desired_rows(4)
                .desired_width(f32::INFINITY),
        );
    }

    ui.add(
        TextEdit::singleline(&mut drafts.stage1_rationale)
            .desired_width(f32::INFINITY)
            .hint_text("Rationale for prior-art baseline vs. discard decisions..."),
    );

    let btn_label = if requires_branch {
        "Revise Prior Art & Branch Iteration"
    } else {
        "Lock Prior Art Selections & Advance → S2"
    };
    if ui.button(btn_label).clicked() {
        let selections: Vec<PriorArtSelection> = output
            .comparison_table
            .iter()
            .map(|row| PriorArtSelection {
                cite_key: row.cite_key.clone(),
                name: row.name.clone(),
                disposition: drafts
                    .stage1_dispositions
                    .get(&row.cite_key)
                    .copied()
                    .unwrap_or(row.recommendation),
            })
            .collect();
        let rationale = if drafts.stage1_rationale.trim().is_empty() {
            "Reviewed prior art brief and locked build-upon vs. discard selections.".to_owned()
        } else {
            drafts.stage1_rationale.trim().to_owned()
        };
        bridge.send(UiCommand::SubmitStageGateApproval {
            iteration_id: iter_id,
            approval: StageGateApproval::Stage1(Stage1GateApproval {
                selections,
                rationale,
            }),
            branch_version_tag: non_empty_tag(&drafts.upstream_branch_tag),
        });
    }
}

fn render_stage2_card(
    ui: &mut Ui,
    iter_id: harness_core::IterationId,
    output: &Stage2TradeoffsOutput,
    drafts: &mut StageCardDraftState,
    requires_branch: bool,
    bridge: &RuntimeBridge,
) {
    ui.label(&output.design_goals_summary);
    ui.add_space(4.0);

    for concept in &output.concepts {
        let score = output
            .tradeoff_matrix
            .iter()
            .find(|r| r.concept_id == concept.concept_id)
            .map(|r| r.weighted_total);
        let is_selected = drafts.stage2_selected_concept_id == concept.concept_id;
        let is_rec = output.recommended_concept_id == concept.concept_id;

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .radio(is_selected, format!("{} — {}", concept.concept_id, concept.name))
                    .clicked()
                {
                    drafts.stage2_selected_concept_id = concept.concept_id.clone();
                }
                if is_rec {
                    ui.label(
                        RichText::new("RECOMMENDED")
                            .small()
                            .strong()
                            .color(Color32::from_rgb(120, 225, 145)),
                    );
                }
                if let Some(total) = score {
                    ui.label(
                        RichText::new(format!("Score: {total:.2}/10"))
                            .small()
                            .monospace(),
                    );
                }
            });
            ui.label(RichText::new(&concept.tagline).small().italics());
            ui.label(
                RichText::new(format!(
                    "Pros: {} | Cons: {}",
                    concept.pros.join("; "),
                    concept.cons.join("; ")
                ))
                .small()
                .weak(),
            );
        });
    }

    ui.add(
        TextEdit::singleline(&mut drafts.stage2_rationale)
            .desired_width(f32::INFINITY)
            .hint_text("Rationale for selecting target architecture..."),
    );

    let btn_label = if requires_branch {
        "Change Architecture Concept & Branch Iteration"
    } else {
        "Select Target Concept & Advance → S3"
    };
    if ui.button(btn_label).clicked() {
        let chosen = output
            .concepts
            .iter()
            .find(|c| c.concept_id == drafts.stage2_selected_concept_id)
            .or_else(|| output.concepts.first());
        if let Some(concept) = chosen {
            let rationale = if drafts.stage2_rationale.trim().is_empty() {
                format!("Selected {} ({})", concept.name, concept.concept_id)
            } else {
                drafts.stage2_rationale.trim().to_owned()
            };
            bridge.send(UiCommand::SubmitStageGateApproval {
                iteration_id: iter_id,
                approval: StageGateApproval::Stage2(Stage2GateApproval {
                    selected_concept_id: concept.concept_id.clone(),
                    selected_concept_name: concept.name.clone(),
                    approved_modifications: concept.key_modifications.clone(),
                    rationale,
                }),
                branch_version_tag: non_empty_tag(&drafts.upstream_branch_tag),
            });
        }
    }
}

fn render_stage3_card(
    ui: &mut Ui,
    iter_id: harness_core::IterationId,
    output: &Stage3FeasibilityOutput,
    drafts: &mut StageCardDraftState,
    requires_branch: bool,
    bridge: &RuntimeBridge,
) {
    let verdict_color = match output.feasibility_verdict {
        FeasibilityVerdict::Feasible => Color32::from_rgb(120, 225, 145),
        FeasibilityVerdict::FeasibleWithRisks => Color32::from_rgb(245, 195, 95),
        FeasibilityVerdict::Infeasible => Color32::from_rgb(245, 110, 110),
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(format!("Verdict: {}", output.feasibility_verdict.label()))
                .strong()
                .color(verdict_color),
        );
        ui.label(
            RichText::new(format!(
                "Mass {:.1}g / {:?}g | Power {:.1}W / {:?}W | Cost ${:.2} / {:?}",
                output.system_budgets.mass_budget_g.allocated,
                output.system_budgets.mass_budget_g.limit,
                output.system_budgets.power_budget_w.allocated,
                output.system_budgets.power_budget_w.limit,
                output.system_budgets.cost_budget_usd.allocated,
                output.system_budgets.cost_budget_usd.limit,
            ))
            .small()
            .monospace(),
        );
    });
    ui.label(&output.verdict_rationale);

    ui.add_space(4.0);
    ui.label(
        RichText::new("Criticality Matrix (User Overrides Allowed):")
            .small()
            .strong(),
    );

    let mut override_count = 0usize;
    for entry in &output.criticality_matrix {
        let current_tier = drafts
            .stage3_tier_overrides
            .entry(entry.task_id.clone())
            .or_insert(entry.assigned_tier);
        let is_overridden = *current_tier != entry.assigned_tier;
        if is_overridden {
            override_count += 1;
        }

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("[{}]", entry.domain.as_str()))
                        .small()
                        .monospace()
                        .color(Color32::from_rgb(120, 175, 255)),
                );
                ui.strong(&entry.task_name);
                ui.label(
                    RichText::new(format!("({:?})", entry.failure_consequence))
                        .small()
                        .weak(),
                );
                egui::ComboBox::from_id_salt(format!("s3_tier_{}", entry.task_id))
                    .selected_text(current_tier.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            current_tier,
                            TaskCriticalityTier::Tier1Fast,
                            TaskCriticalityTier::Tier1Fast.label(),
                        );
                        ui.selectable_value(
                            current_tier,
                            TaskCriticalityTier::Tier2Solver,
                            TaskCriticalityTier::Tier2Solver.label(),
                        );
                    });
                if is_overridden {
                    ui.label(
                        RichText::new("OVERRIDDEN")
                            .small()
                            .strong()
                            .color(Color32::from_rgb(245, 195, 95)),
                    );
                }
            });
            ui.label(
                RichText::new(format!(
                    "Failure mode: {} | Checks: {}",
                    entry.failure_mode,
                    entry.recommended_checks.join(", ")
                ))
                .small()
                .weak(),
            );
            if is_overridden {
                let reason = drafts
                    .stage3_override_reasons
                    .entry(entry.task_id.clone())
                    .or_default();
                ui.add(
                    TextEdit::singleline(reason)
                        .desired_width(f32::INFINITY)
                        .hint_text("Reason for Criticality Matrix tier override..."),
                );
            }
        });
    }

    if ui
        .small_button(if drafts.stage3_show_icd {
            "▾ Hide Initial ICD JSON"
        } else {
            "▸ Show Initial ICD JSON"
        })
        .clicked()
    {
        drafts.stage3_show_icd = !drafts.stage3_show_icd;
    }
    if drafts.stage3_show_icd {
        let icd_pretty =
            serde_json::to_string_pretty(&output.initial_icd).unwrap_or_else(|_| "{}".to_owned());
        let mut ro = icd_pretty.as_str();
        ui.add(
            TextEdit::multiline(&mut ro)
                .font(egui::TextStyle::Monospace)
                .desired_rows(5)
                .desired_width(f32::INFINITY),
        );
    }

    ui.add(
        TextEdit::singleline(&mut drafts.stage3_rationale)
            .desired_width(f32::INFINITY)
            .hint_text("Rationale for approving subsystem budgets, ICD, and verification tiers..."),
    );

    let btn_label = if requires_branch {
        format!("Revise Feasibility / Criticality ({override_count} overrides) & Branch")
    } else {
        format!("Approve Feasibility & Criticality ({override_count} overrides) → S4")
    };
    if ui.button(btn_label).clicked() {
        let overrides: Vec<CriticalityOverride> = output
            .criticality_matrix
            .iter()
            .filter_map(|entry| {
                let chosen = drafts
                    .stage3_tier_overrides
                    .get(&entry.task_id)
                    .copied()
                    .unwrap_or(entry.assigned_tier);
                if chosen == entry.assigned_tier {
                    None
                } else {
                    let reason = drafts
                        .stage3_override_reasons
                        .get(&entry.task_id)
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "User override via Stage 3 Criticality Matrix card".to_owned());
                    Some(CriticalityOverride {
                        task_id: entry.task_id.clone(),
                        original_tier: entry.assigned_tier,
                        override_tier: chosen,
                        reason,
                    })
                }
            })
            .collect();

        let effective_criticality = output.effective_criticality_matrix(&overrides);
        let rationale = if drafts.stage3_rationale.trim().is_empty() {
            format!(
                "Approved Stage 3 feasibility, subsystem budgets, initial ICD, and {} criticality override(s).",
                overrides.len()
            )
        } else {
            drafts.stage3_rationale.trim().to_owned()
        };

        bridge.send(UiCommand::SubmitStageGateApproval {
            iteration_id: iter_id,
            approval: StageGateApproval::Stage3(Stage3GateApproval {
                approved_feasibility_verdict: output.feasibility_verdict,
                approved_budgets: output.system_budgets.clone(),
                criticality_overrides: overrides,
                effective_criticality,
                rationale,
            }),
            branch_version_tag: non_empty_tag(&drafts.upstream_branch_tag),
        });
    }
}

fn non_empty_tag(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_owned())
    }
}
