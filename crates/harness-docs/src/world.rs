//! Pure-Rust, fully offline [`typst::World`] implementation backed by bundled fonts.
//!
//! `HarnessTypstWorld` never touches the filesystem, the network, or any
//! external binary. Main sources, `.typ` includes, BibTeX bundles, SVGs, and
//! pre-rendered PNG snapshots are injected as an in-memory virtual filesystem.
//! Fonts are embedded at compile time through `typst-assets`, so Typst package
//! downloads and system font lookups are structurally impossible.

use std::collections::BTreeMap;
use std::sync::Arc;

use typst::diag::{FileError, FileResult, Severity, SourceDiagnostic};
use typst::foundations::{Bytes, Datetime, Smart};
use typst::layout::PagedDocument;
use typst::syntax::{FileId, Source, Span, VirtualPath};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, World};

use crate::error::{DocsError, TypstDiagnostic};

/// Deterministic timestamp (`2025-01-01T00:00:00Z`) used for reproducible PDFs.
///
/// Every packet compile in tests and exports should pass this value as the
/// world's fixed date so byte-identical inputs produce byte-identical PDFs.
#[must_use]
pub fn deterministic_datetime() -> Datetime {
    Datetime::from_ymd_hms(2025, 1, 1, 0, 0, 0).expect("2025-01-01T00:00:00Z is a valid datetime")
}

fn file_id_for(path: &str) -> FileId {
    FileId::new(None, VirtualPath::new(path))
}

fn is_typst_source(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("typ"))
}

fn rootless_path(id: FileId) -> String {
    id.vpath().as_rootless_path().to_string_lossy().into_owned()
}

/// Embedded Typst world backed exclusively by bundled fonts and in-memory files.
pub struct HarnessTypstWorld {
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    fonts: Vec<Font>,
    main_id: FileId,
    sources: BTreeMap<FileId, Source>,
    files: BTreeMap<FileId, Bytes>,
    fixed_date: Option<Datetime>,
}

impl HarnessTypstWorld {
    /// Builds an offline Typst world for `main_source` plus `virtual_files`.
    ///
    /// - `virtual_files` maps root-relative virtual paths (`"refs/stage1_references.bib"`,
    ///   `"assets/cad_iso.png"`, `"chapters/intro.typ"`) to raw bytes. `.typ` files
    ///   are additionally parsed into Typst sources.
    /// - `fixed_date` makes `datetime.today()` deterministic. Pass [`deterministic_datetime`]
    ///   for reproducible builds, or `None` to disable date access.
    ///
    /// # Errors
    ///
    /// Returns [`DocsError::InvalidRequest`] when `main.typ` is also supplied as
    /// a virtual file, when a `.typ` virtual file is not valid UTF-8, or when no
    /// bundled font could be loaded.
    pub fn new(
        main_source: impl Into<String>,
        virtual_files: BTreeMap<String, Vec<u8>>,
        fixed_date: Option<Datetime>,
    ) -> Result<Self, DocsError> {
        let main_id = file_id_for("main.typ");
        let mut sources = BTreeMap::new();
        let mut files = BTreeMap::new();

        let main_text = main_source.into();
        let main = Source::new(main_id, main_text);
        files.insert(main_id, Bytes::from_string(main.text().to_owned()));
        sources.insert(main_id, main);

        for (path, bytes) in virtual_files {
            let id = file_id_for(&path);
            if id == main_id {
                return Err(DocsError::InvalidRequest(
                    "virtual_files must not contain `main.typ`".to_owned(),
                ));
            }
            if is_typst_source(&path) {
                let text = String::from_utf8(bytes).map_err(|error| {
                    DocsError::InvalidRequest(format!(
                        "virtual Typst source `{path}` is not valid UTF-8: {error}"
                    ))
                })?;
                let source = Source::new(id, text);
                files.insert(id, Bytes::from_string(source.text().to_owned()));
                sources.insert(id, source);
            } else {
                files.insert(id, Bytes::new(bytes));
            }
        }

        let mut book = FontBook::new();
        let mut fonts = Vec::new();
        for data in typst_assets::fonts() {
            if let Some(font) = Font::new(Bytes::new(data), 0) {
                book.push(font.info().clone());
                fonts.push(font);
            }
        }
        if fonts.is_empty() {
            return Err(DocsError::InvalidRequest(
                "no bundled engineering fonts could be loaded".to_owned(),
            ));
        }

        Ok(Self {
            library: LazyHash::new(Library::default()),
            book: LazyHash::new(book),
            fonts,
            main_id,
            sources,
            files,
            fixed_date,
        })
    }

