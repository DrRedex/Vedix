//! WP5 unit & contract tests for `PromptRegistry`, Stage 0–3 JSON Schemas,
//! `ContextAssembler` strict upstream isolation, and Criticality Matrix overrides.

use std::path::PathBuf;

use chrono::{Duration, TimeZone, Utc};
use harness_core::{
    ApprovedUpstreamOutputs, BudgetAllocation, CitationSourceKind, ComplexityLevel,
    ConceptEnvelopeEstimate, ConstraintCategory, ContextAssembler, ContextAssemblyError,
    CriterionScore, CriticalityMatrixEntry, CriticalityOverride, CurrentStageInput, Decision,
    DecisionId, DesignConcept, Domain, ElectricalInterfaceSpec, FailureConsequence,
    FeasibilityVerdict, FunctionalRequirement, InitialIcd, IterationId, MechanicalInterfaceSpec,
    Message, MessageId, MessageRole, NonFunctionalConstraint, NormalizedCitation, OpenQuestion,
    PriorArtComparisonRow, PriorArtDisposition, PriorArtKind, PromptKey, PromptRegistry,
    PromptRegistryError, RequirementPriority, SoftwareInterfaceSpec, Stage, Stage0IntakeOutput,
    Stage1PriorArtOutput, Stage2TradeoffsOutput, Stage3FeasibilityOutput, StageContextInput,
    SubsystemSpec, SystemBudgets, TargetBudget, TargetEnvelope, TaskCriticalityTier, ThreadId,
    TradeoffCriterion, TradeoffMatrixRow,
};
use serde_json::json;
use tempfile::TempDir;

fn sample_stage0() -> Stage0IntakeOutput {
    Stage0IntakeOutput {
        schema_version: "1.0".to_owned(),
        project_title: "Compact Autonomous Lidar Inspection Rover".to_owned(),
        problem_statement: "Inspect indoor industrial ducts autonomously within 1.5kg mass."
            .to_owned(),
        target_users_and_context: "Plant maintenance engineers operating in tight HVAC ducts."
            .to_owned(),
        functional_requirements: vec![FunctionalRequirement {
            id: "FR-001".to_owned(),
            title: "2D Lidar Mapping".to_owned(),
            description: "Continuously map duct cross-sections at >= 10 Hz.".to_owned(),
            priority: RequirementPriority::Must,
            verification_method: "Bench SLAM test in 400mm test duct".to_owned(),
            target_metric: Some(">= 10 Hz scan rate".to_owned()),
        }],
        non_functional_constraints: vec![NonFunctionalConstraint {
            id: "C-001".to_owned(),
            category: ConstraintCategory::Mass,
            description: "Total rover mass must not exceed 1500 g".to_owned(),
            hard_limit: true,
            numeric_limit: Some(1500.0),
            unit: Some("g".to_owned()),
        }],
        target_envelope: TargetEnvelope {
            max_length_mm: Some(220.0),
            max_width_mm: Some(180.0),
            max_height_mm: Some(120.0),
            max_mass_g: Some(1500.0),
            max_power_w: Some(25.0),
            notes: "Must fit standard 250mm duct access hatch".to_owned(),
        },
        target_budget: TargetBudget {
            bom_unit_cost_usd: Some(320.0),
            prototype_budget_usd: Some(1200.0),
            target_volume_units: Some(50),
            currency: "USD".to_owned(),
            notes: "COTS lidar + custom carrier PCB".to_owned(),
        },
        assumptions: vec!["Ambient duct temperature 5–45 C".to_owned()],
        open_questions: vec![OpenQuestion {
            id: "Q-001".to_owned(),
            question: "Is IP54 dust sealing required?".to_owned(),
            impact: "Affects enclosure gasket design and thermal dissipation".to_owned(),
            default_assumption: "Design for IP52 dust resistance".to_owned(),
        }],
        recommended_search_seeds: vec![
            "compact autonomous duct inspection robot lidar".to_owned(),
            "low-power embedded SLAM carrier board STM32".to_owned(),
        ],
    }
}

