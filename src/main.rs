//! Standalone Clevo EC / fan / keyboard-backlight control panel.

mod ec;
mod types;

use eframe::egui;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use types::{EcFanMode, EcPowerMode, EcSnapshot};

const BG: egui::Color32 = egui::Color32::from_rgb(14, 18, 25);
const CARD: egui::Color32 = egui::Color32::from_rgb(23, 30, 41);
const STROKE: egui::Color32 = egui::Color32::from_rgb(43, 55, 72);
const TEXT: egui::Color32 = egui::Color32::from_rgb(230, 236, 245);
const MUTED: egui::Color32 = egui::Color32::from_rgb(134, 149, 170);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(64, 156, 255);
const GOOD: egui::Color32 = egui::Color32::from_rgb(86, 201, 140);
const WARN: egui::Color32 = egui::Color32::from_rgb(240, 173, 78);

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
    error: bool,
}

struct App {
    shared: Arc<Mutex<Shared>>,
    tx: Sender<Command>,
    fan_offset: f32,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_theme(&cc.egui_ctx);
        ec::restore_last();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, rx) = mpsc::channel::<Command>();
        let worker_shared = shared.clone();
        std::thread::Builder::new()
            .name("clevo-ec-worker".into())
            .spawn(move || loop {
                match rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(command) => {
                        if let Ok(mut s) = worker_shared.lock() {
                            s.pending = true;
                            s.message = None;
                        }
                        let result = command.apply();
                        std::thread::sleep(Duration::from_millis(180));
                        if let Ok(mut s) = worker_shared.lock() {
                            s.pending = false;
                            s.error = result.is_err();
                            s.message = Some(match result {
                                Ok(()) => "已应用".into(),
                                Err(e) => format!("失败：{e}"),
                            });
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                let snapshot = ec::snapshot();
                if let Ok(mut s) = worker_shared.lock() {
                    s.snapshot = snapshot;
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

fn load_cjk_font(ctx: &egui::Context) {
    let paths = [
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    for path in paths {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "cjk".to_owned(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .push("cjk".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk".to_owned());
            ctx.set_fonts(fonts);
            break;
        }
    }
}

fn setup_theme(ctx: &egui::Context) {
    load_cjk_font(ctx);
    ctx.set_theme(egui::ThemePreference::Dark);
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = BG;
    visuals.override_text_color = Some(TEXT);
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, STROKE);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, TEXT);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(31, 41, 56);
    visuals.widgets.inactive.weak_bg_fill = egui::Color32::from_rgb(31, 41, 56);
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, STROKE);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(42, 57, 78);
    visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(42, 57, 78);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.widgets.active.bg_fill = egui::Color32::from_rgb(52, 72, 98);
    visuals.widgets.active.weak_bg_fill = egui::Color32::from_rgb(52, 72, 98);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.selection.bg_fill = ACCENT;
    visuals.selection.stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    ctx.set_visuals(visuals);
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.interact_size.y = 30.0;
    ctx.set_style(style);
}

fn card<R>(
    ui: &mut egui::Ui,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    egui::Frame::group(ui.style())
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0, STROKE))
        .corner_radius(12)
        .inner_margin(egui::Margin::same(16))
        .show(ui, add)
        .inner
}

fn metric(
    ui: &mut egui::Ui,
    width: f32,
    label: &str,
    value: String,
    sub: String,
    color: egui::Color32,
) {
    card(ui, |ui| {
        ui.set_min_width(width);
        ui.set_max_width(width);
        ui.label(egui::RichText::new(label).size(12.0).color(MUTED));
        ui.add_space(2.0);
        ui.label(egui::RichText::new(value).size(22.0).strong().color(color));
        ui.label(egui::RichText::new(sub).size(12.0).color(MUTED));
    });
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let (snapshot, pending, message, error) = {
            let s = self.shared.lock().unwrap();
            (
                s.snapshot.clone(),
                s.pending,
                s.message.clone(),
                s.error,
            )
        };
        let tx = self.tx.clone();
        let panel = egui::Frame::central_panel(&ctx.style())
            .fill(BG)
            .inner_margin(egui::Margin::same(22));
        egui::CentralPanel::default().frame(panel).show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Clevo EC 控制面板")
                        .size(24.0)
                        .strong(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (text, color) = if snapshot.available {
                        ("EC 已连接", GOOD)
                    } else {
                        ("EC 不可用", WARN)
                    };
                    ui.label(egui::RichText::new(text).size(12.0).color(color));
                });
            });
            ui.label(
                egui::RichText::new("独立控制 · PawnIO EC RAM + CLEVO_GET WMI")
                    .size(12.0)
                    .color(MUTED),
            );
            ui.add_space(10.0);

            if !snapshot.available {
                card(ui, |ui| {
                    ui.label(
                        egui::RichText::new("EC 不可用：需要 PawnIO 驱动和管理员权限")
                            .color(WARN),
                    );
                });
                ui.add_space(8.0);
            }

            let gap = 10.0;
            let width = ((ui.available_width() - gap) / 2.0 - 34.0).max(150.0);
            let temp = snapshot
                .cpu_temp_c
                .map(|t| format!("{t} °C"))
                .unwrap_or_else(|| "—".into());
            let temp2 = snapshot
                .secondary_temp_c
                .map(|t| format!("{t} °C"))
                .unwrap_or_else(|| "—".into());
            let cpu_fan = snapshot
                .cpu_fan_rpm
                .map(|r| format!("{r} RPM"))
                .unwrap_or_else(|| "—".into());
            let cpu_sub = snapshot
                .cpu_fan_duty
                .map(|d| format!("占空比 {d}%"))
                .unwrap_or_default();
            let gpu_fan = snapshot
                .gpu_fan_rpm
                .map(|r| format!("{r} RPM"))
                .unwrap_or_else(|| "—".into());
            let gpu_sub = snapshot
                .gpu_fan_duty
                .map(|d| format!("占空比 {d}%"))
                .unwrap_or_default();
            ui.horizontal(|ui| {
                metric(ui, width, "CPU 温度", temp, "EC 0x07".into(), ACCENT);
                ui.add_space(gap);
                metric(ui, width, "辅助温度", temp2, "EC 0xFC".into(), ACCENT);
            });
            ui.add_space(gap);
            ui.horizontal(|ui| {
                metric(ui, width, "CPU 风扇", cpu_fan, cpu_sub, TEXT);
                ui.add_space(gap);
                metric(ui, width, "GPU 风扇", gpu_fan, gpu_sub, TEXT);
            });
            ui.add_space(gap);

            card(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("CPU / GPU 实时").size(13.0).color(MUTED));
                ui.add_space(6.0);
                let fmt_opt = |v: Option<f32>, digits: usize, unit: &str| match v {
                    Some(v) => format!("{v:.digits$}{unit}"),
                    None => "—".into(),
                };
                let fmt_u32 = |v: Option<u32>, unit: &str| match v {
                    Some(v) => format!("{v}{unit}"),
                    None => "—".into(),
                };
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.set_min_width(210.0);
                        ui.label(egui::RichText::new("CPU").strong().color(ACCENT));
                        ui.label(format!(
                            "频率  {}",
                            fmt_opt(snapshot.cpu_freq_mhz, 0, " MHz")
                        ));
                        ui.label(format!(
                            "功率  {}",
                            fmt_opt(snapshot.cpu_power_w, 1, " W")
                        ));
                        ui.label(format!(
                            "电压  {}",
                            fmt_opt(snapshot.cpu_voltage_v, 2, " V")
                        ));
                    });
                    ui.add_space(20.0);
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new("GPU").strong().color(ACCENT));
                        let gpu_freq = match (snapshot.gpu_freq_mhz, snapshot.gpu_mem_freq_mhz) {
                            (Some(core), Some(mem)) => format!("{core} MHz / 显存 {mem} MHz"),
                            _ => "—".into(),
                        };
                        ui.label(format!("频率  {gpu_freq}"));
                        ui.label(format!(
                            "功率  {}",
                            fmt_opt(snapshot.gpu_power_w, 1, " W")
                        ));
                        ui.label(format!(
                            "温度  {} · 占用 {}",
                            fmt_u32(snapshot.gpu_temp_c, " °C"),
                            fmt_u32(snapshot.gpu_util_pct, "%")
                        ));
                        ui.label(format!(
                            "电压  {}",
                            fmt_opt(snapshot.gpu_voltage_v, 2, " V")
                        ));
                    });
                });
            });
            ui.add_space(gap);

            card(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let mut parts: Vec<String> = Vec::new();
                    if let Some(model) = &snapshot.battery_model {
                        parts.push(model.clone());
                    }
                    if let Some(chem) = &snapshot.battery_chemistry {
                        parts.push(chem.clone());
                    }
                    if let Some(pct) = snapshot.battery_percent {
                        parts.push(format!("{pct}%"));
                    }
                    if let Some(mv) = snapshot.battery_voltage_mv {
                        parts.push(format!("{:.2} V", mv as f32 / 1000.0));
                    }
                    let power = match (snapshot.ac_online, snapshot.battery_charging) {
                        (Some(true), Some(true)) => Some("已接通电源 · 充电中"),
                        (Some(true), Some(false)) => Some("已接通电源"),
                        (Some(false), _) => Some("电池供电"),
                        _ => None,
                    };
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new("电池").size(12.0).color(MUTED));
                        ui.label(
                            egui::RichText::new(if parts.is_empty() {
                                "—".into()
                            } else {
                                parts.join(" · ")
                            })
                            .strong(),
                        );
                        if let Some(power) = power {
                            ui.label(egui::RichText::new(power).size(12.0).color(MUTED));
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.vertical(|ui| {
                            ui.label(egui::RichText::new("键盘背光").size(12.0).color(MUTED));
                            let level = snapshot
                                .kb_brightness
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "—".into());
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(egui::RichText::new(format!("背光 {level}")).color(TEXT));
                            });
                        });
                    });
                });
            });

            ui.add_space(10.0);
            let section = |ui: &mut egui::Ui, title: &str, add: &mut dyn FnMut(&mut egui::Ui)| {
                card(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(egui::RichText::new(title).size(13.0).color(MUTED));
                    ui.add_space(6.0);
                    add(ui);
                });
            };

            section(ui, "电源模式", &mut |ui: &mut egui::Ui| {
                ui.horizontal_wrapped(|ui| {
                    for (mode, name) in [
                        (EcPowerMode::Quiet, "安静"),
                        (EcPowerMode::PowerSaving, "省电"),
                        (EcPowerMode::Entertainment, "娱乐"),
                        (EcPowerMode::Performance, "性能"),
                    ] {
                        let active = snapshot.power_mode == Some(mode);
                        if ui
                            .selectable_label(active, egui::RichText::new(name).size(14.0))
                            .clicked()
                            && !pending
                        {
                            let _ = tx.send(Command::Power(mode));
                        }
                    }
                });
            });
            ui.add_space(8.0);

            section(ui, "风扇模式与偏移", &mut |ui: &mut egui::Ui| {
                ui.horizontal_wrapped(|ui| {
                    for (mode, name) in [
                        (EcFanMode::Auto, "自动"),
                        (EcFanMode::Max, "最大"),
                        (EcFanMode::MaxQ, "MAX-Q"),
                    ] {
                        let active = snapshot.fan_mode == Some(mode);
                        if ui
                            .selectable_label(active, egui::RichText::new(name).size(14.0))
                            .clicked()
                            && !pending
                        {
                            let _ = tx.send(Command::Fan(mode));
                        }
                    }
                });
                ui.add_space(8.0);
                if let Some(percent) = snapshot.fan_offset_percent {
                    ui.label(
                        egui::RichText::new(format!("当前偏移：{percent}%"))
                            .size(12.0)
                            .color(MUTED),
                    );
                }
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Slider::new(&mut self.fan_offset, 0.0..=100.0)
                            .step_by(5.0)
                            .suffix("%")
                            .text("偏移"),
                    );
                    if ui.button("应用偏移").clicked() && !pending {
                        let _ = tx.send(Command::FanOffset(self.fan_offset.round() as u8));
                    }
                });
            });
            ui.add_space(8.0);

            section(ui, "键盘背光", &mut |ui: &mut egui::Ui| {
                ui.horizontal_wrapped(|ui| {
                    for (level, name) in [
                        (0u32, "关闭"),
                        (1, "低"),
                        (2, "中"),
                        (3, "高"),
                    ] {
                        let active = snapshot.kb_brightness == Some(level);
                        if ui
                            .selectable_label(active, egui::RichText::new(name).size(14.0))
                            .clicked()
                            && !pending
                        {
                            let _ = tx.send(Command::Kb(level as u8));
                        }
                    }
                });
            });

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if pending {
                    ui.spinner();
                    ui.label(egui::RichText::new("正在应用…").color(MUTED));
                } else if let Some(message) = message {
                    let color = if error { WARN } else { GOOD };
                    ui.label(egui::RichText::new(message).color(color));
                }
            });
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
            .with_inner_size([600.0, 960.0])
            .with_min_inner_size([540.0, 780.0])
            .with_title("Clevo EC Panel"),
        ..Default::default()
    };
    eframe::run_native(
        "Clevo EC Panel",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}
