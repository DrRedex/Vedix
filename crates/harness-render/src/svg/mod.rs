//! Pure-Rust SVG diagram rasterizer and pan/zoom viewer powered by `resvg`.

use resvg::{tiny_skia, usvg};

use crate::{RenderError, ViewportAction};

/// Interactive SVG architecture diagram viewer using `resvg` + `egui::TextureHandle`.
pub struct SvgViewport {
    tree: Option<usvg::Tree>,
    texture: Option<egui::TextureHandle>,
    cached_zoom_tier: f32,
    zoom: f32,
    pan_px: egui::Vec2,
    needs_fit: bool,
}

impl Default for SvgViewport {
    fn default() -> Self {
        Self::new()
    }
}

impl SvgViewport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            tree: None,
            texture: None,
            cached_zoom_tier: 0.0,
            zoom: 1.0,
            pan_px: egui::Vec2::ZERO,
            needs_fit: false,
        }
    }

    /// Parses SVG bytes into a `usvg::Tree` and invalidates any previous raster texture.
    pub fn load_svg(&mut self, svg_bytes: &[u8]) -> Result<(), RenderError> {
        let mut opt = usvg::Options::default();
        opt.fontdb_mut().load_system_fonts();
        let tree = usvg::Tree::from_data(svg_bytes, &opt)
            .map_err(|err| RenderError::SvgRender(err.to_string()))?;
        self.tree = Some(tree);
        self.texture = None;
        self.cached_zoom_tier = 0.0;
        self.zoom = 1.0;
        self.pan_px = egui::Vec2::ZERO;
        self.needs_fit = true;
        Ok(())
    }

    /// Drops the SVG tree and `egui::TextureHandle`.
    pub fn clear(&mut self) {
        self.tree = None;
        self.texture = None;
        self.cached_zoom_tier = 0.0;
        self.needs_fit = false;
    }

    pub fn toolbar_ui(&mut self, ui: &mut egui::Ui) {
        if ui.button("Fit").clicked() {
            self.needs_fit = true;
            self.pan_px = egui::Vec2::ZERO;
        }
        if ui.button("100%").clicked() {
            self.zoom = 1.0;
            self.pan_px = egui::Vec2::ZERO;
        }
        ui.label(format!("{:.0}%", self.zoom * 100.0));
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, dark_mode: bool) -> Vec<ViewportAction> {
        let available = ui.available_size();
        let (rect, response) = ui.allocate_exact_size(
            available.max(egui::vec2(64.0, 64.0)),
            egui::Sense::click_and_drag(),
        );
        let bg = if dark_mode {
            egui::Color32::from_rgb(22, 24, 30)
        } else {
            egui::Color32::from_rgb(248, 249, 251)
        };
        ui.painter().rect_filled(rect, 0.0, bg);

        let Some(tree) = &self.tree else {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "No SVG diagram loaded.",
                egui::FontId::proportional(14.0),
                egui::Color32::GRAY,
            );
            return Vec::new();
        };

        let svg_size = tree.size();
        let base_w = svg_size.width().max(1.0);
        let base_h = svg_size.height().max(1.0);

        if self.needs_fit || response.double_clicked() {
            let zx = (rect.width() * 0.90) / base_w;
            let zy = (rect.height() * 0.90) / base_h;
            self.zoom = zx.min(zy).clamp(0.1, 16.0);
            self.pan_px = egui::Vec2::ZERO;
            self.needs_fit = false;
        }

        if response.dragged() {
            self.pan_px += response.drag_delta();
        }
        if response.hovered() {
            let scroll = ui.input(|i| i.raw_scroll_delta.y);
            if scroll.abs() > 0.0 {
                let factor = (1.0 + scroll * 0.002).clamp(0.5, 2.0);
                let next_zoom = (self.zoom * factor).clamp(0.1, 16.0);
                if let Some(pointer) = response.hover_pos() {
                    let from_center = pointer - rect.center() - self.pan_px;
                    self.pan_px -= from_center * (next_zoom / self.zoom - 1.0);
                }
                self.zoom = next_zoom;
            }
        }

        // Quantized HiDPI rasterization tier (1x, 2x, 4x) to avoid per-frame re-rasterization.
        let ppp = ui.ctx().pixels_per_point();
        let desired_scale = self.zoom * ppp;
        let tier = if desired_scale <= 1.25 {
            1.0
        } else if desired_scale <= 2.5 {
            2.0
        } else {
            4.0
        };

        if self.texture.is_none() || (self.cached_zoom_tier - tier).abs() > 0.01 {
            let max_dim = 4096.0_f32;
            let clamped_scale = tier.min(max_dim / base_w).min(max_dim / base_h);
            let w = (base_w * clamped_scale).ceil().clamp(1.0, max_dim) as u32;
            let h = (base_h * clamped_scale).ceil().clamp(1.0, max_dim) as u32;

            if let Some(mut pixmap) = tiny_skia::Pixmap::new(w, h) {
                let xform = tiny_skia::Transform::from_scale(
                    w as f32 / base_w,
                    h as f32 / base_h,
                );
                resvg::render(tree, xform, &mut pixmap.as_mut());
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [w as usize, h as usize],
                    pixmap.data(),
                );
                self.texture = Some(ui.ctx().load_texture(
                    "harness_svg_diagram",
                    image,
                    egui::TextureOptions::LINEAR,
                ));
                self.cached_zoom_tier = tier;
            }
        }

        if let Some(tex) = &self.texture {
            let display_size = egui::vec2(base_w * self.zoom, base_h * self.zoom);
            let center = rect.center() + self.pan_px;
            let img_rect = egui::Rect::from_center_size(center, display_size);
            let clipped_painter = ui.painter().with_clip_rect(rect);
            clipped_painter.image(
                tex.id(),
                img_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }

        Vec::new()
    }
}