fn sample_stage1() -> Stage1PriorArtOutput {
    Stage1PriorArtOutput {
        schema_version: "1.0".to_owned(),
        executive_summary: "Reviewed commercial duct crawlers, SLAM papers, and drive patents."
            .to_owned(),
        state_of_the_art_brief_md: "Prior crawlers [@chen2024duct] use tracked drive with 2D lidar."
            .to_owned(),
        citations: vec![NormalizedCitation {
            cite_key: "chen2024duct".to_owned(),
            source_kind: CitationSourceKind::Arxiv,
            title: "Compact Tracked Duct Inspection Robots with 2D LiDAR".to_owned(),
            authors: vec!["Wei Chen".to_owned()],
            year: Some(2024),
            venue_or_publisher: Some("cs.RO".to_owned()),
            url: "https://arxiv.org/abs/2401.12345".to_owned(),
            identifier: Some("arXiv:2401.12345".to_owned()),
            abstract_snippet: "Demonstrates a 1.3 kg tracked rover for HVAC ducts.".to_owned(),
            bibtex: "@misc{chen2024duct,\n  title = {Compact Tracked Duct Inspection Robots},\n  year = {2024}\n}".to_owned(),
            relevance_score: 0.94,
        }],
        comparison_table: vec![PriorArtComparisonRow {
            name: "Chen Tracked Crawler".to_owned(),
            source_kind: PriorArtKind::AcademicPaper,
            cite_key: "chen2024duct".to_owned(),
            key_architecture: "Dual brushless tracks + top-mounted 2D lidar".to_owned(),
            strengths: vec!["High traction on sheet metal".to_owned()],
            limitations: vec!["No integrated carrier PCB".to_owned()],
            estimated_cost_usd: Some(290.0),
            estimated_mass_g: Some(1300.0),
            estimated_power_w: Some(18.0),
            recommendation: PriorArtDisposition::BuildUpon,
            recommendation_rationale: "Best mass/traction balance under 1.5kg.".to_owned(),
        }],
        key_gaps_and_opportunities: vec!["Single integrated power+compute carrier PCB".to_owned()],
        ip_and_freedom_to_operate_notes: "No blocking patent on standard dual-track chassis."
            .to_owned(),
    }
}

fn sample_stage2() -> Stage2TradeoffsOutput {
    Stage2TradeoffsOutput {
        schema_version: "1.0".to_owned(),
        design_goals_summary: "Compare tracked vs wheeled compact lidar rovers under 1.5kg."
            .to_owned(),
        concepts: vec![
            DesignConcept {
                concept_id: "CONCEPT-A".to_owned(),
                name: "Tracked Unibody Aluminum Chassis".to_owned(),
                tagline: "High traction dual-track chassis with integrated carrier PCB".to_owned(),
                architecture_summary: "CNC aluminum belly pan + silicone tracks + 4-layer carrier."
                    .to_owned(),
                inspired_by_cite_keys: vec!["chen2024duct".to_owned()],
                key_modifications: vec!["Integrated STM32+RPi CM4 carrier PCB".to_owned()],
                pros: vec!["High obstacle climbing".to_owned()],
                cons: vec!["Slightly heavier drive train".to_owned()],
                key_risks: vec!["Track tension wear".to_owned()],
                estimated_envelope: ConceptEnvelopeEstimate {
                    mass_g: Some(1280.0),
                    power_w: Some(19.5),
                    unit_bom_usd: Some(295.0),
                    complexity: ComplexityLevel::Medium,
                },
            },
            DesignConcept {
                concept_id: "CONCEPT-B".to_owned(),
                name: "4WD Mecanum Magnetic-Wheel Rover".to_owned(),
                tagline: "Omnidirectional magnetic wheels for ferrous ducts".to_owned(),
                architecture_summary: "4 hub motors + neodymium wheel rims + 3D-printed shell."
                    .to_owned(),
                inspired_by_cite_keys: vec!["chen2024duct".to_owned()],
                key_modifications: vec!["Magnetic wheel adhesion".to_owned()],
                pros: vec!["Zero-radius turns".to_owned()],
                cons: vec!["Fails on aluminum/fiberglass ducts".to_owned()],
                key_risks: vec!["Debris buildup on magnets".to_owned()],
                estimated_envelope: ConceptEnvelopeEstimate {
                    mass_g: Some(1150.0),
                    power_w: Some(22.0),
                    unit_bom_usd: Some(315.0),
                    complexity: ComplexityLevel::High,
                },
            },
        ],
        tradeoff_criteria: vec![
            TradeoffCriterion {
                criterion_id: "CRIT-1".to_owned(),
                name: "Surface Versatility".to_owned(),
                weight: 0.6,
                description: "Works on galvanized steel, aluminum, and dusty ducts".to_owned(),
            },
            TradeoffCriterion {
                criterion_id: "CRIT-2".to_owned(),
                name: "BOM Cost".to_owned(),
                weight: 0.4,
                description: "Unit BOM under $320".to_owned(),
            },
        ],
        tradeoff_matrix: vec![
            TradeoffMatrixRow {
                concept_id: "CONCEPT-A".to_owned(),
                scores: vec![
                    CriterionScore {
                        criterion_id: "CRIT-1".to_owned(),
                        score_1_to_10: 9.0,
                        justification: "Silicone tracks work on all duct materials".to_owned(),
                    },
                    CriterionScore {
                        criterion_id: "CRIT-2".to_owned(),
                        score_1_to_10: 8.0,
                        justification: "Under $300 unit BOM".to_owned(),
                    },
                ],
                weighted_total: 8.6,
            },
            TradeoffMatrixRow {
                concept_id: "CONCEPT-B".to_owned(),
                scores: vec![
                    CriterionScore {
                        criterion_id: "CRIT-1".to_owned(),
                        score_1_to_10: 5.0,
                        justification: "Magnets ineffective on non-ferrous ducts".to_owned(),
                    },
                    CriterionScore {
                        criterion_id: "CRIT-2".to_owned(),
                        score_1_to_10: 7.0,
                        justification: "Four hub motors increase BOM".to_owned(),
                    },
                ],
                weighted_total: 5.8,
            },
        ],
        recommended_concept_id: "CONCEPT-A".to_owned(),
        recommendation_rationale: "Superior versatility and lower BOM cost.".to_owned(),
    }
}

