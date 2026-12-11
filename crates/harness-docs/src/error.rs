//! Error and diagnostic types for the embedded Typst Master Engineering Packet compiler.

use serde::{Deserialize, Serialize};

/// Structured error returned by the `harness-docs` embedded compiler.
#[derive(Debug, thiserror::Error)]
pub enum DocsError {
    /// Typst rejected the generated source or one of its virtual assets.
    #[error("typst compilation failed")]
    TypstCompile {
        /// Every diagnostic produced by the failed compilation (errors and warnings).
        diagnostics: Vec<TypstDiagnostic>,
    },
    /// PDF export failed after the document was successfully laid out.
    #[error("typst pdf export failed: {0}")]
    PdfExport(String),
    /// The caller supplied an invalid request (bad page index, non-finite scale, ...).
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// Filesystem or archive I/O failed.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

/// A normalized Typst diagnostic that is safe to serialize and surface in the GUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypstDiagnostic {
    /// `"error"` or `"warning"`.
    pub severity: String,
    /// Human-readable diagnostic message.
    pub message: String,
    /// Optional repair hints emitted by Typst.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
    /// Virtual path of the source file that produced the diagnostic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_file: Option<String>,
    /// 1-based line number inside `span_file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

impl TypstDiagnostic {
    /// Builds a minimal diagnostic from its severity and message.
    #[must_use]
    pub fn new(severity: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            severity: severity.into(),
            message: message.into(),
            hints: Vec::new(),
            span_file: None,
            line: None,
        }
    }
}
