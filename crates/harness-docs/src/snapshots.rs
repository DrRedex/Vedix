//! Deterministic headless CAD/PCB snapshot capture for the Master Packet.
//!
//! All `wgpu` work runs inside [`tokio::task::spawn_blocking`] behind a single
//! process-wide mutex. The renderer is created once per batch and dropped when
//! the batch finishes, so the live `eframe` surface never contends with packet
//! snapshotting. The rest of the aggregator only moves PNG bytes and BLAKE3
//! digests. No network, filesystem, or external-binary access is involved.

use std::sync::Mutex;

use harness_render::{
    CadRenderOptions, CadScene, CadSnapshotConfig, ClipAxis, HeadlessRenderer, PcbBoard,
    PcbLayerVisibility, PcbSnapshotConfig, SectionPlane,
};
use serde::{Deserialize, Serialize};

use crate::model::NoticeSeverity;

/// Policy controlling how missing or failed headless snapshots are handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotPolicy {
    /// Do not render anything. Fast, deterministic, and GPU-free.
    Skip,
    /// Attempt snapshots and record non-fatal notices on failure.
    BestEffort,
    /// Fail packet aggregation if any requested snapshot cannot be produced.
    RequireSnapshots,
}

/// Sizing and optional section-view controls for snapshot capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotOptions {
    /// Render a second CAD view using a Z-midplane section.
    pub include_section_view: bool,
    /// CAD snapshot width in pixels.
    pub cad_width: u32,
    /// CAD snapshot height in pixels.
    pub cad_height: u32,
    /// PCB snapshot width in pixels.
    pub pcb_width: u32,
    /// PCB snapshot height in pixels.
    pub pcb_height: u32,
    /// MSAA sample count (1 or 4).
    pub msaa_samples: u32,
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        Self {
            include_section_view: true,
            cad_width: 1200,
            cad_height: 900,
            pcb_width: 1200,
            pcb_height: 900,
            msaa_samples: 4,
        }
    }
}

/// Raw source bytes supplied to the snapshot batch.
#[derive(Debug, Clone, Default)]
pub struct SnapshotCaptureInput {
    /// Binary glTF/GLB enclosure or assembly bytes.
    pub glb_bytes: Option<Vec<u8>>,
    /// KiCad `.kicad_pcb` source bytes.
    pub kicad_pcb_bytes: Option<Vec<u8>>,
}

/// Kind of snapshot figure produced by the renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotFigureKind {
    /// 3D CAD isometric view.
    CadIsometric,
    /// 3D CAD section view.
    CadSection,
    /// 2D PCB board view.
    PcbTop,
}

impl SnapshotFigureKind {
    /// Canonical lowercase identifier used in packet figure references.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CadIsometric => "cad_isometric",
            Self::CadSection => "cad_section",
            Self::PcbTop => "pcb_top",
        }
    }
}

/// One rendered PNG figure ready to be embedded in the packet.
#[derive(Debug, Clone)]
pub struct SnapshotFigure {
    /// Figure kind.
    pub kind: SnapshotFigureKind,
    /// Virtual filesystem/archive path (`assets/figures/...`).
    pub virtual_path: String,
    /// Human-readable caption.
    pub caption: String,
    /// Deterministic PNG bytes.
    pub png_bytes: Vec<u8>,
    /// BLAKE3 digest of `png_bytes`.
    pub blake3_hex: String,
    /// PNG byte size.
    pub size_bytes: u64,
    /// Raster width in pixels.
    pub width: u32,
    /// Raster height in pixels.
    pub height: u32,
}

/// Non-fatal snapshot notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotNotice {
    /// Severity.
    pub severity: NoticeSeverity,
    /// Human-readable message.
    pub message: String,
}

impl SnapshotNotice {
    fn warning(message: impl Into<String>) -> Self {
        Self {
            severity: NoticeSeverity::Warning,
            message: message.into(),
        }
    }
}

/// Outcome of one snapshot capture batch.
#[derive(Debug, Clone, Default)]
pub struct SnapshotBundle {
    /// `true` when snapshots were intentionally skipped.
    pub skipped: bool,
    /// Successfully rendered figures.
    pub figures: Vec<SnapshotFigure>,
    /// Non-fatal failures and parse warnings.
    pub notices: Vec<SnapshotNotice>,
}

/// Fatal headless snapshot error.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    /// A required source was absent.
    #[error("snapshot policy requires CAD/PCB sources, but none were provided")]
    MissingSource,
    /// Rendering or parsing failed under `RequireSnapshots`.
    #[error("headless snapshot failed: {0}")]
    Render(String),
    /// The blocking rendering task panicked or was cancelled.
    #[error("headless snapshot task failed: {0}")]
    Join(String),
}

/// Process-wide serialization point for headless `wgpu` render batches.
static HEADLESS_RENDER_LOCK: Mutex<()> = Mutex::new(());

