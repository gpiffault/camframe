use crate::config::{AppConfig, FramingBackend, PreviewMode};
use crate::detector::{FaceBox, FaceDetector};
use crate::framer::{map_face_to_sensor, AutoFramer, CropRect, HwPtzCaps, HwPtzRange, HwPtzValues};
use crate::image_ops::{
    compute_roi_sharpness_rgb, crop_and_resize_rgb, decode_mjpg_to_rgb, decode_yuyv_to_rgb,
    draw_overlay_rgb, rgb_to_yuyv,
};
use anyhow::{anyhow, Context, Result};
use fast_image_resize::Resizer;
use std::fs;
use std::os::unix::io::RawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use v4l::buffer::Type;
use v4l::capability::Flags;
use v4l::control::{Control, Value};
use v4l::io::mmap::Stream;
use v4l::io::traits::CaptureStream;
use v4l::video::capture::Parameters;
use v4l::video::{Capture, Output};
use v4l::{Device, Format, FourCC};

const V4L2_CID_PAN_ABSOLUTE: u32 = 0x009a0908;
const V4L2_CID_TILT_ABSOLUTE: u32 = 0x009a0909;
const V4L2_CID_FOCUS_ABSOLUTE: u32 = 0x009a090a;
const V4L2_CID_FOCUS_AUTO: u32 = 0x009a090c;
const V4L2_CID_ZOOM_ABSOLUTE: u32 = 0x009a090d;

#[derive(Debug, Clone)]
pub struct VideoDeviceInfo {
    pub path: String,
    pub name: String,
    pub driver: String,
}

#[derive(Debug, Clone)]
pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct PipelineStatus {
    pub capturing: bool,
    pub streaming_output: bool,
    pub input_name: String,
    pub output_path: Option<String>,
    pub capture_format: String,
    pub fps: f32,
    pub detect_ms: f32,
    pub current_zoom: f32,
    pub current_crop: CropRect,
    pub faces_count: usize,
    pub focus_supported: bool,
    pub focus_range: Option<HwPtzRange>,
    pub focus_sweeping: bool,
    pub ptz_supported: bool,
    pub using_hw_ptz: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
struct RgbFrame {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
    threshold: f32,
    capture_crop: CropRect,
}

#[derive(Debug, Clone, Default)]
struct DetectedFaces {
    frame_faces: Vec<FaceBox>,
    sensor_faces: Vec<FaceBox>,
}

pub fn list_devices() -> (Vec<VideoDeviceInfo>, Vec<VideoDeviceInfo>) {
    let mut nodes: Vec<(u32, String)> = Vec::new();
    if let Ok(entries) = fs::read_dir("/dev") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(rest) = name.strip_prefix("video") {
                if let Ok(num) = rest.parse::<u32>() {
                    nodes.push((num, format!("/dev/{name}")));
                }
            }
        }
    }
    nodes.sort_by_key(|(n, _)| *n);

    let mut captures = Vec::new();
    let mut loopbacks = Vec::new();

    for (_, path) in nodes {
        let Ok(dev) = Device::with_path(&path) else {
            continue;
        };
        let Ok(caps) = dev.query_caps() else {
            continue;
        };
        let driver = caps.driver.clone();
        let name = caps.card.clone();
        let is_loopback = driver.to_ascii_lowercase().contains("loopback");
        if is_loopback {
            loopbacks.push(VideoDeviceInfo {
                path,
                name,
                driver,
            });
        } else if caps.capabilities.contains(Flags::VIDEO_CAPTURE) {
            captures.push(VideoDeviceInfo {
                path,
                name,
                driver,
            });
        }
    }

    (captures, loopbacks)
}

pub fn pick_input_device(preferred: Option<&str>, captures: &[VideoDeviceInfo]) -> Option<VideoDeviceInfo> {
    if let Some(pref) = preferred {
        if let Some(found) = captures.iter().find(|d| d.path == pref) {
            return Some(found.clone());
        }
    }
    captures.first().cloned()
}

pub fn pick_output_device(preferred: Option<&str>, loopbacks: &[VideoDeviceInfo]) -> Option<VideoDeviceInfo> {
    if let Some(pref) = preferred {
        if let Some(found) = loopbacks.iter().find(|d| d.path == pref) {
            return Some(found.clone());
        }
    }
    loopbacks.first().cloned()
}

struct LoopbackOutput {
    dev: Device,
    path: String,
    width: u32,
    height: u32,
}

impl LoopbackOutput {
    fn open(path: &str, width: u32, height: u32) -> Result<Self> {
        // Open the loopback node ONCE and configure + write on that exact fd
        // so v4l2loopback exclusive_caps=1 continues to advertise capture cleanly.
        let dev = Device::with_path(Path::new(path))
            .with_context(|| format!("Failed to open loopback device {path}"))?;
        let fmt = Format::new(width, height, FourCC::new(b"YUYV"));
        let active = Output::set_format(&dev, &fmt)
            .with_context(|| format!("Failed to set YUYV output format on {path}"))?;
        if active.width != width || active.height != height {
            return Err(anyhow!(
                "Loopback {path} negotiated {}x{} instead of {width}x{height}",
                active.width,
                active.height
            ));
        }
        Ok(Self {
            dev,
            path: path.to_string(),
            width,
            height,
        })
    }

