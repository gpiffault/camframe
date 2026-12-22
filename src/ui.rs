use crate::config::{AppConfig, FramingBackend, FramingMode, PreviewMode};
use crate::framer::crop_to_manual_params;
use crate::tray::{AppTray, TrayCommand, TrayState};
use crate::video::{list_devices, PipelineHandle, VideoDeviceInfo};
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, ContentFit, DropDown, Frame,
    HeaderBar, Label, Orientation, Picture, Scale, ScrolledWindow, Separator, Stack, StackSwitcher,
    StackTransitionType, StringList, Switch,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use std::time::Duration;

const VCAM_LOAD_SESSION_SCRIPT: &str = "set -e\n\
if lsmod | grep -q '^v4l2loopback'; then modprobe -r v4l2loopback; fi\n\
modprobe v4l2loopback devices=1 video_nr=10 'card_label=CamFrame' exclusive_caps=1";

const VCAM_LOAD_PERSIST_SCRIPT: &str = "set -e\n\
if lsmod | grep -q '^v4l2loopback'; then modprobe -r v4l2loopback; fi\n\
modprobe v4l2loopback devices=1 video_nr=10 'card_label=CamFrame' exclusive_caps=1\n\
printf 'v4l2loopback\\n' > /etc/modules-load.d/v4l2loopback.conf\n\
printf 'options v4l2loopback devices=1 video_nr=10 card_label=\"CamFrame\" exclusive_caps=1\\n' > /etc/modprobe.d/v4l2loopback.conf";

#[derive(Clone)]
struct SaveDebouncer {
    generation: Rc<Cell<u64>>,
}

impl SaveDebouncer {
    fn new() -> Self {
        Self {
            generation: Rc::new(Cell::new(0)),
        }
    }

    fn schedule(&self, config: Arc<RwLock<AppConfig>>) {
        let next_gen = self.generation.get().wrapping_add(1);
        self.generation.set(next_gen);
        let gen_ref = Rc::clone(&self.generation);
        glib::timeout_add_local_once(Duration::from_millis(350), move || {
            if gen_ref.get() != next_gen {
                return;
            }
            let snap = config.read().unwrap().clone();
            if let Err(e) = snap.save() {
                eprintln!("Failed to save config: {e:#}");
            }
        });
    }
}

pub fn build_and_run_ui(start_minimized_cli: bool) -> glib::ExitCode {
    let app = Application::builder()
        .application_id("io.github.camframe.app")
        .build();

    app.connect_activate(move |app| {
        if let Some(win) = app.active_window() {
            win.present();
            return;
        }
        build_main_window(app, start_minimized_cli);
    });

    // Pass empty args so GTK doesn't reject our custom CLI flags.
    app.run_with_args::<&str>(&[])
}