fn sample_stage3() -> Stage3FeasibilityOutput {
    Stage3FeasibilityOutput {
        schema_version: "1.0".to_owned(),
        feasibility_verdict: FeasibilityVerdict::Feasible,
        verdict_rationale: "Mass, power, and BOM budgets all hold > 10% margin.".to_owned(),
        selected_concept_id: "CONCEPT-A".to_owned(),
        system_budgets: SystemBudgets {
            mass_budget_g: BudgetAllocation {
                allocated: 1280.0,
                limit: Some(1500.0),
                margin_pct: Some(14.7),
            },
            power_budget_w: BudgetAllocation {
                allocated: 19.5,
                limit: Some(25.0),
                margin_pct: Some(22.0),
            },
            cost_budget_usd: BudgetAllocation {
                allocated: 295.0,
                limit: Some(320.0),
                margin_pct: Some(7.8),
            },
        },
        subsystems: vec![
            SubsystemSpec {
                subsystem_id: "SUB-MECH-01".to_owned(),
                name: "Chassis & Track Drive".to_owned(),
                domain: Domain::Mechanical,
                description: "Aluminum chassis plate, suspension arms, and track tensioners."
                    .to_owned(),
                key_components_or_modules: vec!["6061-T6 belly pan".to_owned()],
                mass_g: 780.0,
                power_w: 11.0,
                cost_usd: 110.0,
                design_constraints: vec!["Fit 220x180x120mm envelope".to_owned()],
                risks: vec!["Shaft bearing load under shock".to_owned()],
            },
            SubsystemSpec {
                subsystem_id: "SUB-PCB-01".to_owned(),
                name: "Main Carrier & Power PCB".to_owned(),
                domain: Domain::Pcb,
                description: "4-layer board hosting 4S BMS, dual motor ESCs, and CM4 header."
                    .to_owned(),
                key_components_or_modules: vec!["4S LiFePO4 BMS".to_owned()],
                mass_g: 500.0,
                power_w: 8.5,
                cost_usd: 165.0,
                design_constraints: vec!["100x80mm outline, M3 mounting holes".to_owned()],
                risks: vec!["MOSFET thermal rise under stall".to_owned()],
            },
            SubsystemSpec {
                subsystem_id: "SUB-SW-01".to_owned(),
                name: "Autonomy & SLAM Stack".to_owned(),
                domain: Domain::Software,
                description: "ROS2-free Rust SLAM node + STM32 real-time motor controller."
                    .to_owned(),
                key_components_or_modules: vec!["Rust SLAM daemon".to_owned()],
                mass_g: 0.0,
                power_w: 0.0,
                cost_usd: 20.0,
                design_constraints: vec!["<= 50ms control loop latency".to_owned()],
                risks: vec!["UART frame drops".to_owned()],
            },
        ],
        initial_icd: InitialIcd {
            icd_version: "0.1".to_owned(),
            mechanical_interfaces: vec![MechanicalInterfaceSpec {
                id: "ICD-M-01".to_owned(),
                name: "PCB-to-Chassis Standoffs".to_owned(),
                from_subsystem: "SUB-PCB-01".to_owned(),
                to_subsystem: "SUB-MECH-01".to_owned(),
                envelope_mm: [100.0, 80.0, 22.0],
                mounting_spec: "4x M3 at (5,5),(95,5),(95,75),(5,75) mm".to_owned(),
                tolerance_mm: 0.2,
                notes: "2mm bottom keepout clearance".to_owned(),
            }],
            electrical_interfaces: vec![ElectricalInterfaceSpec {
                id: "ICD-E-01".to_owned(),
                name: "Motor Power Bus".to_owned(),
                from_subsystem: "SUB-PCB-01".to_owned(),
                to_subsystem: "SUB-MECH-01".to_owned(),
                voltage_v: 12.8,
                max_current_a: 15.0,
                connector_type: "XT30".to_owned(),
                signal_protocol: Some("PWM + Hall feedback".to_owned()),
                notes: "16 AWG silicone wire".to_owned(),
            }],
            software_interfaces: vec![SoftwareInterfaceSpec {
                id: "ICD-S-01".to_owned(),
                name: "Drive Telemetry Link".to_owned(),
                producer_subsystem: "SUB-SW-01".to_owned(),
                consumer_subsystem: "SUB-PCB-01".to_owned(),
                transport: "UART 921600 baud COBS".to_owned(),
                rate_hz: Some(100.0),
                schema_summary: "VelocityCmd / OdometryFrame structs".to_owned(),
                notes: "CRC-16 framed".to_owned(),
            }],
        },
        criticality_matrix: vec![
            CriticalityMatrixEntry {
                task_id: "CRIT-MECH-01".to_owned(),
                subsystem_id: "SUB-MECH-01".to_owned(),
                domain: Domain::Mechanical,
                task_name: "Enclosure clearance & CoG check".to_owned(),
                failure_mode: "PCB interference with lid".to_owned(),
                failure_consequence: FailureConsequence::Minor,
                assigned_tier: TaskCriticalityTier::Tier1Fast,
                recommended_checks: vec!["parry3d_clearance".to_owned(), "mass_cog".to_owned()],
                rationale: "Non-structural cover; Tier 1 geometric checks suffice.".to_owned(),
            },
            CriticalityMatrixEntry {
                task_id: "CRIT-PCB-01".to_owned(),
                subsystem_id: "SUB-PCB-01".to_owned(),
                domain: Domain::Pcb,
                task_name: "Motor H-bridge thermal transient under stall".to_owned(),
                failure_mode: "MOSFET thermal runaway".to_owned(),
                failure_consequence: FailureConsequence::Major,
                assigned_tier: TaskCriticalityTier::Tier2Solver,
                recommended_checks: vec!["ngspice_transient".to_owned()],
                rationale: "15A stall current warrants transient simulation.".to_owned(),
            },
        ],
    }
}