    fn write_frame(&self, yuyv: &[u8]) -> Result<()> {
        let fd: RawFd = self.dev.handle().fd();
        let mut written = 0usize;
        while written < yuyv.len() {
            let ret = unsafe {
                libc::write(
                    fd,
                    yuyv[written..].as_ptr() as *const libc::c_void,
                    yuyv.len() - written,
                )
            };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(anyhow!("write to {} failed: {err}", self.path));
            }
            if ret == 0 {
                return Err(anyhow!("write to {} returned 0 bytes", self.path));
            }
            written += ret as usize;
        }
        Ok(())
    }
}

fn open_capture_with_fallback(path: &str) -> Result<(Device, Format)> {
    let dev = Device::with_path(Path::new(path))
        .with_context(|| format!("Failed to open camera {path}"))?;

    // Some webcams cap YUYV 1080p at 5 fps; always prefer MJPG for smooth 30 fps.
    let candidates = [
        (1920u32, 1080u32, *b"MJPG"),
        (1280u32, 720u32, *b"MJPG"),
        (640u32, 480u32, *b"MJPG"),
        (640u32, 480u32, *b"YUYV"),
    ];

    for (w, h, fcc) in candidates {
        let requested = Format::new(w, h, FourCC::new(&fcc));
        if let Ok(actual) = Capture::set_format(&dev, &requested) {
            if actual.fourcc == FourCC::new(&fcc) || fcc == *b"YUYV" {
                let _ = Capture::set_params(&dev, &Parameters::with_fps(30));
                return Ok((dev, actual));
            }
        }
    }

    let fmt = Capture::format(&dev).context("Failed to read fallback camera format")?;
    Ok((dev, fmt))
}

fn poll_readable(fd: RawFd, timeout_ms: i32) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd as *mut libc::pollfd, 1, timeout_ms) };
    rc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0
}

fn query_ptz_caps(dev: &Device) -> Option<HwPtzCaps> {
    let ctrls = dev.query_controls().ok()?;
    let mut zoom = None;
    let mut pan = None;
    let mut tilt = None;
    for desc in ctrls {
        let range = HwPtzRange {
            min: desc.minimum,
            max: desc.maximum,
            step: desc.step.max(1) as i64,
            default: desc.default,
        };
        match desc.id {
            V4L2_CID_ZOOM_ABSOLUTE => zoom = Some(range),
            V4L2_CID_PAN_ABSOLUTE => pan = Some(range),
            V4L2_CID_TILT_ABSOLUTE => tilt = Some(range),
            _ => {}
        }
    }
    let zoom = zoom?;
    let pan = pan?;
    let tilt = tilt?;
    if zoom.max <= zoom.min {
        return None;
    }
    Some(HwPtzCaps { zoom, pan, tilt })
}

fn apply_ptz_controls(dev: &Device, prev: Option<HwPtzValues>, next: HwPtzValues) {
    let set_zoom = || {
        if prev.map(|p| p.zoom) != Some(next.zoom) {
            let _ = dev.set_control(Control {
                id: V4L2_CID_ZOOM_ABSOLUTE,
                value: Value::Integer(next.zoom),
            });
        }
    };
    let set_pan_tilt = || {
        if prev.map(|p| p.pan) != Some(next.pan) {
            let _ = dev.set_control(Control {
                id: V4L2_CID_PAN_ABSOLUTE,
                value: Value::Integer(next.pan),
            });
        }
        if prev.map(|p| p.tilt) != Some(next.tilt) {
            let _ = dev.set_control(Control {
                id: V4L2_CID_TILT_ABSOLUTE,
                value: Value::Integer(next.tilt),
            });
        }
    };

    let zooming_out = prev.map(|p| next.zoom < p.zoom).unwrap_or(false);
    if zooming_out {
        set_pan_tilt();
        set_zoom();
    } else {
        set_zoom();
        set_pan_tilt();
    }
}

fn query_focus_range(dev: &Device) -> Option<HwPtzRange> {
    let ctrls = dev.query_controls().ok()?;
    for desc in ctrls {
        if desc.id == V4L2_CID_FOCUS_ABSOLUTE && desc.maximum > desc.minimum {
            return Some(HwPtzRange {
                min: desc.minimum,
                max: desc.maximum,
                step: desc.step.max(1) as i64,
                default: desc.default,
            });
        }
    }
    None
}

fn apply_focus_controls(dev: &Device, auto_focus: bool, manual_focus: i32, range: HwPtzRange) {
    let _ = dev.set_control(Control {
        id: V4L2_CID_FOCUS_AUTO,
        value: Value::Boolean(auto_focus),
    });
    if !auto_focus {
        let val = range.quantize(manual_focus as i64);
        let _ = dev.set_control(Control {
            id: V4L2_CID_FOCUS_ABSOLUTE,
            value: Value::Integer(val),
        });
    }
}

fn build_coarse_focus_candidates(range: HwPtzRange) -> Vec<i32> {
    const FRACTIONS: [f64; 11] = [
        0.0, 0.04, 0.08, 0.12, 0.16, 0.20, 0.26, 0.32, 0.40, 0.52, 0.68,
    ];
    let span = (range.max - range.min).max(1) as f64;
    let mut vals: Vec<i32> = FRACTIONS
        .iter()
        .map(|&f| {
            let raw = (range.min as f64 + f * span).round() as i64;
            range.quantize(raw) as i32
        })
        .collect();
    vals.sort_unstable();
    vals.dedup();
    vals
}

