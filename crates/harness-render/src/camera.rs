//! 3D orbital camera and 2D orthographic PCB/SVG camera using `nalgebra`.

use nalgebra::{Matrix4, Point2, Point3, Vector3};

use crate::cad::Aabb3;
use crate::pcb::Aabb2;

/// Standard CAD camera presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraPreset {
    Isometric,
    Top,
    Front,
    Right,
}

/// Smooth orbital 3D camera with perspective/orthographic projection and Z-up toggle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OrbitCamera {
    pub target: Point3<f32>,
    pub yaw: f32,
    pub pitch: f32,
    pub distance: f32,
    pub fov_y_rad: f32,
    pub orthographic: bool,
    pub z_up: bool,
    pub near: f32,
    pub far: f32,
}

impl Default for OrbitCamera {
    fn default() -> Self {
        Self {
            target: Point3::origin(),
            yaw: std::f32::consts::FRAC_PI_4,
            pitch: 0.55,
            distance: 5.0,
            fov_y_rad: 45.0_f32.to_radians(),
            orthographic: false,
            z_up: false,
            near: 0.01,
            far: 1000.0,
        }
    }
}

impl OrbitCamera {
    /// Adjusts camera target, distance, and clip planes to frame `bounds`.
    pub fn fit_to_bounds(&mut self, bounds: &Aabb3) {
        self.target = bounds.center();
        let diag = bounds.diagonal().max(1e-3);
        let half_fov = (self.fov_y_rad * 0.5).max(0.1);
        self.distance = (diag * 0.72) / half_fov.tan();
        self.near = (diag * 0.002).max(1e-4);
        self.far = (diag * 40.0).max(100.0);
    }

    /// Snaps yaw/pitch to a standard engineering preset and fits `bounds`.
    pub fn set_preset(&mut self, preset: CameraPreset, bounds: &Aabb3) {
        match preset {
            CameraPreset::Isometric => {
                self.yaw = std::f32::consts::FRAC_PI_4;
                self.pitch = 0.55;
            }
            CameraPreset::Top => {
                self.yaw = 0.0;
                self.pitch = 1.54;
            }
            CameraPreset::Front => {
                self.yaw = 0.0;
                self.pitch = 0.0;
            }
            CameraPreset::Right => {
                self.yaw = std::f32::consts::FRAC_PI_2;
                self.pitch = 0.0;
            }
        }
        self.fit_to_bounds(bounds);
    }

    /// Orbits the camera by pixel deltas.
    pub fn orbit(&mut self, delta_yaw: f32, delta_pitch: f32) {
        self.yaw += delta_yaw;
        let limit = std::f32::consts::FRAC_PI_2 - 0.02;
        self.pitch = (self.pitch + delta_pitch).clamp(-limit, limit);
    }

    /// Pans the camera target in the screen plane.
    pub fn pan(&mut self, dx_ndc: f32, dy_ndc: f32) {
        let eye = self.eye_position();
        let forward = (self.target - eye).normalize();
        let world_up = self.world_up();
        let right = forward.cross(&world_up).normalize();
        let up = right.cross(&forward).normalize();
        let scale = self.distance * (self.fov_y_rad * 0.5).tan() * 2.0;
        self.target += (-right * dx_ndc + up * dy_ndc) * scale;
    }

    /// Zooms by a multiplicative factor (`< 1.0` zooms in, `> 1.0` zooms out).
    pub fn zoom(&mut self, factor: f32) {
        self.distance = (self.distance * factor).clamp(1e-3, 100_000.0);
    }

    #[must_use]
    pub fn world_up(&self) -> Vector3<f32> {
        if self.z_up {
            Vector3::z()
        } else {
            Vector3::y()
        }
    }

    #[must_use]
    pub fn eye_position(&self) -> Point3<f32> {
        let cp = self.pitch.cos();
        let sp = self.pitch.sin();
        let cy = self.yaw.cos();
        let sy = self.yaw.sin();

        let offset = if self.z_up {
            Vector3::new(cp * cy, cp * sy, sp) * self.distance
        } else {
            Vector3::new(cp * sy, sp, cp * cy) * self.distance
        };
        self.target + offset
    }

    #[must_use]
    pub fn view_matrix(&self) -> Matrix4<f32> {
        Matrix4::look_at_rh(&self.eye_position(), &self.target, &self.world_up())
    }

