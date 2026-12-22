use crate::config::{AppConfig, FramingMode};
use crate::detector::FaceBox;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CropRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Default for CropRect {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        }
    }
}

impl CropRect {
    #[cfg(test)]
    pub fn zoom(&self) -> f32 {
        (1.0 / self.w.max(1e-4)).max(1.0)
    }
}

pub fn crop_to_manual_params(crop: CropRect) -> (f32, f32, f32) {
    let zoom = (1.0 / crop.w.max(1e-4)).clamp(1.0, 3.0);
    let half_travel = (1.0 - 1.0 / zoom) * 0.5;
    if half_travel > 1e-4 {
        let pan = ((crop.x + crop.w * 0.5 - 0.5) / half_travel).clamp(-1.0, 1.0);
        let tilt = ((crop.y + crop.h * 0.5 - 0.5) / half_travel).clamp(-1.0, 1.0);
        (zoom, pan, tilt)
    } else {
        (zoom, 0.0, 0.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HwPtzRange {
    pub min: i64,
    pub max: i64,
    pub step: i64,
    pub default: i64,
}

impl HwPtzRange {
    pub fn quantize(&self, val: i64) -> i64 {
        let clamped = val.clamp(self.min, self.max);
        let step = self.step.max(1);
        let k = ((clamped - self.min) as f64 / step as f64).round() as i64;
        (self.min + k * step).clamp(self.min, self.max)
    }

    pub fn to_norm(&self, val: i64) -> f32 {
        let span = (self.max - self.min) as f32;
        if span <= 0.0 {
            0.0
        } else {
            (((val.clamp(self.min, self.max) - self.min) as f32) / span) * 2.0 - 1.0
        }
    }

    pub fn from_norm(&self, norm: f32) -> i64 {
        let t = ((norm.clamp(-1.0, 1.0) + 1.0) * 0.5) as f64;
        let raw = self.min as f64 + t * (self.max - self.min) as f64;
        self.quantize(raw.round() as i64)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HwPtzValues {
    pub zoom: i64,
    pub pan: i64,
    pub tilt: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HwPtzCaps {
    pub zoom: HwPtzRange,
    pub pan: HwPtzRange,
    pub tilt: HwPtzRange,
}

impl HwPtzCaps {
    pub fn neutral(&self) -> HwPtzValues {
        HwPtzValues {
            zoom: self.zoom.default.clamp(self.zoom.min, self.zoom.max),
            pan: self.pan.default.clamp(self.pan.min, self.pan.max),
            tilt: self.tilt.default.clamp(self.tilt.min, self.tilt.max),
        }
    }

    pub fn crop_to_uvc(&self, crop: CropRect) -> HwPtzValues {
        let (zoom_f, pan_norm, tilt_norm) = crop_to_manual_params(crop);
        let base = self.zoom.min.max(1) as f32;
        let zoom_raw = self.zoom.quantize((base * zoom_f).round() as i64);
        if zoom_raw <= self.zoom.min {
            return HwPtzValues {
                zoom: zoom_raw,
                pan: self.pan.default.clamp(self.pan.min, self.pan.max),
                tilt: self.tilt.default.clamp(self.tilt.min, self.tilt.max),
            };
        }
        // UVC convention: +pan = right (+pan_norm), +tilt = UP (-y = -tilt_norm).
        let pan_raw = self.pan.from_norm(pan_norm);
        let tilt_raw = self.tilt.from_norm(-tilt_norm);
        HwPtzValues {
            zoom: zoom_raw,
            pan: pan_raw,
            tilt: tilt_raw,
        }
    }

    pub fn uvc_to_crop(&self, vals: HwPtzValues) -> CropRect {
        let base = self.zoom.min.max(1) as f32;
        let zoom = (vals.zoom.max(self.zoom.min) as f32 / base).max(1.0);
        let w = (1.0 / zoom).clamp(0.05, 1.0);
        let h = w;
        let half_travel = (1.0 - w) * 0.5;
        let pan_norm = self.pan.to_norm(vals.pan);
        let tilt_norm = -self.tilt.to_norm(vals.tilt);
        let cx = 0.5 + pan_norm * half_travel;
        let cy = 0.5 + tilt_norm * half_travel;
        CropRect {
            x: (cx - w * 0.5).clamp(0.0, 1.0 - w),
            y: (cy - h * 0.5).clamp(0.0, 1.0 - h),
            w,
            h,
        }
    }
}

pub fn map_face_to_sensor(face: FaceBox, hw_crop: CropRect) -> FaceBox {
    FaceBox {
        x1: (hw_crop.x + face.x1 * hw_crop.w).clamp(0.0, 1.0),
        y1: (hw_crop.y + face.y1 * hw_crop.h).clamp(0.0, 1.0),
        x2: (hw_crop.x + face.x2 * hw_crop.w).clamp(0.0, 1.0),
        y2: (hw_crop.y + face.y2 * hw_crop.h).clamp(0.0, 1.0),
        score: face.score,
    }
}

pub struct AutoFramer {
    cx: f32,
    cy: f32,
    zoom: f32,
    target_cx: f32,
    target_cy: f32,
    target_zoom: f32,
    time_since_face: f32,
    outside_deadzone_secs: f32,
    instant: bool,
    force_reframe: bool,
    has_initial_frame: bool,
}

impl Default for AutoFramer {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoFramer {
    pub fn new() -> Self {
        Self {
            cx: 0.5,
            cy: 0.5,
            zoom: 1.0,
            target_cx: 0.5,
            target_cy: 0.5,
            target_zoom: 1.0,
            time_since_face: 0.0,
            outside_deadzone_secs: 0.0,
            instant: false,
            force_reframe: false,
            has_initial_frame: false,
        }
    }

    pub fn set_instant(&mut self, instant: bool) {
        self.instant = instant;
    }

    pub fn request_reframe_now(&mut self) {
        self.force_reframe = true;
        self.outside_deadzone_secs = 0.0;
    }

    pub fn current_zoom(&self) -> f32 {
        self.zoom
    }

    pub fn update(&mut self, faces: &[FaceBox], dt: f32, cfg: &AppConfig) -> CropRect {
        let dt = dt.clamp(0.001, 0.1);

        if !cfg.auto_framing {
            let z = cfg.manual_zoom.clamp(1.0, 3.0);
            let half_travel = (1.0 - 1.0 / z) * 0.5;
            self.target_zoom = z;
            self.target_cx = 0.5 + cfg.manual_pan.clamp(-1.0, 1.0) * half_travel;
            self.target_cy = 0.5 + cfg.manual_tilt.clamp(-1.0, 1.0) * half_travel;
            self.time_since_face = 0.0;
            self.outside_deadzone_secs = 0.0;
            self.force_reframe = false;
            self.has_initial_frame = false;

            if self.instant {
                self.cx = self.target_cx;
                self.cy = self.target_cy;
                self.zoom = self.target_zoom.clamp(1.0, 3.0);
            } else {
                let alpha = 1.0 - (-10.0 * dt).exp();
                self.cx += (self.target_cx - self.cx) * alpha;
                self.cy += (self.target_cy - self.cy) * alpha;
                self.zoom += (self.target_zoom - self.zoom) * alpha;
                self.zoom = self.zoom.clamp(1.0, 3.0);
            }
            return self.current_crop();
        } else if !faces.is_empty() {
            self.time_since_face = 0.0;

            let (bx1, by1, bx2, by2) = match cfg.framing_mode {
                FramingMode::Single => {
                    let chosen = faces
                        .iter()
                        .max_by(|a, b| {
                            let score_a = self.single_face_priority(a);
                            let score_b = self.single_face_priority(b);
                            score_a
                                .partial_cmp(&score_b)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                        .expect("faces is non-empty");
                    (chosen.x1, chosen.y1, chosen.x2, chosen.y2)
                }
                FramingMode::Group => {
                    let mut x1 = f32::MAX;
                    let mut y1 = f32::MAX;
                    let mut x2 = f32::MIN;
                    let mut y2 = f32::MIN;
                    for f in faces {
                        x1 = x1.min(f.x1);
                        y1 = y1.min(f.y1);
                        x2 = x2.max(f.x2);
                        y2 = y2.max(f.y2);
                    }
                    (x1, y1, x2, y2)
                }
            };

            let bw = (bx2 - bx1).max(0.01);
            let bh = (by2 - by1).max(0.01);

            let desired_zoom = match cfg.framing_mode {
                FramingMode::Single => (cfg.framing_tightness / bh).clamp(1.0, cfg.max_zoom),
                FramingMode::Group => {
                    let zoom_from_h = cfg.framing_tightness / bh;
                    // Leave horizontal breathing room around group edges.
                    let zoom_from_w = 0.72 / (bw * 1.25).max(0.01);
                    // For multiple faces, also avoid cropping too tightly vertically.
                    let zoom_from_group_h = if faces.len() > 1 {
                        0.68 / (bh * 1.15).max(0.01)
                    } else {
                        zoom_from_h
                    };
                    zoom_from_h
                        .min(zoom_from_w)
                        .min(zoom_from_group_h)
                        .clamp(1.0, cfg.max_zoom)
                }
            };

            let desired_cx = ((bx1 + bx2) * 0.5).clamp(0.0, 1.0);
            let desired_cy =
                ((by1 + by2) * 0.5 + (0.5 - cfg.headroom) / desired_zoom).clamp(0.0, 1.0);

            let deadzone_xy = cfg.deadzone / self.zoom.max(1.0);
            let deadzone_zoom = cfg.deadzone * 1.5;

            let exceed_x = (desired_cx - self.target_cx).abs() > deadzone_xy;
            let exceed_y = (desired_cy - self.target_cy).abs() > deadzone_xy;
            let exceed_zoom = (desired_zoom - self.target_zoom).abs() > deadzone_zoom;

            if self.force_reframe || !self.has_initial_frame {
                self.has_initial_frame = true;
                self.force_reframe = false;
                self.outside_deadzone_secs = 0.0;
                self.target_cx = desired_cx;
                self.target_cy = desired_cy;
                self.target_zoom = desired_zoom;
            } else if cfg.reframe_delay_secs <= 0.0 {
                self.outside_deadzone_secs = 0.0;
                if exceed_x {
                    self.target_cx = desired_cx;
                }
                if exceed_y {
                    self.target_cy = desired_cy;
                }
                if exceed_zoom {
                    self.target_zoom = desired_zoom;
                }
            } else if exceed_x || exceed_y || exceed_zoom {
                self.outside_deadzone_secs += dt;
                if self.outside_deadzone_secs >= cfg.reframe_delay_secs {
                    self.target_cx = desired_cx;
                    self.target_cy = desired_cy;
                    self.target_zoom = desired_zoom;
                    self.outside_deadzone_secs = 0.0;
                }
            } else {
                self.outside_deadzone_secs = 0.0;
            }
        } else {
            self.outside_deadzone_secs = 0.0;
            if self.force_reframe {
                self.force_reframe = false;
                self.target_cx = 0.5;
                self.target_cy = 0.5;
                self.target_zoom = 1.0;
            }
            self.time_since_face += dt;
            if self.time_since_face > cfg.face_lost_timeout_secs {
                self.target_cx = 0.5;
                self.target_cy = 0.5;
                self.target_zoom = 1.0;
            }
        }

        if self.instant {
            self.cx = self.target_cx;
            self.cy = self.target_cy;
            self.zoom = self.target_zoom.clamp(1.0, cfg.max_zoom.max(1.0));
        } else {
            // Framerate-independent exponential smoothing.
            let lambda = 1.2 + cfg.tracking_speed.clamp(0.1, 1.0) * 6.8;
            let alpha_pan = 1.0 - (-lambda * dt).exp();
            let alpha_zoom = 1.0 - (-(lambda * 0.7) * dt).exp();

            self.cx += (self.target_cx - self.cx) * alpha_pan;
            self.cy += (self.target_cy - self.cy) * alpha_pan;
            self.zoom += (self.target_zoom - self.zoom) * alpha_zoom;
            self.zoom = self.zoom.clamp(1.0, cfg.max_zoom.max(1.0));
        }

        self.current_crop()
    }

    pub fn current_crop(&self) -> CropRect {
        let zoom = self.zoom.max(1.0);
        let w = (1.0 / zoom).clamp(0.05, 1.0);
        let h = w;
        let x = (self.cx - w * 0.5).clamp(0.0, 1.0 - w);
        let y = (self.cy - h * 0.5).clamp(0.0, 1.0 - h);
        CropRect { x, y, w, h }
    }

    fn single_face_priority(&self, f: &FaceBox) -> f32 {
        let area = ((f.x2 - f.x1).max(0.0) * (f.y2 - f.y1).max(0.0)).max(0.0);
        let fcx = (f.x1 + f.x2) * 0.5;
        let fcy = (f.y1 + f.y2) * 0.5;
        let dist = ((fcx - self.cx).powi(2) + (fcy - self.cy).powi(2)).sqrt();
        // Slight bias toward face nearest current center prevents flicker between similar faces.
        area * (1.15 - 0.30 * dist.min(1.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face(x1: f32, y1: f32, x2: f32, y2: f32) -> FaceBox {
        FaceBox {
            x1,
            y1,
            x2,
            y2,
            score: 0.95,
        }
    }

    #[test]
    fn single_face_centers_and_zooms() {
        let mut framer = AutoFramer::new();
        let cfg = AppConfig {
            auto_framing: true,
            framing_mode: FramingMode::Single,
            framing_tightness: 0.30,
            max_zoom: 2.5,
            tracking_speed: 1.0,
            deadzone: 0.0,
            headroom: 0.50,
            ..Default::default()
        };
        let f = face(0.65, 0.40, 0.80, 0.55); // height = 0.15 => desired zoom = 2.0
        let mut crop = CropRect::default();
        for _ in 0..120 {
            crop = framer.update(&[f], 0.033, &cfg);
        }
        assert!((crop.zoom() - 2.0).abs() < 0.05, "zoom={}", crop.zoom());
        let center_x = crop.x + crop.w * 0.5;
        let center_y = crop.y + crop.h * 0.5;
        assert!((center_x - 0.725).abs() < 0.02, "cx={center_x}");
        assert!((center_y - 0.475).abs() < 0.02, "cy={center_y}");
        assert!(crop.x >= 0.0 && crop.x + crop.w <= 1.0001);
        assert!(crop.y >= 0.0 && crop.y + crop.h <= 1.0001);
    }

    #[test]
    fn headroom_shifts_face_upward_in_viewport() {
        let mut framer = AutoFramer::new();
        let cfg = AppConfig {
            headroom: 0.35,
            framing_tightness: 0.30,
            max_zoom: 2.5,
            tracking_speed: 1.0,
            deadzone: 0.0,
            ..Default::default()
        };
        let f = face(0.425, 0.425, 0.575, 0.575); // center (0.5, 0.5), height 0.15 -> zoom 2.0
        let mut crop = CropRect::default();
        for _ in 0..120 {
            crop = framer.update(&[f], 0.033, &cfg);
        }
        let face_rel_y = (0.5 - crop.y) / crop.h;
        assert!(
            (face_rel_y - 0.35).abs() < 0.03,
            "expected face_rel_y ~ 0.35, got {face_rel_y}"
        );
    }

    #[test]
    fn group_mode_frames_all_faces() {
        let mut framer = AutoFramer::new();
        let cfg = AppConfig {
            framing_mode: FramingMode::Group,
            framing_tightness: 0.30,
            max_zoom: 2.5,
            tracking_speed: 1.0,
            deadzone: 0.0,
            headroom: 0.45,
            ..Default::default()
        };
        let faces = [
            face(0.15, 0.40, 0.25, 0.55),
            face(0.75, 0.40, 0.85, 0.55),
        ];
        let mut crop = CropRect::default();
        for _ in 0..120 {
            crop = framer.update(&faces, 0.033, &cfg);
        }
        assert!(crop.x <= 0.15, "left face cropped: crop={crop:?}");
        assert!(crop.x + crop.w >= 0.85, "right face cropped: crop={crop:?}");
    }

    #[test]
    fn reframe_delay_ignores_brief_excursion_and_triggers_after_sustained_excursion() {
        let mut framer = AutoFramer::new();
        let cfg = AppConfig {
            deadzone: 0.05,
            reframe_delay_secs: 2.0,
            tracking_speed: 1.0,
            framing_tightness: 0.30,
            max_zoom: 2.5,
            headroom: 0.50,
            ..Default::default()
        };
        let f_center = face(0.425, 0.425, 0.575, 0.575); // height 0.15 -> zoom 2.0, center (0.5, 0.5)
        // Hold long enough to pass the initial 2.0s delay and settle.
        for _ in 0..180 {
            framer.update(&[f_center], 0.05, &cfg);
        }
        let settled = framer.current_crop();
        assert!((settled.zoom() - 2.0).abs() < 0.05, "zoom={}", settled.zoom());

        // Brief excursion (1.0s < 2.0s delay) far outside deadzone.
        let f_right = face(0.75, 0.425, 0.90, 0.575);
        for _ in 0..20 {
            framer.update(&[f_right], 0.05, &cfg);
        }
        let after_brief = framer.current_crop();
        assert!((settled.x - after_brief.x).abs() < 1e-3, "moved prematurely");

        // Return inside deadzone -> resets delay timer.
        framer.update(&[f_center], 0.05, &cfg);

        // Sustained excursion: should still not move after 1.5s.
        for _ in 0..30 {
            framer.update(&[f_right], 0.05, &cfg);
        }
        let after_1_5s = framer.current_crop();
        assert!((settled.x - after_1_5s.x).abs() < 1e-3, "moved before 2s delay");

        // Continue past 2.0s delay and let smoothing converge.
        let mut final_crop = after_1_5s;
        for _ in 0..90 {
            final_crop = framer.update(&[f_right], 0.05, &cfg);
        }
        assert!(final_crop.x > settled.x + 0.15, "did not reframe after delay: settled={settled:?} final={final_crop:?}");
    }

    #[test]
    fn deadzone_suppresses_small_jitter() {
        let mut framer = AutoFramer::new();
        let cfg = AppConfig {
            deadzone: 0.06,
            tracking_speed: 1.0,
            framing_tightness: 0.30,
            max_zoom: 2.0,
            headroom: 0.50,
            ..Default::default()
        };
        let f1 = face(0.425, 0.425, 0.575, 0.575);
        for _ in 0..120 {
            framer.update(&[f1], 0.033, &cfg);
        }
        let before = framer.current_crop();
        let f2 = face(0.435, 0.430, 0.585, 0.580); // shifted by 0.01 < deadzone/zoom (0.03)
        let after = framer.update(&[f2], 0.033, &cfg);
        assert!((before.x - after.x).abs() < 1e-4);
        assert!((before.y - after.y).abs() < 1e-4);
    }

    #[test]
    fn face_lost_timeout_returns_to_wide_view() {
        let mut framer = AutoFramer::new();
        let cfg = AppConfig {
            face_lost_timeout_secs: 1.0,
            tracking_speed: 1.0,
            deadzone: 0.0,
            framing_tightness: 0.30,
            max_zoom: 2.0,
            headroom: 0.50,
            ..Default::default()
        };
        let f = face(0.425, 0.425, 0.575, 0.575);
        for _ in 0..90 {
            framer.update(&[f], 0.033, &cfg);
        }
        assert!(framer.current_zoom() > 1.8);

        // Within timeout: stay zoomed in.
        for _ in 0..15 {
            framer.update(&[], 0.033, &cfg);
        }
        assert!(framer.current_zoom() > 1.8);

        // After timeout: ease back to 1.0x.
        for _ in 0..150 {
            framer.update(&[], 0.033, &cfg);
        }
        assert!((framer.current_zoom() - 1.0).abs() < 0.05);
    }

    #[test]
    fn manual_framing_applies_zoom_pan_tilt() {
        let mut framer = AutoFramer::new();
        let cfg = AppConfig {
            auto_framing: false,
            max_zoom: 1.5, // manual zoom must NOT be clamped by auto max_zoom
            manual_zoom: 2.5,
            manual_pan: 1.0,
            manual_tilt: -1.0,
            ..Default::default()
        };
        let mut crop = CropRect::default();
        for _ in 0..120 {
            crop = framer.update(&[], 0.033, &cfg);
        }
        assert!((crop.zoom() - 2.5).abs() < 0.02, "zoom={}", crop.zoom());
        assert!((crop.x + crop.w - 1.0).abs() < 0.01, "x={}, w={}", crop.x, crop.w);
        assert!(crop.y.abs() < 0.01, "y={}", crop.y);
    }

    #[test]
    fn crop_to_manual_params_round_trip() {
        let mut framer = AutoFramer::new();
        let cfg = AppConfig {
            auto_framing: false,
            manual_zoom: 2.0,
            manual_pan: -0.6,
            manual_tilt: 0.4,
            ..Default::default()
        };
        let mut crop = CropRect::default();
        for _ in 0..120 {
            crop = framer.update(&[], 0.033, &cfg);
        }
        let (z, p, t) = crop_to_manual_params(crop);
        assert!((z - 2.0).abs() < 0.02, "z={z}");
        assert!((p - (-0.6)).abs() < 0.02, "p={p}");
        assert!((t - 0.4).abs() < 0.02, "t={t}");
    }

    #[test]
    fn map_face_to_sensor_recovers_full_sensor_coords() {
        let hw_crop = CropRect {
            x: 0.25,
            y: 0.25,
            w: 0.5,
            h: 0.5,
        };
        let frame_face = FaceBox {
            x1: 0.2,
            y1: 0.4,
            x2: 0.6,
            y2: 0.8,
            score: 0.99,
        };
        let mapped = map_face_to_sensor(frame_face, hw_crop);
        assert!((mapped.x1 - 0.35).abs() < 1e-5);
        assert!((mapped.y1 - 0.45).abs() < 1e-5);
        assert!((mapped.x2 - 0.55).abs() < 1e-5);
        assert!((mapped.y2 - 0.65).abs() < 1e-5);
    }

    #[test]
    fn hw_ptz_caps_sign_quantization_and_round_trip() {
        let caps = HwPtzCaps {
            zoom: HwPtzRange {
                min: 100,
                max: 400,
                step: 1,
                default: 100,
            },
            pan: HwPtzRange {
                min: -72000,
                max: 72000,
                step: 3600,
                default: 0,
            },
            tilt: HwPtzRange {
                min: -72000,
                max: 72000,
                step: 3600,
                default: 0,
            },
        };

        // At 1.0x zoom, pan/tilt must stay neutral (0, 0).
        let wide = caps.crop_to_uvc(CropRect::default());
        assert_eq!(
            wide,
            HwPtzValues {
                zoom: 100,
                pan: 0,
                tilt: 0
            }
        );

        // Top-right corner at 2.0x zoom: +pan (right), +tilt (UP because y=0 is top).
        let top_right = CropRect {
            x: 0.5,
            y: 0.0,
            w: 0.5,
            h: 0.5,
        };
        let tr_uvc = caps.crop_to_uvc(top_right);
        assert_eq!(tr_uvc.zoom, 200);
        assert_eq!(tr_uvc.pan, 72000);
        assert_eq!(tr_uvc.tilt, 72000);
        let tr_back = caps.uvc_to_crop(tr_uvc);
        assert!((tr_back.x - 0.5).abs() < 1e-4);
        assert!(tr_back.y.abs() < 1e-4);
        assert!((tr_back.w - 0.5).abs() < 1e-4);

        // Bottom-left corner at 2.0x zoom: -pan (left), -tilt (DOWN).
        let bottom_left = CropRect {
            x: 0.0,
            y: 0.5,
            w: 0.5,
            h: 0.5,
        };
        let bl_uvc = caps.crop_to_uvc(bottom_left);
        assert_eq!(bl_uvc.zoom, 200);
        assert_eq!(bl_uvc.pan, -72000);
        assert_eq!(bl_uvc.tilt, -72000);

        // Quantization snaps pan/tilt to step=3600.
        let mid = CropRect {
            x: 0.31,
            y: 0.19,
            w: 0.5,
            h: 0.5,
        };
        let mid_uvc = caps.crop_to_uvc(mid);
        assert_eq!(mid_uvc.pan % 3600, 0);
        assert_eq!(mid_uvc.tilt % 3600, 0);
        let mid_back = caps.uvc_to_crop(mid_uvc);
        assert!((mid_back.x - mid.x).abs() < 0.03);
        assert!((mid_back.y - mid.y).abs() < 0.03);
    }

    #[test]
    fn first_face_reframes_immediately_ignoring_delay() {
        let mut framer = AutoFramer::new();
        framer.set_instant(true);
        let cfg = AppConfig {
            deadzone: 0.40,
            reframe_delay_secs: 5.0,
            framing_tightness: 0.30,
            max_zoom: 2.5,
            headroom: 0.50,
            ..Default::default()
        };
        // Startup frames before detector completes must keep initial trigger armed.
        for _ in 0..5 {
            let wide = framer.update(&[], 0.033, &cfg);
            assert!((wide.zoom() - 1.0).abs() < 1e-4);
        }
        let f = face(0.60, 0.425, 0.75, 0.575); // height 0.15 -> zoom 2.0, center (0.675, 0.5)
        let first = framer.update(&[f], 0.033, &cfg);
        assert!((first.zoom() - 2.0).abs() < 1e-4, "zoom={}", first.zoom());
        assert!((first.x + first.w * 0.5 - 0.675).abs() < 1e-4);
    }

    #[test]
    fn reframe_now_bypasses_deadzone_and_delay() {
        let mut framer = AutoFramer::new();
        let cfg = AppConfig {
            deadzone: 0.35,
            reframe_delay_secs: 4.0,
            tracking_speed: 1.0,
            framing_tightness: 0.30,
            max_zoom: 2.5,
            headroom: 0.50,
            ..Default::default()
        };
        // First face establishes the initial frame immediately.
        let f_center = face(0.425, 0.425, 0.575, 0.575); // height 0.15 -> zoom 2.0, center (0.5, 0.5)
        let mut settled = CropRect::default();
        for _ in 0..90 {
            settled = framer.update(&[f_center], 0.033, &cfg);
        }
        assert!((settled.zoom() - 2.0).abs() < 0.05);

        // Subsequent shift is suppressed by large deadzone & delay.
        let f_shifted = face(0.60, 0.425, 0.75, 0.575); // center (0.675, 0.5)
        let before = framer.update(&[f_shifted], 0.05, &cfg);
        assert!((before.x - settled.x).abs() < 0.01);

        // Reframe Now bypasses both deadzone and delay immediately.
        framer.request_reframe_now();
        let mut after = before;
        for _ in 0..90 {
            after = framer.update(&[f_shifted], 0.033, &cfg);
        }
        assert!((after.zoom() - 2.0).abs() < 0.05, "zoom={}", after.zoom());
        assert!((after.x + after.w * 0.5 - 0.675).abs() < 0.03);
    }

    #[test]
    fn instant_mode_snaps_without_animation() {
        let mut framer = AutoFramer::new();
        framer.set_instant(true);

        // Auto mode snaps on a single update.
        let auto_cfg = AppConfig {
            auto_framing: true,
            tracking_speed: 0.1,
            deadzone: 0.0,
            framing_tightness: 0.30,
            max_zoom: 2.5,
            headroom: 0.50,
            ..Default::default()
        };
        let f = face(0.65, 0.40, 0.80, 0.55); // height 0.15 -> zoom 2.0, center (0.725, 0.475)
        let crop = framer.update(&[f], 0.016, &auto_cfg);
        assert!((crop.zoom() - 2.0).abs() < 1e-4, "zoom={}", crop.zoom());
        assert!((crop.x + crop.w * 0.5 - 0.725).abs() < 1e-4);
        assert!((crop.y + crop.h * 0.5 - 0.475).abs() < 1e-4);

        // Manual mode snaps on a single update.
        let manual_cfg = AppConfig {
            auto_framing: false,
            manual_zoom: 2.5,
            manual_pan: -1.0,
            manual_tilt: 1.0,
            ..Default::default()
        };
        let mcrop = framer.update(&[], 0.016, &manual_cfg);
        assert!((mcrop.zoom() - 2.5).abs() < 1e-4, "zoom={}", mcrop.zoom());
        assert!(mcrop.x.abs() < 1e-4);
        assert!((mcrop.y + mcrop.h - 1.0).abs() < 1e-4);
    }

    #[test]
    fn disabling_auto_framing_eases_back_to_wide() {
        let mut framer = AutoFramer::new();
        let mut cfg = AppConfig {
            tracking_speed: 1.0,
            deadzone: 0.0,
            framing_tightness: 0.30,
            max_zoom: 2.0,
            ..Default::default()
        };
        let f = face(0.70, 0.40, 0.85, 0.55);
        for _ in 0..90 {
            framer.update(&[f], 0.033, &cfg);
        }
        assert!(framer.current_zoom() > 1.5);

        cfg.auto_framing = false;
        let mut crop = framer.current_crop();
        for _ in 0..150 {
            crop = framer.update(&[f], 0.033, &cfg);
        }
        assert!((crop.w - 1.0).abs() < 0.02);
        assert!(crop.x.abs() < 0.02);
        assert!(crop.y.abs() < 0.02);
    }
}