fn build_fine_focus_candidates(center: i32, range: HwPtzRange) -> Vec<i32> {
    let span = (range.max - range.min).max(1) as f64;
    let step = range.step.max(1);
    let d1 = ((span * 0.008).round() as i64).max(step);
    let d2 = ((span * 0.015).round() as i64).max(step * 2);
    let d3 = ((span * 0.030).round() as i64).max(step * 4);
    let offsets = [-d3, -d2, -d1, 0, d1, d2, d3];
    let mut vals: Vec<i32> = offsets
        .iter()
        .map(|&off| range.quantize(center as i64 + off) as i32)
        .collect();
    vals.sort_unstable();
    vals.dedup();
    vals
}

enum FocusSweepPhase {
    Idle,
    Detecting {
        range: HwPtzRange,
        frames_left: u8,
    },
    Coarse {
        range: HwPtzRange,
        roi: CropRect,
        candidates: Vec<i32>,
        idx: usize,
        settle_left: u8,
        best_val: i32,
        best_score: f64,
    },
    Fine {
        range: HwPtzRange,
        roi: CropRect,
        candidates: Vec<i32>,
        idx: usize,
        settle_left: u8,
        best_val: i32,
        best_score: f64,
    },
}

struct FocusSweep {
    phase: FocusSweepPhase,
}

impl FocusSweep {
    const SETTLE_FRAMES: u8 = 2;

    fn new() -> Self {
        Self {
            phase: FocusSweepPhase::Idle,
        }
    }

    fn is_active(&self) -> bool {
        !matches!(self.phase, FocusSweepPhase::Idle)
    }

    fn needs_face(&self) -> bool {
        matches!(self.phase, FocusSweepPhase::Detecting { .. })
    }

    fn start(&mut self, dev: &Device, range: HwPtzRange, faces: &[FaceBox], current_crop: CropRect) {
        if faces.is_empty() {
            self.phase = FocusSweepPhase::Detecting {
                range,
                frames_left: 4,
            };
        } else {
            self.begin_coarse(dev, range, faces, current_crop);
        }
    }

    fn begin_coarse(
        &mut self,
        dev: &Device,
        range: HwPtzRange,
        faces: &[FaceBox],
        current_crop: CropRect,
    ) {
        let roi = select_focus_roi(faces, current_crop);
        let candidates = build_coarse_focus_candidates(range);
        let first_val = candidates[0];
        apply_focus_controls(dev, false, first_val, range);
        self.phase = FocusSweepPhase::Coarse {
            range,
            roi,
            candidates,
            idx: 0,
            settle_left: Self::SETTLE_FRAMES,
            best_val: first_val,
            best_score: -1.0,
        };
    }

    fn cancel(&mut self) {
        self.phase = FocusSweepPhase::Idle;
    }

    /// Advances the focus sweep by one frame. Returns `Some(locked_focus)` when finished.
    fn step(
        &mut self,
        dev: &Device,
        rgb: &[u8],
        w: u32,
        h: u32,
        faces: &[FaceBox],
        current_crop: CropRect,
    ) -> Option<i32> {
        match &mut self.phase {
            FocusSweepPhase::Idle => None,
            FocusSweepPhase::Detecting { range, frames_left } => {
                let range = *range;
                if !faces.is_empty() || *frames_left == 0 {
                    self.begin_coarse(dev, range, faces, current_crop);
                } else {
                    *frames_left -= 1;
                }
                None
            }
            FocusSweepPhase::Coarse {
                range,
                roi,
                candidates,
                idx,
                settle_left,
                best_val,
                best_score,
            } => {
                if *settle_left > 0 {
                    *settle_left -= 1;
                    return None;
                }
                let score = compute_roi_sharpness_rgb(rgb, w, h, *roi);
                let cur_val = candidates[*idx];
                if score > *best_score {
                    *best_score = score;
                    *best_val = cur_val;
                }
                *idx += 1;
                if *idx < candidates.len() {
                    let next_val = candidates[*idx];
                    apply_focus_controls(dev, false, next_val, *range);
                    *settle_left = Self::SETTLE_FRAMES;
                    None
                } else {
                    let center = *best_val;
                    let roi = *roi;
                    let range = *range;
                    let fine = build_fine_focus_candidates(center, range);
                    apply_focus_controls(dev, false, fine[0], range);
                    self.phase = FocusSweepPhase::Fine {
                        range,
                        roi,
                        candidates: fine,
                        idx: 0,
                        settle_left: Self::SETTLE_FRAMES,
                        best_val: center,
                        best_score: -1.0,
                    };
                    None
                }
            }
            FocusSweepPhase::Fine {
                range,
                roi,
                candidates,
                idx,
                settle_left,
                best_val,
                best_score,
            } => {
                if *settle_left > 0 {
                    *settle_left -= 1;
                    return None;
                }
                let score = compute_roi_sharpness_rgb(rgb, w, h, *roi);
                let cur_val = candidates[*idx];
                if score > *best_score {
                    *best_score = score;
                    *best_val = cur_val;
                }
                *idx += 1;
                if *idx < candidates.len() {
                    let next_val = candidates[*idx];
                    apply_focus_controls(dev, false, next_val, *range);
                    *settle_left = Self::SETTLE_FRAMES;
                    None
                } else {
                    let locked = *best_val;
                    apply_focus_controls(dev, false, locked, *range);
                    self.phase = FocusSweepPhase::Idle;
                    Some(locked)
                }
            }
        }
    }
}

