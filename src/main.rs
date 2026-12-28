//! Standalone Clevo EC / fan / keyboard-backlight control panel.

mod ec;
mod types;

use eframe::egui;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use types::{EcFanMode, EcPowerMode, EcSnapshot};

enum Command {
    Power(EcPowerMode),
    Fan(EcFanMode),
    FanOffset(u8),
    Kb(u8),
}

impl Command {
    fn apply(self) -> Result<(), String> {
        match self {
            Self::Power(m) => ec::set_power_mode(m),
            Self::Fan(m) => ec::set_fan_mode(m),
            Self::FanOffset(p) => ec::set_fan_offset(p),
            Self::Kb(level) => ec::set_kb_brightness(level),
        }
    }
}

#[derive(Default)]
struct Shared {
    snapshot: EcSnapshot,
    pending: bool,
    message: Option<String>,
}

struct App {
    shared: Arc<Mutex<Shared>>,
    tx: Sender<Command>,
    fan_offset: f32,
}

impl App {
    fn new() -> Self {
        ec::restore_last();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, rx) = mpsc::channel::<Command>();
        let worker_shared = shared.clone();
        std::thread::Builder::new()
            .name("clevo-ec-worker".into())
            .spawn(move || {
                loop {
                    let mut did_command = false;
                    match rx.recv_timeout(Duration::from_secs(2)) {
                        Ok(command) => {
                            did_command = true;
                            if let Ok(mut s) = worker_shared.lock() {
                                s.pending = true;
                                s.message = None;
                            }
                            let result = command.apply();
                            std::thread::sleep(Duration::from_millis(180));
                            if let Ok(mut s) = worker_shared.lock() {
                                s.pending = false;
                                s.message = Some(match result {
                                    Ok(()) => "Applied.".into(),
                                    Err(e) => format!("Failed: {e}"),
                                });
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    let _ = did_command;
                    let snapshot = ec::snapshot();
                    if let Ok(mut s) = worker_shared.lock() {
                        s.snapshot = snapshot;
                    }
                }
            })
            .expect("spawn EC worker");
        Self {
            shared,
            tx,
            fan_offset: 0.0,
        }
    }
}

fn row(ui: &mut egui::Ui, name: &str, value: String) {
    ui.horizontal(|ui| {
        ui.add_sized([150.0, 18.0], egui::Label::new(name));
        ui.label(value);
    });
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let (snapshot, pending, message) = {
            let s = self.shared.lock().unwrap();
            (s.snapshot.clone(), s.pending, s.message.clone())
        };
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Clevo EC Panel");
            ui.add_space(4.0);
            ui.group(|ui| {
                ui.strong("EC status");
                if !snapshot.available {
                    ui.colored_label(
                        egui::Color32::from_rgb(220, 160, 60),
                        "EC unavailable (PawnIO driver / administrator rights required)",
                    );
                }
                let fmt_opt = |v: Option<u32>, unit: &str| {
                    v.map(|x| format!("{x}{unit}")).unwrap_or_else(|| "—".into())
                };
                row(
                    ui,
                    "CPU temperature",
                    fmt_opt(snapshot.cpu_temp_c.map(u32::from), " °C"),
                );
                row(
                    ui,
                    "Secondary temp",
                    fmt_opt(snapshot.secondary_temp_c.map(u32::from), " °C"),
                );
                row(
                    ui,
                    "CPU fan",
                    format!(
                        "{} · {}",
                        fmt_opt(snapshot.cpu_fan_rpm, " RPM"),
                        fmt_opt(snapshot.cpu_fan_duty.map(u32::from), "%")
                    ),
                );
                row(
                    ui,
                    "GPU fan",
                    format!(
                        "{} · {}",
                        fmt_opt(snapshot.gpu_fan_rpm, " RPM"),
                        fmt_opt(snapshot.gpu_fan_duty.map(u32::from), "%")
                    ),
                );
                row(
                    ui,
                    "Battery",
                    format!(
                        "{} / {}",
                        snapshot.battery_model.clone().unwrap_or_else(|| "—".into()),
                        snapshot
                            .battery_chemistry
                            .clone()
                            .unwrap_or_else(|| "—".into())
                    ),
                );
                row(
                    ui,
                    "Keyboard backlight",
                    fmt_opt(snapshot.kb_brightness, ""),
                );
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.strong("Power mode");
                ui.horizontal_wrapped(|ui| {
                    for (mode, name) in [
                        (EcPowerMode::Quiet, "Quiet"),
                        (EcPowerMode::PowerSaving, "Power saving"),
                        (EcPowerMode::Entertainment, "Entertainment"),
                        (EcPowerMode::Performance, "Performance"),
                    ] {
                        let active = snapshot.power_mode == Some(mode);
                        if ui.selectable_label(active, name).clicked() && !pending {
                            let _ = self.tx.send(Command::Power(mode));
                        }
                    }
                });
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.strong("Fan mode");
                ui.horizontal_wrapped(|ui| {
                    for (mode, name) in [
                        (EcFanMode::Auto, "Auto"),
                        (EcFanMode::Max, "Max"),
                        (EcFanMode::MaxQ, "MAX-Q"),
                    ] {
                        let active = snapshot.fan_mode == Some(mode);
                        if ui.selectable_label(active, name).clicked() && !pending {
                            let _ = self.tx.send(Command::Fan(mode));
                        }
                    }
                });
                ui.add_space(6.0);
                if let Some(percent) = snapshot.fan_offset_percent {
                    ui.label(format!("Current fan offset: {percent}%"));
                }
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Slider::new(&mut self.fan_offset, 0.0..=100.0)
                            .step_by(5.0)
                            .suffix("%")
                            .text("Fan offset"),
                    );
                    if ui.button("Apply offset").clicked() && !pending {
                        let _ = self
                            .tx
                            .send(Command::FanOffset(self.fan_offset.round() as u8));
                    }
                });
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.strong("Keyboard backlight");
                ui.horizontal_wrapped(|ui| {
                    for (level, name) in [(0u32, "Off"), (1, "Low"), (2, "Medium"), (3, "High")] {
                        let active = snapshot.kb_brightness == Some(level);
                        if ui.selectable_label(active, name).clicked() && !pending {
                            let _ = self.tx.send(Command::Kb(level as u8));
                        }
                    }
                });
            });

            ui.add_space(8.0);
            if pending {
                ui.label("Applying…");
            } else if let Some(message) = message {
                ui.label(message);
            }
        });
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

fn is_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

fn relaunch_elevated() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let wide: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(exe.as_os_str())
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let result = ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        result.0 as isize > 32
    }
}

fn main() -> eframe::Result<()> {
    if !is_elevated() {
        relaunch_elevated();
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([500.0, 640.0])
            .with_min_inner_size([440.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Clevo EC Panel",
        options,
        Box::new(|_cc| Ok(Box::new(App::new()))),
    )
}
