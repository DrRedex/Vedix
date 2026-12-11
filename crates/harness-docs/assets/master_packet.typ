// Master Engineering Packet — deterministic Typst template.
//
// All dynamic content is loaded from /data/packet.json as JSON values. Strings
// are displayed as text values, never re-parsed as markup, so LLM/user prose
// cannot inject Typst code. The only pre-rendered Typst fragment is
// /generated/preamble.typ, which is escaped by harness-docs::escape before it
// is written into the virtual filesystem.

#set document(title: data.header.project_name, author: "Engineering Harness")
#set page(
  paper: "a4",
  margin: (x: 1.8cm, y: 1.8cm),
  numbering: "1",
  footer: context [
    #set text(size: 8pt, fill: luma(110))
    Master Engineering Packet · #data.header.version_tag · page #counter(page).display()
  ],
)
#set text(font: "Libertinus Serif", size: 9.5pt, lang: "en")
#set par(justify: true, leading: 0.65em)
#set heading(numbering: "1.1")
#set table(stroke: 0.4pt + luma(190), inset: 4pt)

#let missing(what) = block(
  fill: luma(245),
  stroke: 0.5pt + luma(180),
  inset: 8pt,
  radius: 2pt,
  [*Not Provided / Missing:* #what],
)

#let cell(value) = if value == none {
  [—]
} else if value == "" {
  [—]
} else {
  value
}

#let num(value) = if value == none { [—] } else { [#value] }

#let badge(status) = {
  let color = if status == "failed" {
    rgb("#b00020")
  } else if status == "warning" {
    rgb("#a15c00")
  } else {
    rgb("#1b6e2b")
  }
  box(
    fill: color,
    inset: 3pt,
    radius: 2pt,
    text(size: 7.5pt, weight: "bold", fill: white)[#upper(status)],
  )
}

#let kv(label, value) = grid(
  columns: (4.8cm, 1fr),
  [*#label*],
  [#value],
)

#let list-or-missing(items) = if items.len() == 0 {
  missing("list items")
} else {
  list(..items.map(item => [#item]))
}

#let code-or-missing(value) = if value == none {
  missing("code payload")
} else {
  raw(json.encode(value, pretty: true), lang: "json", block: true)
}

#let text-block(value) = if value == none or value == "" {
  missing("text")
} else {
  block(
    fill: luma(248),
    inset: 7pt,
    radius: 2pt,
    width: 100%,
    [#value],
  )
}

#let artifact-table(items, label) = if items.len() == 0 {
  missing(label)
} else {
  table(
    columns: (3.2cm, 2.2cm, 1fr, 2.2cm, 3.6cm),
    table.header(
      [*Artifact*],
      [*Kind*],
      [*Logical name / path*],
      [*Size*],
      [*BLAKE3*],
    ),
    ..items.map(artifact => (
      [#artifact.domain],
      [#artifact.kind],
      [#artifact.logical_name \ #text(size: 7pt, fill: luma(90))[#artifact.file_path]],
      [#artifact.size_bytes B],
      [#text(size: 6.5pt, font: "DejaVu Sans Mono")[#artifact.blake3_hex]],
    )).flatten(),
  )
}

#let verification-list(items, label) = if items.len() == 0 {
  missing(label)
} else {
  for item in items [
    #block(
      stroke: 0.4pt + luma(190),
      inset: 7pt,
      radius: 2pt,
      width: 100%,
      [
        #strong(item.artifact_logical_name) #h(0.5em) #badge(item.status) \
        #text(size: 8pt, fill: luma(90))[Executed: #item.executed_at] \
        #text(size: 8pt)[#item.report_md]
        #if item.metrics_json != none [
          #v(4pt)
          #code-or-missing(item.metrics_json)
        ]
      ],
    )
  ]
}

// ───────────────────────────── Cover ─────────────────────────────
#align(center)[
  #v(1.5cm)
  #text(size: 11pt, fill: luma(90))[MASTER ENGINEERING PACKET]
  #v(0.4cm)
  #text(size: 24pt, weight: "bold")[packet-title]
  #v(0.3cm)
  #text(size: 13pt)[#data.header.version_tag · #data.header.project_name]
  #v(1.2cm)
  #block(
    fill: luma(245),
    inset: 14pt,
    radius: 4pt,
    width: 80%,
    [
      #kv("Project", data.header.project_name)
      #kv("Project ID", [#data.header.project_id])
      #kv("Iteration", [#data.header.version_tag])
      #kv("Iteration ID", [#data.header.iteration_id])
      #kv("Status", [#data.header.status])
      #kv("Current stage", [#data.header.current_stage])
      #kv("Lineage", data.header.lineage_tags.join(" → "))
      #kv("Generated at", [#data.header.generated_at])
    ],
  )
]

#pagebreak()

// ───────────────────────── Revision & lineage ─────────────────────────
= Revision & Lineage

#grid(
  columns: (1fr, 1fr),
  gutter: 12pt,
  [
    #kv("Iteration created", [#data.header.created_at])
    #kv("Parent iteration", [#cell(data.header.parent_version_tag)])
    #kv("Parent ID", [#cell(data.header.parent_iteration_id)])
    #kv("Branch stage", [#cell(data.header.branch_stage)])
  ],
  [
    #kv("Lineage tags", data.header.lineage_tags.join(" → "))
    #kv("Packet schema", [#data.schema_version])
    #kv("Project description", text-block(data.header.project_description))
  ],
)

