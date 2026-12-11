//! Pure-Rust embedded Typst Master Engineering Packet compiler.
//!
//! This crate is the WP8 documentation engine. It embeds Typst `0.13.1` (the
//! newest release whose MSRV matches the workspace's `rust-version = "1.80"`),
//! bundled engineering fonts, Typst markup escaping, fail-safe BibTeX
//! sanitization, a deterministic Master Packet data model, consolidated BOM
//! parsing, serialized headless CAD/PCB snapshots, and the Stage 0–5 packet
//! aggregator. It never shells out to `typst`, LaTeX, Pandoc, or a browser, and
//! never performs runtime network or package downloads.

#![forbid(unsafe_code)]

pub mod aggregator;
pub mod bibtex;
pub mod bom;
pub mod compiler;
pub mod diff_analysis;
pub mod error;
pub mod escape;
pub mod export;
pub mod markdown;
pub mod model;
pub mod snapshots;
pub mod template;
pub mod world;

pub use aggregator::{aggregate_packet_data, AggregatorError, PacketAggregationOptions};
pub use bibtex::{sanitize_bibtex_bundle, BibtexDiagnostic, SanitizedBibliography};
pub use bom::{merge_subsystem_items, parse_bom_csv, BomError, BomParseResult};
pub use compiler::{
    compile_master_packet, recompile_packet_from_cas, CompiledPacket, CompilerError,
    MasterPacketCompileOptions,
};
pub use diff_analysis::{
    compare_iterations, DeltaTrend, DiffLineTag, IterationComparisonReport, MetricDelta,
    MetricPolarity, ModifiedSourceDiff, TextDiffHunk, TextDiffLine, MAX_DIFF_BYTES,
};
pub use error::{DocsError, TypstDiagnostic};
pub use escape::{escape_typst_markup, raw_code_block};
pub use export::{
    build_reproducible_bundle, collect_bundle_entries, export_iteration_bundle, export_packet_pdf,
    verify_reproducible_bundle, write_atomic, write_reproducible_bundle, BuiltBundle, BundleEntry,
    BundleExportInput, BundleExportOptions, BundleExportReport, BundleManifest, ExportError,
    ManifestFileEntry, BUNDLE_SCHEMA_VERSION, MANIFEST_PATH, PACKET_MARKDOWN_PATH, PACKET_PDF_PATH,
    PACKET_TYP_PATH,
};
pub use markdown::render_markdown_bundle;
pub use model::{
    BomLineItem, ConsolidatedBom, DataNotice, DecisionAuditSection, EmbeddedFigureRef,
    NoticeSeverity, PacketDataModel, PacketHeader, Stage5CheckExport, Stage5IntegrationExport,
    Stage5WaiverExport, StageProvenanceEntry, SubsystemArtifactSummary, SubsystemSpecsSection,
    VerificationSummary, VerificationSummarySection, PACKET_SCHEMA_VERSION,
};
pub use snapshots::{
    capture_snapshots, SnapshotBundle, SnapshotCaptureInput, SnapshotError, SnapshotFigure,
    SnapshotFigureKind, SnapshotNotice, SnapshotOptions, SnapshotPolicy,
};
pub use template::{render_template, TemplateError, TemplateOutput, MASTER_PACKET_TYP};
pub use world::{deterministic_datetime, HarnessTypstWorld, RasterizedPage, RenderablePacket};
