use async_channel::Sender;
use ksni::blocking::{Handle, TrayMethods};
use ksni::{Icon, MenuItem, Tray};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    Active,
    PreviewOnly,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ToggleWindow,
    ToggleAutoFraming,
    TogglePauseOutput,
    ResetView,
    Quit,
}

#[derive(Debug)]
pub struct AppTray {
    pub window_visible: bool,
    pub auto_framing: bool,
    pub output_paused: bool,
    pub state: TrayState,
    tx: Sender<TrayCommand>,
}

impl AppTray {
    pub fn spawn(
        window_visible: bool,
        auto_framing: bool,
        output_paused: bool,
        tx: Sender<TrayCommand>,
    ) -> Result<Handle<Self>, ksni::Error> {
        let tray = Self {
            window_visible,
            auto_framing,
            output_paused,
            state: TrayState::PreviewOnly,
            tx,
        };
        tray.spawn()
    }
}

impl Tray for AppTray {
    fn id(&self) -> String {
        "camframe".into()
    }

    fn title(&self) -> String {
        "CamFrame".into()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        let (r, g, b) = match self.state {
            TrayState::Active => (52u8, 211u8, 153u8),     // Emerald
            TrayState::PreviewOnly => (251u8, 191u8, 36u8), // Amber
            TrayState::Paused => (156u8, 163u8, 175u8),     // Gray
        };
        vec![render_tray_icon(32, r, g, b)]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let desc = match self.state {
            TrayState::Active => "Auto-framing active (virtual camera streaming)",
            TrayState::PreviewOnly => "Preview only (virtual camera not loaded)",
            TrayState::Paused => "Virtual camera paused",
        };
        ksni::ToolTip {
            title: "CamFrame".into(),
            description: desc.into(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.tx.try_send(TrayCommand::ToggleWindow);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        use ksni::menu::*;
        let toggle_label = if self.window_visible {
            "Hide Window"
        } else {
            "Show Window"
        };
        vec![
            StandardItem {
                label: toggle_label.into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.try_send(TrayCommand::ToggleWindow);
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            CheckmarkItem {
                label: "Auto-Framing".into(),
                checked: self.auto_framing,
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.try_send(TrayCommand::ToggleAutoFraming);
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Pause Virtual Camera".into(),
                checked: self.output_paused,
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.try_send(TrayCommand::TogglePauseOutput);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Reframe Now".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.try_send(TrayCommand::ResetView);
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.try_send(TrayCommand::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Renders a crisp 32x32 camera/viewfinder ring icon in ARGB32 big-endian format (required by ksni).
fn render_tray_icon(size: i32, cr: u8, cg: u8, cb: u8) -> Icon {
    let mut data = Vec::with_capacity((size * size * 4) as usize);
    let c = (size as f32 - 1.0) * 0.5;
    let outer_r = size as f32 * 0.44;
    let ring_inner = size as f32 * 0.30;
    let lens_r = size as f32 * 0.14;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            let dist = (dx * dx + dy * dy).sqrt();

            // Outer colored ring with slight anti-aliasing.
            let ring_outer_a = (outer_r + 0.7 - dist).clamp(0.0, 1.0);
            let ring_inner_a = (dist - (ring_inner - 0.7)).clamp(0.0, 1.0);
            let ring_a = ring_outer_a * ring_inner_a;

            // Inner lens dot.
            let dot_a = (lens_r + 0.7 - dist).clamp(0.0, 1.0);

            // Subtle dark backing inside the outer circle for visibility on light/dark panels.
            let bg_a = ((outer_r + 0.3 - dist).clamp(0.0, 1.0)) * 0.78;

            let fg_a = ring_a.max(dot_a);
            let out_a = (fg_a + bg_a * (1.0 - fg_a)).clamp(0.0, 1.0);

            if out_a <= 0.001 {
                data.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let bg_val = 28.0f32;
                let r = (cr as f32 * fg_a + bg_val * bg_a * (1.0 - fg_a)) / out_a;
                let g = (cg as f32 * fg_a + bg_val * bg_a * (1.0 - fg_a)) / out_a;
                let b = (cb as f32 * fg_a + bg_val * bg_a * (1.0 - fg_a)) / out_a;
                data.push((out_a * 255.0).round() as u8);
                data.push(r.round().clamp(0.0, 255.0) as u8);
                data.push(g.round().clamp(0.0, 255.0) as u8);
                data.push(b.round().clamp(0.0, 255.0) as u8);
            }
        }
    }

    Icon {
        width: size,
        height: size,
        data,
    }
}