fn select_focus_roi(faces: &[FaceBox], current_crop: CropRect) -> CropRect {
    if let Some(best) = faces.iter().max_by(|a, b| {
        a.area()
            .partial_cmp(&b.area())
            .unwrap_or(std::cmp::Ordering::Equal)
    }) {
        let bw = (best.x2 - best.x1).max(0.02);
        let bh = (best.y2 - best.y1).max(0.02);
        let x = (best.x1 + bw * 0.10).clamp(0.0, 0.98);
        let y = (best.y1 + bh * 0.10).clamp(0.0, 0.98);
        let w = (bw * 0.80).clamp(0.02, 1.0 - x);
        let h = (bh * 0.80).clamp(0.02, 1.0 - y);
        CropRect { x, y, w, h }
    } else {
        // Fallback: center 35% of the active crop viewport.
        let rw = (current_crop.w * 0.35).clamp(0.05, 1.0);
        let rh = (current_crop.h * 0.35).clamp(0.05, 1.0);
        let rx = (current_crop.x + (current_crop.w - rw) * 0.5).clamp(0.0, 1.0 - rw);
        let ry = (current_crop.y + (current_crop.h - rh) * 0.5).clamp(0.0, 1.0 - rh);
        CropRect {
            x: rx,
            y: ry,
            w: rw,
            h: rh,
        }
    }
}

pub struct PipelineHandle {
    pub preview_active: Arc<AtomicBool>,
    pub output_paused: Arc<AtomicBool>,
    pub latest_preview: Arc<Mutex<Option<PreviewFrame>>>,
    pub status: Arc<Mutex<PipelineStatus>>,
    stop: Arc<AtomicBool>,
    restart_gen: Arc<AtomicU64>,
    reset_view: Arc<AtomicBool>,
    refresh_loopback: Arc<AtomicBool>,
    focus_sweep_req: Arc<AtomicBool>,
    focus_sweep_done: Arc<Mutex<Option<i32>>>,
    detector_slot: Arc<(Mutex<(Option<RgbFrame>, bool)>, Condvar)>,
    capture_thread: Option<JoinHandle<()>>,
    detector_thread: Option<JoinHandle<()>>,
}

impl PipelineHandle {
    pub fn start(config: Arc<RwLock<AppConfig>>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let restart_gen = Arc::new(AtomicU64::new(0));
        let reset_view = Arc::new(AtomicBool::new(false));
        let refresh_loopback = Arc::new(AtomicBool::new(false));
        let focus_sweep_req = Arc::new(AtomicBool::new(false));
        let focus_sweep_done = Arc::new(Mutex::new(None));
        let preview_active = Arc::new(AtomicBool::new(true));
        let output_paused = Arc::new(AtomicBool::new(false));
        let latest_preview = Arc::new(Mutex::new(None));
        let status = Arc::new(Mutex::new(PipelineStatus::default()));
        let faces: Arc<Mutex<DetectedFaces>> = Arc::new(Mutex::new(DetectedFaces::default()));
        let detect_ms: Arc<Mutex<f32>> = Arc::new(Mutex::new(0.0));
        let detector_slot: Arc<(Mutex<(Option<RgbFrame>, bool)>, Condvar)> =
            Arc::new((Mutex::new((None, false)), Condvar::new()));

        let det_stop = Arc::clone(&stop);
        let det_slot = Arc::clone(&detector_slot);
        let det_faces = Arc::clone(&faces);
        let det_ms = Arc::clone(&detect_ms);
        let detector_thread = thread::Builder::new()
            .name("camframe-detector".into())
            .spawn(move || {
                let mut detector = match FaceDetector::new() {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("FaceDetector init failed: {e:#}");
                        return;
                    }
                };
                loop {
                    let frame = {
                        let (lock, cvar) = &*det_slot;
                        let mut guard = lock.lock().unwrap();
                        while guard.0.is_none() && !guard.1 && !det_stop.load(Ordering::Relaxed) {
                            guard = cvar.wait(guard).unwrap();
                        }
                        if guard.1 || det_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        guard.0.take()
                    };

                    let Some(frame) = frame else {
                        continue;
                    };
                    let t0 = Instant::now();
                    if let Ok(found) =
                        detector.detect(&frame.rgb, frame.width, frame.height, frame.threshold)
                    {
                        let elapsed_ms = t0.elapsed().as_secs_f32() * 1000.0;
                        let sensor_faces = found
                            .iter()
                            .map(|&f| map_face_to_sensor(f, frame.capture_crop))
                            .collect();
                        *det_ms.lock().unwrap() = elapsed_ms;
                        *det_faces.lock().unwrap() = DetectedFaces {
                            frame_faces: found,
                            sensor_faces,
                        };
                    }
                }
            })
            .expect("spawn detector thread");

        let cap_cfg = Arc::clone(&config);
        let cap_stop = Arc::clone(&stop);
        let cap_gen = Arc::clone(&restart_gen);
        let cap_reset = Arc::clone(&reset_view);
        let cap_refresh_lb = Arc::clone(&refresh_loopback);
        let cap_focus_req = Arc::clone(&focus_sweep_req);
        let cap_focus_done = Arc::clone(&focus_sweep_done);
        let cap_preview_active = Arc::clone(&preview_active);
        let cap_output_paused = Arc::clone(&output_paused);
        let cap_latest_preview = Arc::clone(&latest_preview);
        let cap_status = Arc::clone(&status);
        let cap_faces = Arc::clone(&faces);
        let cap_detect_ms = Arc::clone(&detect_ms);
        let cap_det_slot = Arc::clone(&detector_slot);

