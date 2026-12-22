# CamFrame

A self-contained, single-binary Rust desktop app providing **auto-framing (face following)**, **manual framing**, and **face-aware focus control** for any UVC/V4L2 webcam on Linux.

Developed because **Logi Tune** (and **RightSight** auto-framing) isn't available on Linux — tested with a **Logitech Brio 500**, and designed to work with any standard UVC/V4L2 webcam.

![CamFrame screenshot](assets/screenshot.png)

## Features
- **Single self-contained binary** — embeds the UltraFace (`version-RFB-320.onnx`) face detection model directly inside the binary and runs inference in pure Rust (`tract-onnx`). No Python, OpenCV, FFmpeg, or external ONNX Runtime required.
- **Software & Hardware (UVC) framing** — toggle between smooth sub-pixel software cropping (`fast_image_resize`) and direct onboard UVC PTZ control (`V4L2_CID_ZOOM_ABSOLUTE`, `PAN_ABSOLUTE`, `TILT_ABSOLUTE`) with automatic per-camera range probing.
- **Smart auto-framing** — single-person or group framing, headroom offset, configurable deadzone (up to 40%), **Reframe Delay** (`0–5s`), immediate initial framing on the first detected face, **Reframe Now** button, and face-lost timeout zoom-out.
- **Manual crop mode** — manual Zoom, Pan, Tilt sliders plus one-click **Lock Current Frame** from auto mode.
- **Face-aware focus control** — onboard UVC **Autofocus** toggle, dynamic **Manual Focus** slider (automatically adapts to each camera's min/max/step range), and **Focus on Face** coarse-to-fine sharpness sweep.
- **Smart format negotiation** — prefers `1920×1080 MJPG @ 30fps` (falling back to `720p MJPG`, `480p MJPG`, `480p YUYV`) and automatically excludes metadata-only `/dev/video*` nodes.
- **Native GTK4 tabbed UI + System Tray** — compact segmented sidebar (**Framing** | **Focus** | **Setup**), live preview (Output View or Wide + Tracking Box), **Minimize to Tray** (`ksni` D-Bus `StatusNotifierItem`), and zero preview overhead when hidden.
- **Virtual webcam output** — streams `YUYV` directly to `v4l2loopback` with `exclusive_caps=1` so Zoom, Google Meet, Microsoft Teams, Discord, and OBS work out of the box.

## Virtual Camera (`v4l2loopback`)

Install the `v4l2loopback` kernel module if it isn't already installed (for example, `v4l2loopback-dkms` on Debian/Ubuntu/Arch, or `v4l2loopback` from RPM Fusion on Fedora). When you launch **CamFrame**, click the **Load** button in the banner — it uses `pkexec` to create `/dev/video10` labeled **`CamFrame`** and asks whether to persist it across reboots.

## Download

Prebuilt `x86_64` Linux binaries (**AppImage** and **standalone binary**, built on Ubuntu 24.04 for `glibc >= 2.39`) are available on [GitHub Releases](https://github.com/gpiffault/camframe/releases).

- **AppImage:** bundles GTK 4 and runtime libraries (`chmod +x` and run).
- **Standalone binary:** requires system `GTK 4 >= 4.14`.
- **Older distros / ARM64:** build from source below.

## Build & Run

```bash
cargo build --release
./target/release/camframe
```

CLI options:
- `--minimized` — start hidden in the system tray
- `--test-capture` — headless hardware self-test (captures 15 frames, prints decode/detect/resize timings and detected faces)

Settings are automatically saved to `~/.config/camframe/config.toml`.

## Using in Video Conferencing Apps
1. Launch `camframe` and click **Load** in the banner if the virtual camera isn't loaded yet.
2. Click **Minimize to Tray** to keep it running in the background; close the window with **×**, press `Ctrl+Q`, or choose **Quit** from the tray menu to exit completely.
3. In Zoom, Google Meet, Teams, or Discord, select **`CamFrame`** as your camera.

## Optional Desktop Entry
```bash
install -Dm755 target/release/camframe ~/.local/bin/camframe
install -Dm644 assets/camframe.svg ~/.local/share/icons/hicolor/scalable/apps/camframe.svg
install -Dm644 packaging/camframe.desktop ~/.local/share/applications/camframe.desktop
```

## Notes
- The app still works in **preview-only mode** if `v4l2loopback` is not loaded, and shows a banner with a **Load** button (`pkexec`) that offers to load it for the current session or persist it on boot.
- System tray icon colors: **emerald green** (streaming to virtual cam), **amber** (preview only), **gray** (virtual cam paused).

## License & Acknowledgments
- **CamFrame** is licensed under the [MIT License](LICENSE).
- Face detection uses the embedded **UltraFace** model (`assets/version-RFB-320.onnx`) from [Linzaer/Ultra-Light-Fast-Generic-Face-Detector-1MB](https://github.com/Linzaer/Ultra-Light-Fast-Generic-Face-Detector-1MB), licensed under the [MIT License](assets/LICENSE-ULTRAFACE).