#[test]
fn prompt_registry_loads_from_disk_and_validates_all_stage_schemas() {
    let prompts_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("prompts");

    let disk_reg = PromptRegistry::load_from_dir(&prompts_root, "v1")
        .expect("prompts/v1 must load cleanly from disk");
    let bundled_reg = PromptRegistry::bundled_v1();

    assert_eq!(disk_reg.version(), "v1");
    for key in PromptKey::ALL {
        let disk_tmpl = disk_reg.get(key).unwrap();
        let bundled_tmpl = bundled_reg.get(key).unwrap();
        assert_eq!(disk_tmpl.prompt_digest, bundled_tmpl.prompt_digest);
        assert_eq!(disk_tmpl.schema_name, bundled_tmpl.schema_name);
    }

    // Valid payloads pass all Stage 0–3 schemas.
    disk_reg
        .validate_value(
            PromptKey::Stage0Intake,
            &serde_json::to_value(sample_stage0()).unwrap(),
        )
        .expect("Stage 0 valid");
    disk_reg
        .validate_value(
            PromptKey::Stage1PriorArt,
            &serde_json::to_value(sample_stage1()).unwrap(),
        )
        .expect("Stage 1 valid");
    disk_reg
        .validate_value(
            PromptKey::Stage2Modifications,
            &serde_json::to_value(sample_stage2()).unwrap(),
        )
        .expect("Stage 2 valid");
    disk_reg
        .validate_value(
            PromptKey::Stage3Feasibility,
            &serde_json::to_value(sample_stage3()).unwrap(),
        )
        .expect("Stage 3 valid");

    // Invalid payloads are rejected (e.g., Stage 2 with only 1 concept, Stage 3 bad tier).
    let mut bad_stage2 = serde_json::to_value(sample_stage2()).unwrap();
    bad_stage2["concepts"].as_array_mut().unwrap().truncate(1);
    assert!(disk_reg
        .validate_value(PromptKey::Stage2Modifications, &bad_stage2)
        .is_err());

    let mut bad_stage3 = serde_json::to_value(sample_stage3()).unwrap();
    bad_stage3["criticality_matrix"][0]["assigned_tier"] = json!("Tier99Invalid");
    assert!(disk_reg
        .validate_value(PromptKey::Stage3Feasibility, &bad_stage3)
        .is_err());
}

