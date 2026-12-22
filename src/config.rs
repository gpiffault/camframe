use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FramingMode {
    Single,
    Group,
}

impl Default for FramingMode {
    fn default() -> Self {
        Self::Single
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewMode {
    Output,
    WideOverlay,
}

impl Default for PreviewMode {
    fn default() -> Self {
        Self::Output
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FramingBackend {
    Software,
    HardwareUvc,
}

impl Default for FramingBackend {
    fn default() -> Self {
        Self::Software
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub output_width: u32,
    pub output_height: u32,
    pub auto_framing: bool,
    pub framing_backend: FramingBackend,
    pub framing_mode: FramingMode,
    pub framing_tightness: f32,
    pub max_zoom: f32,
    pub tracking_speed: f32,
    pub deadzone: f32,
    pub reframe_delay_secs: f32,
    pub headroom: f32,
    pub confidence_threshold: f32,
    pub face_lost_timeout_secs: f32,
    pub mirror_output: bool,
    pub preview_mode: PreviewMode,
    pub start_minimized: bool,
    pub manual_zoom: f32,
    pub manual_pan: f32,
    pub manual_tilt: f32,
    pub auto_focus: bool,
    pub manual_focus: i32,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            input_device: None,
            output_device: None,
            output_width: 1280,
            output_height: 720,
            auto_framing: true,
            framing_backend: FramingBackend::Software,
            framing_mode: FramingMode::Single,
            framing_tightness: 0.30,
            max_zoom: 2.2,
            tracking_speed: 0.40,
            deadzone: 0.04,
            reframe_delay_secs: 0.0,
            headroom: 0.38,
            confidence_threshold: 0.70,
            face_lost_timeout_secs: 2.5,
            mirror_output: false,
            preview_mode: PreviewMode::Output,
            start_minimized: false,
            manual_zoom: 1.0,
            manual_pan: 0.0,
            manual_tilt: 0.0,
            auto_focus: true,
            manual_focus: 25,
        }
    }
}

impl AppConfig {
    pub fn config_path() -> Option<PathBuf> {
        dirs::config_dir().map(|dir| dir.join("camframe").join("config.toml"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        let Ok(content) = fs::read_to_string(&path) else {
            return Self::default();
        };
        toml::from_str::<Self>(&content)
            .unwrap_or_default()
            .sanitized()
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let Some(path) = Self::config_path() else {
            anyhow::bail!("Could not determine user config directory");
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let serialized = toml::to_string_pretty(self)?;
        fs::write(&path, serialized)?;
        Ok(())
    }

    pub fn sanitized(mut self) -> Self {
        self.framing_tightness = self.framing_tightness.clamp(0.18, 0.60);
        self.max_zoom = self.max_zoom.clamp(1.2, 3.0);
        self.tracking_speed = self.tracking_speed.clamp(0.1, 1.0);
        self.deadzone = self.deadzone.clamp(0.0, 0.40);
        self.reframe_delay_secs = self.reframe_delay_secs.clamp(0.0, 5.0);
        self.headroom = self.headroom.clamp(0.25, 0.50);
        self.confidence_threshold = self.confidence_threshold.clamp(0.30, 0.95);
        self.face_lost_timeout_secs = self.face_lost_timeout_secs.clamp(0.5, 10.0);
        self.manual_zoom = self.manual_zoom.clamp(1.0, 3.0);
        self.manual_pan = self.manual_pan.clamp(-1.0, 1.0);
        self.manual_tilt = self.manual_tilt.clamp(-1.0, 1.0);
        self.manual_focus = self.manual_focus.clamp(0, 65535);
        if !matches!(
            (self.output_width, self.output_height),
            (1280, 720) | (1920, 1080)
        ) {
            self.output_width = 1280;
            self.output_height = 720;
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.output_width, 1280);
        assert_eq!(cfg.output_height, 720);
        assert!(cfg.auto_framing);
        assert_eq!(cfg.framing_backend, FramingBackend::Software);
        assert_eq!(cfg.framing_mode, FramingMode::Single);
        assert_eq!(cfg.preview_mode, PreviewMode::Output);
        assert!(!cfg.mirror_output);
        assert!(!cfg.start_minimized);
        assert_eq!(cfg.manual_zoom, 1.0);
        assert_eq!(cfg.manual_pan, 0.0);
        assert_eq!(cfg.manual_tilt, 0.0);
        assert!(cfg.auto_focus);
        assert_eq!(cfg.manual_focus, 25);
        assert_eq!(cfg.reframe_delay_secs, 0.0);
        assert_eq!(cfg.clone(), cfg.sanitized());
    }

    #[test]
    fn toml_round_trip() {
        let cfg = AppConfig {
            input_device: Some("/dev/video0".to_string()),
            output_device: Some("/dev/video10".to_string()),
            output_width: 1920,
            output_height: 1080,
            auto_framing: false,
            framing_backend: FramingBackend::HardwareUvc,
            framing_mode: FramingMode::Group,
            framing_tightness: 0.35,
            max_zoom: 2.5,
            tracking_speed: 0.65,
            deadzone: 0.06,
            reframe_delay_secs: 2.0,
            headroom: 0.33,
            confidence_threshold: 0.75,
            face_lost_timeout_secs: 3.0,
            mirror_output: true,
            preview_mode: PreviewMode::WideOverlay,
            start_minimized: true,
            manual_zoom: 1.75,
            manual_pan: -0.4,
            manual_tilt: 0.25,
            auto_focus: false,
            manual_focus: 42,
        };
        let encoded = toml::to_string_pretty(&cfg).expect("serialize toml");
        let decoded: AppConfig = toml::from_str(&encoded).expect("deserialize toml");
        assert_eq!(cfg, decoded);
    }

    #[test]
    fn sanitize_clamps_out_of_range_values() {
        let cfg = AppConfig {
            output_width: 999,
            output_height: 555,
            framing_tightness: 5.0,
            max_zoom: 0.1,
            tracking_speed: 2.0,
            deadzone: -1.0,
            reframe_delay_secs: 9.0,
            headroom: 0.9,
            manual_zoom: 9.0,
            manual_pan: -3.0,
            manual_tilt: 2.5,
            manual_focus: 99999,
            ..Default::default()
        }
        .sanitized();
        assert_eq!(cfg.output_width, 1280);
        assert_eq!(cfg.output_height, 720);
        assert_eq!(cfg.framing_tightness, 0.60);
        assert_eq!(cfg.max_zoom, 1.2);
        assert_eq!(cfg.tracking_speed, 1.0);
        assert_eq!(cfg.deadzone, 0.0);
        assert_eq!(cfg.reframe_delay_secs, 5.0);
        assert_eq!(cfg.headroom, 0.50);
        assert_eq!(cfg.manual_zoom, 3.0);
        assert_eq!(cfg.manual_pan, -1.0);
        assert_eq!(cfg.manual_tilt, 1.0);
        assert_eq!(cfg.manual_focus, 65535);
    }
}