fn build_main_window(app: &Application, start_minimized_cli: bool) {
    // Keep app alive when main window is hidden to the system tray.
    let hold_guard = Rc::new(RefCell::new(Some(app.hold())));

    let initial_cfg = AppConfig::load();
    let start_hidden = start_minimized_cli || initial_cfg.start_minimized;
    let config = Arc::new(RwLock::new(initial_cfg.clone()));
    let debouncer = SaveDebouncer::new();

    let pipeline = Rc::new(RefCell::new(PipelineHandle::start(Arc::clone(&config))));
    pipeline
        .borrow()
        .preview_active
        .store(!start_hidden, Ordering::Relaxed);

    let (tray_tx, tray_rx) = async_channel::bounded::<TrayCommand>(16);
    let tray_handle = AppTray::spawn(!start_hidden, initial_cfg.auto_framing, false, tray_tx)
        .map_err(|e| eprintln!("System tray unavailable: {e}"))
        .ok();
    let tray_handle = Rc::new(tray_handle);

    let window = ApplicationWindow::builder()
        .application(app)
        .title("CamFrame")
        .default_width(1100)
        .default_height(660)
        .build();

    // Header bar.
    let header = HeaderBar::new();
    let header_auto_box = GtkBox::new(Orientation::Horizontal, 6);
    header_auto_box.set_valign(Align::Center);
    let header_auto_label = Label::new(Some("Auto-Frame"));
    let header_auto_switch = Switch::new();
    header_auto_switch.set_active(initial_cfg.auto_framing);
    header_auto_switch.set_valign(Align::Center);
    header_auto_box.append(&header_auto_label);
    header_auto_box.append(&header_auto_switch);
    header.pack_start(&header_auto_box);

    let minimize_btn = Button::with_label("Minimize to Tray");
    header.pack_end(&minimize_btn);
    window.set_titlebar(Some(&header));

    // Main horizontal layout.
    let root = GtkBox::new(Orientation::Horizontal, 0);

    // Left panel: optional banner + live preview + status bar.
    let left_panel = GtkBox::new(Orientation::Vertical, 8);
    left_panel.set_hexpand(true);
    left_panel.set_vexpand(true);
    left_panel.set_margin_start(12);
    left_panel.set_margin_end(8);
    left_panel.set_margin_top(12);
    left_panel.set_margin_bottom(12);

    // Virtual camera missing banner.
    let banner = GtkBox::new(Orientation::Horizontal, 8);
    banner.set_margin_bottom(4);
    let banner_label = Label::new(Some(
        "Virtual camera (v4l2loopback) is not loaded — preview works, load it to stream to Zoom/Meet.",
    ));
    banner_label.set_hexpand(true);
    banner_label.set_xalign(0.0);
    banner_label.set_wrap(true);
    let load_vcam_btn = Button::with_label("Load");
    banner.append(&banner_label);
    banner.append(&load_vcam_btn);
    let banner_frame = Frame::new(None);
    banner_frame.set_child(Some(&banner));
    banner.set_margin_start(10);
    banner.set_margin_end(10);
    banner.set_margin_top(6);
    banner.set_margin_bottom(6);
    let (_, initial_loopbacks) = list_devices();
    banner_frame.set_visible(initial_loopbacks.is_empty());
    left_panel.append(&banner_frame);

    let preview_picture = Picture::new();
    preview_picture.set_can_shrink(true);
    preview_picture.set_content_fit(ContentFit::Contain);
    preview_picture.set_hexpand(true);
    preview_picture.set_vexpand(true);

    let preview_frame = Frame::new(None);
    preview_frame.set_child(Some(&preview_picture));
    preview_frame.set_hexpand(true);
    preview_frame.set_vexpand(true);
    left_panel.append(&preview_frame);

    let status_bar = GtkBox::new(Orientation::Horizontal, 14);
    let status_dot = Label::new(Some("●"));
    let status_device = Label::new(Some("Starting camera..."));
    status_device.set_hexpand(true);
    status_device.set_xalign(0.0);
    let status_stats = Label::new(Some("FPS: -- | Detect: -- ms | Zoom: 1.00× | Faces: 0"));
    status_bar.append(&status_dot);
    status_bar.append(&status_device);
    status_bar.append(&status_stats);
    left_panel.append(&status_bar);

    root.append(&left_panel);
    root.append(&Separator::new(Orientation::Vertical));

    // Right sidebar: segmented tabs (Framing | Focus | Setup).
    let sidebar_root = GtkBox::new(Orientation::Vertical, 0);
    sidebar_root.set_width_request(320);

    let stack = Stack::new();
    stack.set_transition_type(StackTransitionType::Crossfade);
    stack.set_vhomogeneous(false);

    let switcher = StackSwitcher::new();
    switcher.set_stack(Some(&stack));
    switcher.set_hexpand(true);
    switcher.set_margin_start(12);
    switcher.set_margin_end(12);
    switcher.set_margin_top(10);
    switcher.set_margin_bottom(8);
    sidebar_root.append(&switcher);
    sidebar_root.append(&Separator::new(Orientation::Horizontal));

    let sidebar_scroll = ScrolledWindow::new();
    sidebar_scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
    sidebar_scroll.set_vexpand(true);

    // Suppress widget signal loops during programmatic updates.
    let updating_ui = Rc::new(Cell::new(false));

    let make_tab_page = || {
        let b = GtkBox::new(Orientation::Vertical, 10);
        b.set_margin_start(14);
        b.set_margin_end(14);
        b.set_margin_top(12);
        b.set_margin_bottom(14);
        b
    };

    // --- Tab 1: Framing ---
    let framing_page = make_tab_page();

    let framing_mode_dropdown = DropDown::from_strings(&[
        "Auto — Single Person",
        "Auto — Group (All Faces)",
        "Manual Crop",
    ]);
    framing_mode_dropdown.set_selected(framing_dropdown_index(
        initial_cfg.auto_framing,
        initial_cfg.framing_mode,
    ));
    framing_page.append(&labeled_widget("Framing Mode", &framing_mode_dropdown));

    let framing_engine_dropdown =
        DropDown::from_strings(&["Software (Smooth)", "Hardware (UVC)"]);
    framing_engine_dropdown.set_selected(match initial_cfg.framing_backend {
        FramingBackend::Software => 0,
        FramingBackend::HardwareUvc => 1,
    });
    framing_page.append(&labeled_widget("Framing Engine", &framing_engine_dropdown));

    // Auto-framing controls container.
    let auto_controls_box = GtkBox::new(Orientation::Vertical, 10);
    let (tightness_box, tightness_scale, tightness_val) =
        make_slider_row("Tightness", 0.18, 0.60, 0.01, initial_cfg.framing_tightness, |v| {
            format!("{:.0}%", v * 100.0)
        });
    let (max_zoom_box, max_zoom_scale, max_zoom_val) =
        make_slider_row("Max Zoom", 1.2, 3.0, 0.1, initial_cfg.max_zoom, |v| {
            format!("{v:.1}×")
        });
    let (speed_box, speed_scale, speed_val) =
        make_slider_row("Tracking Speed", 0.1, 1.0, 0.05, initial_cfg.tracking_speed, |v| {
            format!("{v:.2}")
        });
    speed_scale.set_sensitive(initial_cfg.framing_backend != FramingBackend::HardwareUvc);
    let (deadzone_box, deadzone_scale, deadzone_val) =
        make_slider_row("Deadzone", 0.0, 0.40, 0.01, initial_cfg.deadzone, |v| {
            format!("{:.0}%", v * 100.0)
        });
    let (reframe_delay_box, reframe_delay_scale, reframe_delay_val) = make_slider_row(
        "Reframe Delay",
        0.0,
        5.0,
        0.1,
        initial_cfg.reframe_delay_secs,
        |v| format!("{v:.1}s"),
    );
    let (headroom_box, headroom_scale, headroom_val) =
        make_slider_row("Headroom", 0.25, 0.50, 0.01, initial_cfg.headroom, |v| {
            format!("{:.0}%", v * 100.0)
        });

    auto_controls_box.append(&tightness_box);
    auto_controls_box.append(&max_zoom_box);
    auto_controls_box.append(&speed_box);
    auto_controls_box.append(&deadzone_box);
    auto_controls_box.append(&reframe_delay_box);
    auto_controls_box.append(&headroom_box);

    let auto_btn_row = GtkBox::new(Orientation::Horizontal, 6);
    let recenter_btn = Button::with_label("Reframe Now");
    recenter_btn.set_hexpand(true);
    let lock_frame_btn = Button::with_label("Lock Current Frame");
    lock_frame_btn.set_hexpand(true);
    auto_btn_row.append(&recenter_btn);
    auto_btn_row.append(&lock_frame_btn);
    auto_controls_box.append(&auto_btn_row);
    auto_controls_box.set_visible(initial_cfg.auto_framing);
    framing_page.append(&auto_controls_box);

    // Manual framing controls container.
    let manual_controls_box = GtkBox::new(Orientation::Vertical, 10);
    let (manual_zoom_box, manual_zoom_scale, manual_zoom_val) =
        make_slider_row("Zoom", 1.0, 3.0, 0.05, initial_cfg.manual_zoom, |v| {
            format!("{v:.2}×")
        });
    let (manual_pan_box, manual_pan_scale, manual_pan_val) =
        make_slider_row("Pan (X)", -1.0, 1.0, 0.02, initial_cfg.manual_pan, |v| {
            format!("{:+.0}%", v * 100.0)
        });
    let (manual_tilt_box, manual_tilt_scale, manual_tilt_val) =
        make_slider_row("Tilt (Y)", -1.0, 1.0, 0.02, initial_cfg.manual_tilt, |v| {
            format!("{:+.0}%", v * 100.0)
        });
    let reset_manual_btn = Button::with_label("Reset Manual Crop");
    manual_controls_box.append(&manual_zoom_box);
    manual_controls_box.append(&manual_pan_box);
    manual_controls_box.append(&manual_tilt_box);
    manual_controls_box.append(&reset_manual_btn);
    manual_controls_box.set_visible(!initial_cfg.auto_framing);
    framing_page.append(&manual_controls_box);

    stack.add_titled(&framing_page, Some("framing"), "Framing");

    // --- Tab 2: Focus ---
    let focus_page = make_tab_page();

    let auto_focus_switch = Switch::new();
    auto_focus_switch.set_active(initial_cfg.auto_focus);
    focus_page.append(&switch_row("Autofocus", &auto_focus_switch));

    let (manual_focus_box, manual_focus_scale, manual_focus_val) =
        make_slider_row("Manual Focus", 0.0, 255.0, 1.0, initial_cfg.manual_focus as f32, |v| {
            format!("{:.0}", v.round())
        });
    manual_focus_scale.set_sensitive(!initial_cfg.auto_focus);
    focus_page.append(&manual_focus_box);

    let focus_on_face_btn = Button::with_label("Focus on Face");
    focus_page.append(&focus_on_face_btn);

    let focus_hint = Label::new(Some(
        "0 = far/infinity · 255 = close. Locking manual focus stops background hunting.",
    ));
    focus_hint.set_xalign(0.0);
    focus_hint.set_wrap(true);
    focus_hint.add_css_class("dim-label");
    focus_page.append(&focus_hint);

    stack.add_titled(&focus_page, Some("focus"), "Focus");

    // --- Tab 3: Setup (Devices + Preview & App) ---
    let setup_page = make_tab_page();

    setup_page.append(&section_heading("Devices"));

    let input_devices_state: Rc<RefCell<Vec<VideoDeviceInfo>>> = Rc::new(RefCell::new(Vec::new()));
    let output_devices_state: Rc<RefCell<Vec<VideoDeviceInfo>>> = Rc::new(RefCell::new(Vec::new()));

    let input_dropdown = DropDown::from_strings(&["Auto (First Camera)"]);
    let output_dropdown = DropDown::from_strings(&["Auto (First Loopback)"]);
    let resolution_dropdown = DropDown::from_strings(&["1280 × 720 (HD)", "1920 × 1080 (Full HD)"]);
    resolution_dropdown.set_selected(if initial_cfg.output_width == 1920 {
        1
    } else {
        0
    });
    let refresh_btn = Button::with_label("Refresh Devices");

    setup_page.append(&labeled_widget("Input Camera", &input_dropdown));
    setup_page.append(&labeled_widget("Virtual Output", &output_dropdown));
    setup_page.append(&labeled_widget("Output Resolution", &resolution_dropdown));
    setup_page.append(&refresh_btn);

    setup_page.append(&Separator::new(Orientation::Horizontal));

    setup_page.append(&section_heading("Preview & App"));

    let preview_mode_dropdown = DropDown::from_strings(&["Output View", "Wide + Tracking Box"]);
    preview_mode_dropdown.set_selected(match initial_cfg.preview_mode {
        PreviewMode::Output => 0,
        PreviewMode::WideOverlay => 1,
    });
    setup_page.append(&labeled_widget("Preview Mode", &preview_mode_dropdown));

    let mirror_switch = Switch::new();
    mirror_switch.set_active(initial_cfg.mirror_output);
    setup_page.append(&switch_row("Mirror Output", &mirror_switch));

    let start_min_switch = Switch::new();
    start_min_switch.set_active(initial_cfg.start_minimized);
    setup_page.append(&switch_row("Start Minimized to Tray", &start_min_switch));

    let reset_defaults_btn = Button::with_label("Reset Defaults");
    reset_defaults_btn.set_margin_top(6);
    setup_page.append(&reset_defaults_btn);

    stack.add_titled(&setup_page, Some("setup"), "Setup");
    stack.set_visible_child_name("framing");

    sidebar_scroll.set_child(Some(&stack));
    sidebar_root.append(&sidebar_scroll);
    root.append(&sidebar_root);
    window.set_child(Some(&root));

    // Helper to populate device dropdowns.
    let populate_devices: Rc<dyn Fn()> = {
        let input_dd = input_dropdown.clone();
        let output_dd = output_dropdown.clone();
        let in_state = Rc::clone(&input_devices_state);
        let out_state = Rc::clone(&output_devices_state);
        let cfg = Arc::clone(&config);
        let updating = Rc::clone(&updating_ui);
        let banner_f = banner_frame.clone();
        Rc::new(move || {
            let (captures, loopbacks) = list_devices();
            banner_f.set_visible(loopbacks.is_empty());

            let cur_cfg = cfg.read().unwrap().clone();
            updating.set(true);

            let mut in_labels = vec!["Auto (First Camera)".to_string()];
            let mut in_sel = 0u32;
            for (i, d) in captures.iter().enumerate() {
                in_labels.push(format!("{} ({})", d.name, d.path));
                if cur_cfg.input_device.as_deref() == Some(&d.path) {
                    in_sel = (i + 1) as u32;
                }
            }
            let in_refs: Vec<&str> = in_labels.iter().map(String::as_str).collect();
            input_dd.set_model(Some(&StringList::new(&in_refs)));
            input_dd.set_selected(in_sel);
            *in_state.borrow_mut() = captures;

            let mut out_labels = vec!["Auto (First Loopback)".to_string()];
            let mut out_sel = 0u32;
            for (i, d) in loopbacks.iter().enumerate() {
                out_labels.push(format!("{} ({})", d.name, d.path));
                if cur_cfg.output_device.as_deref() == Some(&d.path) {
                    out_sel = (i + 1) as u32;
                }
            }
            let out_refs: Vec<&str> = out_labels.iter().map(String::as_str).collect();
            output_dd.set_model(Some(&StringList::new(&out_refs)));
            output_dd.set_selected(out_sel);
            *out_state.borrow_mut() = loopbacks;

            updating.set(false);
        })
    };
    populate_devices();

    // Helper to sync tray state.
    let sync_tray: Rc<dyn Fn(bool)> = {
        let tray = Rc::clone(&tray_handle);
        let cfg = Arc::clone(&config);
        let pipe = Rc::clone(&pipeline);
        Rc::new(move |win_visible: bool| {
            if let Some(handle) = tray.as_ref() {
                let auto_framing = cfg.read().unwrap().auto_framing;
                let pipe_ref = pipe.borrow();
                let paused = pipe_ref.output_paused.load(Ordering::Relaxed);
                let streaming = pipe_ref.status.lock().unwrap().streaming_output;
                let state = if paused {
                    TrayState::Paused
                } else if streaming {
                    TrayState::Active
                } else {
                    TrayState::PreviewOnly
                };
                handle.update(|t| {
                    t.window_visible = win_visible;
                    t.auto_framing = auto_framing;
                    t.output_paused = paused;
                    t.state = state;
                });
            }
        })
    };

    // Helper to hide/show window cleanly on Wayland.
    let set_window_visible: Rc<dyn Fn(bool)> = {
        let win = window.clone();
        let pipe = Rc::clone(&pipeline);
        let sync = Rc::clone(&sync_tray);
        Rc::new(move |visible: bool| {
            pipe.borrow()
                .preview_active
                .store(visible, Ordering::Relaxed);
            if visible {
                win.set_visible(true);
                win.present();
            } else {
                win.set_visible(false);
            }
            sync(visible);
        })
    };

    // Load virtual camera via pkexec (with option to persist on boot).
    {
        let win = window.clone();
        let pop = Rc::clone(&populate_devices);
        let pipe = Rc::clone(&pipeline);
        load_vcam_btn.connect_clicked(move |btn| {
            let win = win.clone();
            let btn = btn.clone();
            let pop = Rc::clone(&pop);
            let pipe = Rc::clone(&pipe);
            glib::spawn_future_local(async move {
                let dialog = gtk4::AlertDialog::builder()
                    .message("Load Virtual Camera (v4l2loopback)")
                    .detail("Creates /dev/video10 (\"CamFrame\") using administrator privileges (pkexec).\n\nWould you also like to persist this configuration across reboots?")
                    .buttons(["Cancel", "This Session Only", "Load & Persist on Boot"])
                    .cancel_button(0)
                    .default_button(2)
                    .modal(true)
                    .build();

                let persist = match dialog.choose_future(Some(&win)).await {
                    Ok(1) => false,
                    Ok(2) => true,
                    _ => return,
                };

                btn.set_label("Loading...");
                btn.set_sensitive(false);

                let script = if persist {
                    VCAM_LOAD_PERSIST_SCRIPT
                } else {
                    VCAM_LOAD_SESSION_SCRIPT
                };

                let (tx, rx) = async_channel::bounded::<Result<(), Option<String>>>(1);
                std::thread::spawn(move || {
                    let result = std::process::Command::new("pkexec")
                        .args(["sh", "-c", script])
                        .output();
                    let msg = match result {
                        Ok(out) if out.status.success() => Ok(()),
                        Ok(out) => {
                            let code = out.status.code();
                            if code == Some(126) || code == Some(127) {
                                // Polkit auth dismissed or cancelled by user.
                                Err(None)
                            } else {
                                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                                let detail = if stderr.is_empty() {
                                    format!("pkexec exited with status {}", out.status)
                                } else {
                                    stderr
                                };
                                Err(Some(detail))
                            }
                        }
                        Err(e) => Err(Some(format!("Failed to run pkexec: {e}"))),
                    };
                    let _ = tx.send_blocking(msg);
                });

                let outcome = rx.recv().await.unwrap_or(Err(None));
                btn.set_label("Load");
                btn.set_sensitive(true);

                match outcome {
                    Ok(()) => {
                        pop();
                        pipe.borrow().refresh_output();
                    }
                    Err(None) => {}
                    Err(Some(err_msg)) => {
                        let err_dialog = gtk4::AlertDialog::builder()
                            .message("Failed to load virtual camera")
                            .detail(&err_msg)
                            .buttons(["OK"])
                            .modal(true)
                            .build();
                        let _ = err_dialog.choose_future(Some(&win)).await;
                    }
                }
            });
        });
    }

    // Helper to keep header switch, framing mode dropdown, and auto/manual boxes in sync.
    let apply_framing_mode_ui: Rc<dyn Fn(bool, FramingMode)> = {
        let auto_sw = header_auto_switch.clone();
        let mode_dd = framing_mode_dropdown.clone();
        let auto_box = auto_controls_box.clone();
        let man_box = manual_controls_box.clone();
        let updating = Rc::clone(&updating_ui);
        Rc::new(move |auto_framing: bool, mode: FramingMode| {
            updating.set(true);
            auto_sw.set_active(auto_framing);
            mode_dd.set_selected(framing_dropdown_index(auto_framing, mode));
            updating.set(false);
            auto_box.set_visible(auto_framing);
            man_box.set_visible(!auto_framing);
        })
    };

    // Header bar controls.
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let updating = Rc::clone(&updating_ui);
        let sync = Rc::clone(&sync_tray);
        let win = window.clone();
        let apply_mode_ui = Rc::clone(&apply_framing_mode_ui);
        header_auto_switch.connect_state_set(move |_, state| {
            if !updating.get() {
                let mode = {
                    let mut c = cfg.write().unwrap();
                    c.auto_framing = state;
                    c.framing_mode
                };
                apply_mode_ui(state, mode);
                deb.schedule(Arc::clone(&cfg));
                sync(win.is_visible());
            }
            glib::Propagation::Proceed
        });
    }
    {
        let set_vis = Rc::clone(&set_window_visible);
        minimize_btn.connect_clicked(move |_| set_vis(false));
    }

    // Device selectors.
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let updating = Rc::clone(&updating_ui);
        let in_state = Rc::clone(&input_devices_state);
        let pipe = Rc::clone(&pipeline);
        input_dropdown.connect_selected_notify(move |dd| {
            if updating.get() {
                return;
            }
            let idx = dd.selected() as usize;
            let selected = if idx == 0 {
                None
            } else {
                in_state.borrow().get(idx - 1).map(|d| d.path.clone())
            };
            cfg.write().unwrap().input_device = selected;
            deb.schedule(Arc::clone(&cfg));
            pipe.borrow().trigger_restart();
        });
    }
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let updating = Rc::clone(&updating_ui);
        let out_state = Rc::clone(&output_devices_state);
        output_dropdown.connect_selected_notify(move |dd| {
            if updating.get() {
                return;
            }
            let idx = dd.selected() as usize;
            let selected = if idx == 0 {
                None
            } else {
                out_state.borrow().get(idx - 1).map(|d| d.path.clone())
            };
            cfg.write().unwrap().output_device = selected;
            deb.schedule(Arc::clone(&cfg));
        });
    }
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let updating = Rc::clone(&updating_ui);
        resolution_dropdown.connect_selected_notify(move |dd| {
            if updating.get() {
                return;
            }
            let (w, h) = if dd.selected() == 1 {
                (1920, 1080)
            } else {
                (1280, 720)
            };
            let mut c = cfg.write().unwrap();
            c.output_width = w;
            c.output_height = h;
            drop(c);
            deb.schedule(Arc::clone(&cfg));
        });
    }
    {
        let pop = Rc::clone(&populate_devices);
        let pipe = Rc::clone(&pipeline);
        refresh_btn.connect_clicked(move |_| {
            pop();
            pipe.borrow().refresh_output();
        });
    }

    // Framing engine (Software vs Hardware UVC PTZ).
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let updating = Rc::clone(&updating_ui);
        let sp_scale = speed_scale.clone();
        framing_engine_dropdown.connect_selected_notify(move |dd| {
            if updating.get() {
                return;
            }
            let backend = if dd.selected() == 1 {
                FramingBackend::HardwareUvc
            } else {
                FramingBackend::Software
            };
            cfg.write().unwrap().framing_backend = backend;
            sp_scale.set_sensitive(backend != FramingBackend::HardwareUvc);
            deb.schedule(Arc::clone(&cfg));
        });
    }

    // Framing mode.
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let updating = Rc::clone(&updating_ui);
        let sync = Rc::clone(&sync_tray);
        let win = window.clone();
        let apply_mode_ui = Rc::clone(&apply_framing_mode_ui);
        framing_mode_dropdown.connect_selected_notify(move |dd| {
            if updating.get() {
                return;
            }
            let (auto_framing, mode) = match dd.selected() {
                1 => (true, FramingMode::Group),
                2 => (false, cfg.read().unwrap().framing_mode),
                _ => (true, FramingMode::Single),
            };
            {
                let mut c = cfg.write().unwrap();
                c.auto_framing = auto_framing;
                c.framing_mode = mode;
            }
            apply_mode_ui(auto_framing, mode);
            deb.schedule(Arc::clone(&cfg));
            sync(win.is_visible());
        });
    }

    // Sliders.
    connect_slider(
        &tightness_scale,
        &tightness_val,
        Arc::clone(&config),
        debouncer.clone(),
        Rc::clone(&updating_ui),
        |c, v| c.framing_tightness = v,
        |v| format!("{:.0}%", v * 100.0),
    );
    connect_slider(
        &max_zoom_scale,
        &max_zoom_val,
        Arc::clone(&config),
        debouncer.clone(),
        Rc::clone(&updating_ui),
        |c, v| c.max_zoom = v,
        |v| format!("{v:.1}×"),
    );
    connect_slider(
        &speed_scale,
        &speed_val,
        Arc::clone(&config),
        debouncer.clone(),
        Rc::clone(&updating_ui),
        |c, v| c.tracking_speed = v,
        |v| format!("{v:.2}"),
    );
    connect_slider(
        &deadzone_scale,
        &deadzone_val,
        Arc::clone(&config),
        debouncer.clone(),
        Rc::clone(&updating_ui),
        |c, v| c.deadzone = v,
        |v| format!("{:.0}%", v * 100.0),
    );
    connect_slider(
        &reframe_delay_scale,
        &reframe_delay_val,
        Arc::clone(&config),
        debouncer.clone(),
        Rc::clone(&updating_ui),
        |c, v| c.reframe_delay_secs = v,
        |v| format!("{v:.1}s"),
    );
    connect_slider(
        &headroom_scale,
        &headroom_val,
        Arc::clone(&config),
        debouncer.clone(),
        Rc::clone(&updating_ui),
        |c, v| c.headroom = v,
        |v| format!("{:.0}%", v * 100.0),
    );

    // Recenter & Lock Current Frame buttons.
    {
        let pipe = Rc::clone(&pipeline);
        recenter_btn.connect_clicked(move |_| pipe.borrow().reset_view());
    }
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let pipe = Rc::clone(&pipeline);
        let updating = Rc::clone(&updating_ui);
        let mz_scale = manual_zoom_scale.clone();
        let mp_scale = manual_pan_scale.clone();
        let mt_scale = manual_tilt_scale.clone();
        let apply_mode_ui = Rc::clone(&apply_framing_mode_ui);
        let sync = Rc::clone(&sync_tray);
        let win = window.clone();
        lock_frame_btn.connect_clicked(move |_| {
            let crop = pipe.borrow().status.lock().unwrap().current_crop;
            let (z, p, t) = crop_to_manual_params(crop);
            let mode = {
                let mut c = cfg.write().unwrap();
                c.manual_zoom = z;
                c.manual_pan = p;
                c.manual_tilt = t;
                c.auto_framing = false;
                c.framing_mode
            };
            updating.set(true);
            mz_scale.set_value(z as f64);
            mp_scale.set_value(p as f64);
            mt_scale.set_value(t as f64);
            updating.set(false);
            apply_mode_ui(false, mode);
            deb.schedule(Arc::clone(&cfg));
            sync(win.is_visible());
        });
    }

    // Manual framing sliders & reset button.
    connect_slider(
        &manual_zoom_scale,
        &manual_zoom_val,
        Arc::clone(&config),
        debouncer.clone(),
        Rc::clone(&updating_ui),
        |c, v| c.manual_zoom = v,
        |v| format!("{v:.2}×"),
    );
    connect_slider(
        &manual_pan_scale,
        &manual_pan_val,
        Arc::clone(&config),
        debouncer.clone(),
        Rc::clone(&updating_ui),
        |c, v| c.manual_pan = v,
        |v| format!("{:+.0}%", v * 100.0),
    );
    connect_slider(
        &manual_tilt_scale,
        &manual_tilt_val,
        Arc::clone(&config),
        debouncer.clone(),
        Rc::clone(&updating_ui),
        |c, v| c.manual_tilt = v,
        |v| format!("{:+.0}%", v * 100.0),
    );
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let updating = Rc::clone(&updating_ui);
        let mz_scale = manual_zoom_scale.clone();
        let mp_scale = manual_pan_scale.clone();
        let mt_scale = manual_tilt_scale.clone();
        reset_manual_btn.connect_clicked(move |_| {
            {
                let mut c = cfg.write().unwrap();
                c.manual_zoom = 1.0;
                c.manual_pan = 0.0;
                c.manual_tilt = 0.0;
            }
            updating.set(true);
            mz_scale.set_value(1.0);
            mp_scale.set_value(0.0);
            mt_scale.set_value(0.0);
            updating.set(false);
            deb.schedule(Arc::clone(&cfg));
        });
    }

    // Focus controls.
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let updating = Rc::clone(&updating_ui);
        let mf_scale = manual_focus_scale.clone();
        auto_focus_switch.connect_state_set(move |_, state| {
            if !updating.get() {
                cfg.write().unwrap().auto_focus = state;
                mf_scale.set_sensitive(!state);
                deb.schedule(Arc::clone(&cfg));
            }
            glib::Propagation::Proceed
        });
    }
    connect_slider(
        &manual_focus_scale,
        &manual_focus_val,
        Arc::clone(&config),
        debouncer.clone(),
        Rc::clone(&updating_ui),
        |c, v| c.manual_focus = v.round().max(0.0) as i32,
        |v| format!("{:.0}", v.round()),
    );
    {
        let pipe = Rc::clone(&pipeline);
        focus_on_face_btn.connect_clicked(move |btn| {
            btn.set_label("Focusing...");
            btn.set_sensitive(false);
            pipe.borrow().request_focus_on_face();
        });
    }

    // Preview mode, mirror, start minimized.
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let updating = Rc::clone(&updating_ui);
        preview_mode_dropdown.connect_selected_notify(move |dd| {
            if updating.get() {
                return;
            }
            cfg.write().unwrap().preview_mode = if dd.selected() == 1 {
                PreviewMode::WideOverlay
            } else {
                PreviewMode::Output
            };
            deb.schedule(Arc::clone(&cfg));
        });
    }
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let updating = Rc::clone(&updating_ui);
        mirror_switch.connect_state_set(move |_, state| {
            if !updating.get() {
                cfg.write().unwrap().mirror_output = state;
                deb.schedule(Arc::clone(&cfg));
            }
            glib::Propagation::Proceed
        });
    }
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let updating = Rc::clone(&updating_ui);
        start_min_switch.connect_state_set(move |_, state| {
            if !updating.get() {
                cfg.write().unwrap().start_minimized = state;
                deb.schedule(Arc::clone(&cfg));
            }
            glib::Propagation::Proceed
        });
    }

    // Reset defaults button.
    {
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let updating = Rc::clone(&updating_ui);
        let sync = Rc::clone(&sync_tray);
        let win = window.clone();
        let apply_mode_ui = Rc::clone(&apply_framing_mode_ui);
        let eng_dd = framing_engine_dropdown.clone();
        let res_dd = resolution_dropdown.clone();
        let prev_dd = preview_mode_dropdown.clone();
        let mir_sw = mirror_switch.clone();
        let min_sw = start_min_switch.clone();
        let ts = tightness_scale.clone();
        let mzs = max_zoom_scale.clone();
        let sps = speed_scale.clone();
        let dzs = deadzone_scale.clone();
        let rds = reframe_delay_scale.clone();
        let hrs = headroom_scale.clone();
        let man_zs = manual_zoom_scale.clone();
        let man_ps = manual_pan_scale.clone();
        let man_ts = manual_tilt_scale.clone();
        let af_sw = auto_focus_switch.clone();
        let mf_sc = manual_focus_scale.clone();
        let pop = Rc::clone(&populate_devices);
        let pipe = Rc::clone(&pipeline);
        reset_defaults_btn.connect_clicked(move |_| {
            let def = AppConfig::default();
            *cfg.write().unwrap() = def.clone();
            updating.set(true);
            eng_dd.set_selected(0);
            res_dd.set_selected(0);
            prev_dd.set_selected(0);
            mir_sw.set_active(def.mirror_output);
            min_sw.set_active(def.start_minimized);
            ts.set_value(def.framing_tightness as f64);
            mzs.set_value(def.max_zoom as f64);
            sps.set_value(def.tracking_speed as f64);
            sps.set_sensitive(true);
            dzs.set_value(def.deadzone as f64);
            rds.set_value(def.reframe_delay_secs as f64);
            hrs.set_value(def.headroom as f64);
            man_zs.set_value(def.manual_zoom as f64);
            man_ps.set_value(def.manual_pan as f64);
            man_ts.set_value(def.manual_tilt as f64);
            af_sw.set_active(def.auto_focus);
            mf_sc.set_value(def.manual_focus as f64);
            mf_sc.set_sensitive(!def.auto_focus);
            updating.set(false);
            apply_mode_ui(def.auto_framing, def.framing_mode);
            pop();
            pipe.borrow().reset_view();
            pipe.borrow().trigger_restart();
            deb.schedule(Arc::clone(&cfg));
            sync(win.is_visible());
        });
    }

    // Real quit helper (window close, Ctrl+Q, or Tray "Quit").
    let do_quit: Rc<dyn Fn()> = {
        let app_clone = app.clone();
        let pipe = Rc::clone(&pipeline);
        let cfg = Arc::clone(&config);
        let hold = Rc::clone(&hold_guard);
        Rc::new(move || {
            let _ = cfg.read().unwrap().save();
            pipe.borrow_mut().stop();
            let _ = hold.borrow_mut().take();
            app_clone.quit();
        })
    };

    // Closing the window (×) quits the app; use "Minimize to Tray" to hide to tray.
    {
        let quit_fn = Rc::clone(&do_quit);
        window.connect_close_request(move |_| {
            quit_fn();
            glib::Propagation::Stop
        });
    }

    // Ctrl+Q shortcut.
    let key_ctrl = gtk4::EventControllerKey::new();
    {
        let quit_fn = Rc::clone(&do_quit);
        key_ctrl.connect_key_pressed(move |_, key, _, mods| {
            if mods.contains(gdk::ModifierType::CONTROL_MASK) && key == gdk::Key::q {
                quit_fn();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    window.add_controller(key_ctrl);

    // Handle tray commands on the GTK main loop.
    {
        let win = window.clone();
        let set_vis = Rc::clone(&set_window_visible);
        let cfg = Arc::clone(&config);
        let deb = debouncer.clone();
        let apply_mode_ui = Rc::clone(&apply_framing_mode_ui);
        let pipe = Rc::clone(&pipeline);
        let sync = Rc::clone(&sync_tray);
        let quit_fn = Rc::clone(&do_quit);
        glib::spawn_future_local(async move {
            while let Ok(cmd) = tray_rx.recv().await {
                match cmd {
                    TrayCommand::ToggleWindow => {
                        set_vis(!win.is_visible());
                    }
                    TrayCommand::ToggleAutoFraming => {
                        let (next, mode) = {
                            let mut c = cfg.write().unwrap();
                            c.auto_framing = !c.auto_framing;
                            (c.auto_framing, c.framing_mode)
                        };
                        apply_mode_ui(next, mode);
                        deb.schedule(Arc::clone(&cfg));
                        sync(win.is_visible());
                    }
                    TrayCommand::TogglePauseOutput => {
                        let p = pipe.borrow();
                        let cur = p.output_paused.load(Ordering::Relaxed);
                        p.output_paused.store(!cur, Ordering::Relaxed);
                        drop(p);
                        sync(win.is_visible());
                    }
                    TrayCommand::ResetView => {
                        pipe.borrow().reset_view();
                    }
                    TrayCommand::Quit => {
                        quit_fn();
                        break;
                    }
                }
            }
        });
    }

    // Periodic UI refresh (~30 fps when visible; updates status & tray state).
    {
        let win = window.clone();
        let pipe = Rc::clone(&pipeline);
        let pic = preview_picture.clone();
        let dot = status_dot.clone();
        let dev_lbl = status_device.clone();
        let stats_lbl = status_stats.clone();
        let sync = Rc::clone(&sync_tray);
        let banner_f = banner_frame.clone();
        let cfg_tick = Arc::clone(&config);
        let deb_tick = debouncer.clone();
        let upd_tick = Rc::clone(&updating_ui);
        let af_sw_tick = auto_focus_switch.clone();
        let mf_sc_tick = manual_focus_scale.clone();
        let fof_btn_tick = focus_on_face_btn.clone();
        let eng_dd_tick = framing_engine_dropdown.clone();
        let sp_sc_tick = speed_scale.clone();
        let f_hint_tick = focus_hint.clone();
        let last_focus_range: Rc<Cell<Option<crate::framer::HwPtzRange>>> = Rc::new(Cell::new(None));
        let last_tray_state = Rc::new(Cell::new(TrayState::PreviewOnly));
        let tick_count = Rc::new(Cell::new(0u32));

        glib::timeout_add_local(Duration::from_millis(33), move || {
            let visible = win.is_visible();
            let tc = tick_count.get().wrapping_add(1);
            tick_count.set(tc);

            // Upload preview texture ONLY while window is visible (zero UI overhead when minimized).
            if visible {
                let maybe_frame = pipe.borrow().latest_preview.lock().unwrap().take();
                if let Some(frame) = maybe_frame {
                    let stride = (frame.width * 3) as usize;
                    let bytes = glib::Bytes::from_owned(frame.rgb);
                    let tex = gdk::MemoryTexture::new(
                        frame.width as i32,
                        frame.height as i32,
                        gdk::MemoryFormat::R8g8b8,
                        &bytes,
                        stride,
                    );
                    pic.set_paintable(Some(&tex));
                }
            }

            // Update status labels & focus sweep state roughly every 200 ms.
            if tc % 6 == 0 {
                let focus_result = pipe.borrow().take_focus_sweep_result();
                if let Some(best_focus) = focus_result {
                    upd_tick.set(true);
                    af_sw_tick.set_active(false);
                    mf_sc_tick.set_value(best_focus as f64);
                    mf_sc_tick.set_sensitive(true);
                    upd_tick.set(false);
                    deb_tick.schedule(Arc::clone(&cfg_tick));
                }

                let st = pipe.borrow().status.lock().unwrap().clone();
                let paused = pipe.borrow().output_paused.load(Ordering::Relaxed);
                let new_tray_state = if paused {
                    TrayState::Paused
                } else if st.streaming_output {
                    TrayState::Active
                } else {
                    TrayState::PreviewOnly
                };
                if new_tray_state != last_tray_state.get() {
                    last_tray_state.set(new_tray_state);
                    sync(visible);
                }

                if visible {
                    if st.focus_range != last_focus_range.get() {
                        last_focus_range.set(st.focus_range);
                        if let Some(r) = st.focus_range {
                            upd_tick.set(true);
                            mf_sc_tick.set_range(r.min as f64, r.max as f64);
                            mf_sc_tick.set_increments(r.step as f64, (r.step * 10).max(1) as f64);
                            let clamped = {
                                let mut c = cfg_tick.write().unwrap();
                                let q = r.quantize(c.manual_focus as i64) as i32;
                                c.manual_focus = q;
                                q
                            };
                            mf_sc_tick.set_value(clamped as f64);
                            upd_tick.set(false);
                            f_hint_tick.set_text(&format!(
                                "{} = far/infinity · {} = close. Locking manual focus stops background hunting.",
                                r.min, r.max
                            ));
                        }
                    }

                    eng_dd_tick.set_sensitive(st.ptz_supported);
                    sp_sc_tick.set_sensitive(!st.using_hw_ptz);
                    if st.focus_sweeping {
                        fof_btn_tick.set_label("Focusing...");
                        fof_btn_tick.set_sensitive(false);
                        mf_sc_tick.set_sensitive(false);
                        af_sw_tick.set_sensitive(false);
                    } else {
                        fof_btn_tick.set_label("Focus on Face");
                        fof_btn_tick.set_sensitive(st.focus_supported);
                        af_sw_tick.set_sensitive(st.focus_supported);
                        let af_on = cfg_tick.read().unwrap().auto_focus;
                        mf_sc_tick.set_sensitive(st.focus_supported && !af_on);
                    }

                    banner_f.set_visible(!st.streaming_output && !paused);
                    if let Some(err) = &st.error {
                        dot.set_markup("<span foreground='#ef4444'>●</span>");
                        dev_lbl.set_text(err);
                    } else if st.streaming_output {
                        dot.set_markup("<span foreground='#34d399'>●</span>");
                        let out = st.output_path.as_deref().unwrap_or("");
                        dev_lbl.set_text(&format!(
                            "{} ({}) → {}",
                            st.input_name, st.capture_format, out
                        ));
                    } else if st.capturing {
                        dot.set_markup("<span foreground='#fbbf24'>●</span>");
                        let suffix = if paused {
                            "virtual camera paused"
                        } else {
                            "preview only"
                        };
                        dev_lbl.set_text(&format!(
                            "{} ({}) — {suffix}",
                            st.input_name, st.capture_format
                        ));
                    } else {
                        dot.set_markup("<span foreground='#9ca3af'>●</span>");
                        dev_lbl.set_text("Connecting to camera...");
                    }

                    let engine_tag = if st.using_hw_ptz { "UVC" } else { "SW" };
                    stats_lbl.set_text(&format!(
                        "FPS: {:.0} | Detect: {:.1} ms | Zoom: {:.2}× ({engine_tag}) | Faces: {}",
                        st.fps, st.detect_ms, st.current_zoom, st.faces_count
                    ));
                }
            }

            glib::ControlFlow::Continue
        });
    }

    if start_hidden {
        window.set_visible(false);
        sync_tray(false);
    } else {
        window.present();
        sync_tray(true);
    }
}

fn framing_dropdown_index(auto_framing: bool, mode: FramingMode) -> u32 {
    if !auto_framing {
        2
    } else if mode == FramingMode::Group {
        1
    } else {
        0
    }
}

fn section_heading(title: &str) -> Label {
    let label = Label::new(None);
    let escaped = glib::markup_escape_text(title);
    label.set_markup(&format!("<b>{escaped}</b>"));
    label.set_xalign(0.0);
    label.set_margin_top(2);
    label
}

fn labeled_widget(title: &str, widget: &impl IsA<gtk4::Widget>) -> GtkBox {
    let b = GtkBox::new(Orientation::Vertical, 3);
    let lbl = Label::new(Some(title));
    lbl.set_xalign(0.0);
    b.append(&lbl);
    b.append(widget);
    b
}

fn switch_row(title: &str, sw: &Switch) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    let lbl = Label::new(Some(title));
    lbl.set_hexpand(true);
    lbl.set_xalign(0.0);
    sw.set_valign(Align::Center);
    row.append(&lbl);
    row.append(sw);
    row
}

fn make_slider_row(
    title: &str,
    min: f64,
    max: f64,
    step: f64,
    initial: f32,
    fmt: impl Fn(f32) -> String,
) -> (GtkBox, Scale, Label) {
    let b = GtkBox::new(Orientation::Vertical, 1);
    let top = GtkBox::new(Orientation::Horizontal, 6);
    let lbl = Label::new(Some(title));
    lbl.set_hexpand(true);
    lbl.set_xalign(0.0);
    let val_lbl = Label::new(Some(&fmt(initial)));
    val_lbl.set_xalign(1.0);
    top.append(&lbl);
    top.append(&val_lbl);

    let scale = Scale::with_range(Orientation::Horizontal, min, max, step);
    scale.set_draw_value(false);
    scale.set_value(initial as f64);

    b.append(&top);
    b.append(&scale);
    (b, scale, val_lbl)
}

fn connect_slider(
    scale: &Scale,
    val_label: &Label,
    config: Arc<RwLock<AppConfig>>,
    debouncer: SaveDebouncer,
    updating_ui: Rc<Cell<bool>>,
    apply: impl Fn(&mut AppConfig, f32) + 'static,
    fmt: impl Fn(f32) -> String + 'static,
) {
    let val_lbl = val_label.clone();
    scale.connect_value_changed(move |s| {
        let v = s.value() as f32;
        val_lbl.set_text(&fmt(v));
        if updating_ui.get() {
            return;
        }
        apply(&mut config.write().unwrap(), v);
        debouncer.schedule(Arc::clone(&config));
    });
}