    /// Compiles `main.typ` into a layouted [`PagedDocument`] plus non-fatal warnings.
    ///
    /// # Errors
    ///
    /// Returns [`DocsError::TypstCompile`] with every error and warning
    /// diagnostic when Typst rejects the document.
    pub fn compile(&self) -> Result<(PagedDocument, Vec<TypstDiagnostic>), DocsError> {
        let warned = typst::compile::<PagedDocument>(self);
        let warnings: Vec<TypstDiagnostic> = warned
            .warnings
            .iter()
            .map(|diagnostic| self.to_diagnostic(diagnostic))
            .collect();

        match warned.output {
            Ok(document) => Ok((document, warnings)),
            Err(errors) => {
                let mut diagnostics = warnings;
                diagnostics.extend(errors.iter().map(|error| self.to_diagnostic(error)));
                Err(DocsError::TypstCompile { diagnostics })
            }
        }
    }

    /// Compiles `main.typ` and exports the document to PDF bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DocsError::TypstCompile`] when compilation fails, or
    /// [`DocsError::PdfExport`] when the PDF exporter rejects the document.
    pub fn compile_pdf(&self) -> Result<(Vec<u8>, Vec<TypstDiagnostic>), DocsError> {
        let (document, diagnostics) = self.compile()?;
        let pdf = self.export_pdf(&document)?;
        Ok((pdf, diagnostics))
    }

    /// Compiles `main.typ` into a thread-safe [`RenderablePacket`] for page rasterization.
    ///
    /// # Errors
    ///
    /// Returns [`DocsError::TypstCompile`] when compilation fails.
    pub fn compile_renderable(
        &self,
    ) -> Result<(RenderablePacket, Vec<TypstDiagnostic>), DocsError> {
        let (document, diagnostics) = self.compile()?;
        Ok((RenderablePacket::from_document(document), diagnostics))
    }

    /// Exports an already-laid-out document to PDF bytes with deterministic metadata.
    ///
    /// # Errors
    ///
    /// Returns [`DocsError::PdfExport`] when the PDF exporter reports diagnostics.
    pub fn export_pdf(&self, document: &PagedDocument) -> Result<Vec<u8>, DocsError> {
        let options = typst_pdf::PdfOptions {
            ident: Smart::Auto,
            timestamp: self.fixed_date.map(typst_pdf::Timestamp::new_utc),
            page_ranges: None,
            standards: typst_pdf::PdfStandards::default(),
        };
        typst_pdf::pdf(document, &options).map_err(|errors| {
            DocsError::PdfExport(
                errors
                    .iter()
                    .map(|diagnostic| diagnostic.message.to_string())
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        })
    }

    fn to_diagnostic(&self, diagnostic: &SourceDiagnostic) -> TypstDiagnostic {
        let (span_file, line) = self.span_location(diagnostic.span);
        TypstDiagnostic {
            severity: match diagnostic.severity {
                Severity::Error => "error".to_owned(),
                Severity::Warning => "warning".to_owned(),
            },
            message: diagnostic.message.to_string(),
            hints: diagnostic.hints.iter().map(ToString::to_string).collect(),
            span_file,
            line,
        }
    }

    fn span_location(&self, span: Span) -> (Option<String>, Option<usize>) {
        let Some(id) = span.id() else {
            return (None, None);
        };
        let file = rootless_path(id);
        let Some(source) = self.sources.get(&id) else {
            return (Some(file), None);
        };
        let Some(range) = source.range(span) else {
            return (Some(file), None);
        };
        let line = source.text()[..range.start].matches('\n').count() + 1;
        (Some(file), Some(line))
    }
}

impl World for HarnessTypstWorld {
    fn library(&self) -> &LazyHash<Library> {
        &self.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.book
    }

    fn main(&self) -> FileId {
        self.main_id
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        self.sources
            .get(&id)
            .cloned()
            .ok_or_else(|| FileError::NotFound(id.vpath().as_rootless_path().to_path_buf()))
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        self.files
            .get(&id)
            .cloned()
            .ok_or_else(|| FileError::NotFound(id.vpath().as_rootless_path().to_path_buf()))
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.fonts.get(index).cloned()
    }

    fn today(&self, _offset: Option<i64>) -> Option<Datetime> {
        self.fixed_date
    }
}

/// One CPU-rasterized Typst page in premultiplied RGBA8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RasterizedPage {
    /// Zero-based page index inside the originating [`RenderablePacket`].
    pub page_index: usize,
    /// Raster width in pixels.
    pub width: u32,
    /// Raster height in pixels.
    pub height: u32,
    /// Tightly packed premultiplied RGBA8 pixels (`width * height * 4` bytes).
    pub rgba_premultiplied: Vec<u8>,
}