#[test]
fn context_assembler_filters_superseded_and_future_decisions_and_enforces_upstream_outputs() {
    let assembler = ContextAssembler::new(PromptRegistry::bundled_v1());
    let iter_id = IterationId::new();
    let base_ts = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();

    let d0_old = Decision {
        id: DecisionId::new(),
        iteration_id: iter_id,
        stage: Stage::Intake,
        domain: Domain::System,
        title: "Old Mass Limit 3kg (SUPERSEDED)".to_owned(),
        rationale: "Initial rough guess".to_owned(),
        constraint_json: json!({ "max_mass_g": 3000 }),
        supersedes_decision_id: None,
        origin_decision_id: None,
        committed_at: base_ts,
    };
    let d0_active = Decision {
        id: DecisionId::new(),
        iteration_id: iter_id,
        stage: Stage::Intake,
        domain: Domain::System,
        title: "Hard Mass Limit 1.5kg".to_owned(),
        rationale: "Updated after duct load spec".to_owned(),
        constraint_json: json!({ "max_mass_g": 1500 }),
        supersedes_decision_id: Some(d0_old.id),
        origin_decision_id: None,
        committed_at: base_ts + Duration::seconds(10),
    };
    let d3_future = Decision {
        id: DecisionId::new(),
        iteration_id: iter_id,
        stage: Stage::Feasibility,
        domain: Domain::System,
        title: "Future Stage 3 Decision".to_owned(),
        rationale: "Should never leak into Stage 2 prompt".to_owned(),
        constraint_json: json!({ "future": true }),
        supersedes_decision_id: None,
        origin_decision_id: None,
        committed_at: base_ts + Duration::seconds(20),
    };

    // Missing Stage 1 output fails Stage 2 assembly.
    let err = assembler
        .assemble(&StageContextInput {
            project_name: "Rover".to_owned(),
            project_description: "Duct rover".to_owned(),
            iteration_version_tag: "v1.0".to_owned(),
            target_stage: Stage::Modifications,
            ledger_decisions: vec![d0_old.clone(), d0_active.clone(), d3_future.clone()],
            approved_outputs: ApprovedUpstreamOutputs {
                stage0_intake: Some(sample_stage0()),
                ..ApprovedUpstreamOutputs::default()
            },
            stage_input: CurrentStageInput::Stage2Tradeoffs {
                revision_feedback: None,
            },
        })
        .expect_err("Stage 2 must require approved Stage 1 output");
    assert!(matches!(
        err,
        ContextAssemblyError::MissingApprovedUpstreamOutput {
            stage: Stage::Modifications,
            required_upstream: Stage::PriorArt
        }
    ));

    // Complete Stage 2 assembly includes only active decisions <= Stage 2 and compacts Stage 1 BibTeX.
    let assembled = assembler
        .assemble(&StageContextInput {
            project_name: "Rover".to_owned(),
            project_description: "Duct rover".to_owned(),
            iteration_version_tag: "v1.0".to_owned(),
            target_stage: Stage::Modifications,
            ledger_decisions: vec![d0_old.clone(), d0_active.clone(), d3_future.clone()],
            approved_outputs: ApprovedUpstreamOutputs {
                stage0_intake: Some(sample_stage0()),
                stage1_prior_art: Some(sample_stage1()),
                ..ApprovedUpstreamOutputs::default()
            },
            stage_input: CurrentStageInput::Stage2Tradeoffs {
                revision_feedback: None,
            },
        })
        .expect("Stage 2 assembly succeeds");

    assert_eq!(assembled.injected_decision_ids, vec![d0_active.id]);
    assert_eq!(
        assembled.injected_upstream_stages,
        vec![Stage::Intake, Stage::PriorArt]
    );
    assert!(assembled.user_prompt.contains("Hard Mass Limit 1.5kg"));
    assert!(!assembled.user_prompt.contains("SUPERSEDED"));
    assert!(!assembled.user_prompt.contains("Future Stage 3 Decision"));
    // Default config omits raw BibTeX from Stage 2 downstream prompt to avoid token bloat.
    assert!(!assembled.user_prompt.contains("@misc{chen2024duct"));
    assert!(assembled.user_prompt.contains("chen2024duct"));

    // Verify Stage 3 Criticality Matrix override logic.
    let stage3 = sample_stage3();
    let effective = stage3.effective_criticality_matrix(&[CriticalityOverride {
        task_id: "CRIT-MECH-01".to_owned(),
        original_tier: TaskCriticalityTier::Tier1Fast,
        override_tier: TaskCriticalityTier::Tier2Solver,
        reason: "Promote to CalculiX FEA due to vibration drop spec".to_owned(),
    }]);
    assert_eq!(effective[0].assigned_tier, TaskCriticalityTier::Tier2Solver);
    assert!(effective[0]
        .rationale
        .contains("Promote to CalculiX FEA"));
    assert_eq!(effective[1].assigned_tier, TaskCriticalityTier::Tier2Solver);
}