        let capture_thread = thread::Builder::new()
            .name("camframe-capture".into())
            .spawn(move || {
                run_capture_loop(
                    cap_cfg,
                    cap_stop,
                    cap_gen,
                    cap_reset,
                    cap_refresh_lb,
                    cap_focus_req,
                    cap_focus_done,
                    cap_preview_active,
                    cap_output_paused,
                    cap_latest_preview,
                    cap_status,
                    cap_faces,
                    cap_detect_ms,
                    cap_det_slot,
                );
            })
            .expect("spawn capture thread");

        Self {
            preview_active,
            output_paused,
            latest_preview,
            status,
            stop,
            restart_gen,
            reset_view,
            refresh_loopback,
            focus_sweep_req,
            focus_sweep_done,
            detector_slot,
            capture_thread: Some(capture_thread),
            detector_thread: Some(detector_thread),
        }
    }

    pub fn trigger_restart(&self) {
        self.restart_gen.fetch_add(1, Ordering::Relaxed);
    }

    pub fn reset_view(&self) {
        self.reset_view.store(true, Ordering::Relaxed);
    }

    pub fn refresh_output(&self) {
        self.refresh_loopback.store(true, Ordering::Relaxed);
    }

    pub fn request_focus_on_face(&self) {
        self.focus_sweep_req.store(true, Ordering::Relaxed);
    }

    pub fn take_focus_sweep_result(&self) -> Option<i32> {
        self.focus_sweep_done.lock().unwrap().take()
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        {
            let (lock, cvar) = &*self.detector_slot;
            let mut guard = lock.lock().unwrap();
            guard.1 = true;
            cvar.notify_all();
        }
        if let Some(h) = self.capture_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.detector_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for PipelineHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_capture_loop(
    config: Arc<RwLock<AppConfig>>,
    stop: Arc<AtomicBool>,
    restart_gen: Arc<AtomicU64>,
    reset_view: Arc<AtomicBool>,
    refresh_loopback: Arc<AtomicBool>,
    focus_sweep_req: Arc<AtomicBool>,
    focus_sweep_done: Arc<Mutex<Option<i32>>>,
    preview_active: Arc<AtomicBool>,
    output_paused: Arc<AtomicBool>,
    latest_preview: Arc<Mutex<Option<PreviewFrame>>>,
    status: Arc<Mutex<PipelineStatus>>,
    faces: Arc<Mutex<DetectedFaces>>,
    detect_ms: Arc<Mutex<f32>>,
    detector_slot: Arc<(Mutex<(Option<RgbFrame>, bool)>, Condvar)>,
) {
    let mut framer = AutoFramer::new();
    let mut resizer = Resizer::new();
    let mut output_rgb = Vec::new();
    let mut preview_rgb = Vec::new();
    let mut yuyv_buf = Vec::new();
    let mut fallback_rgb = Vec::new();
    let mut loopback: Option<LoopbackOutput> = None;

    while !stop.load(Ordering::Relaxed) {
        let current_gen = restart_gen.load(Ordering::Relaxed);
        let cfg_snap = config.read().unwrap().clone();
        let (captures, loopbacks) = list_devices();

        let Some(input_dev) = pick_input_device(cfg_snap.input_device.as_deref(), &captures) else {
            loopback = None;
            *status.lock().unwrap() = PipelineStatus {
                error: Some("No capture camera found".to_string()),
                ..Default::default()
            };
            thread::sleep(Duration::from_millis(1200));
            continue;
        };

        let (dev, fmt) = match open_capture_with_fallback(&input_dev.path) {
            Ok(ok) => ok,
            Err(e) => {
                *status.lock().unwrap() = PipelineStatus {
                    input_name: input_dev.name.clone(),
                    error: Some(format!("{e}")),
                    ..Default::default()
                };
                thread::sleep(Duration::from_millis(1500));
                continue;
            }
        };

        let fourcc_str = String::from_utf8_lossy(&fmt.fourcc.repr).into_owned();
        let capture_fmt_str = format!("{}×{} {}", fmt.width, fmt.height, fourcc_str);

        let mut stream = match Stream::with_buffers(&dev, Type::VideoCapture, 4) {
            Ok(s) => s,
            Err(e) => {
                *status.lock().unwrap() = PipelineStatus {
                    input_name: input_dev.name.clone(),
                    capture_format: capture_fmt_str,
                    error: Some(format!("Stream init failed: {e}")),
                    ..Default::default()
                };
                thread::sleep(Duration::from_millis(1500));
                continue;
            }
        };

        let fd = dev.handle().fd();
        let focus_range = query_focus_range(&dev);
        let focus_supported = focus_range.is_some();
        let mut last_auto_focus = cfg_snap.auto_focus;
        let mut last_manual_focus = cfg_snap.manual_focus;
        if let Some(range) = focus_range {
            apply_focus_controls(&dev, last_auto_focus, last_manual_focus, range);
        }
        let mut focus_sweep = FocusSweep::new();

        let ptz_caps = query_ptz_caps(&dev);
        let ptz_supported = ptz_caps.is_some();
        let mut hw_ptz_active = false;
        let mut current_hw_vals: Option<HwPtzValues> = None;
        let mut last_hw_write = Instant::now() - Duration::from_secs(1);
        let mut hw_settle_frames: u8 = 0;

        // Start in neutral UVC PTZ so software mode sees the full wide sensor.
        if let Some(caps) = ptz_caps {
            let neutral = caps.neutral();
            apply_ptz_controls(&dev, None, neutral);
            current_hw_vals = Some(neutral);
        }

        let mut last_frame_time = Instant::now();
        let mut fps_window_start = Instant::now();
        let mut fps_frames = 0u32;
        let mut measured_fps = 0.0f32;
        let mut cached_loopbacks = loopbacks;
        let mut last_loopback_retry = Instant::now() - Duration::from_secs(10);

        while !stop.load(Ordering::Relaxed) && restart_gen.load(Ordering::Relaxed) == current_gen {
            if !poll_readable(fd, 100) {
                continue;
            }

            let (raw, _meta) = match stream.next() {
                Ok(pair) => pair,
                Err(e) => {
                    *status.lock().unwrap() = PipelineStatus {
                        input_name: input_dev.name.clone(),
                        capture_format: capture_fmt_str.clone(),
                        error: Some(format!("Capture error: {e}")),
                        ..Default::default()
                    };
                    break;
                }
            };

            let cfg_now = config.read().unwrap().clone();
            if reset_view.swap(false, Ordering::Relaxed) {
                framer.request_reframe_now();
            }

            let decode_res: Result<(Vec<u8>, u32, u32)> = if fmt.fourcc == FourCC::new(b"MJPG") {
                decode_mjpg_to_rgb(raw)
            } else if fmt.fourcc == FourCC::new(b"YUYV") {
                decode_yuyv_to_rgb(raw, fmt.width, fmt.height, &mut fallback_rgb);
                Ok((fallback_rgb.clone(), fmt.width, fmt.height))
            } else {
                Err(anyhow!("Unsupported pixel format: {fourcc_str}"))
            };

            let (frame_rgb, frame_w, frame_h) = match decode_res {
                Ok(ok) => ok,
                Err(_) => continue,
            };

            let use_hw = cfg_now.framing_backend == FramingBackend::HardwareUvc && ptz_supported;

            // Handle transitions between Software and Hardware (UVC) backends cleanly.
            if use_hw != hw_ptz_active {
                if !use_hw {
                    if let Some(caps) = ptz_caps {
                        let neutral = caps.neutral();
                        apply_ptz_controls(&dev, current_hw_vals, neutral);
                        current_hw_vals = Some(neutral);
                        last_hw_write = Instant::now();
                        hw_settle_frames = 3;
                    }
                } else {
                    hw_settle_frames = 2;
                }
                hw_ptz_active = use_hw;
                let mut f = faces.lock().unwrap();
                f.frame_faces.clear();
                f.sensor_faces.clear();
            }

            let active_hw_crop = if hw_ptz_active {
                match (ptz_caps, current_hw_vals) {
                    (Some(caps), Some(vals)) => caps.uvc_to_crop(vals),
                    _ => CropRect::default(),
                }
            } else {
                CropRect::default()
            };

            // Feed the detector thread without blocking capture; skip stale frames during UVC settle.
            if hw_settle_frames > 0 {
                hw_settle_frames -= 1;
            } else if cfg_now.auto_framing || focus_sweep.needs_face() {
                let (lock, cvar) = &*detector_slot;
                if let Ok(mut guard) = lock.try_lock() {
                    guard.0 = Some(RgbFrame {
                        width: frame_w,
                        height: frame_h,
                        rgb: frame_rgb.clone(),
                        threshold: cfg_now.confidence_threshold,
                        capture_crop: active_hw_crop,
                    });
                    cvar.notify_one();
                }
            }

            let now = Instant::now();
            let dt = (now - last_frame_time).as_secs_f32().clamp(0.001, 0.1);
            last_frame_time = now;

            let det_snap = faces.lock().unwrap().clone();
            framer.set_instant(hw_ptz_active);
            let crop = framer.update(&det_snap.sensor_faces, dt, &cfg_now);

            // Drive hardware UVC PTZ when enabled; software crop uses default full frame.
            let (sw_crop, overlay_faces, focus_faces, focus_roi_crop, reported_zoom) =
                if hw_ptz_active {
                    if let Some(caps) = ptz_caps {
                        let target_vals = caps.crop_to_uvc(crop);
                        if current_hw_vals != Some(target_vals)
                            && last_hw_write.elapsed() >= Duration::from_millis(50)
                        {
                            apply_ptz_controls(&dev, current_hw_vals, target_vals);
                            current_hw_vals = Some(target_vals);
                            last_hw_write = Instant::now();
                            hw_settle_frames = 3;
                        }
                    }
                    let hw_zoom = match (ptz_caps, current_hw_vals) {
                        (Some(caps), Some(vals)) => {
                            (vals.zoom.max(caps.zoom.min) as f32 / caps.zoom.min.max(1) as f32)
                                .max(1.0)
                        }
                        _ => 1.0,
                    };
                    (
                        CropRect::default(),
                        &det_snap.frame_faces,
                        &det_snap.frame_faces,
                        CropRect::default(),
                        hw_zoom,
                    )
                } else {
                    (
                        crop,
                        &det_snap.frame_faces,
                        &det_snap.frame_faces,
                        crop,
                        framer.current_zoom(),
                    )
                };

            // Handle onboard UVC focus controls and face-aware focus sweep.
            if let Some(range) = focus_range {
                if focus_sweep_req.swap(false, Ordering::Relaxed) {
                    focus_sweep.start(&dev, range, focus_faces, focus_roi_crop);
                }
                if focus_sweep.is_active() {
                    if let Some(locked) = focus_sweep.step(
                        &dev,
                        &frame_rgb,
                        frame_w,
                        frame_h,
                        focus_faces,
                        focus_roi_crop,
                    ) {
                        {
                            let mut c = config.write().unwrap();
                            c.auto_focus = false;
                            c.manual_focus = locked;
                        }
                        last_auto_focus = false;
                        last_manual_focus = locked;
                        *focus_sweep_done.lock().unwrap() = Some(locked);
                    }
                } else if cfg_now.auto_focus != last_auto_focus
                    || (!cfg_now.auto_focus && cfg_now.manual_focus != last_manual_focus)
                {
                    apply_focus_controls(&dev, cfg_now.auto_focus, cfg_now.manual_focus, range);
                    last_auto_focus = cfg_now.auto_focus;
                    last_manual_focus = cfg_now.manual_focus;
                }
            } else if focus_sweep_req.swap(false, Ordering::Relaxed) {
                focus_sweep.cancel();
            }

            if crop_and_resize_rgb(
                &frame_rgb,
                frame_w,
                frame_h,
                sw_crop,
                cfg_now.output_width,
                cfg_now.output_height,
                cfg_now.mirror_output,
                &mut resizer,
                &mut output_rgb,
            )
            .is_err()
            {
                continue;
            }

            // Reconcile virtual output device if needed.
            let paused = output_paused.load(Ordering::Relaxed);
            let force_refresh = refresh_loopback.swap(false, Ordering::Relaxed);
            let desired_out_path = if paused {
                None
            } else {
                if force_refresh || last_loopback_retry.elapsed() >= Duration::from_secs(3) {
                    last_loopback_retry = Instant::now();
                    cached_loopbacks = list_devices().1;
                }
                pick_output_device(cfg_now.output_device.as_deref(), &cached_loopbacks)
                    .map(|d| d.path)
            };

            let mut output_error: Option<String> = None;
            let need_reopen = match (&loopback, &desired_out_path) {
                (Some(lb), Some(want)) => {
                    lb.path != *want
                        || lb.width != cfg_now.output_width
                        || lb.height != cfg_now.output_height
                }
                (None, Some(_)) => true,
                (Some(_), None) => {
                    loopback = None;
                    false
                }
                (None, None) => false,
            };

            if need_reopen {
                if let Some(want) = &desired_out_path {
                    match LoopbackOutput::open(want, cfg_now.output_width, cfg_now.output_height) {
                        Ok(lb) => loopback = Some(lb),
                        Err(e) => {
                            loopback = None;
                            output_error = Some(format!("{e}"));
                        }
                    }
                }
            }

            let mut streaming_output = false;
            if let Some(lb) = &loopback {
                rgb_to_yuyv(
                    &output_rgb,
                    cfg_now.output_width,
                    cfg_now.output_height,
                    &mut yuyv_buf,
                );
                if lb.write_frame(&yuyv_buf).is_ok() {
                    streaming_output = true;
                } else {
                    loopback = None;
                    output_error = Some("Lost connection to virtual camera".to_string());
                }
            }

            // Skip preview buffer preparation entirely when minimized to tray.
            if preview_active.load(Ordering::Relaxed) {
                let pw = 960u32;
                let ph = 540u32;
                let ok = match cfg_now.preview_mode {
                    PreviewMode::Output => crop_and_resize_rgb(
                        &output_rgb,
                        cfg_now.output_width,
                        cfg_now.output_height,
                        CropRect::default(),
                        pw,
                        ph,
                        false,
                        &mut resizer,
                        &mut preview_rgb,
                    ),
                    PreviewMode::WideOverlay => {
                        let res = crop_and_resize_rgb(
                            &frame_rgb,
                            frame_w,
                            frame_h,
                            CropRect::default(),
                            pw,
                            ph,
                            false,
                            &mut resizer,
                            &mut preview_rgb,
                        );
                        if res.is_ok() {
                            draw_overlay_rgb(&mut preview_rgb, pw, ph, overlay_faces, sw_crop);
                        }
                        res
                    }
                };
                if ok.is_ok() {
                    *latest_preview.lock().unwrap() = Some(PreviewFrame {
                        width: pw,
                        height: ph,
                        rgb: preview_rgb.clone(),
                    });
                }
            }

            fps_frames += 1;
            let fps_elapsed = fps_window_start.elapsed().as_secs_f32();
            if fps_elapsed >= 0.5 {
                measured_fps = fps_frames as f32 / fps_elapsed;
                fps_frames = 0;
                fps_window_start = Instant::now();
            }

            let cur_detect_ms = *detect_ms.lock().unwrap();
            *status.lock().unwrap() = PipelineStatus {
                capturing: true,
                streaming_output,
                input_name: input_dev.name.clone(),
                output_path: loopback.as_ref().map(|l| l.path.clone()),
                capture_format: capture_fmt_str.clone(),
                fps: measured_fps,
                detect_ms: cur_detect_ms,
                current_zoom: reported_zoom,
                current_crop: crop,
                faces_count: det_snap.frame_faces.len(),
                focus_supported,
                focus_range,
                focus_sweeping: focus_sweep.is_active(),
                ptz_supported,
                using_hw_ptz: hw_ptz_active,
                error: output_error,
            };
        }

        // Restore neutral UVC PTZ when exiting the stream or shutting down.
        if hw_ptz_active {
            if let Some(caps) = ptz_caps {
                apply_ptz_controls(&dev, current_hw_vals, caps.neutral());
            }
        }

        // Wait briefly before reconnecting if we exited because of a transient error.
        if !stop.load(Ordering::Relaxed) && restart_gen.load(Ordering::Relaxed) == current_gen {
            thread::sleep(Duration::from_millis(1200));
        }
    }
}

pub fn run_self_test() -> Result<()> {
    println!("=== CamFrame Self-Test ===");
    let (captures, loopbacks) = list_devices();
    println!("Capture devices found: {}", captures.len());
    for d in &captures {
        println!("  - {} ({}, driver={})", d.path, d.name, d.driver);
    }
    println!("Loopback devices found: {}", loopbacks.len());
    for d in &loopbacks {
        println!("  - {} ({}, driver={})", d.path, d.name, d.driver);
    }

    let input = pick_input_device(None, &captures).context("No capture camera available")?;
    println!("Opening input device: {} ({})", input.path, input.name);

    let (dev, fmt) = open_capture_with_fallback(&input.path)?;
    let fourcc = String::from_utf8_lossy(&fmt.fourcc.repr).into_owned();
    println!(
        "Negotiated capture format: {}x{} {}",
        fmt.width, fmt.height, fourcc
    );

    let mut detector = FaceDetector::new()?;
    let (scores_idx, boxes_idx) = detector.output_indices();
    println!(
        "Loaded embedded UltraFace model (scores_idx={scores_idx}, boxes_idx={boxes_idx})"
    );

    let mut framer = AutoFramer::new();
    let mut resizer = Resizer::new();
    let cfg = AppConfig::default();
    let mut output_rgb = Vec::new();
    let mut yuyv_buf = Vec::new();
    let mut fallback_rgb = Vec::new();

    let mut stream = Stream::with_buffers(&dev, Type::VideoCapture, 4)?;
    let mut decode_ms_total = 0.0f32;
    let mut detect_ms_total = 0.0f32;
    let mut resize_ms_total = 0.0f32;
    let mut yuyv_ms_total = 0.0f32;
    let mut last_faces = Vec::new();

    let num_frames = 15usize;
    for i in 0..num_frames {
        let (raw, _) = stream.next()?;

        let t0 = Instant::now();
        let (rgb, w, h) = if fmt.fourcc == FourCC::new(b"MJPG") {
            decode_mjpg_to_rgb(raw)?
        } else {
            decode_yuyv_to_rgb(raw, fmt.width, fmt.height, &mut fallback_rgb);
            (fallback_rgb.clone(), fmt.width, fmt.height)
        };
        let decode_ms = t0.elapsed().as_secs_f32() * 1000.0;
        decode_ms_total += decode_ms;

        let t1 = Instant::now();
        let faces = detector.detect(&rgb, w, h, cfg.confidence_threshold)?;
        let detect_ms = t1.elapsed().as_secs_f32() * 1000.0;
        detect_ms_total += detect_ms;

        let crop = framer.update(&faces, 0.033, &cfg);

        let t2 = Instant::now();
        crop_and_resize_rgb(
            &rgb,
            w,
            h,
            crop,
            cfg.output_width,
            cfg.output_height,
            cfg.mirror_output,
            &mut resizer,
            &mut output_rgb,
        )?;
        let resize_ms = t2.elapsed().as_secs_f32() * 1000.0;
        resize_ms_total += resize_ms;

        let t3 = Instant::now();
        rgb_to_yuyv(
            &output_rgb,
            cfg.output_width,
            cfg.output_height,
            &mut yuyv_buf,
        );
        let yuyv_ms = t3.elapsed().as_secs_f32() * 1000.0;
        yuyv_ms_total += yuyv_ms;

        if i == num_frames - 1 {
            last_faces = faces;
        }
    }

    let n = num_frames as f32;
    println!("Processed {num_frames} frames successfully:");
    println!("  avg decode:       {:.2} ms", decode_ms_total / n);
    println!("  avg face detect:  {:.2} ms", detect_ms_total / n);
    println!("  avg crop+resize:  {:.2} ms", resize_ms_total / n);
    println!("  avg rgb->yuyv:    {:.2} ms", yuyv_ms_total / n);
    println!(
        "  yuyv frame size:  {} bytes ({}x{})",
        yuyv_buf.len(),
        cfg.output_width,
        cfg.output_height
    );
    println!("  final zoom:       {:.2}x", framer.current_zoom());
    println!("  faces on last frame: {}", last_faces.len());
    for (idx, f) in last_faces.iter().enumerate() {
        println!(
            "    [{idx}] score={:.2} box=({:.3}, {:.3}, {:.3}, {:.3})",
            f.score, f.x1, f.y1, f.x2, f.y2
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_sweep_candidates_adapt_to_camera_range() {
        let logi = HwPtzRange {
            min: 0,
            max: 255,
            step: 1,
            default: 0,
        };
        let coarse = build_coarse_focus_candidates(logi);
        assert!(!coarse.is_empty());
        assert!(coarse.iter().all(|&v| (0..=255).contains(&v)));
        let fine = build_fine_focus_candidates(40, logi);
        assert!(fine.contains(&40));
        assert!(fine.iter().all(|&v| (0..=255).contains(&v)));

        let wide = HwPtzRange {
            min: 0,
            max: 1023,
            step: 5,
            default: 0,
        };
        let wcoarse = build_coarse_focus_candidates(wide);
        assert!(!wcoarse.is_empty());
        assert!(wcoarse.iter().all(|&v| (0..=1023).contains(&v) && v % 5 == 0));
        let wfine = build_fine_focus_candidates(200, wide);
        assert!(wfine.contains(&200));
        assert!(wfine.iter().all(|&v| (0..=1023).contains(&v) && v % 5 == 0));
    }
}