/// Captures deterministic CAD/PCB PNGs under the requested policy.
///
/// # Errors
///
/// Returns [`SnapshotError`] when the policy is [`SnapshotPolicy::RequireSnapshots`]
/// and a required source/render is unavailable.
pub async fn capture_snapshots(
    input: SnapshotCaptureInput,
    policy: SnapshotPolicy,
    options: SnapshotOptions,
) -> Result<SnapshotBundle, SnapshotError> {
    if policy == SnapshotPolicy::Skip {
        return Ok(SnapshotBundle {
            skipped: true,
            ..SnapshotBundle::default()
        });
    }

    if input.glb_bytes.is_none() && input.kicad_pcb_bytes.is_none() {
        return match policy {
            SnapshotPolicy::RequireSnapshots => Err(SnapshotError::MissingSource),
            _ => Ok(SnapshotBundle {
                skipped: false,
                figures: Vec::new(),
                notices: vec![SnapshotNotice::warning(
                    "No CAD/PCB artifacts were provided; snapshots were omitted.",
                )],
            }),
        };
    }

    tokio::task::spawn_blocking(move || render_batch(input, options, policy))
        .await
        .map_err(|error| SnapshotError::Join(error.to_string()))?
}

fn render_batch(
    input: SnapshotCaptureInput,
    options: SnapshotOptions,
    policy: SnapshotPolicy,
) -> Result<SnapshotBundle, SnapshotError> {
    let mut notices = Vec::new();

    let cad_scene = match input.glb_bytes {
        Some(bytes) => match CadScene::from_glb_bytes(&bytes) {
            Ok(scene) => Some(scene),
            Err(error) => {
                fail(
                    policy,
                    &mut notices,
                    format!("CAD GLB could not be parsed: {error}"),
                )?;
                None
            }
        },
        None => None,
    };

    let pcb_board = match input.kicad_pcb_bytes {
        Some(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            match PcbBoard::parse_kicad_pcb(&text) {
                Ok(board) => Some(board),
                Err(error) => {
                    fail(
                        policy,
                        &mut notices,
                        format!("KiCad PCB could not be parsed: {error}"),
                    )?;
                    None
                }
            }
        }
        None => None,
    };

    if cad_scene.is_none() && pcb_board.is_none() {
        return match policy {
            SnapshotPolicy::RequireSnapshots => Err(SnapshotError::Render(
                "no renderable CAD/PCB source remained after parsing".to_owned(),
            )),
            _ => Ok(SnapshotBundle {
                skipped: false,
                figures: Vec::new(),
                notices,
            }),
        };
    }

    let _render_guard = HEADLESS_RENDER_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let renderer = match HeadlessRenderer::new() {
        Ok(renderer) => renderer,
        Err(error) => {
            let message = format!("headless wgpu renderer could not be initialized: {error}");
            if policy == SnapshotPolicy::RequireSnapshots {
                return Err(SnapshotError::Render(message));
            }
            notices.push(SnapshotNotice::warning(message));
            return Ok(SnapshotBundle {
                skipped: false,
                figures: Vec::new(),
                notices,
            });
        }
    };

    let mut figures = Vec::new();
    if let Some(scene) = &cad_scene {
        let cad_options = CadRenderOptions::default();
        let config = CadSnapshotConfig {
            width: options.cad_width,
            height: options.cad_height,
            msaa_samples: options.msaa_samples,
            camera: None,
            options: cad_options,
            collision_overlay: None,
            scalar_overlay: None,
        };
        match renderer.render_cad_snapshot(scene, &config) {
            Ok(png) => figures.push(make_figure(
                SnapshotFigureKind::CadIsometric,
                "assets/figures/cad_isometric.png",
                "Mechanical — Isometric CAD view (WP4 headless wgpu)",
                png,
                options.cad_width,
                options.cad_height,
            )),
            Err(error) => fail(
                policy,
                &mut notices,
                format!("CAD isometric snapshot failed: {error}"),
            )?,
        }

        if options.include_section_view {
            let section_options = CadRenderOptions {
                section_plane: SectionPlane {
                    enabled: true,
                    axis: ClipAxis::Z,
                    normalized_offset: 0.5,
                    flip: false,
                },
                ..CadRenderOptions::default()
            };
            let section_config = CadSnapshotConfig {
                width: options.cad_width,
                height: options.cad_height,
                msaa_samples: options.msaa_samples,
                camera: None,
                options: section_options,
                collision_overlay: None,
                scalar_overlay: None,
            };
            match renderer.render_cad_snapshot(scene, &section_config) {
                Ok(png) => figures.push(make_figure(
                    SnapshotFigureKind::CadSection,
                    "assets/figures/cad_section.png",
                    "Mechanical — Section view at Z midplane (WP4 headless wgpu)",
                    png,
                    options.cad_width,
                    options.cad_height,
                )),
                Err(error) => fail(
                    policy,
                    &mut notices,
                    format!("CAD section snapshot failed: {error}"),
                )?,
            }
        }
    }

    if let Some(board) = &pcb_board {
        let config = PcbSnapshotConfig {
            width: options.pcb_width,
            height: options.pcb_height,
            msaa_samples: options.msaa_samples,
            visibility: PcbLayerVisibility::default(),
            markers: Vec::new(),
            background_rgba: [0.06, 0.07, 0.09, 1.0],
        };
        match renderer.render_pcb_snapshot(board, &config) {
            Ok(png) => figures.push(make_figure(
                SnapshotFigureKind::PcbTop,
                "assets/figures/pcb_top.png",
                "PCB — Board view (WP4 headless wgpu)",
                png,
                options.pcb_width,
                options.pcb_height,
            )),
            Err(error) => fail(
                policy,
                &mut notices,
                format!("PCB snapshot failed: {error}"),
            )?,
        }
    }

    if policy == SnapshotPolicy::RequireSnapshots && figures.is_empty() {
        return Err(SnapshotError::Render(
            "no snapshot figures were produced".to_owned(),
        ));
    }

    Ok(SnapshotBundle {
        skipped: false,
        figures,
        notices,
    })
}