/// Thread-safe, layouted packet ready for on-demand page rasterization.
///
/// Building a `RenderablePacket` is the only way the GUI obtains Typst page
/// pixels: `typst_render` operates on a layouted document, not on raw PDF
/// bytes. The document is kept behind an [`Arc`] so background raster workers
/// can share it without cloning the layout tree.
#[derive(Clone)]
pub struct RenderablePacket {
    document: Arc<PagedDocument>,
    page_sizes_pt: Vec<[f32; 2]>,
}

impl RenderablePacket {
    /// Wraps an already-laid-out document and records each page size in points.
    #[must_use]
    pub fn from_document(document: PagedDocument) -> Self {
        let page_sizes_pt = document
            .pages
            .iter()
            .map(|page| {
                let size = page.frame.size();
                [size.x.to_pt() as f32, size.y.to_pt() as f32]
            })
            .collect();
        Self {
            document: Arc::new(document),
            page_sizes_pt,
        }
    }

    /// Number of pages in the packet.
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.document.pages.len()
    }

    /// Page sizes in points (`1 pt = 1/72 in`), in page order.
    #[must_use]
    pub fn page_sizes_pt(&self) -> &[[f32; 2]] {
        &self.page_sizes_pt
    }

    /// Borrows the underlying layouted document (used for PDF export).
    #[must_use]
    pub fn document(&self) -> &PagedDocument {
        &self.document
    }

    /// Rasterizes one page with `typst-render` into premultiplied RGBA8 pixels.
    ///
    /// `pixel_per_pt` is clamped to the supported `0.05..=8.0` range so a bad
    /// zoom value can never request an unbounded allocation. Callers must run
    /// this on a background/blocking thread, never on the `egui` UI thread.
    ///
    /// # Errors
    ///
    /// Returns [`DocsError::InvalidRequest`] for an out-of-range page index or
    /// a non-finite/out-of-range scale factor.
    pub fn render_page_rgba(
        &self,
        page_index: usize,
        pixel_per_pt: f32,
    ) -> Result<RasterizedPage, DocsError> {
        if !(0.05..=8.0).contains(&pixel_per_pt) {
            return Err(DocsError::InvalidRequest(format!(
                "pixel_per_pt must be finite and within 0.05..=8.0 (got {pixel_per_pt})"
            )));
        }
        let page = self.document.pages.get(page_index).ok_or_else(|| {
            DocsError::InvalidRequest(format!(
                "page index {page_index} is out of range for {} page(s)",
                self.page_count()
            ))
        })?;

        let pixmap = typst_render::render(page, pixel_per_pt);
        Ok(RasterizedPage {
            page_index,
            width: pixmap.width(),
            height: pixmap.height(),
            rgba_premultiplied: pixmap.data().to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{deterministic_datetime, HarnessTypstWorld, RenderablePacket};
    use crate::bibtex::sanitize_bibtex_bundle;
    use crate::error::DocsError;
    use crate::escape::escape_typst_markup;

    fn world_for(source: &str) -> HarnessTypstWorld {
        HarnessTypstWorld::new(source, BTreeMap::new(), Some(deterministic_datetime()))
            .expect("world should build")
    }

    #[test]
    fn compiles_minimal_document_to_pdf() {
        let world = world_for(
            "#set page(width: 10cm, height: 6cm, margin: 1cm)\n\
             #set text(font: \"Libertinus Serif\", size: 10pt)\n\
             = Hello\nWorld.\n",
        );
        let (pdf, warnings) = world.compile_pdf().expect("pdf export");

        assert!(pdf.starts_with(b"%PDF-"));
        assert!(pdf.len() > 256);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn renders_pages_to_premultiplied_rgba() {
        let world = world_for(
            "#set page(width: 8cm, height: 5cm, margin: 0.5cm)\n= One\n#pagebreak()\n= Two\n",
        );
        let (packet, _) = world.compile_renderable().expect("layout");

        assert_eq!(packet.page_count(), 2);
        assert_eq!(packet.page_sizes_pt().len(), 2);
        assert!(packet.page_sizes_pt()[0][0] > 0.0);

        let page = packet.render_page_rgba(0, 1.0).expect("raster");
        assert_eq!(page.page_index, 0);
        assert!(page.width > 0 && page.height > 0);
        assert_eq!(
            page.rgba_premultiplied.len(),
            (page.width as usize) * (page.height as usize) * 4
        );
        assert!(page.rgba_premultiplied.iter().any(|byte| *byte != 0));
    }

    #[test]
    fn rejects_invalid_page_requests() {
        let world = world_for("#set page(width: 6cm, height: 4cm)\n= One\n");
        let (packet, _) = world.compile_renderable().expect("layout");

        assert!(matches!(
            packet.render_page_rgba(99, 1.0),
            Err(DocsError::InvalidRequest(_))
        ));
        assert!(matches!(
            packet.render_page_rgba(0, f32::NAN),
            Err(DocsError::InvalidRequest(_))
        ));
        assert!(matches!(
            packet.render_page_rgba(0, 0.0),
            Err(DocsError::InvalidRequest(_))
        ));
    }

    #[test]
    fn renderable_packet_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<RenderablePacket>();
    }

    #[test]
    fn resolves_virtual_typst_includes() {
        let mut files = BTreeMap::new();
        files.insert(
            "chapters/intro.typ".to_owned(),
            b"= Introduction\nIncluded from the virtual filesystem.\n".to_vec(),
        );
        let world = HarnessTypstWorld::new(
            "#set page(width: 12cm, height: 7cm)\n#include \"chapters/intro.typ\"\n",
            files,
            Some(deterministic_datetime()),
        )
        .expect("world");

        let (pdf, _) = world.compile_pdf().expect("include should resolve");
        assert!(pdf.starts_with(b"%PDF-"));
    }

    #[test]
    fn adversarial_markup_cannot_break_compilation() {
        let nasty = concat!(
            "#import \"@preview/evil:0.1.0\": *\n",
            "$ x^2 + y_1 $\n",
            "@missing_cite and <label>\n",
            "*star* _under_ `tick` ```\n",
            "braces { { } } and \\ backslash\n",
            "unbalanced { { } braces\n",
            "#let evil = 1\n",
            "// not a comment\n",
            "/* not a block */\n",
            "\0\u{7f}",
        );
        let escaped = escape_typst_markup(nasty);
        let source = format!(
            "#set page(width: 16cm, height: 12cm, margin: 1.5cm)\n\
             #set text(font: \"DejaVu Sans Mono\", size: 8pt)\n{escaped}\n"
        );

        let world = world_for(&source);
        let (pdf, _) = world.compile_pdf().expect("escaped payload must compile");
        assert!(pdf.starts_with(b"%PDF-"));
    }

    #[test]
    fn typst_package_imports_fail_closed_offline() {
        let world = world_for("#import \"@preview/evil:0.1.0\": *\n#let leaked = 1\n");

        match world.compile() {
            Err(DocsError::TypstCompile { diagnostics }) => {
                assert!(diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.severity == "error"));
            }
            Err(other) => panic!("unexpected error variant: {other}"),
            Ok(_) => panic!("package imports must not resolve offline"),
        }
    }

    #[test]
    fn same_fixed_date_produces_identical_pdfs() {
        let world = world_for(
            "#set page(width: 9cm, height: 6cm)\n#set text(font: \"Libertinus Serif\")\n= Stable\n",
        );
        let (first, _) = world.compile_pdf().expect("first pdf");
        let (second, _) = world.compile_pdf().expect("second pdf");

        assert_eq!(first, second);
    }

    #[test]
    fn bibliography_survives_malformed_entries() {
        let raw = r"@article{smith2020,
            author = {Smith, John and Doe, Jane},
            title = {A {Nested} Title},
            journal = {Journal of Things},
            year = {2020}
        }
        @article{broken, title = {Unclosed
        @misc{ghost, author = {Ghost, Gary}, title = {Ghost}, year = {2021}}";
        let sanitized = sanitize_bibtex_bundle(raw);

        assert!(sanitized.bibtex.contains("@article{smith2020,"));
        assert!(sanitized.bibtex.contains("@misc{ghost,"));

        let mut files = BTreeMap::new();
        files.insert(
            "refs/stage1_references.bib".to_owned(),
            sanitized.bibtex.into_bytes(),
        );
        let world = HarnessTypstWorld::new(
            "#set page(width: 14cm, height: 10cm, margin: 1.5cm)\n\
             #set text(font: \"Libertinus Serif\", size: 10pt)\n\
             = References\nSee @smith2020.\n\
             #bibliography(\"/refs/stage1_references.bib\")\n",
            files,
            Some(deterministic_datetime()),
        )
        .expect("world");

        let (pdf, _) = world.compile_pdf().expect("bibliography should compile");
        assert!(pdf.starts_with(b"%PDF-"));
    }
}