#[test]
fn prompt_registry_fails_explicitly_on_missing_manifest_invalid_schema_and_tracks_hashes() {
    // 1. Missing manifest on explicit load_from_dir must fail (never silent fallback).
    let empty_dir = TempDir::new().unwrap();
    let missing_err = PromptRegistry::load_from_dir(empty_dir.path(), "v1")
        .expect_err("missing manifest must return Err");
    assert!(matches!(missing_err, PromptRegistryError::MissingManifest(_)));

    // 2. Copy prompts/v1 into temp dir and verify digests match bundled_v1().
    let src_v1 = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("prompts")
        .join("v1");
    let work_dir = TempDir::new().unwrap();
    let dest_v1 = work_dir.path().join("v1");
    std::fs::create_dir_all(&dest_v1).unwrap();
    for entry in std::fs::read_dir(&src_v1).unwrap() {
        let entry = entry.unwrap();
        let target = dest_v1.join(entry.file_name());
        std::fs::copy(entry.path(), target).unwrap();
    }

    let baseline = PromptRegistry::load_from_dir(work_dir.path(), "v1").unwrap();
    let bundled = PromptRegistry::bundled_v1();
    assert_eq!(
        baseline.get(PromptKey::Stage0Intake).unwrap().prompt_digest,
        bundled.get(PromptKey::Stage0Intake).unwrap().prompt_digest
    );

    // 3. Mutating prompt text changes BLAKE3 prompt_digest deterministically.
    let s0_prompt_path = dest_v1.join("stage0_intake.prompt.md");
    let orig_prompt = std::fs::read_to_string(&s0_prompt_path).unwrap();
    std::fs::write(&s0_prompt_path, format!("{orig_prompt}\n# hash-bump\n")).unwrap();
    let modified = PromptRegistry::load_from_dir(work_dir.path(), "v1").unwrap();
    assert_ne!(
        modified.get(PromptKey::Stage0Intake).unwrap().prompt_digest,
        baseline.get(PromptKey::Stage0Intake).unwrap().prompt_digest
    );
    std::fs::write(&s0_prompt_path, orig_prompt).unwrap();

    // 4. Malformed JSON in schema file fails explicitly on BOTH load_from_dir AND load_or_bundled.
    let s2_schema_path = dest_v1.join("stage2_modifications.schema.json");
    let orig_schema = std::fs::read_to_string(&s2_schema_path).unwrap();
    std::fs::write(&s2_schema_path, "{ not valid json").unwrap();
    assert!(matches!(
        PromptRegistry::load_from_dir(work_dir.path(), "v1"),
        Err(PromptRegistryError::Json { .. })
    ));
    assert!(matches!(
        PromptRegistry::load_or_bundled(work_dir.path(), "v1"),
        Err(PromptRegistryError::Json { .. })
    ));

    // 5. Invalid JSON Schema semantics fails schema compilation explicitly.
    std::fs::write(&s2_schema_path, r#"{ "type": "nonexistent_json_type" }"#).unwrap();
    assert!(matches!(
        PromptRegistry::load_from_dir(work_dir.path(), "v1"),
        Err(PromptRegistryError::InvalidSchema { .. })
    ));
    assert!(matches!(
        PromptRegistry::load_or_bundled(work_dir.path(), "v1"),
        Err(PromptRegistryError::InvalidSchema { .. })
    ));
    std::fs::write(&s2_schema_path, orig_schema).unwrap();

    // 6. Manifest version mismatch fails explicitly.
    let manifest_path = dest_v1.join("manifest.json");
    let orig_manifest = std::fs::read_to_string(&manifest_path).unwrap();
    std::fs::write(&manifest_path, orig_manifest.replace("\"v1\"", "\"v2\"")).unwrap();
    assert!(matches!(
        PromptRegistry::load_from_dir(work_dir.path(), "v1"),
        Err(PromptRegistryError::VersionMismatch { .. })
    ));
}

#[test]
fn context_assembler_excludes_raw_thread_messages_superseded_chains_and_future_decisions() {
    let assembler = ContextAssembler::new(PromptRegistry::bundled_v1());
    let iter_id = IterationId::new();
    let thread_id = ThreadId::new();
    let base_ts = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();

    // Simulate raw upstream thread Messages that exist in storage for Stage 0/1.
    // ContextAssembler::assemble cannot even accept `Vec<Message>` by type signature,
    // and we verify none of these chat thread sentinels appear in downstream assembled prompts.
    let raw_thread_history = [
        Message {
            id: MessageId::new(),
            thread_id,
            role: MessageRole::User,
            content: "RAW_THREAD_USER_SENTINEL: maybe try titanium? wait no".to_owned(),
            model_id: None,
            token_usage: None,
            tool_calls_json: None,
            created_at: base_ts,
        },
        Message {
            id: MessageId::new(),
            thread_id,
            role: MessageRole::Assistant,
            content: "RAW_THREAD_ASSISTANT_SENTINEL: brainstorming chat prose".to_owned(),
            model_id: Some("mock-model".to_owned()),
            token_usage: None,
            tool_calls_json: None,
            created_at: base_ts + Duration::seconds(1),
        },
        Message {
            id: MessageId::new(),
            thread_id,
            role: MessageRole::Tool,
            content: "RAW_THREAD_TOOL_SENTINEL: raw unparsed tool dump".to_owned(),
            model_id: None,
            token_usage: None,
            tool_calls_json: Some(json!({"raw": "tool_chatter"})),
            created_at: base_ts + Duration::seconds(2),
        },
    ];
    assert_eq!(raw_thread_history.len(), 3);

    // Multi-hop superseded chain in Stage 0: d0_v1 <- d0_v2 <- d0_v3
    let d0_v1 = Decision {
        id: DecisionId::new(),
        iteration_id: iter_id,
        stage: Stage::Intake,
        domain: Domain::System,
        title: "SUPERSEDED_V1_BUDGET_100".to_owned(),
        rationale: "Initial draft".to_owned(),
        constraint_json: json!({ "budget_usd": 100 }),
        supersedes_decision_id: None,
        origin_decision_id: None,
        committed_at: base_ts,
    };
    let d0_v2 = Decision {
        id: DecisionId::new(),
        iteration_id: iter_id,
        stage: Stage::Intake,
        domain: Domain::System,
        title: "SUPERSEDED_V2_BUDGET_200".to_owned(),
        rationale: "Second draft".to_owned(),
        constraint_json: json!({ "budget_usd": 200 }),
        supersedes_decision_id: Some(d0_v1.id),
        origin_decision_id: None,
        committed_at: base_ts + Duration::seconds(5),
    };
    let d0_v3 = Decision {
        id: DecisionId::new(),
        iteration_id: iter_id,
        stage: Stage::Intake,
        domain: Domain::System,
        title: "ACTIVE_V3_BUDGET_320".to_owned(),
        rationale: "Confirmed Stage 0 budget".to_owned(),
        constraint_json: json!({ "budget_usd": 320 }),
        supersedes_decision_id: Some(d0_v2.id),
        origin_decision_id: None,
        committed_at: base_ts + Duration::seconds(10),
    };
    let d1_active = Decision {
        id: DecisionId::new(),
        iteration_id: iter_id,
        stage: Stage::PriorArt,
        domain: Domain::System,
        title: "ACTIVE_STAGE1_PRIOR_ART".to_owned(),
        rationale: "Build upon chen2024duct".to_owned(),
        constraint_json: json!({ "build_upon": ["chen2024duct"] }),
        supersedes_decision_id: None,
        origin_decision_id: None,
        committed_at: base_ts + Duration::seconds(15),
    };
    let d2_active = Decision {
        id: DecisionId::new(),
        iteration_id: iter_id,
        stage: Stage::Modifications,
        domain: Domain::System,
        title: "ACTIVE_STAGE2_CONCEPT_A".to_owned(),
        rationale: "Selected Concept A".to_owned(),
        constraint_json: json!({ "selected_concept_id": "CONCEPT-A" }),
        supersedes_decision_id: None,
        origin_decision_id: None,
        committed_at: base_ts + Duration::seconds(20),
    };
    let d3_future = Decision {
        id: DecisionId::new(),
        iteration_id: iter_id,
        stage: Stage::Feasibility,
        domain: Domain::System,
        title: "FUTURE_STAGE3_DECISION".to_owned(),
        rationale: "Must never appear in Stage 1 or Stage 2".to_owned(),
        constraint_json: json!({ "tier_override": "Tier2Solver" }),
        supersedes_decision_id: None,
        origin_decision_id: None,
        committed_at: base_ts + Duration::seconds(25),
    };
    let d4_future = Decision {
        id: DecisionId::new(),
        iteration_id: iter_id,
        stage: Stage::DomainEngineering,
        domain: Domain::Mechanical,
        title: "FUTURE_STAGE4_CAD_DECISION".to_owned(),
        rationale: "Must never appear in Stages 1–3".to_owned(),
        constraint_json: json!({ "cad": true }),
        supersedes_decision_id: None,
        origin_decision_id: None,
        committed_at: base_ts + Duration::seconds(30),
    };

    let all_decisions = vec![
        d0_v1.clone(),
        d0_v2.clone(),
        d0_v3.clone(),
        d1_active.clone(),
        d2_active.clone(),
        d3_future.clone(),
        d4_future.clone(),
    ];

    // Assemble Stage 2: expects ONLY [d0_v3, d1_active, d2_active] (<= Stage::Modifications).
    let stage2_ctx = assembler
        .assemble(&StageContextInput {
            project_name: "Rover".to_owned(),
            project_description: "Duct rover".to_owned(),
            iteration_version_tag: "v1.0".to_owned(),
            target_stage: Stage::Modifications,
            ledger_decisions: all_decisions.clone(),
            approved_outputs: ApprovedUpstreamOutputs {
                stage0_intake: Some(sample_stage0()),
                stage1_prior_art: Some(sample_stage1()),
                ..ApprovedUpstreamOutputs::default()
            },
            stage_input: CurrentStageInput::Stage2Tradeoffs {
                revision_feedback: None,
            },
        })
        .unwrap();

    assert_eq!(
        stage2_ctx.injected_decision_ids,
        vec![d0_v3.id, d1_active.id, d2_active.id]
    );
    let transparency = stage2_ctx.to_transparency_block().to_string();
    for forbidden in [
        "RAW_THREAD_USER_SENTINEL",
        "RAW_THREAD_ASSISTANT_SENTINEL",
        "RAW_THREAD_TOOL_SENTINEL",
        "SUPERSEDED_V1_BUDGET_100",
        "SUPERSEDED_V2_BUDGET_200",
        "FUTURE_STAGE3_DECISION",
        "FUTURE_STAGE4_CAD_DECISION",
    ] {
        assert!(
            !stage2_ctx.system_prompt.contains(forbidden)
                && !stage2_ctx.user_prompt.contains(forbidden)
                && !transparency.contains(forbidden),
            "forbidden content `{forbidden}` leaked into Stage 2 context"
        );
    }

    // Assemble Stage 3: expects [d0_v3, d1_active, d2_active, d3_future], still excluding d0_v1, d0_v2, d4_future, and raw messages.
    let stage3_ctx = assembler
        .assemble(&StageContextInput {
            project_name: "Rover".to_owned(),
            project_description: "Duct rover".to_owned(),
            iteration_version_tag: "v1.0".to_owned(),
            target_stage: Stage::Feasibility,
            ledger_decisions: all_decisions,
            approved_outputs: ApprovedUpstreamOutputs {
                stage0_intake: Some(sample_stage0()),
                stage1_prior_art: Some(sample_stage1()),
                stage2_tradeoffs: Some(sample_stage2()),
                ..ApprovedUpstreamOutputs::default()
            },
            stage_input: CurrentStageInput::Stage3Feasibility {
                revision_feedback: None,
            },
        })
        .unwrap();

    assert_eq!(
        stage3_ctx.injected_decision_ids,
        vec![d0_v3.id, d1_active.id, d2_active.id, d3_future.id]
    );
    assert!(!stage3_ctx.user_prompt.contains("SUPERSEDED_V1_BUDGET_100"));
    assert!(!stage3_ctx.user_prompt.contains("SUPERSEDED_V2_BUDGET_200"));
    assert!(!stage3_ctx.user_prompt.contains("FUTURE_STAGE4_CAD_DECISION"));
    assert!(!stage3_ctx.user_prompt.contains("RAW_THREAD_"));
}