    #[must_use]
    pub fn projection_matrix(&self, aspect: f32) -> Matrix4<f32> {
        let safe_aspect = aspect.max(1e-3);
        // Remap OpenGL NDC z in [-1, 1] to wgpu NDC z in [0, 1].
        let gl_to_wgpu = Matrix4::new(
            1.0, 0.0, 0.0, 0.0, //
            0.0, 1.0, 0.0, 0.0, //
            0.0, 0.0, 0.5, 0.5, //
            0.0, 0.0, 0.0, 1.0,
        );

        let proj = if self.orthographic {
            let half_h = self.distance * (self.fov_y_rad * 0.5).tan();
            let half_w = half_h * safe_aspect;
            Matrix4::new_orthographic(-half_w, half_w, -half_h, half_h, self.near, self.far)
        } else {
            Matrix4::new_perspective(safe_aspect, self.fov_y_rad, self.near, self.far)
        };
        gl_to_wgpu * proj
    }

    #[must_use]
    pub fn view_projection(&self, aspect: f32) -> Matrix4<f32> {
        self.projection_matrix(aspect) * self.view_matrix()
    }
}

/// 2D orthographic pan/zoom camera in board millimeters (KiCad Y-down).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OrthoCamera2D {
    pub center_mm: Point2<f32>,
    pub zoom_px_per_mm: f32,
}

impl Default for OrthoCamera2D {
    fn default() -> Self {
        Self {
            center_mm: Point2::origin(),
            zoom_px_per_mm: 8.0,
        }
    }
}

impl OrthoCamera2D {
    /// Fits the camera to frame `bounds` within `viewport_px = (width, height)`.
    pub fn fit_to_bounds(&mut self, bounds: &Aabb2, viewport_px: [f32; 2]) {
        self.center_mm = bounds.center();
        let ext = bounds.extents();
        let w_mm = ext.x.max(1.0);
        let h_mm = ext.y.max(1.0);
        let vw = (viewport_px[0] * 0.88).max(16.0);
        let vh = (viewport_px[1] * 0.88).max(16.0);
        self.zoom_px_per_mm = (vw / w_mm).min(vh / h_mm).clamp(0.05, 500.0);
    }

    /// Computes orthographic projection matrix mapping board mm (Y-down) to wgpu NDC (Y-up).
    #[must_use]
    pub fn ortho_matrix(&self, viewport_px: [f32; 2]) -> Matrix4<f32> {
        let half_w_mm = (viewport_px[0].max(1.0) * 0.5) / self.zoom_px_per_mm.max(1e-4);
        let half_h_mm = (viewport_px[1].max(1.0) * 0.5) / self.zoom_px_per_mm.max(1e-4);

        let left = self.center_mm.x - half_w_mm;
        let right = self.center_mm.x + half_w_mm;
        // KiCad Y increases downward; invert top/bottom so +Y goes down on screen.
        let top = self.center_mm.y - half_h_mm;
        let bottom = self.center_mm.y + half_h_mm;

        let sx = 2.0 / (right - left);
        let sy = 2.0 / (top - bottom);
        let tx = -(right + left) / (right - left);
        let ty = -(top + bottom) / (top - bottom);

        Matrix4::new(
            sx, 0.0, 0.0, tx, //
            0.0, sy, 0.0, ty, //
            0.0, 0.0, 1.0, 0.0, //
            0.0, 0.0, 0.0, 1.0,
        )
    }

    /// Converts screen offset relative to viewport center (in points/pixels) to world mm.
    #[must_use]
    pub fn screen_to_world(&self, rel_px: [f32; 2]) -> Point2<f32> {
        let inv = 1.0 / self.zoom_px_per_mm.max(1e-4);
        Point2::new(self.center_mm.x + rel_px[0] * inv, self.center_mm.y + rel_px[1] * inv)
    }

    /// Converts world mm to screen offset relative to viewport center.
    #[must_use]
    pub fn world_to_screen(&self, world_mm: Point2<f32>) -> [f32; 2] {
        [
            (world_mm.x - self.center_mm.x) * self.zoom_px_per_mm,
            (world_mm.y - self.center_mm.y) * self.zoom_px_per_mm,
        ]
    }
}