fn fail(
    policy: SnapshotPolicy,
    notices: &mut Vec<SnapshotNotice>,
    message: String,
) -> Result<(), SnapshotError> {
    if policy == SnapshotPolicy::RequireSnapshots {
        Err(SnapshotError::Render(message))
    } else {
        notices.push(SnapshotNotice::warning(message));
        Ok(())
    }
}

fn make_figure(
    kind: SnapshotFigureKind,
    virtual_path: &str,
    caption: &str,
    png_bytes: Vec<u8>,
    width: u32,
    height: u32,
) -> SnapshotFigure {
    let blake3_hex = blake3::hash(&png_bytes).to_hex().to_string();
    SnapshotFigure {
        kind,
        virtual_path: virtual_path.to_owned(),
        caption: caption.to_owned(),
        size_bytes: png_bytes.len() as u64,
        png_bytes,
        blake3_hex,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        capture_snapshots, SnapshotCaptureInput, SnapshotError, SnapshotOptions, SnapshotPolicy,
    };

    #[tokio::test]
    async fn skip_policy_never_touches_the_gpu() {
        let input = SnapshotCaptureInput {
            glb_bytes: Some(b"not a glb".to_vec()),
            kicad_pcb_bytes: Some(b"not a pcb".to_vec()),
        };
        let bundle = capture_snapshots(input, SnapshotPolicy::Skip, SnapshotOptions::default())
            .await
            .expect("skip must succeed");

        assert!(bundle.skipped);
        assert!(bundle.figures.is_empty());
        assert!(bundle.notices.is_empty());
    }

    #[tokio::test]
    async fn best_effort_reports_invalid_sources_without_failing() {
        let input = SnapshotCaptureInput {
            glb_bytes: Some(b"not a glb".to_vec()),
            kicad_pcb_bytes: None,
        };
        let bundle = capture_snapshots(
            input,
            SnapshotPolicy::BestEffort,
            SnapshotOptions::default(),
        )
        .await
        .expect("best effort must not fail");

        assert!(!bundle.skipped);
        assert!(bundle.figures.is_empty());
        assert!(bundle
            .notices
            .iter()
            .any(|notice| notice.message.contains("CAD GLB")));
    }

    #[tokio::test]
    async fn require_snapshots_fails_on_invalid_sources() {
        let input = SnapshotCaptureInput {
            glb_bytes: Some(b"not a glb".to_vec()),
            kicad_pcb_bytes: None,
        };
        let error = capture_snapshots(
            input,
            SnapshotPolicy::RequireSnapshots,
            SnapshotOptions::default(),
        )
        .await
        .expect_err("required snapshot must fail");

        assert!(matches!(error, SnapshotError::Render(_)));
    }

    #[tokio::test]
    async fn require_snapshots_fails_without_sources() {
        let error = capture_snapshots(
            SnapshotCaptureInput::default(),
            SnapshotPolicy::RequireSnapshots,
            SnapshotOptions::default(),
        )
        .await
        .expect_err("required snapshot must fail");

        assert!(matches!(error, SnapshotError::MissingSource));
    }

    #[tokio::test]
    async fn best_effort_without_sources_is_a_notice() {
        let bundle = capture_snapshots(
            SnapshotCaptureInput::default(),
            SnapshotPolicy::BestEffort,
            SnapshotOptions::default(),
        )
        .await
        .expect("best effort must not fail");

        assert!(bundle.figures.is_empty());
        assert_eq!(bundle.notices.len(), 1);
    }
}