== Prompt & model provenance

#if data.header.provenance.len() == 0 [
  #missing("prompt/model provenance")
] else [
  #table(
    columns: (1.4cm, 4cm, 3.2cm, 3.2cm, 3.2cm),
    table.header(
      [*Stage*],
      [*Artifact*],
      [*Kind*],
      [*Model*],
      [*Prompt version / digest*],
    ),
    ..data.header.provenance.map(entry => (
      [#entry.stage],
      [#entry.artifact_logical_name],
      [#entry.kind],
      [#cell(entry.model_id)],
      [#cell(entry.prompt_version) \ #text(size: 7pt, font: "DejaVu Sans Mono")[#cell(entry.prompt_digest)]],
    )).flatten(),
  )
]

// ───────────────────────── Stage 0 ─────────────────────────
#pagebreak()
= Executive Summary & Functional Requirements (Stage 0)

#if data.stage0_intake == none [
  #missing("Stage 0 intake output")
] else [
  == Problem statement
  #text-block(data.stage0_intake.problem_statement)

  == Target users and context
  #text-block(data.stage0_intake.target_users_and_context)

  == Functional requirements
  #table(
    columns: (1.1cm, 4cm, 1fr, 1.5cm),
    table.header([*ID*], [*Title*], [*Description / verification*], [*Priority*]),
    ..data.stage0_intake.functional_requirements.map(req => (
      [#req.id],
      [#req.title],
      [#req.description \ #text(size: 8pt, fill: luma(90))[Verify: #req.verification_method]],
      [#req.priority],
    )).flatten(),
  )

  == Non-functional constraints
  #table(
    columns: (1.1cm, 2.4cm, 1fr, 1.4cm, 1.8cm),
    table.header([*ID*], [*Category*], [*Description*], [*Hard limit*], [*Numeric limit*]),
    ..data.stage0_intake.non_functional_constraints.map(item => (
      [#item.id],
      [#item.category],
      [#item.description],
      [#item.hard_limit],
      [#num(item.numeric_limit) #cell(item.unit)],
    )).flatten(),
  )

  == Target envelope and budget
  #grid(
    columns: (1fr, 1fr),
    gutter: 12pt,
    [
      #table(
        columns: (1fr, 1fr),
        table.header([*Envelope field*], [*Value*]),
        [Max length (mm)], [#num(data.stage0_intake.target_envelope.max_length_mm)],
        [Max width (mm)], [#num(data.stage0_intake.target_envelope.max_width_mm)],
        [Max height (mm)], [#num(data.stage0_intake.target_envelope.max_height_mm)],
        [Max mass (g)], [#num(data.stage0_intake.target_envelope.max_mass_g)],
        [Max power (W)], [#num(data.stage0_intake.target_envelope.max_power_w)],
      )
    ],
    [
      #table(
        columns: (1fr, 1fr),
        table.header([*Budget field*], [*Value*]),
        [Unit BOM cost], [#num(data.stage0_intake.target_budget.bom_unit_cost_usd)],
        [Prototype budget], [#num(data.stage0_intake.target_budget.prototype_budget_usd)],
        [Target volume], [#num(data.stage0_intake.target_budget.target_volume_units)],
        [Currency], [#data.stage0_intake.target_budget.currency],
      )
    ],
  )

  == Assumptions and open questions
  #list-or-missing(data.stage0_intake.assumptions)
  #if data.stage0_intake.open_questions.len() > 0 [
    #table(
      columns: (1.1cm, 1fr, 1fr, 1fr),
      table.header([*ID*], [*Question*], [*Impact*], [*Default assumption*]),
      ..data.stage0_intake.open_questions.map(item => (
        [#item.id], [#item.question], [#item.impact], [#item.default_assumption],
      )).flatten(),
    )
  ]
]

// ───────────────────────── Stage 1 ─────────────────────────
#pagebreak()
= Prior Art & Literature Review (Stage 1)

#if data.stage1_prior_art == none [
  #missing("Stage 1 prior-art output")
] else [
  == Executive summary
  #text-block(data.stage1_prior_art.executive_summary)

  == State of the art
  #text-block(data.stage1_prior_art.state_of_the_art_brief_md)

  == Citations
  #if data.stage1_prior_art.citations.len() == 0 [
    #missing("citations")
  ] else [
    #table(
      columns: (2.6cm, 1fr, 3.2cm, 1.2cm),
      table.header([*Cite key*], [*Title*], [*Authors / venue*], [*Year*]),
      ..data.stage1_prior_art.citations.map(citation => (
        [#text(font: "DejaVu Sans Mono", size: 8pt)[#data.cite_key_map.at(citation.cite_key, default: citation.cite_key)]],
        [#text(size: 8.5pt)[#citation.title] \ #text(size: 7pt, fill: luma(90))[#citation.url]],
        [#citation.authors.join(", ") \ #text(size: 8pt, fill: luma(90))[#cell(citation.venue_or_publisher)]],
        [#num(citation.year)],
      )).flatten(),
    )
  ]

  == Comparison table
  #if data.stage1_prior_art.comparison_table.len() == 0 [
    #missing("prior-art comparison table")
  ] else [
    #table(
      columns: (3cm, 1.7cm, 1fr, 1fr, 1.8cm),
      table.header([*Name*], [*Source*], [*Architecture*], [*Strengths / limitations*], [*Disposition*]),
      ..data.stage1_prior_art.comparison_table.map(row => (
        [#row.name],
        [#row.source_kind],
        [#row.key_architecture],
        [#row.strengths.join("; ") \ #text(size: 8pt, fill: luma(90))[Limits: #row.limitations.join("; ")]],
        [#row.recommendation \ #text(size: 7pt, fill: luma(90))[#row.recommendation_rationale]],
      )).flatten(),
    )
  ]

  == Gaps, opportunities, and IP notes
  #list-or-missing(data.stage1_prior_art.key_gaps_and_opportunities)
  #text-block(data.stage1_prior_art.ip_and_freedom_to_operate_notes)
]

#if data.sanitized_bibtex != "" [
  == References
  #bibliography("/refs/stage1_references.bib", full: true, title: none)
]

// ───────────────────────── Stage 2 ─────────────────────────
#pagebreak()
= Architectural Concepts & Trade-off Matrix (Stage 2)

#if data.stage2_tradeoffs == none [
  #missing("Stage 2 trade-off output")
] else [
  == Design goals
  #text-block(data.stage2_tradeoffs.design_goals_summary)

  == Concepts
  #if data.stage2_tradeoffs.concepts.len() == 0 [
    #missing("design concepts")
  ] else [
    #table(
      columns: (1.3cm, 3cm, 1fr, 2.2cm),
      table.header([*ID*], [*Name*], [*Architecture / modifications*], [*Estimated envelope*]),
      ..data.stage2_tradeoffs.concepts.map(concept => (
        [#concept.concept_id],
        [#concept.name \ #text(size: 8pt, fill: luma(90))[#concept.tagline]],
        [#concept.architecture_summary \ #text(size: 8pt)[Mods: #concept.key_modifications.join("; ")]],
        [Mass #num(concept.estimated_envelope.mass_g) g \
         Power #num(concept.estimated_envelope.power_w) W \
         BOM #num(concept.estimated_envelope.unit_bom_usd) USD \
         Complexity #concept.estimated_envelope.complexity],
      )).flatten(),
    )
  ]

  == Criteria and scores
  #table(
    columns: (1.6cm, 1fr, 1.4cm, 1fr),
    table.header([*Criterion*], [*Name*], [*Weight*], [*Description*]),
    ..data.stage2_tradeoffs.tradeoff_criteria.map(criterion => (
      [#criterion.criterion_id], [#criterion.name], [#criterion.weight], [#criterion.description],
    )).flatten(),
  )

  #table(
    columns: (2cm, 1.4cm, 1fr),
    table.header([*Concept*], [*Weighted total*], [*Scores*]),
    ..data.stage2_tradeoffs.tradeoff_matrix.map(row => (
      [#row.concept_id],
      [#row.weighted_total],
      [#row.scores.map(score => score.criterion_id + ": " + str(score.score_1_to_10)).join("; ")],
    )).flatten(),
  )

  == Recommendation
  #block(
    fill: luma(245),
    inset: 9pt,
    radius: 3pt,
    width: 100%,
    [*Recommended concept:* #data.stage2_tradeoffs.recommended_concept_id \
     #data.stage2_tradeoffs.recommendation_rationale],
  )
]

// ───────────────────────── Stage 3 ─────────────────────────
#pagebreak()
= Feasibility Verdict, Budgets & Criticality (Stage 3)

#if data.stage3_feasibility == none [
  #missing("Stage 3 feasibility output")
] else [
  == Verdict
  #block(
    fill: luma(245),
    inset: 9pt,
    radius: 3pt,
    width: 100%,
    [*#data.stage3_feasibility.feasibility_verdict* \
     #data.stage3_feasibility.verdict_rationale],
  )

  == Budgets
  #table(
    columns: (3cm, 2.2cm, 2.2cm, 2.2cm),
    table.header([*Budget*], [*Allocated*], [*Limit*], [*Margin*]),
    [Mass (g)], [#num(data.stage3_feasibility.system_budgets.mass_budget_g.allocated)], [#num(data.stage3_feasibility.system_budgets.mass_budget_g.limit)], [#num(data.stage3_feasibility.system_budgets.mass_budget_g.margin_pct) %],
    [Power (W)], [#num(data.stage3_feasibility.system_budgets.power_budget_w.allocated)], [#num(data.stage3_feasibility.system_budgets.power_budget_w.limit)], [#num(data.stage3_feasibility.system_budgets.power_budget_w.margin_pct) %],
    [Cost (USD)], [#num(data.stage3_feasibility.system_budgets.cost_budget_usd.allocated)], [#num(data.stage3_feasibility.system_budgets.cost_budget_usd.limit)], [#num(data.stage3_feasibility.system_budgets.cost_budget_usd.margin_pct) %],
  )

  == Subsystems
  #table(
    columns: (1.4cm, 3cm, 1.6cm, 1.2cm, 1.2cm, 1.4cm, 1fr),
    table.header([*ID*], [*Name*], [*Domain*], [*Mass g*], [*Power W*], [*Cost USD*], [*Description*]),
    ..data.stage3_feasibility.subsystems.map(subsystem => (
      [#subsystem.subsystem_id],
      [#subsystem.name],
      [#subsystem.domain],
      [#subsystem.mass_g],
      [#subsystem.power_w],
      [#subsystem.cost_usd],
      [#subsystem.description \ #text(size: 8pt, fill: luma(90))[Components: #subsystem.key_components_or_modules.join("; ")]],
    )).flatten(),
  )

  == Criticality matrix (effective)
  #if data.effective_criticality.len() == 0 [
    #missing("criticality matrix")
  ] else [
    #table(
      columns: (1.5cm, 1.5cm, 1.4cm, 1fr, 1.5cm, 1.4cm, 1fr),
      table.header([*Task*], [*Subsystem*], [*Domain*], [*Failure mode*], [*Consequence*], [*Tier*], [*Rationale*]),
      ..data.effective_criticality.map(entry => (
        [#entry.task_id],
        [#entry.subsystem_id],
        [#entry.domain],
        [#entry.failure_mode],
        [#entry.failure_consequence],
        [#entry.assigned_tier],
        [#entry.rationale],
      )).flatten(),
    )
  ]

  == Proposal interfaces (initial ICD)
  #code-or-missing(data.stage3_feasibility.initial_icd)
]

// ───────────────────────── Decision Ledger ─────────────────────────
#pagebreak()
= Decision Ledger Audit Trail

== Active decisions
#if data.decision_audit.active_decisions.len() == 0 [
  #missing("active decisions")
] else [
  #table(
    columns: (1.2cm, 1.6cm, 3.5cm, 1fr, 2.4cm),
    table.header([*Stage*], [*Domain*], [*Title*], [*Rationale*], [*Committed*]),
    ..data.decision_audit.active_decisions.map(decision => (
      [#decision.stage],
      [#decision.domain],
      [#decision.title],
      [#decision.rationale],
      [#decision.committed_at],
    )).flatten(),
  )
]

== Supersession chains
#if data.decision_audit.supersession_chains.len() == 0 [
  #missing("supersession history")
] else [
  #for chain in data.decision_audit.supersession_chains [
    #block(
      stroke: 0.4pt + luma(190),
      inset: 7pt,
      radius: 2pt,
      width: 100%,
      [
        *#chain.map(decision => decision.title).join(" → ")* \
        #for decision in chain [
          - `#decision.stage` / `#decision.domain` — #decision.title: #decision.rationale \
        ]
      ],
    )
  ]
]

== Historical decisions
#if data.decision_audit.historical_decisions.len() == 0 [
  #missing("historical decisions")
] else [
  #table(
    columns: (1.2cm, 1.6cm, 3.5cm, 1fr, 2.4cm),
    table.header([*Stage*], [*Domain*], [*Title*], [*Rationale*], [*Committed*]),
    ..data.decision_audit.historical_decisions.map(decision => (
      [#decision.stage],
      [#decision.domain],
      [#decision.title],
      [#decision.rationale],
      [#decision.committed_at],
    )).flatten(),
  )
]

// ───────────────────────── Stage 4 ─────────────────────────
#pagebreak()
= Mechanical, PCB & Software Subsystem Specifications (Stage 4)

== Frozen cross-domain ICD
#code-or-missing(data.icd_json)

== Mechanical artifacts
#artifact-table(data.subsystem_specs.mechanical, "mechanical artifacts")

== PCB artifacts
#artifact-table(data.subsystem_specs.pcb, "PCB artifacts")

== Software artifacts
#artifact-table(data.subsystem_specs.software, "software artifacts")

== System artifacts
#artifact-table(data.subsystem_specs.system, "system artifacts")

== Embedded deterministic views and diagrams
#if data.embedded_figures.len() == 0 [
  #missing("CAD/PCB snapshot figures and Stage 4 SVGs")
] else [
  #for fig in data.embedded_figures [
    #figure(
      image("/" + fig.virtual_path, width: 92%),
      caption: [#fig.caption],
    )
  ]
]

// ───────────────────────── BOM ─────────────────────────
#pagebreak()
= Consolidated Bill of Materials

#if data.bom.items.len() == 0 [
  #missing("consolidated BOM line items")
] else [
  #table(
    columns: (1.6cm, 2.4cm, 1fr, 2.2cm, 0.9cm, 1.3cm, 1.3cm, 2.4cm),
    table.header(
      [*Category*],
      [*Designator / part*],
      [*Description*],
      [*Footprint / spec*],
      [*Qty*],
      [*Unit USD*],
      [*Extended USD*],
      [*Notes*],
    ),
    ..data.bom.items.map(item => (
      [#item.category],
      [#item.designator_or_part],
      [#item.description],
      [#item.footprint_or_spec],
      [#item.quantity],
      [#num(item.unit_cost_usd)],
      [#num(item.extended_cost_usd)],
      [#item.notes],
    )).flatten(),
  )
  #v(4pt)
  #block(
    fill: luma(245),
    inset: 7pt,
    radius: 2pt,
    width: 100%,
    [*Total estimated cost:* #num(data.bom.total_estimated_cost_usd) USD],
  )
]

// ───────────────────────── Verifications ─────────────────────────
#pagebreak()
= Tier 1 & Tier 2 Verification Reports

== Tier 1 heuristic verification
#verification-list(data.verifications.tier1, "Tier 1 verification reports")

== Tier 2 solver verification
#verification-list(data.verifications.tier2, "Tier 2 verification reports")

#block(
  fill: luma(245),
  inset: 8pt,
  radius: 3pt,
  width: 100%,
  [*Verification totals:* #data.verifications.total_count total, #data.verifications.failed_count failed. Failed reports are always retained.],
)

// ───────────────────────── Stage 5 ─────────────────────────
#pagebreak()
= Stage 5 Cross-Domain Integration Audit & Human Waivers

#grid(
  columns: (1fr, 1fr, 1fr),
  gutter: 10pt,
  [
    #kv("Overall status", badge(data.stage5_audit.overall_status))
  ],
  [
    #kv("Tier 3 checks", [#data.stage5_audit.tier3_verification_count])
  ],
  [
    #kv("Unwaived failures", [#data.stage5_audit.unwaived_failure_count])
  ],
)

#if data.stage5_audit.unwaived_failure_count > 0 [
  #block(
    fill: rgb("#fdecea"),
    stroke: 0.8pt + rgb("#b00020"),
    inset: 9pt,
    radius: 3pt,
    width: 100%,
    [*Integration failures require action.* #data.stage5_audit.unwaived_failure_count failed check(s) are not covered by an explicit human waiver.],
  )
]

== Deterministic checks
#if data.stage5_audit.deterministic_checks.len() == 0 [
  #missing("structured Tier 3 deterministic checks")
] else [
  #table(
    columns: (3.2cm, 1.5cm, 1.5cm, 1.8cm, 1.8cm, 1.2cm, 1fr),
    table.header([*Check*], [*Status*], [*Domain*], [*Measured*], [*Limit*], [*Unit*], [*Evidence / report*]),
    ..data.stage5_audit.deterministic_checks.map(check => (
      [#check.check_id],
      [#badge(check.status)],
      [#cell(check.owning_domain)],
      [#num(check.measured_si_or_mm)],
      [#num(check.limit_si_or_mm)],
      [#cell(check.unit)],
      [#check.report_md \ #text(size: 6.5pt, font: "DejaVu Sans Mono")[#raw(json.encode(check.evidence_json, pretty: false), lang: "json")]],
    )).flatten(),
  )
]

== Explicit human engineering waivers
#if data.stage5_audit.waivers.len() == 0 [
  #text(fill: rgb("#a15c00"))[No explicit engineering waivers were committed at Stage 5.]
] else [
  #table(
    columns: (2.4cm, 3cm, 1fr, 2.4cm, 2.4cm, 2.4cm),
    table.header([*Decision*], [*Title*], [*Reason / rationale*], [*Target verification*], [*Target artifact*], [*Committed*]),
    ..data.stage5_audit.waivers.map(waiver => (
      [#text(size: 7pt, font: "DejaVu Sans Mono")[#waiver.decision_id]],
      [#waiver.title],
      [#waiver.reason \ #text(size: 8pt, fill: luma(90))[#waiver.rationale] \ #text(size: 7pt)[Findings: #waiver.waived_finding_ids.join(", ")]],
      [#cell(waiver.target_verification_id)],
      [#cell(waiver.target_artifact_id)],
      [#waiver.committed_at],
    )).flatten(),
  )
]

== Integration report
#text-block(data.stage5_audit.report_markdown)

// ───────────────────────── Notices ─────────────────────────
#pagebreak()
= Data Quality & Missing-Input Notices

#if data.data_notices.len() == 0 [
  No data-quality notices were recorded.
] else [
  #table(
    columns: (1.4cm, 3.2cm, 1fr, 1.6cm, 3cm),
    table.header([*Severity*], [*Code*], [*Message*], [*Stage*], [*Artifact*]),
    ..data.data_notices.map(notice => (
      [#notice.severity],
      [#notice.code],
      [#notice.message],
      [#cell(notice.stage)],
      [#cell(notice.artifact)],
    )).flatten(),
  )
]

// ───────────────────────── Appendix ─────────────────────────
#pagebreak()
= Appendix: Sanitized BibTeX Source

#if data.sanitized_bibtex == "" [
  #missing("sanitized BibTeX bundle")
] else [
  #raw(data.sanitized_bibtex, lang: "bibtex", block: true)
]
